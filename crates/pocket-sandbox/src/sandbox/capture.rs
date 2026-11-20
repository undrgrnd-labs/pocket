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
  owner: Option<ThreadId>,
  blocked: usize,
  waiters: Vec<Waker>,
  deferred: Vec<Box<dyn FnOnce() + Send>>,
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

  pub(super) fn admit(self: &Arc<Self>) -> SysResult<Admission> {
    let mut state = self.thawed()?;
    state.active += 1;
    Ok(Admission(Arc::clone(self)))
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
    let state = lock(&self.0);
    if state.closed {
      return Err(closed());
    }
    if state.frozen {
      return Err(capturing());
    }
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
  /// Closes admission until dropped; refuses unless the root runs alone.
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
