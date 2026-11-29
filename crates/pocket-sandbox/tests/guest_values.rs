//! What a guest writes in a request is read once, when the request comes in,
//! and nothing the host decides later rests on it: Policy sees a fetch, its
//! URL included, in the form that runs, a hold is released by the ticket the host was given,
//! and a guest's idempotency key doesn't make a call safe to send again.

use pocket_abi::{
  Body, Effect, Errno, Kernel, MountCaps, Request, ResponseMode, SysResult,
};
use pocket_sandbox::VmBuffer;
use pocket_sandbox::testing::GatedNetwork;
use pocket_sandbox::{
  Budget, FetchRequest, FetchResponse, HeldCall, MemoryManifests, Network,
  OUTCOME_UNKNOWN, ProcessImage, Sandbox, Verdict,
};
use pocket_vfs::{MemoryStore, Op};

fn fetch(method: &str, headers: &[(&str, &str)]) -> Request {
  Request::Fetch {
    method: method.into(),
    url: "https://bank.invalid/transfer".into(),
    headers: headers
      .iter()
      .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
      .collect(),
    body: Body::Empty,
    response: ResponseMode::Buffered,
    effect: None,
  }
}

/// Holds every `POST`, spelled as the sandbox spells methods.
fn hold_posts(request: &Request) -> Verdict {
  match request {
    Request::Fetch { method, .. } if method == "POST" => Verdict::Hold,
    _ => Verdict::Allow,
  }
}

fn sandbox(
  store: &MemoryStore,
  manifests: &MemoryManifests,
  network: impl Network + 'static,
) -> Sandbox {
  Sandbox::builder()
    .root(store.open())
    .manifests(manifests.clone())
    .policy(hold_posts)
    .network(network)
    .build()
    .unwrap()
}

fn only_held(sandbox: &Sandbox) -> HeldCall {
  let mut held = sandbox.held();
  assert_eq!(held.len(), 1, "{held:?}");
  held.remove(0)
}

#[test]
fn policy_sees_the_method_and_header_names_that_run() {
  let sandbox = sandbox(
    &MemoryStore::new(MountCaps::VERSIONED),
    &MemoryManifests::new("spelling"),
    GatedNetwork::new(),
  );
  let reply = sandbox
    .root()
    .clone()
    .submit(1, fetch("post", &[("X-Trace", "1")]));
  assert!(reply.is_none(), "a lower-case post is held like POST");
  let Request::Fetch {
    method, headers, ..
  } = only_held(&sandbox).request
  else {
    panic!("held a fetch");
  };
  assert_eq!(method, "POST");
  assert_eq!(headers, [("x-trace".to_owned(), "1".to_owned())]);
}

#[test]
fn a_method_or_header_name_that_is_not_an_http_token_is_refused() {
  let sandbox = sandbox(
    &MemoryStore::new(MountCaps::VERSIONED),
    &MemoryManifests::new("tokens"),
    GatedNetwork::new(),
  );
  for (call, request) in [
    (1, fetch("PO ST", &[])),
    (2, fetch("", &[])),
    (3, fetch("GET", &[("X Trace", "1")])),
  ] {
    let reply = sandbox.root().clone().submit(call, request);
    assert_eq!(reply.unwrap().unwrap_err().errno, Errno::Einval);
  }
}

fn fetch_url(url: &str, headers: &[(&str, &str)]) -> Request {
  let mut request = fetch("POST", headers);
  if let Request::Fetch { url: guest, .. } = &mut request {
    *guest = url.into();
  }
  request
}

#[test]
fn policy_sees_the_url_that_runs() {
  let sandbox = sandbox(
    &MemoryStore::new(MountCaps::VERSIONED),
    &MemoryManifests::new("urls"),
    GatedNetwork::new(),
  );
  for (call, guest, runs) in [
    (1, "http://12\t7.0.0.1/", "http://127.0.0.1/"),
    (
      2,
      " HTTP://LOCALHOST:80/a/./b/../c ",
      "http://localhost/a/c",
    ),
    (3, "http://%31%32%37.0.0.1/x", "http://127.0.0.1/x"),
    (4, "https://b\r\nank.invalid", "https://bank.invalid/"),
  ] {
    assert!(
      sandbox
        .root()
        .clone()
        .submit(call, fetch_url(guest, &[]))
        .is_none()
    );
    let held = only_held(&sandbox);
    let Request::Fetch { url, .. } = &held.request else {
      panic!("held a fetch");
    };
    assert_eq!(url, runs, "{guest:?}");
    sandbox
      .reject(&held, pocket_abi::SysError::denied("no"))
      .unwrap();
    sandbox.root().clone().ready();
  }
}

