use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use cap_std::ambient_authority;
use cap_std::fs::{Dir, OpenOptions};
use pocket_abi::{
  DirEntry, Errno, Kind, LockScope, Metadata, MountCaps, MountFeatures, OWNER,
  RemoveKind, RenameMode, SysError, SysResult, TimeSet, Timestamp, lock, mode,
};

use crate::Op;
use crate::fs::{Attr, FileSystem, NodeId, Page, span, stale};
use crate::txn::Txn;

const ROOT: NodeId = 1;

#[derive(Debug, Default)]
struct Table {
  by_id: HashMap<NodeId, PathBuf>,
  by_path: HashMap<PathBuf, NodeId>,
  next: NodeId,
}

impl Table {
  fn id(&mut self, path: PathBuf) -> NodeId {
    if let Some(id) = self.by_path.get(&path) {
      return *id;
    }
    let id = ROOT + self.next;
    self.next += 1;
    self.by_id.insert(id, path.clone());
    self.by_path.insert(path, id);
    id
  }

  fn under(&self, path: &Path) -> Vec<(NodeId, PathBuf)> {
    self
      .by_id
      .iter()
      .filter(|(_, known)| known.starts_with(path))
      .map(|(id, known)| (*id, known.clone()))
      .collect()
  }

  fn forget(&mut self, path: &Path) {
    for (id, known) in self.under(path) {
      self.by_id.remove(&id);
      self.by_path.remove(&known);
    }
  }

