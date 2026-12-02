use std::sync::{Arc, Mutex};

use pocket_abi::Runner;
use pocket_abi::{
  Effect, Errno, Exit, Kernel, Reply, Request, SysError, ToolDescriptor, lock,
};
use pocket_sandbox::{Caller, HeldCall, Host, MemoryManifests, Run, Sandbox, Verdict};
use pocket_vfs::{MemoryStore, Op};
use pocket_wasmtime::WasmRunner;
use serde_json::{Value, json};

#[derive(Debug, Clone, Default)]
struct Messages {
  posted: Arc<Mutex<Vec<Value>>>,
}

impl Messages {
  fn posted(&self) -> Vec<Value> {
    lock(&self.posted).clone()
  }
}

impl Host for Messages {
  fn tools(&self) -> Vec<ToolDescriptor> {
    [
      ("messages.post", Effect::Immediate { idempotent: false }),
      ("threads.read", Effect::LIVE_READ),
    ]
    .into_iter()
    .map(|(name, effect)| ToolDescriptor::new(name, [effect]))
    .collect()
  }

  fn call(
    &self,
    _caller: &Caller,
    name: &str,
    arguments: pocket_contracts::VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    let arguments = arguments.to_value().expect("arguments are JSON");
    if name == "threads.read" {
      return Op::ok(json!({ "messages": ["hello?"] }));
    }
    let mut posted = lock(&self.posted);
    posted.push(arguments);
    Op::ok(json!({ "id": posted.len() }))
  }
}

fn approve_posts(request: &Request) -> Verdict {
  match request {
    Request::Call { name, .. } if name == "messages.post" => Verdict::Hold,
    _ => Verdict::Allow,
  }
}

fn sandbox(
  messages: &Messages,
  manifests: &MemoryManifests,
  store: &MemoryStore,
) -> Sandbox {
  Sandbox::builder()
    .root(store.open())
    .host(messages.clone())
    .manifests(manifests.clone())
    .policy(approve_posts)
    .build()
    .expect("sandbox")
}

fn start(sandbox: &Sandbox, source: &str) -> WasmRunner {
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("runner");
  runner.start(source).expect("start");
  runner
}

const REPLY: &str = r#"
  const thread = await call("threads.read", {});
  const reply = `answering ${thread.messages[0]}`;
  try {
    const posted = await call("messages.post", { text: reply });
    `posted ${posted.id}`;
  } catch (error) {
    `refused ${error.code}`;
  }
"#;

fn held(run: Run) -> Vec<HeldCall> {
  match run {
    Run::Held(held) => held,
    Run::Exited(exit) => panic!("expected a held call, got {exit:?}"),
  }
}

