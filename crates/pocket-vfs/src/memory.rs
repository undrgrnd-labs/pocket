mod log;
mod metadata;

use log::{
  CHECKPOINT_DEPTH, History, Log, Mode, SEGMENT_FORMAT, Segment, SegmentRecord, Step,
  Touched, check_tree, checkpoint_due,
};

use metadata::{
  Index, MetadataCache, MetadataPage, NodeLink, NodeRef, PAGE_NODES, PageLink,
  PageRecord, decode_node,
};

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use pocket_abi::{
  Conflicts, DirEntry, Errno, Kind, Metadata, MountCaps, OWNER, RemoveKind, RenameMode,
  SysError, SysResult, TimeSet, Timestamp, lock, mode,
};
use pocket_contracts::{VmBuffer, VmBytes};

use serde::{Deserialize, Serialize};

use crate::Op;
use crate::budget::{MemoryBudget, MemoryReservation, PersistenceLimit};
use crate::fs::{Attr, FileSystem, NodeId, Page, WallClock, span, stale};
use crate::objects::Objects;
use crate::txn::{ReadSet, Staged, Txn, Version};

const ROOT: NodeId = 1;

/// A list of weak references is swept of dead ones each time its length
/// reaches a power of two this large or larger.
const SWEEP_FROM: usize = 1024;

/// A file's contents: bytes in memory, or an object in a durable store,
/// read the first time something needs the bytes. Every copy of a node
/// shares the one load, which the store's [`Files`] cache may drop again
/// under pressure; the next read loads it once more.
#[derive(Debug, Clone)]
enum Data {
  Bytes(Arc<Vec<u8>>),
  Stored {
    id: String,
    size: u64,
    loaded: Arc<Loaded>,
  },
}

impl Default for Data {
  fn default() -> Self {
    Self::Bytes(Arc::default())
  }
}

/// A file's bytes, borrowed from its node or shared with its load.
enum Contents<'a> {
  Borrowed(&'a [u8]),
  Shared(Arc<[u8]>),
}

impl std::ops::Deref for Contents<'_> {
  type Target = [u8];

  fn deref(&self) -> &[u8] {
    match self {
      Self::Borrowed(bytes) => bytes,
      Self::Shared(bytes) => bytes,
    }
  }
}

impl Data {
  fn len(&self) -> u64 {
    match self {
      Self::Bytes(bytes) => bytes.len() as u64,
      Self::Stored { size, .. } => *size,
    }
  }

  /// The bytes this holds in memory of its own: a stored file's load
  /// belongs to the store's [`Files`] cache, not to the node.
  fn held(&self) -> u64 {
    match self {
      Self::Bytes(bytes) => bytes.len() as u64,
      Self::Stored { .. } => 0,
    }
  }

  fn bytes(&self, objects: Option<&dyn Objects>) -> SysResult<Contents<'_>> {
    match self {
      Self::Bytes(bytes) => Ok(Contents::Borrowed(bytes)),
      Self::Stored { id, size, loaded } => {
        loaded.get(id, *size, objects).map(Contents::Shared)
      }
    }
  }

  fn bytes_mut(&mut self, objects: Option<&dyn Objects>) -> SysResult<&mut Vec<u8>> {
    if let Self::Stored { .. } = self {
      *self = Self::Bytes(Arc::new(self.bytes(objects)?.to_vec()));
    }
    let Self::Bytes(bytes) = self else {
      unreachable!("a stored file was just replaced by its bytes");
    };
    Ok(Arc::make_mut(bytes))
  }
}

/// A stored file's contents once something has read them, shared by every
/// copy of its node. The store's [`Files`] cache counts them, and drops
/// them to free memory: they're in the store, so the next read loads them
/// again.
struct LoadedData {
  bytes: Arc<[u8]>,
  _reservation: MemoryReservation,
}

struct Loaded {
  bytes: Mutex<Option<LoadedData>>,
  files: Weak<Files>,
}

impl Loaded {
  fn new(files: &Arc<Files>) -> Self {
    Self {
      bytes: Mutex::new(None),
      files: Arc::downgrade(files),
    }
  }

  fn slot(&self) -> MutexGuard<'_, Option<LoadedData>> {
    lock(&self.bytes)
  }

  /// The contents of object `id`, `size` bytes long, loading them from
  /// `objects` if they aren't in memory.
  fn get(
    self: &Arc<Self>,
    id: &str,
    size: u64,
    objects: Option<&dyn Objects>,
  ) -> SysResult<Arc<[u8]>> {
    if let Some(bytes) = &*self.slot() {
      return Ok(Arc::clone(&bytes.bytes));
    }
    let objects =
      objects.ok_or_else(|| SysError::io(format!("no store to load {id} from")))?;
    let files = self
      .files
      .upgrade()
      .ok_or_else(|| SysError::io("file cache has been dropped"))?;
    let reservation = files.reserve(size)?;
    let bytes = objects.get(id).wait()?;
    if bytes.len() as u64 != size {
      return Err(SysError::io(format!(
        "object {id} has {} bytes, not {size}",
        bytes.len()
      )));
    }
    let bytes: Arc<[u8]> = bytes.into();
    {
      let mut slot = self.slot();
      if let Some(raced) = &*slot {
        return Ok(Arc::clone(&raced.bytes));
      }
      *slot = Some(LoadedData {
        bytes: Arc::clone(&bytes),
        _reservation: reservation,
      });
    }
    if let Some(files) = self.files.upgrade() {
      files.loaded(self, size);
    }
    Ok(bytes)
  }

  /// Drops the bytes, returning how many there were.
  fn evict(&self) -> u64 {
    self
      .slot()
      .take()
      .map_or(0, |bytes| bytes.bytes.len() as u64)
  }
}

impl Drop for Loaded {
  fn drop(&mut self) {
    let bytes = self
      .bytes
      .get_mut()
      .unwrap_or_else(PoisonError::into_inner)
      .take();
    if let (Some(bytes), Some(files)) = (bytes, self.files.upgrade()) {
      files.forget(bytes.bytes.len() as u64);
    }
  }
}

impl std::fmt::Debug for Loaded {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let loaded = self.slot().as_ref().map(|bytes| bytes.bytes.len());
    formatter
      .debug_struct("Loaded")
      .field("bytes", &loaded)
      .finish()
  }
}

/// The stored files a durable store's working trees have loaded: how many
/// bytes they hold, and the order they loaded in, which is the order
/// [`shrink`](Self::shrink) drops them in. It's bounded at `capacity`
/// bytes, if it has one.
#[derive(Debug)]
struct Files {
  state: Mutex<FilesState>,
  budget: Mutex<MemoryBudget>,
  evicted: AtomicU64,
  evicted_bytes: AtomicU64,
}

#[derive(Debug, Default)]
struct FilesState {
  order: VecDeque<Weak<Loaded>>,
  bytes: u64,
  capacity: Option<u64>,
}

impl Default for Files {
  fn default() -> Self {
    Self {
      state: Mutex::default(),
      budget: Mutex::new(MemoryBudget::new(u64::MAX)),
      evicted: AtomicU64::new(0),
      evicted_bytes: AtomicU64::new(0),
    }
  }
}

impl Files {
  fn reserve(&self, size: u64) -> SysResult<MemoryReservation> {
    let budget = lock(&self.budget).clone();
    if let Ok(reservation) = budget.reserve(size) {
      Ok(reservation)
    } else {
      self.shrink(0);
      budget.reserve(size)
    }
  }

  fn state(&self) -> MutexGuard<'_, FilesState> {
    lock(&self.state)
  }

  fn bytes(&self) -> u64 {
    self.state().bytes
  }

  /// Counts `size` bytes `loaded` just loaded, and drops the oldest loads
  /// if that takes the cache over its bound.
  fn loaded(&self, loaded: &Arc<Loaded>, size: u64) {
    let capacity = {
      let mut state = self.state();
      state.bytes += size;
      if sweep_due(state.order.len()) {
        state.order.retain(|loaded| loaded.strong_count() > 0);
      }
      state.order.push_back(Arc::downgrade(loaded));
      state.capacity
    };
    if let Some(capacity) = capacity {
      self.shrink(capacity);
    }
  }

  /// Uncounts the bytes of a load that was dropped with its nodes.
  fn forget(&self, size: u64) {
    let mut state = self.state();
    state.bytes = state.bytes.saturating_sub(size);
  }

  /// Drops the oldest loads until at most `bytes` remain, and returns how
  /// many bytes it dropped.
  fn shrink(&self, bytes: u64) -> u64 {
    let mut freed = 0;
    loop {
      let next = {
        let mut state = self.state();
        if state.bytes <= bytes {
          break;
        }
        match state.order.pop_front() {
          Some(next) => next,
          None => break,
        }
      };
      let Some(loaded) = next.upgrade() else {
        continue;
      };
      let dropped = loaded.evict();
      if dropped > 0 {
        let mut state = self.state();
        state.bytes = state.bytes.saturating_sub(dropped);
        freed += dropped;
        self.evicted.fetch_add(1, Ordering::Relaxed);
        self.evicted_bytes.fetch_add(dropped, Ordering::Relaxed);
      }
    }
    freed
  }
}

/// About what one node costs in memory apart from its contents: the node,
/// its entry in a tree's map, and its names. Accounting multiplies it by
/// the number of nodes rather than measuring each.
const NODE_BYTES: u64 = 256;

#[derive(Debug, Clone)]
struct Node {
  metadata_charge: Option<Arc<MemoryReservation>>,
  kind: Kind,
  mode: u32,
  nlink: u32,
  data: Data,
  entries: BTreeMap<String, NodeId>,
  target: String,
  parent: Option<(NodeId, String)>,
  modified: Timestamp,
  changed: Timestamp,
  accessed: Timestamp,
  revision: u64,
  /// Part of a content-addressed store, where a name stands for its
  /// contents: see [`ADDRESSED`]. Inherited by everything created inside.
  addressed: bool,
}

impl Node {
  /// A copy of this node's attributes, with no contents, entries or place
  /// in the tree.
  fn attributes(&self) -> Self {
    Self {
      metadata_charge: None,
      kind: self.kind,
      mode: self.mode,
      nlink: self.nlink,
      data: Data::default(),
      entries: BTreeMap::new(),
      target: self.target.clone(),
      parent: None,
      modified: self.modified,
      changed: self.changed,
      accessed: self.accessed,
      revision: self.revision,
      addressed: self.addressed,
    }
  }

  fn metadata_bytes(&self) -> u64 {
    NODE_BYTES
      + self.target.len() as u64
      + self
        .parent
        .as_ref()
        .map_or(0, |(_, name)| name.len() as u64)
      + self
        .entries
        .keys()
        .map(|name| 64 + name.len() as u64)
        .sum::<u64>()
  }

  fn new(kind: Kind, mode: u32, now: Timestamp) -> Self {
    Self {
      metadata_charge: None,
      kind,
      mode: mode & mode::PERMS,
      nlink: if kind == Kind::Directory { 2 } else { 1 },
      data: Data::default(),
      entries: BTreeMap::new(),
      target: String::new(),
      parent: None,
      modified: now,
      changed: now,
      accessed: now,
      revision: 0,
      addressed: false,
    }
  }

  fn size(&self) -> u64 {
    match self.kind {
      Kind::File => self.data.len(),
      Kind::Symlink => self.target.len() as u64,
      Kind::Directory => self.entries.len() as u64,
      Kind::Pipe | Kind::Stream => 0,
    }
  }
}

type Tree = HashMap<NodeId, NodeRef>;
const INDEX_NODE_BYTES: u64 = 64;

#[derive(Debug)]
struct StoredTree {
  nodes: Tree,
  charge: MemoryReservation,
}

impl std::ops::Deref for StoredTree {
  type Target = Tree;
  fn deref(&self) -> &Tree {
    &self.nodes
  }
}

fn metadata_bytes(tree: &Tree) -> SysResult<u64> {
  tree
    .values()
    .try_fold(tree.len() as u64 * INDEX_NODE_BYTES, |total, node| {
      Ok(total.saturating_add(node.metadata_bytes()?))
    })
}

fn index_bytes(tree: &Tree) -> u64 {
  tree
    .values()
    .fold(tree.len() as u64 * INDEX_NODE_BYTES, |bytes, node| {
      bytes
        + match node {
          NodeRef::Memory(node) => node.metadata_bytes(),
          NodeRef::Page { .. } => 0,
        }
    })
}

fn get(tree: &Tree, id: NodeId) -> SysResult<Option<Arc<Node>>> {
  tree.get(&id).map(NodeRef::load).transpose()
}

fn empty_tree() -> Tree {
  let mut tree = Tree::new();
  tree.insert(
    ROOT,
    Arc::new(Node::new(Kind::Directory, mode::DIR, Timestamp::now())).into(),
  );
  tree
}

fn conflict(reason: impl Into<String>) -> SysError {
  SysError::new(Errno::Estale, reason)
}

fn revision(tree: &Tree, id: NodeId) -> Option<u64> {
  tree.get(&id).map(NodeRef::revision)
}

fn entry(tree: &Tree, dir: NodeId, name: &str) -> SysResult<Option<NodeId>> {
  Ok(get(tree, dir)?.and_then(|node| node.entries.get(name).copied()))
}

