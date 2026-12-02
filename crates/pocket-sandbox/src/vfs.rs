use std::collections::VecDeque;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};

use pocket_abi::{
  DirEntry, Errno, Isolation, Kind, Metadata, MountCaps, MountInfo, RemoveKind,
  RenameMode, SysError, SysResult, Writes, lock,
};

use pocket_vfs::Txn;
use pocket_vfs::{NodeId, Page};

use pocket_store::{MountRecovery, MountVersion};

const MAX_SYMLINKS: usize = 40;
const MAX_NAME: usize = 255;
const MAX_PATH: usize = 4096;

/// A place in a sandbox's tree: a node in one of its mounts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Loc {
  /// The mount, by its position in mounting order, the root first.
  pub mount: usize,
  /// The node within that mount's filesystem.
  pub node: NodeId,
}

struct Mounted {
  parts: Vec<String>,
  identity: Option<String>,
  /// Whether processes may exec files from this mount.
  exec: bool,
  fs: Arc<dyn Txn>,
  covered: Mutex<Covered>,
}

/// What a mount hides in the tree below it, known by node rather than by
/// name: a [`NodeId`] names what a node is, so every route to the hidden
/// node, by another spelling, a hard link, a symlink or a renamed parent,
/// leads to the mount instead.
#[derive(Debug, Default, Clone, Copy)]
struct Covered {
  /// The directory holding the mount point, once a walk of the mount's path
  /// as the mount table spells it has found it. It stays the same directory
  /// wherever it's moved.
  under: Option<Loc>,
  /// What `under` holds under the mount point's name, as last looked up.
  hidden: Option<Loc>,
}

impl Mounted {
  fn new(parts: Vec<String>, fs: Arc<dyn Txn>) -> Self {
    Self {
      parts,
      identity: None,
      exec: false,
      fs,
      covered: Mutex::new(Covered::default()),
    }
  }

  fn covered(&self) -> Covered {
    *lock(&self.covered)
  }
}

/// A sandbox's mounts seen as one tree: the root filesystem with the others
/// mounted over directories in it. It resolves paths to locations, crossing
/// from mount to mount, and passes each operation to the filesystem that owns
/// the node.
pub struct Vfs {
  mounts: Vec<Mounted>,
  root: usize,
  contained: bool,
}

impl fmt::Debug for Vfs {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_list()
      .entries(
        self
          .mounts
          .iter()
          .map(|mount| format!("/{}", mount.parts.join("/"))),
      )
      .finish()
  }
}

#[derive(Debug, Clone)]
pub(crate) struct Walk {
  pub(crate) dir: Loc,
  pub(crate) name: Option<String>,
  pub(crate) target: Option<Loc>,
}

impl Walk {
  pub(crate) fn existing(&self, path: &str) -> SysResult<Loc> {
    self.target.ok_or_else(|| SysError::not_found(path))
  }

  pub(crate) fn entry(&self, path: &str) -> SysResult<&str> {
    self.name.as_deref().ok_or_else(|| {
      SysError::new(
        Errno::Ebusy,
        format!("{path}: is a mount point or the root"),
      )
    })
  }
}

fn split(path: &str) -> Vec<String> {
  path
    .split('/')
    .filter(|part| !part.is_empty() && *part != ".")
    .map(str::to_owned)
    .collect()
}

fn check_path_length(bytes: usize) -> SysResult<()> {
  if bytes > MAX_PATH {
    return Err(SysError::new(
      Errno::Enametoolong,
      "path exceeds 4096 bytes",
    ));
  }
  Ok(())
}

fn check_component_length(component: &str, parent_bytes: usize) -> SysResult<()> {
  if component.len() > MAX_NAME {
    return Err(SysError::new(
      Errno::Enametoolong,
      format!("{component}: name too long"),
    ));
  }
  check_path_length(parent_bytes + component.len() + 1)
}

impl Vfs {
  /// A tree with `root` as its only mount, at `/`.
  pub fn new(root: Arc<dyn Txn>) -> Self {
    Self {
      mounts: vec![Mounted::new(Vec::new(), root)],
      root: 0,
      contained: false,
    }
  }

