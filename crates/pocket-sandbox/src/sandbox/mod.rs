//! The sandbox kernel: the mounts, the processes' fds and the calls in flight.
//!
//! This file holds the kernel's state and its two handles. [`Sandbox`] is the
//! host's handle on the whole machine: it commits, aborts, checkpoints and
//! drafts, delivers the outbox, and reaches every process by pid. [`Process`]
//! is one process's [`Kernel`], the entry points an engine calls. The work is
//! spread over submodules, each an `impl Inner` block or helpers for one:
//! [`builder`] assembles a sandbox, [`handle`] serves each request, [`files`]
//! covers fds and file I/O, [`effects`] covers commit, delivery, fetches and
//! tool calls, [`spawn`] starts, waits for and finishes processes, and
//! [`draft`] takes drafts and swaps them back in.

mod builder;
mod capture;
mod draft;
mod driver;
mod effects;
mod files;
mod handle;
mod host_io;
mod kernel;
mod spawn;
mod writeback;

use pocket_abi::time::{Duration, Instant};
use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt;
use std::future::poll_fn;
use std::sync::atomic::{AtomicU8, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::task::{Context, Poll, Wake, Waker};

use futures_util::FutureExt;
use futures_util::future::{AbortHandle, Abortable, BoxFuture, ready};
use futures_util::stream::{FuturesUnordered, StreamExt};
use futures_util::task::noop_waker;
use pocket_abi::{
  Blocked, CallId, Clock, Completion, Errno, Error, Exit, Fd, Kernel, Library, OpenFlags,
  PendingReply, Pid, ROOT_PID, Reply, Request, Runner, Signal, SysError, SysResult,
  Timestamp, ToolDescriptor, Transition, Waiting, lock,
};
use pocket_abi::{block_on, block_on_until};
use pocket_vfs::{Memory, Objects, Txn};

use crate::Network;
use crate::clock::{ClockFn, Entropy, ManualClock, RuntimeClock, system_clock};
use crate::cutoff::{Cut, Cutoff, Resume, Severable, canceled, survives};
use crate::limits::Limits;
use crate::pipe::End;
use crate::process::{HOST, Launcher, Table};
use crate::vfs::{Loc, Vfs};
use crate::{EffectRecord, Host, OutboxEntry};
use crate::{Policy, Verdict};
pub use capture::Capture;
pub use draft::{Keeper, OUTCOME_UNKNOWN};
pub use driver::ProcessDriver;
use files::severed;
use pocket_contracts::{Budget, Charge};
use pocket_store::{CallRecord, Timer};
use pocket_store::{Delivery, HeldCall, Manifest, Manifests, ProcessImage, SavedReply};
pub use writeback::{WritebackPolicy, WritebackTicks};

/// How many fds one process can have open at once; an open past it fails with
/// `EMFILE`.
const MAX_FDS: usize = 1024;
const COMMIT_ATTEMPTS: usize = 8;
const STDIN: Fd = 0;
const STDOUT: Fd = 1;
const STDERR: Fd = 2;
const SCRIPT_DEPTH: usize = 4;
const DEFAULT_PATH: &str = "/usr/local/bin:/usr/bin:/bin";
const WASM_MAGIC: &[u8] = b"\0asm";

/// What a descriptor reads and writes: a file, a pipe, `/dev/null`, or an
/// end that a cutoff severed. Standard input, output and error are pipes too
/// (see [`Terminal`]), so that the kernel's state is only ever these, each
/// easy to serialize.
#[derive(Debug, Clone)]
enum Target {
  Node(Loc),
  Null,
  Severed,
  Pipe(Arc<End>),
}

/// The host's side of the sandbox's standard input, output and error.
///
/// Descriptors 0, 1 and 2 of the root process (and of the host's own
/// context) are ordinary kernel pipes, so the kernel's state stays small and
/// serializable: at most [`CAPACITY`](crate::pipe::CAPACITY) undrained bytes
/// per pipe. The host holds the other ends. It holds the read ends of stdout
/// and stderr here and drains them into buffers of its own, outside the
/// kernel's state: whenever a process polls for completions, before
/// [`Sandbox::stdout`] and [`Sandbox::stderr`] return, and whenever a write
/// wouldn't fit, so a writer never waits for the host. The sandbox has no
/// input, so the write end of stdin is closed from the start and a read sees
/// end-of-file.
struct Terminal {
  stdout: Arc<End>,
  stderr: Arc<End>,
}

impl Terminal {
  fn drain(&self) {
    self.stdout.drain();
    self.stderr.drain();
  }
}

#[derive(Debug)]
struct OpenFile {
  locks: Option<Box<dyn pocket_vfs::FileLock>>,
  target: Target,
  offset: u64,
  flags: OpenFlags,
  /// The file system that opened a `Target::Node`, told to forget the node
  /// when the last fd and the last call using this open file let go of it.
  opened: Option<Opened>,
  /// The directory and name a `Target::Node` was opened under, so a draft
  /// or checkpoint can name it by its path on a mount whose node ids don't
  /// survive a restore.
  name: Option<(Loc, String)>,
}

struct Opened(Arc<dyn Txn>);

impl fmt::Debug for Opened {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str("Opened")
  }
}

impl Drop for OpenFile {
  fn drop(&mut self) {
    self.locks.take();
    if let (Target::Node(loc), Some(Opened(fs))) = (&self.target, &self.opened) {
      fs.forget(loc.node);
    }
  }
}

type Shared<T> = Arc<Mutex<T>>;

struct State {
  cwd: Loc,
  umask: u32,
  args: Vec<String>,
  environ: Vec<(String, String)>,
  fds: BTreeMap<Fd, Shared<OpenFile>>,
  exit: Option<i32>,
  finished: bool,
}

struct Common {
  entropy: Entropy,
  /// The `Immediate` effects admitted that no generation has taken in yet,
  /// oldest first. Effects don't roll back, so an abort leaves them alone
  /// and the next generation takes them in.
  effects: Vec<EffectRecord>,
  /// What each of `effects` holds against the sandbox's budget, by index.
  effect_charges: Vec<Charge>,
  /// How many records have left `effects` for a generation: the place of
  /// `effects[0]` among every record this sandbox has kept.
  taken: usize,
  /// Records before this place were handed to a generation or a draft as
  /// they are, so a repeat of the last one gets a record of its own instead
  /// of being [absorbed](EffectRecord::absorb) into it.
  sealed: usize,
  /// Whether the sandbox has admitted an effect that
  /// [interrupts](pocket_abi::Effect::interrupts).
  interrupted: bool,
  outbox: Vec<OutboxEntry>,
  /// What each entry of `outbox` holds against the sandbox's budget, by
  /// index.
  staged: Vec<Charge>,
  sequence: u64,
  /// The id of the last draft this sandbox took or swapped in. Its effects
  /// are among `effects` already, so a commit that supersedes it mustn't
  /// take them in from the slot again.
  drafted: Option<String>,
  /// The version the last commit recorded for each mount that kept what it
  /// staged as its base instead, by path (see `Txn::adopt`). That base is
  /// no generation's, so an abort goes back to this instead.
  committed: BTreeMap<String, pocket_vfs::Version>,
  /// The calls a swap-in failed as of unknown outcome; see
  /// [`Sandbox::unknown`].
  unknown: Vec<CallRecord>,
}

impl Common {
  /// Adds `entry` to the outbox, with what it holds against the sandbox's
  /// budget.
  fn stage(&mut self, entry: OutboxEntry, charge: Charge) {
    self.outbox.push(entry);
    self.staged.push(charge);
  }

  /// Takes the first `count` entries out of the outbox, once a generation
  /// holds them, and gives back what they held.
  fn unstage(&mut self, count: usize) {
    self.outbox.drain(..count);
    self.staged.drain(..count);
  }

  /// Empties the outbox.
  fn clear_outbox(&mut self) {
    self.outbox.clear();
    self.staged.clear();
  }

  /// Makes `entries` the outbox, counting them against `budget` whatever
  /// its limit, since they're here already.
  fn replace_outbox(&mut self, entries: Vec<OutboxEntry>, budget: &Budget) {
    self.staged = entries
      .iter()
      .map(|entry| {
        let mut charge = budget.charge();
        charge.set(effects::entry_bytes(entry));
        charge
      })
      .collect();
    self.outbox = entries;
  }

  /// The bytes the effects no generation has taken in hold.
  fn effect_bytes(&self) -> usize {
    self.effect_charges.iter().map(Charge::size).sum()
  }

  /// The bytes the outbox holds.
  fn outbox_bytes(&self) -> usize {
    self.staged.iter().map(Charge::size).sum()
  }

  fn next_sequence(&mut self) -> SysResult<u64> {
    self.sequence = self
      .sequence
      .checked_add(1)
      .ok_or_else(|| SysError::again("sandbox operation identities are exhausted"))?;
    Ok(self.sequence)
  }
}

/// The host's own name for one call: given out when the call is admitted,
/// never to another call in this host process, and never shown to the guest.
///
/// Everything the host keeps for a call is keyed by its slot, not by the
/// [`CallId`] the engine chose. The engine's id is looked up once, when it
/// submits or cancels a call (see [`Pending::ids`]), and only names the
/// reply on its way back. So an id the guest reuses can never reach what
/// the host keeps for an earlier call under it: a late reply, a charge, a
/// record or a hold the host has already reviewed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
struct Slot(u64);

impl Slot {
  fn new() -> Self {
    static NEXT: AtomicU64 = AtomicU64::new(1);
    Self(NEXT.fetch_add(1, Ordering::Relaxed))
  }
}

/// A call's reply, and the slot of the call it answers.
struct Finished {
  slot: Slot,
  completion: Completion,
}

type CallFuture = BoxFuture<'static, Finished>;

