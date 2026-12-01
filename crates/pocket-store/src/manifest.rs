use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use pocket_abi::{
  CallId, Errno, MountCaps, Pid, ROOT_PID, Reply, Request, SysError, SysResult,
  Timestamp, lock,
};
use serde::{Deserialize, Serialize};

use crate::calls::{CallRecord, EffectRecord, Timer};
use crate::kernel::KernelState;
use pocket_contracts::OutboxEntry;
use pocket_vfs::Op;
use pocket_vfs::{ReadSet, Version};

/// The version a mount had in a [`Manifest`] or [`Draft`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountVersion {
  /// Where the mount is.
  pub path: String,
  /// Its version in the mount's own store, or `None` if it has none to
  /// record: nothing has been committed to it yet, or it is transient, so no
  /// generation keeps its files.
  pub version: Option<Version>,
  /// The mount's identity, provider and permissions; absent in format 1.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub recovery: Option<MountRecovery>,
}

/// What a saved mount image needs from the host to be restored.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountRecovery {
  /// The host's stable name for the mount, by default its path.
  pub id: String,
  pub provider: String,
  pub provider_version: u32,
  pub caps: MountCaps,
}

/// A call a [`Policy`](pocket_contracts::Policy) held for the host's approval, which
/// hasn't run.
///
/// The host approves or refuses it by passing the whole record back to
/// `Sandbox::release` or
/// `Sandbox::reject`, not by the engine's id
/// alone: the guest picks that id and can reuse it once the call is
/// answered, so only the record says which request the host reviewed.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HeldCall {
  /// The process that made the call.
  pub pid: Pid,
  /// The engine's id for the call.
  pub call: CallId,
  /// The sandbox's own number for this hold, which no later hold in the
  /// process reuses, so a request submitted again under the same id is a
  /// different held call. Records written before it existed read as 0.
  #[serde(default)]
  pub ticket: u64,
  /// The request, which hasn't run.
  pub request: Request,
}

impl pocket_contracts::HeapSize for HeldCall {
  fn heap_size(&self) -> usize {
    self.request.heap_size()
  }
}

/// A process's execution state in a checkpoint: the id of its engine image,
/// in whatever store holds the images.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessImage {
  pub pid: Pid,
  pub memory: String,
}

impl ProcessImage {
  /// The root process's image.
  pub fn root(memory: impl Into<String>) -> Self {
    Self {
      pid: ROOT_PID,
      memory: memory.into(),
    }
  }
}

/// What one commit saved: a generation in a context's [`Manifests`] log.
///
/// It names each mount's version, which keeps the files, and holds what the
/// sandbox keeps outside the mounts: the outbox, the held calls and the
/// effects that can't be undone. A checkpoint adds the engines' images and
/// the kernel state. Restoring a manifest, with
/// `Sandbox::checkout` and
/// `Sandbox::restore_process`, puts the
/// sandbox back as it was when the manifest was made.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Manifest {
  /// [`Manifest::FORMAT`], or 1, when this was written; others fail `EIO`.
  pub format: u32,
  /// Its place in the log: 1 for the first, then one more for each.
  pub generation: u64,
  /// The version of every mount, by path, as of this commit. A mount that
  /// didn't change keeps the version it had in the generation before.
  pub mounts: Vec<MountVersion>,
  /// The staged fetches and tool calls this commit made durable, which
  /// `Sandbox::deliver` delivers. Each entry
  /// appears in one generation only.
  pub outbox: Vec<OutboxEntry>,
  /// Every process's calls held for approval when it was committed.
  #[serde(default)]
  pub held: Vec<HeldCall>,
  /// One engine image per process, for a checkpoint; empty for a files-only
  /// commit.
  #[serde(default)]
  pub images: Vec<ProcessImage>,
  /// Reserved for fences the design calls for; nothing writes one yet, so
  /// it's always empty. It's here so adding fences needs no format change.
  #[serde(default)]
  pub fences: Vec<String>,
  /// The `Immediate` effects admitted after the previous generation was made
  /// and before this one, oldest first. Each lands in exactly one generation
  /// and stays there whatever happens to the files later, so a restore can
  /// report every effect it can't take back, even from earlier processes.
  /// A manifest without the field is corrupt, not one with no effects.
  pub effects: Vec<EffectRecord>,
  /// For a checkpoint, the kernel state of the processes in `images`, which
  /// `Sandbox::restore_process` puts
  /// back. A checkpoint written before kernel state was saved has none, and
  /// restores to a fresh process.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub kernel: Option<KernelState>,
  /// Digests ([`pocket_vfs::object_id`]) of the Wasm images the host trusted
  /// this sandbox's processes to exec on top of what its builder names, such
  /// as the programs it laid out in the files. A sandbox built on this log
  /// trusts them too, so the trust lasts as long as the files do. See
  /// `Sandbox::trust_wasm`.
  #[serde(default, skip_serializing_if = "Vec::is_empty")]
  pub trusted_wasm: Vec<String>,
}

impl Manifest {
  /// The format this build writes; format 1 also reads.
  pub const FORMAT: u32 = 2;

  /// Refuses a manifest in a format this build can't read.
  pub fn validate_format(&self) -> SysResult<()> {
    validate_format("manifest", self.format, Self::FORMAT, &self.mounts)
  }

  /// Process `pid`'s engine image, if this manifest is a checkpoint of it.
  pub fn image(&self, pid: Pid) -> Option<&str> {
    self
      .images
      .iter()
      .find(|image| image.pid == pid)
      .map(|image| image.memory.as_str())
  }

  /// The version of the mount at `path`, if this manifest records one.
  pub fn version(&self, path: &str) -> Option<&Version> {
    self
      .mounts
      .iter()
      .find(|mount| mount.path == path)
      .and_then(|mount| mount.version.as_ref())
  }
}

