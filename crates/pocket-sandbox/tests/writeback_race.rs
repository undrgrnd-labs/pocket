use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use pocket_abi::testing::Latch;
use pocket_abi::{Errno, Kind, Metadata, MountCaps, OpenFlags, Reply, Request, SysError};
use pocket_sandbox::{
  DirManifests, DirStore, FsDraft, Manifest, Manifests, OutboxEntry, Sandbox,
  WritebackPolicy, WritebackTicks,
};
use pocket_vfs::{
  Attr, FileSystem, Memory, MemoryStore, NodeId, Op, Staged, Txn, Version,
};

#[derive(Clone, Default)]
struct Hold {
  entered: Latch,
  resume: Latch,
}

struct Gated {
  fs: Arc<Memory>,
  write: Option<Hold>,
  stage: Option<Hold>,
  after_stage: Option<Hold>,
  stages: Arc<AtomicUsize>,
  staged_again: Latch,
  restores: bool,
  fault: Option<Fault>,
  syncs: Arc<AtomicUsize>,
}

impl Gated {
  fn new(store: &DirStore) -> Self {
    Self {
      fs: Arc::new(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open()),
      write: None,
      stage: None,
      after_stage: None,
      stages: Arc::default(),
      staged_again: Latch::default(),
      restores: true,
      fault: None,
      syncs: Arc::default(),
    }
  }
}

impl FileSystem for Gated {
  fn caps(&self) -> MountCaps {
    self.fs.caps()
  }
  fn sync(&self, node: NodeId) -> Op<()> {
    self.syncs.fetch_add(1, Ordering::SeqCst);
    if let Some(error) = self
      .fault
      .as_ref()
      .and_then(|fault| fault.error(Point::Sync))
    {
      return Op::err(error);
    }
    self.fs.sync(node)
  }
  fn root(&self) -> NodeId {
    self.fs.root()
  }
  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId> {
    self.fs.lookup(dir, name)
  }
  fn parent(&self, dir: NodeId) -> Op<Option<(NodeId, String)>> {
    self.fs.parent(dir)
  }
  fn getattr(&self, node: NodeId) -> Op<Metadata> {
    self.fs.getattr(node)
  }
  fn create(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<NodeId> {
    self.fs.create(dir, name, kind, mode, exclusive)
  }
  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    self.fs.read(node, offset, len)
  }
  fn setattr(&self, node: NodeId, attr: Attr) -> Op<()> {
    self.fs.setattr(node, attr)
  }
  fn write(&self, node: NodeId, offset: u64, data: pocket_contracts::VmBytes) -> Op<u64> {
    let fs = Arc::clone(&self.fs);
    let hold = self.write.clone();
    Op::later(async move {
      if let Some(hold) = hold {
        hold.entered.open();
        hold.resume.wait();
      }
      fs.write(node, offset, data).await
    })
  }
}

impl Txn for Gated {
  fn recovery_provider(&self) -> (String, u32) {
    self.fs.recovery_provider()
  }
  fn base(&self) -> Option<Version> {
    self.fs.base()
  }
  fn stage(&self) -> Op<Option<Staged>> {
    if let Some(error) = self
      .fault
      .as_ref()
      .and_then(|fault| fault.error(Point::Stage))
    {
      return Op::err(error);
    }
    let fs = Arc::clone(&self.fs);
    let hold = self.stage.clone();
    let after = self.after_stage.clone();
    if self.stages.fetch_add(1, Ordering::SeqCst) >= 1 {
      self.staged_again.open();
    }
    Op::later(async move {
      if let Some(hold) = hold {
        hold.entered.open();
        hold.resume.wait();
      }
      let staged = fs.stage().await;
      if let Some(hold) = after {
        hold.entered.open();
        hold.resume.wait();
      }
      staged
    })
  }
  fn restores(&self) -> bool {
    self.restores
  }
  fn restore(&self, base: Option<&Version>, version: &Version) -> Op<()> {
    self.fs.restore(base, version)
  }
}

fn write_file(sandbox: &Sandbox, data: &[u8]) -> pocket_abi::SysResult<()> {
  write_at(sandbox, "/file", data)
}

fn write_at(sandbox: &Sandbox, path: &str, data: &[u8]) -> pocket_abi::SysResult<()> {
  sandbox
    .request(Request::WriteFile {
      path: path.into(),
      data: data.to_vec(),
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
      atomic: false,
    })
    .map(|_| ())
}

fn recovered(store: &DirStore, name: &str) -> Vec<u8> {
  recovered_at(store, name, "/file")
}

fn recovered_at(store: &DirStore, name: &str, path: &str) -> Vec<u8> {
  Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(store.manifests(name).expect("manifests"))
    .build()
    .expect("recovered")
    .request(Request::ReadFile {
      path: path.into(),
      max: None,
    })
    .expect("persisted file")
    .bytes()
    .expect("bytes")
}

fn policy(bytes: u64) -> WritebackPolicy {
  WritebackPolicy {
    bytes,
    interval: None,
  }
}

