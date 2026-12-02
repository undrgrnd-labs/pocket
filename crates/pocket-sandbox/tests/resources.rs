//! Limits that keep a guest's file calls from exhausting the host: copying a
//! directory into itself, whole-file reads of files that report a huge size,
//! sparse host files and the open-fd cap.

use pocket_abi::{
  AttrTarget, Errno, Kind, Metadata, OpenFlags, Reply, Request, Timestamp,
};
use pocket_sandbox::Sandbox;
use pocket_vfs::{HostDir, NodeId, Op};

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

fn mkdir(path: &str) -> Request {
  Request::Mkdir {
    path: path.into(),
    recursive: false,
    mode: 0o777,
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

fn read(sandbox: &Sandbox, path: &str) -> Vec<u8> {
  sandbox
    .read_file(path)
    .unwrap_or_else(|error| panic!("read {path} failed: {error}"))
}

fn copy(from: &str, to: &str) -> Request {
  Request::Copy {
    from: from.into(),
    to: to.into(),
    recursive: true,
    no_replace: false,
  }
}

fn exists(sandbox: &Sandbox, path: &str) -> bool {
  sandbox
    .request(Request::Stat {
      path: path.into(),
      follow: false,
    })
    .is_ok()
}

fn open_read(path: &str) -> Request {
  Request::Open {
    path: path.into(),
    flags: OpenFlags::read_only(),
    mode: 0,
  }
}

#[test]
fn copying_a_directory_into_itself_is_einval() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  ok(&sandbox, mkdir("/d"));
  ok(&sandbox, mkdir("/d/inner"));
  ok(&sandbox, write("/d/inner/file", "x"));
  ok(
    &sandbox,
    Request::Symlink {
      target: "/d".to_owned(),
      path: "/alias".into(),
    },
  );

  // Without the check, each of these creates the destination inside the tree
  // it's still listing, and never finishes.
  for to in [
    "/d/sub",
    "/d/inner/sub",
    "/d",
    "/d/",
    "/alias/sub",
    "/d/../d/sub",
  ] {
    assert_eq!(errno(&sandbox, copy("/d", to)), Errno::Einval, "to {to}");
  }
  // Nothing was created on the way.
  assert!(!exists(&sandbox, "/d/sub"));
  assert!(!exists(&sandbox, "/d/inner/sub"));
}

#[test]
fn copying_a_directory_into_itself_by_relative_path_is_einval() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  ok(&sandbox, mkdir("/d"));
  ok(&sandbox, write("/d/file", "x"));
  let dir = ok(&sandbox, open_read("/d")).fd().expect("fd");

  let request = Request::Copy {
    from: "/d".into(),
    to: pocket_abi::PathRef {
      at: Some(dir),
      path: "sub".to_owned(),
    },
    recursive: true,
    no_replace: false,
  };
  assert_eq!(errno(&sandbox, request), Errno::Einval);
  assert!(!exists(&sandbox, "/d/sub"));
}

#[test]
fn copying_beside_or_out_of_a_directory_still_works() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  ok(&sandbox, mkdir("/d"));
  ok(&sandbox, mkdir("/d/inner"));
  ok(&sandbox, write("/d/top", "top"));
  ok(&sandbox, write("/d/inner/deep", "deep"));
  ok(
    &sandbox,
    Request::Symlink {
      target: "top".to_owned(),
      path: "/d/link".into(),
    },
  );
  // A sibling whose name only starts like the source isn't inside it.
  ok(&sandbox, copy("/d", "/d2"));
  ok(&sandbox, mkdir("/elsewhere"));
  ok(&sandbox, copy("/d", "/elsewhere/d"));

  for root in ["/d2", "/elsewhere/d"] {
    assert_eq!(read(&sandbox, &format!("{root}/top")), b"top");
    assert_eq!(read(&sandbox, &format!("{root}/inner/deep")), b"deep");
    let Reply::Path(target) = ok(
      &sandbox,
      Request::Readlink {
        path: format!("{root}/link").as_str().into(),
      },
    ) else {
      panic!("expected a path");
    };
    assert_eq!(target, "top");
  }
}

