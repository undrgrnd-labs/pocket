//! A working tree's changes as a log of operations, and versions as
//! segments of that log.
//!
//! Every operation that changes the namespace is recorded, in order, by
//! the ids of the nodes it touched and the entries it saw: a [`Step`]. A
//! node whose contents or metadata changed gets one [`Step::Set`] at the
//! end, holding its final attributes, with [`Touched`] saying which of them
//! the working tree set itself. Staging saves the log as a [`Segment`]: the
//! version it was based on, and the steps that turn that version's tree
//! into this one. Every so many segments, or when the steps since the last
//! one outweigh the tree, a segment also saves the whole tree: a
//! checkpoint. A version loads by loading its parent and replaying its
//! steps, back to the nearest checkpoint or version still in memory.
//!
//! A rebase replays the commit's steps onto the head, through the same
//! [`Work`] code that ran them the first time, so the head's tree stays a
//! tree whatever the steps do: link counts, parents and reachability are
//! kept by that code, not repaired afterwards. Each step first checks what
//! it saw against the head, and the mount's conflict rule says what happens
//! when that changed:
//!
//! | The head, for one step | `FirstCommitWins` | `ValidateReads`, `Merge` | `LastWriterWins`, `Leases`, `Private` |
//! |---|---|---|---|
//! | anything at all moved | `ESTALE` | reads and writes checked first, as [`validate`](super::validate) says | |
//! | still has what the step saw | | the step runs | the step runs |
//! | changed a node's contents or metadata the step set | | `ESTALE`, from the check | ours replace theirs; times not set explicitly take the later |
//! | removed a node the step writes, links, or moves | | `ESTALE` | the step is dropped: the removal wins. A directory moved comes back, empty, where the step put it |
//! | removed a directory the step adds to | | `ESTALE` | the directory comes back, with its id, name and attributes from the base, as do the parents it needs, if each name is free; then the commit's own attribute changes land on it |
//! | has something else under the name the step adds | | `ESTALE`, except the same file in an addressed directory, which ours replaces | a file replaces a file; if either is a directory, `ESTALE`. A link to the node already there does nothing |
//! | removed or replaced the entry the step unlinks | | `ESTALE` | nothing is unlinked |
//! | added to a directory the step removes as empty | | `ESTALE` | `ESTALE` |
//! | moved the node the step moves | | `ESTALE` | `ESTALE` |
//! | made the move a cycle | | `ESTALE` | `ESTALE` |
//! | already has what the step does: the node it makes, or the node where it moves it | | `ESTALE` | nothing more is done |
//!
//! A log has a bound, [`LOG_BYTES`], charged to the working tree's
//! namespace budget. A working tree that goes past it, or past the budget,
//! keeps working but drops its log, and its next stage saves a checkpoint
//! with no steps, which a rebase can't replay: the commit fails with
//! `ESTALE` if the head has moved, as under `FirstCommitWins`.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;

use pocket_abi::{Errno, Kind, RemoveKind, RenameMode, SysError, SysResult, Timestamp};
use serde::{Deserialize, Serialize};

use super::{
  Files, MemoryBudget, MemoryReservation, Node, NodeId, NodeRecord, ROOT, ReadSet,
  Stamps, Tree, Work, conflict, decode_node, get,
};
use crate::txn::Version;

/// How many bytes of steps a working tree keeps, at most, before it drops
/// its log.
pub(super) const LOG_BYTES: u64 = 8 << 20;

/// How many segments in a row a version can be from a checkpoint.
pub(super) const CHECKPOINT_DEPTH: u32 = 32;

/// The format of a segment record, after the tree records' 1 and 2.
pub(super) const SEGMENT_FORMAT: u32 = 3;

/// About what a step costs in memory apart from its names.
const STEP_BYTES: u64 = 96;

/// Whether the steps since the last checkpoint, `chain` bytes of them,
/// cost enough to replay that a tree of `nodes` nodes should be saved
/// whole instead.
pub(super) fn checkpoint_due(chain: u64, nodes: usize) -> bool {
  chain > (256 << 10).max(nodes as u64 * 128)
}

/// Which of a node's attributes a working tree set itself, rather than
/// changing them as a side effect of something else.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Touched {
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub mode: bool,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub data: bool,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub times: bool,
}

