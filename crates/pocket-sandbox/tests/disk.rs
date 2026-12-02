use std::path::Path;

use pocket_abi::{Errno, MountCaps, Reply, Request, SysResult};
use pocket_sandbox::{
  DirManifests, DirStore, FsDraft, Manifest, Manifests, MemoryManifests, OutboxEntry,
  ProcessImage, Sandbox, SavedReply,
};
use pocket_vfs::{MemoryStore, Objects, Op};
use serde_json::json;

mod common;
use common::{read, write};

fn open(path: &Path, context: &str) -> (DirStore, DirManifests, Sandbox) {
  let store = DirStore::open(path).expect("store");
  let manifests = store.manifests(context).expect("manifests");
  let sandbox = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(manifests.clone())
    .build()
    .expect("sandbox");
  (store, manifests, sandbox)
}

fn objects(path: &Path) -> usize {
  walk(&path.join("objects"))
}

fn walk(dir: &Path) -> usize {
  std::fs::read_dir(dir)
    .expect("read dir")
    .map(|entry| {
      let path = entry.expect("entry").path();
      if path.is_dir() { walk(&path) } else { 1 }
    })
    .sum()
}

#[test]
fn committed_files_survive_reopening_the_store() {
  let dir = tempfile::tempdir().expect("tempdir");
  {
    let (_, _, sandbox) = open(dir.path(), "agent");
    sandbox
      .request(Request::Mkdir {
        path: "/src".into(),
        recursive: false,
        mode: 0o750,
      })
      .expect("mkdir");
    write(&sandbox, "/src/main.rs", "fn main() {}");
    sandbox
      .request(Request::Symlink {
        target: "src/main.rs".to_owned(),
        path: "/entry".into(),
      })
      .expect("symlink");
    sandbox
      .checkpoint(vec![ProcessImage::root("heap-1".to_owned())])
      .expect("commit");
    write(&sandbox, "/uncommitted.txt", "lost");
  }

  let (_, _, restored) = open(dir.path(), "agent");
  let head = restored.head().expect("head").expect("a head");
  assert_eq!(head.generation, 1);
  assert_eq!(head.image(1), Some("heap-1"));
  assert_eq!(
    read(&restored, "/src/main.rs").expect("file"),
    "fn main() {}"
  );
  assert_eq!(
    read(&restored, "/entry").expect("through the link"),
    "fn main() {}"
  );
  assert_eq!(
    read(&restored, "/uncommitted.txt")
      .expect_err("not committed")
      .errno,
    Errno::Enoent
  );
  let Reply::Metadata(metadata) = restored
    .request(Request::Stat {
      path: "/src".into(),
      follow: true,
    })
    .expect("stat")
  else {
    panic!("expected metadata");
  };
  assert_eq!(metadata.mode, 0o750);

  write(&restored, "/src/lib.rs", "pub fn lib() {}");
  assert_eq!(restored.commit().expect("second commit").generation, 2);
  let (_, _, again) = open(dir.path(), "agent");
  assert_eq!(
    read(&again, "/src/lib.rs").expect("new file"),
    "pub fn lib() {}"
  );
  assert_eq!(
    read(&again, "/src/main.rs").expect("old file"),
    "fn main() {}"
  );
}

#[test]
fn agents_in_separate_processes_merge_or_conflict() {
  let dir = tempfile::tempdir().expect("tempdir");
  {
    let (_, _, seed) = open(dir.path(), "repo");
    write(&seed, "/shared.txt", "v1");
    seed.commit().expect("seed");
  }
  let (_, _, first) = open(dir.path(), "repo");
  let (_, _, second) = open(dir.path(), "repo");

  write(&first, "/first.txt", "one");
  first.commit().expect("first commit");
  write(&second, "/second.txt", "two");
  second.commit().expect("second commit rebases");

  let (_, _, merged) = open(dir.path(), "repo");
  assert_eq!(read(&merged, "/first.txt").expect("first"), "one");
  assert_eq!(read(&merged, "/second.txt").expect("second"), "two");

  let (_, _, left) = open(dir.path(), "repo");
  let (_, _, right) = open(dir.path(), "repo");
  write(&left, "/shared.txt", "left");
  left.commit().expect("left");
  write(&right, "/shared.txt", "right");
  assert_eq!(right.commit().expect_err("conflict").errno, Errno::Estale);
  assert_eq!(read(&right, "/shared.txt").expect("kept staged"), "right");
}

#[test]
fn unchanged_files_are_stored_once() {
  let dir = tempfile::tempdir().expect("tempdir");
  let (_, _, sandbox) = open(dir.path(), "dedupe");
  write(&sandbox, "/big.txt", &"x".repeat(100_000));
  write(&sandbox, "/copy.txt", &"x".repeat(100_000));
  sandbox.commit().expect("first");
  let after_first = objects(dir.path());

  write(&sandbox, "/small.txt", "new");
  sandbox.commit().expect("second");
  assert_eq!(objects(dir.path()), after_first + 2);
}

#[test]
fn corrupted_objects_are_detected() {
  let dir = tempfile::tempdir().expect("tempdir");
  {
    let (_, _, sandbox) = open(dir.path(), "corrupt");
    write(&sandbox, "/data.txt", "important");
    sandbox.commit().expect("commit");
  }
  let store = DirStore::open(dir.path()).expect("store");
  let id = store.put(b"important".to_vec()).wait().expect("id");
  let path = dir.path().join("objects").join(&id[..2]).join(&id[2..]);
  std::fs::write(&path, "tampered").expect("tamper");

  // Files load on first read, so that's where the damage shows.
  let manifests = store.manifests("corrupt").expect("manifests");
  let sandbox = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store).open())
    .manifests(manifests)
    .build()
    .expect("the tree itself is intact");
  let error = read(&sandbox, "/data.txt").expect_err("corrupt");
  assert_eq!(error.errno, Errno::Eio);
}

fn manifest(generation: u64) -> Manifest {
  Manifest {
    format: Manifest::FORMAT,
    generation,
    ..Manifest::default()
  }
}

fn swap(
  manifests: &DirManifests,
  previous: Option<u64>,
  next: Manifest,
) -> SysResult<()> {
  manifests.swap(previous, next).wait()
}

#[test]
fn the_generation_file_is_the_compare_and_swap() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let one = store.manifests("cas").expect("one");
  let other = DirStore::open(dir.path())
    .expect("store")
    .manifests("cas")
    .expect("other");

  swap(&one, None, manifest(1)).expect("first");
  assert_eq!(
    swap(&other, None, manifest(1)).expect_err("lost").errno,
    Errno::Estale
  );
  assert_eq!(
    swap(&other, Some(1), manifest(3)).expect_err("gap").errno,
    Errno::Einval
  );
  swap(&other, Some(1), manifest(2)).expect("second");
  assert_eq!(
    one.head().wait().expect("head").map(|head| head.generation),
    Some(2)
  );
  assert_eq!(
    store.manifests("../escape").expect_err("bad name").errno,
    Errno::Einval
  );
}

#[test]
fn a_swap_that_is_stale_and_misnumbered_is_stale_in_every_log() {
  let dir = tempfile::tempdir().expect("tempdir");
  let on_disk = DirStore::open(dir.path())
    .expect("store")
    .manifests("both")
    .expect("manifests");
  let in_memory = MemoryManifests::new("both");
  for logs in [
    swap(&on_disk, None, manifest(1)),
    in_memory.swap(None, manifest(1)).wait(),
  ] {
    logs.expect("first");
  }
  // The caller saw no head, but there is one, and `5` doesn't follow nothing.
  assert_eq!(
    swap(&on_disk, None, manifest(5)).expect_err("disk").errno,
    Errno::Estale
  );
  assert_eq!(
    in_memory
      .swap(None, manifest(5))
      .wait()
      .expect_err("memory")
      .errno,
    Errno::Estale
  );
}

#[test]
fn delivery_progress_survives_reopening() {
  let dir = tempfile::tempdir().expect("tempdir");
  let manifests = DirStore::open(dir.path())
    .expect("store")
    .manifests("outbox")
    .expect("manifests");
  let entry = OutboxEntry {
    sequence: 1,
    tool: "messages.post".to_owned(),
    arguments: json!({ "text": "hi" }).into(),
    receipt: json!({ "queued": true }).into(),
    key: None,
  };
  swap(
    &manifests,
    None,
    Manifest {
      outbox: vec![entry.clone()],
      ..manifest(1)
    },
  )
  .expect("commit");
  let undelivered =
    |manifests: &DirManifests| manifests.undelivered().wait().expect("undelivered");
  assert_eq!(undelivered(&manifests), [(1, entry)]);
  manifests.delivered(1, 1).wait().expect("mark");

  let reopened = DirStore::open(dir.path())
    .expect("store")
    .manifests("outbox")
    .expect("manifests");
  assert_eq!(undelivered(&reopened), []);
}