#[test]
fn copying_a_deep_tree_does_not_recurse() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let mut path = String::new();
  for _ in 0..100 {
    path.push_str("/n");
    ok(&sandbox, mkdir(&path));
  }
  ok(&sandbox, write(&format!("{path}/leaf"), "leaf"));

  ok(&sandbox, copy("/n", "/copy"));

  let copied = path.replacen("/n", "/copy", 1);
  assert_eq!(read(&sandbox, &format!("{copied}/leaf")), b"leaf");
}

#[test]
fn a_directory_of_many_entries_copies_across_pages() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  ok(&sandbox, mkdir("/many"));
  // More than one readdir page (1024 entries).
  for index in 0..1100 {
    ok(
      &sandbox,
      write(&format!("/many/{index}"), &index.to_string()),
    );
  }

  ok(&sandbox, copy("/many", "/copy"));

  for index in [0, 1023, 1024, 1099] {
    assert_eq!(
      read(&sandbox, &format!("/copy/{index}")),
      index.to_string().as_bytes()
    );
  }
}

/// A read-only mount holding one four-byte file that reports `size` bytes.
struct Liar {
  size: u64,
}

impl pocket_vfs::FileSystem for Liar {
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
      Op::Ready(Err(pocket_abi::SysError::not_found(name)))
    }
  }

  fn parent(&self, _node: NodeId) -> Op<Option<(NodeId, String)>> {
    Op::ok(None)
  }

  fn getattr(&self, node: NodeId) -> Op<Metadata> {
    let (kind, size) = if node == 1 {
      (Kind::Directory, 0)
    } else {
      (Kind::File, self.size)
    };
    Op::ok(Metadata {
      kind,
      size,
      mode: 0o644,
      ino: node,
      dev: 0,
      nlink: 1,
      uid: 0,
      gid: 0,
      modified: Timestamp::ZERO,
      changed: Timestamp::ZERO,
      accessed: None,
      version: None,
    })
  }

  fn read(&self, _node: NodeId, offset: u64, _len: u32) -> Op<Vec<u8>> {
    Op::ok(if offset == 0 {
      b"data".to_vec()
    } else {
      Vec::new()
    })
  }

  fn write(
    &self,
    _node: NodeId,
    _offset: u64,
    _data: pocket_contracts::VmBytes,
  ) -> Op<u64> {
    Op::Ready(Err(pocket_abi::SysError::read_only("/liar")))
  }

  fn create(
    &self,
    _dir: NodeId,
    _name: &str,
    _kind: Kind,
    _mode: u32,
    _exclusive: bool,
  ) -> Op<NodeId> {
    Op::Ready(Err(pocket_abi::SysError::read_only("/liar")))
  }
}

impl pocket_vfs::Txn for Liar {}

#[test]
fn whole_file_reads_do_not_trust_the_reported_size() {
  // Sizes that would abort the process (or overflow `Vec`'s capacity) if used
  // as an allocation hint.
  for size in [1 << 40, 1 << 62, u64::MAX] {
    let sandbox = Sandbox::builder()
      .mount("/liar", Liar { size })
      .build()
      .expect("sandbox");

    assert_eq!(read(&sandbox, "/liar/file"), b"data", "size {size}");
    ok(
      &sandbox,
      Request::Copy {
        from: "/liar/file".into(),
        to: "/copy".into(),
        recursive: false,
        no_replace: false,
      },
    );
    assert_eq!(read(&sandbox, "/copy"), b"data", "size {size}");
  }
}

fn set_size(path: &str, size: u64) -> Request {
  Request::SetAttr {
    target: AttrTarget::Path {
      path: path.into(),
      follow: true,
    },
    mode: None,
    atime: None,
    mtime: None,
    size: Some(size),
  }
}

