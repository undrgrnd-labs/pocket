//! Measurements of what requests allocate. They print numbers rather than
//! assert them, since the counts depend on the platform, so they're ignored:
//!
//! `cargo test -p pocket-sandbox --release --test allocations -- --ignored --nocapture --test-threads=1`

#![allow(unsafe_code, reason = "a counting allocator wraps the system's")]

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicU64, Ordering};

use pocket_abi::{OpenFlags, Reply, Request};
use pocket_sandbox::Sandbox;

struct Counting;

static BYTES: AtomicU64 = AtomicU64::new(0);
static CALLS: AtomicU64 = AtomicU64::new(0);

// SAFETY: every method defers to `System`, and only counts around it.
unsafe impl GlobalAlloc for Counting {
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    BYTES.fetch_add(layout.size() as u64, Ordering::Relaxed);
    CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: the caller's guarantees for `alloc` are `System`'s.
    unsafe { System.alloc(layout) }
  }

  unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
    // SAFETY: `pointer` came from `alloc` or `realloc` above, so from
    // `System`, with `layout`, as the caller guarantees.
    unsafe { System.dealloc(pointer, layout) }
  }

  unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
    BYTES.fetch_add(size as u64, Ordering::Relaxed);
    CALLS.fetch_add(1, Ordering::Relaxed);
    // SAFETY: as for `dealloc`, and the caller's guarantees for `size` are
    // `System`'s.
    unsafe { System.realloc(pointer, layout, size) }
  }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

/// The bytes and calls `work` allocates.
fn allocated(work: impl FnOnce()) -> (u64, u64) {
  let bytes = BYTES.load(Ordering::Relaxed);
  let calls = CALLS.load(Ordering::Relaxed);
  work();
  (
    BYTES.load(Ordering::Relaxed) - bytes,
    CALLS.load(Ordering::Relaxed) - calls,
  )
}

#[test]
#[ignore = "allocation measurement"]
fn a_one_mebibyte_write_to_a_descriptor() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let fd = sandbox
    .request(Request::Open {
      path: "/file".into(),
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
    })
    .expect("open");
  let Reply::Fd(fd) = fd else {
    panic!("expected a descriptor");
  };
  let data = vec![7_u8; 1 << 20];
  let (bytes, calls) = allocated(|| {
    sandbox
      .request(Request::Write {
        fd,
        offset: Some(0),
        data,
      })
      .expect("write");
  });
  println!("Write of 1 MiB: {bytes} bytes in {calls} allocations");

  let data = vec![7_u8; 1 << 20];
  let (bytes, calls) = allocated(|| {
    sandbox
      .request(Request::WriteFile {
        path: "/other".into(),
        data,
        flags: OpenFlags::create_truncate(),
        mode: 0o644,
        atomic: false,
      })
      .expect("write file");
  });
  println!("WriteFile of 1 MiB: {bytes} bytes in {calls} allocations");
}

#[test]
#[ignore = "allocation measurement"]
fn a_stat_of_a_path_forty_directories_deep() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let path = "/d".repeat(40);
  sandbox
    .request(Request::Mkdir {
      path: path.as_str().into(),
      recursive: true,
      mode: 0o755,
    })
    .expect("mkdir");
  let stat = || {
    sandbox
      .request(Request::Stat {
        path: path.as_str().into(),
        follow: true,
      })
      .expect("stat");
  };
  stat();
  let runs = 100;
  let (bytes, calls) = allocated(|| (0..runs).for_each(|_| stat()));
  println!(
    "Stat of a path 40 deep: {} bytes in {} allocations each",
    bytes / runs,
    calls / runs
  );
}
