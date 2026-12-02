//! A sandbox's agent is here, drafted or gone, and what the host, the
//! engine and tool calls may do there follows from it: a held call approved
//! after a draft would run twice, and nothing done after a swap-out lasts.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::FutureExt;
use pocket_abi::{
  Body, Effect, Errno, Kernel, MountCaps, Request, ResponseMode, SysError, ToolDescriptor,
};
use pocket_sandbox::testing::GatedNetwork;
use pocket_sandbox::{Caller, Host, MemoryManifests, ProcessImage, Sandbox, Verdict};
use pocket_vfs::{MemoryStore, Op};
use serde_json::{Value, json};

/// A staged tool that answers at once, counting its calls.
#[derive(Clone, Default)]
struct Poster(Arc<AtomicUsize>);

impl Host for Poster {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new("msg.post", [Effect::Staged])]
  }

  fn call(
    &self,
    _caller: &Caller,
    _name: &str,
    _arguments: pocket_contracts::VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    let n = self.0.fetch_add(1, Ordering::SeqCst);
    Op::ok(json!({ "receipt": n }))
  }
}

fn message() -> Request {
  Request::Call {
    name: "msg.post".into(),
    arguments: json!({ "text": "hi" }).into(),
    effect: None,
  }
}

fn hold_everything(_: &Request) -> Verdict {
  Verdict::Hold
}

fn posting(
  store: &MemoryStore,
  manifests: &MemoryManifests,
  poster: &Poster,
  hold: bool,
) -> Sandbox {
  let mut builder = Sandbox::builder()
    .root(store.open())
    .manifests(manifests.clone())
    .host(poster.clone());
  if hold {
    builder = builder.policy(hold_everything);
  }
  builder.build().unwrap()
}

fn stale(result: pocket_abi::SysResult<impl std::fmt::Debug>) {
  match result {
    Err(error) => assert_eq!(error.errno, Errno::Estale, "{error}"),
    Ok(value) => panic!("expected ESTALE, got {value:?}"),
  }
}

#[test]
fn a_held_call_approved_on_a_sandbox_the_agent_left_runs_only_where_it_was_swapped_in() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("approve");
  let poster = Poster::default();
  let first = posting(&store, &manifests, &poster, true);
  assert!(first.root().submit(7, message()).is_none());
  let held = first.held().remove(0);
  let draft = first.draft(vec![ProcessImage::root("one")]).unwrap();

  // Between the draft and the swap-out, approving here is refused.
  stale(first.release(&held));
  stale(first.reject(&held, SysError::denied("no")));
  first.abandon();
  stale(first.release(&held));
  assert_eq!(first.outbox(), []);
  assert_eq!(
    poster.0.load(Ordering::SeqCst),
    0,
    "nothing ran on the old sandbox"
  );

  let second = posting(&store, &manifests, &poster, true);
  second.swap_in(&draft).unwrap();
  second.resume(&draft, None).unwrap();
  let held = second.held().remove(0);
  second.release(&held).unwrap();
  let ready = second.root().wait(None);
  assert_eq!(ready.len(), 1);
  assert_eq!(ready[0].id, 7);
  assert_eq!(second.outbox().len(), 1, "posted once");
  assert_eq!(poster.0.load(Ordering::SeqCst), 1);
}

#[test]
fn carrying_on_after_a_draft_cancels_it_and_lets_approvals_through() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("carry");
  let poster = Poster::default();
  let sandbox = posting(&store, &manifests, &poster, true);
  assert!(sandbox.root().submit(7, message()).is_none());
  let held = sandbox.held().remove(0);
  let draft = sandbox.draft(vec![ProcessImage::root("one")]).unwrap();
  stale(sandbox.release(&held));

  sandbox.carry_on().unwrap();
  sandbox.release(&held).unwrap();
  assert_eq!(sandbox.root().wait(None).len(), 1);
  assert_eq!(sandbox.outbox().len(), 1);

  // The draft can't be swapped in to post again.
  let other = posting(&store, &manifests, &poster, true);
  let swapped = other
    .swap_in(&draft)
    .and_then(|()| other.resume(&draft, None));
  stale(swapped);
}

#[test]
fn carrying_on_fails_once_a_swap_in_took_the_draft() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("taken");
  let poster = Poster::default();
  let first = posting(&store, &manifests, &poster, true);
  assert!(first.root().submit(7, message()).is_none());
  let draft = first.draft(vec![ProcessImage::root("one")]).unwrap();
  let second = posting(&store, &manifests, &poster, true);
  second.swap_in(&draft).unwrap();
  second.resume(&draft, None).unwrap();

  stale(first.carry_on());
  stale(first.release(&first.held()[0]));
}

