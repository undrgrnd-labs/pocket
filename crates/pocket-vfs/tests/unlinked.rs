//! Files a transaction makes and deletes again before it's staged leave
//! nothing behind: no bytes on the host, and no objects in the store.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use pocket_abi::{Kind, MountCaps, RemoveKind};
use pocket_contracts::VmBytes;
use pocket_vfs::{
  FileSystem, MemoryBudget, MemoryObjects, MemoryStore, Objects, Op, Txn,
};

thread_local! {
  static HELD: Cell<isize> = const { Cell::new(0) };
}

fn add(bytes: usize, sign: isize) {
  HELD.with(|held| held.set(held.get() + sign * bytes.cast_signed()));
}

fn held() -> isize {
  HELD.with(Cell::get)
}

/// The system allocator, counting what each thread holds.
struct Counting;

// SAFETY: every call goes to `System`; the counts only add up sizes.
unsafe impl GlobalAlloc for Counting {
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    add(layout.size(), 1);
    // SAFETY: the caller's contract, passed on.
    unsafe { System.alloc(layout) }
  }

  unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
    add(layout.size(), -1);
    // SAFETY: the caller's contract, passed on.
    unsafe { System.dealloc(pointer, layout) }
  }

  unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
    add(size, 1);
    add(layout.size(), -1);
    // SAFETY: the caller's contract, passed on.
    unsafe { System.realloc(pointer, layout, size) }
  }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const MIB: usize = 1 << 20;

/// Makes `name`, writes `size` bytes to it, and deletes it.
fn churn(fs: &dyn Txn, name: &str, size: usize, fill: u8) {
  let root = fs.root();
  let node = fs
    .create(root, name, Kind::File, 0o644, true)
    .wait()
    .expect("create");
  fs.write(node, 0, VmBytes::unbudgeted(vec![fill; size]))
    .wait()
    .expect("write");
  fs.unlink(root, name, RemoveKind::File)
    .wait()
    .expect("unlink");
}

#[test]
fn files_made_and_deleted_between_stages_keep_no_bytes() {
  let budget = MemoryBudget::new(8 * MIB as u64);
  let fs = MemoryStore::default()
    .with_dirty_budget(budget.clone())
    .open();
  churn(&fs, "warm", MIB, 0);
  let before = held();
  for round in 0..64_u8 {
    churn(&fs, "f", 2 * MIB, round);
  }
  let grown = held() - before;
  assert!(
    grown < MIB.cast_signed(),
    "the host holds {grown} more bytes"
  );
  assert!(budget.used() < MIB as u64, "{}", budget.used());
}

/// Objects that count the bytes put in them.
#[derive(Default)]
struct Counted {
  objects: MemoryObjects,
  put: AtomicU64,
}

impl Objects for Counted {
  fn get(&self, id: &str) -> Op<Vec<u8>> {
    self.objects.get(id)
  }

  fn put(&self, data: Vec<u8>) -> Op<String> {
    self.put.fetch_add(data.len() as u64, Ordering::Relaxed);
    self.objects.put(data)
  }

  fn reserve(&self) -> Op<u64> {
    self.objects.reserve()
  }
}

#[test]
fn a_stage_writes_no_objects_for_files_already_deleted() {
  let objects = Arc::new(Counted::default());
  let fs = MemoryStore::durable(MountCaps::VERSIONED, Arc::clone(&objects))
    .with_dirty_budget(MemoryBudget::new(8 * MIB as u64))
    .open();
  for round in 0..16_u8 {
    churn(&fs, &format!("f{round}"), MIB, round);
  }
  let root = fs.root();
  let kept = fs
    .create(root, "kept", Kind::File, 0o644, true)
    .wait()
    .expect("create");
  fs.write(kept, 0, VmBytes::unbudgeted(vec![9; 1000]))
    .wait()
    .expect("write");
  let before = objects.put.load(Ordering::Relaxed);
  fs.stage().wait().expect("stage").expect("a version");
  let written = objects.put.load(Ordering::Relaxed) - before;
  assert!(written >= 1000, "the kept file is written: {written}");
  assert!(written < MIB as u64 / 4, "wrote {written} bytes");
}