  /// Mounts `fs` at `path`, which must be absolute and free of `..`. Fails
  /// with `EINVAL` if something is already mounted there, the root included,
  /// rather than replacing it.
  pub fn mount(&mut self, path: &str, fs: Arc<dyn Txn>) -> SysResult<()> {
    check_path_length(path.len())?;
    let parts = split(path);
    if !path.starts_with('/') || parts.iter().any(|part| part == "..") {
      return Err(SysError::invalid(format!(
        "{path}: mount paths must be absolute and normal"
      )));
    }
    if self.mounts.iter().any(|mount| mount.parts == parts) {
      return Err(SysError::invalid(format!(
        "{path}: something is already mounted there"
      )));
    }
    self.mounts.push(Mounted::new(parts, fs));
    Ok(())
  }

  /// Names the mount at `path` so recovery refuses a different binding.
  pub fn mount_identity(&mut self, path: &str, identity: String) -> SysResult<()> {
    check_path_length(path.len())?;
    if identity.is_empty() || identity.chars().any(char::is_control) {
      return Err(SysError::invalid(
        "mount identity must be nonempty printable text",
      ));
    }
    let parts = split(path);
    if !path.starts_with('/') || parts.iter().any(|part| part == "..") {
      return Err(SysError::invalid(
        "mount identity path must be absolute and normal",
      ));
    }
    if self.mounts.iter().any(|mount| {
      mount.parts != parts
        && mount
          .identity
          .clone()
          .unwrap_or_else(|| format!("/{}", mount.parts.join("/")))
          == identity
    }) {
      return Err(SysError::invalid("mount identities must be unique"));
    }
    let mount = self
      .mounts
      .iter_mut()
      .find(|mount| mount.parts == parts)
      .ok_or_else(|| SysError::invalid(format!("{path} isn't mounted here")))?;
    mount.identity = Some(identity);
    Ok(())
  }

  /// Lets processes exec files from the mount at `path`; every mount is
  /// `noexec` until then. Fails with `EINVAL` if nothing is mounted there.
  pub fn allow_exec(&mut self, path: &str) -> SysResult<()> {
    check_path_length(path.len())?;
    let parts = split(path);
    if !path.starts_with('/') || parts.iter().any(|part| part == "..") {
      return Err(SysError::invalid(format!(
        "{path}: mount paths must be absolute and normal"
      )));
    }
    let mount = self
      .mounts
      .iter_mut()
      .find(|mount| mount.parts == parts)
      .ok_or_else(|| SysError::invalid(format!("{path} isn't mounted here")))?;
    mount.exec = true;
    Ok(())
  }

  /// Whether processes may exec the file at `loc`.
  pub fn executable(&self, loc: Loc) -> bool {
    self.mounts[loc.mount].exec
  }

  pub(crate) fn recovery(&self, path: &str) -> Option<MountRecovery> {
    self
      .mounts
      .iter()
      .find(|mount| format!("/{}", mount.parts.join("/")) == path)
      .map(|mount| {
        let (provider, provider_version) = mount.fs.recovery_provider();
        MountRecovery {
          id: mount.identity.clone().unwrap_or_else(|| path.to_owned()),
          provider,
          provider_version,
          caps: mount.fs.caps(),
        }
      })
  }

  /// The root of the root mount.
  pub fn root(&self) -> Loc {
    Loc {
      mount: self.root,
      node: self.mounts[self.root].fs.root(),
    }
  }

  pub fn fs(&self, loc: Loc) -> &Arc<dyn Txn> {
    &self.mounts[loc.mount].fs
  }

  pub fn caps(&self, loc: Loc) -> MountCaps {
    self.fs(loc).caps()
  }

  /// Whether a write to any mount takes an `Immediate` effect, which the
  /// sandbox keeps a record of.
  pub(crate) fn writes_effects(&self) -> bool {
    self.mounts.iter().any(|mount| {
      matches!(
        mount.fs.caps().write_effect(),
        Some(pocket_abi::Effect::Immediate { .. })
      )
    })
  }

  /// Refuses writes that can't be undone from here on: see
  /// [`contained`](Self::contained).
  pub(crate) fn contain(&mut self) {
    self.contained = true;
  }

  /// Whether this file system refuses writes to any mount whose writes are
  /// `Immediate`, so everything written can still be rolled back.
  pub fn contained(&self) -> bool {
    self.contained
  }

  /// Whether `loc`'s mount takes writes, with `path` for the error: `EROFS`
  /// if the mount is read-only, and `EACCES` if its writes are `Immediate`
  /// and the sandbox is [contained](Self::contained).
  pub(crate) fn writable(&self, loc: Loc, path: &str) -> SysResult<()> {
    match self.caps(loc).writes {
      Writes::ReadOnly => Err(SysError::read_only(path)),
      Writes::Immediate { .. } if self.contained => Err(SysError::denied(format!(
        "{path}: a contained sandbox can't write where writes can't be undone"
      ))),
      _ => Ok(()),
    }
  }

