use std::ops::Range;

use pocket_abi::{
  DirEntry, Effect, Errno, Kind, MAX_FILE_SIZE, Metadata, MountCaps, MountFeatures,
  RemoveKind, RenameMode, SysError, SysResult, TimeSet,
};

use pocket_contracts::{VmBuffer, VmBytes};

use crate::Op;

/// Where a filesystem gets the time for the timestamps it writes.
pub type WallClock = std::sync::Arc<dyn Fn() -> pocket_abi::Timestamp + Send + Sync>;

/// A file, directory or symlink in one [`FileSystem`], named by a number the
/// filesystem chooses. An id is meaningful only to the filesystem that gave
/// it out, and only until the node is removed. The root directory's id is
/// [`FileSystem::root`].
///
/// An id names what a node is, not how it was reached: every name that
/// [`lookup`](FileSystem::lookup) resolves to the same file, whether through
/// a hard link or under another spelling the filesystem matches, such as
/// `KEY` for `key`, gives the same id. The kernel relies on this to know a
/// directory a mount hides however the guest reaches it.
pub type NodeId = u64;

/// How much of a file to ask [`FileSystem::read`] for at a time when reading
/// the whole of it.
pub const FILE_READ_CHUNK: u32 = 1 << 20;

/// The error for a node id the filesystem no longer has.
pub fn stale(node: NodeId) -> SysError {
  SysError::new(Errno::Estale, format!("node {node} no longer exists"))
}

/// The attributes [`FileSystem::setattr`] changes. A field left `None` is
/// left as it is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Attr {
  pub mode: Option<u32>,
  pub atime: Option<TimeSet>,
  pub mtime: Option<TimeSet>,
  pub size: Option<u64>,
  /// The change time to record instead of now. Guests can't set a change
  /// time; this is for a layer that rewrites a file without the guest
  /// changing it, and wants the time to say so. Backends that can't set it
  /// ignore it.
  pub changed: Option<TimeSet>,
}

/// The bytes `offset..offset + len` of a file, checked against
/// [`MAX_FILE_SIZE`]. A write calls this before it resizes anything, and a
/// truncate to `size` calls it as `span(0, size)` and takes the end, so a
/// guest-chosen offset or size fails with `EFBIG` instead of asking the host
/// for that much memory, or overflowing.
pub fn span(offset: u64, len: u64) -> SysResult<Range<usize>> {
  let too_big = || SysError::new(Errno::Efbig, "the file would be too large");
  let end = offset.checked_add(len).ok_or_else(too_big)?;
  if end > MAX_FILE_SIZE {
    return Err(too_big());
  }
  let start = usize::try_from(offset).map_err(|_| too_big())?;
  let end = usize::try_from(end).map_err(|_| too_big())?;
  Ok(start..end)
}

/// One page of a directory listing: its entries, and the cursor to pass to
/// [`FileSystem::readdir`] for the next page, or `None` after the last.
pub type Page = (Vec<DirEntry>, Option<String>);

/// What [`FileSystem::replace`] did: replaced the file, whose node it gives,
/// or declined, giving the bytes back, still charged, for the caller to
/// write another way.
#[derive(Debug)]
pub enum Replaced {
  Done(NodeId),
  Declined(VmBytes),
}

/// A tree of files a sandbox mounts, in the terms of an inode filesystem: a
/// call names nodes by [`NodeId`] and a directory entry by its directory and
/// name, and paths are the kernel's business. Every call returns an [`Op`],
/// which is either done already or a future, so a backend that does I/O
/// doesn't have to block.
///
/// Only [`caps`](Self::caps), [`root`](Self::root), `lookup`, `parent`,
/// `getattr`, `create`, `read` and `write` are required. Most of the rest,
/// `readdir` among them, default to failing with `ENOSYS`, and a few that
/// can safely do nothing, such as `sync`, default to doing nothing. So a
/// backend implements what it supports, and its
/// [`features`](Self::features) say what a program can expect of it. A
/// filesystem that is also a [`Txn`](crate::Txn) has versions to commit.
///
/// Errors are POSIX ones, as a program would see them: `ENOENT` for a name
/// that isn't there, `EEXIST` for one that is, `ENOTDIR`, `EISDIR`,
/// `ENOTEMPTY` and so on. The `pocket-conformance` suite checks backends
/// against them.
pub trait FileSystem: Send + Sync {
  /// What the filesystem promises about reads, writes, forks and commits.
  fn caps(&self) -> MountCaps;

