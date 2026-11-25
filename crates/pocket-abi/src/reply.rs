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
}

/// The accessors that take the reply a caller expects, each named after the
/// kind it wants, and fail with `EIO` on any other.
macro_rules! accessors {
  ($($name:ident -> $type:ty: $pattern:pat => $value:expr;)*) => {
    impl Reply {
      $(
        pub fn $name(self) -> SysResult<$type> {
          match self {
            $pattern => Ok($value),
            other => Err(other.mismatch(stringify!($name))),
          }
        }
      )*
    }
  };
}

accessors! {
  unit -> (): Self::Unit => ();
  bytes -> Vec<u8>: Self::Bytes(bytes) => bytes;
  metadata -> Metadata: Self::Metadata(metadata) => metadata;
  fd -> Fd: Self::Fd(fd) => fd;
  count -> u64: Self::Count(count) => count;
  path -> String: Self::Path(path) => path;
  time -> Timestamp: Self::Time(time) => time;
  entries -> (Vec<DirEntry>, Option<String>): Self::Entries { entries, next } => (entries, next);
  spawned -> (Pid, [Option<Fd>; 3]): Self::Spawned { pid, pipes } => (pid, pipes);
  waited -> Option<(Pid, ExitStatus)>: Self::Waited(waited) => waited;
  json -> serde_json::Value: Self::Json(value) => value;
}
