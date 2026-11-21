use pocket_abi::{Effect, Errno, Isolation, Kernel, Reply, Request};
use pocket_git::GitStore;
use pocket_sandbox::Sandbox;
use pocket_vfs::{BlockingPool, Offload, Version};
use serde_json::{Value, json};

const REFERENCE: &str = "refs/heads/controls";

fn request(name: &str, value: Option<Value>) -> Request {
  Request::Control {
    path: "/".into(),
    name: name.into(),
    value,
  }
}

fn control(sandbox: &Sandbox, name: &str, value: Option<Value>) -> Value {
  let Reply::Json(value) = sandbox.root().block(request(name, value)).unwrap() else {
    panic!("expected a JSON control reply");
  };
  value
}

fn land_from_guest(contained: bool) {
  let dir = tempfile::tempdir().unwrap();
  let store = GitStore::init(dir.path().join("local.git")).unwrap();
  let builder = Sandbox::builder().root(Offload::new(
    store.checkout(None).unwrap(),
    BlockingPool::threads(),
  ));
  let sandbox = if contained {
    builder.contained()
  } else {
    builder
  }
  .build()
  .unwrap();
  let mut guest = sandbox.root();
  guest
    .block(Request::write_file(
      "/dummy.txt",
      b"local test data".to_vec(),
    ))
    .unwrap();
  let commit = control(&sandbox, "git.commit", None);
  assert_eq!(store.reference(REFERENCE).unwrap(), None);
  let land = request("git.land", Some(json!(REFERENCE)));
  let result = guest.block(land.clone());
  if contained {
    assert_eq!(result.unwrap_err().errno, Errno::Eacces);
    assert_eq!(store.reference(REFERENCE).unwrap(), None);
    assert_eq!(sandbox.request(land).unwrap_err().errno, Errno::Eacces);
    assert_eq!(sandbox.unrecorded(), []);
  } else {
    assert_eq!(result.unwrap(), Reply::Json(commit.clone()));
    assert_eq!(
      store.reference(REFERENCE).unwrap(),
      Some(Version(commit.as_str().unwrap().into()))
    );
    let effects = sandbox.unrecorded();
    assert_eq!(effects.len(), 1);
    assert_eq!(effects[0].opcode, land.opcode());
    assert_eq!(effects[0].name, "control");
    assert_eq!(effects[0].effect, Effect::Immediate { idempotent: false });
    assert_eq!(sandbox.commit().unwrap().effects, effects);
  }
}

#[test]
fn contained_guest_cannot_land_into_shared_repository() {
  land_from_guest(true);
}

#[test]
fn uncontained_guest_can_land_into_shared_repository() {
  land_from_guest(false);
}

#[test]
fn contained_git_controls_keep_reads_commits_and_sync_available() {
  let dir = tempfile::tempdir().unwrap();
  let store = GitStore::init(dir.path().join("local.git")).unwrap();
  let sandbox = Sandbox::builder()
    .root(store.checkout(None).unwrap())
    .contained()
    .build()
    .unwrap();
  assert_eq!(control(&sandbox, "git.base", None), Value::Null);
  assert_eq!(control(&sandbox, "git.message", None), Value::Null);
  let author = json!({"name": "Control test", "email": "control@example.test"});
  assert_eq!(
    control(&sandbox, "git.author", Some(author.clone())),
    author
  );
  assert_eq!(control(&sandbox, "git.author", None), author);
  assert_eq!(
    control(&sandbox, "git.message", Some(json!("local"))),
    "local"
  );
  assert_eq!(control(&sandbox, "git.message", None), "local");
  sandbox.write_file("/dummy.txt", b"local", 0o644).unwrap();
  let commit = control(&sandbox, "git.commit", None);
  assert_eq!(control(&sandbox, "git.base", None), commit);
  let version = Version(commit.as_str().unwrap().into());
  store.land(&version, REFERENCE).unwrap();
  let reader = Sandbox::builder()
    .root(store.checkout(None).unwrap())
    .contained()
    .build()
    .unwrap();
  assert_eq!(control(&reader, "git.sync", Some(json!(REFERENCE))), commit);
  assert_eq!(reader.read_file("/dummy.txt").unwrap(), b"local");
  assert_eq!(store.reference(REFERENCE).unwrap(), Some(version));
  assert_eq!(sandbox.unrecorded(), []);
  assert_eq!(reader.unrecorded(), []);
  let read = Effect::Read {
    isolation: Isolation::Snapshot,
  };
  assert_eq!(sandbox.effects()[0].effect, read);
  assert_eq!(sandbox.effects()[2].effect, Effect::Staged);
  assert_eq!(reader.effects()[0].effect, Effect::Staged);
  let effects = sandbox.effects();
  assert_eq!(
    sandbox
      .root()
      .block(request("git.unknown", None))
      .unwrap_err()
      .errno,
    Errno::Enosys
  );
  assert_eq!(sandbox.effects(), effects);
}