#[test]
fn rejected_calls_fail_in_the_guest_without_running() {
  let messages = Messages::default();
  let sandbox = sandbox(
    &messages,
    &MemoryManifests::default(),
    &MemoryStore::default(),
  );
  let mut runner = start(&sandbox, REPLY);

  let held = held(sandbox.root().run(&mut runner).expect("run"));
  sandbox
    .reject(&held[0], SysError::new(Errno::Eacces, "not approved"))
    .expect("reject");

  assert_eq!(
    sandbox.root().run(&mut runner).expect("resume"),
    Run::Exited(Exit::Done(r#""refused EACCES""#.to_owned()))
  );
  assert_eq!(messages.posted(), Vec::<Value>::new());
  assert!(!sandbox.interrupted());
  assert_eq!(
    sandbox.release(&held[0]).expect_err("gone").errno,
    Errno::Einval
  );
}

#[test]
fn denied_calls_fail_immediately() {
  let messages = Messages::default();
  let sandbox = Sandbox::builder()
    .host(messages.clone())
    .policy(|request: &Request| match request {
      Request::Call { name, .. } if name == "messages.post" => {
        Verdict::Deny(SysError::new(Errno::Eacces, "posting is disabled"))
      }
      _ => Verdict::Allow,
    })
    .build()
    .expect("sandbox");
  let mut runner = start(&sandbox, REPLY);

  assert_eq!(
    sandbox.root().run(&mut runner).expect("run"),
    Run::Exited(Exit::Done(r#""refused EACCES""#.to_owned()))
  );
  assert_eq!(messages.posted(), Vec::<Value>::new());
}

#[test]
fn synchronous_calls_cannot_be_held() {
  let sandbox = Sandbox::builder()
    .policy(|request: &Request| match request {
      Request::Cwd => Verdict::Hold,
      _ => Verdict::Allow,
    })
    .build()
    .expect("sandbox");

  assert_eq!(
    sandbox.root().block(Request::Cwd).expect_err("held").errno,
    Errno::Ebusy
  );
  assert_eq!(sandbox.root().submit(7, Request::Cwd), None);
  assert_eq!(sandbox.held().len(), 1);
}

#[test]
fn checkpoints_carry_held_calls_to_restores_and_forks() {
  let messages = Messages::default();
  let store = MemoryStore::default();
  let manifests = MemoryManifests::new("thread-42");
  let original = sandbox(&messages, &manifests, &store);
  let mut runner = start(&original, REPLY);
  let held = held(original.root().run(&mut runner).expect("run"));

  let manifest = original
    .checkpoint(vec![pocket_sandbox::ProcessImage::root(
      "engine heap".to_owned(),
    )])
    .expect("commit");
  assert_eq!(manifest.held, held);
  drop(runner);
  drop(original);

  let restored = sandbox(&messages, &manifests, &store);
  assert_eq!(restored.held(), held);
  let fork = sandbox(&messages, &manifests.fork("thread-42-retry"), &store);
  assert_eq!(fork.held(), held);

  restored.release(&held[0]).expect("release");
  let completions = restored.root().ready();
  assert_eq!(completions.len(), 1);
  assert_eq!(completions[0].id, held[0].call);
  assert_eq!(
    completions[0].result,
    Ok(Reply::Json(json!({ "id": 1 }).into()))
  );

  fork
    .reject(&held[0], SysError::new(Errno::Eacces, "no"))
    .expect("reject");
  assert_eq!(messages.posted().len(), 1);
}

#[test]
fn abort_returns_held_calls_to_the_last_commit() {
  let sandbox = sandbox(
    &Messages::default(),
    &MemoryManifests::default(),
    &MemoryStore::default(),
  );
  let post = |text: &str| Request::Call {
    name: "messages.post".to_owned(),
    arguments: json!({ "text": text }).into(),
    effect: None,
  };
  assert_eq!(sandbox.root().submit(1, post("kept")), None);
  sandbox.commit().expect("commit");
  assert_eq!(sandbox.root().submit(2, post("dropped")), None);
  assert_eq!(sandbox.held().len(), 2);

  sandbox.abort().expect("abort");
  let held = sandbox.held();
  assert_eq!(held.len(), 1);
  assert_eq!(held[0].call, 1);
}

#[test]
fn canceling_a_held_call_completes_it() {
  let sandbox = sandbox(
    &Messages::default(),
    &MemoryManifests::default(),
    &MemoryStore::default(),
  );
  assert_eq!(
    sandbox.root().submit(
      3,
      Request::Call {
        name: "messages.post".to_owned(),
        arguments: Value::Null.into(),
        effect: None,
      }
    ),
    None
  );

  assert_eq!(
    sandbox.root().submit(4, Request::Cancel { call: 3 }),
    Some(Ok(Reply::Unit))
  );
  let completions = sandbox.root().ready();
  assert_eq!(completions[0].id, 3);
  assert_eq!(
    completions[0].result.as_ref().expect_err("canceled").errno,
    Errno::Ecanceled
  );
  assert_eq!(sandbox.held(), []);
}

#[test]
fn releasing_for_a_process_that_has_finished_is_esrch() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let gone = HeldCall {
    pid: 99,
    call: 1,
    ticket: 1,
    request: Request::Args,
  };
  let error = sandbox.release(&gone).expect_err("no such process");
  assert_eq!(error.errno, Errno::Esrch);
  let error = sandbox
    .reject(&gone, SysError::new(Errno::Eacces, "no"))
    .expect_err("no such process");
  assert_eq!(error.errno, Errno::Esrch);
}

#[test]
fn a_held_call_cannot_be_replaced_by_submitting_its_id_again() {
  let messages = Messages::default();
  let sandbox = sandbox(
    &messages,
    &MemoryManifests::default(),
    &MemoryStore::default(),
  );
  let post = |text: &str| Request::Call {
    name: "messages.post".to_owned(),
    arguments: json!({ "text": text }).into(),
    effect: None,
  };
  assert_eq!(sandbox.root().submit(5, post("hello")), None);
  let held = sandbox.held();
  assert_eq!(held.len(), 1);

  let error = sandbox
    .root()
    .submit(5, post("something else"))
    .expect("answered at once")
    .expect_err("refused");
  assert_eq!(error.errno, Errno::Ebusy);
  assert_eq!(sandbox.held(), held);

  sandbox.release(&held[0]).expect("release");
  let completions = sandbox.root().wait(None);
  assert_eq!(completions[0].id, 5);
  assert_eq!(messages.posted(), [json!({ "text": "hello" })]);
}

fn post(text: &str) -> Request {
  Request::Call {
    name: "messages.post".to_owned(),
    arguments: json!({ "text": text }).into(),
    effect: None,
  }
}

#[test]
fn a_held_call_canceled_and_submitted_again_under_its_id_is_not_the_one_released() {
  let messages = Messages::default();
  let sandbox = sandbox(
    &messages,
    &MemoryManifests::default(),
    &MemoryStore::default(),
  );
  let mut guest = sandbox.root();
  assert_eq!(guest.submit(5, post("to alice")), None);
  let reviewed = sandbox.held();

  // The guest cancels the call the host is reviewing, takes the reply, which
  // frees the id, and submits something else under it.
  assert_eq!(
    guest.submit(6, Request::Cancel { call: 5 }),
    Some(Ok(Reply::Unit))
  );
  assert_eq!(guest.ready().len(), 1);
  assert_eq!(guest.submit(5, post("to mallory")), None);

  let error = sandbox.release(&reviewed[0]).expect_err("swapped");
  assert_eq!(error.errno, Errno::Estale);
  let error = sandbox
    .reject(&reviewed[0], SysError::new(Errno::Eacces, "no"))
    .expect_err("swapped");
  assert_eq!(error.errno, Errno::Estale);
  assert_eq!(messages.posted(), Vec::<Value>::new());

  // Even the same request again is a new hold, which needs its own review.
  let swapped = sandbox.held();
  assert_ne!(swapped[0].ticket, reviewed[0].ticket);
  assert_eq!(
    guest.submit(7, Request::Cancel { call: 5 }),
    Some(Ok(Reply::Unit))
  );
  assert_eq!(guest.ready().len(), 1);
  assert_eq!(guest.submit(5, post("to alice")), None);
  assert_eq!(
    sandbox.release(&reviewed[0]).expect_err("held again").errno,
    Errno::Estale
  );

  let again = sandbox.held();
  sandbox.release(&again[0]).expect("release");
  assert_eq!(guest.wait(None).len(), 1);
  assert_eq!(messages.posted(), [json!({ "text": "to alice" })]);
}

#[test]
fn held_calls_keep_their_tickets_through_a_commit_and_a_restore() {
  let messages = Messages::default();
  let manifests = MemoryManifests::default();
  let store = MemoryStore::default();
  let original = sandbox(&messages, &manifests, &store);
  assert_eq!(original.root().submit(1, post("first")), None);
  assert_eq!(original.root().submit(2, post("second")), None);
  let held = original.held();
  assert_eq!(original.commit().expect("commit").held, held);
  drop(original);

  let restored = sandbox(&messages, &manifests, &store);
  assert_eq!(restored.held(), held);
  // A new hold's ticket is past those the manifest brought back.
  let mut guest = restored.root();
  assert_eq!(guest.submit(3, post("third")), None);
  let newest = restored.held().into_iter().find(|held| held.call == 3);
  assert!(newest.expect("held").ticket > held[1].ticket);
  restored.release(&held[0]).expect("release");
  assert_eq!(guest.wait(None).len(), 1);
  assert_eq!(messages.posted(), [json!({ "text": "first" })]);
}

#[test]
fn abort_refuses_while_a_call_runs_so_a_held_call_cannot_come_back_under_its_id() {
  let messages = Messages::default();
  let sandbox = sandbox(
    &messages,
    &MemoryManifests::default(),
    &MemoryStore::default(),
  );
  let mut guest = sandbox.root();
  let Ok(Reply::Pipe { read, write }) = guest.block(Request::Pipe) else {
    panic!("pipe");
  };
  assert_eq!(guest.submit(5, post("to alice")), None);
  sandbox.commit().expect("commit");
  let held = sandbox.held();
  sandbox
    .reject(&held[0], SysError::new(Errno::Eacces, "no"))
    .expect("reject");
  assert_eq!(guest.wait(None).len(), 1);

  // Id 5 is free, and the guest reuses it for a read that waits.
  let read = Request::Read {
    fd: read,
    offset: None,
    len: 1,
  };
  assert_eq!(guest.submit(5, read), None);
  assert_eq!(sandbox.abort().expect_err("busy").errno, Errno::Ebusy);
  assert_eq!(sandbox.held(), []);

  guest
    .block(Request::Write {
      fd: write,
      offset: None,
      data: vec![1],
    })
    .expect("write");
  assert_eq!(guest.wait(None).len(), 1);
  sandbox.abort().expect("abort");
  let restored = sandbox.held();
  assert_eq!(restored, held);
  assert_eq!(
    guest
      .submit(5, post("to mallory"))
      .expect("answered at once")
      .expect_err("in flight")
      .errno,
    Errno::Ebusy
  );
  sandbox.release(&restored[0]).expect("release");
  assert_eq!(guest.wait(None).len(), 1);
  assert_eq!(messages.posted(), [json!({ "text": "to alice" })]);
}
