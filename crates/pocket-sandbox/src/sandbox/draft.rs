//! Drafts: capturing a sandbox to swap its agent out of memory without
//! making a generation, and swapping it back in.
//!
//! A draft is taken on demand, when an agent must leave memory, and only at
//! a point where everything it's waiting for can be had again: the root
//! process alone, with every call in flight either one to the outside world
//! (a fetch or a tool call) or safe to issue again. It goes into the
//! context's one draft slot ([`Manifests::save_draft`]).
//!
//! While the agent is out, a [`Keeper`] keeps its calls to the outside world
//! running and saves each reply into the slot with the draft
//! ([`Manifests::save_reply`]) before it lets go of it. The sandbox it left
//! is done with: from the draft on, a tool call's [`Caller`](crate::Caller)
//! refuses requests, since what they did there would be lost, and the host
//! can't approve a held call there, since the draft holds it too. A swap-in
//! reads the draft back over a sandbox built on the same manifests, puts the
//! files, held calls, outbox and effects back, and once the engine is
//! restored, [resumes](Sandbox::resume) its calls: it takes the draft out of
//! the slot with its replies ([`Manifests::take_draft`]), delivers each reply
//! to the call it answers, takes over the calls a keeper in this process is
//! still running, and issues the rest again, or fails them as of unknown
//! outcome if that isn't safe.
//!
//! [`Manifests::save_draft`]: crate::Manifests::save_draft
//! [`Manifests::save_reply`]: crate::Manifests::save_reply
//! [`Manifests::take_draft`]: crate::Manifests::take_draft

use std::collections::BTreeSet;
use std::fmt;
use std::future::Future;
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};

use futures_channel::oneshot;
use futures_util::FutureExt;
use futures_util::future::BoxFuture;
use futures_util::stream::StreamExt;
use futures_util::task::noop_waker;
use pocket_abi::{
  CallId, Errno, Pid, Publish, Reply, SysError, SysResult, Writes, block_on, lock,
};
use pocket_vfs::{BlockingPool, Txn, Version};

use super::calls::{Calls, Finished};
use super::capture::{Actor, Presence};
use super::effects::moved_under_draft;
use super::{Inner, Process, Sandbox, Slot};
use pocket_store::CallRecord;
use pocket_store::{
  Draft, Manifests, MountReads, MountVersion, ProcessImage, SavedReply,
};

/// The error a call gets on swap-in when its reply was lost and it can't
/// safely be issued again: `ETIMEDOUT`, as a client gets when it gives up
/// waiting on a request that may or may not have taken effect. A program
/// that already retries timed-out requests with an idempotency key, or
/// checks before it retries, does the right thing with it.
pub const OUTCOME_UNKNOWN: Errno = Errno::Etimedout;

impl Sandbox {
  /// Whether a draft could be taken now: the root process runs alone, every
  /// call in flight can be [drafted](crate::CallRecord::draftable) or has a
  /// reply ready that the engine hasn't taken, which the draft carries, every
  /// versioned mount can [restore](Txn::restore) its files on swap-in, and
  /// its working directory and descriptors are on neither transient nor live
  /// mounts. Refuses with `EBUSY` for the first two and transient mounts, and
  /// `ENOSYS` for the rest.
  ///
  /// It writes nothing, so check it before saving an engine image for
  /// [`draft`](Self::draft).
  pub fn draftable(&self) -> SysResult<()> {
    self.root.alone("draft")?;
    if let Some(call) = self
      .root
      .inner
      .world
      .live()
      .iter()
      .find_map(Process::undraftable)
    {
      return Err(SysError::new(
        Errno::Ebusy,
        format!(
          "process {}'s {} (call {}) can't be drafted: the sandbox keeps no \
           record of what it does, so it can't be kept running or issued again",
          call.pid, call.name, call.call
        ),
      ));
    }
    for (path, txn) in self.vfs().mounted() {
      if versioned(txn.as_ref()) && !txn.restores() {
        return Err(SysError::unsupported(format!(
          "{path} can't restore a draft's files on swap-in"
        )));
      }
    }
    self.root.inner.checkpointable()
  }

