//! WASI preview1 for processes in a pocket sandbox, and the runner for WASI
//! commands: programs compiled to `wasm32-wasip1`, such as jq.
//!
//! [`Wasi`] and [`add_to_linker`] implement the `wasi_snapshot_preview1`
//! imports over a [`Kernel`]. A guest's `fd_read` or `path_open` becomes a
//! [`Request`](pocket_abi::Request) on the process's kernel, so a program sees the sandbox's mounts
//! and policy and nothing of the host. Its one preopen is `/`, opened through
//! the kernel. The `pocket` imports (`chdir` and `getcwd`) are served too, for
//! `libpocket` (`libpocket/include/pocket.h`), the small C library every guest
//! links so that its relative paths resolve against the process's working
//! directory.
//!
//! [`Program`] is a compiled module, and [`Command`] one run of it. A command
//! runs `_start` in slices of a fixed amount of fuel, and an import that has
//! to wait for the kernel waits through a [`Gate`], so
//! whoever drives it can tell a blocked command from one that only used up
//! its fuel.
//!
//! A command blocked in an import can be put away and brought back, by
//! unwinding and rewinding its stack with Asyncify, Binaryen's transform:
//!
//! 1. [`Command::unwind`] has the import drop the call it's waiting on and
//!    start Asyncify's unwind. Every frame on the Wasm stack saves its locals
//!    into a buffer in linear memory and returns, until `_start` does. This
//!    is allowed only if issuing the call again is the same as carrying on
//!    waiting: a read or write of a pipe or the terminal stream, a sleep, or a
//!    poll. Anything else is refused, and the command goes on as it was.
//! 2. The resulting [`Unwound`] encodes to an image ([`Unwound::encode`]) of
//!    the module, linear memory, mutable globals and the WASI layer's own
//!    state, which includes a journal of the replies the unwound import had
//!    already got. [`Program::unwound`] makes a command in a fresh instance
//!    and [`Unwound::restore`] fills it from the image.
//! 3. [`Unwound::rewind`] starts Asyncify's rewind: the frames are rebuilt
//!    from the buffer and `_start` re-enters the import, which answers its
//!    earlier calls from the journal and issues the one that was waiting
//!    again.
//!
//! [`Program::new`] accepts only modules that were linked with libpocket and
//! with `--export=__stack_pointer`, and run through `scripts/asyncify.sh`,
//! which adds Asyncify's controls; it refuses any other with the fix.
//! `pocket_fixture::WASM` is built that way.

mod checkpoint;
mod guest;
mod p1;
mod program;

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::Arc;

use pocket_abi::preview1::{code, open_root};
use pocket_abi::{Fd, Gate, Kernel, Kind, RemoveKind, SysResult};
use serde::{Deserialize, Serialize};
use wasmtime::{
  AsContextMut, Caller, Extern, Linker, TypedFunc, WasmParams, WasmResults,
};

use crate::checkpoint::{ASYNCIFY_UNWINDING, Checkpoint, Phase, UNWIND_FUEL};
use crate::guest::{FAULT, Guest, NOSYS};

pub use program::{
  Command, CommandImage, CommandSlice, MAX_WASM_BYTES, Program, Unwind, Unwound,
  is_command_image,
};

/// The import module of WASI preview1.
pub(crate) const MODULE: &str = "wasi_snapshot_preview1";
/// pocket-wasi's own imports, which libpocket (`libpocket/include/pocket.h`)
/// calls on a guest's behalf.
pub(crate) const POCKET_MODULE: &str = "pocket";

/// One process's WASI state: what the imports remember between calls, apart
/// from the kernel's own state for its descriptors.
///
/// That is the preopened directory's descriptor, the process's arguments and
/// environment, which it reads from the kernel the first time a guest asks,
/// the descriptors whose writes append, the page of each directory that
/// `fd_readdir` is partway through, and the journal that lets a blocked
/// command unwind and rewind (see the crate docs).
#[derive(Debug, Default)]
pub struct Wasi {
  preopen: Option<Fd>,
  args: Option<Vec<String>>,
  environ: Option<Vec<String>>,
  append: HashMap<Fd, Append>,
  listings: HashMap<Fd, Paging>,
  checkpoint: Checkpoint,
}