fn changed_names<'a>(base: &'a Node, next: &'a Node) -> BTreeSet<&'a str> {
  base
    .entries
    .keys()
    .chain(next.entries.keys())
    .map(String::as_str)
    .filter(|name| base.entries.get(*name) != next.entries.get(*name))
    .collect()
}

/// The control that marks a directory as a content-addressed store, as
/// `ChunkedFs` does: a file's name there stands for its contents, which
/// never change, and everything created inside inherits the mark. Two sides
/// that both add a file under the same name with the same contents made the
/// same change, so it isn't a conflict, and nor is one side reading or
/// rewriting the metadata of a file the other side also has. Removing one
/// still conflicts with the other side touching it.
pub const ADDRESSED: &str = "memory.addressed";

fn is_addressed(tree: &Tree, id: NodeId) -> SysResult<bool> {
  Ok(get(tree, id)?.is_some_and(|node| node.addressed))
}

/// Whether `ours` and `theirs` are files in an addressed store with the same
/// mode and contents.
fn same_file(
  head: &Tree,
  theirs: Option<NodeId>,
  next: &Tree,
  ours: Option<NodeId>,
  objects: Option<&dyn Objects>,
) -> SysResult<bool> {
  let (Some(theirs), Some(ours)) = (
    theirs.map(|id| get(head, id)).transpose()?.flatten(),
    ours.map(|id| get(next, id)).transpose()?.flatten(),
  ) else {
    return Ok(false);
  };
  if theirs.kind != Kind::File
    || ours.kind != Kind::File
    || !theirs.addressed
    || !ours.addressed
    || theirs.mode != ours.mode
    || theirs.data.len() != ours.data.len()
  {
    return Ok(false);
  }
  if let (Data::Stored { id: a, .. }, Data::Stored { id: b, .. }) =
    (&theirs.data, &ours.data)
  {
    return Ok(a == b);
  }
  Ok(*theirs.data.bytes(objects)? == *ours.data.bytes(objects)?)
}

fn validate(
  staged: &Staged,
  [base, head, next]: [&Tree; 3],
  objects: Option<&dyn Objects>,
) -> SysResult<()> {
  for (dir, name) in &staged.reads.names {
    let theirs = entry(head, *dir, name)?;
    if entry(base, *dir, name)? != theirs
      && !(is_addressed(head, *dir)?
        && same_file(head, theirs, next, entry(next, *dir, name)?, objects)?)
    {
      return Err(conflict(format!(
        "{name} in directory {dir} changed since it was read"
      )));
    }
  }
  for id in &staged.reads.nodes {
    // An addressed file's contents never change, so reading one is only
    // stale if it's gone.
    let still_there = is_addressed(head, *id)? && is_addressed(base, *id)?;
    if revision(base, *id) != revision(head, *id) && !still_there {
      return Err(conflict(format!("node {id} changed since it was read")));
    }
  }
  for id in &staged.writes {
    match (get(base, *id)?, get(head, *id)?, get(next, *id)?) {
      (Some(before), Some(current), Some(after))
        if before.kind == Kind::Directory && after.kind == Kind::Directory =>
      {
        // A directory's place in the tree is its own, as a file's contents
        // are: both sides moving it somewhere different conflicts.
        if after.parent != before.parent
          && current.parent != before.parent
          && current.parent != after.parent
        {
          return Err(conflict(format!("directory {id} was moved by both sides")));
        }
        for name in changed_names(&before, &after) {
          let theirs = current.entries.get(name).copied();
          if before.entries.get(name).copied() != theirs
            && !(current.addressed
              && same_file(
                head,
                theirs,
                next,
                after.entries.get(name).copied(),
                objects,
              )?)
          {
            return Err(conflict(format!(
              "{name} in directory {id} was changed by both sides"
            )));
          }
        }
      }
      (Some(_), Some(current), Some(after)) if current.addressed && after.addressed => {}
      _ if revision(base, *id) != revision(head, *id) => {
        return Err(conflict(format!("node {id} was written by both sides")));
      }
      _ => {}
    }
  }
  Ok(())
}

/// The trees of the versions a store has loaded or published, by version.
///
/// A durable store's cache is bounded: past `capacity` it evicts the least
/// recently used tree, which loads again from the objects the next time
/// something asks for it. A store without objects can't evict anything,
/// because the cache is the only copy of its versions, so its `capacity` is
/// `None` and it grows with every version.
#[derive(Debug)]
struct Versions {
  trees: HashMap<Version, Cached>,
  sequence: u64,
  capacity: Option<usize>,
  /// Bumped on every use, so the smallest `used` is the least recent.
  clock: u64,
  /// About what the cached trees cost, apart from file contents: see
  /// [`NODE_BYTES`].
  bytes: u64,
}

#[derive(Debug)]
struct Cached {
  tree: Arc<StoredTree>,
  segment: Arc<Segment>,
  used: u64,
  bytes: u64,
}

impl Versions {
  fn get(&mut self, version: &Version) -> Option<Arc<StoredTree>> {
    self.clock += 1;
    let cached = self.trees.get_mut(version)?;
    cached.used = self.clock;
    Some(Arc::clone(&cached.tree))
  }

  fn segment(&self, version: &Version) -> Option<Arc<Segment>> {
    self
      .trees
      .get(version)
      .map(|cached| Arc::clone(&cached.segment))
  }

  fn insert(&mut self, version: Version, tree: Arc<StoredTree>, segment: Arc<Segment>) {
    self.clock += 1;
    let bytes = tree.charge.bytes();
    self.bytes += bytes;
    let replaced = self.trees.insert(
      version,
      Cached {
        tree,
        segment,
        used: self.clock,
        bytes,
      },
    );
    if let Some(replaced) = replaced {
      self.bytes -= replaced.bytes;
    }
    self.evict();
  }

  fn evict(&mut self) {
    let Some(capacity) = self.capacity else {
      return;
    };
    self.shrink(capacity);
  }

  /// Drops the least recently used trees until `capacity` remain, and
  /// returns about how many bytes that freed.
  fn shrink(&mut self, capacity: usize) -> u64 {
    let before = self.bytes;
    while self.trees.len() > capacity {
      let Some(oldest) = self
        .trees
        .iter()
        .min_by_key(|(_, cached)| cached.used)
        .map(|(version, _)| version.clone())
      else {
        break;
      };
      if let Some(cached) = self.trees.remove(&oldest) {
        self.bytes -= cached.bytes;
      }
    }
    before - self.bytes
  }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct NodeRecord {
  id: NodeId,
  kind: Kind,
  mode: u32,
  nlink: u32,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  data: Option<String>,
  /// A file's size, so it can be loaded on first read. Every file's record
  /// has one; a record that has `data` and no `size` is corrupt.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  size: Option<u64>,
  #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
  entries: BTreeMap<String, NodeId>,
  #[serde(default, skip_serializing_if = "String::is_empty")]
  target: String,
  parent: Option<(NodeId, String)>,
  modified: Timestamp,
  changed: Timestamp,
  accessed: Timestamp,
  revision: u64,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  addressed: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct NodeView<'a> {
  id: NodeId,
  kind: Kind,
  mode: u32,
  nlink: u32,
  #[serde(skip_serializing_if = "Option::is_none")]
  data: Option<String>,
  #[serde(skip_serializing_if = "Option::is_none")]
  size: Option<u64>,
  #[serde(skip_serializing_if = "BTreeMap::is_empty")]
  entries: &'a BTreeMap<String, NodeId>,
  #[serde(skip_serializing_if = "str::is_empty")]
  target: &'a str,
  parent: &'a Option<(NodeId, String)>,
  modified: Timestamp,
  changed: Timestamp,
  accessed: Timestamp,
  revision: u64,
  #[serde(skip_serializing_if = "std::ops::Not::not")]
  addressed: bool,
}

#[derive(Serialize)]
struct NodesView<'a> {
  #[serde(skip_serializing_if = "Option::is_none")]
  format: Option<u32>,
  #[serde(skip_serializing_if = "Option::is_none")]
  metadata_page: Option<u32>,
  nodes: Vec<NodeView<'a>>,
  #[serde(flatten)]
  history: Option<&'a History<log::Attrs>>,
}

#[derive(Debug, Serialize, Deserialize)]
struct TreeRecord {
  format: u32,
  nodes: Vec<NodeRecord>,
  /// For a checkpoint, the version's history.
  #[serde(flatten, default)]
  history: History<log::Attrs>,
}

const TREE_FORMAT: u32 = 1;

/// How many segments back [`MemoryStore::chain`] looks for a base.
const CHAIN: usize = 256;
const BLOCK: u64 = 1 << 20;
const BLOCKS: u64 = 1 << 33;

/// Whether a list of weak references `len` long is due a sweep.
fn sweep_due(len: usize) -> bool {
  len >= SWEEP_FROM && len.is_power_of_two()
}

fn corrupt(version: &Version, error: impl std::fmt::Display) -> SysError {
  SysError::io(format!("version {version}: {error}"))
}

struct Store {
  caps: MountCaps,
  ids: AtomicU64,
  versions: Mutex<Versions>,
  objects: Option<Arc<dyn Objects>>,
  contents: Mutex<HashMap<usize, (Weak<Node>, String)>>,
  block: Mutex<(NodeId, NodeId)>,
  /// The stored files loaded so far, which can be dropped and loaded again.
  files: Arc<Files>,
  metadata: Arc<MetadataCache>,
  dirty: Mutex<MemoryBudget>,
  namespace: Mutex<MemoryBudget>,
  indexes: Mutex<MemoryBudget>,
  persistence: Mutex<PersistenceLimit>,
  /// How many working trees are open on this store, to share its memory
  /// out between them.
  users: AtomicUsize,
}

impl std::fmt::Debug for Store {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("Store")
      .field("caps", &self.caps)
      .field("durable", &self.objects.is_some())
      .finish_non_exhaustive()
  }
}

/// The versions of an in-memory filesystem, shared by every working tree
/// open on it. Several [`Memory`]s over one `MemoryStore` are several
/// sandboxes' views of one mount: each commit [stages](Txn::stage) a new
/// version into the store, and a [`rebase`](Txn::rebase) combines commits
/// that landed since a working tree's base, as the store's
/// [`MountCaps::conflicts`] policy says. Cloning it gives another handle on
/// the same store.
///
/// Every version is the version it was made on plus the operations that
/// made it, a segment of the log described in the [`log`] module, and a
/// rebase replays those operations onto another commit.
///
/// A store made with [`new`](Self::new) keeps every version in memory
/// forever, and names a version by a sequence number. One made with
/// [`durable`](Self::durable) saves each version to an [`Objects`] store,
/// with the contents of each file, and names it by its record's id: a
/// segment record, holding the operations, or every so often a tree
/// record, holding the whole tree as well. It keeps only [a few](Self::TREES)
/// trees in memory, along with the file contents that were loaded, and
/// loads a version it dropped from the nearest tree record, replaying the
/// segments since. That is the mount of a durable machine.
#[derive(Debug, Clone)]
pub struct MemoryStore {
  store: Arc<Store>,
}

impl Default for MemoryStore {
  fn default() -> Self {
    Self::new(MountCaps::SCRATCH)
  }
}

impl MemoryStore {
  /// How many versions' trees a durable store keeps in memory by default.
  /// A working tree holds its own copy of the tree it checked out, so the
  /// cache only needs the versions in play at once: a commit's base, the head
  /// it rebases onto and the version it staged, plus a few recent ones that
  /// other working trees over the same store check out.
  pub const TREES: usize = 16;

  /// A store that keeps every version in memory, and never forgets one.
  pub fn new(caps: MountCaps) -> Self {
    Self::build(caps, None)
  }

  /// A store that saves every version to `objects`, and keeps the
  /// [`TREES`](Self::TREES) most recently used ones in memory.
  pub fn durable(caps: MountCaps, objects: impl Objects + 'static) -> Self {
    Self::build(caps, Some(Arc::new(objects)))
  }

  /// Keeps up to `trees` versions in memory, at least one, instead of
  /// [`TREES`](Self::TREES). Only a durable store has a bound: one without
  /// objects ignores this, because its memory is the only copy.
  #[must_use]
  pub fn with_cache(self, trees: usize) -> Self {
    if self.is_durable() {
      let mut versions = self.lock();
      versions.capacity = Some(trees.max(1));
      versions.evict();
    }
    self
  }

  fn build(caps: MountCaps, objects: Option<Arc<dyn Objects>>) -> Self {
    Self {
      store: Arc::new(Store {
        caps,
        ids: AtomicU64::new(ROOT + 1),
        versions: Mutex::new(Versions {
          trees: HashMap::new(),
          sequence: 0,
          capacity: objects.is_some().then_some(Self::TREES),
          clock: 0,
          bytes: 0,
        }),
        objects,
        contents: Mutex::new(HashMap::new()),
        block: Mutex::new((0, 0)),
        files: Arc::default(),
        metadata: Arc::default(),
        dirty: Mutex::new(MemoryBudget::new(u64::MAX)),
        namespace: Mutex::new(MemoryBudget::new(u64::MAX)),
        indexes: Mutex::new(MemoryBudget::new(u64::MAX)),
        persistence: Mutex::new(
          PersistenceLimit::new(2).expect("nonzero persistence limit"),
        ),
        users: AtomicUsize::new(0),
      }),
    }
  }