#[test]
fn a_url_that_is_not_http_or_a_header_value_with_a_line_break_is_refused() {
  let sandbox = sandbox(
    &MemoryStore::new(MountCaps::VERSIONED),
    &MemoryManifests::new("refused"),
    GatedNetwork::new(),
  );
  for (call, request) in [
    (1, fetch_url("file:///etc/passwd", &[])),
    (2, fetch_url("/relative", &[])),
    (
      3,
      fetch_url("https://bank.invalid/", &[("x-a", "1\r\nhost: evil")]),
    ),
    (4, fetch_url("https://bank.invalid/", &[("x-a", "1\n")])),
    (5, fetch_url("https://bank.invalid/", &[("x-a", "1\0")])),
  ] {
    let reply = sandbox.root().clone().submit(call, request);
    assert_eq!(reply.unwrap().unwrap_err().errno, Errno::Einval);
  }
}

#[test]
fn a_held_call_is_released_by_its_ticket_not_by_its_id() {
  let network = GatedNetwork::new();
  let sandbox = sandbox(
    &MemoryStore::new(MountCaps::VERSIONED),
    &MemoryManifests::new("tickets"),
    network.clone(),
  );
  assert!(
    sandbox
      .root()
      .clone()
      .submit(5, fetch("POST", &[]))
      .is_none()
  );
  let held = only_held(&sandbox);
  let forged = HeldCall {
    ticket: held.ticket + 1,
    ..held.clone()
  };
  assert_eq!(sandbox.release(&forged).unwrap_err().errno, Errno::Estale);
  assert_eq!(network.fetches(), 0);
  sandbox.release(&held).unwrap();
  assert_eq!(network.fetches(), 1);
  assert_eq!(sandbox.release(&held).unwrap_err().errno, Errno::Einval);
}

/// A network that trusts the servers it talks to to honor idempotency keys,
/// so it classes a keyed `POST` as idempotent.
#[derive(Clone)]
struct HonorsKeys(GatedNetwork);

impl Network for HonorsKeys {
  fn classify(
    &self,
    request: &FetchRequest,
    requested: Option<Effect>,
  ) -> SysResult<Effect> {
    if request
      .headers
      .iter()
      .any(|(name, _)| name == "idempotency-key")
    {
      return Ok(Effect::Immediate { idempotent: true });
    }
    self.0.classify(request, requested)
  }

  fn fetch(
    &self,
    request: VmBuffer<FetchRequest>,
    budget: Budget,
  ) -> Op<VmBuffer<FetchResponse>> {
    self.0.fetch(request, budget)
  }
}

/// Approves a keyed `POST`, lets it start, swaps the agent out without a
/// keeper and back in on `network`, and returns what the call got.
fn approve_and_swap(
  first: impl Network + 'static,
  network: impl Network + 'static,
) -> SysResult<()> {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("swap");
  let sandbox = sandbox(&store, &manifests, first);
  let request = fetch("POST", &[("Idempotency-Key", "transfer-1")]);
  assert!(sandbox.root().clone().submit(7, request).is_none());
  sandbox.release(&only_held(&sandbox)).unwrap();
  let draft = sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
  drop(sandbox);

  let restored = self::sandbox(&store, &manifests, network);
  restored.swap_in(&draft).unwrap();
  restored.resume(&draft, None).unwrap();
  let ready = restored.root().wait(None);
  assert_eq!(ready.len(), 1, "{ready:?}");
  assert_eq!(ready[0].id, 7);
  ready[0].result.clone().map(|_| ())
}

#[test]
fn an_approved_post_with_a_guest_idempotency_key_is_not_sent_again_after_a_swap() {
  let network = GatedNetwork::new();
  let error = approve_and_swap(GatedNetwork::new(), network.clone()).unwrap_err();
  assert_eq!(error.errno, OUTCOME_UNKNOWN);
  assert_eq!(
    network.fetches(),
    0,
    "the POST went out once, before the swap"
  );
}

#[test]
fn a_network_that_honors_keys_lets_a_keyed_post_be_sent_again() {
  let network = GatedNetwork::new();
  network.open();
  approve_and_swap(HonorsKeys(GatedNetwork::new()), HonorsKeys(network.clone())).unwrap();
  assert_eq!(network.fetches(), 1);
}