  fn rename(&mut self, from: &Path, to: &Path) {
    self.forget(to);
    for (id, known) in self.under(from) {
      let Ok(rest) = known.strip_prefix(from) else {
        continue;
      };
      let moved = if rest.as_os_str().is_empty() {
        to.to_path_buf()
      } else {
        to.join(rest)
      };
      self.by_path.remove(&known);
      self.by_path.insert(moved.clone(), id);
      self.by_id.insert(id, moved);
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
  file: Arc<Mutex<cap_std::fs::File>>,
  opens: usize,
  readable: bool,
  writable: bool,
  /// `Held::clock` when this handle was last used; the smallest is evicted.
  used: u64,
}

/// The open host files, at most `limit`. A node whose file was evicted is
/// reached by path, like a node that was never held.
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

#[derive(Debug)]
pub struct HostDir {
  root: Dir,
  table: Mutex<Table>,
  held: Mutex<Held>,
  writable: bool,
  case_sensitive: bool,
  /// Whether the host may match a name spelled differently from the one on
  /// disk: by case, or by Unicode normalisation as APFS does even on a
  /// case-sensitive volume.
  folds: bool,
}

/// How a name the guest asked for compares with what the host holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Spelling {
  /// Nothing by that name, under any spelling.
  Missing,
  /// An entry spelled exactly as asked.
  Exact,
  /// An entry the host matched under another spelling: `KEY` for `key`, or
  /// a decomposed `café` for a composed one.
  Other,
}

#[cfg(unix)]
fn links(metadata: &cap_std::fs::Metadata) -> u32 {
  use cap_std::fs::MetadataExt;
  u32::try_from(metadata.nlink()).unwrap_or(u32::MAX)
}

#[cfg(not(unix))]
fn links(_metadata: &cap_std::fs::Metadata) -> u32 {
  1
}

#[cfg(unix)]
fn inode(metadata: &cap_std::fs::Metadata, _node: NodeId) -> u64 {
  use cap_std::fs::MetadataExt;
  metadata.ino()
}

#[cfg(not(unix))]
fn inode(_metadata: &cap_std::fs::Metadata, node: NodeId) -> u64 {
  node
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

fn same_file(left: &std::fs::Metadata, right: &std::fs::Metadata) -> bool {
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;
    left.dev() == right.dev() && left.ino() == right.ino()
  }
  #[cfg(not(unix))]
  {
    left.len() == right.len() && left.modified().ok() == right.modified().ok()
  }
}

fn case_sensitive(path: &Path) -> bool {
  let Some(name) = path.file_name().and_then(|name| name.to_str()) else {
    return true;
  };
  let swapped = swap_case(name);
  let Some(parent) = path.parent() else {
    return true;
  };
  if swapped == name {
    return true;
  }
  match (
    std::fs::metadata(path),
    std::fs::metadata(parent.join(swapped)),
  ) {
    (Ok(original), Ok(other)) => !same_file(&original, &other),
    _ => true,
  }
}

fn respelled(path: &Path) -> SysError {
  SysError::new(
    Errno::Eexist,
    format!(
      "{}: the host holds this name under another spelling",
      path.display()
    ),
  )
}

fn system_time(time: Option<TimeSet>) -> Option<fs_set_times::SystemTimeSpec> {
  match time? {
    TimeSet::Omit => None,
    TimeSet::Now => Some(fs_set_times::SystemTimeSpec::SymbolicNow),
    TimeSet::At(at) => Some(fs_set_times::SystemTimeSpec::Absolute(at.to_system())),
  }
}

fn io(path: &Path, error: &std::io::Error) -> SysError {
  SysError::from_io(path, error)
}

/// A file time as a timestamp. A time before 1970 becomes the epoch, since a
/// [`Timestamp`] counts from there.
fn timestamp(time: cap_std::time::SystemTime) -> Timestamp {
  Timestamp::from_system(time.into_std())
}

fn read_range(
  file: &mut cap_std::fs::File,
  offset: u64,
  len: u32,
) -> std::io::Result<Vec<u8>> {
  file.seek(SeekFrom::Start(offset))?;
  let mut bytes = Vec::new();
  Read::take(&mut *file, u64::from(len)).read_to_end(&mut bytes)?;
  Ok(bytes)
}

fn write_range(
  file: &mut cap_std::fs::File,
  offset: u64,
  data: &[u8],
) -> std::io::Result<u64> {
  file.seek(SeekFrom::Start(offset))?;
  file.write_all(data)?;
  Ok(data.len() as u64)
}

/// Appends `data` at the end of `file`, returning where it starts, unless
/// that would take the file past [`MAX_FILE_SIZE`](pocket_abi::MAX_FILE_SIZE).
fn append_range(file: &mut cap_std::fs::File, data: &[u8]) -> std::io::Result<u64> {
  let start = file.seek(SeekFrom::End(0))?;
  if span(start, data.len() as u64).is_err() {
    return Err(std::io::ErrorKind::FileTooLarge.into());
  }
  file.write_all(data)?;
  Ok(start)
}

/// Whether a relative symlink target stays inside the mount when the link sits
/// in a directory `depth` levels below its root. The target may climb with
/// leading `..` components and then only descend: a `..` after a name climbs
/// from wherever that name leads on the host, which a symlink can put
/// anywhere, so it's refused. The check is by name only and never looks at
/// the host, so `depth` must be where the directory really is, as
/// [`HostDir::depth`] finds it.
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

/// The directory holding `path`, the root for a name directly in it.
fn parent(path: &Path) -> &Path {
  path.parent().unwrap_or(Path::new(""))
}

#[cfg(unix)]
fn mode_of(metadata: &cap_std::fs::Metadata) -> u32 {
  use cap_std::fs::PermissionsExt;
  metadata.permissions().mode() & mode::PERMS
}

#[cfg(not(unix))]
fn mode_of(metadata: &cap_std::fs::Metadata) -> u32 {
  match (metadata.is_dir(), metadata.permissions().readonly()) {
    (true, _) => 0o555,
    (false, true) => 0o444,
    (false, false) => mode::FILE,
  }
}

fn kind_of(file_type: cap_std::fs::FileType) -> Kind {
  if file_type.is_dir() {
    Kind::Directory
  } else if file_type.is_symlink() {
    Kind::Symlink
  } else {
    Kind::File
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
    let root = Dir::open_ambient_dir(path, ambient_authority())
      .map_err(|error| io(path, &error))?;
    let mut table = Table::default();
    table.id(PathBuf::new());
    let case_sensitive = case_sensitive(path);
    Ok(Self {
      root,
      table: Mutex::new(table),
      held: Mutex::new(Held {
        handles: HashMap::new(),
        clock: 0,
        limit: HELD,
      }),
      writable,
      case_sensitive,
      folds: !case_sensitive || cfg!(any(target_vendor = "apple", windows)),
    })
  }

  fn hold(&self, node: NodeId) -> SysResult<()> {
    if self.held().reopen(node) {
      return Ok(());
    }
    let path = self.path(node)?;
    let relative = Self::relative(&path);
    let metadata = self
      .root
      .symlink_metadata(relative)
      .map_err(|error| io(&path, &error))?;
    if !metadata.is_file() {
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
      .then(|| {
        self
          .root
          .open_with(relative, OpenOptions::new().read(true).write(true))
          .ok()
      })
      .flatten();
    let (file, readable, writable) = match writable {
      Some(file) => (file, true, true),
      None => match self.root.open(relative) {
        Ok(file) => (file, true, false),
        // A file the host user can write but not read, such as one with
        // mode 0o200 or one just created with mode 0, is held write-only,
        // so an open for writing works as it does on the host.
        Err(error) if self.writable => match self
          .root
          .open_with(relative, OpenOptions::new().write(true))
        {
          Ok(file) => (file, false, true),
          Err(_) => return Err(io(&path, &error)),
        },
        Err(error) => return Err(io(&path, &error)),
      },
    };
    self.keep(node, file, readable, writable, 1)
  }

  /// Puts `file` in the held map for `node` with `opens` opens, unless an
  /// open of the node got there first, in which case that handle counts
  /// them instead.
  fn keep(
    &self,
    node: NodeId,
    file: cap_std::fs::File,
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

  fn held(&self) -> MutexGuard<'_, Held> {
    lock(&self.held)
  }

  /// The host file held for `node`, if there is one that can do the job,
  /// marked as just used. The caller locks it after the map is unlocked.
  fn held_file(
    &self,
    node: NodeId,
    writing: bool,
  ) -> Option<Arc<Mutex<cap_std::fs::File>>> {
    let mut held = self.held();
    let clock = held.tick();
    let handle = held.handles.get_mut(&node)?;
    if (writing && !handle.writable) || (!writing && !handle.readable) {
      return None;
    }
    handle.used = clock;
    Some(Arc::clone(&handle.file))
  }

  /// A host I/O error on a node, mapped the same way whether the node's file
  /// was held or reached by path. A node with no path is named by its id.
  fn fault(&self, node: NodeId, error: &std::io::Error) -> SysError {
    match self.path(node) {
      Ok(path) => io(&path, error),
      Err(_) => io(Path::new(&format!("node {node}")), error),
    }
  }

  fn metadata(&self, node: NodeId) -> SysResult<cap_std::fs::Metadata> {
    match self.path(node) {
      Ok(path) => self
        .root
        .symlink_metadata(Self::relative(&path))
        .map_err(|error| io(&path, &error)),
      Err(error) => match self.held_file(node, false) {
        Some(file) => lock(&file)
          .metadata()
          .map_err(|error| self.fault(node, &error)),
        None => Err(error),
      },
    }
  }

  fn child(&self, dir: NodeId, name: &str) -> SysResult<PathBuf> {
    self.writes()?;
    Ok(self.path(dir)?.join(name))
  }

  fn writes(&self) -> SysResult<()> {
    if self.writable {
      Ok(())
    } else {
      Err(SysError::read_only("host directory"))
    }
  }

  fn file(&self, path: &Path) -> SysResult<cap_std::fs::File> {
    self
      .root
      .open_with(Self::relative(path), OpenOptions::new().write(true))
      .map_err(|error| io(path, &error))
  }

  /// Sets the permission bits and nothing else: the setuid, setgid and sticky
  /// bits of a guest's mode don't reach the host, where a guest-made setuid
  /// file would run as the host user.
  fn chmod(&self, path: &Path, mode: u32) -> SysResult<()> {
    #[cfg(unix)]
    {
      use cap_std::fs::PermissionsExt;
      self
        .root
        .set_permissions(
          Self::relative(path),
          cap_std::fs::Permissions::from_mode(mode & 0o777),
        )
        .map_err(|error| io(path, &error))
    }
    #[cfg(not(unix))]
    {
      let _ = (path, mode);
      Ok(())
    }
  }

  fn is_directory(&self, path: &Path) -> bool {
    self
      .root
      .symlink_metadata(Self::relative(path))
      .is_ok_and(|metadata| metadata.is_dir())
  }

  fn create_node(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> SysResult<NodeId> {
    let path = self.child(dir, name)?;
    self.unaliased(&path)?;
    let relative = Self::relative(&path);
    match kind {
      Kind::File => {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        #[cfg(unix)]
        {
          use cap_std::fs::OpenOptionsExt;
          options.mode(mode & 0o777);
        }
        let file = match self.root.open_with(relative, &options) {
          Ok(file) => file,
          Err(error)
            if !exclusive && error.kind() == std::io::ErrorKind::AlreadyExists =>
          {
            let metadata = self
              .root
              .symlink_metadata(relative)
              .map_err(|error| io(&path, &error))?;
            if metadata.is_dir() {
              return Err(SysError::is_directory(path.display()));
            }
            if metadata.is_symlink() {
              return Err(SysError::new(
                Errno::Eloop,
                format!("{}: is a symbolic link", path.display()),
              ));
            }
            return Ok(self.table().id(path));
          }
          Err(error) => return Err(io(&path, &error)),
        };
        #[cfg(unix)]
        {
          use cap_std::fs::PermissionsExt;
          file
            .set_permissions(cap_std::fs::Permissions::from_mode(mode & 0o777))
            .map_err(|error| io(&path, &error))?;
        }
        if mode & 0o600 != 0o600 {
          let node = self.table().id(path);
          let _ = self.keep(node, file, true, true, 0);
          return Ok(node);
        }
      }
      Kind::Directory => match self.root.create_dir(relative) {
        Ok(()) => self.chmod(&path, mode)?,
        Err(error)
          if error.kind() == std::io::ErrorKind::AlreadyExists
            && !exclusive
            && self.is_directory(&path) => {}
        Err(error) => return Err(io(&path, &error)),
      },
      other => {
        return Err(SysError::unsupported(format_args!(
          "creating a {other:?} in a host directory"
        )));
      }
    }
    Ok(self.table().id(path))
  }

  fn table(&self) -> MutexGuard<'_, Table> {
    lock(&self.table)
  }

  fn path(&self, node: NodeId) -> SysResult<PathBuf> {
    self
      .table()
      .by_id
      .get(&node)
      .cloned()
      .ok_or_else(|| stale(node))
  }

  fn relative(path: &Path) -> &Path {
    if path.as_os_str().is_empty() {
      Path::new(".")
    } else {
      path
    }
  }
}

impl HostDir {
  /// Whether `path`'s last component is on the host as spelled. The kernel
  /// matches mount points and names by their exact bytes, so a name the host
  /// matches under another spelling must not reach the entry: it would get
  /// past a mount that hides it, and record a second path for one node.
  fn spelling(&self, path: &Path) -> SysResult<Spelling> {
    match self.root.symlink_metadata(Self::relative(path)) {
      Ok(_) => {}
      Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
        return Ok(Spelling::Missing);
      }
      Err(error) => return Err(io(path, &error)),
    }
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
      return Ok(Spelling::Exact);
    };
    if !self.folds {
      return Ok(Spelling::Exact);
    }
    let entries = self
      .root
      .read_dir(Self::relative(parent))
      .map_err(|error| io(parent, &error))?;
    for entry in entries {
      let entry = entry.map_err(|error| io(parent, &error))?;
      if entry.file_name() == name {
        return Ok(Spelling::Exact);
      }
    }
    Ok(Spelling::Other)
  }