#[test]
fn forks_promote_on_disk_with_first_commit_wins() {
  let dir = tempfile::tempdir().expect("tempdir");
  let (store, parent, base) = open(dir.path(), "main");
  write(&base, "/notes.txt", "base");
  base.commit().expect("base");

  let first = parent.fork("try-1").expect("fork");
  let second = parent.fork("try-2").expect("fork");
  assert_eq!(
    parent.fork("try-1").expect_err("exists").errno,
    Errno::Eexist
  );
  let attempt = |manifests: &DirManifests, text: &str| {
    let sandbox = Sandbox::builder()
      .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
      .manifests(manifests.clone())
      .build()
      .expect("sandbox");
    assert_eq!(read(&sandbox, "/notes.txt").expect("inherited"), "base");
    write(&sandbox, "/notes.txt", text);
    sandbox.commit().expect("commit");
  };
  attempt(&first, "first");
  attempt(&second, "second");

  assert_eq!(
    parent.promote(&first).expect("promote").manifest.generation,
    2
  );
  assert_eq!(
    parent.promote(&second).expect_err("sibling").errno,
    Errno::Estale
  );
  let (_, _, promoted) = open(dir.path(), "main");
  assert_eq!(read(&promoted, "/notes.txt").expect("promoted"), "first");
}

#[test]
fn a_fork_on_disk_remembers_its_parent_after_reopening() {
  let dir = tempfile::tempdir().expect("tempdir");
  let (store, parent, base) = open(dir.path(), "main");
  assert_eq!(parent.parent().expect("parent"), None);
  // A fork of an empty log still remembers where it came from.
  let early = parent.fork("early").expect("fork");
  assert_eq!(early.parent().expect("parent").as_deref(), Some("main"));
  assert_eq!(early.origin().expect("origin"), None);

  write(&base, "/notes.txt", "base");
  base.commit().expect("base");
  parent.fork("child").expect("fork");
  let stranger = store.manifests("stranger").expect("stranger");

  let reopened = DirStore::open(dir.path()).expect("store");
  let child = reopened.manifests("child").expect("child");
  assert_eq!(child.parent().expect("parent").as_deref(), Some("main"));
  assert_eq!(child.origin().expect("origin"), Some(1));
  assert_eq!(
    stranger.promote(&child).expect_err("stranger").errno,
    Errno::Einval
  );
  assert_eq!(stranger.head().wait().expect("head"), None);
  let main = reopened.manifests("main").expect("main");
  assert_eq!(
    main.promote(&child).expect("promote").manifest.generation,
    2
  );
}

const HOUR: std::time::Duration = std::time::Duration::from_hours(1);

/// Backdates every object and temporary file by a day, so only reachability
/// keeps them from a collection with an hour's grace.
fn age(root: &Path) {
  fn backdate(dir: &Path) {
    let then = std::time::SystemTime::now() - 24 * HOUR;
    for entry in std::fs::read_dir(dir).expect("read dir") {
      let path = entry.expect("entry").path();
      if path.is_dir() {
        backdate(&path);
      } else {
        std::fs::File::options()
          .write(true)
          .open(&path)
          .and_then(|file| file.set_modified(then))
          .expect("backdate");
      }
    }
  }
  backdate(&root.join("objects"));
  backdate(&root.join("tmp"));
}

fn object_exists(root: &Path, id: &str) -> bool {
  root.join("objects").join(&id[..2]).join(&id[2..]).exists()
}

#[test]
fn collection_keeps_every_generation_fork_and_checkpoint_image() {
  let dir = tempfile::tempdir().expect("tempdir");
  let (store, parent, sandbox) = open(dir.path(), "main");
  write(&sandbox, "/notes.txt", "one");
  write(&sandbox, "/same.txt", "unchanged");
  let image = store.put(b"engine image".to_vec()).wait().expect("image");
  sandbox
    .checkpoint(vec![ProcessImage::root(image.clone())])
    .expect("checkpoint");
  write(&sandbox, "/notes.txt", "two");
  sandbox.commit().expect("overwrite");
  let child = parent.fork("child").expect("fork");
  let forked = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(child.clone())
    .build()
    .expect("fork sandbox");
  write(&forked, "/notes.txt", "three");
  forked.commit().expect("fork commit");

  age(dir.path());
  let before = objects(dir.path()) as u64;
  let collected = store.collect_with_grace(HOUR).expect("collect");
  assert_eq!(collected.removed, 0, "{collected:?}");
  assert_eq!(collected.kept, before);
  assert!(object_exists(dir.path(), &image));

  let expected = [
    ("main", 1, "one"),
    ("main", 2, "two"),
    ("child", 2, "two"),
    ("child", 3, "three"),
  ];
  for (context, generation, text) in expected {
    let (_, manifests, fresh) = open(dir.path(), context);
    let manifest = manifests
      .get(generation)
      .wait()
      .expect("get")
      .unwrap_or_else(|| panic!("{context} generation {generation}"));
    fresh.checkout(&manifest).expect("checkout");
    assert_eq!(read(&fresh, "/notes.txt").expect("notes"), text);
    assert_eq!(read(&fresh, "/same.txt").expect("same"), "unchanged");
  }
  let (_, manifests, _) = open(dir.path(), "main");
  let checkpoint = manifests.get(1).wait().expect("get").expect("generation 1");
  let image = checkpoint.image(1).expect("an image");
  assert_eq!(
    store.get(image).wait().expect("image survives"),
    b"engine image"
  );
}

#[test]
fn collection_refuses_unknown_page_versions_without_removing_objects() {
  let dir = tempfile::tempdir().unwrap();
  let (store, _, sandbox) = open(dir.path(), "main");
  let page = store.put(b"page".to_vec()).wait().unwrap();
  let digest =
    std::array::from_fn(|i| u8::from_str_radix(&page[i * 2..i * 2 + 2], 16).unwrap());
  let mut record = pocket_vfs::PageTable {
    page_size: 4,
    header: Vec::new(),
    length: 4,
    pages: vec![Some(digest)],
  }
  .encode();
  record[7] = b'2';
  let image = store.put(record.clone()).wait().unwrap();
  let orphan = store.put(b"orphan".to_vec()).wait().unwrap();
  sandbox
    .checkpoint(vec![ProcessImage::root(image.clone())])
    .unwrap();
  age(dir.path());
  let before = objects(dir.path());
  for _ in 0..2 {
    let error = store.collect_with_grace(HOUR).unwrap_err();
    assert_eq!(error.errno, Errno::Eio);
    assert!(error.message.contains("context main generation 1"));
    assert_eq!(objects(dir.path()), before);
    assert_eq!(store.get(&page).wait().unwrap(), b"page");
    assert_eq!(store.get(&image).wait().unwrap(), record);
    assert_eq!(store.get(&orphan).wait().unwrap(), b"orphan");
  }
}

#[test]
fn collection_keeps_files_that_only_a_metadata_page_refers_to() {
  let dir = tempfile::tempdir().expect("tempdir");
  let (store, manifests, sandbox) = open(dir.path(), "main");
  for index in 0..200 {
    write(
      &sandbox,
      &format!("/file-{index}"),
      &format!("contents {index}"),
    );
  }
  sandbox.commit().expect("commit");

  age(dir.path());
  let collected = store.collect_with_grace(HOUR).expect("collect");
  assert_eq!(collected.removed, 0, "{collected:?}");

  let manifest = manifests.get(1).wait().expect("get").expect("generation 1");
  let (_, _, fresh) = open(dir.path(), "main");
  fresh.checkout(&manifest).expect("checkout");
  for index in [0, 99, 199] {
    assert_eq!(
      read(&fresh, &format!("/file-{index}")).expect("read"),
      format!("contents {index}")
    );
  }
}

#[test]
fn collection_removes_old_unreachable_objects_and_keeps_young_ones() {
  let dir = tempfile::tempdir().expect("tempdir");
  let (store, _, sandbox) = open(dir.path(), "agent");
  write(&sandbox, "/kept.txt", "committed");
  sandbox.commit().expect("commit");
  let committed = objects(dir.path()) as u64;

  let old = store
    .put(b"a parked image nobody resumed".to_vec())
    .wait()
    .expect("old");
  std::fs::write(dir.path().join("tmp").join("crashed.tmp"), "half").expect("tmp");
  age(dir.path());
  let young = store
    .put(b"a commit in flight".to_vec())
    .wait()
    .expect("young");

  let collected = store.collect_with_grace(HOUR).expect("collect");
  assert_eq!(
    collected,
    pocket_sandbox::Collected {
      kept: committed + 1,
      removed: 1,
      temporaries: 1,
      freed: (b"a parked image nobody resumed".len() + "half".len()) as u64,
      leases: 0,
      newer: Vec::new(),
    }
  );
  assert!(!object_exists(dir.path(), &old));
  assert!(object_exists(dir.path(), &young));
  let (_, _, fresh) = open(dir.path(), "agent");
  assert_eq!(read(&fresh, "/kept.txt").expect("kept"), "committed");

  // A zero grace period takes the young one too, and a second pass is a
  // no-op.
  assert_eq!(
    store
      .collect_with_grace(std::time::Duration::ZERO)
      .expect("again")
      .removed,
    1
  );
  assert!(!object_exists(dir.path(), &young));
  let idle = store
    .collect_with_grace(std::time::Duration::ZERO)
    .expect("idle");
  assert_eq!((idle.removed, idle.kept), (0, committed));
}