/// A checkpoint that makes no generation, taken to swap an agent out of
/// memory: `Sandbox::draft` writes one, and a
/// swap-in reads it back. Each context has one slot for a draft, which the
/// next draft replaces; see [`Manifests::save_draft`].
///
/// A draft holds what a checkpoint would, without committing it: each
/// mount's staged version, the outbox and the `Immediate` effects no
/// generation has yet, the held calls, and the root process's kernel state.
/// It adds what a checkpoint can't hold: the calls in flight and the
/// engines' timers. While the agent is swapped out, its
/// calls to the outside world can keep running, and each reply is saved
/// into the slot with the draft ([`Manifests::save_reply`]); a swap-in
/// delivers those and issues again only the calls still unanswered.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Draft {
  /// The execution format, or [`Draft::CANCELLED_FORMAT`] for cancellation history.
  pub format: u32,
  /// Tells this draft from any other that the slot has held or will hold,
  /// so a reply saved for one is never taken for another's. Drafts written
  /// before replies were saved have none.
  #[serde(default)]
  pub id: String,
  /// Whether cancellation retained only this draft's effect history.
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub cancelled: bool,
  /// The head generation when the draft was taken. A swap-in refuses the
  /// draft once the head has moved past it.
  pub base: Option<u64>,
  /// Each mount's staged version, by path: what its working tree held. A
  /// mount with nothing to stage or keep has no version.
  pub mounts: Vec<MountVersion>,
  /// One engine image per process.
  #[serde(default)]
  pub images: Vec<ProcessImage>,
  /// Every process's calls held for approval.
  #[serde(default)]
  pub held: Vec<HeldCall>,
  /// Outbox entries no generation has taken in yet.
  pub outbox: Vec<OutboxEntry>,
  /// The sequence number the sandbox last gave an outbox entry, so entries
  /// made after the swap-in don't reuse one.
  pub sequence: u64,
  /// The `Immediate` effects admitted since the last generation took them
  /// in, oldest first.
  pub effects: Vec<EffectRecord>,
  /// The calls in flight when the draft was taken. A swap-in delivers the
  /// reply in [`replies`](Self::replies) to each that has one, and issues
  /// the rest again where that's safe. Held calls are in
  /// [`held`](Self::held) instead.
  pub calls: Vec<CallRecord>,
  /// The engines' timers.
  pub timers: Vec<Timer>,
  /// Replies to `calls` that arrived after the draft was taken, while the
  /// agent was swapped out, in the order they were saved.
  #[serde(default)]
  pub replies: Vec<SavedReply>,
  /// What each mount in [`mounts`](Self::mounts) had read since its base,
  /// by path, for the mounts that read anything. A swap-in puts them back
  /// ([`Txn::restore_reads`](pocket_vfs::Txn::restore_reads)), so a rebase
  /// that validates reads still catches a file that changed under one.
  /// Drafts written before reads were kept have none.
  #[serde(default)]
  pub reads: Vec<MountReads>,
  /// The kernel state of the processes in `images`, which a swap-in puts
  /// back. A draft written before kernel state was saved has none, and
  /// swaps in to a fresh process.
  #[serde(default)]
  pub kernel: Option<KernelState>,
}

/// Uncommitted files saved without an execution draft.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FsDraft {
  /// [`FsDraft::FORMAT`] when this was written.
  pub format: u32,
  /// The head generation the files were based on.
  pub base: Option<u64>,
  /// Each staged mount's version and recovery binding.
  pub mounts: Vec<MountVersion>,
  /// What each mount had read since its base.
  pub reads: Vec<MountReads>,
}

impl FsDraft {
  /// The format this build writes and reads.
  pub const FORMAT: u32 = 1;

  /// Refuses a filesystem draft in a format this build can't read.
  pub fn validate_format(&self) -> SysResult<()> {
    if self.format != Self::FORMAT {
      return Err(SysError::io(format!(
        "filesystem draft format {} is not supported",
        self.format
      )));
    }
    validate_mount_bindings("filesystem draft", &self.mounts)
  }
}

/// The reply to a call in a [`Draft`], saved in the draft slot when it
/// arrived while the agent was swapped out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SavedReply {
  /// The process that made the call.
  pub pid: Pid,
  /// The engine's id for the call.
  pub call: CallId,
  /// What the call returned.
  pub result: SysResult<Reply>,
}

/// A mount's reads in a [`Draft`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountReads {
  /// The mount's path.
  pub path: String,
  /// What it read.
  pub reads: ReadSet,
}

impl Draft {
  /// The format this build writes; format 1 also reads.
  pub const FORMAT: u32 = 2;

  /// The format reserved for cancelled effect-history tombstones.
  pub const CANCELLED_FORMAT: u32 = 3;

  /// Refuses a draft in a format this build can't read, or a cancelled
  /// one that still holds anything besides its effect history.
  pub fn validate_format(&self) -> SysResult<()> {
    if self.cancelled {
      if self.format != Self::CANCELLED_FORMAT
        || !self.mounts.is_empty()
        || !self.images.is_empty()
        || !self.held.is_empty()
        || !self.outbox.is_empty()
        || self.sequence != 0
        || !self.calls.is_empty()
        || !self.timers.is_empty()
        || !self.replies.is_empty()
        || !self.reads.is_empty()
        || self.kernel.is_some()
      {
        return Err(SysError::io("invalid cancelled draft"));
      }
      return Ok(());
    }
    validate_format("draft", self.format, Self::FORMAT, &self.mounts)
  }

  pub(crate) fn cancel(&mut self) {
    self.format = Self::CANCELLED_FORMAT;
    self.cancelled = true;
    self.mounts.clear();
    self.images.clear();
    self.held.clear();
    self.outbox.clear();
    self.sequence = 0;
    self.calls.clear();
    self.timers.clear();
    self.replies.clear();
    self.reads.clear();
    self.kernel = None;
  }

  pub(crate) fn discardable(&self, current: Option<u64>) -> SysResult<()> {
    if self.cancelled && self.base == current && !self.effects.is_empty() {
      return Err(SysError::new(
        Errno::Ebusy,
        "commit the cancelled draft's effects before discarding its history",
      ));
    }
    Ok(())
  }

  /// Process `pid`'s engine image.
  pub fn image(&self, pid: Pid) -> Option<&str> {
    self
      .images
      .iter()
      .find(|image| image.pid == pid)
      .map(|image| image.memory.as_str())
  }

  /// The earliest timer's deadline: when the agent must be swapped back in
  /// at the latest, unless a reply wakes it first.
  pub fn wake_at(&self) -> Option<Timestamp> {
    self.timers.iter().map(|timer| timer.deadline).min()
  }
}

/// The outcome of one attempt to deliver an outbox entry, which
/// `Sandbox::deliver` returns.
fn validate_format(
  what: &str,
  format: u32,
  current: u32,
  mounts: &[MountVersion],
) -> SysResult<()> {
  if format != 1 && format != current {
    return Err(SysError::io(format!(
      "{what} format {format} is not supported"
    )));
  }
  if format >= 2 {
    validate_mount_bindings(what, mounts)?;
  }
  Ok(())
}