  /// Takes a draft with `images`, one per running process, and saves it in
  /// the context's draft slot, replacing whatever was there.
  ///
  /// It stages every mount but the transient ones, which writes their
  /// objects, but it swaps no manifest, drains no outbox and marks no effect
  /// as recorded, so the sandbox carries on as if nothing had happened. It
  /// refuses with `ESTALE` if a versioned mount has moved from the head since
  /// its program saw it, as [`checkpoint`](Self::checkpoint) does, and as
  /// [`draftable`](Self::draftable) does otherwise. For now only the root
  /// process can have an image, so it must be running alone.
  ///
  /// The next generation in the context supersedes the draft and clears the
  /// slot. If another sandbox makes it, the generation records the draft's
  /// `Immediate` effects too, since nothing else would; a commit by this
  /// sandbox already records them. That holds when the save fails after the
  /// draft reached the slot, as when the slot's directory sync fails: the
  /// draft is visible, but may not survive a crash, and the sandbox still
  /// counts it as its own.
  ///
  /// From the draft on, a request through a tool call's
  /// [`Caller`](crate::Caller), and the host's [`release`](Self::release)
  /// or [`reject`](Self::reject) of a held call, fail with `ESTALE`: if the
  /// agent is swapped out, what the request did here would be lost, and a
  /// held call approved here would run again wherever the draft is swapped
  /// in, since the draft holds it. They work again once the engine carries
  /// on here, by submitting a request or taking a reply, once a commit
  /// supersedes the draft, or once the host [carries on](Self::carry_on).
  /// They fail for good once the host [keeps](Self::keep) the calls or
  /// [abandons](Self::abandon) the sandbox.
  pub fn draft(&self, images: Vec<ProcessImage>) -> SysResult<Draft> {
    self.capture()?.draft(images)
  }

  pub(super) fn draft_captured(&self, images: Vec<ProcessImage>) -> SysResult<Draft> {
    self.draftable()?;
    let pids: Vec<_> = images.iter().map(|image| image.pid).collect();
    if pids != [self.root.pid()] {
      return Err(SysError::invalid(format!(
        "a draft needs one image for each running process, {:?}, not {pids:?}",
        [self.root.pid()]
      )));
    }
    block_on(self.root.inner.draft(images))
  }

  /// The draft in the context's slot, if there is one.
  pub fn drafted(&self) -> SysResult<Option<Draft>> {
    self.manifests().draft().wait()
  }

  /// Checks `draft` as [`swap_in`](Self::swap_in) does, before building an engine.
  pub fn validate_swap_in(&self, draft: &Draft) -> SysResult<()> {
    let _capture = self.capture()?;
    block_on(self.root.prepare_swap_in(draft))
  }

  /// Puts back what `draft` holds of the sandbox: each mount's files, the
  /// root process's kernel state ([`KernelState`](crate::KernelState)), the
  /// held calls, the outbox and the unrecorded effects. The engine comes
  /// next, from the draft's image, and then [`resume`](Self::resume).
  /// The sandbox should be freshly built on the manifests the draft was
  /// taken with, which checks out the head.
  ///
  /// If the head has moved past the draft's base, the draft is stale: the
  /// slot is cleared and this refuses with `ESTALE`, because carrying on
  /// would resume a heap against files it never saw. The generation that
  /// moved the head took in the draft's `Immediate` effects, so nothing is
  /// lost with it. It refuses with `EINVAL` if a mount in the draft isn't
  /// mounted here, and with `ENOSYS` if one can't restore, before it changes
  /// anything.
  ///
  /// A working tree comes back based on the head's version, holding the
  /// draft's version, with every difference between the two counted as
  /// written ([`Txn::restore`]), so the next commit carries the draft's
  /// changes, and with the draft's reads ([`Txn::restore_reads`]), so a
  /// rebase that validates reads catches a file that changed under one,
  /// before the swap or after. It doesn't consume the draft:
  /// [`resume`](Self::resume) does.
  pub fn swap_in(&self, draft: &Draft) -> SysResult<()> {
    let _capture = self.capture()?;
    block_on(self.root.swap_in(draft))
  }

