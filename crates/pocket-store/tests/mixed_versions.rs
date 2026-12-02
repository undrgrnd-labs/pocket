//! A store shared by binaries of different versions: what this one does
//! with records a newer one wrote, edited here into the files as a newer
//! version would write them.

use std::fs::{self, File};
use std::path::{Path, PathBuf};
use std::time::Duration;

use pocket_abi::{Effect, Errno, Request};
use pocket_contracts::OutboxEntry;
use pocket_store::{
  DirManifests, DirStore, Draft, EffectRecord, HeldCall, Manifest, Manifests,
  ProcessImage, Retention, SavedReply,
};
use pocket_vfs::Objects;
use serde_json::{Value, json};

fn generation_path(store: &DirStore, context: &str, generation: u64) -> PathBuf {
  store
    .root()
    .join("contexts")
    .join(context)
    .join("generations")
    .join(format!("{generation:020}.json"))
}

fn draft_path(store: &DirStore, context: &str) -> PathBuf {
  store.root().join("contexts").join(context).join("draft")
}

fn read_json(path: &Path) -> Value {
  serde_json::from_slice(&fs::read(path).unwrap()).unwrap()
}

/// Rewrites the JSON in `path` with `change` made to it.
fn edit(path: &Path, change: impl FnOnce(&mut Value)) {
  let mut value = read_json(path);
  change(&mut value);
  fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn put(store: &DirStore, data: &[u8]) -> String {
  store.put(data.to_vec()).wait().unwrap()
}

fn exists(store: &DirStore, id: &str) -> bool {
  store
    .root()
    .join("objects")
    .join(&id[..2])
    .join(&id[2..])
    .exists()
}

fn effect(name: &str) -> EffectRecord {
  EffectRecord::new(
    &Request::Call {
      name: name.into(),
      arguments: json!({"to": name}).into(),
      effect: None,
    },
    Effect::Immediate { idempotent: false },
  )
}

fn entry(sequence: u64) -> OutboxEntry {
  OutboxEntry {
    sequence,
    tool: "messages.post".into(),
    arguments: json!({"message": sequence}).into(),
    receipt: Value::Null.into(),
    key: None,
  }
}

fn held() -> HeldCall {
  HeldCall {
    pid: 1,
    call: 7,
    ticket: 1,
    request: Request::Call {
      name: "approve".into(),
      arguments: json!({"amount": 5}).into(),
      effect: None,
    },
  }
}

fn manifest(generation: u64) -> Manifest {
  Manifest {
    format: Manifest::FORMAT,
    generation,
    ..Manifest::default()
  }
}

fn draft(base: Option<u64>) -> Draft {
  Draft {
    format: Draft::FORMAT,
    id: "d1".into(),
    cancelled: false,
    base,
    mounts: Vec::new(),
    images: vec![ProcessImage::root("image")],
    held: vec![held()],
    outbox: vec![entry(4)],
    sequence: 4,
    effects: vec![effect("in.draft")],
    calls: Vec::new(),
    timers: Vec::new(),
    replies: Vec::new(),
    reads: Vec::new(),
    kernel: None,
  }
}

/// A log with generations 1 to 3, the first holding an effect that a prune
/// to the last two moves into generation 2.
fn three_generations(store: &DirStore, context: &str) -> DirManifests {
  let log = store.manifests(context).unwrap();
  let mut first = manifest(1);
  first.effects = vec![effect("first")];
  log.swap(None, first).wait().unwrap();
  log.swap(Some(1), manifest(2)).wait().unwrap();
  log.swap(Some(2), manifest(3)).wait().unwrap();
  log
}

/// Holds a lease's lock, as a live process does, with `roots` as its roots
/// file.
fn live_lease(store: &DirStore, roots: &Value) -> File {
  let leases = store.root().join("leases");
  let lock = File::create(leases.join("newer-1.lock")).unwrap();
  lock.lock().unwrap();
  fs::write(
    leases.join("newer-1.roots"),
    serde_json::to_vec(roots).unwrap(),
  )
  .unwrap();
  lock
}

fn collect(store: &DirStore) -> pocket_store::Collected {
  store.collect_with_grace(Duration::ZERO).unwrap()
}

// A guest string in a record a newer version wrote.

#[test]
fn a_guest_string_naming_a_malformed_page_table_does_not_stop_a_collection() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  // A guest can store any bytes as a file, and knows their id.
  let planted = put(&store, b"PKPAGES1 but not a page table");
  let garbage = put(&store, b"named by nothing");
  three_generations(&store, "tenant");
  // The guest puts the id in a held call's arguments, and a newer version
  // commits it.
  edit(&generation_path(&store, "tenant", 3), |value| {
    value["format"] = (Manifest::FORMAT + 1).into();
    value["held"] = json!([{
      "pid": 1, "call": 1, "ticket": 1,
      "request": {"op": "call", "name": "t", "arguments": {"x": planted}},
    }]);
  });
  three_generations(&store, "other");

  let collected = collect(&store);
  assert_eq!(collected.newer, ["tenant"]);
  assert!(exists(&store, &planted));
  assert!(!exists(&store, &garbage));
}

