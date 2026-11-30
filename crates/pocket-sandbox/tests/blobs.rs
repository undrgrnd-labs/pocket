use std::sync::{Arc, Mutex};
use std::thread::ThreadId;

use pocket_abi::{
  DirEntry, Effect, Errno, OpenFlags, RemoveKind, RenameMode, Reply, Request, SysResult,
  mode,
};
use pocket_sandbox::Sandbox;
use pocket_sandbox::testing::{Bucket, Legacy, Store};
use pocket_vfs::{BlobFs, Blobs, Op};

mod common;
use common::read;

fn mounted(path: &str, fs: BlobFs) -> Sandbox {
  Sandbox::builder().mount(path, fs).build().expect("sandbox")
}

fn write(sandbox: &Sandbox, path: &str, text: &str, atomic: bool) -> SysResult<Reply> {
  sandbox.request(Request::WriteFile {
    path: path.into(),
    data: text.as_bytes().to_vec(),
    flags: OpenFlags::create_truncate(),
    mode: mode::FILE,
    atomic,
  })
}

fn list(sandbox: &Sandbox, path: &str) -> SysResult<Vec<String>> {
  let reply = sandbox.request(Request::Readdir {
    path: path.into(),
    cursor: None,
    limit: 100,
  })?;
  let Reply::Entries { entries, .. } = reply else {
    panic!("expected entries");
  };
  Ok(
    entries
      .into_iter()
      .map(|entry: DirEntry| entry.name)
      .collect(),
  )
}

fn errno<T: std::fmt::Debug>(result: SysResult<T>) -> Errno {
  result.expect_err("an error").errno
}

#[test]
fn a_get_and_put_backend_serves_whole_files() {
  let legacy = Legacy(Store::with(&[("reports/q3.txt", "revenue up")]));
  let sandbox = mounted("/legacy", BlobFs::new(legacy.clone()).directory("reports"));

  assert_eq!(
    read(&sandbox, "/legacy/reports/q3.txt").expect("read"),
    "revenue up"
  );
  write(&sandbox, "/legacy/reports/q4.txt", "flat", false).expect("write");
  assert_eq!(legacy.0.text("reports/q4.txt").as_deref(), Some("flat"));
  assert_eq!(
    read(&sandbox, "/legacy/reports/q4.txt").expect("read back"),
    "flat"
  );

  let effects = sandbox.unrecorded();
  assert_ne!(effects.len(), 0);
  assert!(
    effects
      .iter()
      .all(|record| record.effect == Effect::Immediate { idempotent: true })
  );
  assert!(!sandbox.interrupted());
}

#[test]
fn missing_operations_fail_with_enosys() {
  let legacy = Legacy(Store::with(&[("notes.txt", "keep")]));
  let sandbox = mounted("/legacy", BlobFs::new(legacy.clone()));

  assert_eq!(errno(list(&sandbox, "/legacy")), Errno::Enosys);
  assert_eq!(
    errno(sandbox.request(Request::Remove {
      path: "/legacy/notes.txt".into(),
      kind: RemoveKind::File,
    })),
    Errno::Enosys
  );
  assert_eq!(
    errno(sandbox.request(Request::Symlink {
      target: "notes.txt".to_owned(),
      path: "/legacy/link".into(),
    })),
    Errno::Enosys
  );
  assert_eq!(
    errno(sandbox.request(Request::Rename {
      from: "/legacy/notes.txt".into(),
      to: "/legacy/moved.txt".into(),
      mode: RenameMode::Replace,
    })),
    Errno::Enosys
  );
  assert_eq!(legacy.0.keys(), ["notes.txt"]);
}

#[test]
fn undeclared_directories_are_invisible_without_list() {
  let legacy = Legacy(Store::with(&[("hidden/data.txt", "there")]));
  let sandbox = mounted("/legacy", BlobFs::new(legacy));

  assert_eq!(
    errno(read(&sandbox, "/legacy/hidden/data.txt")),
    Errno::Enoent
  );
  assert_eq!(errno(read(&sandbox, "/legacy/absent.txt")), Errno::Enoent);
}

