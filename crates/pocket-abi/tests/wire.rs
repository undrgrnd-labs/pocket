//! Golden wire vectors: one example of every `Request` and `Reply` variant, as
//! the JSON header and attached buffers that cross `pocket_v1`. A host written
//! in another language (the browser host) can test against `wire.json`, and a
//! change to a serde attribute that alters the wire shows up here as a diff.
//!
//! Run with `POCKET_BLESS=1` to rewrite `wire.json` after a deliberate change.

use std::fmt::Write as _;
use std::path::PathBuf;

use pocket_abi::{
  AccessMode, AttrTarget, Body, Clock, DirEntry, Effect, Errno, ExitStatus, Half,
  Interest, Isolation, Kind, LockKind, Metadata, MountCaps, MountFeatures, MountInfo,
  OpenFlags, PathRef, RemoveKind, RenameMode, Reply, Request, ResponseMode, Signal,
  Stdio, SysError, SysResult, TimeSet, Timestamp, ToolDescriptor, Whence, buffers,
};
use serde::Serialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

fn path(path: &str) -> PathRef {
  path.into()
}

fn at(fd: u32, path: &str) -> PathRef {
  PathRef {
    at: Some(fd),
    path: path.to_owned(),
  }
}

const STAMP: Timestamp = Timestamp {
  seconds: 1_700_000_000,
  nanos: 5,
};