#[test]
fn a_write_that_completes_after_flush_stays_due_for_threshold_writeback() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let hold = Hold::default();
  let mut fs = Gated::new(&store);
  fs.write = Some(hold.clone());
  let sandbox = Sandbox::builder()
    .root(fs)
    .manifests(store.manifests("race").expect("manifests"))
    .writeback(policy(8))
    .build()
    .expect("sandbox");
  let writer = {
    let sandbox = sandbox.clone();
    std::thread::spawn(move || write_file(&sandbox, b"accepted"))
  };
  hold.entered.wait();
  sandbox
    .flush()
    .expect("flush before the accepted write completes");
  hold.resume.open();
  writer
    .join()
    .expect("writer")
    .expect("write and threshold flush");
  assert_eq!(recovered(&store, "race"), b"accepted");
}

#[test]
fn bytes_written_after_a_flush_staged_stay_due() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let hold = Hold::default();
  let mut fs = Gated::new(&store);
  fs.after_stage = Some(hold.clone());
  let sandbox = Sandbox::builder()
    .root(fs)
    .manifests(store.manifests("due").expect("manifests"))
    .writeback(policy(16))
    .build()
    .expect("sandbox");
  write_at(&sandbox, "/a", b"aaaa").expect("first write");
  let flusher = {
    let sandbox = sandbox.clone();
    std::thread::spawn(move || sandbox.flush())
  };
  hold.entered.wait();
  write_at(&sandbox, "/b", b"later").expect("write after the stage");
  hold.resume.open();
  flusher.join().expect("flusher").expect("flush");
  write_at(&sandbox, "/c", b"crosses it").expect("write over the threshold");
  assert_eq!(recovered_at(&store, "due", "/b"), b"later");
}

#[test]
fn contended_threshold_writeback_does_not_block_the_guest() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let hold = Hold::default();
  let mut fs = Gated::new(&store);
  fs.stage = Some(hold.clone());
  let staged_again = fs.staged_again.clone();
  let ticks = WritebackTicks::new();
  let sandbox = Sandbox::builder()
    .root(fs)
    .manifests(store.manifests("contended").expect("manifests"))
    .writeback(policy(4))
    .writeback_ticks(ticks.clone())
    .build()
    .expect("sandbox");
  let flusher = {
    let sandbox = sandbox.clone();
    std::thread::spawn(move || sandbox.flush())
  };
  hold.entered.wait();
  write_file(&sandbox, b"accepted").expect("write completes during a flush");
  hold.resume.open();
  flusher.join().expect("flusher").expect("flush");
  staged_again.wait();
  ticks.tick();
  assert!(sandbox.writeback_error().is_none());
  assert_eq!(recovered(&store, "contended"), b"accepted");
}

#[test]
fn a_failed_threshold_flush_leaves_the_write_and_reports_the_error() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let mut fs = Gated::new(&store);
  fs.restores = false;
  let sandbox = Sandbox::builder()
    .root(fs)
    .manifests(store.manifests("failed").expect("manifests"))
    .writeback(policy(1))
    .build()
    .expect("sandbox");
  write_file(&sandbox, b"accepted").expect("the write itself succeeded");
  assert_eq!(
    sandbox.writeback_error().expect("recorded").errno,
    Errno::Enosys
  );
  assert_eq!(sandbox.flush().expect_err("flush").errno, Errno::Enosys);
}

fn sync(sandbox: &Sandbox, path: &str) -> pocket_abi::SysResult<()> {
  let Reply::Fd(fd) = sandbox.request(Request::Open {
    path: path.into(),
    flags: OpenFlags::read_only(),
    mode: 0,
  })?
  else {
    panic!("fd");
  };
  sandbox
    .request(Request::Sync {
      fd,
      data_only: false,
    })
    .map(|_| ())
}

#[test]
fn a_guest_sync_rejects_a_versioned_mount_without_restore() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let mut fs = Gated::new(&store);
  fs.restores = false;
  let sandbox = Sandbox::builder()
    .root(fs)
    .mount("/tmp", MemoryStore::new(MountCaps::TRANSIENT).open())
    .manifests(store.manifests("unsupported").expect("manifests"))
    .build()
    .expect("sandbox");
  write_at(&sandbox, "/tmp/scratch", b"scratch").expect("scratch");
  sync(&sandbox, "/tmp/scratch").expect("a transient sync flushes nothing");
  assert!(sandbox.writeback_error().is_none());
  write_file(&sandbox, b"accepted").expect("write");
  let error = sync(&sandbox, "/file").expect_err("sync requires persistence");
  assert_eq!(error.errno, Errno::Enosys);
  assert_eq!(error, sandbox.flush().expect_err("unsupported restore"));
  assert!(sandbox.writeback_error().is_none());
  assert!(
    sandbox
      .manifests()
      .filesystem_draft()
      .wait()
      .unwrap()
      .is_none()
  );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Point {
  Sync,
  Stage,
  Staged,
  Save,
}

#[derive(Clone)]
struct Fault {
  point: Point,
  enabled: Arc<AtomicBool>,
}

impl Fault {
  fn new(point: Point) -> Self {
    Self {
      point,
      enabled: Arc::new(AtomicBool::new(true)),
    }
  }

