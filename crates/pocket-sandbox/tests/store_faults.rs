//! A [`DirStore`] under a sandbox when a sync fails or a collection runs
//! alongside a swap-in.

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pocket_abi::Errno;
use pocket_sandbox::testing::cancellation_draft;
use pocket_sandbox::{
  Caller, DirStore, Host, Manifests, OutboxEntry, ProcessImage, Sandbox,
};
use pocket_store::testing;
use pocket_vfs::{Op, object_id};

/// A swap-in that lands between the collector's read of the leases and its
/// read of the draft slot moves the draft's files from the slot into the
/// lease, both behind the collector, which must still find them.
#[test]
fn a_draft_swapped_in_during_a_collection_keeps_its_files() {
  let dir = tempfile::tempdir().unwrap();
  let text = b"only the draft has this";
  let draft = {
    let store = DirStore::open(dir.path()).unwrap();
    let log = store.manifests("swap").unwrap();
    let sandbox = Sandbox::builder()
      .root(
        pocket_vfs::MemoryStore::durable(pocket_abi::MountCaps::VERSIONED, store).open(),
      )
      .manifests(log.clone())
      .build()
      .unwrap();
    sandbox
      .write_file("/swapped.txt", text, pocket_abi::mode::FILE)
      .unwrap();
    let draft = sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
    log.save_draft(draft.clone()).wait().unwrap();
    draft
  };
  let id = object_id(text);

  // Another process swaps the draft in and resumes it, consuming the slot.
  let store = DirStore::open(dir.path()).unwrap();
  let sandbox = Arc::new(
    Sandbox::builder()
      .root(
        pocket_vfs::MemoryStore::durable(pocket_abi::MountCaps::VERSIONED, store.clone())
          .open(),
      )
      .manifests(store.manifests("swap").unwrap())
      .build()
      .unwrap(),
  );
  let collector = DirStore::open(dir.path()).unwrap();
  testing::set_after_leases({
    let sandbox = Arc::clone(&sandbox);
    move || {
      sandbox.swap_in(&draft).unwrap();
      sandbox.resume(&draft, None).unwrap();
    }
  });
  collector.collect_with_grace(Duration::ZERO).unwrap();
  assert_eq!(sandbox.drafted().unwrap(), None, "the hook ran");
  assert!(
    testing::object_path(&collector, &id).exists(),
    "the draft's file was collected"
  );
  assert_eq!(sandbox.read_file("/swapped.txt").unwrap(), text);
}

#[test]
fn cancelled_effect_history_preserves_filesystem_draft_through_reopen_and_collection() {
  let dir = tempfile::tempdir().unwrap();
  let (draft, files) = {
    let store = DirStore::open(dir.path()).unwrap();
    let log = store.manifests("cancel").unwrap();
    let draft = cancellation_draft(Arc::new(log.clone()));
    let sandbox = Sandbox::builder()
      .root(
        pocket_vfs::MemoryStore::durable(pocket_abi::MountCaps::VERSIONED, store.clone())
          .open(),
      )
      .manifests(log.clone())
      .build()
      .unwrap();
    sandbox
      .write_file("/saved", b"saved independently", pocket_abi::mode::FILE)
      .unwrap();
    sandbox.flush().unwrap();
    let files = fs::read(testing::filesystem_draft_path(&log)).unwrap();
    log.cancel_draft(&draft.id).wait().unwrap();
    assert_eq!(
      fs::read(testing::filesystem_draft_path(&log)).unwrap(),
      files
    );
    assert_eq!(log.head().wait().unwrap(), None);
    assert_eq!(log.undelivered().wait().unwrap(), []);
    (draft, files)
  };
  let store = DirStore::open(dir.path()).unwrap();
  store.collect_with_grace(Duration::ZERO).unwrap();
  let log = store.manifests("cancel").unwrap();
  assert_eq!(
    fs::read(testing::filesystem_draft_path(&log)).unwrap(),
    files
  );
  let cancelled = log.draft().wait().unwrap().unwrap();
  assert!(cancelled.cancelled);
  assert_eq!(cancelled.effects, draft.effects);
  let sandbox = Sandbox::builder()
    .root(
      pocket_vfs::MemoryStore::durable(pocket_abi::MountCaps::VERSIONED, store).open(),
    )
    .manifests(log.clone())
    .recover_filesystem(true)
    .build()
    .unwrap();
  assert_eq!(sandbox.read_file("/saved").unwrap(), b"saved independently");
  assert_eq!(
    sandbox.read_file("/uncommitted").unwrap_err().errno,
    Errno::Enoent
  );
  assert_eq!(sandbox.swap_in(&draft).unwrap_err().errno, Errno::Estale);
  assert_eq!(
    fs::read(testing::filesystem_draft_path(&log)).unwrap(),
    files
  );
  let committed = sandbox.commit().unwrap();
  assert_eq!(committed.effects, draft.effects);
  assert_eq!(committed.outbox, []);
  assert_eq!(log.draft().wait().unwrap(), None);
}

