use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use pocket_abi::{
  Conflicts, DirEntry, Errno, Fork, Isolation, Kind, Metadata, MountCaps, MountFeatures,
  OWNER, RemoveKind, RenameMode, SysError, SysResult, TimeSet, Timestamp, Writes, lock,
  mode,
};

use crate::Op;
use crate::fs::{Attr, FileSystem, NodeId, Page, span, stale};
use crate::txn::Txn;

pub trait Blobs: Send + Sync {
  fn get(&self, key: &str) -> Op<Option<Vec<u8>>>;

  fn put(&self, key: &str, data: Vec<u8>) -> Op<()>;

  fn deletes(&self) -> bool {
    false
  }

  fn delete(&self, key: &str) -> Op<()> {
    Op::err(SysError::unsupported(format_args!("deleting {key}")))
  }

  fn list(&self, prefix: &str) -> Op<Vec<String>> {
    Op::err(SysError::unsupported(format_args!("listing {prefix:?}")))
  }
  fn blocking(&self) -> bool {
    false
  }
}

const ROOT: NodeId = 1;

#[derive(Debug, Clone)]
struct File {
  // Shared, so that serving a read of a cached object doesn't copy the rest.
  data: Arc<[u8]>,
  mode: u32,
  modified: Timestamp,
}

#[derive(Debug, Default)]
struct State {
  paths: HashMap<NodeId, String>,
  ids: HashMap<String, NodeId>,
  next: NodeId,
  directories: BTreeSet<String>,
  files: HashMap<String, File>,
}

impl State {
  fn id(&mut self, path: &str) -> NodeId {
    if let Some(id) = self.ids.get(path) {
      return *id;
    }
    self.next += 1;
    let id = self.next;
    self.paths.insert(id, path.to_owned());
    self.ids.insert(path.to_owned(), id);
    id
  }

  fn path(&self, node: NodeId) -> SysResult<String> {
    self.paths.get(&node).cloned().ok_or_else(|| stale(node))
  }

  fn add_directory(&mut self, path: &str) {
    let mut current = path;
    while !current.is_empty() && self.directories.insert(current.to_owned()) {
      current = parent_of(current).0;
    }
  }

  fn store(&mut self, key: &str, data: Vec<u8>) -> NodeId {
    let (mode, modified) = self
      .files
      .get(key)
      .map_or((mode::FILE, Timestamp::ZERO), |file| {
        (file.mode, file.modified)
      });
    self.files.insert(
      key.to_owned(),
      File {
        data: data.into(),
        mode,
        modified,
      },
    );
    self.add_directory(parent_of(key).0);
    self.id(key)
  }

  fn forget(&mut self, key: &str) {
    self.files.remove(key);
    if let Some(id) = self.ids.remove(key) {
      self.paths.remove(&id);
    }
  }

  fn is_directory(&self, path: &str) -> bool {
    path.is_empty() || self.directories.contains(path)
  }

  fn local_children(&self, path: &str) -> BTreeMap<String, Kind> {
    let prefix = prefix_of(path);
    let mut children = BTreeMap::new();
    for directory in &self.directories {
      if let Some(name) = directory.strip_prefix(&prefix)
        && !name.is_empty()
        && !name.contains('/')
      {
        children.insert(name.to_owned(), Kind::Directory);
      }
    }
    for key in self.files.keys() {
      if let Some(name) = key.strip_prefix(&prefix)
        && !name.contains('/')
      {
        children.insert(name.to_owned(), Kind::File);
      }
    }
    children
  }
}

fn parent_of(path: &str) -> (&str, &str) {
  path.rsplit_once('/').unwrap_or(("", path))
}

fn prefix_of(path: &str) -> String {
  if path.is_empty() {
    String::new()
  } else {
    format!("{path}/")
  }
}

fn join(dir: &str, name: &str) -> String {
  if dir.is_empty() {
    name.to_owned()
  } else {
    format!("{dir}/{name}")
  }
}

fn children(prefix: &str, keys: Vec<String>) -> BTreeMap<String, Kind> {
  let mut children = BTreeMap::new();
  for key in keys {
    let Some(rest) = key.strip_prefix(prefix) else {
      continue;
    };
    match rest.split_once('/') {
      Some((name, _)) if !name.is_empty() => {
        children.insert(name.to_owned(), Kind::Directory);
      }
      None if !rest.is_empty() => {
        children.entry(rest.to_owned()).or_insert(Kind::File);
      }
      _ => {}
    }
  }
  children
}

