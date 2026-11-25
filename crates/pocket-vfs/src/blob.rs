use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::{Arc, Mutex, MutexGuard};

use pocket_abi::{
  Conflicts, DirEntry, Errno, Fork, Isolation, Kind, MAX_FILE_SIZE, Metadata, MountCaps,
  MountFeatures, OWNER, RemoveKind, RenameMode, SysError, SysResult, TimeSet, Timestamp,
  Writes, lock, mode,
};

use crate::Op;
use crate::budget::{MemoryBudget, MemoryReservation};
use crate::fs::{Attr, FileSystem, NodeId, Page, span, stale};
use crate::txn::Txn;

/// A flat key-value object store that [`BlobFs`] maps a tree onto.
pub trait Blobs: Send + Sync {
  fn get(&self, key: &str) -> Op<Option<Vec<u8>>>;

  fn put(&self, key: &str, data: Vec<u8>) -> Op<()>;

  /// Whether [`get_range`](Self::get_range) reads part of an object without
  /// fetching the rest. When it does, `BlobFs` serves reads of objects it
  /// hasn't cached with ranges, and learns an object's size from an empty
  /// range, instead of loading the whole object into memory.
  fn ranges(&self) -> bool {
    false
  }

  /// Up to `len` bytes of `key` from `offset`, with the size of the whole
  /// object, or `None` if there is no such object. An offset past the end
  /// gives no bytes. The default fetches the whole object with
  /// [`get`](Self::get) and slices it.
  fn get_range(&self, key: &str, offset: u64, len: u32) -> Op<Option<(Vec<u8>, u64)>> {
    self.get(key).map(move |found| {
      Ok(found.map(|data| (slice(&data, offset, len).to_vec(), data.len() as u64)))
    })
  }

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

/// The bytes of `data` from `offset`, at most `len` of them.
fn slice(data: &[u8], offset: u64, len: u32) -> &[u8] {
  let start = usize::try_from(offset)
    .unwrap_or(usize::MAX)
    .min(data.len());
  let end = start.saturating_add(len as usize).min(data.len());
  &data[start..end]
}

fn too_big() -> SysError {
  SysError::new(
    Errno::Efbig,
    "the object would be larger than this mount allows",
  )
}

/// A file this filesystem has seen: its size and the attributes the store
/// doesn't keep, and its contents while they're cached.
#[derive(Debug)]
struct File {
  size: u64,
  mode: u32,
  modified: Timestamp,
  cached: Option<Cached>,
}

/// An object's contents held in memory, paid for from the mount's budget.
#[derive(Debug)]
struct Cached {
  // Shared, so that serving a read of a cached object doesn't copy the rest.
  data: Arc<Vec<u8>>,
  // Where this sits in the eviction order.
  used: u64,
  held: MemoryReservation,
}

#[derive(Debug)]
struct State {
  paths: HashMap<NodeId, String>,
  ids: HashMap<String, NodeId>,
  next: NodeId,
  directories: BTreeSet<String>,
  files: HashMap<String, File>,
  // Cached keys from least to most recently used.
  recent: BTreeMap<u64, String>,
  clock: u64,
  budget: MemoryBudget,
  max_object: u64,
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

  /// Notes that `key` is an object of `size` bytes, dropping contents cached
  /// from before, and keeping its mode and time.
  fn store(&mut self, key: &str, size: u64) -> NodeId {
    self.uncache(key);
    let file = self.files.entry(key.to_owned()).or_insert(File {
      size,
      mode: mode::FILE,
      modified: Timestamp::ZERO,
      cached: None,
    });
    file.size = size;
    self.add_directory(parent_of(key).0);
    self.id(key)
  }

  /// Notes `key`'s contents, and caches them if the budget has room.
  fn fetched(&mut self, key: &str, data: Vec<u8>) -> (NodeId, Arc<Vec<u8>>) {
    let size = data.len() as u64;
    let id = self.store(key, size);
    let data = Arc::new(data);
    if let Ok(held) = self.reserve(size) {
      self.cache(key, Arc::clone(&data), held);
    }
    (id, data)
  }

  /// Caches `data` as `key`'s contents, paid for by `held`.
  fn cache(&mut self, key: &str, data: Arc<Vec<u8>>, held: MemoryReservation) {
    self.uncache(key);
    let Some(file) = self.files.get_mut(key) else {
      return;
    };
    self.clock += 1;
    file.size = data.len() as u64;
    file.cached = Some(Cached {
      data,
      used: self.clock,
      held,
    });
    self.recent.insert(self.clock, key.to_owned());
  }