  /// The object ids a durable version's record refers to, without loading
  /// any of them: its metadata pages, or for a segment the version it was
  /// made on, and one per distinct file contents. `record` is the object a
  /// durable [`Version`] names. A store collecting garbage marks these
  /// alongside the record itself. Fails with `EIO` if `record` isn't a
  /// version record this version of the format understands.
  pub fn references(record: &[u8]) -> SysResult<BTreeSet<String>> {
    let Some((mut pages, files)) = Self::metadata_references(record)? else {
      return Err(SysError::io("not a tree or metadata page record"));
    };
    pages.extend(files);
    Ok(pages)
  }

  /// Splits a metadata record into the records it needs to load, child
  /// pages or the version a segment was made on, and file objects.
  pub fn metadata_references(
    record: &[u8],
  ) -> SysResult<Option<(BTreeSet<String>, BTreeSet<String>)>> {
    let Some((pages, nodes)) = Self::metadata_nodes(record)? else {
      return Ok(None);
    };
    let files: BTreeSet<_> = nodes.into_iter().filter_map(|node| node.data).collect();
    for id in pages.iter().chain(&files) {
      crate::check_id(id)?;
    }
    Ok(Some((pages, files)))
  }

  /// The node ID blocks a durable version's tree uses.
  pub fn node_blocks(
    objects: &dyn Objects,
    version: &Version,
  ) -> SysResult<BTreeSet<u64>> {
    let mut blocks = BTreeSet::new();
    let mut visited = BTreeSet::new();
    let mut pending = vec![version.0.clone()];
    while let Some(id) = pending.pop() {
      if !visited.insert(id.clone()) {
        continue;
      }
      crate::check_id(&id)?;
      let record = objects.get(&id).wait()?;
      let (pages, nodes) = Self::metadata_nodes(&record)?
        .ok_or_else(|| SysError::io(format!("object {id} is not a tree record")))?;
      for node in nodes {
        if node.id > ROOT {
          let block = (node.id - ROOT - 1) / BLOCK;
          if block >= BLOCKS {
            return Err(SysError::invalid(format!(
              "version {} has a node id past the store's range",
              version.0
            )));
          }
          blocks.insert(block);
        }
      }
      pending.extend(pages);
    }
    Ok(blocks)
  }

  fn metadata_nodes(
    record: &[u8],
  ) -> SysResult<Option<(BTreeSet<String>, Vec<NodeRecord>)>> {
    if !metadata::is_format_one(record) {
      metadata::check_size(record.len(), metadata::INDEX_BYTES)?;
    }
    let value: serde_json::Value = match serde_json::from_slice(record) {
      Ok(value) => value,
      Err(_) => return Ok(None),
    };
    let (pages, nodes) = if value.get("metadata_page").is_some() {
      let record: PageRecord =
        serde_json::from_value(value).map_err(|error| SysError::io(error.to_string()))?;
      if record.metadata_page != 1 || record.nodes.len() > PAGE_NODES {
        return Err(SysError::io("unsupported metadata page"));
      }
      (BTreeSet::new(), record.nodes)
    } else {
      match value.get("format").and_then(serde_json::Value::as_u64) {
        Some(1) => {
          let record: TreeRecord = serde_json::from_value(value)
            .map_err(|error| SysError::io(error.to_string()))?;
          let mut nodes = record.nodes;
          nodes.extend(record.history.nodes());
          (BTreeSet::new(), nodes)
        }
        Some(2) => {
          let index: Index = serde_json::from_value(value)
            .map_err(|error| SysError::io(error.to_string()))?;
          (
            index.pages.into_iter().map(|page| page.object).collect(),
            index.history.nodes(),
          )
        }
        // A segment needs its parent's tree to load.
        Some(format) if format == u64::from(SEGMENT_FORMAT) => {
          let record: SegmentRecord<log::Attrs> = serde_json::from_value(value)
            .map_err(|error| SysError::io(error.to_string()))?;
          let parent = record.history.parent.iter().map(|parent| parent.0.clone());
          (parent.collect(), record.history.nodes())
        }
        Some(format) => {
          return Err(SysError::io(format!(
            "tree format {format} is not supported"
          )));
        }
        None => return Ok(None),
      }
    };
    Ok(Some((pages, nodes)))
  }

  /// Bounds decoded metadata pages cached for all checkouts.
  #[must_use]
  pub fn with_metadata_cache(self, bytes: u64) -> Self {
    self.store.metadata.capacity(bytes);
    self
  }

  /// Approximate bytes held by the decoded metadata cache.
  pub fn metadata_bytes(&self) -> u64 {
    self.store.metadata.bytes()
  }

  /// Charges cached files and decoded pages to a shared budget.
  #[must_use]
  pub fn with_cache_budget(self, budget: MemoryBudget) -> Self {
    self.trim();
    *lock(&self.store.files.budget) = budget.clone();
    self.store.metadata.budget(budget);
    self
  }

  /// Charges working-tree names and nodes to a shared budget.
  #[must_use]
  pub fn with_metadata_budget(self, budget: MemoryBudget) -> Self {
    *lock(&self.store.namespace) = budget;
    self
  }

  /// Charges decoded tree indexes to a shared budget.
  #[must_use]
  pub fn with_index_budget(self, budget: MemoryBudget) -> Self {
    *lock(&self.store.indexes) = budget;
    self
  }

  /// Charges written file contents to a shared budget.
  #[must_use]
  pub fn with_dirty_budget(self, budget: MemoryBudget) -> Self {
    *lock(&self.store.dirty) = budget;
    self
  }

  /// Limits how many tree saves run at once.
  #[must_use]
  pub fn with_persistence_limit(self, limit: PersistenceLimit) -> Self {
    *lock(&self.store.persistence) = limit;
    self
  }

  /// Whether the store saves its versions to an [`Objects`] store.
  pub fn is_durable(&self) -> bool {
    self.store.objects.is_some()
  }

  /// The capabilities every working tree over this store declares.
  pub fn caps(&self) -> MountCaps {
    self.store.caps
  }

  /// How many versions' trees are in memory.
  pub fn versions(&self) -> usize {
    self.lock().trees.len()
  }

  /// Bounds the stored files that working trees have loaded at `bytes`:
  /// past that, the ones loaded first are dropped, and load again from the
  /// objects when something reads them. Only a durable store has files to
  /// drop; one without objects ignores this.
  #[must_use]
  pub fn with_file_cache(self, bytes: u64) -> Self {
    if self.is_durable() {
      self.store.files.state().capacity = Some(bytes);
      self.store.files.shrink(bytes);
    }
    self
  }

  /// The bytes of stored files that working trees have loaded, and that
  /// [`trim`](Self::trim) could drop.
  pub fn loaded_bytes(&self) -> u64 {
    self.store.files.bytes()
  }

  /// How many loaded files have been dropped to free memory, and their
  /// bytes.
  pub fn evicted(&self) -> (u64, u64) {
    let files = &self.store.files;
    (
      files.evicted.load(Ordering::Relaxed),
      files.evicted_bytes.load(Ordering::Relaxed),
    )
  }

  /// Drops what this store keeps in memory and can load again from its
  /// objects: every loaded file's contents, and every cached version's
  /// tree. It returns about how many bytes that freed. A working tree
  /// keeps the tree it checked out and every file it has written, so
  /// nothing it would lose is dropped. A store without objects has nothing
  /// to drop, since its memory is the only copy.
  pub fn trim(&self) -> u64 {
    if !self.is_durable() {
      return 0;
    }
    let files = self.store.files.shrink(0);
    files + self.store.metadata.shrink(0) + self.lock().shrink(0)
  }

  /// This store's memory that its working trees share: loaded files and
  /// cached trees, about, divided by how many working trees are open on
  /// it.
  fn share(&self) -> u64 {
    let shared =
      self.store.files.bytes() + self.store.metadata.bytes() + self.lock().bytes;
    let users = self.store.users.load(Ordering::Relaxed).max(1) as u64;
    shared / users
  }

  /// A new, empty working tree over this store, with no base version. Its
  /// writes stay in it until it is staged.
  pub fn open(&self) -> Memory {
    self.store.users.fetch_add(1, Ordering::Relaxed);
    let namespace = lock(&self.store.namespace).clone();
    Memory {
      store: self.clone(),
      locks: Arc::default(),
      transaction: Mutex::new(()),
      work: Mutex::new(Work {
        tree: empty_tree(),
        base: None,
        reads: ReadSet::default(),
        writes: BTreeSet::new(),
        since: None,
        saving: None,
        opens: HashMap::new(),
        last: Timestamp::ZERO,
        clock: Stamps::default(),
        bytes: 0,
        metadata: namespace.reserve(0).expect("empty reservation"),
        metadata_bytes: NODE_BYTES + INDEX_NODE_BYTES,
        read_metadata: namespace.reserve(0).expect("empty reservation"),
        dirty: lock(&self.store.dirty)
          .reserve(0)
          .expect("empty reservation"),
        log: Log::new(namespace.reserve(0).expect("empty reservation")),
        replaying: false,
      }),
    }
  }

  /// A new working tree over this store, based on `version` and holding its
  /// files, or empty for `None`. Fails if the store has no such version.
  pub fn checkout(&self, version: Option<&Version>) -> SysResult<Memory> {
    let memory = self.open();
    memory.checkout(version).wait()?;
    Ok(memory)
  }

