//! A model test of rebasing one working tree's changes onto another's.
//!
//! Two working trees start from a common version and each make a random
//! sequence of changes. One commits; the other rebases onto it under each
//! conflict rule. The result is checked two ways: it must be a tree (every
//! directory reachable once, every link count right), and it must be what
//! an oracle gets by making the second tree's changes, one at a time and by
//! node identity, to a checkout of the head, as the rule says. The oracle
//! uses only the public filesystem calls.

use pocket_contracts::VmBytes;
use std::collections::{BTreeMap, HashMap};
use std::fmt::Write as _;
use std::sync::Arc;

use pocket_abi::{Conflicts, Errno, Kind, MountCaps, RemoveKind, RenameMode, SysResult};
use pocket_vfs::{Attr, FileSystem, Memory, MemoryObjects, MemoryStore, NodeId, Txn};

struct Rng(u64);

impl Rng {
  fn next(&mut self) -> u64 {
    let mut x = self.0;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    self.0 = x;
    x
  }

  fn below(&mut self, n: usize) -> usize {
    usize::try_from(self.next() % n as u64).expect("less than n")
  }

  fn pick<'a, T>(&mut self, items: &'a [T]) -> Option<&'a T> {
    (!items.is_empty()).then(|| &items[self.below(items.len())])
  }
}

const NAMES: [&str; 3] = ["a", "b", "c"];

#[derive(Debug, Clone)]
struct Entry {
  dir: NodeId,
  name: String,
  id: NodeId,
  kind: Kind,
}

/// Every entry reachable from the root, parents before children.
fn entries(fs: &Memory) -> Vec<Entry> {
  let mut found = Vec::new();
  let mut pending = vec![fs.root()];
  while let Some(dir) = pending.pop() {
    for (name, id, kind) in list(fs, dir).unwrap() {
      if kind == Kind::Directory {
        pending.push(id);
      }
      found.push(Entry {
        dir,
        name,
        id,
        kind,
      });
    }
  }
  found
}

fn list(fs: &Memory, dir: NodeId) -> SysResult<Vec<(String, NodeId, Kind)>> {
  let mut listed = Vec::new();
  let mut cursor = None;
  loop {
    let (page, next) = fs.readdir(dir, cursor, 64).wait()?;
    for entry in page {
      let id = fs.lookup(dir, &entry.name).wait()?;
      listed.push((entry.name, id, entry.kind));
    }
    match next {
      Some(next) => cursor = Some(next),
      None => return Ok(listed),
    }
  }
}

fn directories(fs: &Memory) -> Vec<NodeId> {
  std::iter::once(fs.root())
    .chain(
      entries(fs)
        .into_iter()
        .filter(|entry| entry.kind == Kind::Directory)
        .map(|entry| entry.id),
    )
    .collect()
}

/// Checks that `fs` is a tree: every directory is reached from the root
/// once, knows where it is, and counts its subdirectories, and every other
/// node's link count is the number of entries that name it.
fn check_tree(fs: &Memory) -> Result<(), String> {
  let mut links: HashMap<NodeId, u32> = HashMap::new();
  let mut subdirectories: HashMap<NodeId, u32> = HashMap::new();
  let mut pending = vec![fs.root()];
  let mut seen = vec![fs.root()];
  while let Some(dir) = pending.pop() {
    let listed = list(fs, dir).map_err(|error| format!("listing {dir}: {error}"))?;
    for (name, id, kind) in listed {
      let metadata = fs
        .getattr(id)
        .wait()
        .map_err(|error| format!("{name} in {dir} is {id}, which is gone: {error}"))?;
      if metadata.kind != kind {
        return Err(format!("{name} in {dir} lists the wrong kind"));
      }
      *links.entry(id).or_default() += 1;
      if kind == Kind::Directory {
        *subdirectories.entry(dir).or_default() += 1;
        if seen.contains(&id) {
          return Err(format!("directory {id} is linked from more than one place"));
        }
        seen.push(id);
        let parent = fs.parent(id).wait().map_err(|error| error.to_string())?;
        if parent != Some((dir, name.clone())) {
          return Err(format!(
            "directory {id} is {name} in {dir} but thinks it is at {parent:?}"
          ));
        }
        pending.push(id);
      }
    }
  }
  for (id, count) in &links {
    let metadata = fs.getattr(*id).wait().map_err(|error| error.to_string())?;
    if metadata.kind != Kind::Directory && metadata.nlink != *count {
      return Err(format!(
        "node {id} has {count} links but a link count of {}",
        metadata.nlink
      ));
    }
  }
  for dir in seen {
    let metadata = fs.getattr(dir).wait().map_err(|error| error.to_string())?;
    let expected = 2 + subdirectories.get(&dir).copied().unwrap_or(0);
    if metadata.nlink != expected {
      return Err(format!(
        "directory {dir} has {expected} links but a link count of {}",
        metadata.nlink
      ));
    }
  }
  Ok(())
}