  /// Consumes the context's draft and answers `draft`'s calls in flight, each
  /// under its original call id, so its reply reaches the call the engine is
  /// waiting on. Call it once the engine is restored, after
  /// [`swap_in`](Self::swap_in), with the [`Keeper`] that has kept the
  /// draft's calls running if it's in this process.
  ///
  /// It takes the draft out of the slot ([`Manifests::take_draft`]), and
  /// then, for each call:
  ///
  /// 1. a reply saved in the slot while the agent was out is delivered;
  /// 2. a call `keeper` is still running moves here, and its reply comes
  ///    when it's done (so does one whose reply the slot refused);
  /// 3. a call that's safe to issue again
  ///    ([`reissuable`](CallRecord::reissuable)) is issued again: it skips
  ///    [`Policy`](crate::Policy), since it was admitted when it was first
  ///    issued, and records its effect again, since it really is issued
  ///    twice;
  /// 4. any other call fails with [`OUTCOME_UNKNOWN`]: whoever kept it
  ///    running is gone, so it may or may not have taken effect, and nothing
  ///    can say which.
  ///
  /// Returns the calls of the last kind, which [`unknown`](Self::unknown)
  /// lists too, for the host to look into.
  ///
  /// Every reply reaches the engine once: the keeper saves each one while
  /// holding the slot's lock, so it's in the draft this takes, or the slot
  /// refuses it and the keeper hands it over here. A draft is used once:
  /// refuses with `ESTALE`, and changes nothing, if the slot no longer holds
  /// `draft` because another swap-in took it or a commit superseded it.
  ///
  /// [`Manifests::take_draft`]: crate::Manifests::take_draft
  pub fn resume(
    &self,
    draft: &Draft,
    keeper: Option<&Keeper>,
  ) -> SysResult<Vec<CallRecord>> {
    block_on(self.root.resume(draft, keeper))
  }

  /// The calls whose outcome a swap-in couldn't learn, oldest first: in
  /// flight when the agent was swapped out, with no saved reply and no
  /// keeper left running them, and not safe to issue again. Each failed
  /// with [`OUTCOME_UNKNOWN`]. Its effect is among the
  /// [`unrecorded`](Self::unrecorded) ones until a commit records it.
  pub fn unknown(&self) -> Vec<CallRecord> {
    self.root.inner.common().unknown.clone()
  }

  /// Hands this swapped-out sandbox's calls to the outside world to a
  /// [`Keeper`] that runs them to the end, saving each reply in the draft
  /// slot with `draft`, and drops the rest as [`abandon`](Self::abandon)
  /// does. Call it once `draft` is taken and the engine is gone.
  ///
  /// The keeper keeps each fetch and each tool call that wasn't admitted
  /// as `Staged`: once admitted, those return their reply and touch nothing
  /// in the sandbox. A staged tool call adds to the outbox when it's done,
  /// which the draft has already saved, so it's canceled and issued again
  /// on swap-in instead. The sandbox stays in memory, held by the calls,
  /// until the last of them finishes, but nothing a kept call does in it
  /// would last: as from the draft, a request through a kept tool call's
  /// [`Caller`](crate::Caller) fails with `ESTALE`, now for good.
  pub fn keep(&self, draft: &Draft) -> Keeper {
    // Before the keeper first polls the calls, which may reach a caller.
    self.root.inner.world.capture.leave();
    let keeper = self.root.keep(draft);
    self.abandon();
    keeper
  }

