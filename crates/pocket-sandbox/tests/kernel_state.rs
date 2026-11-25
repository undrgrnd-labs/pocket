//! The root process's kernel state in drafts and checkpoints: descriptors,
//! open files shared by `dup`, pipes, files deleted while open, the working
//! directory and the rest, put back by a swap-in or a checkpoint restore in a
//! sandbox built over a reopened store.

use std::path::Path;

use pocket_abi::{
  AttrTarget, Completion, Errno, Fd, Kernel, MountCaps, OpenFlags, PathRef, RemoveKind,
  RenameMode, Reply, Request, SysResult, Whence,
};
use pocket_sandbox::{
  DirStore, Draft, KERNEL_STATE_VERSION, Limits, ProcessImage, Sandbox,
};
use pocket_vfs::{HostDir, MemoryStore};

fn build(store: &DirStore, host: Option<&Path>) -> Sandbox {
  let mut builder = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(store.manifests("agent").expect("manifests"));
  if let Some(host) = host {
    builder = builder.mount("/host", HostDir::open(host).expect("host dir"));
  }
  builder.build().expect("sandbox")
}

fn ask(sandbox: &Sandbox, request: Request) -> SysResult<Reply> {
  sandbox.root().request(request)
}

fn write_file(sandbox: &Sandbox, path: &str, text: &str) {
  ask(sandbox, Request::write_file(path, text))
    .unwrap_or_else(|error| panic!("write {path}: {error}"));
}

fn open(sandbox: &Sandbox, path: &str) -> Fd {
  open_with(
    sandbox,
    path,
    OpenFlags {
      read: true,
      write: true,
      ..OpenFlags::default()
    },
  )
}

fn open_with(sandbox: &Sandbox, path: &str, flags: OpenFlags) -> Fd {
  let reply = ask(
    sandbox,
    Request::Open {
      path: path.into(),
      flags,
      mode: 0o644,
    },
  );
  match reply.unwrap_or_else(|error| panic!("open {path}: {error}")) {
    Reply::Fd(fd) => fd,
    other => panic!("expected an fd, got {other:?}"),
  }
}

fn read(sandbox: &Sandbox, fd: Fd, len: u32) -> String {
  let bytes = ask(
    sandbox,
    Request::Read {
      fd,
      offset: None,
      len,
    },
  )
  .and_then(Reply::bytes)
  .unwrap_or_else(|error| panic!("read {fd}: {error}"));
  String::from_utf8(bytes).unwrap()
}

fn write(sandbox: &Sandbox, fd: Fd, text: &str) {
  ask(
    sandbox,
    Request::Write {
      fd,
      offset: None,
      data: text.as_bytes().to_vec(),
    },
  )
  .unwrap_or_else(|error| panic!("write {fd}: {error}"));
}

fn seek(sandbox: &Sandbox, fd: Fd, to: i64) {
  ask(
    sandbox,
    Request::Seek {
      fd,
      whence: Whence::Start,
      delta: to,
    },
  )
  .expect("seek");
}

fn cwd(sandbox: &Sandbox) -> String {
  match ask(sandbox, Request::Cwd).expect("cwd") {
    Reply::Path(path) => path,
    other => panic!("expected a path, got {other:?}"),
  }
}

fn umask(sandbox: &Sandbox) -> u32 {
  match ask(sandbox, Request::Umask { mask: None }).expect("umask") {
    Reply::Mask(mask) => mask,
    other => panic!("expected a mask, got {other:?}"),
  }
}

/// The descriptors `prepare` sets up.
struct Fds {
  file: Fd,
  dup: Fd,
  pipe_read: Fd,
  pipe_write: Fd,
}