impl Touched {
  pub(super) const ALL: Self = Self {
    mode: true,
    data: true,
    times: true,
  };
  pub(super) const DATA: Self = Self {
    mode: false,
    data: true,
    times: false,
  };

  pub(super) fn union(self, other: Self) -> Self {
    Self {
      mode: self.mode || other.mode,
      data: self.data || other.data,
      times: self.times || other.times,
    }
  }
}

/// One change to a tree, by node identity. `N` is how a [`Step::Set`]
/// holds the node's attributes: the node itself in memory, and [`Attrs`]
/// in a saved segment.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
#[serde(bound(serialize = "N: Serialize", deserialize = "N: Deserialize<'de>"))]
pub(super) enum Step<N = Arc<Node>> {
  Create {
    dir: NodeId,
    name: String,
    id: NodeId,
    kind: Kind,
    mode: u32,
  },
  Symlink {
    dir: NodeId,
    name: String,
    id: NodeId,
    target: String,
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
    #[serde(default, skip_serializing_if = "Option::is_none")]
    replaced: Option<NodeId>,
    mode: RenameMode,
  },
  Set {
    id: NodeId,
    #[serde(default)]
    touched: Touched,
    node: N,
  },
}

impl<N> Step<N> {
  /// About what the step costs in memory.
  pub(super) fn bytes(&self) -> u64 {
    STEP_BYTES
      + match self {
        Self::Create { name, .. }
        | Self::Link { name, .. }
        | Self::Unlink { name, .. } => name.len() as u64,
        Self::Symlink { name, target, .. } => (name.len() + target.len()) as u64,
        Self::Rename {
          from_name, to_name, ..
        } => (from_name.len() + to_name.len()) as u64,
        Self::Set { .. } => 0,
      }
  }

  /// The step with its attributes held another way.
  pub(super) fn map<M>(
    self,
    convert: impl FnOnce(NodeId, N) -> SysResult<M>,
  ) -> SysResult<Step<M>> {
    Ok(match self {
      Self::Create {
        dir,
        name,
        id,
        kind,
        mode,
      } => Step::Create {
        dir,
        name,
        id,
        kind,
        mode,
      },
      Self::Symlink {
        dir,
        name,
        id,
        target,
      } => Step::Symlink {
        dir,
        name,
        id,
        target,
      },
      Self::Link { node, dir, name } => Step::Link { node, dir, name },
      Self::Unlink {
        dir,
        name,
        node,
        kind,
      } => Step::Unlink {
        dir,
        name,
        node,
        kind,
      },
      Self::Rename {
        from,
        from_name,
        node,
        to,
        to_name,
        replaced,
        mode,
      } => Step::Rename {
        from,
        from_name,
        node,
        to,
        to_name,
        replaced,
        mode,
      },
      Self::Set { id, touched, node } => Step::Set {
        id,
        touched,
        node: convert(id, node)?,
      },
    })
  }

  /// What the step does, for an error.
  fn describe(&self) -> String {
    match self {
      Self::Create { dir, name, .. } | Self::Symlink { dir, name, .. } => {
        format!("making {name} in directory {dir}")
      }
      Self::Link { node, dir, name } => format!("linking node {node} as {name} in {dir}"),
      Self::Unlink { dir, name, .. } => format!("removing {name} from directory {dir}"),
      Self::Rename {
        from,
        from_name,
        to,
        to_name,
        ..
      } => format!("moving {from_name} in directory {from} to {to_name} in {to}"),
      Self::Set { id, .. } => format!("setting the attributes of node {id}"),
    }
  }
}

/// A node's attributes as a saved [`Step::Set`] holds them: what a
/// [`NodeRecord`] has apart from its place in the tree.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(super) struct Attrs {
  pub kind: Kind,
  pub mode: u32,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub data: Option<String>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub size: Option<u64>,
  #[serde(default, skip_serializing_if = "String::is_empty")]
  pub target: String,
  pub modified: Timestamp,
  pub changed: Timestamp,
  pub accessed: Timestamp,
  #[serde(default, skip_serializing_if = "std::ops::Not::not")]
  pub addressed: bool,
}

