use pocket_contracts::VmBytes;
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pocket_abi::{
  AttrTarget, Blocked, Effect, Errno, Kernel, Kind, Metadata, OpenFlags, PathRef,
  RemoveKind, RenameMode, Reply, Request, TimeSet, Writes,
};
use pocket_sandbox::Sandbox;
use pocket_vfs::{HostDir, NodeId, Op};

fn sandbox() -> Sandbox {
  Sandbox::builder().build().expect("sandbox")
}

fn ok(sandbox: &Sandbox, request: Request) -> Reply {
  let description = format!("{request:?}");
  sandbox
    .request(request)
    .unwrap_or_else(|error| panic!("{description} failed: {error}"))
}

fn errno(sandbox: &Sandbox, request: Request) -> Errno {
  let description = format!("{request:?}");
  match sandbox.request(request) {
    Ok(reply) => panic!("{description} succeeded with {reply:?}"),
    Err(error) => error.errno,
  }
}

fn write(path: &str, data: &str) -> Request {
  Request::WriteFile {
    path: path.into(),
    data: data.as_bytes().to_vec(),
    flags: OpenFlags::create_truncate(),
    mode: 0o666,
    atomic: false,
  }
}

fn read(sandbox: &Sandbox, path: &str) -> String {
  let bytes = ok(
    sandbox,
    Request::ReadFile {
      path: path.into(),
      max: None,
    },
  )
  .bytes()
  .expect("bytes");
  String::from_utf8(bytes).expect("utf-8")
}

fn stat(sandbox: &Sandbox, path: &str) -> Metadata {
  ok(
    sandbox,
    Request::Stat {
      path: path.into(),
      follow: true,
    },
  )
  .metadata()
  .expect("metadata")
}

fn lstat(sandbox: &Sandbox, path: &str) -> Metadata {
  ok(
    sandbox,
    Request::Stat {
      path: path.into(),
      follow: false,
    },
  )
  .metadata()
  .expect("metadata")
}

fn mkdir(path: &str) -> Request {
  Request::Mkdir {
    path: path.into(),
    recursive: false,
    mode: 0o777,
  }
}

fn remove(path: &str, kind: RemoveKind) -> Request {
  Request::Remove {
    path: path.into(),
    kind,
  }
}

fn rename(from: &str, to: &str, mode: RenameMode) -> Request {
  Request::Rename {
    from: from.into(),
    to: to.into(),
    mode,
  }
}

fn open(sandbox: &Sandbox, path: &str, flags: OpenFlags) -> u32 {
  ok(
    sandbox,
    Request::Open {
      path: path.into(),
      flags,
      mode: 0o666,
    },
  )
  .fd()
  .expect("fd")
}

fn read_write() -> OpenFlags {
  OpenFlags {
    read: true,
    write: true,
    ..OpenFlags::default()
  }
}

#[test]
fn mkdir_without_a_parent_is_enoent() {
  let sandbox = sandbox();

  assert_eq!(errno(&sandbox, mkdir("/p/q")), Errno::Enoent);
}

#[test]
fn mkdir_under_a_file_is_enotdir() {
  let sandbox = sandbox();
  ok(&sandbox, write("/f", "x"));

  assert_eq!(errno(&sandbox, mkdir("/f/g")), Errno::Enotdir);
}

#[test]
fn writes_need_their_parent_directory() {
  let sandbox = sandbox();

  assert_eq!(errno(&sandbox, write("/new/x", "x")), Errno::Enoent);
}

#[test]
fn unlink_rejects_directories_at_call_time() {
  let sandbox = sandbox();
  ok(&sandbox, mkdir("/d"));
  ok(&sandbox, write("/d/x", "x"));

  assert_eq!(
    errno(&sandbox, remove("/d", RemoveKind::File)),
    Errno::Eisdir
  );
  assert_eq!(
    errno(&sandbox, remove("/d", RemoveKind::EmptyDir)),
    Errno::Enotempty
  );
  assert_eq!(
    errno(&sandbox, remove("/d/x", RemoveKind::EmptyDir)),
    Errno::Enotdir
  );
}

#[test]
fn removing_a_directory_hides_its_subtree() {
  let sandbox = sandbox();
  ok(&sandbox, mkdir("/d"));
  ok(&sandbox, mkdir("/d/e"));
  ok(&sandbox, write("/d/e/x", "x"));
  ok(&sandbox, remove("/d", RemoveKind::Recursive));

  assert_eq!(
    errno(
      &sandbox,
      Request::ReadFile {
        path: "/d/e/x".into(),
        max: None,
      }
    ),
    Errno::Enoent
  );
}

#[test]
fn recursive_mkdir_creates_every_parent() {
  let sandbox = sandbox();
  ok(
    &sandbox,
    Request::Mkdir {
      path: "/a/b/c".into(),
      recursive: true,
      mode: 0o777,
    },
  );
  ok(
    &sandbox,
    Request::Mkdir {
      path: "/a/b/c".into(),
      recursive: true,
      mode: 0o777,
    },
  );

  assert_eq!(stat(&sandbox, "/a/b/c").kind, Kind::Directory);
  assert_eq!(stat(&sandbox, "/a/b/c").mode, 0o755);
}

