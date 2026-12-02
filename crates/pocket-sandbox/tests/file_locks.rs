use std::sync::Arc;

use pocket_abi::{Errno, Fd, LockKind, OpenFlags, Reply, Request};
use pocket_sandbox::{ProcessImage, Sandbox};
use pocket_vfs::Memory;

fn open(sandbox: &Sandbox, path: &str) -> Fd {
  sandbox
    .root()
    .request(Request::Open {
      path: path.into(),
      flags: OpenFlags {
        read: true,
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
    })
    .expect("open")
    .fd()
    .expect("fd")
}

fn locking(fd: Fd, kind: LockKind, range: Option<(u64, u64)>) -> Request {
  Request::Lock {
    fd,
    kind,
    range,
    wait: false,
  }
}

fn close(sandbox: &Sandbox, fd: Fd) {
  sandbox
    .root()
    .request(Request::Close { fd })
    .expect("close");
}

#[test]
fn file_locks_follow_backend_identity_and_last_duplicate_close() {
  let fs = Arc::new(Memory::transient());
  let first = Sandbox::builder()
    .mount_shared("/data", fs.clone())
    .mount_shared("/alias", fs.clone())
    .build()
    .expect("first sandbox");
  let second = Sandbox::builder()
    .mount_shared("/other", fs)
    .build()
    .expect("second sandbox");
  let owner = open(&first, "/data/db");
  first
    .root()
    .request(Request::Link {
      existing: "/data/db".into(),
      new: "/data/hardlink".into(),
    })
    .expect("hard link");
  let alias = open(&first, "/alias/hardlink");
  let contender = open(&second, "/other/db");
  first
    .root()
    .request(locking(owner, LockKind::Exclusive, None))
    .unwrap();
  for (sandbox, fd) in [(&first, alias), (&second, contender)] {
    assert_eq!(
      sandbox
        .root()
        .request(locking(fd, LockKind::Shared, None))
        .unwrap_err()
        .errno,
      Errno::Eagain
    );
  }
  let duplicate = first
    .root()
    .request(Request::Dup {
      fd: owner,
      to: None,
    })
    .unwrap()
    .fd()
    .unwrap();
  close(&first, owner);
  close(&first, alias);
  assert_eq!(
    second
      .root()
      .request(locking(contender, LockKind::Exclusive, None))
      .unwrap_err()
      .errno,
    Errno::Eagain
  );
  close(&first, duplicate);
  second
    .root()
    .request(locking(contender, LockKind::Exclusive, None))
    .unwrap();
}

#[test]
fn file_lock_upgrades_and_partial_unlocks_preserve_other_ranges() {
  let sandbox = Sandbox::builder().build().unwrap();
  let first = open(&sandbox, "/db");
  let second = open(&sandbox, "/db");
  for fd in [first, second] {
    sandbox
      .root()
      .request(locking(fd, LockKind::Shared, Some((10, 20))))
      .unwrap();
  }
  assert_eq!(
    sandbox
      .root()
      .request(locking(first, LockKind::Exclusive, Some((10, 20))))
      .unwrap_err()
      .errno,
    Errno::Eagain
  );
  close(&sandbox, second);
  sandbox
    .root()
    .request(locking(first, LockKind::Exclusive, Some((10, 20))))
    .unwrap();
  sandbox
    .root()
    .request(Request::Unlock {
      fd: first,
      range: Some((15, 5)),
    })
    .unwrap();
  let second = open(&sandbox, "/db");
  sandbox
    .root()
    .request(locking(second, LockKind::Exclusive, Some((15, 5))))
    .unwrap();
  for range in [(10, 5), (20, 10)] {
    assert_eq!(
      sandbox
        .root()
        .request(locking(second, LockKind::Shared, Some(range)))
        .unwrap_err()
        .errno,
      Errno::Eagain
    );
  }
  sandbox
    .root()
    .request(locking(first, LockKind::Shared, Some((10, 5))))
    .unwrap();
  sandbox
    .root()
    .request(locking(second, LockKind::Shared, Some((10, 5))))
    .unwrap();
  assert_eq!(
    sandbox
      .root()
      .request(locking(first, LockKind::Exclusive, Some((u64::MAX, 2))))
      .unwrap_err()
      .errno,
    Errno::Einval
  );
  sandbox
    .root()
    .request(locking(first, LockKind::Exclusive, Some((u64::MAX, 0))))
    .unwrap();
  assert_eq!(
    sandbox
      .root()
      .request(locking(second, LockKind::Shared, Some((u64::MAX, 1))))
      .unwrap_err()
      .errno,
    Errno::Eagain
  );
}

#[test]
fn held_file_locks_refuse_checkpoint_draft_and_swap_before_publication() {
  let sandbox = Sandbox::builder().build().unwrap();
  let fd = open(&sandbox, "/db");
  let checkpoint = sandbox
    .checkpoint(vec![ProcessImage::root("checkpoint")])
    .unwrap();
  let draft = sandbox.draft(vec![ProcessImage::root("draft")]).unwrap();
  let head = sandbox.head().unwrap().unwrap().generation;
  sandbox
    .root()
    .request(locking(fd, LockKind::Shared, None))
    .unwrap();
  assert_eq!(
    sandbox
      .checkpoint(vec![ProcessImage::root("locked")])
      .unwrap_err()
      .errno,
    Errno::Ebusy
  );
  assert_eq!(
    sandbox
      .draft(vec![ProcessImage::root("locked")])
      .unwrap_err()
      .errno,
    Errno::Ebusy
  );
  assert_eq!(sandbox.swap_in(&draft).unwrap_err().errno, Errno::Ebusy);
  assert_eq!(
    sandbox.restore_checkpoint(&checkpoint).unwrap_err().errno,
    Errno::Ebusy
  );
  assert_eq!(sandbox.head().unwrap().unwrap().generation, head);
  assert_eq!(sandbox.drafted().unwrap().unwrap().images, draft.images);
  assert!(matches!(
    sandbox.root().request(Request::Unlock { fd, range: None }),
    Ok(Reply::Unit)
  ));
  sandbox.swap_in(&draft).expect("swap after unlock");
  sandbox
    .checkpoint(vec![ProcessImage::root("unlocked")])
    .expect("checkpoint after unlock");
}

#[derive(Clone, Default)]
struct HeldChild(Arc<std::sync::Mutex<Option<pocket_sandbox::Launched>>>);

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

#[test]
fn abandoned_programs_close_locking_descriptors_without_unlocking_children() {
  let fs = Arc::new(Memory::transient());
  let child = HeldChild::default();
  let first = Sandbox::builder()
    .exec("/")
    .mount_shared("/data", fs.clone())
    .launcher(child.clone())
    .build()
    .unwrap();
  let second = Sandbox::builder()
    .exec("/")
    .mount_shared("/data", fs)
    .build()
    .unwrap();
  first
    .write_file("/child", b"#!/missing/interpreter\n", 0o755)
    .unwrap();
  let fd = open(&first, "/data/db");
  let duplicate = first
    .root()
    .request(Request::Dup { fd, to: None })
    .unwrap()
    .fd()
    .unwrap();
  first
    .root()
    .request(locking(fd, LockKind::Exclusive, None))
    .unwrap();
  first
    .root()
    .request(Request::Spawn {
      program: "/child".into(),
      args: Vec::new(),
      env: Vec::new(),
      cwd: None,
      stdio: [pocket_abi::Stdio::Null; 3],
      fds: vec![(fd, 3)],
    })
    .unwrap();
  first.root().abandon();
  for fd in [fd, duplicate] {
    assert_eq!(
      first
        .root()
        .request(Request::Fstat { fd })
        .unwrap_err()
        .errno,
      Errno::Ebadf
    );
  }
  let contender = open(&second, "/data/db");
  assert_eq!(
    second
      .root()
      .request(locking(contender, LockKind::Exclusive, None))
      .unwrap_err()
      .errno,
    Errno::Eagain
  );
  child.0.lock().unwrap().take().unwrap().exit(0);
  second
    .root()
    .request(locking(contender, LockKind::Exclusive, None))
    .unwrap();
}