impl Attrs {
  /// A node record with these attributes, for node `id`, in no directory.
  pub(super) fn record(self, id: NodeId, revision: u64) -> NodeRecord {
    NodeRecord {
      id,
      kind: self.kind,
      mode: self.mode,
      nlink: 0,
      data: self.data,
      size: self.size,
      entries: BTreeMap::new(),
      target: self.target,
      parent: None,
      modified: self.modified,
      changed: self.changed,
      accessed: self.accessed,
      revision,
      addressed: self.addressed,
    }
  }
}

/// What a saved version says of its history: the version it was made
/// on, its sequence number, and the steps from that version's tree to its
/// own. A tree record holds it alongside the tree, for a checkpoint, and a
/// [`SegmentRecord`] holds it in place of one. A tree record written before
/// versions had history has none of it.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(bound(serialize = "N: Serialize", deserialize = "N: Deserialize<'de>"))]
pub(super) struct History<N> {
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub parent: Option<Version>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub sequence: Option<u64>,
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub steps: Option<Vec<Step<N>>>,
}

impl<N> Default for History<N> {
  fn default() -> Self {
    Self {
      parent: None,
      sequence: None,
      steps: None,
    }
  }
}

impl History<Attrs> {
  /// The node records of the steps' attributes, which name the file
  /// contents the steps need.
  pub(super) fn nodes(&self) -> Vec<NodeRecord> {
    let sequence = self.sequence.unwrap_or_default();
    self
      .steps
      .iter()
      .flatten()
      .filter_map(|step| match step {
        Step::Set { id, node, .. } => Some(
          Attrs {
            kind: node.kind,
            mode: node.mode,
            data: node.data.clone(),
            size: node.size,
            target: node.target.clone(),
            modified: node.modified,
            changed: node.changed,
            accessed: node.accessed,
            addressed: node.addressed,
          }
          .record(*id, sequence),
        ),
        _ => None,
      })
      .collect()
  }

  /// The segment this history describes, `depth` segments and `chain`
  /// bytes of steps from a checkpoint, with its attributes decoded into
  /// nodes whose stored contents load through `files`. A history with no
  /// sequence number is a tree saved before versions had one, which counts
  /// as `revision`, the newest revision in its tree.
  pub(super) fn decode(
    self,
    depth: u32,
    chain: u64,
    revision: u64,
    files: &Arc<Files>,
  ) -> SysResult<Segment> {
    let Some(sequence) = self.sequence else {
      return Ok(Segment::whole(revision));
    };
    let steps = self
      .steps
      .map(|steps| {
        steps
          .into_iter()
          .map(|step| {
            step.map(|id, attrs| decode_node(attrs.record(id, sequence), files))
          })
          .collect::<SysResult<Vec<_>>>()
      })
      .transpose()?;
    Ok(Segment {
      parent: self.parent,
      sequence: sequence.max(revision),
      depth,
      chain,
      steps,
    })
  }
}

/// A saved version that isn't a checkpoint: its [`History`], which loads
/// by replaying its steps onto its parent's tree.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(bound(serialize = "N: Serialize", deserialize = "N: Deserialize<'de>"))]
pub(super) struct SegmentRecord<N> {
  pub format: u32,
  #[serde(default)]
  pub depth: u32,
  #[serde(default)]
  pub chain: u64,
  #[serde(flatten)]
  pub history: History<N>,
}

/// A version as the change from its parent: see the [module](self).
#[derive(Debug)]
pub(super) struct Segment {
  pub parent: Option<Version>,
  pub sequence: u64,
  /// How many segments this is from a checkpoint, 0 for one.
  pub depth: u32,
  /// The bytes of steps from the last checkpoint to this, inclusive.
  pub chain: u64,
  /// The steps from the parent's tree to this one, or `None` if they were
  /// too many to keep.
  pub steps: Option<Vec<Step>>,
}

impl Segment {
  /// A version saved whole, with no parent or steps: what a tree record
  /// written before segments existed loads as.
  pub(super) fn whole(sequence: u64) -> Self {
    Self {
      parent: None,
      sequence,
      depth: 0,
      chain: 0,
      steps: None,
    }
  }

  pub(super) fn step_bytes(&self) -> Option<u64> {
    self
      .steps
      .as_ref()
      .map(|steps| steps.iter().map(Step::bytes).sum())
  }
}

impl Step {
  /// The bytes of file contents the step holds of its own, which the log
  /// counts as it counts the step: a [`Step::Set`] of a file whose
  /// contents are in memory rather than in a store.
  fn contents(&self) -> u64 {
    match self {
      Self::Set { node, .. } => node.data.held(),
      _ => 0,
    }
  }

