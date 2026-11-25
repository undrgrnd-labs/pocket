use serde::{Deserialize, Serialize};

use crate::mode;
use crate::types::{
  AccessMode, AttrTarget, Body, CallId, Clock, Effect, Fd, Half, Interest, LockKind,
  OpenFlags, PathRef, Pid, RemoveKind, RenameMode, ResponseMode, Signal, Stdio, TimeSet,
  Timestamp, Whence,
};

/// The entries a `Readdir` returns when it doesn't say how many it wants, and
/// what callers that list a whole directory ask for a page at a time.
pub const READDIR_PAGE: u32 = 1024;

/// The most one `Read` asks for when a caller reads a stream through to its
/// end.
pub const READ_CHUNK: u32 = 1 << 16;

/// One call from a program to its kernel: a file system operation, an
/// operation on a descriptor, a fetch, a clock or random read, a process
/// operation, or a call to a tool the host provides. Submit one with
/// [`Kernel::submit`](crate::Kernel::submit) or
/// [`Kernel::block`](crate::Kernel::block); the answer is a
/// [`Reply`](crate::Reply) of the kind the operation returns.
///
/// Each variant has a numeric [`opcode`](Self::opcode) and a
/// [`name`](Self::name), and serializes as JSON with the name in `op`:
/// `{"op": "stat", "path": "/a"}`. A path is a [`PathRef`] and relative to
/// its `at` descriptor if it has one. Fields with a default may be left out.
///
/// What a call does to the outside world is its [`Effect`] class. File
/// system calls take theirs from the mount they reach, and a [`Fetch`] or
/// [`Call`] may name one.
///
/// [`Fetch`]: Request::Fetch
/// [`Call`]: Request::Call
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum Request {
  /// Cancels the call `call`, which was submitted earlier and hasn't
  /// completed. The call then completes with `ECANCELED`.
  Cancel {
    call: CallId,
  },
  Stat {
    path: PathRef,
    #[serde(default = "yes")]
    follow: bool,
  },
  Readdir {
    path: PathRef,
    #[serde(default)]
    cursor: Option<String>,
    #[serde(default = "page")]
    limit: u32,
  },
  Mkdir {
    path: PathRef,
    #[serde(default)]
    recursive: bool,
    #[serde(default = "directory_mode")]
    mode: u32,
  },
  Remove {
    path: PathRef,
    kind: RemoveKind,
  },
  Rename {
    from: PathRef,
    to: PathRef,
    #[serde(default)]
    mode: RenameMode,
  },
  Copy {
    from: PathRef,
    to: PathRef,
    #[serde(default)]
    recursive: bool,
    #[serde(default)]
    no_replace: bool,
  },
  Symlink {
    target: String,
    path: PathRef,
  },
  Readlink {
    path: PathRef,
  },
  Link {
    existing: PathRef,
    new: PathRef,
  },
  SetAttr {
    target: AttrTarget,
    #[serde(default)]
    mode: Option<u32>,
    #[serde(default)]
    atime: Option<TimeSet>,
    #[serde(default)]
    mtime: Option<TimeSet>,
    #[serde(default)]
    size: Option<u64>,
  },
  Access {
    path: PathRef,
    #[serde(default)]
    mode: AccessMode,
  },
  ReadFile {
    path: PathRef,
    #[serde(default)]
    max: Option<u64>,
  },
  WriteFile {
    path: PathRef,
    #[serde(with = "crate::buffers")]
    data: Vec<u8>,
    #[serde(default = "write_flags")]
    flags: OpenFlags,
    #[serde(default = "file_mode")]
    mode: u32,
    #[serde(default)]
    atomic: bool,
  },
  Mounts,
  Watch {
    path: PathRef,
    #[serde(default)]
    recursive: bool,
  },
  /// Reads or sets a named control on the mount that holds `path`, such as
  /// `git.commit.message`. Without a `value` it reads the current one;
  /// with one it sets it. Names and values mean whatever the mount's backend
  /// says they mean, and a backend that doesn't know a name returns `ENOSYS`.
  Control {
    path: PathRef,
    name: String,
    #[serde(default)]
    value: Option<serde_json::Value>,
  },
  Open {
    path: PathRef,
    #[serde(default = "OpenFlags::read_only")]
    flags: OpenFlags,
    #[serde(default = "file_mode")]
    mode: u32,
  },
  Close {
    fd: Fd,
  },
  Read {
    fd: Fd,
    #[serde(default)]
    offset: Option<u64>,
    len: u32,
  },
  Write {
    fd: Fd,
    #[serde(default)]
    offset: Option<u64>,
    #[serde(with = "crate::buffers")]
    data: Vec<u8>,
  },
  Seek {
    fd: Fd,
    whence: Whence,
    delta: i64,
  },
  Fstat {
    fd: Fd,
  },
  Sync {
    fd: Fd,
    #[serde(default)]
    data_only: bool,
  },
  Dup {
    fd: Fd,
    #[serde(default)]
    to: Option<Fd>,
  },
  Pipe,
  Poll {
    interests: Vec<(Fd, Interest)>,
    #[serde(default)]
    deadline: Option<Timestamp>,
  },
  Shutdown {
    fd: Fd,
    how: Half,
  },
  Lock {
    fd: Fd,
    kind: LockKind,
    #[serde(default)]
    range: Option<(u64, u64)>,
    #[serde(default)]
    wait: bool,
  },
  Unlock {
    fd: Fd,
    #[serde(default)]
    range: Option<(u64, u64)>,
  },
  /// An HTTP request. `effect`, if set, asks for a class other than the one
  /// the method has by default: `GET`, `HEAD` and `OPTIONS` are
  /// [`Effect::LIVE_READ`], `PUT` and `DELETE` are idempotent `Immediate`,
  /// other methods are non-idempotent `Immediate`, and `TRACE` and `CONNECT`
  /// are refused. It can ask for a class above the default but not
  /// `Staged`. A staged fetch is not sent: its reply is `202` with no body,
  /// and the request waits in the outbox.
  Fetch {
    method: String,
    url: String,
    #[serde(default)]
    headers: Vec<(String, String)>,
    #[serde(default = "empty")]
    body: Body,
    #[serde(default)]
    response: ResponseMode,
    #[serde(default)]
    effect: Option<Effect>,
  },
  FetchHead {
    fd: Fd,
  },
  Now {
    #[serde(default)]
    clock: Clock,
  },
  Sleep {
    until: Timestamp,
  },
  Random {
    len: u32,
  },
  Args,
  Environ,
  Cwd,
  Chdir {
    path: PathRef,
  },
  Umask {
    #[serde(default)]
    mask: Option<u32>,
  },
  Spawn {
    program: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: Vec<(String, String)>,
    #[serde(default)]
    cwd: Option<String>,
    stdio: [Stdio; 3],
    #[serde(default)]
    fds: Vec<(Fd, Fd)>,
  },
  Wait {
    #[serde(default)]
    pid: Option<Pid>,
    #[serde(default)]
    no_hang: bool,
  },
  Kill {
    pid: Pid,
    signal: Signal,
  },
  Exit {
    code: i32,
  },
  Yield,
  /// Calls the host's tool `name` with JSON `arguments`, and replies with
  /// the tool's JSON result. `effect`, if set, must be one the tool's
  /// descriptor lists; otherwise the tool's default applies.
  Call {
    name: String,
    #[serde(default)]
    arguments: serde_json::Value,
    #[serde(default)]
    effect: Option<Effect>,
  },
  List {
    #[serde(default)]
    namespace: Option<String>,
  },
}

