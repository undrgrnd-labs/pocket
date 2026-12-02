use std::collections::HashMap;
use std::ffi::OsStr;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::os::fd::{AsFd, BorrowedFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, RwLock};

use pocket_abi::{
  DirEntry, Errno, Kind, LockScope, Metadata, MountCaps, MountFeatures, OWNER,
  RemoveKind, RenameMode, SysError, SysResult, TimeSet, Timestamp, lock, mode,
};
use pocket_contracts::VmBytes;
use rustix::fs::{
  AtFlags, FileType, Mode, OFlags, RenameFlags, Stat, Timespec, Timestamps,
};
use rustix::io::Errno as HostErrno;

use crate::Op;
use crate::fs::{Attr, FileSystem, NodeId, Page, span, stale};
use crate::txn::Txn;

const ROOT: NodeId = 1;

/// What a host file is, whatever it's called and however it's reached: its
/// device and inode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct Key {
  dev: u64,
  ino: u64,
}

impl Key {
  #[allow(
    clippy::cast_sign_loss,
    clippy::unnecessary_cast,
    reason = "dev_t is signed on some hosts; only equality matters"
  )]
  fn of(stat: &Stat) -> Self {
    Self {
      dev: stat.st_dev as u64,
      ino: stat.st_ino as u64,
    }
  }
}

/// Where a node was last found: a name in a directory. It is a route to the
/// node's file, not the file itself; every use checks that the route still
/// leads to [`key`](Self::key).
#[derive(Debug)]
struct Entry {
  parent: NodeId,
  name: String,
  key: Key,
}

/// The host files the guest has reached, one node each: every name for a
/// file, under any spelling the host matches and through any hard link, is
/// the same node.
#[derive(Debug)]
struct Table {
  nodes: HashMap<NodeId, Entry>,
  by_key: HashMap<Key, NodeId>,
  next: NodeId,
}

impl Table {
  fn new(root: Key) -> Self {
    let mut table = Self {
      nodes: HashMap::new(),
      by_key: HashMap::new(),
      next: ROOT + 1,
    };
    table.nodes.insert(
      ROOT,
      Entry {
        parent: ROOT,
        name: String::new(),
        key: root,
      },
    );
    table.by_key.insert(root, ROOT);
    table
  }

  /// The node for the file `key`, just found as `name` in `parent`, which
  /// becomes its route.
  fn found(&mut self, parent: NodeId, name: &str, key: Key) -> NodeId {
    if let Some(&node) = self.by_key.get(&key) {
      if node != ROOT
        && let Some(entry) = self.nodes.get_mut(&node)
      {
        entry.parent = parent;
        if entry.name != name {
          name.clone_into(&mut entry.name);
        }
      }
      return node;
    }
    let node = self.next;
    self.next += 1;
    self.nodes.insert(
      node,
      Entry {
        parent,
        name: name.to_owned(),
        key,
      },
    );
    self.by_key.insert(key, node);
    node
  }

  /// The names from the root to `node`, and the file they should lead to.
  fn route(&self, node: NodeId) -> SysResult<(Vec<String>, Key)> {
    let key = self.nodes.get(&node).ok_or_else(|| stale(node))?.key;
    let mut names = Vec::new();
    let mut at = node;
    while at != ROOT {
      let entry = self.nodes.get(&at).ok_or_else(|| stale(node))?;
      names.push(entry.name.clone());
      at = entry.parent;
      // Routes recorded before the host moved directories around can loop.
      if names.len() > self.nodes.len() {
        return Err(stale(node));
      }
    }
    names.reverse();
    Ok((names, key))
  }

  /// Drops the node for the file `key`, and, for a directory, every node
  /// whose route ran through it.
  fn forget(&mut self, key: Key, directory: bool) {
    let Some(node) = self.by_key.get(&key).copied() else {
      return;
    };
    if node == ROOT {
      return;
    }
    self.by_key.remove(&key);
    self.nodes.remove(&node);
    if !directory {
      return;
    }
    loop {
      let orphans: Vec<(NodeId, Key)> = self
        .nodes
        .iter()
        .filter(|(id, entry)| **id != ROOT && !self.nodes.contains_key(&entry.parent))
        .map(|(id, entry)| (*id, entry.key))
        .collect();
      if orphans.is_empty() {
        return;
      }
      for (id, key) in orphans {
        self.nodes.remove(&id);
        self.by_key.remove(&key);
      }
    }
  }
}

/// How many host files one mount keeps open at a time. The guest decides how
/// many files it opens, but the host process has a limit on descriptors that
/// every mount, socket and store shares.
const HELD: usize = 64;

/// A host file kept open while the guest has the node open. Its own lock
/// serializes the seek and the read or write, so I/O on different files in
/// one mount runs side by side.
#[derive(Debug)]
struct Handle {
  file: Arc<Mutex<File>>,
  opens: usize,
  readable: bool,
  writable: bool,
  /// `Held::clock` when this handle was last used; the smallest is evicted.
  used: u64,
}

/// The open host files, at most `limit`. A node whose file was evicted is
/// reached by its route, like a node that was never held.
#[derive(Debug)]
struct Held {
  handles: HashMap<NodeId, Handle>,
  clock: u64,
  limit: usize,
}

impl Held {
  fn tick(&mut self) -> u64 {
    self.clock += 1;
    self.clock
  }

  fn available(&self) -> bool {
    self.handles.len() < self.limit
      || self.handles.values().any(|handle| handle.opens == 0)
  }

  fn reopen(&mut self, node: NodeId) -> bool {
    let clock = self.tick();
    if let Some(handle) = self.handles.get_mut(&node) {
      handle.opens += 1;
      handle.used = clock;
      true
    } else {
      false
    }
  }
}

fn full() -> SysError {
  SysError::new(Errno::Emfile, "host directory has too many open files")
}

/// A directory on the host, as a [`FileSystem`].
///
/// A node is a host file, known by its device and inode, not by a path. Each
/// call reaches it from the root one name at a time, opening every directory
/// on the way without following a symlink, checks that it found the node's
/// own file, and then acts through that descriptor or on one name in it. So
/// a symlink on the host is only ever read, never followed (the sandbox
/// follows it, through its own mounts), a name the host matches under
/// another spelling is the same node as the one it matches, and a path
/// changed under a call fails with `ESTALE` rather than reaching another file.
pub struct HostDir {
  root: OwnedFd,
  table: Mutex<Table>,
  held: Mutex<Held>,
  /// Held shared while a symlink is judged and made, and exclusively while
  /// anything is renamed, so a symlink's depth can't change between being
  /// judged and being made.
  shape: RwLock<()>,
  writable: bool,
  /// Whether a guest may set a file's execute bits on the host. Off unless
  /// [`host_exec`](HostDir::host_exec) turns it on.
  host_exec: bool,
  case_sensitive: bool,
  /// Runs while a symlink is being made, after its target is judged.
  #[cfg(test)]
  judged: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl std::fmt::Debug for HostDir {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("HostDir")
      .field("root", &self.root)
      .field("writable", &self.writable)
      .field("host_exec", &self.host_exec)
      .field("case_sensitive", &self.case_sensitive)
      .finish_non_exhaustive()
  }
}

/// A file open on the host, with the route it was reached by.
struct Reached {
  fd: OwnedFd,
  /// How many directories below the root it is.
  depth: usize,
  path: PathBuf,
}

/// A node's own entry: the directory holding it, its name there, and what
/// the host holds under that name, checked to be the node's file. The root
/// is `.` in itself.
struct Place {
  dir: OwnedFd,
  name: String,
  stat: Stat,
  path: PathBuf,
}

/// How a directory is opened to reach or change what's in it: only to look
/// in it, and never through a symlink in its place.
fn through() -> OFlags {
  #[cfg(any(target_os = "linux", target_os = "android"))]
  let access = OFlags::PATH;
  #[cfg(not(any(target_os = "linux", target_os = "android")))]
  let access = OFlags::RDONLY;
  access | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC
}

/// How a file is opened to read or write it. Never blocking, so a FIFO the
/// host left in the directory can't stall the mount.
fn opened(access: OFlags) -> OFlags {
  access | OFlags::NOFOLLOW | OFlags::CLOEXEC | OFlags::NONBLOCK
}

fn joined(names: &[String]) -> PathBuf {
  if names.is_empty() {
    PathBuf::from(".")
  } else {
    names.iter().collect()
  }
}

/// A host error on `path`. The kernel's ELOOP and ESTALE keep their meaning,
/// which `std::io` has no kind for.
fn host(path: &Path, error: HostErrno) -> SysError {
  if error == HostErrno::LOOP {
    return SysError::new(
      Errno::Eloop,
      format!("{}: is a symbolic link", path.display()),
    );
  }
  if error == HostErrno::STALE {
    return moved(path);
  }
  if error == HostErrno::BUSY {
    return SysError::new(Errno::Ebusy, format!("{}: busy", path.display()));
  }
  io(path, &std::io::Error::from(error))
}