  /// Keeps the agent in this sandbox after a [`draft`](Self::draft), as
  /// when the host took it and then decided not to swap the agent out. It
  /// cancels the draft in the slot ([`Manifests::cancel_draft`]), so it
  /// can't be swapped in to repeat what happens here, and lets
  /// [`release`](Self::release), [`reject`](Self::reject) and tool calls'
  /// [`Caller`](crate::Caller)s act here again. It does nothing if no draft
  /// stands in the way: none was taken, the engine has carried on here
  /// already, or a commit superseded it.
  ///
  /// Fails with `ESTALE` if the slot no longer holds this sandbox's draft,
  /// as when a swap-in took it, and once the agent was swapped out of this
  /// sandbox ([`keep`](Self::keep), [`abandon`](Self::abandon)).
  ///
  /// [`Manifests::cancel_draft`]: crate::Manifests::cancel_draft
  pub fn carry_on(&self) -> SysResult<()> {
    let world = &self.root.inner.world;
    let _admission = world.capture.admit_as(Actor::Host)?;
    if world.capture.presence() != Presence::Drafted {
      return Ok(());
    }
    let canceled = match self.own_draft() {
      Some(id) => world.manifests.cancel_draft(&id).wait()?,
      None => true,
    };
    if !canceled {
      return Err(SysError::new(
        Errno::Estale,
        "the draft slot no longer holds this sandbox's draft: a swap-in may \
         have taken it, so the agent may be running elsewhere",
      ));
    }
    world.capture.carry_on();
    Ok(())
  }
}

/// Runs a swapped-out agent's calls to the outside world to the end, and
/// saves each reply in the draft slot ([`Manifests::save_reply`]) before it
/// lets go of it. It's a future, done when every call it keeps is answered;
/// Clones share calls for swap-in to take over.
///
/// A reply that the slot refuses, because a swap-in has taken the draft or a
/// commit superseded it, stays with the keeper for a swap-in to take over;
/// one that can't be saved because the log failed does too. If no swap-in
/// in this process takes it, it's dropped with the keeper, and a swap-in in
/// another process issues the call again or fails it as of unknown outcome.
///
/// [`Manifests::save_reply`]: crate::Manifests::save_reply
#[derive(Clone)]
pub struct Keeper {
  shared: Arc<Mutex<Kept>>,
  draft: Arc<str>,
}

struct Kept {
  pid: Pid,
  manifests: Arc<dyn Manifests>,
  /// The calls still running here, or answered and not yet saved, charged
  /// to the swapped-out process's budget until they're saved or taken
  /// over.
  calls: Calls,
  saving: Option<Saving>,
  /// The answered calls whose replies failed to save since the last reply
  /// came, so they aren't tried again until then.
  attempted: BTreeSet<Slot>,
  has_reply: bool,
  /// Whether the slot refused a reply, so it won't take any more.
  refused: bool,
  /// Whether a swap-in took the calls over.
  stopped: bool,
  /// Whoever last drove the keeper, woken when a swap-in stops it.
  waker: Option<Waker>,
}

struct Saving {
  slot: Slot,
  result: BoxFuture<'static, SysResult<bool>>,
}

impl fmt::Debug for Keeper {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Keeper")
      .field("draft", &self.draft)
      .field("calls", &self.calls())
      .finish_non_exhaustive()
  }
}

impl Keeper {
  /// The [id](Draft::id) of the draft whose calls this keeps.
  pub fn draft(&self) -> &str {
    &self.draft
  }

  /// The calls this still keeps, running or answered and not yet saved.
  pub fn calls(&self) -> Vec<CallId> {
    lock(&self.shared).calls.ids()
  }

  /// Whether this keeps no calls: every reply is saved or taken over.
  pub fn is_done(&self) -> bool {
    lock(&self.shared).calls.is_empty()
  }

  /// Whether any kept call has answered, saved or unsaved.
  pub fn has_reply(&self) -> bool {
    lock(&self.shared).has_reply
  }

  /// Cancels kept calls without undoing their external effects.
  pub fn cancel(&self) {
    let mut calls = self.stop();
    let futures = calls.drain();
    drop(calls);
    drop(futures);
  }