  /// What the step costs in memory, its contents included.
  fn held(&self) -> u64 {
    self.bytes() + self.contents()
  }
}

/// The steps a working tree took since its base: see the [module](self).
///
/// Positions count every step ever pushed, so the steps since a stage can
/// be told apart from those before it, whatever was dropped meanwhile.
#[derive(Debug)]
pub(super) struct Log {
  steps: Vec<Step>,
  /// The position of `steps[0]`.
  start: usize,
  /// Whether `steps` holds every step since the base.
  complete: bool,
  /// The nodes `steps` make, which the base doesn't have.
  made: BTreeSet<NodeId>,
  touched: HashMap<NodeId, Touched>,
  bytes: u64,
  charge: MemoryReservation,
}

impl Log {
  pub(super) fn new(charge: MemoryReservation) -> Self {
    Self {
      steps: Vec::new(),
      start: 0,
      complete: true,
      made: BTreeSet::new(),
      touched: HashMap::new(),
      bytes: 0,
      charge,
    }
  }

  /// The position after the last step.
  pub(super) fn end(&self) -> usize {
    self.start + self.steps.len()
  }

  /// Whether a replay could need node `id`'s contents once its last link
  /// is gone: only if the base has it, so the other side may have linked
  /// it elsewhere, and only while the log still reaches the base, so it
  /// can be replayed at all.
  pub(super) fn keeps_contents(&self, id: NodeId) -> bool {
    self.complete && !self.made.contains(&id)
  }

  pub(super) fn push(&mut self, step: Step) {
    if let Step::Create { id, .. } | Step::Symlink { id, .. } = &step {
      self.made.insert(*id);
    }
    self.bytes += step.held();
    self.steps.push(step);
    if self.bytes > LOG_BYTES || self.charge.resize(self.bytes).is_err() {
      self.drop_steps();
    }
  }

  /// Drops every step so far: the log no longer reaches back to the base.
  pub(super) fn drop_steps(&mut self) {
    self.start = self.end();
    self.steps.clear();
    self.made.clear();
    self.complete = false;
    self.bytes = 0;
    self
      .charge
      .resize(0)
      .expect("releasing a log's charge cannot fail");
  }

  pub(super) fn touch(&mut self, id: NodeId, touched: Touched) {
    let entry = self.touched.entry(id).or_default();
    *entry = entry.union(touched);
  }

  pub(super) fn touched(&self, id: NodeId) -> Touched {
    self.touched.get(&id).copied().unwrap_or_default()
  }

  pub(super) fn all_touched(&self) -> &HashMap<NodeId, Touched> {
    &self.touched
  }

  /// Every step since the base, if the log still has them.
  pub(super) fn all(&self) -> Option<&[Step]> {
    self.complete.then_some(&self.steps[..])
  }

  /// The steps from position `from` on, if the log still has them.
  pub(super) fn since(&self, from: usize) -> Option<&[Step]> {
    (from >= self.start).then(|| &self.steps[from - self.start..])
  }

  /// Makes the steps from `from` on the whole log, with `touched` as what
  /// they set: the base has moved to where `from` was.
  pub(super) fn keep_since(
    &mut self,
    from: Option<usize>,
    touched: HashMap<NodeId, Touched>,
  ) {
    match from {
      Some(from) if from >= self.start => {
        self.steps.drain(..from - self.start);
        self.start = from;
        self.complete = true;
        self.bytes = self.steps.iter().map(Step::held).sum();
        self.made = self
          .steps
          .iter()
          .filter_map(|step| match step {
            Step::Create { id, .. } | Step::Symlink { id, .. } => Some(*id),
            _ => None,
          })
          .collect();
        self
          .charge
          .resize(self.bytes)
          .expect("a log only shrinks when its base moves");
      }
      _ => self.drop_steps(),
    }
    self.touched = touched;
  }

