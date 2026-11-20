use std::path::Path;

use pocket_abi::{Errno, MountCaps, OpenFlags, Reply, Request};
use pocket_sandbox::{DirStore, ProcessImage, Sandbox, WritebackPolicy, WritebackTicks};
use pocket_vfs::MemoryStore;

fn open(path: &Path, recover: bool) -> Sandbox {
  builder(path, recover).build().expect("sandbox")
}

fn builder(path: &Path, recover: bool) -> pocket_sandbox::Builder {
  let store = DirStore::open(path).expect("store");
  let manifests = store.manifests("files").expect("manifests");
  Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store).open())
    .manifests(manifests)
    .recover_filesystem(recover)
}

fn write(sandbox: &Sandbox, data: &str) {
  sandbox
    .request(Request::WriteFile {
      path: "/file".into(),
      data: data.as_bytes().to_vec(),
      flags: OpenFlags {
        write: true,
        create: true,
        truncate: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
      atomic: false,
    })
    .expect("write");
}

fn read(sandbox: &Sandbox) -> Vec<u8> {
  sandbox
    .request(Request::ReadFile {
      path: "/file".into(),
      max: None,
    })
    .expect("read")
    .bytes()
    .expect("bytes")
}

fn sync(sandbox: &Sandbox) {
  let Reply::Fd(fd) = sandbox
    .request(Request::Open {
      path: "/file".into(),
      flags: OpenFlags::read_only(),
      mode: 0,
    })
    .expect("open")
  else {
    panic!("fd")
  };
  sandbox
    .request(Request::Sync {
      fd,
      data_only: true,
    })
    .expect("sync");
}

#[test]
fn sync_recovers_uncommitted_files_without_advancing_the_head() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  write(&sandbox, "synced");
  sync(&sandbox);
  assert!(sandbox.head().expect("head").is_none());
  write(&sandbox, "not synced");
  let recovered = open(dir.path(), true);
  assert_eq!(read(&recovered), b"synced");
  recovered.commit().expect("commit recovered writes");
  assert_eq!(read(&open(dir.path(), true)), b"synced");
}

#[test]
fn newer_files_are_never_restored_under_an_older_engine() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  write(&sandbox, "checkpoint");
  sandbox
    .checkpoint(vec![ProcessImage::root("heap")])
    .expect("checkpoint");
  write(&sandbox, "synced later");
  sync(&sandbox);
  let latest = open(dir.path(), true);
  assert_eq!(read(&latest), b"synced later");
  assert_eq!(
    latest.restore_process().expect_err("heap is stale").errno,
    Errno::Estale
  );
  let checkpoint = open(dir.path(), false);
  assert_eq!(read(&checkpoint), b"checkpoint");
  checkpoint
    .restore_process()
    .expect("matching kernel and files");
}

#[test]
fn selecting_a_checkpoint_discards_the_recovered_draft() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  write(&sandbox, "checkpoint");
  let checkpoint = sandbox
    .checkpoint(vec![ProcessImage::root("heap")])
    .expect("checkpoint");
  write(&sandbox, "synced later");
  sync(&sandbox);
  let latest = open(dir.path(), true);
  latest.restore_checkpoint(&checkpoint).expect("restore");
  assert_eq!(read(&latest), b"checkpoint");
  assert!(
    latest
      .manifests()
      .filesystem_draft()
      .wait()
      .expect("draft")
      .is_none()
  );
  assert_eq!(read(&open(dir.path(), true)), b"checkpoint");
}

#[test]
fn abort_discards_a_persisted_filesystem_draft() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  write(&sandbox, "base");
  sandbox.commit().expect("commit");
  write(&sandbox, "discard");
  sync(&sandbox);
  sandbox.abort().expect("abort");
  assert!(
    sandbox
      .manifests()
      .filesystem_draft()
      .wait()
      .expect("draft")
      .is_none()
  );
  assert_eq!(read(&open(dir.path(), true)), b"base");
}

#[test]
fn a_commit_supersedes_the_filesystem_draft() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  write(&sandbox, "first");
  sandbox.flush().expect("flush");
  assert!(
    sandbox
      .manifests()
      .filesystem_draft()
      .wait()
      .expect("draft")
      .is_some()
  );
  sandbox.commit().expect("commit");
  assert!(
    sandbox
      .manifests()
      .filesystem_draft()
      .wait()
      .expect("draft")
      .is_none()
  );
}

