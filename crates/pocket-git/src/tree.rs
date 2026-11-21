//! The working tree of a git mount: what a sandbox reads and writes.
//!
//! It behaves like [`pocket_vfs::Memory`] while a session runs, with inode
//! numbers, hard links, permissions, timestamps and files that outlive their
//! names, but it starts from a commit and loads only what is touched: a
//! directory reads its git tree the first time something looks inside it, and
//! a file reads its blob the first time it's read. Staging writes the changed
//! files as blobs, rebuilds the trees above them, reuses the ids of everything
//! untouched, and records a commit.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Bound;
use std::sync::{Arc, Mutex, MutexGuard};

use gix::ObjectId;
use pocket_abi::{
  Conflicts, DirEntry, Effect, Errno, Fork, Isolation, Kind, Metadata, MountCaps, OWNER,
  Publish, RemoveKind, RenameMode, SysError, SysResult, TimeSet, Timestamp, Writes, lock,
  mode,
};
use pocket_vfs::{
  Attr, FileSystem, NodeId, Op, Page, ReadSet, Staged, Txn, Version, WallClock, span,
  stale,
};
use serde_json::{Value, json};

use crate::store::{Author, GitStore, Item, TreeEntry, parse};

const ROOT: NodeId = 1;
const DEFAULT_MESSAGE: &str = "Commit from a Pocket sandbox";

/// What a git mount promises: private snapshot reads, writes staged until a
/// sandbox commit, copy-on-write forks, and concurrent commits combined by a
/// three-way merge.
pub const CAPS: MountCaps = MountCaps {
  reads: Isolation::Snapshot,
  writes: Writes::Staged {
    publish: Publish::Manifest,
  },
  fork: Fork::CopyOnWrite,
  conflicts: Conflicts::Merge,
};

/// A file's or symlink's bytes.
#[derive(Debug, Clone)]
enum Contents {
  /// Still the blob it was loaded from. `cache` holds its bytes once read.
  Stored {
    id: ObjectId,
    size: Option<u64>,
    cache: Option<Arc<[u8]>>,
  },
  /// Written in this session.
  Written(Vec<u8>),
}

/// A directory's entries.
#[derive(Debug, Clone)]
enum Children {
  /// Still the tree it was loaded from, unread.
  Stored(ObjectId),
  Loaded(BTreeMap<String, NodeId>),
}

#[derive(Debug, Clone)]
struct Node {
  kind: Kind,
  mode: u32,
  nlink: u32,
  contents: Contents,
  children: Children,
  /// A submodule's commit, carried through unchanged. It shows as an empty
  /// directory.
  submodule: Option<ObjectId>,
  /// The directory entry that names this node most recently.
  parent: Option<(NodeId, String)>,
  modified: Timestamp,
  changed: Timestamp,
  accessed: Timestamp,
}

impl Node {
  fn new(kind: Kind, mode: u32, now: Timestamp) -> Self {
    Self {
      kind,
      mode: mode & mode::PERMS,
      nlink: if kind == Kind::Directory { 2 } else { 1 },
      contents: Contents::Written(Vec::new()),
      children: Children::Loaded(BTreeMap::new()),
      submodule: None,
      parent: None,
      modified: now,
      changed: now,
      accessed: now,
    }
  }

  fn loaded(entry: &TreeEntry, parent: NodeId, time: Timestamp) -> Self {
    let (kind, mode) = match entry.item {
      Item::File { executable } => (
        Kind::File,
        if executable {
          mode::EXECUTABLE
        } else {
          mode::FILE
        },
      ),
      Item::Symlink => (Kind::Symlink, mode::SYMLINK),
      Item::Directory | Item::Submodule => (Kind::Directory, mode::DIR),
    };
    let mut node = Self::new(kind, mode, time);
    node.parent = Some((parent, entry.name.clone()));
    match entry.item {
      Item::Directory => node.children = Children::Stored(entry.id),
      Item::Submodule => node.submodule = Some(entry.id),
      Item::File { .. } | Item::Symlink => {
        node.contents = Contents::Stored {
          id: entry.id,
          size: None,
          cache: None,
        };
      }
    }
    node
  }

  fn entries(&self) -> &BTreeMap<String, NodeId> {
    static EMPTY: BTreeMap<String, NodeId> = BTreeMap::new();
    match &self.children {
      Children::Loaded(entries) => entries,
      Children::Stored(_) => &EMPTY,
    }
  }
}

fn resolve(time: TimeSet, now: Timestamp, current: Timestamp) -> Timestamp {
  match time {
    TimeSet::Now => now,
    TimeSet::Omit => current,
    TimeSet::At(at) => at,
  }
}

