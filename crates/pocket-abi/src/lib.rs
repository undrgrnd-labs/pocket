//! The interface between engines and the sandbox kernel, and the types both
//! sides share. It is the bottom of the stack: pocket-abi, then pocket-vfs,
//! pocket-sandbox, pocket-scheduler and pocket each build on the one before.
//!
//! A program runs in an *engine*: a [`Runner`] that executes it in slices.
//! The program's only way out of the engine is the [`Kernel`]: it submits a
//! [`Request`] (open a file, fetch a URL, read the clock, spawn a process,
//! call a tool) and gets a [`Reply`] or a [`SysError`] back, either at once
//! or later as a [`Completion`]. Whatever serves the requests is the kernel:
//! `pocket_sandbox::Process` in a real sandbox, and `testing::Queue`, behind
//! the `testing` feature, in the engines' own tests.
//!
//! - [`Kernel`] and [`Runner`] are the two traits. A `Runner` is ticked with
//!   the completions that have arrived and answers with a [`Transition`].
//! - [`Request`] and [`Reply`] are the calls and their results. Every request
//!   has an opcode. Requests and replies serialize as JSON, with byte buffers
//!   carried beside the JSON by [`buffers`], or as [`base64`] text inside it
//!   where nothing carries them.
//! - [`Errno`], [`SysError`] and [`SysResult`] are how a call fails, with
//!   POSIX error codes. [`Error`] is how an engine itself fails.
//! - [`Effect`] classes a call by what it does to the world outside the
//!   sandbox, which decides what the sandbox may do when it must run, undo or
//!   repeat the call. [`MountCaps`] says the same for a mounted filesystem.
//! - [`Fd`], [`Pid`] and [`CallId`] name descriptors, processes and calls in
//!   flight, and [`Timestamp`] is a time on one of the sandbox's clocks.
//!   [`mode`] names the file modes pocket uses.
//! - [`Limits`] bounds an engine's memory, stack, fuel and output.
//! - [`engine`] names the Wasm imports and exports of the tickable engine,
//!   and [`preview1`] holds WASI preview1's numbers and layouts.
//! - [`block_on`], [`Waiting`] and [`Blocked`] let host code wait for a call
//!   that isn't ready, on a thread or in a future, and [`lock`] takes a lock
//!   whatever a panic elsewhere left behind.
//!
//! The crate has no dependency on any other pocket crate, and the `web`
//! feature selects clocks for `wasm32-unknown-unknown`.

pub mod base64;
pub mod buffers;
pub mod engine;
mod errno;
mod json;
mod kernel;
pub mod mode;
pub mod preview1;
mod random;
mod reply;
mod request;
mod sync;
#[cfg(feature = "testing")]
pub mod testing;
pub mod time;
mod transaction;
mod types;
mod waiting;

use serde::{Deserialize, Serialize};

pub use errno::{Errno, SysError, SysResult};
pub use json::Json;
pub use kernel::{Kernel, Library};
pub use random::splitmix64;
pub use reply::Reply;
pub use request::{READ_CHUNK, READDIR_PAGE, Request, json_nesting};
pub use sync::lock;
pub use transaction::{RecoveryAction, RecoveryIssue, TransactionOutcome};
pub use types::{
  AccessMode, AttrTarget, Body, CallId, Clock, Conflicts, DirEntry, Effect, ExitStatus,
  Fd, Fork, Half, Interest, Isolation, Kind, LockKind, LockScope, Metadata, MountCaps,
  MountFeatures, MountInfo, Normalization, OWNER, OpenFlags, PathRef, Pid, Publish,
  ROOT_PID, RemoveKind, RenameMode, ResponseMode, Signal, Stdio, TimeSet, Timestamp,
  ToolDescriptor, Whence, Writes,
};
pub use waiting::{
  Blocked, Gate, Gated, PendingReply, Slice, Sliced, Waiting, block_on, block_on_until,
  park, thread_waker,
};

/// The most bytes one file can hold: a write or truncate that would take a
/// file past this fails with `EFBIG` before anything is allocated. It bounds
/// what a single guest call can ask the host for, and is not a quota, since a
/// guest can still fill memory with many files of this size.
pub const MAX_FILE_SIZE: u64 = 1 << 30;

/// The largest Wasm module a process may exec, and the largest the host
/// compiles, in bytes. Compiling costs time and memory in proportion to the
/// module, and an exec keeps the image in memory until the child runs, so a
/// guest that can write executables mustn't be able to hand the host an
/// arbitrarily large one. An exec of a bigger module fails with `EFBIG`.
pub const MAX_WASM_BYTES: usize = 32 << 20;