/// One example of each request, in declaration order.
#[allow(clippy::too_many_lines, reason = "one entry per variant")]
fn requests() -> Vec<Request> {
  vec![
    Request::Cancel { call: 7 },
    Request::Stat {
      path: path("/a"),
      follow: false,
    },
    Request::Readdir {
      path: path("/"),
      cursor: Some("b".to_owned()),
      limit: 16,
    },
    Request::Mkdir {
      path: path("/d"),
      recursive: true,
      mode: 0o755,
    },
    Request::Remove {
      path: path("/d"),
      kind: RemoveKind::Recursive,
    },
    Request::Rename {
      from: path("/a"),
      to: path("/b"),
      mode: RenameMode::NoReplace,
    },
    Request::Copy {
      from: path("/a"),
      to: path("/c"),
      recursive: false,
      no_replace: true,
    },
    Request::Symlink {
      target: "a".to_owned(),
      path: path("/l"),
    },
    Request::Readlink { path: path("/l") },
    Request::Link {
      existing: path("/a"),
      new: path("/h"),
    },
    Request::SetAttr {
      target: AttrTarget::Path {
        path: path("/a"),
        follow: true,
      },
      mode: Some(0o600),
      atime: Some(TimeSet::Now),
      mtime: Some(TimeSet::At(STAMP)),
      size: Some(0),
    },
    Request::Access {
      path: path("/a"),
      mode: AccessMode {
        read: true,
        write: false,
        execute: true,
      },
    },
    Request::ReadFile {
      path: at(3, "a"),
      max: Some(1024),
    },
    Request::WriteFile {
      path: path("/a"),
      data: b"hello".to_vec(),
      flags: OpenFlags {
        write: true,
        create: true,
        append: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
      atomic: true,
    },
    Request::Mounts,
    Request::Watch {
      path: path("/"),
      recursive: true,
    },
    Request::Control {
      path: path("/repo"),
      name: "git.commit.message".to_owned(),
      value: Some(json!("Land the parser").into()),
    },
    Request::Open {
      path: path("/a"),
      flags: OpenFlags::read_only(),
      mode: 0o666,
    },
    Request::Close { fd: 4 },
    Request::Read {
      fd: 4,
      offset: Some(10),
      len: 512,
    },
    Request::Write {
      fd: 1,
      offset: None,
      data: vec![0, 1, 255],
    },
    Request::Seek {
      fd: 4,
      whence: Whence::End,
      delta: -2,
    },
    Request::Fstat { fd: 4 },
    Request::Sync {
      fd: 4,
      data_only: true,
    },
    Request::Dup { fd: 4, to: Some(9) },
    Request::Pipe,
    Request::Poll {
      interests: vec![(0, Interest::Readable), (1, Interest::Writable)],
      deadline: Some(STAMP),
    },
    Request::Shutdown {
      fd: 5,
      how: Half::Write,
    },
    Request::Lock {
      fd: 4,
      kind: LockKind::Exclusive,
      range: Some((0, 100)),
      wait: true,
    },
    Request::Unlock { fd: 4, range: None },
    Request::Fetch {
      method: "POST".to_owned(),
      url: "https://example.com/items".to_owned(),
      headers: vec![("content-type".to_owned(), "application/json".to_owned())],
      body: Body::Bytes(b"{}".to_vec()),
      response: ResponseMode::Stream,
      effect: Some(Effect::Immediate { idempotent: false }),
    },
    Request::FetchHead { fd: 6 },
    Request::Now {
      clock: Clock::Monotonic,
    },
    Request::Sleep { until: STAMP },
    Request::Random { len: 32 },
    Request::Args,
    Request::Environ,
    Request::Cwd,
    Request::Chdir { path: path("/d") },
    Request::Umask { mask: Some(0o022) },
    Request::Spawn {
      program: "jq".to_owned(),
      args: vec![".".to_owned()],
      env: vec![("PATH".to_owned(), "/usr/bin".to_owned())],
      cwd: Some("/d".to_owned()),
      stdio: [Stdio::Pipe, Stdio::Fd(7), Stdio::Null],
      fds: vec![(3, 8)],
    },
    Request::Wait {
      pid: Some(2),
      no_hang: true,
    },
    Request::Kill {
      pid: 2,
      signal: Signal::Term,
    },
    Request::Exit { code: 3 },
    Request::Yield,
    Request::Call {
      name: "search".to_owned(),
      arguments: json!({ "query": "pocket" }).into(),
      effect: Some(Effect::Read {
        isolation: Isolation::Snapshot,
      }),
    },
    Request::List {
      namespace: Some("tools".to_owned()),
    },
  ]
}

/// Each request variant's position. There's no wildcard, so a new variant
/// fails to compile here until it gets an arm, a count and a vector.
const REQUESTS: usize = 47;

fn request_index(request: &Request) -> usize {
  match request {
    Request::Cancel { .. } => 0,
    Request::Stat { .. } => 1,
    Request::Readdir { .. } => 2,
    Request::Mkdir { .. } => 3,
    Request::Remove { .. } => 4,
    Request::Rename { .. } => 5,
    Request::Copy { .. } => 6,
    Request::Symlink { .. } => 7,
    Request::Readlink { .. } => 8,
    Request::Link { .. } => 9,
    Request::SetAttr { .. } => 10,
    Request::Access { .. } => 11,
    Request::ReadFile { .. } => 12,
    Request::WriteFile { .. } => 13,
    Request::Mounts => 14,
    Request::Watch { .. } => 15,
    Request::Control { .. } => 16,
    Request::Open { .. } => 17,
    Request::Close { .. } => 18,
    Request::Read { .. } => 19,
    Request::Write { .. } => 20,
    Request::Seek { .. } => 21,
    Request::Fstat { .. } => 22,
    Request::Sync { .. } => 23,
    Request::Dup { .. } => 24,
    Request::Pipe => 25,
    Request::Poll { .. } => 26,
    Request::Shutdown { .. } => 27,
    Request::Lock { .. } => 28,
    Request::Unlock { .. } => 29,
    Request::Fetch { .. } => 30,
    Request::FetchHead { .. } => 31,
    Request::Now { .. } => 32,
    Request::Sleep { .. } => 33,
    Request::Random { .. } => 34,
    Request::Args => 35,
    Request::Environ => 36,
    Request::Cwd => 37,
    Request::Chdir { .. } => 38,
    Request::Umask { .. } => 39,
    Request::Spawn { .. } => 40,
    Request::Wait { .. } => 41,
    Request::Kill { .. } => 42,
    Request::Exit { .. } => 43,
    Request::Yield => 44,
    Request::Call { .. } => 45,
    Request::List { .. } => 46,
  }
}

fn metadata() -> Metadata {
  Metadata {
    kind: Kind::File,
    size: 5,
    mode: 0o644,
    ino: 12,
    dev: 1,
    nlink: 1,
    uid: 1000,
    gid: 1000,
    modified: STAMP,
    changed: STAMP,
    accessed: None,
    version: Some("v1".to_owned()),
  }
}

/// One example of each reply, in declaration order.
fn replies() -> Vec<Reply> {
  vec![
    Reply::Unit,
    Reply::Metadata(metadata()),
    Reply::Entries {
      entries: vec![DirEntry {
        name: "a".to_owned(),
        kind: Kind::Directory,
      }],
      next: Some("a".to_owned()),
    },
    Reply::Path("/a".to_owned()),
    Reply::Bytes(b"hello".to_vec()),
    Reply::Count(5),
    Reply::Fd(4),
    Reply::Pipe { read: 3, write: 4 },
    Reply::Ready(vec![(3, Interest::Readable)]),
    Reply::Mounts(vec![MountInfo {
      path: "/".to_owned(),
      caps: MountCaps::SCRATCH,
      features: MountFeatures::default(),
    }]),
    Reply::Response {
      status: 200,
      headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
      body: b"ok".to_vec(),
    },
    Reply::Head {
      status: 404,
      headers: Vec::new(),
    },
    Reply::Time(STAMP),
    Reply::Strings(vec!["jq".to_owned(), ".".to_owned()]),
    Reply::Pairs(vec![("HOME".to_owned(), "/".to_owned())]),
    Reply::Mask(0o022),
    Reply::Pid(2),
    Reply::Spawned {
      pid: 2,
      pipes: [Some(3), None, Some(5)],
    },
    Reply::Waited(Some((
      2,
      ExitStatus {
        code: 143,
        signal: Some(Signal::Term),
      },
    ))),
    Reply::Json(json!({ "ok": true }).into()),
    Reply::Tools(vec![ToolDescriptor {
      name: "search".to_owned(),
      description: "Search the index".to_owned(),
      input_schema: json!({ "type": "object" }),
      output_schema: json!({ "type": "array" }),
      effects: vec![Effect::Pure, Effect::Staged],
      default_effect: Effect::Pure,
    }]),
  ]
}

const REPLIES: usize = 21;

fn reply_index(reply: &Reply) -> usize {
  match reply {
    Reply::Unit => 0,
    Reply::Metadata(_) => 1,
    Reply::Entries { .. } => 2,
    Reply::Path(_) => 3,
    Reply::Bytes(_) => 4,
    Reply::Count(_) => 5,
    Reply::Fd(_) => 6,
    Reply::Pipe { .. } => 7,
    Reply::Ready(_) => 8,
    Reply::Mounts(_) => 9,
    Reply::Response { .. } => 10,
    Reply::Head { .. } => 11,
    Reply::Time(_) => 12,
    Reply::Strings(_) => 13,
    Reply::Pairs(_) => 14,
    Reply::Mask(_) => 15,
    Reply::Pid(_) => 16,
    Reply::Spawned { .. } => 17,
    Reply::Waited(_) => 18,
    Reply::Json(_) => 19,
    Reply::Tools(_) => 20,
  }
}

/// What a guest receives for a call: the reply, or an errno with a message.
fn results() -> Vec<SysResult<Reply>> {
  vec![
    Ok(Reply::Bytes(b"data".to_vec())),
    Err(SysError::new(Errno::Enoent, "/missing: no such file")),
  ]
}

fn hex(bytes: &[u8]) -> String {
  bytes.iter().fold(String::new(), |mut out, byte| {
    let _ = write!(out, "{byte:02x}");
    out
  })
}

fn unhex(text: &str) -> Vec<u8> {
  (0..text.len())
    .step_by(2)
    .map(|at| u8::from_str_radix(&text[at..at + 2], 16).expect("hex"))
    .collect()
}

/// A value's wire form, labelled with `name`, or with its `reply` tag.
fn vector<T: Serialize>(name: Option<&str>, value: &T) -> Value {
  let (header, attached) = buffers::encode(value).expect("encode");
  let header: Value = serde_json::from_slice(&header).expect("header is JSON");
  let name = name.map_or_else(|| header["reply"].clone(), Value::from);
  json!({
    "name": name,
    "header": header,
    "buffers": attached.iter().map(|buffer| hex(buffer)).collect::<Vec<_>>(),
  })
}

fn decoded<T: DeserializeOwned>(vector: &Value) -> T {
  let header = serde_json::to_vec(&vector["header"]).expect("header");
  let attached = vector["buffers"]
    .as_array()
    .expect("buffers")
    .iter()
    .map(|buffer| unhex(buffer.as_str().expect("hex string")))
    .collect();
  buffers::decode(&header, attached).expect("decode")
}

fn rendered() -> Value {
  json!({
    "requests": requests()
      .iter()
      .map(|request| vector(Some(request.name()), request))
      .collect::<Vec<_>>(),
    "replies": replies().iter().map(|reply| vector(None, reply)).collect::<Vec<_>>(),
    "results": results()
      .iter()
      .map(|result| vector(Some(if result.is_ok() { "ok" } else { "err" }), result))
      .collect::<Vec<_>>(),
  })
}

fn fixture() -> PathBuf {
  PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/wire.json")
}

#[test]
fn every_variant_has_exactly_one_vector() {
  let mut seen: Vec<usize> = requests().iter().map(request_index).collect();
  seen.sort_unstable();
  assert_eq!(seen, (0..REQUESTS).collect::<Vec<_>>(), "requests");
  let mut seen: Vec<usize> = replies().iter().map(reply_index).collect();
  seen.sort_unstable();
  assert_eq!(seen, (0..REPLIES).collect::<Vec<_>>(), "replies");
}

#[test]
fn the_wire_matches_the_checked_in_vectors() {
  let mut rendered = serde_json::to_string_pretty(&rendered()).expect("render");
  rendered.push('\n');
  if std::env::var_os("POCKET_BLESS").is_some() {
    std::fs::write(fixture(), &rendered).expect("write the vectors");
    return;
  }
  let expected = std::fs::read_to_string(fixture()).expect("read tests/wire.json");
  assert!(
    expected == rendered,
    "the wire format changed; review it and rerun with POCKET_BLESS=1"
  );
}

#[test]
fn the_checked_in_vectors_decode_to_the_same_values() {
  let fixture: Value =
    serde_json::from_str(&std::fs::read_to_string(fixture()).expect("read"))
      .expect("json");
  let requests: Vec<Request> = fixture["requests"]
    .as_array()
    .expect("requests")
    .iter()
    .map(decoded)
    .collect();
  assert_eq!(requests, self::requests());
  let replies: Vec<Reply> = fixture["replies"]
    .as_array()
    .expect("replies")
    .iter()
    .map(decoded)
    .collect();
  assert_eq!(replies, self::replies());
  let results: Vec<SysResult<Reply>> = fixture["results"]
    .as_array()
    .expect("results")
    .iter()
    .map(decoded)
    .collect();
  assert_eq!(results, self::results());
}
