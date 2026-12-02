//! A host call knows which process, in which sandbox, made it, and acts on
//! that sandbox only while the agent is there.

use std::sync::{Arc, Mutex, mpsc};

use futures_channel::oneshot;
use futures_util::FutureExt;
use pocket_abi::{
  Effect, Errno, Kernel, MountCaps, Pid, Reply, Request, SysResult, ToolDescriptor,
  block_on,
};
use pocket_sandbox::{Caller, Host, MemoryManifests, ProcessImage, Sandbox};
use pocket_vfs::{MemoryStore, Op};
use serde_json::{Value, json};

/// Reads `/note.txt` in whichever sandbox calls it, and notes who called.
#[derive(Default)]
struct Reader {
  callers: Mutex<Vec<(Pid, String)>>,
}

impl Host for Reader {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new("note.read", [Effect::Pure])]
  }

  fn call(
    &self,
    caller: &Caller,
    _name: &str,
    _arguments: pocket_contracts::VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    self
      .callers
      .lock()
      .unwrap()
      .push((caller.pid(), caller.context()));
    let read = caller.request(Request::read_file("/note.txt"));
    Op::Ready(
      read
        .and_then(Reply::bytes)
        .map(|bytes| Value::String(String::from_utf8(bytes).expect("utf-8"))),
    )
  }
}

fn sandbox(host: Arc<dyn Host>, context: &str, note: &str) -> Sandbox {
  let sandbox = Sandbox::builder()
    .host_shared(host)
    .manifests(MemoryManifests::new(context))
    .build()
    .expect("sandbox");
  sandbox
    .write_file("/note.txt", note.as_bytes(), 0o644)
    .expect("write");
  sandbox
}

fn call(sandbox: &Sandbox, name: &str) -> Value {
  sandbox
    .root()
    .request(Request::Call {
      name: name.to_owned(),
      arguments: json!({}).into(),
      effect: None,
    })
    .and_then(Reply::json)
    .expect("call")
    .to_value()
    .expect("JSON")
}

#[test]
fn a_shared_host_acts_on_the_sandbox_that_called_it() {
  let reader = Arc::new(Reader::default());
  let first = sandbox(reader.clone(), "first", "one");
  let second = sandbox(reader.clone(), "second", "two");

  assert_eq!(call(&first, "note.read"), json!("one"));
  assert_eq!(call(&second, "note.read"), json!("two"));
  assert_eq!(
    *reader.callers.lock().unwrap(),
    [(1, "first".to_owned()), (1, "second".to_owned())]
  );
}

/// Writes `/late.txt` in the calling sandbox once its gate opens, and notes
/// what the write returned.
struct Late {
  gate: Mutex<Option<oneshot::Receiver<()>>>,
  wrote: Arc<Mutex<Option<SysResult<Reply>>>>,
}

impl Host for Late {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new(
      "note.write",
      [Effect::Immediate { idempotent: false }],
    )]
  }

  fn call(
    &self,
    caller: &Caller,
    _name: &str,
    _arguments: pocket_contracts::VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    let gate = self.gate.lock().unwrap().take().expect("one call");
    let caller = caller.clone();
    let wrote = Arc::clone(&self.wrote);
    Op::Later(
      async move {
        let _ = gate.await;
        let result = caller.request(Request::write_file("/late.txt", "late"));
        *wrote.lock().unwrap() = Some(result.clone());
        result.map(|_| json!("written"))
      }
      .boxed(),
    )
  }
}

#[test]
fn a_kept_call_cannot_act_on_the_sandbox_its_agent_left() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("kept");
  let (open, gate) = oneshot::channel();
  let wrote = Arc::new(Mutex::new(None));
  let first = Sandbox::builder()
    .root(store.open())
    .manifests(manifests.clone())
    .host(Late {
      gate: Mutex::new(Some(gate)),
      wrote: Arc::clone(&wrote),
    })
    .build()
    .unwrap();
  let call = Request::Call {
    name: "note.write".into(),
    arguments: json!({}).into(),
    effect: None,
  };
  assert!(first.root().clone().submit(7, call).is_none());
  let draft = first.draft(vec![ProcessImage::root("image")]).unwrap();
  let keeper = first.keep(&draft);

  // The tool writes while the agent is out: the write fails rather than
  // landing in the sandbox left behind, and the call's reply says so.
  open.send(()).unwrap();
  block_on(keeper);
  let error = wrote.lock().unwrap().take().unwrap().unwrap_err();
  assert_eq!(error.errno, Errno::Estale, "{error}");

  let second = Sandbox::builder()
    .root(store.open())
    .manifests(manifests)
    .build()
    .unwrap();
  second.swap_in(&draft).unwrap();
  second.resume(&draft, None).unwrap();
  let ready = second.root().wait(None);
  assert_eq!(ready.len(), 1, "{ready:?}");
  assert_eq!(ready[0].id, 7);
  assert_eq!(ready[0].result.as_ref().unwrap_err().errno, Errno::Estale);
  assert_eq!(
    second
      .request(Request::read_file("/late.txt"))
      .unwrap_err()
      .errno,
    Errno::Enoent
  );
}

/// Where a tool notes what its write returned.
type Wrote = Arc<Mutex<Option<SysResult<Reply>>>>;