#[test]
fn open_fds_follow_the_file_across_rename() {
  let sandbox = sandbox();
  ok(&sandbox, write("/a", "old"));
  let fd = open(&sandbox, "/a", read_write());
  let before = stat(&sandbox, "/a").ino;

  ok(&sandbox, rename("/a", "/b", RenameMode::Replace));
  ok(
    &sandbox,
    Request::Write {
      fd,
      offset: Some(0),
      data: b"new".to_vec(),
    },
  );

  assert_eq!(read(&sandbox, "/b"), "new");
  assert_eq!(stat(&sandbox, "/b").ino, before);
  assert_eq!(
    ok(&sandbox, Request::Fstat { fd })
      .metadata()
      .expect("metadata")
      .ino,
    before
  );
}

#[test]
fn unlinked_files_stay_readable_through_open_fds() {
  let sandbox = sandbox();
  ok(&sandbox, write("/swap", "contents"));
  let fd = open(&sandbox, "/swap", OpenFlags::read_only());
  ok(&sandbox, remove("/swap", RemoveKind::File));

  let metadata = ok(&sandbox, Request::Fstat { fd })
    .metadata()
    .expect("metadata");
  assert_eq!(metadata.nlink, 0);
  let bytes = ok(
    &sandbox,
    Request::Read {
      fd,
      offset: None,
      len: 64,
    },
  )
  .bytes()
  .expect("bytes");
  assert_eq!(bytes, b"contents");
  assert_eq!(
    errno(
      &sandbox,
      Request::Stat {
        path: "/swap".into(),
        follow: true,
      }
    ),
    Errno::Enoent
  );

  ok(&sandbox, Request::Close { fd });
  assert_eq!(errno(&sandbox, Request::Close { fd }), Errno::Ebadf);
}

#[test]
fn checkout_replacing_an_open_file_keeps_the_old_contents() {
  let sandbox = sandbox();
  ok(&sandbox, write("/index", "v1"));
  let fd = open(&sandbox, "/index", OpenFlags::read_only());
  ok(&sandbox, write("/index.new", "v2"));
  ok(
    &sandbox,
    rename("/index.new", "/index", RenameMode::Replace),
  );

  let old = ok(
    &sandbox,
    Request::Read {
      fd,
      offset: Some(0),
      len: 16,
    },
  )
  .bytes()
  .expect("bytes");
  assert_eq!(old, b"v1");
  assert_eq!(read(&sandbox, "/index"), "v2");
}

#[test]
fn rename_modes_follow_linux_semantics() {
  let sandbox = sandbox();
  ok(&sandbox, write("/a", "a"));
  ok(&sandbox, write("/b", "b"));

  assert_eq!(
    errno(&sandbox, rename("/a", "/b", RenameMode::NoReplace)),
    Errno::Eexist
  );
  ok(&sandbox, rename("/a", "/b", RenameMode::Exchange));
  assert_eq!(read(&sandbox, "/a"), "b");
  assert_eq!(read(&sandbox, "/b"), "a");
  assert_eq!(
    errno(&sandbox, rename("/a", "/missing", RenameMode::Exchange)),
    Errno::Enoent
  );

  ok(&sandbox, mkdir("/d"));
  ok(&sandbox, mkdir("/full"));
  ok(&sandbox, write("/full/x", "x"));
  assert_eq!(
    errno(&sandbox, rename("/d", "/full", RenameMode::Replace)),
    Errno::Enotempty
  );
  assert_eq!(
    errno(&sandbox, rename("/d", "/d/inner", RenameMode::Replace)),
    Errno::Einval
  );
  assert_eq!(
    errno(&sandbox, rename("/a", "/d", RenameMode::Replace)),
    Errno::Eisdir
  );
}

#[test]
fn stat_is_stable_and_writes_advance_timestamps() {
  let sandbox = sandbox();
  ok(&sandbox, write("/tracked", "one"));
  let first = stat(&sandbox, "/tracked");
  let second = stat(&sandbox, "/tracked");
  assert_eq!(first, second);
  assert_eq!(first.dev, 1);

  ok(&sandbox, write("/tracked", "two"));
  let third = stat(&sandbox, "/tracked");
  assert_eq!(third.ino, first.ino);
  assert!(third.modified > first.modified);
  assert!(third.changed > first.changed);
}

#[test]
fn set_attr_honours_now_and_omit() {
  let sandbox = sandbox();
  ok(&sandbox, write("/file", "x"));
  let before = stat(&sandbox, "/file");
  let stamp = pocket_abi::Timestamp {
    seconds: 1_000,
    nanos: 5,
  };
  ok(
    &sandbox,
    Request::SetAttr {
      target: AttrTarget::Path {
        path: "/file".into(),
        follow: true,
      },
      mode: Some(0o600),
      atime: Some(TimeSet::Omit),
      mtime: Some(TimeSet::At(stamp)),
      size: None,
    },
  );

  let after = stat(&sandbox, "/file");
  assert_eq!(after.mode, 0o600);
  assert_eq!(after.modified, stamp);
  assert_eq!(after.accessed, before.accessed);
  assert!(after.changed > before.changed);
}

