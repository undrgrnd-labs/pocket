use wasmtime::Config;

/// The stack every call into the engine has below the guest's
/// `wasm_stack_bytes`, for the host functions it calls and what they call in
/// turn: decoding requests, the kernel, encoding replies, and compiling and
/// instantiating a library with Cranelift on first use, which is the
/// deepest of them.
///
/// Every call into the engine runs on a Wasmtime fiber of
/// `wasm_stack_bytes` plus this, and Wasmtime traps the guest when it has
/// used `wasm_stack_bytes`, so a host function called from the guest's
/// deepest frame still has all of this. Without it, a guest that recursed
/// to its limit and then called the host overflowed the fiber, which
/// aborts the process.
///
/// 1.5 MiB is what host functions had before this was set, with the
/// default 512 KiB guest stack in Wasmtime's default 2 MiB fiber, so the
/// default configuration is unchanged and every other one gets the same
/// headroom. A recursion that reads the clock in every frame, the case that
/// used to abort, needs less than 64 KiB of it even in a debug build, but
/// Cranelift compiling a library on first use goes much deeper. Fiber stacks
/// are reserved, not committed, so the unused part costs address space only.
pub(crate) const HOST_STACK_RESERVE: usize = 1536 * 1024;

pub(crate) fn config_for_target(
  target: &str,
  wasm_stack_bytes: usize,
) -> wasmtime::Result<Config> {
  let mut config = Config::new();
  config.consume_fuel(true);
  config.max_wasm_stack(wasm_stack_bytes);
  // Not part of what a precompiled module must match (Wasmtime checks its
  // compilation settings, and this only sizes the fibers it allocates at run
  // time), so the engine build.rs precompiles loads into an engine of any
  // stack size, as it already did with `max_wasm_stack`.
  config.async_stack_size(wasm_stack_bytes.saturating_add(HOST_STACK_RESERVE));
  // A trap's backtrace walks every frame on every fiber below it, so a
  // guest that nests calls between the host and wasm makes each trap cost
  // more than the last. Errors name their cause without one, and like the
  // stack size this is a run-time setting a precompiled module needn't match.
  config.wasm_backtrace_max_frames(None);
  config.target(target)?;

  Ok(config)
}
