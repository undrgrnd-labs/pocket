//! Whoever drives a process keeps being woken however else the host looks at
//! its calls, and a call's poll can reach the process it belongs to.

use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::thread;

use pocket_abi::{Body, Kernel, Request, ResponseMode, SysResult, Timestamp};
use pocket_sandbox::{Budget, FetchRequest, FetchResponse, Network, Process, Sandbox};
use pocket_vfs::Op;

#[derive(Clone, Default)]
struct Latch(Arc<Mutex<(bool, Vec<Waker>)>>);

impl Latch {
  fn open(&self) {
    let wakers = {
      let mut state = self.0.lock().expect("latch");
      state.0 = true;
      std::mem::take(&mut state.1)
    };
    for waker in wakers {
      waker.wake();
    }
  }
}

struct Opened(Latch);

impl Future for Opened {
  type Output = ();

  fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
    let mut state = (self.0).0.lock().expect("latch");
    if state.0 {
      Poll::Ready(())
    } else {
      state.1.push(context.waker().clone());
      Poll::Pending
    }
  }
}

/// A network whose fetches finish once the latch opens, calling `poked` each
/// time one is polled.
struct Gated {
  latch: Latch,
  poked: Arc<dyn Fn() + Send + Sync>,
}

impl Network for Gated {
  fn fetch(&self, _request: FetchRequest, _budget: Budget) -> Op<FetchResponse> {
    let latch = self.latch.clone();
    let poked = Arc::clone(&self.poked);
    Op::later(async move {
      std::future::poll_fn(|_| {
        poked();
        Poll::Ready(())
      })
      .await;
      Opened(latch).await;
      SysResult::Ok(FetchResponse {
        status: 200,
        headers: Vec::new(),
        body: Vec::new(),
        ..FetchResponse::default()
      })
    })
  }
}

#[derive(Default)]
struct Counter(AtomicUsize);

impl Counter {
  fn count(&self) -> usize {
    self.0.load(Ordering::SeqCst)
  }
}

impl Wake for Counter {
  fn wake(self: Arc<Self>) {
    self.0.fetch_add(1, Ordering::SeqCst);
  }
}

fn fetch() -> Request {
  Request::Fetch {
    method: "GET".to_owned(),
    url: "https://api.example.com/items".to_owned(),
    headers: Vec::new(),
    body: Body::Empty,
    response: ResponseMode::Buffered,
    effect: None,
  }
}

fn gated(poked: impl Fn() + Send + Sync + 'static) -> (Latch, Sandbox) {
  let latch = Latch::default();
  let sandbox = Sandbox::builder()
    .network(Gated {
      latch: latch.clone(),
      poked: Arc::new(poked),
    })
    .build()
    .expect("sandbox");
  (latch, sandbox)
}

#[test]
fn ready_leaves_the_schedulers_waker_in_place() {
  let (latch, sandbox) = gated(|| {});
  let process = sandbox.root();
  assert!(process.clone().submit(1, fetch()).is_none());
  let counter = Arc::new(Counter::default());
  let scheduler = Waker::from(Arc::clone(&counter));

  assert_eq!(process.poll_completions(&scheduler).len(), 0);
  assert_eq!(process.ready().len(), 0);
  latch.open();

  assert!(
    counter.count() >= 1,
    "the call finishing woke the scheduler"
  );
  assert_eq!(process.poll_completions(&scheduler).len(), 1);
}

#[test]
fn wait_leaves_the_schedulers_waker_in_place() {
  let (latch, sandbox) = gated(|| {});
  let process = sandbox.root();
  assert!(process.clone().submit(1, fetch()).is_none());
  let counter = Arc::new(Counter::default());
  let scheduler = Waker::from(Arc::clone(&counter));
  assert_eq!(process.poll_completions(&scheduler).len(), 0);

  let soon = Timestamp::from_nanos(process.now().as_nanos() + 20_000_000);
  assert_eq!(process.wait(Some(soon)).len(), 0);
  latch.open();

  assert!(
    counter.count() >= 1,
    "the call finishing woke the scheduler"
  );
  assert_eq!(process.poll_completions(&scheduler).len(), 1);
}

#[test]
fn wait_returns_when_a_call_finishes_on_another_thread() {
  let (latch, sandbox) = gated(|| {});
  let process = sandbox.root();
  assert!(process.clone().submit(1, fetch()).is_none());
  // The open may land before the wait starts or while it sleeps; both end
  // the same way, so no timing decides the result.
  let opener = thread::spawn(move || latch.open());
  let completions = process.wait(None);
  opener.join().expect("opener");
  assert_eq!(completions.len(), 1);
  assert_eq!(completions[0].id, 1);
}

#[test]
fn a_call_can_reach_its_own_process_while_it_is_polled() {
  let slot: Arc<Mutex<Option<Process>>> = Arc::default();
  let (latch, sandbox) = gated({
    let slot = Arc::clone(&slot);
    move || {
      let process = slot.lock().expect("slot").clone();
      if let Some(process) = process {
        // Each of these takes the process's lock, which would deadlock if
        // polling the call held it.
        let _ = (process.outstanding(), process.in_flight());
      }
    }
  });
  let process = sandbox.root();
  *slot.lock().expect("slot") = Some(process.clone());
  assert!(process.clone().submit(1, fetch()).is_none());

  assert_eq!(process.ready().len(), 0);
  assert_eq!(process.outstanding(), 1);
  latch.open();
  assert_eq!(process.ready().len(), 1);
  assert_eq!(process.outstanding(), 0);
}
