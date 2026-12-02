use pocket_abi::time::{Duration, Instant};
use std::any::Any;
use std::cell::Cell;
use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::{Context, Poll, Waker};

use futures_channel::oneshot;
use pocket_abi::{
  Kind, Metadata, MountCaps, MountFeatures, RemoveKind, RenameMode, SysError, SysResult,
  lock,
};

use crate::Op;
use pocket_contracts::{VmBuffer, VmBytes};

use crate::fs::{Attr, FileSystem, NodeId, Page, Replaced};
use crate::objects::Objects;
use crate::txn::{ReadSet, Staged, Txn, Version};

pub type BlockingJob = Box<dyn FnOnce() + Send + 'static>;

type Spawn = dyn Fn(BlockingJob) + Send + Sync;

const MAX_THREADS: usize = 512;
const WITHOUT_THREADS: bool = cfg!(all(target_family = "wasm", target_os = "unknown"));
const IDLE_FOR: Duration = Duration::from_secs(10);
const WAIT: Duration = Duration::from_micros(50);
const LINGER: Duration = Duration::from_micros(20);

thread_local! {
  static ON_POOL: Cell<bool> = const { Cell::new(false) };
}

#[derive(Default)]
struct Queue {
  jobs: VecDeque<BlockingJob>,
  threads: usize,
  idle: usize,
}

struct Threads {
  queue: Mutex<Queue>,
  queued: AtomicUsize,
  ready: Condvar,
  max: usize,
  idle_for: Duration,
}

impl Threads {
  fn queue(&self) -> MutexGuard<'_, Queue> {
    lock(&self.queue)
  }

  fn spawn(self: &Arc<Self>, job: BlockingJob) {
    let mut queue = self.queue();
    queue.jobs.push_back(job);
    self.queued.fetch_add(1, Ordering::Release);
    if queue.jobs.len() > queue.idle && queue.threads < self.max {
      let threads = Arc::clone(self);
      let started = std::thread::Builder::new()
        .name("pocket-blocking".to_owned())
        .spawn(move || threads.work());
      if started.is_ok() {
        queue.threads += 1;
      }
    }
    // With no thread to run it, the job would wait for a later spawn to start
    // one, which may never come, so the caller runs it instead.
    let stranded = if queue.threads == 0 {
      self.queued.fetch_sub(1, Ordering::Relaxed);
      queue.jobs.pop_back()
    } else {
      None
    };
    drop(queue);
    match stranded {
      Some(job) => {
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
      }
      None => self.ready.notify_one(),
    }
  }

  fn work(&self) {
    let mut queue = self.queue();
    loop {
      if let Some(job) = queue.jobs.pop_front() {
        self.queued.fetch_sub(1, Ordering::Relaxed);
        drop(queue);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
        queue = self.queue();
        continue;
      }
      queue.idle += 1;
      drop(queue);
      queue = self.spin();
      let timed_out = queue.jobs.is_empty() && {
        let (next, waited) = self
          .ready
          .wait_timeout(queue, self.idle_for)
          .unwrap_or_else(PoisonError::into_inner);
        queue = next;
        waited.timed_out()
      };
      queue.idle -= 1;
      if timed_out && queue.jobs.is_empty() {
        queue.threads -= 1;
        return;
      }
    }
  }

  fn spin(&self) -> MutexGuard<'_, Queue> {
    let until = Instant::now() + LINGER;
    while self.queued.load(Ordering::Acquire) == 0 && Instant::now() < until {
      std::hint::spin_loop();
    }
    self.queue()
  }
}

/// Where an owner's jobs go: a pool's threads, and the owner's share of
/// them, if it has one (see [`BlockingPool::limited`]).
#[derive(Clone)]
pub struct BlockingPool {
  spawn: Arc<Spawn>,
  share: Option<Arc<Share>>,
}

impl fmt::Debug for BlockingPool {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str("BlockingPool")
  }
}

static SHARED: OnceLock<BlockingPool> = OnceLock::new();

impl BlockingPool {
  pub(crate) fn new<R>(spawn: impl Fn(BlockingJob) -> R + Send + Sync + 'static) -> Self {
    Self::from_spawn(Arc::new(move |job| drop(spawn(job))))
  }

  fn from_spawn(spawn: Arc<Spawn>) -> Self {
    Self { spawn, share: None }
  }

  /// Runs jobs on the calling thread, as web pools do.
  pub fn inline() -> Self {
    Self::new(|job: BlockingJob| job())
  }

