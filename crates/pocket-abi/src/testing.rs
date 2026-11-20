//! Test support, built only with the `testing` feature: a stand-in kernel that
//! answers the local requests a guest makes on its own and records the rest,
//! a driver that reads those recorded calls back after each tick, and ways to
//! wait for an event instead of sleeping for a fixed time.

use std::collections::VecDeque;
use std::fmt;
use std::ops::{Deref, DerefMut};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use crate::errno::{SysError, SysResult};
use crate::kernel::Kernel;
use crate::random::splitmix64;
use crate::reply::Reply;
use crate::request::Request;
use crate::sync::lock;
use crate::types::{CallId, Clock, Timestamp};
use crate::{Completion, Runner, Transition};

/// The calls a [`Queue`] has taken and not yet handed over.
#[derive(Debug, Clone, Default)]
pub struct Calls(Arc<Mutex<VecDeque<(CallId, Request)>>>);

impl Calls {
  /// Takes every call recorded so far, oldest first.
  pub fn take(&self) -> Vec<(CallId, Request)> {
    lock(&self.0).drain(..).collect()
  }

  fn push(&self, call: CallId, request: Request) {
    lock(&self.0).push_back((call, request));
  }
}

/// A kernel for tests. It answers the clock, randomness, environment,
/// arguments, working directory and yield itself, and leaves every other
/// submitted call pending, recorded in [`Queue::calls`].
pub struct Queue {
  calls: Calls,
  clock: Option<Timestamp>,
  seed: u64,
}

impl fmt::Debug for Queue {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Queue")
      .field("clock", &self.clock)
      .finish_non_exhaustive()
  }
}

impl Default for Queue {
  fn default() -> Self {
    Self::new()
  }
}

impl Queue {
  /// A kernel with the system clock, a fixed seed and no calls recorded.
  pub fn new() -> Self {
    Self {
      calls: Calls::default(),
      clock: None,
      seed: 0x9E37_79B9_7F4A_7C15,
    }
  }

  /// Fixes the time the kernel reports. Without it, the host's clock answers.
  #[must_use]
  pub fn with_clock(mut self, now: Timestamp) -> Self {
    self.clock = Some(now);
    self
  }

  /// A handle on the calls this kernel records. It stays valid after the
  /// kernel itself moves into a runner.
  pub fn calls(&self) -> Calls {
    self.calls.clone()
  }

  fn now(&self) -> Timestamp {
    self.clock.unwrap_or_else(Timestamp::now)
  }

  fn local(&mut self, request: &Request) -> Option<SysResult<Reply>> {
    Some(Ok(match request {
      Request::Now {
        clock: Clock::Realtime | Clock::Monotonic,
      } => Reply::Time(self.now()),
      Request::Random { len } => {
        let mut bytes = Vec::with_capacity(*len as usize);
        while bytes.len() < *len as usize {
          bytes.extend_from_slice(&splitmix64(&mut self.seed).to_le_bytes());
        }
        bytes.truncate(*len as usize);
        Reply::Bytes(bytes)
      }
      Request::Environ => Reply::Pairs(Vec::new()),
      Request::Args => Reply::Strings(Vec::new()),
      Request::Cwd => Reply::Path("/".to_owned()),
      Request::Yield => Reply::Unit,
      _ => return None,
    }))
  }
}

impl Kernel for Queue {
  fn submit(&mut self, call: CallId, request: Request) -> Option<SysResult<Reply>> {
    if let Some(reply) = self.local(&request) {
      return Some(reply);
    }

    self.calls.push(call, request);
    None
  }

  fn block(&mut self, request: Request) -> SysResult<Reply> {
    self.local(&request).unwrap_or_else(|| {
      Err(SysError::unsupported(format!(
        "blocking {}",
        request.name()
      )))
    })
  }
}

/// A runner paired with the [`Calls`] its [`Queue`] records. It derefs to the
/// runner, so a test uses it as the runner and adds [`Driven::pending`].
#[derive(Debug)]
pub struct Driven<R> {
  runner: R,
  calls: Calls,
}

impl<R: Runner> Driven<R> {
  /// Pairs `runner` with `calls`, the record of the [`Queue`] it runs over.
  pub fn new(runner: R, calls: Calls) -> Self {
    Self { runner, calls }
  }

  /// Ticks with `completions` and returns the transition with the calls the
  /// guest left pending during the tick.
  ///
  /// # Panics
  ///
  /// If the tick fails.
  pub fn tick_calls(
    &mut self,
    completions: &[Completion],
  ) -> (Transition, Vec<(CallId, Request)>) {
    let transition = self.runner.tick(completions).expect("tick");
    (transition, self.calls.take())
  }

  /// Ticks with `completions` and returns the calls the guest left pending.
  ///
  /// # Panics
  ///
  /// If the tick fails, the guest doesn't go idle, or it left no call pending.
  pub fn pending(&mut self, completions: &[Completion]) -> Vec<(CallId, Request)> {
    let (transition, pending) = self.tick_calls(completions);
    assert!(
      matches!(transition, Transition::Idle { .. }),
      "expected the guest to wait on calls, got {transition:?}"
    );
    assert!(
      !pending.is_empty(),
      "expected the guest to leave calls pending"
    );
    pending
  }
}

impl<R> Deref for Driven<R> {
  type Target = R;

  fn deref(&self) -> &R {
    &self.runner
  }
}

impl<R> DerefMut for Driven<R> {
  fn deref_mut(&mut self) -> &mut R {
    &mut self.runner
  }
}

/// Long enough for any wait on a loaded machine, and short enough to say what
/// was awaited before nextest kills a test at 30 seconds.
pub const PATIENCE: Duration = Duration::from_secs(20);

/// Polls `condition` until it holds, and panics saying `what` if it doesn't
/// within [`PATIENCE`]. A test waits with this for an event it can observe
/// rather than sleeping for a time it hopes is long enough.
///
/// # Panics
///
/// If `condition` still doesn't hold after [`PATIENCE`].
pub fn eventually(what: &str, mut condition: impl FnMut() -> bool) {
  let deadline = Instant::now() + PATIENCE;
  while !condition() {
    assert!(Instant::now() < deadline, "timed out waiting for {what}");
    std::thread::sleep(Duration::from_millis(1));
  }
}

/// A gate a test keeps closed to hold a call inside a worker or a blocking
/// pool, and opens when it chooses. Clones share one gate.
#[derive(Debug, Clone, Default)]
pub struct Latch(Arc<(Mutex<bool>, Condvar)>);

impl Latch {
  /// Opens the latch, releasing every thread waiting on it, now or later.
  pub fn open(&self) {
    let (open, changed) = &*self.0;
    *lock(open) = true;
    changed.notify_all();
  }

  /// A guard that opens the latch when it's dropped. Bind it after whatever
  /// joins the threads the latch holds, such as a scheduler, so that a test
  /// that fails before it opens the latch unwinds instead of deadlocking.
  pub fn open_on_drop(&self) -> OpenOnDrop {
    OpenOnDrop(self.clone())
  }

  /// Blocks the calling thread until the latch opens.
  pub fn wait(&self) {
    let (open, changed) = &*self.0;
    let mut open = lock(open);
    while !*open {
      open = changed
        .wait(open)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
  }
}

/// Opens its [`Latch`] when dropped: see [`Latch::open_on_drop`].
#[derive(Debug)]
#[must_use = "the latch opens when the guard is dropped"]
pub struct OpenOnDrop(Latch);

impl Drop for OpenOnDrop {
  fn drop(&mut self) {
    self.0.open();
  }
}
