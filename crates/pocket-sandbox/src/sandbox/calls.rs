//! The one table of a process's calls, from submission until the engine
//! takes the reply.
//!
//! Each call the engine submitted and hasn't taken the reply to has one
//! entry here, in one [`Stage`]: held for the host's approval, running, or
//! answered with a reply the engine hasn't taken. Taking the reply removes
//! the entry. Whatever the call keeps on the host is charged to the
//! table's budget, on its entry or with its future: its record, its request
//! and its reply, each a [`VmBuffer`], and the room set aside for the reply
//! before it's read. A running call's request is held by its future, which
//! lets it go when the call is done with it. A future that finishes, the
//! host's release, reject or a cancel, and a swap-in's answers only move an
//! entry from one stage to the next; the engine takes replies from the
//! entries, and a draft is what the table holds. So every reply that's
//! ready and untaken is in the draft, and nothing a draft lists as answered
//! is issued again.

use std::collections::{BTreeMap, HashMap};

use futures_util::future::{AbortHandle, BoxFuture};
use futures_util::stream::FuturesUnordered;
use pocket_abi::{CallId, Completion, Errno, Reply, Request, SysError, SysResult};
use pocket_contracts::{Budget, Charge, VmBuffer};
use pocket_store::{CallRecord, HeldCall, SavedReply};

use super::Slot;
use crate::limits::Limits;

/// A call's reply, and the slot of the call it answers.
pub(super) struct Finished {
  pub(super) slot: Slot,
  pub(super) result: SysResult<Reply>,
}

pub(super) type CallFuture = BoxFuture<'static, Finished>;

/// Where a call is in its life.
pub(super) enum Stage {
  /// Held for the host's approval, so it hasn't run.
  Held { held: VmBuffer<HeldCall> },
  /// Running: a future in [`Calls::futures`] answers it, and `abort`, once
  /// the future is there, cancels it. The future holds the request, and
  /// `reply` the room the call has set aside, or read, for its reply.
  Running {
    reply: Charge,
    abort: Option<AbortHandle>,
  },
  /// Answered, with a reply the engine hasn't taken. `order` is when it was
  /// answered, so replies are taken oldest first.
  Answered {
    result: VmBuffer<SysResult<Reply>>,
    order: u64,
  },
}

/// One call: what the engine submitted, and where it is.
pub(super) struct Call {
  pub(super) record: VmBuffer<CallRecord>,
  pub(super) stage: Stage,
}

impl Call {
  /// The call's record, saying whether it's held.
  fn record(&self) -> CallRecord {
    let mut record = CallRecord::clone(&self.record);
    record.held = matches!(self.stage, Stage::Held { .. });
    record
  }
}

/// A process's calls, or a keeper's, by slot; see the module docs.
pub(super) struct Calls {
  entries: BTreeMap<Slot, Call>,
  /// The slot of each entry, by the engine's id for the call: the only
  /// place that id is looked up.
  ids: HashMap<CallId, Slot>,
  /// The futures of the running calls. One that finishes only answers its
  /// entry, and only if that entry is still running in its slot.
  pub(super) futures: FuturesUnordered<CallFuture>,
  /// What the calls keep on the host is charged to this.
  pub(super) budget: Budget,
  answers: u64,
}

impl Calls {
  pub(super) fn new(budget: Budget) -> Self {
    Self {
      entries: BTreeMap::new(),
      ids: HashMap::new(),
      futures: FuturesUnordered::new(),
      budget,
      answers: 0,
    }
  }

  /// An empty table with the same budget, for a keeper's calls to move to.
  pub(super) fn empty(&self) -> Self {
    Self::new(self.budget.clone())
  }

  pub(super) fn is_empty(&self) -> bool {
    self.entries.is_empty()
  }

  /// The slot of the call the engine knows by `call`.
  pub(super) fn slot(&self, call: CallId) -> Option<Slot> {
    self.ids.get(&call).copied()
  }