  /// Fails with `ENOENT` unless `path` is on the host as spelled.
  fn exact(&self, path: &Path) -> SysResult<()> {
    match self.spelling(path)? {
      Spelling::Exact => Ok(()),
      Spelling::Missing | Spelling::Other => Err(SysError::not_found(path.display())),
    }
  }

  /// Fails with `EEXIST` if the host holds `path` under another spelling,
  /// where making it would reach that entry instead.
  fn unaliased(&self, path: &Path) -> SysResult<()> {
    match self.spelling(path)? {
      Spelling::Other => Err(respelled(path)),
      Spelling::Missing | Spelling::Exact => Ok(()),
    }
  }

  fn lookup_in(&self, dir: NodeId, name: &str) -> SysResult<NodeId> {
    let path = self.path(dir)?.join(name);
    self.exact(&path)?;
    Ok(self.table().id(path))
  }

  fn parent_of(&self, dir: NodeId) -> SysResult<Option<(NodeId, String)>> {
    let path = self.path(dir)?;
    let Some(parent) = path.parent() else {
      return Ok(None);
    };
    let name = path
      .file_name()
      .map(|name| name.to_string_lossy().into_owned())
      .unwrap_or_default();
    Ok(Some((self.table().id(parent.to_path_buf()), name)))
  }

