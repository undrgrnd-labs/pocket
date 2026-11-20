use crate::time::Instant;
use std::fmt;
use std::future::{Future, poll_fn};
use std::pin::{Pin, pin};
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Wake, Waker};
use std::thread::{self, Thread};

use crate::errno::{Errno, SysError, SysResult};
use crate::reply::Reply;
use crate::sync::lock;

/// A call's reply that isn't ready yet.
pub type PendingReply = Pin<Box<dyn Future<Output = SysResult<Reply>> + Send>>;

/// A call that is still running: its [`PendingReply`] to poll, and, if the
/// call can't finish before some time, a deadline for it.
pub struct Waiting {
  future: PendingReply,
  deadline: Option<Instant>,
}

impl fmt::Debug for Waiting {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Waiting")
      .field("deadline", &self.deadline)
      .finish_non_exhaustive()
  }
}

struct Sleep(Instant);

impl Future for Sleep {
  type Output = SysResult<Reply>;

  fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Self::Output> {
    if Instant::now() >= self.0 {
      Poll::Ready(Ok(Reply::Unit))
    } else {
      Poll::Pending
    }
  }
}

impl Waiting {
  pub fn new(future: impl Future<Output = SysResult<Reply>> + Send + 'static) -> Self {
    Self::pending(Box::pin(future))
  }

  pub fn pending(future: PendingReply) -> Self {
    Self {
      future,
      deadline: None,
    }
  }

  pub fn until(deadline: Instant) -> Self {
    Self {
      future: Box::pin(Sleep(deadline)),
      deadline: Some(deadline),
    }
  }

  pub fn by(mut self, deadline: Instant) -> Self {
    self.deadline = Some(deadline);
    self
  }

  pub fn deadline(&self) -> Option<Instant> {
    self.deadline
  }

  pub fn poll(&mut self, waker: &Waker) -> Poll<SysResult<Reply>> {
    self.future.as_mut().poll(&mut Context::from_waker(waker))
  }

  /// Polls until the reply is ready, parking this thread between polls
  /// until the future's waker fires or the deadline passes.
  pub fn wait(mut self) -> SysResult<Reply> {
    let deadline = self.deadline;
    block_on_until(poll_fn(|context| self.poll(context.waker())), || deadline)
  }
}

pub fn park(deadline: Option<Instant>) {
  match deadline {
    Some(deadline) => {
      thread::park_timeout(deadline.saturating_duration_since(Instant::now()));
    }
    None => thread::park(),
  }
}

/// The result of [`Kernel::begin`](crate::Kernel::begin): a call's reply if
/// it's already there, or a [`Waiting`] to poll for it.
pub enum Blocked {
  /// The call is done.
  Ready(SysResult<Reply>),
  /// The call is still running.
  Waiting(Waiting),
}

impl fmt::Debug for Blocked {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Ready(result) => formatter.debug_tuple("Ready").field(result).finish(),
      Self::Waiting(waiting) => formatter.debug_tuple("Waiting").field(waiting).finish(),
    }
  }
}

impl Blocked {
  pub fn wait(self) -> SysResult<Reply> {
    match self {
      Self::Ready(result) => result,
      Self::Waiting(waiting) => waiting.wait(),
    }
  }
}

struct ThreadWaker(Thread);

impl Wake for ThreadWaker {
  fn wake(self: Arc<Self>) {
    self.0.unpark();
  }

  fn wake_by_ref(self: &Arc<Self>) {
    self.0.unpark();
  }
}

pub fn thread_waker() -> Waker {
  Waker::from(Arc::new(ThreadWaker(thread::current())))
}

/// Runs `future` to completion on this thread, parking between polls until
/// its waker fires. A Wasm guest has one thread and so nothing that could wake
/// it, so there it polls again at once instead.
pub fn block_on<F: Future>(future: F) -> F::Output {
  block_on_until(future, || None)
}

/// Like [`block_on`], but also wakes to poll again at the time `until`
/// returns, if it returns one, for a future that has to be polled when a time
/// comes because nothing else will wake it. `until` is asked afresh before
/// each park, so a future whose time moves can say so. Once the time has
/// passed it polls without parking until the future stops being pending, so
/// a future that is still pending after its time is polled in a loop.
///
/// This is the one place that parks a thread until something is ready.
pub fn block_on_until<F: Future>(
  future: F,
  mut until: impl FnMut() -> Option<Instant>,
) -> F::Output {
  let mut future = pin!(future);
  #[cfg(not(target_family = "wasm"))]
  let waker = thread_waker();
  #[cfg(target_family = "wasm")]
  let waker = Waker::noop().clone();
  let mut context = Context::from_waker(&waker);
  loop {
    if let Poll::Ready(output) = future.as_mut().poll(&mut context) {
      return output;
    }
    #[cfg(not(target_family = "wasm"))]
    park(until());
    #[cfg(target_family = "wasm")]
    match until() {
      Some(time) => park(Some(time)),
      None => std::hint::spin_loop(),
    }
  }
}

