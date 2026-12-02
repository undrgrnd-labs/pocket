use std::sync::{Arc, Barrier, mpsc};
use std::time::Duration;

use pocket_abi::Errno;
use pocket_sandbox::testing::log_contract;
use pocket_sandbox::{
  DirStore, DurableStore, Log, Manifest, Manifests, MemoryManifests, OutboxEntry,
  ProcessImage, Retention,
};
use pocket_vfs::Objects;
use serde_json::json;

#[test]
fn the_memory_log_keeps_the_log_contract() {
  log_contract(&|context| Arc::new(MemoryManifests::new(context)) as Arc<dyn Log>);
}

#[test]
fn the_directory_log_keeps_the_log_contract() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  log_contract(&|context| store.log(context).expect("log"));
}

#[test]
fn logs_of_different_stores_dont_promote_into_each_other() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let durable = store.log("durable").expect("log");
  let memory: Arc<dyn Log> = Arc::new(MemoryManifests::new("memory"));
  let child = memory.fork("memory-child").expect("fork");
  let error = durable.promote_over(&*child, None).expect_err("refused");
  assert_eq!(error.errno, Errno::Einval);
}

fn generation(number: u64) -> Manifest {
  Manifest {
    format: Manifest::FORMAT,
    generation: number,
    ..Manifest::default()
  }
}

struct WhilePruning {
  ready: mpsc::Sender<()>,
  pruned: mpsc::Receiver<()>,
}

impl From<WhilePruning> for String {
  fn from(context: WhilePruning) -> Self {
    context.ready.send(()).unwrap();
    context.pruned.recv_timeout(Duration::from_secs(5)).unwrap();
    "child".into()
  }
}

#[test]
fn memory_fork_at_never_succeeds_without_its_requested_generation() {
  let parent = MemoryManifests::new("parent");
  parent.swap(None, generation(1)).wait().unwrap();
  parent.swap(Some(1), generation(2)).wait().unwrap();
  let pruning = parent.clone();
  let (ready, started) = mpsc::channel();
  let (finished, pruned) = mpsc::channel();
  let prune = std::thread::spawn(move || {
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    let dropped = pruning.prune(Retention::last(1));
    finished.send(()).unwrap();
    dropped
  });

  let fork = parent.fork_at(WhilePruning { ready, pruned }, 1);

  assert_eq!(prune.join().unwrap(), [1]);
  assert_eq!(fork.unwrap_err().errno, Errno::Enoent);
  assert_eq!(parent.head().wait().unwrap(), Some(generation(2)));
}

#[test]
fn memory_fork_does_not_return_an_empty_child_after_pruning() {
  let parent = MemoryManifests::new("parent");
  parent.swap(None, generation(1)).wait().unwrap();
  let pruning = parent.clone();
  let (ready, started) = mpsc::channel();
  let (finished, pruned) = mpsc::channel();
  let prune = std::thread::spawn(move || {
    started.recv_timeout(Duration::from_secs(5)).unwrap();
    pruning.swap(Some(1), generation(2)).wait().unwrap();
    let dropped = pruning.prune(Retention::last(1));
    finished.send(()).unwrap();
    dropped
  });

  let child = parent.fork(WhilePruning { ready, pruned });

  assert_eq!(prune.join().unwrap(), [1]);
  assert_eq!(child.head().wait().unwrap(), Some(generation(2)));
  assert_eq!(child.origin(), Some(2));
}

#[test]
fn memory_fork_at_and_prune_keep_every_successfully_selected_generation() {
  for _ in 0..256 {
    let parent = MemoryManifests::new("parent");
    parent.swap(None, generation(1)).wait().unwrap();
    parent.swap(Some(1), generation(2)).wait().unwrap();
    let start = Barrier::new(2);
    let child = std::thread::scope(|scope| {
      let fork = scope.spawn(|| {
        start.wait();
        parent.fork_at("child", 1)
      });
      start.wait();
      parent.prune(Retention::last(1));
      fork.join().unwrap()
    });
    match child {
      Ok(child) => {
        assert_eq!(child.origin(), Some(1));
        assert_eq!(child.head().wait().unwrap(), Some(generation(1)));
        assert_eq!(parent.get(1).wait().unwrap(), Some(generation(1)));
      }
      Err(error) => assert_eq!(error.errno, Errno::Enoent),
    }
  }
}