  fn stat(&self, node: NodeId) -> SysResult<Metadata> {
    let metadata = self.metadata(node)?;
    let modified = metadata
      .modified()
      .map_err(|error| self.fault(node, &error))?;
    let modified = timestamp(modified);
    Ok(Metadata {
      kind: kind_of(metadata.file_type()),
      size: metadata.len(),
      mode: mode_of(&metadata),
      ino: inode(&metadata, node),
      dev: 0,
      nlink: links(&metadata),
      uid: OWNER,
      gid: OWNER,
      modified,
      changed: modified,
      accessed: metadata.accessed().ok().map(timestamp),
      version: None,
    })
  }

  fn symlink_at(&self, dir: NodeId, name: &str, target: &str) -> SysResult<NodeId> {
    let path = self.child(dir, name)?;
    self.unaliased(&path)?;
    #[cfg(unix)]
    {
      // The link sits in `path`'s parent, so a target that climbs out of the
      // mount would make the host's own tools follow it out of the directory.
      if !stays_inside(Path::new(target), self.depth(parent(&path))?) {
        return Err(leaves(&path, Path::new(target)));
      }
      self
        .root
        .symlink(target, Self::relative(&path))
        .map_err(|error| io(&path, &error))?;
      Ok(self.table().id(path))
    }
    #[cfg(not(unix))]
    {
      let _ = (path, target);
      Err(SysError::unsupported("symlinks in a host directory"))
    }
  }

