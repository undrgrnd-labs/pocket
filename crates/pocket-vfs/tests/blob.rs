use pocket_contracts::VmBytes;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Instant;

use pocket_vfs::{BlobFs, Blobs, FileSystem, Op};

/// Blobs held in memory.
#[derive(Default, Clone)]
struct Store(Arc<Mutex<HashMap<String, Vec<u8>>>>);

impl Blobs for Store {
  fn get(&self, key: &str, max: u64) -> Op<Option<Vec<u8>>> {
    let objects = self.0.lock().unwrap();
    Op::from(pocket_vfs::get_within(
      key,
      objects.get(key).map(Vec::as_slice),
      max,
    ))
  }

  fn put(&self, key: &str, data: Vec<u8>) -> Op<()> {
    self.0.lock().unwrap().insert(key.to_owned(), data);
    Op::ok(())
  }
}

fn pattern(size: usize) -> Vec<u8> {
  (0..size)
    .map(|index| u8::try_from(index % 251).expect("a byte"))
    .collect()
}

#[test]
fn chunked_reads_return_the_object_in_order() {
  let store = Store::default();
  let data = pattern(200_000);
  store
    .0
    .lock()
    .unwrap()
    .insert("object".into(), data.clone());
  let fs = BlobFs::new(store);
  let node = fs.lookup(fs.root(), "object").wait().unwrap();

  let mut read = Vec::new();
  loop {
    let chunk = fs.read(node, read.len() as u64, 64 * 1024).wait().unwrap();
    if chunk.is_empty() {
      break;
    }
    read.extend_from_slice(&chunk);
  }
  assert_eq!(read, data);
  // Past the end reads nothing, and a read that starts inside the object
  // stops at its end.
  assert_eq!(fs.read(node, 1 << 40, 10).wait().unwrap(), Vec::<u8>::new());
  assert_eq!(fs.read(node, 199_995, 100).wait().unwrap(), data[199_995..]);
}

#[test]
fn a_write_after_reads_is_seen_by_later_reads() {
  let store = Store::default();
  store
    .0
    .lock()
    .unwrap()
    .insert("object".into(), pattern(1000));
  let fs = BlobFs::new(store.clone());
  let node = fs.lookup(fs.root(), "object").wait().unwrap();

  assert_eq!(fs.read(node, 0, 4).wait().unwrap(), pattern(1000)[..4]);
  fs.write(node, 2, VmBytes::unbudgeted(vec![9, 9, 9]))
    .wait()
    .unwrap();
  assert_eq!(fs.read(node, 0, 6).wait().unwrap(), [0, 1, 9, 9, 9, 5]);
  fs.append(node, VmBytes::unbudgeted(vec![7]))
    .wait()
    .unwrap();
  assert_eq!(fs.read(node, 1000, 10).wait().unwrap(), [7]);
  assert_eq!(store.0.lock().unwrap()["object"].len(), 1001);
}

/// Reads 10 MB in 64 KiB chunks. Run with
/// `cargo test -p pocket-vfs --release --test blob -- --ignored --nocapture`.
#[test]
#[ignore = "timing measurement"]
fn timing_of_chunked_reads_of_a_large_object() {
  let store = Store::default();
  let size = 10 * 1024 * 1024;
  store
    .0
    .lock()
    .unwrap()
    .insert("object".into(), pattern(size));
  let fs = BlobFs::new(store);
  let node = fs.lookup(fs.root(), "object").wait().unwrap();
  fs.read(node, 0, 1).wait().unwrap();

  let start = Instant::now();
  let mut offset = 0;
  loop {
    let chunk = fs.read(node, offset, 64 * 1024).wait().unwrap();
    if chunk.is_empty() {
      break;
    }
    offset += chunk.len() as u64;
  }
  assert_eq!(offset, size as u64);
  println!("read {size} bytes in 64 KiB chunks: {:?}", start.elapsed());
}