  /// The cached contents of `key`, now the most recently used.
  fn cached(&mut self, key: &str) -> Option<Arc<Vec<u8>>> {
    let cached = self.files.get_mut(key)?.cached.as_mut()?;
    self.recent.remove(&cached.used);
    self.clock += 1;
    cached.used = self.clock;
    self.recent.insert(self.clock, key.to_owned());
    Some(Arc::clone(&cached.data))
  }

  fn uncache(&mut self, key: &str) -> Option<Cached> {
    let cached = self.files.get_mut(key)?.cached.take()?;
    self.recent.remove(&cached.used);
    Some(cached)
  }

  /// Reserves `bytes` for contents held in memory, dropping the least
  /// recently used cached contents until the budget has room. It fails with
  /// `EDQUOT` if dropping all of them isn't enough.
  fn reserve(&mut self, bytes: u64) -> SysResult<MemoryReservation> {
    loop {
      match self.budget.reserve(bytes) {
        Ok(held) => return Ok(held),
        Err(error) if !self.evict() => return Err(error),
        Err(_) => {}
      }
    }
  }

  /// Grows `held` to `bytes` the same way.
  fn grow(&mut self, held: &mut MemoryReservation, bytes: u64) -> SysResult<()> {
    loop {
      match held.resize(bytes) {
        Ok(()) => return Ok(()),
        Err(error) if !self.evict() => return Err(error),
        Err(_) => {}
      }
    }
  }

  /// Drops the least recently used cached contents, if there are any.
  fn evict(&mut self) -> bool {
    let Some((_, key)) = self.recent.pop_first() else {
      return false;
    };
    if let Some(file) = self.files.get_mut(&key) {
      file.cached = None;
    }
    true
  }

  fn forget(&mut self, key: &str) {
    self.uncache(key);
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
    Some(file) => (Kind::File, file.size, file.mode, file.modified),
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

/// A filesystem over a flat [`Blobs`] store: a file is an object, and a
/// directory is a key prefix.
///
/// A write reads the whole object, changes it and puts it back, so the
/// object is held in host memory while that happens, and a copy is cached
/// afterwards to serve reads. Everything it holds is paid for from a
/// [`MemoryBudget`]: one of [`CACHE_BYTES`](Self::CACHE_BYTES) of its own,
/// unless [`with_memory_budget`](Self::with_memory_budget) gives it a shared
/// one. Cached contents are dropped, least recently used first, to make room,
/// and a call that needs more than that frees fails with `EDQUOT`. A write or
/// truncate can't make an object larger than [`MAX_OBJECT`](Self::MAX_OBJECT)
/// bytes, or the limit [`with_max_object_size`](Self::with_max_object_size)
/// sets, and fails with `EFBIG` instead. A store that can read
/// [ranges](Blobs::ranges) serves reads of uncached objects without loading
/// them whole.
pub struct BlobFs {
  inner: Inner,
}

#[derive(Clone)]
struct Inner {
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

  /// The largest object a write or truncate may make by default: 16 MiB.
  pub const MAX_OBJECT: u64 = 16 << 20;

  /// The bytes of objects a mount holds in memory by default, when it isn't
  /// given a shared budget: 64 MiB. That's room for a write of the largest
  /// default object, the copy it caches, and some more.
  pub const CACHE_BYTES: u64 = 64 << 20;

  pub fn new(blobs: impl Blobs + 'static) -> Self {
    let mut state = State {
      paths: HashMap::new(),
      ids: HashMap::new(),
      next: ROOT,
      directories: BTreeSet::new(),
      files: HashMap::new(),
      recent: BTreeMap::new(),
      clock: 0,
      budget: MemoryBudget::new(Self::CACHE_BYTES),
      max_object: Self::MAX_OBJECT,
    };
    state.paths.insert(ROOT, String::new());
    state.ids.insert(String::new(), ROOT);
    Self {
      inner: Inner {
        blobs: Arc::new(blobs),
        state: Arc::new(Mutex::new(state)),
      },
    }
  }

  #[must_use]
  pub fn directory(self, path: &str) -> Self {
    self.lock().add_directory(path.trim_matches('/'));
    self
  }

  /// Pays for the objects this mount holds in memory from `budget`, which
  /// other mounts and stores may share, instead of from a budget of its own.
  #[must_use]
  pub fn with_memory_budget(self, budget: MemoryBudget) -> Self {
    {
      let mut state = self.lock();
      while state.evict() {}
      state.budget = budget;
    }
    self
  }

  /// Limits the objects a write or truncate may make to `bytes`, and at
  /// most [`MAX_FILE_SIZE`]. Larger objects already in the store can still
  /// be read.
  #[must_use]
  pub fn with_max_object_size(self, bytes: u64) -> Self {
    self.lock().max_object = bytes.min(MAX_FILE_SIZE);
    self
  }

  fn lock(&self) -> MutexGuard<'_, State> {
    self.inner.lock()
  }

  fn path(&self, node: NodeId) -> SysResult<String> {
    self.lock().path(node)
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
    let state = Arc::clone(&self.inner.state);
    let blobs = Arc::clone(&self.inner.blobs);
    let listed = prefix.clone();
    self
      .inner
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
            .chain(state.files.keys())
            .filter(|path| **path == key || path.starts_with(&prefix))
            .cloned()
            .collect();
          for path in doomed {
            state.forget(&path);
          }
          state
            .directories
            .retain(|directory| *directory != key && !directory.starts_with(&prefix));
          Ok(())
        })
      })
  }

  fn remote_children(&self, path: &str) -> Op<BTreeMap<String, Kind>> {
    let prefix = prefix_of(path);
    self
      .inner
      .blobs
      .list(&prefix)
      .map(move |keys| Ok(children(&prefix, keys)))
  }
}