/// How an fd in append mode gets there.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Append {
  /// Opened with `O_APPEND`: the kernel appends, and it can't be turned off.
  Kernel,
  /// Set later with `fd_fdstat_set_flags`: each write seeks to the end first.
  Emulated,
}

/// The most bytes of directory entries the pages `fd_readdir` keeps may
/// hold, across all of a process's descriptors. Past it, the pages of other
/// descriptors are let go, and theirs page through the directory again from
/// the start on their next call.
const LISTING_BYTES: usize = 1 << 20;

/// What a kept directory entry costs besides its name: the `String` and the
/// `Kind`.
const ENTRY_BYTES: usize = 32;

/// Where `fd_readdir` is in a directory: the entries of the page it's
/// partway through, and the kernel's cursor for the next page. The entries
/// before the page have been passed to the guest, and aren't kept.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Paging {
  /// The cookie of the first entry kept: its index in the listing, which
  /// starts with `.` and `..`.
  pub(crate) at: u64,
  pub(crate) entries: VecDeque<(String, Kind)>,
  pub(crate) cursor: Cursor,
}

/// Where the next page of a directory starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) enum Cursor {
  /// At the first entry: nothing has been asked of the kernel yet.
  Start,
  /// At the kernel's cursor.
  At(String),
  /// The kernel has given the last page.
  End,
}

impl Default for Paging {
  fn default() -> Self {
    Self {
      at: 2,
      entries: VecDeque::new(),
      cursor: Cursor::Start,
    }
  }
}

impl Paging {
  /// Lets go of the entries before cookie `index`.
  pub(crate) fn pass(&mut self, index: u64) {
    while self.at < index && self.entries.pop_front().is_some() {
      self.at += 1;
    }
  }

  fn bytes(&self) -> usize {
    let cursor = match &self.cursor {
      Cursor::At(cursor) => cursor.len(),
      Cursor::Start | Cursor::End => 0,
    };
    self
      .entries
      .iter()
      .map(|(name, _)| name.len() + ENTRY_BYTES)
      .sum::<usize>()
      + cursor
  }
}

impl Wasi {
  /// A process's state with `/` opened as its preopen. A kernel with no
  /// files answers ENOSYS, and the program gets no preopen; any other
  /// failure is returned, so a program doesn't start with its fd 3 silently
  /// missing.
  pub fn new(kernel: &mut dyn Kernel) -> SysResult<Self> {
    Ok(Self {
      preopen: open_root(kernel)?,
      ..Self::default()
    })
  }

  /// A state with no preopen, that opens nothing in a kernel, for one that
  /// is about to be filled from a saved image.
  pub fn detached() -> Self {
    Self::default()
  }

  /// The descriptor of the preopened `/`, if the process still has it.
  pub fn preopen(&self) -> Option<Fd> {
    self.preopen
  }

  fn forget(&mut self, fd: Fd) {
    self.append.remove(&fd);
    self.listings.remove(&fd);
    if self.preopen == Some(fd) {
      self.preopen = None;
    }
  }

  /// Keeps `paging` for `fd`, then lets go of other descriptors' pages,
  /// and at last of `fd`'s own, until what's kept is within
  /// [`LISTING_BYTES`].
  pub(crate) fn keep_paging(&mut self, fd: Fd, paging: Paging) {
    self.listings.insert(fd, paging);
    let mut kept: usize = self.listings.values().map(Paging::bytes).sum();
    while kept > LISTING_BYTES {
      let victim = self
        .listings
        .keys()
        .copied()
        .find(|other| *other != fd)
        .unwrap_or(fd);
      kept -= self
        .listings
        .remove(&victim)
        .map_or(0, |paging| paging.bytes());
    }
  }