#[test]
fn directory_fds_anchor_relative_paths_across_renames() {
  let sandbox = sandbox();
  ok(&sandbox, mkdir("/repo"));
  ok(&sandbox, write("/repo/HEAD", "ref: main"));
  let dir = open(
    &sandbox,
    "/repo",
    OpenFlags {
      read: true,
      directory: true,
      ..OpenFlags::default()
    },
  );
  ok(&sandbox, rename("/repo", "/elsewhere", RenameMode::Replace));

  let reply = ok(
    &sandbox,
    Request::ReadFile {
      path: PathRef::at(dir, "HEAD"),
      max: None,
    },
  );
  assert_eq!(reply.bytes().expect("bytes"), b"ref: main");
  let (entries, _) = ok(
    &sandbox,
    Request::Readdir {
      path: PathRef::at(dir, "."),
      cursor: None,
      limit: 16,
    },
  )
  .entries()
  .expect("entries");
  assert_eq!(entries.len(), 1);
}

#[test]
fn cwd_is_a_directory_node() {
  let sandbox = sandbox();
  ok(&sandbox, mkdir("/work"));
  ok(
    &sandbox,
    Request::Chdir {
      path: "/work".into(),
    },
  );
  ok(&sandbox, write("relative.txt", "here"));
  ok(&sandbox, rename("/work", "/moved", RenameMode::Replace));

  assert_eq!(ok(&sandbox, Request::Cwd).path().expect("path"), "/moved");
  assert_eq!(read(&sandbox, "relative.txt"), "here");
  assert_eq!(read(&sandbox, "../moved/relative.txt"), "here");
}

#[test]
fn readdir_pages_with_a_cursor() {
  let sandbox = sandbox();
  for name in ["a", "b", "c", "d", "e"] {
    ok(&sandbox, write(&format!("/{name}"), name));
  }

  let mut names = Vec::new();
  let mut cursor = None;
  let mut pages = 0;
  loop {
    let (entries, next) = ok(
      &sandbox,
      Request::Readdir {
        path: "/".into(),
        cursor,
        limit: 2,
      },
    )
    .entries()
    .expect("entries");
    pages += 1;
    names.extend(entries.into_iter().map(|entry| entry.name));
    if next.is_none() {
      break;
    }
    cursor = next;
  }

  assert_eq!(names, ["a", "b", "c", "d", "e"]);
  assert_eq!(pages, 3);
}

#[test]
fn readdir_with_a_limit_of_zero_still_returns_one_entry_per_page() {
  let sandbox = sandbox();
  for name in ["a", "b"] {
    ok(&sandbox, write(&format!("/{name}"), name));
  }

  let (entries, next) = ok(
    &sandbox,
    Request::Readdir {
      path: "/".into(),
      cursor: None,
      limit: 0,
    },
  )
  .entries()
  .expect("entries");
  assert_eq!(
    entries.iter().map(|entry| &*entry.name).collect::<Vec<_>>(),
    ["a"]
  );
  assert_eq!(next.as_deref(), Some("a"));
}

#[test]
fn symlinks_resolve_and_loops_are_caught() {
  let sandbox = sandbox();
  ok(&sandbox, write("/target", "pointed at"));
  ok(
    &sandbox,
    Request::Symlink {
      target: "/target".to_owned(),
      path: "/link".into(),
    },
  );
  ok(
    &sandbox,
    Request::Symlink {
      target: "loop".to_owned(),
      path: "/loop".into(),
    },
  );

  assert_eq!(read(&sandbox, "/link"), "pointed at");
  assert_eq!(lstat(&sandbox, "/link").kind, Kind::Symlink);
  assert_eq!(stat(&sandbox, "/link").kind, Kind::File);
  assert_eq!(
    ok(
      &sandbox,
      Request::Readlink {
        path: "/link".into()
      }
    )
    .path()
    .expect("path"),
    "/target"
  );
  assert_eq!(
    errno(
      &sandbox,
      Request::ReadFile {
        path: "/loop".into(),
        max: None,
      }
    ),
    Errno::Eloop
  );
}

#[test]
fn hard_links_share_a_node() {
  let sandbox = sandbox();
  ok(&sandbox, write("/object.tmp", "blob"));
  ok(
    &sandbox,
    Request::Link {
      existing: "/object.tmp".into(),
      new: "/object".into(),
    },
  );
  ok(&sandbox, remove("/object.tmp", RemoveKind::File));

  assert_eq!(read(&sandbox, "/object"), "blob");
  assert_eq!(stat(&sandbox, "/object").nlink, 1);
}