/// Opens `/work/a.txt` and reads six bytes of it, dups that descriptor,
/// makes a pipe with bytes in it, changes directory and umask, and writes
/// to standard output without anyone draining it.
fn prepare(sandbox: &Sandbox) -> Fds {
  ask(
    sandbox,
    Request::Mkdir {
      path: "/work".into(),
      recursive: true,
      mode: 0o755,
    },
  )
  .expect("mkdir");
  write_file(sandbox, "/work/a.txt", "hello world");
  let file = open(sandbox, "/work/a.txt");
  assert_eq!(read(sandbox, file, 6), "hello ");
  let dup = match ask(sandbox, Request::Dup { fd: file, to: None }).unwrap() {
    Reply::Fd(fd) => fd,
    other => panic!("{other:?}"),
  };
  let (pipe_read, pipe_write) = match ask(sandbox, Request::Pipe).unwrap() {
    Reply::Pipe { read, write } => (read, write),
    other => panic!("{other:?}"),
  };
  write(sandbox, pipe_write, "queued");
  ask(
    sandbox,
    Request::Chdir {
      path: "/work".into(),
    },
  )
  .expect("chdir");
  ask(sandbox, Request::Umask { mask: Some(0o027) }).expect("umask");
  write(sandbox, 1, "undrained output");
  Fds {
    file,
    dup,
    pipe_read,
    pipe_write,
  }
}

/// Checks that `sandbox`'s root process is as `prepare` left it.
fn check(sandbox: &Sandbox, fds: &Fds) {
  assert_eq!(cwd(sandbox), "/work");
  assert_eq!(umask(sandbox), 0o027);
  // The dup shares the offset: it reads on from where the original stopped.
  assert_eq!(read(sandbox, fds.dup, 100), "world");
  seek(sandbox, fds.file, 0);
  assert_eq!(read(sandbox, fds.dup, 5), "hello");
  // Writes reach the file, which a relative path finds from the cwd.
  write(sandbox, fds.file, "!");
  let relative = open(sandbox, "a.txt");
  assert_eq!(read(sandbox, relative, 100), "hello!world");
  assert_eq!(read(sandbox, fds.pipe_read, 100), "queued");
  write(sandbox, fds.pipe_write, "more");
  assert_eq!(read(sandbox, fds.pipe_read, 100), "more");
  // The standard streams are still the sandbox's, with what wasn't drained.
  assert_eq!(sandbox.stdout(), b"undrained output");
  write(sandbox, 1, " and after");
  assert_eq!(sandbox.stdout(), b"undrained output and after");
}

/// Opens the store in `dir` and swaps in the draft in its slot.
fn swap_in(dir: &Path, host: Option<&Path>) -> Sandbox {
  let store = DirStore::open(dir).unwrap();
  let sandbox = build(&store, host);
  let draft = sandbox.drafted().unwrap().expect("a draft");
  sandbox.swap_in(&draft).expect("swap in");
  sandbox.resume(&draft, None).expect("resume");
  sandbox
}

#[test]
fn descriptors_pipes_and_cwd_survive_a_draft_and_swap_in() {
  let dir = tempfile::tempdir().unwrap();
  let fds = {
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    let fds = prepare(&sandbox);
    let draft = sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
    let kernel = draft.kernel.as_ref().expect("kernel state");
    assert_eq!(kernel.version, KERNEL_STATE_VERSION);
    let process = &kernel.processes[0];
    assert_eq!((process.pid, process.cwd.as_str()), (1, "/work"));
    let shared = |fd| process.fds.iter().find(|d| d.fd == fd).unwrap().file;
    assert_eq!(shared(fds.file), shared(fds.dup), "one open file for both");
    let stdout = kernel
      .pipes
      .iter()
      .find(|pipe| pipe.stdio == Some(1))
      .unwrap();
    assert_eq!(stdout.bytes, b"undrained output");
    fds
  };
  check(&swap_in(dir.path(), None), &fds);
}