struct Pending {
  futures: FuturesUnordered<CallFuture>,
  aborts: HashMap<Slot, AbortHandle>,
  held: BTreeMap<Slot, HeldCall>,
  /// The last [`HeldCall::ticket`] this process gave out or took back from
  /// a manifest or draft, so the next hold's is new.
  tickets: u64,
  /// What each running or answered call keeps on the host for its reply,
  /// by call, until the reply is taken: what a read set aside before it
  /// read, or what a fetch's response held as it arrived, and then what
  /// the reply holds.
  replies: HashMap<Slot, Charge>,
  /// What each held call's request holds, by call, until it's released,
  /// rejected or canceled.
  holding: HashMap<Slot, Charge>,
  /// Set when the process has finished, or nothing can take its replies any
  /// more: futures that come back from polling are dropped, not kept.
  closed: bool,
  /// A record of every call submitted and not yet answered, held ones
  /// included, dropped when its reply is delivered.
  calls: BTreeMap<Slot, CallRecord>,
  /// The replies that are ready and that the engine hasn't taken, of the
  /// calls answered at once rather than by a future in flight: by the host
  /// on release or reject, by a cancel, by a swap-in from a draft or its
  /// keeper, or by a call it issued again. A draft taken before the engine
  /// takes them carries them, so the next swap-in answers those calls the
  /// same way rather than issuing them again, which would repeat what they
  /// did, as a staged call adding to the outbox twice.
  answered: BTreeMap<Slot, SysResult<Reply>>,
  /// The slot of each call the engine has submitted and not yet taken the
  /// reply to, by the engine's id for it: the only place that id is looked
  /// up.
  ids: HashMap<CallId, Slot>,
  /// When the engine's next timer is due, if it's idle waiting for one.
  timer: Option<Timestamp>,
  /// Whoever last polled for completions with [`Process::poll_completions`],
  /// which is the scheduler that drives this process. It's woken when the host
  /// releases or rejects a held call, since that adds work it wouldn't
  /// otherwise see. Only `poll_completions` sets it, so a host thread that
  /// calls [`Process::ready`] or [`Process::wait`] doesn't take it over.
  waker: Option<Waker>,
  /// The host thread parked in [`Process::wait`], if one is, woken alongside
  /// `waker`.
  blocker: Option<Waker>,
  /// How many futures [`Process::poll_ready`] has taken out of `futures` to
  /// poll them without this lock, so `outstanding` still counts them.
  taken: usize,
  /// Held by whoever polls `futures`, so only one thread at a time does, and
  /// a second poller waits for the first instead of seeing an empty set.
  poller: Arc<Mutex<()>>,
  /// The guest data this process's calls keep on the host, inside the
  /// sandbox's budget (see [`Limits::call_bytes`]): each running call's
  /// request, in a [`Charge`] its future holds and drops when it ends; each
  /// held call's, in `holding`; and each reply, in `replies`.
  budget: Budget,
}

/// For the host's own context, which no budget limits.
impl Default for Pending {
  fn default() -> Self {
    Self::new(Budget::unlimited())
  }
}

impl Pending {
  fn new(budget: Budget) -> Self {
    Self {
      futures: FuturesUnordered::new(),
      aborts: HashMap::new(),
      held: BTreeMap::new(),
      tickets: 0,
      replies: HashMap::new(),
      holding: HashMap::new(),
      closed: false,
      calls: BTreeMap::new(),
      answered: BTreeMap::new(),
      ids: HashMap::new(),
      timer: None,
      waker: None,
      blocker: None,
      taken: 0,
      poller: Arc::default(),
      budget,
    }
  }

  /// Refuses a call that would take this process past `limits`: one more
  /// call in flight than it may have, or more guest data than it, or the
  /// sandbox, may keep (see [`Limits::call_bytes`]). It also refuses a
  /// `call` id that's still in flight, held ones included: the id names one
  /// request until its reply is delivered, so a second submit can't replace
  /// a request the host already reviewed, or run outside the count. What it
  /// returns holds the request's data until the call is done with it.
  fn admit(&self, call: CallId, request: &Request, limits: &Limits) -> SysResult<Charge> {
    if self.ids.contains_key(&call) {
      return Err(SysError::new(
        Errno::Ebusy,
        format!("call {call} is already in flight: wait for its reply"),
      ));
    }
    if self.calls.len() >= limits.calls {
      return Err(SysError::again(format!(
        "{} calls are already in flight: wait for some to finish",
        self.calls.len()
      )));
    }
    self.budget.take(request.payload_bytes())
  }

  /// A charge of `size` bytes, whatever the limit, for a request that's
  /// here already: one a manifest or a draft brought back.
  fn kept(&self, size: usize) -> Charge {
    let mut charge = self.budget.charge();
    charge.set(size);
    charge
  }

  /// Sets aside `size` bytes for `call`'s reply before the call reads that
  /// much, in place of what it set aside before, or refuses with `EAGAIN`
  /// if that would take the process past [`Limits::call_bytes`] or the
  /// sandbox past [`Limits::sandbox_bytes`]. A call that isn't in flight any
  /// more, as when a draft's keeper runs it, sets nothing aside.
  fn reserve(&mut self, call: Slot, size: usize) -> SysResult<()> {
    if !self.calls.contains_key(&call) {
      return Ok(());
    }
    let budget = &self.budget;
    self
      .replies
      .entry(call)
      .or_insert_with(|| budget.charge())
      .resize(size)
  }

  /// Takes `charge`, which a network read `call`'s response against, as the
  /// charge for the reply, in place of what was counted before, so the bytes
  /// stay counted from when they arrived until the reply is taken. A charge
  /// against some other budget is dropped, and the reply is counted as any
  /// other when it's ready.
  fn adopt(&mut self, call: Slot, charge: Charge) {
    if self.calls.contains_key(&call) && self.budget.holds(&charge) {
      self.replies.insert(call, charge);
    }
  }

  /// Counts `size` bytes for `call`'s reply from now until it's taken, in
  /// place of what was counted before. Unlike [`reserve`](Self::reserve)
  /// it never refuses, since the bytes are there already.
  fn charge(&mut self, call: Slot, size: usize) {
    if !self.calls.contains_key(&call) {
      return;
    }
    if size == 0 {
      self.replies.remove(&call);
      return;
    }
    let budget = &self.budget;
    self
      .replies
      .entry(call)
      .or_insert_with(|| budget.charge())
      .set(size);
  }

  /// Keeps `record` under `slot`, as the call the engine knows by
  /// `record.call`.
  fn track(&mut self, slot: Slot, record: CallRecord) {
    self.ids.insert(record.call, slot);
    self.calls.insert(slot, record);
  }

  /// Forgets the call in `slot`, which the engine knew by `call`, once its
  /// reply is taken or dropped.
  fn forget(&mut self, slot: Slot, call: CallId) {
    self.aborts.remove(&slot);
    self.calls.remove(&slot);
    self.answered.remove(&slot);
    self.replies.remove(&slot);
    self.holding.remove(&slot);
    if self.ids.get(&call) == Some(&slot) {
      self.ids.remove(&call);
    }
  }

  /// The next hold's ticket.
  fn ticket(&mut self) -> u64 {
    self.tickets = self.tickets.saturating_add(1);
    self.tickets
  }

  /// Replaces the held calls with `pid`'s among `held`, keeping a record
  /// of each and the tickets they were given, and drops the records of the
  /// calls that were held and no longer are. A held call never takes the
  /// place of a running one: callers refuse while any call runs, and one
  /// that still does keeps its id.
  fn hold(&mut self, pid: Pid, held: Vec<HeldCall>) {
    let was = std::mem::take(&mut self.held);
    for (slot, held) in was {
      self.forget(slot, held.call);
    }
    for held in held.into_iter().filter(|held| held.pid == pid) {
      if self.ids.contains_key(&held.call) {
        continue;
      }
      self.tickets = self.tickets.max(held.ticket);
      let slot = Slot::new();
      self.track(slot, CallRecord::new(pid, held.call, &held.request, true));
      let charge = self.kept(held.request.payload_bytes());
      self.holding.insert(slot, charge);
      self.held.insert(slot, held);
    }
  }

  /// Takes every running call out, to drop once the lock is let go: their
  /// futures, which hold the process, and their abort handles, which this
  /// fires. Held calls stay held.
  fn drain(&mut self) -> FuturesUnordered<CallFuture> {
    for (_, abort) in self.aborts.drain() {
      abort.abort();
    }
    self.replies.clear();
    self.answered.clear();
    self.calls.retain(|_, record| record.held);
    let calls = &self.calls;
    self.ids.retain(|_, slot| calls.contains_key(slot));
    self.timer = None;
    std::mem::take(&mut self.futures)
  }
}

/// The calls in flight while [`Process::poll_ready`] polls them, which it
/// does without the `pending` lock. They go back when it's finished, or if it
/// unwinds, so a panic in a call's poll doesn't lose the others.
struct Polling<'a> {
  pending: &'a Mutex<Pending>,
  futures: Option<FuturesUnordered<CallFuture>>,
}

impl<'a> Polling<'a> {
  fn start(pending: &'a Mutex<Pending>) -> Self {
    let mut guard = lock(pending);
    let futures = std::mem::take(&mut guard.futures);
    guard.taken = futures.len();
    drop(guard);
    Self {
      pending,
      futures: Some(futures),
    }
  }

  fn futures(&mut self) -> &mut FuturesUnordered<CallFuture> {
    self
      .futures
      .as_mut()
      .expect("the futures are out until this is finished")
  }

  /// Puts the futures back, and forgets the calls in `ready`, which are done.
  fn finish(mut self, ready: &[Finished]) {
    let mut pending = lock(self.pending);
    for finished in ready {
      pending.forget(finished.slot, finished.completion.id);
    }
    let closed = self.restore(&mut pending);
    drop(pending);
    drop(closed);
  }

  /// Puts the futures back, or if the process closed meanwhile, returns them
  /// to be dropped once the lock is let go.
  fn restore(&mut self, pending: &mut Pending) -> Option<FuturesUnordered<CallFuture>> {
    let futures = self.futures.take()?;
    pending.taken = 0;
    if pending.closed {
      return Some(futures);
    }
    let added = std::mem::replace(&mut pending.futures, futures);
    for future in added {
      pending.futures.push(future);
    }
    None
  }
}

impl Drop for Polling<'_> {
  fn drop(&mut self) {
    if self.futures.is_some() {
      let mut pending = lock(self.pending);
      let closed = self.restore(&mut pending);
      drop(pending);
      drop(closed);
    }
  }
}

/// A waker that wakes two others.
struct Fanout([Waker; 2]);

impl Fanout {
  fn waker(wakers: [Waker; 2]) -> Waker {
    Waker::from(Arc::new(Self(wakers)))
  }
}

impl Wake for Fanout {
  fn wake(self: Arc<Self>) {
    self.wake_by_ref();
  }

  fn wake_by_ref(self: &Arc<Self>) {
    for waker in &self.0 {
      waker.wake_by_ref();
    }
  }
}

/// How [`Process::run`] ended.
#[derive(Debug, Clone, PartialEq)]
pub enum Run {
  /// The program ended, in this way.
  Exited(Exit),
  /// The program can't go on until the host decides: it is idle with no call
  /// in flight but the ones a [`Policy`] held, which are listed. Approve or
  /// refuse them ([`Sandbox::release`], [`Sandbox::reject`]) and run again.
  Held(Vec<HeldCall>),
}

impl Run {
  /// The exit, if the program ended.
  pub fn exited(self) -> Option<Exit> {
    match self {
      Self::Exited(exit) => Some(exit),
      Self::Held(_) => None,
    }
  }
}