  fn lock(&self) -> MutexGuard<'_, Versions> {
    lock(&self.store.versions)
  }

  fn allocate(&self) -> SysResult<NodeId> {
    let Some(objects) = &self.store.objects else {
      return Ok(self.store.ids.fetch_add(1, Ordering::Relaxed));
    };
    let block = || lock(&self.store.block);
    loop {
      {
        let mut block = block();
        if block.0 < block.1 {
          let id = block.0;
          block.0 += 1;
          return Ok(id);
        }
      }
      // Reserving a block writes to the objects, so it's done without the
      // lock. If another thread filled the gap meanwhile, this block isn't
      // used: ids are plentiful, and it costs one in a million.
      let reserved = objects.reserve().wait()?;
      if reserved >= BLOCKS {
        return Err(SysError::new(
          Errno::Edquot,
          "the store has no node id blocks left",
        ));
      }
      let start = ROOT + 1 + reserved * BLOCK;
      let mut block = block();
      if block.0 >= block.1 {
        *block = (start, start + BLOCK);
      }
    }
  }

  fn tree(&self, version: Option<&Version>) -> SysResult<Arc<StoredTree>> {
    let Some(version) = version else {
      let nodes = empty_tree();
      let charge = lock(&self.store.indexes).reserve(index_bytes(&nodes))?;
      return Ok(Arc::new(StoredTree { nodes, charge }));
    };
    if let Some(tree) = self.lock().get(version) {
      return Ok(tree);
    }
    let Some(objects) = &self.store.objects else {
      return Err(SysError::not_found(format!("version {version}")));
    };
    // Loading reads the objects, so it's done without the store's lock, which
    // every mount sharing the store takes. Two threads can load the same
    // version, and then the second to finish uses the first's tree.
    let (tree, segment) = self.load(objects.as_ref(), version)?;
    let mut versions = self.lock();
    versions.sequence = versions.sequence.max(segment.sequence);
    if let Some(cached) = versions.get(version) {
      return Ok(cached);
    }
    let tree = Arc::new(tree);
    versions.insert(version.clone(), Arc::clone(&tree), segment);
    Ok(tree)
  }

  /// The segment of `version`: its parent and the steps from the parent's
  /// tree to its own. It doesn't load the tree.
  fn segment(&self, version: &Version) -> SysResult<Arc<Segment>> {
    if let Some(segment) = self.lock().segment(version) {
      return Ok(segment);
    }
    let Some(objects) = &self.store.objects else {
      return Err(SysError::not_found(format!("version {version}")));
    };
    let bytes = objects.get(&version.0).wait()?;
    let (history, depth, chain) = if let Some(record) = segment_record(version, &bytes)? {
      (record.history, record.depth, record.chain)
    } else {
      if !metadata::is_format_one(&bytes) {
        metadata::check_size(bytes.len(), metadata::INDEX_BYTES)?;
      }
      let mut value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|error| corrupt(version, error))?;
      if let Some(record) = value.as_object_mut() {
        record.retain(|key, _| matches!(key.as_str(), "parent" | "sequence" | "steps"));
      }
      let history =
        serde_json::from_value(value).map_err(|error| corrupt(version, error))?;
      (history, 0, 0)
    };
    history
      .decode(depth, chain, 0, &self.store.files)
      .map(Arc::new)
      .map_err(|error| corrupt(version, error))
  }

  /// The steps from `base`'s tree to `version`'s, through each segment
  /// between them, or `None` if `version` doesn't descend from `base` within
  /// [`CHAIN`] segments, or a segment between them has no steps or can't be
  /// loaded.
  fn chain(&self, base: Option<&Version>, version: &Version) -> Option<Vec<Step>> {
    let mut segments = Vec::new();
    let mut current = Some(version.clone());
    for _ in 0..CHAIN {
      if current.as_ref() == base {
        return Some(
          segments
            .iter()
            .rev()
            .flat_map(|segment: &Arc<Segment>| segment.steps.iter().flatten().cloned())
            .collect(),
        );
      }
      let segment = self.segment(current.as_ref()?).ok()?;
      segment.steps.as_ref()?;
      current.clone_from(&segment.parent);
      segments.push(segment);
    }
    None
  }

  /// Saves a new version: `build` makes its tree and segment, given its
  /// sequence number. A durable store decides whether the segment is a
  /// checkpoint, saves it, and loads it back, checking that it loads as it
  /// was built.
  fn publish(
    &self,
    build: impl FnOnce(u64) -> SysResult<(Tree, Segment)>,
  ) -> SysResult<Version> {
    let limit = lock(&self.store.persistence).clone();
    let _permit = limit.enter();
    let sequence = {
      let mut versions = self.lock();
      versions.sequence = versions.sequence.checked_add(1).ok_or_else(|| {
        SysError::new(Errno::Edquot, "the store has no revision numbers left")
      })?;
      versions.sequence
    };
    // Saving writes to the objects, so it's done without the store's lock.
    let (tree, mut segment) = build(sequence)?;
    let Some(objects) = &self.store.objects else {
      let version = Version(sequence.to_string());
      let charge = self.index_reservation(index_bytes(&tree))?;
      self.lock().insert(
        version.clone(),
        Arc::new(StoredTree {
          nodes: tree,
          charge,
        }),
        Arc::new(segment),
      );
      return Ok(version);
    };
    let checkpoint = self.place(&mut segment, &tree)?;
    let version = self.save(objects.as_ref(), &tree, segment, checkpoint)?;
    let (loaded, segment) = self.load(objects.as_ref(), &version)?;
    same_tree(&tree, &loaded, sequence).map_err(|error| corrupt(&version, error))?;
    self
      .lock()
      .insert(version.clone(), Arc::new(loaded), segment);
    Ok(version)
  }

  /// Sets `segment`'s distance from a checkpoint, and returns whether it
  /// should be one: it has no parent or no steps, it is [`CHECKPOINT_DEPTH`]
  /// segments from the last, or replaying the steps since would cost more
  /// than loading `tree`.
  fn place(&self, segment: &mut Segment, tree: &Tree) -> SysResult<bool> {
    let (Some(parent), Some(bytes)) = (&segment.parent, segment.step_bytes()) else {
      return Ok(true);
    };
    let parent = self.segment(parent)?;
    let depth = parent.depth + 1;
    let chain = parent.chain.saturating_add(bytes);
    if depth >= CHECKPOINT_DEPTH || checkpoint_due(chain, tree.len()) {
      return Ok(true);
    }
    segment.depth = depth;
    segment.chain = chain;
    Ok(false)
  }

  fn contents(&self) -> MutexGuard<'_, HashMap<usize, (Weak<Node>, String)>> {
    lock(&self.store.contents)
  }

  fn known(&self, node: &Arc<Node>) -> Option<String> {
    let contents = self.contents();
    let (weak, data) = contents.get(&(Arc::as_ptr(node) as usize))?;
    weak
      .upgrade()
      .is_some_and(|alive| Arc::ptr_eq(&alive, node))
      .then(|| data.clone())
  }

  fn remember(&self, node: &Arc<Node>, data: String) {
    let mut contents = self.contents();
    if sweep_due(contents.len()) {
      contents.retain(|_, (weak, _)| weak.strong_count() > 0);
    }
    contents.insert(Arc::as_ptr(node) as usize, (Arc::downgrade(node), data));
  }

  /// The object holding `node`'s contents, saving them if they aren't yet,
  /// or `None` if it isn't a file.
  fn data_id(
    &self,
    objects: &dyn Objects,
    node: &Arc<Node>,
  ) -> SysResult<Option<String>> {
    Ok(match (&node.data, node.kind) {
      (_, kind) if kind != Kind::File => None,
      (Data::Stored { id, .. }, _) => Some(id.clone()),
      // An empty file reads back empty without an object.
      (Data::Bytes(bytes), _) if bytes.is_empty() => None,
      (Data::Bytes(_), _) if let Some(data) = self.known(node) => Some(data),
      (Data::Bytes(bytes), _) => {
        let data = objects.put(bytes.as_ref().clone()).wait()?;
        self.remember(node, data.clone());
        Some(data)
      }
    })
  }

  fn attrs(&self, objects: &dyn Objects, node: &Arc<Node>) -> SysResult<log::Attrs> {
    Ok(log::Attrs {
      kind: node.kind,
      mode: node.mode,
      data: self.data_id(objects, node)?,
      size: (node.kind == Kind::File).then(|| node.data.len()),
      target: node.target.clone(),
      modified: node.modified,
      changed: node.changed,
      accessed: node.accessed,
      addressed: node.addressed,
    })
  }

  fn record<'a>(
    &self,
    objects: &dyn Objects,
    id: NodeId,
    node: &'a Arc<Node>,
  ) -> SysResult<NodeView<'a>> {
    let data = self.data_id(objects, node)?;
    Ok(NodeView {
      id,
      kind: node.kind,
      mode: node.mode,
      nlink: node.nlink,
      data,
      size: (node.kind == Kind::File).then(|| node.data.len()),
      entries: &node.entries,
      target: &node.target,
      parent: &node.parent,
      modified: node.modified,
      changed: node.changed,
      accessed: node.accessed,
      revision: node.revision,
      addressed: node.addressed,
    })
  }

  /// Saves `segment`, the version whose tree is `tree`, and returns the
  /// version: a tree record holding the segment's history too, for a
  /// `checkpoint`, and otherwise a segment record. A segment whose steps
  /// are too large for a record is saved as a checkpoint without them.
  fn save(
    &self,
    objects: &dyn Objects,
    tree: &Tree,
    segment: Segment,
    checkpoint: bool,
  ) -> SysResult<Version> {
    let steps = segment
      .steps
      .map(|steps| {
        steps
          .into_iter()
          .map(|step| step.map(|_, node| self.attrs(objects, &node)))
          .collect::<SysResult<Vec<_>>>()
      })
      .transpose()?;
    let parent = segment.parent;
    let sequence = Some(segment.sequence);
    let bare = || History {
      parent: parent.clone(),
      sequence,
      steps: None,
    };
    let too_large = |error: &SysError| error.errno == Errno::Efbig;
    let had_steps = steps.is_some();
    if !checkpoint {
      let record = SegmentRecord {
        format: SEGMENT_FORMAT,
        depth: segment.depth,
        chain: segment.chain,
        history: History {
          parent: parent.clone(),
          sequence,
          steps,
        },
      };
      return match metadata::encode(&record, metadata::INDEX_BYTES, &self.store.metadata)
      {
        Ok((bytes, _reservation)) => Ok(Version(objects.put(bytes).wait()?)),
        Err(error) if too_large(&error) => self.save_tree(objects, tree, bare()),
        Err(error) => Err(error),
      };
    }
    let history = History {
      parent: parent.clone(),
      sequence,
      steps,
    };
    match self.save_tree(objects, tree, history) {
      Err(error) if too_large(&error) && had_steps => {
        self.save_tree(objects, tree, bare())
      }
      saved => saved,
    }
  }

  /// Saves `tree` whole, as a tree record holding `history`, and returns
  /// the record's id.
  fn save_tree(
    &self,
    objects: &dyn Objects,
    tree: &Tree,
    history: History<log::Attrs>,
  ) -> SysResult<Version> {
    let (record, _reservation) = if tree.len() <= PAGE_NODES {
      let mut loaded = tree
        .iter()
        .map(|(id, node)| Ok((*id, node.load()?)))
        .collect::<SysResult<Vec<_>>>()?;
      loaded.sort_by_key(|(id, _)| *id);
      let nodes = loaded
        .iter()
        .map(|(id, node)| self.record(objects, *id, node))
        .collect::<SysResult<_>>()?;
      metadata::encode(
        &NodesView {
          format: Some(TREE_FORMAT),
          metadata_page: None,
          nodes,
          history: Some(&history),
        },
        metadata::PAGE_BYTES,
        &self.store.metadata,
      )?
    } else {
      let mut groups: BTreeMap<u64, Vec<(NodeId, &NodeRef)>> = BTreeMap::new();
      for (id, node) in tree {
        groups
          .entry(*id / PAGE_NODES as u64)
          .or_default()
          .push((*id, node));
      }
      let mut pages = Vec::with_capacity(groups.len());
      for mut group in groups.into_values() {
        group.sort_by_key(|(id, _)| *id);
        let reuse = match group[0].1 {
          NodeRef::Page { page, .. } if page.count == group.len() && group.iter().all(|(_, node)| matches!(node, NodeRef::Page { page: other, .. } if other.object == page.object)) => Some(page.object.clone()),
          _ => None,
        };
        let object = if let Some(object) = reuse {
          object
        } else {
          let loaded = group
            .iter()
            .map(|(id, node)| Ok((*id, node.load()?)))
            .collect::<SysResult<Vec<_>>>()?;
          let nodes = loaded
            .iter()
            .map(|(id, node)| self.record(objects, *id, node))
            .collect::<SysResult<_>>()?;
          let (bytes, _reservation) = metadata::encode(
            &NodesView {
              format: None,
              metadata_page: Some(1),
              nodes,
              history: None,
            },
            metadata::PAGE_BYTES,
            &self.store.metadata,
          )?;
          objects.put(bytes).wait()?
        };
        let nodes = group
          .into_iter()
          .map(|(id, node)| {
            Ok(NodeLink {
              id,
              revision: node.revision(),
              nlink: node.nlink(),
              metadata_bytes: node.metadata_bytes()?,
            })
          })
          .collect::<SysResult<_>>()?;
        pages.push(PageLink { object, nodes });
      }
      metadata::encode(
        &Index {
          format: 2,
          pages,
          history,
        },
        metadata::INDEX_BYTES,
        &self.store.metadata,
      )?
    };
    Ok(Version(objects.put(record).wait()?))
  }

  fn index_reservation(&self, bytes: u64) -> SysResult<MemoryReservation> {
    let budget = lock(&self.store.indexes).clone();
    if let Ok(reservation) = budget.reserve(bytes) {
      return Ok(reservation);
    }
    if self.is_durable() {
      self.lock().shrink(0);
    }
    budget.reserve(bytes)
  }

  /// Loads `version`: its tree record, or its segment and the tree it
  /// makes, from the checkpoint it holds or by replaying its steps onto its
  /// parent's tree.
  fn load(
    &self,
    objects: &dyn Objects,
    version: &Version,
  ) -> SysResult<(StoredTree, Arc<Segment>)> {
    let bytes = objects.get(&version.0).wait()?;
    let Some(record) = segment_record(version, &bytes)? else {
      let (tree, segment) = self.load_tree(version, &bytes)?;
      return Ok((tree, Arc::new(segment)));
    };
    let segment = record
      .history
      .decode(record.depth, record.chain, 0, &self.store.files)
      .map_err(|error| corrupt(version, error))?;
    let parent = self.tree(segment.parent.as_ref())?;
    let steps = segment
      .steps
      .as_ref()
      .ok_or_else(|| corrupt(version, "a segment has no steps"))?;
    let mut work = Work::scratch(parent.nodes.clone());
    work
      .replay(steps, Mode::Exact, None)
      .map_err(|error| corrupt(version, error))?;
    let nodes = work.snapshot(segment.sequence)?;
    let charge = self.index_reservation(index_bytes(&nodes))?;
    if let Some(highest) = nodes.keys().max() {
      self
        .store
        .ids
        .fetch_max(highest.saturating_add(1), Ordering::Relaxed);
    }
    Ok((StoredTree { nodes, charge }, Arc::new(segment)))
  }

  /// Loads the tree record `bytes`, the object `version` names, and the
  /// history it holds.
  fn load_tree(
    &self,
    version: &Version,
    bytes: &[u8],
  ) -> SysResult<(StoredTree, Segment)> {
    if !metadata::is_format_one(bytes) {
      metadata::check_size(bytes.len(), metadata::INDEX_BYTES)?;
    }
    let mut charge = self.index_reservation(
      (bytes.len() as u64)
        .saturating_mul(16)
        .saturating_add(NODE_BYTES),
    )?;
    let value: serde_json::Value =
      serde_json::from_slice(bytes).map_err(|error| corrupt(version, error))?;
    let mut tree = Tree::new();
    let mut highest = ROOT;
    let mut revision = 0;
    let history = match value.get("format").and_then(serde_json::Value::as_u64) {
      Some(1) => {
        let record: TreeRecord =
          serde_json::from_value(value).map_err(|error| corrupt(version, error))?;
        for record in record.nodes {
          let id = record.id;
          highest = highest.max(id);
          revision = revision.max(record.revision);
          let node = decode_node(record, &self.store.files)
            .map_err(|error| corrupt(version, error))?;
          if tree.insert(id, node.into()).is_some() {
            return Err(corrupt(version, "duplicate node"));
          }
        }
        record.history
      }
      Some(2) => {
        let index: Index =
          serde_json::from_value(value).map_err(|error| corrupt(version, error))?;
        for link in index.pages {
          crate::check_id(&link.object).map_err(|error| corrupt(version, error))?;
          if link.nodes.is_empty() || link.nodes.len() > PAGE_NODES {
            return Err(corrupt(version, "invalid metadata page node count"));
          }
          let bucket = link.nodes[0].id / PAGE_NODES as u64;
          let page = MetadataPage::new(link.object, link.nodes.len(), &self.store);
          for node in link.nodes {
            if node.id / PAGE_NODES as u64 != bucket {
              return Err(corrupt(version, "metadata page crosses an index bucket"));
            }
            highest = highest.max(node.id);
            revision = revision.max(node.revision);
            if tree
              .insert(
                node.id,
                NodeRef::Page {
                  page: Arc::clone(&page),
                  link: node,
                },
              )
              .is_some()
            {
              return Err(corrupt(version, "duplicate node"));
            }
          }
        }
        index.history
      }
      _ => return Err(corrupt(version, "unsupported tree format")),
    };
    if !tree.contains_key(&ROOT) {
      return Err(corrupt(version, "the tree has no root"));
    }
    self
      .store
      .ids
      .fetch_max(highest.saturating_add(1), Ordering::Relaxed);
    charge.resize(index_bytes(&tree))?;
    let segment = history
      .decode(0, 0, revision, &self.store.files)
      .map_err(|error| corrupt(version, error))?;
    Ok((
      StoredTree {
        nodes: tree,
        charge,
      },
      segment,
    ))
  }

  /// The tree of `version`, and the nodes that differ between it and the
  /// tree of `base`: those one has and the other doesn't, and those whose
  /// revisions differ. Every write to a node gives it the revision of the
  /// version that publishes it, which is newer than any revision this store
  /// had seen, so a node written since `base` never keeps `base`'s revision.
  fn difference(
    &self,
    base: Option<&Version>,
    version: &Version,
  ) -> SysResult<(Arc<StoredTree>, BTreeSet<NodeId>)> {
    let before = self.tree(base)?;
    let after = self.tree(Some(version))?;
    let changed = before
      .keys()
      .chain(after.keys())
      .copied()
      .filter(|id| revision(&before, *id) != revision(&after, *id))
      .collect();
    Ok((after, changed))
  }

  /// Replays the steps of `staged.next` onto `onto` under the store's
  /// conflict rule, as the [`log`] module's table says, and saves the
  /// result as a version whose parent is `onto`.
  fn rebase(&self, staged: &Staged, onto: &Version) -> SysResult<Version> {
    if staged.base.as_ref() == Some(onto) {
      return Ok(staged.next.clone());
    }
    let mode = match self.store.caps.conflicts {
      Conflicts::FirstCommitWins => {
        return Err(conflict(format!(
          "the branch moved from {} to {onto}",
          staged
            .base
            .as_ref()
            .map_or_else(|| "nothing".to_owned(), Version::to_string)
        )));
      }
      // Memory stores whole files, so it can't merge their contents: the
      // closest it comes is refusing a commit whose reads went stale.
      Conflicts::ValidateReads | Conflicts::Merge => Mode::Strict,
      Conflicts::Private | Conflicts::LastWriterWins | Conflicts::Leases => Mode::Lenient,
    };
    let base = self.tree(staged.base.as_ref())?;
    let head = self.tree(Some(onto))?;
    if mode == Mode::Strict {
      let next = self.tree(Some(&staged.next))?;
      validate(staged, [&base, &head, &next], self.store.objects.as_deref())?;
    }
    if staged.base.as_ref() == Some(&staged.next) {
      return Ok(onto.clone());
    }
    let segment = self.segment(&staged.next)?;
    if segment.parent != staged.base {
      return Err(conflict(format!(
        "version {} isn't a change to the version it was staged on",
        staged.next
      )));
    }
    let steps = segment.steps.as_ref().ok_or_else(|| {
      conflict(format!(
        "version {} made too many changes to carry them onto {onto}",
        staged.next
      ))
    })?;
    self.publish(|sequence| {
      let mut work = Work::scratch(head.nodes.clone());
      work.replay(steps, mode, Some(&base))?;
      work.check_written()?;
      let built = work.seal(sequence, Some(onto.clone()))?;
      if cfg!(debug_assertions) {
        check_tree(&built.0)?;
      }
      Ok(built)
    })
  }

  /// Checks that `version`'s tree is a tree: every directory reached from
  /// the root exactly once and knowing where, every entry naming a node,
  /// every node reached, and every link count right. It loads every node
  /// of the tree. Fails with `EIO` saying what is wrong, or with what
  /// loading the tree fails with.
  pub fn check(&self, version: Option<&Version>) -> SysResult<()> {
    check_tree(&self.tree(version)?.nodes)
  }
}