  /// Replaces the log with `steps`, or with none that reach the base when
  /// `None`, taking what they set from their [`Step::Set`]s and `touched`.
  pub(super) fn replace(
    &mut self,
    steps: Option<Vec<Step>>,
    touched: HashMap<NodeId, Touched>,
  ) {
    self.steps.clear();
    self.made.clear();
    self.start = 0;
    self.complete = true;
    self.bytes = 0;
    self.touched = touched;
    self
      .charge
      .resize(0)
      .expect("releasing a log's charge cannot fail");
    let Some(steps) = steps else {
      self.complete = false;
      return;
    };
    for step in steps {
      if let Step::Set { id, touched, .. } = &step {
        self.touch(*id, *touched);
      }
      self.push(step);
      if !self.complete {
        return;
      }
    }
  }
}

/// How a replay treats a step whose preconditions don't hold on the tree
/// it replays onto: see the [module](self).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
  /// Loading a version: every step applies exactly as it was recorded, or
  /// the version is corrupt.
  Exact,
  /// A rule that checks what was read and written: every step must find
  /// what it saw.
  Strict,
  /// A rule under which the commit's writes win.
  Lenient,
}

impl Work {
  /// A working tree over `tree` that only replays steps: it has no budget
  /// to keep to, and keeps every node it unlinks until
  /// [`finish`](Self::finish), as it would if every one were open.
  pub(super) fn scratch(tree: Tree) -> Self {
    let unlimited = MemoryBudget::new(u64::MAX);
    let reserve = || unlimited.reserve(0).expect("empty reservation");
    Self {
      tree,
      base: None,
      reads: ReadSet::default(),
      writes: BTreeSet::new(),
      since: None,
      saving: None,
      opens: HashMap::new(),
      last: Timestamp::ZERO,
      clock: Stamps::default(),
      bytes: 0,
      dirty: reserve(),
      metadata: reserve(),
      metadata_bytes: 0,
      read_metadata: reserve(),
      log: Log::new(reserve()),
      replaying: true,
    }
  }

  /// The replayed tree, without the nodes nothing links to any more.
  pub(super) fn finish(mut self) -> Tree {
    self.tree.retain(|id, node| *id == ROOT || node.nlink() > 0);
    self.tree
  }

  /// Takes `steps`, in order, under `mode`. `base` is the tree the steps
  /// were first taken on, which [`Mode::Lenient`] puts removed directories
  /// back from.
  pub(super) fn replay(
    &mut self,
    steps: &[Step],
    mode: Mode,
    base: Option<&Tree>,
  ) -> SysResult<()> {
    for step in steps {
      self
        .replay_step(step, mode, base)
        .map_err(|error| match mode {
          Mode::Exact => SysError::io(format!(
            "a saved change doesn't apply, {}: {error}",
            step.describe()
          )),
          _ if error.errno == Errno::Estale => error,
          _ => conflict(format!(
            "{} conflicts with the other side: {error}",
            step.describe()
          )),
        })?;
    }
    Ok(())
  }

  /// Every node written, apart from those since removed, as a
  /// [`Step::Set`] of its attributes in `tree`.
  pub(super) fn sets(
    &self,
    tree: &Tree,
    writes: &BTreeSet<NodeId>,
  ) -> SysResult<Vec<Step>> {
    let mut sets = Vec::new();
    for id in writes {
      if let Some(node) = get(tree, *id)?
        && (*id == ROOT || node.nlink > 0)
      {
        sets.push(Step::Set {
          id: *id,
          touched: self.log.touched(*id),
          node,
        });
      }
    }
    Ok(sets)
  }

  /// The node `id`, if it's in the tree and linked.
  fn linked(&self, id: NodeId) -> SysResult<Option<Arc<Node>>> {
    Ok(get(&self.tree, id)?.filter(|node| id == ROOT || node.nlink > 0))
  }

  fn is_directory(&self, id: NodeId) -> SysResult<bool> {
    Ok(
      self
        .linked(id)?
        .is_some_and(|node| node.kind == Kind::Directory),
    )
  }

  /// What `name` in `dir` names, without recording a read.
  fn entry(&self, dir: NodeId, name: &str) -> SysResult<Option<NodeId>> {
    Ok(
      self
        .linked(dir)?
        .and_then(|node| node.entries.get(name).copied()),
    )
  }