struct World {
  capture: Arc<capture::Gate>,
  persistence: futures_util::lock::Mutex<()>,
  writeback: Option<WritebackPolicy>,
  writeback_worker: Mutex<Option<writeback::Worker>>,
  writeback_error: Mutex<Option<SysError>>,
  dirty_bytes: AtomicU64,
  filesystem_recovered: Mutex<Vec<String>>,
  vfs: Vfs,
  network: Option<Arc<dyn Network>>,
  host: Option<Arc<dyn Host>>,
  manifests: Arc<dyn Manifests>,
  image_store: Option<Arc<dyn Objects>>,
  policies: Vec<Arc<dyn Policy>>,
  tools: Vec<ToolDescriptor>,
  clock: RuntimeClock,
  launcher: Option<Arc<dyn Launcher>>,
  libraries: BTreeMap<String, Library>,
  wasm: GuestWasm,
  /// Digests of the Wasm the host trusted on top of `wasm`: those the head
  /// manifest carried when the sandbox was built, and those named to
  /// [`Sandbox::trust_wasm`] since. Every commit records them.
  granted: Mutex<BTreeSet<String>>,
  terminal: Terminal,
  limits: Limits,
  /// What the sandbox keeps for its guests, up to
  /// [`Limits::sandbox_bytes`]: each process's budget is inside it, and the
  /// outbox is charged to it.
  budget: Budget,
  common: Mutex<Common>,
  table: Mutex<Table>,
  /// Every process that hasn't finished, so the host can reach its held calls.
  processes: Mutex<BTreeMap<Pid, Weak<Inner>>>,
  /// Whether the agent is here, may be leaving or has left, for a tool
  /// call's [`Caller`](crate::Caller), which acts on the sandbox only while
  /// the agent is here.
  presence: Presence,
}

/// Whether the agent is in a sandbox, as a tool call's
/// [`Caller`](crate::Caller) sees it.
///
/// A draft makes it [`DRAFTED`](Self::DRAFTED): the agent may be swapped out
/// of the sandbox, and whatever a request did there after the draft would
/// then be lost, while a kept call's reply told the agent it was done. So a
/// `Caller` refuses requests until the host decides. Keeping the calls or
/// [abandoning](Sandbox::abandon) them makes it [`GONE`](Self::GONE) for
/// good; the engine moving past the draft, by submitting a request or taking
/// a reply, puts it back [`HERE`](Self::HERE).
///
/// A draft sets it while the capture holds every request out, and a
/// `Caller` checks it once its request is let in, so a request either ran
/// before the draft, which then holds what it did, or sees the draft.
#[derive(Default)]
struct Presence(AtomicU8);

impl Presence {
  const HERE: u8 = 0;
  const DRAFTED: u8 = 1;
  const GONE: u8 = 2;

  /// Notes that a draft was taken, unless the agent has left already.
  fn drafted(&self) {
    let _ = self.0.compare_exchange(
      Self::HERE,
      Self::DRAFTED,
      Ordering::AcqRel,
      Ordering::Acquire,
    );
  }

  /// Notes that the engine carries on here after a draft.
  fn carry_on(&self) {
    let _ = self.0.compare_exchange(
      Self::DRAFTED,
      Self::HERE,
      Ordering::AcqRel,
      Ordering::Acquire,
    );
  }

  /// Notes that the agent was swapped out, for good.
  fn leave(&self) {
    self.0.store(Self::GONE, Ordering::Release);
  }

  /// Fails with `ESTALE` unless the agent is here.
  fn check(&self) -> SysResult<()> {
    match self.0.load(Ordering::Acquire) {
      Self::HERE => Ok(()),
      Self::DRAFTED => Err(SysError::new(
        Errno::Estale,
        "a draft was taken of the sandbox this call came from, and the agent \
         may be swapped out of it, so nothing done there may last; the call \
         can't act on its files",
      )),
      _ => Err(SysError::new(
        Errno::Estale,
        "the agent was swapped out of the sandbox this call came from, so \
         nothing done there would last; the call can't act on its files",
      )),
    }
  }
}

struct Inner {
  world: Arc<World>,
  pid: Pid,
  state: Mutex<State>,
  pending: Mutex<Pending>,
  driver: Mutex<Option<Weak<()>>>,
  cut: Arc<Cut>,
  /// The [`Owner`] the handles on this process share, while any is held.
  owner: Mutex<Weak<Owner>>,
}

/// A whole sandbox: its mounts, policy, process table and durable state.
/// Cloning it gives another handle on the same sandbox.
///
/// Its root process (pid 1) exists from [`Builder::build`]; [`Sandbox::root`]
/// returns it, to run an engine against.
#[derive(Clone)]
pub struct Sandbox {
  root: Process,
  /// The host's own context, pid 0, for [`Sandbox::request`].
  host: Process,
}

/// Identifies a sandbox root without retaining its state.
#[derive(Clone, Debug)]
pub struct SandboxId(Weak<Inner>);

impl PartialEq for SandboxId {
  fn eq(&self, other: &Self) -> bool {
    self.0.ptr_eq(&other.0)
  }
}

impl Eq for SandboxId {}

impl fmt::Debug for Sandbox {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Sandbox")
      .field("vfs", &self.root.inner.world.vfs)
      .finish_non_exhaustive()
  }
}

/// One process in a sandbox: its pid, descriptors, working directory and
/// calls in flight. Engines run against it: it is the [`Kernel`]. Cloning it
/// gives another handle on the same process.
#[derive(Clone)]
pub struct Process {
  inner: Arc<Inner>,
  /// Shared by every handle on the process that the host or an engine
  /// holds; see [`Owner`]. The sandbox's own short-lived handles have none.
  _owner: Option<Arc<Owner>>,
}

/// What the handles on one process share. A call in flight holds the
/// process, which holds the call, so neither would ever be freed. Once the
/// last handle goes, nothing can take those calls' replies, so dropping it
/// drops them, and the process, and the sandbox once nothing else holds it,
/// can go.
struct Owner(Weak<Inner>);

impl Drop for Owner {
  fn drop(&mut self) {
    if let Some(inner) = self.0.upgrade() {
      let futures = lock(&inner.pending).drain();
      drop(futures);
    }
  }
}

impl Process {
  /// A handle on `inner` for the host or an engine, which shares the
  /// process's [`Owner`] with the others.
  fn owned(inner: Arc<Inner>) -> Self {
    let owner = {
      let mut slot = lock(&inner.owner);
      slot.upgrade().unwrap_or_else(|| {
        let owner = Arc::new(Owner(Arc::downgrade(&inner)));
        *slot = Arc::downgrade(&owner);
        owner
      })
    };
    Self {
      inner,
      _owner: Some(owner),
    }
  }

  /// A handle on `inner` for the sandbox's own use inside a call, which
  /// doesn't keep the process's calls alive.
  fn unowned(inner: Arc<Inner>) -> Self {
    Self {
      inner,
      _owner: None,
    }
  }
}

impl fmt::Debug for Process {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Process")
      .field("pid", &self.inner.pid)
      .finish_non_exhaustive()
  }
}

/// Assembles a [`Sandbox`]: [`Sandbox::builder`] starts one, the methods add
/// what it needs, and [`build`](Self::build) makes it.
///
/// With nothing added a sandbox has an empty in-memory root, no network, no
/// host, no launcher and no policy, an in-memory manifest log named
/// `default`, the system clock and entropy, a working directory of `/` and a
/// umask of `0o022`.
pub struct Builder {
  writeback: Option<WritebackPolicy>,
  writeback_ticks: Option<WritebackTicks>,
  recover_filesystem: bool,
  root: Arc<dyn Txn>,
  mounts: Vec<(String, Arc<dyn Txn>)>,
  mount_identities: BTreeMap<String, String>,
  network: Option<Arc<dyn Network>>,
  host: Option<Arc<dyn Host>>,
  manifests: Option<Arc<dyn Manifests>>,
  image_store: Option<Arc<dyn Objects>>,
  policies: Vec<Arc<dyn Policy>>,
  args: Vec<String>,
  environ: Vec<(String, String)>,
  cwd: String,
  clock: ClockFn,
  virtual_time: Option<ManualClock>,
  entropy: Entropy,
  launcher: Option<Arc<dyn Launcher>>,
  libraries: BTreeMap<String, Library>,
  wasm: GuestWasm,
  contained: bool,
  limits: Limits,
}

/// Which Wasm images a process may exec: those the host provided, or any.
#[derive(Debug, Clone)]
enum GuestWasm {
  /// Only an image whose digest ([`pocket_vfs::object_id`]) is in the set.
  Provided(Arc<BTreeSet<String>>),
  Any,
}

impl fmt::Debug for Builder {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Builder")
      .field(
        "mounts",
        &self.mounts.iter().map(|(path, _)| path).collect::<Vec<_>>(),
      )
      .field("cwd", &self.cwd)
      .finish_non_exhaustive()
  }
}

/// Checks every mount out at `manifest`'s version. A mount the manifest
/// records without a version (one with nothing committed yet) checks out
/// `None`, which empties a versioned one. A transient mount that the manifest
/// leaves out starts empty too.
async fn check_out(vfs: &Vfs, manifest: &Manifest) -> SysResult<()> {
  manifest.validate_format()?;
  vfs.validate_recovery(&manifest.mounts)?;
  for (path, txn) in vfs.mounted() {
    match manifest.mounts.iter().find(|mount| mount.path == path) {
      Some(mount) => txn.checkout(mount.version.as_ref()).await?,
      None if txn.caps().is_transient() => txn.checkout(None).await?,
      None => {}
    }
  }
  Ok(())
}

/// The root process's held calls in `head`. Other processes don't survive a
/// restore, so their held calls stay in the manifest only as a record.
fn held_calls(head: Option<&Manifest>) -> Vec<HeldCall> {
  head
    .map(|head| {
      head
        .held
        .iter()
        .filter(|held| held.pid == ROOT_PID)
        .cloned()
        .collect()
    })
    .unwrap_or_default()
}

fn duration_between(now: Timestamp, then: Timestamp) -> Duration {
  let nanos = then.as_nanos().saturating_sub(now.as_nanos());
  Duration::from_nanos(u64::try_from(nanos).unwrap_or(u64::MAX))
}

impl Sandbox {
  /// Identifies this sandbox and its clones.
  pub fn identity(&self) -> SandboxId {
    SandboxId(Arc::downgrade(&self.root.inner))
  }