#[test]
fn atomic_writes_replace_the_node_and_keep_the_mode() {
  let sandbox = sandbox();
  ok(&sandbox, write("/config", "old"));
  ok(
    &sandbox,
    Request::SetAttr {
      target: AttrTarget::Path {
        path: "/config".into(),
        follow: true,
      },
      mode: Some(0o640),
      atime: None,
      mtime: None,
      size: None,
    },
  );
  let before = stat(&sandbox, "/config");
  let reader = open(&sandbox, "/config", OpenFlags::read_only());

  ok(
    &sandbox,
    Request::WriteFile {
      path: "/config".into(),
      data: b"new".to_vec(),
      flags: OpenFlags::default(),
      mode: 0o666,
      atomic: true,
    },
  );

  let after = stat(&sandbox, "/config");
  assert_ne!(after.ino, before.ino);
  assert_eq!(after.mode, 0o640);
  assert_eq!(read(&sandbox, "/config"), "new");
  let old = ok(
    &sandbox,
    Request::Read {
      fd: reader,
      offset: Some(0),
      len: 8,
    },
  )
  .bytes()
  .expect("bytes");
  assert_eq!(old, b"old");
  let (entries, _) = ok(
    &sandbox,
    Request::Readdir {
      path: "/".into(),
      cursor: None,
      limit: 16,
    },
  )
  .entries()
  .expect("entries");
  assert_eq!(entries.len(), 1);
}

#[test]
fn append_and_seek_share_one_open_file_through_dup() {
  let sandbox = sandbox();
  ok(&sandbox, write("/log", "a"));
  let fd = open(
    &sandbox,
    "/log",
    OpenFlags {
      read: true,
      append: true,
      ..OpenFlags::default()
    },
  );
  let copy = ok(&sandbox, Request::Dup { fd, to: None })
    .fd()
    .expect("fd");
  ok(
    &sandbox,
    Request::Write {
      fd,
      offset: None,
      data: b"b".to_vec(),
    },
  );
  ok(
    &sandbox,
    Request::Write {
      fd: copy,
      offset: None,
      data: b"c".to_vec(),
    },
  );

  assert_eq!(read(&sandbox, "/log"), "abc");
  let position = ok(
    &sandbox,
    Request::Seek {
      fd: copy,
      whence: pocket_abi::Whence::Current,
      delta: 0,
    },
  )
  .count()
  .expect("count");
  assert_eq!(position, 3);

  // Seeking before the start is EINVAL, and seeking past the largest offset
  // is EFBIG: each says which end it ran off.
  let seek = |delta| Request::Seek {
    fd: copy,
    whence: pocket_abi::Whence::Current,
    delta,
  };
  assert_eq!(errno(&sandbox, seek(-4)), Errno::Einval);
  ok(&sandbox, seek(i64::MAX));
  assert_eq!(errno(&sandbox, seek(i64::MAX)), Errno::Efbig);
}

#[test]
fn host_directories_mount_read_only() {
  let package = tempfile::tempdir().expect("tempdir");
  std::fs::write(package.path().join("index.mjs"), "export default 1;").expect("write");
  std::fs::create_dir(package.path().join("lib")).expect("mkdir");
  let sandbox = Sandbox::builder()
    .mount("/package", HostDir::open(package.path()).expect("host dir"))
    .build()
    .expect("sandbox");

  assert_eq!(read(&sandbox, "/package/index.mjs"), "export default 1;");
  assert_eq!(stat(&sandbox, "/package/lib").kind, Kind::Directory);
  assert_eq!(stat(&sandbox, "/package/index.mjs").dev, 2);
  assert_eq!(errno(&sandbox, write("/package/new", "x")), Errno::Erofs);
  ok(&sandbox, write("/scratch", "x"));
  assert_eq!(
    errno(
      &sandbox,
      rename("/scratch", "/package/scratch", RenameMode::Replace)
    ),
    Errno::Exdev
  );
  assert_eq!(
    errno(&sandbox, remove("/package", RemoveKind::Recursive)),
    Errno::Ebusy
  );

  let (entries, _) = ok(
    &sandbox,
    Request::Readdir {
      path: "/".into(),
      cursor: None,
      limit: 16,
    },
  )
  .entries()
  .expect("entries");
  assert!(entries.iter().any(|entry| entry.name == "package"));
  assert_eq!(read(&sandbox, "/package/../scratch"), "x");

  let Reply::Mounts(mounts) = ok(&sandbox, Request::Mounts) else {
    panic!("expected mounts");
  };
  assert_eq!(mounts[1].path, "/package");
  assert_eq!(mounts[1].caps.writes, Writes::ReadOnly);
}

#[test]
fn staged_writes_leave_no_effect_record() {
  let sandbox = sandbox();
  ok(&sandbox, write("/out", "x"));

  assert_eq!(sandbox.unrecorded(), []);
  assert!(!sandbox.interrupted());
}

