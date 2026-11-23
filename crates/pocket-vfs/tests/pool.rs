use std::cell::RefCell;
use std::collections::HashSet;
use std::future::{Future, IntoFuture};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::task::Context;
use std::thread::ThreadId;
use std::time::Duration;

use futures_util::FutureExt;
use pocket_abi::testing::eventually;
use pocket_vfs::{BlockingPool, Op};

fn thread_of(pool: &BlockingPool) -> ThreadId {
  pool
    .run(|| Ok(std::thread::current().id()))
    .wait()
    .expect("ran")
}

#[test]
fn idle_threads_are_reused() {
  // A thread counts as idle only once it retakes the pool's lock after its
  // job, and a caller that comes back first starts a second thread. That race
  // is tiny, so across many jobs reuse still dominates, where a pool that
  // never reused a thread would use one for each.
  let pool = BlockingPool::bounded(64, Duration::from_secs(10));
  let threads: HashSet<ThreadId> = (0..50).map(|_| thread_of(&pool)).collect();
  assert!(threads.len() <= 25, "{} threads for 50 jobs", threads.len());
}

thread_local! {
  static EXITED: RefCell<Option<Exited>> = const { RefCell::new(None) };
}

/// Reports to `sender` when the thread it lives on exits.
struct Exited(mpsc::Sender<ThreadId>, ThreadId);

impl Drop for Exited {
  fn drop(&mut self) {
    let _ = self.0.send(self.1);
  }
}

#[test]
fn idle_threads_exit() {
  let pool = BlockingPool::bounded(4, Duration::from_millis(20));
  let (exited, exits) = mpsc::channel();
  let first = pool
    .run(move || {
      let id = std::thread::current().id();
      EXITED.with(|slot| *slot.borrow_mut() = Some(Exited(exited, id)));
      Ok(id)
    })
    .wait()
    .expect("ran");
  // The thread reports as it exits, so the wait ends when it does.
  assert_eq!(
    exits.recv_timeout(Duration::from_secs(20)),
    Ok(first),
    "the idle thread never exited"
  );
  assert_ne!(thread_of(&pool), first);
}

#[test]
fn jobs_queue_once_every_thread_is_busy() {
  let pool = BlockingPool::bounded(2, Duration::from_secs(10));
  let running = Arc::new(AtomicUsize::new(0));
  let most = Arc::new(AtomicUsize::new(0));
  let (release, gate) = mpsc::channel::<()>();
  let gate = Arc::new(Mutex::new(gate));
  let (done, finished) = mpsc::channel();
  for _ in 0..6 {
    let (running, most, gate, done) = (
      Arc::clone(&running),
      Arc::clone(&most),
      Arc::clone(&gate),
      done.clone(),
    );
    pool.spawn(Box::new(move || {
      let now = running.fetch_add(1, Ordering::SeqCst) + 1;
      most.fetch_max(now, Ordering::SeqCst);
      let _ = gate.lock().expect("gate").recv();
      running.fetch_sub(1, Ordering::SeqCst);
      let _ = done.send(());
    }));
  }
  // Wait for both threads to pick up a job; `most` below checks that a third
  // never ran, however long the queue waited for one.
  eventually("the pool to fill", || running.load(Ordering::SeqCst) == 2);
  for _ in 0..6 {
    release.send(()).expect("release");
  }
  for _ in 0..6 {
    finished
      .recv_timeout(Duration::from_secs(10))
      .expect("finished");
  }
  assert_eq!(most.load(Ordering::SeqCst), 2);
}

#[test]
fn work_on_the_pool_runs_nested_calls_inline() {
  let pool = BlockingPool::bounded(1, Duration::from_secs(10));
  let inner = pool.clone();
  let nested = pool
    .run(move || {
      let op = inner.run(|| Ok(std::thread::current().id()));
      let ready = matches!(op, Op::Ready(_));
      let id = op.wait()?;
      Ok((ready, id == std::thread::current().id()))
    })
    .wait()
    .expect("ran");
  assert_eq!(nested, (true, true));
}

#[test]
fn quick_work_finishes_without_suspending() {
  let pool = BlockingPool::bounded(1, Duration::from_secs(10));
  thread_of(&pool);
  let ready = (0..1000)
    .filter(|_| matches!(pool.run(|| Ok(())), Op::Ready(Ok(()))))
    .count();
  assert!(ready > 0);
}

#[test]
fn slow_work_suspends() {
  let pool = BlockingPool::bounded(1, Duration::from_secs(10));
  let (release, gate) = mpsc::channel::<()>();
  let op = pool.run(move || {
    let _ = gate.recv();
    Ok(7)
  });
  assert!(matches!(op, Op::Later(_)));
  release.send(()).expect("release");
  assert_eq!(op.wait(), Ok(7));
}

/// A job that waits for `gate` to open, counting itself in `running` while
/// it does and noting the most that ever ran at once in `most`.
fn gated(
  running: &Arc<AtomicUsize>,
  most: &Arc<AtomicUsize>,
  gate: &Arc<Mutex<mpsc::Receiver<()>>>,
) -> impl FnOnce() -> pocket_abi::SysResult<()> + Send + 'static {
  let (running, most, gate) = (Arc::clone(running), Arc::clone(most), Arc::clone(gate));
  move || {
    let now = running.fetch_add(1, Ordering::SeqCst) + 1;
    most.fetch_max(now, Ordering::SeqCst);
    let _ = gate.lock().expect("gate").recv();
    running.fetch_sub(1, Ordering::SeqCst);
    Ok(())
  }
}

