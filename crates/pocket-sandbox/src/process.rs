use std::collections::BTreeMap;
use std::fmt;
use std::task::{Context, Poll, Waker};

use pocket_abi::{Errno, ExitStatus, Pid, ROOT_PID, Signal, SysError, SysResult};

use crate::sandbox::Process;
use crate::wait::WaitList;
use pocket_store::{ProcessEntry, ProcessTableState};

/// The exit code of a process that was killed with `SIGKILL`: 128 plus 9.
pub(crate) const KILLED: i32 = 137;

/// What a spawned program is made of.
#[derive(Clone, PartialEq, Eq)]
pub enum Image {
  /// A WebAssembly module's bytes: the file began with the Wasm magic.
  Wasm(Vec<u8>),
  /// A script whose `#!` line names an `interpreter` that isn't a file in the
  /// sandbox, so the launcher has to supply it, such as a JavaScript engine.
  /// `source` is the script's text. An interpreter that is a file in the
  /// sandbox is run through it instead, and the script is its argument.
  Script { interpreter: String, source: String },
}

impl fmt::Debug for Image {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match self {
      Self::Wasm(bytes) => formatter
        .debug_tuple("Wasm")
        .field(&format_args!("{} bytes", bytes.len()))
        .finish(),
      Self::Script { interpreter, .. } => formatter
        .debug_struct("Script")
        .field("interpreter", interpreter)
        .finish_non_exhaustive(),
    }
  }
}

/// The program a [`Launcher`] is asked to run, read from the sandbox's files.
///
/// Spawning finds the program on the child's `PATH` if its name has no `/`,
/// requires it to be a regular file with an execute bit, and reads it. A
/// script can be any such file in the sandbox, including one a process
/// wrote; a Wasm module must be one the host provided, unless the sandbox
/// was built with
/// [`allow_guest_wasm`](crate::Builder::allow_guest_wasm), or the spawn
/// fails with `EACCES`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Executable {
  /// The path it was found at.
  pub path: String,
  pub image: Image,
}

/// Starts the child processes that a `Spawn` request asks for. A sandbox
/// without a launcher can't spawn, and a `Kill` fails as unsupported.
///
/// The sandbox has already made the child's [`Process`], with its
/// descriptors, working directory, arguments and environment, and passes it
/// in the [`Launched`] that goes with the program. The launcher runs the
/// program against that process, as an engine runs against the root, and
/// ends the [`Launched`] with its exit or its kill. A launcher is called
/// from the request that spawned, so it should start the program and return,
/// not run it to the end.
pub trait Launcher: Send + Sync {
  /// Starts `executable` as the child that `launched` describes. The launcher
  /// owns the duty to report how it ends, through [`Launched::exit`] or
  /// [`Launched::kill`].
  fn launch(&self, executable: Executable, launched: Launched) -> SysResult<()>;

  /// Delivers `signal` to the running child `pid`, for a `Kill` request. It
  /// returns once the signal is sent, and the child ends later through its
  /// [`Launched`]. The default fails with `ENOSYS`.
  fn kill(&self, pid: Pid, signal: Signal) -> SysResult<()> {
    let _ = signal;
    Err(SysError::unsupported(format!(
      "killing {pid} with this launcher"
    )))
  }
}

/// The exit code a process that `signal` ended has, as a shell reports it:
/// 128 plus the signal's number.
pub fn signaled(signal: Signal) -> i32 {
  128
    + match signal {
      Signal::Int => 2,
      Signal::Kill => 9,
      Signal::Term => 15,
    }
}

/// A child process a [`Launcher`] has been asked to run, and the duty to
/// report how it ended. Dropping it without reporting kills the child.
#[derive(Debug)]
pub struct Launched {
  process: Process,
  exited: bool,
}

impl Launched {
  pub(crate) fn new(process: Process) -> Self {
    Self {
      process,
      exited: false,
    }
  }

  /// The child's pid.
  pub fn pid(&self) -> Pid {
    self.process.pid()
  }