  /// What the filesystem can represent: symlinks, hard links, exec bits, case
  /// sensitivity and so on. The default is a full POSIX filesystem.
  fn features(&self) -> MountFeatures {
    MountFeatures::default()
  }

  /// Whether a node's id names the same node after the tree is checked out
  /// or restored again, in this process or another: true for a backend that
  /// keeps ids in its versions, as `Memory` does, and false for one that
  /// numbers nodes as it loads them. A draft or checkpoint names an open
  /// file by its id on a mount where this holds, and by its path otherwise.
  fn stable_ids(&self) -> bool {
    false
  }

  /// Whether its calls can block their thread, as ones to a local disk do.
  /// A sandbox wraps such a filesystem in an [`Offload`](crate::Offload), so
  /// its calls run on a [`BlockingPool`](crate::BlockingPool) instead of the
  /// thread that serves other work.
  fn blocking(&self) -> bool {
    false
  }

  /// The root directory.
  fn root(&self) -> NodeId;

  /// The node called `name` in directory `dir`, or `ENOENT`.
  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId>;

  /// The directory `dir` is in, and its name there, or `None` for the root.
  fn parent(&self, dir: NodeId) -> Op<Option<(NodeId, String)>>;

  /// The node's metadata.
  fn getattr(&self, node: NodeId) -> Op<Metadata>;

  /// The node's kind. The default reads it from [`getattr`](Self::getattr).
  fn kind(&self, node: NodeId) -> Op<Kind> {
    match self.getattr(node) {
      Op::Ready(result) => Op::Ready(result.map(|metadata| metadata.kind)),
      Op::Later(future) => {
        Op::later(async move { future.await.map(|metadata| metadata.kind) })
      }
    }
  }