fn validate_mount_bindings(what: &str, mounts: &[MountVersion]) -> SysResult<()> {
  for mount in mounts {
    let Some(recovery) = &mount.recovery else {
      return Err(SysError::io(format!(
        "{what} requires recovery metadata for {}",
        mount.path
      )));
    };
    if recovery.id.is_empty() || recovery.provider.is_empty() {
      return Err(SysError::io(format!(
        "{what} has an empty mount identity or provider for {}",
        mount.path
      )));
    }
  }
  Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub struct Delivery {
  /// The generation whose outbox holds the entry.
  pub generation: u64,
  /// The entry's [`sequence`](OutboxEntry::sequence).
  pub sequence: u64,
  /// The entry's tool, or `"fetch"`.
  pub tool: String,
  /// The idempotency key the attempt carried, the same on every attempt at
  /// this entry: `<context>:<incarnation>:<generation>:<sequence>`, or the
  /// entry's own [`key`](OutboxEntry::key) if a promotion brought it.
  pub key: String,
  /// `Ok` if the entry was delivered and is marked so, and the error that
  /// stopped it otherwise. A later delivery tries it again unless the
  /// receiver refused the request for good.
  pub result: SysResult<()>,
}

/// A context's log of generations, and the slot for its draft: where a
/// sandbox saves what a commit makes and finds it again.
///
/// A sandbox has one log. [`MemoryManifests`] keeps one in memory and
/// [`DirManifests`](crate::DirManifests) in a directory. More than one sandbox
/// can be built on a log, so the only write that moves the head,
/// [`swap`](Self::swap), has to be atomic.
pub trait Manifests: Send + Sync {
  /// The context's name, which keys its outbox deliveries and names it in
  /// errors.
  fn context(&self) -> String;

  /// The latest generation, or `None` if nothing has been committed.
  fn head(&self) -> Op<Option<Manifest>>;

  /// The manifest of `generation`, or `None` if the log has no such
  /// generation, for one that was never made or was pruned.
  fn get(&self, generation: u64) -> Op<Option<Manifest>>;

  /// Confirms an existing generation without appending another.
  fn confirm(&self, _generation: u64) -> Op<()> {
    Op::err(SysError::unsupported("confirming generation durability"))
  }

  /// Appends `next` as the generation after `previous` (`None` for an empty
  /// log), and clears the draft slot. It fails with `ESTALE` if the head
  /// isn't `previous`, since another commit landed first, and with `EINVAL`
  /// if `next` isn't generation `previous + 1`, or 1 for an empty log. This
  /// is the only way the head moves, so concurrent commits can't both win.
  /// The draft's effects aren't taken in: see
  /// [`swap_superseding`](Self::swap_superseding).
  fn swap(&self, previous: Option<u64>, next: Manifest) -> Op<()>;

  /// [`swap`](Self::swap), taking in the `Immediate` effects of the draft
  /// the new generation supersedes, and returns the generation as written.
  ///
  /// The draft in the slot is superseded if it's based on `previous`. Unless
  /// its id is `own`, the draft the committer took or swapped in, whose
  /// effects it holds already, its effects go into the generation, before
  /// `next`'s own: nothing else would record them, since the slot is
  /// cleared and a swap-in of the draft is then refused as stale. Reading
  /// the slot, appending the generation and clearing the slot are one step
  /// that no [`save_draft`](Self::save_draft) or
  /// [`take_draft`](Self::take_draft) can come between.
  ///
  /// The default swaps and takes nothing in, which is right for a log
  /// without a draft slot; a log that has one should override it.
  fn swap_superseding(
    &self,
    previous: Option<u64>,
    next: Manifest,
    own: Option<String>,
  ) -> Op<Manifest> {
    let _ = own;
    let swap = self.swap(previous, next.clone());
    Op::later(async move { swap.await.map(|()| next) })
  }

  /// The saved uncommitted files.
  fn filesystem_draft(&self) -> Op<Option<FsDraft>> {
    Op::ok(None)
  }

  /// Saves uncommitted files only if their base is still the head.
  fn save_filesystem_draft(&self, _draft: FsDraft) -> Op<()> {
    Op::err(SysError::unsupported(
      "this manifest log has no filesystem draft slot",
    ))
  }

  /// Forgets the saved uncommitted files.
  fn clear_filesystem_draft(&self) -> Op<()> {
    Op::ok(())
  }

  /// The outbox entries that no delivery has completed, as pairs of the
  /// generation that holds the entry and the entry, oldest generation first.
  fn undelivered(&self) -> Op<Vec<(u64, OutboxEntry)>>;

  /// Marks the entry with `sequence` in `generation`'s outbox as delivered,
  /// so [`undelivered`](Self::undelivered) no longer lists it.
  fn delivered(&self, generation: u64, sequence: u64) -> Op<()>;

  /// Marks outbox entry `sequence` of `generation` as refused for good: the
  /// receiver answered that the request itself is wrong, so sending it again
  /// would fail again. [`undelivered`](Self::undelivered) stops returning
  /// it, as it does after [`delivered`](Self::delivered), and a store that
  /// can tell the two apart records which. The default records it as
  /// delivered.
  fn rejected(&self, generation: u64, sequence: u64) -> Op<()> {
    self.delivered(generation, sequence)
  }

  /// Tells this log from every other that has had this context's name, in
  /// this process or any other: a random id written when the log is created
  /// and kept with it. Delivery keys include it, so a second machine with
  /// the same context name, or the same name forked again after its log was
  /// deleted, can't repeat a key the first used. A log that has none, such
  /// as one created before this was written, returns an empty string, and
  /// its keys stay as they were.
  fn incarnation(&self) -> Op<String> {
    Op::ok(String::new())
  }

  /// Notes that the working trees of the sandbox using this log are now
  /// checked out at `generation`. A working tree reuses the object ids of
  /// the files it checked out without writing them again, so a store that
  /// drops generations or collects objects must keep this one until the
  /// base moves on or this log is dropped. The sandbox calls it whenever the
  /// base changes: when it's built at the head, after each commit, and on
  /// every checkout. A log whose objects never go away has nothing to do.
  fn based_on(&self, _generation: u64) -> Op<()> {
    Op::ok(())
  }

  /// Notes that the sandbox's working trees staged `versions`, by mount
  /// path, which no generation has committed yet. Each replaces whatever
  /// that mount staged before. A working tree remembers the object ids of the
  /// files it saved for a staged version, and when it stages again after a
  /// failed commit it reuses them without writing them again, so a store that
  /// collects objects must keep each mount's latest staged version until
  /// [`unstaged`](Self::unstaged). The sandbox calls it each time a commit
  /// stages its mounts.
  fn staged(&self, _versions: Vec<(String, Version)>) -> Op<()> {
    Op::ok(())
  }

  /// Notes that the working trees hold nothing staged any more: a commit made
  /// it the base, or a checkout or rollback threw it away.
  fn unstaged(&self) -> Op<()> {
    Op::ok(())
  }

  /// The draft in this context's slot, if there is one.
  fn draft(&self) -> Op<Option<Draft>> {
    Op::ok(None)
  }

  /// Puts `draft` in this context's slot, replacing whatever was there. A
  /// store that collects objects or prunes generations must treat the
  /// draft as a root: its mount versions, its images, and its base
  /// generation. A log with no slot refuses with `ENOSYS`, the default.
  ///
  /// A new generation supersedes the draft, so a log clears the slot
  /// whenever it appends one.
  ///
  /// A failure doesn't always leave the slot as it was: a durable log can
  /// put the draft in the slot, where every reader sees it, and then fail
  /// to make that survive a crash. A caller that keeps running after a
  /// failure finds out which with [`draft`](Self::draft): if the slot holds
  /// this draft's id, a generation that supersedes it must not take in its
  /// effects again.
  fn save_draft(&self, _draft: Draft) -> Op<()> {
    Op::err(SysError::unsupported("this manifest log has no draft slot"))
  }

  /// Cancels matching draft atomically; preserves effects and reports a match.
  fn cancel_draft(&self, _id: &str) -> Op<bool> {
    Op::err(SysError::unsupported(
      "this manifest log cannot cancel drafts",
    ))
  }

  /// Empties this context's slot. Clearing an empty one does nothing.
  fn clear_draft(&self) -> Op<()> {
    Op::ok(())
  }

  /// Adds `reply` to the draft in this context's slot if that draft's
  /// [`id`](Draft::id) is `draft`, and returns whether it did. The reply is
  /// durable when this succeeds with `true`. With `false`, the slot holds
  /// another draft or none, because a swap-in [took](Self::take_draft) it
  /// or something replaced or cleared it, and the reply is the caller's to
  /// hand over or drop.
  ///
  /// It must be atomic with [`take_draft`](Self::take_draft),
  /// [`save_draft`](Self::save_draft) and [`clear_draft`](Self::clear_draft),
  /// in every process that shares the log: a reply saved while a swap-in
  /// takes the draft is either in what it takes or refused. A log with no
  /// slot holds no drafts, so the default refuses every reply.
  fn save_reply(&self, _draft: &str, _reply: SavedReply) -> Op<bool> {
    Op::ok(false)
  }

  /// Empties this context's slot and returns the draft it held, if that's
  /// draft `id`, in one step that no [`save_reply`](Self::save_reply) can
  /// come between. A slot holding another draft, or none, is left as it is,
  /// and this returns `None`. A swap-in takes its draft this way once it's
  /// ready to deliver the replies, so every reply is either in the draft it
  /// takes or refused to whoever saves it.
  ///
  /// The default reads the slot and then clears it, which is only right
  /// for a log whose [`save_reply`](Self::save_reply) refuses everything.
  fn take_draft(&self, id: &str) -> Op<Option<Draft>> {
    let draft = self.draft();
    let clear = self.clear_draft();
    let id = id.to_owned();
    Op::later(async move {
      match draft.await? {
        Some(draft) if draft.id == id && !draft.cancelled => {
          clear.await?;
          Ok(Some(draft))
        }
        _ => Ok(None),
      }
    })
  }
}

/// How much history [`MemoryManifests::prune`] and
/// [`DirManifests::prune`](crate::DirManifests::prune) keep.
///
/// A prune always keeps the head and the `keep_last` newest generations
/// (the head among them), and also:
///
/// - every generation a handle pins (see `keep`);
/// - the generation each live fork of this log started from;
/// - in a fork, the generation it started from, so a promotion counts only
///   the effects recorded since;
/// - every generation with outbox entries not yet delivered;
/// - the base generation of the context's draft, if it has one;
/// - for a log on disk, every generation a live working tree is based on,
///   in any process.
///
/// The rest are dropped. Each dropped generation's `effects` move to the
/// next generation kept, so a restore to any kept generation still reports
/// every `Immediate` effect admitted since. Consecutive records of the same
/// effect are counted in one there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Retention {
  /// How many of the newest generations to keep, counting the head.
  pub keep_last: u64,
}

