use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::thread::{self, ThreadId};

use pocket_abi::{Errno, PendingReply, Reply, Request, SysError, SysResult, lock};

use super::{Sandbox, Target};
use crate::{Draft, Manifest, ProcessImage};

#[derive(Default)]
pub(super) struct Gate(Mutex<State>, Condvar);

#[derive(Default)]
struct State {
  active: usize,
  frozen: bool,
  closed: bool,
  presence: Presence,
  owner: Option<ThreadId>,
  blocked: usize,
  waiters: Vec<Waker>,
  deferred: Vec<Box<dyn FnOnce() + Send>>,
}

/// Whether the agent is in the sandbox: here, perhaps leaving because a
/// draft was taken, or gone for good once the host kept or abandoned the
/// sandbox. It lives with the gate's count of what's let in, so each entry
/// point checks it as it's let in: a request is either let in before a
/// draft, which the capture waits for and which then holds what it did, or
/// sees the draft.
#[derive(Default, Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Presence {
  #[default]
  Here,
  Drafted,
  Gone,
}

/// Who is asking to be let in, which decides what the agent's
/// [`Presence`] allows.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Actor {
  /// The engine. A draft doesn't stop it: carrying on here after one puts
  /// the agent back here. Once the agent is gone, nothing it does would
  /// last, so it's refused.
  Engine,
  /// The host acting on the sandbox itself: its own requests, commits and
  /// captures. It knows about the draft it took, so only a gone agent
  /// refuses it.
  Host,
  /// The host approving or refusing a held call. A draft carries the held
  /// calls, so once one is taken, a call approved here would run here and
  /// again wherever the draft is swapped in: refused until the agent is
  /// back here.
  Approval,
  /// A tool call's [`Caller`](crate::Caller). A kept call's reply tells the
  /// agent it's done, so what a request did here after a draft would be
  /// lost if the agent is swapped out: refused until the agent is back
  /// here.
  Caller,
}

fn drafted() -> SysError {
  SysError::new(
    Errno::Estale,
    "a draft was taken of this sandbox, and the agent may be swapped out of \
     it, so nothing done here may last",
  )
}

fn gone() -> SysError {
  SysError::new(
    Errno::Estale,
    "the agent was swapped out of this sandbox, so nothing done here would \
     last",
  )
}

impl Presence {
  /// What the presence becomes once `actor` is let in, or why it's
  /// refused: the engine carrying on after a draft puts the agent back
  /// here.
  fn admit(self, actor: Actor) -> SysResult<Self> {
    match (self, actor) {
      (Self::Here, _) | (Self::Drafted, Actor::Host) => Ok(self),
      (Self::Drafted, Actor::Engine) => Ok(Self::Here),
      (Self::Drafted, _) => Err(drafted()),
      (Self::Gone, _) => Err(gone()),
    }
  }
}

impl State {
  /// Lets `actor` in as the agent's presence allows.
  fn present(&mut self, actor: Actor) -> SysResult<()> {
    self.presence = self.presence.admit(actor)?;
    Ok(())
  }
}

pub(super) struct Admission(Arc<Gate>);
pub(super) struct Frozen(Arc<Gate>, PhantomData<*const ()>);

fn capturing() -> SysError {
  SysError::new(Errno::Ebusy, "checkpoint capture is in progress")
}

fn closed() -> SysError {
  SysError::new(Errno::Ebadf, "sandbox is closed")
}

impl Gate {
  pub(super) fn observe(self: &Arc<Self>) -> Option<Admission> {
    let mut state = lock(&self.0);
    if state.frozen {
      return None;
    }
    state.active += 1;
    Some(Admission(Arc::clone(self)))
  }
  pub(super) fn mutate(self: &Arc<Self>, action: impl FnOnce() + Send + 'static) {
    self.mutate_admitted(move |_admission| action());
  }

  pub(super) fn mutate_admitted(
    self: &Arc<Self>,
    action: impl FnOnce(Admission) + Send + 'static,
  ) {
    let mut state = lock(&self.0);
    state.active += 1;
    let admission = Admission(Arc::clone(self));
    if state.frozen {
      state.deferred.push(Box::new(move || action(admission)));
      return;
    }
    drop(state);
    action(admission);
  }