#[test]
fn writing_an_old_object_again_protects_it_from_collection() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let id = store
    .put(b"orphaned, then reused".to_vec())
    .wait()
    .expect("put");
  age(dir.path());
  // A commit that reuses the object refreshes it, so the grace period
  // covers the time until its manifest links.
  assert_eq!(
    store
      .put(b"orphaned, then reused".to_vec())
      .wait()
      .expect("reuse"),
    id
  );
  assert_eq!(store.collect_with_grace(HOUR).expect("collect").removed, 0);
  assert!(object_exists(dir.path(), &id));
}

#[test]
fn collection_skips_versions_that_live_elsewhere_but_stops_on_bad_records() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let manifests = store.manifests("mixed").expect("manifests");
  let mount = |path: &str, version: &str| pocket_sandbox::MountVersion {
    path: path.to_owned(),
    version: Some(version.into()),
    recovery: Some(pocket_sandbox::MountRecovery {
      id: path.to_owned(),
      provider: "test".to_owned(),
      provider_version: 1,
      caps: MountCaps::VERSIONED,
    }),
  };
  // A git commit, a scratch counter and a tree record in another store.
  swap(
    &manifests,
    None,
    Manifest {
      mounts: vec![
        mount("/repo", "0123456789abcdef0123456789abcdef01234567"),
        mount("/tmp", "3"),
        mount("/other", &"ab".repeat(32)),
      ],
      ..manifest(1)
    },
  )
  .expect("commit");
  let orphan = store.put(b"orphan".to_vec()).wait().expect("orphan");
  age(dir.path());
  assert_eq!(store.collect_with_grace(HOUR).expect("collect").removed, 1);
  assert!(!object_exists(dir.path(), &orphan));

  // A version that is an object here but not a tree record means the roots
  // can't be enumerated, so nothing is deleted.
  let bogus = store.put(b"not a tree".to_vec()).wait().expect("bogus");
  let orphan = store.put(b"orphan".to_vec()).wait().expect("orphan");
  swap(
    &manifests,
    Some(1),
    Manifest {
      mounts: vec![mount("/", &bogus)],
      ..manifest(2)
    },
  )
  .expect("commit");
  age(dir.path());
  assert_eq!(
    store
      .collect_with_grace(HOUR)
      .expect_err("bad record")
      .errno,
    Errno::Eio
  );
  assert!(object_exists(dir.path(), &orphan));
}

/// Rewrites the file of generation `generation` in `context`'s log, as the
/// JSON `change` leaves it.
fn edit_generation(
  root: &Path,
  context: &str,
  generation: u64,
  change: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>),
) {
  let path = root
    .join("contexts")
    .join(context)
    .join("generations")
    .join(format!("{generation:020}.json"));
  let mut record: serde_json::Value =
    serde_json::from_slice(&std::fs::read(&path).expect("read")).expect("json");
  change(record.as_object_mut().expect("object"));
  std::fs::write(&path, record.to_string()).expect("write");
}

#[test]
fn an_unknown_manifest_format_is_a_clear_error_and_the_collector_keeps_what_it_names() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let manifests = store.manifests("agent").expect("manifests");
  swap(&manifests, None, manifest(1)).expect("commit");
  let orphan = store.put(b"orphan".to_vec()).wait().expect("orphan");
  let named = store.put(b"named".to_vec()).wait().expect("named");
  age(dir.path());

  edit_generation(dir.path(), "agent", 1, |record| {
    record.insert("format".to_owned(), json!(Manifest::FORMAT + 1));
    record.insert("newerRoots".to_owned(), json!([named]));
  });
  let message = |error: pocket_abi::SysError| {
    assert_eq!(error.errno, Errno::Eio);
    assert!(
      error.message.contains(&format!(
        "manifest format {} is not supported",
        Manifest::FORMAT + 1
      )),
      "{error:?}"
    );
  };
  message(manifests.head().wait().expect_err("head"));
  // The collector can't read that generation, so it keeps every object the
  // generation names by id, reports the context, and goes on.
  let collected = store.collect_with_grace(HOUR).expect("collect");
  assert_eq!(collected.newer, ["agent"]);
  assert_eq!(collected.removed, 1);
  assert!(object_exists(dir.path(), &named));
  assert!(!object_exists(dir.path(), &orphan));

  // No format at all is corrupt too, and says so.
  edit_generation(dir.path(), "agent", 1, |record| {
    record.remove("format");
  });
  let error = manifests.head().wait().expect_err("no format");
  assert_eq!(error.errno, Errno::Eio);
  assert!(error.message.contains("not a manifest"), "{error:?}");

  // A draft slot is checked the same way.
  edit_generation(dir.path(), "agent", 1, |record| {
    record.insert("format".to_owned(), json!(Manifest::FORMAT));
  });
  std::fs::write(
    dir.path().join("contexts/agent/draft"),
    json!({ "format": 7 }).to_string(),
  )
  .expect("draft");
  let error = manifests.draft().wait().expect_err("draft");
  assert!(
    error.message.contains("draft format 7 is not supported"),
    "{error:?}"
  );
}

#[test]
fn a_manifest_missing_a_list_that_may_be_empty_still_reads_but_not_one_missing_effects() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let manifests = store.manifests("agent").expect("manifests");
  swap(&manifests, None, manifest(1)).expect("commit");

  edit_generation(dir.path(), "agent", 1, |record| {
    for field in ["held", "images", "fences"] {
      record.remove(field);
    }
  });
  let head = manifests
    .head()
    .wait()
    .expect("head")
    .expect("a generation");
  assert_eq!(head, manifest(1));
  assert_eq!(store.collect_with_grace(HOUR).expect("collect").removed, 0);

  // Reading no `effects` as none would hide the irreversible ones.
  edit_generation(dir.path(), "agent", 1, |record| {
    record.remove("effects");
  });
  let error = manifests.head().wait().expect_err("no effects");
  assert_eq!(error.errno, Errno::Eio);
  assert!(error.message.contains("effects"), "{error:?}");
}

#[test]
fn two_forks_to_one_name_leave_one_winner_and_one_eexist() {
  let dir = tempfile::tempdir().expect("tempdir");
  let parent = DirStore::open(dir.path())
    .expect("store")
    .manifests("parent")
    .expect("parent");
  swap(&parent, None, manifest(1)).expect("commit");
  for round in 0..20 {
    let name = format!("child-{round}");
    let barrier = std::sync::Barrier::new(2);
    let results: Vec<SysResult<()>> = std::thread::scope(|scope| {
      let racers: Vec<_> = (0..2)
        .map(|_| {
          // Each racer opens the store itself, as two processes would.
          scope.spawn(|| {
            let store = DirStore::open(dir.path()).expect("store");
            let parent = store.manifests("parent").expect("parent");
            barrier.wait();
            parent.fork(&name).map(drop)
          })
        })
        .collect();
      racers
        .into_iter()
        .map(|racer| racer.join().expect("racer"))
        .collect()
    });
    let wins = results.iter().filter(|result| result.is_ok()).count();
    assert_eq!(wins, 1, "{name}: {results:?}");
    let loser = results.iter().find_map(|result| result.as_ref().err());
    assert_eq!(
      loser.map(|error| error.errno),
      Some(Errno::Eexist),
      "{name}"
    );
    // The winner's fork is whole: its parent and its copy of the head.
    let child = DirStore::open(dir.path())
      .expect("store")
      .manifests(&name)
      .expect("child");
    assert_eq!(child.parent().expect("parent").as_deref(), Some("parent"));
    assert_eq!(child.origin().expect("origin"), Some(1));
  }
}

#[test]
fn collect_waits_out_the_default_grace_period() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let orphan = store
    .put(b"written a moment ago".to_vec())
    .wait()
    .expect("orphan");
  // Just written: a commit in flight could still be about to link it.
  let collected = store.collect().expect("collect");
  assert_eq!((collected.removed, collected.kept), (0, 1), "{collected:?}");
  assert!(object_exists(dir.path(), &orphan));

  // Older than the grace period, it goes.
  age(dir.path());
  assert_eq!(store.collect().expect("collect").removed, 1);
  assert!(!object_exists(dir.path(), &orphan));
}