  /// Stops this keeper and hands over the calls it kept.
  fn stop(&self) -> Calls {
    let mut kept = lock(&self.shared);
    kept.stopped = true;
    if let Some(waker) = kept.waker.take() {
      waker.wake();
    }
    let saving = kept.saving.take();
    kept.attempted.clear();
    let empty = kept.calls.empty();
    let calls = std::mem::replace(&mut kept.calls, empty);
    drop(kept);
    drop(saving);
    calls
  }
}

impl Kept {
  fn save(&mut self, draft: &str, context: &mut Context<'_>) -> Poll<()> {
    loop {
      if self.refused {
        return Poll::Ready(());
      }
      if self.saving.is_none() {
        let attempted = &self.attempted;
        let Some((slot, record, result)) =
          self.calls.oldest_answered(|slot| attempted.contains(&slot))
        else {
          return Poll::Ready(());
        };
        let saved = SavedReply {
          pid: self.pid,
          call: record.call,
          result: result.clone(),
        };
        let manifests = Arc::clone(&self.manifests);
        let draft = draft.to_owned();
        let (sender, receiver) = oneshot::channel();
        BlockingPool::shared().spawn(Box::new(move || {
          let result =
            catch_unwind(AssertUnwindSafe(|| manifests.save_reply(&draft, saved)))
              .unwrap_or_else(|_| {
                pocket_vfs::Op::err(SysError::io("reply persistence panicked"))
              });
          let _ = sender.send(result);
        }));
        let result = async move {
          receiver
            .await
            .map_err(|_| SysError::io("reply persistence was dropped"))?
            .await
        }
        .boxed();
        self.saving = Some(Saving { slot, result });
      }
      let saving = self.saving.as_mut().expect("save started");
      let result =
        catch_unwind(AssertUnwindSafe(|| saving.result.as_mut().poll(context)));
      if matches!(result, Ok(Poll::Pending)) {
        return Poll::Pending;
      }
      let slot = self.saving.take().expect("save completed").slot;
      match result {
        Ok(Poll::Ready(Ok(true))) => {
          // The slot holds the reply now, so a swap-in takes it from there.
          let saved = self.calls.take(slot);
          drop(saved);
        }
        Ok(Poll::Ready(Ok(false))) => self.refused = true,
        Ok(Poll::Ready(Err(_))) | Err(_) => {
          self.attempted.insert(slot);
        }
        Ok(Poll::Pending) => unreachable!("pending save returned"),
      }
    }
  }

  fn poll(&mut self, context: &mut Context<'_>) -> Poll<()> {
    loop {
      match catch_unwind(AssertUnwindSafe(|| {
        self.calls.futures.poll_next_unpin(context)
      })) {
        Ok(Poll::Ready(Some(Finished { slot, result }))) => {
          if self.calls.answer(slot, result) {
            self.has_reply = true;
            self.attempted.clear();
          }
        }
        Ok(Poll::Ready(None)) => return Poll::Ready(()),
        Ok(Poll::Pending) => return Poll::Pending,
        Err(payload) => {
          self.calls.futures.clear();
          let message = payload
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
            .unwrap_or("with no message");
          let error = SysError::new(
            OUTCOME_UNKNOWN,
            format!("a kept call panicked: {message}; its outcome is unknown"),
          );
          self.calls.fail_running(&error);
          self.attempted.clear();
          self.has_reply |= !self.calls.is_empty();
          return Poll::Ready(());
        }
      }
    }
  }
}

impl Future for Keeper {
  type Output = ();

  fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<()> {
    let draft = Arc::clone(&self.draft);
    let mut kept = lock(&self.shared);
    if kept.stopped {
      return Poll::Ready(());
    }
    kept.waker = Some(context.waker().clone());
    let polled = kept.poll(context);
    if kept.save(&draft, context).is_pending() {
      Poll::Pending
    } else {
      polled
    }
  }
}