/// The largest script (a file that starts with `#!`) a process may exec, in
/// bytes. Its source stays in memory until the child runs, as a Wasm image's
/// does, so it's bounded the same way. An exec of a bigger one fails with
/// `EFBIG`.
pub const MAX_SCRIPT_BYTES: usize = 16 << 20;

/// Which part of the stack an [`Error`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ErrorKind {
  /// `QuickJS` reported an error that isn't the program's own.
  Engine,
  /// The program threw, or its result couldn't be used.
  Javascript,
  /// A request, reply or snapshot couldn't be encoded or decoded.
  Payload,
  /// [`Runner::tick`] was called before [`Runner::start`].
  NotStarted,
  /// Nothing is pending and the program hasn't finished, so no tick can make
  /// progress.
  Stalled,
  /// The host that runs the engine failed.
  Host,
  /// A system call failed; the [`Errno`] says how.
  Sys(Errno),
}

/// A failure of an engine or its host, as opposed to a [`SysError`], which is
/// a call failing inside a program that carries on.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{message}")]
pub struct Error {
  pub kind: ErrorKind,
  pub message: String,
  /// Present when the failed call already advanced a transaction.
  #[serde(skip_serializing_if = "Option::is_none")]
  pub transaction: Option<Box<TransactionOutcome>>,
}

impl Error {
  pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
    Self {
      kind,
      message: message.into(),
      transaction: None,
    }
  }

  /// Adds context while preserving typed failure information.
  pub fn context(mut self, context: impl std::fmt::Display) -> Self {
    self.message = format!("{context}: {}", self.message);
    self
  }

  pub fn engine(message: impl Into<String>) -> Self {
    Self::new(ErrorKind::Engine, message)
  }

  pub fn javascript(message: impl Into<String>) -> Self {
    Self::new(ErrorKind::Javascript, message)
  }

  /// A failure of the host. `reason` is rendered with `{:#}`, so an
  /// `anyhow` chain keeps all its causes.
  pub fn host(reason: impl std::fmt::Display) -> Self {
    Self::new(ErrorKind::Host, format!("{reason:#}"))
  }

  /// The errno of a failed system call, or `None` for any other failure.
  pub fn errno(&self) -> Option<Errno> {
    match self.kind {
      ErrorKind::Sys(errno) => Some(errno),
      _ => None,
    }
  }

  /// The guest used up its fuel.
  pub fn out_of_fuel() -> Self {
    Self::javascript("the guest ran out of fuel")
  }

  pub fn not_started() -> Self {
    Self::new(ErrorKind::NotStarted, "tick was called before start")
  }

  pub(crate) fn stalled() -> Self {
    Self::new(
      ErrorKind::Stalled,
      "nothing is pending and the entrypoint has not settled",
    )
  }
}

impl From<serde_json::Error> for Error {
  fn from(error: serde_json::Error) -> Self {
    Self::new(ErrorKind::Payload, error.to_string())
  }
}

impl From<SysError> for Error {
  fn from(error: SysError) -> Self {
    Self {
      kind: ErrorKind::Sys(error.errno),
      message: error.to_string(),
      transaction: error.transaction,
    }
  }
}

/// The answer to a call that [`Kernel::submit`] left pending, handed to the
/// engine in a later [`Runner::tick`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Completion {
  /// The call this answers: the id it was submitted with.
  pub id: CallId,
  pub result: Result<Reply, SysError>,
}

impl Completion {
  pub fn ok(id: CallId, reply: Reply) -> Self {
    Self {
      id,
      result: Ok(reply),
    }
  }

  pub fn err(id: CallId, error: SysError) -> Self {
    Self {
      id,
      result: Err(error),
    }
  }
}

/// How a program ended.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Exit {
  /// It finished, with its result serialized as JSON.
  Done(String),
  /// It threw, or was stopped, with the error's message.
  Failed(String),
}

/// What an engine did in one [`Runner::tick`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Transition {
  /// The engine can do nothing until a call completes or, if `wake_at` is
  /// set, the time comes for its next timer.
  Idle { wake_at: Option<Timestamp> },
  /// The program ended.
  Exited(Exit),
}

/// The size of a page of WebAssembly linear memory.
pub const WASM_PAGE_BYTES: u32 = 64 * 1024;

/// The Wasm stack [`Limits::default`] gives a guest, and the one
/// `pocket-wasmtime`'s build script precompiles the engine with.
pub const DEFAULT_WASM_STACK_BYTES: usize = 512 * 1024;

