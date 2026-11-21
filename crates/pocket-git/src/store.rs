//! The repository side of a git mount: one bare repository on the host, read
//! and written through gitoxide. Everything here is plain git objects and
//! refs, so `git log`, `git show` and any other git tool see what a sandbox
//! commits.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use gix::ObjectId;
use gix::bstr::{BStr, ByteSlice};
use gix::objs::tree::{Entry, EntryKind, EntryMode};
use gix::refs::Target;
use gix::refs::transaction::PreviousValue;
use pocket_abi::{Errno, SysError, SysResult, Timestamp};
use pocket_vfs::Version;

use crate::Git;

/// How many times [`GitStore::land`] retries when the reference moves under
/// it before giving up.
const LAND_ATTEMPTS: usize = 8;

pub(crate) fn git_error(error: impl std::fmt::Display) -> SysError {
  SysError::io(format!("git: {error}"))
}

/// Who a commit is by, as git records it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Author {
  pub name: String,
  pub email: String,
}

impl Default for Author {
  fn default() -> Self {
    Self {
      name: "Pocket".to_owned(),
      email: "pocket@localhost".to_owned(),
    }
  }
}

/// A file, directory, symlink or submodule in a git tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Item {
  File {
    executable: bool,
  },
  Directory,
  Symlink,
  /// A gitlink: another repository's commit, kept as it is.
  Submodule,
}

impl Item {
  fn of(mode: EntryMode) -> Self {
    match mode.kind() {
      EntryKind::Tree => Self::Directory,
      EntryKind::Blob => Self::File { executable: false },
      EntryKind::BlobExecutable => Self::File { executable: true },
      EntryKind::Link => Self::Symlink,
      EntryKind::Commit => Self::Submodule,
    }
  }

  fn kind(self) -> EntryKind {
    match self {
      Self::File { executable: false } => EntryKind::Blob,
      Self::File { executable: true } => EntryKind::BlobExecutable,
      Self::Directory => EntryKind::Tree,
      Self::Symlink => EntryKind::Link,
      Self::Submodule => EntryKind::Commit,
    }
  }
}

/// One entry of a git tree, read or about to be written.
#[derive(Debug, Clone)]
pub(crate) struct TreeEntry {
  pub(crate) name: String,
  pub(crate) item: Item,
  pub(crate) id: ObjectId,
}

/// A file that differs between two versions: `before` is `None` if it was
/// added, `after` is `None` if it was deleted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Change {
  pub path: String,
  pub before: Option<Vec<u8>>,
  pub after: Option<Vec<u8>>,
}

/// What a commit records besides its tree and parents.
#[derive(Debug, Clone)]
pub(crate) struct CommitInfo {
  pub(crate) tree: ObjectId,
  pub(crate) time: Timestamp,
  pub(crate) message: String,
  pub(crate) author: Author,
}

struct Shared {
  repository: gix::ThreadSafeRepository,
  reads: AtomicU64,
}

/// A bare git repository that sandboxes mount as versioned filesystems.
///
/// A version is a commit id. [`GitStore::checkout`] gives a working tree that
/// loads trees and blobs only when a path is touched; committing it writes
/// blobs, trees and a commit; and two sandboxes' commits combine with git's
/// three-way merge, so edits to different lines of one file both survive.
/// [`GitStore::land`] merges a version onto a branch, the way an agent lands
/// its work on a shared trunk.
///
/// Cloning gives another handle on the same repository.
#[derive(Clone)]
pub struct GitStore {
  shared: Arc<Shared>,
}

impl std::fmt::Debug for GitStore {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter
      .debug_struct("GitStore")
      .field("path", &self.shared.repository.path())
      .finish_non_exhaustive()
  }
}

impl GitStore {
  /// Creates a bare repository at `path`, which must not hold one already.
  pub fn init(path: impl AsRef<Path>) -> SysResult<Self> {
    gix::init_bare(path.as_ref()).map_err(git_error)?;
    Self::open(path)
  }

  /// Opens the repository at `path`, bare or not.
  ///
  /// It's opened isolated from the host's own git configuration, so what a
  /// sandbox's commits look like doesn't depend on who runs the host. The
  /// identity that moves references (in their reflogs) is Pocket's; each
  /// commit's author is set separately, through the `git.author` control.
  pub fn open(path: impl AsRef<Path>) -> SysResult<Self> {
    let identity = Author::default();
    let options = gix::open::Options::isolated().config_overrides([
      format!("user.name={}", identity.name),
      format!("user.email={}", identity.email),
    ]);
    let repository =
      gix::ThreadSafeRepository::open_opts(path.as_ref(), options).map_err(git_error)?;
    Ok(Self::wrap(repository))
  }

