use std::sync::{Arc, Mutex};

use pocket_abi::{
  Conflicts, DirEntry, Effect, Errno, Kernel, MountCaps, OpenFlags, Reply, Request,
  SysError, SysResult, ToolDescriptor, lock,
};
use pocket_sandbox::VmBuffer;
use pocket_sandbox::{
  Budget, Caller, FetchRequest, FetchResponse, Host, Manifests, MemoryManifests, Network,
  OutboxEntry, ProcessImage, Sandbox,
};
use pocket_vfs::{HostDir, Memory, MemoryObjects, MemoryStore, Op, Version};
use serde_json::{Value, json};

mod common;
use common::{mkdir, read, write};

fn names(sandbox: &Sandbox, path: &str) -> Vec<String> {
  let Reply::Entries { entries, .. } = sandbox
    .request(Request::Readdir {
      path: path.into(),
      cursor: None,
      limit: 1000,
    })
    .expect("readdir")
  else {
    panic!("expected entries");
  };
  entries
    .into_iter()
    .map(|entry: DirEntry| entry.name)
    .collect()
}

fn agent(store: &MemoryStore, manifests: &MemoryManifests) -> Sandbox {
  Sandbox::builder()
    .root(store.open())
    .manifests(manifests.clone())
    .build()
    .expect("sandbox")
}

fn versioned(conflicts: Conflicts) -> (MemoryStore, MemoryManifests) {
  let store = MemoryStore::new(MountCaps {
    conflicts,
    ..MountCaps::VERSIONED
  });
  let manifests = MemoryManifests::new("repo");
  let seed = agent(&store, &manifests);
  mkdir(&seed, "/src");
  write(&seed, "/src/config.txt", "v1");
  seed.commit().expect("seed commit");
  (store, manifests)
}

#[test]
fn commit_publishes_every_mount_in_one_manifest() {
  let host = tempfile::tempdir().expect("tempdir");
  let sandbox = Sandbox::builder()
    .mount("/usr", HostDir::open(host.path()).expect("host dir"))
    .mount("/work", MemoryStore::new(MountCaps::VERSIONED).open())
    .build()
    .expect("sandbox");
  write(&sandbox, "/notes.txt", "scratch");
  write(&sandbox, "/work/main.rs", "fn main() {}");

  let first = sandbox
    .checkpoint(vec![ProcessImage::root("memory-1".to_owned())])
    .expect("commit");
  assert_eq!(first.generation, 1);
  assert_eq!(first.image(1), Some("memory-1"));
  assert_eq!(first.fences, Vec::<String>::new());
  let paths: Vec<(&str, bool)> = first
    .mounts
    .iter()
    .map(|mount| (mount.path.as_str(), mount.version.is_some()))
    .collect();
  assert_eq!(paths, [("/", true), ("/usr", false), ("/work", true)]);

  let second = sandbox.commit().expect("second commit");
  assert_eq!(second.generation, 2);
  assert_eq!(second.version("/work"), first.version("/work"));
  assert_eq!(sandbox.head().expect("head"), Some(second));
}

#[test]
fn abort_discards_uncommitted_writes() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  write(&sandbox, "/kept.txt", "committed");
  sandbox.commit().expect("commit");

  write(&sandbox, "/kept.txt", "overwritten");
  write(&sandbox, "/dropped.txt", "never committed");
  sandbox.abort().expect("abort");

  assert_eq!(read(&sandbox, "/kept.txt").expect("kept"), "committed");
  assert_eq!(
    read(&sandbox, "/dropped.txt").expect_err("dropped").errno,
    Errno::Enoent
  );
}

#[test]
fn parallel_agents_writing_different_files_both_commit() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let left = agent(&store, &manifests);
  let right = agent(&store, &manifests);

  write(&left, "/src/left.txt", "L");
  mkdir(&left, "/src/left");
  write(&right, "/src/right.txt", "R");
  mkdir(&right, "/src/right");

  assert_eq!(left.commit().expect("left").generation, 2);
  assert_eq!(right.commit().expect("right").generation, 3);

  let merged = agent(&store, &manifests);
  assert_eq!(
    names(&merged, "/src"),
    ["config.txt", "left", "left.txt", "right", "right.txt"]
  );
  let Reply::Metadata(metadata) = merged
    .request(Request::Stat {
      path: "/src".into(),
      follow: true,
    })
    .expect("stat")
  else {
    panic!("expected metadata");
  };
  assert_eq!(metadata.nlink, 4);
  assert_eq!(names(&right, "/src"), names(&merged, "/src"));
}

#[test]
fn writing_the_same_file_conflicts_and_keeps_the_loser_staged() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let left = agent(&store, &manifests);
  let right = agent(&store, &manifests);

  write(&left, "/src/config.txt", "left");
  write(&right, "/src/config.txt", "right");
  left.commit().expect("left");

  let error = right.commit().expect_err("conflict");
  assert_eq!(error.errno, Errno::Estale);
  assert_eq!(read(&right, "/src/config.txt").expect("kept"), "right");
  assert_eq!(manifests.generations().len(), 2);

  right.abort().expect("abort");
  assert_eq!(read(&right, "/src/config.txt").expect("base"), "v1");
}

#[test]
fn stale_reads_conflict() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let writer = agent(&store, &manifests);
  let reader = agent(&store, &manifests);

  let config = read(&reader, "/src/config.txt").expect("read");
  write(&reader, "/src/derived.txt", &format!("built from {config}"));
  write(&writer, "/src/config.txt", "v2");
  writer.commit().expect("writer");

  assert_eq!(reader.commit().expect_err("stale").errno, Errno::Estale);
}

#[test]
fn creating_the_same_name_conflicts() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let left = agent(&store, &manifests);
  let right = agent(&store, &manifests);

  write(&left, "/src/new.txt", "left");
  write(&right, "/src/new.txt", "right");
  left.commit().expect("left");

  assert_eq!(right.commit().expect_err("conflict").errno, Errno::Estale);
}

#[test]
fn first_commit_wins_rejects_any_concurrent_commit() {
  let (store, manifests) = versioned(Conflicts::FirstCommitWins);
  let left = agent(&store, &manifests);
  let right = agent(&store, &manifests);

  write(&left, "/src/left.txt", "L");
  write(&right, "/src/right.txt", "R");
  left.commit().expect("left");

  assert_eq!(right.commit().expect_err("second").errno, Errno::Estale);
}

#[test]
fn rebased_commits_check_out_the_merged_tree() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let left = agent(&store, &manifests);
  let right = agent(&store, &manifests);

  write(&left, "/src/left.txt", "L");
  left.commit().expect("left");
  write(&right, "/src/right.txt", "R");
  let merged = right.commit().expect("right");

  assert_eq!(read(&right, "/src/left.txt").expect("left is visible"), "L");
  assert_ne!(merged.version("/"), Some(&Version::from("2")));
}

type Hook = Box<dyn FnOnce() + Send>;

/// A manifest log that runs a hook once, right after a commit has staged its
/// mounts. A guest's write at that moment lands after the commit captured the
/// files and before it makes them the base, a window a test can't otherwise
/// hit every time.
struct Midway {
  log: MemoryManifests,
  hook: Arc<Mutex<Option<Hook>>>,
  base_failure: bool,
  link_failure: bool,
  foreign_failure: bool,
}

impl Manifests for Midway {
  fn context(&self) -> String {
    self.log.context()
  }

  fn head(&self) -> Op<Option<pocket_sandbox::Manifest>> {
    self.log.head()
  }

  fn get(&self, generation: u64) -> Op<Option<pocket_sandbox::Manifest>> {
    self.log.get(generation)
  }