#[derive(Debug, PartialEq, Eq)]
enum Shape {
  Directory {
    mode: u32,
  },
  File {
    mode: u32,
    contents: Vec<u8>,
    nlink: u32,
    first: String,
  },
  Symlink {
    target: String,
  },
}

/// The tree as paths, without node ids: hard links name the first path
/// that reaches the same node.
fn shape(fs: &Memory) -> BTreeMap<String, Shape> {
  let mut shapes = BTreeMap::new();
  let mut first: HashMap<NodeId, String> = HashMap::new();
  let mut pending = vec![(fs.root(), String::new())];
  while let Some((dir, path)) = pending.pop() {
    let mut listed = list(fs, dir).unwrap();
    listed.sort_by(|a, b| a.0.cmp(&b.0));
    for (name, id, kind) in listed {
      let path = format!("{path}/{name}");
      let metadata = fs.getattr(id).wait().unwrap();
      let shape = match kind {
        Kind::Directory => {
          pending.push((id, path.clone()));
          Shape::Directory {
            mode: metadata.mode,
          }
        }
        Kind::Symlink => Shape::Symlink {
          target: fs.readlink(id).wait().unwrap(),
        },
        _ => Shape::File {
          mode: metadata.mode,
          contents: fs.read(id, 0, 1 << 16).wait().unwrap(),
          nlink: metadata.nlink,
          first: first.entry(id).or_insert_with(|| path.clone()).clone(),
        },
      };
      shapes.insert(path, shape);
    }
  }
  shapes
}

/// What [`shape`] leaves out, for checking that a version loads exactly as
/// it was saved: every node's id, metadata and place.
fn exact(fs: &Memory) -> BTreeMap<NodeId, String> {
  let mut nodes = BTreeMap::new();
  let root = fs.getattr(fs.root()).wait().unwrap();
  nodes.insert(fs.root(), format!("{root:?}"));
  for entry in entries(fs) {
    let metadata = fs.getattr(entry.id).wait().unwrap();
    let contents = match entry.kind {
      Kind::File => format!("{:?}", fs.read(entry.id, 0, 1 << 16).wait().unwrap()),
      Kind::Symlink => fs.readlink(entry.id).wait().unwrap(),
      _ => String::new(),
    };
    let line = nodes.entry(entry.id).or_default();
    write!(
      line,
      "[{} {} {metadata:?} {contents}]",
      entry.dir, entry.name
    )
    .unwrap();
  }
  nodes
}

/// One change a working tree made, with the nodes it saw.
#[derive(Debug, Clone)]
enum Change {
  Create {
    dir: NodeId,
    name: String,
    id: NodeId,
    kind: Kind,
  },
  Write {
    node: NodeId,
    contents: Vec<u8>,
  },
  Chmod {
    node: NodeId,
    mode: u32,
  },
  Link {
    node: NodeId,
    dir: NodeId,
    name: String,
  },
  Unlink {
    dir: NodeId,
    name: String,
    node: NodeId,
    kind: RemoveKind,
  },
  Rename {
    from: NodeId,
    from_name: String,
    node: NodeId,
    to: NodeId,
    to_name: String,
    replaced: Option<NodeId>,
    mode: RenameMode,
  },
}

fn write(fs: &Memory, node: NodeId, contents: &[u8]) -> SysResult<()> {
  fs.setattr(
    node,
    Attr {
      size: Some(0),
      ..Attr::default()
    },
  )
  .wait()?;
  fs.write(node, 0, VmBytes::unbudgeted(contents.to_vec()))
    .wait()?;
  Ok(())
}