  fn wrap(repository: gix::ThreadSafeRepository) -> Self {
    Self {
      shared: Arc::new(Shared {
        repository,
        reads: AtomicU64::new(0),
      }),
    }
  }

  fn repository(&self) -> gix::Repository {
    self.shared.repository.to_thread_local()
  }

  /// A working tree with nothing in it and no base version.
  pub fn open_empty(&self) -> Git {
    Git::new(self.clone())
  }

  /// A working tree at `version`, or empty for `None`.
  pub fn checkout(&self, version: Option<&Version>) -> SysResult<Git> {
    let git = Git::new(self.clone());
    git.reset(version)?;
    Ok(git)
  }

  /// A working tree at the commit `reference` (such as `refs/heads/main`)
  /// points to, or empty if it doesn't exist yet.
  pub fn branch(&self, reference: &str) -> SysResult<Git> {
    self.checkout(self.reference(reference)?.as_ref())
  }

  /// The commit `reference` points to, if it exists.
  pub fn reference(&self, reference: &str) -> SysResult<Option<Version>> {
    Ok(self.target(reference)?.map(|id| Version(id.to_string())))
  }

  /// How many trees and blobs have been read from the object database: how
  /// lazily a working tree is loading, for tests and metrics.
  pub fn objects_read(&self) -> u64 {
    self.shared.reads.load(Ordering::Relaxed)
  }

  /// Combines `theirs` into `ours` without moving any reference: `ours` if
  /// it already contains `theirs`, `theirs` if it contains `ours` (a
  /// fast-forward), and otherwise a merge commit whose parents are `ours` and
  /// `theirs`, with `summary` as its first line and `theirs`'s message below.
  /// Overlapping edits fail with `ESTALE`, naming the paths.
  pub fn merge(
    &self,
    ours: &Version,
    theirs: &Version,
    summary: &str,
  ) -> SysResult<Version> {
    let merged = self.combine(parse(ours)?, parse(theirs)?, summary)?;
    Ok(Version(merged.to_string()))
  }

  /// Like [`merge`](Self::merge), but overlapping edits don't fail: the merge
  /// commit keeps them as conflict markers in the files, and their paths are
  /// returned, for whoever checks it out to resolve.
  pub fn merge_keeping_conflicts(
    &self,
    ours: &Version,
    theirs: &Version,
    summary: &str,
  ) -> SysResult<(Version, Vec<String>)> {
    let (ours, theirs) = (parse(ours)?, parse(theirs)?);
    if ours == theirs || self.contains(ours, theirs)? {
      return Ok((Version(ours.to_string()), Vec::new()));
    }
    if self.contains(theirs, ours)? {
      return Ok((Version(theirs.to_string()), Vec::new()));
    }
    let repository = self.repository();
    let base = repository
      .merge_base(ours, theirs)
      .map_err(git_error)?
      .map(gix::Id::detach);
    let base_tree = match base {
      Some(base) => self.commit(base)?.tree,
      None => self.empty_tree()?,
    };
    let ours_info = self.commit(ours)?;
    let theirs_info = self.commit(theirs)?;
    let (tree, conflicts) =
      self.merge_trees_keeping_conflicts(base_tree, ours_info.tree, theirs_info.tree)?;
    let mut message = format!("{summary}\n\n{}", theirs_info.message);
    if !conflicts.is_empty() {
      let _ = write!(
        message,
        "\n\nConflicts left to resolve: {}",
        conflicts.join(", ")
      );
    }
    let commit = self.write_commit(
      tree,
      &[ours, theirs],
      &message,
      &theirs_info.author,
      theirs_info.time.max(ours_info.time),
    )?;
    Ok((Version(commit.to_string()), conflicts))
  }

  fn combine(
    &self,
    ours: ObjectId,
    theirs: ObjectId,
    summary: &str,
  ) -> SysResult<ObjectId> {
    if ours == theirs || self.contains(ours, theirs)? {
      Ok(ours)
    } else if self.contains(theirs, ours)? {
      Ok(theirs)
    } else {
      self.merge_commits(ours, theirs, summary)
    }
  }