struct Work {
  store: GitStore,
  nodes: HashMap<NodeId, Node>,
  next: NodeId,
  base: Option<Version>,
  /// When the base commit was made: the times files loaded from it report.
  base_time: Timestamp,
  /// The commit [`Txn::stage`] made from the current tree, so checking it out
  /// after a sandbox commit keeps the tree instead of reloading it.
  staged: Option<Version>,
  writes: BTreeSet<NodeId>,
  /// The nodes written since the last stage, which a sandbox commit that
  /// adopts the staged version must keep as written.
  since: BTreeSet<NodeId>,
  /// The version that stage made, which `since` counts the writes after.
  since_stage: Option<Version>,
  opens: HashMap<NodeId, u32>,
  /// Paths whose node ids must survive a checkout, because something has
  /// them open, consumed as their directories load.
  keep: HashMap<String, NodeId>,
  last: Timestamp,
  clock: Option<WallClock>,
  message: Option<String>,
  author: Author,
}

impl Work {
  fn tick(&mut self) -> Timestamp {
    let now = self
      .clock
      .as_ref()
      .map_or_else(Timestamp::now, |clock| clock());
    self.last = if now > self.last {
      now
    } else {
      Timestamp::from_nanos(self.last.as_nanos() + 1)
    };
    self.last
  }

  fn allocate(&mut self, node: Node) -> NodeId {
    let id = self.next;
    self.next += 1;
    self.nodes.insert(id, node);
    self.wrote(id);
    id
  }

  fn wrote(&mut self, id: NodeId) {
    self.staged = None;
    self.writes.insert(id);
    self.since.insert(id);
  }

  fn node(&self, id: NodeId) -> SysResult<&Node> {
    self.nodes.get(&id).ok_or_else(|| stale(id))
  }

  fn node_mut(&mut self, id: NodeId) -> SysResult<&mut Node> {
    if !self.nodes.contains_key(&id) {
      return Err(stale(id));
    }
    self.wrote(id);
    self.nodes.get_mut(&id).ok_or_else(|| stale(id))
  }

  /// The directory `id`, with its entries loaded.
  fn directory(&mut self, id: NodeId) -> SysResult<&Node> {
    let node = self.node(id)?;
    if node.kind != Kind::Directory {
      return Err(SysError::not_directory(id));
    }
    if node.nlink == 0 {
      return Err(SysError::not_found("directory has been removed"));
    }
    if let Children::Stored(tree) = node.children {
      self.load(id, tree)?;
    }
    self.node(id)
  }

  fn load(&mut self, dir: NodeId, tree: ObjectId) -> SysResult<()> {
    let entries = self.store.tree(tree)?;
    let prefix = self.path(dir).unwrap_or_default();
    let mut children = BTreeMap::new();
    let mut subdirectories = 0;
    for entry in &entries {
      let node = Node::loaded(entry, dir, self.base_time);
      if node.kind == Kind::Directory {
        subdirectories += 1;
      }
      let path = format!("{prefix}/{}", entry.name);
      // Something open at this path keeps its id; anything else gets a new one.
      let id = self.keep.remove(&path).unwrap_or_else(|| {
        self.next += 1;
        self.next - 1
      });
      self.nodes.insert(id, node);
      children.insert(entry.name.clone(), id);
    }
    let node = self.nodes.get_mut(&dir).ok_or_else(|| stale(dir))?;
    node.children = Children::Loaded(children);
    node.nlink = 2 + subdirectories;
    Ok(())
  }

  fn child(&mut self, dir: NodeId, name: &str) -> SysResult<Option<NodeId>> {
    Ok(self.directory(dir)?.entries().get(name).copied())
  }

  /// The path from the root to `id`, through the entries that name it, if
  /// it's still linked.
  fn path(&self, mut id: NodeId) -> Option<String> {
    let mut names = Vec::new();
    while id != ROOT {
      let (parent, name) = self.nodes.get(&id)?.parent.clone()?;
      if self.nodes.get(&parent)?.entries().get(&name) != Some(&id) {
        return None;
      }
      names.push(name);
      id = parent;
    }
    names.reverse();
    Some(names.iter().fold(String::new(), |mut path, name| {
      path.push('/');
      path.push_str(name);
      path
    }))
  }

  fn bytes(&mut self, id: NodeId) -> SysResult<Arc<[u8]>> {
    let node = self.node(id)?;
    let blob = match &node.contents {
      Contents::Written(data) => return Ok(Arc::from(data.as_slice())),
      Contents::Stored {
        cache: Some(cache), ..
      } => return Ok(Arc::clone(cache)),
      Contents::Stored { id: blob, .. } => *blob,
    };
    let data: Arc<[u8]> = Arc::from(self.store.blob(blob)?);
    if let Some(node) = self.nodes.get_mut(&id) {
      node.contents = Contents::Stored {
        id: blob,
        size: Some(data.len() as u64),
        cache: Some(Arc::clone(&data)),
      };
    }
    Ok(data)
  }

  fn size(&mut self, id: NodeId) -> SysResult<u64> {
    let node = self.node(id)?;
    match node.kind {
      Kind::File | Kind::Symlink => {}
      Kind::Directory => return Ok(self.directory(id)?.entries().len() as u64),
      Kind::Pipe | Kind::Stream => return Ok(0),
    }
    let blob = match &node.contents {
      Contents::Written(data) => return Ok(data.len() as u64),
      Contents::Stored {
        size: Some(size), ..
      } => return Ok(*size),
      Contents::Stored { id: blob, .. } => *blob,
    };
    let size = self.store.blob_size(blob)?;
    if let Some(Node {
      contents: Contents::Stored { size: known, .. },
      ..
    }) = self.nodes.get_mut(&id)
    {
      *known = Some(size);
    }
    Ok(size)
  }