impl Inner {
  fn lock(&self) -> MutexGuard<'_, State> {
    lock(&self.state)
  }

  /// Fails with `EFBIG` if an object can't be `size` bytes.
  fn fits(&self, size: u64) -> SysResult<()> {
    if size > self.lock().max_object {
      return Err(too_big());
    }
    Ok(())
  }

  /// Asks the store whether `key` is an object, and notes its size if so.
  /// This loads the object only if the store can't read ranges.
  fn probe(&self, key: String) -> Op<Option<NodeId>> {
    let state = Arc::clone(&self.state);
    if self.blobs.ranges() {
      return self.blobs.get_range(&key, 0, 0).map(move |found| {
        let mut state = lock(&state);
        // Contents cached from before may be stale, so this drops them.
        Ok(found.map(|(_, size)| state.store(&key, size)))
      });
    }
    self.blobs.get(&key).map(move |found| {
      let mut state = lock(&state);
      Ok(found.map(|data| state.fetched(&key, data).0))
    })
  }

  /// The size of `key`, from what's known or else from the store.
  fn size(&self, key: String) -> Op<u64> {
    if let Some(file) = self.lock().files.get(&key) {
      return Op::ok(file.size);
    }
    let state = Arc::clone(&self.state);
    self.probe(key.clone()).map(move |_| {
      let state = lock(&state);
      let file = state.files.get(&key);
      file
        .map(|file| file.size)
        .ok_or_else(|| SysError::not_found(&key))
    })
  }

  /// At most `len` bytes of `key` from `offset`: from the cache, else from a
  /// range read, else from the whole object.
  fn read(&self, key: String, offset: u64, len: u32) -> Op<Vec<u8>> {
    if let Some(data) = self.lock().cached(&key) {
      return Op::ok(slice(&data, offset, len).to_vec());
    }
    let state = Arc::clone(&self.state);
    if self.blobs.ranges() {
      return self.blobs.get_range(&key, offset, len).map(move |found| {
        let (mut data, size) = found.ok_or_else(|| SysError::not_found(&key))?;
        let mut state = lock(&state);
        if state.files.get(&key).is_none_or(|file| file.size != size) {
          state.store(&key, size);
        }
        data.truncate(len as usize);
        Ok(data)
      });
    }
    self.blobs.get(&key).map(move |found| {
      let data = found.ok_or_else(|| SysError::not_found(&key))?;
      let (_, data) = lock(&state).fetched(&key, data);
      Ok(slice(&data, offset, len).to_vec())
    })
  }

  /// The whole of `key`, for a call that changes it, with the reservation
  /// that pays for it. It's taken out of the cache, so that it can be
  /// changed in place rather than copied.
  fn take(&self, key: String) -> Op<(Vec<u8>, MemoryReservation)> {
    if let Some(Cached { data, held, .. }) = self.lock().uncache(&key) {
      let data = Arc::try_unwrap(data).unwrap_or_else(|shared| shared.to_vec());
      return Op::ok((data, held));
    }
    let state = Arc::clone(&self.state);
    self.blobs.get(&key).map(move |found| {
      let data = found.ok_or_else(|| SysError::not_found(&key))?;
      let mut state = lock(&state);
      state.store(&key, data.len() as u64);
      let held = state.reserve(data.len() as u64)?;
      Ok((data, held))
    })
  }

  /// Grows (or shrinks) `held` for an object of `size` bytes, if one may be
  /// that large.
  fn resize(&self, held: &mut MemoryReservation, size: u64) -> SysResult<()> {
    let mut state = self.lock();
    if size > state.max_object {
      return Err(too_big());
    }
    state.grow(held, size)
  }

  /// A copy of `data` to cache, if the budget has room for one.
  fn copy(&self, data: &[u8]) -> Option<(Arc<Vec<u8>>, MemoryReservation)> {
    let held = self.lock().reserve(data.len() as u64).ok()?;
    Some((Arc::new(data.to_vec()), held))
  }

  /// Puts `data` at `key`, and caches a copy if the budget has room. `held`
  /// pays for `data` until the store has it.
  fn put(&self, key: String, data: Vec<u8>, held: MemoryReservation) -> Op<NodeId> {
    let size = data.len() as u64;
    let copy = self.copy(&data);
    let state = Arc::clone(&self.state);
    self.blobs.put(&key, data).map(move |()| {
      drop(held);
      let mut state = lock(&state);
      let id = state.store(&key, size);
      if let Some((data, copy)) = copy {
        state.cache(&key, data, copy);
      }
      Ok(id)
    })
  }

  /// Takes `key`, resizes it to `size(len)` bytes, lets `change` change it,
  /// and puts it back.
  fn change(
    &self,
    key: String,
    size: impl FnOnce(u64) -> SysResult<u64> + Send + 'static,
    change: impl FnOnce(&mut Vec<u8>) + Send + 'static,
  ) -> Op<u64> {
    let inner = self.clone();
    self
      .take(key.clone())
      .and_then(move |(mut data, mut held)| {
        let before = data.len() as u64;
        let resized = size(before).and_then(|size| {
          inner.resize(&mut held, size)?;
          usize::try_from(size).map_err(|_| too_big())
        });
        match resized {
          Ok(size) => {
            data.resize(size, 0);
            change(&mut data);
            inner.put(key, data, held).map(move |_| Ok(before))
          }
          Err(error) => {
            // The object is unchanged, so it can go back in the cache.
            let mut state = inner.lock();
            if held.resize(before).is_ok() {
              state.cache(&key, Arc::new(data), held);
            }
            Op::err(error)
          }
        }
      })
  }
}