  /// The child's process, which the program runs against.
  pub fn process(&self) -> &Process {
    &self.process
  }

  /// Reports that the program ended with `code`, unless it had asked to exit
  /// with another one through an `Exit` request, which is the status then.
  /// This closes its descriptors and lets its parent wait for it.
  pub fn exit(mut self, code: i32) {
    self.exited = true;
    self.process.finish(code, None);
  }

  /// Reports that `signal` ended the program: its status carries the signal
  /// and the code [`signaled`] gives.
  pub fn kill(mut self, signal: Signal) {
    self.exited = true;
    self.process.finish(signaled(signal), Some(signal));
  }
}

impl Drop for Launched {
  fn drop(&mut self) {
    if !self.exited {
      self.process.finish(KILLED, Some(Signal::Kill));
    }
  }
}

pub(crate) fn too_many(limit: usize) -> SysError {
  SysError::again(format!(
    "the sandbox already has {limit} processes: wait for children that have exited, \
     or let running ones finish"
  ))
}

#[derive(Default)]
struct Entry {
  parent: Option<Pid>,
  status: Option<ExitStatus>,
  waiters: WaitList,
}

/// The host's own context: it makes requests and can spawn and wait for
/// children, but never runs an engine, so it never counts as running.
pub(crate) const HOST: Pid = 0;

pub(crate) struct Table {
  next: Pid,
  entries: BTreeMap<Pid, Entry>,
}

impl Table {
  /// A table with the host (pid 0) and the root process (pid 1).
  pub(crate) fn root() -> (Self, Pid) {
    let root = ROOT_PID;
    let table = Self {
      next: root + 1,
      entries: BTreeMap::from([(HOST, Entry::default()), (root, Entry::default())]),
    };
    (table, root)
  }

  pub(crate) fn snapshot(&self) -> ProcessTableState {
    ProcessTableState {
      next: self.next,
      entries: self
        .entries
        .iter()
        .map(|(pid, entry)| ProcessEntry {
          pid: *pid,
          parent: entry.parent,
          status: entry.status,
        })
        .collect(),
    }
  }

  pub(crate) fn restore(
    state: &ProcessTableState,
    root: Pid,
    finished: bool,
  ) -> SysResult<Self> {
    if state.next <= root {
      return Err(SysError::invalid(
        "saved process allocation precedes the root",
      ));
    }
    let mut entries = BTreeMap::new();
    for entry in &state.entries {
      if entry.pid >= state.next || entries.contains_key(&entry.pid) {
        return Err(SysError::invalid("invalid or duplicate saved process id"));
      }
      if entry.pid != HOST && entry.pid != root && entry.status.is_none() {
        return Err(SysError::unsupported(
          "a saved child process has no engine image",
        ));
      }
      entries.insert(
        entry.pid,
        Entry {
          parent: entry.parent,
          status: entry.status,
          waiters: WaitList::default(),
        },
      );
    }
    for pid in [HOST, root] {
      if pid == root && finished {
        if entries.contains_key(&pid) {
          return Err(SysError::invalid(
            "a finished root is still in the process table",
          ));
        }
        continue;
      }
      if !entries
        .get(&pid)
        .is_some_and(|entry| entry.parent.is_none() && entry.status.is_none())
      {
        return Err(SysError::invalid(
          "the saved process table has no live host or root",
        ));
      }
    }
    for (pid, entry) in &entries {
      if let Some(parent) = entry.parent {
        if parent == *pid
          || entries
            .get(&parent)
            .is_none_or(|entry| entry.status.is_some())
        {
          return Err(SysError::invalid("invalid saved process parent"));
        }
      } else if *pid != HOST && *pid != root {
        return Err(SysError::invalid("an exited saved child has no parent"));
      }
    }
    Ok(Self {
      next: state.next,
      entries,
    })
  }

  pub(crate) fn replace(&mut self, saved: Self) {
    let next = self.next.max(saved.next);
    *self = Self { next, ..saved };
  }