#[test]
fn a_guest_string_naming_a_tree_with_missing_pages_does_not_stop_a_collection() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let missing = "0".repeat(64);
  let planted = put(
    &store,
    format!(r#"{{"format":2,"pages":[{{"object":"{missing}","nodes":[]}}]}}"#).as_bytes(),
  );
  let log = three_generations(&store, "tenant");
  drop(log);
  edit(&generation_path(&store, "tenant", 2), |value| {
    value["attachments"] = json!({"note": planted});
  });

  let collected = collect(&store);
  assert_eq!(collected.newer, ["tenant"]);
  assert!(exists(&store, &planted));
}

// Fields this version doesn't know, in records a collection reads.

#[test]
fn a_collection_keeps_what_a_draft_names_in_a_field_this_version_lacks() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let named = put(&store, b"named by a draft's newer field");
  let log = store.manifests("agent").unwrap();
  log.save_draft(draft(None)).wait().unwrap();
  edit(&draft_path(&store, "agent"), |value| {
    value["snapshots"] = json!([{"tree": named}]);
  });

  let collected = collect(&store);
  assert_eq!(collected.newer, ["agent"]);
  assert!(exists(&store, &named));
}

#[test]
fn a_collection_keeps_what_a_live_lease_names_in_a_field_this_version_lacks() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let named = put(&store, b"parked by a newer process");
  let _lock = live_lease(
    &store,
    &json!({"objects": [], "generations": [], "trees": [], "parked": [named]}),
  );

  collect(&store);
  assert!(exists(&store, &named));
}

#[test]
fn a_collection_keeps_an_object_a_newer_record_names_by_a_map_key() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let named = put(&store, b"named by a key");
  three_generations(&store, "agent");
  edit(&generation_path(&store, "agent", 3), |value| {
    value["format"] = (Manifest::FORMAT + 1).into();
    value["byId"] = json!({ named.clone(): {"pinned": true} });
  });

  collect(&store);
  assert!(exists(&store, &named));
}

// Fields this version doesn't know, in records it copies or rewrites.

/// Every level of a generation that can grow, with a field no version of
/// this format has.
fn extend_generation(value: &mut Value) {
  value["attestation"] = json!({"signer": "host-7"});
  for list in ["effects", "outbox", "held"] {
    for item in value[list].as_array_mut().unwrap() {
      item["future"] = json!({"list": list});
    }
  }
  value["held"][0]["request"]["priority"] = json!("high");
}

#[test]
fn a_fork_carries_fields_this_version_does_not_know() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("parent").unwrap();
  let mut first = manifest(1);
  first.effects = vec![effect("first")];
  first.outbox = vec![entry(1)];
  first.held = vec![held()];
  log.swap(None, first).wait().unwrap();
  let path = generation_path(&store, "parent", 1);
  edit(&path, extend_generation);
  let mut expected = read_json(&path);
  expected["outbox"] = json!([]);

  log.fork("child").unwrap();
  assert_eq!(read_json(&generation_path(&store, "child", 1)), expected);
}

#[test]
fn a_promotion_carries_fields_this_version_does_not_know() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let parent = store.manifests("parent").unwrap();
  parent.swap(None, manifest(1)).wait().unwrap();
  let child = parent.fork("child").unwrap();
  let mut second = manifest(2);
  second.effects = vec![effect("in.child")];
  second.outbox = vec![entry(1)];
  second.held = vec![held()];
  child.swap(Some(1), second).wait().unwrap();
  let path = generation_path(&store, "child", 2);
  edit(&path, extend_generation);
  let written = read_json(&path);

  parent.promote(&child).unwrap();
  let promoted = read_json(&generation_path(&store, "parent", 2));
  assert_eq!(promoted["attestation"], written["attestation"]);
  assert_eq!(promoted["effects"], written["effects"]);
  assert_eq!(promoted["held"], written["held"]);
  assert_eq!(
    promoted["outbox"][0]["future"],
    written["outbox"][0]["future"]
  );
}