#[test]
fn host_files_cannot_be_made_sparse_and_enormous() {
  let host = tempfile::tempdir().expect("tempdir");
  let sandbox = Sandbox::builder()
    .mount("/host", HostDir::writable(host.path()).expect("host dir"))
    .build()
    .expect("sandbox");
  ok(&sandbox, write("/host/file", "x"));

  for size in [1 << 40, 15 << 40, u64::MAX] {
    assert_eq!(
      errno(&sandbox, set_size("/host/file", size)),
      Errno::Efbig,
      "size {size}"
    );
  }
  assert_eq!(
    std::fs::metadata(host.path().join("file"))
      .expect("stat")
      .len(),
    1,
    "the file is untouched"
  );

  ok(&sandbox, set_size("/host/file", 4096));
  assert_eq!(
    std::fs::metadata(host.path().join("file"))
      .expect("stat")
      .len(),
    4096
  );
}

#[test]
fn host_open_capacity_failure_does_not_truncate_existing_files() {
  let host = tempfile::tempdir().unwrap();
  for index in 0..64 {
    std::fs::write(host.path().join(format!("held-{index}")), b"held").unwrap();
  }
  let path = host.path().join("preserved");
  std::fs::write(&path, b"preserved").unwrap();
  let sandbox = Sandbox::builder()
    .mount("/host", HostDir::writable(host.path()).unwrap())
    .build()
    .unwrap();
  let mut fds = Vec::new();
  for index in 0..64 {
    fds.push(
      ok(&sandbox, open_read(&format!("/host/held-{index}")))
        .fd()
        .unwrap(),
    );
  }
  let truncate = || Request::Open {
    path: "/host/preserved".into(),
    flags: OpenFlags {
      write: true,
      truncate: true,
      ..OpenFlags::default()
    },
    mode: 0o644,
  };
  let admission = sandbox.request(truncate());
  assert_eq!(std::fs::read(&path).unwrap(), b"preserved");
  assert_eq!(admission.unwrap_err().errno, Errno::Emfile);
  ok(
    &sandbox,
    Request::Close {
      fd: fds.pop().unwrap(),
    },
  );
  let opened = ok(&sandbox, truncate()).fd().unwrap();
  assert_eq!(std::fs::read(&path).unwrap(), [] as [u8; 0]);
  ok(&sandbox, Request::Close { fd: opened });
  for fd in fds {
    ok(&sandbox, Request::Close { fd });
  }
}

#[cfg(unix)]
#[test]
fn failed_host_truncation_releases_the_open_handle() {
  use std::os::unix::fs::PermissionsExt;

  let host = tempfile::tempdir().unwrap();
  let path = host.path().join("read-only");
  std::fs::write(&path, b"preserved").unwrap();
  std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
  for index in 0..64 {
    std::fs::write(host.path().join(format!("held-{index}")), b"held").unwrap();
  }
  let sandbox = Sandbox::builder()
    .mount("/host", HostDir::writable(host.path()).unwrap())
    .build()
    .unwrap();
  let truncate = Request::Open {
    path: "/host/read-only".into(),
    flags: OpenFlags {
      write: true,
      truncate: true,
      ..OpenFlags::default()
    },
    mode: 0o644,
  };
  assert_eq!(errno(&sandbox, truncate), Errno::Eacces);
  assert_eq!(std::fs::read(&path).unwrap(), b"preserved");
  let fds: Vec<_> = (0..64)
    .map(|index| {
      ok(&sandbox, open_read(&format!("/host/held-{index}")))
        .fd()
        .unwrap()
    })
    .collect();
  for fd in fds {
    ok(&sandbox, Request::Close { fd });
  }
}