#[test]
fn memory_fork_at_preserves_its_origin_without_copying_the_outbox() {
  let parent = MemoryManifests::new("parent");
  let mut first = generation(1);
  first.outbox.push(OutboxEntry {
    sequence: 1,
    tool: "messages.post".into(),
    arguments: json!({ "text": "once" }).into(),
    receipt: json!({ "queued": true }).into(),
    key: None,
  });
  parent.swap(None, first.clone()).wait().unwrap();
  parent.swap(Some(1), generation(2)).wait().unwrap();
  parent.delivered(1, 1).wait().unwrap();

  let child = parent.fork_at("child", 1).unwrap();

  first.outbox.clear();
  assert_eq!(child.head().wait().unwrap(), Some(first));
  assert_eq!(child.parent().as_deref(), Some("parent"));
  assert_eq!(child.origin(), Some(1));
  assert_eq!(parent.prune(Retention::last(1)), Vec::<u64>::new());
  drop(child);
  assert_eq!(parent.prune(Retention::last(1)), [1]);
  for missing in [0, 1, 3] {
    assert_eq!(
      parent.fork_at("missing", missing).unwrap_err().errno,
      Errno::Enoent
    );
  }
}

#[test]
fn memory_fork_of_an_empty_parent_can_be_promoted() {
  let parent = MemoryManifests::new("parent");

  let child = parent.fork("child");

  assert_eq!(child.parent().as_deref(), Some("parent"));
  assert_eq!(child.origin(), None);
  assert_eq!(child.head().wait().unwrap(), None);
  child.swap(None, generation(1)).wait().unwrap();
  assert_eq!(parent.promote(&child).unwrap().manifest, generation(1));
}

#[test]
fn memory_logs_with_matching_names_cannot_promote_foreign_children() {
  let parent = MemoryManifests::new("main");
  let foreign = MemoryManifests::new("main");
  parent.swap(None, generation(1)).wait().unwrap();
  foreign.swap(None, generation(1)).wait().unwrap();
  let child = foreign.fork("child");
  child.swap(Some(1), generation(2)).wait().unwrap();

  let error = Log::promote_over(&parent, &child, None).unwrap_err();

  assert_eq!(error.errno, Errno::Einval);
  assert_eq!(parent.head().wait().unwrap(), Some(generation(1)));
  assert_eq!(child.head().wait().unwrap(), Some(generation(2)));
  assert_eq!(foreign.promote(&child).unwrap().manifest.generation, 2);
}

#[test]
fn memory_parent_clones_accept_their_own_children() {
  let parent = MemoryManifests::new("main");
  parent.swap(None, generation(1)).wait().unwrap();
  let child = parent.fork("child");
  child.swap(Some(1), generation(2)).wait().unwrap();

  let promoted = parent.clone().promote(&child.clone()).unwrap();

  assert_eq!(promoted.manifest.generation, 2);
}

#[test]
fn directory_logs_with_matching_names_cannot_promote_foreign_children() {
  let destination = tempfile::tempdir().unwrap();
  let source = tempfile::tempdir().unwrap();
  let destination = DirStore::open(destination.path()).unwrap();
  let source = DirStore::open(source.path()).unwrap();
  let parent = destination.manifests("main").unwrap();
  let foreign = source.manifests("main").unwrap();
  parent.swap(None, generation(1)).wait().unwrap();
  foreign.swap(None, generation(1)).wait().unwrap();
  let child = foreign.fork("child").unwrap();
  let image = source.put(b"child image".to_vec()).wait().unwrap();
  let mut next = generation(2);
  next.images.push(ProcessImage::root(image.clone()));
  child.swap(Some(1), next.clone()).wait().unwrap();

  let error = Log::promote_over(&parent, &child, None).unwrap_err();

  assert_eq!(error.errno, Errno::Einval);
  assert_eq!(parent.head().wait().unwrap(), Some(generation(1)));
  assert_eq!(child.head().wait().unwrap(), Some(next));
  assert!(!destination.has(&image).wait().unwrap());
  assert_eq!(foreign.promote(&child).unwrap().manifest.generation, 2);
}

#[test]
fn independently_opened_directory_stores_accept_their_children() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let parent = store.manifests("main").unwrap();
  parent.swap(None, generation(1)).wait().unwrap();
  let child = parent.fork("child").unwrap();
  child.swap(Some(1), generation(2)).wait().unwrap();
  let reopened = DirStore::open(dir.path()).unwrap();
  let child = reopened.manifests("child").unwrap();

  assert_eq!(parent.promote(&child).unwrap().manifest.generation, 2);
}