#[test]
fn reserved_operations_return_enosys() {
  let sandbox = sandbox();
  ok(&sandbox, write("/db", ""));
  let fd = open(&sandbox, "/db", read_write());

  assert_eq!(
    errno(
      &sandbox,
      Request::Lock {
        fd,
        kind: pocket_abi::LockKind::Exclusive,
        range: None,
        wait: true,
      }
    ),
    Errno::Enosys
  );
  assert_eq!(
    errno(
      &sandbox,
      Request::Shutdown {
        fd,
        how: pocket_abi::Half::Write,
      }
    ),
    Errno::Enosys
  );
}

/// A one-file mount whose reads wait for a gate, counting opens and forgets.
/// It also keeps `gated.*` controls.
#[derive(Clone, Default)]
struct Gated {
  open: Arc<AtomicBool>,
  opens: Arc<AtomicUsize>,
  forgets: Arc<AtomicUsize>,
  controls: Arc<Mutex<BTreeMap<String, serde_json::Value>>>,
}

impl pocket_vfs::FileSystem for Gated {
  fn caps(&self) -> pocket_abi::MountCaps {
    pocket_abi::MountCaps::IMMUTABLE
  }

  fn root(&self) -> NodeId {
    1
  }

  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId> {
    if dir == 1 && name == "file" {
      Op::ok(2)
    } else {
      Op::Ready(Err(pocket_abi::SysError::new(Errno::Enoent, name)))
    }
  }

  fn parent(&self, _dir: NodeId) -> Op<Option<(NodeId, String)>> {
    Op::ok(None)
  }

  fn getattr(&self, node: NodeId) -> Op<Metadata> {
    let kind = if node == 1 {
      Kind::Directory
    } else {
      Kind::File
    };
    Op::ok(Metadata {
      kind,
      size: 4,
      mode: 0o644,
      ino: node,
      dev: 0,
      nlink: 1,
      uid: 0,
      gid: 0,
      modified: pocket_abi::Timestamp::ZERO,
      changed: pocket_abi::Timestamp::ZERO,
      accessed: None,
      version: None,
    })
  }

  fn read(&self, _node: NodeId, _offset: u64, _len: u32) -> Op<Vec<u8>> {
    let open = Arc::clone(&self.open);
    Op::later(std::future::poll_fn(move |context| {
      if open.load(Ordering::Acquire) {
        std::task::Poll::Ready(Ok(b"data".to_vec()))
      } else {
        context.waker().wake_by_ref();
        std::task::Poll::Pending
      }
    }))
  }

  fn write(&self, _node: NodeId, _offset: u64, _data: VmBytes) -> Op<u64> {
    Op::Ready(Err(pocket_abi::SysError::read_only("/gated")))
  }

  fn create(
    &self,
    _dir: NodeId,
    _name: &str,
    _kind: Kind,
    _mode: u32,
    _exclusive: bool,
  ) -> Op<NodeId> {
    Op::Ready(Err(pocket_abi::SysError::read_only("/gated")))
  }

  fn open(&self, _node: NodeId) -> Op<()> {
    self.opens.fetch_add(1, Ordering::AcqRel);
    Op::ok(())
  }

  fn forget(&self, _node: NodeId) {
    self.forgets.fetch_add(1, Ordering::AcqRel);
  }

  fn control(
    &self,
    _node: NodeId,
    name: &str,
    value: Option<pocket_contracts::VmBuffer<pocket_abi::Json>>,
  ) -> Op<serde_json::Value> {
    if !name.starts_with("gated.") {
      return Op::Ready(Err(pocket_abi::SysError::unsupported(name)));
    }
    let mut controls = self.controls.lock().expect("controls");
    if let Some(value) = value {
      controls.insert(name.to_owned(), value.to_value().expect("JSON"));
    }
    if name == "gated.fail" {
      return Op::err(pocket_abi::SysError::invalid("failed after changing state"));
    }
    Op::ok(controls.get(name).cloned().unwrap_or_default())
  }
}

impl pocket_vfs::Txn for Gated {}

#[test]
fn closing_an_fd_mid_read_forgets_the_file_when_the_read_ends() {
  let gated = Gated::default();
  let sandbox = Sandbox::builder()
    .mount("/gated", gated.clone())
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let fd = root
    .request(Request::Open {
      path: "/gated/file".into(),
      flags: OpenFlags::read_only(),
      mode: 0,
    })
    .and_then(Reply::fd)
    .expect("fd");
  let Blocked::Waiting(read) = root.begin(Request::Read {
    fd,
    offset: None,
    len: 4,
  }) else {
    panic!("the read finished before the gate opened");
  };
  root.request(Request::Close { fd }).expect("close");
  assert_eq!(
    gated.forgets.load(Ordering::Acquire),
    0,
    "the read still holds it"
  );

  gated.open.store(true, Ordering::Release);
  assert_eq!(read.wait().expect("read").bytes().expect("bytes"), b"data");
  assert_eq!(gated.opens.load(Ordering::Acquire), 1);
  assert_eq!(gated.forgets.load(Ordering::Acquire), 1);
}