#[test]
fn descriptors_pipes_and_cwd_survive_a_checkpoint_and_restore() {
  let dir = tempfile::tempdir().unwrap();
  let fds = {
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    let fds = prepare(&sandbox);
    let manifest = sandbox
      .checkpoint(vec![ProcessImage::root("image")])
      .unwrap();
    assert!(manifest.kernel.is_some());
    fds
  };
  let store = DirStore::open(dir.path()).unwrap();
  let sandbox = build(&store, None);
  // Built at the head, the root is a fresh process until it's restored.
  assert_eq!(cwd(&sandbox), "/");
  sandbox.restore_process().expect("restore");
  check(&sandbox, &fds);
}

#[test]
fn a_plain_commit_saves_no_kernel_state() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let sandbox = build(&store, None);
  prepare(&sandbox);
  assert_eq!(sandbox.commit().unwrap().kernel, None);
  let fresh = build(&store, None);
  fresh.restore_process().unwrap();
  assert_eq!(cwd(&fresh), "/");
}

/// Opens `/doomed.txt`, writes to it, and removes its only name.
fn orphan(sandbox: &Sandbox) -> Fd {
  write_file(sandbox, "/doomed.txt", "kept by its descriptor");
  let fd = open(sandbox, "/doomed.txt");
  ask(
    sandbox,
    Request::Remove {
      path: "/doomed.txt".into(),
      kind: RemoveKind::File,
    },
  )
  .expect("remove");
  fd
}

fn check_orphan(sandbox: &Sandbox, fd: Fd) {
  assert_eq!(read(sandbox, fd, 4), "kept");
  write(sandbox, fd, " still");
  seek(sandbox, fd, 0);
  // " still" wrote over " by it".
  assert_eq!(read(sandbox, fd, 100), "kept stills descriptor");
  let gone = ask(
    sandbox,
    Request::Stat {
      path: "/doomed.txt".into(),
      follow: true,
    },
  )
  .expect_err("no name");
  assert_eq!(gone.errno, Errno::Enoent);
}

#[test]
fn a_file_deleted_while_open_survives_a_swap_in() {
  let dir = tempfile::tempdir().unwrap();
  let fd = {
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    let fd = orphan(&sandbox);
    let draft = sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
    let kernel = draft.kernel.unwrap();
    assert_eq!(kernel.orphans.len(), 1);
    assert_eq!(kernel.orphans[0].bytes, b"kept by its descriptor");
    fd
  };
  let sandbox = swap_in(dir.path(), None);
  check_orphan(&sandbox, fd);
  // It has no name, so a commit doesn't save it.
  sandbox.commit().unwrap();
  let listing = build(&DirStore::open(dir.path()).unwrap(), None)
    .request(Request::Readdir {
      path: "/".into(),
      cursor: None,
      limit: 100,
    })
    .unwrap();
  assert_eq!(
    listing,
    Reply::Entries {
      entries: Vec::new(),
      next: None,
    }
  );
}

/// Opens `path`, sets its size to `size` without writing anything, and
/// removes its only name.
fn sparse_orphan(sandbox: &Sandbox, path: &str, size: u64) -> Fd {
  let fd = open_with(
    sandbox,
    path,
    OpenFlags {
      read: true,
      write: true,
      create: true,
      ..OpenFlags::default()
    },
  );
  ask(
    sandbox,
    Request::SetAttr {
      target: AttrTarget::Fd(fd),
      mode: None,
      atime: None,
      mtime: None,
      size: Some(size),
    },
  )
  .expect("truncate");
  ask(
    sandbox,
    Request::Remove {
      path: path.into(),
      kind: RemoveKind::File,
    },
  )
  .expect("remove");
  fd
}