  /// Starts a [`Builder`] for a sandbox.
  pub fn builder() -> Builder {
    Builder {
      writeback: None,
      writeback_ticks: None,
      recover_filesystem: true,
      root: Arc::new(Memory::new()),
      mounts: Vec::new(),
      mount_identities: BTreeMap::new(),
      network: None,
      host: None,
      manifests: None,
      image_store: None,
      policies: Vec::new(),
      args: Vec::new(),
      environ: Vec::new(),
      cwd: "/".to_owned(),
      clock: system_clock(),
      virtual_time: None,
      entropy: Entropy::System,
      launcher: None,
      libraries: BTreeMap::new(),
      wasm: GuestWasm::Provided(Arc::default()),
      contained: false,
      limits: Limits::default(),
    }
  }

  /// The root process, pid 1, which exists for the sandbox's whole life.
  pub fn root(&self) -> Process {
    self.root.clone()
  }

  /// The sandbox's mounts as one tree.
  pub fn vfs(&self) -> &Vfs {
    self.root.vfs()
  }

  /// Approximate resident bytes in mounts, the `Immediate` effects no
  /// generation has taken in yet and the outbox.
  pub fn resident(&self) -> u64 {
    let effects = {
      let common = self.root.inner.common();
      (common.effect_bytes() as u64).saturating_add(common.outbox_bytes() as u64)
    };
    self
      .distinct_mounts()
      .fold(effects, |bytes, txn| bytes.saturating_add(txn.resident()))
  }

  /// Drops what the sandbox's mounts keep in memory and can load again
  /// ([`Txn::trim`]), and returns about how many bytes that freed.
  pub fn trim(&self) -> u64 {
    self.distinct_mounts().map(|txn| txn.trim()).sum()
  }

  fn distinct_mounts(&self) -> impl Iterator<Item = Arc<dyn Txn>> {
    let mut seen = BTreeSet::new();
    self
      .vfs()
      .mounted()
      .into_iter()
      .map(|(_, txn)| txn)
      .filter(move |txn| seen.insert(Arc::as_ptr(txn).cast::<()>() as usize))
  }

  /// Runs `request` on the host's behalf. The host is its own context, pid
  /// 0: it has its own descriptors (0, 1 and 2 on the sandbox's terminal) and
  /// working directory, starting at `/`, so its opens and `chdir`s don't touch
  /// any process. It skips [`Policy`], and the children it spawns are its own
  /// to wait for.
  pub fn request(&self, request: Request) -> SysResult<Reply> {
    self.host.request(request)
  }

  /// The store for this sandbox's persistent engine images.
  pub fn image_store(&self) -> Option<Arc<dyn Objects>> {
    self.root.inner.world.image_store.clone()
  }

  /// The manifest log the sandbox commits to.
  pub fn manifests(&self) -> Arc<dyn Manifests> {
    self.root.manifests()
  }

  /// The latest generation in the log, or `None` if nothing has been
  /// committed.
  pub fn head(&self) -> SysResult<Option<Manifest>> {
    self.root.head()
  }

  /// Commits the files, outbox and held calls of the whole sandbox. It can
  /// run while processes are working: each mount is captured as it stands at
  /// that moment, as a filesystem snapshot under a running program would be.
  /// What a process writes after that moment isn't in this commit, but it
  /// isn't lost: it stays in the working tree and goes into the next one.
  /// If this commit rebased onto another sandbox's, those writes are checked
  /// against what that sandbox changed: if nothing conflicts, the working
  /// tree moves onto the new generation with them on top; if something does,
  /// it keeps what it staged as its base under them, and the next commit
  /// reports the conflict.
  /// Post-link errors retain generation identity and required recovery.
  pub fn commit(&self) -> SysResult<Manifest> {
    self.root.commit()
  }

  /// Commits what [`commit`](Self::commit) does plus each running process's
  /// engine image and kernel state ([`KernelState`](crate::KernelState)), so
  /// execution can resume from it. Every running process
  /// must be quiet, with no calls in flight, and `images` must name exactly
  /// them; for now that means the root alone, so it refuses with `EBUSY`
  /// while any other process is running.
  pub fn checkpoint(&self, images: Vec<ProcessImage>) -> SysResult<Manifest> {
    self.capture()?.checkpoint(images)
  }

  /// Rolls every mount back to its last commit, and the held calls with
  /// them. This changes files under every process, so it refuses with
  /// `EBUSY` while any other is running, and while the root has calls in
  /// flight, since a held call that comes back mustn't meet a running call
  /// with its id.
  pub fn abort(&self) -> SysResult<()> {
    self.root.abort()
  }

  /// Puts the root process back as the head checkpoint saved it, before an
  /// engine is restored from the checkpoint's image: its descriptors and the
  /// open files and pipes behind them, files deleted while open, working
  /// directory, umask, arguments, environment and exit status
  /// ([`KernelState`](crate::KernelState)). The sandbox should be freshly
  /// built on the checkpoint's manifests, which checks out its files.
  ///
  /// Does nothing if the head isn't a checkpoint, or is one from before
  /// kernel state was saved: the root stays the fresh process the builder
  /// made. Refuses a kernel state version this build doesn't know with
  /// `ENOSYS`, and `EBUSY` while any other process is running.
  pub fn restore_process(&self) -> SysResult<()> {
    let Some(checkpoint) = self.head()? else {
      return Ok(());
    };
    if checkpoint.kernel.is_none() {
      return Ok(());
    }
    if !lock(&self.root.inner.world.filesystem_recovered).is_empty() {
      return Err(SysError::new(
        Errno::Estale,
        "the filesystem recovered newer uncommitted files; use recover_filesystem(false) to restore the committed checkpoint",
      ));
    }
    self.restore_checkpoint(&checkpoint)
  }

  /// Restores one selected checkpoint's files and kernel state together.
  pub fn restore_checkpoint(&self, checkpoint: &Manifest) -> SysResult<()> {
    if checkpoint.image(ROOT_PID).is_none() {
      return Err(SysError::invalid(
        "the selected generation has no root process image",
      ));
    }
    let _capture = self.capture()?;
    if let Some(kernel) = &checkpoint.kernel {
      self.root.inner.validate_kernel(kernel)?;
    }
    self.root.checkout_captured(checkpoint)?;
    if let Some(kernel) = &checkpoint.kernel {
      block_on(self.root.inner.restore_kernel(kernel))?;
    }
    Ok(())
  }

  /// Replaces the files and held calls with `manifest`'s, discarding
  /// uncommitted changes and the outbox as [`abort`](Self::abort) does. The
  /// manifest needn't be the head: restoring an older checkpoint or promoting
  /// a fork moves the head first and then checks it out here. Refuses with
  /// `EBUSY` while any other process is running or calls are in flight.
  pub fn checkout(&self, manifest: &Manifest) -> SysResult<()> {
    self.root.checkout(manifest)
  }

  /// Makes `manifest`, which the host built, the generation after
  /// `previous`, as restoring an older generation does. Its `effects` are
  /// replaced with [`unrecorded`](Self::unrecorded) ones, since those were
  /// admitted before it. Fails with `ESTALE` if the head isn't `previous`.
  /// Nothing is checked out: see [`checkout`](Self::checkout).
  pub fn append_generation(
    &self,
    previous: Option<u64>,
    manifest: Manifest,
  ) -> SysResult<Manifest> {
    let _admission = self.root.inner.world.capture.admit()?;
    block_on(self.root.inner.append_generation(previous, manifest))
  }

  /// The `Immediate` effects admitted since the last generation took them in,
  /// oldest first: what the next commit will record. An abort doesn't clear
  /// them, because it can't take them back. These are the only effects the
  /// sandbox keeps: once a generation takes them in, they're in its
  /// [`Manifest::effects`](crate::Manifest::effects) and the sandbox lets
  /// them go.
  pub fn unrecorded(&self) -> Vec<EffectRecord> {
    self.root.inner.common().effects.clone()
  }

  /// The id of the draft this sandbox last took ([`draft`](Self::draft)) or
  /// swapped in ([`swap_in`](Self::swap_in)), if any. Its effects are among [`unrecorded`](Self::unrecorded)
  /// until a generation takes them in, so a generation the host makes that
  /// supersedes that draft must not take them in from the slot too: pass
  /// this as the `own` draft of
  /// [`Manifests::swap_superseding`](crate::Manifests::swap_superseding) or
  /// [`MemoryManifests::promote_over`](crate::MemoryManifests::promote_over).
  pub fn own_draft(&self) -> Option<String> {
    self.root.inner.own_draft()
  }

  /// A process that hasn't finished.
  pub fn process(&self, pid: Pid) -> Option<Process> {
    self.root.inner.world.process(pid)
  }

  /// Every process's calls held for approval, in pid order.
  pub fn held(&self) -> Vec<HeldCall> {
    self.root.inner.world.held()
  }

  /// Every process's calls in flight, held ones included, in pid order and
  /// then by call id: from the moment a process submits a call until its
  /// reply is delivered.
  pub fn in_flight(&self) -> Vec<CallRecord> {
    self
      .root
      .inner
      .world
      .live()
      .iter()
      .flat_map(Process::in_flight)
      .collect()
  }

  /// The timers of the processes whose engines are idle waiting for one.
  pub fn timers(&self) -> Vec<Timer> {
    self
      .root
      .inner
      .world
      .live()
      .iter()
      .filter_map(Process::timer)
      .collect()
  }

  /// Whether every call in flight could be issued again on swap-in, or the
  /// first that couldn't. See [`CallRecord::reissuable`].
  pub fn reissuable(&self) -> SysResult<()> {
    match self.in_flight().into_iter().find(|call| !call.reissuable()) {
      None => Ok(()),
      Some(call) => Err(SysError::new(
        Errno::Ebusy,
        format!(
          "process {}'s {} (call {}) can't be issued again: {}",
          call.pid,
          call.name,
          call.call,
          match call.effect {
            Some(effect) => format!("it was admitted as {effect:?}"),
            None => "the sandbox keeps no record of what it does".to_owned(),
          }
        ),
      )),
    }
  }

  /// Approves `held`, a call from [`held`](Self::held) or
  /// [`Run::Held`], which then runs exactly as it was held.
  ///
  /// Fails with `ESRCH` if its process has finished, `EINVAL` if nothing is
  /// held under its id, and `ESTALE` if what is held there now isn't
  /// `held`: the guest canceled the call it made and submitted another
  /// under the same id, which the host hasn't reviewed.
  pub fn release(&self, held: &HeldCall) -> SysResult<()> {
    self.held_by(held.pid)?.release(held)
  }

  /// Refuses `held`, which then fails with `error`. It fails as
  /// [`release`](Self::release) does.
  pub fn reject(&self, held: &HeldCall, error: SysError) -> SysResult<()> {
    self.held_by(held.pid)?.reject(held, error)
  }