fn control(
  sandbox: &Sandbox,
  path: &str,
  name: &str,
  value: Option<serde_json::Value>,
) -> pocket_abi::SysResult<serde_json::Value> {
  sandbox
    .request(Request::Control {
      path: path.into(),
      name: name.to_owned(),
      value: value.map(Into::into),
    })
    .map(|reply| match reply {
      Reply::Json(value) => value.to_value().expect("JSON"),
      other => panic!("expected json, got {other:?}"),
    })
}

#[test]
fn controls_reach_the_backend_of_the_mount_holding_the_path() {
  let gated = Gated::default();
  let sandbox = Sandbox::builder()
    .mount("/gated", gated.clone())
    .build()
    .expect("sandbox");
  let message = serde_json::json!("Land the parser");

  assert_eq!(
    control(&sandbox, "/gated", "gated.message", None),
    Ok(serde_json::Value::Null)
  );
  assert_eq!(
    control(
      &sandbox,
      "/gated/file",
      "gated.message",
      Some(message.clone())
    ),
    Ok(message.clone())
  );
  assert_eq!(
    control(&sandbox, "/gated", "gated.message", None),
    Ok(message.clone())
  );
  assert_eq!(
    gated
      .controls
      .lock()
      .expect("controls")
      .get("gated.message"),
    Some(&message)
  );

  let errno =
    |path, name| control(&sandbox, path, name, None).map_err(|error| error.errno);
  assert_eq!(errno("/gated", "git.commit.message"), Err(Errno::Enosys));
  assert_eq!(
    errno("/", "gated.message"),
    Err(Errno::Enosys),
    "memory has none"
  );
  assert_eq!(errno("/gated/missing", "gated.message"), Err(Errno::Enoent));
  assert_eq!(errno("/gated", ""), Err(Errno::Einval));
}

#[test]
fn policy_can_deny_guest_controls_by_name() {
  let sandbox = Sandbox::builder()
    .mount("/gated", Gated::default())
    .policy(|request: &Request| match request {
      Request::Control {
        name,
        value: Some(_),
        ..
      } if name == "gated.locked" => {
        pocket_sandbox::Verdict::Deny(pocket_abi::SysError::new(Errno::Eacces, name))
      }
      _ => pocket_sandbox::Verdict::Allow,
    })
    .build()
    .expect("sandbox");
  let set = |name: &str| {
    Kernel::block(
      &mut sandbox.root(),
      Request::Control {
        path: "/gated".into(),
        name: name.to_owned(),
        value: Some(serde_json::json!(1).into()),
      },
    )
  };

  assert_eq!(
    set("gated.locked").map_err(|error| error.errno),
    Err(Errno::Eacces)
  );
  assert_eq!(sandbox.unrecorded(), []);
  assert_eq!(
    set("gated.open"),
    Ok(Reply::Json(serde_json::json!(1).into()))
  );
}

#[test]
fn memory_stamps_times_from_the_sandbox_clock() {
  // In 2033, far from the system clock, so a wall-clock stamp can't pass.
  let start = pocket_abi::Timestamp::from_nanos(2_000_000_000 * 1_000_000_000);
  let clock = pocket_sandbox::ManualClock::new(start);
  let sandbox = Sandbox::builder()
    .clock(clock.function())
    .build()
    .expect("sandbox");
  let since = |path| stat(&sandbox, path).modified.as_nanos() - start.as_nanos();

  ok(&sandbox, write("/a", "1"));
  assert!(since("/a") < 1_000, "{}", since("/a"));
  clock.advance_millis(5_000);
  ok(&sandbox, write("/a", "2"));
  let moved = since("/a");
  assert!((5_000_000_000..5_000_001_000).contains(&moved), "{moved}");
}

#[test]
fn the_host_has_its_own_descriptors_and_directory() {
  let sandbox = sandbox();
  ok(&sandbox, write("/a", "1"));
  ok(
    &sandbox,
    Request::Mkdir {
      path: "/d".into(),
      recursive: false,
      mode: 0o755,
    },
  );
  let fd = open(&sandbox, "/a", OpenFlags::read_only());
  let root = sandbox.root();
  let error = root
    .request(Request::Close { fd })
    .expect_err("the host's fd isn't the root's");
  assert_eq!(error.errno, Errno::Ebadf);

  ok(&sandbox, Request::Chdir { path: "/d".into() });
  assert_eq!(ok(&sandbox, Request::Cwd), Reply::Path("/d".to_owned()));
  assert_eq!(root.request(Request::Cwd), Ok(Reply::Path("/".to_owned())));
  ok(&sandbox, Request::Close { fd });
}

#[test]
fn mount_paths_must_be_absolute() {
  for path in ["work", "./work", "", "/work/../etc"] {
    let error = Sandbox::builder()
      .mount(path, pocket_vfs::Memory::new())
      .build()
      .expect_err(path);
    assert_eq!(error.errno, Errno::Einval, "{path}");
  }
}

