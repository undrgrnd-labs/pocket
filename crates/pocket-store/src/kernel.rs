//! The kernel's own state in a draft or a checkpoint: the root process's
//! descriptors, the open files and pipes behind them, files deleted while
//! open, and the process's working directory, umask, arguments, environment
//! and exit status. Version 2 also preserves the random generator, clock,
//! process table and effect sequence shared by the sandbox.
//!
//! Without it, a restore builds a fresh process around the engine, with only
//! the standard descriptors. With it, a restore puts the process back as it
//! was, so an engine that holds descriptor numbers in its heap finds the
//! same files, offsets and pipes behind them.
//!
//! [`KernelState::version`] says which layout this is. A draft or checkpoint
//! written before kernel state was saved has none, and restores to a fresh
//! process as before; one with a version this build doesn't know is refused.

use pocket_abi::{ExitStatus, Fd, OpenFlags, Pid, Timestamp};
use pocket_vfs::NodeId;
use serde::{Deserialize, Serialize};

/// The layout of [`KernelState`] this build writes and reads.
pub const KERNEL_STATE_VERSION: u32 = 2;

/// The kernel's state for the processes in a draft or checkpoint: for now,
/// the root process alone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KernelState {
  /// [`KERNEL_STATE_VERSION`] when this was written.
  pub version: u32,
  /// Shared runtime state. Version 1 did not save it.
  #[serde(default, skip_serializing_if = "Option::is_none")]
  pub runtime: Option<RuntimeState>,
  pub processes: Vec<ProcessState>,
  /// The open file table: every open file a process's descriptor refers to,
  /// each once, however many descriptors share it.
  pub files: Vec<FileState>,
  /// Every pipe an open file refers to.
  pub pipes: Vec<PipeState>,
  /// Files whose last name was removed while a descriptor held them, which
  /// no staged tree has.
  pub orphans: Vec<Orphan>,
}

/// Shared state that must advance with an execution checkpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RuntimeState {
  pub entropy: EntropyState,
  pub clock: ClockState,
  pub table: ProcessTableState,
  /// Last sequence allocated to an outbox entry or temporary file.
  pub sequence: u64,
}

/// Randomness policy and, for deterministic guests, the next generator state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "state", rename_all = "camelCase")]
pub enum EntropyState {
  System,
  Seeded(u64),
}

/// The sandbox's clocks when the state was saved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClockState {
  pub realtime: Timestamp,
  pub monotonic: Timestamp,
  pub virtual_time: bool,
}

/// The next pid and every process not yet collected.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessTableState {
  pub next: Pid,
  pub entries: Vec<ProcessEntry>,
}

/// One process in the saved process table.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessEntry {
  pub pid: Pid,
  pub parent: Option<Pid>,
  pub status: Option<ExitStatus>,
}

/// One process's state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProcessState {
  pub pid: Pid,
  /// The working directory, as an absolute path in the sandbox.
  pub cwd: String,
  pub umask: u32,
  pub args: Vec<String>,
  pub environ: Vec<(String, String)>,
  /// The status the process asked to exit with, if it did.
  pub exit: Option<i32>,
  /// Whether the engine has finished and released its descriptors.
  #[serde(default)]
  pub finished: bool,
  /// Its descriptor table, by number.
  pub fds: Vec<Descriptor>,
}

/// A descriptor: its number and the open file it refers to. Descriptors made
/// by `dup` refer to the same open file, so they share its offset. The kernel
/// keeps no flags per descriptor (there's no close-on-exec), so there are
/// none to save.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Descriptor {
  pub fd: Fd,
  /// The [`FileState::id`] of the open file.
  pub file: u64,
}

/// An open file: what it reads and writes, where, and how.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileState {
  pub id: u64,
  pub target: TargetState,
  pub offset: u64,
  pub flags: OpenFlags,
  /// The host's own descriptor that shares this open file, if any: the
  /// sandbox's standard input, output and error, which the root process and
  /// the host's context share from the start. A restore shares the new
  /// sandbox's open file in its place.
  pub host: Option<Fd>,
}

/// What an open file reads and writes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum TargetState {
  /// A file or directory on a mount.
  Node(NodeRef),
  /// One end of a pipe. Open files with the same `end` share one end, which
  /// counts once among the pipe's readers or writers.
  Pipe { pipe: u64, end: u64, side: Side },
  /// `/dev/null`.
  Null,
  /// An end a cutoff severed.
  Severed,
}