  /// How many processes the table holds: the root, children that are
  /// running and children whose exit nobody has collected. The host's own
  /// context isn't one.
  fn processes(&self) -> usize {
    self.entries.len().saturating_sub(1)
  }

  /// Whether the table already holds `limit` processes.
  pub(crate) fn full(&self, limit: usize) -> bool {
    self.processes() >= limit
  }

  /// Adds a child of `parent`, unless the table already holds `limit`
  /// processes.
  pub(crate) fn insert(&mut self, parent: Pid, limit: usize) -> SysResult<Pid> {
    if self.full(limit) {
      return Err(too_many(limit));
    }
    let pid = self.next;
    self.next = self
      .next
      .checked_add(1)
      .ok_or_else(|| SysError::again("process ids are exhausted"))?;
    self.entries.insert(
      pid,
      Entry {
        parent: Some(parent),
        ..Entry::default()
      },
    );
    Ok(pid)
  }

  pub(crate) fn running(&self, pid: Pid) -> bool {
    self
      .entries
      .get(&pid)
      .is_some_and(|entry| entry.status.is_none())
  }

  /// The processes other than `pid` that haven't exited.
  pub(crate) fn others_running(&self, pid: Pid) -> Vec<Pid> {
    self
      .entries
      .iter()
      .filter(|(other, entry)| {
        **other != pid && **other != HOST && entry.status.is_none()
      })
      .map(|(other, _)| *other)
      .collect()
  }

  pub(crate) fn remove(&mut self, pid: Pid) {
    self.entries.remove(&pid);
  }

  /// Records that `pid` exited, and returns the waiters to wake: its
  /// parent's, if it had one. The caller wakes them once it has let go of
  /// the table, so a waker never runs under its lock.
  #[must_use]
  pub(crate) fn exited(&mut self, pid: Pid, status: ExitStatus) -> Vec<Waker> {
    self
      .entries
      .retain(|_, entry| entry.parent != Some(pid) || entry.status.is_none());
    for entry in self.entries.values_mut() {
      if entry.parent == Some(pid) {
        entry.parent = None;
      }
    }
    let Some(entry) = self.entries.get_mut(&pid) else {
      return Vec::new();
    };
    let Some(parent) = entry.parent else {
      self.entries.remove(&pid);
      return Vec::new();
    };
    entry.status = Some(status);
    self
      .entries
      .get_mut(&parent)
      .map_or_else(Vec::new, |parent| parent.waiters.take())
  }

  pub(crate) fn reap(
    &mut self,
    parent: Pid,
    pid: Option<Pid>,
    no_hang: bool,
    key: &mut Option<u64>,
    context: &Context<'_>,
  ) -> Poll<SysResult<Option<(Pid, ExitStatus)>>> {
    let children: Vec<(Pid, Option<ExitStatus>)> = self
      .entries
      .iter()
      .filter(|(child, entry)| {
        entry.parent == Some(parent) && pid.is_none_or(|pid| pid == **child)
      })
      .map(|(child, entry)| (*child, entry.status))
      .collect();
    if children.is_empty() {
      return Poll::Ready(Err(SysError::new(
        Errno::Echild,
        match pid {
          Some(pid) => format!("{pid} is not a child of {parent}"),
          None => format!("{parent} has no children"),
        },
      )));
    }
    if let Some((child, Some(status))) =
      children.iter().find(|(_, status)| status.is_some())
    {
      self.entries.remove(child);
      return Poll::Ready(Ok(Some((*child, *status))));
    }
    if no_hang {
      return Poll::Ready(Ok(None));
    }
    if let Some(entry) = self.entries.get_mut(&parent) {
      entry.waiters.register(key, context.waker());
    }
    Poll::Pending
  }

  /// Removes `parent`'s waiter registered under `key`, which has stopped
  /// waiting.
  pub(crate) fn stop_waiting(&mut self, parent: Pid, key: u64) {
    if let Some(entry) = self.entries.get_mut(&parent) {
      entry.waiters.remove(key);
    }
  }
}
