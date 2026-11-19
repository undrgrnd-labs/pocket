use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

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