#[derive(Debug, Default)]
struct GateState {
  waker: Option<Waker>,
  blocked: bool,
  deadline: Option<Instant>,
  /// Whether the command was asked to unwind out of the import it's
  /// blocked in.
  unwind: bool,
  /// Why the call the command is blocked in can't be unwound, if it can't.
  refusal: Option<String>,
}

/// What a guest that runs in slices shares with the code that drives it: the
/// waker to poll its blocked calls with, whether it is blocked in one and
/// until when, and the state of an unwind. The guest's imports wait through
/// it ([`wait`](Self::wait)); the driver reads it through [`Sliced`].
#[derive(Debug, Default)]
pub struct Gate(Mutex<GateState>);

impl Gate {
  fn state(&self) -> MutexGuard<'_, GateState> {
    lock(&self.0)
  }

  /// Sets the waker the calls blocked in this slice are polled with.
  pub fn admit(&self, waker: &Waker) {
    let mut state = self.state();
    match &mut state.waker {
      Some(current) => waker.clone_into(current),
      None => state.waker = Some(waker.clone()),
    }
  }

  /// Takes the waker back when a slice returns, so a later poll that no one
  /// admitted a waker for doesn't wake a driver that has moved on.
  pub fn release(&self) {
    self.state().waker = None;
  }

  /// Whether the guest is blocked in an import's wait now.
  pub fn blocked(&self) -> bool {
    self.state().blocked
  }

  /// When the wait the guest is blocked in ends on its own, such as a
  /// sleep's timer, or `None` if it isn't blocked or the wait has no
  /// deadline.
  pub fn deadline(&self) -> Option<Instant> {
    let state = self.state();
    state.deadline.filter(|_| state.blocked)
  }

  /// Notes why the call the command is about to block in can't be
  /// unwound, or with `None`, that it can.
  pub fn refuse(&self, refusal: Option<String>) {
    self.state().refusal = refusal;
  }

  /// Why the command can't unwind now, or `None` if it can: it must be
  /// blocked in a call that can be issued again.
  pub fn refusal(&self) -> Option<String> {
    let state = self.state();
    if !state.blocked {
      return Some("the command isn't blocked in an import".to_owned());
    }
    state.refusal.clone()
  }

  /// Asks the blocked import to give up its call and unwind, the next time
  /// it's polled.
  pub fn unwind(&self) {
    self.state().unwind = true;
  }

  /// Whether the command was asked to unwind and hasn't rewound since.
  pub fn unwinding(&self) -> bool {
    self.state().unwind
  }

  /// Clears an unwind, for a command rewinding into its import.
  pub fn rewind(&self) {
    let mut state = self.state();
    state.unwind = false;
    state.blocked = false;
    state.deadline = None;
  }

  /// A future for `waiting`, the kernel's wait for a call's reply, that
  /// reports its state to this gate. It resolves with the reply, or with
  /// `ECANCELED` if the command was asked to unwind.
  pub fn wait(self: &Arc<Self>, waiting: Waiting) -> Gated {
    Gated {
      waiting,
      gate: Arc::clone(self),
    }
  }
}

/// A [`Waiting`] being polled through a [`Gate`], which records whether it is
/// still pending and until when.
#[derive(Debug)]
pub struct Gated {
  waiting: Waiting,
  gate: Arc<Gate>,
}

impl Future for Gated {
  type Output = SysResult<Reply>;

  fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
    {
      // Checked before the call is polled, so an unwind never drops a reply
      // the call has taken.
      let mut state = self.gate.state();
      if state.unwind {
        state.blocked = false;
        return Poll::Ready(Err(SysError::new(
          Errno::Ecanceled,
          "the command is unwinding",
        )));
      }
    }
    let waker = self
      .gate
      .state()
      .waker
      .clone()
      .unwrap_or_else(|| context.waker().clone());
    let polled = self.waiting.poll(&waker);
    let deadline = self.waiting.deadline();
    let mut state = self.gate.state();
    state.blocked = polled.is_pending();
    state.deadline = deadline;
    polled
  }
}

impl Drop for Gated {
  fn drop(&mut self) {
    self.gate.state().blocked = false;
  }
}