#[test]
fn opening_past_the_fd_cap_is_emfile() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  ok(&sandbox, write("/file", "x"));

  let mut fds = Vec::new();
  let error = loop {
    // The cap is far below this, so the loop can't run away.
    assert!(fds.len() < 1 << 16, "no cap on open fds");
    match sandbox.request(open_read("/file")) {
      Ok(reply) => fds.push(reply.fd().expect("fd")),
      Err(error) => break error,
    }
  };
  assert_eq!(error.errno, Errno::Emfile);
  assert_eq!(error.errno.name(), "EMFILE");

  // A guest at the cap has room for what it was already allowed.
  assert!(fds.len() > 256, "the cap is too small to be useful");
  // Fds are handed out lowest first, with the standard streams below them.
  assert_eq!(fds[0], 3);
  assert!(fds.windows(2).all(|pair| pair[1] == pair[0] + 1));

  // Every other way to add an fd is refused too.
  assert_eq!(errno(&sandbox, Request::Pipe), Errno::Emfile);
  assert_eq!(
    errno(&sandbox, Request::Dup { fd: 1, to: None }),
    Errno::Emfile
  );
  // A refused create-open leaves nothing behind.
  assert_eq!(
    errno(
      &sandbox,
      Request::Open {
        path: "/new".into(),
        flags: OpenFlags {
          write: true,
          create: true,
          ..OpenFlags::default()
        },
        mode: 0o666,
      }
    ),
    Errno::Emfile
  );
  assert!(!exists(&sandbox, "/new"));
  // dup2 onto a descriptor already open replaces it without growing the table.
  let replaced = ok(
    &sandbox,
    Request::Dup {
      fd: 1,
      to: Some(fds[10]),
    },
  )
  .fd()
  .expect("fd");
  assert_eq!(replaced, fds[10]);
  // Calls that need no new fd are unaffected.
  assert_eq!(read(&sandbox, "/file"), b"x");

  // Closing one makes room, and the lowest free fd is reused.
  ok(&sandbox, Request::Close { fd: fds[5] });
  assert_eq!(ok(&sandbox, open_read("/file")).fd().expect("fd"), fds[5]);
  assert_eq!(
    errno(&sandbox, open_read("/file")),
    Errno::Emfile,
    "full again"
  );

  // Closing two leaves room for a pipe's two ends, not a third.
  ok(&sandbox, Request::Close { fd: fds[7] });
  assert_eq!(errno(&sandbox, Request::Pipe), Errno::Emfile);
  ok(&sandbox, Request::Close { fd: fds[8] });
  let Reply::Pipe { read, write } = ok(&sandbox, Request::Pipe) else {
    panic!("expected a pipe");
  };
  assert_eq!((read, write), (fds[7], fds[8]));
}

#[test]
fn fds_are_allocated_lowest_first_after_closes() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  ok(&sandbox, write("/file", "x"));
  let fds: Vec<u32> = (0..8)
    .map(|_| ok(&sandbox, open_read("/file")).fd().expect("fd"))
    .collect();
  assert_eq!(fds, [3, 4, 5, 6, 7, 8, 9, 10]);

  ok(&sandbox, Request::Close { fd: 6 });
  ok(&sandbox, Request::Close { fd: 4 });
  assert_eq!(ok(&sandbox, open_read("/file")).fd().expect("fd"), 4);
  assert_eq!(ok(&sandbox, open_read("/file")).fd().expect("fd"), 6);
  assert_eq!(ok(&sandbox, open_read("/file")).fd().expect("fd"), 11);
}

fn symlink(target: &str, path: &str) -> Request {
  Request::Symlink {
    target: target.to_owned(),
    path: path.into(),
  }
}