fn yes() -> bool {
  true
}

fn page() -> u32 {
  READDIR_PAGE
}

fn directory_mode() -> u32 {
  mode::CREATE_DIR
}

fn file_mode() -> u32 {
  mode::CREATE_FILE
}

fn empty() -> Body {
  Body::Empty
}

fn write_flags() -> OpenFlags {
  OpenFlags::create_truncate()
}

impl Request {
  /// Reads the whole file at `path`.
  pub fn read_file(path: impl Into<PathRef>) -> Self {
    Self::ReadFile {
      path: path.into(),
      max: None,
    }
  }

  /// Replaces the file at `path`, creating it with mode `0o644` if it's
  /// missing, in place rather than through a rename.
  pub fn write_file(path: impl Into<PathRef>, data: impl Into<Vec<u8>>) -> Self {
    Self::WriteFile {
      path: path.into(),
      data: data.into(),
      flags: OpenFlags::create_truncate(),
      mode: mode::FILE,
      atomic: false,
    }
  }

  /// About how many bytes of guest data the request keeps in host memory
  /// for as long as the call is in flight: a write's or a file write's data;
  /// a fetch's URL, headers and body; a tool call's arguments and a
  /// control's value; and a spawn's program, arguments and environment.
  /// Paths and other small fields aren't counted.
  pub fn payload_bytes(&self) -> usize {
    let pairs = |pairs: &[(String, String)]| -> usize {
      pairs
        .iter()
        .map(|(name, value)| name.len() + value.len())
        .sum()
    };
    match self {
      Self::Write { data, .. } | Self::WriteFile { data, .. } => data.len(),
      Self::Fetch {
        method,
        url,
        headers,
        body,
        ..
      } => {
        let body = match body {
          Body::Bytes(data) => data.len(),
          _ => 0,
        };
        method.len() + url.len() + pairs(headers) + body
      }
      Self::Call {
        name, arguments, ..
      } => name.len() + json_bytes(arguments),
      Self::Control { name, value, .. } => {
        name.len() + value.as_ref().map_or(0, json_bytes)
      }
      Self::Spawn {
        program, args, env, ..
      } => program.len() + args.iter().map(String::len).sum::<usize>() + pairs(env),
      _ => 0,
    }
  }