  fn held_by(&self, pid: Pid) -> SysResult<Process> {
    self
      .process(pid)
      .ok_or_else(|| SysError::new(Errno::Esrch, format!("process {pid} has finished")))
  }

  /// Delivers the outbox entries that commits have made durable and no
  /// delivery has completed, oldest first, and returns what became of each.
  ///
  /// A staged fetch is made through the [`Network`], with an
  /// `idempotency-key` header added. Any status below 400 delivers it. A
  /// status that says the request itself is wrong, such as 400, 404 or 422,
  /// refuses it for good; a 401, 403, 408, 409, 425, 429 or 5xx, or no
  /// response at all, leaves it to be tried again. Any other entry goes to
  /// [`Host::publish`]. With no network or host to take it, the entry's
  /// delivery fails as unsupported. Every attempt at an entry carries the
  /// same key, which no other machine's entries share:
  /// `<context>:<incarnation>:<generation>:<sequence>` (see
  /// [`Manifests::incarnation`](crate::Manifests::incarnation)), or the
  /// entry's own [`key`](crate::OutboxEntry::key) if a promotion brought it.
  ///
  /// An entry that was delivered or refused for good is marked in the
  /// manifest log and not offered again; one that failed otherwise stays,
  /// and the next call tries it again. So a failure shows only in a
  /// [`Delivery`]'s `result`: this returns an error itself only if the log
  /// can't be read or written.
  ///
  /// It doesn't deliver entries still in [`outbox`](Self::outbox), which no
  /// commit has made durable, and it works while processes are running. A
  /// contained sandbox refuses with `EACCES`: promoting it publishes its
  /// outbox, and discarding it drops it.
  pub fn deliver(&self) -> SysResult<Vec<Delivery>> {
    self.root.deliver()
  }

  /// Whether the sandbox has admitted an effect that
  /// [interrupts](pocket_abi::Effect::interrupts): a non-idempotent
  /// `Immediate` one, which can't be undone and can't be repeated safely.
  /// After such an effect, abandoning the sandbox and running it again from
  /// an earlier generation could repeat it. Neither a commit nor an abort
  /// clears it.
  pub fn interrupted(&self) -> bool {
    self.root.interrupted()
  }

  /// The staged fetches and tool calls that no commit has made durable yet,
  /// oldest first. A commit moves them into a generation's outbox and an
  /// [`abort`](Self::abort) discards them.
  pub fn outbox(&self) -> Vec<OutboxEntry> {
    self.root.outbox()
  }

  /// What any process wrote to the sandbox's standard output and the host
  /// hasn't taken: all of it, up to [`Limits::stdio_bytes`], the most recent
  /// bytes if it wrote more. Each call returns it again, plus anything new.
  pub fn stdout(&self) -> Vec<u8> {
    self.root.stdout()
  }

  /// What any process wrote to the sandbox's standard error and the host
  /// hasn't taken; see [`stdout`](Self::stdout).
  pub fn stderr(&self) -> Vec<u8> {
    self.root.stderr()
  }

  /// Like [`stdout`](Self::stdout), but empties the buffer, so the next
  /// call returns only what was written since. A host that follows a
  /// long-running sandbox's output takes it this way, rather than copying
  /// all of it each time.
  pub fn take_stdout(&self) -> Vec<u8> {
    self.root.take_stdout()
  }

  /// Like [`stderr`](Self::stderr), but empties the buffer; see
  /// [`take_stdout`](Self::take_stdout).
  pub fn take_stderr(&self) -> Vec<u8> {
    self.root.take_stderr()
  }

  /// Lets processes exec Wasm that `wasm` is a copy of, as
  /// [`Builder::trust_wasm`] does, for a program the host puts in the files
  /// after the sandbox is built. The trust is recorded in every generation
  /// committed from here on, and a sandbox built on this log later trusts it
  /// too, without being told again. A sandbox that allows any Wasm
  /// ([`Builder::allow_guest_wasm`]) records it all the same.
  pub fn trust_wasm(&self, wasm: &[u8]) {
    let world = Arc::clone(&self.root.inner.world);
    let digest = pocket_vfs::object_id(wasm);
    self.root.inner.world.capture.mutate(move || {
      lock(&world.granted).insert(digest);
    });
  }

  /// The time on the sandbox's realtime clock.
  pub fn now(&self) -> Timestamp {
    self.root.now()
  }
}

impl Process {
  /// The process's id: 1 for the root, 0 for the host's context.
  pub fn pid(&self) -> Pid {
    self.inner.pid
  }

  pub fn context(&self) -> String {
    self.manifests().context()
  }

  pub(crate) fn finish(&self, code: i32, signal: Option<Signal>) {
    let inner = Arc::clone(&self.inner);
    self
      .inner
      .world
      .capture
      .mutate_admitted(move |admission| inner.finish(code, signal, admission));
  }

  /// Cuts the process off from the outside, as a kill begins: see [`Cutoff`]
  /// for what each level stops. A cutoff never lessens, so a lower level than
  /// the one already set does nothing.
  pub fn cut(&self, cutoff: Cutoff) {
    let inner = Arc::clone(&self.inner);
    self.inner.world.capture.mutate(move || inner.cut(cutoff));
  }

  /// How far the process has been cut off, if at all.
  pub fn cutoff(&self) -> Option<Cutoff> {
    self.inner.cut.cutoff()
  }

  pub(crate) fn vfs(&self) -> &Vfs {
    &self.inner.world.vfs
  }

  /// Runs `request` as this process and waits for the reply. Unlike a call
  /// through [`Kernel`], it skips [`Policy`], and it can wait for a pipe or a
  /// child, so it blocks the thread until then.
  pub fn request(&self, request: Request) -> SysResult<Reply> {
    let _admission = self.inner.world.capture.admit()?;
    self.serve(request)
  }

  /// Runs `request` for a tool call's [`Caller`](crate::Caller), as
  /// [`request`](Self::request) does, if the agent is
  /// [still here](Self::still_here). It checks once the request is let in,
  /// and no capture starts while a request is in, so the request either
  /// runs wholly before a draft, which then holds what it did, or fails.
  pub(crate) fn request_for_call(&self, request: Request) -> SysResult<Reply> {
    let _admission = self.inner.world.capture.admit()?;
    self.still_here()?;
    self.serve(request)
  }

  fn serve(&self, request: Request) -> SysResult<Reply> {
    if let Some(error) = self.inner.refused(&request) {
      return Err(error);
    }
    block_on(self.inner.guarded(request, None))
  }

  pub(crate) fn manifests(&self) -> Arc<dyn Manifests> {
    Arc::clone(&self.inner.world.manifests)
  }

  pub(crate) fn head(&self) -> SysResult<Option<Manifest>> {
    self.inner.world.manifests.head().wait()
  }

  /// Commits the files, outbox and held calls of the whole sandbox, as
  /// [`Sandbox::commit`] does. It doesn't refuse while other processes are
  /// running, and it records no engine image: that's what
  /// [`checkpoint`](Self::checkpoint) is for.
  pub(crate) fn commit(&self) -> SysResult<Manifest> {
    let _admission = self.inner.world.capture.admit()?;
    block_on(self.inner.commit(Vec::new()))
  }

  pub(crate) fn checkpoint(&self, images: Vec<ProcessImage>) -> SysResult<Manifest> {
    self.alone("checkpoint")?;
    if self.outstanding() > 0 {
      return Err(SysError::new(
        Errno::Ebusy,
        format!("{} calls are still in flight", self.outstanding()),
      ));
    }
    self.inner.unlocked()?;
    let pids: Vec<Pid> = images.iter().map(|image| image.pid).collect();
    if pids != [self.inner.pid] {
      return Err(SysError::invalid(format!(
        "a checkpoint needs one image for each running process, {:?}, not {pids:?}",
        [self.inner.pid]
      )));
    }
    block_on(self.inner.commit(images))
  }

  pub(crate) fn checkout(&self, manifest: &Manifest) -> SysResult<()> {
    let _capture = self.freeze_after_thaw("check out")?;
    self.checkout_captured(manifest)
  }

  pub(super) fn checkout_captured(&self, manifest: &Manifest) -> SysResult<()> {
    self.alone("check out")?;
    if self.outstanding() > 0 {
      return Err(SysError::new(
        Errno::Ebusy,
        format!("{} calls are still in flight", self.outstanding()),
      ));
    }
    self.inner.unlocked()?;
    self
      .inner
      .world
      .manifests
      .based_on(manifest.generation)
      .wait()?;
    block_on(check_out(&self.inner.world.vfs, manifest))?;
    lock(&self.inner.world.filesystem_recovered).clear();
    self.inner.common().committed.clear();
    // The trees are checked out already, so a failure to forget what they
    // staged only keeps it longer.
    let _ = self.inner.world.manifests.unstaged().wait();
    self.inner.common().clear_outbox();
    self.inner.world.manifests.clear_filesystem_draft().wait()?;
    self.inner.world.dirty_bytes.store(0, Ordering::Release);
    lock(&self.inner.pending).hold(self.inner.pid, held_calls(Some(manifest)));
    Ok(())
  }

  /// Rolls every mount back to its last commit. This changes files under
  /// every process, so it refuses with `EBUSY` while any other is running.
  /// The working trees go back to the generation they were based on, so
  /// their base doesn't change, and whatever they staged is thrown away.
  pub(crate) fn abort(&self) -> SysResult<()> {
    let _capture = self.freeze_after_thaw("abort")?;
    self.alone("abort")?;
    // The held calls come back from the last commit, and one of them mustn't
    // meet a running call that reuses its id.
    if self.outstanding() > 0 {
      return Err(SysError::new(
        Errno::Ebusy,
        format!("{} calls are still in flight", self.outstanding()),
      ));
    }
    // A mount the last commit left on what it staged goes back to what that
    // commit recorded instead, a generation's version, like the rest.
    let committed = self.inner.common().committed.clone();
    for (path, txn) in self.inner.world.vfs.mounted() {
      let version = committed.get(&path).cloned().or_else(|| txn.base());
      txn.checkout(version.as_ref()).wait()?;
    }
    self.inner.common().committed.clear();
    // What a failed commit staged is gone from the working trees. Failing to
    // forget it only keeps it longer.
    let _ = self.inner.world.manifests.unstaged().wait();
    self.inner.common().clear_outbox();
    self.inner.world.manifests.clear_filesystem_draft().wait()?;
    self.inner.world.dirty_bytes.store(0, Ordering::Release);
    lock(&self.inner.world.filesystem_recovered).clear();
    let head = self.head()?;
    lock(&self.inner.pending).hold(self.inner.pid, held_calls(head.as_ref()));
    Ok(())
  }

  /// This process's calls held for approval.
  pub fn held(&self) -> Vec<HeldCall> {
    self.inner.held()
  }