/// `bytes`, the record of `version`, as a segment record, or `None` if it's
/// a tree record: a checkpoint, or a version saved before versions had
/// history.
fn segment_record(
  version: &Version,
  bytes: &[u8],
) -> SysResult<Option<SegmentRecord<log::Attrs>>> {
  if !bytes.starts_with(format!(r#"{{"format":{SEGMENT_FORMAT},"#).as_bytes()) {
    return Ok(None);
  }
  metadata::check_size(bytes.len(), metadata::INDEX_BYTES)?;
  serde_json::from_slice(bytes)
    .map(Some)
    .map_err(|error| corrupt(version, error))
}

/// Checks that `loaded`, a version as it loaded from its record, is
/// `built`, the version as it was saved: the same nodes, with the same
/// revisions, and every node written in it, revision `sequence`, the same.
fn same_tree(built: &Tree, loaded: &Tree, sequence: u64) -> SysResult<()> {
  if built.len() != loaded.len() {
    return Err(SysError::io("it loads with different nodes"));
  }
  for (id, node) in built {
    let other = loaded
      .get(id)
      .ok_or_else(|| SysError::io(format!("it loads without node {id}")))?;
    if node.revision() != other.revision() {
      return Err(SysError::io(format!("node {id} loads at another revision")));
    }
    if node.revision() != sequence {
      continue;
    }
    let (node, other) = (node.load()?, other.load()?);
    let same = node.kind == other.kind
      && node.mode == other.mode
      && node.nlink == other.nlink
      && node.entries == other.entries
      && node.target == other.target
      && node.parent == other.parent
      && node.modified == other.modified
      && node.changed == other.changed
      && node.accessed == other.accessed
      && node.addressed == other.addressed
      && node.data.len() == other.data.len();
    if !same {
      return Err(SysError::io(format!("node {id} loads differently")));
    }
  }
  Ok(())
}

/// The clock a working tree stamps times with: the system's until a sandbox
/// supplies its own.
#[derive(Default)]
struct Stamps(Option<WallClock>);

impl Stamps {
  fn now(&self) -> Timestamp {
    self.0.as_ref().map_or_else(Timestamp::now, |clock| clock())
  }
}

impl std::fmt::Debug for Stamps {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str(if self.0.is_some() {
      "Stamps(sandbox)"
    } else {
      "Stamps(system)"
    })
  }
}

/// What a working tree wrote and read since [`Txn::stage`] made `stage`, so
/// [`Txn::adopt`] can keep it when the commit that staged it lands. A guest
/// can write while a commit runs, so this is how those writes outlive it.
#[derive(Debug)]
struct Since {
  stage: Option<Version>,
  writes: BTreeSet<NodeId>,
  reads: ReadSet,
  /// Where in the log the stage was taken.
  from: usize,
  touched: HashMap<NodeId, Touched>,
}

impl Since {
  fn new(from: usize) -> Self {
    Self {
      stage: None,
      writes: BTreeSet::new(),
      reads: ReadSet::default(),
      from,
      touched: HashMap::new(),
    }
  }
}

#[derive(Debug)]
struct Saving {
  retained: HashMap<NodeId, u64>,
  bytes: u64,
}

struct Captured {
  base: Option<Version>,
  reads: ReadSet,
  writes: BTreeSet<NodeId>,
  previous: Option<Since>,
}

#[derive(Debug)]
struct Work {
  tree: Tree,
  base: Option<Version>,
  reads: ReadSet,
  writes: BTreeSet<NodeId>,
  /// What changed since the last stage, while a commit may still adopt it.
  since: Option<Since>,
  saving: Option<Saving>,
  opens: HashMap<NodeId, u32>,
  last: Timestamp,
  clock: Stamps,
  /// The bytes of contents the tree's nodes hold themselves, as
  /// [`Data::held`] counts them: kept as files are written, and counted
  /// afresh when the tree is replaced.
  bytes: u64,
  dirty: MemoryReservation,
  metadata: MemoryReservation,
  metadata_bytes: u64,
  read_metadata: MemoryReservation,
  /// The steps taken since the base: see the [`log`] module.
  log: Log,
  /// Whether this tree only replays steps, keeping every node it unlinks
  /// until it's done: see [`Work::scratch`].
  replaying: bool,
}

impl Work {
  fn reserve_metadata(&mut self, additional: u64) -> SysResult<()> {
    self.metadata.resize(
      self
        .metadata
        .bytes()
        .max(self.metadata_bytes.saturating_add(additional)),
    )
  }

  fn keep_reads(&mut self, reads: ReadSet) -> SysResult<()> {
    let bytes = reads.nodes.len() as u64 * 64
      + reads
        .names
        .iter()
        .map(|(_, name)| 128 + name.len() as u64 * 2)
        .sum::<u64>();
    self.read_metadata.resize(bytes)?;
    self.reads = reads;
    Ok(())
  }

  fn settle_metadata(&mut self) {
    self
      .metadata
      .resize(self.metadata_bytes)
      .expect("namespace growth was admitted");
  }

  /// Accounts for a node's contents going from `before` bytes to `after`.
  fn resized(&mut self, before: u64, after: u64) {
    self.bytes = (self.bytes + after).saturating_sub(before);
    self
      .dirty
      .resize(self.dirty_bytes())
      .expect("dirty growth was reserved");
  }

  fn dirty_bytes(&self) -> u64 {
    self.bytes + self.saving.as_ref().map_or(0, |saving| saving.bytes)
  }

  fn reserve_change(&mut self, id: NodeId, after: u64) -> SysResult<()> {
    let before = self.node(id)?.data.held();
    let retained = self
      .saving
      .as_ref()
      .and_then(|saving| saving.retained.get(&id))
      .copied()
      .unwrap_or(0);
    let current = self.dirty_bytes();
    let copied = if after == 0 { 0 } else { retained };
    let next = current
      .saturating_sub(before)
      .saturating_add(after)
      .saturating_add(retained);
    self
      .dirty
      .resize(current.saturating_add(copied).max(next))?;
    self.retain_saved(id);
    Ok(())
  }

  fn retain_saved(&mut self, id: NodeId) {
    if let Some(saving) = &mut self.saving
      && let Some(bytes) = saving.retained.remove(&id)
    {
      saving.bytes += bytes;
    }
  }

  fn tick(&mut self) -> Timestamp {
    let now = self.clock.now();
    self.last = if now > self.last {
      now
    } else {
      Timestamp::from_nanos(self.last.as_nanos() + 1)
    };
    self.last
  }

  fn node(&self, id: NodeId) -> SysResult<Arc<Node>> {
    get(&self.tree, id)?.ok_or_else(|| stale(id))
  }

  /// Notes which of `id`'s attributes were set: see [`Touched`].
  fn touch(&mut self, id: NodeId, touched: Touched) {
    self.log.touch(id, touched);
    if let Some(since) = &mut self.since {
      let entry = since.touched.entry(id).or_default();
      *entry = entry.union(touched);
    }
  }

  /// Notes that `id` was written.
  fn wrote(&mut self, id: NodeId) {
    self.writes.insert(id);
    if let Some(since) = &mut self.since {
      since.writes.insert(id);
    }
  }

  /// Notes that the contents or metadata of `id` were read.
  fn read_node(&mut self, id: NodeId) -> SysResult<()> {
    if !self.reads.nodes.contains(&id) {
      self
        .read_metadata
        .resize(self.read_metadata.bytes().saturating_add(64))?;
    }
    self.reads.nodes.insert(id);
    if let Some(since) = &mut self.since {
      since.reads.nodes.insert(id);
    }
    Ok(())
  }

  fn node_mut(&mut self, id: NodeId) -> SysResult<&mut Node> {
    if !self.tree.contains_key(&id) {
      return Err(stale(id));
    }
    self.wrote(id);
    let node = self.tree.get_mut(&id).ok_or_else(|| stale(id))?;
    node.make_mut()
  }

  fn observe(&mut self, id: NodeId) -> SysResult<Arc<Node>> {
    self.read_node(id)?;
    self.node(id)
  }

  fn directory(&self, id: NodeId) -> SysResult<Arc<Node>> {
    let node = self.node(id)?;
    if node.kind != Kind::Directory {
      return Err(SysError::not_directory(id));
    }
    if node.nlink == 0 {
      return Err(SysError::not_found("directory has been removed"));
    }
    Ok(node)
  }

