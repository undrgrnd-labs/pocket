//! Fakes that tests across the workspace share, behind the `testing`
//! feature. Enable it from `dev-dependencies` only.

use std::collections::BTreeMap;
use std::future::poll_fn;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Poll, Waker};

use pocket_abi::{Effect, ToolDescriptor, lock};
use pocket_vfs::{Blobs, Op};
use serde_json::{Value, json};

use crate::{Budget, Caller, FetchRequest, FetchResponse, Host, Network, VmBuffer};

/// A host with one tool, `messages.post`, an immediate effect that isn't
/// idempotent. It replies `{ "posted": <arguments> }`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Messages;

impl Host for Messages {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new(
      "messages.post",
      [Effect::Immediate { idempotent: false }],
    )]
  }

  fn call(
    &self,
    _caller: &Caller,
    _name: &str,
    arguments: VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    let arguments = arguments.to_value().expect("arguments are JSON");
    Op::ok(json!({ "posted": arguments }))
  }
}

/// A network whose fetches wait until [`open`](Self::open) is called, and
/// that counts them. Clones share one gate.
#[derive(Debug, Clone)]
pub struct GatedNetwork(Arc<Gate>);

#[derive(Debug)]
struct Gate {
  fetches: AtomicUsize,
  state: Mutex<(bool, Vec<Waker>)>,
  reply: fn(&FetchRequest, usize) -> String,
}

impl GatedNetwork {
  /// Replies `"<method> reply <n>"` to the nth fetch, counting from 1.
  pub fn new() -> Self {
    Self::replying(|request, number| format!("{} reply {number}", request.method))
  }

  /// Replies with what `reply` makes of each fetch and its number, counting
  /// from 1.
  pub fn replying(reply: fn(&FetchRequest, usize) -> String) -> Self {
    Self(Arc::new(Gate {
      fetches: AtomicUsize::new(0),
      state: Mutex::new((false, Vec::new())),
      reply,
    }))
  }

  /// Lets every fetch, waiting or later, finish.
  pub fn open(&self) {
    let wakers = {
      let mut state = lock(&self.0.state);
      state.0 = true;
      std::mem::take(&mut state.1)
    };
    for waker in wakers {
      waker.wake();
    }
  }

  /// How many fetches have started, finished or not.
  pub fn fetches(&self) -> usize {
    self.0.fetches.load(Ordering::SeqCst)
  }
}

impl Default for GatedNetwork {
  fn default() -> Self {
    Self::new()
  }
}

impl Network for GatedNetwork {
  fn fetch(
    &self,
    request: VmBuffer<FetchRequest>,
    _budget: Budget,
  ) -> Op<VmBuffer<FetchResponse>> {
    let number = self.0.fetches.fetch_add(1, Ordering::SeqCst) + 1;
    let gate = Arc::clone(&self.0);
    Op::later(async move {
      poll_fn(|context| {
        let mut state = lock(&gate.state);
        if state.0 {
          Poll::Ready(())
        } else {
          state.1.push(context.waker().clone());
          Poll::Pending
        }
      })
      .await;
      Ok(FetchResponse::unbudgeted(
        200,
        Vec::new(),
        (gate.reply)(&request, number).into_bytes(),
      ))
    })
  }
}

/// The objects of an in-memory blob store, and the keys put to it, in
/// order. Clones share both.
#[derive(Debug, Clone, Default)]
pub struct Store {
  objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
  puts: Arc<Mutex<Vec<String>>>,
}

impl Store {
  /// A store holding `objects`, which count as no puts.
  pub fn with(objects: &[(&str, &str)]) -> Self {
    let store = Self::default();
    for (key, value) in objects {
      store
        .objects()
        .insert((*key).to_owned(), value.as_bytes().to_vec());
    }
    store
  }

  /// The objects, by key, locked for reading or changing.
  pub fn objects(&self) -> MutexGuard<'_, BTreeMap<String, Vec<u8>>> {
    lock(&self.objects)
  }

  /// Every key the store holds, in order.
  pub fn keys(&self) -> Vec<String> {
    self.objects().keys().cloned().collect()
  }

  /// The object at `key` as text, if there is one.
  pub fn text(&self, key: &str) -> Option<String> {
    self
      .objects()
      .get(key)
      .map(|bytes| String::from_utf8(bytes.clone()).expect("utf-8"))
  }

  /// Every key put, in order, repeats included.
  pub fn puts(&self) -> Vec<String> {
    lock(&self.puts).clone()
  }

  fn get(&self, key: &str) -> Option<Vec<u8>> {
    self.objects().get(key).cloned()
  }

  fn put(&self, key: &str, data: Vec<u8>) {
    lock(&self.puts).push(key.to_owned());
    self.objects().insert(key.to_owned(), data);
  }
}