  /// Makes a file or directory called `name` in `dir`, with permission bits
  /// `mode`. If `name` already exists, `exclusive` fails with `EEXIST`, and
  /// otherwise the existing node is returned as it is.
  fn create(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<NodeId>;

  /// Makes a symlink called `name` in `dir` that points to `target`.
  fn symlink(&self, _dir: NodeId, name: &str, _target: &str) -> Op<NodeId> {
    unsupported(format_args!("symlinking {name}"))
  }

  /// The path a symlink points to.
  fn readlink(&self, _node: NodeId) -> Op<String> {
    unsupported("reading symlinks")
  }

  /// Adds a hard link to `node` called `name` in `dir`.
  fn link(&self, _node: NodeId, _dir: NodeId, name: &str) -> Op<()> {
    unsupported(format_args!("hard linking {name}"))
  }

  /// Up to `len` bytes of the file from `offset`: fewer at the end of the
  /// file, none past it.
  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>>;

  /// Writes `data` at `offset`, extending the file with zeros if the offset
  /// is past its end, and returns how many bytes it wrote.
  ///
  /// `data` comes charged to the budget of whoever wrote it, and stays
  /// charged as long as the filesystem holds it: a backend that waits
  /// before it writes, for a thread or for the network, keeps `data` until
  /// the write is done, and one that keeps the bytes as file contents
  /// copies them into memory it counts itself, or moves the charge.
  fn write(&self, node: NodeId, offset: u64, data: VmBytes) -> Op<u64>;

  /// Writes all of `data` at the end of the file in one step, so appends that
  /// run at once never land on the same offset (POSIX `O_APPEND`). Returns the
  /// offset the data starts at. `data` is held as [`write`](Self::write)
  /// holds it.
  fn append(&self, _node: NodeId, _data: VmBytes) -> Op<u64> {
    unsupported("appending")
  }

  /// Changes the attributes `attr` sets: permission bits, times, or size,
  /// which truncates or extends the file.
  fn setattr(&self, _node: NodeId, _attr: Attr) -> Op<()> {
    unsupported("changing attributes")
  }

  /// One page of `dir`'s entries after `cursor`, name order, at most
  /// `limit` of them, with the cursor for the next page if there is one.
  /// `limit` is at least 1: the sandbox clamps it where it serves a
  /// `Readdir`, so a backend needn't.
  fn readdir(&self, _dir: NodeId, _cursor: Option<String>, _limit: u32) -> Op<Page> {
    unsupported("listing directories")
  }

  /// Moves the entry `from`, a directory and a name, to `to`. `mode` says
  /// whether an existing `to` is replaced, refused or exchanged.
  fn rename(
    &self,
    (_, from): (NodeId, &str),
    _to: (NodeId, &str),
    _mode: RenameMode,
  ) -> Op<()> {
    unsupported(format_args!("renaming {from}"))
  }

  /// Removes the entry `name` from `dir`: a file, an empty directory, or a
  /// directory and everything in it, as `kind` says. A node that is still
  /// [open](Self::open) lives on, unnamed, until the last
  /// [`forget`](Self::forget).
  fn unlink(&self, _dir: NodeId, name: &str, _kind: RemoveKind) -> Op<()> {
    unsupported(format_args!("removing {name}"))
  }

  /// Sets the whole contents of the file `name` in `dir` to `data` in one
  /// step, making it with `mode` if it isn't there, and returns its node. A
  /// backend that can do this without a window in which the file is half
  /// written should; one that can't gives `data` back as
  /// [`Replaced::Declined`], and the caller writes a temporary file and
  /// renames it over the name instead. `data` is held as
  /// [`write`](Self::write) holds it. The default declines.
  fn replace(
    &self,
    _dir: NodeId,
    _name: &str,
    data: VmBytes,
    _mode: u32,
  ) -> Op<Replaced> {
    Op::ok(Replaced::Declined(data))
  }

  /// Counts one more open handle on `node`. A node that is open when its
  /// last name is removed stays readable until it's closed. Each `open` is
  /// paired with a [`forget`](Self::forget).
  fn open(&self, _node: NodeId) -> Op<()> {
    Op::ok(())
  }

  /// Drops one open handle on `node`, so a node with no name and no handle
  /// can be freed.
  fn forget(&self, _node: NodeId) {}

  /// Opens an independent, nonblocking lock owner for this node.
  fn lock_handle(&self, _node: NodeId) -> SysResult<Box<dyn crate::FileLock>> {
    Err(SysError::unsupported("file locks on this filesystem"))
  }

  /// Claims exclusive locking access for a cached filesystem view.
  fn lock_view(&self) -> SysResult<std::sync::Arc<dyn crate::FileLockView>> {
    Err(SysError::unsupported(
      "file locking views on this filesystem",
    ))
  }

  /// Hands the filesystem the sandbox's realtime clock, once, as the sandbox
  /// is built. A backend that stamps times itself, as `Memory` does, should
  /// use it instead of the system clock, so virtual time and replays see the
  /// same timestamps. A backend whose times come from elsewhere, such as a
  /// host directory, can ignore it.
  fn set_clock(&self, _clock: WallClock) {}

  /// Classifies controls without executing them; undeclared controls are immediate.
  fn control_effect(
    &self,
    _node: NodeId,
    _name: &str,
    _value: Option<&pocket_abi::Json>,
  ) -> SysResult<Effect> {
    Ok(Effect::Immediate { idempotent: false })
  }

  /// Reads (`value` is `None`) or sets a named control on this filesystem,
  /// addressed through `node`: a channel for metadata that isn't file
  /// contents, such as the message for the next commit. Backends choose their
  /// own names, prefixed with the backend's name (`git.commit.message`), and
  /// return the current value when reading. A control that belongs in a
  /// version should live in the working state, so abort and checkout drop it
  /// along with the files. `value` is the guest's JSON text, charged to its
  /// budget while the filesystem holds it.
  fn control(
    &self,
    _node: NodeId,
    name: &str,
    _value: Option<VmBuffer<pocket_abi::Json>>,
  ) -> Op<serde_json::Value> {
    unsupported(format_args!("the control {name:?}"))
  }

  /// Makes what was written to `node` durable. The default does nothing,
  /// which is right for a filesystem that is as durable as it gets.
  fn sync(&self, _node: NodeId) -> Op<()> {
    Op::ok(())
  }
}

fn unsupported<T>(what: impl std::fmt::Display) -> Op<T> {
  Op::err(SysError::unsupported(what))
}
