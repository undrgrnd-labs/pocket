//! Records as each version of the store's formats wrote them, kept in
//! `tests/fixtures`: what this version writes, the shapes earlier versions
//! wrote that it still reads, and records a newer version might write, with
//! fields this one doesn't know at every level and formats past the ones it
//! reads.
//!
//! `POCKET_WRITE_FIXTURES=1 cargo test -p pocket-store --test fixtures`
//! writes the current fixtures again, for a deliberate change to the format.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pocket_abi::{
  Body, Effect, Errno, Isolation, MountCaps, Reply, Request, ResponseMode, Timestamp,
};
use pocket_contracts::OutboxEntry;
use pocket_store::{
  CallRecord, DirManifests, DirStore, Draft, EffectRecord, FsDraft, HeldCall,
  KERNEL_STATE_VERSION, KernelState, Manifest, Manifests, MountRecovery, MountVersion,
  PipeState, ProcessImage, Retention, SavedReply, Timer,
};
use pocket_vfs::{Objects, Version, object_id};
use serde_json::{Value, json};

fn fixtures() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures")
}

fn fixture(name: &str) -> Vec<u8> {
  fs::read(fixtures().join(name)).unwrap_or_else(|error| panic!("{name}: {error}"))
}

fn fixture_json(name: &str) -> Value {
  serde_json::from_slice(&fixture(name)).unwrap()
}

/// The contents of the objects the fixtures name in fields this version
/// doesn't know, and in formats it doesn't read.
const NAMED: [&[u8]; 4] = [
  b"fixture attachment",
  b"fixture keyed",
  b"fixture snapshot",
  b"fixture lease",
];

fn mount() -> MountVersion {
  MountVersion {
    path: "/work".into(),
    version: Some(Version(object_id(b"fixture tree"))),
    recovery: Some(MountRecovery {
      id: "/work".into(),
      provider: "memory".into(),
      provider_version: 1,
      caps: MountCaps::VERSIONED,
    }),
  }
}

fn fetch() -> Request {
  Request::Fetch {
    method: "POST".into(),
    url: "https://example.com/hook".into(),
    headers: vec![("content-type".into(), "text/plain".into())],
    body: Body::Bytes(b"hi".to_vec()),
    response: ResponseMode::Buffered,
    effect: None,
  }
}

fn held() -> Vec<HeldCall> {
  vec![
    HeldCall {
      pid: 1,
      call: 7,
      ticket: 3,
      request: fetch(),
    },
    HeldCall {
      pid: 1,
      call: 8,
      ticket: 4,
      request: Request::Write {
        fd: 3,
        offset: None,
        data: vec![0, 255],
      },
    },
  ]
}

fn effects() -> Vec<EffectRecord> {
  let mut post = EffectRecord::new(
    &Request::Call {
      name: "messages.post".into(),
      arguments: json!({"to": "ops"}).into(),
      effect: None,
    },
    Effect::Immediate { idempotent: false },
  );
  post.count = 2;
  vec![
    post,
    EffectRecord::new(&fetch(), Effect::Immediate { idempotent: true }),
  ]
}

fn outbox() -> Vec<OutboxEntry> {
  vec![OutboxEntry {
    sequence: 2,
    tool: "tickets.open".into(),
    arguments: json!({"title": "fixture"}).into(),
    receipt: json!({"id": 9}).into(),
    key: None,
  }]
}

fn kernel() -> KernelState {
  KernelState {
    version: KERNEL_STATE_VERSION,
    runtime: None,
    processes: Vec::new(),
    files: Vec::new(),
    pipes: vec![PipeState {
      id: 1,
      bytes: b"buffered".to_vec(),
      readers: 1,
      writers: 1,
      stdio: Some(1),
    }],
    orphans: Vec::new(),
  }
}

/// `manifest-2.json`: a checkpoint, as this version writes it.
fn manifest() -> Manifest {
  Manifest {
    format: Manifest::FORMAT,
    generation: 1,
    mounts: vec![mount()],
    outbox: outbox(),
    held: held(),
    images: vec![ProcessImage::root(object_id(b"fixture image"))],
    fences: Vec::new(),
    effects: effects(),
    kernel: Some(kernel()),
    trusted_wasm: vec![object_id(b"fixture wasm")],
  }
}