fn metadata(node: NodeId, file: Option<&File>) -> Metadata {
  let (kind, size, mode, modified) = match file {
    Some(file) => (Kind::File, file.data.len() as u64, file.mode, file.modified),
    None => (Kind::Directory, 0, mode::DIR, Timestamp::ZERO),
  };
  Metadata {
    kind,
    size,
    mode,
    ino: node,
    dev: 0,
    nlink: if kind == Kind::Directory { 2 } else { 1 },
    uid: OWNER,
    gid: OWNER,
    modified,
    changed: modified,
    accessed: None,
    version: None,
  }
}

type Shared = Arc<Mutex<State>>;

pub struct BlobFs {
  blobs: Arc<dyn Blobs>,
  state: Shared,
}

impl std::fmt::Debug for BlobFs {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.debug_struct("BlobFs").finish_non_exhaustive()
  }
}

impl BlobFs {
  pub const CAPS: MountCaps = MountCaps {
    reads: Isolation::Live,
    writes: Writes::Immediate { idempotent: true },
    fork: Fork::Shared,
    conflicts: Conflicts::LastWriterWins,
  };

  pub fn new(blobs: impl Blobs + 'static) -> Self {
    let mut state = State {
      next: ROOT,
      ..State::default()
    };
    state.paths.insert(ROOT, String::new());
    state.ids.insert(String::new(), ROOT);
    Self {
      blobs: Arc::new(blobs),
      state: Arc::new(Mutex::new(state)),
    }
  }

  #[must_use]
  pub fn directory(self, path: &str) -> Self {
    lock(&self.state).add_directory(path.trim_matches('/'));
    self
  }

  fn lock(&self) -> MutexGuard<'_, State> {
    lock(&self.state)
  }

  fn path(&self, node: NodeId) -> SysResult<String> {
    self.lock().path(node)
  }

  fn file(&self, key: String) -> Op<File> {
    if let Some(file) = self.lock().files.get(&key) {
      return Op::ok(file.clone());
    }
    let state = Arc::clone(&self.state);
    self.blobs.get(&key).map(move |found| {
      let data = found.ok_or_else(|| SysError::not_found(&key))?;
      let mut state = lock(&state);
      state.store(&key, data);
      Ok(state.files[&key].clone())
    })
  }

  fn put(&self, key: String, data: Vec<u8>) -> Op<NodeId> {
    let state = Arc::clone(&self.state);
    self
      .blobs
      .put(&key, data.clone())
      .map(move |()| Ok(lock(&state).store(&key, data)))
  }

  fn remove_tree(&self, key: String) -> Op<()> {
    let prefix = prefix_of(&key);
    let local: BTreeSet<String> = self
      .lock()
      .files
      .keys()
      .filter(|file| file.starts_with(&prefix))
      .cloned()
      .collect();
    let state = Arc::clone(&self.state);
    let blobs = Arc::clone(&self.blobs);
    let listed = prefix.clone();
    self
      .blobs
      .list(&listed)
      .then(move |found| {
        let mut keys = local;
        match found {
          Ok(remote) => {
            keys.extend(remote.into_iter().filter(|key| key.starts_with(&prefix)));
          }
          Err(error) if error.errno == Errno::Enosys => {}
          Err(error) => return Err(error),
        }
        Ok((keys.into_iter().collect::<Vec<_>>(), prefix))
      })
      .and_then(move |(keys, prefix)| {
        delete_all(&blobs, keys).map(move |()| {
          let mut state = lock(&state);
          let doomed: Vec<String> = state
            .ids
            .keys()
            .filter(|path| **path == key || path.starts_with(&prefix))
            .cloned()
            .collect();
          for path in doomed {
            state.forget(&path);
          }
          state
            .directories
            .retain(|directory| *directory != key && !directory.starts_with(&prefix));
          state.files.retain(|file, _| !file.starts_with(&prefix));
          Ok(())
        })
      })
  }

  fn remote_children(&self, path: &str) -> Op<BTreeMap<String, Kind>> {
    let prefix = prefix_of(path);
    self
      .blobs
      .list(&prefix)
      .map(move |keys| Ok(children(&prefix, keys)))
  }
}

