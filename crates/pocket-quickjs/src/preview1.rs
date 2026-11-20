//! The preview1 calls that Rust std and wasi-libc make inside the engine,
//! served by sending `Request`s over `pocket_v1.block`.
//!
//! The engine is built for `wasm32-wasip1` because `QuickJS` needs a libc, but
//! it must not import `wasi_snapshot_preview1`: its only host surface is the
//! pocket interface. Each function here is named `__pocket_preview1_{name}`.
//! After linking, `pocket-wasmtime`'s build script rewires every
//! `wasi_snapshot_preview1.{name}` import to call the function of that name
//! and drops the import, so the precompiled engine imports only `pocket_v1`.
//! The build fails if libc or std starts importing a call that has no
//! function here.

#![allow(
  unsafe_code,
  reason = "preview1 calls pass guest pointers into the engine's own memory"
)]

use std::cell::{Cell, RefCell};

use pocket_abi::preview1::{
  BADF, CWD_FD, INVAL, IO, LOOKUP_FOLLOW, RANGE, ROOT, Status, clock, code, count,
  fdstat, filestat, nanos, open_flags, open_root, prestat, stdio, take, whence,
};
use pocket_abi::{Fd, Kernel, Metadata, PathRef, Reply, Request, SysResult, mode};

use crate::imported::ImportedKernel;

#[derive(Debug, Clone, Copy)]
enum Preopen {
  Unopened,
  Missing,
  Open(Fd),
}

/// A prestat whose tag isn't `PREOPENTYPE_DIR`, the only one preview1
/// defines, so wasi-libc skips it.
const NOT_A_DIRECTORY: [u8; 8] = [1, 0, 0, 0, 0, 0, 0, 0];