/// `draft-2.json`: a draft whose replies are in it, which this version
/// writes when no reply has arrived yet.
fn draft() -> Draft {
  let mut call = CallRecord::new(1, 9, &fetch(), false);
  call.effect = Some(Effect::Read {
    isolation: Isolation::Live,
  });
  Draft {
    format: Draft::FORMAT,
    id: "fixture-draft".into(),
    cancelled: false,
    base: Some(1),
    mounts: vec![mount()],
    images: vec![ProcessImage::root(object_id(b"fixture image"))],
    held: held(),
    outbox: outbox(),
    sequence: 2,
    effects: effects(),
    calls: vec![call],
    timers: vec![Timer {
      pid: 1,
      deadline: Timestamp {
        seconds: 1_800_000_000,
        nanos: 5,
      },
    }],
    replies: Vec::new(),
    reads: Vec::new(),
    kernel: Some(kernel()),
  }
}

/// The reply in `draft-2-earlier.json`, which earlier versions kept in the
/// draft itself.
fn reply() -> SavedReply {
  SavedReply {
    pid: 1,
    call: 9,
    result: Ok(Reply::Response {
      status: 200,
      headers: Vec::new(),
      body: b"ok".to_vec(),
    }),
  }
}

/// `filesystem-draft-1.json`.
fn filesystem_draft() -> FsDraft {
  FsDraft {
    format: FsDraft::FORMAT,
    base: Some(1),
    mounts: vec![mount()],
    reads: Vec::new(),
  }
}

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

fn exists(store: &DirStore, id: &str) -> bool {
  store
    .root()
    .join("objects")
    .join(&id[..2])
    .join(&id[2..])
    .exists()
}

/// A store whose context `context` holds `generation` as its only
/// generation, and the objects in [`NAMED`].
fn store_with(dir: &Path, context: &str, generation: &str) -> (DirStore, DirManifests) {
  let store = DirStore::open(dir).unwrap();
  let log = store.manifests(context).unwrap();
  fs::write(generation_path(&store, context, 1), fixture(generation)).unwrap();
  for data in NAMED {
    store.put(data.to_vec()).wait().unwrap();
  }
  (store, log)
}

#[test]
fn this_version_writes_the_current_fixtures_byte_for_byte() {
  let written = [
    ("manifest-2.json", serde_json::to_vec(&manifest()).unwrap()),
    ("draft-2.json", serde_json::to_vec(&draft()).unwrap()),
    (
      "filesystem-draft-1.json",
      serde_json::to_vec(&filesystem_draft()).unwrap(),
    ),
  ];
  if std::env::var_os("POCKET_WRITE_FIXTURES").is_some() {
    for (name, data) in &written {
      fs::write(fixtures().join(name), data).unwrap();
    }
  }
  for (name, data) in &written {
    assert_eq!(
      String::from_utf8_lossy(&fixture(name)),
      String::from_utf8_lossy(data),
      "{name}"
    );
  }

  // And the store writes them so.
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("agent").unwrap();
  log.swap(None, manifest()).wait().unwrap();
  assert_eq!(
    fs::read(generation_path(&store, "agent", 1)).unwrap(),
    fixture("manifest-2.json")
  );
  log.save_draft(draft()).wait().unwrap();
  assert_eq!(
    fs::read(draft_path(&store, "agent")).unwrap(),
    fixture("draft-2.json")
  );
  log
    .save_filesystem_draft(filesystem_draft())
    .wait()
    .unwrap();
  assert_eq!(
    fs::read(store.root().join("contexts/agent/filesystem-draft")).unwrap(),
    fixture("filesystem-draft-1.json")
  );
}