  fn child(&mut self, dir: NodeId, name: &str) -> SysResult<Option<NodeId>> {
    let found = self.directory(dir)?.entries.get(name).copied();
    let key = (dir, name.to_owned());
    if !self.reads.names.contains(&key) {
      self.read_metadata.resize(
        self
          .read_metadata
          .bytes()
          .saturating_add(128 + name.len() as u64 * 2),
      )?;
    }
    self.reads.names.insert(key);
    if let Some(since) = &mut self.since {
      since.reads.names.insert((dir, name.to_owned()));
    }
    Ok(found)
  }

  fn allocate(&mut self, id: NodeId, node: Node) -> NodeId {
    self.metadata_bytes += INDEX_NODE_BYTES + node.metadata_bytes();
    self.tree.insert(id, Arc::new(node).into());
    self.wrote(id);
    id
  }

  fn touch_directory(&mut self, dir: NodeId, now: Timestamp) -> SysResult<()> {
    let node = self.node_mut(dir)?;
    node.modified = now;
    node.changed = now;
    Ok(())
  }

  fn attach(
    &mut self,
    dir: NodeId,
    name: &str,
    id: NodeId,
    now: Timestamp,
  ) -> SysResult<()> {
    self.node_mut(dir)?.entries.insert(name.to_owned(), id);
    self.metadata_bytes += 64 + name.len() as u64;
    if self.node(id)?.kind == Kind::Directory {
      let previous = self
        .node(id)?
        .parent
        .as_ref()
        .map_or(0, |(_, name)| name.len() as u64);
      self.node_mut(id)?.parent = Some((dir, name.to_owned()));
      self.metadata_bytes =
        self.metadata_bytes.saturating_sub(previous) + name.len() as u64;
      self.node_mut(dir)?.nlink += 1;
    }
    self.touch_directory(dir, now)
  }

  fn detach(&mut self, dir: NodeId, name: &str, now: Timestamp) -> SysResult<NodeId> {
    let id = self
      .node_mut(dir)?
      .entries
      .remove(name)
      .ok_or_else(|| SysError::not_found(name))?;
    self.metadata_bytes = self.metadata_bytes.saturating_sub(64 + name.len() as u64);
    if self.node(id)?.kind == Kind::Directory {
      let parent = self.node_mut(dir)?;
      parent.nlink = parent.nlink.saturating_sub(1);
    }
    self.touch_directory(dir, now)?;
    Ok(id)
  }

  /// Drops one link to `id`, or every link to a directory. A node whose
  /// last link this drops, and whose attributes this tree set, has them
  /// logged first: the other side may have linked it elsewhere, and a
  /// replay sets them there. Its contents are logged only if a replay could
  /// need them (see [`Log::keeps_contents`]), and the log counts them then;
  /// otherwise the log holds a copy of the node without them, so a file
  /// this tree made and removed keeps no bytes alive, and a stage writes
  /// none of it.
  fn release(&mut self, id: NodeId, now: Timestamp) -> SysResult<()> {
    let mut touched = self.log.touched(id);
    if !self.log.keeps_contents(id) {
      touched.data = false;
    }
    if touched != Touched::default() {
      let node = self.node(id)?;
      if node.kind == Kind::Directory || node.nlink <= 1 {
        let node = if touched.data {
          node
        } else {
          Arc::new(node.attributes())
        };
        self.log.push(Step::Set { id, touched, node });
      }
    }
    let node = self.node_mut(id)?;
    if node.kind == Kind::Directory {
      node.nlink = 0;
      let parent_bytes = node.parent.take().map_or(0, |(_, name)| name.len() as u64);
      node.changed = now;
      self.metadata_bytes = self.metadata_bytes.saturating_sub(parent_bytes);
      self.collect(id);
      return Ok(());
    }
    node.nlink = node.nlink.saturating_sub(1);
    node.changed = now;
    self.collect(id);
    Ok(())
  }

  fn collect(&mut self, id: NodeId) {
    if self.replaying {
      return;
    }
    let open = self.opens.get(&id).copied().unwrap_or_default() > 0;
    if !open && self.tree.get(&id).is_some_and(|node| node.nlink() == 0) {
      if let Some(node) = self.tree.remove(&id) {
        self.retain_saved(id);
        self.metadata_bytes = self.metadata_bytes.saturating_sub(
          INDEX_NODE_BYTES
            + node
              .metadata_bytes()
              .expect("unlinked open nodes are already loaded"),
        );
        self.resized(node.held(), 0);
      }
      self.wrote(id);
    }
  }

  fn remove_tree(&mut self, id: NodeId, now: Timestamp) -> SysResult<()> {
    let mut directories = vec![id];
    while let Some(&dir) = directories.last() {
      let child = self
        .node(dir)?
        .entries
        .first_key_value()
        .map(|(name, child)| (name.clone(), *child));
      if let Some((name, child)) = child {
        self.detach(dir, &name, now)?;
        if self.node(child)?.kind == Kind::Directory {
          directories.push(child);
        } else {
          self.release(child, now)?;
        }
      } else {
        directories.pop();
        if dir != id {
          self.release(dir, now)?;
        }
      }
    }
    Ok(())
  }

  /// Makes node `id`, of kind `kind`, as `name` in `dir`, or returns what
  /// is there already unless `exclusive`.
  fn make(
    &mut self,
    dir: NodeId,
    name: &str,
    id: NodeId,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> SysResult<NodeId> {
    if let Some(existing) = self.child(dir, name)? {
      if exclusive {
        return Err(SysError::exists(name));
      }
      return Ok(existing);
    }
    self.reserve_metadata(INDEX_NODE_BYTES + NODE_BYTES + 64 + name.len() as u64 * 2)?;
    let now = self.tick();
    let mut node = Node::new(kind, mode, now);
    node.addressed = self.node(dir)?.addressed;
    self.allocate(id, node);
    self.attach(dir, name, id, now)?;
    self.touch(id, Touched::ALL);
    self.log.push(Step::Create {
      dir,
      name: name.to_owned(),
      id,
      kind,
      mode,
    });
    Ok(id)
  }

  /// Makes symlink `id` to `target` as `name` in `dir`.
  fn make_symlink(
    &mut self,
    dir: NodeId,
    name: &str,
    id: NodeId,
    target: &str,
  ) -> SysResult<NodeId> {
    if self.child(dir, name)?.is_some() {
      return Err(SysError::exists(name));
    }
    self.reserve_metadata(
      INDEX_NODE_BYTES + NODE_BYTES + 64 + name.len() as u64 + target.len() as u64,
    )?;
    let now = self.tick();
    let mut node = Node::new(Kind::Symlink, mode::SYMLINK, now);
    target.clone_into(&mut node.target);
    self.allocate(id, node);
    self.attach(dir, name, id, now)?;
    self.touch(id, Touched::ALL);
    self.log.push(Step::Symlink {
      dir,
      name: name.to_owned(),
      id,
      target: target.to_owned(),
    });
    Ok(id)
  }

  /// Links `node`, which isn't a directory, as `name` in `dir`.
  fn link(&mut self, node: NodeId, dir: NodeId, name: &str) -> SysResult<()> {
    if self.node(node)?.kind == Kind::Directory {
      return Err(SysError::is_directory("hard links to directories"));
    }
    if self.child(dir, name)?.is_some() {
      return Err(SysError::exists(name));
    }
    self.reserve_metadata(64 + name.len() as u64)?;
    let now = self.tick();
    self.attach(dir, name, node, now)?;
    let target = self.node_mut(node)?;
    target.nlink += 1;
    target.changed = now;
    self.log.push(Step::Link {
      node,
      dir,
      name: name.to_owned(),
    });
    Ok(())
  }

  /// Removes `name` from `dir`, as `kind` allows.
  fn unlink(&mut self, dir: NodeId, name: &str, kind: RemoveKind) -> SysResult<()> {
    let id = self
      .child(dir, name)?
      .ok_or_else(|| SysError::not_found(name))?;
    let node = self.node(id)?;
    match (kind, node.kind == Kind::Directory) {
      (RemoveKind::File, true) => return Err(SysError::is_directory(name)),
      (RemoveKind::EmptyDir, false) => return Err(SysError::not_directory(name)),
      (RemoveKind::EmptyDir, true) if !node.entries.is_empty() => {
        return Err(SysError::not_empty(name));
      }
      _ => {}
    }
    let now = self.tick();
    self.detach(dir, name, now)?;
    if kind == RemoveKind::Recursive && self.node(id)?.kind == Kind::Directory {
      self.remove_tree(id, now)?;
    }
    self.release(id, now)?;
    self.log.push(Step::Unlink {
      dir,
      name: name.to_owned(),
      node: id,
      kind,
    });
    Ok(())
  }

  fn is_within(&self, mut dir: NodeId, ancestor: NodeId) -> SysResult<bool> {
    loop {
      if dir == ancestor {
        return Ok(true);
      }
      match self.node(dir)?.parent.as_ref() {
        Some((parent, _)) => dir = *parent,
        None => return Ok(false),
      }
    }
  }

  fn metadata(&mut self, id: NodeId) -> SysResult<Metadata> {
    let node = self.observe(id)?;
    Ok(Metadata {
      kind: node.kind,
      size: node.size(),
      mode: node.mode,
      ino: id,
      dev: 0,
      nlink: node.nlink,
      uid: OWNER,
      gid: OWNER,
      modified: node.modified,
      changed: node.changed,
      accessed: Some(node.accessed),
      version: None,
    })
  }

  fn rename(
    &mut self,
    (from_dir, from_name): (NodeId, &str),
    (to_dir, to_name): (NodeId, &str),
    mode: RenameMode,
  ) -> SysResult<()> {
    let source = self
      .child(from_dir, from_name)?
      .ok_or_else(|| SysError::not_found(from_name))?;
    let target = self.child(to_dir, to_name)?;
    if target == Some(source) {
      return Ok(());
    }

    let source_is_directory = self.node(source)?.kind == Kind::Directory;
    if source_is_directory && self.is_within(to_dir, source)? {
      return Err(SysError::invalid(format!(
        "cannot move {from_name} into its own subtree"
      )));
    }

    self.reserve_metadata((from_name.len() as u64 + to_name.len() as u64) * 2 + 128)?;
    let now = self.tick();
    match (mode, target) {
      (RenameMode::NoReplace, Some(_)) => Err(SysError::exists(to_name)),
      (RenameMode::Exchange, None) => Err(SysError::not_found(to_name)),
      (RenameMode::Exchange, Some(target)) => {
        if self.node(target)?.kind == Kind::Directory
          && self.is_within(from_dir, target)?
        {
          return Err(SysError::invalid(format!(
            "cannot move {to_name} into its own subtree"
          )));
        }
        self.detach(from_dir, from_name, now)?;
        self.detach(to_dir, to_name, now)?;
        self.attach(to_dir, to_name, source, now)?;
        self.attach(from_dir, from_name, target, now)?;
        self.node_mut(source)?.changed = now;
        self.node_mut(target)?.changed = now;
        self.log.push(Step::Rename {
          from: from_dir,
          from_name: from_name.to_owned(),
          node: source,
          to: to_dir,
          to_name: to_name.to_owned(),
          replaced: Some(target),
          mode,
        });
        Ok(())
      }
      (_, target) => {
        if let Some(target) = target {
          let replaced = self.node(target)?;
          match (source_is_directory, replaced.kind == Kind::Directory) {
            (true, true) if !replaced.entries.is_empty() => {
              return Err(SysError::not_empty(to_name));
            }
            (false, true) => return Err(SysError::is_directory(to_name)),
            (true, false) => return Err(SysError::not_directory(to_name)),
            _ => {}
          }
          self.detach(to_dir, to_name, now)?;
          self.release(target, now)?;
        }
        self.detach(from_dir, from_name, now)?;
        self.attach(to_dir, to_name, source, now)?;
        self.node_mut(source)?.changed = now;
        self.log.push(Step::Rename {
          from: from_dir,
          from_name: from_name.to_owned(),
          node: source,
          to: to_dir,
          to_name: to_name.to_owned(),
          replaced: target,
          mode,
        });
        Ok(())
      }
    }
  }

  fn snapshot(&mut self, sequence: u64) -> SysResult<Tree> {
    let written: Vec<NodeId> = self.writes.iter().copied().collect();
    for id in written {
      if let Some(node) = self.tree.get_mut(&id) {
        node.make_mut()?.revision = sequence;
      }
    }
    let mut tree = self.tree.clone();
    tree.retain(|id, node| *id == ROOT || node.nlink() > 0);
    Ok(tree)
  }

  /// The version this tree makes, with sequence number `sequence`, as
  /// [`snapshot`](Self::snapshot) makes it, and its segment: the steps
  /// since the base, `parent`, followed by the attributes of every node
  /// written, or no steps if the log no longer reaches the base.
  fn seal(
    &mut self,
    sequence: u64,
    parent: Option<Version>,
  ) -> SysResult<(Tree, Segment)> {
    let tree = self.snapshot(sequence)?;
    let steps = match self.log.all() {
      Some(steps) => {
        let mut steps = steps.to_vec();
        steps.extend(self.sets(&tree, &self.writes)?);
        Some(steps)
      }
      None => None,
    };
    let segment = Segment {
      parent,
      sequence,
      depth: 0,
      chain: 0,
      steps,
    };
    Ok((tree, segment))
  }

  fn capture(&mut self, tree: Option<&Tree>) -> Captured {
    self.saving = Some(Saving {
      retained: tree
        .into_iter()
        .flatten()
        .filter(|(_, node)| node.held() > 0)
        .map(|(id, node)| (*id, node.held()))
        .collect(),
      bytes: 0,
    });
    Captured {
      base: self.base.clone(),
      reads: self.reads.clone(),
      writes: self.writes.clone(),
      previous: self.since.replace(Since::new(self.log.end())),
    }
  }

  fn staged(
    &mut self,
    captured: Captured,
    next: SysResult<Version>,
    saved: Option<Arc<StoredTree>>,
  ) -> SysResult<Option<Staged>> {
    self.saving = None;
    let mut since = self.since.take().expect("a stage captured its changes");
    match next {
      Ok(next) => {
        if let Some(saved) = saved {
          for (id, node) in saved.iter() {
            if !since.writes.contains(id) {
              self.tree.insert(*id, node.clone());
            }
          }
          self.bytes = self.tree.values().map(NodeRef::held).sum();
        }
        self
          .dirty
          .resize(self.bytes)
          .expect("staging releases bytes");
        since.stage = Some(next.clone());
        self.since = Some(since);
        Ok(Some(Staged {
          base: captured.base,
          next,
          reads: captured.reads,
          writes: captured.writes,
        }))
      }
      Err(error) => {
        if let Some(mut previous) = captured.previous {
          previous.writes.extend(since.writes);
          previous.reads.nodes.extend(since.reads.nodes);
          previous.reads.names.extend(since.reads.names);
          for (id, touched) in since.touched {
            let entry = previous.touched.entry(id).or_default();
            *entry = entry.union(touched);
          }
          self.since = Some(previous);
        }
        self
          .dirty
          .resize(self.bytes)
          .expect("failed staging releases bytes");
        Err(error)
      }
    }
  }

  fn replace(
    &mut self,
    mut tree: Tree,
    base: Option<Version>,
    keep_reads: bool,
  ) -> SysResult<()> {
    for (id, opens) in &self.opens {
      if *opens > 0
        && !tree.contains_key(id)
        && let Some(node) = self.tree.get(id)
        && node.nlink() == 0
      {
        tree.insert(*id, node.clone());
      }
    }
    let namespace = metadata_bytes(&tree)?;
    self.metadata.resize(namespace.max(self.metadata.bytes()))?;
    let bytes = tree.values().map(NodeRef::held).sum();
    if let Err(error) = self.dirty.resize(bytes) {
      self
        .metadata
        .resize(self.metadata_bytes)
        .expect("previous namespace was admitted");
      return Err(error);
    }
    self
      .metadata
      .resize(namespace)
      .expect("namespace replacement was admitted");
    self.metadata_bytes = namespace;
    self.bytes = bytes;
    self.tree = tree;
    self.base = base;
    if !keep_reads {
      self.reads = ReadSet::default();
      self
        .read_metadata
        .resize(0)
        .expect("releasing read metadata cannot fail");
    }
    self.writes.clear();
    self.since = None;
    self.saving = None;
    self.log.replace(Some(Vec::new()), HashMap::new());
    Ok(())
  }
}

fn resolve(time: TimeSet, now: Timestamp, current: Timestamp) -> Timestamp {
  match time {
    TimeSet::Now => now,
    TimeSet::Omit => current,
    TimeSet::At(at) => at,
  }
}

/// An in-memory filesystem: one working tree over a [`MemoryStore`], the
/// filesystem a sandbox mounts by default. Files and directories live in
/// memory as nodes with stable ids, and symlinks, hard links, modes and times
/// are supported: it meets the `Full` level of the conformance suite.
///
/// It is a [`Txn`]. Writes change only the working tree, and it records what
/// it read and wrote since its base, so a commit can [stage](Txn::stage) it
/// as a new version in the store, and [rebase](Txn::rebase) it onto a head
/// that moved. Its [`MountCaps`] are the store's: [`Memory::new`] is
/// [`MountCaps::SCRATCH`], and [`Memory::transient`] is scratch that no
/// commit keeps. Nodes keep their ids across versions
/// ([`stable_ids`](FileSystem::stable_ids)), and a durable store takes blocks
/// of ids from [`Objects::reserve`] so that two sandboxes over it never make
/// two nodes with one id.
#[derive(Debug)]
pub struct Memory {
  store: MemoryStore,
  work: Mutex<Work>,
  locks: Arc<crate::locks::LockTable>,
  transaction: Mutex<()>,
}

impl Default for Memory {
  fn default() -> Self {
    Self::new()
  }
}

impl Drop for Memory {
  fn drop(&mut self) {
    self.store.store.users.fetch_sub(1, Ordering::Relaxed);
  }
}

impl Memory {
  /// An empty filesystem over a store of its own, with the capabilities of
  /// [`MountCaps::SCRATCH`].
  pub fn new() -> Self {
    MemoryStore::default().open()
  }