fn leases(root: &Path) -> Vec<String> {
  let mut names: Vec<String> = std::fs::read_dir(root.join("leases"))
    .expect("leases")
    .map(|entry| {
      entry
        .expect("entry")
        .file_name()
        .into_string()
        .expect("name")
    })
    .collect();
  names.sort();
  names
}

const NOW: std::time::Duration = std::time::Duration::ZERO;

#[test]
fn a_pinned_image_outlives_collection_until_its_lease_ends() {
  let dir = tempfile::tempdir().expect("tempdir");
  // Two stores over one directory stand for two processes.
  let owner = DirStore::open(dir.path()).expect("owner");
  let collector = DirStore::open(dir.path()).expect("collector");
  let image = owner
    .put(b"a parked engine".to_vec())
    .wait()
    .expect("image");
  owner.pin(&image).expect("pin");
  assert_eq!(leases(dir.path()).len(), 2, "a lock and a roots file");

  assert_eq!(
    collector.collect_with_grace(NOW).expect("collect").removed,
    0
  );
  assert!(object_exists(dir.path(), &image));

  // Pins count, so one unpin of two keeps it.
  owner.pin(&image).expect("pin");
  owner.unpin(&image);
  assert_eq!(
    collector.collect_with_grace(NOW).expect("collect").removed,
    0
  );
  owner.unpin(&image);
  assert_eq!(
    collector.collect_with_grace(NOW).expect("collect").removed,
    1
  );
  assert!(!object_exists(dir.path(), &image));

  // Clones share the lease, which ends with the last of them.
  let image = owner.put(b"another engine".to_vec()).wait().expect("image");
  let clone = owner.clone();
  clone.pin(&image).expect("pin");
  drop(owner);
  assert_eq!(
    collector.collect_with_grace(NOW).expect("collect").removed,
    0
  );
  drop(clone);
  assert_eq!(leases(dir.path()), Vec::<String>::new());
  assert_eq!(
    collector.collect_with_grace(NOW).expect("collect").removed,
    1
  );
  assert!(!object_exists(dir.path(), &image));
}

#[test]
fn a_lease_nobody_holds_belongs_to_a_dead_process() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let image = store
    .put(b"parked by a crashed process".to_vec())
    .wait()
    .expect("image");
  // What a process that crashed while it held a pin leaves behind: its lock
  // file, which nothing holds locked any more, and its roots.
  let leased = dir.path().join("leases");
  std::fs::write(leased.join("crashed.lock"), "").expect("lock");
  std::fs::write(
    leased.join("crashed.roots"),
    json!({ "objects": [image], "generations": [], "trees": [] }).to_string(),
  )
  .expect("roots");

  let collected = store.collect_with_grace(NOW).expect("collect");
  assert_eq!((collected.leases, collected.removed), (1, 1));
  assert!(!object_exists(dir.path(), &image));
  assert_eq!(leases(dir.path()), Vec::<String>::new());
}

#[test]
fn a_live_working_trees_base_survives_pruning_and_collection() {
  let dir = tempfile::tempdir().expect("tempdir");
  let (store, log, seed) = open(dir.path(), "agent");
  write(&seed, "/notes.txt", "one");
  seed.commit().expect("generation 1");
  let one = store
    .put(b"one".to_vec())
    .wait()
    .expect("the file's object");

  // A second sandbox checks generation 1 out without loading its files.
  let reader = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(log.clone())
    .build()
    .expect("reader");
  for text in ["two", "three", "four"] {
    write(&seed, "/notes.txt", text);
    seed.commit().expect("commit");
  }

  let collector = DirStore::open(dir.path()).expect("collector");
  let pruned = log
    .prune(pocket_sandbox::Retention::last(1))
    .expect("prune");
  assert_eq!(pruned, [2, 3]);
  assert_eq!(log.generations().expect("generations"), [1, 4]);
  age(dir.path());
  collector.collect_with_grace(NOW).expect("collect");
  assert!(object_exists(dir.path(), &one));
  assert_eq!(read(&reader, "/notes.txt").expect("loads now"), "one");

  drop(reader);
  assert_eq!(
    log
      .prune(pocket_sandbox::Retention::last(1))
      .expect("prune"),
    [1]
  );
  collector.collect_with_grace(NOW).expect("collect");
  assert_eq!(read(&seed, "/notes.txt").expect("head"), "four");
  // Generation 4 is saved as the changes made since generation 1, so it
  // still needs generation 1's tree, and its file, until a later version
  // saves the whole tree again; then nothing does.
  assert!(object_exists(dir.path(), &one));
  for index in 0..64 {
    write(&seed, "/notes.txt", &format!("later {index}"));
    seed.commit().expect("commit");
    log
      .prune(pocket_sandbox::Retention::last(1))
      .expect("prune");
    age(dir.path());
    collector.collect_with_grace(NOW).expect("collect");
    if !object_exists(dir.path(), &one) {
      break;
    }
  }
  assert!(!object_exists(dir.path(), &one));
}

fn effect(name: &str) -> pocket_sandbox::EffectRecord {
  pocket_sandbox::EffectRecord {
    opcode: 0,
    name: name.to_owned().into(),
    effect: pocket_abi::Effect::Immediate { idempotent: false },
    tool: None,
    arguments: None,
    count: 1,
  }
}

fn save_effect_draft(log: &DirManifests) {
  let sandbox = Sandbox::builder()
    .manifests(log.clone())
    .build()
    .expect("sandbox");
  let mut draft = sandbox
    .draft(vec![ProcessImage::root("image")])
    .expect("draft");
  draft.effects.push(effect("external"));
  log.save_draft(draft).wait().expect("save draft");
}

/// A JSON value nested `depth` arrays deep, deeper than `serde_json` reads
/// back once it sits inside a manifest or a draft.
fn nested(depth: usize) -> serde_json::Value {
  (0..depth).fold(json!(null), |value, _| json!([value]))
}

#[test]
fn a_generation_that_would_not_read_back_is_refused_and_the_store_still_collects() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let log = store.manifests("agent").expect("log");
  swap(&log, None, manifest(1)).expect("base");
  let entry = OutboxEntry {
    sequence: 1,
    tool: "notes.post".to_owned(),
    arguments: nested(126).into(),
    receipt: json!(null).into(),
    key: None,
  };
  let deep = Manifest {
    outbox: vec![entry],
    ..manifest(2)
  };
  let error = swap(&log, Some(1), deep).expect_err("unreadable");
  assert_eq!(error.errno, Errno::Einval, "{error}");
  assert!(error.message.contains("read back"), "{error}");
  assert_eq!(
    log.head().wait().expect("head").map(|head| head.generation),
    Some(1)
  );
  store.collect().expect("collect");
  swap(&log, Some(1), manifest(2)).expect("a readable one still links");
}

#[test]
fn a_draft_or_reply_that_would_not_read_back_is_refused_and_the_slot_keeps_what_it_had() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let log = store.manifests("agent").expect("log");
  let sandbox = Sandbox::builder()
    .manifests(log.clone())
    .build()
    .expect("sandbox");
  let draft = sandbox
    .draft(vec![ProcessImage::root("image")])
    .expect("draft");

  let mut deep = draft.clone();
  deep.outbox.push(OutboxEntry {
    sequence: 1,
    tool: "notes.post".to_owned(),
    arguments: nested(126).into(),
    receipt: json!(null).into(),
    key: None,
  });
  let error = log.save_draft(deep).wait().expect_err("unreadable");
  assert_eq!(error.errno, Errno::Einval, "{error}");
  assert_eq!(log.draft().wait().expect("draft"), Some(draft.clone()));

  let reply = SavedReply {
    pid: 1,
    call: 7,
    result: Ok(Reply::Json(nested(126).into())),
  };
  let error = log
    .save_reply(&draft.id, reply)
    .wait()
    .expect_err("unreadable");
  assert_eq!(error.errno, Errno::Einval, "{error}");
  assert_eq!(log.draft().wait().expect("draft"), Some(draft.clone()));
  // Nor is a directory of replies left behind.
  let replies = dir.path().join("contexts/agent/draft-replies");
  if let Ok(mut entries) = std::fs::read_dir(replies) {
    assert!(entries.next().is_none());
  }
  store.collect().expect("collect");
}