/// A sandbox on `store` and `manifests` whose `note.write` tool, called as
/// call 7, waits for the gate returned and then writes `/late.txt`, noting
/// what the write returned in the slot returned.
fn writing_late(
  store: &MemoryStore,
  manifests: &MemoryManifests,
) -> (Sandbox, oneshot::Sender<()>, Wrote) {
  let (open, gate) = oneshot::channel();
  let wrote = Arc::new(Mutex::new(None));
  let sandbox = Sandbox::builder()
    .root(store.open())
    .manifests(manifests.clone())
    .host(Late {
      gate: Mutex::new(Some(gate)),
      wrote: Arc::clone(&wrote),
    })
    .build()
    .unwrap();
  let call = Request::Call {
    name: "note.write".into(),
    arguments: json!({}).into(),
    effect: None,
  };
  assert!(sandbox.root().clone().submit(7, call).is_none());
  (sandbox, open, wrote)
}

#[test]
fn a_call_cannot_write_after_a_draft_until_the_engine_carries_on() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("drafted");
  let (sandbox, open, wrote) = writing_late(&store, &manifests);
  sandbox.draft(vec![ProcessImage::root("image")]).unwrap();

  // The host hasn't kept the calls yet, but it may: the write fails rather
  // than land where it could be lost, and the call's reply says so.
  open.send(()).unwrap();
  let ready = sandbox.root().wait(None);
  assert_eq!(ready.len(), 1, "{ready:?}");
  assert_eq!(ready[0].result.as_ref().unwrap_err().errno, Errno::Estale);
  let error = wrote.lock().unwrap().take().unwrap().unwrap_err();
  assert_eq!(error.errno, Errno::Estale, "{error}");
  assert_eq!(
    sandbox
      .request(Request::read_file("/late.txt"))
      .unwrap_err()
      .errno,
    Errno::Enoent
  );
}

#[test]
fn a_call_can_write_once_the_engine_carries_on_after_a_draft() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("carried-on");
  let (sandbox, open, wrote) = writing_late(&store, &manifests);
  sandbox.draft(vec![ProcessImage::root("image")]).unwrap();

  // The engine submits a request, so the agent stays here.
  sandbox
    .root()
    .block(Request::write_file("/early.txt", "early"))
    .unwrap();
  open.send(()).unwrap();
  let ready = sandbox.root().wait(None);
  assert_eq!(ready.len(), 1, "{ready:?}");
  assert_eq!(
    ready[0].result.as_ref().unwrap(),
    &Reply::Json(json!("written").into())
  );
  assert!(wrote.lock().unwrap().take().unwrap().is_ok());
  assert_eq!(
    sandbox
      .request(Request::read_file("/late.txt"))
      .and_then(Reply::bytes)
      .unwrap(),
    b"late"
  );
}

/// Writes `/late.txt` in the calling sandbox from a thread of its own once
/// told to, and notes what the write returned.
struct Threaded {
  go: Mutex<Option<mpsc::Receiver<()>>>,
  wrote: Arc<Mutex<Option<SysResult<Reply>>>>,
}

impl Host for Threaded {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new(
      "note.write",
      [Effect::Immediate { idempotent: false }],
    )]
  }

  fn call(
    &self,
    caller: &Caller,
    _name: &str,
    _arguments: pocket_contracts::VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    let go = self.go.lock().unwrap().take().expect("one call");
    let caller = caller.clone();
    let wrote = Arc::clone(&self.wrote);
    let (done, reply) = oneshot::channel();
    std::thread::spawn(move || {
      go.recv().unwrap();
      let result = caller.request(Request::write_file("/late.txt", "late"));
      *wrote.lock().unwrap() = Some(result.clone());
      let _ = done.send(result.map(|_| json!("written")));
    });
    Op::Later(async move { reply.await.unwrap() }.boxed())
  }
}

#[test]
fn a_kept_call_cannot_write_after_a_draft() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("captured");
  let (go, gate) = mpsc::channel();
  let wrote = Arc::new(Mutex::new(None));
  let first = Sandbox::builder()
    .root(store.open())
    .manifests(manifests.clone())
    .host(Threaded {
      go: Mutex::new(Some(gate)),
      wrote: Arc::clone(&wrote),
    })
    .build()
    .unwrap();
  let call = Request::Call {
    name: "note.write".into(),
    arguments: json!({}).into(),
    effect: None,
  };
  assert!(first.root().clone().submit(7, call).is_none());

  // The tool's write waits for the capture to end, which comes after the
  // draft, and then after the keep: it fails rather than land in the
  // sandbox left behind.
  let capture = first.capture().unwrap();
  go.send(()).unwrap();
  while capture.waiting() == 0 {
    std::thread::yield_now();
  }
  let draft = capture.draft(vec![ProcessImage::root("image")]).unwrap();
  let keeper = first.keep(&draft);
  drop(capture);
  block_on(keeper);
  let error = wrote.lock().unwrap().take().unwrap().unwrap_err();
  assert_eq!(error.errno, Errno::Estale, "{error}");

  let second = Sandbox::builder()
    .root(store.open())
    .manifests(manifests)
    .build()
    .unwrap();
  second.swap_in(&draft).unwrap();
  second.resume(&draft, None).unwrap();
  let ready = second.root().wait(None);
  assert_eq!(ready.len(), 1, "{ready:?}");
  assert_eq!(ready[0].id, 7);
  assert_eq!(ready[0].result.as_ref().unwrap_err().errno, Errno::Estale);
  assert_eq!(
    second
      .request(Request::read_file("/late.txt"))
      .unwrap_err()
      .errno,
    Errno::Enoent
  );
}