  pub fn threads() -> Self {
    if WITHOUT_THREADS {
      return Self::inline();
    }

    Self::new(std::thread::spawn::<BlockingJob, ()>)
  }

  pub fn bounded(max: usize, idle_for: Duration) -> Self {
    if WITHOUT_THREADS {
      return Self::inline();
    }

    let threads = Arc::new(Threads {
      queue: Mutex::new(Queue::default()),
      queued: AtomicUsize::new(0),
      ready: Condvar::new(),
      max: max.max(1),
      idle_for,
    });
    Self::from_spawn(Arc::new(move |job| threads.spawn(job)))
  }

  pub fn shared() -> &'static Self {
    SHARED.get_or_init(|| Self::bounded(MAX_THREADS, IDLE_FOR))
  }

  /// The same threads, for an owner that may have at most `max` jobs queued
  /// or running on them at once, so that one owner can't take every thread
  /// and leave others waiting behind its queue. Clones share the places.
  ///
  /// A job keeps its place until it finishes, even once nobody waits for
  /// its result, so dropping an operation doesn't make room for another
  /// while its work still runs. An operation past the share does nothing
  /// until a place is free, and nothing at all if it's dropped first.
  #[must_use]
  pub fn limited(&self, max: usize) -> Self {
    Self {
      spawn: Arc::clone(&self.spawn),
      share: Some(Arc::new(Share {
        max: max.max(1),
        places: Mutex::default(),
      })),
    }
  }

  pub(crate) fn on_pool() -> bool {
    ON_POOL.get()
  }

  /// Runs `job` on the pool. It counts against the owner's share like any
  /// other job, but never waits for a place: nothing waits for it to start.
  pub fn spawn(&self, job: BlockingJob) {
    let place = self.share.as_ref().map(Share::force);
    self.start(place, job);
  }

  fn start(&self, place: Option<Place>, job: BlockingJob) {
    (self.spawn)(Box::new(move || {
      let _place = place;
      let _on_pool = OnPool::enter();
      job();
    }));
  }

  pub fn run<T: Send + 'static>(
    &self,
    work: impl FnOnce() -> SysResult<T> + Send + 'static,
  ) -> Op<T> {
    if Self::on_pool() {
      return Op::Ready(work());
    }
    let Some(share) = &self.share else {
      return self.run_in(None, work);
    };
    if let Some(place) = share.take() {
      return self.run_in(Some(place), work);
    }
    let (pool, wait) = (self.clone(), share.wait());
    Op::later(async move {
      let place = wait.await;
      pool.run_in(Some(place), work).await
    })
  }

  /// Runs `work` in `place`, which it gives back as soon as it finishes,
  /// whether or not anyone still wants the result.
  fn run_in<T: Send + 'static>(
    &self,
    place: Option<Place>,
    work: impl FnOnce() -> SysResult<T> + Send + 'static,
  ) -> Op<T> {
    let (sender, mut receiver) = oneshot::channel();
    self.start(
      None,
      Box::new(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
          .unwrap_or_else(|payload| Err(panicked(payload.as_ref())));
        drop(place);
        let _ = sender.send(result);
      }),
    );
    let until = Instant::now() + WAIT;
    loop {
      match receiver.try_recv() {
        Ok(Some(result)) => return Op::Ready(result),
        Err(_) => return Op::Ready(Err(dropped())),
        Ok(None) if Instant::now() >= until => break,
        Ok(None) => std::hint::spin_loop(),
      }
    }
    Op::later(async move { receiver.await.unwrap_or_else(|_| Err(dropped())) })
  }

  pub(crate) fn offload<T: Send + 'static>(
    &self,
    work: impl FnOnce() -> Op<T> + Send + 'static,
  ) -> Op<T> {
    self.run(move || work().wait())
  }
}

/// An owner's share of a pool's threads: how many places it has, and who
/// is waiting for one.
struct Share {
  max: usize,
  places: Mutex<Places>,
}

#[derive(Default)]
struct Places {
  taken: usize,
  next: u64,
  /// The operations waiting for a place, oldest first.
  waiting: BTreeMap<u64, Waker>,
}