#[test]
fn every_fixture_reads_as_what_it_holds() {
  let dir = tempfile::tempdir().unwrap();
  for name in [
    "manifest-2.json",
    "manifest-2-earlier.json",
    "manifest-2-extended.json",
  ] {
    let (_, log) = store_with(&dir.path().join(name), "agent", name);
    assert_eq!(log.head().wait().unwrap().unwrap(), manifest(), "{name}");
  }
  let (_, log) = store_with(&dir.path().join("1"), "agent", "manifest-1.json");
  let old = log.head().wait().unwrap().unwrap();
  assert_eq!(old.format, 1);
  assert_eq!(old.held, held());
  assert_eq!(old.mounts[0].recovery, None);

  let mut earlier = draft();
  earlier.replies = vec![reply()];
  for (name, expected) in [
    ("draft-2.json", draft()),
    ("draft-2-earlier.json", earlier),
    ("draft-2-extended.json", draft()),
  ] {
    let store = DirStore::open(dir.path().join(name)).unwrap();
    let log = store.manifests("agent").unwrap();
    fs::write(draft_path(&store, "agent"), fixture(name)).unwrap();
    assert_eq!(log.draft().wait().unwrap().unwrap(), expected, "{name}");
  }
  let store = DirStore::open(dir.path().join("cancelled")).unwrap();
  let log = store.manifests("agent").unwrap();
  fs::write(
    draft_path(&store, "agent"),
    fixture("draft-3-cancelled.json"),
  )
  .unwrap();
  let cancelled = log.draft().wait().unwrap().unwrap();
  assert!(cancelled.cancelled);
  assert_eq!(cancelled.effects, effects());

  for name in [
    "filesystem-draft-1.json",
    "filesystem-draft-1-extended.json",
  ] {
    let store = DirStore::open(dir.path().join(name)).unwrap();
    let log = store.manifests("agent").unwrap();
    log.swap(None, manifest()).wait().unwrap();
    fs::write(
      store.root().join("contexts/agent/filesystem-draft"),
      fixture(name),
    )
    .unwrap();
    assert_eq!(
      log.filesystem_draft().wait().unwrap().unwrap(),
      filesystem_draft(),
      "{name}"
    );
  }
}

#[test]
fn records_a_newer_version_wrote_read_as_a_clear_error() {
  let dir = tempfile::tempdir().unwrap();
  let (store, log) = store_with(dir.path(), "agent", "manifest-3.json");
  let error = log.head().wait().unwrap_err();
  assert_eq!(error.errno, Errno::Eio);
  assert!(
    error.message.contains("manifest format 3 is not supported"),
    "{error:?}"
  );

  fs::write(draft_path(&store, "agent"), fixture("draft-4.json")).unwrap();
  let error = log.draft().wait().unwrap_err();
  assert!(
    error.message.contains("draft format 4 is not supported"),
    "{error:?}"
  );

  fs::write(
    store.root().join("contexts/agent/filesystem-draft"),
    fixture("filesystem-draft-2.json"),
  )
  .unwrap();
  let error = log.filesystem_draft().wait().unwrap_err();
  assert!(
    error
      .message
      .contains("filesystem draft format 2 is not supported"),
    "{error:?}"
  );
}

/// Each of `paths` in `value`, as JSON pointers.
fn at<'a>(value: &'a Value, paths: &[&str]) -> Vec<&'a Value> {
  paths
    .iter()
    .map(|path| {
      value
        .pointer(path)
        .unwrap_or_else(|| panic!("{path} in {value}"))
    })
    .collect()
}

/// The fields `manifest-2-extended.json` and `draft-2-extended.json` hold
/// that no version of their format has, which every copy keeps.
const EXTENDED: &[&str] = &[
  "/attachments",
  "/mounts/0/snapshot",
  "/mounts/0/recovery/region",
  "/mounts/0/recovery/caps/quota",
  "/outbox/0/deadline",
  "/held/0/approver",
  "/held/0/request/priority",
  "/held/1/request/sparse",
  "/images/0/compression",
  "/effects/0/cost",
  "/effects/0/arguments/redacted",
  "/effects/0/effect/region",
  "/kernel/limits",
  "/kernel/pipes/0/byId",
];