#[test]
fn a_second_mount_at_a_path_fails_rather_than_replacing_the_first() {
  let error = Sandbox::builder()
    .mount("/work", pocket_vfs::Memory::new())
    .mount("//work/./", pocket_vfs::Memory::new())
    .build()
    .expect_err("two mounts at /work");
  assert_eq!(error.errno, Errno::Einval);
  // The root is a mount too: `root` replaces it, not `mount("/")`.
  let error = Sandbox::builder()
    .mount("/", pocket_vfs::Memory::new())
    .build()
    .expect_err("a mount at /");
  assert_eq!(error.errno, Errno::Einval);
}

#[test]
fn undeclared_controls_are_refused_before_execution_when_contained() {
  let gated = Gated::default();
  let sandbox = Sandbox::builder()
    .mount("/gated", gated.clone())
    .contained()
    .build()
    .unwrap();
  for value in [None, Some(serde_json::json!(1))] {
    let request = Request::Control {
      path: "/gated/file".into(),
      name: "gated.message".into(),
      value: value.map(Into::into),
    };
    assert_eq!(
      sandbox.root().block(request.clone()).unwrap_err().errno,
      Errno::Eacces
    );
    assert_eq!(sandbox.request(request).unwrap_err().errno, Errno::Eacces);
  }
  assert_eq!(*gated.controls.lock().unwrap(), BTreeMap::new());
  assert_eq!(sandbox.unrecorded(), []);
}

#[test]
fn admitted_controls_keep_their_effect_even_if_the_backend_fails() {
  let gated = Gated::default();
  let sandbox = Sandbox::builder()
    .mount("/gated", gated.clone())
    .build()
    .unwrap();
  let request = Request::Control {
    path: "/gated/file".into(),
    name: "gated.fail".into(),
    value: Some(serde_json::json!(1).into()),
  };
  assert_eq!(
    sandbox.root().block(request.clone()).unwrap_err().errno,
    Errno::Einval
  );
  assert_eq!(gated.controls.lock().unwrap()["gated.fail"], 1);
  let effects = sandbox.unrecorded();
  assert_eq!(effects.len(), 1);
  assert_eq!(effects[0].effect, Effect::Immediate { idempotent: false });
  assert_eq!(effects[0].opcode, request.opcode());
  assert_eq!(sandbox.commit().unwrap().effects, effects);
}

#[test]
fn held_controls_still_need_effect_admission_after_release() {
  for contained in [true, false] {
    let gated = Gated::default();
    let builder =
      Sandbox::builder()
        .mount("/gated", gated.clone())
        .policy(|request: &Request| match request {
          Request::Control { .. } => pocket_sandbox::Verdict::Hold,
          _ => pocket_sandbox::Verdict::Allow,
        });
    let sandbox = if contained {
      builder.contained()
    } else {
      builder
    }
    .build()
    .unwrap();
    let request = Request::Control {
      path: "/gated/file".into(),
      name: "gated.message".into(),
      value: Some(serde_json::json!(1).into()),
    };
    let mut guest = sandbox.root();
    assert_eq!(guest.submit(7, request.clone()), None);
    assert_eq!(sandbox.unrecorded(), []);
    assert_eq!(*gated.controls.lock().unwrap(), BTreeMap::new());
    let held = sandbox.held();
    assert_eq!(held.len(), 1);
    sandbox.release(&held[0]).unwrap();
    let ready = guest.ready();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].id, 7);
    if contained {
      assert_eq!(ready[0].result.as_ref().unwrap_err().errno, Errno::Eacces);
      assert_eq!(*gated.controls.lock().unwrap(), BTreeMap::new());
      assert_eq!(sandbox.unrecorded(), []);
    } else {
      assert_eq!(
        ready[0].result,
        Ok(Reply::Json(serde_json::json!(1).into()))
      );
      assert_eq!(gated.controls.lock().unwrap()["gated.message"], 1);
      assert_eq!(sandbox.unrecorded().len(), 1);
      assert_eq!(
        sandbox.unrecorded()[0].effect,
        Effect::Immediate { idempotent: false }
      );
    }
  }
}

#[test]
fn content_addressed_controls_allow_guest_reads_and_host_mutations() {
  let sandbox = Sandbox::builder().contained().build().unwrap();
  let request = |value| Request::Control {
    path: "/".into(),
    name: pocket_vfs::ADDRESSED.into(),
    value,
  };
  let mut guest = sandbox.root();
  assert_eq!(
    guest.block(request(None)).unwrap(),
    Reply::Json(false.into())
  );
  assert_eq!(
    sandbox.request(request(Some(true.into()))).unwrap(),
    Reply::Json(true.into())
  );
  assert_eq!(
    guest.block(request(None)).unwrap(),
    Reply::Json(true.into())
  );
  assert_eq!(sandbox.unrecorded(), []);
}

