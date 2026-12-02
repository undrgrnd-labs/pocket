use pocket_contracts::VmBytes;
use std::sync::{Arc, Mutex};

use pocket_abi::{
  Errno, Kind, Metadata, MountCaps, Reply, Request, SysError, SysResult, lock,
};
use pocket_sandbox::Sandbox;
use pocket_vfs::{FileSystem, Memory, NodeId, Op, Txn};

#[derive(Clone)]
struct ChangingFile {
  fs: Arc<Memory>,
  reported_size: u64,
  grow_at: Option<u64>,
  fail_at: Option<u64>,
  reads: Arc<Mutex<Vec<u64>>>,
}

impl ChangingFile {
  fn new(data: &[u8], reported_size: u64) -> Self {
    let fs = Memory::new();
    let file = fs
      .create(fs.root(), "file", Kind::File, 0o644, true)
      .wait()
      .expect("file");
    fs.write(file, 0, VmBytes::unbudgeted(data.to_vec()))
      .wait()
      .expect("data");
    Self {
      fs: Arc::new(fs),
      reported_size,
      grow_at: None,
      fail_at: None,
      reads: Arc::default(),
    }
  }

  fn read_file(&self, max: Option<u64>) -> SysResult<Vec<u8>> {
    Sandbox::builder()
      .root(self.clone())
      .build()
      .expect("sandbox")
      .request(Request::ReadFile {
        path: "/file".into(),
        max,
      })
      .and_then(Reply::bytes)
  }
}

impl FileSystem for ChangingFile {
  fn caps(&self) -> MountCaps {
    self.fs.caps()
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
    let size = self.reported_size;
    Op::Ready(self.fs.getattr(node).wait().map(|mut metadata| {
      if metadata.kind == Kind::File {
        metadata.size = size;
      }
      metadata
    }))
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
    lock(&self.reads).push(offset);
    if self.fail_at == Some(offset) {
      return Op::Ready(Err(SysError::io("injected read failure")));
    }
    if self.grow_at == Some(offset) {
      self
        .fs
        .write(node, offset, VmBytes::unbudgeted(vec![b'e']))
        .wait()
        .expect("grow file");
    }
    self.fs.read(node, offset, len.min(4))
  }

  fn write(&self, node: NodeId, offset: u64, data: VmBytes) -> Op<u64> {
    self.fs.write(node, offset, data)
  }
}

impl Txn for ChangingFile {}

#[test]
fn read_file_rejects_stale_sizes_without_reading_the_rest() {
  for size in [0, 2] {
    let file = ChangingFile::new(b"abcdefghi", size);
    assert_eq!(
      file.read_file(Some(4)).expect_err("read limit").errno,
      Errno::Efbig
    );
    assert_eq!(*lock(&file.reads), [0, 4]);
  }
}

#[test]
fn read_file_rejects_growth_past_the_exact_limit() {
  let mut file = ChangingFile::new(b"abcd", 4);
  file.grow_at = Some(4);
  assert_eq!(
    file.read_file(Some(4)).expect_err("growth limit").errno,
    Errno::Efbig
  );
  assert_eq!(*lock(&file.reads), [0, 4]);
}

#[test]
fn read_file_zero_limit_accepts_only_empty_files() {
  let empty = ChangingFile::new(b"", 0);
  assert_eq!(empty.read_file(Some(0)).expect("empty file"), b"");
  assert_eq!(*lock(&empty.reads), [0]);

  let nonempty = ChangingFile::new(b"a", 0);
  assert_eq!(
    nonempty.read_file(Some(0)).expect_err("zero limit").errno,
    Errno::Efbig
  );
  assert_eq!(*lock(&nonempty.reads), [0]);
}

#[test]
fn read_file_accepts_exact_limits_and_larger_or_absent_limits() {
  for max in [Some(4), Some(u64::from(u32::MAX) + 1), Some(u64::MAX), None] {
    let file = ChangingFile::new(b"abcd", 0);
    assert_eq!(file.read_file(max).expect("bounded file"), b"abcd");
    assert_eq!(*lock(&file.reads), [0, 4]);
  }
}

#[test]
fn read_file_rejects_oversized_metadata_before_reading() {
  let file = ChangingFile::new(b"abcdef", 6);
  assert_eq!(
    file.read_file(Some(4)).expect_err("metadata limit").errno,
    Errno::Efbig
  );
  assert!(lock(&file.reads).is_empty());
}

#[test]
fn read_file_preserves_read_errors_before_and_at_the_limit() {
  for offset in [0, 4] {
    let mut file = ChangingFile::new(b"abcd", 0);
    file.fail_at = Some(offset);
    let error = file.read_file(Some(4)).expect_err("read failure");
    assert_eq!(error.errno, Errno::Eio);
    assert_eq!(error.message, "injected read failure");
  }
}
