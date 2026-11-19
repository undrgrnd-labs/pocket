use serde::{Deserialize, Serialize};

use crate::errno::{SysError, SysResult};
use crate::types::{
  DirEntry, ExitStatus, Fd, Interest, Metadata, MountInfo, Pid, Timestamp, ToolDescriptor,
};

/// What a call that succeeded returns. Each [`Request`](crate::Request)
/// answers with one kind of reply, such as `Metadata` for a `stat` or `Fd`
/// for an `open`. The accessors, such as [`fd`](Self::fd), take the kind the
/// caller expects and fail with `EIO` if it got another.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "reply", content = "value", rename_all = "camelCase")]
pub enum Reply {
  Unit,
  Metadata(Metadata),
  Entries {
    entries: Vec<DirEntry>,
    next: Option<String>,
  },
  Path(String),
  Bytes(#[serde(with = "crate::buffers")] Vec<u8>),
  Count(u64),
  Fd(Fd),
  Pipe {
    read: Fd,
    write: Fd,
  },
  Ready(Vec<(Fd, Interest)>),
  Mounts(Vec<MountInfo>),
  Response {
    status: u16,
    headers: Vec<(String, String)>,
    #[serde(with = "crate::buffers")]
    body: Vec<u8>,
  },
  Head {
    status: u16,
    headers: Vec<(String, String)>,
  },
  Time(Timestamp),
  Strings(Vec<String>),
  Pairs(Vec<(String, String)>),
  Mask(u32),
  Pid(Pid),
  Spawned {
    pid: Pid,
    pipes: [Option<Fd>; 3],
  },
  Waited(Option<(Pid, ExitStatus)>),
  Json(serde_json::Value),
  Tools(Vec<ToolDescriptor>),
}

impl Reply {
  fn mismatch(&self, wanted: &str) -> SysError {
    SysError::io(format!("expected a {wanted} reply, got {self:?}"))
  }

  pub fn unit(self) -> SysResult<()> {
    match self {
      Self::Unit => Ok(()),
      other => Err(other.mismatch("unit")),
    }
  }

  pub fn bytes(self) -> SysResult<Vec<u8>> {
    match self {
      Self::Bytes(bytes) => Ok(bytes),
      other => Err(other.mismatch("bytes")),
    }
  }

  pub fn metadata(self) -> SysResult<Metadata> {
    match self {
      Self::Metadata(metadata) => Ok(metadata),
      other => Err(other.mismatch("metadata")),
    }
  }

  pub fn fd(self) -> SysResult<Fd> {
    match self {
      Self::Fd(fd) => Ok(fd),
      other => Err(other.mismatch("fd")),
    }
  }

  pub fn count(self) -> SysResult<u64> {
    match self {
      Self::Count(count) => Ok(count),
      other => Err(other.mismatch("count")),
    }
  }

  pub fn path(self) -> SysResult<String> {
    match self {
      Self::Path(path) => Ok(path),
      other => Err(other.mismatch("path")),
    }
  }

  pub fn time(self) -> SysResult<Timestamp> {
    match self {
      Self::Time(time) => Ok(time),
      other => Err(other.mismatch("time")),
    }
  }

  pub fn entries(self) -> SysResult<(Vec<DirEntry>, Option<String>)> {
    match self {
      Self::Entries { entries, next } => Ok((entries, next)),
      other => Err(other.mismatch("entries")),
    }
  }

  pub fn spawned(self) -> SysResult<(Pid, [Option<Fd>; 3])> {
    match self {
      Self::Spawned { pid, pipes } => Ok((pid, pipes)),
      other => Err(other.mismatch("spawned")),
    }
  }

  pub fn waited(self) -> SysResult<Option<(Pid, ExitStatus)>> {
    match self {
      Self::Waited(waited) => Ok(waited),
      other => Err(other.mismatch("waited")),
    }
  }

  pub fn json(self) -> SysResult<serde_json::Value> {
    match self {
      Self::Json(value) => Ok(value),
      other => Err(other.mismatch("json")),
    }
  }
}