  /// The engine's ids for the calls, in slot order.
  pub(super) fn ids(&self) -> Vec<CallId> {
    self.entries.values().map(|call| call.record.call).collect()
  }

  /// How many calls are running or answered and not taken: the engine
  /// waits for each. Held calls aren't counted.
  pub(super) fn outstanding(&self) -> usize {
    self
      .entries
      .values()
      .filter(|call| !matches!(call.stage, Stage::Held { .. }))
      .count()
  }

  /// Refuses a call that would take the process past `limits`: one more
  /// call in flight than it may have, or more guest data than it, or the
  /// sandbox, may keep (see [`Limits::call_bytes`]). It also refuses a
  /// `call` id that's still in the table, held ones included: the id names
  /// one request until its reply is taken, so a second submit can't
  /// replace a request the host already reviewed, or run outside the
  /// count. It returns the request, charged for what it takes in memory
  /// until the call is done with it. A request that holds nothing on the
  /// heap, such as a read or an `fstat`, is counted but not refused for
  /// room: what it takes is fixed, and `limits.calls` bounds how many there
  /// are, so a process past its bytes can still read the pipe its waiting
  /// writes fill.
  pub(super) fn admit(
    &self,
    call: CallId,
    request: Request,
    limits: &Limits,
  ) -> SysResult<VmBuffer<Request>> {
    if self.ids.contains_key(&call) {
      return Err(SysError::new(
        Errno::Ebusy,
        format!("call {call} is already in flight: wait for its reply"),
      ));
    }
    if self.entries.len() >= limits.calls {
      return Err(SysError::again(format!(
        "{} calls are already in flight: wait for some to finish",
        self.entries.len()
      )));
    }
    self.charged(request)
  }

  /// `request`, charged to this table's budget: counted whatever the limit
  /// if it holds nothing on the heap, and otherwise refused with `EAGAIN`
  /// if the budget has no room. See [`admit`](Self::admit).
  pub(super) fn charged(&self, request: Request) -> SysResult<VmBuffer<Request>> {
    if pocket_contracts::HeapSize::heap_size(&request) == 0 {
      return Ok(self.kept(request));
    }
    VmBuffer::new(&self.budget, request)
  }

  /// `value`, charged to this table's budget whatever the limit, for
  /// what's here already: a request a manifest or a draft brought back, a
  /// reply, or the record the table keeps of a call it admitted.
  pub(super) fn kept<T: pocket_contracts::HeapSize>(&self, value: T) -> VmBuffer<T> {
    VmBuffer::kept(&self.budget, value)
  }

  fn insert(&mut self, slot: Slot, call: Call) {
    if let Some(old) = self.ids.insert(call.record.call, slot)
      && old != slot
    {
      self.entries.remove(&old);
    }
    self.entries.insert(slot, call);
  }

  /// Adds `held` in `slot`, held for approval.
  pub(super) fn hold(&mut self, slot: Slot, held: VmBuffer<HeldCall>) {
    let record = self.kept(CallRecord::new(held.pid, held.call, &held.request, true));
    self.insert(
      slot,
      Call {
        record,
        stage: Stage::Held { held },
      },
    );
  }

  /// Adds `record` in `slot`, running, before its future is polled.
  pub(super) fn start(&mut self, slot: Slot, record: CallRecord) {
    let reply = self.budget.charge();
    self.insert(
      slot,
      Call {
        record: self.kept(record),
        stage: Stage::Running { reply, abort: None },
      },
    );
  }

  /// Adds `record` in `slot`, answered with `result`.
  pub(super) fn answered(
    &mut self,
    slot: Slot,
    record: CallRecord,
    result: SysResult<Reply>,
  ) {
    let reply = self.budget.charge();
    self.insert(
      slot,
      Call {
        record: self.kept(record),
        stage: Stage::Running { reply, abort: None },
      },
    );
    self.answer(slot, result);
  }