#[test]
fn a_prune_carries_fields_this_version_does_not_know_in_folded_effects() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = three_generations(&store, "agent");
  edit(&generation_path(&store, "agent", 1), |value| {
    value["effects"][0]["cost"] = json!(3);
  });
  let folded = read_json(&generation_path(&store, "agent", 1))["effects"].clone();

  assert_eq!(log.prune(Retention::last(2)).unwrap(), [1]);
  assert_eq!(
    read_json(&generation_path(&store, "agent", 2))["effects"],
    folded
  );
}

#[test]
fn a_prune_carries_fields_a_newer_version_wrote_that_look_like_old_ones() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = three_generations(&store, "agent");
  let path = generation_path(&store, "agent", 2);
  edit(&path, |value| {
    value["input"] = json!({"q": "not the old effect field"});
    value["quorum"] = json!([]);
    value["limits"] = json!({});
  });
  let before = read_json(&path);

  match log.prune(Retention::last(2)) {
    Ok(dropped) => {
      assert_eq!(dropped, [1]);
      let after = read_json(&path);
      for key in ["input", "quorum", "limits"] {
        assert_eq!(after[key], before[key], "{key}");
      }
    }
    Err(error) => assert_eq!(error.errno, Errno::Enosys, "{error:?}"),
  }
}

#[test]
fn cancelling_a_draft_carries_fields_this_version_does_not_know() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("agent").unwrap();
  log.save_draft(draft(None)).wait().unwrap();
  let path = draft_path(&store, "agent");
  edit(&path, |value| {
    value["attestation"] = json!({"signer": "host-7"});
    value["effects"][0]["cost"] = json!(3);
  });
  let before = read_json(&path);

  assert!(log.cancel_draft("d1").wait().unwrap());
  let after = read_json(&path);
  assert_eq!(after["cancelled"], json!(true));
  assert_eq!(after["attestation"], before["attestation"]);
  assert_eq!(after["effects"], before["effects"]);
}

#[test]
fn saving_a_reply_carries_fields_this_version_does_not_know() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("agent").unwrap();
  log.save_draft(draft(None)).wait().unwrap();
  let path = draft_path(&store, "agent");
  edit(&path, |value| {
    value["attestation"] = json!({"signer": "host-7"});
  });

  let reply = SavedReply {
    pid: 1,
    call: 3,
    result: Ok(pocket_abi::Reply::Count(1)),
  };
  assert!(log.save_reply("d1", reply).wait().unwrap());
  let after = read_json(&path);
  let draft = after.get("draft").unwrap_or(&after);
  assert_eq!(draft["attestation"], json!({"signer": "host-7"}));
}

#[test]
fn a_draft_a_newer_version_wrote_is_not_taken_or_replaced() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("agent").unwrap();
  log.save_draft(draft(None)).wait().unwrap();
  let path = draft_path(&store, "agent");
  edit(&path, |value| {
    value["format"] = json!(Draft::CANCELLED_FORMAT + 1);
  });
  let before = fs::read(&path).unwrap();

  for result in [
    log.take_draft("d1").wait().map(drop),
    log.cancel_draft("d1").wait().map(drop),
    log.clear_draft().wait(),
    log.save_draft(draft(None)).wait(),
    log.swap(None, manifest(1)).wait(),
  ] {
    let error = result.unwrap_err();
    assert_eq!(error.errno, Errno::Enosys, "{error:?}");
  }
  assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn a_generation_a_newer_version_wrote_is_not_forked_or_pruned() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = three_generations(&store, "agent");
  for generation in [1, 3] {
    edit(&generation_path(&store, "agent", generation), |value| {
      value["format"] = json!(Manifest::FORMAT + 1);
    });
  }
  assert_eq!(log.fork("child").unwrap_err().errno, Errno::Enosys);
  assert_eq!(log.fork_at("other", 1).unwrap_err().errno, Errno::Enosys);
  assert_eq!(
    log.prune(Retention::last(2)).unwrap_err().errno,
    Errno::Enosys
  );
  assert_eq!(log.generations().unwrap(), [1, 2, 3]);
}