  /// The best common ancestor of `one` and `two`, if their histories meet.
  pub fn merge_base(&self, one: &Version, two: &Version) -> SysResult<Option<Version>> {
    let repository = self.repository();
    let base = repository
      .merge_base(parse(one)?, parse(two)?)
      .map_err(git_error)?;
    Ok(base.map(|base| Version(base.detach().to_string())))
  }

  /// The commits `version` was made on top of, first parent first.
  pub fn parents(&self, version: &Version) -> SysResult<Vec<Version>> {
    let repository = self.repository();
    let commit = repository.find_commit(parse(version)?).map_err(git_error)?;
    Ok(
      commit
        .parent_ids()
        .map(|id| Version(id.detach().to_string()))
        .collect(),
    )
  }

  /// The file at `path` (such as `src/main.js`) in `version`, or `None` if
  /// there's no file there. A symlink reads as its target.
  pub fn read(&self, version: &Version, path: &str) -> SysResult<Option<Vec<u8>>> {
    let mut tree = self.commit(parse(version)?)?.tree;
    let mut names = path.split('/').filter(|name| !name.is_empty()).peekable();
    while let Some(name) = names.next() {
      let Some(entry) = self
        .tree(tree)?
        .into_iter()
        .find(|entry| entry.name == name)
      else {
        return Ok(None);
      };
      match (entry.item, names.peek().is_some()) {
        (Item::Directory, true) => tree = entry.id,
        (Item::File { .. } | Item::Symlink, false) => {
          return self.blob(entry.id).map(Some);
        }
        _ => return Ok(None),
      }
    }
    Ok(None)
  }

  /// Every file that differs between `from` (or an empty tree) and `to`, in
  /// path order, with its contents on each side. Subtrees with the same id on
  /// both sides are skipped without being read.
  pub fn changes(&self, from: Option<&Version>, to: &Version) -> SysResult<Vec<Change>> {
    let before = match from {
      Some(from) => Some(self.commit(parse(from)?)?.tree),
      None => None,
    };
    let after = self.commit(parse(to)?)?.tree;
    let mut changes = Vec::new();
    self.compare("", before, Some(after), &mut changes)?;
    Ok(changes)
  }

  fn compare(
    &self,
    prefix: &str,
    before: Option<ObjectId>,
    after: Option<ObjectId>,
    changes: &mut Vec<Change>,
  ) -> SysResult<()> {
    if before == after {
      return Ok(());
    }
    let entries = |tree: Option<ObjectId>| -> SysResult<BTreeMap<String, TreeEntry>> {
      Ok(match tree {
        Some(tree) => self
          .tree(tree)?
          .into_iter()
          .map(|entry| (entry.name.clone(), entry))
          .collect(),
        None => BTreeMap::new(),
      })
    };
    let (old, new) = (entries(before)?, entries(after)?);
    let names: BTreeSet<&String> = old.keys().chain(new.keys()).collect();
    for name in names {
      let path = format!("{prefix}{name}");
      let (left, right) = (old.get(name), new.get(name));
      if left.map(|entry| (entry.item, entry.id))
        == right.map(|entry| (entry.item, entry.id))
      {
        continue;
      }
      let subtree = |entry: Option<&TreeEntry>| {
        entry
          .filter(|entry| entry.item == Item::Directory)
          .map(|entry| entry.id)
      };
      let file = |entry: Option<&TreeEntry>| -> SysResult<Option<Vec<u8>>> {
        match entry {
          Some(entry) if matches!(entry.item, Item::File { .. } | Item::Symlink) => {
            self.blob(entry.id).map(Some)
          }
          _ => Ok(None),
        }
      };
      self.compare(&format!("{path}/"), subtree(left), subtree(right), changes)?;
      let (before, after) = (file(left)?, file(right)?);
      if before.is_some() || after.is_some() {
        changes.push(Change {
          path,
          before,
          after,
        });
      }
    }
    Ok(())
  }