  /// Gives the running call in `slot` its future, which `abort` cancels.
  /// If the call isn't running there any more, the future is handed back
  /// to be dropped once the caller lets go of its locks.
  pub(super) fn run(
    &mut self,
    slot: Slot,
    future: CallFuture,
    abort: AbortHandle,
  ) -> Option<CallFuture> {
    if let Some(Call {
      stage: Stage::Running { abort: place, .. },
      ..
    }) = self.entries.get_mut(&slot)
    {
      *place = Some(abort);
      self.futures.push(future);
      return None;
    }
    abort.abort();
    Some(future)
  }

  /// Takes the held call in `slot` out of the held calls and starts it
  /// running, returning its request, still charged.
  pub(super) fn release(&mut self, slot: Slot) -> Option<VmBuffer<Request>> {
    let call = self.entries.get_mut(&slot)?;
    if !matches!(call.stage, Stage::Held { .. }) {
      return None;
    }
    let reply = self.budget.charge();
    let Stage::Held { held } =
      std::mem::replace(&mut call.stage, Stage::Running { reply, abort: None })
    else {
      unreachable!("checked above");
    };
    call.record.update(|record| record.held = false);
    Some(held.map(|held| held.request))
  }

  /// Answers the call in `slot` with `result`, if it's held or running
  /// there: its request is let go, and what the reply holds is charged
  /// until the reply is taken. Returns whether it was answered.
  pub(super) fn answer(&mut self, slot: Slot, result: SysResult<Reply>) -> bool {
    let Some(call) = self.entries.get_mut(&slot) else {
      return false;
    };
    let reply = match &mut call.stage {
      Stage::Held { .. } => self.budget.charge(),
      Stage::Running { reply, .. } => std::mem::take(reply),
      Stage::Answered { .. } => return false,
    };
    // The bytes are here already, so they're counted whatever the limit.
    let result = VmBuffer::reserved(reply, result);
    self.answers += 1;
    call.stage = Stage::Answered {
      result,
      order: self.answers,
    };
    true
  }

  /// Answers the call in `slot` with `result` if it's held there, as the
  /// host's refusal or the engine's cancel does. Returns whether it was.
  pub(super) fn answer_held(&mut self, slot: Slot, result: SysResult<Reply>) -> bool {
    let held = matches!(
      self.entries.get(&slot),
      Some(Call {
        stage: Stage::Held { .. },
        ..
      })
    );
    held && self.answer(slot, result)
  }

  /// Answers every running call with `error`, as when nothing can say how
  /// they ended.
  pub(super) fn fail_running(&mut self, error: &SysError) {
    let running: Vec<Slot> = self
      .entries
      .iter()
      .filter(|(_, call)| matches!(call.stage, Stage::Running { .. }))
      .map(|(&slot, _)| slot)
      .collect();
    for slot in running {
      if let Some(Call {
        stage: Stage::Running {
          abort: Some(abort), ..
        },
        ..
      }) = self.entries.get(&slot)
      {
        abort.abort();
      }
      self.answer(slot, Err(error.clone()));
    }
  }

  /// Cancels the running call in `slot`: its future ends with `ECANCELED`.
  /// Returns whether there was a future to cancel.
  pub(super) fn abort(&mut self, slot: Slot) -> bool {
    match self.entries.get_mut(&slot) {
      Some(Call {
        stage: Stage::Running { abort, .. },
        ..
      }) => abort.take().map(|abort| abort.abort()).is_some(),
      _ => false,
    }
  }

  /// Removes the call in `slot`, once its reply is taken or dropped.
  pub(super) fn take(&mut self, slot: Slot) -> Option<Call> {
    let call = self.entries.remove(&slot)?;
    if self.ids.get(&call.record.call) == Some(&slot) {
      self.ids.remove(&call.record.call);
    }
    Some(call)
  }

