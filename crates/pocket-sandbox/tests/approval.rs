use std::sync::{Arc, Mutex};

use pocket_abi::Runner;
use pocket_abi::{
  Effect, Errno, Exit, Kernel, Reply, Request, SysError, ToolDescriptor, lock,
};
use pocket_sandbox::{Caller, Host, MemoryManifests, Run, Sandbox, Verdict};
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
    arguments: Value,
    _effect: Effect,
  ) -> Op<Value> {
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

fn held(run: Run) -> Vec<pocket_sandbox::HeldCall> {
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
    .reject(
      held[0].pid,
      held[0].call,
      SysError::new(Errno::Eacces, "not approved"),
    )
    .expect("reject");

  assert_eq!(
    sandbox.root().run(&mut runner).expect("resume"),
    Run::Exited(Exit::Done(r#""refused EACCES""#.to_owned()))
  );
  assert_eq!(messages.posted(), Vec::<Value>::new());
  assert!(!sandbox.interrupted());
  assert_eq!(
    sandbox
      .release(held[0].pid, held[0].call)
      .expect_err("gone")
      .errno,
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

  restored
    .release(held[0].pid, held[0].call)
    .expect("release");
  let completions = restored.root().ready();
  assert_eq!(completions.len(), 1);
  assert_eq!(completions[0].id, held[0].call);
  assert_eq!(completions[0].result, Ok(Reply::Json(json!({ "id": 1 }))));

  fork
    .reject(
      held[0].pid,
      held[0].call,
      SysError::new(Errno::Eacces, "no"),
    )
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
    arguments: json!({ "text": text }),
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
        arguments: Value::Null,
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
  let error = sandbox.release(99, 1).expect_err("no such process");
  assert_eq!(error.errno, Errno::Esrch);
  let error = sandbox
    .reject(99, 1, SysError::new(Errno::Eacces, "no"))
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
    arguments: json!({ "text": text }),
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

  sandbox.release(held[0].pid, held[0].call).expect("release");
  let completions = sandbox.root().wait(None);
  assert_eq!(completions[0].id, 5);
  assert_eq!(messages.posted(), [json!({ "text": "hello" })]);
}