impl FileSystem for BlobFs {
  fn blocking(&self) -> bool {
    self.blobs.blocking()
  }

  fn caps(&self) -> MountCaps {
    Self::CAPS
  }

  fn features(&self) -> MountFeatures {
    MountFeatures {
      symlinks: false,
      hardlinks: false,
      exec_bit: false,
      atomic_rename: false,
      ..MountFeatures::default()
    }
  }

  fn root(&self) -> NodeId {
    ROOT
  }

  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId> {
    let key = match self.path(dir) {
      Ok(dir) => join(&dir, name),
      Err(error) => return Op::err(error),
    };
    {
      let mut state = self.lock();
      if state.is_directory(&key) {
        return Op::ok(state.id(&key));
      }
    }
    let state = Arc::clone(&self.state);
    let blobs = Arc::clone(&self.blobs);
    self.blobs.get(&key).and_then(move |found| {
      if let Some(data) = found {
        return Op::ok(lock(&state).store(&key, data));
      }
      lock(&state).files.remove(&key);
      let prefix = prefix_of(&key);
      blobs.list(&prefix).then(move |listed| match listed {
        Ok(keys) if keys.iter().any(|listed| listed.starts_with(&prefix)) => {
          let mut state = lock(&state);
          state.add_directory(&key);
          Ok(state.id(&key))
        }
        Ok(_) => Err(SysError::not_found(&key)),
        Err(error) if error.errno == Errno::Enosys => Err(SysError::not_found(&key)),
        Err(error) => Err(error),
      })
    })
  }

  fn parent(&self, dir: NodeId) -> Op<Option<(NodeId, String)>> {
    Op::Ready(self.path(dir).map(|path| {
      if path.is_empty() {
        return None;
      }
      let (parent, name) = parent_of(&path);
      Some((self.lock().id(parent), name.to_owned()))
    }))
  }

  fn getattr(&self, node: NodeId) -> Op<Metadata> {
    let path = match self.path(node) {
      Ok(path) => path,
      Err(error) => return Op::err(error),
    };
    if self.lock().is_directory(&path) {
      return Op::ok(metadata(node, None));
    }
    self
      .file(path)
      .map(move |file| Ok(metadata(node, Some(&file))))
  }

  fn kind(&self, node: NodeId) -> Op<Kind> {
    Op::Ready(self.path(node).map(|path| {
      if self.lock().is_directory(&path) {
        Kind::Directory
      } else {
        Kind::File
      }
    }))
  }

  fn create(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<NodeId> {
    let key = match self.path(dir) {
      Ok(dir) => join(&dir, name),
      Err(error) => return Op::err(error),
    };
    let existing = {
      let state = self.lock();
      if state.is_directory(&key) {
        Some(Kind::Directory)
      } else {
        state.files.contains_key(&key).then_some(Kind::File)
      }
    };
    match (kind, existing) {
      (_, Some(_)) if exclusive => Op::err(SysError::exists(&key)),
      (Kind::Directory, Some(Kind::Directory)) | (Kind::File, Some(Kind::File)) => {
        Op::ok(self.lock().id(&key))
      }
      (_, Some(Kind::Directory)) => Op::err(SysError::is_directory(&key)),
      (_, Some(_)) => Op::err(SysError::exists(&key)),
      (Kind::Directory, None) => {
        let mut state = self.lock();
        state.add_directory(&key);
        Op::ok(state.id(&key))
      }
      (Kind::File, None) => {
        let state = Arc::clone(&self.state);
        let blobs = Arc::clone(&self.blobs);
        self.blobs.get(&key).and_then(move |found| match found {
          Some(_) if exclusive => Op::err(SysError::exists(&key)),
          Some(data) => Op::ok(lock(&state).store(&key, data)),
          None => blobs.put(&key, Vec::new()).map(move |()| {
            let mut state = lock(&state);
            let id = state.store(&key, Vec::new());
            if let Some(file) = state.files.get_mut(&key) {
              file.mode = mode & mode::PERMS;
            }
            Ok(id)
          }),
        })
      }
      (other, None) => Op::err(SysError::unsupported(format_args!(
        "creating a {other:?} at {key}"
      ))),
    }
  }

  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    let path = match self.path(node) {
      Ok(path) => path,
      Err(error) => return Op::err(error),
    };
    if self.lock().is_directory(&path) {
      return Op::err(SysError::is_directory(&path));
    }
    self.file(path).map(move |file| {
      let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(file.data.len());
      let end = start.saturating_add(len as usize).min(file.data.len());
      Ok(file.data[start..end].to_vec())
    })
  }

