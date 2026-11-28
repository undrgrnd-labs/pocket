use std::collections::BTreeSet;
use std::fmt;

use pocket_abi::SysError;
use serde::{Deserialize, Serialize};

use crate::Op;
use crate::fs::{FileSystem, NodeId};

/// The name of one saved state of a mount's tree. What it looks like is the
/// backend's business: [`Memory`](crate::Memory) names a version by a
/// sequence number, or by the id of its tree record in an
/// [`Objects`](crate::Objects) store when it is durable, and git uses a
/// commit id. Versions compare only for equality and are kept in a
/// generation's manifest.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Version(pub String);

impl fmt::Display for Version {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.write_str(&self.0)
  }
}

impl From<&str> for Version {
  fn from(value: &str) -> Self {
    Self(value.to_owned())
  }
}

/// What a working tree read since its base, for a rebase that validates
/// reads ([`Conflicts::ValidateReads`](pocket_abi::Conflicts::ValidateReads)):
/// the names it looked up in each directory, and the nodes whose contents or
/// metadata it read. It serializes, so a draft can keep it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadSet {
  pub names: BTreeSet<(NodeId, String)>,
  pub nodes: BTreeSet<NodeId>,
}

impl ReadSet {
  pub fn is_empty(&self) -> bool {
    self.names.is_empty() && self.nodes.is_empty()
  }
}

/// A working tree saved as a version, ready to commit: what [`Txn::stage`]
/// returns.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Staged {
  /// The version the working tree was based on, if any.
  pub base: Option<Version>,
  /// The version the stage made. It is `base` itself if nothing was written.
  pub next: Version,
  /// What the working tree read since its base, which a rebase may check.
  pub reads: ReadSet,
  /// The nodes written since the base.
  pub writes: BTreeSet<NodeId>,
}

impl Staged {
  /// Whether the stage changed nothing: no writes, and the same version as
  /// its base.
  pub fn is_unchanged(&self) -> bool {
    self.writes.is_empty() && self.base.as_ref() == Some(&self.next)
  }
}

/// A [`FileSystem`] with versions: a working tree that a program reads and
/// writes, based on a saved version, and the means to save it as a new one.
///
/// A commit asks every mounted `Txn` to [`stage`](Self::stage) its working
/// tree, so each version is saved before the generation that names it. If
/// another commit moved the mount's head since this one's base, it
/// [`rebase`](Self::rebase)s the staged version onto the new head. The
/// manifest then records the result, and the mount is
/// [checked out](Self::checkout) at it, which makes it the working tree's
/// new base. An abort checks out the base again, dropping the writes. The
/// defaults are those of a filesystem that has no versions: it stages
/// nothing and can't be checked out at one.
pub trait Txn: FileSystem {
  /// The provider name and format version of saved versions.
  fn recovery_provider(&self) -> (String, u32) {
    (std::any::type_name::<Self>().to_owned(), 1)
  }

  /// The version the working tree is based on, or `None` if it has none: a
  /// mount that isn't versioned, or one with nothing committed yet.
  fn base(&self) -> Option<Version> {
    None
  }

  /// Stages the tree as a version to commit, or returns `None` when there's
  /// nothing to record: the mount isn't versioned, or it has no base version
  /// and nothing written. A commit keeps whatever version the manifest
  /// already holds for a mount that stages `None`, and a manifest that holds
  /// none checks it out as `None`.
  fn stage(&self) -> Op<Option<Staged>> {
    Op::ok(None)
  }

  /// Carries `staged`, a version made on `staged.base`, onto `onto`, the
  /// head that another commit has since moved to, and returns the version
  /// to commit. A commit calls it only when the head isn't `staged.base`,
  /// and doesn't change the working tree: a checkout of the returned
  /// version does that.
  ///
  /// How the two sides combine is the mount's
  /// [`Conflicts`](pocket_abi::Conflicts) policy. A mount that can't
  /// combine them fails with `ESTALE`, and the commit fails with it.
  /// [`Memory`](crate::Memory) applies each node written since the
  /// base onto the head, merging directories entry by entry, and putting
  /// back a directory written in that the head removed, and under
  /// `ValidateReads` or `Merge` first fails if anything that was read or
  /// written has changed since. The default can't rebase and fails with
  /// `ENOSYS`.
  fn rebase(&self, staged: &Staged, onto: &Version) -> Op<Version> {
    Op::err(SysError::unsupported(format!(
      "this mount cannot rebase {} onto {onto}",
      staged.next
    )))
  }