#[test]
fn files_deleted_while_open_that_hold_more_than_the_limit_fail_a_draft_or_checkpoint() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let sandbox = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(store.manifests("agent").unwrap())
    .limits(Limits {
      orphan_bytes: 1 << 20,
      ..Limits::default()
    })
    .build()
    .unwrap();
  // Each fits alone, but not both together.
  let one = sparse_orphan(&sandbox, "/one", 600 << 10);
  sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
  let two = sparse_orphan(&sandbox, "/two", 600 << 10);
  let error = sandbox
    .draft(vec![ProcessImage::root("image")])
    .expect_err("too big");
  assert_eq!(error.errno, Errno::Efbig, "{error}");
  assert!(error.message.contains("deleted"), "{error}");
  ask(&sandbox, Request::Close { fd: two }).unwrap();

  // One that claims to be far larger is refused without being read whole.
  let huge = sparse_orphan(&sandbox, "/huge", 64 << 20);
  for result in [
    sandbox.draft(vec![ProcessImage::root("image")]).map(drop),
    sandbox
      .checkpoint(vec![ProcessImage::root("image")])
      .map(drop),
  ] {
    assert_eq!(result.expect_err("too big").errno, Errno::Efbig);
  }
  ask(&sandbox, Request::Close { fd: huge }).unwrap();
  let draft = sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
  assert_eq!(draft.kernel.unwrap().orphans[0].bytes.len(), 600 << 10);
  ask(&sandbox, Request::Close { fd: one }).unwrap();
}

#[test]
fn a_file_deleted_while_open_survives_a_checkpoint_restore() {
  let dir = tempfile::tempdir().unwrap();
  let fd = {
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    let fd = orphan(&sandbox);
    sandbox
      .checkpoint(vec![ProcessImage::root("image")])
      .unwrap();
    fd
  };
  let store = DirStore::open(dir.path()).unwrap();
  let sandbox = build(&store, None);
  sandbox.restore_process().unwrap();
  check_orphan(&sandbox, fd);
}

#[test]
fn a_directory_deleted_while_open_cannot_be_captured() {
  for draft in [false, true] {
    for (path, kind) in [
      ("/gone", RemoveKind::EmptyDir),
      ("/gone/child", RemoveKind::Recursive),
    ] {
      let dir = tempfile::tempdir().unwrap();
      let store = DirStore::open(dir.path()).unwrap();
      let sandbox = build(&store, None);
      sandbox.mkdir_all(path).unwrap();
      let fd = open_with(
        &sandbox,
        path,
        OpenFlags {
          directory: true,
          ..OpenFlags::read_only()
        },
      );
      let head = sandbox.commit().unwrap();
      let saved = sandbox.draft(vec![ProcessImage::root("linked")]).unwrap();
      ask(
        &sandbox,
        Request::Remove {
          path: "/gone".into(),
          kind,
        },
      )
      .unwrap();
      let images = vec![ProcessImage::root("deleted")];
      let result = if draft {
        sandbox.draft(images).map(|_| ())
      } else {
        sandbox.checkpoint(images).map(|_| ())
      };
      assert_eq!(result.unwrap_err().errno, Errno::Ebusy);
      assert_eq!(sandbox.manifests().head().wait().unwrap(), Some(head));
      assert_eq!(sandbox.drafted().unwrap(), Some(saved));
      ask(&sandbox, Request::Fstat { fd }).unwrap();
      ask(&sandbox, Request::Close { fd }).unwrap();
      let images = vec![ProcessImage::root("closed")];
      if draft {
        sandbox.draft(images).unwrap();
        swap_in(dir.path(), None);
      } else {
        sandbox.checkpoint(images).unwrap();
        build(&DirStore::open(dir.path()).unwrap(), None)
          .restore_process()
          .unwrap();
      }
    }
  }
}