  fn swap(&self, previous: Option<u64>, next: pocket_sandbox::Manifest) -> Op<()> {
    let generation = next.generation;
    if self.foreign_failure {
      return Op::err(
        pocket_abi::TransactionOutcome::Linked {
          context: "other".into(),
          generation: 99,
          recovery: vec![pocket_abi::RecoveryIssue {
            action: pocket_abi::RecoveryAction::SyncGeneration,
            error: SysError::new(Errno::Estale, "another transaction failed"),
          }],
        }
        .into_error(Errno::Estale),
      );
    }
    let result = self.log.swap(previous, next).wait();
    if result.is_ok() && self.link_failure {
      return Op::err(
        pocket_abi::TransactionOutcome::Linked {
          context: self.context(),
          generation,
          recovery: vec![pocket_abi::RecoveryIssue {
            action: pocket_abi::RecoveryAction::SyncGeneration,
            error: SysError::new(Errno::Estale, "injected post-link ESTALE"),
          }],
        }
        .into_error(Errno::Estale),
      );
    }
    Op::Ready(result)
  }

  fn undelivered(&self) -> Op<Vec<(u64, OutboxEntry)>> {
    self.log.undelivered()
  }

  fn delivered(&self, generation: u64, sequence: u64) -> Op<()> {
    self.log.delivered(generation, sequence)
  }

  fn based_on(&self, generation: u64) -> Op<()> {
    if self.base_failure {
      return Op::err(SysError::io("injected base protection failure"));
    }
    self.log.based_on(generation)
  }

  fn staged(&self, versions: Vec<(String, Version)>) -> Op<()> {
    let hook = lock(&self.hook).take();
    if let Some(hook) = hook {
      // On a thread of its own, since the commit is blocking this one.
      std::thread::spawn(hook).join().expect("the hook");
    }
    self.log.staged(versions)
  }

  fn unstaged(&self) -> Op<()> {
    self.log.unstaged()
  }
}

/// A sandbox on `store` whose commits run the hook that `arm` sets.
fn midway(
  store: &MemoryStore,
  manifests: &MemoryManifests,
) -> (Sandbox, Arc<Mutex<Option<Hook>>>) {
  let hook = Arc::new(Mutex::new(None));
  let sandbox = Sandbox::builder()
    .root(store.open())
    .manifests(Midway {
      log: manifests.clone(),
      hook: Arc::clone(&hook),
      base_failure: false,
      link_failure: false,
      foreign_failure: false,
    })
    .build()
    .expect("sandbox");
  (sandbox, hook)
}

fn arm(hook: &Mutex<Option<Hook>>, run: impl FnOnce() + Send + 'static) {
  *hook.lock().expect("hook") = Some(Box::new(run));
}

#[test]
fn guest_writes_between_staging_and_the_new_base_survive_the_commit() {
  for conflicts in [
    Conflicts::ValidateReads,
    Conflicts::LastWriterWins,
    Conflicts::FirstCommitWins,
  ] {
    let (store, manifests) = versioned(conflicts);
    let (sandbox, hook) = midway(&store, &manifests);
    write(&sandbox, "/src/staged.txt", "staged");

    // The guest writes after the commit staged its files.
    let guest = sandbox.clone();
    arm(&hook, move || {
      write(&guest, "/src/late.txt", "late");
      write(&guest, "/src/config.txt", "edited");
      mkdir(&guest, "/src/late-dir");
    });
    let first = sandbox.commit().expect("first commit");

    assert_eq!(read(&sandbox, "/src/late.txt").expect("late"), "late");
    assert_eq!(read(&sandbox, "/src/config.txt").expect("edited"), "edited");
    assert_eq!(read(&sandbox, "/src/staged.txt").expect("staged"), "staged");
    assert!(names(&sandbox, "/src").contains(&"late-dir".to_owned()));

    // The first commit holds what was staged, and not what came after.
    let view = agent(&store, &manifests);
    assert_eq!(view.head().expect("head"), Some(first));
    assert_eq!(read(&view, "/src/staged.txt").expect("staged"), "staged");
    assert_eq!(read(&view, "/src/config.txt").expect("old"), "v1");
    assert_eq!(
      read(&view, "/src/late.txt").expect_err("not yet").errno,
      Errno::Enoent
    );

    // The next one does.
    sandbox.commit().expect("second commit");
    let view = agent(&store, &manifests);
    assert_eq!(read(&view, "/src/late.txt").expect("late"), "late");
    assert_eq!(read(&view, "/src/config.txt").expect("edited"), "edited");
    assert!(names(&view, "/src").contains(&"late-dir".to_owned()));
  }
}

#[test]
fn guest_writes_survive_a_commit_that_rebased_onto_another_sandbox() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let (right, hook) = midway(&store, &manifests);
  let left = agent(&store, &manifests);
  write(&right, "/src/right.txt", "R");

  // Another sandbox commits after this one staged, and then the guest writes,
  // so this commit rebases onto a head it didn't stage against and adopts a
  // tree that has both a merge and a write it never saw.
  let (guest, other) = (right.clone(), left.clone());
  arm(&hook, move || {
    write(&other, "/src/left.txt", "L");
    other.commit().expect("left");
    write(&guest, "/src/late.txt", "late");
  });
  let merged = right.commit().expect("right");
  assert_eq!(merged.generation, 3);

  for (path, text) in [
    ("/src/left.txt", "L"),
    ("/src/right.txt", "R"),
    ("/src/late.txt", "late"),
  ] {
    assert_eq!(read(&right, path).expect(path), text);
  }
  let view = agent(&store, &manifests);
  assert_eq!(read(&view, "/src/left.txt").expect("left"), "L");
  assert_eq!(read(&view, "/src/right.txt").expect("right"), "R");
  assert_eq!(
    read(&view, "/src/late.txt").expect_err("not yet").errno,
    Errno::Enoent
  );

  right.commit().expect("second commit");
  let view = agent(&store, &manifests);
  assert_eq!(read(&view, "/src/late.txt").expect("late"), "late");
  assert_eq!(read(&view, "/src/left.txt").expect("left"), "L");
}

#[test]
fn a_checkpoint_right_after_a_rebase_with_a_late_write_lands() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let (right, hook) = midway(&store, &manifests);
  let left = agent(&store, &manifests);
  write(&right, "/src/right.txt", "R");

  // The late write doesn't touch what the other sandbox changed, so the
  // working tree moves onto the merged generation with it on top.
  let (guest, other) = (right.clone(), left.clone());
  arm(&hook, move || {
    write(&other, "/src/left.txt", "L");
    other.commit().expect("left");
    write(&guest, "/src/late.txt", "late");
  });
  let merged = right.commit().expect("right");
  let checkpoint = right
    .checkpoint(image("heap"))
    .expect("a checkpoint on the merged generation");
  assert_eq!(checkpoint.generation, merged.generation + 1);
  let view = agent(&store, &manifests);
  for (path, text) in [
    ("/src/left.txt", "L"),
    ("/src/right.txt", "R"),
    ("/src/late.txt", "late"),
  ] {
    assert_eq!(read(&view, path).expect(path), text);
  }
}

#[test]
fn a_late_write_to_a_file_another_sandbox_committed_conflicts() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let (right, hook) = midway(&store, &manifests);
  let left = agent(&store, &manifests);
  write(&right, "/src/right.txt", "R");

  // Both write config.txt: the other sandbox commits it after this one
  // staged, and this one's guest writes it while the commit runs.
  let (guest, other) = (right.clone(), left.clone());
  arm(&hook, move || {
    write(&other, "/src/config.txt", "left");
    other.commit().expect("left");
    write(&guest, "/src/config.txt", "right");
  });
  right.commit().expect("right, rebased onto left");
  assert_eq!(read(&right, "/src/config.txt").expect("ours"), "right");

  // The working tree stays on what it staged, so a checkpoint, which never
  // rebases, refuses, and the next commit reports the conflict.
  let error = right
    .checkpoint(image("heap"))
    .expect_err("the files moved under it");
  assert_eq!(error.errno, Errno::Estale, "{error}");
  let error = right.commit().expect_err("both wrote config.txt");
  assert_eq!(error.errno, Errno::Estale, "{error}");
  let view = agent(&store, &manifests);
  assert_eq!(read(&view, "/src/config.txt").expect("theirs"), "left");

  // An abort goes back to what the last commit recorded, merge and all.
  right.abort().expect("abort");
  assert_eq!(read(&right, "/src/config.txt").expect("theirs"), "left");
  assert_eq!(read(&right, "/src/right.txt").expect("ours"), "R");
  write(&right, "/src/after.txt", "after");
  right.commit().expect("a commit from there");
}