/// Which end of a pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum Side {
  Read,
  Write,
}

/// A node on a mount, named so a restore finds it again: by its node id on a
/// mount whose ids survive a restore ([`FileSystem::stable_ids`]), by its
/// path otherwise, or as one of the [orphans](KernelState::orphans) if its
/// last name was removed.
///
/// [`FileSystem::stable_ids`]: pocket_vfs::FileSystem::stable_ids
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NodeRef {
  /// The mount's path.
  pub mount: String,
  /// The node's id on that mount when it was saved.
  pub node: NodeId,
  /// The node's absolute path in the sandbox, for a mount whose node ids
  /// don't survive a restore.
  pub path: Option<String>,
  /// The [`Orphan::id`] that holds the node's contents, for a node with no
  /// name left.
  pub orphan: Option<u64>,
}

/// A pipe: what's buffered in it, how many ends it had, and whether it's one
/// of the sandbox's standard streams.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PipeState {
  pub id: u64,
  /// The bytes written and not yet read: at most
  /// 64 KiB, the pipe's capacity.
  #[serde(with = "base64")]
  pub bytes: Vec<u8>,
  /// How many read ends it had, the host's among them.
  pub readers: usize,
  /// How many write ends it had, the host's among them.
  pub writers: usize,
  /// The standard stream this pipe is, 0, 1 or 2, if it's one: the host holds
  /// its other end, and a restore uses the new sandbox's pipe for it, with
  /// these bytes in it.
  pub stdio: Option<Fd>,
}

/// A file whose last name was removed while a descriptor held it. A restore
/// makes a new nameless node with these contents on the same mount.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Orphan {
  pub id: u64,
  /// The mount's path.
  pub mount: String,
  pub mode: u32,
  pub modified: Timestamp,
  #[serde(with = "base64")]
  pub bytes: Vec<u8>,
}

/// Bytes as standard base64 text, so they don't take four times their size
/// in JSON.
pub mod base64 {
  use serde::{Deserialize, Deserializer, Serializer, de};

  const ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

  pub(super) fn serialize<S: Serializer>(
    bytes: &[u8],
    serializer: S,
  ) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(&encode(bytes))
  }

  pub(super) fn deserialize<'de, D: Deserializer<'de>>(
    deserializer: D,
  ) -> Result<Vec<u8>, D::Error> {
    let text = String::deserialize(deserializer)?;
    decode(&text).ok_or_else(|| de::Error::custom("invalid base64"))
  }

  /// `bytes` as standard base64, padded.
  pub fn encode(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
      let word = chunk.iter().enumerate().fold(0_u32, |word, (index, byte)| {
        word | u32::from(*byte) << (16 - 8 * index)
      });
      for index in 0..4 {
        if index <= chunk.len() {
          text.push(char::from(
            ALPHABET[(word >> (18 - 6 * index)) as usize & 63],
          ));
        } else {
          text.push('=');
        }
      }
    }
    text
  }

  /// The bytes standard base64 `text` holds, or `None` if it isn't base64.
  pub fn decode(text: &str) -> Option<Vec<u8>> {
    let text = text.trim_end_matches('=').as_bytes();
    let mut bytes = Vec::with_capacity(text.len() * 3 / 4);
    for chunk in text.chunks(4) {
      if chunk.len() == 1 {
        return None;
      }
      let mut word = 0_u32;
      for (index, symbol) in chunk.iter().enumerate() {
        let value = ALPHABET.iter().position(|letter| letter == symbol)?;
        word |= u32::try_from(value).ok()? << (18 - 6 * index);
      }
      for index in 0..chunk.len() - 1 {
        bytes.push(word.to_be_bytes()[1 + index]);
      }
    }
    Some(bytes)
  }
}

#[cfg(test)]
mod tests {
  use super::base64::{decode, encode};

  #[test]
  fn base64_round_trips_every_length() {
    let data: Vec<u8> = (0..=255).collect();
    for length in 0..40 {
      let bytes = &data[200 - length..200];
      let text = encode(bytes);
      assert_eq!(text.len() % 4, 0);
      assert_eq!(decode(&text).as_deref(), Some(bytes), "{text}");
    }
    assert_eq!(encode(b"Man"), "TWFu");
    assert_eq!(encode(b"Ma"), "TWE=");
    assert_eq!(decode("TQ=="), Some(b"M".to_vec()));
    assert_eq!(decode("T"), None);
  }
}