impl Retention {
  /// Keeps every generation.
  pub const ALL: Self = Self {
    keep_last: u64::MAX,
  };

  /// Keeps the head and the `keep_last` newest generations.
  pub fn last(keep_last: u64) -> Self {
    Self { keep_last }
  }

  /// The generations a prune of `generations`, oldest first, drops, given
  /// the ones something else `pinned`.
  pub(crate) fn dropped(self, generations: &[u64], pinned: &BTreeSet<u64>) -> Vec<u64> {
    let Some(&head) = generations.last() else {
      return Vec::new();
    };
    generations
      .iter()
      .copied()
      .filter(|generation| {
        *generation != head
          && generation.saturating_add(self.keep_last) <= head
          && !pinned.contains(generation)
      })
      .collect()
  }
}

/// Checks that `name` can name a context or a handle: lowercase ASCII
/// letters, digits, '-', '_' and '.', and not `.` or `..`, so it's safe as a
/// file name. Names are lowercase so two that differ only in case can't open
/// one file on a case-insensitive filesystem (APFS, NTFS, casefolded ext4),
/// where they would otherwise share a context's data while its leases, which
/// compare names exactly, tell them apart.
pub(crate) fn check_name(what: &str, name: &str) -> SysResult<()> {
  if is_name(name, |byte| byte.is_ascii_lowercase()) {
    Ok(())
  } else {
    Err(SysError::invalid(format!(
      "{name:?} is not a {what} name: use lowercase letters, digits, '-', '_' and '.'"
    )))
  }
}

/// Whether `name`, found on disk, may be a context or handle some store
/// made, counting the mixed-case names stores accepted before
/// [`check_name`] required lowercase, so collections and prunes still count
/// what those name as live. Only [`DirStore`](crate::DirStore) lists names
/// from disk.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
pub(crate) fn is_listed_name(name: &str) -> bool {
  is_name(name, |byte| byte.is_ascii_alphabetic())
}

