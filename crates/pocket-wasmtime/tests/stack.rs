//! The Wasm stack limit is the guest's to hit, never the host's: a program
//! that recurses until it runs out, calling into the host on the way down,
//! gets an error at any `wasm_stack_bytes` the runner accepts, whether the
//! runner is sliced or not and whatever stack the calling thread has.

use pocket_abi::testing::Queue;
use pocket_abi::{Error, Limits, Transition};
use pocket_wasmtime::{MAX_WASM_STACK_BYTES, WasmRunner, WasmSlice};

/// Recurses forever, with a host call (`Date.now` reads the clock) in every
/// frame, so the deepest frame can be a host import. `QuickJS`'s own stack
/// check is set out of the way in [`limits`], so up to about 2 MiB the Wasm
/// stack runs out first. With more, the engine's own stack in linear memory
/// runs out first instead, which also traps.
const RECURSE: &str = "function f(n) { Date.now(); return f(n + 1) + 1 } f(0)";

/// Smaller than the guest's stack, let alone the host's reserve: every call
/// into the engine runs on a stack of its own, so the calling thread's size
/// doesn't matter.
const SMALL_THREAD_STACK: usize = 256 * 1024;

fn limits(wasm_stack_bytes: usize) -> Limits {
  Limits {
    wasm_stack_bytes,
    quickjs_stack_bytes: 1 << 30,
    ..Limits::default()
  }
}

fn run(mut runner: WasmRunner) -> Result<Transition, Error> {
  runner.launch(RECURSE).expect("launch");
  let mut slice = runner.slice(Vec::new());
  loop {
    match slice {
      WasmSlice::Suspended(ticking) | WasmSlice::Blocked(ticking) => {
        slice = ticking.resume();
      }
      WasmSlice::Done(_, result) => return result,
    }
  }
}

fn assert_failed(result: Result<Transition, Error>) -> Error {
  result.expect_err("unbounded recursion must fail")
}

fn assert_ran_out(result: Result<Transition, Error>) {
  let error = assert_failed(result);
  assert!(error.message.contains("wasm stack"), "{error:?}");
}

fn sliced(wasm_stack_bytes: usize) -> Result<Transition, Error> {
  let runner =
    WasmRunner::sliced(Box::new(Queue::new()), limits(wasm_stack_bytes), 50_000_000)
      .expect("runner");
  run(runner)
}

/// A runner that isn't sliced, made and run on a thread with a small stack.
fn not_sliced(wasm_stack_bytes: usize) -> Result<Transition, Error> {
  std::thread::Builder::new()
    .stack_size(SMALL_THREAD_STACK)
    .spawn(move || {
      let runner =
        WasmRunner::with_limits(Box::new(Queue::new()), limits(wasm_stack_bytes))
          .expect("runner");
      run(runner)
    })
    .expect("thread")
    .join()
    .expect("the runner's thread panicked")
}

#[test]
fn a_sliced_runner_traps_at_the_largest_stack() {
  assert_failed(sliced(MAX_WASM_STACK_BYTES));
}

#[test]
fn a_runner_that_is_not_sliced_traps_at_the_largest_stack() {
  assert_failed(not_sliced(MAX_WASM_STACK_BYTES));
}

/// Wasmtime's default fiber is 2 MiB, which once left a guest with this much
/// stack no room for the host functions it called, and the process aborted.
/// This is also about the most stack this recursion can use before the
/// engine's linear-memory stack runs out, so the host call comes at the
/// Wasm stack's very end.
#[test]
fn a_guest_with_wasmtimes_default_fiber_size_traps() {
  assert_ran_out(sliced(2 << 20));
  assert_ran_out(not_sliced(2 << 20));
}

#[test]
fn the_default_stack_traps() {
  assert_ran_out(sliced(Limits::default().wasm_stack_bytes));
  assert_ran_out(not_sliced(Limits::default().wasm_stack_bytes));
}

#[test]
fn a_stack_over_the_largest_is_refused() {
  let limits = limits(MAX_WASM_STACK_BYTES + 1);
  let error =
    WasmRunner::with_limits(Box::new(Queue::new()), limits).expect_err("too big");
  assert!(error.message.contains("wasm_stack_bytes"), "{error:?}");
  let error =
    WasmRunner::sliced(Box::new(Queue::new()), limits, 50_000_000).expect_err("too big");
  assert!(error.message.contains("wasm_stack_bytes"), "{error:?}");
}