#[test]
fn the_engine_carrying_on_after_a_draft_lets_approvals_through() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("engine");
  let poster = Poster::default();
  let sandbox = posting(&store, &manifests, &poster, true);
  let mut root = sandbox.root();
  assert!(root.submit(7, message()).is_none());
  sandbox.draft(vec![ProcessImage::root("one")]).unwrap();
  stale(sandbox.release(&sandbox.held()[0]));
  assert!(root.submit(8, message()).is_none(), "held too");
  sandbox.release(&sandbox.held()[0]).unwrap();
}

#[test]
fn nothing_acts_on_a_sandbox_after_it_is_abandoned() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("gone");
  let poster = Poster::default();
  let sandbox = posting(&store, &manifests, &poster, false);
  sandbox.draft(vec![ProcessImage::root("one")]).unwrap();
  sandbox.abandon();

  let mut root = sandbox.root();
  stale(root.submit(7, message()).expect("refused at once"));
  stale(root.block(Request::read_file("/x")));
  stale(sandbox.request(Request::write_file("/x", "late")));
  stale(sandbox.commit());
  stale(sandbox.capture());
  stale(sandbox.carry_on());
  assert_eq!(poster.0.load(Ordering::SeqCst), 0);
}

fn post() -> Request {
  Request::Fetch {
    method: "POST".into(),
    url: "https://bank.invalid/transfer".into(),
    headers: Vec::new(),
    body: Body::Empty,
    response: ResponseMode::Buffered,
    effect: None,
  }
}

#[test]
fn a_reply_the_keeper_holds_unsaved_is_charged_until_it_is_let_go() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("charged");
  let network = GatedNetwork::new();
  let build = || {
    Sandbox::builder()
      .root(store.open())
      .manifests(manifests.clone())
      .network(network.clone())
      .build()
      .unwrap()
  };
  let first = build();
  assert!(first.root().submit(7, post()).is_none());
  let draft = first.draft(vec![ProcessImage::root("one")]).unwrap();
  let keeper = first.keep(&draft);

  // A swap-in elsewhere takes the draft first, so the slot refuses the
  // reply and the keeper holds it.
  let second = build();
  second.swap_in(&draft).unwrap();
  second.resume(&draft, None).unwrap();
  network.open();
  let mut keeping = keeper.clone();
  let waker = futures_util::task::noop_waker();
  let _ = keeping.poll_unpin(&mut std::task::Context::from_waker(&waker));
  assert!(keeper.has_reply());
  assert!(!keeper.is_done());
  assert!(
    first.root().call_bytes() > 0,
    "the unsaved reply is charged"
  );

  keeper.cancel();
  drop(keeping);
  drop(keeper);
  assert_eq!(first.root().call_bytes(), 0);

  // The second sandbox answered the POST as of unknown outcome.
  assert_eq!(second.root().wait(None).len(), 1);
  assert_eq!(second.root().call_bytes(), 0);
}

/// A tool that hands its caller to the test and never answers.
#[derive(Clone)]
struct Lender(std::sync::mpsc::Sender<Caller>);

impl Host for Lender {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new("lend", [Effect::Pure])]
  }

  fn call(
    &self,
    caller: &Caller,
    _name: &str,
    _arguments: pocket_contracts::VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    let _ = self.0.send(caller.clone());
    Op::Later(futures_util::future::pending().boxed())
  }
}

#[test]
fn a_tool_calls_writes_racing_a_draft_are_each_in_the_draft_or_refused() {
  for round in 0..40 {
    let store = MemoryStore::new(MountCaps::VERSIONED);
    let manifests = MemoryManifests::new("race");
    let (lend, callers) = std::sync::mpsc::channel();
    let build = || {
      Sandbox::builder()
        .root(store.open())
        .manifests(manifests.clone())
        .host(Lender(lend.clone()))
        .build()
        .unwrap()
    };
    let first = build();
    let call = Request::Call {
      name: "lend".into(),
      arguments: json!({}).into(),
      effect: None,
    };
    assert!(first.root().submit(7, call).is_none());
    let caller = callers.recv().unwrap();

    // The host's thread writes until a write is refused.
    let writer = std::thread::spawn(move || {
      let mut written = Vec::new();
      for n in 0_u32.. {
        match caller.request(Request::write_file(format!("/{n}"), "x")) {
          Ok(_) => written.push(n),
          Err(error) => {
            assert_eq!(error.errno, Errno::Estale, "{error}");
            return written;
          }
        }
      }
      unreachable!()
    });
    let draft = loop {
      match first.draft(vec![ProcessImage::root("one")]) {
        Ok(draft) => break draft,
        Err(error) if error.errno == Errno::Ebusy => std::thread::yield_now(),
        Err(error) => panic!("{error}"),
      }
    };
    let keeper = first.keep(&draft);
    let written = writer.join().unwrap();
    keeper.cancel();

    let second = build();
    second.swap_in(&draft).unwrap();
    for n in written {
      assert!(
        second.read_file(&format!("/{n}")).is_ok(),
        "round {round}: write {n} succeeded, but isn't in the draft"
      );
    }
  }
}