impl Sandbox {
  /// Drops every call in flight without answering it, and forgets the
  /// engines' timers, for a sandbox whose agent has been swapped out. Each
  /// call's future holds its process, so without this a sandbox kept with
  /// calls in flight would stay in memory until they finished, and a call
  /// nobody polls never finishes; dropping the last handle on a process
  /// does the same for its calls. Held calls stay held, as a record.
  ///
  /// Only do this once the engine is gone too: it would wait forever for
  /// the replies. From here on, nothing acts on the sandbox but the calls
  /// a [`Keeper`] keeps: the engine's requests, the host's
  /// [`request`](Self::request), [`release`](Self::release),
  /// [`reject`](Self::reject), [`commit`](Self::commit) and
  /// [`capture`](Self::capture), and requests through a tool call's
  /// [`Caller`](crate::Caller), as one the host runs on a thread of its own
  /// can make, fail with `ESTALE`, rather than act on a sandbox nobody will
  /// read again.
  pub fn abandon(&self) {
    self.root.inner.world.capture.leave();
    for process in self.root.inner.world.live() {
      let futures = {
        let mut pending = lock(&process.inner.pending);
        pending.closed = true;
        pending.drain()
      };
      drop(futures);
    }
  }
}

/// Whether `txn` keeps versions that a commit records, so its files must
/// come back on swap-in.
fn versioned(txn: &dyn Txn) -> bool {
  matches!(
    txn.caps().writes,
    Writes::Staged {
      publish: Publish::Manifest | Publish::Outbox
    }
  )
}

impl Process {
  async fn prepare_swap_in(&self, draft: &Draft) -> SysResult<()> {
    self.alone("swap in")?;
    if self.outstanding() > 0 {
      return Err(SysError::new(
        Errno::Ebusy,
        format!("{} calls are still in flight", self.outstanding()),
      ));
    }
    self.inner.unlocked()?;
    let world = &self.inner.world;
    if draft.cancelled
      || world
        .manifests
        .draft()
        .await?
        .is_some_and(|saved| saved.id == draft.id && saved.cancelled)
    {
      return Err(SysError::new(Errno::Estale, "the draft was cancelled"));
    }
    let head = world.manifests.head().await?;
    let generation = head.as_ref().map(|head| head.generation);
    if generation != draft.base {
      // Stale for good: nothing can make it current again.
      let _ = world.manifests.clear_draft().await;
      return Err(SysError::new(
        Errno::Estale,
        format!(
          "the draft was taken at generation {:?}, but the head is generation \
           {generation:?} now, so its files and engine are out of date",
          draft.base
        ),
      ));
    }
    if let Some(kernel) = &draft.kernel {
      self.inner.validate_kernel(kernel)?;
    }
    draft.validate_format()?;
    world.vfs.validate_recovery(&draft.mounts)?;
    Ok(())
  }

  async fn swap_in(&self, draft: &Draft) -> SysResult<()> {
    self.prepare_swap_in(draft).await?;
    self.inner.forget_recovered().await?;
    let world = &self.inner.world;
    let mounted = world.vfs.mounted();
    let mut restores: Vec<(Arc<dyn Txn>, Option<Version>, &Version)> = Vec::new();
    let mut reads = Vec::new();
    for MountReads { path, reads: read } in &draft.reads {
      let (_, txn) = mounted
        .iter()
        .find(|(mounted, _)| mounted == path)
        .ok_or_else(|| {
          SysError::invalid(format!(
            "the draft has reads for {path}, which isn't mounted here"
          ))
        })?;
      reads.push((Arc::clone(txn), read));
    }
    for mount in &draft.mounts {
      let Some(version) = &mount.version else {
        continue;
      };
      let (_, txn) = mounted
        .iter()
        .find(|(path, _)| *path == mount.path)
        .ok_or_else(|| {
          SysError::invalid(format!(
            "the draft has files for {}, which isn't mounted here",
            mount.path
          ))
        })?;
      let base = txn.base();
      if base.as_ref() == Some(version) {
        continue;
      }
      if !txn.restores() {
        return Err(SysError::unsupported(format!(
          "{} can't restore a draft's files",
          mount.path
        )));
      }
      restores.push((Arc::clone(txn), base, version));
    }
    for (txn, base, version) in restores {
      txn.restore(base.as_ref(), version).await?;
    }
    // After the restores, which start each tree with no reads.
    for (txn, read) in reads {
      txn.restore_reads(read).await?;
    }
    // The working trees reuse the draft's file objects without writing them
    // again, and once the slot is consumed nothing else keeps them.
    world
      .manifests
      .staged(
        draft
          .mounts
          .iter()
          .filter_map(|MountVersion { path, version, .. }| {
            version.clone().map(|version| (path.clone(), version))
          })
          .collect(),
      )
      .await?;

    if let Some(kernel) = &draft.kernel {
      self.inner.restore_kernel(kernel).await?;
    }
    lock(&self.inner.pending).hold(self.inner.pid, draft.held.clone());
    let mut common = self.inner.common();
    common.replace_outbox(draft.outbox.clone(), &self.inner.world.budget);
    common.sequence = common.sequence.max(draft.sequence);
    for effect in &draft.effects {
      // The draft's effects have happened, so they're kept whatever the
      // budget.
      let _ = common.record_effect(effect.clone(), &self.inner.world.budget, false);
    }
    common.drafted = Some(draft.id.clone());
    Ok(())
  }