  fn replay_step(
    &mut self,
    step: &Step,
    mode: Mode,
    base: Option<&Tree>,
  ) -> SysResult<()> {
    match step {
      Step::Create {
        dir,
        name,
        id,
        kind,
        mode: perms,
      } => {
        if self.made(*id, mode)? {
          return Ok(());
        }
        self.prepare(*dir, name, *kind, mode, base)?;
        self.make(*dir, name, *id, *kind, *perms, true)?;
      }
      Step::Symlink {
        dir,
        name,
        id,
        target,
      } => {
        if self.made(*id, mode)? {
          return Ok(());
        }
        self.prepare(*dir, name, Kind::Symlink, mode, base)?;
        self.make_symlink(*dir, name, *id, target)?;
      }
      Step::Link { node, dir, name } => {
        // Only a load relinks a node with no links, as the working tree did
        // with one it held open.
        let there = match mode {
          Mode::Exact => self.tree.contains_key(node),
          _ => self.linked(*node)?.is_some(),
        };
        if !there {
          return removed(*node, mode);
        }
        if mode == Mode::Lenient && self.entry(*dir, name)? == Some(*node) {
          // The other side linked it there already.
          return Ok(());
        }
        self.prepare(*dir, name, Kind::File, mode, base)?;
        self.link(*node, *dir, name)?;
      }
      Step::Unlink {
        dir,
        name,
        node,
        kind,
      } => {
        if self.entry(*dir, name)? != Some(*node) {
          return match mode {
            Mode::Lenient => Ok(()),
            _ => Err(conflict(format!(
              "{name} in directory {dir} was removed or replaced by the other side"
            ))),
          };
        }
        if *kind == RemoveKind::EmptyDir && !self.node(*node)?.entries.is_empty() {
          return Err(conflict(format!(
            "the other side added to directory {name}, which this side removed"
          )));
        }
        self.unlink(*dir, name, *kind)?;
      }
      Step::Rename {
        from,
        from_name,
        node,
        to,
        to_name,
        replaced,
        mode: rename,
      } => self.replay_rename(
        (*from, from_name),
        *node,
        (*to, to_name),
        *replaced,
        *rename,
        mode,
        base,
      )?,
      Step::Set { id, touched, node } => {
        if !self.tree.contains_key(id) {
          return removed(*id, mode);
        }
        self.apply_set(*id, *touched, node, mode == Mode::Exact)?;
      }
    }
    Ok(())
  }

  /// Whether node `id`, which a step makes, is made already. Ids are never
  /// reused, so a tree that has it got it from this same change, committed
  /// before: a working tree that couldn't move onto its last commit
  /// commits its changes again. Under [`Mode::Lenient`] the step then does
  /// nothing; otherwise it fails.
  fn made(&self, id: NodeId, mode: Mode) -> SysResult<bool> {
    match self.linked(id)? {
      Some(_) if mode == Mode::Lenient => Ok(true),
      _ if self.tree.contains_key(&id) => Err(SysError::exists(format!("node {id}"))),
      _ => Ok(false),
    }
  }

  /// Gets `dir` ready for a step to add `name`, of kind `kind`, to it: puts
  /// it back if it was removed, and clears `name` if something else is
  /// there, as far as `mode` allows.
  fn prepare(
    &mut self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: Mode,
    base: Option<&Tree>,
  ) -> SysResult<()> {
    if !self.is_directory(dir)? {
      if mode != Mode::Lenient {
        return Err(conflict(format!(
          "directory {dir} was removed by the other side"
        )));
      }
      self.revive(dir, base)?;
    }
    let Some(other) = self.entry(dir, name)? else {
      return Ok(());
    };
    let other = self.node(other)?;
    let replace = other.kind != Kind::Directory
      && kind != Kind::Directory
      && match mode {
        Mode::Lenient => true,
        Mode::Strict => {
          kind == Kind::File && other.kind == Kind::File && self.node(dir)?.addressed
        }
        Mode::Exact => false,
      };
    if !replace {
      return Err(conflict(format!(
        "{name} in directory {dir} was taken by the other side"
      )));
    }
    self.unlink(dir, name, RemoveKind::File)
  }