/// A [`Blobs`] backend with only `get` and `put`, which answer at once.
#[derive(Debug, Clone, Default)]
pub struct Legacy(pub Store);

impl Blobs for Legacy {
  fn get(&self, key: &str, max: u64) -> Op<Option<Vec<u8>>> {
    Op::from(pocket_vfs::get_within(key, self.0.get(key).as_deref(), max))
  }

  fn put(&self, key: &str, data: Vec<u8>) -> Op<()> {
    self.0.put(key, data);
    Op::ok(())
  }
}

/// A [`Blobs`] backend with every operation, whose reads answer later, as a
/// bucket's would.
#[derive(Debug, Clone, Default)]
pub struct Bucket(pub Store);

impl Blobs for Bucket {
  fn get(&self, key: &str, max: u64) -> Op<Option<Vec<u8>>> {
    let found = pocket_vfs::get_within(key, self.0.get(key).as_deref(), max);
    Op::later(async move { found })
  }

  fn put(&self, key: &str, data: Vec<u8>) -> Op<()> {
    self.0.put(key, data);
    Op::ok(())
  }

  fn deletes(&self) -> bool {
    true
  }

  fn delete(&self, key: &str) -> Op<()> {
    self.0.objects().remove(key);
    Op::ok(())
  }

  fn list(&self, prefix: &str) -> Op<Vec<String>> {
    Op::ok(
      self
        .0
        .keys()
        .into_iter()
        .filter(|key| key.starts_with(prefix))
        .collect(),
    )
  }
}

fn generation(number: u64) -> crate::Manifest {
  crate::Manifest {
    format: crate::Manifest::FORMAT,
    generation: number,
    ..crate::Manifest::default()
  }
}

fn errno<T: std::fmt::Debug>(result: pocket_abi::SysResult<T>) -> pocket_abi::Errno {
  result.expect_err("the call should fail").errno
}

fn filesystem_draft(base: Option<u64>) -> crate::FsDraft {
  crate::FsDraft {
    format: crate::FsDraft::FORMAT,
    base,
    mounts: Vec::new(),
    reads: Vec::new(),
  }
}

pub fn log_contract(new_log: &dyn Fn(&str) -> Arc<dyn crate::Log>) {
  use pocket_abi::Errno;

  let log = new_log("contract");
  assert_eq!(log.head().wait().expect("head"), None);
  assert_eq!(log.generations().expect("generations"), Vec::<u64>::new());
  assert_eq!(errno(log.confirm(1).wait()), Errno::Enoent);

  log.swap(None, generation(1)).wait().expect("first swap");
  assert_eq!(errno(log.swap(None, generation(1)).wait()), Errno::Estale);
  assert_eq!(
    errno(log.swap(Some(1), generation(3)).wait()),
    Errno::Einval
  );
  log
    .swap(Some(1), generation(2))
    .wait()
    .expect("second swap");
  let head = log.head().wait().expect("head").expect("a head");
  assert_eq!(head.generation, 2);
  assert_eq!(log.generations().expect("generations"), [1, 2]);
  log.confirm(2).wait().expect("confirm existing generation");
  assert_eq!(log.generations().expect("no appended generation"), [1, 2]);
  assert_eq!(
    log
      .get(1)
      .wait()
      .expect("get")
      .map(|manifest| manifest.generation),
    Some(1)
  );

  assert_eq!(
    errno(log.save_filesystem_draft(filesystem_draft(Some(1))).wait()),
    Errno::Estale
  );
  log
    .save_filesystem_draft(filesystem_draft(Some(2)))
    .wait()
    .expect("save the filesystem draft");
  assert_eq!(
    log.filesystem_draft().wait().expect("read it"),
    Some(filesystem_draft(Some(2)))
  );
  log.swap(Some(2), generation(3)).wait().expect("third swap");
  assert_eq!(log.filesystem_draft().wait().expect("read it"), None);

  log.keep("kept", 1).expect("keep");
  assert_eq!(
    log.handles().expect("handles"),
    BTreeMap::from([("kept".to_owned(), 1)])
  );
  log.prune(crate::Retention::last(1)).expect("prune");
  assert_eq!(log.generations().expect("generations"), [1, 3]);
  assert_eq!(errno(log.release_at("kept", 3)), Errno::Enoent);
  assert_eq!(log.handles().expect("handles").get("kept"), Some(&1));
  check_replaced_pin(&*log);
  log.release_at("kept", 1).expect("release");
  assert_eq!(errno(log.release_at("kept", 1)), Errno::Enoent);
  log.prune(crate::Retention::last(1)).expect("prune");
  assert_eq!(log.generations().expect("generations"), [3]);
  assert_eq!(errno(log.confirm(1).wait()), Errno::Enoent);
  log.confirm(3).wait().expect("confirm retained generation");

  let child = log.fork("contract-child").expect("fork");
  assert_eq!(child.parent().expect("parent").as_deref(), Some("contract"));
  assert_eq!(child.origin().expect("origin"), Some(3));
  assert_eq!(
    child
      .head()
      .wait()
      .expect("head")
      .map(|manifest| manifest.generation),
    Some(3)
  );
  child
    .swap(Some(3), generation(4))
    .wait()
    .expect("child swap");
  log.promote_over(&*child, None).expect("promote the child");
  assert_eq!(
    log
      .head()
      .wait()
      .expect("head")
      .map(|manifest| manifest.generation),
    Some(4)
  );

  let earlier = log.fork_at("contract-earlier", 3).expect("fork at");
  assert_eq!(earlier.origin().expect("origin"), Some(3));
  earlier.delete_except(&|_| false).expect("delete");
}