fn io(path: &Path, error: &std::io::Error) -> SysError {
  SysError::from_io(path, error)
}

fn moved(path: &Path) -> SysError {
  SysError::new(
    Errno::Estale,
    format!("{}: the host has another file there now", path.display()),
  )
}

/// `name` as one entry in a directory: not empty, `.` or `..`, and with no
/// `/` or NUL, so a call on it stays in that directory.
fn entry(name: &str) -> SysResult<&str> {
  if name.is_empty() || name == "." || name == ".." || name.contains(['/', '\0']) {
    return Err(SysError::invalid(format!(
      "{name:?}: not a name in a directory"
    )));
  }
  Ok(name)
}

fn kind_of(file_type: FileType) -> Kind {
  match file_type {
    FileType::Directory => Kind::Directory,
    FileType::Symlink => Kind::Symlink,
    _ => Kind::File,
  }
}

fn file_type(stat: &Stat) -> FileType {
  FileType::from_raw_mode(stat.st_mode)
}

/// `mode`'s permission bits as a host mode. The setuid, setgid and sticky
/// bits of a guest's mode don't reach the host, where a guest-made setuid
/// file would run as the host user.
#[allow(
  clippy::cast_possible_truncation,
  clippy::unnecessary_cast,
  reason = "0o777 fits every host's mode_t"
)]
fn perms(mode: u32) -> Mode {
  Mode::from_bits_truncate((mode & 0o777) as rustix::fs::RawMode)
}

/// A file time as a timestamp. A time before 1970 becomes the epoch, since a
/// [`Timestamp`] counts from there.
fn stamp(seconds: i64, nanos: i64) -> Timestamp {
  let (Ok(whole), Ok(fraction)) = (u128::try_from(seconds), u128::try_from(nanos)) else {
    return Timestamp::default();
  };
  Timestamp::from_nanos(whole * 1_000_000_000 + fraction)
}

#[allow(
  clippy::cast_possible_truncation,
  clippy::cast_possible_wrap,
  clippy::cast_sign_loss,
  clippy::unnecessary_cast,
  clippy::unnecessary_fallible_conversions,
  clippy::useless_conversion,
  reason = "stat's field types differ from host to host"
)]
fn metadata(stat: &Stat) -> Metadata {
  let modified = stamp(stat.st_mtime as i64, stat.st_mtime_nsec as i64);
  Metadata {
    kind: kind_of(file_type(stat)),
    size: u64::try_from(stat.st_size).unwrap_or(0),
    mode: u32::from(stat.st_mode) & mode::PERMS,
    ino: stat.st_ino as u64,
    dev: 0,
    nlink: u32::try_from(stat.st_nlink).unwrap_or(u32::MAX),
    uid: OWNER,
    gid: OWNER,
    modified,
    changed: modified,
    accessed: Some(stamp(stat.st_atime as i64, stat.st_atime_nsec as i64)),
    version: None,
  }
}

#[allow(
  clippy::cast_possible_truncation,
  clippy::cast_possible_wrap,
  clippy::useless_conversion,
  reason = "the host's nanosecond type is a C long"
)]
fn timespec(time: Option<TimeSet>) -> Timespec {
  let (seconds, nanos) = match time {
    None | Some(TimeSet::Omit) => (0, rustix::fs::UTIME_OMIT),
    Some(TimeSet::Now) => (0, rustix::fs::UTIME_NOW),
    Some(TimeSet::At(at)) => {
      let total = at.as_nanos();
      (
        i64::try_from(total / 1_000_000_000).unwrap_or(i64::MAX),
        (total % 1_000_000_000) as i64 as rustix::fs::Nsecs,
      )
    }
  };
  Timespec {
    tv_sec: seconds,
    tv_nsec: nanos,
  }
}

fn read_range(file: &mut File, offset: u64, len: u32) -> std::io::Result<Vec<u8>> {
  file.seek(SeekFrom::Start(offset))?;
  let mut bytes = Vec::new();
  Read::take(&mut *file, u64::from(len)).read_to_end(&mut bytes)?;
  Ok(bytes)
}

fn write_range(file: &mut File, offset: u64, data: &[u8]) -> std::io::Result<u64> {
  file.seek(SeekFrom::Start(offset))?;
  file.write_all(data)?;
  Ok(data.len() as u64)
}

/// Appends `data` at the end of `file`, returning where it starts, unless
/// that would take the file past [`MAX_FILE_SIZE`](pocket_abi::MAX_FILE_SIZE).
fn append_range(file: &mut File, data: &[u8]) -> std::io::Result<u64> {
  let start = file.seek(SeekFrom::End(0))?;
  if span(start, data.len() as u64).is_err() {
    return Err(std::io::ErrorKind::FileTooLarge.into());
  }
  file.write_all(data)?;
  Ok(start)
}

/// The entries of the directory `dir`, other than `.` and `..`, with the
/// kind the listing gives, which may be unknown.
fn entries(dir: BorrowedFd<'_>) -> rustix::io::Result<Vec<(Vec<u8>, FileType)>> {
  let readable = rustix::fs::openat(
    dir,
    ".",
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
    Mode::empty(),
  )?;
  let mut list = Vec::new();
  for entry in rustix::fs::Dir::new(readable)? {
    let entry = entry?;
    let name = entry.file_name().to_bytes();
    if name == b"." || name == b".." {
      continue;
    }
    list.push((name.to_vec(), entry.file_type()));
  }
  Ok(list)
}

/// The kind of `name` in `dir` as a listing gave it, asking the host when
/// the listing didn't say.
fn listed_kind(
  dir: BorrowedFd<'_>,
  name: &OsStr,
  listed: FileType,
) -> rustix::io::Result<FileType> {
  if listed == FileType::Unknown {
    Ok(file_type(&rustix::fs::statat(
      dir,
      name,
      AtFlags::SYMLINK_NOFOLLOW,
    )?))
  } else {
    Ok(listed)
  }
}

/// Removes `name` from `dir`, and everything under it if it's a directory,
/// without following a symlink anywhere.
fn remove_tree(dir: BorrowedFd<'_>, name: &OsStr) -> rustix::io::Result<()> {
  let sub = rustix::fs::openat(
    dir,
    name,
    OFlags::RDONLY | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC,
    Mode::empty(),
  )?;
  for (entry, listed) in entries(sub.as_fd())? {
    let entry = OsStr::from_bytes(&entry);
    if listed_kind(sub.as_fd(), entry, listed)? == FileType::Directory {
      remove_tree(sub.as_fd(), entry)?;
    } else {
      rustix::fs::unlinkat(&sub, entry, AtFlags::empty())?;
    }
  }
  rustix::fs::unlinkat(dir, name, AtFlags::REMOVEDIR)
}

/// Whether a relative symlink target stays inside the mount when the link sits
/// in a directory `depth` levels below its root. The target may climb with
/// leading `..` components and then only descend: a `..` after a name climbs
/// from wherever that name leads on the host, which a symlink can put
/// anywhere, so it's refused. The check is by name only and never looks at
/// the host, so `depth` must be where the directory really is, as the route
/// it was just reached by says.
fn stays_inside(target: &Path, depth: usize) -> bool {
  let mut climbs = 0;
  let mut descended = false;
  for component in target.components() {
    match component {
      Component::CurDir => {}
      Component::Normal(_) => descended = true,
      Component::ParentDir if !descended => climbs += 1,
      Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
        return false;
      }
    }
  }
  climbs <= depth
}

fn leaves(path: &Path, target: &Path) -> SysError {
  SysError::denied(format!(
    "{}: symlink target {} leaves the host directory",
    path.display(),
    target.display()
  ))
}

fn swap_case(name: &str) -> String {
  name
    .chars()
    .flat_map(|character| {
      if character.is_lowercase() {
        character.to_uppercase().collect::<Vec<_>>()
      } else {
        character.to_lowercase().collect()
      }
    })
    .collect()
}

/// Whether the host matches names in `root` only as spelled. Judged by a
/// name in the root itself, so a root that is its own case-folding mount is
/// judged by its own rules, or, with no name to try, by the root's own name
/// in its parent.
fn case_sensitive(root: &OwnedFd, path: &Path) -> bool {
  let differs = |dir: BorrowedFd<'_>, name: &OsStr, other: &str| match (
    rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW),
    rustix::fs::statat(dir, other, AtFlags::SYMLINK_NOFOLLOW),
  ) {
    (Ok(original), Ok(swapped)) => Key::of(&original) != Key::of(&swapped),
    _ => true,
  };
  for (name, _) in entries(root.as_fd()).unwrap_or_default() {
    let Ok(name) = String::from_utf8(name) else {
      continue;
    };
    let swapped = swap_case(&name);
    if swapped != name {
      return differs(root.as_fd(), OsStr::new(&name), &swapped);
    }
  }
  let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
    return true;
  };
  let Some(swapped) = name.to_str().map(swap_case) else {
    return true;
  };
  if swapped.as_str() == name {
    return true;
  }
  match rustix::fs::open(parent, through(), Mode::empty()) {
    Ok(parent) => differs(parent.as_fd(), name, &swapped),
    Err(_) => true,
  }
}