#[test]
fn a_fork_keeps_every_field_this_version_does_not_know() {
  let dir = tempfile::tempdir().unwrap();
  let (store, log) = store_with(dir.path(), "agent", "manifest-2-extended.json");
  let extended = fixture_json("manifest-2-extended.json");

  log.fork("child").unwrap();
  let child = serde_json::from_slice::<Value>(
    &fs::read(generation_path(&store, "child", 1)).unwrap(),
  )
  .unwrap();
  let mut expected = extended.clone();
  expected["outbox"] = json!([]);
  assert_eq!(child, expected);
  log.fork_at("other", 1).unwrap();
  let other = serde_json::from_slice::<Value>(
    &fs::read(generation_path(&store, "other", 1)).unwrap(),
  )
  .unwrap();
  assert_eq!(other, expected);
}

#[test]
fn a_promotion_keeps_every_field_this_version_does_not_know() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let parent = store.manifests("parent").unwrap();
  let mut first = manifest();
  first.outbox.clear();
  parent.swap(None, first).wait().unwrap();
  let child = parent.fork("child").unwrap();
  // The fork's second generation, as a newer version wrote it.
  let mut extended = fixture_json("manifest-2-extended.json");
  extended["generation"] = json!(2);
  fs::write(
    generation_path(&store, "child", 2),
    serde_json::to_vec(&extended).unwrap(),
  )
  .unwrap();

  let promotion = parent.promote(&child).unwrap();
  assert_eq!(promotion.manifest.generation, 2);
  let promoted = serde_json::from_slice::<Value>(
    &fs::read(generation_path(&store, "parent", 2)).unwrap(),
  )
  .unwrap();
  assert_eq!(at(&promoted, EXTENDED), at(&extended, EXTENDED));
  // The outbox entry is renumbered and keyed as the child's.
  assert_eq!(promoted["outbox"][0]["sequence"], json!(1));
  assert!(
    promoted["outbox"][0]["key"]
      .as_str()
      .unwrap()
      .starts_with("child:")
  );
}

#[test]
fn a_prune_keeps_every_field_this_version_does_not_know() {
  let dir = tempfile::tempdir().unwrap();
  let (store, log) = store_with(dir.path(), "agent", "manifest-2-extended.json");
  let extended = fixture_json("manifest-2-extended.json");
  // Two later generations as extended as the first, with nothing in their
  // outboxes, so the first is dropped and its effects move to the second.
  for generation in [2, 3] {
    let mut later = extended.clone();
    later["generation"] = json!(generation);
    later["outbox"] = json!([]);
    later["effects"] = json!([]);
    fs::write(
      generation_path(&store, "agent", generation),
      serde_json::to_vec(&later).unwrap(),
    )
    .unwrap();
  }
  log.delivered(1, 2).wait().unwrap();

  assert_eq!(log.prune(Retention::last(2)).unwrap(), [1]);
  let second = serde_json::from_slice::<Value>(
    &fs::read(generation_path(&store, "agent", 2)).unwrap(),
  )
  .unwrap();
  let mut expected = extended.clone();
  expected["generation"] = json!(2);
  expected["outbox"] = json!([]);
  assert_eq!(second, expected);
}

#[test]
fn a_draft_keeps_every_field_this_version_does_not_know_when_cancelled_or_given_a_reply()
{
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let log = store.manifests("agent").unwrap();
  let mut first = manifest();
  first.outbox.clear();
  log.swap(None, first).wait().unwrap();
  let path = draft_path(&store, "agent");
  let extended = fixture_json("draft-2-extended.json");

  fs::write(&path, fixture("draft-2-extended.json")).unwrap();
  assert!(log.save_reply("fixture-draft", reply()).wait().unwrap());
  let stored = serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
  let mut expected = extended.clone();
  expected["replies"] = json!([]);
  assert_eq!(stored["draft"], expected);
  let mut with_reply = draft();
  with_reply.replies = vec![reply()];
  assert_eq!(log.draft().wait().unwrap().unwrap(), with_reply);

  fs::write(&path, fixture("draft-2-extended.json")).unwrap();
  assert!(log.cancel_draft("fixture-draft").wait().unwrap());
  let cancelled = serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap();
  assert_eq!(cancelled["cancelled"], json!(true));
  assert_eq!(cancelled["attachments"], extended["attachments"]);
  assert_eq!(cancelled["effects"], extended["effects"]);
}