fn check_replaced_pin(log: &dyn crate::Log) {
  for _ in 0..16 {
    log.keep("racing", 1).expect("keep old");
    let start = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
      let released = scope.spawn(|| {
        start.wait();
        log.release_at("racing", 1)
      });
      start.wait();
      log.keep("racing", 3).expect("keep replacement");
      if let Err(error) = released.join().expect("release thread") {
        assert_eq!(error.errno, pocket_abi::Errno::Enoent);
      }
    });
    assert_eq!(log.handles().expect("replacement").get("racing"), Some(&3));
    log.release("racing").expect("release replacement");
  }
}

/// Saves a draft containing immediate and staged effects.
pub fn cancellation_draft(log: Arc<dyn crate::Manifests>) -> crate::Draft {
  use pocket_abi::{Body, MountCaps, Request, ResponseMode};
  struct StagedNetwork;
  impl Network for StagedNetwork {
    fn classify(
      &self,
      _request: &FetchRequest,
      _requested: Option<Effect>,
    ) -> pocket_abi::SysResult<Effect> {
      Ok(Effect::Staged)
    }

    fn fetch(
      &self,
      _request: VmBuffer<FetchRequest>,
      _budget: Budget,
    ) -> Op<VmBuffer<FetchResponse>> {
      panic!("a staged request must not run before delivery");
    }
  }
  let sandbox = crate::Sandbox::builder()
    .root(pocket_vfs::MemoryStore::new(MountCaps::VERSIONED).open())
    .manifests_shared(log)
    .host(Messages)
    .network(StagedNetwork)
    .build()
    .unwrap();
  sandbox
    .request(Request::Call {
      name: "messages.post".into(),
      arguments: json!({"message": "already sent"}).into(),
      effect: None,
    })
    .unwrap();
  sandbox
    .request(Request::Fetch {
      method: "POST".into(),
      url: "https://example.invalid/staged".into(),
      headers: Vec::new(),
      body: Body::Empty,
      response: ResponseMode::Buffered,
      effect: Some(Effect::Staged),
    })
    .unwrap();
  sandbox
    .write_file("/uncommitted", b"uncommitted", pocket_abi::mode::FILE)
    .unwrap();
  sandbox
    .draft(vec![crate::ProcessImage::root("uncommitted-image")])
    .unwrap()
}