/// Makes one random change to `fs`, and returns it if it was made.
fn change(fs: &Memory, rng: &mut Rng) -> Option<Change> {
  let entries = entries(fs);
  let dirs = directories(fs);
  let files: Vec<&Entry> = entries.iter().filter(|e| e.kind == Kind::File).collect();
  let name = NAMES[rng.below(NAMES.len())].to_owned();
  let dir = *rng.pick(&dirs)?;
  match rng.below(10) {
    0 | 1 => {
      let kind = [Kind::File, Kind::Directory][rng.below(2)];
      let mode = if kind == Kind::File { 0o644 } else { 0o755 };
      let id = fs.create(dir, &name, kind, mode, true).wait().ok()?;
      Some(Change::Create {
        dir,
        name,
        id,
        kind,
      })
    }
    2 => {
      let id = fs.symlink(dir, &name, "target").wait().ok()?;
      Some(Change::Create {
        dir,
        name,
        id,
        kind: Kind::Symlink,
      })
    }
    3 | 4 => {
      let file = rng.pick(&files)?;
      let contents = format!("{}", rng.next() % 1000).into_bytes();
      write(fs, file.id, &contents).ok()?;
      Some(Change::Write {
        node: file.id,
        contents,
      })
    }
    5 => {
      let entry = rng.pick(&entries)?;
      let mode = [0o600, 0o640, 0o700, 0o755][rng.below(4)];
      fs.setattr(
        entry.id,
        Attr {
          mode: Some(mode),
          ..Attr::default()
        },
      )
      .wait()
      .ok()?;
      Some(Change::Chmod {
        node: entry.id,
        mode,
      })
    }
    6 => {
      let file = rng.pick(&files)?;
      fs.link(file.id, dir, &name).wait().ok()?;
      Some(Change::Link {
        node: file.id,
        dir,
        name,
      })
    }
    7 => {
      let entry = rng.pick(&entries)?;
      let kind = match entry.kind {
        Kind::Directory => [RemoveKind::EmptyDir, RemoveKind::Recursive][rng.below(2)],
        _ => RemoveKind::File,
      };
      fs.unlink(entry.dir, &entry.name, kind).wait().ok()?;
      Some(Change::Unlink {
        dir: entry.dir,
        name: entry.name.clone(),
        node: entry.id,
        kind,
      })
    }
    _ => {
      let entry = rng.pick(&entries)?;
      let mode = [
        RenameMode::Replace,
        RenameMode::NoReplace,
        RenameMode::Exchange,
      ][rng.below(3)];
      let replaced = fs.lookup(dir, &name).wait().ok();
      if replaced == Some(entry.id) {
        // Renaming a node onto itself changes nothing.
        return None;
      }
      fs.rename((entry.dir, &entry.name), (dir, &name), mode)
        .wait()
        .ok()?;
      Some(Change::Rename {
        from: entry.dir,
        from_name: entry.name.clone(),
        node: entry.id,
        to: dir,
        to_name: name,
        replaced,
        mode,
      })
    }
  }
}

/// How an oracle applies a change whose preconditions don't hold on the
/// head.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Oracle {
  /// Every change must find what it saw, or the rebase refuses.
  Strict,
  /// The changes win: see the table in the `memory` module.
  WritesWin,
}

/// Where each directory of the base was, to put back one the head removed.
type Places = HashMap<NodeId, (NodeId, String, u32)>;

struct Applying<'a> {
  fs: &'a Memory,
  rule: Oracle,
  places: &'a Places,
  /// Our ids to the oracle's, for the nodes it made itself.
  ids: HashMap<NodeId, NodeId>,
}

type Refused = String;

fn refuse<T>(why: impl Into<String>) -> Result<T, Refused> {
  Err(why.into())
}