thread_local! {
  static PREOPEN: Cell<Preopen> = const { Cell::new(Preopen::Unopened) };
  static ENVIRON: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// The fd of the `/` preopen, opened through the kernel the first time it
/// is asked for. The host asks first, in `configure`, so `/` is the first
/// fd the engine opens, as it is on a restored engine. A kernel with no
/// files answers ENOSYS, and there is no preopen; any other failure is the
/// kernel's error, and the next ask tries again.
fn preopen() -> SysResult<Option<Fd>> {
  match PREOPEN.get() {
    Preopen::Open(fd) => Ok(Some(fd)),
    Preopen::Missing => Ok(None),
    Preopen::Unopened => {
      let opened = open_root(&mut ImportedKernel)?;
      PREOPEN.set(opened.map_or(Preopen::Missing, Preopen::Open));
      Ok(opened)
    }
  }
}

/// Closes the `/` preopen once the engine's program has ended, so the next
/// program in the same process opens `/` at the same fd.
pub(crate) fn close_preopen() {
  if let Preopen::Open(fd) = PREOPEN.get() {
    let _ = ImportedKernel.block(Request::Close { fd });
    PREOPEN.set(Preopen::Unopened);
  }
}

/// The directories the engine has preopened, for the host's snapshots.
pub(crate) fn preopens() -> SysResult<Vec<String>> {
  Ok(preopen()?.map(|_| ROOT.to_owned()).into_iter().collect())
}

fn call(request: Request) -> Status<Reply> {
  take(ImportedKernel.block(request))
}

fn call_stdio(fd: Fd, request: Request) -> Status<Reply> {
  stdio(fd, ImportedKernel.block(request))
}

/// `path` against `fd`, or against the working directory when `fd` is
/// libpocket's `CWD_FD`.
fn at(fd: Fd, path: String) -> PathRef {
  PathRef {
    at: (fd != CWD_FD).then_some(fd),
    path,
  }
}

/// What `fd` refers to. wasi-libc's `openat` reads the directory fd's rights
/// first, so `CWD_FD` answers for the working directory.
fn metadata(fd: Fd) -> Status<Metadata> {
  if fd == CWD_FD {
    let request = Request::Stat {
      path: at(fd, ".".to_owned()),
      follow: true,
    };
    return take(call(request)?.metadata());
  }
  take(call_stdio(fd, Request::Fstat { fd })?.metadata())
}

unsafe fn bytes<'a>(ptr: u32, len: u32) -> &'a [u8] {
  if len == 0 {
    return &[];
  }
  // SAFETY: the caller passes a pointer and length that libc gave it for memory in this
  // module, which preview1 requires to be readable. The engine is single-threaded, so
  // nothing changes the bytes while they're borrowed.
  unsafe { std::slice::from_raw_parts(ptr as usize as *const u8, len as usize) }
}

unsafe fn string(ptr: u32, len: u32) -> Status<String> {
  // SAFETY: `ptr` and `len` are the caller's, as for `bytes`, and are copied at once.
  String::from_utf8(unsafe { bytes(ptr, len) }.to_vec()).map_err(|_| INVAL)
}

unsafe fn write(ptr: u32, data: &[u8]) {
  // SAFETY: `ptr` and `data.len()` describe writable memory in this module, which
  // preview1 requires of the pointers libc passes. `data` is a separate Rust
  // allocation, so they can't overlap.
  unsafe {
    std::ptr::copy_nonoverlapping(data.as_ptr(), ptr as usize as *mut u8, data.len());
  }
}

unsafe fn put<const N: usize>(ptr: u32, value: [u8; N]) {
  // SAFETY: as for `write`; `value` is as many bytes as the caller's output holds.
  unsafe { write(ptr, &value) }
}

unsafe fn vectors(ptr: u32, count: u32) -> Vec<(u32, u32)> {
  // SAFETY: `ptr` and `count` are the table of `count` entries of 8 bytes that libc
  // built in this module.
  let table = unsafe { bytes(ptr, count.saturating_mul(8)) };
  table
    .as_chunks::<8>()
    .0
    .iter()
    .map(|entry| {
      let word = |at: usize| {
        u32::from_le_bytes([entry[at], entry[at + 1], entry[at + 2], entry[at + 3]])
      };
      (word(0), word(4))
    })
    .collect()
}

fn environ() -> Status<Vec<String>> {
  match call(Request::Environ)? {
    Reply::Pairs(pairs) => Ok(
      pairs
        .into_iter()
        .map(|(name, value)| format!("{name}={value}"))
        .collect(),
    ),
    _ => Err(IO),
  }
}

/// Defines preview1 imports. Each body returns a `Status`, which the import
/// reports to the guest as an errno: `0` for success.
macro_rules! preview1 {
  ($(
    $(#[$meta:meta])*
    fn $name:ident($($arg:ident: $ty:ty),* $(,)?) $body:block
  )*) => {
    $(
      $(#[$meta])*
      #[unsafe(no_mangle)]
      pub(crate) extern "C" fn $name($($arg: $ty),*) -> i32 {
        code((|| $body)())
      }
    )*
  };
}

preview1! {
  fn __pocket_preview1_random_get(ptr: u32, len: u32) {
    // The kernel may answer with less than asked for.
    let mut filled = 0;
    while filled < len {
      let random = take(call(Request::Random { len: len - filled })?.bytes())?;
      if random.is_empty() || random.len() > (len - filled) as usize {
        return Err(IO);
      }
      // SAFETY: `ptr` is the `len`-byte buffer libc passed, and `random`
      // fits in the `len - filled` bytes still to fill (checked above).
      unsafe { write(ptr + filled, &random) };
      filled += count(random.len())?;
    }
    Ok(())
  }

  /// Fetches the environment and keeps it for the `environ_get` that follows,
  /// so the sizes libc allocates for always match what is written.
  fn __pocket_preview1_environ_sizes_get(count_out: u32, size_out: u32) {
    let environ = environ()?;
    let total: usize = environ.iter().map(|entry| entry.len() + 1).sum();
    // SAFETY: `count_out` and `size_out` are the 4-byte outputs libc passed.
    unsafe {
      put(count_out, count(environ.len())?.to_le_bytes());
      put(size_out, count(total)?.to_le_bytes());
    }
    ENVIRON.set(Some(environ));
    Ok(())
  }

  fn __pocket_preview1_environ_get(pointers: u32, buffer: u32) {
    let environ = match ENVIRON.take() {
      Some(environ) => environ,
      None => environ()?,
    };
    let mut offset = buffer;
    for (index, entry) in environ.iter().enumerate() {
      let mut entry = entry.as_bytes().to_vec();
      entry.push(0);
      // SAFETY: libc sized `pointers` and `buffer` from the counts `environ_sizes_get`
      // returned for the same entries, so each pointer slot and each entry, with its
      // terminating 0, fits.
      unsafe {
        put(pointers + 4 * count(index)?, offset.to_le_bytes());
        write(offset, &entry);
      }
      offset += count(entry.len())?;
    }
    Ok(())
  }

  fn __pocket_preview1_clock_time_get(id: u32, _precision: u64, out: u32) {
    let clock = clock(id).ok_or(INVAL)?;
    let now = take(call(Request::Now { clock })?.time())?;
    // SAFETY: `out` is the 8-byte output libc passed.
    unsafe { put(out, nanos(now).to_le_bytes()) };
    Ok(())
  }

  fn __pocket_preview1_fd_close(fd: Fd) {
    take(call(Request::Close { fd })?.unit())?;
    if matches!(PREOPEN.get(), Preopen::Open(preopen) if preopen == fd) {
      PREOPEN.set(Preopen::Missing);
    }
    Ok(())
  }

  fn __pocket_preview1_fd_fdstat_get(fd: Fd, out: u32) {
    // SAFETY: `out` is the buffer libc passed for an `fdstat`.
    unsafe { put(out, fdstat(metadata(fd)?.kind, 0)) };
    Ok(())
  }

  fn __pocket_preview1_fd_filestat_get(fd: Fd, out: u32) {
    // SAFETY: `out` is the buffer libc passed for a `filestat`.
    unsafe { put(out, filestat(&metadata(fd)?)) };
    Ok(())
  }

  fn __pocket_preview1_fd_prestat_get(fd: Fd, out: u32) {
    match take(preopen())? {
      // SAFETY: `out` is the buffer libc passed for a `prestat`.
      Some(preopen) if fd == preopen => unsafe { put(out, prestat(count(ROOT.len())?)) },
      // A lower fd is one an earlier program in the process left open, if
      // it was killed before it could close its preopen. wasi-libc scans
      // for preopens from fd 3 and stops at the first that isn't one, so
      // these answer as something other than a directory, and the scan
      // carries on to ours.
      // SAFETY: as above.
      Some(preopen) if fd < preopen => unsafe { put(out, NOT_A_DIRECTORY) },
      _ => return Err(BADF),
    }
    Ok(())
  }

  fn __pocket_preview1_fd_prestat_dir_name(fd: Fd, ptr: u32, len: u32) {
    if take(preopen())? != Some(fd) {
      return Err(BADF);
    }
    let shown = ROOT.len().min(len as usize);
    // SAFETY: `ptr` is the `len`-byte buffer libc passed, and `shown` is at most `len`.
    unsafe { write(ptr, &ROOT.as_bytes()[..shown]) };
    Ok(())
  }

  fn __pocket_preview1_fd_read(fd: Fd, iovs: u32, iovs_len: u32, out: u32) {
    let mut total: usize = 0;
    // SAFETY: `iovs` and `iovs_len` are the table of buffers libc passed.
    for (ptr, len) in unsafe { vectors(iovs, iovs_len) } {
      if len == 0 {
        continue;
      }
      let request = Request::Read {
        fd,
        offset: None,
        len,
      };
      let read = take(call_stdio(fd, request)?.bytes())?;
      if read.len() > len as usize {
        return Err(IO);
      }
      // SAFETY: `ptr` and `len` are one of those buffers, and `read` is at most `len`
      // bytes (checked above).
      unsafe { write(ptr, &read) };
      total += read.len();
      if read.len() < len as usize {
        break;
      }
    }
    // SAFETY: `out` is the 4-byte output libc passed.
    unsafe { put(out, count(total)?.to_le_bytes()) };
    Ok(())
  }

  fn __pocket_preview1_fd_seek(fd: Fd, delta: i64, from: u32, out: u32) {
    let whence = whence(from).ok_or(INVAL)?;
    let position = take(call_stdio(fd, Request::Seek { fd, whence, delta })?.count())?;
    // SAFETY: `out` is the 8-byte output libc passed.
    unsafe { put(out, position.to_le_bytes()) };
    Ok(())
  }

  fn __pocket_preview1_fd_write(fd: Fd, iovs: u32, iovs_len: u32, out: u32) {
    let mut data = Vec::new();
    // SAFETY: `iovs` and `iovs_len` are the table of buffers libc passed.
    for (ptr, len) in unsafe { vectors(iovs, iovs_len) } {
      // SAFETY: `ptr` and `len` are one of those buffers, readable as preview1
      // requires.
      data.extend_from_slice(unsafe { bytes(ptr, len) });
    }
    let written = if data.is_empty() {
      0
    } else {
      let request = Request::Write {
        fd,
        offset: None,
        data,
      };
      take(call_stdio(fd, request)?.count())?
    };
    // SAFETY: `out` is the 4-byte output libc passed.
    unsafe { put(out, count(written)?.to_le_bytes()) };
    Ok(())
  }

  fn __pocket_preview1_path_filestat_get(
    fd: Fd,
    flags: u32,
    ptr: u32,
    len: u32,
    out: u32,
  ) {
    let request = Request::Stat {
      // SAFETY: `ptr` and `len` are the path libc passed.
      path: at(fd, unsafe { string(ptr, len) }?),
      follow: flags & LOOKUP_FOLLOW != 0,
    };
    let metadata = take(call(request)?.metadata())?;
    // SAFETY: `out` is the buffer libc passed for a `filestat`.
    unsafe { put(out, filestat(&metadata)) };
    Ok(())
  }

  #[allow(clippy::too_many_arguments, reason = "the preview1 signature")]
  fn __pocket_preview1_path_open(
    fd: Fd,
    lookup: u32,
    ptr: u32,
    len: u32,
    oflags: u32,
    rights: u64,
    _inheriting: u64,
    fdflags: u32,
    out: u32,
  ) {
    let request = Request::Open {
      // SAFETY: `ptr` and `len` are the path libc passed.
      path: at(fd, unsafe { string(ptr, len) }?),
      flags: open_flags(lookup, oflags, rights, fdflags),
      mode: mode::CREATE_FILE,
    };
    let opened = take(call(request)?.fd())?;
    // SAFETY: `out` is the 4-byte output libc passed.
    unsafe { put(out, opened.to_le_bytes()) };
    Ok(())
  }

  fn __pocket_preview1_path_readlink(
    fd: Fd,
    ptr: u32,
    len: u32,
    buffer: u32,
    size: u32,
    out: u32,
  ) {
    // SAFETY: `ptr` and `len` are the path libc passed.
    let path = at(fd, unsafe { string(ptr, len) }?);
    let target = take(call(Request::Readlink { path })?.path())?;
    let shown = target.len().min(size as usize);
    // SAFETY: `buffer` is the `size`-byte buffer libc passed, `shown` is at most
    // `size`, and `out` is its 4-byte output.
    unsafe {
      write(buffer, &target.as_bytes()[..shown]);
      put(out, count(shown)?.to_le_bytes());
    }
    Ok(())
  }
}

/// libc's `exit`. The engine never exits on its own, so this traps, and the
/// host reports the trap from whichever export was running.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn __pocket_preview1_proc_exit(_code: i32) -> ! {
  core::arch::wasm32::unreachable()
}

#[unsafe(no_mangle)]
pub(crate) extern "C" fn __pocket_preview1_sched_yield() -> i32 {
  let _ = call(Request::Yield);
  0
}

/// libpocket's `chdir`, which `cwd.c` links in place of wasi-libc's, so the
/// kernel holds the engine's only working directory. Unlike the preview1
/// calls, libpocket's own imports are resolved by name at link time, so this
/// is the definition its `__pocket_chdir` declaration binds to.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn __pocket_chdir(ptr: u32, len: u32) -> u32 {
  code((|| {
    // SAFETY: `ptr` and `len` are the path libpocket passed.
    let path = at(CWD_FD, unsafe { string(ptr, len) }?);
    take(call(Request::Chdir { path })?.unit())
  })())
  .cast_unsigned()
}

/// libpocket's `getcwd`: stores the working directory's length at `out` and,
/// when it fits in `size` bytes, copies it (without a NUL) to `ptr`.
#[unsafe(no_mangle)]
pub(crate) extern "C" fn __pocket_getcwd(ptr: u32, size: u32, out: u32) -> u32 {
  code((|| {
    let cwd = take(call(Request::Cwd)?.path())?;
    // SAFETY: `out` is the 4-byte output libpocket passed.
    unsafe { put(out, count(cwd.len())?.to_le_bytes()) };
    if cwd.len() > size as usize {
      return Err(RANGE);
    }
    // SAFETY: `ptr` is the `size`-byte buffer libpocket passed, and the
    // working directory fits in it (checked above).
    unsafe { write(ptr, cwd.as_bytes()) };
    Ok(())
  })())
  .cast_unsigned()
}