fn is_name(name: &str, letter: impl Fn(u8) -> bool) -> bool {
  !name.is_empty()
    && name != "."
    && name != ".."
    && name.bytes().all(|byte| {
      letter(byte) || byte.is_ascii_digit() || matches!(byte, b'-' | b'_' | b'.')
    })
}

/// A record of effects that a run of the same effect counts as one: see
/// [`EffectRecord::absorb`].
pub(crate) trait Absorb {
  /// Adds `next` to this record's count if it records the same effect, and
  /// returns whether it did.
  fn absorb(&mut self, next: &Self) -> bool;
}

impl Absorb for EffectRecord {
  fn absorb(&mut self, next: &Self) -> bool {
    EffectRecord::absorb(self, next)
  }
}

/// A generation whose effects a prune can [`fold`] into it.
pub(crate) trait Folded: Sized {
  type Effect: Absorb;

  /// Its effects, oldest first, leaving none.
  fn take_effects(&mut self) -> Vec<Self::Effect>;

  fn set_effects(&mut self, effects: Vec<Self::Effect>) -> SysResult<()>;
}

impl Folded for Manifest {
  type Effect = EffectRecord;

  fn take_effects(&mut self) -> Vec<EffectRecord> {
    std::mem::take(&mut self.effects)
  }

  fn set_effects(&mut self, effects: Vec<EffectRecord>) -> SysResult<()> {
    self.effects = effects;
    Ok(())
  }
}

/// Appends `record` to `log`, oldest first, absorbed into the last record if
/// that records the same effect.
fn append<E: Absorb>(log: &mut Vec<E>, record: E) {
  if !log.last_mut().is_some_and(|last| last.absorb(&record)) {
    log.push(record);
  }
}

/// Folds the effects of each manifest in `dropped` into the next one kept,
/// for a prune, a run of records of the same effect becoming one (see
/// [`EffectRecord::absorb`]). `generations` is every generation, oldest first, and `load`
/// reads one. Returns the kept manifests whose effects changed, which the
/// caller must save before it deletes anything.
pub(crate) fn fold<M: Folded>(
  generations: &[u64],
  dropped: &[u64],
  mut load: impl FnMut(u64) -> SysResult<Option<M>>,
) -> SysResult<Vec<M>> {
  let dropped: BTreeSet<u64> = dropped.iter().copied().collect();
  let mut carried: Vec<M::Effect> = Vec::new();
  let mut changed = Vec::new();
  for &generation in generations {
    if dropped.contains(&generation) {
      if let Some(mut manifest) = load(generation)? {
        for record in manifest.take_effects() {
          append(&mut carried, record);
        }
      }
      continue;
    }
    if carried.is_empty() {
      continue;
    }
    let Some(mut manifest) = load(generation)? else {
      return Err(SysError::new(
        Errno::Estale,
        format!("generation {generation} vanished during the prune"),
      ));
    };
    for record in manifest.take_effects() {
      append(&mut carried, record);
    }
    manifest.set_effects(std::mem::take(&mut carried))?;
    changed.push(manifest);
  }
  Ok(changed)
}

/// A new incarnation id: 128 random bits, in hex.
pub fn random_id() -> SysResult<String> {
  let mut bytes = [0_u8; 16];
  getrandom::fill(&mut bytes).map_err(|error| SysError::io(error.to_string()))?;
  Ok(format!("{:032x}", u128::from_be_bytes(bytes)))
}

/// How an outbox entry stopped being [undelivered](Manifests::undelivered).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Marker {
  Delivered,
  Rejected,
}

/// The key outbox entry `entry` of `generation` is delivered under in the
/// log of `context` with id `incarnation`: the one it carries, if a
/// promotion brought it here, and otherwise
/// `context:incarnation:generation:sequence`, or `context:generation:sequence`
/// for a log without an id.
pub fn delivery_key(
  context: &str,
  incarnation: &str,
  generation: u64,
  entry: &OutboxEntry,
) -> String {
  if let Some(key) = &entry.key {
    return key.clone();
  }
  if incarnation.is_empty() {
    format!("{context}:{generation}:{}", entry.sequence)
  } else {
    format!("{context}:{incarnation}:{generation}:{}", entry.sequence)
  }
}

/// Makes `entries`, each with the fork generation it's from, the outbox of
/// the one generation that promotes them: they're renumbered 1, 2, and so on
/// in the order given, since a sandbox that was reopened between two of
/// those generations numbers from 1 again and the entries' own sequence
/// numbers can repeat, and each keeps the key it had in the fork, the log of
/// `context` with id `incarnation`, so a delivery the fork attempted is
/// retried under the same key.
pub(crate) fn carry(
  context: &str,
  incarnation: &str,
  entries: impl IntoIterator<Item = (u64, OutboxEntry)>,
) -> Vec<OutboxEntry> {
  entries
    .into_iter()
    .zip(1..)
    .map(|((generation, entry), sequence)| OutboxEntry {
      key: Some(delivery_key(context, incarnation, generation, &entry)),
      sequence,
      ..entry
    })
    .collect()
}

#[derive(Debug, Default)]
struct Log {
  generations: Vec<Manifest>,
  delivered: BTreeMap<(u64, u64), Marker>,
  /// See [`Manifests::incarnation`].
  incarnation: String,
  /// The context this log was forked from.
  parent: Option<String>,
  /// The parent's generation the fork started from.
  origin: Option<u64>,
  /// Named pins on generations, which a prune keeps.
  handles: BTreeMap<String, u64>,
  /// The logs forked from this one. A child that's gone, or was deleted,
  /// no longer pins the generation it started from.
  children: Vec<Weak<Mutex<Log>>>,
  /// The draft slot, which the next generation clears.
  draft: Option<Draft>,
  filesystem_draft: Option<FsDraft>,
}

impl Log {
  /// An empty log with a new incarnation id. Should the system have no
  /// randomness, the id comes from a counter, which still tells the logs of
  /// one process apart.
  fn created() -> Self {
    static FALLBACK: AtomicU64 = AtomicU64::new(0);
    Self {
      incarnation: random_id()
        .unwrap_or_else(|_| format!("n{}", FALLBACK.fetch_add(1, Ordering::Relaxed))),
      ..Self::default()
    }
  }

  fn head(&self) -> Option<&Manifest> {
    self.generations.last()
  }