  /// The file's bytes as something to write into, reading its blob first if
  /// it's still stored.
  fn written(&mut self, id: NodeId) -> SysResult<&mut Vec<u8>> {
    if matches!(self.node(id)?.contents, Contents::Stored { .. }) {
      let data = self.bytes(id)?.to_vec();
      self.node_mut(id)?.contents = Contents::Written(data);
    }
    match &mut self.node_mut(id)?.contents {
      Contents::Written(data) => Ok(data),
      Contents::Stored { .. } => unreachable!("the contents were just written"),
    }
  }

  fn touch_directory(&mut self, dir: NodeId, now: Timestamp) -> SysResult<()> {
    let node = self.node_mut(dir)?;
    node.modified = now;
    node.changed = now;
    Ok(())
  }

  fn entries_mut(&mut self, dir: NodeId) -> SysResult<&mut BTreeMap<String, NodeId>> {
    self.directory(dir)?;
    match &mut self.node_mut(dir)?.children {
      Children::Loaded(entries) => Ok(entries),
      Children::Stored(_) => unreachable!("the directory was just loaded"),
    }
  }

  fn attach(
    &mut self,
    dir: NodeId,
    name: &str,
    id: NodeId,
    now: Timestamp,
  ) -> SysResult<()> {
    self.entries_mut(dir)?.insert(name.to_owned(), id);
    self.node_mut(id)?.parent = Some((dir, name.to_owned()));
    if self.node(id)?.kind == Kind::Directory {
      self.node_mut(dir)?.nlink += 1;
    }
    self.touch_directory(dir, now)
  }

  fn detach(&mut self, dir: NodeId, name: &str, now: Timestamp) -> SysResult<NodeId> {
    let id = self
      .entries_mut(dir)?
      .remove(name)
      .ok_or_else(|| SysError::not_found(name))?;
    if self.node(id)?.kind == Kind::Directory {
      let parent = self.node_mut(dir)?;
      parent.nlink = parent.nlink.saturating_sub(1);
    }
    self.touch_directory(dir, now)?;
    Ok(id)
  }

  fn release(&mut self, id: NodeId, now: Timestamp) -> SysResult<()> {
    let node = self.node_mut(id)?;
    if node.kind == Kind::Directory {
      node.nlink = 0;
      node.parent = None;
    } else {
      node.nlink = node.nlink.saturating_sub(1);
    }
    node.changed = now;
    self.collect(id);
    Ok(())
  }

  fn collect(&mut self, id: NodeId) {
    let open = self.opens.get(&id).copied().unwrap_or_default() > 0;
    if !open && self.nodes.get(&id).is_some_and(|node| node.nlink == 0) {
      self.nodes.remove(&id);
      self.wrote(id);
    }
  }