#[test]
fn a_deleted_working_directory_cannot_be_captured() {
  for draft in [false, true] {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    sandbox.mkdir_all("/gone").unwrap();
    ask(
      &sandbox,
      Request::Chdir {
        path: "/gone".into(),
      },
    )
    .unwrap();
    let head = sandbox.commit().unwrap();
    ask(
      &sandbox,
      Request::Remove {
        path: "/gone".into(),
        kind: RemoveKind::EmptyDir,
      },
    )
    .unwrap();
    let images = vec![ProcessImage::root("deleted")];
    let result = if draft {
      sandbox.draft(images).map(|_| ())
    } else {
      sandbox.checkpoint(images).map(|_| ())
    };
    assert_eq!(result.unwrap_err().errno, Errno::Ebusy);
    assert_eq!(sandbox.manifests().head().wait().unwrap(), Some(head));
    assert!(sandbox.drafted().unwrap().is_none());
  }
}

#[test]
fn a_renamed_directory_descriptor_survives_capture() {
  for draft in [false, true] {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    sandbox.mkdir_all("/before").unwrap();
    write_file(&sandbox, "/before/item", "retained");
    let fd = open_with(
      &sandbox,
      "/before",
      OpenFlags {
        directory: true,
        ..OpenFlags::read_only()
      },
    );
    ask(
      &sandbox,
      Request::Rename {
        from: "/before".into(),
        to: "/after".into(),
        mode: RenameMode::default(),
      },
    )
    .unwrap();
    let images = vec![ProcessImage::root("renamed")];
    let restored = if draft {
      sandbox.draft(images).unwrap();
      swap_in(dir.path(), None)
    } else {
      sandbox.checkpoint(images).unwrap();
      let restored = build(&DirStore::open(dir.path()).unwrap(), None);
      restored.restore_process().unwrap();
      restored
    };
    assert_eq!(
      ask(
        &restored,
        Request::ReadFile {
          path: PathRef::at(fd, "item"),
          max: None,
        },
      )
      .and_then(Reply::bytes)
      .unwrap(),
      b"retained"
    );
  }
}

#[test]
fn a_live_host_file_cannot_be_captured_for_execution() {
  let dir = tempfile::tempdir().unwrap();
  let host = tempfile::tempdir().unwrap();
  std::fs::write(host.path().join("notes.txt"), "on the host").unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let sandbox = build(&store, Some(host.path()));
  let fd = open_with(&sandbox, "/host/notes.txt", OpenFlags::read_only());
  assert_eq!(read(&sandbox, fd, 3), "on ");
  let error = sandbox
    .draft(vec![ProcessImage::root("image")])
    .unwrap_err();
  assert_eq!(error.errno, Errno::Enosys);
  assert!(sandbox.drafted().unwrap().is_none());
  assert_eq!(read(&sandbox, fd, 100), "the host");
}

#[test]
fn a_pipe_read_waiting_at_the_draft_is_issued_again() {
  let dir = tempfile::tempdir().unwrap();
  let (read_end, write_end) = {
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    let (read_end, write_end) = match ask(&sandbox, Request::Pipe).unwrap() {
      Reply::Pipe { read, write } => (read, write),
      other => panic!("{other:?}"),
    };
    let mut kernel = sandbox.root();
    let waiting = kernel.submit(
      7,
      Request::Read {
        fd: read_end,
        offset: None,
        len: 100,
      },
    );
    assert!(waiting.is_none(), "the read waits for bytes");
    assert!(sandbox.in_flight()[0].reissuable());
    sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
    sandbox.abandon();
    (read_end, write_end)
  };
  let sandbox = swap_in(dir.path(), None);
  assert_eq!(sandbox.in_flight().len(), 1, "issued again");
  assert_eq!(sandbox.root().ready(), Vec::<Completion>::new());
  write(&sandbox, write_end, "late");
  let ready = sandbox.root().wait(None);
  assert_eq!(ready.len(), 1);
  assert_eq!(ready[0].id, 7);
  assert_eq!(ready[0].result, Ok(Reply::Bytes(b"late".to_vec())));
  let _ = read_end;
}