  fn read_link(&self, node: NodeId) -> SysResult<String> {
    let path = self.path(node)?;
    let target = self
      .root
      .read_link(Self::relative(&path))
      .map_err(|error| io(&path, &error))?;
    Ok(target.to_string_lossy().into_owned())
  }

  fn link_node(&self, node: NodeId, dir: NodeId, name: &str) -> SysResult<()> {
    let source = self.path(node)?;
    let path = self.child(dir, name)?;
    self.unaliased(&path)?;
    if self
      .root
      .symlink_metadata(Self::relative(&source))
      .is_ok_and(|metadata| metadata.is_symlink())
    {
      self.moves_links_inside(&source, &path)?;
    }
    self
      .root
      .hard_link(Self::relative(&source), &self.root, Self::relative(&path))
      .map_err(|error| io(&path, &error))?;
    self.table().id(path);
    Ok(())
  }

  fn read_at(&self, node: NodeId, offset: u64, len: u32) -> SysResult<Vec<u8>> {
    if let Some(file) = self.held_file(node, false) {
      return read_range(&mut lock(&file), offset, len)
        .map_err(|error| self.fault(node, &error));
    }
    let path = self.path(node)?;
    let mut file = self
      .root
      .open(Self::relative(&path))
      .map_err(|error| io(&path, &error))?;
    read_range(&mut file, offset, len).map_err(|error| io(&path, &error))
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
    let path = self.path(node)?;
    let mut file = self.file(&path)?;
    write_range(&mut file, offset, data).map_err(|error| io(&path, &error))
  }