  /// Puts back directory `id` from `base`, and the parents it needs, under
  /// the names they had there, with their ids and attributes. Fails with
  /// `ESTALE` if a name is taken, or `id` isn't a directory of `base`.
  fn revive(&mut self, id: NodeId, base: Option<&Tree>) -> SysResult<()> {
    let removed = || conflict(format!("directory {id} was removed by the other side"));
    let base = base.ok_or_else(removed)?;
    let mut chain = Vec::new();
    let mut current = id;
    while !self.is_directory(current)? {
      if self.linked(current)?.is_some() || chain.len() > base.len() {
        return Err(removed());
      }
      let original = get(base, current)?
        .filter(|node| node.kind == Kind::Directory)
        .ok_or_else(removed)?;
      let (parent, name) = original.parent.clone().ok_or_else(removed)?;
      chain.push((current, parent, name, original));
      current = parent;
    }
    for (id, parent, name, original) in chain.into_iter().rev() {
      if self.entry(parent, &name)?.is_some() {
        return Err(conflict(format!(
          "{name} in directory {parent} was replaced by the other side, which removed \
           what this side wrote there"
        )));
      }
      self.restore_directory(parent, &name, id, &original)?;
    }
    Ok(())
  }

  /// Makes directory `id` as `name` in `dir`, empty, with the attributes
  /// of `original`.
  fn restore_directory(
    &mut self,
    dir: NodeId,
    name: &str,
    id: NodeId,
    original: &Node,
  ) -> SysResult<()> {
    self.make(dir, name, id, Kind::Directory, original.mode, true)?;
    let node = self.node_mut(id)?;
    node.modified = original.modified;
    node.changed = original.changed;
    node.accessed = original.accessed;
    node.addressed = original.addressed;
    self.touch(id, Touched::ALL);
    Ok(())
  }

  #[allow(clippy::too_many_arguments)]
  fn replay_rename(
    &mut self,
    (from, from_name): (NodeId, &str),
    node: NodeId,
    (to, to_name): (NodeId, &str),
    replaced: Option<NodeId>,
    mut rename: RenameMode,
    mode: Mode,
    base: Option<&Tree>,
  ) -> SysResult<()> {
    if self.linked(node)?.is_none() {
      if mode != Mode::Lenient || rename == RenameMode::Exchange {
        return Err(conflict(format!(
          "node {node} was removed by the other side"
        )));
      }
      // A file the other side removed stays removed; a directory comes
      // back where this side moved it, for what this side puts in it.
      let Some(original) = base
        .map(|base| get(base, node))
        .transpose()?
        .flatten()
        .filter(|original| original.kind == Kind::Directory)
      else {
        return Ok(());
      };
      if !self.is_directory(to)? {
        self.revive(to, base)?;
      }
      if self.entry(to, to_name)?.is_some() {
        return Err(conflict(format!(
          "{to_name} in directory {to} was taken by the other side"
        )));
      }
      return self.restore_directory(to, to_name, node, &original);
    }
    if mode == Mode::Lenient
      && self.entry(to, to_name)? == Some(node)
      && self.entry(from, from_name)? != Some(node)
    {
      // The head has the move already.
      return Ok(());
    }
    if self.entry(from, from_name)? != Some(node) {
      return Err(conflict(format!(
        "{from_name} in directory {from} was moved or removed by the other side"
      )));
    }
    if !self.is_directory(to)? {
      if mode != Mode::Lenient {
        return Err(conflict(format!(
          "directory {to} was removed by the other side"
        )));
      }
      self.revive(to, base)?;
    }
    let current = self.entry(to, to_name)?;
    if current != replaced {
      let taken = || {
        conflict(format!(
          "{to_name} in directory {to} was changed by the other side"
        ))
      };
      if mode != Mode::Lenient || rename == RenameMode::Exchange {
        return Err(taken());
      }
      if let Some(current) = current
        && (rename == RenameMode::NoReplace
          || self.node(node)?.kind == Kind::Directory
          || self.node(current)?.kind == Kind::Directory)
      {
        return Err(taken());
      }
      rename = RenameMode::Replace;
    }
    self.rename((from, from_name), (to, to_name), rename)
  }

  /// Sets node `id`'s attributes from `value`: every one when `exact`, and
  /// otherwise those `touched` says the working tree set, with times it
  /// didn't set taking the later of the two.
  fn apply_set(
    &mut self,
    id: NodeId,
    touched: Touched,
    value: &Node,
    exact: bool,
  ) -> SysResult<()> {
    let current = self.node(id)?;
    if current.kind != value.kind {
      return Err(SysError::io(format!("node {id} changed kind")));
    }
    let before = current.data.held();
    let node = self.node_mut(id)?;
    if exact || touched.mode {
      node.mode = value.mode;
    }
    if (exact || touched.data) && node.kind == Kind::File {
      node.data = value.data.clone();
    }
    if node.kind == Kind::Symlink {
      node.target.clone_from(&value.target);
    }
    if exact || touched.times {
      node.modified = value.modified;
      node.changed = value.changed;
      node.accessed = value.accessed;
    } else {
      node.modified = node.modified.max(value.modified);
      node.changed = node.changed.max(value.changed);
      node.accessed = node.accessed.max(value.accessed);
    }
    node.addressed = if exact {
      value.addressed
    } else {
      node.addressed || value.addressed
    };
    let after = node.data.held();
    self.resized(before, after);
    self.touch(id, touched);
    Ok(())
  }