  pub(crate) fn release(&self, held: &HeldCall) -> SysResult<()> {
    let _admission = self.inner.world.capture.admit()?;
    let slot = self.reviewed(held)?;
    let (request, charge) = self.unhold(slot)?;
    match self.dispatch(slot, held.call, request, charge) {
      Some(result) => self.complete(slot, held.call, result),
      None => self.nudge(),
    }
    Ok(())
  }

  /// Wakes whoever last polled for completions, so they poll again.
  fn nudge(&self) {
    let (waker, blocker) = {
      let pending = lock(&self.inner.pending);
      (pending.waker.clone(), pending.blocker.clone())
    };
    for waker in waker.into_iter().chain(blocker) {
      waker.wake();
    }
  }

  pub(crate) fn reject(&self, held: &HeldCall, error: SysError) -> SysResult<()> {
    let _admission = self.inner.world.capture.admit()?;
    let slot = self.reviewed(held)?;
    self.unhold(slot)?;
    self.complete(slot, held.call, Err(error));
    Ok(())
  }

  /// The slot of the held call `reviewed` is the record of, which the host
  /// decided on, found by its ticket and only if it's still exactly what's
  /// held. The engine's id for the call doesn't find it: the engine can
  /// cancel a held call and hold another under the same id.
  fn reviewed(&self, reviewed: &HeldCall) -> SysResult<Slot> {
    let pending = lock(&self.inner.pending);
    let call = reviewed.call;
    if let Some((&slot, _)) = pending.held.iter().find(|(_, held)| *held == reviewed) {
      return Ok(slot);
    }
    if pending.held.values().any(|held| held.call == call) {
      return Err(SysError::new(
        Errno::Estale,
        format!(
          "call {call} is no longer the held call that was reviewed: it was \
           canceled, and another request is held under its id"
        ),
      ));
    }
    Err(SysError::invalid(format!("call {call} is not held")))
  }

  /// Takes the call in `slot` out of the held calls.
  fn unhold(&self, slot: Slot) -> SysResult<(Request, Charge)> {
    let mut pending = lock(&self.inner.pending);
    let held = pending
      .held
      .remove(&slot)
      .ok_or_else(|| SysError::invalid("the call is not held"))?;
    let charge = pending.holding.remove(&slot).unwrap_or_default();
    if let Some(record) = pending.calls.get_mut(&slot) {
      record.held = false;
    }
    Ok((held.request, charge))
  }

  /// Answers the call in `slot`, which the engine knows by `call`, with
  /// `result`. While the call has a record, the reply is kept in
  /// [`Pending::answered`] too until the engine takes it, so a draft taken
  /// before then carries it rather than issuing the call again.
  fn complete(&self, slot: Slot, call: CallId, result: SysResult<Reply>) {
    {
      let mut pending = lock(&self.inner.pending);
      if pending.calls.contains_key(&slot) {
        pending.answered.insert(slot, result.clone());
      }
      let completion = Completion { id: call, result };
      pending
        .futures
        .push(ready(Finished { slot, completion }).boxed());
    }
    self.nudge();
  }

  fn verdict(&self, request: &Request) -> Verdict {
    self
      .inner
      .world
      .policies
      .iter()
      .map(|policy| policy.check(request))
      .find(|verdict| *verdict != Verdict::Allow)
      .unwrap_or(Verdict::Allow)
  }

  pub(crate) fn deliver(&self) -> SysResult<Vec<Delivery>> {
    block_on(self.inner.deliver())
  }

  pub(crate) fn interrupted(&self) -> bool {
    self.inner.common().interrupted
  }

  pub(crate) fn outbox(&self) -> Vec<OutboxEntry> {
    self.inner.common().outbox.clone()
  }

  pub(crate) fn stdout(&self) -> Vec<u8> {
    self.output(&self.inner.world.terminal.stdout, false)
  }

  pub(crate) fn stderr(&self) -> Vec<u8> {
    self.output(&self.inner.world.terminal.stderr, false)
  }

  pub(crate) fn take_stdout(&self) -> Vec<u8> {
    self.output(&self.inner.world.terminal.stdout, true)
  }

  pub(crate) fn take_stderr(&self) -> Vec<u8> {
    self.output(&self.inner.world.terminal.stderr, true)
  }

  fn output(&self, end: &End, take: bool) -> Vec<u8> {
    let Some(_admission) = self.inner.world.capture.observe() else {
      return end.kept(take);
    };
    if take {
      end.take_drained()
    } else {
      end.drained()
    }
  }

  /// The time on the sandbox's realtime clock.
  pub fn now(&self) -> Timestamp {
    self.inner.world.clock.now(Clock::Realtime)
  }

  fn freeze(&self, what: &str) -> SysResult<capture::Frozen> {
    self.alone(what)?;
    self.inner.world.capture.freeze()
  }

  fn freeze_after_thaw(&self, what: &str) -> SysResult<capture::Frozen> {
    self.alone(what)?;
    self.inner.world.capture.freeze_after_thaw()
  }

  fn alone(&self, what: &str) -> SysResult<()> {
    let others = lock(&self.inner.world.table).others_running(self.inner.pid);
    if others.is_empty() {
      return Ok(());
    }
    Err(SysError::new(
      Errno::Ebusy,
      format!("can't {what} while processes {others:?} are still running"),
    ))
  }

  /// How many of this process's calls are running, not yet answered. Calls
  /// held for approval aren't counted.
  pub fn outstanding(&self) -> usize {
    let pending = lock(&self.inner.pending);
    pending.futures.len() + pending.taken
  }

  /// Cancels ended-program calls and closes its locking descriptors.
  pub fn abandon(&self) {
    let _ = self.take_root_exit();
    let mut pending = lock(&self.inner.pending);
    let futures = pending.drain();
    pending.held.clear();
    pending.holding.clear();
    pending.calls.clear();
    pending.ids.clear();
    drop(pending);
    drop(futures);
    self
      .inner
      .state()
      .fds
      .retain(|_, file| lock(file).locks.is_none());
  }

  /// Notes that this process's engine is idle until `wake_at`, when its
  /// next timer is due, or with `None`, that it has no timer to wait for.
  /// Whatever drives the engine calls this each time the engine stops, so
  /// a draft knows when to wake the agent. It changes nothing else.
  pub fn idle(&self, wake_at: Option<Timestamp>) {
    let inner = Arc::clone(&self.inner);
    self
      .inner
      .world
      .capture
      .mutate(move || lock(&inner.pending).timer = wake_at);
  }

  /// This process's calls in flight, held ones included, by call id.
  pub fn in_flight(&self) -> Vec<CallRecord> {
    lock(&self.inner.pending).calls.values().cloned().collect()
  }

  /// This process's first call in flight that a draft can't carry: one that
  /// can't be [drafted](CallRecord::draftable) and has no reply ready for
  /// the draft to carry instead.
  pub(crate) fn undraftable(&self) -> Option<CallRecord> {
    let pending = lock(&self.inner.pending);
    pending
      .calls
      .iter()
      .find(|(slot, record)| !record.draftable() && !pending.answered.contains_key(slot))
      .map(|(_, record)| record.clone())
  }

  /// The replies ready for this process's calls that the engine hasn't
  /// taken yet, for a draft to carry (see [`Pending::answered`]).
  pub(crate) fn answered(&self) -> Vec<SavedReply> {
    let pending = lock(&self.inner.pending);
    pending
      .answered
      .iter()
      .filter_map(|(slot, result)| {
        let record = pending.calls.get(slot)?;
        Some(SavedReply {
          pid: record.pid,
          call: record.call,
          result: result.clone(),
        })
      })
      .collect()
  }

  /// This process's engine's timer, if it's idle waiting for one.
  pub(crate) fn timer(&self) -> Option<Timer> {
    lock(&self.inner.pending).timer.map(|deadline| Timer {
      pid: self.inner.pid,
      deadline,
    })
  }

  /// The completions that are ready now. Whoever drives this process by
  /// [`poll_completions`](Self::poll_completions) is still woken for what
  /// comes later: this polls with that waker rather than a stand-in of its
  /// own.
  pub fn ready(&self) -> Vec<Completion> {
    let waker = lock(&self.inner.pending)
      .waker
      .clone()
      .unwrap_or_else(noop_waker);
    self.poll_ready(&waker)
  }

  /// The completions that are ready now, waking `waker` when more are, and
  /// when the host releases or rejects a held call. A process has one such
  /// waker: this replaces the last.
  pub fn poll_completions(&self, waker: &Waker) -> Vec<Completion> {
    {
      let mut pending = lock(&self.inner.pending);
      if !pending
        .waker
        .as_ref()
        .is_some_and(|last| last.will_wake(waker))
      {
        pending.waker = Some(waker.clone());
      }
    }
    self.poll_ready(waker)
  }

  /// How long to wait until `wake_at` on the realtime clock, or `None` if it
  /// has passed. With virtual time ([`Builder::virtual_time`]) nothing waits:
  /// the clock jumps to `wake_at` and this returns `None`.
  pub fn delay_until(&self, wake_at: Timestamp) -> Option<Duration> {
    if let Some(clock) = self.inner.world.clock.virtual_time() {
      let Some(_admission) = self.inner.world.capture.observe() else {
        return Some(Duration::ZERO);
      };
      clock.advance_to(wake_at);
      return None;
    }
    let now = self.now();
    (wake_at > now).then(|| duration_between(now, wake_at))
  }

  /// Polls the calls in flight, with `waker` for whatever they wait on, and
  /// returns the ones that finished.
  ///
  /// The futures are polled without the `pending` lock, since a poll can do
  /// anything: reach `complete` or `nudge` on this process, or run host code
  /// that panics. What other threads push meanwhile goes into a set of its
  /// own, merged back afterwards.
  fn poll_ready(&self, waker: &Waker) -> Vec<Completion> {
    let _admission = match self
      .inner
      .world
      .capture
      .poll_enter(&Context::from_waker(waker))
    {
      Poll::Ready(Ok(admission)) => admission,
      Poll::Ready(Err(_)) | Poll::Pending => return Vec::new(),
    };
    self.inner.world.terminal.drain();
    let gate = Arc::clone(&lock(&self.inner.pending).poller);
    let _poller = lock(&gate);
    let mut polling = Polling::start(&self.inner.pending);
    let mut context = Context::from_waker(waker);
    let mut ready = Vec::new();
    // One batch holds no more reply data than the process's calls may keep,
    // or one reply if that's larger; the rest wait, still charged, for the
    // next, which the waker asks for.
    let budget = self.inner.world.limits.call_bytes;
    let mut bytes = 0_usize;
    while bytes < budget || ready.is_empty() {
      let Poll::Ready(Some(finished)) = polling.futures().poll_next_unpin(&mut context)
      else {
        break;
      };
      let result = finished.completion.result.as_ref();
      bytes = bytes.saturating_add(result.map_or(0, reply_bytes));
      ready.push(finished);
      if bytes >= budget {
        waker.wake_by_ref();
      }
    }
    polling.finish(&ready);
    if !ready.is_empty() {
      // The engine took replies, so it carries on here after any draft.
      self.inner.world.presence.carry_on();
    }
    ready
      .into_iter()
      .map(|finished| finished.completion)
      .collect()
  }