#[test]
fn guests_cannot_enable_content_addressed_merge_rules() {
  for contained in [false, true] {
    let builder = Sandbox::builder();
    let sandbox = if contained {
      builder.contained()
    } else {
      builder
    }
    .build()
    .unwrap();
    for value in [true.into(), false.into(), serde_json::Value::Null] {
      assert_eq!(
        sandbox
          .root()
          .block(Request::Control {
            path: "/".into(),
            name: pocket_vfs::ADDRESSED.into(),
            value: Some(value.into()),
          })
          .map_err(|error| error.errno),
        Err(Errno::Eacces)
      );
    }
    assert_eq!(sandbox.unrecorded(), []);
    assert_eq!(
      control(&sandbox, "/", pocket_vfs::ADDRESSED, None),
      Ok(false.into())
    );
  }
}

#[test]
fn guest_control_cannot_disable_conflicting_write_validation() {
  use pocket_vfs::{FileSystem, MemoryStore, Txn};

  let store = MemoryStore::new(pocket_abi::MountCaps::VERSIONED);
  let fs = Arc::new(store.open());
  let sandbox = Sandbox::builder()
    .mount_shared("/work", fs.clone())
    .build()
    .unwrap();
  let attempted = sandbox.root().block(Request::Control {
    path: "/work".into(),
    name: pocket_vfs::ADDRESSED.into(),
    value: Some(true.into()),
  });
  ok(&sandbox, write("/work/file", "base"));
  let base = fs.stage().wait().unwrap().unwrap().next;
  fs.checkout(Some(&base)).wait().unwrap();
  let other = store.checkout(Some(&base)).unwrap();
  let node = fs.lookup(fs.root(), "file").wait().unwrap();
  fs.write(node, 0, VmBytes::unbudgeted(b"ours".to_vec()))
    .wait()
    .unwrap();
  other
    .write(node, 0, VmBytes::unbudgeted(b"them".to_vec()))
    .wait()
    .unwrap();
  let staged = fs.stage().wait().unwrap().unwrap();
  let head = other.stage().wait().unwrap().unwrap().next;
  assert_eq!(
    fs.rebase(&staged, &head)
      .wait()
      .map_err(|error| error.errno),
    Err(Errno::Estale),
    "guest control result: {attempted:?}"
  );
}

#[test]
fn released_guest_controls_cannot_mark_content_addressed_memory() {
  for contained in [false, true] {
    let builder = Sandbox::builder().policy(|request: &Request| match request {
      Request::Control { value: Some(_), .. } => pocket_sandbox::Verdict::Hold,
      _ => pocket_sandbox::Verdict::Allow,
    });
    let sandbox = if contained {
      builder.contained()
    } else {
      builder
    }
    .build()
    .unwrap();
    let mut guest = sandbox.root();
    assert_eq!(
      guest.submit(
        7,
        Request::Control {
          path: "/".into(),
          name: pocket_vfs::ADDRESSED.into(),
          value: Some(true.into()),
        }
      ),
      None
    );
    let held = sandbox.held();
    assert_eq!(held.len(), 1);
    sandbox.release(&held[0]).unwrap();
    let ready = guest.ready();
    assert_eq!(ready.len(), 1);
    assert_eq!(ready[0].id, 7);
    assert_eq!(ready[0].result.as_ref().unwrap_err().errno, Errno::Eacces);
    assert_eq!(sandbox.unrecorded(), []);
    assert_eq!(
      control(&sandbox, "/", pocket_vfs::ADDRESSED, None),
      Ok(false.into())
    );
  }
}

#[test]
fn child_processes_cannot_mark_content_addressed_memory() {
  #[derive(Clone, Default)]
  struct HeldChild(Arc<Mutex<Option<pocket_sandbox::Launched>>>);

  impl pocket_sandbox::Launcher for HeldChild {
    fn launch(
      &self,
      _executable: pocket_sandbox::Executable,
      launched: pocket_sandbox::Launched,
    ) -> pocket_abi::SysResult<()> {
      *self.0.lock().unwrap() = Some(launched);
      Ok(())
    }
  }

  let child = HeldChild::default();
  let sandbox = Sandbox::builder()
    .exec("/")
    .launcher(child.clone())
    .build()
    .unwrap();
  sandbox
    .write_file("/child", b"#!/missing/interpreter\n", 0o755)
    .unwrap();
  sandbox
    .root()
    .request(Request::Spawn {
      program: "/child".into(),
      args: Vec::new(),
      env: Vec::new(),
      cwd: None,
      stdio: [pocket_abi::Stdio::Null; 3],
      fds: Vec::new(),
    })
    .unwrap();
  let child = child.0.lock().unwrap().take().unwrap();
  assert!(child.pid() > pocket_abi::ROOT_PID);
  let request = Request::Control {
    path: "/".into(),
    name: pocket_vfs::ADDRESSED.into(),
    value: Some(true.into()),
  };
  for mut process in [sandbox.root(), child.process().clone()] {
    assert_eq!(
      process
        .request(request.clone())
        .map_err(|error| error.errno),
      Err(Errno::Eacces)
    );
    assert_eq!(
      process.block(request.clone()).map_err(|error| error.errno),
      Err(Errno::Eacces)
    );
  }
  assert_eq!(
    control(&sandbox, "/", pocket_vfs::ADDRESSED, None),
    Ok(false.into())
  );
  child.exit(0);
}