/// Checks cancellation preserves history without publishing staged state.
pub fn draft_cancellation_contract(new_log: &dyn Fn(&str) -> Arc<dyn crate::Log>) {
  use pocket_abi::{Errno, SysError};
  let log = new_log("cancel");
  let draft = cancellation_draft(log.clone());
  assert_eq!(draft.effects.len(), 1);
  assert_eq!(draft.outbox.len(), 1);
  assert_ne!(draft.mounts, []);
  assert!(
    !serde_json::to_value(&draft)
      .unwrap()
      .as_object()
      .unwrap()
      .contains_key("cancelled")
  );
  let files = filesystem_draft(None);
  log.save_filesystem_draft(files.clone()).wait().unwrap();
  assert!(!log.cancel_draft("different").wait().unwrap());
  assert_eq!(log.draft().wait().unwrap(), Some(draft.clone()));
  assert!(log.cancel_draft(&draft.id).wait().unwrap());
  assert!(log.cancel_draft(&draft.id).wait().unwrap());
  let cancelled = log.draft().wait().unwrap().unwrap();
  assert!(cancelled.cancelled);
  assert_eq!(cancelled.format, crate::Draft::CANCELLED_FORMAT);
  assert_eq!(cancelled.id, draft.id);
  assert_eq!(cancelled.base, draft.base);
  assert_eq!(cancelled.effects, draft.effects);
  assert_eq!(cancelled.images, []);
  assert_eq!(cancelled.outbox, []);
  assert_eq!(cancelled.mounts, []);
  assert_eq!(cancelled.held, []);
  assert_eq!(cancelled.calls, []);
  assert_eq!(cancelled.replies, []);
  assert_eq!(cancelled.timers, []);
  assert_eq!(cancelled.reads, []);
  assert_eq!(cancelled.kernel, None);
  assert_eq!(log.head().wait().unwrap(), None);
  assert_eq!(log.undelivered().wait().unwrap(), []);
  assert_eq!(log.filesystem_draft().wait().unwrap(), Some(files));
  assert_eq!(log.take_draft(&draft.id).wait().unwrap(), None);
  assert!(
    !log
      .save_reply(
        &draft.id,
        crate::SavedReply {
          pid: 1,
          call: 1,
          result: Err(SysError::io("late reply")),
        }
      )
      .wait()
      .unwrap()
  );
  assert_eq!(errno(log.save_draft(draft.clone()).wait()), Errno::Ebusy);
  assert_eq!(errno(log.clear_draft().wait()), Errno::Ebusy);
  assert_eq!(errno(log.swap(None, generation(1)).wait()), Errno::Ebusy);
  assert_eq!(log.draft().wait().unwrap(), Some(cancelled.clone()));
  let sandbox = crate::Sandbox::builder()
    .manifests_shared(log.clone())
    .build()
    .unwrap();
  assert_eq!(errno(sandbox.swap_in(&draft)), Errno::Estale);
  assert_eq!(errno(sandbox.swap_in(&cancelled)), Errno::Estale);
  assert_eq!(errno(sandbox.resume(&draft, None)), Errno::Estale);
  let committed = sandbox.commit().unwrap();
  assert_eq!(committed.effects, draft.effects);
  assert_eq!(committed.outbox, []);
  assert_eq!(committed.images, []);
  assert_eq!(log.draft().wait().unwrap(), None);
  assert_eq!(sandbox.commit().unwrap().effects, []);
  log.save_draft(cancelled).wait().unwrap();
  log.clear_draft().wait().unwrap();

  let mut empty = draft;
  empty.id = "effectless".into();
  empty.base = Some(2);
  empty.effects.clear();
  log.save_draft(empty.clone()).wait().unwrap();
  assert!(log.cancel_draft(&empty.id).wait().unwrap());
  assert_eq!(log.draft().wait().unwrap(), None);
  assert!(!log.cancel_draft(&empty.id).wait().unwrap());
  log.save_draft(empty.clone()).wait().unwrap();
  assert_eq!(
    log.take_draft(&empty.id).wait().unwrap(),
    Some(empty.clone())
  );
  assert!(!log.cancel_draft(&empty.id).wait().unwrap());
  assert_eq!(log.draft().wait().unwrap(), None);
}

/// Checks a concurrent replacement survives cancellation of another draft.
pub fn draft_cancellation_race(new_log: &dyn Fn(&str) -> Arc<dyn crate::Log>) {
  for run in 0..8 {
    let log = new_log(&format!("cancel-race-{run}"));
    let draft = cancellation_draft(log.clone());
    let mut replacement = draft.clone();
    replacement.id = "replacement".into();
    replacement.effects.clear();
    let barrier = std::sync::Barrier::new(2);
    std::thread::scope(|scope| {
      let cancel = scope.spawn(|| {
        barrier.wait();
        log.cancel_draft(&draft.id).wait().unwrap()
      });
      barrier.wait();
      let saved = log.save_draft(replacement.clone()).wait();
      if cancel.join().unwrap() {
        assert_eq!(errno(saved), pocket_abi::Errno::Ebusy);
        let retained = log.draft().wait().unwrap().unwrap();
        assert!(retained.cancelled);
        assert_eq!(retained.effects, draft.effects);
      } else {
        saved.unwrap();
        assert_eq!(log.draft().wait().unwrap(), Some(replacement));
      }
    });
  }
}
