#![allow(
  unsafe_code,
  clippy::missing_safety_doc,
  reason = "the raw wasm ABI is the boundary the host marshals across"
)]

use std::alloc::Layout;
use std::cell::{Cell, RefCell};

use pocket_abi::{Completion, Error, Limits, Runner, Transition, engine};

use crate::{ImportedKernel, TickRunner, preview1};

// Version 1 of the engine's host interface. Every name here must match
// `pocket_abi::engine`, which the build checks the linked engine against.

#[link(wasm_import_module = "pocket_v1")]
unsafe extern "C" {
  pub(crate) fn submit(ptr: u32, len: u32, table: u32, count: u32) -> u64;
  pub(crate) fn block(ptr: u32, len: u32, table: u32, count: u32) -> u64;
  pub(crate) fn interrupted() -> i32;
  // SAFETY: the host serves `invoke` as it does `block`: it reads the
  // request at `ptr`/`len` and the `count` pairs of pointer and length at
  // `table` only during the call, and returns a reply it allocated with
  // `pocket_v1_alloc`, packed, or 0. `imported::exchange` is the only
  // caller, and keeps every buffer alive across the call.
  pub(crate) fn invoke(ptr: u32, len: u32, table: u32, count: u32) -> u64;
}

pub(crate) fn host_interrupted() -> bool {
  // SAFETY: `interrupted` is a host import that takes no arguments and touches no
  // memory.
  unsafe { interrupted() != 0 }
}

thread_local! {
  static RUNNER: RefCell<Option<TickRunner>> = const { RefCell::new(None) };
  static RUNNING: Cell<bool> = const { Cell::new(false) };
  static LIMITS: RefCell<Option<Limits>> = const { RefCell::new(None) };
}

/// Takes the limits and replies with the engine's preopened directories.
#[unsafe(export_name = "pocket_v1_configure")]
pub(crate) extern "C" fn configure(ptr: *mut u8, len: usize) -> u64 {
  export(ptr, len, |request| {
    let limits = serde_json::from_str::<Limits>(&request)?;
    LIMITS.with_borrow_mut(|slot| *slot = Some(limits));
    Ok(preview1::preopens()?)
  })
}

#[unsafe(export_name = "pocket_v1_alloc")]
pub(crate) extern "C" fn alloc(len: usize) -> *mut u8 {
  if len == 0 {
    return std::ptr::dangling_mut();
  }

  let Ok(layout) = Layout::from_size_align(len, 1) else {
    return std::ptr::null_mut();
  };
  // SAFETY: `len` isn't 0 (handled above), so the layout isn't zero-sized.
  unsafe { std::alloc::alloc(layout) }
}

#[unsafe(export_name = "pocket_v1_dealloc")]
pub(crate) unsafe extern "C" fn dealloc(ptr: *mut u8, len: usize) {
  if len == 0 || ptr.is_null() {
    return;
  }

  let Ok(layout) = Layout::from_size_align(len, 1) else {
    return;
  };
  // SAFETY: the host passes the pointer and length of a block from `pocket_v1_alloc`,
  // which used this layout, and `len` isn't 0.
  unsafe { std::alloc::dealloc(ptr, layout) }
}

#[unsafe(export_name = "pocket_v1_collect")]
pub(crate) extern "C" fn collect(ptr: *mut u8, len: usize) -> u64 {
  export(ptr, len, |_| with_runner(TickRunner::collect))
}

#[unsafe(export_name = "pocket_v1_initialize")]
pub(crate) extern "C" fn initialize(ptr: *mut u8, len: usize) -> u64 {
  export(ptr, len, |_| with_runner(TickRunner::initialize))
}

#[unsafe(export_name = "pocket_v1_define_module")]
pub(crate) extern "C" fn define_module(ptr: *mut u8, len: usize) -> u64 {
  export(ptr, len, |request| {
    let [name, source, resolves_from]: [String; 3] = serde_json::from_str(&request)?;
    with_runner(|runner| runner.define_module(&name, &source, &resolves_from))
  })
}