  /// Takes the answered calls' replies out, oldest first, until they hold
  /// `budget` bytes or more; one reply at least, if any is answered.
  /// Returns them and whether any are left.
  pub(super) fn take_answered(&mut self, budget: usize) -> (Vec<Completion>, bool) {
    let mut answered: Vec<(u64, Slot)> = self
      .entries
      .iter()
      .filter_map(|(&slot, call)| match call.stage {
        Stage::Answered { order, .. } => Some((order, slot)),
        _ => None,
      })
      .collect();
    answered.sort_unstable();
    let mut ready = Vec::new();
    let mut bytes = 0_usize;
    let mut left = false;
    for (_, slot) in answered {
      if bytes >= budget && !ready.is_empty() {
        left = true;
        break;
      }
      let Some(call) = self.take(slot) else {
        continue;
      };
      let Stage::Answered { result, .. } = call.stage else {
        unreachable!("only answered calls are taken");
      };
      bytes = bytes.saturating_add(result.size());
      // The reply leaves the host for the engine, which copies it into the
      // guest.
      ready.push(Completion {
        id: call.record.call,
        result: result.uncharged(),
      });
    }
    (ready, left)
  }

  /// The oldest answered call whose slot `skip` doesn't hold, with its
  /// reply.
  pub(super) fn oldest_answered(
    &self,
    skip: impl Fn(Slot) -> bool,
  ) -> Option<(Slot, &CallRecord, &SysResult<Reply>)> {
    self
      .entries
      .iter()
      .filter(|(slot, _)| !skip(**slot))
      .filter_map(|(&slot, call)| match &call.stage {
        Stage::Answered { result, order } => {
          Some((*order, slot, &*call.record, &**result))
        }
        _ => None,
      })
      .min_by_key(|(order, ..)| *order)
      .map(|(_, slot, record, result)| (slot, record, result))
  }

  /// Changes the record of the call in `slot`, if there is one, with
  /// `change`.
  pub(super) fn update_record(
    &mut self,
    slot: Slot,
    change: impl FnOnce(&mut CallRecord),
  ) {
    if let Some(call) = self.entries.get_mut(&slot) {
      call.record.update(change);
    }
  }

  /// The running call in `slot`'s charge for its reply, if it's running.
  fn reply(&mut self, slot: Slot) -> Option<&mut Charge> {
    match self.entries.get_mut(&slot) {
      Some(Call {
        stage: Stage::Running { reply, .. },
        ..
      }) => Some(reply),
      _ => None,
    }
  }

  /// Sets aside `size` bytes for the running call in `slot`'s reply,
  /// before it reads that much, in place of what it set aside before, or
  /// refuses with `EAGAIN` if the budget hasn't room. A call that isn't
  /// running here, as one a draft's keeper runs, sets nothing aside.
  pub(super) fn reserve(&mut self, slot: Slot, size: usize) -> SysResult<()> {
    match self.reply(slot) {
      Some(reply) => reply.resize(size),
      None => Ok(()),
    }
  }

  /// Counts `size` bytes for the running call in `slot`'s reply, whatever
  /// the limit, for a reply that has arrived and is on its way to the
  /// entry: what held it is about to let it go.
  pub(super) fn arrived(&mut self, slot: Slot, size: usize) {
    if let Some(reply) = self.reply(slot) {
      reply.set(size);
    }
  }

  /// The held calls, in slot order.
  pub(super) fn held(&self) -> impl Iterator<Item = (Slot, &HeldCall)> {
    self
      .entries
      .iter()
      .filter_map(|(&slot, call)| match &call.stage {
        Stage::Held { held } => Some((slot, &**held)),
        _ => None,
      })
  }

  /// The record of every call, held ones included, in slot order.
  pub(super) fn records(&self) -> Vec<CallRecord> {
    self.entries.values().map(Call::record).collect()
  }

  /// The first call a draft can't carry: one that's running and can't be
  /// [drafted](CallRecord::draftable). A held call comes back held, and an
  /// answered one's reply is carried.
  pub(super) fn undraftable(&self) -> Option<CallRecord> {
    self
      .entries
      .values()
      .find(|call| {
        matches!(call.stage, Stage::Running { .. }) && !call.record.draftable()
      })
      .map(Call::record)
  }