  fn append_to(&self, node: NodeId, data: &[u8]) -> SysResult<u64> {
    let at_end = |file: &mut cap_std::fs::File| append_range(file, data);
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
    let path = self.path(node)?;
    at_end(&mut self.file(&path)?).map_err(|error| io(&path, &error))
  }

  fn set_attr(&self, node: NodeId, attr: &Attr) -> SysResult<()> {
    self.writes()?;
    let path = self.path(node)?;
    // Checked before anything changes, times included, so a refused truncate
    // leaves the file as it was.
    if let Some(size) = attr.size {
      span(0, size).map_err(|error| {
        SysError::new(
          error.errno,
          format!("{}: {}", path.display(), error.message),
        )
      })?;
    }
    let (atime, mtime) = (system_time(attr.atime), system_time(attr.mtime));
    if atime.is_some() || mtime.is_some() {
      use fs_set_times::SetTimes;
      // A read-only open, for directories too: on Linux `open_dir` gives an
      // `O_PATH` descriptor, which can't set times (`EBADF`).
      self
        .root
        .open(Self::relative(&path))
        .and_then(|file| file.set_times(atime, mtime))
        .map_err(|error| io(&path, &error))?;
    }
    if let Some(size) = attr.size {
      self
        .file(&path)?
        .set_len(size)
        .map_err(|error| io(&path, &error))?;
    }
    if let Some(mode) = attr.mode {
      self.chmod(&path, mode)?;
    }
    Ok(())
  }