  fn error(&self, point: Point) -> Option<SysError> {
    (point == self.point && self.enabled.load(Ordering::SeqCst))
      .then(|| SysError::unsupported(format!("injected {point:?} failure")))
  }
}

struct FailingManifests {
  log: DirManifests,
  fault: Fault,
}

impl Manifests for FailingManifests {
  fn context(&self) -> String {
    self.log.context()
  }

  fn head(&self) -> Op<Option<Manifest>> {
    self.log.head()
  }

  fn get(&self, generation: u64) -> Op<Option<Manifest>> {
    self.log.get(generation)
  }

  fn swap(&self, previous: Option<u64>, next: Manifest) -> Op<()> {
    self.log.swap(previous, next)
  }

  fn undelivered(&self) -> Op<Vec<(u64, OutboxEntry)>> {
    self.log.undelivered()
  }

  fn delivered(&self, generation: u64, sequence: u64) -> Op<()> {
    self.log.delivered(generation, sequence)
  }

  fn staged(&self, versions: Vec<(String, Version)>) -> Op<()> {
    if let Some(error) = self.fault.error(Point::Staged) {
      return Op::err(error);
    }
    self.log.staged(versions)
  }

  fn filesystem_draft(&self) -> Op<Option<FsDraft>> {
    self.log.filesystem_draft()
  }

  fn save_filesystem_draft(&self, draft: FsDraft) -> Op<()> {
    if let Some(error) = self.fault.error(Point::Save) {
      return Op::err(error);
    }
    self.log.save_filesystem_draft(draft)
  }
}

fn assert_sync_failure_and_recovery(point: Point) {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let fault = Fault::new(point);
  let expected = fault.error(point).unwrap();
  let mut fs = Gated::new(&store);
  fs.fault = Some(fault.clone());
  let ticks = WritebackTicks::new();
  let sandbox = Sandbox::builder()
    .root(fs)
    .manifests(FailingManifests {
      log: store.manifests("failure").expect("manifests"),
      fault: fault.clone(),
    })
    .writeback_ticks(ticks.clone())
    .build()
    .expect("sandbox");
  write_file(&sandbox, b"accepted").expect("write");
  assert_eq!(sandbox.flush().expect_err("host flush"), expected);
  assert!(sandbox.writeback_error().is_none());
  assert_eq!(sync(&sandbox, "/file").expect_err("guest sync"), expected);
  assert!(sandbox.writeback_error().is_none());
  assert!(
    sandbox
      .manifests()
      .filesystem_draft()
      .wait()
      .unwrap()
      .is_none()
  );
  ticks.tick();
  assert_eq!(sandbox.writeback_error(), Some(expected.clone()));
  assert_eq!(sync(&sandbox, "/file").expect_err("guest sync"), expected);
  assert_eq!(sandbox.writeback_error(), Some(expected));
  fault.enabled.store(false, Ordering::SeqCst);
  sync(&sandbox, "/file").expect("retry sync");
  assert!(sandbox.writeback_error().is_none());
  assert!(sandbox.head().unwrap().is_none());
  drop(sandbox);
  assert_eq!(recovered(&store, "failure"), b"accepted");
}

#[test]
fn guest_sync_propagates_unsupported_stage_and_recovers_after_retry() {
  assert_sync_failure_and_recovery(Point::Stage);
}

#[test]
fn guest_sync_propagates_unsupported_staged_marker_and_recovers_after_retry() {
  assert_sync_failure_and_recovery(Point::Staged);
}

#[test]
fn guest_sync_propagates_unsupported_draft_save_and_recovers_after_retry() {
  assert_sync_failure_and_recovery(Point::Save);
}

#[test]
fn a_live_mount_sync_calls_its_backend_without_flushing_versioned_mounts() {
  let dir = tempfile::tempdir().expect("tempdir");
  let store = DirStore::open(dir.path()).expect("store");
  let mut root = Gated::new(&store);
  root.restores = false;
  let mut live = Gated::new(&store);
  live.fs = Arc::new(MemoryStore::new(MountCaps::EXTERNAL).open());
  live.restores = false;
  let syncs = Arc::clone(&live.syncs);
  let fault = Fault::new(Point::Sync);
  live.fault = Some(fault.clone());
  let sandbox = Sandbox::builder()
    .root(root)
    .mount("/live", live)
    .manifests(store.manifests("live").expect("manifests"))
    .build()
    .expect("sandbox");
  write_at(&sandbox, "/live/file", b"live").expect("write");
  assert_eq!(
    sync(&sandbox, "/live/file").unwrap_err(),
    fault.error(Point::Sync).unwrap()
  );
  fault.enabled.store(false, Ordering::SeqCst);
  sync(&sandbox, "/live/file").expect("live backend sync");
  assert_eq!(syncs.load(Ordering::SeqCst), 2);
  assert!(sandbox.writeback_error().is_none());
  assert!(
    sandbox
      .manifests()
      .filesystem_draft()
      .wait()
      .unwrap()
      .is_none()
  );
}