impl HostDir {
  pub fn open(path: impl AsRef<Path>) -> SysResult<Self> {
    Self::new(path.as_ref(), false)
  }

  pub fn writable(path: impl AsRef<Path>) -> SysResult<Self> {
    Self::new(path.as_ref(), true)
  }

  fn new(path: &Path, writable: bool) -> SysResult<Self> {
    let root = rustix::fs::open(
      path,
      OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC,
      Mode::empty(),
    )
    .map_err(|error| host(path, error))?;
    let key = Key::of(&rustix::fs::fstat(&root).map_err(|error| host(path, error))?);
    let case_sensitive = case_sensitive(&root, path);
    Ok(Self {
      root,
      table: Mutex::new(Table::new(key)),
      held: Mutex::new(Held {
        handles: HashMap::new(),
        clock: 0,
        limit: HELD,
      }),
      shape: RwLock::new(()),
      writable,
      host_exec: false,
      case_sensitive,
      #[cfg(test)]
      judged: Mutex::new(None),
    })
  }

  /// Lets a guest set a file's execute bits on the host, so that `chmod +x`
  /// in the sandbox makes the host file executable too. Off by default: a
  /// file a guest made executable in a mounted directory would run outside
  /// the sandbox the next time a host tool reached it, such as a hook in a
  /// mounted git repository. A file the host made executable stays so, and
  /// directories keep their search bits either way.
  #[must_use]
  pub fn host_exec(mut self) -> Self {
    self.host_exec = true;
    self
  }

  /// `mode` as a regular file gets it on the host: without its execute bits
  /// unless [`host_exec`](Self::host_exec) is on.
  fn file_mode(&self, mode: u32) -> u32 {
    if self.host_exec { mode } else { mode & !0o111 }
  }