impl Share {
  fn places(&self) -> MutexGuard<'_, Places> {
    lock(&self.places)
  }

  /// A place, if one is free and nobody is waiting for it already.
  fn take(self: &Arc<Self>) -> Option<Place> {
    let mut places = self.places();
    if places.taken >= self.max || !places.waiting.is_empty() {
      return None;
    }
    places.taken += 1;
    Some(Place(Arc::clone(self)))
  }

  /// A place, past the share if it must be.
  fn force(self: &Arc<Self>) -> Place {
    self.places().taken += 1;
    Place(Arc::clone(self))
  }

  fn wait(self: &Arc<Self>) -> Wait {
    Wait {
      share: Arc::clone(self),
      ticket: None,
    }
  }

  /// Wakes the oldest waiter, now that a place may be free.
  fn wake_next(mut places: MutexGuard<'_, Places>) {
    let next = places.waiting.pop_first();
    drop(places);
    if let Some((_, waker)) = next {
      waker.wake();
    }
  }
}

/// A job's place in its owner's share, given back when the job is done.
struct Place(Arc<Share>);

impl Drop for Place {
  fn drop(&mut self) {
    let mut places = self.0.places();
    places.taken -= 1;
    Share::wake_next(places);
  }
}

/// Waits for a place in a share, in turn with the others waiting.
struct Wait {
  share: Arc<Share>,
  /// Where this waits in `waiting`, once it has polled and found no place.
  ticket: Option<u64>,
}

impl Future for Wait {
  type Output = Place;

  fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Place> {
    let share = Arc::clone(&self.share);
    let mut places = share.places();
    if let Some(ticket) = self.ticket.take() {
      places.waiting.remove(&ticket);
    }
    if places.taken < share.max {
      places.taken += 1;
      return Poll::Ready(Place(Arc::clone(&share)));
    }
    let ticket = places.next;
    places.next += 1;
    places.waiting.insert(ticket, context.waker().clone());
    self.ticket = Some(ticket);
    Poll::Pending
  }
}

impl Drop for Wait {
  fn drop(&mut self) {
    let Some(ticket) = self.ticket else {
      return;
    };
    let mut places = self.share.places();
    // Woken for a place it won't take now, so the next waiter gets it.
    if places.waiting.remove(&ticket).is_none() && places.taken < self.share.max {
      Share::wake_next(places);
    }
  }
}

fn dropped() -> SysError {
  SysError::io("the blocking pool dropped the operation")
}

/// The error for an operation that panicked on the pool, carrying the panic's
/// message so a bug in a store shows up as itself.
fn panicked(payload: &(dyn Any + Send)) -> SysError {
  let message = payload
    .downcast_ref::<&str>()
    .copied()
    .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
    .unwrap_or("a payload that isn't text");
  SysError::io(format!(
    "the operation panicked on the blocking pool: {message}"
  ))
}

/// Marks the thread as running a pool job until dropped, including when the
/// job panics, so the thread doesn't run later jobs inline afterwards.
struct OnPool(bool);

impl OnPool {
  fn enter() -> Self {
    Self(ON_POOL.replace(true))
  }
}

impl Drop for OnPool {
  fn drop(&mut self) {
    ON_POOL.set(self.0);
  }
}

pub struct Offload<T: ?Sized> {
  inner: Arc<T>,
  pool: BlockingPool,
}

impl<T: ?Sized> fmt::Debug for Offload<T> {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.debug_struct("Offload").finish_non_exhaustive()
  }
}

impl<T> Offload<T> {
  pub fn new(inner: T, pool: BlockingPool) -> Self {
    Self {
      inner: Arc::new(inner),
      pool,
    }
  }
}

impl<T: ?Sized> Offload<T> {
  pub fn shared(inner: Arc<T>, pool: BlockingPool) -> Self {
    Self { inner, pool }
  }

  fn call<U: Send + 'static>(
    &self,
    work: impl FnOnce(&T) -> Op<U> + Send + 'static,
  ) -> Op<U>
  where
    T: Send + Sync + 'static,
  {
    let inner = Arc::clone(&self.inner);
    self.pool.offload(move || work(&inner))
  }
}