#[test]
fn superseding_commit_preserves_an_unreadable_draft() {
  for damage in ["json", "format", "io"] {
    let dir = tempfile::tempdir().expect("tempdir");
    let store = DirStore::open(dir.path()).expect("store");
    let log = store.manifests("agent").expect("log");
    swap(&log, None, manifest(1)).expect("base");
    save_effect_draft(&log);
    log
      .save_filesystem_draft(filesystem_draft(Some(1)))
      .wait()
      .expect("filesystem draft");
    let path = dir.path().join("contexts/agent/draft");
    let original = std::fs::read(&path).expect("draft bytes");
    match damage {
      "json" => std::fs::write(&path, &original[..original.len() - 1]).unwrap(),
      "format" => {
        let mut draft: serde_json::Value = serde_json::from_slice(&original).unwrap();
        draft["format"] = json!(u32::MAX);
        std::fs::write(&path, serde_json::to_vec(&draft).unwrap()).unwrap();
      }
      "io" => {
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("original"), &original).unwrap();
      }
      _ => unreachable!(),
    }
    let preserved = if path.is_dir() {
      path.join("original")
    } else {
      path.clone()
    };
    let damaged = std::fs::read(&preserved).unwrap();
    let read_error = log.draft().wait().expect_err("unreadable draft");
    let error = log
      .swap_superseding(Some(1), manifest(2), None)
      .wait()
      .expect_err("must not supersede an unreadable draft");
    if damage == "format" {
      // A newer version wrote it: reading it fails, and superseding it,
      // which would drop it, is refused.
      assert_eq!(read_error.errno, Errno::Eio, "{read_error:?}");
      assert_eq!(error.errno, Errno::Enosys, "{error:?}");
    } else {
      assert_eq!(error, read_error);
    }
    assert_eq!(log.generations().unwrap(), [1]);
    assert_eq!(std::fs::read(&preserved).unwrap(), damaged);
    assert_eq!(
      log.filesystem_draft().wait().unwrap(),
      Some(filesystem_draft(Some(1)))
    );
    if path.is_dir() {
      std::fs::remove_dir_all(&path).unwrap();
    }
    std::fs::write(&path, original).unwrap();
    let next = log
      .swap_superseding(Some(1), manifest(2), None)
      .wait()
      .expect("retry after repair");
    assert_eq!(next.effects, [effect("external")]);
    assert_eq!(log.draft().wait().unwrap(), None);
    assert_eq!(log.filesystem_draft().wait().unwrap(), None);
    let next = log
      .swap_superseding(Some(2), manifest(3), None)
      .wait()
      .expect("missing draft is allowed");
    assert_eq!(next.effects, []);
  }
}

#[test]
fn promotion_preserves_an_unreadable_draft_and_the_childs_outbox() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let parent = store.manifests("parent").expect("parent");
  swap(&parent, None, manifest(1)).expect("base");
  let child = parent.fork("child").expect("fork");
  let mut next = manifest(2);
  next.outbox.push(entry(1, "pending"));
  swap(&child, Some(1), next).expect("child generation");
  save_effect_draft(&parent);
  let path = dir.path().join("contexts/parent/draft");
  let original = std::fs::read(&path).unwrap();
  let damaged = &original[..original.len() - 1];
  std::fs::write(&path, damaged).unwrap();
  let read_error = parent.draft().wait().expect_err("unreadable draft");
  let error = parent
    .promote(&child)
    .expect_err("must not promote over an unreadable draft");
  assert_eq!(error, read_error);
  assert_eq!(parent.generations().unwrap(), [1]);
  assert_eq!(std::fs::read(&path).unwrap(), damaged);
  assert_eq!(
    child.undelivered().wait().unwrap(),
    [(2, entry(1, "pending"))]
  );
  std::fs::write(&path, original).unwrap();
  let promoted = parent.promote(&child).expect("retry after repair");
  assert_eq!(promoted.manifest.effects, [effect("external")]);
  assert_eq!(promoted.manifest.outbox.len(), 1);
  assert_eq!(parent.draft().wait().unwrap(), None);
  assert_eq!(child.undelivered().wait().unwrap(), []);
}

/// The names of the effects each generation of `log` recorded.
fn effects(log: &DirManifests) -> Vec<(u64, Vec<String>)> {
  log
    .generations()
    .expect("generations")
    .into_iter()
    .map(|generation| {
      let manifest = log.get(generation).wait().expect("get").expect("kept");
      let names = manifest
        .effects
        .iter()
        .map(|record| record.name.to_string())
        .collect();
      (generation, names)
    })
    .collect()
}

#[test]
fn pruning_keeps_what_is_pinned_and_moves_effects_forward() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let log = store.manifests("pruned").expect("log");
  let entry = |sequence| OutboxEntry {
    sequence,
    tool: "messages.post".to_owned(),
    arguments: json!({}).into(),
    receipt: json!(null).into(),
    key: None,
  };
  let mut child = None;
  for generation in 1..=10_u64 {
    let outbox = match generation {
      3 | 5 => vec![entry(1)],
      _ => Vec::new(),
    };
    swap(
      &log,
      generation.checked_sub(1).filter(|previous| *previous > 0),
      Manifest {
        outbox,
        effects: vec![effect(&format!("e{generation}"))],
        ..manifest(generation)
      },
    )
    .expect("commit");
    if generation == 4 {
      child = Some(log.fork("pruned-child").expect("fork"));
    }
  }
  let child = child.expect("forked");
  log.delivered(5, 1).wait().expect("delivered");
  log.keep("milestone", 2).expect("keep");
  assert_eq!(
    log
      .keep("missing", 11)
      .expect_err("no such generation")
      .errno,
    Errno::Enoent
  );

  // The window is 8 to 10; 2 has a handle, 3 an undelivered entry and 4 a
  // fork. 1's effects move to 2, and 5 to 7's to 8.
  let pruned = pocket_sandbox::Retention::last(3);
  assert_eq!(log.prune(pruned).expect("prune"), [1, 5, 6, 7]);
  let names = |names: &[&str]| names.iter().map(|&name| name.to_owned()).collect();
  assert_eq!(
    effects(&log),
    [
      (2, names(&["e1", "e2"])),
      (3, names(&["e3"])),
      (4, names(&["e4"])),
      (8, names(&["e5", "e6", "e7", "e8"])),
      (9, names(&["e9"])),
      (10, names(&["e10"])),
    ]
  );
  assert!(
    !dir
      .path()
      .join("contexts/pruned/delivered")
      .join(format!("{:020}-{:020}", 5, 1))
      .exists(),
    "a dropped generation's delivery markers go with it"
  );
  assert_eq!(
    log.undelivered().wait().expect("undelivered"),
    [(3, entry(1))]
  );

  // A deleted fork no longer pins where it started.
  child.delete().expect("delete");
  assert!(!dir.path().join("contexts/pruned-child").exists());
  assert_eq!(log.prune(pruned).expect("prune"), [4]);
  log.release("milestone").expect("release");
  assert_eq!(
    log.release("milestone").expect_err("released").errno,
    Errno::Enoent
  );
  log.delivered(3, 1).wait().expect("delivered");
  assert_eq!(log.prune(pruned).expect("prune"), [2, 3]);
  assert_eq!(
    effects(&log),
    [
      (8, names(&["e1", "e2", "e3", "e4", "e5", "e6", "e7", "e8"])),
      (9, names(&["e9"])),
      (10, names(&["e10"])),
    ]
  );
  assert_eq!(log.handles().expect("handles").len(), 0);
}

#[test]
fn a_deleted_context_is_gone_and_a_busy_one_is_refused() {
  let dir = tempfile::tempdir().expect("tempdir");
  let (store, parent, base) = open(dir.path(), "main");
  write(&base, "/notes.txt", "base");
  base.commit().expect("base");
  let child = parent.fork("child").expect("fork");
  let busy = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(child.clone())
    .build()
    .expect("child sandbox");
  assert_eq!(
    child.delete().expect_err("a working tree uses it").errno,
    Errno::Ebusy
  );
  drop(busy);
  child.delete().expect("delete");
  assert_eq!(
    parent
      .promote(&store.manifests("child").expect("empty"))
      .expect_err("gone")
      .errno,
    Errno::Einval
  );
  // The name is free again.
  let again = store.manifests("child").expect("again");
  swap(&again, None, manifest(1)).expect("a new log");
}

/// A log on disk whose swaps lose the race while `losing` is set, as if
/// another committer got there first every time.
struct Losing {
  log: DirManifests,
  losing: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

impl Manifests for Losing {
  fn context(&self) -> String {
    self.log.context()
  }

  fn head(&self) -> Op<Option<Manifest>> {
    self.log.head()
  }

  fn get(&self, generation: u64) -> Op<Option<Manifest>> {
    self.log.get(generation)
  }

  fn swap(&self, previous: Option<u64>, next: Manifest) -> Op<()> {
    if self.losing.load(std::sync::atomic::Ordering::SeqCst) {
      return Op::err(pocket_abi::SysError::new(Errno::Estale, "lost the race"));
    }
    self.log.swap(previous, next)
  }

  fn undelivered(&self) -> Op<Vec<(u64, OutboxEntry)>> {
    self.log.undelivered()
  }

  fn delivered(&self, generation: u64, sequence: u64) -> Op<()> {
    self.log.delivered(generation, sequence)
  }

  fn based_on(&self, generation: u64) -> Op<()> {
    self.log.based_on(generation)
  }