  /// How deeply the JSON values the request carries nest: a tool call's
  /// arguments and a control's value. See [`json_nesting`].
  pub fn nesting(&self) -> usize {
    match self {
      Self::Call { arguments, .. } => json_nesting(arguments),
      Self::Control {
        value: Some(value), ..
      } => json_nesting(value),
      _ => 0,
    }
  }

  pub fn opcode(&self) -> u16 {
    match self {
      Self::Cancel { .. } => 0x0001,
      Self::Stat { .. } => 0x0101,
      Self::Readdir { .. } => 0x0102,
      Self::Mkdir { .. } => 0x0103,
      Self::Remove { .. } => 0x0104,
      Self::Rename { .. } => 0x0105,
      Self::Copy { .. } => 0x0106,
      Self::Symlink { .. } => 0x0107,
      Self::Readlink { .. } => 0x0108,
      Self::Link { .. } => 0x0109,
      Self::SetAttr { .. } => 0x010A,
      Self::Access { .. } => 0x010B,
      Self::ReadFile { .. } => 0x010C,
      Self::WriteFile { .. } => 0x010D,
      Self::Mounts => 0x010E,
      Self::Watch { .. } => 0x010F,
      Self::Control { .. } => 0x0110,
      Self::Open { .. } => 0x0201,
      Self::Close { .. } => 0x0202,
      Self::Read { .. } => 0x0203,
      Self::Write { .. } => 0x0204,
      Self::Seek { .. } => 0x0205,
      Self::Fstat { .. } => 0x0206,
      Self::Sync { .. } => 0x0207,
      Self::Dup { .. } => 0x0208,
      Self::Pipe => 0x0209,
      Self::Poll { .. } => 0x020A,
      Self::Shutdown { .. } => 0x020B,
      Self::Lock { .. } => 0x020C,
      Self::Unlock { .. } => 0x020D,
      Self::Fetch { .. } => 0x0301,
      Self::FetchHead { .. } => 0x0302,
      Self::Now { .. } => 0x0401,
      Self::Sleep { .. } => 0x0402,
      Self::Random { .. } => 0x0501,
      Self::Args => 0x0601,
      Self::Environ => 0x0602,
      Self::Cwd => 0x0603,
      Self::Chdir { .. } => 0x0604,
      Self::Umask { .. } => 0x0605,
      Self::Spawn { .. } => 0x0701,
      Self::Wait { .. } => 0x0702,
      Self::Kill { .. } => 0x0703,
      Self::Exit { .. } => 0x0704,
      Self::Yield => 0x0705,
      Self::Call { .. } => 0x0801,
      Self::List { .. } => 0x0802,
    }
  }