#[test]
fn a_failed_manifest_sync_says_the_generation_may_be_linked_without_requeuing_outbox() {
  #[derive(Clone, Default)]
  struct Publisher(Arc<Mutex<Vec<String>>>);
  impl Host for Publisher {
    fn tools(&self) -> Vec<pocket_abi::ToolDescriptor> {
      vec![pocket_abi::ToolDescriptor::new(
        "publish",
        [pocket_abi::Effect::Staged],
      )]
    }
    fn call(
      &self,
      _caller: &Caller,
      _name: &str,
      value: pocket_contracts::VmBuffer<pocket_abi::Json>,
      _effect: pocket_abi::Effect,
    ) -> Op<serde_json::Value> {
      Op::ok(value.to_value().expect("arguments are JSON"))
    }
    fn publish(&self, _entry: &OutboxEntry, key: &str) -> Op<()> {
      self.0.lock().unwrap().push(key.to_owned());
      Op::ok(())
    }
  }
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let manifests = store.manifests("linked").unwrap();
  let publisher = Publisher::default();
  let sandbox = Sandbox::builder()
    .manifests(manifests.clone())
    .host(publisher.clone())
    .build()
    .unwrap();
  sandbox
    .request(pocket_abi::Request::Call {
      name: "publish".into(),
      arguments: serde_json::Value::Null.into(),
      effect: Some(pocket_abi::Effect::Staged),
    })
    .unwrap();
  let generations = testing::generations_dir(&manifests);
  testing::fail(&generations);
  let error = sandbox.commit().unwrap_err();
  testing::heal(&generations);
  assert_eq!(error.errno, Errno::Eio);
  assert_eq!(sandbox.head().unwrap().unwrap().outbox.len(), 1);
  assert!(
    sandbox.outbox().is_empty(),
    "a visible generation owns its outbox even when its sync fails"
  );
  manifests.confirm(1).wait().unwrap();
  assert_eq!(sandbox.head().unwrap().unwrap().generation, 1);
  sandbox.checkout(&sandbox.head().unwrap().unwrap()).unwrap();
  let next = sandbox.commit().unwrap();
  assert_eq!(next.generation, 2);
  assert_eq!(next.outbox, Vec::<OutboxEntry>::new());
  assert_eq!(sandbox.deliver().unwrap().len(), 1);
  assert_eq!(publisher.0.lock().unwrap().len(), 1);
}

/// A draft whose directory sync fails is in the slot all the same, so the
/// sandbox counts it as its own: the next commit records its effect once,
/// not once from the sandbox and again from the slot.
#[test]
fn a_draft_whose_sync_fails_is_still_the_sandboxs_own() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("agent").unwrap();
  let sandbox = Sandbox::builder()
    .root(
      pocket_vfs::MemoryStore::durable(pocket_abi::MountCaps::VERSIONED, store.clone())
        .open(),
    )
    .manifests(log.clone())
    .host(pocket_sandbox::testing::Messages)
    .build()
    .unwrap();
  sandbox.commit().unwrap();
  sandbox
    .request(pocket_abi::Request::Call {
      name: "messages.post".into(),
      arguments: serde_json::json!({"message": "once"}).into(),
      effect: None,
    })
    .unwrap();

  let context = testing::generations_dir(&log).parent().unwrap().to_owned();
  testing::fail(&context);
  let error = sandbox
    .draft(vec![ProcessImage::root("image")])
    .unwrap_err();
  testing::heal(&context);
  assert_eq!(error.errno, Errno::Eio);
  assert!(error.message.contains("is in the slot"), "{error:?}");
  let saved = log.draft().wait().unwrap().expect("the draft is visible");
  assert_eq!(saved.effects.len(), 1);

  let manifest = sandbox.commit().unwrap();
  assert_eq!(manifest.effects.len(), 1, "{:?}", manifest.effects);
  assert_eq!(log.draft().wait().unwrap(), None);
}