  fn renumber(&mut self, fd: Fd, to: Fd) {
    let append = self.append.get(&fd).copied();
    let preopen = self.preopen == Some(fd);
    self.forget(to);
    self.forget(fd);
    if let Some(append) = append {
      self.append.insert(to, append);
    }
    if preopen {
      self.preopen = Some(to);
    }
  }
}

/// What a Wasmtime store's data must provide for the imports: its WASI state
/// and its kernel.
pub trait WasiView {
  /// The store's WASI state and the kernel that serves its requests.
  fn wasi(&mut self) -> (&mut Wasi, &mut (dyn Kernel + Send));

  /// The gate that [`add_to_linker_async`]'s imports wait through. `None`,
  /// the default, makes them wait without one, as [`add_to_linker`]'s do.
  fn gate(&self) -> Option<Arc<Gate>> {
    None
  }
}

/// The trap `proc_exit` raises, carrying the exit status. Whoever runs the
/// module finds it in the error and reads the status from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Exited(pub i32);

impl fmt::Display for Exited {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    write!(formatter, "the program exited with status {}", self.0)
  }
}

impl std::error::Error for Exited {}

macro_rules! imports {
  ($( $module:expr => { $( $name:literal ($($arg:ident : $ty:ty),*) => |$guest:ident| $body:expr ;)* } )*) => {
    /// Adds the preview1 and `pocket` imports to `linker`, for a module run
    /// synchronously: each import runs the kernel's call to completion,
    /// blocking the thread if it must wait.
    pub fn add_to_linker<T: WasiView + 'static>(
      linker: &mut Linker<T>,
    ) -> wasmtime::Result<()> {
      $($(
        linker.func_wrap(
          $module,
          $name,
          |mut caller: Caller<'_, T>, $($arg: $ty),*| -> i32 {
            let Some(memory) = caller.get_export("memory").and_then(Extern::into_memory) else {
              return i32::from(FAULT);
            };
            let (memory, data) = memory.data_and_store_mut(&mut caller);
            let (wasi, kernel) = data.wasi();
            let mut $guest = Guest {
              memory,
              wasi,
              kernel,
              gate: None,
            };
            code(pocket_abi::block_on(async { $body }))
          },
        )?;
      )*)*
      fixed(linker)
    }

    /// Adds the imports for a command that a [`Gate`] drives, which can
    /// unwind out of `_start` while blocked in one and rewind into it: see
    /// the `checkpoint` module.
    pub fn add_to_linker_async<T: WasiView + Send + 'static>(
      linker: &mut Linker<T>,
    ) -> wasmtime::Result<()> {
      $($(
        linker.func_wrap_async(
          $module,
          $name,
          |mut caller: Caller<'_, T>, ($($arg,)*): ($($ty,)*)| {
            Box::new(async move {
              let checkpoint = &mut caller.data_mut().wasi().0.checkpoint;
              if let Some(why) = reentered(checkpoint) {
                return Err(wasmtime::Error::msg(why));
              }
              checkpoint.in_import = true;
              let result = async {
                let rewound = caller.data_mut().wasi().0.checkpoint.rewinding();
                if rewound {
                  // Out of `Rewinding` first, so that nothing the stop export
                  // does is taken for the rewound import's own call.
                  caller.data_mut().wasi().0.checkpoint.phase = Phase::Running;
                  asyncify(&mut caller, "asyncify_stop_rewind", ()).await?;
                }
                let Some(memory) =
                  caller.get_export("memory").and_then(Extern::into_memory)
                else {
                  return Ok(i32::from(FAULT));
                };
                let (code, unwind) = {
                  let (memory, data) = memory.data_and_store_mut(&mut caller);
                  let gate = data.gate();
                  let (wasi, kernel) = data.wasi();
                  wasi.checkpoint.enter(rewound);
                  let mut $guest = Guest {
                    memory,
                    wasi,
                    kernel,
                    gate,
                  };
                  let code = code($body);
                  (code, $guest.wasi.checkpoint.unwinding())
                };
                if let Some(buffer) = unwind {
                  start_unwind(&mut caller, buffer.start.cast_signed()).await?;
                  // Asyncify ignores what an unwinding import returns.
                  return Ok(0);
                }
                Ok(code)
              }
              .await;
              caller.data_mut().wasi().0.checkpoint.in_import = false;
              result
            })
          },
        )?;
      )*)*
      fixed(linker)
    }
  };
}