#[test]
fn threshold_writeback_persists_without_an_explicit_sync() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = builder(dir.path(), true)
    .writeback(WritebackPolicy {
      bytes: 4,
      interval: None,
    })
    .build()
    .expect("sandbox");
  write(&sandbox, "threshold");
  assert!(sandbox.head().expect("head").is_none());
  assert_eq!(read(&open(dir.path(), true)), b"threshold");
}

#[test]
fn writes_below_the_threshold_wait_for_a_flush() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = builder(dir.path(), true)
    .writeback(WritebackPolicy {
      bytes: 1000,
      interval: None,
    })
    .build()
    .expect("sandbox");
  write(&sandbox, "small");
  assert!(
    open(dir.path(), true)
      .request(Request::ReadFile {
        path: "/file".into(),
        max: None
      })
      .is_err()
  );
}

#[test]
fn periodic_writeback_runs_when_ticked() {
  let dir = tempfile::tempdir().expect("tempdir");
  let ticks = WritebackTicks::new();
  let sandbox = builder(dir.path(), true)
    .writeback(WritebackPolicy {
      bytes: 0,
      interval: Some(std::time::Duration::from_secs(3600)),
    })
    .writeback_ticks(ticks.clone())
    .build()
    .expect("sandbox");
  write(&sandbox, "periodic");
  assert!(
    open(dir.path(), true)
      .request(Request::ReadFile {
        path: "/file".into(),
        max: None
      })
      .is_err()
  );
  ticks.tick();
  assert_eq!(read(&open(dir.path(), true)), b"periodic");
  assert!(sandbox.writeback_error().is_none());
}

#[test]
fn a_zero_interval_is_refused() {
  let dir = tempfile::tempdir().expect("tempdir");
  let error = builder(dir.path(), true)
    .writeback(WritebackPolicy {
      bytes: 0,
      interval: Some(std::time::Duration::ZERO),
    })
    .build()
    .expect_err("zero interval");
  assert_eq!(error.errno, Errno::Einval);
}

#[test]
fn ticks_return_once_the_sandbox_is_gone() {
  let dir = tempfile::tempdir().expect("tempdir");
  let ticks = WritebackTicks::new();
  let sandbox = builder(dir.path(), true)
    .writeback_ticks(ticks.clone())
    .build()
    .expect("sandbox");
  ticks.tick();
  drop(sandbox);
  ticks.tick();
}

#[test]
fn flush_and_close_flushes_and_closes_every_clone() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  let clone = sandbox.clone();
  write(&sandbox, "closed");
  sandbox.flush_and_close().expect("close");
  assert_eq!(
    clone.request(Request::Cwd).expect_err("closed").errno,
    Errno::Ebadf
  );
  assert_eq!(clone.capture().expect_err("closed").errno, Errno::Ebadf);
  assert_eq!(clone.commit().expect_err("closed").errno, Errno::Ebadf);
  assert_eq!(clone.flush().expect_err("closed").errno, Errno::Ebadf);
  assert_eq!(read(&open(dir.path(), true)), b"closed");
}

#[test]
fn invalid_checkpoint_kernel_preserves_dirty_files_and_the_recoverable_draft() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  write(&sandbox, "checkpoint");
  let checkpoint = sandbox
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  write(&sandbox, "synced after checkpoint");
  sandbox.flush().unwrap();
  let draft = sandbox
    .manifests()
    .filesystem_draft()
    .wait()
    .unwrap()
    .unwrap();
  write(&sandbox, "dirty after sync");

  for invalid in 0..3 {
    let mut selected = checkpoint.clone();
    let kernel = selected.kernel.as_mut().unwrap();
    let expected = match invalid {
      0 => {
        kernel.version = pocket_sandbox::KERNEL_STATE_VERSION + 1;
        Errno::Enosys
      }
      1 => {
        kernel.runtime = None;
        Errno::Einval
      }
      _ => {
        kernel.runtime.as_mut().unwrap().table.next = 1;
        Errno::Einval
      }
    };
    assert_eq!(
      sandbox.restore_checkpoint(&selected).unwrap_err().errno,
      expected
    );
    assert_eq!(read(&sandbox), b"dirty after sync");
    assert_eq!(
      sandbox.manifests().filesystem_draft().wait().unwrap(),
      Some(draft.clone())
    );
    assert_eq!(sandbox.head().unwrap(), Some(checkpoint.clone()));
  }
  drop(sandbox);
  assert_eq!(read(&open(dir.path(), true)), b"synced after checkpoint");
}

