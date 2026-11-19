//! A contained sandbox refuses every effect that can't be undone.

use std::sync::{Arc, Mutex};

use pocket_abi::{Effect, Errno, MountCaps, Reply, Request, SysResult, ToolDescriptor};
use pocket_sandbox::{Caller, Host, OutboxEntry, Sandbox};
use pocket_vfs::{HostDir, MemoryStore, Op};
use serde_json::{Value, json};

/// One tool that acts at once and one that waits for the commit.
#[derive(Clone, Default)]
struct Desk(Arc<Mutex<Vec<OutboxEntry>>>);

impl Host for Desk {
  fn tools(&self) -> Vec<ToolDescriptor> {
    let tool = |name: &str, effect| ToolDescriptor::new(name, [effect]);
    vec![
      tool("mail.send", Effect::Immediate { idempotent: false }),
      tool("tickets.create", Effect::Staged),
    ]
  }

  fn call(
    &self,
    _caller: &Caller,
    name: &str,
    _arguments: Value,
    _effect: Effect,
  ) -> Op<Value> {
    Op::ok(json!({ "called": name }))
  }

  fn publish(&self, entry: &OutboxEntry, _: &str) -> Op<()> {
    self.0.lock().expect("lock").push(entry.clone());
    Op::ok(())
  }
}

fn write(sandbox: &Sandbox, path: &str) -> SysResult<Reply> {
  sandbox.request(Request::write_file(path, "data"))
}

fn call(sandbox: &Sandbox, name: &str) -> SysResult<Reply> {
  sandbox.request(Request::Call {
    name: name.to_owned(),
    arguments: json!({}),
    effect: None,
  })
}

fn sandbox(outside: &std::path::Path, contained: bool) -> Sandbox {
  let builder = Sandbox::builder()
    .root(MemoryStore::new(MountCaps::VERSIONED).open())
    .mount("/outside", HostDir::writable(outside).expect("host dir"))
    .host(Desk::default());
  let builder = if contained {
    builder.contained()
  } else {
    builder
  };
  builder.build().expect("sandbox")
}

#[test]
fn a_contained_sandbox_refuses_what_it_cannot_undo() {
  let outside = tempfile::tempdir().expect("tempdir");
  std::fs::write(outside.path().join("kept.txt"), "precious").expect("seed");
  let sandbox = sandbox(outside.path(), true);
  assert!(sandbox.vfs().contained());

  write(&sandbox, "/kept.txt").expect("staged writes are fine");
  assert_eq!(
    write(&sandbox, "/outside/leak.txt")
      .expect_err("immediate")
      .errno,
    Errno::Eacces
  );
  assert!(!outside.path().join("leak.txt").exists());
  assert_eq!(
    sandbox
      .read_file("/outside/kept.txt")
      .expect("reads are fine"),
    b"precious"
  );
  for request in [
    Request::Mkdir {
      path: "/outside/dir".into(),
      recursive: false,
      mode: 0o755,
    },
    Request::Remove {
      path: "/outside/kept.txt".into(),
      kind: pocket_abi::RemoveKind::File,
    },
  ] {
    assert_eq!(
      sandbox.request(request).expect_err("immediate").errno,
      Errno::Eacces
    );
  }

  assert!(outside.path().join("kept.txt").exists());
  assert_eq!(
    call(&sandbox, "mail.send").expect_err("immediate").errno,
    Errno::Eacces
  );
  call(&sandbox, "tickets.create").expect("staged calls queue");
  assert_eq!(sandbox.outbox().len(), 1);
  assert!(
    sandbox
      .effects()
      .iter()
      .all(|record| !matches!(record.effect, Effect::Immediate { .. }))
  );
  sandbox.commit().expect("everything here can be committed");
}

#[test]
fn a_contained_sandbox_cannot_deliver_its_own_outbox() {
  let outside = tempfile::tempdir().expect("tempdir");
  let sandbox = sandbox(outside.path(), true);
  call(&sandbox, "tickets.create").expect("staged calls queue");
  sandbox.commit().expect("commit");
  let committed = sandbox.head().expect("head").expect("a head");
  assert_eq!(committed.outbox.len(), 1);

  let error = sandbox.deliver().expect_err("contained");
  assert_eq!(error.errno, Errno::Eacces);
  assert_eq!(sandbox.head().expect("head"), Some(committed));

  // The same entry goes out from a sandbox that isn't contained.
  let desk = Desk::default();
  let open = Sandbox::builder()
    .host(desk.clone())
    .build()
    .expect("open sandbox");
  call(&open, "tickets.create").expect("staged calls queue");
  let committed = open.commit().expect("commit");
  let delivered = open.deliver().expect("deliver");
  assert_eq!(delivered.len(), 1);
  assert_eq!(delivered[0].result, Ok(()));
  assert_eq!(*desk.0.lock().expect("lock"), committed.outbox);
  assert_eq!(open.deliver().expect("already delivered"), []);
}
