//! A draft taken after a swap-in, before the engine has taken the replies
//! that swap-in gave it, still lists those calls and carries their replies,
//! so the swap-in after it answers them the same way.

use pocket_abi::{Body, Kernel, MountCaps, Reply, Request, ResponseMode, block_on};
use pocket_sandbox::testing::GatedNetwork;
use pocket_sandbox::{MemoryManifests, OUTCOME_UNKNOWN, ProcessImage, Sandbox};
use pocket_vfs::MemoryStore;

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