  /// Merges `version` onto `reference` and moves the reference to the result,
  /// returning the commit it now points to.
  ///
  /// - If the reference doesn't exist, it's created at `version`.
  /// - If it already contains `version`, nothing changes.
  /// - If `version` contains it, it fast-forwards.
  /// - Otherwise the two are combined with a three-way merge into a merge
  ///   commit whose parents are the reference's commit and `version`.
  ///
  /// The reference is only moved if it still points where it did when the
  /// merge began, so concurrent landings never lose each other's work: a
  /// landing that loses the race merges again. Overlapping edits fail with
  /// `ESTALE`, naming the conflicting paths.
  pub fn land(&self, version: &Version, reference: &str) -> SysResult<Version> {
    let landing = parse(version)?;
    for _ in 0..LAND_ATTEMPTS {
      let current = self.target(reference)?;
      let (next, previous) = match current {
        None => (landing, PreviousValue::MustNotExist),
        Some(current) => {
          let summary = format!("Land {} onto {reference}", short(landing));
          let next = self.combine(current, landing, &summary)?;
          if next == current {
            return Ok(Version(current.to_string()));
          }
          (
            next,
            PreviousValue::MustExistAndMatch(Target::Object(current)),
          )
        }
      };
      let repository = self.repository();
      let moved = repository
        .reference(reference, next, previous, format!("pocket: land {landing}"))
        .map(drop);
      match moved {
        Ok(()) => return Ok(Version(next.to_string())),
        Err(error) if self.target(reference)? == current => {
          return Err(git_error(error));
        }
        Err(_) => {}
      }
    }
    Err(SysError::new(
      Errno::Estale,
      format!("{reference} kept moving for {LAND_ATTEMPTS} attempts"),
    ))
  }

  /// A merge commit of `theirs` into `ours`, or `ESTALE` naming the
  /// conflicting paths.
  fn merge_commits(
    &self,
    ours: ObjectId,
    theirs: ObjectId,
    summary: &str,
  ) -> SysResult<ObjectId> {
    let repository = self.repository();
    let base = repository
      .merge_base(ours, theirs)
      .map_err(git_error)?
      .map(gix::Id::detach);
    let base_tree = match base {
      Some(base) => self.commit(base)?.tree,
      None => self.empty_tree()?,
    };
    let ours_info = self.commit(ours)?;
    let theirs_info = self.commit(theirs)?;
    let tree = self.merge_trees(base_tree, ours_info.tree, theirs_info.tree)?;
    self.write_commit(
      tree,
      &[ours, theirs],
      &format!("{summary}\n\n{}", theirs_info.message),
      &theirs_info.author,
      theirs_info.time.max(ours_info.time),
    )
  }

  fn target(&self, reference: &str) -> SysResult<Option<ObjectId>> {
    let repository = self.repository();
    let Some(mut found) = repository
      .try_find_reference(reference)
      .map_err(git_error)?
    else {
      return Ok(None);
    };
    Ok(Some(found.peel_to_id().map_err(git_error)?.detach()))
  }

  /// Whether `descendant`'s history includes `ancestor`.
  fn contains(&self, descendant: ObjectId, ancestor: ObjectId) -> SysResult<bool> {
    let repository = self.repository();
    let base = repository
      .merge_base(descendant, ancestor)
      .map_err(git_error)?
      .map(gix::Id::detach);
    Ok(base == Some(ancestor))
  }

  pub(crate) fn commit(&self, id: ObjectId) -> SysResult<CommitInfo> {
    let repository = self.repository();
    let commit = repository.find_commit(id).map_err(git_error)?;
    let tree = commit.tree_id().map_err(git_error)?.detach();
    let decoded = commit.decode().map_err(git_error)?;
    let author = decoded.author().map_err(git_error)?;
    let seconds = decoded.committer().map_err(git_error)?.seconds();
    Ok(CommitInfo {
      tree,
      time: Timestamp {
        seconds: u64::try_from(seconds).unwrap_or_default(),
        nanos: 0,
      },
      message: decoded.message.to_str_lossy().into_owned(),
      author: Author {
        name: author.name.to_str_lossy().into_owned(),
        email: author.email.to_str_lossy().into_owned(),
      },
    })
  }

  pub(crate) fn tree(&self, id: ObjectId) -> SysResult<Vec<TreeEntry>> {
    self.shared.reads.fetch_add(1, Ordering::Relaxed);
    let repository = self.repository();
    let tree = repository.find_tree(id).map_err(git_error)?;
    let decoded = tree.decode().map_err(git_error)?;
    decoded
      .entries
      .iter()
      .map(|entry| {
        let name = entry.filename.to_str().map_err(|_| {
          SysError::new(
            Errno::Einval,
            format!(
              "tree {id} has a name that isn't UTF-8: {:?}",
              entry.filename
            ),
          )
        })?;
        Ok(TreeEntry {
          name: name.to_owned(),
          item: Item::of(entry.mode),
          id: entry.oid.to_owned(),
        })
      })
      .collect()
  }

  pub(crate) fn blob(&self, id: ObjectId) -> SysResult<Vec<u8>> {
    self.shared.reads.fetch_add(1, Ordering::Relaxed);
    let repository = self.repository();
    let mut blob = repository.find_blob(id).map_err(git_error)?;
    Ok(blob.take_data())
  }