/// Why an import may not run now, if it may not: the module called it from
/// where Binaryen's Asyncify never would, which would otherwise let it nest
/// calls between the host and wasm without limit (see
/// [`Checkpoint::in_import`]).
fn reentered(checkpoint: &Checkpoint) -> Option<&'static str> {
  if checkpoint.phase == Phase::Unwinding {
    // Asyncify's unwind returns straight out of every frame, so the stack
    // never gets to call anything.
    return Some("the module called an import while it should have been unwinding");
  }
  if checkpoint.control {
    return Some("the module called an import from inside one of its Asyncify controls");
  }
  if checkpoint.in_import {
    return Some("the module called an import from inside another import");
  }
  None
}

/// Calls `func`, one of Asyncify's control exports, marking the command as
/// inside it, so that an import it calls traps.
pub(crate) async fn control<T, P, R>(
  mut store: impl AsContextMut<Data = T>,
  func: &TypedFunc<P, R>,
  params: P,
) -> wasmtime::Result<R>
where
  T: WasiView + Send + 'static,
  P: WasmParams + Sync,
  R: WasmResults + Sync,
{
  fn set<T: WasiView + 'static>(mut store: impl AsContextMut<Data = T>, on: bool) {
    let mut context = store.as_context_mut();
    context.data_mut().wasi().0.checkpoint.control = on;
  }
  set(&mut store, true);
  let result = func.call_async(&mut store, params).await;
  set(&mut store, false);
  result
}

/// Starts Asyncify's unwind from inside an import, on at most
/// [`UNWIND_FUEL`]: the rest is set aside until the command is out of
/// `_start`. A module whose `asyncify_get_state` doesn't then say it's
/// unwinding fails.
async fn start_unwind<T: WasiView + Send + 'static>(
  caller: &mut Caller<'_, T>,
  buffer: i32,
) -> wasmtime::Result<()> {
  let fuel = caller.get_fuel()?;
  let budget = fuel.min(UNWIND_FUEL);
  caller.set_fuel(budget)?;
  caller.data_mut().wasi().0.checkpoint.unwind_reserve = fuel - budget;
  asyncify(caller, "asyncify_start_unwind", buffer).await?;
  // Binaryen exports it, but Program doesn't insist on it.
  if let Some(get_state) = caller
    .get_export("asyncify_get_state")
    .and_then(Extern::into_func)
  {
    let get_state = get_state.typed::<(), i32>(&*caller)?;
    let state = control(&mut *caller, &get_state, ()).await?;
    if state != ASYNCIFY_UNWINDING {
      return Err(wasmtime::Error::msg(format!(
        "asyncify_get_state is {state} after asyncify_start_unwind, not \
         {ASYNCIFY_UNWINDING}"
      )));
    }
  }
  Ok(())
}

/// Calls Asyncify's control export `name` from inside an import.
async fn asyncify<T: WasiView + Send + 'static, P: WasmParams + Send + Sync>(
  caller: &mut Caller<'_, T>,
  name: &str,
  params: P,
) -> wasmtime::Result<()> {
  let func = caller
    .get_export(name)
    .and_then(Extern::into_func)
    .ok_or_else(|| wasmtime::Error::msg(format!("the module does not export {name}")))?
    .typed::<P, ()>(&*caller)?;
  control(caller, &func, params).await
}