  /// Hands this process's calls to the outside world to a new [`Keeper`].
  /// The other calls in flight are canceled, and their replies dropped.
  fn keep(&self, draft: &Draft) -> Keeper {
    let calls = lock(&self.inner.pending)
      .calls
      .split_off(CallRecord::keepable);
    let mut kept = Kept {
      pid: self.inner.pid,
      manifests: Arc::clone(&self.inner.world.manifests),
      calls,
      has_reply: false,
      saving: None,
      attempted: BTreeSet::new(),
      refused: false,
      stopped: false,
      waker: None,
    };
    // Drain what's ready already, the canceled calls among it, so only the
    // kept calls are left running.
    let waker = noop_waker();
    let mut context = Context::from_waker(&waker);
    let _ = kept.poll(&mut context);
    Keeper {
      shared: Arc::new(Mutex::new(kept)),
      draft: draft.id.as_str().into(),
    }
  }

  async fn resume(
    &self,
    draft: &Draft,
    keeper: Option<&Keeper>,
  ) -> SysResult<Vec<CallRecord>> {
    let world = &self.inner.world;
    let Some(taken) = world.manifests.take_draft(&draft.id).await? else {
      return Err(SysError::new(
        Errno::Estale,
        "the draft is no longer in the slot: another swap-in took it, or a \
         commit superseded it",
      ));
    };
    let replies = taken.replies;
    let mut handed = keeper
      .filter(|keeper| keeper.draft() == draft.id)
      .map(Keeper::stop);

    let mut unknown = Vec::new();
    for record in draft
      .calls
      .iter()
      .filter(|record| record.pid == self.inner.pid)
    {
      let call = record.call;
      if let Some(saved) = replies
        .iter()
        .find(|saved| saved.pid == record.pid && saved.call == call)
      {
        self.answer(record, saved.result.clone());
        continue;
      }
      // A call the keeper answered or still runs moves here as it is, in
      // the slot it ran in, so the future the keeper hands over answers it.
      if let Some(kept) = &mut handed
        && lock(&self.inner.pending)
          .calls
          .move_from(kept, call, record.clone())
      {
        continue;
      }
      match &record.request {
        Some(request) if record.reissuable() => {
          // The call was let in before the swap, so it's counted whatever
          // the limit now.
          let slot = Slot::new();
          let charge = lock(&self.inner.pending)
            .calls
            .kept(request.payload_bytes());
          if let Some(reply) = self.dispatch(slot, call, request.clone(), charge) {
            self.complete(slot, reply);
          }
        }
        _ => {
          unknown.push(record.clone());
          self.answer(
            record,
            Err(SysError::new(
              OUTCOME_UNKNOWN,
              format!(
                "{} (call {call}) was in flight when the agent was swapped out, \
                 and its reply was lost: it may or may not have taken effect",
                record.name
              ),
            )),
          );
        }
      }
    }
    if let Some(mut kept) = handed {
      // What the keeper had that the draft doesn't list is canceled.
      let futures = kept.drain();
      lock(&self.inner.pending).calls.futures.extend(futures);
    }
    self.nudge();
    self.inner.common().unknown.extend(unknown.iter().cloned());
    Ok(unknown)
  }