impl<T: FileSystem + ?Sized + 'static> FileSystem for Offload<T> {
  fn caps(&self) -> MountCaps {
    self.inner.caps()
  }

  fn features(&self) -> MountFeatures {
    self.inner.features()
  }

  fn blocking(&self) -> bool {
    false
  }

  fn stable_ids(&self) -> bool {
    self.inner.stable_ids()
  }

  fn root(&self) -> NodeId {
    self.inner.root()
  }

  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId> {
    let name = name.to_owned();
    self.call(move |fs| fs.lookup(dir, &name))
  }

  fn parent(&self, dir: NodeId) -> Op<Option<(NodeId, String)>> {
    self.call(move |fs| fs.parent(dir))
  }

  fn getattr(&self, node: NodeId) -> Op<Metadata> {
    self.call(move |fs| fs.getattr(node))
  }

  fn kind(&self, node: NodeId) -> Op<Kind> {
    self.call(move |fs| fs.kind(node))
  }

  fn create(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<NodeId> {
    let name = name.to_owned();
    self.call(move |fs| fs.create(dir, &name, kind, mode, exclusive))
  }

  fn symlink(&self, dir: NodeId, name: &str, target: &str) -> Op<NodeId> {
    let (name, target) = (name.to_owned(), target.to_owned());
    self.call(move |fs| fs.symlink(dir, &name, &target))
  }

  fn readlink(&self, node: NodeId) -> Op<String> {
    self.call(move |fs| fs.readlink(node))
  }

  fn link(&self, node: NodeId, dir: NodeId, name: &str) -> Op<()> {
    let name = name.to_owned();
    self.call(move |fs| fs.link(node, dir, &name))
  }

  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    self.call(move |fs| fs.read(node, offset, len))
  }

  // The closure owns `data`, charged, until a pool thread has written it.
  fn write(&self, node: NodeId, offset: u64, data: VmBytes) -> Op<u64> {
    self.call(move |fs| fs.write(node, offset, data))
  }

  fn append(&self, node: NodeId, data: VmBytes) -> Op<u64> {
    self.call(move |fs| fs.append(node, data))
  }

  fn setattr(&self, node: NodeId, attr: Attr) -> Op<()> {
    self.call(move |fs| fs.setattr(node, attr))
  }

  fn readdir(&self, dir: NodeId, cursor: Option<String>, limit: u32) -> Op<Page> {
    self.call(move |fs| fs.readdir(dir, cursor, limit))
  }

  fn rename(
    &self,
    (from_dir, from): (NodeId, &str),
    (to_dir, to): (NodeId, &str),
    mode: RenameMode,
  ) -> Op<()> {
    let (from, to) = (from.to_owned(), to.to_owned());
    self.call(move |fs| fs.rename((from_dir, &from), (to_dir, &to), mode))
  }

  fn unlink(&self, dir: NodeId, name: &str, kind: RemoveKind) -> Op<()> {
    let name = name.to_owned();
    self.call(move |fs| fs.unlink(dir, &name, kind))
  }

  fn replace(&self, dir: NodeId, name: &str, data: VmBytes, mode: u32) -> Op<Replaced> {
    let name = name.to_owned();
    self.call(move |fs| fs.replace(dir, &name, data, mode))
  }

  fn open(&self, node: NodeId) -> Op<()> {
    self.call(move |fs| fs.open(node))
  }

  fn lock_view(&self) -> SysResult<Arc<dyn crate::FileLockView>> {
    self.inner.lock_view()
  }

  fn lock_handle(&self, node: NodeId) -> SysResult<Box<dyn crate::FileLock>> {
    self.inner.lock_handle(node)
  }

  fn forget(&self, node: NodeId) {
    if BlockingPool::on_pool() {
      self.inner.forget(node);
      return;
    }
    let inner = Arc::clone(&self.inner);
    self.pool.spawn(Box::new(move || inner.forget(node)));
  }

  fn sync(&self, node: NodeId) -> Op<()> {
    self.call(move |fs| fs.sync(node))
  }

  fn set_clock(&self, clock: crate::WallClock) {
    self.inner.set_clock(clock);
  }

  fn control_effect(
    &self,
    node: NodeId,
    name: &str,
    value: Option<&pocket_abi::Json>,
  ) -> SysResult<pocket_abi::Effect> {
    self.inner.control_effect(node, name, value)
  }

  fn control(
    &self,
    node: NodeId,
    name: &str,
    value: Option<VmBuffer<pocket_abi::Json>>,
  ) -> Op<serde_json::Value> {
    let name = name.to_owned();
    self.call(move |fs| fs.control(node, &name, value))
  }
}