#[unsafe(export_name = "pocket_v1_start")]
pub(crate) extern "C" fn start(ptr: *mut u8, len: usize) -> u64 {
  export(ptr, len, |source| {
    with_runner(|runner| runner.start(&source))
  })
}

#[unsafe(export_name = "pocket_v1_launch")]
pub(crate) extern "C" fn launch(ptr: *mut u8, len: usize) -> u64 {
  export(ptr, len, |source| {
    with_runner(|runner| {
      runner.launch(&source);
      Ok(())
    })
  })
}

#[unsafe(export_name = "pocket_v1_tick")]
pub(crate) extern "C" fn tick(ptr: *mut u8, len: usize) -> u64 {
  let packed = pack(ptr, len);
  let (header, attached) = match crate::imported::adopt(packed) {
    Ok(parts) => parts,
    Err(message) => return reply::<Transition>(&Err(Error::host(message))),
  };

  let completions: Vec<Completion> = match pocket_abi::buffers::decode(&header, attached)
  {
    Ok(completions) => completions,
    Err(error) => return reply::<Transition>(&Err(error.into())),
  };

  reply(&with_runner(|runner| runner.step(&completions)))
}

fn with_runner<T>(
  operation: impl FnOnce(&mut TickRunner) -> Result<T, Error>,
) -> Result<T, Error> {
  if RUNNING.get() {
    return Err(Error::host(
      "the engine trapped part way through an operation and cannot continue",
    ));
  }

  let mut runner = if let Some(runner) = RUNNER.with_borrow_mut(Option::take) {
    runner
  } else {
    let limits = LIMITS.with_borrow(|slot| slot.unwrap_or_default());
    TickRunner::with_limits(Box::new(ImportedKernel), limits)?
  };

  RUNNING.set(true);
  let outcome = operation(&mut runner);
  RUNNING.set(false);
  RUNNER.with_borrow_mut(|slot| *slot = Some(runner));

  outcome
}

/// Serves an export that takes a UTF-8 request: reads it from the host's
/// buffer, runs `serve` on it and replies with the result, whether that is
/// a value or the error from reading the request or serving it.
fn export<T: serde::Serialize>(
  ptr: *mut u8,
  len: usize,
  serve: impl FnOnce(String) -> Result<T, Error>,
) -> u64 {
  reply(&take_utf8(ptr, len).and_then(serve))
}

fn take_utf8(ptr: *mut u8, len: usize) -> Result<String, Error> {
  if len == 0 {
    return Ok(String::new());
  }
  if ptr.is_null() {
    return Err(Error::host("the host passed a null request pointer"));
  }
  // SAFETY: the host passes the pointer and length of a block it allocated with
  // `pocket_v1_alloc` and filled, and hands over its ownership. `ptr` isn't null and
  // `len` isn't 0 (checked above).
  let bytes = unsafe { Box::from_raw(std::ptr::slice_from_raw_parts_mut(ptr, len)) };
  String::from_utf8(bytes.into_vec()).map_err(Error::host)
}

#[allow(
  clippy::cast_possible_truncation,
  reason = "the engine is wasm32, where a pointer and a length are 32 bits"
)]
fn pack(ptr: *const u8, len: usize) -> u64 {
  engine::pack(ptr as u32, len as u32)
}

fn reply<T: serde::Serialize>(result: &Result<T, Error>) -> u64 {
  let encoded = serde_json::to_vec(result).expect("plain data encodes as JSON");

  let len = encoded.len();
  let ptr = alloc(len);
  if ptr.is_null() {
    return 0;
  }
  // SAFETY: `ptr` is a fresh `len`-byte allocation from `alloc`, not null (checked
  // above), so it can't overlap `encoded`.
  unsafe { std::ptr::copy_nonoverlapping(encoded.as_ptr(), ptr, len) };

  pack(ptr, len)
}
