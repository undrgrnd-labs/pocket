use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};

use pocket_abi::{MountCaps, SysResult, lock};
use pocket_conformance::{Backend, Level, Report, Subject, check, render};
use pocket_sandbox::DirStore;
use pocket_sandbox::testing::{Bucket, Legacy, Store};
use pocket_vfs::{BlobFs, HostDir, MemoryStore, Txn};

/// A directory removed when its backend drops, which is when `reports` is
/// done with its subjects.
fn directory() -> tempfile::TempDir {
  tempfile::tempdir().expect("tempdir")
}

struct Stores(MemoryStore);

impl Backend for Stores {
  fn mount(&self) -> SysResult<Arc<dyn Txn>> {
    Ok(Arc::new(self.0.open()))
  }
}

struct OnDisk {
  dir: tempfile::TempDir,
}

impl Backend for OnDisk {
  fn mount(&self) -> SysResult<Arc<dyn Txn>> {
    let store = DirStore::open(self.dir.path())?;
    Ok(Arc::new(
      MemoryStore::durable(MountCaps::VERSIONED, store).open(),
    ))
  }
}

struct Repository {
  dir: tempfile::TempDir,
}

impl Repository {
  fn new() -> Self {
    let dir = directory();
    pocket_git::GitStore::init(dir.path()).expect("init");
    Self { dir }
  }
}

impl Backend for Repository {
  fn mount(&self) -> SysResult<Arc<dyn Txn>> {
    Ok(Arc::new(
      pocket_git::GitStore::open(self.dir.path())?.open_empty(),
    ))
  }
}

struct Local {
  dir: tempfile::TempDir,
  writable: bool,
}

impl Backend for Local {
  fn mount(&self) -> SysResult<Arc<dyn Txn>> {
    Ok(if self.writable {
      Arc::new(HostDir::writable(self.dir.path())?)
    } else {
      Arc::new(HostDir::open(self.dir.path())?)
    })
  }

  fn seed(&self, path: &str, data: &[u8]) -> SysResult<bool> {
    let target = self.dir.path().join(path);
    if let Some(parent) = target.parent() {
      std::fs::create_dir_all(parent).expect("fixture directory");
    }
    std::fs::write(target, data).expect("fixture");
    Ok(true)
  }
}

struct BlobStore {
  objects: Store,
  lists: bool,
  directories: Mutex<BTreeSet<String>>,
}

impl BlobStore {
  fn new(lists: bool) -> Self {
    Self {
      objects: Store::default(),
      lists,
      directories: Mutex::new(BTreeSet::new()),
    }
  }
}

impl Backend for BlobStore {
  fn mount(&self) -> SysResult<Arc<dyn Txn>> {
    if self.lists {
      return Ok(Arc::new(BlobFs::new(Bucket(self.objects.clone()))));
    }
    let directories = lock(&self.directories);
    Ok(Arc::new(directories.iter().fold(
      BlobFs::new(Legacy(self.objects.clone())),
      |fs, directory| fs.directory(directory),
    )))
  }

  fn seed(&self, path: &str, data: &[u8]) -> SysResult<bool> {
    self
      .objects
      .objects()
      .insert(path.to_owned(), data.to_vec());
    let mut directories = lock(&self.directories);
    let mut current = path;
    while let Some((parent, _)) = current.rsplit_once('/') {
      directories.insert(parent.to_owned());
      current = parent;
    }
    Ok(true)
  }
}

fn subjects() -> Vec<Subject> {
  vec![
    Subject::new(
      "memory",
      "`Memory::new()`: the in-memory Scratch mount every sandbox starts with. Private, staged, published by commit.",
      || Box::new(Stores(MemoryStore::default())),
    ),
    Subject::new(
      "transient",
      "`Memory::transient()`: scratch that no checkpoint contains. Staged, discarded by restore and fork.",
      || Box::new(Stores(MemoryStore::new(MountCaps::TRANSIENT))),
    ),
    Subject::new(
      "versioned-memory",
      "`MemoryStore::new(MountCaps::VERSIONED)`: a versioned store whose versions are kept in memory.",
      || Box::new(Stores(MemoryStore::new(MountCaps::VERSIONED))),
    ),
    Subject::new(
      "versioned-disk",
      "`MemoryStore::durable(VERSIONED, DirStore)`: the versioned store, with its objects and manifests in a local directory. Every mount is a fresh store instance, as if from a new process.",
      || Box::new(OnDisk { dir: directory() }),
    ),
    Subject::new(
      "git",
      "`GitStore::open(path).open_empty()`: a bare git repository; each version is a commit, and concurrent commits combine with a three-way merge. Every mount opens the repository afresh, as if from a new process.",
      || Box::new(Repository::new()),
    ),
    Subject::new(
      "host-dir",
      "`HostDir::writable(path)`: a live local directory. External: writes reach the host immediately and can't be undone. Every operation runs on the blocking pool.",
      || {
        Box::new(Local {
          dir: directory(),
          writable: true,
        })
      },
    ),
    Subject::new(
      "host-dir-read-only",
      "`HostDir::open(path)`: a live local directory mounted read-only, like a docs mirror or a component's files.",
      || {
        Box::new(Local {
          dir: directory(),
          writable: false,
        })
      },
    ),
    Subject::new(
      "blob-bucket",
      "`BlobFs` over an object store with get, put, delete and list: the shape of an S3 prefix.",
      || Box::new(BlobStore::new(true)),
    ),
    Subject::new(
      "blob-get-put",
      "`BlobFs` over a store with only get and put, and its directories declared up front: the legacy-system minimum.",
      || Box::new(BlobStore::new(false)),
    ),
  ]
}

fn reports() -> &'static [Report] {
  static REPORTS: OnceLock<Vec<Report>> = OnceLock::new();
  REPORTS.get_or_init(|| {
    subjects()
      .iter()
      .map(|subject| {
        check(subject).unwrap_or_else(|error| panic!("{}: {error}", subject.name))
      })
      .collect()
  })
}

fn report_path() -> PathBuf {
  Path::new(env!("CARGO_MANIFEST_DIR")).join("REPORT.md")
}

#[test]
fn the_pressure_test_matches_the_checked_in_report() {
  let rendered = render(reports());
  if std::env::var_os("POCKET_BLESS").is_some() {
    std::fs::write(report_path(), &rendered).expect("write the report");
    return;
  }
  let expected = std::fs::read_to_string(report_path()).unwrap_or_default();
  assert!(
    expected == rendered,
    "REPORT.md is out of date; rerun with POCKET_BLESS=1 and review the diff\n\n{rendered}"
  );
}

#[test]
fn each_vfs_reaches_its_expected_level() {
  let expected = [
    ("memory", Some(Level::Full)),
    ("transient", Some(Level::Full)),
    ("versioned-memory", Some(Level::Full)),
    ("versioned-disk", Some(Level::Full)),
    ("git", Some(Level::Full)),
    ("host-dir", Some(Level::Full)),
    ("host-dir-read-only", Some(Level::Basic)),
    ("blob-bucket", Some(Level::Basic)),
    ("blob-get-put", Some(Level::Minimal)),
  ];
  let actual: Vec<_> = reports()
    .iter()
    .map(|report| (report.subject.as_str(), report.level()))
    .collect();
  assert_eq!(actual, expected);
}