impl<T: Txn + ?Sized + 'static> Txn for Offload<T> {
  fn recovery_provider(&self) -> (String, u32) {
    self.inner.recovery_provider()
  }

  fn base(&self) -> Option<Version> {
    self.inner.base()
  }

  fn stage(&self) -> Op<Option<Staged>> {
    self.call(Txn::stage)
  }

  fn rebase(&self, staged: &Staged, onto: &Version) -> Op<Version> {
    let (staged, onto) = (staged.clone(), onto.clone());
    self.call(move |fs| fs.rebase(&staged, &onto))
  }

  fn adopt(&self, staged: &Staged, version: &Version) -> Op<()> {
    let (staged, version) = (staged.clone(), version.clone());
    self.call(move |fs| fs.adopt(&staged, &version))
  }

  fn checkout(&self, version: Option<&Version>) -> Op<()> {
    let version = version.cloned();
    self.call(move |fs| fs.checkout(version.as_ref()))
  }

  fn restores(&self) -> bool {
    self.inner.restores()
  }

  fn restore(&self, base: Option<&Version>, version: &Version) -> Op<()> {
    let (base, version) = (base.cloned(), version.clone());
    self.call(move |fs| fs.restore(base.as_ref(), &version))
  }

  fn resident(&self) -> u64 {
    self.inner.resident()
  }

  fn trim(&self) -> u64 {
    self.inner.trim()
  }

  fn restore_reads(&self, reads: &ReadSet) -> Op<()> {
    let reads = reads.clone();
    self.call(move |fs| fs.restore_reads(&reads))
  }
}

impl<T: Objects + ?Sized + 'static> Objects for Offload<T> {
  fn get(&self, id: &str) -> Op<Vec<u8>> {
    let id = id.to_owned();
    self.call(move |objects| objects.get(&id))
  }

  fn put(&self, data: Vec<u8>) -> Op<String> {
    self.call(move |objects| objects.put(data))
  }

  fn reserve(&self) -> Op<u64> {
    self.call(Objects::reserve)
  }

  fn reserve_imported(&self, blocks: std::collections::BTreeSet<u64>) -> Op<()> {
    self.call(move |objects| objects.reserve_imported(blocks))
  }

  fn put_all(&self, data: Vec<Vec<u8>>) -> Op<Vec<String>> {
    self.call(move |objects| objects.put_all(data))
  }

  fn has(&self, id: &str) -> Op<bool> {
    let id = id.to_owned();
    self.call(move |objects| objects.has(&id))
  }

  fn pin(&self, id: &str) -> SysResult<()> {
    self.inner.pin(id)
  }

  fn unpin(&self, id: &str) {
    self.inner.unpin(id);
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_job_no_thread_can_run_runs_on_the_caller_rather_than_never() {
    // A pool that can't start a thread, as when the process is at its limit.
    let threads = Arc::new(Threads {
      queue: Mutex::default(),
      queued: AtomicUsize::new(0),
      ready: Condvar::new(),
      max: 0,
      idle_for: IDLE_FOR,
    });
    let pool = BlockingPool::from_spawn(Arc::new(move |job| threads.spawn(job)));
    let (done, finished) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
      let caller = std::thread::current().id();
      let ran_on = pool.run(|| Ok(std::thread::current().id())).wait();
      let _ = done.send(ran_on.map(|ran_on| ran_on == caller));
    });
    let on_caller = finished
      .recv_timeout(Duration::from_secs(10))
      .expect("the operation never finished");
    assert_eq!(on_caller, Ok(true));
  }

  #[test]
  fn an_inline_pool_runs_a_job_on_the_caller() {
    let caller = std::thread::current().id();
    let ran_on = BlockingPool::inline()
      .run(|| Ok(std::thread::current().id()))
      .wait();
    assert_eq!(ran_on, Ok(caller));
  }

  #[test]
  fn a_panicking_operation_reports_its_message() {
    let pool = BlockingPool::threads();
    let result = pool.run::<()>(|| panic!("the store broke at {}", 7)).wait();
    let error = result.expect_err("the operation panicked");
    assert_eq!(error.errno, pocket_abi::Errno::Eio);
    assert!(
      error.message.contains("the store broke at 7"),
      "{}",
      error.message
    );
  }

  #[test]
  fn a_panic_on_the_caller_thread_doesnt_leave_it_marked_as_on_the_pool() {
    // A pool that runs each job on the calling thread, as the fallback does.
    let pool = BlockingPool::new(|job: BlockingJob| {
      let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
    });
    assert!(!BlockingPool::on_pool());
    pool.spawn(Box::new(|| panic!("boom")));
    assert!(!BlockingPool::on_pool());
  }
}