  fn remove_tree(&mut self, id: NodeId, now: Timestamp) -> SysResult<()> {
    let mut directories = vec![id];
    while let Some(&dir) = directories.last() {
      let child = self
        .node(dir)?
        .entries()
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

  fn is_within(&self, mut dir: NodeId, ancestor: NodeId) -> bool {
    loop {
      if dir == ancestor {
        return true;
      }
      match self.nodes.get(&dir).and_then(|node| node.parent.as_ref()) {
        Some((parent, _)) if *parent != dir => dir = *parent,
        _ => return false,
      }
    }
  }

  fn metadata(&mut self, id: NodeId) -> SysResult<Metadata> {
    let size = self.size(id)?;
    let node = self.node(id)?;
    Ok(Metadata {
      kind: node.kind,
      size,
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
    if source_is_directory && self.is_within(to_dir, source) {
      return Err(SysError::invalid(format!(
        "cannot move {from_name} into its own subtree"
      )));
    }
    let now = self.tick();
    match (mode, target) {
      (RenameMode::NoReplace, Some(_)) => Err(SysError::exists(to_name)),
      (RenameMode::Exchange, None) => Err(SysError::not_found(to_name)),
      (RenameMode::Exchange, Some(target)) => {
        if self.node(target)?.kind == Kind::Directory && self.is_within(from_dir, target)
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
        Ok(())
      }
      (_, target) => {
        if let Some(target) = target {
          let replaced_is_directory = self.node(target)?.kind == Kind::Directory;
          match (source_is_directory, replaced_is_directory) {
            (true, true) if !self.directory(target)?.entries().is_empty() => {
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
        Ok(())
      }
    }
  }

  /// Replaces the tree with `version`'s, keeping the ids of whatever is open
  /// so descriptors and working directories carry on.
  fn reset(&mut self, version: Option<&Version>) -> SysResult<()> {
    let unchanged = self.writes.is_empty() && version == self.base.as_ref();
    if version.is_some() && (version == self.staged.as_ref() || unchanged) {
      // A sandbox commit published the tree this mount just staged, so the
      // tree already is that version.
      self.base = version.cloned();
      self.staged = None;
      self.writes.clear();
      self.since.clear();
      self.since_stage = None;
      self.message = None;
      return Ok(());
    }
    self.replace(version)
  }

  /// Makes `version` the base after a sandbox commit staged `staged` and
  /// recorded `version`, keeping what was written since the stage. When
  /// `version` is the staged commit, the tree already is that version, so
  /// only the base moves and the later writes stay marked. When a rebase
  /// merged another commit into it, a tree with later writes keeps its base
  /// instead: staging it again and rebasing onto the head merges the same
  /// changes, so nothing is lost.
  fn adopt(&mut self, staged: &Staged, version: &Version) -> SysResult<()> {
    // Without the writes since this stage, which a later stage may have
    // taken over, everything written since the base stays marked: the next
    // stage only writes some trees that didn't change.
    let later = if self.since_stage.as_ref() == Some(&staged.next) {
      std::mem::take(&mut self.since)
    } else {
      self.writes.clone()
    };
    if later.is_empty() {
      return self.reset(Some(version));
    }
    if *version == staged.next {
      self.base = Some(version.clone());
      self.staged = None;
      self.writes = later;
      self.since.clear();
      self.since_stage = None;
      self.message = None;
    } else {
      self.since = later;
    }
    Ok(())
  }

  /// Loads `version`'s tree afresh, or an empty one for `None`, keeping the
  /// ids of whatever is open.
  fn replace(&mut self, version: Option<&Version>) -> SysResult<()> {
    let (tree, time) = match version {
      Some(version) => {
        let info = self.store.commit(parse(version)?)?;
        (Some(info.tree), info.time)
      }
      None => (None, Timestamp::ZERO),
    };
    let mut keep = HashMap::new();
    let mut orphans = Vec::new();
    for (id, opens) in &self.opens {
      if *opens == 0 {
        continue;
      }
      match self.path(*id) {
        Some(path) if *id != ROOT => {
          keep.insert(path, *id);
        }
        Some(_) => {}
        None => {
          if let Some(node) = self.nodes.get(id) {
            orphans.push((*id, node.clone()));
          }
        }
      }
    }
    let mut root = Node::new(Kind::Directory, mode::DIR, time);
    if let Some(tree) = tree {
      root.children = Children::Stored(tree);
    }
    self.nodes.clear();
    self.nodes.insert(ROOT, root);
    self.nodes.extend(orphans);
    self.base = version.cloned();
    self.base_time = time;
    self.staged = None;
    self.writes.clear();
    self.since.clear();
    self.since_stage = None;
    self.message = None;
    self.keep = keep;
    let paths: Vec<String> = self.keep.keys().cloned().collect();
    for path in paths {
      self.walk(&path);
    }
    self.keep.clear();
    Ok(())
  }

  /// Checks `version` out on top of `base`: the tree is `version`'s, the
  /// base stays `base`, and every node that differs between the two counts
  /// as written, so the next stage commits `version`'s tree, plus whatever
  /// is written after this, with `base` as its parent. The message and
  /// author come back from `version`'s commit, since the tree it was staged
  /// from had them.
  fn restore(&mut self, base: Option<&Version>, version: &Version) -> SysResult<()> {
    let info = self.store.commit(parse(version)?)?;
    let before = match base {
      Some(base) => Some(self.store.commit(parse(base)?)?.tree),
      None => None,
    };
    self.replace(Some(version))?;
    self.base = base.cloned();
    self.message = (info.message != DEFAULT_MESSAGE).then_some(info.message);
    self.author = info.author;
    self.mark_changes(ROOT, before, info.tree)
  }

  /// Marks as written `dir`, which holds the git tree `after`, and every
  /// node under it whose entry differs from the tree `before`: each one
  /// added or changed, and everything inside a directory that's new. A
  /// subtree with the same id on both sides isn't read.
  fn mark_changes(
    &mut self,
    dir: NodeId,
    before: Option<ObjectId>,
    after: ObjectId,
  ) -> SysResult<()> {
    if before == Some(after) {
      return Ok(());
    }
    // Marked first: once anything is, staging builds the commit from the
    // whole tree, so a read that fails below can't leave a restored tree
    // that commits as its base.
    self.node_mut(dir)?;
    let entries = |tree: Option<ObjectId>| -> SysResult<BTreeMap<String, TreeEntry>> {
      Ok(match tree {
        Some(tree) => self
          .store
          .tree(tree)?
          .into_iter()
          .map(|entry| (entry.name.clone(), entry))
          .collect(),
        None => BTreeMap::new(),
      })
    };
    let (old, new) = (entries(before)?, entries(Some(after))?);
    for (name, entry) in new {
      let previous = old.get(&name);
      if previous
        .is_some_and(|previous| (previous.item, previous.id) == (entry.item, entry.id))
      {
        continue;
      }
      let Some(child) = self.child(dir, &name)? else {
        continue;
      };
      self.node_mut(child)?;
      if entry.item == Item::Directory {
        let before = previous
          .filter(|previous| previous.item == Item::Directory)
          .map(|previous| previous.id);
        self.mark_changes(child, before, entry.id)?;
      }
    }
    Ok(())
  }

  /// Loads the directories along `path`, so the ids it keeps are assigned.
  /// A path that no longer exists stops the walk quietly.
  fn walk(&mut self, path: &str) {
    let mut dir = ROOT;
    for name in path.split('/').filter(|name| !name.is_empty()) {
      match self.child(dir, name) {
        Ok(Some(child)) => dir = child,
        _ => return,
      }
    }
  }

  /// Writes the tree for `dir` and everything below it that changed, or
  /// `None` for a directory with nothing in it, which git can't store.
  fn write_directory(&mut self, dir: NodeId) -> SysResult<Option<ObjectId>> {
    let entries = match &self.node(dir)?.children {
      Children::Stored(tree) => return Ok(Some(*tree)),
      Children::Loaded(entries) => entries.clone(),
    };
    let mut written = Vec::with_capacity(entries.len());
    for (name, child) in entries {
      let node = self.node(child)?;
      let (item, id) = match (node.kind, node.submodule) {
        (Kind::Directory, Some(commit)) => (Item::Submodule, commit),
        (Kind::Directory, None) => match self.write_directory(child)? {
          Some(tree) => (Item::Directory, tree),
          None => continue,
        },
        (Kind::File, _) => (
          Item::File {
            executable: node.mode & 0o111 != 0,
          },
          self.write_contents(child)?,
        ),
        (Kind::Symlink, _) => (Item::Symlink, self.write_contents(child)?),
        (Kind::Pipe | Kind::Stream, _) => continue,
      };
      written.push(TreeEntry { name, item, id });
    }
    if written.is_empty() && dir != ROOT {
      return Ok(None);
    }
    self.store.write_tree(written).map(Some)
  }

  fn write_contents(&mut self, id: NodeId) -> SysResult<ObjectId> {
    let data = match &self.node(id)?.contents {
      Contents::Stored { id: blob, .. } => return Ok(*blob),
      Contents::Written(data) => data.clone(),
    };
    let blob = self.store.write_blob(&data)?;
    if let Some(node) = self.nodes.get_mut(&id) {
      node.contents = Contents::Stored {
        id: blob,
        size: Some(data.len() as u64),
        cache: Some(Arc::from(data)),
      };
    }
    Ok(blob)
  }

  /// Commits the tree, or returns `None` when there's nothing to record: no
  /// base version and nothing in the tree. Git can't commit "no commit", and
  /// an empty root commit would be a new one each time, stamped with the
  /// clock, so separate machines' first real commits would share no history.
  fn stage(&mut self) -> SysResult<Option<Staged>> {
    self.since.clear();
    self.since_stage = None;
    if self.writes.is_empty() {
      let Some(base) = &self.base else {
        self.staged = None;
        return Ok(None);
      };
      self.since_stage = Some(base.clone());
      return Ok(Some(Staged {
        base: Some(base.clone()),
        next: base.clone(),
        reads: ReadSet::default(),
        writes: BTreeSet::new(),
      }));
    }
    let tree = match self.write_directory(ROOT)? {
      Some(tree) => tree,
      None => self.store.empty_tree()?,
    };
    let base = self.base.as_ref().map(parse).transpose()?;
    let unchanged = match base {
      Some(base) => self.store.commit(base)?.tree == tree,
      None => tree == self.store.empty_tree()?,
    };
    let next = match (unchanged, &self.base) {
      (true, None) => {
        self.staged = None;
        return Ok(None);
      }
      (true, Some(base)) => base.clone(),
      (false, _) => {
        let now = self.tick();
        let message = self
          .message
          .clone()
          .unwrap_or_else(|| DEFAULT_MESSAGE.to_owned());
        let parents: Vec<ObjectId> = base.into_iter().collect();
        let commit =
          self
            .store
            .write_commit(tree, &parents, &message, &self.author, now)?;
        Version(commit.to_string())
      }
    };
    self.staged = Some(next.clone());
    self.since_stage = Some(next.clone());
    Ok(Some(Staged {
      base: self.base.clone(),
      next,
      reads: ReadSet::default(),
      writes: self.writes.clone(),
    }))
  }

  /// Writes an empty root commit, for an explicit `git.commit` on a tree
  /// with no base and nothing in it: asking for a commit is how a repository
  /// gets the one shared root every later tree can start from.
  fn commit_empty_root(&mut self) -> SysResult<Version> {
    let tree = self.store.empty_tree()?;
    let now = self.tick();
    let message = self
      .message
      .clone()
      .unwrap_or_else(|| DEFAULT_MESSAGE.to_owned());
    let commit = self
      .store
      .write_commit(tree, &[], &message, &self.author, now)?;
    let next = Version(commit.to_string());
    self.staged = Some(next.clone());
    Ok(next)
  }

  fn control(&mut self, name: &str, value: Option<Value>) -> SysResult<Value> {
    let wrong = |what: &str| SysError::invalid(format!("{name} takes {what}"));
    match (name, value) {
      ("git.message", None) => {
        Ok(self.message.clone().map_or(Value::Null, Value::String))
      }
      ("git.message", Some(Value::String(message))) => {
        self.message = Some(message.clone());
        Ok(Value::String(message))
      }
      ("git.message", Some(_)) => Err(wrong("a string")),
      ("git.author", None) => Ok(author(&self.author)),
      ("git.author", Some(value)) => {
        let field = |key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
        let (Some(name), Some(email)) = (field("name"), field("email")) else {
          return Err(wrong("{ name, email }"));
        };
        self.author = Author { name, email };
        Ok(author(&self.author))
      }
      ("git.base", None) => Ok(
        self
          .base
          .as_ref()
          .map_or(Value::Null, |base| Value::String(base.0.clone())),
      ),
      ("git.base", Some(_)) => Err(SysError::invalid("git.base can only be read")),
      ("git.land", Some(Value::String(reference))) => {
        let base = self.base.clone().ok_or_else(|| {
          SysError::invalid("there's nothing to land until the sandbox commits a file")
        })?;
        Ok(Value::String(self.store.land(&base, &reference)?.0))
      }
      ("git.land", _) => Err(wrong(
        "the reference to land on, such as \"refs/heads/main\"",
      )),
      ("git.commit", value @ (None | Some(Value::String(_) | Value::Null))) => {
        if let Some(Value::String(message)) = value {
          self.message = Some(message);
        }
        let next = match self.stage()? {
          Some(staged) => staged.next,
          None => self.commit_empty_root()?,
        };
        self.reset(Some(&next))?;
        Ok(Value::String(next.0))
      }
      ("git.commit", Some(_)) => {
        Err(wrong("the commit message, or null for the default"))
      }
      ("git.sync", Some(Value::String(reference))) => {
        if !self.writes.is_empty() {
          return Err(SysError::new(
            Errno::Ebusy,
            "the tree has uncommitted changes: commit them before syncing",
          ));
        }
        let Some(tip) = self.store.reference(&reference)? else {
          return Ok(
            self
              .base
              .clone()
              .map_or(Value::Null, |base| Value::String(base.0)),
          );
        };
        let (next, conflicts) = match self.base.clone() {
          Some(base) => self.store.merge_keeping_conflicts(
            &base,
            &tip,
            &format!("Sync with {reference}"),
          )?,
          None => (tip, Vec::new()),
        };
        self.reset(Some(&next))?;
        if conflicts.is_empty() {
          return Ok(Value::String(next.0));
        }
        Ok(json!({
          "base": next.0,
          "conflicts": conflicts,
          "note": "Your work and the reference both changed these files in the same places. They now have conflict markers (<<<<<<< ours, =======, >>>>>>> theirs): edit them to keep what both sides need, remove the markers, and commit.",
        }))
      }
      ("git.sync", _) => Err(wrong(
        "the reference to sync with, such as \"refs/heads/main\"",
      )),
      _ => Err(SysError::unsupported(format!("the control {name:?}"))),
    }
  }
}

fn author(author: &Author) -> Value {
  json!({ "name": author.name, "email": author.email })
}

/// A git working tree, mounted in a sandbox. See [`GitStore`] for how its
/// versions work.
///
/// It answers these controls (`Request::Control`):
///
/// | Name | Read | Set |
/// | --- | --- | --- |
/// | `git.message` | the message for the next commit, or `null` | a string; cleared once a commit is published |
/// | `git.author` | `{ name, email }` for commits | `{ name, email }` |
/// | `git.base` | the commit the tree started from, or `null` | — |
/// | `git.land` | — | a reference such as `"refs/heads/main"`: merges the last committed version onto it with [`GitStore::land`] and returns the commit it now points to; `EINVAL` while the tree has no base |
/// | `git.commit` | — | a message, or `null`: commits the tree in place, without a sandbox commit, and returns the commit (the base, if nothing changed; an empty root commit for an empty tree with no base) |
/// | `git.sync` | — | a reference: merges its tip into the last committed version and checks the result out, returning it; files both sides changed in the same places keep conflict markers, and come back as `{ base, conflicts, note }`; `EBUSY` while there are uncommitted changes |
///
/// A tree with no base and nothing in it, such as a branch that doesn't
/// exist yet, has nothing to commit: [`Txn::stage`] returns `None`, so a
/// sandbox commit records no version for the mount and writes no git commit,
/// and `git.base` stays `null`. The first commit with a file in it is a root
/// commit. To give separate trees one shared root, commit the empty tree
/// explicitly with `git.commit` and land it.
pub struct Git {
  work: Mutex<Work>,
}

impl std::fmt::Debug for Git {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    let work = self.lock();
    formatter
      .debug_struct("Git")
      .field("store", &work.store)
      .field("base", &work.base)
      .finish_non_exhaustive()
  }
}

impl Git {
  pub(crate) fn new(store: GitStore) -> Self {
    let mut nodes = HashMap::new();
    nodes.insert(ROOT, Node::new(Kind::Directory, mode::DIR, Timestamp::ZERO));
    Self {
      work: Mutex::new(Work {
        store,
        nodes,
        next: ROOT + 1,
        base: None,
        base_time: Timestamp::ZERO,
        staged: None,
        writes: BTreeSet::new(),
        since: BTreeSet::new(),
        since_stage: None,
        opens: HashMap::new(),
        keep: HashMap::new(),
        last: Timestamp::ZERO,
        clock: None,
        message: None,
        author: Author::default(),
      }),
    }
  }

  /// The repository this tree belongs to.
  pub fn store(&self) -> GitStore {
    self.lock().store.clone()
  }

  pub(crate) fn reset(&self, version: Option<&Version>) -> SysResult<()> {
    self.lock().reset(version)
  }

  fn lock(&self) -> MutexGuard<'_, Work> {
    lock(&self.work)
  }

  fn with<T>(&self, operation: impl FnOnce(&mut Work) -> SysResult<T>) -> Op<T> {
    Op::Ready(operation(&mut self.lock()))
  }
}

impl FileSystem for Git {
  fn caps(&self) -> MountCaps {
    CAPS
  }

  /// Every call can read or write the object database on disk.
  fn blocking(&self) -> bool {
    true
  }

  fn set_clock(&self, clock: WallClock) {
    self.lock().clock = Some(clock);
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
    self.with(|work| {
      if let Some(existing) = work.child(dir, name)? {
        if exclusive {
          return Err(SysError::exists(name));
        }
        return Ok(existing);
      }
      let now = work.tick();
      let id = work.allocate(Node::new(kind, mode, now));
      work.attach(dir, name, id, now)?;
      Ok(id)
    })
  }

  fn symlink(&self, dir: NodeId, name: &str, target: &str) -> Op<NodeId> {
    self.with(|work| {
      if work.child(dir, name)?.is_some() {
        return Err(SysError::exists(name));
      }
      let now = work.tick();
      let mut node = Node::new(Kind::Symlink, mode::SYMLINK, now);
      node.contents = Contents::Written(target.as_bytes().to_vec());
      let id = work.allocate(node);
      work.attach(dir, name, id, now)?;
      Ok(id)
    })
  }

  fn readlink(&self, node: NodeId) -> Op<String> {
    self.with(|work| {
      if work.node(node)?.kind != Kind::Symlink {
        return Err(SysError::invalid("not a symbolic link"));
      }
      String::from_utf8(work.bytes(node)?.to_vec())
        .map_err(|_| SysError::invalid("the symlink's target isn't UTF-8"))
    })
  }

  fn link(&self, node: NodeId, dir: NodeId, name: &str) -> Op<()> {
    self.with(|work| {
      if work.node(node)?.kind == Kind::Directory {
        return Err(SysError::is_directory("hard links to directories"));
      }
      if work.child(dir, name)?.is_some() {
        return Err(SysError::exists(name));
      }
      let now = work.tick();
      work.attach(dir, name, node, now)?;
      let target = work.node_mut(node)?;
      target.nlink += 1;
      target.changed = now;
      Ok(())
    })
  }

  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    self.with(|work| {
      match work.node(node)?.kind {
        Kind::File => {}
        Kind::Directory => return Err(SysError::is_directory("read")),
        _ => return Err(SysError::invalid("not a regular file")),
      }
      let data = work.bytes(node)?;
      let start = usize::try_from(offset)
        .unwrap_or(usize::MAX)
        .min(data.len());
      let end = start.saturating_add(len as usize).min(data.len());
      Ok(data[start..end].to_vec())
    })
  }

  fn write(&self, node: NodeId, offset: u64, data: Vec<u8>) -> Op<u64> {
    self.with(|work| {
      let now = work.tick();
      if work.node(node)?.kind != Kind::File {
        return Err(SysError::is_directory("write"));
      }
      let range = span(offset, data.len() as u64)?;
      let bytes = work.written(node)?;
      if bytes.len() < range.end {
        bytes.resize(range.end, 0);
      }
      bytes[range].copy_from_slice(&data);
      let node = work.node_mut(node)?;
      node.modified = now;
      node.changed = now;
      Ok(data.len() as u64)
    })
  }

  fn append(&self, node: NodeId, data: Vec<u8>) -> Op<u64> {
    self.with(|work| {
      let now = work.tick();
      if work.node(node)?.kind != Kind::File {
        return Err(SysError::is_directory("append"));
      }
      let bytes = work.written(node)?;
      let start = bytes.len() as u64;
      span(start, data.len() as u64)?;
      bytes.extend_from_slice(&data);
      let node = work.node_mut(node)?;
      node.modified = now;
      node.changed = now;
      Ok(start)
    })
  }

  fn setattr(&self, node: NodeId, attr: Attr) -> Op<()> {
    self.with(|work| {
      let now = work.tick();
      if attr.size.is_some() && work.node(node)?.kind != Kind::File {
        return Err(SysError::is_directory("truncate"));
      }
      if let Some(size) = attr.size {
        work.written(node)?.resize(span(0, size)?.end, 0);
      }
      let target = work.node_mut(node)?;
      if let Some(mode) = attr.mode {
        target.mode = mode & mode::PERMS;
      }
      if attr.size.is_some() {
        target.modified = now;
      }
      if let Some(atime) = attr.atime {
        target.accessed = resolve(atime, now, target.accessed);
      }
      if let Some(mtime) = attr.mtime {
        target.modified = resolve(mtime, now, target.modified);
      }
      target.changed = now;
      Ok(())
    })
  }

  fn readdir(&self, dir: NodeId, cursor: Option<String>, limit: u32) -> Op<Page> {
    self.with(|work| {
      let entries: Vec<(String, NodeId)> = {
        let lower = cursor.map_or(Bound::Unbounded, Bound::Excluded);
        work
          .directory(dir)?
          .entries()
          .range::<String, _>((lower, Bound::Unbounded))
          .take(limit as usize + 1)
          .map(|(name, id)| (name.clone(), *id))
          .collect()
      };
      let mut page = Vec::with_capacity(entries.len());
      let mut next = None;
      for (name, id) in entries {
        if page.len() == limit as usize {
          next = page.last().map(|entry: &DirEntry| entry.name.clone());
          break;
        }
        page.push(DirEntry {
          name,
          kind: work.node(id)?.kind,
        });
      }
      Ok((page, next))
    })
  }

  fn rename(&self, from: (NodeId, &str), to: (NodeId, &str), mode: RenameMode) -> Op<()> {
    self.with(|work| work.rename(from, to, mode))
  }

  fn unlink(&self, dir: NodeId, name: &str, kind: RemoveKind) -> Op<()> {
    self.with(|work| {
      let id = work
        .child(dir, name)?
        .ok_or_else(|| SysError::not_found(name))?;
      let is_directory = work.node(id)?.kind == Kind::Directory;
      match (kind, is_directory) {
        (RemoveKind::File, true) => return Err(SysError::is_directory(name)),
        (RemoveKind::EmptyDir, false) => return Err(SysError::not_directory(name)),
        (RemoveKind::EmptyDir, true) if !work.directory(id)?.entries().is_empty() => {
          return Err(SysError::not_empty(name));
        }
        _ => {}
      }
      let now = work.tick();
      work.detach(dir, name, now)?;
      if kind == RemoveKind::Recursive && is_directory {
        work.remove_tree(id, now)?;
      }
      work.release(id, now)
    })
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
  }

  fn control_effect(
    &self,
    _node: NodeId,
    name: &str,
    value: Option<&Value>,
  ) -> SysResult<Effect> {
    match (name, value) {
      ("git.message" | "git.author" | "git.base", None) => Ok(Effect::Read {
        isolation: Isolation::Snapshot,
      }),
      ("git.message" | "git.author" | "git.base" | "git.commit" | "git.sync", _) => {
        Ok(Effect::Staged)
      }
      ("git.land", _) => Ok(Effect::Immediate { idempotent: false }),
      _ => Err(SysError::unsupported(format!("the control {name:?}"))),
    }
  }

  fn control(&self, _node: NodeId, name: &str, value: Option<Value>) -> Op<Value> {
    self.with(|work| work.control(name, value))
  }
}

impl Txn for Git {
  fn recovery_provider(&self) -> (String, u32) {
    ("pocket-git".to_owned(), 1)
  }

  fn base(&self) -> Option<Version> {
    self.lock().base.clone()
  }

  fn stage(&self) -> Op<Option<Staged>> {
    self.with(Work::stage)
  }

  /// Merges this tree's change (from `staged.base` to `staged.next`) into
  /// `onto`, the version another sandbox published first. Edits to different
  /// parts of a file both survive; overlapping ones fail with `ESTALE`.
  fn rebase(&self, staged: &Staged, onto: &Version) -> Op<Version> {
    let store = self.store();
    let rebased = (|| {
      let next = parse(&staged.next)?;
      let onto_id = parse(onto)?;
      let base_tree = match &staged.base {
        Some(base) => store.commit(parse(base)?)?.tree,
        None => store.empty_tree()?,
      };
      let ours = store.commit(next)?;
      let theirs = store.commit(onto_id)?;
      let merged = store.merge_trees(base_tree, theirs.tree, ours.tree)?;
      if merged == theirs.tree {
        return Ok(onto.clone());
      }
      let commit = store.write_commit(
        merged,
        &[onto_id, next],
        &ours.message,
        &ours.author,
        ours.time.max(theirs.time),
      )?;
      Ok(Version(commit.to_string()))
    })();
    Op::Ready(rebased)
  }

  fn adopt(&self, staged: &Staged, version: &Version) -> Op<()> {
    self.with(|work| work.adopt(staged, version))
  }

  fn checkout(&self, version: Option<&Version>) -> Op<()> {
    Op::Ready(self.reset(version))
  }

  fn restores(&self) -> bool {
    true
  }

  /// Loads `version`'s tree with `base` as its base, marking every path
  /// that differs between the two as written, so the next commit's parent
  /// is `base` and its tree is `version`'s plus any later writes. A swap-in
  /// uses it to bring back a draft's commit, which staging wrote to the
  /// repository: nothing here deletes objects, so it's still there.
  fn restore(&self, base: Option<&Version>, version: &Version) -> Op<()> {
    self.with(|work| work.restore(base, version))
  }
}