  fn table(&self) -> MutexGuard<'_, Table> {
    lock(&self.table)
  }

  fn held(&self) -> MutexGuard<'_, Held> {
    lock(&self.held)
  }

  /// Opens the file at `names` below the root, with `flags` for the last
  /// one, never following a symlink on the way or at the end.
  fn open_route(&self, names: &[String], flags: OFlags) -> rustix::io::Result<OwnedFd> {
    let Some((last, ancestors)) = names.split_last() else {
      return rustix::fs::openat(&self.root, ".", flags | OFlags::CLOEXEC, Mode::empty());
    };
    let flags = flags | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
      use rustix::fs::ResolveFlags;
      let resolve =
        ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS | ResolveFlags::NO_MAGICLINKS;
      match rustix::fs::openat2(&self.root, joined(names), flags, Mode::empty(), resolve)
      {
        // Kernels before 5.6, and sandboxes that filter the call, open one
        // name at a time instead.
        Err(HostErrno::NOSYS | HostErrno::PERM | HostErrno::INVAL) => {}
        done => return done,
      }
    }
    #[cfg(target_vendor = "apple")]
    match rustix::fs::openat(
      &self.root,
      joined(names),
      flags | OFlags::NOFOLLOW_ANY,
      Mode::empty(),
    ) {
      // A macOS too old to know the flag opens one name at a time instead.
      Err(HostErrno::INVAL) => {}
      done => return done,
    }
    let mut dir: Option<OwnedFd> = None;
    for name in ancestors {
      let at = dir.as_ref().map_or(self.root.as_fd(), AsFd::as_fd);
      dir = Some(rustix::fs::openat(
        at,
        name.as_str(),
        through(),
        Mode::empty(),
      )?);
    }
    let at = dir.as_ref().map_or(self.root.as_fd(), AsFd::as_fd);
    rustix::fs::openat(at, last.as_str(), flags, Mode::empty())
  }

  /// `node`'s own file, opened with `flags`, checked to be that file.
  fn reach(&self, node: NodeId, flags: OFlags) -> SysResult<Reached> {
    let (names, key) = self.table().route(node)?;
    let path = joined(&names);
    let fd = self
      .open_route(&names, flags)
      .map_err(|error| host(&path, error))?;
    let stat = rustix::fs::fstat(&fd).map_err(|error| host(&path, error))?;
    if Key::of(&stat) != key {
      return Err(moved(&path));
    }
    Ok(Reached {
      fd,
      depth: names.len(),
      path,
    })
  }

  /// The directory `node`, to act on the names in it.
  fn directory(&self, node: NodeId) -> SysResult<Reached> {
    self.reach(node, through())
  }

  fn place(&self, node: NodeId) -> SysResult<Place> {
    let (names, key) = self.table().route(node)?;
    let path = joined(&names);
    let (ancestors, name) = match names.split_last() {
      Some((last, ancestors)) => (ancestors, last.clone()),
      None => (&names[..], ".".to_owned()),
    };
    let dir = self
      .open_route(ancestors, through())
      .map_err(|error| host(&path, error))?;
    let stat = rustix::fs::statat(&dir, name.as_str(), AtFlags::SYMLINK_NOFOLLOW)
      .map_err(|error| host(&path, error))?;
    if Key::of(&stat) != key {
      return Err(moved(&path));
    }
    Ok(Place {
      dir,
      name,
      stat,
      path,
    })
  }

  /// The route to `node` for an error, or its id once it has none.
  fn named(&self, node: NodeId) -> PathBuf {
    match self.table().route(node) {
      Ok((names, _)) => joined(&names),
      Err(_) => PathBuf::from(format!("node {node}")),
    }
  }

  /// A host I/O error on a node, mapped the same way whether the node's file
  /// was held or reached by its route.
  fn fault(&self, node: NodeId, error: &std::io::Error) -> SysError {
    io(&self.named(node), error)
  }

  fn writes(&self) -> SysResult<()> {
    if self.writable {
      Ok(())
    } else {
      Err(SysError::read_only("host directory"))
    }
  }

  /// `node`'s file opened to read, or to write.
  fn file(&self, node: NodeId, write: bool) -> SysResult<File> {
    let access = if write {
      OFlags::WRONLY
    } else {
      OFlags::RDONLY
    };
    Ok(File::from(self.reach(node, opened(access))?.fd))
  }

  fn hold(&self, node: NodeId) -> SysResult<()> {
    if self.held().reopen(node) {
      return Ok(());
    }
    if file_type(&self.place(node)?.stat) != FileType::RegularFile {
      return Ok(());
    }
    {
      let mut held = self.held();
      if held.reopen(node) {
        return Ok(());
      }
      if !held.available() {
        return Err(full());
      }
    }
    // Opened outside the lock, so a slow open doesn't stall the mount.
    let writable = self
      .writable
      .then(|| self.reach(node, opened(OFlags::RDWR)).ok())
      .flatten();
    let (fd, readable, writable) = match writable {
      Some(reached) => (reached.fd, true, true),
      None => match self.reach(node, opened(OFlags::RDONLY)) {
        Ok(reached) => (reached.fd, true, false),
        // A file the host user can write but not read, such as one with
        // mode 0o200 or one just created with mode 0, is held write-only,
        // so an open for writing works as it does on the host.
        Err(error) if self.writable => match self.reach(node, opened(OFlags::WRONLY)) {
          Ok(reached) => (reached.fd, false, true),
          Err(_) => return Err(error),
        },
        Err(error) => return Err(error),
      },
    };
    self.keep(node, File::from(fd), readable, writable, 1)
  }

  /// Puts `file` in the held map for `node` with `opens` opens, unless an
  /// open of the node got there first, in which case that handle counts
  /// them instead.
  fn keep(
    &self,
    node: NodeId,
    file: File,
    readable: bool,
    writable: bool,
    opens: usize,
  ) -> SysResult<()> {
    let mut held = self.held();
    let clock = held.tick();
    if let Some(handle) = held.handles.get_mut(&node) {
      handle.opens += opens;
      handle.used = clock;
      return Ok(());
    }
    while held.handles.len() >= held.limit {
      let victim = held
        .handles
        .iter()
        .filter(|(_, handle)| handle.opens == 0)
        .min_by_key(|(_, handle)| handle.used)
        .map(|(node, _)| *node)
        .ok_or_else(full)?;
      held.handles.remove(&victim);
    }
    held.handles.insert(
      node,
      Handle {
        file: Arc::new(Mutex::new(file)),
        opens,
        readable,
        writable,
        used: clock,
      },
    );
    Ok(())
  }

  /// The host file held for `node`, if there is one that can do the job,
  /// marked as just used. The caller locks it after the map is unlocked.
  fn held_file(&self, node: NodeId, writing: bool) -> Option<Arc<Mutex<File>>> {
    let mut held = self.held();
    let clock = held.tick();
    let handle = held.handles.get_mut(&node)?;
    if (writing && !handle.writable) || (!writing && !handle.readable) {
      return None;
    }
    handle.used = clock;
    Some(Arc::clone(&handle.file))
  }

  /// The host file held for `node`, whatever it was opened for.
  fn held_any(&self, node: NodeId) -> Option<Arc<Mutex<File>>> {
    let held = self.held();
    held
      .handles
      .get(&node)
      .map(|handle| Arc::clone(&handle.file))
  }

  /// Sets the permission bits of `name` in `dir`, which must still be the
  /// file `key`, without following it if it's a symlink.
  fn set_mode(
    dir: BorrowedFd<'_>,
    name: &str,
    key: Key,
    mode: u32,
    path: &Path,
  ) -> SysResult<()> {
    let fault = |error| host(path, error);
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
      // Linux can't change a mode through a path-only descriptor, or without
      // following a symlink, so it goes through the descriptor's own entry in
      // /proc, which names exactly this file.
      use std::os::fd::AsRawFd;
      let fd = rustix::fs::openat(
        dir,
        name,
        OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
        Mode::empty(),
      )
      .map_err(fault)?;
      let stat = rustix::fs::fstat(&fd).map_err(fault)?;
      if Key::of(&stat) != key {
        return Err(moved(path));
      }
      if file_type(&stat) == FileType::Symlink {
        return Err(SysError::unsupported("changing a symlink's mode"));
      }
      rustix::fs::chmodat(
        rustix::fs::CWD,
        format!("/proc/self/fd/{}", fd.as_raw_fd()),
        perms(mode),
        AtFlags::empty(),
      )
      .map_err(fault)
    }
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    {
      if let Ok(fd) = rustix::fs::openat(dir, name, opened(OFlags::RDONLY), Mode::empty())
      {
        if Key::of(&rustix::fs::fstat(&fd).map_err(fault)?) != key {
          return Err(moved(path));
        }
        return rustix::fs::fchmod(&fd, perms(mode)).map_err(fault);
      }
      // A file the host user can't read, or a symlink, changed where it is.
      let stat =
        rustix::fs::statat(dir, name, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
      if Key::of(&stat) != key {
        return Err(moved(path));
      }
      rustix::fs::chmodat(dir, name, perms(mode), AtFlags::SYMLINK_NOFOLLOW)
        .map_err(fault)
    }
  }

  /// Fails with `EACCES` if putting `name` in `dir`, `from` directories
  /// below the root, `to` directories below it instead would leave a
  /// symlink, `name` itself or one anywhere under it, pointing out of the
  /// mount. A link's leading `..` components are judged from the directory it
  /// sits in, so a move to a shallower directory is checked link by link; a
  /// link that already pointed outside, as a host tool may have made it, is
  /// left alone. Nothing on the way is followed.
  fn moves_links_inside(
    dir: BorrowedFd<'_>,
    name: &str,
    (from, to): (usize, usize),
    path: &Path,
  ) -> SysResult<()> {
    if to >= from {
      return Ok(());
    }
    let shallower = from - to;
    let fault = |error| host(path, error);
    let origin = Rc::new(dir.try_clone_to_owned().map_err(|error| io(path, &error))?);
    let mut pending = vec![(origin, name.as_bytes().to_vec(), from)];
    while let Some((parent, name, depth)) = pending.pop() {
      let name = OsStr::from_bytes(&name);
      let stat =
        rustix::fs::statat(&*parent, name, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
      match file_type(&stat) {
        FileType::Symlink => {
          let link = rustix::fs::readlinkat(&*parent, name, Vec::new()).map_err(fault)?;
          let link = Path::new(OsStr::from_bytes(link.as_bytes()));
          if stays_inside(link, depth) && !stays_inside(link, depth - shallower) {
            return Err(leaves(&path.join(name), link));
          }
        }
        FileType::Directory => {
          let sub = Rc::new(
            rustix::fs::openat(&*parent, name, through(), Mode::empty())
              .map_err(fault)?,
          );
          for (entry, _) in entries(sub.as_fd()).map_err(fault)? {
            pending.push((Rc::clone(&sub), entry, depth + 1));
          }
        }
        _ => {}
      }
    }
    Ok(())
  }

  fn lookup_in(&self, dir: NodeId, name: &str) -> SysResult<NodeId> {
    let name = entry(name)?;
    let dir_fd = self.directory(dir)?;
    let path = dir_fd.path.join(name);
    let stat = rustix::fs::statat(&dir_fd.fd, name, AtFlags::SYMLINK_NOFOLLOW)
      .map_err(|error| host(&path, error))?;
    Ok(self.table().found(dir, name, Key::of(&stat)))
  }

  fn parent_of(&self, dir: NodeId) -> SysResult<Option<(NodeId, String)>> {
    let table = self.table();
    let entry = table.nodes.get(&dir).ok_or_else(|| stale(dir))?;
    if dir == ROOT {
      return Ok(None);
    }
    Ok(Some((entry.parent, entry.name.clone())))
  }

  fn stat(&self, node: NodeId) -> SysResult<Metadata> {
    // A held file is the node's own, even after its last name is gone.
    if let Some(file) = self.held_any(node) {
      let stat = rustix::fs::fstat(&*lock(&file))
        .map_err(|error| host(&self.named(node), error))?;
      return Ok(metadata(&stat));
    }
    Ok(metadata(&self.place(node)?.stat))
  }

  fn create_node(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> SysResult<NodeId> {
    self.writes()?;
    let name = entry(name)?;
    let at = self.directory(dir)?;
    let path = at.path.join(name);
    let fault = |error| host(&path, error);
    let existing = || -> SysResult<Stat> {
      rustix::fs::statat(&at.fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)
    };
    match kind {
      Kind::File => {
        let flags = opened(OFlags::RDWR | OFlags::CREATE | OFlags::EXCL);
        let host_mode = self.file_mode(mode);
        match rustix::fs::openat(&at.fd, name, flags, perms(host_mode)) {
          Ok(fd) => {
            // The mode as asked for, not as the host's umask left it.
            rustix::fs::fchmod(&fd, perms(host_mode)).map_err(fault)?;
            let stat = rustix::fs::fstat(&fd).map_err(fault)?;
            let node = self.table().found(dir, name, Key::of(&stat));
            if mode & 0o600 != 0o600 {
              // Its creator can still use it, as on the host.
              let _ = self.keep(node, File::from(fd), true, true, 0);
            }
            Ok(node)
          }
          Err(HostErrno::EXIST) if !exclusive => {
            let stat = existing()?;
            match file_type(&stat) {
              FileType::Directory => Err(SysError::is_directory(path.display())),
              FileType::Symlink => Err(SysError::new(
                Errno::Eloop,
                format!("{}: is a symbolic link", path.display()),
              )),
              _ => Ok(self.table().found(dir, name, Key::of(&stat))),
            }
          }
          Err(error) => Err(fault(error)),
        }
      }
      Kind::Directory => match rustix::fs::mkdirat(&at.fd, name, perms(mode)) {
        Ok(()) => {
          let stat = existing()?;
          Self::set_mode(at.fd.as_fd(), name, Key::of(&stat), mode, &path)?;
          Ok(self.table().found(dir, name, Key::of(&stat)))
        }
        Err(HostErrno::EXIST) if !exclusive => {
          let stat = existing()?;
          if file_type(&stat) != FileType::Directory {
            return Err(SysError::exists(path.display()));
          }
          Ok(self.table().found(dir, name, Key::of(&stat)))
        }
        Err(error) => Err(fault(error)),
      },
      other => Err(SysError::unsupported(format_args!(
        "creating a {other:?} in a host directory"
      ))),
    }
  }

  fn symlink_at(&self, dir: NodeId, name: &str, target: &str) -> SysResult<NodeId> {
    self.writes()?;
    let name = entry(name)?;
    let _shape = self.shape.read().unwrap_or_else(PoisonError::into_inner);
    let at = self.directory(dir)?;
    let path = at.path.join(name);
    // The link sits in `at`, so a target that climbs out of the mount would
    // make the host's own tools follow it out of the directory.
    if !stays_inside(Path::new(target), at.depth) {
      return Err(leaves(&path, Path::new(target)));
    }
    #[cfg(test)]
    if let Some(judged) = lock(&self.judged).take() {
      judged();
    }
    let fault = |error| host(&path, error);
    rustix::fs::symlinkat(target, &at.fd, name).map_err(fault)?;
    let stat =
      rustix::fs::statat(&at.fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
    Ok(self.table().found(dir, name, Key::of(&stat)))
  }

  fn read_link(&self, node: NodeId) -> SysResult<String> {
    let place = self.place(node)?;
    if file_type(&place.stat) != FileType::Symlink {
      return Err(SysError::invalid(format!(
        "{}: not a symbolic link",
        place.path.display()
      )));
    }
    let target = rustix::fs::readlinkat(&place.dir, place.name.as_str(), Vec::new())
      .map_err(|error| host(&place.path, error))?;
    Ok(String::from_utf8_lossy(target.as_bytes()).into_owned())
  }

  fn link_node(&self, node: NodeId, dir: NodeId, name: &str) -> SysResult<()> {
    self.writes()?;
    let name = entry(name)?;
    let _shape = self.shape.read().unwrap_or_else(PoisonError::into_inner);
    let source = self.place(node)?;
    let at = self.directory(dir)?;
    let path = at.path.join(name);
    if file_type(&source.stat) == FileType::Symlink {
      let from = source.path.components().count().saturating_sub(1);
      Self::moves_links_inside(
        source.dir.as_fd(),
        &source.name,
        (from, at.depth),
        &source.path,
      )?;
    }
    rustix::fs::linkat(
      &source.dir,
      source.name.as_str(),
      &at.fd,
      name,
      AtFlags::empty(),
    )
    .map_err(|error| host(&path, error))?;
    self.table().found(dir, name, Key::of(&source.stat));
    Ok(())
  }

  fn read_at(&self, node: NodeId, offset: u64, len: u32) -> SysResult<Vec<u8>> {
    if let Some(file) = self.held_file(node, false) {
      return read_range(&mut lock(&file), offset, len)
        .map_err(|error| self.fault(node, &error));
    }
    let mut file = self.file(node, false)?;
    read_range(&mut file, offset, len).map_err(|error| self.fault(node, &error))
  }

  fn write_at(&self, node: NodeId, offset: u64, data: &[u8]) -> SysResult<u64> {
    self.writes()?;
    // Before any I/O: a write far past the end makes a sparse file for free,
    // which a whole-file read would then copy into host memory.
    span(offset, data.len() as u64)?;
    if let Some(file) = self.held_file(node, true) {
      return write_range(&mut lock(&file), offset, data)
        .map_err(|error| self.fault(node, &error));
    }
    let mut file = self.file(node, true)?;
    write_range(&mut file, offset, data).map_err(|error| self.fault(node, &error))
  }

  fn append_to(&self, node: NodeId, data: &[u8]) -> SysResult<u64> {
    let at_end = |file: &mut File| append_range(file, data);
    self.writes()?;
    // The map stays locked across the seek and the write, so appends through
    // this filesystem don't interleave. This is the one place it's held over
    // I/O.
    let mut held = self.held();
    let clock = held.tick();
    if let Some(handle) = held.handles.get_mut(&node)
      && handle.writable
    {
      handle.used = clock;
      return at_end(&mut lock(&handle.file)).map_err(|error| self.fault(node, &error));
    }
    at_end(&mut self.file(node, true)?).map_err(|error| self.fault(node, &error))
  }

  fn set_attr(&self, node: NodeId, attr: &Attr) -> SysResult<()> {
    self.writes()?;
    let place = self.place(node)?;
    let fault = |error| host(&place.path, error);
    // Checked before anything changes, times included, so a refused truncate
    // leaves the file as it was.
    if let Some(size) = attr.size {
      span(0, size).map_err(|error| {
        SysError::new(
          error.errno,
          format!("{}: {}", place.path.display(), error.message),
        )
      })?;
    }
    if attr.atime.is_some() || attr.mtime.is_some() {
      let times = Timestamps {
        last_access: timespec(attr.atime),
        last_modification: timespec(attr.mtime),
      };
      rustix::fs::utimensat(
        &place.dir,
        place.name.as_str(),
        &times,
        AtFlags::SYMLINK_NOFOLLOW,
      )
      .map_err(fault)?;
    }
    if let Some(size) = attr.size {
      if let Some(file) = self.held_file(node, true) {
        lock(&file)
          .set_len(size)
          .map_err(|error| self.fault(node, &error))?;
      } else {
        let reached = self.reach(node, opened(OFlags::WRONLY))?;
        rustix::fs::ftruncate(&reached.fd, size).map_err(fault)?;
      }
    }
    if let Some(mode) = attr.mode {
      let mode = if file_type(&place.stat) == FileType::RegularFile {
        self.file_mode(mode)
      } else {
        mode
      };
      Self::set_mode(
        place.dir.as_fd(),
        &place.name,
        Key::of(&place.stat),
        mode,
        &place.path,
      )?;
    }
    Ok(())
  }

  fn list(&self, dir: NodeId, cursor: Option<&str>, limit: u32) -> SysResult<Page> {
    let at = self.directory(dir)?;
    let fault = |error| host(&at.path, error);
    let mut listed = Vec::new();
    for (name, kind) in entries(at.fd.as_fd()).map_err(fault)? {
      let kind =
        listed_kind(at.fd.as_fd(), OsStr::from_bytes(&name), kind).map_err(fault)?;
      let name = String::from_utf8(name).map_err(|_| {
        SysError::invalid(format!(
          "{}: directory entry name isn't UTF-8",
          at.path.display()
        ))
      })?;
      if cursor.is_some_and(|cursor| name.as_str() <= cursor) {
        continue;
      }
      listed.push(DirEntry {
        name,
        kind: kind_of(kind),
      });
    }
    listed.sort_by(|left, right| left.name.cmp(&right.name));
    let limit = limit.max(1) as usize;
    let next = (listed.len() > limit).then(|| listed[limit - 1].name.clone());
    listed.truncate(limit);
    Ok((listed, next))
  }

  fn rename_node(
    &self,
    (from_dir, from): (NodeId, &str),
    (to_dir, to): (NodeId, &str),
    mode: RenameMode,
  ) -> SysResult<()> {
    self.writes()?;
    let (from, to) = (entry(from)?, entry(to)?);
    let _shape = self.shape.write().unwrap_or_else(PoisonError::into_inner);
    let source = self.directory(from_dir)?;
    let target = self.directory(to_dir)?;
    let (from_path, to_path) = (source.path.join(from), target.path.join(to));
    let moving = rustix::fs::statat(&source.fd, from, AtFlags::SYMLINK_NOFOLLOW)
      .map_err(|error| host(&from_path, error))?;
    let replaced = match rustix::fs::statat(&target.fd, to, AtFlags::SYMLINK_NOFOLLOW) {
      Ok(stat) => Some(stat),
      Err(HostErrno::NOENT) => None,
      Err(error) => return Err(host(&to_path, error)),
    };
    let key = Key::of(&moving);
    // Two names for one file: the host leaves both, or, for one name the
    // host matches under another spelling, respells it.
    let same = replaced.as_ref().is_some_and(|stat| Key::of(stat) == key);
    let renamed = match mode {
      RenameMode::Replace => {
        if !same {
          Self::moves_links_inside(
            source.fd.as_fd(),
            from,
            (source.depth, target.depth),
            &from_path,
          )?;
        }
        rustix::fs::renameat(&source.fd, from, &target.fd, to)
      }
      RenameMode::NoReplace => {
        if replaced.is_some() {
          return Err(SysError::exists(to_path.display()));
        }
        Self::moves_links_inside(
          source.fd.as_fd(),
          from,
          (source.depth, target.depth),
          &from_path,
        )?;
        match rustix::fs::renameat_with(
          &source.fd,
          from,
          &target.fd,
          to,
          RenameFlags::NOREPLACE,
        ) {
          // A host filesystem without an atomic no-replace rename: nothing
          // was there a moment ago, and this mount's renames are serialized.
          Err(HostErrno::INVAL | HostErrno::NOSYS | HostErrno::NOTSUP) => {
            rustix::fs::renameat(&source.fd, from, &target.fd, to)
          }
          done => done,
        }
      }
      RenameMode::Exchange => {
        return Err(SysError::unsupported(
          "exchanging names in a host directory",
        ));
      }
    };
    renamed.map_err(|error| host(&to_path, error))?;
    let mut table = self.table();
    if let Some(replaced) = replaced
      && !same
    {
      table.forget(
        Key::of(&replaced),
        file_type(&replaced) == FileType::Directory,
      );
    }
    table.found(to_dir, to, key);
    Ok(())
  }

  fn unlink_node(&self, dir: NodeId, name: &str, kind: RemoveKind) -> SysResult<()> {
    self.writes()?;
    let name = entry(name)?;
    let at = self.directory(dir)?;
    let path = at.path.join(name);
    let fault = |error| host(&path, error);
    let stat =
      rustix::fs::statat(&at.fd, name, AtFlags::SYMLINK_NOFOLLOW).map_err(fault)?;
    let directory = file_type(&stat) == FileType::Directory;
    match (kind, directory) {
      (RemoveKind::File, true) => return Err(SysError::is_directory(path.display())),
      (RemoveKind::EmptyDir, false) => {
        return Err(SysError::not_directory(path.display()));
      }
      (RemoveKind::Recursive, true) => remove_tree(at.fd.as_fd(), OsStr::new(name)),
      (RemoveKind::EmptyDir, true) => {
        rustix::fs::unlinkat(&at.fd, name, AtFlags::REMOVEDIR)
      }
      (_, false) => rustix::fs::unlinkat(&at.fd, name, AtFlags::empty()),
    }
    .map_err(fault)?;
    self.table().forget(Key::of(&stat), directory);
    Ok(())
  }
}

impl FileSystem for HostDir {
  fn caps(&self) -> MountCaps {
    if self.writable {
      MountCaps::EXTERNAL
    } else {
      MountCaps::LIVE_READ_ONLY
    }
  }

  fn blocking(&self) -> bool {
    true
  }

  fn features(&self) -> MountFeatures {
    MountFeatures {
      case_sensitive: self.case_sensitive,
      hardlinks: self.writable,
      exclusive_create: if self.writable {
        LockScope::Global
      } else {
        LockScope::None
      },
      ..MountFeatures::default()
    }
  }

  fn root(&self) -> NodeId {
    ROOT
  }

  fn open(&self, node: NodeId) -> Op<()> {
    self.hold(node).into()
  }

  fn forget(&self, node: NodeId) {
    let mut held = self.held();
    if let Some(handle) = held.handles.get_mut(&node) {
      handle.opens = handle.opens.saturating_sub(1);
      if handle.opens == 0 {
        held.handles.remove(&node);
      }
    }
  }

  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId> {
    self.lookup_in(dir, name).into()
  }

  fn parent(&self, dir: NodeId) -> Op<Option<(NodeId, String)>> {
    self.parent_of(dir).into()
  }

  fn getattr(&self, node: NodeId) -> Op<Metadata> {
    self.stat(node).into()
  }

  fn create(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<NodeId> {
    self.create_node(dir, name, kind, mode, exclusive).into()
  }

  fn symlink(&self, dir: NodeId, name: &str, target: &str) -> Op<NodeId> {
    self.symlink_at(dir, name, target).into()
  }

  fn readlink(&self, node: NodeId) -> Op<String> {
    self.read_link(node).into()
  }

  fn link(&self, node: NodeId, dir: NodeId, name: &str) -> Op<()> {
    self.link_node(node, dir, name).into()
  }

  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    self.read_at(node, offset, len).into()
  }

  fn write(&self, node: NodeId, offset: u64, data: VmBytes) -> Op<u64> {
    self.write_at(node, offset, &data).into()
  }

  fn append(&self, node: NodeId, data: VmBytes) -> Op<u64> {
    self.append_to(node, &data).into()
  }

  fn setattr(&self, node: NodeId, attr: Attr) -> Op<()> {
    self.set_attr(node, &attr).into()
  }

  fn readdir(&self, dir: NodeId, cursor: Option<String>, limit: u32) -> Op<Page> {
    self.list(dir, cursor.as_deref(), limit).into()
  }

  fn rename(&self, from: (NodeId, &str), to: (NodeId, &str), mode: RenameMode) -> Op<()> {
    self.rename_node(from, to, mode).into()
  }

  fn unlink(&self, dir: NodeId, name: &str, kind: RemoveKind) -> Op<()> {
    self.unlink_node(dir, name, kind).into()
  }
}

impl Txn for HostDir {
  fn recovery_provider(&self) -> (String, u32) {
    ("pocket-vfs.host-dir".to_owned(), 1)
  }
}

#[cfg(test)]
mod tests {
  use std::sync::mpsc;
  use std::time::Duration;

  use pocket_abi::{Errno, MAX_FILE_SIZE};

  use super::*;

  fn mount() -> (tempfile::TempDir, HostDir) {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = HostDir::writable(dir.path()).expect("host dir");
    (dir, fs)
  }

  fn file(fs: &HostDir, dir: NodeId, name: &str) -> NodeId {
    fs.create(dir, name, Kind::File, 0o644, true)
      .wait()
      .expect("create")
  }

  fn held(fs: &HostDir) -> Vec<NodeId> {
    let mut nodes: Vec<_> = fs.held().handles.keys().copied().collect();
    nodes.sort_unstable();
    nodes
  }

  fn host_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
      .expect("metadata")
      .permissions()
      .mode()
      & 0o7777
  }

  #[test]
  fn setuid_setgid_and_sticky_bits_stay_off_the_host() {
    let dir = tempfile::tempdir().expect("tempdir");
    let fs = HostDir::writable(dir.path()).expect("host dir").host_exec();
    let root = fs.root();

    let created = fs
      .create(root, "tool", Kind::File, 0o7755, true)
      .wait()
      .unwrap();
    assert_eq!(host_mode(&dir.path().join("tool")), 0o755);

    fs.setattr(
      created,
      Attr {
        mode: Some(0o6777),
        ..Attr::default()
      },
    )
    .wait()
    .unwrap();
    assert_eq!(host_mode(&dir.path().join("tool")), 0o777);

    fs.create(root, "shared", Kind::Directory, 0o1777, true)
      .wait()
      .unwrap();
    assert_eq!(host_mode(&dir.path().join("shared")), 0o777);
  }

  #[test]
  fn a_guest_cannot_make_a_host_file_executable() {
    let (dir, fs) = mount();
    let root = fs.root();

    let created = fs
      .create(root, "hook", Kind::File, 0o755, true)
      .wait()
      .unwrap();
    assert_eq!(host_mode(&dir.path().join("hook")), 0o644);

    fs.setattr(
      created,
      Attr {
        mode: Some(0o777),
        ..Attr::default()
      },
    )
    .wait()
    .unwrap();
    assert_eq!(host_mode(&dir.path().join("hook")), 0o666);

    // Directories keep their search bits.
    fs.create(root, "hooks", Kind::Directory, 0o755, true)
      .wait()
      .unwrap();
    assert_eq!(host_mode(&dir.path().join("hooks")), 0o755);
  }

  #[test]
  fn a_host_executable_file_stays_executable() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, fs) = mount();
    let path = dir.path().join("build.sh");
    std::fs::write(&path, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();

    let node = fs.lookup(fs.root(), "build.sh").wait().unwrap();
    assert_eq!(fs.getattr(node).wait().unwrap().mode & 0o777, 0o755);
  }

  #[test]
  fn target_climbing_above_the_root_is_judged_by_name() {
    assert!(stays_inside(Path::new("x/y"), 0));
    assert!(stays_inside(Path::new("./x"), 0));
    assert!(stays_inside(Path::new("../x"), 1));
    assert!(stays_inside(Path::new("../../x"), 2));
    assert!(stays_inside(Path::new("./../x/./y"), 1));
    assert!(!stays_inside(Path::new(".."), 0));
    assert!(!stays_inside(Path::new("../x"), 0));
    assert!(!stays_inside(Path::new("../../x"), 1));
    assert!(!stays_inside(Path::new("a/../../x"), 0));
    assert!(!stays_inside(Path::new("/etc/passwd"), 3));
    // A `..` after a name climbs from where the name leads, which a symlink
    // can put anywhere.
    assert!(!stays_inside(Path::new("a/.."), 0));
    assert!(!stays_inside(Path::new("a/../x"), 5));
  }

  #[test]
  fn a_symlink_climbing_above_the_root_is_refused() {
    let (dir, fs) = mount();
    let root = fs.root();
    let sub = fs
      .create(root, "sub", Kind::Directory, 0o755, true)
      .wait()
      .unwrap();

    for (parent, name, target) in [
      (root, "up", "../outside"),
      (root, "deep", "a/../../outside"),
      (sub, "up2", "../../outside"),
      (sub, "abs", "/etc/passwd"),
      (sub, "back", "x/../.."),
    ] {
      let error = fs.symlink(parent, name, target).wait().unwrap_err();
      assert_eq!(error.errno, Errno::Eacces, "{target}: {error}");
    }
    assert!(!dir.path().join("up").exists());
    assert!(std::fs::symlink_metadata(dir.path().join("sub/up2")).is_err());

    for (parent, name, target) in [
      (root, "down", "sub/file"),
      (root, "dot", "./sub/."),
      (sub, "sibling", "../other"),
      (sub, "same", "file"),
    ] {
      let node = fs.symlink(parent, name, target).wait().unwrap();
      assert_eq!(fs.readlink(node).wait().unwrap(), target);
    }
  }

  #[test]
  fn opening_a_node_reports_why_its_file_cannot_be_held() {
    let (dir, fs) = mount();
    let root = fs.root();
    let gone = file(&fs, root, "gone");
    std::fs::remove_file(dir.path().join("gone")).unwrap();
    let error = fs.open(gone).wait().unwrap_err();
    assert_eq!(error.errno, Errno::Enoent);
    assert!(error.message.contains("gone"), "{error}");
    assert_eq!(held(&fs).len(), 0);

    let error = fs.open(9_999).wait().unwrap_err();
    assert_eq!(error.errno, Errno::Estale);

    // Directories need no host file, and aren't an error.
    fs.open(root).wait().unwrap();
    assert_eq!(held(&fs).len(), 0);
  }

  #[test]
  fn a_held_file_is_read_and_written_through_its_handle() {
    let (dir, fs) = mount();
    let root = fs.root();
    let node = file(&fs, root, "plain");
    std::fs::write(dir.path().join("plain"), b"abc").unwrap();
    fs.open(node).wait().unwrap();
    assert_eq!(fs.read(node, 0, 10).wait().unwrap(), b"abc");
    fs.forget(node);

    let read_only = HostDir::open(dir.path()).unwrap();
    let node = read_only.lookup(read_only.root(), "plain").wait().unwrap();
    read_only.open(node).wait().unwrap();
    assert_eq!(read_only.read(node, 1, 10).wait().unwrap(), b"bc");
  }

  #[test]
  fn active_files_stay_held_until_the_last_close() {
    let (_dir, fs) = mount();
    fs.held().limit = 3;
    let root = fs.root();
    let nodes: Vec<_> = (0..5).map(|n| file(&fs, root, &format!("f{n}"))).collect();

    for node in &nodes[..3] {
      fs.open(*node).wait().unwrap();
    }
    assert_eq!(held(&fs), &nodes[..3]);

    fs.open(nodes[0]).wait().unwrap();
    assert_eq!(fs.open(nodes[3]).wait().unwrap_err().errno, Errno::Emfile);
    fs.forget(nodes[0]);
    assert_eq!(fs.open(nodes[3]).wait().unwrap_err().errno, Errno::Emfile);
    fs.forget(nodes[0]);
    fs.open(nodes[3]).wait().unwrap();
    assert_eq!(held(&fs), [nodes[1], nodes[2], nodes[3]]);

    assert_eq!(
      fs.write(nodes[1], 0, VmBytes::unbudgeted(b"hi".to_vec()))
        .wait()
        .unwrap(),
      2
    );
    assert_eq!(fs.read(nodes[1], 0, 10).wait().unwrap(), b"hi");
    assert_eq!(
      fs.append(nodes[2], VmBytes::unbudgeted(b"x".to_vec()))
        .wait()
        .unwrap(),
      0
    );
    fs.forget(nodes[1]);
    fs.open(nodes[4]).wait().unwrap();
    assert_eq!(held(&fs), [nodes[2], nodes[3], nodes[4]]);
  }

  #[test]
  fn an_unlinked_open_file_survives_open_pressure() {
    let (_dir, fs) = mount();
    fs.held().limit = 2;
    let root = fs.root();
    let doomed = file(&fs, root, "doomed");
    fs.open(doomed).wait().unwrap();
    fs.write(doomed, 0, VmBytes::unbudgeted(b"still here".to_vec()))
      .wait()
      .unwrap();
    fs.unlink(root, "doomed", RemoveKind::File).wait().unwrap();

    for name in ["a", "b", "c"] {
      let node = file(&fs, root, name);
      fs.open(node).wait().unwrap();
      fs.forget(node);
    }
    assert!(held(&fs).contains(&doomed));
    assert_eq!(fs.read(doomed, 0, 100).wait().unwrap(), b"still here");
  }

  #[test]
  fn descriptor_pressure_preserves_open_files_after_unlink() {
    let (_dir, fs) = mount();
    fs.held().limit = 2;
    let root = fs.root();
    let first = file(&fs, root, "first");
    let second = file(&fs, root, "second");
    let extra = file(&fs, root, "extra");
    fs.open(first).wait().unwrap();
    fs.write(first, 0, VmBytes::unbudgeted(b"retained".to_vec()))
      .wait()
      .unwrap();
    fs.open(second).wait().unwrap();
    let admission = fs.open(extra).wait();
    fs.unlink(root, "first", RemoveKind::File).wait().unwrap();
    assert_eq!(fs.read(first, 0, 100).wait().unwrap(), b"retained");
    fs.write(first, 8, VmBytes::unbudgeted(b"!".to_vec()))
      .wait()
      .unwrap();
    assert_eq!(fs.getattr(first).wait().unwrap().size, 9);
    assert_eq!(fs.read(first, 0, 100).wait().unwrap(), b"retained!");
    assert_eq!(admission.unwrap_err().errno, Errno::Emfile);
    assert_eq!(held(&fs), [first, second]);
  }

  #[test]
  fn descriptor_pressure_preserves_replaced_open_files() {
    let (_dir, fs) = mount();
    fs.held().limit = 2;
    let root = fs.root();
    let target = file(&fs, root, "target");
    let other = file(&fs, root, "other");
    let replacement = file(&fs, root, "replacement");
    fs.open(target).wait().unwrap();
    fs.write(target, 0, VmBytes::unbudgeted(b"old".to_vec()))
      .wait()
      .unwrap();
    fs.write(replacement, 0, VmBytes::unbudgeted(b"new".to_vec()))
      .wait()
      .unwrap();
    fs.open(other).wait().unwrap();
    let admission = fs.open(replacement).wait();
    fs.rename((root, "replacement"), (root, "target"), RenameMode::Replace)
      .wait()
      .unwrap();
    assert_eq!(fs.read(target, 0, 100).wait().unwrap(), b"old");
    fs.write(target, 3, VmBytes::unbudgeted(b"!".to_vec()))
      .wait()
      .unwrap();
    assert_eq!(fs.getattr(target).wait().unwrap().size, 4);
    assert_eq!(fs.read(target, 0, 100).wait().unwrap(), b"old!");
    assert_eq!(fs.read(replacement, 0, 100).wait().unwrap(), b"new");
    assert_eq!(admission.unwrap_err().errno, Errno::Emfile);
    assert_eq!(held(&fs), [target, other]);
  }

  #[test]
  fn creation_handles_never_evict_active_opens() {
    let (dir, fs) = mount();
    fs.held().limit = 2;
    let root = fs.root();
    let create = |name| fs.create(root, name, Kind::File, 0, true).wait().unwrap();
    let first = create("first");
    let second = create("second");
    fs.read(first, 0, 1).wait().unwrap();
    let third = create("third");
    assert_eq!(held(&fs), [first, third]);
    assert!(!held(&fs).contains(&second));
    fs.open(first).wait().unwrap();
    fs.open(third).wait().unwrap();
    let extra = create("extra");
    assert_eq!(fs.open(extra).wait().unwrap_err().errno, Errno::Emfile);
    assert_eq!(held(&fs), [first, third]);
    fs.write(first, 0, VmBytes::unbudgeted(b"first".to_vec()))
      .wait()
      .unwrap();
    fs.write(third, 0, VmBytes::unbudgeted(b"third".to_vec()))
      .wait()
      .unwrap();
    assert_eq!(fs.read(first, 0, 100).wait().unwrap(), b"first");
    assert_eq!(fs.read(third, 0, 100).wait().unwrap(), b"third");
    assert!(dir.path().join("extra").exists());
  }

  #[test]
  fn concurrent_opens_cannot_exceed_the_handle_cap() {
    let (_dir, fs) = mount();
    fs.held().limit = 2;
    let root = fs.root();
    let nodes: Vec<_> = (0..16).map(|n| file(&fs, root, &format!("f{n}"))).collect();
    let fs = Arc::new(fs);
    let barrier = Arc::new(std::sync::Barrier::new(nodes.len()));
    let threads: Vec<_> = nodes
      .iter()
      .map(|&node| {
        let fs = Arc::clone(&fs);
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || {
          barrier.wait();
          (node, fs.open(node).wait())
        })
      })
      .collect();
    let results: Vec<_> = threads
      .into_iter()
      .map(|thread| thread.join().unwrap())
      .collect();
    assert_eq!(
      results.iter().filter(|(_, result)| result.is_ok()).count(),
      2
    );
    assert_eq!(held(&fs).len(), 2);
    for (node, result) in results {
      match result {
        Ok(()) => fs.forget(node),
        Err(error) => assert_eq!(error.errno, Errno::Emfile),
      }
    }
    assert_eq!(held(&fs), [] as [u64; 0]);
  }

  #[test]
  fn concurrent_opens_of_one_file_share_the_available_handle() {
    let (_dir, fs) = mount();
    fs.held().limit = 1;
    let node = file(&fs, fs.root(), "shared");
    let fs = Arc::new(fs);
    let barrier = Arc::new(std::sync::Barrier::new(16));
    let threads: Vec<_> = (0..16)
      .map(|_| {
        let fs = Arc::clone(&fs);
        let barrier = Arc::clone(&barrier);
        std::thread::spawn(move || {
          barrier.wait();
          fs.open(node).wait().unwrap();
        })
      })
      .collect();
    for thread in threads {
      thread.join().unwrap();
    }
    for _ in 0..15 {
      fs.forget(node);
      assert_eq!(held(&fs), [node]);
    }
    fs.forget(node);
    assert_eq!(held(&fs), [] as [u64; 0]);
  }

  #[test]
  fn a_busy_file_does_not_hold_up_another_in_the_mount() {
    let (_dir, fs) = mount();
    let root = fs.root();
    let busy = file(&fs, root, "busy");
    let free = file(&fs, root, "free");
    fs.open(busy).wait().unwrap();
    fs.open(free).wait().unwrap();

    // Stands in for a slow read or write that has `busy`'s file locked.
    let busy_file = fs.held_file(busy, false).unwrap();
    let guard = lock(&busy_file);

    let (done, finished) = mpsc::channel();
    std::thread::scope(|scope| {
      scope.spawn(|| {
        fs.write(free, 0, VmBytes::unbudgeted(b"data".to_vec()))
          .wait()
          .unwrap();
        assert_eq!(fs.read(free, 0, 4).wait().unwrap(), b"data");
        assert_eq!(
          fs.append(free, VmBytes::unbudgeted(b"!".to_vec()))
            .wait()
            .unwrap(),
          4
        );
        assert_eq!(fs.getattr(free).wait().unwrap().size, 5);
        done.send(()).unwrap();
      });
      finished
        .recv_timeout(Duration::from_secs(10))
        .expect("I/O on another file waited for the busy one");
    });

    // The busy file itself waits for its lock.
    let (done, finished) = mpsc::channel();
    std::thread::scope(|scope| {
      scope.spawn(|| {
        fs.write(busy, 0, VmBytes::unbudgeted(b"late".to_vec()))
          .wait()
          .unwrap();
        done.send(()).unwrap();
      });
      assert!(finished.recv_timeout(Duration::from_millis(200)).is_err());
      drop(guard);
      finished
        .recv_timeout(Duration::from_secs(10))
        .expect("the write finishes once the file is free");
    });
    assert_eq!(fs.read(busy, 0, 4).wait().unwrap(), b"late");
  }

  #[test]
  fn the_same_failure_maps_to_the_same_errno_held_or_by_path() {
    let (_dir, fs) = mount();
    let root = fs.root();
    let node = file(&fs, root, "f");
    let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
    let full = std::io::Error::from(std::io::ErrorKind::ReadOnlyFilesystem);

    let by_node = fs.fault(node, &denied);
    assert_eq!(by_node.errno, Errno::Eacces);
    assert!(by_node.message.starts_with("f: "), "{by_node}");
    assert_eq!(by_node, io(Path::new("f"), &denied));
    assert_eq!(fs.fault(node, &full).errno, Errno::Erofs);

    // After an unlink the node has no path, and is named by its id.
    fs.unlink(root, "f", RemoveKind::File).wait().unwrap();
    let unnamed = fs.fault(node, &denied);
    assert_eq!(unnamed.errno, Errno::Eacces);
    assert!(
      unnamed.message.contains(&format!("node {node}")),
      "{unnamed}"
    );
  }

  #[test]
  fn times_come_from_the_host_and_one_before_1970_is_the_epoch() {
    let (_dir, fs) = mount();
    let root = fs.root();
    let node = file(&fs, root, "f");
    let attr = fs.getattr(node).wait().unwrap();
    assert_ne!(attr.modified, Timestamp::default());
    assert!(attr.accessed.is_some_and(|at| at != Timestamp::default()));

    assert_eq!(stamp(-5, 0), Timestamp::default());
    assert_eq!(stamp(-1, 999_999_999), Timestamp::default());
    assert_eq!(stamp(2, 5), Timestamp::from_nanos(2_000_000_005));
  }

  #[test]
  fn writes_and_appends_past_the_file_size_limit_are_efbig() {
    let (dir, fs) = mount();
    let root = fs.root();
    let node = file(&fs, root, "f");
    let error = fs
      .write(node, MAX_FILE_SIZE, VmBytes::unbudgeted(b"x".to_vec()))
      .wait()
      .unwrap_err();
    assert_eq!(error.errno, Errno::Efbig);
    assert_eq!(std::fs::metadata(dir.path().join("f")).unwrap().len(), 0);

    // A file the host made as large as allowed takes no more, held or not.
    File::options()
      .write(true)
      .open(dir.path().join("f"))
      .unwrap()
      .set_len(MAX_FILE_SIZE)
      .unwrap();
    let error = fs
      .append(node, VmBytes::unbudgeted(b"x".to_vec()))
      .wait()
      .unwrap_err();
    assert_eq!(error.errno, Errno::Efbig, "{error}");
    fs.open(node).wait().unwrap();
    let error = fs
      .append(node, VmBytes::unbudgeted(b"x".to_vec()))
      .wait()
      .unwrap_err();
    assert_eq!(error.errno, Errno::Efbig, "{error}");
    fs.forget(node);
    let length = std::fs::metadata(dir.path().join("f")).unwrap().len();
    assert_eq!(length, MAX_FILE_SIZE);
  }

  #[test]
  fn a_refused_truncate_changes_nothing_else() {
    let (dir, fs) = mount();
    let root = fs.root();
    let node = file(&fs, root, "f");
    let modified = || {
      std::fs::metadata(dir.path().join("f"))
        .unwrap()
        .modified()
        .unwrap()
    };
    let before = modified();
    let error = fs
      .setattr(
        node,
        Attr {
          size: Some(MAX_FILE_SIZE + 1),
          mtime: Some(TimeSet::At(Timestamp::from_nanos(1_000_000_000))),
          mode: Some(0o600),
          ..Attr::default()
        },
      )
      .wait()
      .unwrap_err();
    assert_eq!(error.errno, Errno::Efbig);
    assert!(error.message.contains('f'), "{error}");
    assert_eq!(modified(), before, "the time wasn't set");
    assert_eq!(host_mode(&dir.path().join("f")), 0o644, "nor the mode");
  }

  #[test]
  fn a_file_that_can_be_written_but_not_read_still_opens_for_writing() {
    use std::os::unix::fs::PermissionsExt;

    let (dir, fs) = mount();
    let root = fs.root();
    let node = file(&fs, root, "write-only");
    let path = dir.path().join("write-only");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();
    fs.open(node).wait().unwrap();
    assert_eq!(
      fs.write(node, 0, VmBytes::unbudgeted(b"data".to_vec()))
        .wait()
        .unwrap(),
      4
    );
    assert_eq!(fs.read(node, 0, 4).wait().unwrap_err().errno, Errno::Eacces);
    fs.forget(node);

    // Created with mode 0, as `open(path, O_CREAT | O_WRONLY, 0)` does: the
    // open that follows the create still writes, as on the host.
    let made = fs
      .create(root, "no-access", Kind::File, 0, true)
      .wait()
      .unwrap();
    assert_eq!(host_mode(&dir.path().join("no-access")), 0);
    fs.open(made).wait().unwrap();
    assert_eq!(
      fs.write(made, 0, VmBytes::unbudgeted(b"data".to_vec()))
        .wait()
        .unwrap(),
      4
    );
    fs.forget(made);
    std::fs::set_permissions(
      dir.path().join("no-access"),
      std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    assert_eq!(
      std::fs::read(dir.path().join("no-access")).unwrap(),
      b"data"
    );
  }

  /// A writable mount over `root/` in a fresh directory that also holds
  /// `outside`, the file an escaping symlink would reach.
  fn beside_outside() -> (tempfile::TempDir, PathBuf, HostDir) {
    let outer = tempfile::tempdir().unwrap();
    let root = outer.path().join("root");
    std::fs::create_dir(&root).unwrap();
    std::fs::write(outer.path().join("outside"), "outside").unwrap();
    let fs = HostDir::writable(&root).unwrap();
    (outer, root, fs)
  }

  #[test]
  fn a_rename_waits_while_a_symlink_is_judged_so_it_cannot_carry_the_link_out() {
    let (_outer, root, fs) = beside_outside();
    let fs = Arc::new(fs);
    let top = fs.root();
    let a = fs
      .create(top, "A", Kind::Directory, 0o755, true)
      .wait()
      .unwrap();
    let b = fs
      .create(a, "B", Kind::Directory, 0o755, true)
      .wait()
      .unwrap();

    // Between judging `A/B/up -> ../../outside` (inside, two levels down)
    // and making it, another call moves `A/B` to the root, where the same
    // link would climb out. The move must wait for the link, and then see
    // it.
    let finished = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let renamer = Arc::new(Mutex::new(None));
    *lock(&fs.judged) = Some(Box::new({
      let (fs, finished, renamer) =
        (Arc::clone(&fs), Arc::clone(&finished), Arc::clone(&renamer));
      move || {
        let thread = std::thread::spawn(move || {
          let outcome = fs.rename((a, "B"), (top, "B"), RenameMode::Replace).wait();
          finished.store(true, std::sync::atomic::Ordering::SeqCst);
          outcome
        });
        *lock(&renamer) = Some(thread);
        std::thread::sleep(Duration::from_millis(200));
      }
    }));
    fs.symlink(b, "up", "../../outside").wait().unwrap();
    assert!(
      !finished.load(std::sync::atomic::Ordering::SeqCst),
      "the rename ran while the symlink was being made"
    );
    let thread = lock(&renamer).take().unwrap();
    let outcome = thread.join().unwrap();
    assert_eq!(outcome.unwrap_err().errno, Errno::Eacces);
    assert!(!root.join("B").exists());
    assert_eq!(
      std::fs::read_link(root.join("A/B/up")).unwrap(),
      Path::new("../../outside")
    );
  }
}