  fn write(&self, node: NodeId, offset: u64, data: Vec<u8>) -> Op<u64> {
    let path = match self.path(node) {
      Ok(path) => path,
      Err(error) => return Op::err(error),
    };
    let range = match span(offset, data.len() as u64) {
      Ok(range) => range,
      Err(error) => return Op::err(error),
    };
    let state = Arc::clone(&self.state);
    let blobs = Arc::clone(&self.blobs);
    self.file(path.clone()).and_then(move |file| {
      let mut contents = file.data.to_vec();
      if contents.len() < range.end {
        contents.resize(range.end, 0);
      }
      contents[range].copy_from_slice(&data);
      let written = data.len() as u64;
      blobs.put(&path, contents.clone()).map(move |()| {
        lock(&state).store(&path, contents);
        Ok(written)
      })
    })
  }

  // Like write, this reads the whole object, changes it and puts it back, so
  // it's only as atomic as the put: two at once on one path can still lose one.
  fn append(&self, node: NodeId, data: Vec<u8>) -> Op<u64> {
    let path = match self.path(node) {
      Ok(path) => path,
      Err(error) => return Op::err(error),
    };
    let state = Arc::clone(&self.state);
    let blobs = Arc::clone(&self.blobs);
    self.file(path.clone()).and_then(move |file| {
      let mut contents = file.data.to_vec();
      let start = contents.len() as u64;
      if let Err(error) = span(start, data.len() as u64) {
        return Op::err(error);
      }
      contents.extend_from_slice(&data);
      blobs.put(&path, contents.clone()).map(move |()| {
        lock(&state).store(&path, contents);
        Ok(start)
      })
    })
  }

  fn setattr(&self, node: NodeId, attr: Attr) -> Op<()> {
    let path = match self.path(node) {
      Ok(path) => path,
      Err(error) => return Op::err(error),
    };
    if self.lock().is_directory(&path) {
      return Op::ok(());
    }
    let size = match attr.size.map(|size| span(0, size)).transpose() {
      Ok(size) => size.map(|range| range.end),
      Err(error) => return Op::err(error),
    };
    let state = Arc::clone(&self.state);
    let blobs = Arc::clone(&self.blobs);
    self.file(path.clone()).and_then(move |file| {
      {
        let mut state = lock(&state);
        if let Some(stored) = state.files.get_mut(&path) {
          if let Some(mode) = attr.mode {
            stored.mode = mode & mode::PERMS;
          }
          if let Some(TimeSet::At(time)) = attr.mtime {
            stored.modified = time;
          }
        }
      }
      let Some(size) = size else {
        return Op::ok(());
      };
      if size == file.data.len() {
        return Op::ok(());
      }
      let mut contents = file.data.to_vec();
      contents.resize(size, 0);
      blobs.put(&path, contents.clone()).map(move |()| {
        lock(&state).store(&path, contents);
        Ok(())
      })
    })
  }

  fn readdir(&self, dir: NodeId, cursor: Option<String>, limit: u32) -> Op<Page> {
    let path = match self.path(dir) {
      Ok(path) => path,
      Err(error) => return Op::err(error),
    };
    let state = Arc::clone(&self.state);
    self.remote_children(&path).map(move |remote| {
      let mut state = lock(&state);
      let mut entries = state.local_children(&path);
      for (name, kind) in remote {
        if kind == Kind::Directory {
          state.add_directory(&join(&path, &name));
        }
        entries.insert(name, kind);
      }
      let limit = limit as usize;
      let mut page: Vec<DirEntry> = entries
        .into_iter()
        .filter(|(name, _)| cursor.as_ref().is_none_or(|cursor| name > cursor))
        .map(|(name, kind)| DirEntry { name, kind })
        .take(limit + 1)
        .collect();
      let next = (page.len() > limit).then(|| page[limit - 1].name.clone());
      page.truncate(limit);
      Ok((page, next))
    })
  }