  fn swap(&mut self, previous: Option<u64>, next: Manifest) -> SysResult<()> {
    let current = self.head().map(|manifest| manifest.generation);
    check_next(current, previous, &next)?;
    self.generations.push(next);
    self.draft = None;
    self.filesystem_draft = None;
    Ok(())
  }

  /// [`swap`](Self::swap), with the effects of the draft it supersedes taken
  /// in first, as [`Manifests::swap_superseding`] describes.
  fn swap_superseding(
    &mut self,
    previous: Option<u64>,
    mut next: Manifest,
    own: Option<&str>,
  ) -> SysResult<Manifest> {
    if let Some(draft) = &self.draft {
      let effects = superseded(draft, previous, own);
      next.effects.splice(0..0, effects);
    }
    self.swap(previous, next.clone())?;
    Ok(next)
  }
}

/// The `Immediate` effects of `draft` that the generation after `previous`
/// takes in when it supersedes it: all of them, if it's based on `previous`
/// and isn't `own`, the draft the committer took or swapped in and already
/// holds the effects of. A draft based on another generation was superseded
/// by one that took them in.
pub(crate) fn superseded(
  draft: &Draft,
  previous: Option<u64>,
  own: Option<&str>,
) -> Vec<EffectRecord> {
  if draft.base != previous || own == Some(draft.id.as_str()) {
    return Vec::new();
  }
  draft.effects.clone()
}

pub(crate) fn check_filesystem_draft(
  current: Option<u64>,
  draft: &FsDraft,
) -> SysResult<()> {
  draft.validate_format()?;
  if current != draft.base {
    return Err(SysError::new(
      Errno::Estale,
      "the filesystem draft's base is no longer the head",
    ));
  }
  Ok(())
}

/// Checks that `next` can be swapped in over a head at generation `current`
/// when the caller saw `previous`: `ESTALE` if the head has moved, `EINVAL`
/// if `next` isn't the generation after `previous`. Every log checks a swap
/// this way, so a swap that is both stale and misnumbered fails the same in
/// each.
pub(crate) fn check_next(
  current: Option<u64>,
  previous: Option<u64>,
  next: &Manifest,
) -> SysResult<()> {
  if current != previous {
    return Err(SysError::new(
      Errno::Estale,
      format!("the head is generation {current:?}, not {previous:?}"),
    ));
  }
  let expected = previous.map_or(1, |generation| generation + 1);
  if next.generation != expected {
    return Err(SysError::invalid(format!(
      "generation {} does not follow {previous:?}",
      next.generation
    )));
  }
  next.validate_format()
}

/// A [`Manifests`] log kept in memory, for sandboxes that don't need to
/// outlive their process, and for tests. It also pins generations by name
/// ([`keep`](Self::keep)), forks ([`fork`](Self::fork)) and prunes
/// ([`prune`](Self::prune)) as [`DirManifests`](crate::DirManifests) does.
/// Cloning it gives another handle on the same log.
#[derive(Debug, Clone)]
pub struct MemoryManifests {
  context: String,
  log: Arc<Mutex<Log>>,
}

impl Default for MemoryManifests {
  fn default() -> Self {
    Self::new("default")
  }
}

impl MemoryManifests {
  /// An empty log for context `context`.
  pub fn new(context: impl Into<String>) -> Self {
    Self {
      context: context.into(),
      log: Arc::new(Mutex::new(Log::created())),
    }
  }