  fn staged(&self, versions: Vec<(String, pocket_vfs::Version)>) -> Op<()> {
    self.log.staged(versions)
  }

  fn unstaged(&self) -> Op<()> {
    self.log.unstaged()
  }
}

#[test]
fn what_a_failed_commit_staged_survives_collection_until_it_is_let_go() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let log = store.manifests("retry").expect("log");
  // A cache of one tree, so the staged tree is soon evicted and the working
  // tree's files are the only copy of what it saved: a retry then reuses
  // their object ids without writing them again.
  let trees = MemoryStore::durable(MountCaps::VERSIONED, store.clone()).with_cache(1);
  let losing = std::sync::Arc::default();
  let sandbox = Sandbox::builder()
    .root(trees.open())
    .manifests(Losing {
      log: log.clone(),
      losing: std::sync::Arc::clone(&losing),
    })
    .build()
    .expect("sandbox");
  write(&sandbox, "/kept.txt", "base");
  sandbox.commit().expect("base");
  let collector = DirStore::open(dir.path()).expect("another process");

  // Stages `text` at `path`, fails to commit it, and evicts what it staged.
  let fail = |path: &str, text: &str| {
    write(&sandbox, path, text);
    losing.store(true, std::sync::atomic::Ordering::SeqCst);
    let error = sandbox.commit().expect_err("lost every race");
    losing.store(false, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(error.errno, Errno::Estale, "{error}");
    let head = sandbox.head().expect("head").expect("a head");
    trees
      .checkout(head.mounts[0].version.as_ref())
      .expect("evict the staged tree");
    collector.collect_with_grace(NOW).expect("collect");
    let id = pocket_vfs::object_id(text.as_bytes());
    assert!(object_exists(dir.path(), &id), "{path} was collected");
    id
  };

  fail("/staged.txt", "staged, then retried");
  sandbox.commit().expect("retry");

  // A rollback lets go of what a failed commit staged, and so does a
  // checkout.
  let dropped = fail("/dropped.txt", "rolled back");
  sandbox.abort().expect("rollback");
  collector.collect_with_grace(NOW).expect("collect");
  assert!(!object_exists(dir.path(), &dropped));
  let replaced = fail("/replaced.txt", "checked out over");
  let head = sandbox.head().expect("head").expect("a head");
  sandbox.checkout(&head).expect("checkout");
  collector.collect_with_grace(NOW).expect("collect");
  assert!(!object_exists(dir.path(), &replaced));

  drop(sandbox);
  collector.collect_with_grace(NOW).expect("collect");
  let (_, _, reopened) = open(dir.path(), "retry");
  assert_eq!(read(&reopened, "/kept.txt").expect("kept"), "base");
  assert_eq!(
    read(&reopened, "/staged.txt").expect("the retried commit's file"),
    "staged, then retried"
  );
  assert_eq!(
    read(&reopened, "/dropped.txt")
      .expect_err("rolled back")
      .errno,
    Errno::Enoent
  );
}

type Hook = Box<dyn FnOnce() + Send>;

/// A log on disk that runs a hook once, on a thread of its own, right after
/// a commit has staged its mounts.
struct Midway {
  log: DirManifests,
  hook: std::sync::Arc<std::sync::Mutex<Option<Hook>>>,
}

impl Manifests for Midway {
  fn context(&self) -> String {
    self.log.context()
  }

  fn head(&self) -> Op<Option<Manifest>> {
    self.log.head()
  }

  fn get(&self, generation: u64) -> Op<Option<Manifest>> {
    self.log.get(generation)
  }

  fn swap(&self, previous: Option<u64>, next: Manifest) -> Op<()> {
    self.log.swap(previous, next)
  }

  fn undelivered(&self) -> Op<Vec<(u64, OutboxEntry)>> {
    self.log.undelivered()
  }

  fn delivered(&self, generation: u64, sequence: u64) -> Op<()> {
    self.log.delivered(generation, sequence)
  }

  fn based_on(&self, generation: u64) -> Op<()> {
    self.log.based_on(generation)
  }

  fn staged(&self, versions: Vec<(String, pocket_vfs::Version)>) -> Op<()> {
    let staged = self.log.staged(versions);
    let hook = self.hook.lock().expect("hook").take();
    if let Some(hook) = hook {
      std::thread::spawn(hook).join().expect("the hook");
    }
    staged
  }

  fn unstaged(&self) -> Op<()> {
    self.log.unstaged()
  }
}

#[test]
fn a_staged_tree_a_commit_keeps_as_its_base_survives_collection() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let log = store.manifests("kept").expect("log");
  // A cache of one tree, so the next commit loads what this one staged.
  let trees = MemoryStore::durable(MountCaps::VERSIONED, store.clone()).with_cache(1);
  let hook = std::sync::Arc::default();
  let right = Sandbox::builder()
    .root(trees.open())
    .manifests(Midway {
      log: log.clone(),
      hook: std::sync::Arc::clone(&hook),
    })
    .build()
    .expect("sandbox");
  write(&right, "/base.txt", "base");
  right.commit().expect("base");
  let left = Sandbox::builder()
    .root(trees.open())
    .manifests(log.clone())
    .build()
    .expect("sandbox");

  // Another sandbox commits base.txt after this one stages, and the guest
  // writes it too while the commit runs. That conflicts, so the working
  // tree keeps what it staged, which no generation names, as its base.
  write(&right, "/right.txt", "right");
  let (guest, other) = (right.clone(), left.clone());
  *hook.lock().expect("hook") = Some(Box::new(move || {
    write(&other, "/base.txt", "left");
    other.commit().expect("left");
    write(&guest, "/base.txt", "late");
  }));
  assert_eq!(right.commit().expect("right").generation, 3);
  let head = right.head().expect("head").expect("a head");
  trees
    .checkout(head.mounts[0].version.as_ref())
    .expect("evict the staged tree");
  DirStore::open(dir.path())
    .expect("another process")
    .collect_with_grace(NOW)
    .expect("collect");

  // The next commit rebases from that base, which has to load again to find
  // the conflict, rather than fail to load.
  let error = right.commit().expect_err("both wrote base.txt");
  assert_eq!(error.errno, Errno::Estale, "{error}");
  right.abort().expect("abort");
  write(&right, "/after.txt", "after");
  assert_eq!(right.commit().expect("from the merge").generation, 4);
  let (_, _, reopened) = open(dir.path(), "kept");
  for (path, text) in [
    ("/base.txt", "left"),
    ("/right.txt", "right"),
    ("/after.txt", "after"),
  ] {
    assert_eq!(read(&reopened, path).expect(path), text);
  }
}

fn entry(sequence: u64, text: &str) -> OutboxEntry {
  OutboxEntry {
    sequence,
    tool: "messages.post".to_owned(),
    arguments: json!({ "text": text }).into(),
    receipt: json!({ "queued": true }).into(),
    key: None,
  }
}

#[test]
fn promoting_a_fork_on_disk_takes_over_its_undelivered_outbox() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let parent = store.manifests("main").expect("parent");
  swap(&parent, None, manifest(1)).expect("base");
  let child = parent.fork("try").expect("fork");
  // The sandbox that made the second generation was reopened, so its
  // sequence numbers started again from 1.
  let sent = entry(1, "sent");
  let pending = entry(2, "pending");
  let again = entry(1, "again");
  swap(
    &child,
    Some(1),
    Manifest {
      outbox: vec![sent.clone(), pending.clone()],
      ..manifest(2)
    },
  )
  .expect("child commit");
  swap(
    &child,
    Some(2),
    Manifest {
      outbox: vec![again.clone()],
      ..manifest(3)
    },
  )
  .expect("child commit");
  child
    .delivered(2, 1)
    .wait()
    .expect("sent before the promotion");

  let promoted = parent.promote(&child).expect("promote");
  assert_eq!(promoted.recovery, Vec::<pocket_abi::RecoveryIssue>::new());
  let promoted = promoted.manifest;
  // Each keeps the key it had in the child, so a retry repeats it.
  let incarnation = child.incarnation().wait().expect("incarnation");
  let carried = |entry: &OutboxEntry, sequence, generation: u64| OutboxEntry {
    sequence,
    key: Some(format!("try:{incarnation}:{generation}:{}", entry.sequence)),
    ..entry.clone()
  };
  let (pending, again) = (carried(&pending, 1, 2), carried(&again, 2, 3));
  assert_eq!(
    promoted.outbox,
    [pending.clone(), again.clone()],
    "what the child hadn't delivered, renumbered"
  );
  let undelivered = |log: &DirManifests| log.undelivered().wait().expect("undelivered");
  assert_eq!(undelivered(&parent), [(2, pending), (2, again)]);
  assert_eq!(undelivered(&child), [], "the child can't send them too");

  parent.delivered(2, 1).wait().expect("deliver");
  parent.delivered(2, 2).wait().expect("deliver");
  let reopened = DirStore::open(dir.path()).expect("store");
  for context in ["main", "try"] {
    let log = reopened.manifests(context).expect("log");
    assert_eq!(undelivered(&log), [], "{context} has nothing left");
  }
}