impl Applying<'_> {
  fn id(&self, id: NodeId) -> NodeId {
    self.ids.get(&id).copied().unwrap_or(id)
  }

  fn exists(&self, id: NodeId) -> bool {
    self.fs.getattr(self.id(id)).wait().is_ok()
  }

  fn at(&self, dir: NodeId, name: &str) -> Option<NodeId> {
    self.fs.lookup(self.id(dir), name).wait().ok()
  }

  fn kind(&self, id: NodeId) -> Kind {
    self.fs.getattr(self.id(id)).wait().unwrap().kind
  }

  /// Puts back directory `id` from the base if the head removed it.
  fn revive(&mut self, id: NodeId) -> Result<(), Refused> {
    if self.exists(id) {
      return if self.kind(id) == Kind::Directory {
        Ok(())
      } else {
        refuse("not a directory")
      };
    }
    if self.rule == Oracle::Strict {
      return refuse(format!("directory {id} is gone"));
    }
    let Some((parent, name, mode)) = self.places.get(&id).cloned() else {
      return refuse(format!("directory {id} isn't in the base"));
    };
    self.revive(parent)?;
    if self.at(parent, &name).is_some() {
      return refuse(format!("{name} in {parent} was replaced"));
    }
    let revived = self
      .fs
      .create(self.id(parent), &name, Kind::Directory, mode, true)
      .wait()
      .map_err(|error| error.to_string())?;
    self.ids.insert(id, revived);
    Ok(())
  }

  /// Clears `name` in `dir` for a node of kind `kind`, if the head put
  /// something else there.
  fn room(&mut self, dir: NodeId, name: &str, kind: Kind) -> Result<(), Refused> {
    let Some(other) = self.at(dir, name) else {
      return Ok(());
    };
    if self.rule == Oracle::Strict
      || kind == Kind::Directory
      || self.fs.getattr(other).wait().unwrap().kind == Kind::Directory
    {
      return refuse(format!("{name} in {dir} is taken"));
    }
    self
      .fs
      .unlink(self.id(dir), name, RemoveKind::File)
      .wait()
      .map_err(|error| error.to_string())
  }

  fn apply(&mut self, change: &Change) -> Result<(), Refused> {
    let fs = self.fs;
    let failed = |error: pocket_abi::SysError| error.to_string();
    match change {
      Change::Create {
        dir,
        name,
        id,
        kind,
      } => {
        self.revive(*dir)?;
        self.room(*dir, name, *kind)?;
        let made = match kind {
          Kind::Symlink => fs.symlink(self.id(*dir), name, "target").wait(),
          Kind::Directory => fs.create(self.id(*dir), name, *kind, 0o755, true).wait(),
          _ => fs.create(self.id(*dir), name, *kind, 0o644, true).wait(),
        }
        .map_err(failed)?;
        self.ids.insert(*id, made);
      }
      Change::Write { node, contents } => {
        if !self.exists(*node) {
          return self.skip(*node);
        }
        write(fs, self.id(*node), contents).map_err(failed)?;
      }
      Change::Chmod { node, mode } => {
        if !self.exists(*node) {
          return self.skip(*node);
        }
        fs.setattr(
          self.id(*node),
          Attr {
            mode: Some(*mode),
            ..Attr::default()
          },
        )
        .wait()
        .map_err(failed)?;
      }
      Change::Link { node, dir, name } => {
        if !self.exists(*node) {
          return self.skip(*node);
        }
        if self.rule == Oracle::WritesWin && self.at(*dir, name) == Some(self.id(*node)) {
          return Ok(());
        }
        self.revive(*dir)?;
        self.room(*dir, name, Kind::File)?;
        fs.link(self.id(*node), self.id(*dir), name)
          .wait()
          .map_err(failed)?;
      }
      Change::Unlink {
        dir,
        name,
        node,
        kind,
      } => {
        if self.at(*dir, name) != Some(self.id(*node)) {
          return if self.rule == Oracle::Strict {
            refuse(format!("{name} in {dir} changed"))
          } else {
            Ok(())
          };
        }
        fs.unlink(self.id(*dir), name, *kind)
          .wait()
          .map_err(failed)?;
      }
      Change::Rename { .. } => self.rename(change)?,
    }
    Ok(())
  }

  fn rename(&mut self, change: &Change) -> Result<(), Refused> {
    let Change::Rename {
      from,
      from_name,
      node,
      to,
      to_name,
      replaced,
      mode,
    } = change
    else {
      unreachable!("only renames are renamed");
    };
    let fs = self.fs;
    let failed = |error: pocket_abi::SysError| error.to_string();
    if !self.exists(*node) {
      if self.rule == Oracle::Strict || *mode == RenameMode::Exchange {
        return refuse(format!("{node} is gone"));
      }
      let Some((_, _, dir_mode)) = self.places.get(node).cloned() else {
        return Ok(());
      };
      self.revive(*to)?;
      if *mode == RenameMode::NoReplace && self.at(*to, to_name).is_some() {
        return refuse("taken");
      }
      self.room(*to, to_name, Kind::Directory)?;
      let made = fs
        .create(self.id(*to), to_name, Kind::Directory, dir_mode, true)
        .wait()
        .map_err(failed)?;
      self.ids.insert(*node, made);
      return Ok(());
    }
    if self.rule == Oracle::WritesWin
      && self.at(*to, to_name) == Some(self.id(*node))
      && self.at(*from, from_name) != Some(self.id(*node))
    {
      // The head made the same move.
      return Ok(());
    }
    if self.at(*from, from_name) != Some(self.id(*node)) {
      return refuse(format!("{from_name} in {from} moved"));
    }
    self.revive(*to)?;
    let current = self.at(*to, to_name);
    let replaced = replaced.map(|id| self.id(id));
    let mut mode = *mode;
    if current != replaced {
      if self.rule == Oracle::Strict || mode == RenameMode::Exchange {
        return refuse(format!("{to_name} in {to} changed"));
      }
      if let Some(current) = current
        && (mode == RenameMode::NoReplace
          || self.kind(*node) == Kind::Directory
          || fs.getattr(current).wait().unwrap().kind == Kind::Directory)
      {
        return refuse(format!("{to_name} in {to} is taken"));
      }
      mode = RenameMode::Replace;
    }
    fs.rename((self.id(*from), from_name), (self.id(*to), to_name), mode)
      .wait()
      .map_err(failed)?;
    Ok(())
  }

  fn skip(&self, node: NodeId) -> Result<(), Refused> {
    if self.rule == Oracle::Strict {
      refuse(format!("{node} is gone"))
    } else {
      Ok(())
    }
  }
}