fn image(name: &str) -> Vec<ProcessImage> {
  vec![ProcessImage::root(name.to_owned())]
}

#[test]
fn a_checkpoint_never_rebases_onto_files_its_program_didnt_see() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let left = agent(&store, &manifests);
  let right = agent(&store, &manifests);

  write(&left, "/src/left.txt", "L");
  let head = left.commit().expect("left");
  write(&right, "/src/right.txt", "R");
  let error = right
    .checkpoint(image("heap"))
    .expect_err("moved underneath");
  assert_eq!(error.errno, Errno::Estale);
  assert!(error.message.contains("can't rebase"), "{error}");
  assert_eq!(right.head().expect("head"), Some(head));

  // The same change as files alone rebases as before.
  let merged = right.commit().expect("files rebase");
  assert_eq!(merged.generation, 3);
  assert_eq!(read(&right, "/src/left.txt").expect("left is visible"), "L");
}

#[test]
fn a_checkpoint_refuses_a_mount_it_left_alone_when_it_moved() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let left = agent(&store, &manifests);
  let right = agent(&store, &manifests);

  // The checkpoint changes nothing itself, but its program saw the old files.
  write(&left, "/src/left.txt", "L");
  left.commit().expect("left");
  let error = right
    .checkpoint(image("heap"))
    .expect_err("moved underneath");
  assert_eq!(error.errno, Errno::Estale);
}

#[test]
fn a_checkpoint_commits_when_only_the_generation_moved() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let left = agent(&store, &manifests);
  let right = agent(&store, &manifests);

  // A commit that changes no files moves the head but not the mount.
  left.commit().expect("left");
  write(&right, "/src/right.txt", "R");
  let checkpoint = right.checkpoint(image("heap")).expect("checkpoint");
  assert_eq!(checkpoint.generation, 3);
  assert_eq!(checkpoint.image(1), Some("heap"));
}

#[test]
fn descriptors_keep_working_across_commit() {
  let mut sandbox = Sandbox::builder().build().expect("sandbox");
  let fd = sandbox
    .root()
    .block(Request::Open {
      path: "/log.txt".into(),
      flags: OpenFlags {
        read: true,
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
    })
    .expect("open")
    .fd()
    .expect("fd");
  let append = |sandbox: &mut Sandbox, text: &str| {
    sandbox
      .root()
      .block(Request::Write {
        fd,
        offset: None,
        data: text.as_bytes().to_vec(),
      })
      .expect("write");
  };

  append(&mut sandbox, "hello");
  sandbox.commit().expect("commit");
  append(&mut sandbox, " world");

  let bytes = sandbox
    .root()
    .block(Request::Read {
      fd,
      offset: Some(0),
      len: 64,
    })
    .expect("read");
  assert_eq!(bytes.bytes().expect("bytes"), b"hello world");
}

#[test]
fn open_unlinked_files_survive_commit_but_are_never_published() {
  let store = MemoryStore::default();
  let manifests = MemoryManifests::new("orphans");
  let sandbox = agent(&store, &manifests);
  let fd = sandbox
    .root()
    .block(Request::Open {
      path: "/scratch.tmp".into(),
      flags: OpenFlags {
        read: true,
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o600,
    })
    .expect("open")
    .fd()
    .expect("fd");
  sandbox
    .root()
    .block(Request::Write {
      fd,
      offset: None,
      data: b"temporary".to_vec(),
    })
    .expect("write");
  sandbox
    .root()
    .block(Request::Remove {
      path: "/scratch.tmp".into(),
      kind: pocket_abi::RemoveKind::File,
    })
    .expect("unlink");

  sandbox.commit().expect("commit");
  let bytes = sandbox
    .root()
    .block(Request::Read {
      fd,
      offset: Some(0),
      len: 64,
    })
    .expect("read after commit");
  assert_eq!(bytes.bytes().expect("bytes"), b"temporary");

  let restored = agent(&store, &manifests);
  assert_eq!(names(&restored, "/"), Vec::<String>::new());
}

#[test]
fn checkpoint_refuses_while_calls_are_pending_but_commit_does_not() {
  struct Never;

  impl Network for Never {
    fn fetch(
      &self,
      _request: VmBuffer<FetchRequest>,
      _budget: Budget,
    ) -> Op<VmBuffer<FetchResponse>> {
      Op::later(std::future::pending::<SysResult<VmBuffer<FetchResponse>>>())
    }
  }

  let sandbox = Sandbox::builder().network(Never).build().expect("sandbox");
  let pending = sandbox.root().submit(
    1,
    Request::Fetch {
      method: "GET".to_owned(),
      url: "https://example.com".to_owned(),
      headers: Vec::new(),
      body: pocket_abi::Body::Empty,
      response: pocket_abi::ResponseMode::Buffered,
      effect: None,
    },
  );
  assert!(pending.is_none());

  sandbox.commit().expect("a files-only commit");
  let images = vec![ProcessImage::root("heap")];
  assert_eq!(
    sandbox.checkpoint(images).expect_err("busy").errno,
    Errno::Ebusy
  );
}

#[derive(Default, Clone)]
struct Tickets {
  published: Arc<Mutex<Vec<(String, String)>>>,
  failures: Arc<Mutex<u32>>,
}

impl Host for Tickets {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new("tickets.create", [Effect::Staged])]
  }

  fn call(
    &self,
    _caller: &Caller,
    _name: &str,
    _arguments: VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    Op::ok(json!({ "id": "pending" }))
  }

  fn publish(&self, entry: &OutboxEntry, key: &str) -> Op<()> {
    let mut failures = self.failures.lock().expect("lock");
    if *failures > 0 {
      *failures -= 1;
      return Op::err(SysError::io("ticket service is down"));
    }
    self
      .published
      .lock()
      .expect("lock")
      .push((entry.tool.clone(), key.to_owned()));
    Op::ok(())
  }
}

fn open_ticket(sandbox: &Sandbox, title: &str) {
  sandbox
    .request(Request::Call {
      name: "tickets.create".to_owned(),
      arguments: json!({ "title": title }).into(),
      effect: None,
    })
    .expect("staged call");
}

#[test]
fn a_call_whose_arguments_nest_too_deep_is_refused_before_anything_records_it() {
  let manifests = MemoryManifests::new("deep");
  let sandbox = Sandbox::builder()
    .manifests(manifests)
    .host(Tickets::default())
    .build()
    .expect("sandbox");
  let call = |depth: usize| Request::Call {
    name: "tickets.create".to_owned(),
    arguments: (0..depth)
      .fold(json!(null), |value, _| json!([value]))
      .into(),
    effect: None,
  };
  let limit = pocket_abi::buffers::MAX_NESTING;
  sandbox.request(call(limit)).expect("deep enough");
  let error = sandbox.request(call(limit + 1)).expect_err("too deep");
  assert_eq!(error.errno, Errno::Einval, "{error}");
  let mut root = sandbox.root();
  let error = root
    .submit(1, call(limit + 1))
    .expect("answered at once")
    .expect_err("too deep");
  assert_eq!(error.errno, Errno::Einval, "{error}");
  let manifest = sandbox.commit().expect("commit");
  assert_eq!(manifest.outbox.len(), 1);
}

struct Pager;

impl Host for Pager {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new(
      "pager.page",
      [Effect::Immediate { idempotent: false }, Effect::Staged],
    )]
  }

  fn call(
    &self,
    _caller: &Caller,
    _name: &str,
    _arguments: VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    Op::ok(json!({ "paged": true }))
  }
}

fn page(sandbox: &Sandbox, effect: Option<Effect>) {
  sandbox
    .request(Request::Call {
      name: "pager.page".to_owned(),
      arguments: json!({}).into(),
      effect,
    })
    .expect("page");
}