  /// Waits for completions, until `wake_at` if there's no sooner news, and
  /// returns them. With nothing in flight it doesn't wait for a timer: on a
  /// virtual clock it jumps to `wake_at`, and with none, it returns at once.
  pub fn wait(&self, wake_at: Option<Timestamp>) -> Vec<Completion> {
    if self.inner.world.capture.observe().is_none() {
      return Vec::new();
    }
    let timeout = Cell::new(None);
    let completions = block_on_until(
      poll_fn(|context| {
        let _admission = match self.inner.world.capture.poll_enter(context) {
          Poll::Ready(Ok(admission)) => admission,
          Poll::Ready(Err(_)) => return Poll::Ready(Vec::new()),
          Poll::Pending => return Poll::Pending,
        };
        // The thread's waker goes next to the scheduler's, if there is one,
        // not in its place.
        let waker = {
          let mut pending = lock(&self.inner.pending);
          pending.blocker = Some(context.waker().clone());
          match &pending.waker {
            Some(driver) => Fanout::waker([driver.clone(), context.waker().clone()]),
            None => context.waker().clone(),
          }
        };
        let ready = self.poll_ready(&waker);
        if !ready.is_empty() {
          return Poll::Ready(ready);
        }
        let idle = self.outstanding() == 0;
        match (wake_at, self.inner.world.clock.virtual_time()) {
          (Some(at), Some(clock)) if idle => {
            clock.advance_to(at);
            Poll::Ready(Vec::new())
          }
          (Some(at), _) => {
            let now = self.now();
            if now >= at {
              return Poll::Ready(Vec::new());
            }
            timeout.set(Some(Instant::now() + duration_between(now, at)));
            Poll::Pending
          }
          (None, _) if idle => Poll::Ready(Vec::new()),
          (None, _) => Poll::Pending,
        }
      }),
      || timeout.get(),
    );
    lock(&self.inner.pending).blocker = None;
    completions
  }

  fn take_root_exit(&self) -> Option<i32> {
    if self.pid() == ROOT_PID {
      self.inner.state().exit.take()
    } else {
      None
    }
  }

  /// Finalizes a root outcome and consumes its requested status.
  pub fn finish_exit(&self, exit: Exit) -> Exit {
    match (self.take_root_exit(), exit) {
      (Some(code), Exit::Done(_)) if code != 0 => {
        Exit::Failed(format!("the program exited with status {code}"))
      }
      (_, exit) => exit,
    }
  }

  /// Drives `runner` to the end on the calling thread, serving its requests
  /// as this process and waiting for replies and timers between ticks.
  /// Returns [`Run::Exited`] when it exits, or [`Run::Held`] when it can only
  /// go on once the host settles calls a policy held. It fails if the runner
  /// does.
  pub fn run(&self, runner: &mut dyn Runner) -> Result<Run, Error> {
    let mut completions = Vec::new();
    loop {
      completions = match runner.tick(&completions) {
        Err(error) => {
          let _ = self.take_root_exit();
          return Err(error);
        }
        Ok(Transition::Exited(exit)) => return Ok(Run::Exited(self.finish_exit(exit))),
        Ok(Transition::Idle { wake_at }) => {
          self.idle(wake_at);
          let ready = self.wait(wake_at);
          if ready.is_empty() && wake_at.is_none() && self.outstanding() == 0 {
            let held = self.held();
            if !held.is_empty() {
              return Ok(Run::Held(held));
            }
          }
          ready
        }
      };
    }
  }

  /// Starts `request` in `slot`, as the call the engine knows by `call`,
  /// keeping a record of it until its reply is delivered. The reply comes
  /// back here if it's ready at once, and then whoever takes it decides
  /// what becomes of the record.
  fn dispatch(
    &self,
    slot: Slot,
    call: CallId,
    request: Request,
    charge: Charge,
  ) -> Option<SysResult<Reply>> {
    lock(&self.inner.pending)
      .track(slot, CallRecord::new(self.inner.pid, call, &request, false));
    let mut future = self.inner.guarded(request, Some(slot));
    let waker = noop_waker();
    if let Poll::Ready(result) = future.as_mut().poll(&mut Context::from_waker(&waker)) {
      return Some(result);
    }

    let (handle, registration) = AbortHandle::new_pair();
    let mut pending = lock(&self.inner.pending);
    let task = Abortable::new(future, registration).map(move |outcome| {
      drop(charge);
      let result = outcome.unwrap_or_else(|_| {
        Err(SysError::new(
          Errno::Ecanceled,
          format!("call {call} was canceled"),
        ))
      });
      Finished {
        slot,
        completion: Completion { id: call, result },
      }
    });
    pending.futures.push(task.boxed());
    pending.aborts.insert(slot, handle);
    None
  }

  fn cancel(&self, call: CallId) -> SysResult<Reply> {
    let not_pending = || SysError::invalid(format!("call {call} is not pending"));
    let slot = *lock(&self.inner.pending)
      .ids
      .get(&call)
      .ok_or_else(not_pending)?;
    if self.unhold(slot).is_ok() {
      self.complete(
        slot,
        call,
        Err(SysError::new(
          Errno::Ecanceled,
          format!("held call {call} was canceled"),
        )),
      );
      return Ok(Reply::Unit);
    }
    match lock(&self.inner.pending).aborts.remove(&slot) {
      Some(handle) => {
        handle.abort();
        Ok(Reply::Unit)
      }
      None => Err(not_pending()),
    }
  }
}

impl Kernel for Process {
  fn library(&self, name: &str) -> Option<Library> {
    self.inner.world.libraries.get(name).cloned()
  }

  fn submit(&mut self, call: CallId, request: Request) -> Option<SysResult<Reply>> {
    let _admission = match self.inner.world.capture.enter() {
      Ok(admission) => admission,
      Err(error) => return Some(Err(error)),
    };
    self.inner.world.presence.carry_on();
    if let Request::Cancel { call: target } = request {
      return Some(self.cancel(target));
    }
    let request = match canonical(request) {
      Ok(request) => request,
      Err(error) => return Some(Err(error)),
    };
    if let Some(error) = self.inner.refused(&request) {
      return Some(Err(error));
    }
    let limits = &self.inner.world.limits;
    let charge = match lock(&self.inner.pending).admit(call, &request, limits) {
      Ok(charge) => charge,
      Err(error) => return Some(Err(error)),
    };
    let slot = Slot::new();
    match self.verdict(&request) {
      Verdict::Allow => {
        let reply = self.dispatch(slot, call, request, charge);
        if reply.is_some() {
          // Answered at once, so the engine has the reply already.
          lock(&self.inner.pending).forget(slot, call);
        }
        reply
      }
      Verdict::Deny(error) => Some(Err(error)),
      Verdict::Hold => {
        let mut pending = lock(&self.inner.pending);
        let record = CallRecord::new(self.inner.pid, call, &request, true);
        pending.track(slot, record);
        let ticket = pending.ticket();
        pending.holding.insert(slot, charge);
        pending.held.insert(
          slot,
          HeldCall {
            pid: self.inner.pid,
            call,
            ticket,
            request,
          },
        );
        None
      }
    }
  }

  fn block(&mut self, request: Request) -> SysResult<Reply> {
    self.begin(request).wait()
  }

  fn begin(&mut self, request: Request) -> Blocked {
    let _admission = match self.inner.world.capture.enter() {
      Ok(admission) => admission,
      Err(error) => return Blocked::Ready(Err(error)),
    };
    self.inner.world.presence.carry_on();
    let request = match canonical(request) {
      Ok(request) => request,
      Err(error) => return Blocked::Ready(Err(error)),
    };
    if let Some(error) = self.inner.refused(&request) {
      return Blocked::Ready(Err(error));
    }
    match self.verdict(&request) {
      Verdict::Allow => {}
      Verdict::Deny(error) => return Blocked::Ready(Err(error)),
      Verdict::Hold => {
        return Blocked::Ready(Err(SysError::new(
          Errno::Ebusy,
          format!(
            "{} is held for approval, which needs the asynchronous calling convention",
            request.name()
          ),
        )));
      }
    }
    if let Request::Sleep { until } = request {
      let now = self.inner.world.clock.now(Clock::Monotonic);
      let delay = duration_between(now, until);
      if let Some(clock) = self.inner.world.clock.virtual_time() {
        clock.advance_millis(delay.as_millis().try_into().unwrap_or(u64::MAX));
        return Blocked::Ready(Ok(Reply::Unit));
      }
      let at = Instant::now() + delay;
      let sleep = Box::pin(poll_fn(move |_| {
        if Instant::now() >= at {
          Poll::Ready(Ok(Reply::Unit))
        } else {
          Poll::Pending
        }
      }));
      return Blocked::Waiting(
        Waiting::pending(self.inner.severable("sleep", false, Resume::Keep, sleep))
          .by(at),
      );
    }

    let deadline = match &request {
      Request::Poll {
        deadline: Some(deadline),
        ..
      } => Some(*deadline),
      _ => None,
    };
    let mut future = self.inner.guarded(request, None);
    let waker = noop_waker();
    match future.as_mut().poll(&mut Context::from_waker(&waker)) {
      Poll::Ready(result) => Blocked::Ready(result),
      Poll::Pending => {
        let waiting = Waiting::pending(future);
        Blocked::Waiting(match deadline {
          Some(deadline) => waiting.by(
            Instant::now()
              + duration_between(self.inner.world.clock.now(Clock::Monotonic), deadline),
          ),
          None => waiting,
        })
      }
    }
  }
}