#[test]
fn a_rejected_entry_on_disk_is_never_undelivered_again() {
  let dir = tempfile::tempdir().expect("tempdir");
  let log = DirStore::open(dir.path())
    .expect("store")
    .manifests("rejects")
    .expect("log");
  swap(
    &log,
    None,
    Manifest {
      outbox: vec![entry(1, "bad"), entry(2, "retry")],
      ..manifest(1)
    },
  )
  .expect("commit");
  log.rejected(1, 1).wait().expect("reject");
  let undelivered = |log: &DirManifests| {
    log
      .undelivered()
      .wait()
      .expect("undelivered")
      .into_iter()
      .map(|(_, entry)| entry.sequence)
      .collect::<Vec<_>>()
  };
  assert_eq!(undelivered(&log), [2]);
  let reopened = DirStore::open(dir.path())
    .expect("store")
    .manifests("rejects")
    .expect("log");
  assert_eq!(undelivered(&reopened), [2], "it survives reopening");
}

#[test]
fn a_log_on_disk_keeps_its_incarnation_and_a_recreated_one_gets_a_new_one() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let parent = store.manifests("main").expect("parent");
  swap(&parent, None, manifest(1)).expect("base");
  let incarnation = |log: &DirManifests| log.incarnation().wait().expect("incarnation");

  let first = parent.fork("worker").expect("fork");
  let id = incarnation(&first);
  assert_ne!(id, "");
  assert_ne!(id, incarnation(&parent));
  let reopened = DirStore::open(dir.path()).expect("store");
  assert_eq!(
    incarnation(&reopened.manifests("worker").expect("reopened")),
    id,
    "reopening the log keeps its id, so a retry repeats the key"
  );

  drop(first);
  parent.fork("worker").expect_err("still there");
  store
    .manifests("worker")
    .expect("worker")
    .delete()
    .expect("delete");
  let second = parent.fork("worker").expect("fork again");
  assert_ne!(incarnation(&second), id);

  // A log from before incarnations has none, and its keys stay as they were.
  let old = store.manifests("old").expect("old");
  swap(&old, None, manifest(1)).expect("commit");
  std::fs::remove_file(dir.path().join("contexts/old/incarnation")).expect("remove");
  assert_eq!(incarnation(&store.manifests("old").expect("old")), "");
}

#[test]
fn legacy_mount_records_restore_and_new_captures_write_format_two() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let manifests = store.manifests("legacy").unwrap();
  let build = || {
    Sandbox::builder()
      .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
      .manifests(manifests.clone())
      .build()
      .unwrap()
  };
  let sandbox = build();
  write(&sandbox, "/data", "legacy contents");
  sandbox
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
  drop(sandbox);

  let legacy = |record: &mut serde_json::Map<String, serde_json::Value>| {
    record.insert("format".to_owned(), json!(1));
    for mount in record["mounts"].as_array_mut().unwrap() {
      mount.as_object_mut().unwrap().remove("recovery");
    }
  };
  edit_generation(dir.path(), "legacy", 1, legacy);
  let draft_path = dir.path().join("contexts/legacy/draft");
  let mut draft: serde_json::Value =
    serde_json::from_slice(&std::fs::read(&draft_path).unwrap()).unwrap();
  legacy(draft.as_object_mut().unwrap());
  std::fs::write(&draft_path, serde_json::to_vec(&draft).unwrap()).unwrap();

  let restored = build();
  restored.restore_process().unwrap();
  assert_eq!(read(&restored, "/data").unwrap(), "legacy contents");
  let draft = restored.drafted().unwrap().unwrap();
  assert_eq!(draft.format, 1);
  restored.swap_in(&draft).unwrap();
  let next = restored
    .checkpoint(vec![ProcessImage::root("new image")])
    .unwrap();
  assert_eq!(next.format, 2);
  assert!(next.mounts.iter().all(|mount| mount.recovery.is_some()));
  let draft = restored
    .draft(vec![ProcessImage::root("new image")])
    .unwrap();
  assert_eq!(draft.format, 2);
  assert!(draft.mounts.iter().all(|mount| mount.recovery.is_some()));
}

#[test]
fn current_formats_require_mount_bindings_before_publication() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let manifests = store.manifests("bindings").unwrap();
  let sandbox = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(manifests.clone())
    .build()
    .unwrap();
  let saved = sandbox
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  let mut invalid = saved.clone();
  invalid.mounts[0].recovery = None;
  let memory = MemoryManifests::default();
  assert_eq!(
    memory.swap(None, invalid.clone()).wait().unwrap_err().errno,
    Errno::Eio
  );
  let other = store.manifests("invalid").unwrap();
  assert_eq!(
    other.swap(None, invalid).wait().unwrap_err().errno,
    Errno::Eio
  );
  assert!(memory.head().wait().unwrap().is_none());
  assert!(other.head().wait().unwrap().is_none());

  let mut draft = sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
  draft.mounts[0].recovery = None;
  assert_eq!(
    memory.save_draft(draft.clone()).wait().unwrap_err().errno,
    Errno::Eio
  );
  assert_eq!(
    manifests
      .save_draft(draft.clone())
      .wait()
      .unwrap_err()
      .errno,
    Errno::Eio
  );
  let draft_path = dir.path().join("contexts/bindings/draft");
  std::fs::write(draft_path, serde_json::to_vec(&draft).unwrap()).unwrap();
  assert_eq!(manifests.draft().wait().unwrap_err().errno, Errno::Eio);

  let orphan = store.put(b"named by nothing".to_vec()).wait().unwrap();
  age(dir.path());
  edit_generation(dir.path(), "bindings", 1, |record| {
    record["mounts"].as_array_mut().unwrap()[0]
      .as_object_mut()
      .unwrap()
      .remove("recovery");
  });
  assert_eq!(manifests.head().wait().unwrap_err().errno, Errno::Eio);
  // A collection keeps what the generation it can't read names, and goes
  // on.
  let collected = store.collect_with_grace(HOUR).unwrap();
  assert_eq!(collected.newer, ["bindings"]);
  let tree = &saved.mounts[0].version.as_ref().unwrap().0;
  assert!(object_exists(dir.path(), tree));
  assert!(!object_exists(dir.path(), &orphan));
}

fn filesystem_draft(base: Option<u64>) -> FsDraft {
  FsDraft {
    format: FsDraft::FORMAT,
    base,
    mounts: Vec::new(),
    reads: Vec::new(),
  }
}

#[test]
fn filesystem_drafts_need_the_current_base_and_a_generation_clears_them() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let log = store.manifests("agent").expect("manifests");
  log
    .save_filesystem_draft(filesystem_draft(None))
    .wait()
    .expect("save");
  assert_eq!(
    log.filesystem_draft().wait().expect("read"),
    Some(filesystem_draft(None))
  );
  swap(&log, None, manifest(1)).expect("commit");
  assert!(log.filesystem_draft().wait().expect("read").is_none());
  assert_eq!(
    log
      .save_filesystem_draft(filesystem_draft(None))
      .wait()
      .expect_err("stale")
      .errno,
    Errno::Estale
  );
  log
    .save_filesystem_draft(filesystem_draft(Some(1)))
    .wait()
    .expect("save");
  log.clear_filesystem_draft().wait().expect("clear");
  assert!(log.filesystem_draft().wait().expect("read").is_none());
}

#[test]
fn a_filesystem_draft_left_behind_by_a_crash_is_ignored_once_the_head_moves() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let log = store.manifests("agent").expect("manifests");
  log
    .save_filesystem_draft(filesystem_draft(None))
    .wait()
    .expect("save");
  let slot = dir.path().join("contexts/agent/filesystem-draft");
  let saved = std::fs::read(&slot).expect("slot");
  swap(&log, None, manifest(1)).expect("commit");
  std::fs::write(&slot, saved).expect("restore the stale slot");
  assert!(log.filesystem_draft().wait().expect("read").is_none());
}

#[test]
fn a_filesystem_draft_pins_its_base_and_an_unknown_format_is_refused() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let log = store.manifests("agent").expect("manifests");
  swap(&log, None, manifest(1)).expect("commit");
  swap(&log, Some(1), manifest(2)).expect("commit");
  log
    .save_filesystem_draft(filesystem_draft(Some(2)))
    .wait()
    .expect("save");
  assert!(
    log
      .save_filesystem_draft(FsDraft {
        format: FsDraft::FORMAT + 1,
        ..filesystem_draft(Some(2))
      })
      .wait()
      .is_err()
  );
  let slot = dir.path().join("contexts/agent/filesystem-draft");
  std::fs::write(&slot, json!({ "format": 7 }).to_string()).expect("slot");
  let error = log.filesystem_draft().wait().expect_err("format");
  assert_eq!(error.errno, Errno::Eio);
  assert!(
    error
      .message
      .contains("filesystem draft format 7 is not supported"),
    "{error:?}"
  );
}