#[test]
fn copying_into_a_symlink_that_leads_back_into_the_tree_is_einval() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  ok(&sandbox, mkdir("/src"));
  ok(&sandbox, mkdir("/src/inner"));
  ok(&sandbox, write("/src/inner/file", "x"));
  // `ln -s src/inner dst`: copying src to dst copies it into src/inner,
  // which the copy then lists again, forever.
  ok(&sandbox, symlink("src/inner", "/dst"));
  assert_eq!(errno(&sandbox, copy("/src", "/dst")), Errno::Einval);
  assert!(!exists(&sandbox, "/src/inner/inner"));

  // The same through a symlink further down an existing destination.
  ok(&sandbox, mkdir("/existing"));
  ok(&sandbox, symlink("/src", "/existing/inner"));
  assert_eq!(errno(&sandbox, copy("/src", "/existing")), Errno::Einval);
  assert!(!exists(&sandbox, "/src/inner/inner"));

  // With no_replace, an existing destination is an error of its own, and
  // the link isn't followed.
  let request = Request::Copy {
    from: "/src".into(),
    to: "/dst".into(),
    recursive: true,
    no_replace: true,
  };
  assert_eq!(errno(&sandbox, request), Errno::Eexist);

  // A symlink that leads out of the tree is copied into as before.
  ok(&sandbox, mkdir("/out"));
  ok(&sandbox, symlink("/out", "/to-out"));
  ok(&sandbox, copy("/src", "/to-out"));
  assert_eq!(read(&sandbox, "/out/inner/file"), b"x");
}

fn open_write(path: &str) -> Request {
  Request::Open {
    path: path.into(),
    flags: OpenFlags {
      write: true,
      create: true,
      ..OpenFlags::default()
    },
    mode: 0o644,
  }
}

#[test]
fn host_files_cannot_be_made_sparse_by_writing_far_past_the_end() {
  let host = tempfile::tempdir().expect("tempdir");
  let sandbox = Sandbox::builder()
    .mount("/host", HostDir::writable(host.path()).expect("host dir"))
    .build()
    .expect("sandbox");
  let fd = ok(&sandbox, open_write("/host/file")).fd().expect("fd");
  for offset in [pocket_abi::MAX_FILE_SIZE, 1 << 40, u64::MAX - 1] {
    let write = Request::Write {
      fd,
      offset: Some(offset),
      data: b"x".to_vec(),
    };
    assert_eq!(errno(&sandbox, write), Errno::Efbig, "offset {offset}");
  }
  let length = || {
    std::fs::metadata(host.path().join("file"))
      .expect("stat")
      .len()
  };
  assert_eq!(length(), 0, "the file is untouched");

  // The last byte a file may hold can still be written.
  let write = Request::Write {
    fd,
    offset: Some(pocket_abi::MAX_FILE_SIZE - 1),
    data: b"x".to_vec(),
  };
  ok(&sandbox, write);
  assert_eq!(length(), pocket_abi::MAX_FILE_SIZE);
}

/// Launches nothing: each child exits at once.
struct Exits;

impl pocket_sandbox::Launcher for Exits {
  fn launch(
    &self,
    _executable: pocket_sandbox::Executable,
    launched: pocket_sandbox::Launched,
  ) -> pocket_abi::SysResult<()> {
    launched.exit(0);
    Ok(())
  }
}

fn spawn_with(program: &str, fds: Vec<(u32, u32)>) -> Request {
  Request::Spawn {
    program: program.to_owned(),
    args: Vec::new(),
    env: Vec::new(),
    cwd: None,
    stdio: [
      pocket_abi::Stdio::Null,
      pocket_abi::Stdio::Null,
      pocket_abi::Stdio::Null,
    ],
    fds,
  }
}

#[test]
fn a_child_cannot_be_given_more_fds_than_the_cap() {
  let sandbox = Sandbox::builder()
    .exec("/")
    .launcher(Exits)
    .build()
    .expect("sandbox");
  ok(&sandbox, write("/run", "#!/bin/sh\n"));
  ok(
    &sandbox,
    Request::SetAttr {
      target: AttrTarget::Path {
        path: "/run".into(),
        follow: true,
      },
      mode: Some(0o755),
      atime: None,
      mtime: None,
      size: None,
    },
  );
  // Every entry names the same open fd: nothing else bounds how many.
  let many = (3..3 + 2048).map(|child| (child, 1)).collect();
  assert_eq!(errno(&sandbox, spawn_with("/run", many)), Errno::Emfile);
  let few = (3..13).map(|child| (child, 1)).collect();
  assert!(matches!(
    ok(&sandbox, spawn_with("/run", few)),
    Reply::Spawned { .. }
  ));
}