/// `request` in the one form everything after admission sees: Policy, the
/// call's record, a hold the host reviews, the network's classification and
/// the fetch itself. A fetch's method is upper case, and must be an HTTP
/// token; its URL is an absolute http(s) URL as the WHATWG parser writes it
/// back, so tabs and newlines are gone, the scheme and host are lower case
/// and the host is in its ASCII form; its header names are lower case, and
/// no header value holds CR, LF or NUL. Turning the guest's spelling into
/// this once, before anything checks it, means no check can pass on one
/// spelling while what runs uses another.
fn canonical(mut request: Request) -> SysResult<Request> {
  if let Request::Fetch {
    method,
    url,
    headers,
    ..
  } = &mut request
  {
    let parsed = url::Url::parse(url)
      .map_err(|error| SysError::invalid(format!("{url:?} is not a URL: {error}")))?;
    if !matches!(parsed.scheme(), "http" | "https") {
      return Err(SysError::invalid(format!("{url:?} is not an http(s) URL")));
    }
    *url = parsed.into();
    let token = |text: &str| {
      !text.is_empty()
        && text
          .bytes()
          .all(|byte| byte.is_ascii_alphanumeric() || b"!#$%&'*+-.^_`|~".contains(&byte))
    };
    if !token(method) {
      return Err(SysError::invalid(format!(
        "{method:?} is not an HTTP method"
      )));
    }
    method.make_ascii_uppercase();
    for (name, _) in headers.iter_mut() {
      if !token(name) {
        return Err(SysError::invalid(format!(
          "{name:?} is not an HTTP header name"
        )));
      }
      name.make_ascii_lowercase();
    }
    if let Some((name, _)) = headers
      .iter()
      .find(|(_, value)| value.bytes().any(|byte| matches!(byte, b'\r' | b'\n' | 0)))
    {
      return Err(SysError::invalid(format!(
        "the {name} header's value holds CR, LF or NUL"
      )));
    }
  }
  Ok(request)
}

/// About how many bytes of host memory `reply` holds beyond its own size:
/// its data, names and headers. A tool call's JSON comes from the host, so
/// it isn't counted.
fn reply_bytes(reply: &Reply) -> usize {
  let pairs = |pairs: &[(String, String)]| -> usize {
    pairs
      .iter()
      .map(|(name, value)| name.len() + value.len())
      .sum()
  };
  match reply {
    Reply::Bytes(bytes) => bytes.len(),
    Reply::Response { headers, body, .. } => pairs(headers) + body.len(),
    Reply::Head { headers, .. } | Reply::Pairs(headers) => pairs(headers),
    Reply::Entries { entries, next } => {
      entries
        .iter()
        .map(|entry| size_of::<pocket_abi::DirEntry>() + entry.name.len())
        .sum::<usize>()
        + next.as_ref().map_or(0, String::len)
    }
    Reply::Path(path) => path.len(),
    Reply::Strings(strings) => strings.iter().map(String::len).sum(),
    _ => 0,
  }
}

fn unsupported(request: &Request) -> SysError {
  SysError::unsupported(format!(
    "{} (opcode {:#06x})",
    request.name(),
    request.opcode()
  ))
}

impl Inner {
  /// Sets aside `size` bytes of [`Limits::call_bytes`] for the reply to
  /// `call`, before it reads that much, or fails with `EAGAIN` if the
  /// process's calls hold too much already. A request that isn't a
  /// submitted call, which its caller waits for, sets nothing aside.
  fn reserve(&self, call: Option<Slot>, size: usize) -> SysResult<()> {
    match call {
      Some(call) => lock(&self.pending).reserve(call, size),
      None => Ok(()),
    }
  }

  /// Counts the bytes of `call`'s reply, which is ready, in place of what
  /// it set aside, until the reply is taken.
  fn charge_reply(&self, call: Option<Slot>, result: &SysResult<Reply>) {
    if let Some(call) = call {
      let size = result.as_ref().map_or(0, reply_bytes);
      lock(&self.pending).charge(call, size);
    }
  }

  fn refused(&self, request: &Request) -> Option<SysError> {
    // What a request carries can end up in a manifest or a draft, which must
    // read back: see `MAX_NESTING`.
    if request.nesting() > pocket_abi::buffers::MAX_NESTING {
      return Some(SysError::invalid(format!(
        "{} nests JSON more than {} levels deep",
        request.name(),
        pocket_abi::buffers::MAX_NESTING
      )));
    }
    (self.cut.cutoff() == Some(Cutoff::All) && !survives(request))
      .then(|| canceled(request.name()))
  }

  fn severable(
    &self,
    name: &'static str,
    survives: bool,
    resume: Resume,
    future: PendingReply,
  ) -> PendingReply {
    Box::pin(Severable::new(
      Arc::clone(&self.cut),
      name,
      survives,
      resume,
      future,
    ))
  }

  /// Serves `request`, the engine's `call` if it came through
  /// [`Kernel::submit`], so the call's record learns its effect class.
  fn guarded(self: &Arc<Self>, request: Request, call: Option<Slot>) -> PendingReply {
    self.guarded_io(request, call, true)
  }

  fn guarded_io(
    self: &Arc<Self>,
    request: Request,
    call: Option<Slot>,
    wait_for_pipe: bool,
  ) -> PendingReply {
    let resume = match &request {
      Request::Read { fd: STDIN, .. } => Resume::Eof,
      Request::Write {
        fd: STDOUT | STDERR,
        ..
      } => Resume::Broken,
      Request::Poll { .. } => {
        let inner = Arc::clone(self);
        let request = request.clone();
        Resume::Again(Box::new(move || {
          Box::pin(Arc::clone(&inner).handle(request.clone(), call))
        }))
      }
      _ => Resume::Keep,
    };
    let name = request.name();
    let survives = survives(&request);
    let inner = Arc::clone(self);
    let future = Box::pin(async move {
      let _admission = inner.capture_admission(&request)?;
      let bytes = writeback::write_bytes(&inner, &request);
      let result = if wait_for_pipe {
        Arc::clone(&inner).handle(request, call).await
      } else {
        inner.write_fd(request, call, false).await
      };
      if result.is_ok() {
        inner.writeback_after(bytes).await;
      }
      inner.charge_reply(call, &result);
      result
    });
    capture::Polling::wrap(
      &self.world.capture,
      self.severable(name, survives, resume, future),
    )
  }

  fn cut(&self, cutoff: Cutoff) {
    if self.cut.cutoff() >= Some(cutoff) {
      return;
    }
    let files: Vec<_> = {
      let mut state = self.state();
      if state.finished {
        Vec::new()
      } else {
        [STDIN, STDOUT, STDERR]
          .into_iter()
          .filter_map(|fd| {
            state
              .fds
              .get_mut(&fd)
              .map(|file| std::mem::replace(file, severed()))
          })
          .collect()
      }
    };
    drop(files);
    self.cut.raise(cutoff);
  }

  fn state(&self) -> MutexGuard<'_, State> {
    lock(&self.state)
  }

  fn common(&self) -> MutexGuard<'_, Common> {
    lock(&self.world.common)
  }
}

impl Process {
  /// Fails with `ESTALE` once a draft was taken of this process's sandbox,
  /// until the engine carries on here, and for good once the agent was
  /// swapped out: see [`Presence`].
  pub(crate) fn still_here(&self) -> SysResult<()> {
    self.inner.world.presence.check()
  }

  /// A new pid 0 context in this process's sandbox, for a host call.
  pub(crate) fn host_context(&self) -> SysResult<Process> {
    let world = &self.inner.world;
    let top = world.vfs.root();
    world.vfs.fs(top).open(top.node).wait()?;
    let (umask, environ) = {
      let state = self.inner.state();
      (state.umask, state.environ.clone())
    };

    Ok(Process::owned(Arc::new(Inner {
      world: Arc::clone(world),
      pid: HOST,
      state: Mutex::new(State {
        cwd: top,
        umask,
        args: Vec::new(),
        environ,
        fds: BTreeMap::new(),
        exit: None,
        finished: false,
      }),
      pending: Mutex::default(),
      driver: Mutex::default(),
      cut: Arc::default(),
      owner: Mutex::default(),
    })))
  }

  /// Lets go of the cwd's open reference, for a context that won't be used
  /// again.
  pub(crate) fn release_cwd(&self) {
    let cwd = self.inner.state().cwd;
    self.inner.world.vfs.fs(cwd).forget(cwd.node);
  }
}

impl World {
  /// A new process's record of its calls, with a budget of its own inside
  /// the sandbox's.
  fn pending(&self) -> Pending {
    Pending::new(self.budget.child("process", self.limits.call_bytes))
  }

  /// Whether a process may exec `wasm`: the builder allows it, or the host
  /// trusted it since.
  fn allows_wasm(&self, wasm: &[u8]) -> bool {
    match &self.wasm {
      GuestWasm::Any => true,
      GuestWasm::Provided(digests) => {
        let digest = pocket_vfs::object_id(wasm);
        digests.contains(&digest) || lock(&self.granted).contains(&digest)
      }
    }
  }

  /// The digests the host trusted on top of the builder's, in order, for a
  /// manifest to record.
  fn granted_wasm(&self) -> Vec<String> {
    lock(&self.granted).iter().cloned().collect()
  }

  fn process(&self, pid: Pid) -> Option<Process> {
    lock(&self.processes)
      .get(&pid)
      .and_then(Weak::upgrade)
      .map(Process::owned)
  }

  fn held(&self) -> Vec<HeldCall> {
    let processes: Vec<Arc<Inner>> = lock(&self.processes)
      .values()
      .filter_map(Weak::upgrade)
      .collect();
    processes.iter().flat_map(|inner| inner.held()).collect()
  }

  fn live(&self) -> Vec<Process> {
    lock(&self.processes)
      .values()
      .filter_map(Weak::upgrade)
      .map(Process::owned)
      .collect()
  }

  fn register(&self, inner: &Arc<Inner>) {
    lock(&self.processes).insert(inner.pid, Arc::downgrade(inner));
  }
}

impl Inner {
  /// Notes, for a read or write of `fd` submitted as `call`, that it's safe
  /// to issue again if `fd` is a pipe: a pipe read that waits has taken
  /// nothing, and a pipe write that waits has put nothing, since each waits
  /// only until it can move some bytes, and then finishes. A draft can then
  /// be taken while it waits, and a swap-in issues it again once the pipe
  /// is back. The record keeps a copy of `request` for that.
  fn pipe_call(&self, fd: Fd, call: Option<Slot>, request: &Request) {
    if let Some(call) = call
      && matches!(self.target(fd), Ok(Target::Pipe(_)))
      && let Some(record) = lock(&self.pending).calls.get_mut(&call)
    {
      record.effect = Some(pocket_abi::Effect::Pure);
      record.request = Some(request.clone());
    }
  }

  /// Notes that `call` was admitted under `effect`, in its record.
  fn admitted(&self, call: Option<Slot>, effect: pocket_abi::Effect) {
    if let Some(call) = call
      && let Some(record) = lock(&self.pending).calls.get_mut(&call)
    {
      record.effect = Some(effect);
    }
  }

  fn held(&self) -> Vec<HeldCall> {
    lock(&self.pending).held.values().cloned().collect()
  }
}
