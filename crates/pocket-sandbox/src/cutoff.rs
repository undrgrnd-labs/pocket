use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use pocket_abi::{Errno, PendingReply, Reply, Request, SysError, SysResult, lock};

/// How far [`Process::cut`](crate::Process::cut) has cut a process off from
/// the outside, as a kill begins. Each level includes the one before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Cutoff {
  /// The process's descriptors 0, 1 and 2 are severed: a read of stdin,
  /// waiting or new, gets end of file, and a write to stdout or stderr fails
  /// with `EPIPE`.
  Stdio,
  /// Every call that is in flight or that the process makes next fails with
  /// `ECANCELED`, except the few that let it wind down: cancel, close, exit,
  /// kill and yield, and reads of its arguments, environment, working
  /// directory, the time and randomness.
  All,
}

impl Cutoff {
  fn level(cutoff: Option<Self>) -> u8 {
    match cutoff {
      None => 0,
      Some(Self::Stdio) => 1,
      Some(Self::All) => 2,
    }
  }

  fn of(level: u8) -> Option<Self> {
    match level {
      0 => None,
      1 => Some(Self::Stdio),
      _ => Some(Self::All),
    }
  }
}

#[derive(Default)]
struct Wakers {
  next: u64,
  waiting: BTreeMap<u64, Waker>,
}

#[derive(Default)]
pub(crate) struct Cut {
  level: AtomicU8,
  wakers: Mutex<Wakers>,
}

impl Cut {
  fn wakers(&self) -> MutexGuard<'_, Wakers> {
    lock(&self.wakers)
  }

  pub(crate) fn cutoff(&self) -> Option<Cutoff> {
    Cutoff::of(self.level.load(Ordering::Acquire))
  }

  pub(crate) fn raise(&self, cutoff: Cutoff) {
    let level = Cutoff::level(Some(cutoff));
    if self.level.fetch_max(level, Ordering::AcqRel) >= level {
      return;
    }
    let waiting = std::mem::take(&mut self.wakers().waiting);
    for waker in waiting.into_values() {
      waker.wake();
    }
  }

  fn register(&self, key: &mut Option<u64>, waker: &Waker) {
    let mut wakers = self.wakers();
    let id = *key.get_or_insert_with(|| {
      wakers.next += 1;
      wakers.next
    });
    match wakers.waiting.get_mut(&id) {
      Some(current) if current.will_wake(waker) => {}
      Some(current) => waker.clone_into(current),
      None => {
        wakers.waiting.insert(id, waker.clone());
      }
    }
  }

  fn forget(&self, key: u64) {
    self.wakers().waiting.remove(&key);
  }
}

pub(crate) fn survives(request: &Request) -> bool {
  matches!(
    request,
    Request::Cancel { .. }
      | Request::Close { .. }
      | Request::Exit { .. }
      | Request::Args
      | Request::Environ
      | Request::Cwd
      | Request::Now { .. }
      | Request::Random { .. }
      | Request::Yield
      | Request::Kill { .. }
  )
}

pub(crate) fn canceled(name: &str) -> SysError {
  SysError::new(
    Errno::Ecanceled,
    format!("{name} was cut off because the process is being killed"),
  )
}

pub(crate) fn broken() -> SysError {
  SysError::new(
    Errno::Epipe,
    "output was cut off because the process is being killed",
  )
}

pub(crate) enum Resume {
  Keep,
  Eof,
  Broken,
  Again(Box<dyn Fn() -> PendingReply + Send>),
}

pub(crate) struct Severable {
  cut: Arc<Cut>,
  future: PendingReply,
  seen: Option<Cutoff>,
  resume: Resume,
  name: &'static str,
  survives: bool,
  key: Option<u64>,
}

impl Severable {
  pub(crate) fn new(
    cut: Arc<Cut>,
    name: &'static str,
    survives: bool,
    resume: Resume,
    future: PendingReply,
  ) -> Self {
    Self {
      cut,
      future,
      seen: None,
      resume,
      name,
      survives,
      key: None,
    }
  }

  fn changed(&mut self) -> Option<SysResult<Reply>> {
    let cutoff = self.cut.cutoff();
    if cutoff <= self.seen {
      return None;
    }
    self.seen = cutoff;
    if cutoff == Some(Cutoff::All) && !self.survives {
      return Some(Err(canceled(self.name)));
    }
    match &self.resume {
      Resume::Keep => None,
      Resume::Eof => Some(Ok(Reply::Bytes(Vec::new()))),
      Resume::Broken => Some(Err(broken())),
      Resume::Again(again) => {
        self.future = again();
        None
      }
    }
  }
}

impl Future for Severable {
  type Output = SysResult<Reply>;

  fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
    let this = self.get_mut();
    if let Some(result) = this.changed() {
      return Poll::Ready(result);
    }
    let polled = this.future.as_mut().poll(context);
    if polled.is_ready() {
      return polled;
    }
    this.cut.register(&mut this.key, context.waker());
    if this.cut.cutoff() > this.seen {
      context.waker().wake_by_ref();
    }
    Poll::Pending
  }
}

impl Drop for Severable {
  fn drop(&mut self) {
    if let Some(key) = self.key {
      self.cut.forget(key);
    }
  }
}