  fn lock(&self) -> MutexGuard<'_, Log> {
    lock(&self.log)
  }

  /// This log, with a saved incarnation instead of its new one.
  #[must_use]
  pub fn with_incarnation(self, incarnation: impl Into<String>) -> Self {
    self.lock().incarnation = incarnation.into();
    self
  }

  /// Every generation in the log, oldest first.
  pub fn generations(&self) -> Vec<Manifest> {
    self.lock().generations.clone()
  }

  /// Pins `generation` under `name`, so a prune keeps it, replacing any
  /// generation the name pinned before. Fails with `ENOENT` if the log has
  /// no such generation, and `EINVAL` unless `name` is lowercase ASCII
  /// letters, digits, `-`, `_` and `.`, and not `.` or `..`, as a
  /// [`DirManifests`](crate::DirManifests) handle must be.
  pub fn keep(&self, name: &str, generation: u64) -> SysResult<()> {
    self.keep_alias(name, name, generation).map(drop)
  }

  /// Atomically pins a generation, preserving an existing unambiguous alias.
  pub fn keep_alias(
    &self,
    name: &str,
    alias: &str,
    generation: u64,
  ) -> SysResult<String> {
    check_name("handle", name)?;
    check_name("handle", alias)?;
    let mut log = self.lock();
    let name = if name != alias && log.handles.contains_key(alias) {
      if log.handles.contains_key(name) {
        return Err(SysError::new(
          Errno::Eexist,
          format!("handles {name} and {alias} both exist"),
        ));
      }
      alias
    } else {
      name
    };
    if !log
      .generations
      .iter()
      .any(|manifest| manifest.generation == generation)
    {
      return Err(missing(&self.context, generation));
    }
    log.handles.insert(name.to_owned(), generation);
    Ok(name.to_owned())
  }

  /// Drops the handle `name`. Fails with `ENOENT` if there's none.
  pub fn release(&self, name: &str) -> SysResult<()> {
    self
      .lock()
      .handles
      .remove(name)
      .map(drop)
      .ok_or_else(|| SysError::not_found(format!("handle {name}")))
  }

  /// Releases a handle only while it pins the expected generation.
  pub fn release_at(&self, name: &str, generation: u64) -> SysResult<()> {
    let mut log = self.lock();
    if log.handles.get(name) != Some(&generation) {
      return Err(SysError::not_found(format!(
        "handle {name} at generation {generation}"
      )));
    }
    log.handles.remove(name);
    Ok(())
  }

  /// Every handle, by name, with the generation it pins.
  pub fn handles(&self) -> BTreeMap<String, u64> {
    self.lock().handles.clone()
  }

  /// The generation pinned by one handle, if present.
  pub fn pinned(&self, name: &str) -> Option<u64> {
    self.lock().handles.get(name).copied()
  }

  /// Drops the generations `retention` doesn't keep, and returns them,
  /// oldest first. See [`Retention`] for what's kept.
  pub fn prune(&self, retention: Retention) -> Vec<u64> {
    let mut log = self.lock();
    let mut pinned: BTreeSet<u64> = log.handles.values().copied().collect();
    pinned.extend(log.origin);
    pinned.extend(log.draft.as_ref().and_then(|draft| draft.base));
    pinned.extend(log.filesystem_draft.as_ref().and_then(|draft| draft.base));
    log.children.retain(|child| child.strong_count() > 0);
    for child in &log.children {
      let Some(child) = child.upgrade() else {
        continue;
      };
      let child = lock(&child);
      if child.parent.as_deref() == Some(self.context.as_str()) {
        pinned.extend(child.origin);
      }
    }
    for manifest in &log.generations {
      if manifest.outbox.iter().any(|entry| {
        !log
          .delivered
          .contains_key(&(manifest.generation, entry.sequence))
      }) {
        pinned.insert(manifest.generation);
      }
    }
    let generations: Vec<u64> = log
      .generations
      .iter()
      .map(|manifest| manifest.generation)
      .collect();
    let dropped = retention.dropped(&generations, &pinned);
    if dropped.is_empty() {
      return dropped;
    }
    let changed = fold(&generations, &dropped, |generation| {
      Ok(
        log
          .generations
          .iter()
          .find(|manifest| manifest.generation == generation)
          .cloned(),
      )
    })
    .expect("every generation being folded is in the log, so loading one can't fail");
    for manifest in changed {
      if let Some(slot) = log
        .generations
        .iter_mut()
        .find(|slot| slot.generation == manifest.generation)
      {
        *slot = manifest;
      }
    }
    log
      .generations
      .retain(|manifest| dropped.binary_search(&manifest.generation).is_err());
    log
      .delivered
      .retain(|(generation, _), _| dropped.binary_search(generation).is_err());
    dropped
  }

  /// Deletes every generation and handle, and forgets the fork: the parent
  /// no longer keeps the generation this log started from, and promoting
  /// it fails. For a fan-out child that's done with.
  ///
  /// The outbox entries it never delivered go with it, from a contained
  /// fork or any other: only [`promote`](Self::promote) sends them on.
  pub fn delete(&self) {
    self.delete_except(|_| false);
  }

  /// Deletes the log, keeping the handles `keep` names and their generations.
  pub fn delete_except(&self, keep: impl Fn(&str) -> bool) {
    let mut log = self.lock();
    log.handles.retain(|name, _| keep(name));
    let kept: BTreeSet<u64> = log.handles.values().copied().collect();
    log
      .generations
      .retain(|manifest| kept.contains(&manifest.generation));
    log.delivered.clear();
    log.parent = None;
    log.origin = None;
    log.draft = None;
    log.filesystem_draft = None;
  }

  /// The context this log was forked from, if any.
  pub fn parent(&self) -> Option<String> {
    self.lock().parent.clone()
  }

  /// The parent's generation this log was forked from, if it had any.
  pub fn origin(&self) -> Option<u64> {
    self.lock().origin
  }

  /// A new log named `context`, starting from this one's head with its outbox
  /// cleared, that remembers it was forked from here.
  pub fn fork(&self, context: impl Into<String>) -> Self {
    let context = context.into();
    let mut log = self.lock();
    let seeded = log.head().cloned();
    self.seed(context, &mut log, seeded)
  }

  /// A fork named `context`, starting from `generation` rather than the head.
  pub fn fork_at(&self, context: impl Into<String>, generation: u64) -> SysResult<Self> {
    let context = context.into();
    let mut log = self.lock();
    let seeded = log
      .generations
      .iter()
      .find(|manifest| manifest.generation == generation)
      .cloned()
      .ok_or_else(|| missing(&self.context, generation))?;
    Ok(self.seed(context, &mut log, Some(seeded)))
  }

  fn seed(&self, context: String, log: &mut Log, seeded: Option<Manifest>) -> Self {
    let seeded = seeded.map(|mut manifest| {
      manifest.outbox.clear();
      manifest
    });
    let child = Arc::new(Mutex::new(Log {
      parent: Some(self.context.clone()),
      origin: seeded.as_ref().map(|manifest| manifest.generation),
      generations: seeded.into_iter().collect(),
      ..Log::created()
    }));
    log.children.push(Arc::downgrade(&child));
    Self {
      context,
      log: child,
    }
  }

  /// Makes `child`'s head the generation after the one it was forked from.
  /// The new generation records every effect the child's generations since
  /// the fork recorded: the parent's files now come from them, and going
  /// back past this generation can't take them back. Fails with `EINVAL`
  /// unless `child` was forked from this context, and with `ESTALE` if this
  /// log has moved on since the fork.
  ///
  /// It also takes over the outbox entries the child's generations since the
  /// fork hold and nobody has delivered, so they go out once, from this
  /// log. They're renumbered 1, 2, and so on, keep the delivery keys they
  /// had in the child ([`OutboxEntry::key`]), so a delivery the child tried
  /// is retried under the same key, and are marked delivered in the child
  /// so that it can't send them too. What the child delivered before the
  /// promotion stays delivered.
  ///
  /// The new generation supersedes this log's draft, and takes in its
  /// `Immediate` effects as [`Manifests::swap_superseding`] does, with no
  /// draft of its own: see [`promote_over`](Self::promote_over).
  pub fn promote(&self, child: &Self) -> SysResult<Promotion> {
    self.promote_over(child, None)
  }

  /// [`promote`](Self::promote) for a sandbox that took or swapped in the
  /// draft `own`, whose effects it holds and records itself, so the
  /// promotion leaves them out if it supersedes that draft.
  pub fn promote_over(&self, child: &Self, own: Option<&str>) -> SysResult<Promotion> {
    let child_log = Arc::downgrade(&child.log);
    if !self
      .lock()
      .children
      .iter()
      .any(|candidate| candidate.ptr_eq(&child_log))
    {
      return Err(crate::store::foreign());
    }
    let (origin, head, effects, carried, incarnation) = {
      let log = child.lock();
      check_parent(&self.context, &child.context, log.parent.as_deref())?;
      let head = log
        .head()
        .cloned()
        .ok_or_else(|| SysError::invalid("the fork has nothing to promote"))?;
      let since = || {
        log
          .generations
          .iter()
          .filter(|manifest| Some(manifest.generation) > log.origin)
      };
      let effects = since()
        .flat_map(|manifest| manifest.effects.iter().cloned())
        .collect();
      let carried: Vec<(u64, OutboxEntry)> = since()
        .flat_map(|manifest| {
          manifest
            .outbox
            .iter()
            .map(|entry| (manifest.generation, entry.clone()))
        })
        .filter(|(generation, entry)| {
          !log.delivered.contains_key(&(*generation, entry.sequence))
        })
        .collect();
      (log.origin, head, effects, carried, log.incarnation.clone())
    };
    let manifest = Manifest {
      generation: origin.map_or(1, |generation| generation + 1),
      outbox: carry(&child.context, &incarnation, carried.iter().cloned()),
      effects,
      ..head
    };
    let manifest = self.lock().swap_superseding(origin, manifest, own)?;
    let mut log = child.lock();
    for (generation, entry) in carried {
      log
        .delivered
        .insert((generation, entry.sequence), Marker::Delivered);
    }
    Ok(Promotion {
      manifest,
      recovery: Vec::new(),
    })
  }
}