  /// Answers the drafted call `record` with `result`, keeping its record
  /// and the reply until the engine takes it, so a draft taken before then
  /// still lists the call and carries its reply.
  fn answer(&self, record: &CallRecord, result: SysResult<Reply>) {
    lock(&self.inner.pending)
      .calls
      .answered(Slot::new(), record.clone(), result);
    self.nudge();
  }
}

impl Inner {
  async fn draft(&self, images: Vec<ProcessImage>) -> SysResult<Draft> {
    let _persistence = self.world.persistence.lock().await;
    let mounted: Vec<_> = self
      .world
      .vfs
      .mounted()
      .into_iter()
      .filter(|(_, txn)| !txn.caps().is_transient())
      .collect();
    let staged = self.stage_mounts(&mounted).await?;
    let head = self.world.manifests.head().await?;
    let mut mounts = Vec::new();
    let mut reads = Vec::new();
    for ((path, txn), staged) in mounted.iter().zip(staged) {
      let base = match &staged {
        Some(staged) => staged.base.clone(),
        None => txn.base(),
      };
      if let Some(current) = head.as_ref().and_then(|head| head.version(path))
        && Some(current) != base.as_ref()
      {
        return Err(moved_under_draft(path, base.as_ref(), current));
      }
      if let Some(staged) = staged {
        if !staged.reads.is_empty() {
          reads.push(MountReads {
            path: path.clone(),
            reads: staged.reads,
          });
        }
        mounts.push(MountVersion {
          path: path.clone(),
          version: Some(staged.next),
          recovery: self.world.vfs.recovery(path),
        });
      }
    }
    for (path, _) in self.world.vfs.mounted() {
      if mounts.iter().all(|mount| mount.path != path) {
        mounts.push(MountVersion {
          recovery: self.world.vfs.recovery(&path),
          path,
          version: None,
        });
      }
    }
    self.world.vfs.validate_recovery(&mounts)?;
    let kernel = self.capture_kernel().await?;
    let (_, effects) = self.unrecorded();
    let (outbox, sequence) = {
      let common = self.common();
      (common.outbox.clone(), common.sequence)
    };
    let live = self.world.live();
    let draft = Draft {
      format: Draft::FORMAT,
      id: draft_id()?,
      cancelled: false,
      base: head.as_ref().map(|head| head.generation),
      mounts,
      images,
      held: self.world.held(),
      outbox,
      sequence,
      effects,
      calls: live
        .iter()
        .flat_map(Process::in_flight)
        .filter(|record| !record.held)
        .collect(),
      timers: live.iter().filter_map(Process::timer).collect(),
      replies: live.iter().flat_map(Process::answered).collect(),
      reads,
      kernel: Some(kernel),
    };
    if let Err(error) = self.world.manifests.save_draft(draft.clone()).await {
      // A save can fail after the draft is in the slot, where a commit that
      // supersedes it would take its effects in again, besides this
      // sandbox's own copy of them.
      if let Ok(Some(saved)) = self.world.manifests.draft().await
        && saved.id == draft.id
      {
        self.common().drafted = Some(draft.id.clone());
        self.world.capture.drafted();
      }
      return Err(error);
    }
    self.common().drafted = Some(draft.id.clone());
    self.world.capture.drafted();
    Ok(draft)
  }
}

/// A new draft id: 128 random bits, in decimal.
fn draft_id() -> SysResult<String> {
  let mut bytes = [0_u8; 16];
  getrandom::fill(&mut bytes).map_err(|error| SysError::io(error.to_string()))?;
  Ok(u128::from_be_bytes(bytes).to_string())
}
