//! WASI preview1's numbers and struct layouts, in one place for both of its
//! implementations: `pocket-wasi` serves preview1 to foreign binaries from the
//! host, and `pocket-quickjs` serves it to its own libc inside the engine over
//! `pocket_v1`.

use crate::{
  Clock, Errno, Fd, Kernel, Kind, Metadata, OpenFlags, Reply, Request, SysResult,
  Timestamp, Whence,
};

/// A preview1 call's outcome: its result, or the errno it returns.
pub type Status<T = ()> = Result<T, u16>;

/// `EBADF`: not an open descriptor, or not one that allows the call.
pub const BADF: u16 = Errno::Ebadf.wasi();
pub const FAULT: u16 = 21;
/// `EINVAL`: an argument the call can't take.
pub const INVAL: u16 = Errno::Einval.wasi();
/// `EIO`: the call failed for a reason the guest can't act on.
pub const IO: u16 = Errno::Eio.wasi();
/// `ENOSYS`: a call that isn't implemented.
pub const NOSYS: u16 = Errno::Enosys.wasi();
pub const NOTSUP: u16 = 58;
pub const OVERFLOW: u16 = 61;
pub const RANGE: u16 = 68;

/// wasi-libc's `AT_FDCWD` (-2), which no real descriptor takes. libpocket
/// passes it as the directory of a `path_*` call to resolve the path against
/// the process's working directory, as the kernel keeps it.
pub const CWD_FD: u32 = 0xFFFF_FFFE;

/// Every right: the kernel checks access, so fds claim all of them.
pub(crate) const RIGHTS: u64 = 0x1FFF_FFFF;
pub const FDFLAGS_APPEND: u16 = 1;
pub const LOOKUP_FOLLOW: u32 = 1;

const RIGHT_FD_READ: u64 = 1 << 1;
const RIGHT_FD_WRITE: u64 = 1 << 6;
const RIGHT_FD_READDIR: u64 = 1 << 14;
const OFLAGS_CREAT: u32 = 1;
const OFLAGS_DIRECTORY: u32 = 2;
const OFLAGS_EXCL: u32 = 4;
const OFLAGS_TRUNC: u32 = 8;

pub fn filetype(kind: Kind) -> u8 {
  match kind {
    Kind::Pipe => 0,
    Kind::Stream => 2,
    Kind::Directory => 3,
    Kind::File => 4,
    Kind::Symlink => 7,
  }
}

pub fn nanos(time: Timestamp) -> u64 {
  u64::try_from(time.as_nanos()).unwrap_or(u64::MAX)
}

/// The kernel clock behind a preview1 clock id; both CPU-time clocks read the
/// monotonic one.
pub fn clock(id: u32) -> Option<Clock> {
  match id {
    0 => Some(Clock::Realtime),
    1..=3 => Some(Clock::Monotonic),
    _ => None,
  }
}

pub fn whence(value: u32) -> Option<Whence> {
  match value {
    0 => Some(Whence::Start),
    1 => Some(Whence::Current),
    2 => Some(Whence::End),
    _ => None,
  }
}

/// The kernel flags for a `path_open`. A request for no read or write rights
/// opens for reading.
pub fn open_flags(lookup: u32, oflags: u32, rights: u64, fdflags: u32) -> OpenFlags {
  let write = rights & RIGHT_FD_WRITE != 0;
  OpenFlags {
    read: rights & (RIGHT_FD_READ | RIGHT_FD_READDIR) != 0 || !write,
    write,
    create: oflags & OFLAGS_CREAT != 0,
    exclusive: oflags & OFLAGS_EXCL != 0,
    truncate: oflags & OFLAGS_TRUNC != 0,
    append: fdflags & u32::from(FDFLAGS_APPEND) != 0,
    directory: oflags & OFLAGS_DIRECTORY != 0,
    no_follow: lookup & LOOKUP_FOLLOW == 0,
  }
}

/// A `filestat`. Files with no access time report their modification time.
pub fn filestat(metadata: &Metadata) -> [u8; 64] {
  let mut out = [0; 64];
  out[..8].copy_from_slice(&metadata.dev.to_le_bytes());
  out[8..16].copy_from_slice(&metadata.ino.to_le_bytes());
  out[16] = filetype(metadata.kind);
  out[24..32].copy_from_slice(&u64::from(metadata.nlink).to_le_bytes());
  out[32..40].copy_from_slice(&metadata.size.to_le_bytes());
  let accessed = metadata.accessed.unwrap_or(metadata.modified);
  out[40..48].copy_from_slice(&nanos(accessed).to_le_bytes());
  out[48..56].copy_from_slice(&nanos(metadata.modified).to_le_bytes());
  out[56..].copy_from_slice(&nanos(metadata.changed).to_le_bytes());
  out
}

/// An `fdstat` with every right.
pub fn fdstat(kind: Kind, fdflags: u16) -> [u8; 24] {
  let mut out = [0; 24];
  out[0] = filetype(kind);
  out[2..4].copy_from_slice(&fdflags.to_le_bytes());
  out[8..16].copy_from_slice(&RIGHTS.to_le_bytes());
  out[16..].copy_from_slice(&RIGHTS.to_le_bytes());
  out
}

/// The `prestat` of a preopened directory whose name is `name_len` bytes.
pub fn prestat(name_len: u32) -> [u8; 8] {
  let mut out = [0; 8];
  out[4..].copy_from_slice(&name_len.to_le_bytes());
  out
}

/// The path of the one preopened directory.
pub const ROOT: &str = "/";

/// Opens the `/` preopen through `kernel`. A kernel with no files answers
/// ENOSYS, and there is no preopen: `None`. Any other failure is the
/// kernel's error.
pub fn open_root(kernel: &mut (impl Kernel + ?Sized)) -> SysResult<Option<Fd>> {
  let opened = kernel
    .block(Request::Open {
      path: ROOT.into(),
      flags: OpenFlags {
        read: true,
        directory: true,
        ..OpenFlags::default()
      },
      mode: 0,
    })
    .and_then(Reply::fd);
  match opened {
    Ok(fd) => Ok(Some(fd)),
    Err(error) if error.errno == Errno::Enosys => Ok(None),
    Err(error) => Err(error),
  }
}

/// `result` with its error as a preview1 errno.
pub fn take<T>(result: SysResult<T>) -> Status<T> {
  result.map_err(|error| error.errno.wasi())
}

/// Like [`take`] for a call on `fd`, where the kernel's ENOSYS on a standard
/// stream means the stream isn't there: BADF.
pub fn stdio<T>(fd: Fd, result: SysResult<T>) -> Status<T> {
  match result {
    Err(error) if error.errno == Errno::Enosys && fd <= 2 => Err(BADF),
    result => take(result),
  }
}

/// A length as the `u32` preview1 stores it, or OVERFLOW: the one answer for
/// every count that doesn't fit.
pub fn count<T: TryInto<u32>>(value: T) -> Status<u32> {
  value.try_into().map_err(|_| OVERFLOW)
}

/// The return value of a preview1 function with no result of its own.
pub fn code(status: Status) -> i32 {
  match status {
    Ok(()) => 0,
    Err(errno) => i32::from(errno),
  }
}