  /// An empty filesystem over a store of its own, with capabilities `caps`.
  pub(crate) fn with_caps(caps: MountCaps) -> Self {
    MemoryStore::new(caps).open()
  }

  /// An empty filesystem that no commit or checkpoint keeps: its capabilities
  /// are [`MountCaps::TRANSIENT`].
  pub fn transient() -> Self {
    Self::with_caps(MountCaps::TRANSIENT)
  }

  /// The store this working tree is over, to open more working trees on it.
  pub fn store(&self) -> &MemoryStore {
    &self.store
  }

  /// What the working tree has read since its base, which a rebase checks
  /// under [`Conflicts::ValidateReads`].
  pub fn reads(&self) -> ReadSet {
    self.lock().reads.clone()
  }

  /// Whether the working tree has been written since its base.
  pub fn is_dirty(&self) -> bool {
    !self.lock().writes.is_empty()
  }

  fn lock(&self) -> MutexGuard<'_, Work> {
    lock(&self.work)
  }

  /// The working tree `work`, which holds `staged.next` with `since` made
  /// on top of it, the steps of which start at position `from` of its log,
  /// if it can tell, moved onto `version`, a rebase of `staged` onto another
  /// commit: `version`'s tree with the steps since the stage replayed onto
  /// it, every one finding what it saw, and the nodes that changed and the
  /// steps taken. It fails, as a rebase would, if this store's conflict rule
  /// finds that the other commit's changes, from `staged.base` to the head
  /// `version` was replayed onto, touch what `since` did, if the steps since
  /// the stage are gone, and if a tree won't load.
  fn onto(
    &self,
    staged: &Staged,
    version: &Version,
    work: &Work,
    since: &Since,
    from: Option<usize>,
  ) -> SysResult<(Tree, BTreeSet<NodeId>, Log)> {
    let head = self.store.tree(Some(version))?;
    let fresh = || {
      Log::new(
        MemoryBudget::new(u64::MAX)
          .reserve(0)
          .expect("empty reservation"),
      )
    };
    if since.writes.is_empty() && since.reads.is_empty() {
      return Ok((head.nodes.clone(), BTreeSet::new(), fresh()));
    }
    let mut ours = work.tree.clone();
    ours.retain(|id, node| *id == ROOT || node.nlink() > 0);
    if matches!(
      self.store.caps().conflicts,
      Conflicts::ValidateReads | Conflicts::Merge
    ) {
      // A replay gives every node it touches the new version's revision,
      // ours included, so the other side's changes are those from the base
      // to the head the commit was replayed onto.
      let theirs = self.store.segment(version)?.parent.clone();
      let (before, after) = match theirs {
        Some(theirs) if theirs != staged.next => (
          self.store.tree(staged.base.as_ref())?,
          self.store.tree(Some(&theirs))?,
        ),
        _ => (self.store.tree(Some(&staged.next))?, Arc::clone(&head)),
      };
      let check = Staged {
        base: staged.base.clone(),
        next: staged.next.clone(),
        reads: since.reads.clone(),
        writes: since.writes.clone(),
      };
      validate(&check, [&before, &after, &ours], self.objects().as_deref())?;
    }
    if since.writes.is_empty() {
      return Ok((head.nodes.clone(), BTreeSet::new(), fresh()));
    }
    let steps = work
      .log
      .since(from.unwrap_or(usize::MAX))
      .ok_or_else(|| conflict("the changes since the stage were too many to keep"))?;
    let mut replay = Work::scratch(head.nodes.clone());
    for (id, touched) in &since.touched {
      replay.touch(*id, *touched);
    }
    replay.replay(steps, Mode::Strict, None)?;
    let sets = replay.sets(&ours, &since.writes)?;
    replay.replay(&sets, Mode::Strict, None)?;
    replay.check_written()?;
    let writes = replay.writes.clone();
    let log = std::mem::replace(&mut replay.log, fresh());
    Ok((replay.finish(), writes, log))
  }

  /// The store file contents load from, if this is durable.
  fn objects(&self) -> Option<Arc<dyn Objects>> {
    self.store.store.objects.clone()
  }

  fn with<T>(&self, operation: impl FnOnce(&mut Work) -> SysResult<T>) -> Op<T> {
    let mut work = self.lock();
    if let Err(error) = work.reserve_metadata(0) {
      return Op::err(error);
    }
    let result = operation(&mut work);
    work.settle_metadata();
    let bytes = work.dirty_bytes();
    work.dirty.resize(bytes).expect("dirty growth was reserved");
    Op::Ready(result)
  }
}

impl FileSystem for Memory {
  fn features(&self) -> pocket_abi::MountFeatures {
    pocket_abi::MountFeatures {
      locks: pocket_abi::LockScope::Sandbox,
      ..pocket_abi::MountFeatures::default()
    }
  }

  fn lock_view(&self) -> SysResult<Arc<dyn crate::FileLockView>> {
    self.locks.claim()
  }

  fn lock_handle(&self, node: NodeId) -> SysResult<Box<dyn crate::FileLock>> {
    self.locks.open(node)
  }

  fn set_clock(&self, clock: WallClock) {
    self.lock().clock = Stamps(Some(clock));
  }

  fn caps(&self) -> MountCaps {
    self.store.caps()
  }

  /// Node ids are part of each version's tree.
  fn stable_ids(&self) -> bool {
    true
  }

  fn blocking(&self) -> bool {
    self
      .store
      .store
      .objects
      .as_ref()
      .is_some_and(Objects::blocking)
  }

  fn root(&self) -> NodeId {
    ROOT
  }

  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId> {
    self.with(|work| {
      work
        .child(dir, name)?
        .ok_or_else(|| SysError::not_found(name))
    })
  }

  fn parent(&self, dir: NodeId) -> Op<Option<(NodeId, String)>> {
    self.with(|work| {
      if dir == ROOT {
        return Ok(None);
      }
      work
        .directory(dir)?
        .parent
        .clone()
        .map(Some)
        .ok_or_else(|| SysError::not_found("directory has been removed"))
    })
  }

  fn getattr(&self, node: NodeId) -> Op<Metadata> {
    self.with(|work| work.metadata(node))
  }

  fn kind(&self, node: NodeId) -> Op<Kind> {
    self.with(|work| Ok(work.node(node)?.kind))
  }

  fn create(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<NodeId> {
    let id = match self.store.allocate() {
      Ok(id) => id,
      Err(error) => return Op::err(error),
    };
    self.with(|work| work.make(dir, name, id, kind, mode, exclusive))
  }

  fn symlink(&self, dir: NodeId, name: &str, target: &str) -> Op<NodeId> {
    let id = match self.store.allocate() {
      Ok(id) => id,
      Err(error) => return Op::err(error),
    };
    self.with(|work| work.make_symlink(dir, name, id, target).map(|_| id))
  }

  fn readlink(&self, node: NodeId) -> Op<String> {
    self.with(|work| {
      let node = work.observe(node)?;
      if node.kind != Kind::Symlink {
        return Err(SysError::invalid("not a symbolic link"));
      }
      Ok(node.target.clone())
    })
  }

  fn link(&self, node: NodeId, dir: NodeId, name: &str) -> Op<()> {
    self.with(|work| work.link(node, dir, name))
  }

  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    let objects = self.objects();
    self.with(|work| {
      let node = work.observe(node)?;
      match node.kind {
        Kind::File => {}
        Kind::Directory => return Err(SysError::is_directory("read")),
        _ => return Err(SysError::invalid("not a regular file")),
      }
      let data = node.data.bytes(objects.as_deref())?;
      let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(data.len());
      let end = start.saturating_add(len as usize).min(data.len());
      Ok(data[start..end].to_vec())
    })
  }