  pub fn name(&self) -> &'static str {
    match self {
      Self::Cancel { .. } => "cancel",
      Self::Stat { .. } => "stat",
      Self::Readdir { .. } => "readdir",
      Self::Mkdir { .. } => "mkdir",
      Self::Remove { .. } => "remove",
      Self::Rename { .. } => "rename",
      Self::Copy { .. } => "copy",
      Self::Symlink { .. } => "symlink",
      Self::Readlink { .. } => "readlink",
      Self::Link { .. } => "link",
      Self::SetAttr { .. } => "setAttr",
      Self::Access { .. } => "access",
      Self::ReadFile { .. } => "readFile",
      Self::WriteFile { .. } => "writeFile",
      Self::Mounts => "mounts",
      Self::Watch { .. } => "watch",
      Self::Control { .. } => "control",
      Self::Open { .. } => "open",
      Self::Close { .. } => "close",
      Self::Read { .. } => "read",
      Self::Write { .. } => "write",
      Self::Seek { .. } => "seek",
      Self::Fstat { .. } => "fstat",
      Self::Sync { .. } => "sync",
      Self::Dup { .. } => "dup",
      Self::Pipe => "pipe",
      Self::Poll { .. } => "poll",
      Self::Shutdown { .. } => "shutdown",
      Self::Lock { .. } => "lock",
      Self::Unlock { .. } => "unlock",
      Self::Fetch { .. } => "fetch",
      Self::FetchHead { .. } => "fetchHead",
      Self::Now { .. } => "now",
      Self::Sleep { .. } => "sleep",
      Self::Random { .. } => "random",
      Self::Args => "args",
      Self::Environ => "environ",
      Self::Cwd => "cwd",
      Self::Chdir { .. } => "chdir",
      Self::Umask { .. } => "umask",
      Self::Spawn { .. } => "spawn",
      Self::Wait { .. } => "wait",
      Self::Kill { .. } => "kill",
      Self::Exit { .. } => "exit",
      Self::Yield => "yield",
      Self::Call { .. } => "call",
      Self::List { .. } => "list",
    }
  }
}

/// How deeply `value` nests arrays and objects: 0 for a scalar, 1 for `[]`,
/// as [`buffers::nesting`](crate::buffers::nesting) counts its text. It
/// walks without recursing, so a value built on the host however deep can't
/// overflow the stack.
pub fn json_nesting(value: &serde_json::Value) -> usize {
  use serde_json::Value;
  let mut deepest = 0;
  let mut stack = vec![(value, 0_usize)];
  while let Some((value, depth)) = stack.pop() {
    let children: Box<dyn Iterator<Item = &Value>> = match value {
      Value::Array(items) => Box::new(items.iter()),
      Value::Object(map) => Box::new(map.values()),
      _ => continue,
    };
    deepest = deepest.max(depth + 1);
    stack.extend(children.map(|child| (child, depth + 1)));
  }
  deepest
}

/// About how many bytes of host memory a JSON `value` takes: its strings,
/// and a [`Value`](serde_json::Value) for every element of its arrays and
/// objects. Like [`json_nesting`] it walks without recursing.
pub fn json_bytes(value: &serde_json::Value) -> usize {
  use serde_json::Value;
  let slot = size_of::<Value>();
  let mut bytes = 0_usize;
  let mut stack = vec![value];
  while let Some(value) = stack.pop() {
    bytes = bytes.saturating_add(match value {
      Value::Null | Value::Bool(_) | Value::Number(_) => 0,
      Value::String(text) => text.len(),
      Value::Array(items) => {
        stack.extend(items);
        items.len().saturating_mul(slot)
      }
      Value::Object(map) => {
        stack.extend(map.values());
        map
          .keys()
          .map(|key| {
            slot
              .saturating_add(size_of::<String>())
              .saturating_add(key.len())
          })
          .fold(0, usize::saturating_add)
      }
    });
  }
  bytes
}
