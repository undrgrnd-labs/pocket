use std::path::Path;
use std::process::Command;

use pocket_abi::{Errno, MountCaps, OpenFlags, RemoveKind, Reply, Request};
use pocket_sandbox::{DirStore, ProcessImage, Sandbox};
use pocket_vfs::MemoryStore;

const CHILD_ROOT: &str = "POCKET_RECOVERY_TEST_ROOT";
const CHILD_KIND: &str = "POCKET_RECOVERY_TEST_KIND";
const SEED: u64 = 0x1967_1031;

fn open(path: &Path, recover_filesystem: bool) -> Sandbox {
  let store = DirStore::open(path).expect("store");
  Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(store.manifests("process").expect("manifest log"))
    .seed(SEED)
    .recover_filesystem(recover_filesystem)
    .build()
    .expect("sandbox")
}

fn write(sandbox: &Sandbox, text: &str) {
  sandbox
    .root()
    .request(Request::WriteFile {
      path: "/result".into(),
      data: text.as_bytes().to_vec(),
      flags: OpenFlags {
        create: true,
        write: true,
        truncate: true,
        ..OpenFlags::default()
      },
      mode: 0o640,
      atomic: false,
    })
    .expect("write");
}

fn random(sandbox: &Sandbox, len: u32) -> Vec<u8> {
  sandbox
    .root()
    .request(Request::Random { len })
    .expect("random")
    .bytes()
    .expect("bytes")
}

fn child(path: &Path, kind: &str) {
  let result = Command::new(std::env::current_exe().expect("test executable"))
    .args(["--exact", "recovery_writer", "--nocapture"])
    .env(CHILD_ROOT, path)
    .env(CHILD_KIND, kind)
    .output()
    .expect("run recovery writer");
  assert!(
    result.status.success(),
    "writer failed: {}\n{}",
    String::from_utf8_lossy(&result.stdout),
    String::from_utf8_lossy(&result.stderr)
  );
}

fn write_orphan(sandbox: &Sandbox) {
  write(sandbox, "orphan bytes kept");
  let Reply::Fd(fd) = sandbox
    .root()
    .request(Request::Open {
      path: "/result".into(),
      flags: OpenFlags {
        read: true,
        write: true,
        ..OpenFlags::default()
      },
      mode: 0o640,
    })
    .expect("open orphan")
  else {
    panic!("expected descriptor")
  };
  assert_eq!(fd, 3);
  let bytes = sandbox
    .root()
    .request(Request::Read {
      fd,
      offset: None,
      len: 7,
    })
    .unwrap()
    .bytes()
    .unwrap();
  assert_eq!(bytes, b"orphan ");
  assert_eq!(
    sandbox
      .root()
      .request(Request::Dup { fd, to: None })
      .unwrap(),
    Reply::Fd(4)
  );
  sandbox
    .root()
    .request(Request::Remove {
      path: "/result".into(),
      kind: RemoveKind::File,
    })
    .expect("unlink while open");
  let checkpoint = sandbox
    .checkpoint(vec![ProcessImage::root("test-engine")])
    .unwrap();
  assert_eq!(checkpoint.kernel.unwrap().orphans.len(), 1);
  sandbox
    .root()
    .request(Request::Write {
      fd,
      offset: Some(0),
      data: b"after checkpoint".to_vec(),
    })
    .unwrap();
}

#[test]
fn recovery_writer() {
  let Some(path) = std::env::var_os(CHILD_ROOT) else {
    return;
  };
  let sandbox = open(Path::new(&path), true);
  match std::env::var(CHILD_KIND).expect("writer kind").as_str() {
    "sync" => {
      write(&sandbox, "synced");
      let Reply::Fd(fd) = sandbox
        .root()
        .request(Request::Open {
          path: "/result".into(),
          flags: OpenFlags {
            read: true,
            write: true,
            ..OpenFlags::default()
          },
          mode: 0o640,
        })
        .expect("open")
      else {
        panic!("expected descriptor");
      };
      sandbox
        .root()
        .request(Request::Sync {
          fd,
          data_only: true,
        })
        .expect("sync barrier");
      write(&sandbox, "not synced");
    }
    "checkpoint" => {
      write(&sandbox, "checkpoint");
      random(&sandbox, 17);
      sandbox
        .checkpoint(vec![ProcessImage::root("test-engine")])
        .expect("checkpoint");
      random(&sandbox, 31);
      write(&sandbox, "after checkpoint");
    }
    "orphan" => write_orphan(&sandbox),
    other => panic!("unknown writer kind {other}"),
  }
  std::process::exit(0);
}

#[test]
fn guest_sync_survives_process_exit_without_a_commit_or_close() {
  let dir = tempfile::tempdir().expect("directory");
  child(dir.path(), "sync");
  let sandbox = open(dir.path(), true);
  assert!(sandbox.head().expect("head").is_none());
  assert_eq!(
    sandbox
      .request(Request::ReadFile {
        path: "/result".into(),
        max: None,
      })
      .expect("recover synced file")
      .bytes()
      .expect("bytes"),
    b"synced"
  );
}

#[test]
fn checkpoint_rng_resumes_across_process_exit() {
  let dir = tempfile::tempdir().expect("directory");
  child(dir.path(), "checkpoint");
  let sandbox = open(dir.path(), false);
  sandbox.restore_process().expect("restore kernel");
  let reference = Sandbox::builder().seed(SEED).build().expect("reference");
  random(&reference, 17);
  assert_eq!(random(&sandbox, 31), random(&reference, 31));
  assert_eq!(
    sandbox
      .request(Request::ReadFile {
        path: "/result".into(),
        max: None,
      })
      .expect("checkpoint file")
      .bytes()
      .expect("bytes"),
    b"checkpoint"
  );
}

#[test]
fn an_unlinked_open_file_and_shared_offset_survive_process_exit() {
  let dir = tempfile::tempdir().expect("directory");
  child(dir.path(), "orphan");
  let sandbox = open(dir.path(), false);
  sandbox.restore_process().expect("restore orphan");
  assert_eq!(
    sandbox
      .root()
      .request(Request::Read {
        fd: 4,
        offset: None,
        len: 5,
      })
      .unwrap()
      .bytes()
      .unwrap(),
    b"bytes"
  );
  assert_eq!(
    sandbox
      .root()
      .request(Request::Read {
        fd: 3,
        offset: None,
        len: 20,
      })
      .unwrap()
      .bytes()
      .unwrap(),
    b" kept"
  );
  assert_eq!(
    sandbox
      .root()
      .request(Request::Stat {
        path: "/result".into(),
        follow: true,
      })
      .unwrap_err()
      .errno,
    Errno::Enoent
  );
  sandbox
    .root()
    .request(Request::Write {
      fd: 4,
      offset: Some(0),
      data: b"restored".to_vec(),
    })
    .unwrap();
  assert_eq!(
    sandbox
      .root()
      .request(Request::Read {
        fd: 3,
        offset: Some(0),
        len: 8,
      })
      .unwrap()
      .bytes()
      .unwrap(),
    b"restored"
  );
}