  /// The replies a draft carries: those of the answered calls.
  pub(super) fn replies(&self) -> Vec<SavedReply> {
    self
      .entries
      .values()
      .filter_map(|call| match &call.stage {
        Stage::Answered { result, .. } => Some(SavedReply {
          pid: call.record.pid,
          call: call.record.call,
          result: SysResult::clone(result),
        }),
        _ => None,
      })
      .collect()
  }

  /// Drops the held calls and keeps `held` in their place, each in a new
  /// slot, skipping one whose id a running or answered call has.
  pub(super) fn replace_held(
    &mut self,
    held: Vec<HeldCall>,
    mut slot: impl FnMut() -> Slot,
  ) {
    let was: Vec<Slot> = self.held().map(|(slot, _)| slot).collect();
    for old in was {
      self.take(old);
    }
    for held in held {
      if self.ids.contains_key(&held.call) {
        continue;
      }
      let held = self.kept(held);
      self.hold(slot(), held);
    }
  }

  /// Takes every running and answered call out, firing the running ones'
  /// abort handles, and returns the futures, to drop once the caller lets
  /// go of its locks. Held calls stay held.
  pub(super) fn drain(&mut self) -> FuturesUnordered<CallFuture> {
    let gone: Vec<Slot> = self
      .entries
      .iter()
      .filter(|(_, call)| !matches!(call.stage, Stage::Held { .. }))
      .map(|(&slot, _)| slot)
      .collect();
    for slot in gone {
      self.abort(slot);
      self.take(slot);
    }
    std::mem::take(&mut self.futures)
  }

  /// Takes every call out, held ones too, and returns the futures to drop.
  pub(super) fn clear(&mut self) -> FuturesUnordered<CallFuture> {
    let futures = self.drain();
    self.entries.clear();
    self.ids.clear();
    futures
  }

  /// Moves the running calls `keep` picks, and every future, into a new
  /// table; the other running calls are canceled and, with the answered
  /// ones, dropped. A canceled call's future ends in the new table, which
  /// has no entry for it, so its reply goes nowhere.
  pub(super) fn split_off(&mut self, keep: impl Fn(&CallRecord) -> bool) -> Self {
    let mut kept = self.empty();
    let running: Vec<Slot> = self
      .entries
      .iter()
      .filter(|(_, call)| !matches!(call.stage, Stage::Held { .. }))
      .map(|(&slot, _)| slot)
      .collect();
    for slot in running {
      let Some(call) = self.take(slot) else {
        continue;
      };
      match call.stage {
        Stage::Running { .. } if keep(&call.record) => kept.insert(slot, call),
        Stage::Running {
          abort: Some(abort), ..
        } => abort.abort(),
        _ => {}
      }
    }
    kept.futures = std::mem::take(&mut self.futures);
    kept
  }

  /// Moves the call `other` has in the slot `call` names here, under the
  /// same slot, with `record`, charged to this table's budget. Returns
  /// whether `other` had it. A running call's request stays charged where
  /// it was admitted, held by its future, until the call is done with it.
  pub(super) fn move_from(
    &mut self,
    other: &mut Self,
    call: CallId,
    record: CallRecord,
  ) -> bool {
    let Some(slot) = other.slot(call) else {
      return false;
    };
    let Some(moved) = other.take(slot) else {
      return false;
    };
    let stage = match moved.stage {
      Stage::Held { held } => Stage::Held {
        held: held.move_to(&self.budget),
      },
      Stage::Running { reply, abort } => {
        let mut room = self.budget.charge();
        room.set(reply.size());
        Stage::Running { reply: room, abort }
      }
      Stage::Answered { result, .. } => {
        self.answers += 1;
        Stage::Answered {
          result: result.move_to(&self.budget),
          order: self.answers,
        }
      }
    };
    let record = self.kept(record);
    self.insert(slot, Call { record, stage });
    true
  }
}