  fn list(&self, dir: NodeId, cursor: Option<&str>, limit: u32) -> SysResult<Page> {
    let path = self.path(dir)?;
    let mut entries = Vec::new();
    for entry in self
      .root
      .read_dir(Self::relative(&path))
      .map_err(|error| io(&path, &error))?
    {
      let entry = entry.map_err(|error| io(&path, &error))?;
      let name = entry.file_name().into_string().map_err(|_| {
        SysError::invalid(format!(
          "{}: directory entry name isn't UTF-8",
          Self::relative(&path).display()
        ))
      })?;
      if cursor.is_some_and(|cursor| name.as_str() <= cursor) {
        continue;
      }
      let kind = entry
        .file_type()
        .map(kind_of)
        .map_err(|error| io(&path, &error))?;
      entries.push(DirEntry { name, kind });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    let limit = limit.max(1) as usize;
    let next = (entries.len() > limit).then(|| entries[limit - 1].name.clone());
    entries.truncate(limit);
    Ok((entries, next))
  }

  fn rename_node(
    &self,
    (from_dir, from): (NodeId, &str),
    (to_dir, to): (NodeId, &str),
    mode: RenameMode,
  ) -> SysResult<()> {
    let source = self.child(from_dir, from)?;
    let target = self.child(to_dir, to)?;
    self.exact(&source)?;
    if self.spelling(&target)? == Spelling::Other
      && !self.renames_in_place(&source, &target)
    {
      return Err(respelled(&target));
    }
    match mode {
      RenameMode::Replace => {}
      RenameMode::NoReplace => {
        if self.root.symlink_metadata(Self::relative(&target)).is_ok() {
          return Err(SysError::exists(target.display()));
        }
      }
      RenameMode::Exchange => {
        return Err(SysError::unsupported(
          "exchanging names in a host directory",
        ));
      }
    }
    self.moves_links_inside(&source, &target)?;
    self
      .root
      .rename(Self::relative(&source), &self.root, Self::relative(&target))
      .map_err(|error| io(&target, &error))?;
    self.table().rename(&source, &target);
    Ok(())
  }

  /// How many directories below the root `dir` really is, following the
  /// symlinks on the way as the host does. A node's recorded path can run
  /// through a symlink, or be stale after the host changed under it, so its
  /// own length says nothing about where the host puts it.
  fn depth(&self, dir: &Path) -> SysResult<usize> {
    let real = self
      .root
      .canonicalize(Self::relative(dir))
      .map_err(|error| io(dir, &error))?;
    Ok(
      real
        .components()
        .filter(|component| matches!(component, Component::Normal(_)))
        .count(),
    )
  }

  /// Fails with `EACCES` if putting `source` at `target` would leave a
  /// symlink, `source` itself or one anywhere under it, pointing out of the
  /// mount. A link's leading `..` components are judged from the directory it
  /// sits in, so a move to a shallower directory is checked link by link; a
  /// link that already pointed outside, as a host tool may have made it, is
  /// left alone.
  fn moves_links_inside(&self, source: &Path, target: &Path) -> SysResult<()> {
    if !cfg!(unix) {
      return Ok(());
    }
    let from = self.depth(parent(source))?;
    let to = self.depth(parent(target))?;
    if to >= from {
      return Ok(());
    }
    let mut pending = vec![(source.to_path_buf(), from)];
    while let Some((path, depth)) = pending.pop() {
      let relative = Self::relative(&path);
      let metadata = self
        .root
        .symlink_metadata(relative)
        .map_err(|error| io(&path, &error))?;
      if metadata.is_symlink() {
        let link = self
          .root
          .read_link_contents(relative)
          .map_err(|error| io(&path, &error))?;
        if stays_inside(&link, depth) && !stays_inside(&link, depth + to - from) {
          return Err(leaves(&path, &link));
        }
      } else if metadata.is_dir() {
        for entry in self
          .root
          .read_dir(relative)
          .map_err(|error| io(&path, &error))?
        {
          let entry = entry.map_err(|error| io(&path, &error))?;
          pending.push((path.join(entry.file_name()), depth + 1));
        }
      }
    }
    Ok(())
  }

  /// Whether renaming `source` to `target` only respells it, as a rename
  /// from `notes` to `Notes` does on a host that folds case.
  fn renames_in_place(&self, source: &Path, target: &Path) -> bool {
    #[cfg(unix)]
    {
      use cap_std::fs::MetadataExt;
      match (
        self.root.symlink_metadata(Self::relative(source)),
        self.root.symlink_metadata(Self::relative(target)),
      ) {
        (Ok(from), Ok(to)) => from.dev() == to.dev() && from.ino() == to.ino(),
        _ => false,
      }
    }
    #[cfg(not(unix))]
    {
      let _ = (source, target);
      false
    }
  }

  fn unlink_node(&self, dir: NodeId, name: &str, kind: RemoveKind) -> SysResult<()> {
    let path = self.child(dir, name)?;
    self.exact(&path)?;
    let relative = Self::relative(&path);
    let directory = self.is_directory(&path);
    let removed = match (kind, directory) {
      (RemoveKind::File, true) => return Err(SysError::is_directory(path.display())),
      (RemoveKind::EmptyDir, false) => {
        return Err(SysError::not_directory(path.display()));
      }
      (RemoveKind::Recursive, true) => self.root.remove_dir_all(relative),
      (RemoveKind::EmptyDir, true) => self.root.remove_dir(relative),
      (_, false) => self.root.remove_file(relative),
    };
    removed.map_err(|error| io(&path, &error))?;
    self.table().forget(&path);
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
      hardlinks: self.writable && cfg!(unix),
      exclusive_create: if self.writable {
        LockScope::Global
      } else {
        LockScope::None
      },
      ..MountFeatures::default()
    }
  }

