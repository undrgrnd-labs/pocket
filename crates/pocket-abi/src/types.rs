use crate::time::{Duration, SystemTime, UNIX_EPOCH};
use serde::{Deserialize, Serialize};

/// A file descriptor: a small number that names an open file, pipe or
/// stream in one process. Each process has its own table, so the same number
/// in two processes is two different things. 0, 1 and 2 are a process's
/// standard input, output and error.
pub type Fd = u32;

/// A process id. The sandbox's root process is 1, and each process spawned
/// after it gets its own. 0 is the host's own context, which acts on the
/// sandbox like a process but isn't one.
pub type Pid = u32;

/// The id an engine gives a call it submits with
/// [`Kernel::submit`](crate::Kernel::submit). It is the engine's own
/// numbering: it needs to be unique only among that process's calls in
/// flight, and the call's [`Completion`](crate::Completion) carries it back.
pub type CallId = u64;

/// The pid of the process every sandbox starts with.
pub const ROOT_PID: Pid = 1;

/// The user and group that own every file and process in a sandbox.
pub const OWNER: u32 = 1000;

#[derive(
  Debug,
  Clone,
  Copy,
  Default,
  PartialEq,
  Eq,
  PartialOrd,
  Ord,
  Hash,
  Serialize,
  Deserialize,
)]
pub struct Timestamp {
  pub seconds: u64,
  pub nanos: u32,
}

impl Timestamp {
  pub const ZERO: Self = Self {
    seconds: 0,
    nanos: 0,
  };

  /// The current wall-clock time, or zero if the system clock is before 1970.
  pub fn now() -> Self {
    Self::from_system(SystemTime::now())
  }

  /// `time` as time since the epoch, or zero if it is before 1970.
  pub fn from_system(time: SystemTime) -> Self {
    Self::from_nanos(
      time
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or_default(),
    )
  }

  /// The system time this is, saturating past what the platform can hold.
  pub fn to_system(self) -> SystemTime {
    UNIX_EPOCH + Duration::from_nanos(u64::try_from(self.as_nanos()).unwrap_or(u64::MAX))
  }

  pub fn from_nanos(nanos: u128) -> Self {
    Self {
      seconds: u64::try_from(nanos / 1_000_000_000).unwrap_or(u64::MAX),
      nanos: u32::try_from(nanos % 1_000_000_000).unwrap_or_default(),
    }
  }

  pub fn from_millis(millis: u64) -> Self {
    Self::from_nanos(u128::from(millis) * 1_000_000)
  }

  pub fn as_nanos(self) -> u128 {
    u128::from(self.seconds) * 1_000_000_000 + u128::from(self.nanos)
  }

  pub fn as_millis(self) -> u64 {
    u64::try_from(self.as_nanos() / 1_000_000).unwrap_or(u64::MAX)
  }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
pub struct PathRef {
  pub at: Option<Fd>,
  pub path: String,
}

impl PathRef {
  pub fn new(path: impl Into<String>) -> Self {
    Self {
      at: None,
      path: path.into(),
    }
  }

  pub fn at(fd: Fd, path: impl Into<String>) -> Self {
    Self {
      at: Some(fd),
      path: path.into(),
    }
  }
}

impl From<&str> for PathRef {
  fn from(path: &str) -> Self {
    Self::new(path)
  }
}

impl From<String> for PathRef {
  fn from(path: String) -> Self {
    Self::new(path)
  }
}

impl<'de> Deserialize<'de> for PathRef {
  fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Repr {
      Plain(String),
      Full { at: Option<Fd>, path: String },
    }

    Ok(match Repr::deserialize(deserializer)? {
      Repr::Plain(path) => Self::new(path),
      Repr::Full { at, path } => Self { at, path },
    })
  }
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct OpenFlags {
  pub read: bool,
  pub write: bool,
  pub create: bool,
  pub exclusive: bool,
  pub truncate: bool,
  pub append: bool,
  pub directory: bool,
  pub no_follow: bool,
}

impl OpenFlags {
  pub fn read_only() -> Self {
    Self {
      read: true,
      ..Self::default()
    }
  }

  /// Opens for writing, creating the file if it's missing and emptying it
  /// if it isn't: what writing a whole file means.
  pub fn create_truncate() -> Self {
    Self {
      write: true,
      create: true,
      truncate: true,
      ..Self::default()
    }
  }