#[test]
fn a_limited_pool_runs_no_more_than_its_share_at_once() {
  let pool = BlockingPool::bounded(8, Duration::from_secs(10)).limited(2);
  let (running, most) = (Arc::default(), Arc::default());
  let (release, gate) = mpsc::channel::<()>();
  let gate = Arc::new(Mutex::new(gate));
  let ops: Vec<_> = (0..6)
    .map(|_| pool.run(gated(&running, &most, &gate)))
    .collect();
  let waiting = std::thread::spawn(move || {
    for op in ops {
      op.wait().expect("ran");
    }
  });
  eventually("the share to fill", || running.load(Ordering::SeqCst) == 2);
  for _ in 0..6 {
    release.send(()).expect("release");
  }
  waiting.join().expect("finished");
  assert_eq!(most.load(Ordering::SeqCst), 2);
}

#[test]
fn a_dropped_operation_keeps_its_place_until_its_work_finishes() {
  let pool = BlockingPool::bounded(4, Duration::from_secs(10)).limited(1);
  let (release, gate) = mpsc::channel::<()>();
  let slow = pool.run(move || {
    let _ = gate.recv();
    Ok(())
  });
  assert!(matches!(slow, Op::Later(_)));
  // Nobody waits for it now, but its work goes on, and so it keeps its place.
  drop(slow);
  let next = pool.run(|| Ok(7));
  assert!(matches!(next, Op::Later(_)), "it waits for the place");
  let (done, finished) = mpsc::channel();
  std::thread::spawn(move || done.send(next.wait()));
  assert!(
    finished.recv_timeout(Duration::from_millis(100)).is_err(),
    "ran past the share while the dropped work still ran"
  );
  release.send(()).expect("release");
  let next = finished
    .recv_timeout(Duration::from_secs(10))
    .expect("ran once the place was free");
  assert_eq!(next, Ok(7));
}

#[test]
fn an_operation_dropped_while_it_waits_for_a_place_never_runs() {
  let pool = BlockingPool::bounded(4, Duration::from_secs(10)).limited(1);
  let (release, gate) = mpsc::channel::<()>();
  let slow = pool.run(move || {
    let _ = gate.recv();
    Ok(())
  });
  let ran = Arc::new(AtomicUsize::new(0));
  for _ in 0..100 {
    let ran = Arc::clone(&ran);
    drop(pool.run(move || {
      ran.fetch_add(1, Ordering::SeqCst);
      Ok(())
    }));
  }
  release.send(()).expect("release");
  slow.wait().expect("ran");
  assert_eq!(pool.run(|| Ok(7)).wait(), Ok(7));
  assert_eq!(ran.load(Ordering::SeqCst), 0);
}

#[test]
fn a_waiter_woken_and_then_dropped_passes_the_place_on() {
  let pool = BlockingPool::bounded(4, Duration::from_secs(10)).limited(1);
  let (release, gate) = mpsc::channel::<()>();
  let slow = pool.run(move || {
    let _ = gate.recv();
    Ok(())
  });
  // Both poll once, finding no place, and so queue in turn.
  let mut first = pool.run(|| Ok(1)).into_future();
  let mut second = pool.run(|| Ok(2)).into_future();
  let woken = Arc::new(Woken::default());
  let waker = futures_util::task::waker(Arc::clone(&woken));
  let mut context = Context::from_waker(&waker);
  assert!((&mut first).now_or_never().is_none());
  assert!(Pin::new(&mut second).poll(&mut context).is_pending());
  release.send(()).expect("release");
  slow.wait().expect("ran");
  assert!(!woken.0.load(Ordering::SeqCst), "the place went to `first`");
  // `first` is dropped without taking it, so `second` must hear of it.
  drop(first);
  assert!(
    woken.0.load(Ordering::SeqCst),
    "the next waiter wasn't woken"
  );
  assert_eq!(pocket_abi::block_on(second), Ok(2));
}

#[derive(Default)]
struct Woken(AtomicBool);

impl futures_util::task::ArcWake for Woken {
  fn wake_by_ref(this: &Arc<Self>) {
    this.0.store(true, Ordering::SeqCst);
  }
}

#[test]
fn one_owner_filling_its_share_doesnt_hold_up_another() {
  let threads = BlockingPool::bounded(4, Duration::from_secs(10));
  let (busy, idle) = (threads.limited(2), threads.limited(2));
  let (release, gate) = mpsc::channel::<()>();
  let gate = Arc::new(Mutex::new(gate));
  let (running, most) = (Arc::default(), Arc::default());
  let held: Vec<_> = (0..50)
    .map(|_| busy.run(gated(&running, &most, &gate)))
    .collect();
  eventually("the busy share to fill", || {
    running.load(Ordering::SeqCst) == 2
  });
  let (done, finished) = mpsc::channel();
  std::thread::spawn(move || done.send(idle.run(|| Ok(7)).wait()));
  assert_eq!(finished.recv_timeout(Duration::from_secs(10)), Ok(Ok(7)));
  drop(held);
  for _ in 0..2 {
    release.send(()).expect("release");
  }
}