#[test]
fn a_manifest_carries_the_immediate_effects_admitted_before_it() {
  let sandbox = Sandbox::builder()
    .host(Pager)
    .manifests(MemoryManifests::new("pager"))
    .build()
    .expect("sandbox");
  assert_eq!(sandbox.commit().expect("commit").effects, []);

  page(&sandbox, None);
  page(&sandbox, Some(Effect::Staged));
  write(&sandbox, "/notes.txt", "staged");
  let immediate = sandbox.unrecorded();
  assert_eq!(immediate.len(), 1);
  assert_eq!(immediate[0].name, "call");
  assert_eq!(immediate[0].effect, Effect::Immediate { idempotent: false });

  // An abort can't take the page back, so the next generation records it.
  sandbox.abort().expect("abort");
  assert_eq!(sandbox.unrecorded(), immediate);
  let manifest = sandbox.commit().expect("commit");
  assert_eq!(manifest.effects, immediate);
  assert_eq!(sandbox.unrecorded(), []);
  assert_eq!(sandbox.commit().expect("commit").effects, []);

  let mut stored = serde_json::to_value(&manifest).expect("serialize");
  let read: pocket_sandbox::Manifest =
    serde_json::from_value(stored.clone()).expect("deserialize");
  assert_eq!(read, manifest);
  stored.as_object_mut().expect("an object").remove("effects");
  // A manifest without the list is corrupt, not one with no effects.
  let error = serde_json::from_value::<pocket_sandbox::Manifest>(stored)
    .expect_err("a manifest without effects");
  assert!(error.to_string().contains("effects"), "{error}");
}

#[test]
fn failed_deliveries_are_retried_without_rewriting_the_commit() {
  let tickets = Tickets::default();
  *tickets.failures.lock().expect("lock") = 1;
  let sandbox = Sandbox::builder()
    .host(tickets.clone())
    .build()
    .expect("sandbox");
  open_ticket(&sandbox, "flaky");
  let manifest = sandbox.commit().expect("commit");

  let first = sandbox.deliver().expect("first");
  assert_eq!(
    first[0].result.as_ref().expect_err("down").errno,
    Errno::Eio
  );
  let second = sandbox.deliver().expect("second");
  assert_eq!(second[0].result, Ok(()));
  assert_eq!(second[0].key, first[0].key);
  assert_eq!(sandbox.head().expect("head"), Some(manifest));
}

#[test]
fn receipt_only_hosts_retain_entries_until_a_publisher_delivers_them() {
  struct Receipts;

  impl Host for Receipts {
    fn tools(&self) -> Vec<ToolDescriptor> {
      Tickets::default().tools()
    }

    fn call(
      &self,
      caller: &Caller,
      name: &str,
      arguments: VmBuffer<pocket_abi::Json>,
      effect: Effect,
    ) -> Op<Value> {
      Tickets::default().call(caller, name, arguments, effect)
    }
  }

  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("receipt-only");
  let sandbox = Sandbox::builder()
    .root(store.open())
    .manifests(manifests.clone())
    .host(Receipts)
    .build()
    .expect("sandbox");
  open_ticket(&sandbox, "waiting for a publisher");
  let manifest = sandbox.commit().expect("commit");
  assert_eq!(manifest.outbox.len(), 1);
  assert_eq!(manifest.outbox[0].receipt, json!({ "id": "pending" }));

  let first = sandbox.deliver().expect("first attempt");
  let second = sandbox.deliver().expect("second attempt");
  assert_eq!(first.len(), 1);
  assert_eq!(
    first[0].result.as_ref().expect_err("no publisher").errno,
    Errno::Enosys
  );
  assert_eq!(second, first);
  assert_eq!(sandbox.head().expect("head"), Some(manifest.clone()));
  drop(sandbox);

  let tickets = Tickets::default();
  let reopened = Sandbox::builder()
    .root(store.open())
    .manifests(manifests)
    .host(tickets.clone())
    .build()
    .expect("reopen with a publisher");
  let delivered = reopened.deliver().expect("publish");
  assert_eq!(delivered.len(), 1);
  assert_eq!(delivered[0].key, first[0].key);
  assert_eq!(delivered[0].result, Ok(()));
  assert_eq!(
    *tickets.published.lock().expect("lock"),
    [("tickets.create".to_owned(), first[0].key.clone())]
  );
  assert_eq!(reopened.deliver().expect("already delivered"), []);
  assert_eq!(reopened.head().expect("head"), Some(manifest));
}

#[test]
fn staged_fetches_are_sent_after_commit_with_an_idempotency_key() {
  #[derive(Default, Clone)]
  struct Deferred {
    sent: Arc<Mutex<Vec<FetchRequest>>>,
  }

  impl Network for Deferred {
    fn classify(
      &self,
      _request: &FetchRequest,
      _requested: Option<Effect>,
    ) -> SysResult<Effect> {
      Ok(Effect::Staged)
    }

    fn fetch(
      &self,
      request: VmBuffer<FetchRequest>,
      _budget: Budget,
    ) -> Op<VmBuffer<FetchResponse>> {
      self.sent.lock().expect("lock").push(request.uncharged());
      Op::ok(FetchResponse::unbudgeted(201, Vec::new(), Vec::new()))
    }
  }

  let network = Deferred::default();
  let sandbox = Sandbox::builder()
    .network(network.clone())
    .manifests(MemoryManifests::new("hooks"))
    .build()
    .expect("sandbox");
  let reply = sandbox
    .request(Request::Fetch {
      method: "POST".to_owned(),
      url: "https://hooks.example.com/deploy".to_owned(),
      headers: vec![("content-type".to_owned(), "application/json".to_owned())],
      body: pocket_abi::Body::Bytes(b"{}".to_vec()),
      response: pocket_abi::ResponseMode::Buffered,
      effect: None,
    })
    .expect("staged fetch");
  assert!(matches!(reply, Reply::Response { status: 202, .. }));
  assert!(network.sent.lock().expect("lock").is_empty());

  sandbox.commit().expect("commit");
  sandbox.deliver().expect("deliver");

  let sent = network.sent.lock().expect("lock");
  assert_eq!(sent.len(), 1);
  assert_eq!(sent[0].body, b"{}");
  assert!(
    sent[0]
      .headers
      .iter()
      .any(|(name, value)| name == "idempotency-key"
        && value.starts_with("hooks:")
        && value.ends_with(":1:1"))
  );
}

#[test]
fn forks_share_files_and_promotion_is_first_commit_wins() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let parent = MemoryManifests::new("parent");
  let tickets = Tickets::default();
  let base = Sandbox::builder()
    .root(store.open())
    .host(tickets.clone())
    .manifests(parent.clone())
    .build()
    .expect("base");
  write(&base, "/shared.txt", "base");
  open_ticket(&base, "parent work");
  base.commit().expect("base commit");

  let first = parent.fork("first");
  let second = parent.fork("second");
  let child = agent(&store, &first);
  let sibling = agent(&store, &second);
  assert_eq!(read(&child, "/shared.txt").expect("inherited"), "base");
  assert_eq!(child.deliver().expect("nothing inherited"), []);

  write(&child, "/shared.txt", "child");
  child.commit().expect("child commit");
  write(&sibling, "/shared.txt", "sibling");
  sibling.commit().expect("sibling commit");

  let promoted = parent.promote(&first).expect("promote").manifest;
  assert_eq!(promoted.generation, 2);
  assert_eq!(
    parent.promote(&second).expect_err("sibling").errno,
    Errno::Estale
  );
  assert_eq!(
    read(&agent(&store, &parent), "/shared.txt").expect("promoted"),
    "child"
  );
  assert_eq!(parent.context(), "parent");
}

#[test]
fn a_fork_remembers_its_parent_and_only_it_takes_the_promotion() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let parent = MemoryManifests::new("parent");
  let base = agent(&store, &parent);
  write(&base, "/shared.txt", "base");
  base.commit().expect("base commit");
  assert_eq!(parent.parent(), None);

  let child = parent.fork("child");
  assert_eq!(child.parent().as_deref(), Some("parent"));
  assert_eq!(child.origin(), Some(1));
  let grandchild = child.fork("grandchild");
  assert_eq!(grandchild.parent().as_deref(), Some("child"));

  let worker = agent(&store, &child);
  write(&worker, "/shared.txt", "child");
  worker.commit().expect("child commit");

  // Neither a stranger nor a grandparent can take the child's work.
  let stranger = MemoryManifests::new("stranger");
  assert_eq!(
    stranger.promote(&child).expect_err("stranger").errno,
    Errno::Einval
  );
  assert_eq!(
    parent.promote(&grandchild).expect_err("grandchild").errno,
    Errno::Einval
  );
  // Nor does promotion run backwards, from parent into child.
  assert_eq!(
    child.promote(&parent).expect_err("parent into child").errno,
    Errno::Einval
  );
  assert_eq!(parent.generations().len(), 1);

  assert_eq!(
    parent.promote(&child).expect("promote").manifest.generation,
    2
  );
}