  pub(super) fn enter(self: &Arc<Self>) -> SysResult<Admission> {
    let mut state = lock(&self.0);
    if state.closed {
      return Err(closed());
    }
    if state.frozen {
      return Err(capturing());
    }
    state.active += 1;
    Ok(Admission(Arc::clone(self)))
  }

  /// Lets the engine in, as [`enter`](Self::enter) does, if the agent's
  /// presence allows it.
  pub(super) fn enter_as(self: &Arc<Self>, actor: Actor) -> SysResult<Admission> {
    let mut state = lock(&self.0);
    if state.closed {
      return Err(closed());
    }
    if state.frozen {
      return Err(capturing());
    }
    state.present(actor)?;
    state.active += 1;
    Ok(Admission(Arc::clone(self)))
  }

  pub(super) fn admit(self: &Arc<Self>) -> SysResult<Admission> {
    let mut state = self.thawed()?;
    state.active += 1;
    Ok(Admission(Arc::clone(self)))
  }

  /// Lets `actor` in once any capture is over, as [`admit`](Self::admit)
  /// does, if the agent's presence allows it.
  pub(super) fn admit_as(self: &Arc<Self>, actor: Actor) -> SysResult<Admission> {
    let mut state = self.thawed()?;
    state.present(actor)?;
    state.active += 1;
    Ok(Admission(Arc::clone(self)))
  }

  /// Fails as letting `actor` in would, without letting it in or changing
  /// anything.
  pub(super) fn check(&self, actor: Actor) -> SysResult<()> {
    lock(&self.0).presence.admit(actor).map(drop)
  }

  pub(super) fn presence(&self) -> Presence {
    lock(&self.0).presence
  }

  /// Notes that a draft was taken, unless the agent has left already.
  pub(super) fn drafted(&self) {
    let mut state = lock(&self.0);
    if state.presence == Presence::Here {
      state.presence = Presence::Drafted;
    }
  }

  /// Puts the agent back here after a draft, as the engine carrying on or
  /// the host superseding the draft does.
  pub(super) fn carry_on(&self) {
    let mut state = lock(&self.0);
    if state.presence == Presence::Drafted {
      state.presence = Presence::Here;
    }
  }

  /// Notes that the agent was swapped out, for good. Whatever is let in
  /// after this as anyone but the sandbox's own calls is refused.
  pub(super) fn leave(&self) {
    lock(&self.0).presence = Presence::Gone;
  }

  pub(super) fn freeze_after_thaw(self: &Arc<Self>) -> SysResult<Frozen> {
    let state = self.thawed()?;
    self.close(state)
  }

  fn thawed(&self) -> SysResult<MutexGuard<'_, State>> {
    let mut state = lock(&self.0);
    while state.frozen && !state.closed {
      if state.owner == Some(thread::current().id()) {
        return Err(capturing());
      }
      state.blocked += 1;
      state = self.1.wait(state).unwrap_or_else(PoisonError::into_inner);
      state.blocked -= 1;
    }
    if state.closed {
      return Err(closed());
    }
    Ok(state)
  }

  pub(super) fn freeze(self: &Arc<Self>) -> SysResult<Frozen> {
    let mut state = lock(&self.0);
    if state.closed {
      return Err(closed());
    }
    if state.frozen {
      return Err(capturing());
    }
    state.present(Actor::Host)?;
    self.close(state)
  }

  fn close(self: &Arc<Self>, mut state: MutexGuard<'_, State>) -> SysResult<Frozen> {
    if state.active != 0 {
      return Err(SysError::new(
        Errno::Ebusy,
        "filesystem and kernel operations must be quiet before capture",
      ));
    }
    state.frozen = true;
    state.owner = Some(thread::current().id());
    Ok(Frozen(Arc::clone(self), PhantomData))
  }

  pub(super) fn shut(&self) {
    lock(&self.0).closed = true;
  }

  pub(super) fn poll_enter(
    self: &Arc<Self>,
    context: &Context<'_>,
  ) -> Poll<SysResult<Admission>> {
    let mut state = lock(&self.0);
    if state.closed {
      return Poll::Ready(Err(closed()));
    }
    if state.frozen {
      if !state
        .waiters
        .iter()
        .any(|waker| waker.will_wake(context.waker()))
      {
        state.waiters.push(context.waker().clone());
      }
      return Poll::Pending;
    }
    state.active += 1;
    Poll::Ready(Ok(Admission(Arc::clone(self))))
  }
}

