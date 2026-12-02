//! A write or truncate that would make a file too large fails with `EFBIG`
//! before anything is allocated, and an offset near `u64::MAX` can't
//! overflow.

use pocket_contracts::VmBytes;
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use pocket_abi::{Errno, Kind, MAX_FILE_SIZE, lock};
use pocket_vfs::{Attr, BlobFs, Blobs, FileSystem, Memory, NodeId, Op, get_within, span};

#[derive(Default)]
struct Bucket(Arc<Mutex<BTreeMap<String, Vec<u8>>>>);

impl Blobs for Bucket {
  fn get(&self, key: &str, max: u64) -> Op<Option<Vec<u8>>> {
    let objects = lock(&self.0);
    Op::from(get_within(key, objects.get(key).map(Vec::as_slice), max))
  }

  fn put(&self, key: &str, data: Vec<u8>) -> Op<()> {
    let mut objects = lock(&self.0);
    objects.insert(key.to_owned(), data);
    Op::ok(())
  }
}

/// Offsets and sizes that are far too large, and ones that wrap.
const HUGE: [u64; 5] = [
  MAX_FILE_SIZE + 1,
  1 << 40,
  u64::MAX / 2,
  u64::MAX - 1,
  u64::MAX,
];

fn refuses_huge_offsets(fs: &dyn FileSystem) {
  let node: NodeId = fs
    .create(fs.root(), "f", Kind::File, 0o644, false)
    .wait()
    .unwrap();
  fs.write(node, 0, VmBytes::unbudgeted(b"abc".to_vec()))
    .wait()
    .unwrap();
  for huge in HUGE {
    let error = fs
      .write(node, huge, VmBytes::unbudgeted(b"x".to_vec()))
      .wait()
      .expect_err("write");
    assert_eq!(error.errno, Errno::Efbig, "write at {huge}");
    let error = fs
      .write(node, huge - 1, VmBytes::unbudgeted(b"xy".to_vec()))
      .wait()
      .expect_err("write");
    assert_eq!(error.errno, Errno::Efbig, "write across {huge}");
    let error = fs
      .setattr(
        node,
        Attr {
          mode: Some(0o600),
          size: Some(huge),
          ..Attr::default()
        },
      )
      .wait()
      .expect_err("truncate");
    assert_eq!(error.errno, Errno::Efbig, "truncate to {huge}");
  }
  // A failed call changed nothing, not even the mode.
  let metadata = fs.getattr(node).wait().unwrap();
  assert_eq!(metadata.size, 3);
  assert_eq!(metadata.mode & 0o7777, 0o644);
  assert_eq!(fs.read(node, 0, 16).wait().unwrap(), b"abc");
}

#[test]
fn memory_refuses_huge_offsets_and_sizes() {
  refuses_huge_offsets(&Memory::new());
}

#[test]
fn blob_fs_refuses_huge_offsets_and_sizes() {
  refuses_huge_offsets(&BlobFs::new(Bucket::default()));
}

#[test]
fn span_checks_the_end_before_anything_else() {
  assert_eq!(span(0, 0).unwrap(), 0..0);
  assert_eq!(span(2, 3).unwrap(), 2..5);
  assert_eq!(span(0, MAX_FILE_SIZE).map(|range| range.start).unwrap(), 0);
  assert_eq!(
    span(MAX_FILE_SIZE - 1, 1).map(|range| range.len()).unwrap(),
    1
  );
  for (offset, len) in [
    (MAX_FILE_SIZE, 1),
    (0, MAX_FILE_SIZE + 1),
    (u64::MAX, 1),
    (1, u64::MAX),
    (u64::MAX, u64::MAX),
  ] {
    assert_eq!(span(offset, len).expect_err("too big").errno, Errno::Efbig);
  }
}