#[test]
fn pruning_a_log_in_memory_keeps_what_is_pinned() {
  let log = MemoryManifests::new("pruned");
  let mut forks = Vec::new();
  for generation in 1..=8_u64 {
    let outbox = if generation == 2 {
      vec![OutboxEntry {
        sequence: 1,
        tool: "tickets.open".to_owned(),
        arguments: json!({}).into(),
        receipt: Value::Null.into(),
        key: None,
      }]
    } else {
      Vec::new()
    };
    let manifest = pocket_sandbox::Manifest {
      format: pocket_sandbox::Manifest::FORMAT,
      generation,
      outbox,
      effects: vec![pocket_sandbox::EffectRecord {
        opcode: 0,
        name: format!("e{generation}").into(),
        effect: Effect::Immediate { idempotent: false },
        tool: None,
        arguments: None,
        count: 1,
      }],
      ..pocket_sandbox::Manifest::default()
    };
    let previous = generation.checked_sub(1).filter(|previous| *previous > 0);
    log.swap(previous, manifest).wait().expect("commit");
    if generation == 4 {
      forks.push(log.fork("kept-fork"));
      forks.push(log.fork("dropped-fork"));
    }
  }
  log.keep("milestone", 3).expect("keep");
  assert_eq!(
    log.keep("missing", 9).expect_err("no generation").errno,
    Errno::Enoent
  );
  let generations = |log: &MemoryManifests| -> Vec<(u64, usize)> {
    log
      .generations()
      .iter()
      .map(|manifest| (manifest.generation, manifest.effects.len()))
      .collect()
  };

  // 2 waits on delivery, 3 has a handle, 4 has forks, and 7 and 8 are the
  // window. 1, 5 and 6 go, their effects to 2 and 7.
  let retention = pocket_sandbox::Retention::last(2);
  assert_eq!(log.prune(retention), [1, 5, 6]);
  assert_eq!(generations(&log), [(2, 2), (3, 1), (4, 1), (7, 3), (8, 1)]);

  // A fork that's deleted, or gone, no longer keeps 4; one alive does.
  forks.pop().expect("fork").delete();
  assert_eq!(log.prune(retention), Vec::<u64>::new());
  drop(forks);
  log.delivered(2, 1).wait().expect("delivered");
  log.release("milestone").expect("release");
  assert_eq!(log.handles().len(), 0);
  assert_eq!(log.prune(retention), [2, 3, 4]);
  assert_eq!(generations(&log), [(7, 7), (8, 1)]);
  assert_eq!(log.prune(pocket_sandbox::Retention::ALL), Vec::<u64>::new());
}

fn with_scratch(store: &MemoryStore, manifests: &MemoryManifests) -> Sandbox {
  Sandbox::builder()
    .root(store.open())
    .mount("/scratch", Memory::transient())
    .manifests(manifests.clone())
    .build()
    .expect("sandbox")
}

#[test]
fn transient_scratch_outlives_commits_but_no_checkpoint_contains_it() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("scratch");
  let sandbox = with_scratch(&store, &manifests);
  write(&sandbox, "/kept.txt", "workspace");
  write(&sandbox, "/scratch/notes.txt", "thinking");

  assert_eq!(sandbox.unrecorded(), []);
  assert!(!sandbox.interrupted());
  let manifest = sandbox.commit().expect("commit");
  assert_eq!(manifest.version("/scratch"), None);
  assert!(manifest.version("/").is_some());
  assert_eq!(
    read(&sandbox, "/scratch/notes.txt").expect("still there"),
    "thinking"
  );

  let restored = with_scratch(&store, &manifests);
  assert_eq!(read(&restored, "/kept.txt").expect("kept"), "workspace");
  assert_eq!(names(&restored, "/scratch"), Vec::<String>::new());
}

#[test]
fn abort_returns_transient_scratch_to_the_last_commit() {
  let sandbox = with_scratch(&MemoryStore::default(), &MemoryManifests::default());
  write(&sandbox, "/scratch/before.txt", "committed");
  sandbox.commit().expect("commit");
  write(&sandbox, "/scratch/before.txt", "changed");
  write(&sandbox, "/scratch/after.txt", "dropped");

  sandbox.abort().expect("abort");
  assert_eq!(
    read(&sandbox, "/scratch/before.txt").expect("before"),
    "committed"
  );
  assert_eq!(names(&sandbox, "/scratch"), ["before.txt"]);
}

#[test]
fn forks_start_with_empty_transient_scratch() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let parent = MemoryManifests::new("parent");
  let base = with_scratch(&store, &parent);
  write(&base, "/shared.txt", "base");
  write(&base, "/scratch/private.txt", "parent only");
  base.commit().expect("commit");

  let child = with_scratch(&store, &parent.fork("child"));
  assert_eq!(read(&child, "/shared.txt").expect("inherited"), "base");
  assert_eq!(
    read(&child, "/scratch/private.txt")
      .expect_err("not inherited")
      .errno,
    Errno::Enoent
  );
}

#[test]
fn a_draft_refuses_files_that_moved_under_it_and_makes_no_generation() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let left = agent(&store, &manifests);
  let right = agent(&store, &manifests);
  write(&left, "/src/left.txt", "L");
  let head = left.commit().expect("left");

  write(&right, "/src/right.txt", "R");
  let error = right.draft(image("heap")).expect_err("moved underneath");
  assert_eq!(error.errno, Errno::Estale);
  assert!(error.message.contains("a draft can't rebase"), "{error}");
  assert_eq!(right.drafted().expect("slot"), None);

  let fresh = agent(&store, &manifests);
  write(&fresh, "/src/fresh.txt", "F");
  let draft = fresh.draft(image("heap")).expect("draft");
  assert_eq!(draft.base, Some(head.generation));
  assert_eq!(draft.image(1), Some("heap"));
  assert_eq!(manifests.generations().len(), 2, "no generation was made");
  assert_eq!(fresh.drafted().expect("slot"), Some(draft.clone()));
  assert_eq!(
    block_on_draft(&manifests),
    Some(draft),
    "the in-memory log keeps the slot"
  );
  // The sandbox carries on: its files are still uncommitted, and a commit
  // takes them in and supersedes the draft.
  assert_eq!(read(&fresh, "/src/fresh.txt").expect("fresh"), "F");
  fresh.commit().expect("commit");
  assert_eq!(fresh.drafted().expect("slot"), None);
}

fn block_on_draft(manifests: &MemoryManifests) -> Option<pocket_sandbox::Draft> {
  manifests.draft().wait().expect("draft")
}

#[test]
fn an_in_memory_draft_swaps_in_and_its_files_commit() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let before = agent(&store, &manifests);
  write(&before, "/src/draft.txt", "drafted");
  write(&before, "/src/config.txt", "v2");
  let draft = before.draft(image("heap")).expect("draft");
  drop(before);

  let after = agent(&store, &manifests);
  assert_eq!(read(&after, "/src/config.txt").expect("head"), "v1");
  after.swap_in(&draft).expect("swap in");
  after.resume(&draft, None).expect("resume");
  assert_eq!(after.drafted().expect("slot"), None);
  assert_eq!(read(&after, "/src/draft.txt").expect("draft"), "drafted");
  assert_eq!(read(&after, "/src/config.txt").expect("draft"), "v2");

  let manifest = after.commit().expect("commit");
  assert_eq!(manifest.generation, 2);
  let check = agent(&store, &manifests);
  assert_eq!(
    read(&check, "/src/draft.txt").expect("committed"),
    "drafted"
  );
  assert_eq!(read(&check, "/src/config.txt").expect("committed"), "v2");
}