impl Drop for Admission {
  fn drop(&mut self) {
    lock(&(self.0).0).active -= 1;
  }
}

impl Drop for Frozen {
  fn drop(&mut self) {
    let mut thaw = Thaw(Some(&self.0));
    let waiters = loop {
      let deferred = {
        let mut state = lock(&(self.0).0);
        if state.deferred.is_empty() {
          state.frozen = false;
          state.owner = None;
          thaw.0 = None;
          self.0.1.notify_all();
          break std::mem::take(&mut state.waiters);
        }
        std::mem::take(&mut state.deferred)
      };
      for action in deferred {
        action();
      }
    };
    for waker in waiters {
      waker.wake();
    }
  }
}

struct Thaw<'a>(Option<&'a Gate>);

impl Drop for Thaw<'_> {
  fn drop(&mut self) {
    let Some(gate) = self.0 else {
      return;
    };
    let (deferred, waiters) = {
      let mut state = lock(&gate.0);
      state.frozen = false;
      state.owner = None;
      gate.1.notify_all();
      (
        std::mem::take(&mut state.deferred),
        std::mem::take(&mut state.waiters),
      )
    };
    drop(deferred);
    for waker in waiters {
      waker.wake();
    }
  }
}

pub(super) struct Polling {
  gate: Arc<Gate>,
  future: PendingReply,
}

impl Polling {
  pub(super) fn wrap(gate: &Arc<Gate>, future: PendingReply) -> PendingReply {
    Box::pin(Self {
      gate: Arc::clone(gate),
      future,
    })
  }
}

impl Future for Polling {
  type Output = SysResult<Reply>;

  fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
    let _admission = match self.gate.poll_enter(context) {
      Poll::Ready(Ok(admission)) => admission,
      Poll::Ready(Err(error)) => return Poll::Ready(Err(error)),
      Poll::Pending => return Poll::Pending,
    };
    self.future.as_mut().poll(context)
  }
}

/// Holds request admission closed while state is captured.
#[must_use = "retain the capture until the engine, files and kernel are saved"]
pub struct Capture {
  sandbox: Sandbox,
  frozen: Frozen,
}

impl std::fmt::Debug for Capture {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.debug_struct("Capture").finish_non_exhaustive()
  }
}

impl Capture {
  /// Commits files, kernel state and the given engine images.
  pub fn checkpoint(&self, images: Vec<ProcessImage>) -> SysResult<Manifest> {
    self.sandbox.root.checkpoint(images)
  }

  /// Saves an execution draft of the captured state.
  pub fn draft(&self, images: Vec<ProcessImage>) -> SysResult<Draft> {
    self.sandbox.draft_captured(images)
  }

  /// How many host calls wait for this capture to end.
  pub fn waiting(&self) -> usize {
    lock(&(self.frozen.0).0).blocked
  }
}

impl Sandbox {
  /// Closes admission until dropped; refuses unless the root runs alone,
  /// and with `ESTALE` once the agent was swapped out of the sandbox
  /// ([`keep`](Self::keep), [`abandon`](Self::abandon)).
  pub fn capture(&self) -> SysResult<Capture> {
    let frozen = self.root.freeze("capture")?;
    Ok(Capture {
      sandbox: self.clone(),
      frozen,
    })
  }
}

impl super::Inner {
  pub(super) fn capture_admission(
    &self,
    request: &Request,
  ) -> SysResult<Option<Admission>> {
    let admission = self.world.capture.enter()?;
    let local = self.pid == crate::process::HOST
      || match request {
        Request::Fetch { .. }
        | Request::Call { .. }
        | Request::Poll { .. }
        | Request::Sleep { .. }
        | Request::Wait { .. } => false,
        Request::Read { fd, .. } | Request::Write { fd, .. } => {
          matches!(self.target(*fd)?, Target::Node(_))
        }
        _ => true,
      };
    Ok(local.then_some(admission))
  }
}
