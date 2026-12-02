use std::path::Path;
use std::sync::{Arc, Mutex};

use pocket_abi::{
  Effect, Exit, Limits, MountCaps, Request, Runner, ToolDescriptor, lock,
};
use pocket_sandbox::{Caller, DirStore, Host, Run, Sandbox, Verdict};
use pocket_vfs::{MemoryStore, Objects, Op};
use pocket_wasmtime::{Snapshot, WasmRunner};
use serde_json::{Value, json};

#[derive(Debug, Clone, Default)]
struct Slack {
  posted: Arc<Mutex<Vec<Value>>>,
}

impl Host for Slack {
  fn tools(&self) -> Vec<ToolDescriptor> {
    [
      ("threads.read", Effect::LIVE_READ),
      ("messages.post", Effect::Immediate { idempotent: false }),
    ]
    .into_iter()
    .map(|(name, effect)| ToolDescriptor::new(name, [effect]))
    .collect()
  }

  fn call(
    &self,
    _caller: &Caller,
    name: &str,
    arguments: pocket_sandbox::VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    let arguments = arguments.to_value().expect("arguments are JSON");
    if name == "threads.read" {
      return Op::ok(json!({ "messages": ["can someone summarize the incident?"] }));
    }
    let mut posted = lock(&self.posted);
    posted.push(arguments);
    Op::ok(json!({ "ts": "1700000000.000100" }))
  }
}

fn approve_posts(request: &Request) -> Verdict {
  match request {
    Request::Call { name, .. } if name == "messages.post" => Verdict::Hold,
    _ => Verdict::Allow,
  }
}

fn open(path: &Path, slack: &Slack) -> (DirStore, Sandbox) {
  let store = DirStore::open(path).expect("store");
  let sandbox = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .mount("/scratch", pocket_vfs::Memory::transient())
    .manifests(store.manifests("thread-1700000000").expect("manifests"))
    .host(slack.clone())
    .policy(approve_posts)
    .build()
    .expect("sandbox");
  (store, sandbox)
}

const AGENT: &str = r#"
  const fs = await import("node:fs");
  const thread = await call("threads.read", {});
  const draft = `Summary for: ${thread.messages[0]}`;
  fs.writeFileSync("/draft.md", draft);
  fs.writeFileSync("/scratch/notes.txt", "working notes");
  const posted = await call("messages.post", { text: draft });
  const saved = fs.readFileSync("/draft.md", "utf8");
  `${posted.ts} ${saved.length} ${fs.existsSync("/scratch/notes.txt")}`;
"#;

#[test]
fn a_sandbox_held_for_approval_resumes_from_disk_in_a_fresh_engine() {
  let dir = tempfile::tempdir().expect("tempdir");
  let slack = Slack::default();

  {
    let (store, sandbox) = open(dir.path(), &slack);
    let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("wasm");
    runner.start(AGENT).expect("start");
    let Run::Held(held) = sandbox.root().run(&mut runner).expect("run") else {
      panic!("expected the post to be held");
    };
    assert_eq!(held.len(), 1);
    assert!(slack.posted.lock().expect("lock").is_empty());

    let heap = runner
      .snapshot()
      .expect("snapshot")
      .encode()
      .expect("encode");
    let memory = store.put(heap).wait().expect("save heap");
    let manifest = sandbox
      .checkpoint(vec![pocket_sandbox::ProcessImage::root(memory)])
      .expect("commit");
    assert_eq!(manifest.held, held);
    assert_eq!(manifest.version("/scratch"), None);
  }

  let (store, sandbox) = open(dir.path(), &slack);
  let checkpoint = sandbox.head().expect("head").expect("a checkpoint");
  let heap = store
    .get(checkpoint.image(1).expect("the root's image"))
    .wait()
    .expect("load heap");
  let snapshot = Snapshot::decode(&heap).expect("decode");
  let mut runner =
    WasmRunner::from_snapshot(Box::new(sandbox.root()), Limits::default(), &snapshot)
      .expect("resume");

  let held = sandbox.held();
  assert_eq!(held.len(), 1);
  sandbox.release(&held[0]).expect("approve");
  assert_eq!(
    sandbox.root().run(&mut runner).expect("resume"),
    Run::Exited(Exit::Done(r#""1700000000.000100 48 false""#.to_owned()))
  );
  assert_eq!(
    *slack.posted.lock().expect("lock"),
    [json!({ "text": "Summary for: can someone summarize the incident?" })]
  );
}