impl FileSystem for BlobFs {
  fn blocking(&self) -> bool {
    self.inner.blobs.blocking()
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
    let state = Arc::clone(&self.inner.state);
    let blobs = Arc::clone(&self.inner.blobs);
    self.inner.probe(key.clone()).and_then(move |found| {
      if let Some(id) = found {
        return Op::ok(id);
      }
      {
        let mut state = lock(&state);
        state.uncache(&key);
        state.files.remove(&key);
      }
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
    let state = Arc::clone(&self.inner.state);
    self.inner.size(path.clone()).map(move |_| {
      let state = lock(&state);
      let file = state.files.get(&path);
      file.ok_or_else(|| SysError::not_found(&path))?;
      Ok(metadata(node, file))
    })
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
        let state = Arc::clone(&self.inner.state);
        let blobs = Arc::clone(&self.inner.blobs);
        self
          .inner
          .probe(key.clone())
          .and_then(move |found| match found {
            Some(_) if exclusive => Op::err(SysError::exists(&key)),
            Some(id) => Op::ok(id),
            None => blobs.put(&key, Vec::new()).map(move |()| {
              let mut state = lock(&state);
              let id = state.store(&key, 0);
              if let Some(file) = state.files.get_mut(&key) {
                file.mode = mode & mode::PERMS;
              }
              // The object is known to be empty, so a first write needn't
              // fetch it.
              if let Ok(held) = state.reserve(0) {
                state.cache(&key, Arc::new(Vec::new()), held);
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
    self.inner.read(path, offset, len)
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
    let end = range.end as u64;
    if let Err(error) = self.inner.fits(end) {
      return Op::err(error);
    }
    let written = data.len() as u64;
    let change = move |contents: &mut Vec<u8>| contents[range].copy_from_slice(&data);
    self
      .inner
      .change(path, move |size| Ok(size.max(end)), change)
      .map(move |_| Ok(written))
  }

  // Like write, this reads the whole object, changes it and puts it back, so
  // it's only as atomic as the put: two at once on one path can still lose one.
  fn append(&self, node: NodeId, data: Vec<u8>) -> Op<u64> {
    let path = match self.path(node) {
      Ok(path) => path,
      Err(error) => return Op::err(error),
    };
    let len = data.len() as u64;
    let size = move |size: u64| span(size, len).map(|range| range.end as u64);
    let change = move |contents: &mut Vec<u8>| {
      let start = contents.len() - data.len();
      contents[start..].copy_from_slice(&data);
    };
    self.inner.change(path, size, change)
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
      Ok(size) => size.map(|range| range.end as u64),
      Err(error) => return Op::err(error),
    };
    if let Some(Err(error)) = size.map(|size| self.inner.fits(size)) {
      return Op::err(error);
    }
    let state = Arc::clone(&self.inner.state);
    let key = path.clone();
    let apply = move |()| {
      let mut state = lock(&state);
      if let Some(stored) = state.files.get_mut(&key) {
        if let Some(mode) = attr.mode {
          stored.mode = mode & mode::PERMS;
        }
        if let Some(TimeSet::At(time)) = attr.mtime {
          stored.modified = time;
        }
      }
      Ok(())
    };
    let known = self.lock().files.get(&path).map(|file| file.size);
    match size {
      Some(size) if known != Some(size) => self
        .inner
        .change(path, move |_| Ok(size), |_| {})
        .map(move |_| apply(())),
      _ => self.inner.size(path).map(move |_| apply(())),
    }
  }

  fn readdir(&self, dir: NodeId, cursor: Option<String>, limit: u32) -> Op<Page> {
    let path = match self.path(dir) {
      Ok(path) => path,
      Err(error) => return Op::err(error),
    };
    let state = Arc::clone(&self.inner.state);
    self.remote_children(&path).map(move |remote| {
      let mut state = lock(&state);
      let mut entries = state.local_children(&path);
      for (name, kind) in remote {
        if kind == Kind::Directory {
          state.add_directory(&join(&path, &name));
        }
        entries.insert(name, kind);
      }
      let limit = limit.max(1) as usize;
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
    if !self.inner.blobs.deletes() {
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
    // The target may be in the store though this mount hasn't seen it.
    let vacant = if mode == RenameMode::NoReplace {
      let exists = |target: &str| SysError::exists(target);
      if self.lock().files.contains_key(&target) {
        return Op::err(exists(&target));
      }
      let probed = target.clone();
      self
        .inner
        .probe(target.clone())
        .map(move |found| found.map_or(Ok(()), |_| Err(exists(&probed))))
    } else {
      Op::ok(())
    };
    let inner = self.inner.clone();
    vacant.and_then(move |()| {
      if source == target {
        // A file renamed onto itself stays where it is.
        return inner.size(source).map(|_| Ok(()));
      }
      let state = Arc::clone(&inner.state);
      let blobs = Arc::clone(&inner.blobs);
      inner.take(source.clone()).and_then(move |(data, held)| {
        let size = data.len() as u64;
        let copy = inner.copy(&data);
        blobs.put(&target, data).and_then(move |()| {
          drop(held);
          blobs.delete(&source).map(move |()| {
            let mut state = lock(&state);
            state.forget(&target);
            let id = state.id(&source);
            state.ids.remove(&source);
            state.paths.insert(id, target.clone());
            state.ids.insert(target.clone(), id);
            state.uncache(&source);
            let mut file = state.files.remove(&source).unwrap_or(File {
              size,
              mode: mode::FILE,
              modified: Timestamp::ZERO,
              cached: None,
            });
            file.size = size;
            state.files.insert(target.clone(), file);
            if let Some((data, copy)) = copy {
              state.cache(&target, data, copy);
            }
            state.add_directory(parent_of(&target).0);
            Ok(())
          })
        })
      })
    })
  }

  fn unlink(&self, dir: NodeId, name: &str, kind: RemoveKind) -> Op<()> {
    let key = match self.path(dir) {
      Ok(dir) => join(&dir, name),
      Err(error) => return Op::err(error),
    };
    let state = Arc::clone(&self.inner.state);
    if !self.lock().is_directory(&key) {
      if kind == RemoveKind::EmptyDir {
        return Op::err(SysError::not_directory(&key));
      }
      return self.inner.blobs.delete(&key).map(move |()| {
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
    let held = self.inner.fits(data.len() as u64).and_then(|()| {
      let mut state = self.lock();
      state.reserve(data.len() as u64)
    });
    let held = match held {
      Ok(held) => held,
      Err(error) => return Op::err(error),
    };
    let state = Arc::clone(&self.inner.state);
    self
      .inner
      .put(key.clone(), data.to_vec(), held)
      .map(move |id| {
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