  /// Whether [`restore`](Txn::restore) works on this mount. A draft refuses
  /// up front, before it writes anything, if a versioned mount can't
  /// restore.
  fn restores(&self) -> bool {
    false
  }

  /// Makes the working tree hold `version` while it stays based on `base`,
  /// as if every difference between the two had been written since `base`
  /// was checked out. A swap-in uses this to bring back a draft's
  /// uncommitted files: checking `version` out instead would make it the
  /// base, so the next commit would rebase no changes onto the head and
  /// drop the draft's files.
  ///
  /// Only the writes come back, not the reads: the working tree reads
  /// nothing from before the restore until
  /// [`restore_reads`](Txn::restore_reads) puts them back.
  fn restore(&self, base: Option<&Version>, version: &Version) -> Op<()> {
    let base = base.map_or_else(|| "nothing".to_owned(), Version::to_string);
    Op::err(SysError::unsupported(format!(
      "this mount cannot restore {version} on top of {base}"
    )))
  }

  /// About how many bytes this mount holds in memory: what its working
  /// tree holds itself, and its share of what it shares with other working
  /// trees over the same store. Cheap enough to ask often, and approximate.
  /// A scheduler sums it over a task's mounts to decide what to swap out.
  /// The default is zero, for a mount that keeps nothing worth counting.
  fn resident(&self) -> u64 {
    0
  }

  /// Drops what this mount keeps in memory and can load again, such as
  /// file contents it read from a durable store, and returns about how
  /// many bytes that freed. It never drops what it couldn't get back, such
  /// as files written and not yet committed. The default drops nothing.
  fn trim(&self) -> u64 {
    0
  }

  /// Adds `reads` to what the working tree has read since its base, so the
  /// next rebase validates them as if they had been read here. A swap-in
  /// uses it after [`restore`](Txn::restore) (or in place of it, when the
  /// draft's version is the base) to bring back the reads the draft's
  /// stage recorded, so a commit after a swap-in conflicts exactly as it
  /// would have without the swap.
  ///
  /// The node ids in `reads` must be this mount's for the restored tree,
  /// as they are for a draft staged by the same kind of mount. The default
  /// does nothing, which is right for a mount that doesn't validate reads.
  fn restore_reads(&self, _reads: &ReadSet) -> Op<()> {
    Op::ok(())
  }

  /// Makes `version` the base after a commit recorded it for this mount.
  /// `staged` is what [`stage`](Txn::stage) returned for that commit, and
  /// `version` is `staged.next`, or what [`rebase`](Txn::rebase) made of it
  /// when another sandbox committed first.
  ///
  /// A commit can run while a guest writes, so the tree may hold changes made
  /// after `staged`. This is a [`checkout`](Txn::checkout) that keeps them:
  /// they stay in the tree, counted as written since `version`, so the next
  /// stage publishes them. When `version` isn't `staged.next`, a mount
  /// merges the later writes onto `version` if its conflict rule finds
  /// nothing in them, and its reads since the stage, that the other side
  /// changed too. Otherwise, or if it can't merge, it may keep its tree as
  /// it is with `staged.next`, or its old base, as the base, so the next
  /// commit rebases the later writes onto the head and reports the
  /// conflict. A sandbox keeps a mount's `staged.next` protected as staged
  /// while it's the mount's base and not a generation's version.
  ///
  /// The default checks `version` out, which drops them; a mount that stages
  /// should override it.
  fn adopt(&self, _staged: &Staged, version: &Version) -> Op<()> {
    self.checkout(Some(version))
  }

  /// Replaces the working tree with `version`, or with an empty tree for
  /// `None`. It can load from storage, so it returns an [`Op`] like [`stage`]
  /// and [`rebase`].
  ///
  /// [`stage`]: Txn::stage
  /// [`rebase`]: Txn::rebase
  fn checkout(&self, version: Option<&Version>) -> Op<()> {
    match version {
      None => Op::ok(()),
      Some(version) => Op::err(SysError::unsupported(format!(
        "this mount is not versioned and cannot check out {version}"
      ))),
    }
  }
}