fn fixed<T: WasiView + 'static>(linker: &mut Linker<T>) -> wasmtime::Result<()> {
  linker.func_wrap(
    MODULE,
    "fd_advise",
    |_caller: Caller<'_, T>, _fd: u32, _offset: u64, _len: u64, _advice: u32| 0_i32,
  )?;
  linker.func_wrap(
    MODULE,
    "fd_fdstat_set_rights",
    |_caller: Caller<'_, T>, _fd: u32, _base: u64, _inheriting: u64| 0_i32,
  )?;
  linker.func_wrap(
    MODULE,
    "proc_exit",
    |_caller: Caller<'_, T>, code: i32| -> wasmtime::Result<()> {
      Err(wasmtime::Error::new(Exited(code)))
    },
  )?;
  let unsupported = || i32::from(NOSYS);
  linker.func_wrap(
    MODULE,
    "proc_raise",
    move |_caller: Caller<'_, T>, _signal: u32| unsupported(),
  )?;
  linker.func_wrap(
    MODULE,
    "sock_accept",
    move |_caller: Caller<'_, T>, _fd: u32, _flags: u32, _out: u32| unsupported(),
  )?;
  linker.func_wrap(
    MODULE,
    "sock_recv",
    move |_caller: Caller<'_, T>,
          _fd: u32,
          _data: u32,
          _len: u32,
          _flags: u32,
          _size: u32,
          _out: u32| unsupported(),
  )?;
  linker.func_wrap(
    MODULE,
    "sock_send",
    move |_caller: Caller<'_, T>,
          _fd: u32,
          _data: u32,
          _len: u32,
          _flags: u32,
          _out: u32| { unsupported() },
  )?;
  linker.func_wrap(
    MODULE,
    "sock_shutdown",
    move |_caller: Caller<'_, T>, _fd: u32, _how: u32| unsupported(),
  )?;
  Ok(())
}