  pub(crate) fn checkpoint_location(&self, loc: Loc) -> SysResult<()> {
    let caps = self.caps(loc);
    if caps.is_transient() {
      return Err(SysError::new(
        Errno::Ebusy,
        "a working directory or descriptor on a transient mount cannot be restored",
      ));
    }
    if caps.reads == Isolation::Live || matches!(caps.writes, Writes::Immediate { .. }) {
      return Err(SysError::unsupported(format!(
        "/{}: a working directory or descriptor on a live mount in an execution \
         checkpoint",
        self.mounts[loc.mount].parts.join("/")
      )));
    }
    Ok(())
  }

  pub(crate) fn validate_recovery(&self, saved: &[MountVersion]) -> SysResult<()> {
    let mut paths = std::collections::BTreeSet::new();
    for mount in saved {
      if !paths.insert(&mount.path) {
        return Err(SysError::invalid(format!(
          "duplicate saved mount {}",
          mount.path
        )));
      }
      let Some(actual) = self.recovery(&mount.path) else {
        if mount.version.is_some() {
          return Err(SysError::invalid(format!(
            "saved mount {} isn't mounted here",
            mount.path
          )));
        }
        continue;
      };
      if let Some(expected) = &mount.recovery
        && expected != &actual
      {
        return Err(SysError::new(
          Errno::Estale,
          format!(
            "{}: mount identity, provider version or capabilities changed",
            mount.path
          ),
        ));
      }
    }
    Ok(())
  }

  /// Every mount with its path, in the order they were mounted.
  pub fn mounted(&self) -> Vec<(String, Arc<dyn Txn>)> {
    self
      .mounts
      .iter()
      .map(|mount| (format!("/{}", mount.parts.join("/")), Arc::clone(&mount.fs)))
      .collect()
  }

  pub(crate) async fn kind(&self, loc: Loc) -> SysResult<Kind> {
    self.fs(loc).kind(loc.node).await
  }

  /// Every mount's path, capabilities and features, sorted by path.
  pub fn mounts(&self) -> Vec<MountInfo> {
    let mut mounts: Vec<MountInfo> = self
      .mounts
      .iter()
      .map(|mount| MountInfo {
        path: format!("/{}", mount.parts.join("/")),
        caps: mount.fs.caps(),
        features: mount.fs.features(),
      })
      .collect();
    mounts.sort_by(|left, right| left.path.cmp(&right.path));
    mounts
  }

  fn mount_at(&self, parts: &[String]) -> Option<usize> {
    self.mounts.iter().position(|mount| mount.parts == parts)
  }