#[cfg(unix)]
#[test]
fn directory_aliases_accept_their_children() {
  let dir = tempfile::tempdir().unwrap();
  let root = dir.path().join("store");
  let alias = dir.path().join("alias");
  let store = DirStore::open(&root).unwrap();
  let parent = store.manifests("main").unwrap();
  parent.swap(None, generation(1)).wait().unwrap();
  let child = parent.fork("child").unwrap();
  child.swap(Some(1), generation(2)).wait().unwrap();
  std::os::unix::fs::symlink(&root, &alias).unwrap();
  let aliased = DirStore::open(alias).unwrap();
  let child = aliased.manifests("child").unwrap();

  assert_eq!(parent.promote(&child).unwrap().manifest.generation, 2);
}

#[cfg(unix)]
#[test]
fn retargeted_directory_aliases_do_not_accept_foreign_children() {
  let dir = tempfile::tempdir().unwrap();
  let original = dir.path().join("original");
  let replacement = dir.path().join("replacement");
  let alias = dir.path().join("alias");
  let store = DirStore::open(&original).unwrap();
  let parent = store.manifests("main").unwrap();
  parent.swap(None, generation(1)).wait().unwrap();
  let child = parent.fork("child").unwrap();
  child.swap(Some(1), generation(2)).wait().unwrap();
  std::os::unix::fs::symlink(&original, &alias).unwrap();
  let aliased = DirStore::open(&alias).unwrap();
  let parent = aliased.manifests("main").unwrap();
  let replacement = DirStore::open(replacement).unwrap();
  replacement
    .manifests("main")
    .unwrap()
    .swap(None, generation(1))
    .wait()
    .unwrap();
  std::fs::remove_file(&alias).unwrap();
  std::os::unix::fs::symlink(replacement.root(), &alias).unwrap();

  assert_eq!(parent.promote(&child).unwrap_err().errno, Errno::Einval);
  assert_eq!(parent.head().wait().unwrap(), Some(generation(1)));
  assert_eq!(child.head().wait().unwrap(), Some(generation(2)));
}

#[test]
fn memory_draft_cancellation_retains_effects_atomically() {
  let new_log = |context: &str| Arc::new(MemoryManifests::new(context)) as Arc<dyn Log>;
  pocket_sandbox::testing::draft_cancellation_contract(&new_log);
  pocket_sandbox::testing::draft_cancellation_race(&new_log);
}

#[test]
fn directory_draft_cancellation_retains_effects_atomically() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let new_log = |context: &str| store.log(context).unwrap();
  pocket_sandbox::testing::draft_cancellation_contract(&new_log);
  pocket_sandbox::testing::draft_cancellation_race(&new_log);
}

#[test]
fn cancelled_drafts_never_reissue_original_calls() {
  use pocket_abi::{Body, Kernel, MountCaps, Request, ResponseMode};
  use pocket_sandbox::testing::{GatedNetwork, Messages};
  for restored_first in [false, true] {
    let manifests = MemoryManifests::new("cancel");
    let files = pocket_vfs::MemoryStore::new(MountCaps::VERSIONED);
    let sandbox = pocket_sandbox::Sandbox::builder()
      .root(files.open())
      .manifests(manifests.clone())
      .host(Messages)
      .network(GatedNetwork::new())
      .build()
      .unwrap();
    sandbox
      .request(Request::Call {
        name: "messages.post".into(),
        arguments: serde_json::json!({}).into(),
        effect: None,
      })
      .unwrap();
    assert!(
      sandbox
        .root()
        .clone()
        .submit(
          1,
          Request::Fetch {
            method: "GET".into(),
            url: "https://example.invalid/reissuable".into(),
            headers: Vec::new(),
            body: Body::Empty,
            response: ResponseMode::Buffered,
            effect: None,
          }
        )
        .is_none()
    );
    let draft = sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
    assert!(
      draft
        .calls
        .iter()
        .any(pocket_sandbox::CallRecord::reissuable)
    );
    let keeper = sandbox.keep(&draft);
    let kept = keeper.calls();
    let network = GatedNetwork::new();
    let restored = pocket_sandbox::Sandbox::builder()
      .root(files.open())
      .manifests(manifests.clone())
      .network(network.clone())
      .build()
      .unwrap();
    if restored_first {
      restored.swap_in(&draft).unwrap();
    }
    manifests.cancel_draft(&draft.id).wait().unwrap();
    assert_eq!(restored.swap_in(&draft).unwrap_err().errno, Errno::Estale);
    assert_eq!(
      restored.resume(&draft, Some(&keeper)).unwrap_err().errno,
      Errno::Estale
    );
    assert_eq!(keeper.calls(), kept);
    assert!(!keeper.is_done());
    assert_eq!(network.fetches(), 0);
    assert_eq!(
      manifests.draft().wait().unwrap().unwrap().effects,
      draft.effects
    );
    assert_eq!(manifests.head().wait().unwrap(), None);
  }
}