const RULES: [Conflicts; 6] = [
  Conflicts::FirstCommitWins,
  Conflicts::ValidateReads,
  Conflicts::Merge,
  Conflicts::LastWriterWins,
  Conflicts::Leases,
  Conflicts::Private,
];

enum Failure {
  /// The rebase made something that isn't a tree.
  NotATree(String),
  /// The rebase refused, but the oracle made the changes.
  Refused(String),
  /// The rebase made the changes where the oracle refused them.
  Accepted(String),
  /// The rebase and the oracle disagree on the result.
  Differs,
  /// A version loads differently from how it was saved.
  Reloaded,
}

impl std::fmt::Debug for Failure {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    match self {
      Self::NotATree(why) => write!(formatter, "NotATree({why})"),
      Self::Refused(why) => write!(formatter, "Refused({why})"),
      Self::Accepted(why) => write!(formatter, "Accepted({why})"),
      Self::Differs => formatter.write_str("Differs"),
      Self::Reloaded => formatter.write_str("Reloaded"),
    }
  }
}

/// One run: a base, two sides' changes, and the second rebased onto the
/// first under `conflicts`.
fn run(seed: u64, conflicts: Conflicts) -> Result<(), Failure> {
  let mut rng = Rng(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
  let objects = Arc::new(MemoryObjects::default());
  let caps = MountCaps {
    conflicts,
    ..MountCaps::VERSIONED
  };
  let store = MemoryStore::durable(caps, objects.clone());
  let seed_tree = store.open();
  for _ in 0..rng.below(10) + 4 {
    change(&seed_tree, &mut rng);
  }
  let base = seed_tree.stage().wait().unwrap().unwrap().next;
  let checked = store.checkout(Some(&base)).unwrap();
  let mut places = Places::new();
  for entry in entries(&checked) {
    if entry.kind == Kind::Directory {
      let mode = checked.getattr(entry.id).wait().unwrap().mode;
      places.insert(entry.id, (entry.dir, entry.name, mode));
    }
  }

  let theirs = store.checkout(Some(&base)).unwrap();
  let ours = store.checkout(Some(&base)).unwrap();
  for _ in 0..=rng.below(6) {
    change(&theirs, &mut rng);
  }
  let mut changes = Vec::new();
  for _ in 0..=rng.below(6) {
    changes.extend(change(&ours, &mut rng));
  }
  let head = theirs.stage().wait().unwrap().unwrap().next;
  let staged = ours.stage().wait().unwrap().unwrap();

  let oracle = store.checkout(Some(&head)).unwrap();
  let rule = match conflicts {
    Conflicts::ValidateReads | Conflicts::Merge | Conflicts::FirstCommitWins => {
      Oracle::Strict
    }
    _ => Oracle::WritesWin,
  };
  let mut applying = Applying {
    fs: &oracle,
    rule,
    places: &places,
    ids: HashMap::new(),
  };
  let mut expected = changes.iter().try_for_each(|change| applying.apply(change));
  if rule == Oracle::WritesWin && expected.is_ok() {
    // A commit's attributes land after its namespace changes, so a
    // directory it put back has the mode it gave it.
    expected = changes
      .iter()
      .filter(|change| matches!(change, Change::Write { .. } | Change::Chmod { .. }))
      .try_for_each(|change| applying.apply(change));
  }

  if head == base {
    // Nothing to rebase onto: a commit takes the staged version as it is.
    return Ok(());
  }
  let rebased = ours.rebase(&staged, &head).wait();
  let version = match (rebased, expected, conflicts) {
    (Err(error), _, _) if error.errno != Errno::Estale => {
      return Err(Failure::NotATree(format!("the rebase failed: {error}")));
    }
    (Ok(_), _, Conflicts::FirstCommitWins) => {
      return Err(Failure::Accepted("under FirstCommitWins".to_owned()));
    }
    // Reads are checked too, so under the rules that check them the rebase
    // may refuse what the oracle made.
    (Err(_), _, Conflicts::FirstCommitWins)
    | (Err(_), Err(_), _)
    | (Err(_), Ok(()), Conflicts::ValidateReads | Conflicts::Merge) => return Ok(()),
    (Err(error), Ok(()), _) => return Err(Failure::Refused(error.to_string())),
    (Ok(version), Err(why), _) => {
      let merged = store.checkout(Some(&version)).unwrap();
      check_tree(&merged).map_err(Failure::NotATree)?;
      return Err(Failure::Accepted(why));
    }
    (Ok(version), Ok(()), _) => version,
  };
  let merged = store.checkout(Some(&version)).unwrap();
  check_tree(&merged).map_err(Failure::NotATree)?;
  if shape(&merged) != shape(&oracle) {
    return Err(Failure::Differs);
  }

  // Every version loads, in a store that never saw it, as it was saved.
  let fresh = MemoryStore::durable(caps, objects);
  for version in [&base, &head, &staged.next, &version] {
    let saved = store.checkout(Some(version)).unwrap();
    let loaded = fresh.checkout(Some(version)).unwrap();
    if exact(&saved) != exact(&loaded) {
      return Err(Failure::Reloaded);
    }
  }
  Ok(())
}

#[test]
fn rebases_agree_with_making_the_changes_on_the_head() {
  let runs: u64 = std::env::var("MEMORY_MODEL_RUNS")
    .ok()
    .and_then(|runs| runs.parse().ok())
    .unwrap_or(400);
  let mut failures = Vec::new();
  let mut kinds: BTreeMap<String, usize> = BTreeMap::new();
  for seed in 0..runs {
    for conflicts in RULES {
      if let Err(failure) = run(seed, conflicts) {
        let kind = format!("{failure:?}");
        let kind = kind.split('(').next().unwrap_or_default().to_owned();
        *kinds.entry(kind).or_default() += 1;
        failures.push(format!("seed {seed}, {conflicts:?}: {failure:?}"));
      }
    }
  }
  assert!(
    failures.is_empty(),
    "{} failures ({kinds:?}), first: {:#?}",
    failures.len(),
    &failures[..failures.len().min(12)]
  );
}

/// Commits a run of random changes, each on the last, and checks that
/// every version loads in a store that never saw it as it was saved,
/// however far it is from the last full copy of its tree.
#[test]
fn a_long_history_loads_every_version_exactly() {
  let mut rng = Rng(0x5eed);
  let objects = Arc::new(MemoryObjects::default());
  let store = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).with_cache(2);
  let fs = store.open();
  let mut versions = Vec::new();
  for _ in 0..80 {
    for _ in 0..=rng.below(4) {
      change(&fs, &mut rng);
    }
    let staged = fs.stage().wait().unwrap().unwrap();
    fs.adopt(&staged, &staged.next).wait().unwrap();
    versions.push((staged.next, exact(&fs)));
  }
  let fresh = MemoryStore::durable(MountCaps::VERSIONED, objects).with_cache(2);
  for (index, (version, saved)) in versions.iter().enumerate().rev() {
    let loaded = fresh.checkout(Some(version)).unwrap();
    assert_eq!(&exact(&loaded), saved, "version {index}");
    check_tree(&loaded).unwrap();
  }
}