#[test]
fn an_in_memory_prune_keeps_a_drafts_base() {
  let (store, manifests) = versioned(Conflicts::ValidateReads);
  let sandbox = agent(&store, &manifests);
  let draft = sandbox.draft(image("heap")).expect("draft");
  assert_eq!(draft.base, Some(1));
  sandbox.commit().expect("commit");
  sandbox.commit().expect("commit");
  // The commits superseded it; put it back to see what it pins.
  manifests.save_draft(draft).wait().expect("save");
  assert_eq!(manifests.prune(pocket_sandbox::Retention::last(1)), vec![2]);
}

#[test]
fn promoting_a_fork_delivers_its_outbox_once_from_the_parent() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let parent = MemoryManifests::new("parent");
  let tickets = Tickets::default();
  let build = |log: &MemoryManifests| {
    Sandbox::builder()
      .root(store.open())
      .host(tickets.clone())
      .manifests(log.clone())
      .build()
      .expect("sandbox")
  };
  let base = build(&parent);
  write(&base, "/shared.txt", "base");
  base.commit().expect("base commit");

  let fork = parent.fork("try");
  let child = build(&fork);
  open_ticket(&child, "sent early");
  child.commit().expect("child commit");
  assert_eq!(child.deliver().expect("deliver").len(), 1);
  open_ticket(&child, "still queued");
  write(&child, "/shared.txt", "child");
  child.commit().expect("child commit");

  let promoted = parent.promote(&fork).expect("promote").manifest;
  assert_eq!(promoted.generation, 2);
  assert_eq!(promoted.outbox.len(), 1, "only what the child hadn't sent");
  assert_eq!(
    promoted.outbox[0].arguments,
    json!({ "title": "still queued" })
  );
  assert_eq!(promoted.outbox[0].sequence, 1);
  assert_eq!(child.deliver().expect("nothing left"), []);

  let promoted_parent = build(&parent);
  let delivered = promoted_parent.deliver().expect("deliver");
  assert_eq!(delivered.len(), 1);
  assert_eq!(delivered[0].result, Ok(()));
  // It keeps the key the child would have sent it under.
  assert!(
    delivered[0].key.starts_with("try:") && delivered[0].key.ends_with(":3:2"),
    "{}",
    delivered[0].key
  );
  assert_eq!(promoted_parent.deliver().expect("again"), []);
  assert_eq!(child.deliver().expect("still nothing"), []);

  let published = tickets.published.lock().expect("lock");
  assert_eq!(published.len(), 2, "each entry went out once");
  assert_ne!(published[0].1, published[1].1);
}

#[test]
fn machines_with_the_same_context_name_never_share_a_delivery_key() {
  let tickets = Tickets::default();
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let key = |manifests: MemoryManifests| {
    let sandbox = Sandbox::builder()
      .root(store.open())
      .host(tickets.clone())
      .manifests(manifests)
      .build()
      .expect("sandbox");
    open_ticket(&sandbox, "same");
    sandbox.commit().expect("commit");
    let delivered = sandbox.deliver().expect("deliver");
    assert_eq!(delivered.len(), 1);
    delivered[0].key.clone()
  };
  let first = key(MemoryManifests::new("vm"));
  let second = key(MemoryManifests::new("vm"));
  assert_ne!(first, second);
  for key in [&first, &second] {
    assert!(key.starts_with("vm:") && key.ends_with(":1:1"), "{key}");
  }

  // A fork of the same name from the same generation is a new log too.
  let parent = MemoryManifests::new("parent");
  let seed = Sandbox::builder()
    .root(store.open())
    .manifests(parent.clone())
    .build()
    .expect("sandbox");
  seed.commit().expect("commit");
  let again = key(parent.fork("worker"));
  assert_ne!(again, key(parent.fork("worker")));

  // The same log repeats its key, which a retry needs.
  let manifests = MemoryManifests::new("vm");
  assert_eq!(
    manifests.incarnation().wait(),
    manifests.clone().incarnation().wait(),
  );
}

fn stage_fetch(sandbox: &Sandbox) {
  let reply = sandbox
    .request(Request::Fetch {
      method: "POST".to_owned(),
      url: "https://hooks.example.com/deploy".to_owned(),
      headers: Vec::new(),
      body: pocket_abi::Body::Bytes(b"{}".to_vec()),
      response: pocket_abi::ResponseMode::Buffered,
      effect: None,
    })
    .expect("staged fetch");
  assert!(matches!(reply, Reply::Response { status: 202, .. }));
}

/// A network that stages every fetch and answers each delivery with the
/// status in `answer`.
#[derive(Clone)]
struct Answers {
  answer: Arc<Mutex<u16>>,
}

impl Network for Answers {
  fn classify(
    &self,
    _request: &FetchRequest,
    _requested: Option<Effect>,
  ) -> SysResult<Effect> {
    Ok(Effect::Staged)
  }

  fn fetch(
    &self,
    _request: VmBuffer<FetchRequest>,
    _budget: Budget,
  ) -> Op<VmBuffer<FetchResponse>> {
    Op::ok(FetchResponse::unbudgeted(
      *self.answer.lock().expect("lock"),
      Vec::new(),
      Vec::new(),
    ))
  }
}

#[test]
fn a_staged_fetch_is_retried_unless_the_receiver_refuses_the_request() {
  let delivery = |status: u16| {
    let answer = Arc::new(Mutex::new(status));
    let sandbox = Sandbox::builder()
      .network(Answers {
        answer: answer.clone(),
      })
      .manifests(MemoryManifests::new("hooks"))
      .build()
      .expect("sandbox");
    stage_fetch(&sandbox);
    sandbox.commit().expect("commit");
    let first = sandbox.deliver().expect("deliver").remove(0).result;
    *answer.lock().expect("lock") = 200;
    let second = sandbox.deliver().expect("deliver again");
    (first, second.len())
  };

  for status in [200, 202, 204, 301, 304] {
    assert_eq!(delivery(status), (Ok(()), 0), "{status} is delivered");
  }
  // A 401 or 403 can be the credential the host adds, and a 409 the same
  // idempotency key still in progress: neither says the request is wrong.
  for status in [401, 403, 408, 409, 425, 429, 500, 502, 503, 504] {
    let (first, retried) = delivery(status);
    assert_eq!(first.expect_err("failed").errno, Errno::Eio, "{status}");
    assert_eq!(retried, 1, "{status} is sent again");
  }
  for status in [400, 404, 405, 410, 422, 451] {
    let (first, retried) = delivery(status);
    assert_eq!(
      first.expect_err("rejected").errno,
      Errno::Einval,
      "{status}"
    );
    assert_eq!(retried, 0, "{status} is never sent again");
  }
}

#[test]
fn an_entry_a_fork_tried_to_deliver_keeps_its_key_once_promoted() {
  let answer = Arc::new(Mutex::new(503));
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let build = |log: &MemoryManifests| {
    Sandbox::builder()
      .root(store.open())
      .network(Answers {
        answer: answer.clone(),
      })
      .manifests(log.clone())
      .build()
      .expect("sandbox")
  };
  let parent = MemoryManifests::new("parent");
  build(&parent).commit().expect("base commit");
  let fork = parent.fork("try");
  let child = build(&fork);
  stage_fetch(&child);
  child.commit().expect("child commit");
  // The child sends it, and doesn't hear back: it may have taken effect.
  let tried = child.deliver().expect("deliver").remove(0);
  assert!(tried.result.is_err());

  let promoted = parent.promote(&fork).expect("promote");
  assert_eq!(promoted.recovery, Vec::<pocket_abi::RecoveryIssue>::new());
  assert_eq!(
    promoted.manifest.outbox[0].key.as_deref(),
    Some(tried.key.as_str())
  );
  *answer.lock().expect("lock") = 200;
  let delivered = build(&parent).deliver().expect("deliver");
  assert_eq!(delivered.len(), 1);
  assert_eq!(delivered[0].result, Ok(()));
  assert_eq!(delivered[0].key, tried.key, "the retry repeats the key");

  // Carried on again, by a promotion of the parent, it still keeps it.
  let grandparent = MemoryManifests::new("grandparent");
  build(&grandparent).commit().expect("base commit");
  let middle = grandparent.fork("middle");
  let leaf = middle.fork("leaf");
  let leaf_sandbox = build(&leaf);
  stage_fetch(&leaf_sandbox);
  leaf_sandbox.commit().expect("leaf commit");
  let key = |log: &MemoryManifests| {
    let entries = log.undelivered().wait().expect("log");
    entries[0].1.key.clone()
  };
  middle.promote(&leaf).expect("into the middle");
  let first = key(&middle);
  assert!(first.as_deref().is_some_and(|key| key.starts_with("leaf:")));
  grandparent.promote(&middle).expect("into the top");
  assert_eq!(key(&grandparent), first);
}