#[test]
fn a_pipe_whose_write_end_was_closed_reads_to_the_end_after_a_swap_in() {
  let dir = tempfile::tempdir().unwrap();
  let read_end = {
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    let (read_end, write_end) = match ask(&sandbox, Request::Pipe).unwrap() {
      Reply::Pipe { read, write } => (read, write),
      other => panic!("{other:?}"),
    };
    write(&sandbox, write_end, "last words");
    ask(&sandbox, Request::Close { fd: write_end }).unwrap();
    let draft = sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
    let pipe = &draft.kernel.unwrap().pipes[0];
    assert_eq!((pipe.readers, pipe.writers), (1, 0));
    read_end
  };
  let sandbox = swap_in(dir.path(), None);
  assert_eq!(read(&sandbox, read_end, 100), "last words");
  // No writer is left, so the next read is the end, not a wait.
  assert_eq!(read(&sandbox, read_end, 100), "");
}

#[test]
fn a_draft_without_kernel_state_swaps_in_to_a_fresh_process() {
  let dir = tempfile::tempdir().unwrap();
  {
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    prepare(&sandbox);
    sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
  }
  // Rewrite the slot as an older version wrote it.
  let path = dir.path().join("contexts/agent/draft");
  let mut old: serde_json::Value =
    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
  assert!(old.as_object_mut().unwrap().remove("kernel").is_some());
  std::fs::write(&path, serde_json::to_vec(&old).unwrap()).unwrap();
  let draft: Draft = serde_json::from_value(old).unwrap();
  assert_eq!(draft.kernel, None);

  let sandbox = swap_in(dir.path(), None);
  assert_eq!(cwd(&sandbox), "/");
  assert_eq!(umask(&sandbox), 0o022);
  let error = ask(
    &sandbox,
    Request::Read {
      fd: 3,
      offset: None,
      len: 1,
    },
  )
  .expect_err("no fd 3");
  assert_eq!(error.errno, Errno::Ebadf);
  // The files came back all the same.
  let fd = open(&sandbox, "/work/a.txt");
  assert_eq!(read(&sandbox, fd, 100), "hello world");
}

#[test]
fn a_kernel_state_from_a_later_version_is_refused() {
  let dir = tempfile::tempdir().unwrap();
  {
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
  }
  let path = dir.path().join("contexts/agent/draft");
  let mut draft: serde_json::Value =
    serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
  draft["kernel"]["version"] = serde_json::json!(KERNEL_STATE_VERSION + 1);
  std::fs::write(&path, serde_json::to_vec(&draft).unwrap()).unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let sandbox = build(&store, None);
  let draft = sandbox.drafted().unwrap().unwrap();
  let error = sandbox.swap_in(&draft).expect_err("too new");
  assert!(error.message.contains("kernel state version"), "{error}");
}

#[test]
fn orphan_recovery_avoids_guest_names_and_preserves_the_effect_sequence() {
  let dir = tempfile::tempdir().unwrap();
  let (fd, sequence) = {
    let store = DirStore::open(dir.path()).unwrap();
    let sandbox = build(&store, None);
    write_file(&sandbox, "/.pocket-orphan-0-1", "guest data");
    let fd = orphan(&sandbox);
    let saved = sandbox
      .checkpoint(vec![ProcessImage::root("image")])
      .unwrap();
    (fd, saved.kernel.unwrap().runtime.unwrap().sequence)
  };
  let store = DirStore::open(dir.path()).unwrap();
  let restored = build(&store, None);
  restored.restore_process().unwrap();
  check_orphan(&restored, fd);
  assert_eq!(
    ask(
      &restored,
      Request::ReadFile {
        path: "/.pocket-orphan-0-1".into(),
        max: None,
      }
    )
    .unwrap()
    .bytes()
    .unwrap(),
    b"guest data"
  );
  let saved = restored
    .checkpoint(vec![ProcessImage::root("next")])
    .unwrap();
  assert_eq!(saved.kernel.unwrap().runtime.unwrap().sequence, sequence);
}