#[test]
fn memory_filesystem_drafts_follow_the_same_rules() {
  let log = MemoryManifests::new("agent");
  log
    .save_filesystem_draft(filesystem_draft(None))
    .wait()
    .expect("save");
  log.swap(None, manifest(1)).wait().expect("commit");
  assert!(log.filesystem_draft().wait().expect("read").is_none());
  assert_eq!(
    log
      .save_filesystem_draft(filesystem_draft(None))
      .wait()
      .expect_err("stale")
      .errno,
    Errno::Estale
  );
}

#[test]
fn a_legacy_draft_without_unstaged_mounts_swaps_in() {
  let dir = tempfile::tempdir().unwrap();
  let host = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let manifests = store.manifests("legacy").unwrap();
  let build = || {
    Sandbox::builder()
      .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
      .mount("/host", pocket_vfs::HostDir::open(host.path()).unwrap())
      .mount("/tmp", pocket_vfs::Memory::transient())
      .manifests(manifests.clone())
      .build()
      .unwrap()
  };
  let sandbox = build();
  write(&sandbox, "/data", "drafted");
  sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
  drop(sandbox);

  let draft_path = dir.path().join("contexts/legacy/draft");
  let mut draft: serde_json::Value =
    serde_json::from_slice(&std::fs::read(&draft_path).unwrap()).unwrap();
  let record = draft.as_object_mut().unwrap();
  record.insert("format".to_owned(), json!(1));
  let mounts = record["mounts"].as_array_mut().unwrap();
  mounts.retain(|mount| !mount["version"].is_null());
  for mount in mounts.iter_mut() {
    mount.as_object_mut().unwrap().remove("recovery");
  }
  assert_eq!(mounts.len(), 1);
  std::fs::write(&draft_path, serde_json::to_vec(&draft).unwrap()).unwrap();

  let restored = build();
  let draft = restored.drafted().unwrap().unwrap();
  assert_eq!(draft.format, 1);
  restored.swap_in(&draft).unwrap();
  assert_eq!(read(&restored, "/data").unwrap(), "drafted");
}

#[test]
fn a_fork_whose_head_is_legacy_promotes() {
  let dir = tempfile::tempdir().unwrap();
  let (store, parent, base) = open(dir.path(), "main");
  write(&base, "/notes.txt", "base");
  base.commit().unwrap();
  let child = parent.fork("try").unwrap();
  let sandbox = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(child.clone())
    .build()
    .unwrap();
  write(&sandbox, "/notes.txt", "child");
  let generation = sandbox.commit().unwrap().generation;
  edit_generation(dir.path(), "try", generation, |record| {
    record.insert("format".to_owned(), json!(1));
    for mount in record["mounts"].as_array_mut().unwrap() {
      mount.as_object_mut().unwrap().remove("recovery");
    }
  });
  let promoted = parent.promote(&child).unwrap().manifest;
  assert_eq!(promoted.generation, 2);
  let (_, _, reopened) = open(dir.path(), "main");
  assert_eq!(read(&reopened, "/notes.txt").unwrap(), "child");
}

#[test]
fn imported_blocks_remain_sparse_across_store_instances() {
  let dir = tempfile::tempdir().unwrap();
  let imported = [0, 2, 4, (1 << 33) - 1, u64::MAX].into_iter().collect();
  {
    let store = DirStore::open(dir.path()).unwrap();
    store.reserve_imported(imported).wait().unwrap();
    assert_eq!(store.reserve().wait().unwrap(), 1);
  }
  let allocated: std::collections::BTreeSet<_> = std::thread::scope(|scope| {
    let threads: Vec<_> = (0..8)
      .map(|_| {
        let store = DirStore::open(dir.path()).unwrap();
        scope.spawn(move || store.reserve().wait().unwrap())
      })
      .collect();
    threads
      .into_iter()
      .map(|thread| thread.join().unwrap())
      .collect()
  });
  assert_eq!(allocated, [3, 5, 6, 7, 8, 9, 10, 11].into_iter().collect());
  let store = DirStore::open(dir.path()).unwrap();
  store
    .reserve_imported([0, 2, 4].into_iter().collect())
    .wait()
    .unwrap();
  assert_eq!(store.reserve().wait().unwrap(), 12);
}

#[test]
fn a_successful_pin_survives_concurrent_pruning() {
  let dir = tempfile::tempdir().unwrap();
  for index in 0..100 {
    let context = format!("pin-{index}");
    let store = DirStore::open(dir.path()).unwrap();
    let log = store.manifests(&context).unwrap();
    for generation in 1..=2 {
      log
        .swap(
          (generation > 1).then_some(generation - 1),
          Manifest {
            format: Manifest::FORMAT,
            generation,
            ..Manifest::default()
          },
        )
        .wait()
        .unwrap();
    }
    let other = DirStore::open(dir.path())
      .unwrap()
      .manifests(&context)
      .unwrap();
    let barrier = std::sync::Barrier::new(2);
    let pinned = std::thread::scope(|scope| {
      let pin = scope.spawn(|| {
        barrier.wait();
        other.keep("snapshot.named.test", 1)
      });
      barrier.wait();
      log.prune(pocket_sandbox::Retention::last(1)).unwrap();
      pin.join().unwrap()
    });
    match pinned {
      Ok(()) => assert!(log.get(1).wait().unwrap().is_some()),
      Err(error) => assert_eq!(error.errno, Errno::Enoent),
    }
  }
}

#[test]
fn names_that_differ_only_in_case_never_share_a_context() {
  let dir = tempfile::tempdir().expect("tempdir");
  let (store, alice, sandbox) = open(dir.path(), "alice");
  write(&sandbox, "/secret.txt", "alice's key");
  sandbox.commit().expect("commit");

  // On a case-insensitive filesystem each of these would reach alice's
  // directory, under a name her leases don't match.
  for name in ["ALICE", "Alice", "alicE"] {
    assert_eq!(
      store.manifests(name).expect_err("mixed case").errno,
      Errno::Einval,
      "{name}"
    );
    assert_eq!(
      alice.fork(name).expect_err("mixed case").errno,
      Errno::Einval,
      "{name}"
    );
  }
  alice.keep("main", 1).expect("keep");
  assert_eq!(
    alice.keep("Main", 1).expect_err("mixed case").errno,
    Errno::Einval
  );
  assert_eq!(
    alice.release("MAIN").expect_err("mixed case").errno,
    Errno::Einval
  );
  assert_eq!(
    alice.release_at("Main", 1).expect_err("mixed case").errno,
    Errno::Einval
  );
  let memory = MemoryManifests::new("alice");
  assert_eq!(
    memory.keep("Main", 0).expect_err("mixed case").errno,
    Errno::Einval
  );

  assert_eq!(alice.generations().expect("generations"), [1]);
  assert_eq!(read(&sandbox, "/secret.txt").expect("read"), "alice's key");
}

#[test]
fn mixed_case_names_a_store_made_before_lowercase_still_keep_their_data() {
  let dir = tempfile::tempdir().expect("tempdir");
  let (_, log, sandbox) = open(dir.path(), "legacy");
  write(&sandbox, "/notes.txt", "one");
  sandbox.commit().expect("commit");
  write(&sandbox, "/notes.txt", "two");
  sandbox.commit().expect("commit");
  log.keep("milestone", 1).expect("keep");
  drop((log, sandbox));
  let objects_before = objects(dir.path());
  // Stand-ins for names an older store accepted.
  let handles = dir.path().join("contexts/legacy/handles");
  std::fs::rename(handles.join("milestone"), handles.join("Milestone")).expect("rename");
  let contexts = dir.path().join("contexts");
  std::fs::rename(contexts.join("legacy"), contexts.join("Legacy")).expect("rename");

  let store = DirStore::open(dir.path()).expect("store");
  age(dir.path());
  store.collect_with_grace(NOW).expect("collect");
  assert_eq!(objects(dir.path()), objects_before);

  // Copied back under a name the store takes, the old handle still pins
  // generation 1 through a prune.
  std::fs::rename(contexts.join("Legacy"), contexts.join("legacy")).expect("rename");
  let log = store.manifests("legacy").expect("manifests");
  assert_eq!(
    log
      .handles()
      .expect("handles")
      .into_iter()
      .collect::<Vec<_>>(),
    [("Milestone".to_owned(), 1)]
  );
  log
    .prune(pocket_sandbox::Retention::last(0))
    .expect("prune");
  assert_eq!(log.generations().expect("generations"), [1, 2]);
}