#[test]
fn a_rejected_entry_stops_being_undelivered_but_a_failed_one_stays() {
  let manifests = MemoryManifests::new("hooks");
  let sandbox = Sandbox::builder()
    .host(Tickets::default())
    .manifests(manifests.clone())
    .build()
    .expect("sandbox");
  open_ticket(&sandbox, "one");
  open_ticket(&sandbox, "two");
  sandbox.commit().expect("commit");
  let undelivered = || manifests.undelivered().wait().expect("log");
  assert_eq!(undelivered().len(), 2);
  manifests.rejected(1, 1).wait().expect("reject");
  let left = undelivered();
  assert_eq!(left.len(), 1);
  assert_eq!(left[0].1.sequence, 2);
}

#[test]
fn a_draft_superseded_by_another_sandboxs_commit_hands_over_its_effects() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("pager");
  let build = || {
    Sandbox::builder()
      .root(store.open())
      .host(Pager)
      .manifests(manifests.clone())
      .build()
      .expect("sandbox")
  };
  build().commit().expect("first generation");

  // The sandbox that took the draft is gone, and so is its record of the page.
  let before = build();
  page(&before, None);
  before.draft(image("heap")).expect("draft");
  drop(before);
  let other = build();
  assert_eq!(other.unrecorded(), []);
  let manifest = other.commit().expect("another sandbox commits");
  assert_eq!(manifest.generation, 2);
  assert_eq!(manifest.effects.len(), 1, "the page is in a generation");
  assert_eq!(other.drafted().expect("slot"), None);
  assert_eq!(build().commit().expect("next").effects, []);

  // A sandbox that carried on after its draft records its own effects once.
  let carried_on = build();
  page(&carried_on, None);
  carried_on.draft(image("heap")).expect("draft");
  page(&carried_on, None);
  assert_eq!(carried_on.commit().expect("commit").effects.len(), 2);

  // A sandbox that swapped the draft in does too.
  let before = build();
  page(&before, None);
  let draft = before.draft(image("heap")).expect("draft");
  drop(before);
  let after = build();
  after.swap_in(&draft).expect("swap in");
  assert_eq!(after.commit().expect("commit").effects.len(), 1);

  // A host-built generation takes them in as well.
  let before = build();
  page(&before, None);
  before.draft(image("heap")).expect("draft");
  drop(before);
  let host = build();
  let head = host.head().expect("head").expect("a head");
  let appended = host
    .append_generation(
      Some(head.generation),
      pocket_sandbox::Manifest {
        generation: head.generation + 1,
        ..head
      },
    )
    .expect("append");
  assert_eq!(appended.effects.len(), 1);
}

#[test]
fn a_promotion_that_supersedes_a_draft_hands_over_its_effects() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let build = |log: &MemoryManifests| {
    Sandbox::builder()
      .root(store.open())
      .host(Pager)
      .manifests(log.clone())
      .build()
      .expect("sandbox")
  };
  let parent = MemoryManifests::new("pager");
  build(&parent).commit().expect("first generation");

  // The parent pages and is drafted, and the sandbox that did it is gone.
  let fork = parent.fork("child");
  let before = build(&parent);
  page(&before, None);
  before.draft(image("heap")).expect("draft");
  drop(before);
  build(&fork).commit().expect("child commit");
  let promoted = parent.promote(&fork).expect("promote").manifest;
  assert_eq!(promoted.effects.len(), 1, "the page is in a generation");
  assert_eq!(block_on_draft(&parent), None, "the draft is superseded");

  // A sandbox that holds the draft's effects itself is left to record them.
  let fork = parent.fork("again");
  let holder = build(&parent);
  page(&holder, None);
  let draft = holder.draft(image("heap")).expect("draft");
  assert_eq!(holder.own_draft(), Some(draft.id.clone()));
  build(&fork).commit().expect("child commit");
  let promoted = parent
    .promote_over(&fork, holder.own_draft().as_deref())
    .expect("promote")
    .manifest;
  assert_eq!(promoted.effects, []);
  assert_eq!(holder.unrecorded().len(), 1);
}

/// A versioned mount whose working tree never moves onto a committed
/// version: every adopt fails.
struct Unadoptable(Memory);

impl pocket_vfs::FileSystem for Unadoptable {
  fn caps(&self) -> MountCaps {
    self.0.caps()
  }

  fn features(&self) -> pocket_abi::MountFeatures {
    self.0.features()
  }

  fn stable_ids(&self) -> bool {
    self.0.stable_ids()
  }

  fn root(&self) -> pocket_vfs::NodeId {
    self.0.root()
  }

  fn lookup(&self, dir: pocket_vfs::NodeId, name: &str) -> Op<pocket_vfs::NodeId> {
    self.0.lookup(dir, name)
  }

  fn parent(&self, dir: pocket_vfs::NodeId) -> Op<Option<(pocket_vfs::NodeId, String)>> {
    self.0.parent(dir)
  }

  fn getattr(&self, node: pocket_vfs::NodeId) -> Op<pocket_abi::Metadata> {
    self.0.getattr(node)
  }

  fn create(
    &self,
    dir: pocket_vfs::NodeId,
    name: &str,
    kind: pocket_abi::Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<pocket_vfs::NodeId> {
    self.0.create(dir, name, kind, mode, exclusive)
  }

  fn read(&self, node: pocket_vfs::NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    self.0.read(node, offset, len)
  }

  fn write(
    &self,
    node: pocket_vfs::NodeId,
    offset: u64,
    data: pocket_contracts::VmBytes,
  ) -> Op<u64> {
    self.0.write(node, offset, data)
  }

  fn setattr(&self, node: pocket_vfs::NodeId, attr: pocket_vfs::Attr) -> Op<()> {
    self.0.setattr(node, attr)
  }

  fn readdir(
    &self,
    dir: pocket_vfs::NodeId,
    cursor: Option<String>,
    limit: u32,
  ) -> Op<pocket_vfs::Page> {
    self.0.readdir(dir, cursor, limit)
  }

  fn open(&self, node: pocket_vfs::NodeId) -> Op<()> {
    self.0.open(node)
  }

  fn forget(&self, node: pocket_vfs::NodeId) {
    self.0.forget(node);
  }
}

impl pocket_vfs::Txn for Unadoptable {
  fn base(&self) -> Option<Version> {
    self.0.base()
  }

  fn stage(&self) -> Op<Option<pocket_vfs::Staged>> {
    self.0.stage()
  }

  fn rebase(&self, staged: &pocket_vfs::Staged, onto: &Version) -> Op<Version> {
    self.0.rebase(staged, onto)
  }

  fn adopt(&self, _staged: &pocket_vfs::Staged, _version: &Version) -> Op<()> {
    Op::err(SysError::io("injected adopt failure"))
  }