imports! {
  MODULE => {
  "args_get" (pointers: u32, buffer: u32) => |guest| guest.args_get(pointers, buffer).await;
  "args_sizes_get" (count: u32, size: u32) => |guest| guest.args_sizes_get(count, size).await;
  "environ_get" (pointers: u32, buffer: u32) => |guest| guest.environ_get(pointers, buffer).await;
  "environ_sizes_get" (count: u32, size: u32) => |guest| guest.environ_sizes_get(count, size).await;
  "clock_res_get" (id: u32, out: u32) => |guest| guest.clock_res_get(id, out);
  "clock_time_get" (id: u32, _precision: u64, out: u32) => |guest| guest.clock_time_get(id, out).await;
  "fd_allocate" (fd: u32, offset: u64, len: u64) => |guest| guest.fd_allocate(fd, offset, len).await;
  "fd_close" (fd: u32) => |guest| guest.fd_close(fd).await;
  "fd_datasync" (fd: u32) => |guest| guest.fd_sync(fd, true).await;
  "fd_fdstat_get" (fd: u32, out: u32) => |guest| guest.fd_fdstat_get(fd, out).await;
  "fd_fdstat_set_flags" (fd: u32, flags: u32) => |guest| guest.fd_fdstat_set_flags(fd, flags).await;
  "fd_filestat_get" (fd: u32, out: u32) => |guest| guest.fd_filestat_get(fd, out).await;
  "fd_filestat_set_size" (fd: u32, size: u64) => |guest| guest.fd_filestat_set_size(fd, size).await;
  "fd_filestat_set_times" (fd: u32, atime: u64, mtime: u64, flags: u32) =>
    |guest| guest.fd_filestat_set_times(fd, atime, mtime, flags).await;
  "fd_pread" (fd: u32, vectors: u32, count: u32, offset: u64, out: u32) =>
    |guest| guest.fd_read(fd, vectors, count, Some(offset), out).await;
  "fd_prestat_get" (fd: u32, out: u32) => |guest| guest.fd_prestat_get(fd, out);
  "fd_prestat_dir_name" (fd: u32, ptr: u32, len: u32) => |guest| guest.fd_prestat_dir_name(fd, ptr, len);
  "fd_pwrite" (fd: u32, vectors: u32, count: u32, offset: u64, out: u32) =>
    |guest| guest.fd_write(fd, vectors, count, Some(offset), out).await;
  "fd_read" (fd: u32, vectors: u32, count: u32, out: u32) =>
    |guest| guest.fd_read(fd, vectors, count, None, out).await;
  "fd_readdir" (fd: u32, buffer: u32, len: u32, cookie: u64, out: u32) =>
    |guest| guest.fd_readdir(fd, buffer, len, cookie, out).await;
  "fd_renumber" (fd: u32, to: u32) => |guest| guest.fd_renumber(fd, to).await;
  "fd_seek" (fd: u32, delta: i64, whence: u32, out: u32) => |guest| guest.fd_seek(fd, delta, whence, out).await;
  "fd_sync" (fd: u32) => |guest| guest.fd_sync(fd, false).await;
  "fd_tell" (fd: u32, out: u32) => |guest| guest.fd_seek(fd, 0, 1, out).await;
  "fd_write" (fd: u32, vectors: u32, count: u32, out: u32) =>
    |guest| guest.fd_write(fd, vectors, count, None, out).await;
  "path_create_directory" (fd: u32, ptr: u32, len: u32) => |guest| guest.path_create_directory(fd, ptr, len).await;
  "path_filestat_get" (fd: u32, flags: u32, ptr: u32, len: u32, out: u32) =>
    |guest| guest.path_filestat_get(fd, flags, ptr, len, out).await;
  "path_filestat_set_times" (fd: u32, flags: u32, ptr: u32, len: u32, atime: u64, mtime: u64, set: u32) =>
    |guest| guest.path_filestat_set_times(fd, flags, ptr, len, atime, mtime, set).await;
  "path_link" (old_fd: u32, _flags: u32, old_ptr: u32, old_len: u32, new_fd: u32, new_ptr: u32, new_len: u32) =>
    |guest| guest.path_link((old_fd, old_ptr, old_len), (new_fd, new_ptr, new_len)).await;
  "path_open" (fd: u32, lookup: u32, ptr: u32, len: u32, oflags: u32, rights: u64, _inheriting: u64, fdflags: u32, out: u32) =>
    |guest| guest.path_open(fd, lookup, ptr, len, oflags, rights, fdflags, out).await;
  "path_readlink" (fd: u32, ptr: u32, len: u32, buffer: u32, size: u32, out: u32) =>
    |guest| guest.path_readlink(fd, ptr, len, buffer, size, out).await;
  "path_remove_directory" (fd: u32, ptr: u32, len: u32) =>
    |guest| guest.path_remove(fd, ptr, len, RemoveKind::EmptyDir).await;
  "path_rename" (fd: u32, old_ptr: u32, old_len: u32, new_fd: u32, new_ptr: u32, new_len: u32) =>
    |guest| guest.path_rename((fd, old_ptr, old_len), (new_fd, new_ptr, new_len)).await;
  "path_symlink" (target: u32, target_len: u32, fd: u32, ptr: u32, len: u32) =>
    |guest| guest.path_symlink((target, target_len), fd, ptr, len).await;
  "path_unlink_file" (fd: u32, ptr: u32, len: u32) => |guest| guest.path_remove(fd, ptr, len, RemoveKind::File).await;
  "poll_oneoff" (input: u32, output: u32, count: u32, out: u32) => |guest| guest.poll_oneoff(input, output, count, out).await;
  "random_get" (ptr: u32, len: u32) => |guest| guest.random_get(ptr, len).await;
  "sched_yield" () => |guest| {
    guest.sched_yield().await;
    Ok(())
  };
  }
  POCKET_MODULE => {
  "chdir" (ptr: u32, len: u32) => |guest| guest.chdir(ptr, len).await;
  "getcwd" (ptr: u32, size: u32, out: u32) => |guest| guest.getcwd(ptr, size, out).await;
  }
}