/// What bounds an engine, set when it is created.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
  /// The Wasmtime fuel one tick may burn before the engine is stopped.
  pub fuel_per_tick: u64,
  /// The most linear memory the engine's Wasm instance may grow to.
  pub wasm_memory_bytes: usize,
  /// The most memory `QuickJS` may allocate for its heap.
  pub quickjs_heap_bytes: usize,
  /// The most stack `QuickJS` may use, in bytes.
  pub quickjs_stack_bytes: usize,
  /// The Wasm engine's stack. It must be nonzero: an engine built with 0
  /// fails to start. `pocket-wasmtime` also refuses more than its
  /// `MAX_WASM_STACK_BYTES`.
  pub wasm_stack_bytes: usize,
  /// The longest serialized result a program may end with.
  pub result_bytes: usize,
  /// A time budget for timers, in milliseconds. No engine reads it.
  pub timer_budget_ms: u64,
  /// Whether the allocator zeroes freed memory, so a snapshot of the engine
  /// holds no stale data.
  pub zero_on_free: bool,
}

impl Default for Limits {
  fn default() -> Self {
    Self {
      fuel_per_tick: 20_000_000_000,
      wasm_memory_bytes: 384 * 1024 * 1024,
      quickjs_heap_bytes: 192 * 1024 * 1024,
      quickjs_stack_bytes: 1024 * 1024,
      wasm_stack_bytes: DEFAULT_WASM_STACK_BYTES,
      result_bytes: 32 * 1024 * 1024,
      timer_budget_ms: 1000,
      zero_on_free: true,
    }
  }
}

/// An engine that runs a program in slices, called *ticks*.
///
/// A program starts with [`start`](Self::start). Each [`tick`](Self::tick)
/// runs it until it can do nothing more without an answer, delivering the
/// [`Completion`]s that arrived since the last tick first. Its calls go to
/// the [`Kernel`] the engine was built over, so a tick that makes no
/// progress is one that is waiting for a completion, and the caller decides
/// when to tick again.
pub trait Runner {
  /// Creates the engine's JavaScript runtime. Call it before
  /// [`define_module`](Self::define_module) and [`start`](Self::start).
  fn initialize(&mut self) -> Result<(), Error>;

  /// Runs the engine's garbage collector.
  fn collect(&mut self) -> Result<(), Error>;

  /// Defines the module `name` from `source` for the program to import, with
  /// no file behind it. Its own imports that aren't defined modules resolve
  /// from `resolves_from`, a path in the sandbox, as if the module were that
  /// file.
  fn define_module(
    &mut self,
    name: &str,
    source: &str,
    resolves_from: &str,
  ) -> Result<(), Error>;

  /// Evaluates `source` as the program's main module. It runs only as far
  /// as the first call it can't finish, and the first [`tick`](Self::tick)
  /// carries on.
  fn start(&mut self, source: &str) -> Result<(), Error>;

  /// Delivers `completions`, runs the program until it can do nothing more,
  /// and says why it stopped. Fails with [`ErrorKind::NotStarted`] before
  /// [`start`](Self::start).
  fn tick(&mut self, completions: &[Completion]) -> Result<Transition, Error>;
}

/// What the host's `submit` import returns to the engine: the engine's
/// [`Kernel::submit`] result, as it crosses the Wasm boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Submitted {
  /// The call was answered at once.
  Ready(Result<Reply, SysError>),
  /// The call is running; its [`Completion`] arrives in a later tick.
  Pending,
}

/// What the engine passes to the host's `submit` import: the arguments of
/// [`Kernel::submit`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Submission {
  pub id: CallId,
  pub request: Request,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "camelCase")]
pub enum GuestStatus {
  Running {
    #[serde(rename = "wakeAt")]
    wake_at: Option<u64>,
    outstanding: u64,
  },
  Done {
    output: String,
  },
  Failed {
    message: String,
  },
  TransactionFailed {
    error: SysError,
  },
}

impl GuestStatus {
  pub fn transition(self, result_bytes: usize) -> Result<Transition, Error> {
    match self {
      Self::Done { output } if output.len() > result_bytes => Err(Error::javascript(
        format!("serialized result exceeds {result_bytes} bytes"),
      )),
      Self::Done { output } => Ok(Transition::Exited(Exit::Done(output))),
      Self::Failed { message } => Ok(Transition::Exited(Exit::Failed(message))),
      Self::TransactionFailed { error } => {
        if error.transaction.is_none() {
          return Err(Error::new(
            ErrorKind::Payload,
            "a transaction failure requires its outcome",
          ));
        }
        Err(error.into())
      }
      Self::Running {
        wake_at: None,
        outstanding: 0,
      } => Err(Error::stalled()),
      Self::Running { wake_at, .. } => Ok(Transition::Idle {
        wake_at: wake_at.map(Timestamp::from_millis),
      }),
    }
  }
}