/// What a promotion made: the generation, and whether the fork's outbox
/// entries it carried over were all marked as taken over.
#[derive(Debug)]
pub struct Promotion {
  /// The new generation, which is the log's head.
  pub manifest: Manifest,
  /// Recovery failures after the generation became durable.
  pub recovery: Vec<pocket_abi::RecoveryIssue>,
}

fn missing(context: &str, generation: u64) -> SysError {
  SysError::not_found(format!("{context} has no generation {generation}"))
}

/// Refuses to promote `child` into `context` unless it was forked from there.
pub(crate) fn check_parent(
  context: &str,
  child: &str,
  parent: Option<&str>,
) -> SysResult<()> {
  if parent == Some(context) {
    Ok(())
  } else {
    Err(SysError::invalid(format!(
      "{child} was not forked from {context}"
    )))
  }
}

impl Manifests for MemoryManifests {
  fn context(&self) -> String {
    self.context.clone()
  }

  fn head(&self) -> Op<Option<Manifest>> {
    Op::ok(self.lock().head().cloned())
  }

  fn get(&self, generation: u64) -> Op<Option<Manifest>> {
    Op::ok(
      self
        .lock()
        .generations
        .iter()
        .find(|manifest| manifest.generation == generation)
        .cloned(),
    )
  }

  fn confirm(&self, generation: u64) -> Op<()> {
    if self
      .lock()
      .generations
      .iter()
      .any(|manifest| manifest.generation == generation)
    {
      Op::ok(())
    } else {
      Op::err(missing(&self.context, generation))
    }
  }

  fn swap(&self, previous: Option<u64>, next: Manifest) -> Op<()> {
    let mut log = self.lock();
    if let Some(draft) = &log.draft
      && let Err(error) = draft.discardable(log.head().map(|head| head.generation))
    {
      return Op::err(error);
    }
    log.swap(previous, next).into()
  }

  fn swap_superseding(
    &self,
    previous: Option<u64>,
    next: Manifest,
    own: Option<String>,
  ) -> Op<Manifest> {
    self
      .lock()
      .swap_superseding(previous, next, own.as_deref())
      .into()
  }

  fn undelivered(&self) -> Op<Vec<(u64, OutboxEntry)>> {
    let log = self.lock();
    Op::ok(
      log
        .generations
        .iter()
        .flat_map(|manifest| {
          manifest
            .outbox
            .iter()
            .map(move |entry| (manifest.generation, entry.clone()))
        })
        .filter(|(generation, entry)| {
          !log.delivered.contains_key(&(*generation, entry.sequence))
        })
        .collect(),
    )
  }

  fn delivered(&self, generation: u64, sequence: u64) -> Op<()> {
    self
      .lock()
      .delivered
      .insert((generation, sequence), Marker::Delivered);
    Op::ok(())
  }

  fn rejected(&self, generation: u64, sequence: u64) -> Op<()> {
    self
      .lock()
      .delivered
      .insert((generation, sequence), Marker::Rejected);
    Op::ok(())
  }

  fn incarnation(&self) -> Op<String> {
    Op::ok(self.lock().incarnation.clone())
  }

  fn draft(&self) -> Op<Option<Draft>> {
    Op::ok(self.lock().draft.clone())
  }

  fn save_draft(&self, draft: Draft) -> Op<()> {
    if let Err(error) = draft.validate_format() {
      return Op::err(error);
    }
    let mut log = self.lock();
    if let Some(old) = &log.draft
      && let Err(error) = old.discardable(log.head().map(|head| head.generation))
    {
      return Op::err(error);
    }
    log.draft = Some(draft);
    Op::ok(())
  }

  fn cancel_draft(&self, id: &str) -> Op<bool> {
    let mut log = self.lock();
    let current = log.head().map(|head| head.generation);
    let Some(draft) = &mut log.draft else {
      return Op::ok(false);
    };
    if draft.id != id {
      return Op::ok(false);
    }
    if draft.base == current && !draft.effects.is_empty() {
      draft.cancel();
    } else {
      log.draft = None;
    }
    Op::ok(true)
  }

  fn clear_draft(&self) -> Op<()> {
    let mut log = self.lock();
    if let Some(draft) = &log.draft
      && let Err(error) = draft.discardable(log.head().map(|head| head.generation))
    {
      return Op::err(error);
    }
    log.draft = None;
    Op::ok(())
  }

  fn filesystem_draft(&self) -> Op<Option<FsDraft>> {
    Op::ok(self.lock().filesystem_draft.clone())
  }

  fn save_filesystem_draft(&self, draft: FsDraft) -> Op<()> {
    let mut log = self.lock();
    let current = log.head().map(|head| head.generation);
    match check_filesystem_draft(current, &draft) {
      Ok(()) => {
        log.filesystem_draft = Some(draft);
        Op::ok(())
      }
      Err(error) => Op::err(error),
    }
  }

  fn clear_filesystem_draft(&self) -> Op<()> {
    self.lock().filesystem_draft = None;
    Op::ok(())
  }

  fn save_reply(&self, draft: &str, reply: SavedReply) -> Op<bool> {
    let mut log = self.lock();
    match &mut log.draft {
      Some(slot) if slot.id == draft && !slot.cancelled => {
        slot.replies.push(reply);
        Op::ok(true)
      }
      _ => Op::ok(false),
    }
  }

  fn take_draft(&self, id: &str) -> Op<Option<Draft>> {
    let mut log = self.lock();
    if log
      .draft
      .as_ref()
      .is_some_and(|draft| draft.id == id && !draft.cancelled)
    {
      Op::ok(log.draft.take())
    } else {
      Op::ok(None)
    }
  }
}