  /// A blob's size, read from its header without inflating it.
  pub(crate) fn blob_size(&self, id: ObjectId) -> SysResult<u64> {
    let repository = self.repository();
    let header = repository.find_header(id).map_err(git_error)?;
    Ok(header.size())
  }

  pub(crate) fn write_blob(&self, data: &[u8]) -> SysResult<ObjectId> {
    let repository = self.repository();
    Ok(repository.write_blob(data).map_err(git_error)?.detach())
  }

  pub(crate) fn write_tree(&self, mut entries: Vec<TreeEntry>) -> SysResult<ObjectId> {
    let mut tree = gix::objs::Tree {
      entries: entries
        .drain(..)
        .map(|entry| Entry {
          mode: entry.item.kind().into(),
          filename: entry.name.into(),
          oid: entry.id,
        })
        .collect(),
    };
    tree.entries.sort();
    let repository = self.repository();
    Ok(repository.write_object(&tree).map_err(git_error)?.detach())
  }

  pub(crate) fn empty_tree(&self) -> SysResult<ObjectId> {
    self.write_tree(Vec::new())
  }

  pub(crate) fn write_commit(
    &self,
    tree: ObjectId,
    parents: &[ObjectId],
    message: &str,
    author: &Author,
    time: Timestamp,
  ) -> SysResult<ObjectId> {
    let signature = gix::actor::Signature {
      name: author.name.as_str().into(),
      email: author.email.as_str().into(),
      time: gix::date::Time {
        seconds: i64::try_from(time.seconds).unwrap_or(i64::MAX),
        offset: 0,
      },
    };
    let commit = gix::objs::Commit {
      tree,
      parents: parents.iter().copied().collect(),
      author: signature.clone(),
      committer: signature,
      encoding: None,
      message: message.into(),
      extra_headers: Vec::new(),
    };
    let repository = self.repository();
    Ok(
      repository
        .write_object(&commit)
        .map_err(git_error)?
        .detach(),
    )
  }

  /// Merges the change from `base` to `theirs` into `ours`, returning the
  /// merged tree, or `ESTALE` naming the paths both sides changed in ways
  /// that overlap.
  pub(crate) fn merge_trees(
    &self,
    base: ObjectId,
    ours: ObjectId,
    theirs: ObjectId,
  ) -> SysResult<ObjectId> {
    let (tree, conflicts) = self.merge_trees_keeping_conflicts(base, ours, theirs)?;
    if conflicts.is_empty() {
      Ok(tree)
    } else {
      Err(SysError::new(
        Errno::Estale,
        format!("both sides changed {}", conflicts.join(", ")),
      ))
    }
  }

  /// Like [`merge_trees`](Self::merge_trees), but a conflict stays in the
  /// merged tree, marked in the file the way git marks it (`<<<<<<<`,
  /// `=======`, `>>>>>>>`), and its path is returned instead of failing.
  pub(crate) fn merge_trees_keeping_conflicts(
    &self,
    base: ObjectId,
    ours: ObjectId,
    theirs: ObjectId,
  ) -> SysResult<(ObjectId, Vec<String>)> {
    let repository = self.repository();
    let options = repository.tree_merge_options().map_err(git_error)?;
    let labels = gix::merge::blob::builtin_driver::text::Labels {
      ancestor: Some(BStr::new("base")),
      current: Some(BStr::new("ours")),
      other: Some(BStr::new("theirs")),
    };
    let mut outcome = repository
      .merge_trees(base, ours, theirs, labels, options)
      .map_err(git_error)?;
    let how = gix::merge::tree::TreatAsUnresolved::default();
    let mut conflicts: Vec<String> = outcome
      .conflicts
      .iter()
      .filter(|conflict| conflict.is_unresolved(how))
      .map(|conflict| conflict.ours.location().to_str_lossy().into_owned())
      .collect();
    conflicts.sort();
    conflicts.dedup();
    let tree = outcome.tree.write().map_err(git_error)?.detach();
    Ok((tree, conflicts))
  }
}

pub(crate) fn parse(version: &Version) -> SysResult<ObjectId> {
  ObjectId::from_hex(version.0.as_bytes())
    .map_err(|_| SysError::invalid(format!("{version} is not a commit id")))
}

fn short(id: ObjectId) -> String {
  id.to_hex_with_len(12).to_string()
}