#[test]
fn a_live_original_owner_records_cancelled_effects_once() {
  use pocket_abi::{MountCaps, Request};
  let manifests = MemoryManifests::new("cancel");
  let sandbox = pocket_sandbox::Sandbox::builder()
    .root(pocket_vfs::MemoryStore::new(MountCaps::VERSIONED).open())
    .manifests(manifests.clone())
    .host(pocket_sandbox::testing::Messages)
    .build()
    .unwrap();
  sandbox
    .request(Request::Call {
      name: "messages.post".into(),
      arguments: serde_json::json!({}).into(),
      effect: None,
    })
    .unwrap();
  let draft = sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
  manifests.cancel_draft(&draft.id).wait().unwrap();
  assert_eq!(sandbox.commit().unwrap().effects, draft.effects);
  assert_eq!(sandbox.commit().unwrap().effects, []);
  assert_eq!(manifests.draft().wait().unwrap(), None);
}

#[test]
fn cancellation_tombstones_reject_invalid_formats_and_executable_state() {
  use pocket_sandbox::{Draft, Manifests};
  let log = MemoryManifests::new("cancel");
  let draft = pocket_sandbox::testing::cancellation_draft(Arc::new(log.clone()));
  log.cancel_draft(&draft.id).wait().unwrap();
  let cancelled = log.draft().wait().unwrap().unwrap();
  let save = |value: Draft| {
    let empty = MemoryManifests::new("invalid");
    assert_eq!(
      empty.save_draft(value).wait().unwrap_err().errno,
      Errno::Eio
    );
    assert_eq!(empty.draft().wait().unwrap(), None);
  };
  let mut invalid = cancelled.clone();
  invalid.format = Draft::FORMAT;
  save(invalid);
  let mut invalid = cancelled.clone();
  invalid.cancelled = false;
  save(invalid);
  let original = serde_json::to_value(&draft).unwrap();
  for field in ["mounts", "images", "outbox", "kernel"] {
    let mut invalid = serde_json::to_value(&cancelled).unwrap();
    invalid[field] = original[field].clone();
    save(serde_json::from_value(invalid).unwrap());
  }
  let mut invalid = cancelled.clone();
  invalid.held.push(pocket_sandbox::HeldCall {
    pid: 1,
    call: 1,
    ticket: 1,
    request: pocket_abi::Request::Call {
      name: "messages.post".into(),
      arguments: serde_json::json!({}).into(),
      effect: None,
    },
  });
  save(invalid);
  let mut invalid = cancelled.clone();
  invalid.calls.push(pocket_sandbox::CallRecord {
    pid: 1,
    call: 1,
    name: "call".into(),
    request: None,
    effect: None,
    held: false,
  });
  save(invalid);
  let mut invalid = cancelled.clone();
  invalid.timers = serde_json::from_value(serde_json::json!([
    {"pid": 1, "deadline": {"seconds": 0, "nanos": 0}}
  ]))
  .unwrap();
  save(invalid);
  let mut invalid = cancelled.clone();
  invalid.replies.push(pocket_sandbox::SavedReply {
    pid: 1,
    call: 1,
    result: Err(pocket_abi::SysError::io("late reply")),
  });
  save(invalid);
  let mut invalid = cancelled.clone();
  invalid.reads.push(pocket_sandbox::MountReads {
    path: "/".into(),
    reads: pocket_vfs::ReadSet::default(),
  });
  save(invalid);
  let mut invalid = cancelled;
  invalid.sequence = 1;
  save(invalid);
}
