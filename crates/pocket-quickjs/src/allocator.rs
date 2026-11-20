#![allow(
  unsafe_code,
  reason = "the allocator is the seam where freed memory is cleared"
)]

use std::ptr;

use rquickjs::allocator::{Allocator, RustAllocator};

pub(crate) struct ZeroingAllocator(RustAllocator);

impl ZeroingAllocator {
  pub(crate) fn new() -> Self {
    Self(RustAllocator)
  }
}

impl std::fmt::Debug for ZeroingAllocator {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    formatter.write_str("ZeroingAllocator")
  }
}

// SAFETY: every method forwards to `RustAllocator`, which meets `Allocator`'s contract,
// and `dealloc` and `realloc` only clear memory the caller has given up.
unsafe impl Allocator for ZeroingAllocator {
  fn alloc(&mut self, size: usize) -> *mut u8 {
    self.0.alloc(size)
  }

  fn calloc(&mut self, count: usize, size: usize) -> *mut u8 {
    self.0.calloc(count, size)
  }

  unsafe fn dealloc(&mut self, ptr: *mut u8) {
    if !ptr.is_null() {
      // SAFETY: `ptr` is non-null and came from this allocator, as `dealloc` requires,
      // so its size can be read.
      let size = unsafe { RustAllocator::usable_size(ptr) };
      // SAFETY: the allocation is `size` bytes, as `usable_size` just reported, and is
      // live until the `dealloc` below.
      unsafe { ptr::write_bytes(ptr, 0, size) };
    }

    // SAFETY: `ptr` came from this allocator, and the caller doesn't use it again.
    unsafe { self.0.dealloc(ptr) };
  }

  unsafe fn realloc(&mut self, ptr: *mut u8, new_size: usize) -> *mut u8 {
    if ptr.is_null() {
      return self.0.alloc(new_size);
    }
    if new_size == 0 {
      // SAFETY: `ptr` is non-null and came from this allocator, as `realloc` requires,
      // and isn't used again.
      unsafe { self.dealloc(ptr) };
      return ptr::null_mut();
    }

    // SAFETY: `ptr` is non-null and came from this allocator.
    let old_size = unsafe { RustAllocator::usable_size(ptr) };
    let moved = self.0.alloc(new_size);
    if moved.is_null() {
      return ptr::null_mut();
    }

    // SAFETY: `ptr` has `old_size` live bytes and `moved` is a separate allocation of
    // `new_size` bytes, so copying the smaller of the two is in bounds and can't
    // overlap.
    unsafe { ptr::copy_nonoverlapping(ptr, moved, old_size.min(new_size)) };
    // SAFETY: `ptr` came from this allocator, and the copy above was its last use.
    unsafe { self.dealloc(ptr) };

    moved
  }

  unsafe fn usable_size(ptr: *mut u8) -> usize {
    // SAFETY: the caller promises `ptr` came from this allocator, as `usable_size`
    // requires.
    unsafe { RustAllocator::usable_size(ptr) }
  }
}