/// A future that runs in slices, with the [`Gate`] its imports wait through. A
/// slice polls it once, with the driver's waker admitted to the gate for the
/// poll. It ends pending, either suspended where it ran out of fuel, or
/// blocked in an import, until the gate's deadline or its waker.
pub struct Sliced<T> {
  future: Pin<Box<dyn Future<Output = T> + Send>>,
  gate: Arc<Gate>,
}

/// How a slice of a [`Sliced`] ended.
#[derive(Debug)]
pub enum Slice<T> {
  /// Out of fuel: it can run again at once.
  Suspended(Sliced<T>),
  /// Blocked in an import: it runs again when the waker fires, or at its
  /// deadline.
  Blocked(Sliced<T>),
  /// It finished, with this output.
  Done(T),
}

impl<T> fmt::Debug for Sliced<T> {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Sliced")
      .field("blocked", &self.is_blocked())
      .finish_non_exhaustive()
  }
}

impl<T> Sliced<T> {
  /// A future whose imports wait through `gate`.
  pub fn new(future: impl Future<Output = T> + Send + 'static, gate: Arc<Gate>) -> Self {
    Self {
      future: Box::pin(future),
      gate,
    }
  }

  /// Runs a slice, waking `waker` when a call it blocks in can proceed.
  #[must_use]
  pub fn resume_with(mut self, waker: &Waker) -> Slice<T> {
    self.gate.admit(waker);
    let polled = self.poll();
    self.gate.release();
    match polled {
      Poll::Ready(output) => Slice::Done(output),
      Poll::Pending if self.is_blocked() => Slice::Blocked(self),
      Poll::Pending => Slice::Suspended(self),
    }
  }

  /// Polls once with no waker admitted, for a driver that doesn't wait on
  /// the result, such as one unwinding a command.
  pub fn poll(&mut self) -> Poll<T> {
    self
      .future
      .as_mut()
      .poll(&mut Context::from_waker(Waker::noop()))
  }

  /// The gate its imports wait through.
  pub fn gate(&self) -> &Arc<Gate> {
    &self.gate
  }

  /// Whether it's blocked in an import's wait now.
  pub fn is_blocked(&self) -> bool {
    self.gate.blocked()
  }

  /// When the wait it's blocked in ends on its own, if it has a deadline.
  pub fn deadline(&self) -> Option<Instant> {
    self.gate.deadline()
  }
}

#[cfg(test)]
mod tests {
  use std::sync::Arc;
  use std::task::{Poll, Waker};
  use std::time::{Duration, Instant};

  use std::future::Future;
  use std::pin::Pin;
  use std::task::Context;

  use super::{Gate, Slice, Sliced, Waiting, block_on_until};
  use crate::reply::Reply;

  /// Ready once its time has come, and wakes nobody before then.
  struct At(Instant);

  impl Future for At {
    type Output = Instant;

    fn poll(self: Pin<&mut Self>, _context: &mut Context<'_>) -> Poll<Instant> {
      let now = Instant::now();
      if now >= self.0 {
        Poll::Ready(now)
      } else {
        Poll::Pending
      }
    }
  }

  #[test]
  fn block_on_until_polls_again_when_its_time_comes() {
    let deadline = Instant::now() + Duration::from_millis(30);
    let finished = block_on_until(At(deadline), || Some(deadline));
    assert!(finished >= deadline);
  }

  #[test]
  fn a_sleep_is_pending_until_its_deadline() {
    let deadline = Instant::now() + Duration::from_millis(20);
    let mut waiting = Waiting::until(deadline);
    assert_eq!(waiting.deadline(), Some(deadline));
    assert!(waiting.poll(Waker::noop()).is_pending());
    assert_eq!(waiting.wait(), Ok(Reply::Unit));
    assert!(Instant::now() >= deadline);
  }

  #[test]
  fn a_ready_future_needs_no_wait() {
    let mut waiting = Waiting::new(async { Ok(Reply::Unit) });
    assert_eq!(waiting.deadline(), None);
    assert_eq!(waiting.poll(Waker::noop()), Poll::Ready(Ok(Reply::Unit)));
  }

  #[test]
  fn a_slice_blocked_in_the_gate_reports_its_deadline_and_keeps_no_waker() {
    let gate = Arc::new(Gate::default());
    let deadline = Instant::now() + Duration::from_secs(60);
    let waiting = Waiting::until(deadline);
    let sliced = Sliced::new(
      {
        let gate = Arc::clone(&gate);
        async move { gate.wait(waiting).await }
      },
      Arc::clone(&gate),
    );
    let Slice::Blocked(sliced) = sliced.resume_with(Waker::noop()) else {
      panic!("not blocked");
    };
    assert!(sliced.is_blocked());
    assert_eq!(sliced.deadline(), Some(deadline));
    assert!(gate.state().waker.is_none());
  }
}