  pub fn writes(self) -> bool {
    self.write || self.append || self.truncate || self.create
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Kind {
  File,
  Directory,
  Symlink,
  Pipe,
  Stream,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RemoveKind {
  File,
  EmptyDir,
  Recursive,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum RenameMode {
  #[default]
  Replace,
  NoReplace,
  Exchange,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TimeSet {
  Now,
  Omit,
  At(Timestamp),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Whence {
  Start,
  Current,
  End,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Clock {
  #[default]
  Realtime,
  Monotonic,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum AttrTarget {
  Path { path: PathRef, follow: bool },
  Fd(Fd),
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, rename_all = "camelCase")]
pub struct AccessMode {
  pub read: bool,
  pub write: bool,
  pub execute: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Interest {
  Readable,
  Writable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Half {
  Read,
  Write,
  Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LockKind {
  Shared,
  Exclusive,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Body {
  Empty,
  Bytes(#[serde(with = "crate::buffers")] Vec<u8>),
  Stream,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum ResponseMode {
  #[default]
  Buffered,
  Stream,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Isolation {
  /// Reads see the outside as it is when they run, including changes made
  /// by anyone else since the last read.
  #[default]
  Live,
  /// Reads see a snapshot that stays the same until something checks out
  /// another version.
  Snapshot,
}

/// What a call does to the world outside the sandbox. It decides what the
/// sandbox can do with the call: whether it can be undone by an abort or a
/// restore, held back until a commit, or issued a second time after the
/// agent behind it was swapped out and back in.
///
/// A call's class comes from what it is: a write to a mount has the class of
/// [`MountCaps::write_effect`]. A fetch or a tool call may name the class it
/// wants, or take the default, which is the request method's class for a
/// fetch and the tool's `default_effect` for a call. A fetch may name a
/// higher [`rank`](Self::rank) than its method's, but never `Staged`, and a
/// tool call may name any class its descriptor lists.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "class", rename_all = "camelCase")]
pub enum Effect {
  /// Nothing outside the sandbox is read or changed, so the call can be run
  /// again at any time. A read of a pipe that has to wait is `Pure`.
  Pure,
  /// Reads from outside the sandbox and changes nothing there, such as a
  /// `GET`. It can be run again, though with [`Isolation::Live`] the answer
  /// may differ.
  Read { isolation: Isolation },
  /// Held back in the sandbox instead of happening. A write to a staged
  /// mount changes the mount's working tree until a commit publishes it or
  /// an abort drops it. A staged tool call runs on the host with this
  /// class, so the host can prepare the call without acting, and adds an
  /// entry to the outbox holding the call and the host's result as a
  /// receipt; a staged fetch is not sent, and answers `202` at once with its
  /// request in the outbox. A commit saves the outbox in the new generation,
  /// and `Sandbox::deliver` later carries each entry out, under an
  /// idempotency key that stays the same if the delivery is tried again. An
  /// abort throws the outbox away. Safe to run again, because nothing has
  /// happened yet.
  Staged,
  /// Happens at once and can't be rolled back by an abort or a restore, such
  /// as a write to a host directory, a `POST`, or a tool that acts on the
  /// world. The sandbox records each one in the next generation's manifest.
  ///
  /// With `idempotent` set, doing it twice is the same as doing it once, so
  /// it can be run again. Without it, a call in flight when its agent is
  /// swapped out has an unknown outcome, because there's no telling whether
  /// it happened. An idempotency key the guest attaches doesn't change
  /// that: only the host's classification of the request does. A contained sandbox refuses every `Immediate`
  /// effect with `EACCES`.
  Immediate { idempotent: bool },
}

impl Effect {
  /// A read of the outside as it is now.
  pub const LIVE_READ: Self = Self::Read {
    isolation: Isolation::Live,
  };

  /// Whether a crash or a swap-out in the middle of the call leaves the
  /// sandbox unable to tell whether it happened: a non-idempotent
  /// `Immediate` effect.
  pub fn interrupts(self) -> bool {
    matches!(self, Self::Immediate { idempotent: false })
  }

  /// The class's strength, from 0 for `Pure` to 4 for a non-idempotent
  /// `Immediate`, which a request compares against its default's.
  pub fn rank(self) -> u8 {
    match self {
      Self::Pure => 0,
      Self::Read { .. } => 1,
      Self::Staged => 2,
      Self::Immediate { idempotent: true } => 3,
      Self::Immediate { idempotent: false } => 4,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Signal {
  Int,
  Term,
  Kill,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Stdio {
  Inherit,
  Null,
  Pipe,
  Fd(Fd),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Metadata {
  pub kind: Kind,
  pub size: u64,
  pub mode: u32,
  pub ino: u64,
  pub dev: u64,
  pub nlink: u32,
  pub uid: u32,
  pub gid: u32,
  pub modified: Timestamp,
  pub changed: Timestamp,
  pub accessed: Option<Timestamp>,
  pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DirEntry {
  pub name: String,
  pub kind: Kind,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum LockScope {
  #[default]
  None,
  Sandbox,
  Global,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Normalization {
  Nfc,
  Nfd,
}

#[allow(clippy::struct_excessive_bools)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountFeatures {
  pub symlinks: bool,
  pub hardlinks: bool,
  pub exec_bit: bool,
  pub case_sensitive: bool,
  pub normalization: Option<Normalization>,
  pub atomic_rename: bool,
  pub exclusive_create: LockScope,
  pub locks: LockScope,
  pub watch: bool,
}

impl Default for MountFeatures {
  fn default() -> Self {
    Self {
      symlinks: true,
      hardlinks: true,
      exec_bit: true,
      case_sensitive: true,
      normalization: None,
      atomic_rename: true,
      exclusive_create: LockScope::Sandbox,
      locks: LockScope::None,
      watch: false,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Publish {
  /// A commit records the mount's staged version in the generation's
  /// manifest.
  Manifest,
  /// For the sandbox, the same as `Manifest`: a draft keeps this mount's
  /// files either way. No mount in this workspace declares it.
  Outbox,
  /// A commit records no version for the mount: its files stay as they are
  /// through the commit, and a restore or a fork starts it empty.
  Discard,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "class", rename_all = "camelCase")]
pub enum Writes {
  /// Writes are refused.
  ReadOnly,
  /// Writes change the mount's working tree and take effect outside it only
  /// when a commit publishes them as `publish` says, so an abort drops
  /// them. Each write is an [`Effect::Staged`].
  Staged { publish: Publish },
  /// Writes reach the backing store at once and no abort or restore undoes
  /// them. Each write is an [`Effect::Immediate`] with this `idempotent`.
  Immediate { idempotent: bool },
}

/// What a fork of a machine gets of a mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Fork {
  /// The fork and its parent use the same mount, and see each other's
  /// changes.
  Shared,
  /// The fork gets a copy of the mount as it is.
  Copy,
  /// The fork shares the mount's content with its parent until either
  /// writes, and then has its own.
  CopyOnWrite,
  /// The fork gets an empty mount.
  Empty,
}

/// How a mount combines a commit with changes that landed since the commit's
/// base, when two sandboxes write the same mount.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Conflicts {
  /// Only one sandbox writes the mount, so there is nothing to combine. If
  /// two do all the same, they combine as under `LastWriterWins`.
  Private,
  /// Concurrent commits overwrite each other, with no check. A commit
  /// applies its changes to the head as it is: a directory it wrote in that
  /// the head removed comes back, holding what the commit put there. It
  /// still fails with `ESTALE` where combining them wouldn't leave a tree,
  /// such as two directories each moved into the other.
  LastWriterWins,
  /// A commit fails with `ESTALE` if anything it read or wrote changed since
  /// its base. Changes that touch none of that combine.
  ValidateReads,
  /// A commit fails with `ESTALE` if the head has moved at all since its
  /// base.
  FirstCommitWins,
  /// Writers keep from colliding by taking leases outside the commit, so the
  /// commit checks nothing, and combines as under `LastWriterWins`.
  Leases,
  /// Both sides' changes are combined by a three-way merge of file contents,
  /// as git merges: edits to different lines of one file both land, and only
  /// edits that overlap conflict.
  Merge,
}

/// What a mounted filesystem promises about its reads, writes, forks and
/// concurrent commits. The backend declares it, and a program can read it
/// back with [`Request::Mounts`](crate::Request::Mounts).
///
/// The sandbox acts on `writes`: it gives each write the class
/// [`write_effect`](Self::write_effect) names, and a mount with
/// [`Publish::Discard`] is left out of commits. The mount's own commit logic
/// acts on `conflicts`. `reads` and `fork` describe the mount, and nothing
/// in the sandbox reads them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountCaps {
  /// Whether reads see a fixed version or the live backing store.
  pub reads: Isolation,
  /// Whether writes are refused, staged until a commit, or immediate.
  pub writes: Writes,
  /// What a fork of the machine gets of the mount.
  pub fork: Fork,
  /// How a commit combines with changes that landed since its base.
  pub conflicts: Conflicts,
}

impl MountCaps {
  /// A pinned version that never changes: read-only, snapshot reads and
  /// copy-on-write forks.
  pub const IMMUTABLE: Self = Self {
    reads: Isolation::Snapshot,
    writes: Writes::ReadOnly,
    fork: Fork::CopyOnWrite,
    conflicts: Conflicts::Private,
  };

  /// A read-only view of something that changes underneath it, such as a
  /// host directory mounted read-only. Forks share it.
  pub const LIVE_READ_ONLY: Self = Self {
    reads: Isolation::Live,
    writes: Writes::ReadOnly,
    fork: Fork::Shared,
    conflicts: Conflicts::Private,
  };

  /// Private scratch space: writes are staged and every commit keeps them in
  /// the manifest, and a fork gets a copy.
  pub const SCRATCH: Self = Self {
    reads: Isolation::Snapshot,
    writes: Writes::Staged {
      publish: Publish::Manifest,
    },
    fork: Fork::Copy,
    conflicts: Conflicts::Private,
  };

  /// Scratch that no commit or checkpoint keeps: writes are staged, a commit
  /// records no version, and a restore or fork starts it empty.
  pub const TRANSIENT: Self = Self {
    reads: Isolation::Snapshot,
    writes: Writes::Staged {
      publish: Publish::Discard,
    },
    fork: Fork::Empty,
    conflicts: Conflicts::Private,
  };

  /// A versioned store several sandboxes can commit to: staged writes kept
  /// in the manifest, copy-on-write forks, and a commit fails with `ESTALE`
  /// if what it read changed under it.
  pub const VERSIONED: Self = Self {
    reads: Isolation::Snapshot,
    writes: Writes::Staged {
      publish: Publish::Manifest,
    },
    fork: Fork::CopyOnWrite,
    conflicts: Conflicts::ValidateReads,
  };

  /// A store outside the sandbox's control, such as a host directory:
  /// reads are live and writes happen at once, can't be undone and aren't
  /// idempotent, concurrent writers overwrite each other, and forks share
  /// the mount.
  pub const EXTERNAL: Self = Self {
    reads: Isolation::Live,
    writes: Writes::Immediate { idempotent: false },
    fork: Fork::Shared,
    conflicts: Conflicts::LastWriterWins,
  };

  /// Whether the mount is [`Publish::Discard`] scratch, left out of commits.
  pub fn is_transient(self) -> bool {
    matches!(
      self.writes,
      Writes::Staged {
        publish: Publish::Discard
      }
    )
  }

  /// The class of a write to this mount, or `None` if it's read-only.
  pub fn write_effect(self) -> Option<Effect> {
    match self.writes {
      Writes::ReadOnly => None,
      Writes::Staged { .. } => Some(Effect::Staged),
      Writes::Immediate { idempotent } => Some(Effect::Immediate { idempotent }),
    }
  }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MountInfo {
  pub path: String,
  pub caps: MountCaps,
  pub features: MountFeatures,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDescriptor {
  pub name: String,
  pub description: String,
  pub input_schema: serde_json::Value,
  pub output_schema: serde_json::Value,
  pub effects: Vec<Effect>,
  pub default_effect: Effect,
}

impl ToolDescriptor {
  /// A tool that takes and returns objects and describes itself with its
  /// name. The first of `effects` is the default one. Set the other fields
  /// afterwards to say more.
  ///
  /// # Panics
  ///
  /// If `effects` is empty: a tool has at least one.
  pub fn new(name: impl Into<String>, effects: impl Into<Vec<Effect>>) -> Self {
    let name = name.into();
    let effects = effects.into();
    let default_effect = *effects.first().expect("a tool has an effect");
    Self {
      description: name.clone(),
      name,
      input_schema: serde_json::json!({ "type": "object" }),
      output_schema: serde_json::json!({ "type": "object" }),
      effects,
      default_effect,
    }
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExitStatus {
  pub code: i32,
  #[serde(default)]
  pub signal: Option<Signal>,
}