#[test]
fn every_writer_refuses_a_record_a_newer_version_wrote_and_leaves_it_as_it_was() {
  let dir = tempfile::tempdir().unwrap();
  let (store, log) = store_with(dir.path(), "agent", "manifest-3.json");
  let generation = generation_path(&store, "agent", 1);
  let before = fs::read(&generation).unwrap();
  assert_eq!(log.fork("child").unwrap_err().errno, Errno::Enosys);
  // A generation after it, so a prune would drop and fold it.
  let mut next = manifest();
  next.generation = 2;
  next.outbox.clear();
  fs::write(
    generation_path(&store, "agent", 2),
    serde_json::to_vec(&next).unwrap(),
  )
  .unwrap();
  for error in [
    log.fork_at("other", 1).map(drop).unwrap_err(),
    log.prune(Retention::last(1)).map(drop).unwrap_err(),
  ] {
    assert_eq!(error.errno, Errno::Enosys, "{error:?}");
  }
  assert_eq!(fs::read(&generation).unwrap(), before);

  let parent = store.manifests("parent").unwrap();
  parent.swap(None, manifest()).wait().unwrap();
  let child = parent.fork("young").unwrap();
  fs::write(
    generation_path(&store, "young", 2),
    fixture("manifest-3.json"),
  )
  .unwrap();
  assert_eq!(parent.promote(&child).unwrap_err().errno, Errno::Enosys);
  assert_eq!(parent.generations().unwrap(), [1]);

  let path = draft_path(&store, "agent");
  fs::write(&path, fixture("draft-4.json")).unwrap();
  for error in [
    log
      .take_draft("fixture-draft")
      .wait()
      .map(drop)
      .unwrap_err(),
    log
      .cancel_draft("fixture-draft")
      .wait()
      .map(drop)
      .unwrap_err(),
    log
      .save_reply("fixture-draft", reply())
      .wait()
      .map(drop)
      .unwrap_err(),
    log.save_draft(draft()).wait().unwrap_err(),
    log.clear_draft().wait().unwrap_err(),
    log.swap(Some(2), manifest()).wait().unwrap_err(),
  ] {
    assert_eq!(error.errno, Errno::Enosys, "{error:?}");
  }
  assert_eq!(fs::read(&path).unwrap(), fixture("draft-4.json"));
}

#[test]
fn a_collection_never_fails_on_a_fixture_and_keeps_what_each_names() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  for data in NAMED {
    store.put(data.to_vec()).wait().unwrap();
  }
  let garbage = store.put(b"named by nothing".to_vec()).wait().unwrap();
  let generations = [
    "manifest-1.json",
    "manifest-2.json",
    "manifest-2-earlier.json",
    "manifest-2-extended.json",
    "manifest-3.json",
  ];
  for (index, name) in generations.iter().enumerate() {
    let context = format!("c{index}");
    store.manifests(&context).unwrap();
    fs::write(generation_path(&store, &context, 1), fixture(name)).unwrap();
  }
  for (name, context) in [("draft-2-extended.json", "c1"), ("draft-4.json", "c2")] {
    fs::write(draft_path(&store, context), fixture(name)).unwrap();
  }
  for (name, context) in [
    ("filesystem-draft-1-extended.json", "c1"),
    ("filesystem-draft-2.json", "c2"),
  ] {
    fs::write(
      store
        .root()
        .join("contexts")
        .join(context)
        .join("filesystem-draft"),
      fixture(name),
    )
    .unwrap();
  }
  // Two live leases a newer process holds.
  let leases = store.root().join("leases");
  let mut locks = Vec::new();
  for name in ["roots-extended.json", "roots-2.json", "roots.json"] {
    let lock = fs::File::create(leases.join(format!("{name}.lock"))).unwrap();
    lock.lock().unwrap();
    fs::write(leases.join(format!("{name}.roots")), fixture(name)).unwrap();
    locks.push(lock);
  }

  let collected = store.collect_with_grace(Duration::ZERO).unwrap();
  assert_eq!(collected.newer, ["c1", "c2", "c3", "c4"]);
  for data in NAMED {
    assert!(
      exists(&store, &object_id(data)),
      "{}",
      String::from_utf8_lossy(data)
    );
  }
  assert!(!exists(&store, &garbage));
}