  fn rename(
    &self,
    (from_dir, from): (NodeId, &str),
    (to_dir, to): (NodeId, &str),
    mode: RenameMode,
  ) -> Op<()> {
    let (source, target) = match (self.path(from_dir), self.path(to_dir)) {
      (Ok(from_dir), Ok(to_dir)) => (join(&from_dir, from), join(&to_dir, to)),
      (Err(error), _) | (_, Err(error)) => return Op::err(error),
    };
    if self.lock().is_directory(&source) {
      return Op::err(SysError::new(
        Errno::Exdev,
        format!("{source}: directories can't be renamed on a blob store"),
      ));
    }
    if !self.blobs.deletes() {
      return Op::err(SysError::unsupported(format_args!(
        "renaming {source} without delete"
      )));
    }
    if self.lock().is_directory(&target) {
      return Op::err(SysError::is_directory(&target));
    }
    if mode == RenameMode::Exchange {
      return Op::err(SysError::unsupported("exchanging files"));
    }
    if mode == RenameMode::NoReplace && self.lock().files.contains_key(&target) {
      return Op::err(SysError::exists(&target));
    }
    let state = Arc::clone(&self.state);
    let blobs = Arc::clone(&self.blobs);
    self.file(source.clone()).and_then(move |file| {
      let put = blobs.put(&target, file.data.to_vec());
      put.and_then(move |()| {
        blobs.delete(&source).map(move |()| {
          let mut state = lock(&state);
          state.forget(&target);
          let id = state.id(&source);
          state.ids.remove(&source);
          state.paths.insert(id, target.clone());
          state.ids.insert(target.clone(), id);
          state.files.remove(&source);
          state.files.insert(target.clone(), file);
          state.add_directory(parent_of(&target).0);
          Ok(())
        })
      })
    })
  }

  fn unlink(&self, dir: NodeId, name: &str, kind: RemoveKind) -> Op<()> {
    let key = match self.path(dir) {
      Ok(dir) => join(&dir, name),
      Err(error) => return Op::err(error),
    };
    let state = Arc::clone(&self.state);
    if !self.lock().is_directory(&key) {
      if kind == RemoveKind::EmptyDir {
        return Op::err(SysError::not_directory(&key));
      }
      return self.blobs.delete(&key).map(move |()| {
        lock(&state).forget(&key);
        Ok(())
      });
    }
    if kind == RemoveKind::File {
      return Op::err(SysError::is_directory(&key));
    }
    if kind == RemoveKind::Recursive {
      return self.remove_tree(key);
    }
    if !self.lock().local_children(&key).is_empty() {
      return Op::err(SysError::not_empty(&key));
    }
    self.remote_children(&key).then(move |listed| {
      match listed {
        Ok(remote) if !remote.is_empty() => return Err(SysError::not_empty(&key)),
        Ok(_) => {}
        Err(error) if error.errno == Errno::Enosys => {}
        Err(error) => return Err(error),
      }
      let mut state = lock(&state);
      state.directories.remove(&key);
      if let Some(id) = state.ids.remove(&key) {
        state.paths.remove(&id);
      }
      Ok(())
    })
  }

  fn replace(
    &self,
    dir: NodeId,
    name: &str,
    data: &[u8],
    mode: u32,
  ) -> Op<Option<NodeId>> {
    let key = match self.path(dir) {
      Ok(dir) => join(&dir, name),
      Err(error) => return Op::err(error),
    };
    let state = Arc::clone(&self.state);
    self.put(key.clone(), data.to_vec()).map(move |id| {
      if let Some(file) = lock(&state).files.get_mut(&key) {
        file.mode = mode & mode::PERMS;
      }
      Ok(Some(id))
    })
  }
}

impl Txn for BlobFs {
  fn recovery_provider(&self) -> (String, u32) {
    ("pocket-vfs.blob".to_owned(), 1)
  }
}

fn delete_all(blobs: &Arc<dyn Blobs>, mut keys: Vec<String>) -> Op<()> {
  match keys.pop() {
    None => Op::ok(()),
    Some(key) => {
      let next = Arc::clone(blobs);
      blobs
        .delete(&key)
        .and_then(move |()| delete_all(&next, keys))
    }
  }
}
