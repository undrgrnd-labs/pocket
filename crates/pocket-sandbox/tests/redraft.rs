//! A draft taken before the engine has taken a reply that's ready, as one
//! a swap-in gave it or one the host gave at once, still lists that call and
//! carries its reply, so the swap-in after it answers it the same way
//! rather than issuing it again.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use futures_util::FutureExt;
use pocket_abi::{
  Body, Effect, Kernel, MountCaps, Reply, Request, ResponseMode, ToolDescriptor, block_on,
};
use pocket_sandbox::testing::GatedNetwork;
use pocket_sandbox::{
  Caller, Host, MemoryManifests, OUTCOME_UNKNOWN, ProcessImage, Sandbox, Verdict,
};
use pocket_vfs::{MemoryStore, Op};
use serde_json::{Value, json};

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

fn build(
  store: &MemoryStore,
  manifests: &MemoryManifests,
  network: &GatedNetwork,
) -> Sandbox {
  Sandbox::builder()
    .root(store.open())
    .manifests(manifests.clone())
    .network(network.clone())
    .build()
    .unwrap()
}

/// Swaps `draft` in to a new sandbox, re-drafts it before the engine takes
/// anything, and swaps that in to a third sandbox, returning what the third
/// one gives the engine for call 7.
fn redraft_then_take(
  store: &MemoryStore,
  manifests: &MemoryManifests,
  network: &GatedNetwork,
  draft: &pocket_sandbox::Draft,
  keeper: Option<&pocket_sandbox::Keeper>,
) -> pocket_abi::SysResult<Reply> {
  let second = build(store, manifests, network);
  second.swap_in(draft).unwrap();
  second.resume(draft, keeper).unwrap();
  assert_eq!(second.root().outstanding(), 1);
  let again = second.draft(vec![ProcessImage::root("two")]).unwrap();
  assert_eq!(again.calls.len(), 1, "the answered call is still listed");
  assert_eq!(again.replies.len(), 1, "and its reply is carried");
  drop(second);

  let third = build(store, manifests, network);
  third.swap_in(&again).unwrap();
  third.resume(&again, None).unwrap();
  let mut ready = third.root().wait(None);
  assert_eq!(ready.len(), 1, "{ready:?}");
  let completion = ready.remove(0);
  assert_eq!(completion.id, 7);
  assert_eq!(third.in_flight(), []);
  completion.result
}

#[test]
fn an_unknown_outcome_survives_a_second_draft() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("unknown");
  let network = GatedNetwork::new();
  let first = build(&store, &manifests, &network);
  assert!(first.root().clone().submit(7, post()).is_none());
  let draft = first.draft(vec![ProcessImage::root("one")]).unwrap();
  drop(first);

  let result = redraft_then_take(&store, &manifests, &network, &draft, None);
  assert_eq!(result.unwrap_err().errno, OUTCOME_UNKNOWN);
  assert_eq!(network.fetches(), 1, "the POST is never sent again");
}

#[test]
fn a_reply_the_keeper_saved_survives_a_second_draft() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("kept");
  let network = GatedNetwork::new();
  let first = build(&store, &manifests, &network);
  assert!(first.root().clone().submit(7, post()).is_none());
  let draft = first.draft(vec![ProcessImage::root("one")]).unwrap();
  let keeper = first.keep(&draft);
  network.open();
  block_on(keeper);
  assert_eq!(first.drafted().unwrap().unwrap().replies.len(), 1);
  drop(first);

  let result = redraft_then_take(&store, &manifests, &network, &draft, None);
  let Ok(Reply::Response { body, .. }) = result else {
    panic!("{result:?}");
  };
  assert_eq!(body, b"POST reply 1");
  assert_eq!(network.fetches(), 1);
}

/// A staged tool that answers at once, with how many calls came before, or
/// never for the first call if `first_later`.
#[derive(Clone, Default)]
struct Poster {
  calls: Arc<AtomicUsize>,
  first_later: bool,
}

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
    let n = self.calls.fetch_add(1, Ordering::SeqCst);
    if self.first_later && n == 0 {
      return Op::Later(futures_util::future::pending().boxed());
    }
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