  /// Checks, among the nodes written, the invariants that writing them
  /// could have broken: each entry of a written directory that names a
  /// written node leads to a linked one, which if it's a directory knows
  /// its place, and each written directory's parent names it. It loads only
  /// what was written, which is in memory already, so it is cheap enough
  /// for every rebase; [`check_tree`] checks the rest. Fails with `EIO`: a
  /// replay that breaks one is a bug.
  pub(super) fn check_written(&self) -> SysResult<()> {
    let broken =
      |what: String| SysError::io(format!("the replay would break the tree: {what}"));
    for id in &self.writes {
      let Some(node) = self.linked(*id)? else {
        continue;
      };
      if node.kind != Kind::Directory {
        continue;
      }
      for (name, child) in &node.entries {
        if !self.writes.contains(child) {
          continue;
        }
        let child_node = self
          .linked(*child)?
          .ok_or_else(|| broken(format!("{name} in directory {id} names no node")))?;
        if child_node.kind == Kind::Directory
          && child_node.parent.as_ref() != Some(&(*id, name.clone()))
        {
          return Err(broken(format!(
            "directory {child} is {name} in {id} but doesn't know it"
          )));
        }
      }
      if let Some((parent, name)) = &node.parent
        && self.entry(*parent, name)? != Some(*id)
      {
        return Err(broken(format!(
          "directory {id} isn't where it thinks it is"
        )));
      }
    }
    Ok(())
  }
}

/// What a replay does with a step on a node that's gone.
fn removed(id: NodeId, mode: Mode) -> SysResult<()> {
  match mode {
    Mode::Lenient => Ok(()),
    _ => Err(conflict(format!("node {id} was removed by the other side"))),
  }
}

/// Checks that `tree` is a tree: every directory is reached from the root
/// exactly once and knows where, every entry names a node, every node is
/// reached, and every link count is the number of entries naming the node
/// (and, for a directory, its subdirectories). Loads every node.
pub(super) fn check_tree(tree: &Tree) -> SysResult<()> {
  let broken = |what: String| SysError::io(format!("the tree is broken: {what}"));
  let mut links: HashMap<NodeId, u32> = HashMap::new();
  let mut pending = vec![ROOT];
  let mut seen = BTreeSet::from([ROOT]);
  while let Some(dir) = pending.pop() {
    let node =
      get(tree, dir)?.ok_or_else(|| broken(format!("directory {dir} is missing")))?;
    let mut subdirectories = 0;
    for (name, child) in &node.entries {
      let child_node = get(tree, *child)?
        .ok_or_else(|| broken(format!("{name} in {dir} names no node")))?;
      *links.entry(*child).or_default() += 1;
      if child_node.kind == Kind::Directory {
        subdirectories += 1;
        if !seen.insert(*child) {
          return Err(broken(format!("directory {child} is linked twice")));
        }
        if child_node.parent.as_ref() != Some(&(dir, name.clone())) {
          return Err(broken(format!(
            "directory {child} doesn't know it is {name} in {dir}"
          )));
        }
        pending.push(*child);
      }
    }
    if node.nlink != 2 + subdirectories {
      return Err(broken(format!(
        "directory {dir} has {subdirectories} subdirectories and a link count of {}",
        node.nlink
      )));
    }
  }
  for id in tree.keys() {
    if *id == ROOT {
      continue;
    }
    let count = links
      .get(id)
      .ok_or_else(|| broken(format!("node {id} is unreachable")))?;
    let node = get(tree, *id)?.expect("the node is in the tree");
    if node.kind != Kind::Directory && node.nlink != *count {
      return Err(broken(format!(
        "node {id} has {count} links and a link count of {}",
        node.nlink
      )));
    }
  }
  Ok(())
}