  /// Finds, for each mount that hasn't found it yet, the directory its
  /// mount point is in and what that holds under the mount point's name. A
  /// mount over a path that isn't there yet tries again on the next walk.
  fn find_covered(&self) -> Pin<Box<dyn Future<Output = ()> + Send + '_>> {
    Box::pin(async move {
      for mount in &self.mounts {
        let Some((name, parent)) = mount.parts.split_last() else {
          continue;
        };
        if mount.covered().under.is_some() {
          continue;
        }
        let path = format!("/{}", parent.join("/"));
        let Ok(Some(under)) = self
          .walk_in(self.root(), &path, true, false)
          .await
          .map(|walk| walk.target)
        else {
          continue;
        };
        if !matches!(self.kind(under).await, Ok(Kind::Directory)) {
          continue;
        }
        let hidden = self.hidden_in(under, name).await;
        *lock(&mount.covered) = Covered {
          under: Some(under),
          hidden,
        };
      }
    })
  }

  /// What `dir` holds under `name`, if anything.
  async fn hidden_in(&self, dir: Loc, name: &str) -> Option<Loc> {
    let node = self.fs(dir).lookup(dir.node, name).await.ok()?;
    Some(Loc {
      mount: dir.mount,
      node,
    })
  }

  /// The mount that hides `child`, just looked up in `dir`, if one does.
  /// A mount whose mount point is in `dir` looks again at what `dir` holds
  /// there first, so a directory made or replaced since is hidden too.
  async fn covering(&self, dir: Loc, child: Loc) -> Option<usize> {
    for mount in &self.mounts {
      let Some(name) = mount.parts.last() else {
        continue;
      };
      if mount.covered().under == Some(dir) {
        let hidden = self.hidden_in(dir, name).await;
        lock(&mount.covered).hidden = hidden;
      }
    }
    self
      .mounts
      .iter()
      .position(|mount| mount.covered().hidden == Some(child))
  }

  /// The node `name` names in `dir`, where `parts` is the path to it: the
  /// root of the mount there, or of the mount that hides what's there, if
  /// `guest` asks, or else what `dir`'s filesystem has.
  async fn child(
    &self,
    dir: Loc,
    parts: &[String],
    name: &str,
    guest: bool,
  ) -> SysResult<Loc> {
    if let Some(mount) = self.mount_at(parts) {
      return Ok(self.mount_root(mount));
    }
    let child = Loc {
      mount: dir.mount,
      node: self.fs(dir).lookup(dir.node, name).await?,
    };
    if guest && let Some(mount) = self.covering(dir, child).await {
      return Ok(self.mount_root(mount));
    }
    Ok(child)
  }

  /// Whether the directory `dir` holds, at any depth, something a mount
  /// hides, which removing `dir` would remove too.
  async fn holds_hidden(&self, dir: Loc) -> SysResult<bool> {
    for mount in &self.mounts {
      let (Some(name), Some(under)) = (mount.parts.last(), mount.covered().under) else {
        continue;
      };
      if under.mount != dir.mount {
        continue;
      }
      let mut at = under.node;
      loop {
        if at == dir.node {
          if self.hidden_in(under, name).await.is_some() {
            return Ok(true);
          }
          break;
        }
        match self.fs(dir).parent(at).await {
          Ok(Some((parent, _))) => at = parent,
          _ => break,
        }
      }
    }
    Ok(false)
  }

  fn mount_root(&self, mount: usize) -> Loc {
    Loc {
      mount,
      node: self.mounts[mount].fs.root(),
    }
  }

  fn is_mount_root(&self, loc: Loc) -> bool {
    self.mounts[loc.mount].fs.root() == loc.node
  }

  pub(crate) async fn stat(&self, loc: Loc) -> SysResult<Metadata> {
    let mut metadata = self.fs(loc).getattr(loc.node).await?;
    metadata.dev = loc.mount as u64 + 1;
    Ok(metadata)
  }

  pub(crate) async fn path_of(&self, loc: Loc) -> SysResult<Vec<String>> {
    let fs = self.fs(loc);
    let mut names = Vec::new();
    let mut bytes = self.mounts[loc.mount]
      .parts
      .iter()
      .map(|part| part.len() + 1)
      .sum::<usize>();
    check_path_length(bytes)?;
    let mut node = loc.node;
    while let Some((parent, name)) = fs.parent(node).await? {
      bytes = bytes.saturating_add(name.len()).saturating_add(1);
      check_path_length(bytes)?;
      names.push(name);
      node = parent;
    }
    names.reverse();
    let mut parts = self.mounts[loc.mount].parts.clone();
    parts.extend(names);
    Ok(parts)
  }

  async fn ancestors(&self, parts: &[String]) -> SysResult<Vec<Loc>> {
    let mut parents = Vec::with_capacity(parts.len() + 1);
    let mut loc = self.root();
    parents.push(loc);
    for depth in 0..parts.len() {
      loc = self
        .child(loc, &parts[..=depth], &parts[depth], true)
        .await?;
      parents.push(loc);
    }
    Ok(parents)
  }

  /// Walks `path` from `base`, or from the root if it's absolute, to the
  /// directory its last component is in and the node that names, if there
  /// is one. A symlink as the last component is followed only if
  /// `follow_last` is set.
  pub(crate) async fn walk(
    &self,
    base: Loc,
    path: &str,
    follow_last: bool,
  ) -> SysResult<Walk> {
    self.walk_in(base, path, follow_last, true).await
  }

  /// [`walk`](Self::walk), where a `guest` walk also takes each node a
  /// mount hides to that mount. Only finding what mounts hide walks
  /// without, by the mount table's own spelling.
  async fn walk_in(
    &self,
    base: Loc,
    path: &str,
    follow_last: bool,
    guest: bool,
  ) -> SysResult<Walk> {
    check_path_length(path.len())?;
    if path.is_empty() {
      return Err(SysError::not_found("empty path"));
    }
    if guest {
      self.find_covered().await;
    }

    let (mut dir, mut dir_path) = if path.starts_with('/') {
      (self.root(), Vec::new())
    } else {
      (base, self.path_of(base).await?)
    };
    let mut parents = Vec::new();
    let mut dir_bytes = dir_path.iter().map(|part| part.len() + 1).sum::<usize>();
    let must_be_directory = path.ends_with('/');
    let mut pending: VecDeque<String> = split(path).into();
    let mut pending_bytes = pending.iter().map(|part| part.len() + 1).sum::<usize>();
    let mut hops = 0;

    while let Some(component) = pending.pop_front() {
      pending_bytes -= component.len() + 1;
      let last = pending.is_empty();
      if component == ".." {
        if let Some(name) = dir_path.pop() {
          dir_bytes -= name.len() + 1;
          if parents.is_empty() {
            parents = self.ancestors(&dir_path).await?;
          }
          dir = parents.pop().expect("a location for each parent");
        }
        continue;
      }
      check_component_length(&component, dir_bytes)?;

      // `child` wants the child's path: push the component on and take it
      // off again, rather than clone the whole path for each component.
      dir_path.push(component.clone());
      let found = self.child(dir, &dir_path, &component, guest).await;
      dir_path.pop();
      let child = match found {
        Ok(child) => child,
        Err(error) if error.errno == Errno::Enoent && last => {
          return Ok(Walk {
            dir,
            name: Some(component),
            target: None,
          });
        }
        Err(error) => return Err(error),
      };

      let kind = self.kind(child).await?;
      if kind == Kind::Symlink && (!last || follow_last || must_be_directory) {
        hops += 1;
        if hops > MAX_SYMLINKS {
          return Err(SysError::new(
            Errno::Eloop,
            format!("{path}: too many symbolic links"),
          ));
        }
        let target = self.fs(child).readlink(child.node).await?;
        check_path_length(target.len())?;
        let parts = split(&target);
        pending_bytes += parts.iter().map(|part| part.len() + 1).sum::<usize>();
        check_path_length(pending_bytes)?;
        if target.starts_with('/') {
          dir = self.root();
          dir_path.clear();
          parents.clear();
          dir_bytes = 0;
        }
        for part in parts.into_iter().rev() {
          pending.push_front(part);
        }
        continue;
      }

      if last {
        if must_be_directory && kind != Kind::Directory {
          return Err(SysError::not_directory(path));
        }
        return Ok(Walk {
          dir,
          name: Some(component),
          target: Some(child),
        });
      }
      if kind != Kind::Directory {
        return Err(SysError::not_directory(path));
      }
      parents.push(dir);
      dir = child;
      dir_bytes += component.len() + 1;
      dir_path.push(component);
    }

    Ok(Walk {
      dir,
      name: None,
      target: Some(dir),
    })
  }

  /// The node `path` names, relative to `base` unless it's absolute, with
  /// `ENOENT` if there's none. A symlink as the last part is followed only if
  /// `follow` is set.
  pub(crate) async fn resolve(
    &self,
    base: Loc,
    path: &str,
    follow: bool,
  ) -> SysResult<Loc> {
    self.walk(base, path, follow).await?.existing(path)
  }

  /// Like [`resolve`](Self::resolve), following symlinks, and failing with
  /// `ENOTDIR` unless the node is a directory.
  pub(crate) async fn directory(&self, base: Loc, path: &str) -> SysResult<Loc> {
    let loc = self.resolve(base, path, true).await?;
    if self.kind(loc).await? != Kind::Directory {
      return Err(SysError::not_directory(path));
    }
    Ok(loc)
  }

  pub(crate) async fn readdir(
    &self,
    dir: Loc,
    cursor: Option<String>,
    limit: u32,
  ) -> SysResult<Page> {
    let (mut entries, next) = self
      .fs(dir)
      .readdir(dir.node, cursor.clone(), limit)
      .await?;
    if cursor.is_some() {
      return Ok((entries, next));
    }
    let parts = self.path_of(dir).await?;
    for mount in &self.mounts {
      if mount.parts.len() == parts.len() + 1 && mount.parts.starts_with(&parts) {
        let name = &mount.parts[parts.len()];
        if !entries.iter().any(|entry| &entry.name == name) {
          entries.push(DirEntry {
            name: name.clone(),
            kind: Kind::Directory,
          });
        }
      }
    }
    Ok((entries, next))
  }

  pub(crate) async fn mkdir(
    &self,
    base: Loc,
    path: &str,
    recursive: bool,
    mode: u32,
  ) -> SysResult<Loc> {
    check_path_length(path.len())?;
    if recursive {
      let mut walked = if path.starts_with('/') {
        String::from("/")
      } else {
        String::new()
      };
      let mut parent = base;
      for part in split(path) {
        walked.push_str(&part);
        let walk = self.walk(base, &walked, true).await?;
        parent = walk.dir;
        if let Some(existing) = walk.target {
          if self.kind(existing).await? != Kind::Directory {
            return Err(SysError::not_directory(&walked));
          }
        } else {
          self.writable(walk.dir, &walked)?;
          self
            .fs(walk.dir)
            .create(
              walk.dir.node,
              walk.entry(&walked)?,
              Kind::Directory,
              mode,
              true,
            )
            .await?;
        }
        walked.push('/');
      }
      return Ok(parent);
    }

    let walk = self.walk(base, path, false).await?;
    if walk.target.is_some() {
      return Err(SysError::exists(path));
    }
    self.writable(walk.dir, path)?;
    self
      .fs(walk.dir)
      .create(
        walk.dir.node,
        walk.entry(path)?,
        Kind::Directory,
        mode,
        true,
      )
      .await?;
    Ok(walk.dir)
  }

  pub(crate) async fn remove(
    &self,
    base: Loc,
    path: &str,
    kind: RemoveKind,
  ) -> SysResult<Loc> {
    let walk = self.walk(base, path, false).await?;
    let target = walk.existing(path)?;
    let name = walk.entry(path)?;
    if target.mount != walk.dir.mount {
      return Err(SysError::new(
        Errno::Ebusy,
        format!("{path}: is a mount point"),
      ));
    }
    if kind != RemoveKind::File
      && self.kind(target).await? == Kind::Directory
      && self.holds_hidden(target).await?
    {
      return Err(SysError::new(
        Errno::Ebusy,
        format!("{path}: holds what a mount hides"),
      ));
    }
    self.writable(walk.dir, path)?;
    self.fs(walk.dir).unlink(walk.dir.node, name, kind).await?;
    Ok(walk.dir)
  }

  pub(crate) async fn rename(
    &self,
    (from_base, from): (Loc, &str),
    (to_base, to): (Loc, &str),
    mode: RenameMode,
  ) -> SysResult<Loc> {
    let source = self.walk(from_base, from, false).await?;
    let found = source.existing(from)?;
    let destination = self.walk(to_base, to, false).await?;
    let from_name = source.entry(from)?;
    let to_name = destination.entry(to)?;
    if found.mount != source.dir.mount || self.is_mount_root(found) {
      return Err(SysError::new(
        Errno::Ebusy,
        format!("{from}: is a mount point"),
      ));
    }
    if destination
      .target
      .is_some_and(|target| target.mount != destination.dir.mount)
    {
      return Err(SysError::new(
        Errno::Ebusy,
        format!("{to}: is a mount point"),
      ));
    }
    if source.dir.mount != destination.dir.mount {
      return Err(SysError::new(
        Errno::Exdev,
        format!("{from} -> {to}: crosses mounts"),
      ));
    }
    self.writable(source.dir, from)?;
    self
      .fs(source.dir)
      .rename(
        (source.dir.node, from_name),
        (destination.dir.node, to_name),
        mode,
      )
      .await?;
    Ok(source.dir)
  }

  pub(crate) async fn symlink(
    &self,
    base: Loc,
    target: &str,
    path: &str,
  ) -> SysResult<Loc> {
    let walk = self.walk(base, path, false).await?;
    if walk.target.is_some() {
      return Err(SysError::exists(path));
    }
    self.writable(walk.dir, path)?;
    self
      .fs(walk.dir)
      .symlink(walk.dir.node, walk.entry(path)?, target)
      .await?;
    Ok(walk.dir)
  }

  pub(crate) async fn readlink(&self, base: Loc, path: &str) -> SysResult<String> {
    let loc = self.resolve(base, path, false).await?;
    self.fs(loc).readlink(loc.node).await
  }

  pub(crate) async fn link(
    &self,
    (existing_base, existing): (Loc, &str),
    (new_base, new): (Loc, &str),
  ) -> SysResult<Loc> {
    let source = self.resolve(existing_base, existing, false).await?;
    let walk = self.walk(new_base, new, false).await?;
    if walk.target.is_some() {
      return Err(SysError::exists(new));
    }
    if source.mount != walk.dir.mount {
      return Err(SysError::new(
        Errno::Exdev,
        format!("{existing} -> {new}: crosses mounts"),
      ));
    }
    self.writable(walk.dir, new)?;
    self
      .fs(walk.dir)
      .link(source.node, walk.dir.node, walk.entry(new)?)
      .await?;
    Ok(walk.dir)
  }
}