fn hold_messages(request: &Request) -> Verdict {
  match request {
    Request::Call { name, .. } if name == "msg.post" => Verdict::Hold,
    _ => Verdict::Allow,
  }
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
    builder = builder.policy(hold_messages);
  }
  builder.build().unwrap()
}

/// Swaps `draft` in to a new sandbox and returns what it gives the engine
/// for call 7, and the sandbox.
fn swap_in_and_take(
  store: &MemoryStore,
  manifests: &MemoryManifests,
  poster: &Poster,
  draft: &pocket_sandbox::Draft,
) -> (Sandbox, pocket_abi::SysResult<Reply>) {
  let sandbox = posting(store, manifests, poster, false);
  sandbox.swap_in(draft).unwrap();
  sandbox.resume(draft, None).unwrap();
  let mut ready = sandbox.root().wait(None);
  assert_eq!(ready.len(), 1, "{ready:?}");
  let completion = ready.remove(0);
  assert_eq!(completion.id, 7);
  assert_eq!(sandbox.in_flight(), []);
  (sandbox, completion.result)
}

#[test]
fn a_staged_call_released_before_a_draft_is_staged_once() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("released");
  let poster = Poster::default();
  let first = posting(&store, &manifests, &poster, true);
  assert!(first.root().clone().submit(7, message()).is_none());
  let held = first.held();
  assert_eq!(held.len(), 1);
  first.release(&held[0]).unwrap();
  assert_eq!(first.outbox().len(), 1);

  // The host swaps the agent out before the engine takes the reply.
  let draft = first.draft(vec![ProcessImage::root("one")]).unwrap();
  assert_eq!(draft.outbox.len(), 1);
  assert_eq!(draft.replies.len(), 1, "the reply is carried");
  drop(first.keep(&draft));
  drop(first);

  let (second, result) = swap_in_and_take(&store, &manifests, &poster, &draft);
  assert_eq!(result.unwrap(), Reply::Json(json!({ "receipt": 0 }).into()));
  assert_eq!(second.outbox().len(), 1, "one call, one outbox entry");
  assert_eq!(poster.calls.load(Ordering::SeqCst), 1);
}

#[test]
fn a_staged_call_issued_again_and_answered_before_a_second_draft_is_staged_once() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("reissued");
  let poster = Poster {
    first_later: true,
    ..Poster::default()
  };
  let first = posting(&store, &manifests, &poster, false);
  assert!(first.root().clone().submit(7, message()).is_none());
  let draft = first.draft(vec![ProcessImage::root("one")]).unwrap();
  drop(first.keep(&draft));
  drop(first);

  // The swap-in issues the call again, and the host answers at once, but the
  // agent is swapped out again before the engine takes the reply.
  let second = posting(&store, &manifests, &poster, false);
  second.swap_in(&draft).unwrap();
  second.resume(&draft, None).unwrap();
  assert_eq!(second.outbox().len(), 1);
  let again = second.draft(vec![ProcessImage::root("two")]).unwrap();
  assert_eq!(again.replies.len(), 1, "the reply is carried");
  drop(second.keep(&again));
  drop(second);

  let (third, result) = swap_in_and_take(&store, &manifests, &poster, &again);
  assert_eq!(result.unwrap(), Reply::Json(json!({ "receipt": 1 }).into()));
  assert_eq!(third.outbox().len(), 1, "one call, one outbox entry");
  assert_eq!(poster.calls.load(Ordering::SeqCst), 2);
}

#[test]
fn a_reply_the_engine_took_is_not_carried() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("taken");
  let poster = Poster::default();
  let sandbox = posting(&store, &manifests, &poster, true);
  assert!(sandbox.root().clone().submit(7, message()).is_none());
  sandbox.release(&sandbox.held()[0]).unwrap();
  assert_eq!(sandbox.root().wait(None).len(), 1);

  let draft = sandbox.draft(vec![ProcessImage::root("one")]).unwrap();
  assert_eq!(draft.calls, []);
  assert_eq!(draft.replies, []);
  assert_eq!(sandbox.in_flight(), []);
}