  fn folds_names(&self) -> bool {
    self.folds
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

  fn write(&self, node: NodeId, offset: u64, data: Vec<u8>) -> Op<u64> {
    self.write_at(node, offset, &data).into()
  }

  fn append(&self, node: NodeId, data: Vec<u8>) -> Op<u64> {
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

  #[cfg(unix)]
  fn host_mode(path: &Path) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
      .expect("metadata")
      .permissions()
      .mode()
      & 0o7777
  }

  #[cfg(unix)]
  #[test]
  fn setuid_setgid_and_sticky_bits_stay_off_the_host() {
    let (dir, fs) = mount();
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

  #[cfg(unix)]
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

    assert_eq!(fs.write(nodes[1], 0, b"hi".to_vec()).wait().unwrap(), 2);
    assert_eq!(fs.read(nodes[1], 0, 10).wait().unwrap(), b"hi");
    assert_eq!(fs.append(nodes[2], b"x".to_vec()).wait().unwrap(), 0);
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
    fs.write(doomed, 0, b"still here".to_vec()).wait().unwrap();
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
    fs.write(first, 0, b"retained".to_vec()).wait().unwrap();
    fs.open(second).wait().unwrap();
    let admission = fs.open(extra).wait();
    fs.unlink(root, "first", RemoveKind::File).wait().unwrap();
    assert_eq!(fs.read(first, 0, 100).wait().unwrap(), b"retained");
    fs.write(first, 8, b"!".to_vec()).wait().unwrap();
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
    fs.write(target, 0, b"old".to_vec()).wait().unwrap();
    fs.write(replacement, 0, b"new".to_vec()).wait().unwrap();
    fs.open(other).wait().unwrap();
    let admission = fs.open(replacement).wait();
    fs.rename((root, "replacement"), (root, "target"), RenameMode::Replace)
      .wait()
      .unwrap();
    assert_eq!(fs.read(target, 0, 100).wait().unwrap(), b"old");
    fs.write(target, 3, b"!".to_vec()).wait().unwrap();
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
    fs.write(first, 0, b"first".to_vec()).wait().unwrap();
    fs.write(third, 0, b"third".to_vec()).wait().unwrap();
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
        fs.write(free, 0, b"data".to_vec()).wait().unwrap();
        assert_eq!(fs.read(free, 0, 4).wait().unwrap(), b"data");
        assert_eq!(fs.append(free, b"!".to_vec()).wait().unwrap(), 4);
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
        fs.write(busy, 0, b"late".to_vec()).wait().unwrap();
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
  fn times_come_from_the_host_and_a_missing_atime_is_none() {
    let (_dir, fs) = mount();
    let root = fs.root();
    let node = file(&fs, root, "f");
    let attr = fs.getattr(node).wait().unwrap();
    assert_ne!(attr.modified, Timestamp::default());
    assert!(attr.accessed.is_some_and(|at| at != Timestamp::default()));

    let before = std::time::UNIX_EPOCH - Duration::from_secs(5);
    assert_eq!(
      timestamp(cap_std::time::SystemTime::from_std(before)),
      Timestamp::default()
    );
  }

  #[test]
  fn writes_and_appends_past_the_file_size_limit_are_efbig() {
    let (dir, fs) = mount();
    let root = fs.root();
    let node = file(&fs, root, "f");
    let error = fs
      .write(node, MAX_FILE_SIZE, b"x".to_vec())
      .wait()
      .unwrap_err();
    assert_eq!(error.errno, Errno::Efbig);
    assert_eq!(std::fs::metadata(dir.path().join("f")).unwrap().len(), 0);

    // A file the host made as large as allowed takes no more, held or not.
    std::fs::File::options()
      .write(true)
      .open(dir.path().join("f"))
      .unwrap()
      .set_len(MAX_FILE_SIZE)
      .unwrap();
    let error = fs.append(node, b"x".to_vec()).wait().unwrap_err();
    assert_eq!(error.errno, Errno::Efbig, "{error}");
    fs.open(node).wait().unwrap();
    let error = fs.append(node, b"x".to_vec()).wait().unwrap_err();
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
    #[cfg(unix)]
    assert_eq!(host_mode(&dir.path().join("f")), 0o644, "nor the mode");
  }

  #[cfg(unix)]
  #[test]
  fn a_file_that_can_be_written_but_not_read_still_opens_for_writing() {
    use std::os::unix::fs::PermissionsExt;

    let (dir, fs) = mount();
    let root = fs.root();
    let node = file(&fs, root, "write-only");
    let path = dir.path().join("write-only");
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o200)).unwrap();
    fs.open(node).wait().unwrap();
    assert_eq!(fs.write(node, 0, b"data".to_vec()).wait().unwrap(), 4);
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
    assert_eq!(fs.write(made, 0, b"data".to_vec()).wait().unwrap(), 4);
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
}