#[test]
fn atomic_writes_are_a_single_put() {
  let legacy = Legacy::default();
  let sandbox = mounted("/legacy", BlobFs::new(legacy.clone()));

  write(&sandbox, "/legacy/config.json", "{}", true).expect("atomic write");
  assert_eq!(legacy.0.puts(), ["config.json"]);
  assert_eq!(legacy.0.keys(), ["config.json"]);
}

#[test]
fn listing_backends_get_directories_from_key_prefixes() {
  let bucket = Bucket(Store::with(&[
    ("data/2024/jan.csv", "a,b"),
    ("data/2024/feb.csv", "c,d"),
    ("data/readme.md", "hello"),
  ]));
  let sandbox = mounted("/bucket", BlobFs::new(bucket.clone()));

  assert_eq!(list(&sandbox, "/bucket").expect("root"), ["data"]);
  assert_eq!(
    list(&sandbox, "/bucket/data").expect("data"),
    ["2024", "readme.md"]
  );
  assert_eq!(
    read(&sandbox, "/bucket/data/2024/feb.csv").expect("read"),
    "c,d"
  );

  sandbox
    .request(Request::Mkdir {
      path: "/bucket/out".into(),
      recursive: false,
      mode: 0o755,
    })
    .expect("mkdir");
  write(&sandbox, "/bucket/out/summary.txt", "2 files", false).expect("write");
  sandbox
    .request(Request::Rename {
      from: "/bucket/out/summary.txt".into(),
      to: "/bucket/data/summary.txt".into(),
      mode: RenameMode::Replace,
    })
    .expect("rename");
  assert_eq!(
    bucket.0.text("data/summary.txt").as_deref(),
    Some("2 files")
  );
  assert_eq!(bucket.0.text("out/summary.txt"), None);

  assert_eq!(
    errno(sandbox.request(Request::Remove {
      path: "/bucket/data/2024".into(),
      kind: RemoveKind::EmptyDir,
    })),
    Errno::Enotempty
  );
  sandbox
    .request(Request::Remove {
      path: "/bucket/out".into(),
      kind: RemoveKind::EmptyDir,
    })
    .expect("rmdir");
  assert_eq!(list(&sandbox, "/bucket").expect("root"), ["data"]);
}

#[test]
fn blob_mounts_are_external_and_never_versioned() {
  let sandbox = mounted("/bucket", BlobFs::new(Bucket::default()));
  write(&sandbox, "/bucket/sent.txt", "out the door", false).expect("write");

  let manifest = sandbox.commit().expect("commit");
  assert_eq!(manifest.version("/bucket"), None);
  sandbox.abort().expect("abort");
  assert_eq!(
    read(&sandbox, "/bucket/sent.txt").expect("not undone"),
    "out the door"
  );
}

struct Recorded(Arc<Mutex<Option<ThreadId>>>);

impl Blobs for Recorded {
  fn get(&self, key: &str, max: u64) -> Op<Option<Vec<u8>>> {
    *self.0.lock().expect("thread") = Some(std::thread::current().id());
    Op::from(pocket_vfs::get_within(key, Some(b"data"), max))
  }

  fn put(&self, _key: &str, _data: Vec<u8>) -> Op<()> {
    Op::ok(())
  }

  fn blocking(&self) -> bool {
    true
  }
}

#[test]
fn blocking_mounts_run_on_the_pool_without_configuration() {
  let thread = Arc::new(Mutex::new(None));
  let sandbox = Sandbox::builder()
    .mount("/slow", BlobFs::new(Recorded(Arc::clone(&thread))))
    .build()
    .expect("sandbox");
  let data = sandbox.read_file("/slow/notes.txt").expect("read");
  assert_eq!(data, b"data");
  let ran_on = thread.lock().expect("thread").expect("the mount was read");
  assert_ne!(ran_on, std::thread::current().id());
}