  // The bytes are copied into the file, which the dirty budget counts, and
  // `data`'s charge is given back as it drops.
  fn write(&self, id: NodeId, offset: u64, data: VmBytes) -> Op<u64> {
    let node = id;
    let objects = self.objects();
    self.with(|work| {
      let now = work.tick();
      if work.node(node)?.kind != Kind::File {
        return Err(SysError::is_directory("write"));
      }
      let range = span(offset, data.len() as u64)?;
      let size = work.node(node)?.data.len().max(range.end as u64);
      work.reserve_change(node, size)?;
      let node = work.node_mut(node)?;
      let before = node.data.held();
      let bytes = node.data.bytes_mut(objects.as_deref())?;
      if bytes.len() < range.end {
        bytes.resize(range.end, 0);
      }
      bytes[range].copy_from_slice(&data);
      node.modified = now;
      node.changed = now;
      let after = node.data.held();
      work.resized(before, after);
      work.touch(id, Touched::DATA);
      Ok(data.len() as u64)
    })
  }

  fn append(&self, id: NodeId, data: VmBytes) -> Op<u64> {
    let node = id;
    let objects = self.objects();
    self.with(|work| {
      let now = work.tick();
      if work.node(node)?.kind != Kind::File {
        return Err(SysError::is_directory("append"));
      }
      let size = work
        .node(node)?
        .data
        .len()
        .checked_add(data.len() as u64)
        .ok_or_else(|| SysError::new(Errno::Efbig, "file is too large"))?;
      span(0, size)?;
      work.reserve_change(node, size)?;
      let node = work.node_mut(node)?;
      let before = node.data.held();
      let bytes = node.data.bytes_mut(objects.as_deref())?;
      let start = bytes.len() as u64;
      span(start, data.len() as u64)?;
      bytes.extend_from_slice(&data);
      node.modified = now;
      node.changed = now;
      let after = node.data.held();
      work.resized(before, after);
      work.touch(id, Touched::DATA);
      Ok(start)
    })
  }

  fn setattr(&self, id: NodeId, attr: Attr) -> Op<()> {
    let node = id;
    let objects = self.objects();
    self.with(|work| {
      let now = work.tick();
      if attr.size.is_some() && work.node(node)?.kind != Kind::File {
        return Err(SysError::is_directory("truncate"));
      }
      let size = attr.size.map(|size| span(0, size)).transpose()?;
      if let Some(size) = &size {
        work.reserve_change(node, size.end as u64)?;
      }
      let node = work.node_mut(node)?;
      let before = node.data.held();
      if let Some(mode) = attr.mode {
        node.mode = mode & mode::PERMS;
      }
      if let Some(size) = size.map(|range| range.end) {
        if size == 0 {
          node.data = Data::default();
        } else {
          node.data.bytes_mut(objects.as_deref())?.resize(size, 0);
        }
        node.modified = now;
      }
      if let Some(atime) = attr.atime {
        node.accessed = resolve(atime, now, node.accessed);
      }
      if let Some(mtime) = attr.mtime {
        node.modified = resolve(mtime, now, node.modified);
      }
      node.changed = attr
        .changed
        .map_or(now, |changed| resolve(changed, now, node.changed));
      let after = node.data.held();
      work.resized(before, after);
      work.touch(
        id,
        Touched {
          mode: attr.mode.is_some(),
          data: attr.size.is_some(),
          times: attr.atime.is_some() || attr.mtime.is_some() || attr.changed.is_some(),
        },
      );
      Ok(())
    })
  }

  fn readdir(&self, dir: NodeId, cursor: Option<String>, limit: u32) -> Op<Page> {
    self.with(|work| {
      work.read_node(dir)?;
      let directory = work.directory(dir)?;
      let lower = cursor.map_or(Bound::Unbounded, Bound::Excluded);
      let mut entries = Vec::new();
      let mut next = None;
      for (name, id) in directory
        .entries
        .range::<String, _>((lower, Bound::Unbounded))
      {
        if entries.len() == limit as usize {
          next = entries.last().map(|entry: &DirEntry| entry.name.clone());
          break;
        }
        entries.push(DirEntry {
          name: name.clone(),
          kind: work.node(*id)?.kind,
        });
      }
      Ok((entries, next))
    })
  }

  fn rename(&self, from: (NodeId, &str), to: (NodeId, &str), mode: RenameMode) -> Op<()> {
    self.with(|work| work.rename(from, to, mode))
  }

  fn unlink(&self, dir: NodeId, name: &str, kind: RemoveKind) -> Op<()> {
    self.with(|work| work.unlink(dir, name, kind))
  }

  fn open(&self, node: NodeId) -> Op<()> {
    *self.lock().opens.entry(node).or_default() += 1;
    Op::ok(())
  }

  fn forget(&self, node: NodeId) {
    let mut work = self.lock();
    if let Some(opens) = work.opens.get_mut(&node) {
      *opens = opens.saturating_sub(1);
      if *opens == 0 {
        work.opens.remove(&node);
      }
    }
    work.collect(node);
    work.settle_metadata();
  }

  fn control_effect(
    &self,
    _node: NodeId,
    name: &str,
    value: Option<&pocket_abi::Json>,
  ) -> SysResult<pocket_abi::Effect> {
    if name != ADDRESSED {
      return Err(SysError::unsupported(format!("the control {name:?}")));
    }
    if value.is_some() {
      self
        .caps()
        .write_effect()
        .ok_or_else(|| SysError::read_only(name))
    } else {
      Ok(pocket_abi::Effect::Read {
        isolation: self.caps().reads,
      })
    }
  }

  /// Supports [`ADDRESSED`]: reading returns whether `node` is marked, and
  /// setting it to `true` marks a directory, which can't be undone.
  fn control(
    &self,
    node: NodeId,
    name: &str,
    value: Option<VmBuffer<pocket_abi::Json>>,
  ) -> Op<serde_json::Value> {
    if name != ADDRESSED {
      return Op::err(SysError::unsupported(format!("the control {name:?}")));
    }
    self.with(|work| {
      match value.as_deref().map(|value| value.parse::<bool>().ok()) {
        None => {}
        Some(Some(true)) => {
          if work.node(node)?.kind != Kind::Directory {
            return Err(SysError::not_directory(node));
          }
          if !work.node(node)?.addressed {
            work.node_mut(node)?.addressed = true;
          }
        }
        Some(_) => {
          return Err(SysError::invalid(format!(
            "{ADDRESSED} can only be set to true"
          )));
        }
      }
      Ok(serde_json::Value::Bool(work.node(node)?.addressed))
    })
  }
}

impl Txn for Memory {
  fn recovery_provider(&self) -> (String, u32) {
    ("pocket-vfs.memory".to_owned(), 1)
  }

  fn base(&self) -> Option<Version> {
    self.lock().base.clone()
  }

  fn stage(&self) -> Op<Option<Staged>> {
    let _transaction = lock(&self.transaction);
    let mut captured = None;
    let unchanged = {
      let mut work = self.lock();
      if let Err(error) = work.reserve_metadata(0) {
        return Op::err(error);
      }
      if work.writes.is_empty() {
        work.base.clone().inspect(|_| {
          captured = Some(work.capture(None));
        })
      } else {
        None
      }
    };
    let next = unchanged.map_or_else(
      || {
        self.store.publish(|sequence| {
          let mut work = self.lock();
          work.reserve_metadata(0)?;
          let parent = work.base.clone();
          let (tree, segment) = work.seal(sequence, parent)?;
          captured = Some(work.capture(Some(&tree)));
          Ok((tree, segment))
        })
      },
      Ok,
    );
    let Some(captured) = captured else {
      return Op::err(next.expect_err("publication failed before capture"));
    };
    let saved = if self.store.is_durable() {
      next
        .as_ref()
        .ok()
        .and_then(|next| self.store.tree(Some(next)).ok())
    } else {
      None
    };
    self.lock().staged(captured, next, saved).into()
  }

  fn rebase(&self, staged: &Staged, onto: &Version) -> Op<Version> {
    self.store.rebase(staged, onto).into()
  }

  /// The tree already holds `staged` and what was written since, so when
  /// the commit made `staged.next` the head, this only moves the base.
  ///
  /// When a rebase merged other changes into `version`, the tree has
  /// `staged.next` underneath what was written and read since. Those writes
  /// and reads are checked against the changes from `staged.next` to
  /// `version` as a rebase checks a commit's. If nothing conflicts, the
  /// writes are made to `version`'s tree as a rebase would make them, and
  /// `version` is the base, with the writes and reads kept as made since it.
  /// If something does, merging would let the writes silently overwrite what
  /// the other side changed, so the tree stays as it is with `staged.next`
  /// as its base, and the next commit rebases the writes onto the head and
  /// reports the conflict. Keeping `staged.next` never fails, so neither
  /// does this: if a tree can't be loaded, that's the base too.
  ///
  /// The lock is held throughout, tree loads included, so a write can't
  /// land between taking what changed since the stage and replacing the
  /// tree.
  fn adopt(&self, staged: &Staged, version: &Version) -> Op<()> {
    let _transaction = lock(&self.transaction);
    let mut work = self.lock();
    // Without the changes since this stage, which a later stage may have
    // taken over, keep everything written and read since the base: it only
    // makes the next stage publish some nodes that didn't change, and the
    // next rebase check reads it already checked. The steps since this
    // stage can't be told apart then, so the log is dropped.
    let (since, from) = match work.since.take() {
      Some(since) if since.stage.as_ref() == Some(&staged.next) => {
        let from = Some(since.from);
        (since, from)
      }
      _ => {
        let mut since = Since::new(0);
        since.writes.clone_from(&work.writes);
        since.reads.clone_from(&work.reads);
        since.touched.clone_from(work.log.all_touched());
        (since, None)
      }
    };
    if *version == staged.next {
      if self.store.is_durable()
        && let Ok(saved) = self.store.tree(Some(version))
      {
        for (id, node) in saved.iter() {
          if !since.writes.contains(id) {
            work.tree.insert(*id, node.clone());
          }
        }
        work.bytes = work.tree.values().map(NodeRef::held).sum();
        let bytes = work.bytes;
        work
          .dirty
          .resize(bytes)
          .expect("adopting only releases dirty bytes");
      }
      work.base = Some(version.clone());
      work.writes = since.writes;
      work.log.keep_since(from, since.touched);
      return work.keep_reads(since.reads).into();
    }
    if let Ok((tree, written, log)) = self.onto(staged, version, &work, &since, from) {
      if let Err(error) = work.replace(tree, Some(version.clone()), true) {
        return Op::err(error);
      }
      work.writes = since.writes;
      work.writes.extend(written);
      let steps = log.all().map(<[Step]>::to_vec);
      let mut touched = since.touched;
      for (id, more) in log.all_touched() {
        let entry = touched.entry(*id).or_default();
        *entry = entry.union(*more);
      }
      work.log.replace(steps, touched);
      return work.keep_reads(since.reads).into();
    }
    work.base = Some(staged.next.clone());
    work.writes = since.writes;
    work.log.keep_since(from, since.touched);
    work.keep_reads(since.reads).into()
  }

  fn checkout(&self, version: Option<&Version>) -> Op<()> {
    let _transaction = lock(&self.transaction);
    let _idle = match self.locks.idle() {
      Ok(idle) => idle,
      Err(error) => return Op::err(error),
    };
    self
      .store
      .tree(version)
      .and_then(|tree| {
        self
          .lock()
          .replace(tree.nodes.clone(), version.cloned(), false)
      })
      .into()
  }

  fn restores(&self) -> bool {
    true
  }

  /// The contents this working tree holds itself, written or checked out,
  /// and about what its nodes cost, plus its share of the store's: loaded
  /// files and cached trees, divided between the working trees open on it.
  fn resident(&self) -> u64 {
    let own = {
      let work = self.lock();
      work.dirty_bytes() + work.metadata_bytes + work.read_metadata.bytes()
    };
    own + self.store.share()
  }

  /// [`MemoryStore::trim`]: what the store can load again from its objects.
  /// The working tree's own contents stay.
  fn trim(&self) -> u64 {
    self.store.trim()
  }

  /// Checks `version` out on top of `base`: the tree is `version`'s, the
  /// base stays `base`, and every node that differs between the two counts
  /// as written, so the next stage publishes them and a rebase carries them
  /// onto whatever the head has become.
  fn restore(&self, base: Option<&Version>, version: &Version) -> Op<()> {
    let _transaction = lock(&self.transaction);
    let _idle = match self.locks.idle() {
      Ok(idle) => idle,
      Err(error) => return Op::err(error),
    };
    let steps = self.store.chain(base, version);
    self
      .store
      .difference(base, version)
      .and_then(|(tree, changed)| {
        let mut work = self.lock();
        work.replace(tree.nodes.clone(), base.cloned(), false)?;
        work.writes = changed;
        work.log.replace(steps, HashMap::new());
        Ok(())
      })
      .into()
  }

  fn restore_reads(&self, reads: &ReadSet) -> Op<()> {
    let _transaction = lock(&self.transaction);
    let mut work = self.lock();
    let added = reads
      .names
      .difference(&work.reads.names)
      .map(|(_, name)| 128 + name.len() as u64 * 2)
      .sum::<u64>()
      + reads.nodes.difference(&work.reads.nodes).count() as u64 * 64;
    let bytes = work.read_metadata.bytes().saturating_add(added);
    if let Err(error) = work.read_metadata.resize(bytes) {
      return Op::err(error);
    }
    work.reads.names.extend(reads.names.iter().cloned());
    work.reads.nodes.extend(reads.nodes.iter().copied());
    Op::ok(())
  }
}