  fn checkout(&self, version: Option<&Version>) -> Op<()> {
    self.0.checkout(version)
  }
}

#[test]
fn a_mount_that_fails_to_adopt_never_repeats_the_outbox() {
  let manifests = MemoryManifests::new("adopt");
  let tickets = Tickets::default();
  // The working tree never moves onto what it committed, so a rebase that
  // checked reads would refuse the next commit: merge regardless.
  let caps = MountCaps {
    conflicts: Conflicts::LastWriterWins,
    ..MountCaps::VERSIONED
  };
  let sandbox = Sandbox::builder()
    .mount("/work", Unadoptable(MemoryStore::new(caps).open()))
    .host(tickets.clone())
    .manifests(manifests.clone())
    .build()
    .expect("sandbox");
  write(&sandbox, "/work/a.txt", "a");
  open_ticket(&sandbox, "once");

  let error = sandbox.commit().expect_err("the adopt fails");
  assert!(
    error.message.contains("generation 1 is committed"),
    "{error}"
  );
  let head = sandbox.head().expect("head").expect("a generation");
  assert_eq!(head.generation, 1);
  assert_eq!(head.outbox.len(), 1);
  assert_eq!(sandbox.outbox(), [], "the generation took the entry in");

  // The next commit fails to adopt too, but after its swap.
  let next = sandbox.commit().expect_err("the adopt fails again");
  assert!(next.message.contains("generation 2"), "{next}");
  let generations = manifests.generations();
  assert_eq!(generations.len(), 2);
  assert_eq!(generations[1].outbox, [], "the entry is in one generation");
  assert_eq!(sandbox.deliver().expect("deliver").len(), 1);
  assert_eq!(
    tickets.published.lock().expect("lock").len(),
    1,
    "sent once"
  );
}

#[test]
fn any_object_store_backs_durable_versions() {
  let objects = MemoryObjects::default();
  let manifests = MemoryManifests::new("pluggable");
  let build = || {
    Sandbox::builder()
      .root(MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open())
      .manifests(manifests.clone())
      .build()
      .expect("sandbox")
  };
  let first = build();
  write(&first, "/kept.txt", "in objects");
  let version = first.commit().expect("commit").mounts[0]
    .version
    .clone()
    .expect("a version");
  assert_eq!(version.0.len(), 64);
  assert!(!objects.is_empty());

  assert_eq!(read(&build(), "/kept.txt").expect("restored"), "in objects");
}

#[test]
fn a_checkpoint_needs_an_image_for_exactly_the_running_processes() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  for images in [
    Vec::new(),
    vec![ProcessImage {
      pid: 2,
      memory: "heap".to_owned(),
    }],
    vec![ProcessImage::root("a"), ProcessImage::root("b")],
  ] {
    let error = sandbox.checkpoint(images.clone()).expect_err("refused");
    assert_eq!(error.errno, Errno::Einval, "{images:?}: {error}");
  }
  let manifest = sandbox
    .checkpoint(vec![ProcessImage::root("heap")])
    .expect("checkpoint");
  assert_eq!(manifest.image(1), Some("heap"));
  assert_eq!(sandbox.commit().expect("commit").images, []);
}

#[test]
fn post_link_adoption_failure_identifies_committed_outcome() {
  let sandbox = Sandbox::builder()
    .mount(
      "/work",
      Unadoptable(MemoryStore::new(MountCaps::VERSIONED).open()),
    )
    .build()
    .expect("sandbox");
  write(&sandbox, "/work/a.txt", "committed");
  let error = sandbox.commit().expect_err("adoption fails after linking");
  let head = sandbox.head().expect("head").expect("committed generation");
  assert_eq!(head.generation, 1);
  let encoded = serde_json::to_value(&error).expect("encode error");
  assert_eq!(
    encoded.pointer("/transaction/status"),
    Some(&json!("committed")),
    "a completed commit must not look like an uncommitted failure: {encoded}"
  );
}

#[test]
fn commit_retains_every_adoption_and_base_protection_failure() {
  let sandbox = Sandbox::builder()
    .mount(
      "/a",
      Unadoptable(MemoryStore::new(MountCaps::VERSIONED).open()),
    )
    .mount(
      "/b",
      Unadoptable(MemoryStore::new(MountCaps::VERSIONED).open()),
    )
    .manifests(Midway {
      log: MemoryManifests::new("recovery"),
      hook: Arc::new(Mutex::new(None)),
      base_failure: true,
      link_failure: false,
      foreign_failure: false,
    })
    .build()
    .expect("sandbox");
  write(&sandbox, "/a/file", "a");
  write(&sandbox, "/b/file", "b");
  let error = sandbox.commit().expect_err("recovery failures");
  let outcome = error.transaction.expect("committed outcome");
  assert!(matches!(
    *outcome,
    pocket_abi::TransactionOutcome::Committed { .. }
  ));
  assert_eq!(outcome.context(), "recovery");
  assert_eq!(outcome.generation(), 1);
  let actions: Vec<_> = outcome
    .recovery()
    .iter()
    .map(|issue| &issue.action)
    .collect();
  assert_eq!(
    actions,
    [
      &pocket_abi::RecoveryAction::AdoptMount { path: "/a".into() },
      &pocket_abi::RecoveryAction::AdoptMount { path: "/b".into() },
      &pocket_abi::RecoveryAction::ProtectBase,
    ]
  );
  assert_eq!(sandbox.head().unwrap().unwrap().generation, 1);
}

#[test]
fn imported_generations_report_publication_and_base_protection_failures() {
  use pocket_abi::{RecoveryAction, TransactionOutcome};
  use pocket_sandbox::Manifest;

  for (link_failure, expected) in [
    (true, RecoveryAction::SyncGeneration),
    (false, RecoveryAction::ProtectBase),
  ] {
    let log = MemoryManifests::new("import");
    let manifest = Manifest {
      format: Manifest::FORMAT,
      generation: 1,
      ..Manifest::default()
    };
    let error = Sandbox::builder()
      .manifests(Midway {
        log: log.clone(),
        hook: Arc::default(),
        base_failure: true,
        link_failure,
        foreign_failure: false,
      })
      .build_imported(manifest.clone(), |_| Ok(()))
      .expect_err("failure after publication");
    let outcome = error.transaction.expect("transaction outcome");
    assert_eq!(
      matches!(*outcome, TransactionOutcome::Linked { .. }),
      link_failure
    );
    assert_eq!(
      matches!(*outcome, TransactionOutcome::Committed { .. }),
      !link_failure
    );
    assert_eq!(outcome.context(), "import");
    assert_eq!(outcome.generation(), 1);
    assert_eq!(outcome.recovery().len(), 1);
    assert_eq!(outcome.recovery()[0].action, expected);
    assert_eq!(log.generations(), [manifest]);
  }
}

#[test]
fn known_linked_estale_is_not_retried_or_requeued() {
  let manifests = MemoryManifests::new("linked-estale");
  let tickets = Tickets::default();
  let sandbox = Sandbox::builder()
    .host(tickets.clone())
    .manifests(Midway {
      log: manifests.clone(),
      hook: Arc::new(Mutex::new(None)),
      base_failure: false,
      link_failure: true,
      foreign_failure: false,
    })
    .build()
    .expect("sandbox");
  open_ticket(&sandbox, "once");
  let error = sandbox.commit().expect_err("linked failure");
  assert_eq!(error.errno, Errno::Estale);
  let outcome = error.transaction.expect("linked outcome");
  assert!(matches!(
    *outcome,
    pocket_abi::TransactionOutcome::Linked { .. }
  ));
  assert_eq!(outcome.generation(), 1);
  assert_eq!(manifests.generations().len(), 1);
  assert_eq!(sandbox.outbox(), Vec::<OutboxEntry>::new());
  assert_eq!(sandbox.deliver().expect("deliver").len(), 1);
  assert_eq!(tickets.published.lock().unwrap().len(), 1);
}

#[test]
fn another_transaction_outcome_neither_retries_nor_consumes_our_outbox() {
  let manifests = MemoryManifests::new("own");
  let sandbox = Sandbox::builder()
    .host(Tickets::default())
    .manifests(Midway {
      log: manifests.clone(),
      hook: Arc::new(Mutex::new(None)),
      base_failure: false,
      link_failure: false,
      foreign_failure: true,
    })
    .build()
    .expect("sandbox");
  open_ticket(&sandbox, "pending");
  let error = sandbox.commit().expect_err("foreign transaction failed");
  let outcome = error.transaction.expect("preserved outcome");
  assert_eq!(outcome.context(), "other");
  assert_eq!(outcome.generation(), 99);
  assert_eq!(
    manifests.generations(),
    Vec::<pocket_sandbox::Manifest>::new()
  );
  assert_eq!(sandbox.outbox().len(), 1);
}