#[test]
fn invalid_execution_draft_kernel_does_not_replace_dirty_files() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  write(&sandbox, "committed");
  sandbox.commit().unwrap();
  write(&sandbox, "execution draft");
  let mut draft = sandbox.draft(vec![ProcessImage::root("image")]).unwrap();
  write(&sandbox, "synced after draft");
  sandbox.flush().unwrap();
  let files = sandbox.manifests().filesystem_draft().wait().unwrap();
  write(&sandbox, "dirty after sync");
  draft.kernel.as_mut().unwrap().runtime = None;
  assert_eq!(sandbox.swap_in(&draft).unwrap_err().errno, Errno::Einval);
  assert_eq!(read(&sandbox), b"dirty after sync");
  assert_eq!(
    sandbox.manifests().filesystem_draft().wait().unwrap(),
    files
  );
}

#[test]
fn a_draft_is_not_recovered_into_a_different_mount_binding() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  write(&sandbox, "synced");
  sandbox.flush().expect("flush");
  let error = builder(dir.path(), true)
    .mount_identity("/", "another dataset")
    .build()
    .expect_err("different binding");
  assert_eq!(error.errno, Errno::Estale);
  builder(dir.path(), false)
    .mount_identity("/", "another dataset")
    .build()
    .expect("a committed start ignores the draft");
}

#[test]
fn restore_process_without_a_checkpoint_keeps_the_recovered_files() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  write(&sandbox, "committed");
  sandbox.commit().expect("commit");
  write(&sandbox, "synced");
  sync(&sandbox);
  let recovered = open(dir.path(), true);
  recovered
    .restore_process()
    .expect("a plain commit has no process to restore");
  assert_eq!(read(&recovered), b"synced");
}

fn two_mounts(path: &Path) -> Sandbox {
  let store = DirStore::open(path).expect("store");
  let manifests = store.manifests("files").expect("manifests");
  Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .mount(
      "/other",
      MemoryStore::durable(MountCaps::VERSIONED, store).open(),
    )
    .manifests(manifests)
    .build()
    .expect("sandbox")
}

fn exists(sandbox: &Sandbox, path: &str) -> bool {
  sandbox
    .request(Request::Stat {
      path: path.into(),
      follow: true,
    })
    .is_ok()
}

fn mkdir(sandbox: &Sandbox, path: &str) {
  sandbox
    .request(Request::Mkdir {
      path: path.into(),
      recursive: false,
      mode: 0o755,
    })
    .expect("mkdir");
}

#[test]
fn a_swap_in_replaces_recovered_files_its_draft_left_unchanged() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = two_mounts(dir.path());
  sandbox.commit().expect("commit");
  write(&sandbox, "drafted");
  let draft = sandbox
    .draft(vec![ProcessImage::root("image")])
    .expect("draft");
  mkdir(&sandbox, "/other/later");
  sandbox.flush().expect("flush");
  drop(sandbox);
  let recovered = two_mounts(dir.path());
  assert!(exists(&recovered, "/other/later"));
  recovered.swap_in(&draft).expect("swap in");
  assert_eq!(read(&recovered), b"drafted");
  assert!(!exists(&recovered, "/other/later"));
}

#[test]
fn recovered_files_outlive_a_stale_draft() {
  let dir = tempfile::tempdir().expect("tempdir");
  let sandbox = open(dir.path(), true);
  write(&sandbox, "committed");
  sandbox.commit().expect("commit");
  write(&sandbox, "synced and recovered");
  sync(&sandbox);
  drop(sandbox);
  let recovered = open(dir.path(), true);
  let other = open(dir.path(), false);
  other.commit().expect("another sandbox moves the head");
  drop(other);
  DirStore::open(dir.path())
    .expect("store")
    .collect_with_grace(std::time::Duration::ZERO)
    .expect("collect");
  assert_eq!(read(&recovered), b"synced and recovered");
}
