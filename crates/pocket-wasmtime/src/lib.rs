//! Runs the Wasm `QuickJS` engine of `pocket-quickjs` under Wasmtime, as a
//! [`Runner`] over a [`Kernel`].
//!
//! The engine is compiled ahead of time. This crate's build script builds
//! `pocket-quickjs` for `wasm32-wasip1`, so that target must be installed,
//! rewires the engine's `wasi_snapshot_preview1` imports to the functions it
//! defines itself, checks that it imports and exports exactly what
//! [`pocket_abi::engine`] names, and precompiles it with Cranelift for the
//! target being built. The result is embedded in the library, and loaded once
//! per `wasm_stack_bytes` setting on first use, then shared by every runner,
//! so making a runner compiles nothing.
//!
//! A [`WasmRunner`] is one instance of that engine, with two features that
//! matter to its users:
//!
//! - **Ticks.** The engine runs only when called: [`start`] evaluates a
//!   program, and each [`tick`](Runner::tick) takes the completions that
//!   arrived and returns a [`Transition`]: idle, with an optional wake-up
//!   time, or its exit. Fuel is reset before each call, so
//!   `Limits::fuel_per_tick` bounds one tick.
//! - **Images.** Everything the engine knows is in its linear memory and its
//!   `__stack_pointer`, so a runner can be saved and restored: as a
//!   [`Snapshot`] (the memory, whole, with a header), or as a parked image
//!   ([`WasmRunner::park`]), which holds only the pages that differ from a
//!   freshly started engine, compressed.
//!
//! A runner made with [`WasmRunner::new`] runs each call to completion on the
//! calling thread, though on a stack of its own (a Wasmtime fiber sized for
//! `wasm_stack_bytes` plus room for the host), so the thread's own stack
//! size doesn't bound the guest. One made with [`WasmRunner::sliced`] runs
//! asynchronously instead, yielding after a fixed amount of fuel, so a
//! scheduler can interleave many of them on a few threads: its waits for the
//! kernel go through a [`Gate`], which tells the scheduler whether the engine
//! is suspended or blocked. [`WasmRunner::slice`] drives it one slice at a
//! time.
//!
//! WASI commands, programs such as jq that are compiled to `wasm32-wasip1`,
//! run on a different path, in `pocket-wasi`; the two share the [`Gate`] from
//! `pocket-abi`, but not an engine or an instance.
//!
//! [`start`]: Runner::start

mod cache;
mod library;
mod park;
mod wasmtime_config;

use std::cell::Cell;
use std::collections::BTreeMap;
use std::fmt;
use std::future::{Future, poll_fn};
use std::path::Path;

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Poll, Waker};

use pocket_abi::{
  Blocked, Completion, Error, Gate, Kernel, Limits, Request, Runner, Slice, Sliced,
  Submission, Submitted, SysError, Transition, WASM_PAGE_BYTES,
};
use pocket_abi::{block_on, engine};

use std::sync::OnceLock;

use wasmtime::{
  AsContextMut, Caller, Engine, Global, Instance, Linker, Memory, Module, Store, Trap,
  TypedFunc, Val, WasmParams, WasmResults,
};

const EMBEDDED_ENGINE: &[u8] =
  include_bytes!(env!("POCKET_QUICKJS_PRECOMPILED_ENGINE_PATH"));
const TARGET: &str = env!("POCKET_QUICKJS_TARGET");

#[derive(Clone)]
struct Shared {
  engine: Engine,
  module: Module,
}

static SHARED: OnceLock<Mutex<BTreeMap<usize, Result<Shared, String>>>> = OnceLock::new();

/// The largest `Limits::wasm_stack_bytes` a runner accepts. Each call into
/// the engine reserves this much address space, plus a fixed reserve for
/// host functions, for its stack, so a limit has to stop somewhere; 64 MiB
/// is 128 times the default.
pub const MAX_WASM_STACK_BYTES: usize = 64 * 1024 * 1024;

fn shared(wasm_stack_bytes: usize) -> Result<Shared, Error> {
  if wasm_stack_bytes == 0 {
    return Err(Error::host(
      "Limits::wasm_stack_bytes is 0: the engine needs a nonzero stack",
    ));
  }
  if wasm_stack_bytes > MAX_WASM_STACK_BYTES {
    return Err(Error::host(format!(
      "Limits::wasm_stack_bytes is {wasm_stack_bytes}, more than the most a runner \
       accepts, {MAX_WASM_STACK_BYTES}"
    )));
  }
  let mut cache = SHARED
    .get_or_init(|| Mutex::new(BTreeMap::new()))
    .lock()
    .map_err(|_| Error::host("the engine cache was poisoned"))?;

  cache
    .entry(wasm_stack_bytes)
    .or_insert_with(|| compile(wasm_stack_bytes))
    .clone()
    .map_err(Error::host)
}

#[allow(
  unsafe_code,
  reason = "the engine is precompiled by build.rs and embedded immutably"
)]
fn compile(wasm_stack_bytes: usize) -> Result<Shared, String> {
  let config = wasmtime_config::config_for_target(TARGET, wasm_stack_bytes)
    .map_err(|error| error.to_string())?;
  let engine = Engine::new(&config).map_err(|error| error.to_string())?;
  // SAFETY: `EMBEDDED_ENGINE` is the output of `Engine::precompile_module`
  // in `build.rs`, which used `wasmtime_config::config_for_target` with this
  // `TARGET` and the same Wasmtime version, so it is a module this `engine`
  // can load. It's a `'static` slice compiled into the binary, so nothing
  // else can change it.
  let module = unsafe { Module::deserialize(&engine, EMBEDDED_ENGINE) }
    .map_err(|error| error.to_string())?;

  Ok(Shared { engine, module })
}

/// A kernel that a runner owns and can send to another thread.
pub type BoxedKernel = Box<dyn Kernel + Send>;

struct HostState {
  kernel: BoxedKernel,
  limits: library::Memories,
  gate: Arc<Gate>,
  /// Whether a kernel call that has to wait suspends the engine through
  /// `gate` (a sliced runner) or blocks the thread.
  sliced: bool,
  alloc: Option<TypedFunc<u32, u32>>,
  interrupt: Option<Arc<AtomicBool>>,
  /// Libraries are compiled for the same stack size as the engine.
  stack: usize,
  /// Each library the process has invoked: its instance, or why it has none.
  libraries: BTreeMap<String, Result<library::Linked, SysError>>,
  library_cache: Option<Arc<Path>>,
  /// How many imports that call back into wasm are running, one inside
  /// another: see [`enter`].
  depth: u32,
  /// Set while the host calls a guest's `alloc` or `dealloc` to hand it
  /// memory: see [`allocating`].
  allocating: bool,
}

const SNAPSHOT_MAGIC: &[u8; 6] = b"TKSNAP";
const SNAPSHOT_VERSION: u16 = 1;
const DIGEST_BYTES: usize = 32;
/// The fixed part of an encoded snapshot, with no preopens and no memory:
/// magic, version, engine digest, stack pointer flag and value, heap and stack
/// limits, zero-on-free, preopen count, memory length.
const SNAPSHOT_HEADER_BYTES: usize = 6 + 2 + DIGEST_BYTES + 1 + 4 + 8 + 8 + 1 + 2 + 8;

fn read_u8(bytes: &[u8], cursor: &mut usize) -> Result<u8, Error> {
  let value = *bytes
    .get(*cursor)
    .ok_or_else(|| Error::host("the snapshot header is truncated"))?;
  *cursor += 1;

  Ok(value)
}

/// The next `N` bytes of a snapshot header.
fn read_array<const N: usize>(
  bytes: &[u8],
  cursor: &mut usize,
) -> Result<[u8; N], Error> {
  let array = bytes
    .get(*cursor..)
    .and_then(<[u8]>::first_chunk::<N>)
    .copied()
    .ok_or_else(|| Error::host("the snapshot header is truncated"))?;
  *cursor += N;

  Ok(array)
}

fn read_u16(bytes: &[u8], cursor: &mut usize) -> Result<u16, Error> {
  Ok(u16::from_le_bytes(read_array(bytes, cursor)?))
}

fn read_u64(bytes: &[u8], cursor: &mut usize) -> Result<u64, Error> {
  Ok(u64::from_le_bytes(read_array(bytes, cursor)?))
}

fn engine_digest() -> &'static [u8; DIGEST_BYTES] {
  include_bytes!(env!("POCKET_QUICKJS_ENGINE_DIGEST_PATH"))
}

/// The engine's state at a point between ticks: its linear memory, and what
/// is needed to put it back in another instance of the same engine.
///
/// Take one with [`WasmRunner::snapshot`] and put it back with
/// [`WasmRunner::restore`], which accepts it only in a runner of the same
/// engine build, with the same `QuickJS` heap and stack limits, the same
/// `zero_on_free` setting and the same preopens.
///
/// [`encode`](Self::encode) writes it as bytes, little-endian throughout:
///
/// ```text
/// "TKSNAP" | version: u16 = 1 | SHA-256 of the engine's `.wasm`: 32 bytes
/// | stack pointer present: u8 | stack pointer: i32
/// | QuickJS heap limit: u64 | QuickJS stack limit: u64 | zero_on_free: u8
/// | preopen count: u16 | each preopen: length u16, UTF-8 path
/// | memory length: u64 | linear memory
/// ```
///
/// [`decode`](Self::decode) refuses bytes with another magic or version, or
/// whose digest names a different engine build, since memory is meaningless
/// to an engine it wasn't taken from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Snapshot {
  memory: Vec<u8>,
  stack_pointer: Option<i32>,
  heap_bytes: u64,
  stack_bytes: u64,
  zero_on_free: bool,
  preopens: Vec<String>,
}

impl Snapshot {
  /// Reads a snapshot that [`encode`](Self::encode) wrote, checking its
  /// header against this engine build.
  pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
    if bytes.len() < SNAPSHOT_HEADER_BYTES {
      return Err(Error::host("the snapshot is too short to hold a header"));
    }
    if &bytes[..6] != SNAPSHOT_MAGIC {
      return Err(Error::host("these bytes are not a tick snapshot"));
    }

    let version = u16::from_le_bytes([bytes[6], bytes[7]]);
    if version != SNAPSHOT_VERSION {
      return Err(Error::host(format!(
        "the snapshot is version {version}, but this engine writes version {SNAPSHOT_VERSION}"
      )));
    }
    if &bytes[8..8 + DIGEST_BYTES] != engine_digest().as_slice() {
      return Err(Error::host(
        "the snapshot was taken by a different engine build",
      ));
    }

    let mut cursor = 8 + DIGEST_BYTES;
    let present = bytes[cursor] == 1;
    cursor += 1;
    let stack_pointer = i32::from_le_bytes(read_array(bytes, &mut cursor)?);

    let heap_bytes = read_u64(bytes, &mut cursor)?;
    let stack_bytes = read_u64(bytes, &mut cursor)?;
    let zero_on_free = read_u8(bytes, &mut cursor)? == 1;

    let count = read_u16(bytes, &mut cursor)?;
    let mut preopens = Vec::with_capacity(count as usize);
    for _ in 0..count {
      let length = read_u16(bytes, &mut cursor)? as usize;
      if bytes.len() < cursor + length {
        return Err(Error::host("the snapshot has a truncated preopen"));
      }

      let guest = String::from_utf8(bytes[cursor..cursor + length].to_vec())
        .map_err(|_| Error::host("the snapshot has a preopen that is not utf-8"))?;
      cursor += length;
      preopens.push(guest);
    }

    let length = read_u64(bytes, &mut cursor)?;

    let length = usize::try_from(length)
      .map_err(|_| Error::host("the snapshot exceeds this host's address space"))?;
    if bytes.len() - cursor != length {
      return Err(Error::host(format!(
        "the snapshot claims {length} bytes of memory but carries {}",
        bytes.len() - cursor
      )));
    }

    Ok(Self {
      memory: bytes[cursor..].to_vec(),
      stack_pointer: present.then_some(stack_pointer),
      heap_bytes,
      stack_bytes,
      zero_on_free,
      preopens,
    })
  }

  /// The snapshot as bytes, in the format described on [`Snapshot`].
  pub fn encode(&self) -> Result<Vec<u8>, Error> {
    self.encode_with(&self.memory)
  }

  /// This snapshot with `memory` as its linear memory: for an image whose
  /// header [`decode`](Self::decode) read without memory, and whose memory
  /// was stored apart from it.
  #[must_use]
  pub fn with_memory(mut self, memory: Vec<u8>) -> Self {
    self.memory = memory;
    self
  }

  /// Encodes this snapshot with `memory` in place of its own, so a runner
  /// can encode straight from linear memory.
  fn encode_with(&self, memory: &[u8]) -> Result<Vec<u8>, Error> {
    let paths: usize = self.preopens.iter().map(|path| 2 + path.len()).sum();
    let mut bytes = Vec::with_capacity(SNAPSHOT_HEADER_BYTES + paths + memory.len());
    bytes.extend_from_slice(SNAPSHOT_MAGIC);
    bytes.extend_from_slice(&SNAPSHOT_VERSION.to_le_bytes());
    bytes.extend_from_slice(engine_digest());
    bytes.push(u8::from(self.stack_pointer.is_some()));
    bytes.extend_from_slice(&self.stack_pointer.unwrap_or_default().to_le_bytes());
    bytes.extend_from_slice(&self.heap_bytes.to_le_bytes());
    bytes.extend_from_slice(&self.stack_bytes.to_le_bytes());
    bytes.push(u8::from(self.zero_on_free));
    let count = u16::try_from(self.preopens.len()).map_err(|_| {
      Error::host("the engine has more preopens than a snapshot can hold")
    })?;
    bytes.extend_from_slice(&count.to_le_bytes());
    for guest in &self.preopens {
      let length = u16::try_from(guest.len())
        .map_err(|_| Error::host("a preopen path is too long to snapshot"))?;
      bytes.extend_from_slice(&length.to_le_bytes());
      bytes.extend_from_slice(guest.as_bytes());
    }

    bytes.extend_from_slice(&(memory.len() as u64).to_le_bytes());
    bytes.extend_from_slice(memory);

    Ok(bytes)
  }

  /// The bytes of linear memory.
  pub fn len(&self) -> usize {
    self.memory.len()
  }

  /// Whether there is no linear memory in it, as with a header that was
  /// [decoded](Self::decode) from [`WasmRunner::snapshot_parts`].
  pub fn is_empty(&self) -> bool {
    self.memory.is_empty()
  }

  /// The engine's linear memory.
  pub fn memory(&self) -> &[u8] {
    &self.memory
  }

  /// The value of the engine's `__stack_pointer` global, if it exports one.
  pub fn stack_pointer(&self) -> Option<i32> {
    self.stack_pointer
  }

  /// The guest paths of the directories the engine had preopened, which
  /// the engine reports when it's configured.
  pub fn preopens(&self) -> &[String] {
    &self.preopens
  }
}

/// One instance of the Wasm `QuickJS` engine, driven as a [`Runner`].
///
/// [`Runner::start`] evaluates a main program; then [`Runner::tick`] runs the
/// event loop one step at a time, handing the engine the completions of the
/// calls it asked for and returning what it wants next. A call the engine
/// makes goes to the runner's [`Kernel`], which answers it at once or leaves
/// it pending; a pending call's completion arrives in a later tick.
///
/// A runner is [sliced](Self::sliced) or not, which is fixed when it's made.
/// Otherwise it is created with [`new`](Self::new) or
/// [`with_limits`](Self::with_limits), or restored from an image with
/// [`from_snapshot`](Self::from_snapshot) or [`unpark`](Self::unpark).
pub struct WasmRunner {
  limits: Limits,
  sliced: bool,
  preopens: Vec<String>,
  fuel_used: u64,
  configure: TypedFunc<(u32, u32), u64>,
  initialize: TypedFunc<(u32, u32), u64>,
  collect: TypedFunc<(u32, u32), u64>,
  store: Store<HostState>,
  memory: Memory,
  stack_pointer: Option<Global>,
  alloc: TypedFunc<u32, u32>,
  dealloc: TypedFunc<(u32, u32), ()>,
  define_module: TypedFunc<(u32, u32), u64>,
  start: TypedFunc<(u32, u32), u64>,
  launch: TypedFunc<(u32, u32), u64>,
  tick: TypedFunc<(u32, u32), u64>,
}

impl fmt::Debug for WasmRunner {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter.debug_struct("WasmRunner").finish_non_exhaustive()
  }
}

impl WasmRunner {
  /// A runner with the default [`Limits`], over `kernel`. Every call into
  /// the engine runs to completion on the calling thread, and a kernel call
  /// that has to wait blocks it. The engine runs on a stack of its own, so
  /// the calling thread needs no particular stack size.
  pub fn new(kernel: BoxedKernel) -> Result<Self, Error> {
    Self::with_limits(kernel, Limits::default())
  }

  /// A runner with `limits`, run as [`new`](Self::new) does. The limits are
  /// passed to the engine when it's configured, bound its memory and
  /// per-tick fuel, and are part of what a [`Snapshot`] records. It fails if
  /// `limits.wasm_stack_bytes` is 0 or more than [`MAX_WASM_STACK_BYTES`].
  pub fn with_limits(kernel: BoxedKernel, limits: Limits) -> Result<Self, Error> {
    Self::build(kernel, limits, None, None)
  }

  /// A runner that yields after every `fuel_per_slice` units of fuel, so
  /// that [`slice`](Self::slice) can return control while a tick is still
  /// running. Kernel calls that must wait suspend the engine through a
  /// [`Gate`] instead of blocking the thread. Limits are as for
  /// [`with_limits`](Self::with_limits).
  pub fn sliced(
    kernel: BoxedKernel,
    limits: Limits,
    fuel_per_slice: u64,
  ) -> Result<Self, Error> {
    Self::build(kernel, limits, Some(fuel_per_slice.max(1)), None)
  }

  fn build(
    kernel: BoxedKernel,
    limits: Limits,
    fuel_per_slice: Option<u64>,
    parked: Option<&Snapshot>,
  ) -> Result<Self, Error> {
    let sliced = fuel_per_slice.is_some();
    let shared = shared(limits.wasm_stack_bytes)?;
    let engine = &shared.engine;
    let module = &shared.module;

    let mut store = Store::new(
      engine,
      HostState {
        kernel,
        gate: Arc::default(),
        sliced,
        alloc: None,
        interrupt: None,
        limits: library::Memories::new(limits.wasm_memory_bytes),
        stack: limits.wasm_stack_bytes,
        libraries: BTreeMap::new(),
        library_cache: None,
        depth: 0,
        allocating: false,
      },
    );
    store.limiter(|state| &mut state.limits);
    store.set_fuel(limits.fuel_per_tick).map_err(Error::host)?;

    // Every runner calls the engine with `call_async`, sliced or not, so
    // that each call runs on a fiber with the stack `wasm_stack_bytes` and
    // the host reserve need (see `wasmtime_config`), not on whatever stack
    // the calling thread has left. The imports are async to match, as a
    // fiber can't make the blocking calls back into wasm that writing a
    // reply takes; a runner that isn't sliced never yields, so `block_on`
    // runs each call to completion.
    let mut linker: Linker<HostState> = Linker::new(engine);
    linker
      .func_wrap_async(engine::MODULE, engine::SUBMIT, serve_submit_async)
      .map_err(Error::host)?;
    linker
      .func_wrap_async(engine::MODULE, engine::BLOCK, serve_block_async)
      .map_err(Error::host)?;
    linker
      .func_wrap_async(engine::MODULE, engine::INVOKE, serve_invoke_async)
      .map_err(Error::host)?;
    linker
      .func_wrap(engine::MODULE, engine::INTERRUPTED, serve_interrupted)
      .map_err(Error::host)?;

    let instance =
      block_on(linker.instantiate_async(&mut store, module)).map_err(Error::host)?;
    if parked.is_none()
      && let Ok(initialize) = instance.get_typed_func::<(), ()>(&mut store, "_initialize")
    {
      block_on(initialize.call_async(&mut store, ())).map_err(Error::host)?;
    }
    if let Some(interval) = fuel_per_slice {
      store
        .fuel_async_yield_interval(Some(interval))
        .map_err(Error::host)?;
    }

    let memory = instance
      .get_memory(&mut store, "memory")
      .ok_or_else(|| Error::host("the engine does not export its memory"))?;

    let mut runner = Self {
      limits,
      sliced,
      preopens: Vec::new(),
      fuel_used: 0,
      alloc: typed(&instance, &mut store, engine::ALLOC)?,
      dealloc: typed(&instance, &mut store, engine::DEALLOC)?,
      define_module: typed(&instance, &mut store, engine::DEFINE_MODULE)?,
      start: typed(&instance, &mut store, engine::START)?,
      launch: typed(&instance, &mut store, engine::LAUNCH)?,
      tick: typed(&instance, &mut store, engine::TICK)?,
      stack_pointer: instance.get_global(&mut store, "__stack_pointer"),
      configure: typed(&instance, &mut store, engine::CONFIGURE)?,
      initialize: typed(&instance, &mut store, engine::INITIALIZE)?,
      collect: typed(&instance, &mut store, engine::COLLECT)?,
      memory,
      store,
    };
    runner.store.data_mut().alloc = Some(runner.alloc.clone());

    if let Some(snapshot) = parked {
      runner.preopens.clone_from(&snapshot.preopens);
    } else {
      let request = serde_json::to_vec(&limits).expect("plain data encodes as JSON");
      let configure = runner.configure.clone();
      runner.preopens = block_on(runner.invoke::<Vec<String>>(&configure, &request))?;
      runner.initialize()?;
    }

    Ok(runner)
  }

  /// Gives the engine the main program, as [`Runner::start`] does, except
  /// that it's evaluated at the first tick rather than now, so a long
  /// top-level evaluation is sliced and counted against that tick's fuel.
  pub fn launch(&mut self, source: &str) -> Result<(), Error> {
    let function = self.launch.clone();
    block_on(self.invoke(&function, source.as_bytes()))
  }

  /// Runs one tick with `completions`, as [`Runner::tick`] does, but as far
  /// as one slice of fuel takes it, and consumes the runner: the
  /// [`WasmSlice`] returns it, finished or still in progress. On a runner
  /// that isn't sliced the tick always finishes.
  pub fn slice(self, completions: Vec<Completion>) -> WasmSlice {
    self.slice_with(completions, Waker::noop())
  }

  /// [`slice`](Self::slice) with a `waker` for the first slice, which is
  /// woken when a blocked wait can go on. Later slices take their own, from
  /// [`resume_with`](WasmTicking::resume_with).
  pub fn slice_with(mut self, completions: Vec<Completion>, waker: &Waker) -> WasmSlice {
    if !self.sliced {
      let result = Runner::tick(&mut self, &completions);
      return WasmSlice::Done(self, result);
    }
    let gate = Arc::clone(&self.store.data().gate);
    let future = async move {
      let result = self.step(&completions).await;
      (self, result)
    };
    WasmTicking(Sliced::new(future, gate)).resume_with(waker)
  }

  /// A new runner, over `kernel` with `limits`, restored from `snapshot`.
  /// It fails if the snapshot isn't one this runner accepts: see
  /// [`restore`](Self::restore).
  pub fn from_snapshot(
    kernel: BoxedKernel,
    limits: Limits,
    snapshot: &Snapshot,
  ) -> Result<Self, Error> {
    let mut runner = Self::with_limits(kernel, limits)?;
    runner.restore(snapshot)?;

    Ok(runner)
  }

  /// The engine's linear memory, as it is now. It doesn't include the
  /// memory of any library the process has invoked, so on its own it isn't
  /// an image of a process that has: [`snapshot`](Self::snapshot) and
  /// [`park`](Self::park) refuse those.
  pub fn memory_image(&self) -> &[u8] {
    self.memory.data(&self.store)
  }

  /// The engine's state, as a [`Snapshot`] that copies its linear memory.
  pub fn snapshot(&mut self) -> Result<Snapshot, Error> {
    library::imageable(self.store.data())?;
    let mut snapshot = self.header();
    snapshot.memory = self.memory.data(&self.store).to_vec();
    Ok(snapshot)
  }

  /// The same bytes as `snapshot()?.encode()`, encoded straight from linear
  /// memory rather than from a copy of it.
  pub fn encode_snapshot(&mut self) -> Result<Vec<u8>, Error> {
    library::imageable(self.store.data())?;
    self.header().encode_with(self.memory.data(&self.store))
  }

  /// The two parts of [`encode_snapshot`](Self::encode_snapshot)'s bytes,
  /// for a codec that stores linear memory apart from the rest: the header,
  /// encoded as a snapshot with no memory, which [`Snapshot::decode`]
  /// reads back, and linear memory itself, borrowed rather than copied.
  /// [`Snapshot::with_memory`] puts them back together.
  pub fn snapshot_parts(&mut self) -> Result<(Vec<u8>, &[u8]), Error> {
    library::imageable(self.store.data())?;
    let header = self.header().encode()?;
    Ok((header, self.memory.data(&self.store)))
  }

  /// A snapshot of everything but linear memory, which it leaves empty.
  fn header(&mut self) -> Snapshot {
    let stack_pointer = match self.stack_pointer {
      Some(global) => global.get(&mut self.store).i32(),
      None => None,
    };

    Snapshot {
      memory: Vec::new(),
      stack_pointer,
      heap_bytes: self.limits.quickjs_heap_bytes as u64,
      stack_bytes: self.limits.quickjs_stack_bytes as u64,
      zero_on_free: self.limits.zero_on_free,
      preopens: self.preopens.clone(),
    }
  }

  /// Puts the state in `snapshot` into this engine: the linear memory,
  /// grown if the snapshot has more, and the stack pointer. It fails, and
  /// changes nothing, if the snapshot's preopens, `QuickJS` heap and stack
  /// limits or `zero_on_free` setting differ from this runner's, or if the
  /// process has library instances, which the snapshot would leave behind.
  pub fn restore(&mut self, snapshot: &Snapshot) -> Result<(), Error> {
    library::imageable(self.store.data())?;
    self.accepts(snapshot)?;
    self.grow_to(snapshot.memory.len())?;

    self
      .memory
      .write(&mut self.store, 0, &snapshot.memory)
      .map_err(Error::host)?;

    self.restore_stack_pointer(snapshot)
  }

  /// Grows linear memory to at least `len` bytes.
  fn grow_to(&mut self, len: usize) -> Result<(), Error> {
    let present = self.memory.data_size(&self.store);
    if len > present {
      let pages = u64::try_from((len - present).div_ceil(WASM_PAGE_BYTES as usize))
        .map_err(|_| Error::host("the snapshot exceeds the address space"))?;
      self
        .memory
        .grow(&mut self.store, pages)
        .map_err(Error::host)?;
    }
    Ok(())
  }

  fn restore_stack_pointer(&mut self, snapshot: &Snapshot) -> Result<(), Error> {
    if let (Some(global), Some(value)) = (self.stack_pointer, snapshot.stack_pointer) {
      global
        .set(&mut self.store, Val::I32(value))
        .map_err(Error::host)?;
    }
    Ok(())
  }

  fn accepts(&self, snapshot: &Snapshot) -> Result<(), Error> {
    if snapshot.preopens != self.preopens {
      return Err(Error::host(format!(
        "the snapshot was taken with preopens {:?} but this engine has {:?}",
        snapshot.preopens, self.preopens
      )));
    }

    let mine = [
      ("quickjs_heap_bytes", self.limits.quickjs_heap_bytes as u64),
      (
        "quickjs_stack_bytes",
        self.limits.quickjs_stack_bytes as u64,
      ),
      ("zero_on_free", u64::from(self.limits.zero_on_free)),
    ];
    let theirs = [
      snapshot.heap_bytes,
      snapshot.stack_bytes,
      u64::from(snapshot.zero_on_free),
    ];

    for ((name, mine), theirs) in mine.into_iter().zip(theirs) {
      if mine != theirs {
        return Err(Error::host(format!(
          "the snapshot was taken with {name} {theirs} but this engine uses {mine}"
        )));
      }
    }

    Ok(())
  }

  fn arm(&mut self) -> Result<(), Error> {
    self
      .store
      .set_fuel(self.limits.fuel_per_tick)
      .map_err(Error::host)
  }

  fn spend(&mut self) {
    let remaining = self
      .store
      .get_fuel()
      .expect("fuel is on, or `arm` would have failed");
    self.fuel_used += self.limits.fuel_per_tick.saturating_sub(remaining);
  }

  /// The fuel the engine has used in all its calls so far.
  pub fn fuel_used(&self) -> u64 {
    self.fuel_used
  }

  /// Sets a flag that the engine polls while a program runs, through its
  /// `interrupted` import, or clears it with `None`. When another thread
  /// sets it, the engine stops the running program and ends it as failed,
  /// even from a loop that never yields.
  pub fn set_interrupt(&mut self, flag: Option<Arc<AtomicBool>>) {
    self.store.data_mut().interrupt = flag;
  }

  /// Caches libraries in trusted Linux directories; otherwise compiles from source.
  pub fn set_library_cache(&mut self, dir: Option<Arc<Path>>) {
    self.store.data_mut().library_cache = dir;
  }

  /// The bytes of linear memory the process has now: the engine's and that
  /// of every library it has invoked, which the memory limit counts
  /// together.
  pub fn memory_size(&self) -> usize {
    self.store.data().limits.memory()
  }

  async fn call<P, R>(
    &mut self,
    function: &TypedFunc<P, R>,
    params: P,
  ) -> wasmtime::Result<R>
  where
    P: WasmParams + Sync,
    R: WasmResults + Sync,
  {
    function.call_async(&mut self.store, params).await
  }

  async fn invoke<T: serde::de::DeserializeOwned>(
    &mut self,
    function: &TypedFunc<(u32, u32), u64>,
    request: &[u8],
  ) -> Result<T, Error> {
    self.arm()?;
    let (ptr, len) = self.send(request).await?;
    let packed = self.call(function, (ptr, len)).await;
    self.spend();

    let packed = packed.map_err(trapped)?;
    self.arm()?;
    self.receive(packed).await
  }

  async fn send(&mut self, request: &[u8]) -> Result<(u32, u32), Error> {
    let len = u32::try_from(request.len())
      .map_err(|_| Error::host("the request exceeds the engine's address space"))?;
    let alloc = self.alloc.clone();
    let ptr = self.call(&alloc, len).await.map_err(Error::host)?;
    if ptr == 0 && len != 0 {
      return Err(Error::host(
        "the engine could not allocate a request buffer",
      ));
    }

    self
      .memory
      .write(&mut self.store, ptr as usize, request)
      .map_err(Error::host)?;

    Ok((ptr, len))
  }

  async fn receive<T: serde::de::DeserializeOwned>(
    &mut self,
    packed: u64,
  ) -> Result<T, Error> {
    if packed == 0 {
      return Err(Error::host("the engine returned no reply"));
    }

    let (ptr, len) = engine::unpack(packed);

    let bytes = engine::region(self.memory.data(&self.store), ptr, len)
      .ok_or_else(|| Error::host("the engine's reply is outside its memory"))?
      .to_vec();
    let dealloc = self.dealloc.clone();
    self.call(&dealloc, (ptr, len)).await.map_err(Error::host)?;

    let reply: Result<T, Error> = serde_json::from_slice(&bytes)?;
    reply
  }

  async fn step(&mut self, completions: &[Completion]) -> Result<Transition, Error> {
    let (header, attached) = pocket_abi::buffers::encode(completions)?;
    self.arm()?;
    let memory = self.memory;
    let alloc = self.alloc.clone();
    let packed = place_async(&mut self.store, memory, &alloc, &header, &attached)
      .await
      .map_err(trapped)?
      .ok_or_else(|| Error::host("the engine ran out of memory for the completions"))?;
    let function = self.tick.clone();
    let called = self.call(&function, engine::unpack(packed)).await;
    self.spend();
    let packed = called.map_err(trapped)?;
    self.arm()?;
    self.receive(packed).await
  }
}

type Ticked = (WasmRunner, Result<Transition, Error>);

/// A tick of a [sliced](WasmRunner::sliced) runner that hasn't finished: the
/// runner is inside it, until a later [`resume_with`](Self::resume_with)
/// returns it.
pub struct WasmTicking(Sliced<Ticked>);

impl fmt::Debug for WasmTicking {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("WasmTicking")
      .finish_non_exhaustive()
  }
}

#[allow(
  clippy::large_enum_variant,
  reason = "runners move once per slice, and boxing them would allocate on every tick"
)]
#[derive(Debug)]
pub enum WasmSlice {
  /// The tick used its slice of fuel and can go on at once.
  Suspended(WasmTicking),
  /// The tick is blocked on a kernel call, waiting for a reply or a timer
  /// ([`deadline`](WasmTicking::deadline)).
  Blocked(WasmTicking),
  /// The tick finished, with the runner and what it returned.
  Done(WasmRunner, Result<Transition, Error>),
}

impl WasmTicking {
  /// Runs the tick on this thread until it finishes, parking the thread
  /// while it's blocked.
  pub fn resume(self) -> WasmSlice {
    let mut ticking = Some(self);
    let deadline = Cell::new(None);
    pocket_abi::block_on_until(
      poll_fn(|context| {
        let current = ticking.take().expect("polled again after it was ready");
        match current.resume_with(context.waker()) {
          WasmSlice::Blocked(blocked) => {
            deadline.set(blocked.deadline());
            ticking = Some(blocked);
            Poll::Pending
          }
          other => Poll::Ready(other),
        }
      }),
      || deadline.get(),
    )
  }

  /// Runs the tick for one slice. `waker` is woken when a blocked wait can
  /// go on.
  pub fn resume_with(self, waker: &Waker) -> WasmSlice {
    match self.0.resume_with(waker) {
      Slice::Done((runner, result)) => WasmSlice::Done(runner, result),
      Slice::Blocked(sliced) => WasmSlice::Blocked(Self(sliced)),
      Slice::Suspended(sliced) => WasmSlice::Suspended(Self(sliced)),
    }
  }

  /// Whether the tick is blocked on a kernel call now.
  pub fn is_blocked(&self) -> bool {
    self.0.is_blocked()
  }

  /// When the wait the tick is blocked in ends on its own, if it has a
  /// deadline.
  pub fn deadline(&self) -> Option<std::time::Instant> {
    self.0.deadline()
  }
}

impl Runner for WasmRunner {
  fn collect(&mut self) -> Result<(), Error> {
    let function = self.collect.clone();
    block_on(self.invoke(&function, &[]))
  }

  fn initialize(&mut self) -> Result<(), Error> {
    let function = self.initialize.clone();
    block_on(self.invoke(&function, &[]))
  }

  fn define_module(
    &mut self,
    name: &str,
    source: &str,
    resolves_from: &str,
  ) -> Result<(), Error> {
    let request = serde_json::to_vec(&[name, source, resolves_from])
      .expect("plain data encodes as JSON");
    let function = self.define_module.clone();
    block_on(self.invoke(&function, &request))
  }

  fn start(&mut self, source: &str) -> Result<(), Error> {
    let function = self.start.clone();
    block_on(self.invoke(&function, source.as_bytes()))
  }

  fn tick(&mut self, completions: &[Completion]) -> Result<Transition, Error> {
    block_on(self.step(completions))
  }
}

fn typed<Params, Results>(
  instance: &Instance,
  store: &mut Store<HostState>,
  name: &str,
) -> Result<TypedFunc<Params, Results>, Error>
where
  Params: WasmParams,
  Results: WasmResults,
{
  let name = engine::export(name);
  instance
    .get_typed_func(store, &name)
    .map_err(|error| Error::host(format!("engine export {name}: {error}")))
}

/// The caller's memory: the engine's, or a library's. `build` fails unless
/// the engine exports one, and a library is checked for one before it's
/// compiled, but a caller without one is an error rather than a panic.
fn guest_memory(caller: &mut Caller<'_, HostState>) -> wasmtime::Result<Memory> {
  caller
    .get_export("memory")
    .and_then(wasmtime::Extern::into_memory)
    .ok_or_else(|| wasmtime::Error::msg("the caller exports no memory"))
}

fn submission(
  caller: &mut Caller<'_, HostState>,
  request: (u32, u32),
  table: (u32, u32),
) -> Submitted {
  match read_request::<Submission>(caller, request, table) {
    Ok(Submission { id, request }) => {
      match caller.data_mut().kernel.submit(id, request) {
        Some(result) => Submitted::Ready(result),
        None => Submitted::Pending,
      }
    }
    Err(error) => Submitted::Ready(Err(error)),
  }
}

/// Runs `request`, which must finish before the engine goes on: a sliced
/// runner waits through its gate, so the engine is suspended meanwhile, and
/// one that isn't blocks the thread in the kernel.
pub(crate) async fn blocking(
  caller: &mut Caller<'_, HostState>,
  request: Request,
) -> Result<pocket_abi::Reply, SysError> {
  let state = caller.data_mut();
  if !state.sliced {
    return state.kernel.block(request);
  }
  match state.kernel.begin(request) {
    Blocked::Ready(result) => result,
    Blocked::Waiting(waiting) => Arc::clone(&state.gate).wait(waiting).await,
  }
}

/// The most imports that call back into wasm may run one inside another:
/// the engine's `invoke` runs a library, whose `block` or `read_into` puts
/// its reply in the library's memory. Nothing a well-formed guest does goes
/// deeper.
const MAX_DEPTH: u32 = 2;

/// Starts serving import `name`, or traps if the guest may not call it now.
///
/// Every import but `interrupted` calls back into wasm, at least to
/// allocate its reply, and Wasmtime runs each call into wasm from the host
/// on a fiber of its own, with a fresh stack limit, and spends no fuel on
/// the host's side. So a guest that called the import again from the wasm
/// it called back into would nest fibers, each with a trap's worth of state,
/// until the host ran out of memory, and neither the stack limit nor fuel
/// would stop it. Calls from inside a guest's allocator are the way in, as
/// placing a reply always calls it, so they trap; [`MAX_DEPTH`] bounds any
/// other.
///
/// [`leave`] must follow, however the import ends.
fn enter(caller: &mut Caller<'_, HostState>, name: &str) -> wasmtime::Result<()> {
  let state = caller.data_mut();
  if state.allocating {
    return Err(wasmtime::Error::msg(format!(
      "the guest called {}.{name} from inside its allocator, while the host was \
       handing it memory",
      engine::MODULE
    )));
  }
  if state.depth >= MAX_DEPTH {
    return Err(wasmtime::Error::msg(format!(
      "the guest called {}.{name} from inside {MAX_DEPTH} other imports",
      engine::MODULE
    )));
  }
  state.depth += 1;
  Ok(())
}

/// Ends serving an import that [`enter`] started.
fn leave(caller: &mut Caller<'_, HostState>) {
  let state = caller.data_mut();
  state.depth = state.depth.saturating_sub(1);
}

/// Calls a guest's `alloc` or `dealloc` from an import, marking the store as
/// inside it, so that an import it calls traps (see [`enter`]).
pub(crate) async fn allocating<P, R>(
  caller: &mut Caller<'_, HostState>,
  function: &TypedFunc<P, R>,
  params: P,
) -> wasmtime::Result<R>
where
  P: WasmParams + Sync,
  R: WasmResults + Sync,
{
  caller.data_mut().allocating = true;
  let result = function.call_async(&mut *caller, params).await;
  caller.data_mut().allocating = false;
  result
}

#[allow(
  clippy::needless_pass_by_value,
  reason = "Wasmtime hands host functions their caller by value"
)]
pub(crate) fn serve_interrupted(caller: Caller<'_, HostState>) -> i32 {
  let interrupt = caller.data().interrupt.as_ref();
  i32::from(interrupt.is_some_and(|flag| flag.load(Ordering::Relaxed)))
}

type Imported<'a> = Box<dyn Future<Output = wasmtime::Result<u64>> + Send + 'a>;

fn serve_invoke_async(
  mut caller: Caller<'_, HostState>,
  (ptr, len, table, count): (u32, u32, u32, u32),
) -> Imported<'_> {
  Box::new(async move {
    enter(&mut caller, engine::INVOKE)?;
    let result = async {
      let reply =
        match read_request::<engine::Invocation>(&mut caller, (ptr, len), (table, count))
        {
          Ok(invocation) => library::invoke(&mut caller, &invocation).await?,
          Err(error) => Err(error),
        };
      write_reply_async(&mut caller, &reply).await
    }
    .await;
    leave(&mut caller);
    result
  })
}

fn serve_submit_async(
  mut caller: Caller<'_, HostState>,
  (ptr, len, table, count): (u32, u32, u32, u32),
) -> Imported<'_> {
  Box::new(async move {
    enter(&mut caller, engine::SUBMIT)?;
    let submitted = submission(&mut caller, (ptr, len), (table, count));
    let result = write_reply_async(&mut caller, &submitted).await;
    leave(&mut caller);
    result
  })
}

pub(crate) fn serve_block_async(
  mut caller: Caller<'_, HostState>,
  (ptr, len, table, count): (u32, u32, u32, u32),
) -> Imported<'_> {
  Box::new(async move {
    enter(&mut caller, engine::BLOCK)?;
    let reply = match read_request::<Request>(&mut caller, (ptr, len), (table, count)) {
      Ok(request) => blocking(&mut caller, request).await,
      Err(error) => Err(error),
    };
    let result = write_reply_async(&mut caller, &reply).await;
    leave(&mut caller);
    result
  })
}

async fn write_reply_async(
  caller: &mut Caller<'_, HostState>,
  reply: &(impl serde::Serialize + Sync),
) -> wasmtime::Result<u64> {
  let alloc = reply_allocator(caller)?;
  let (header, attached) = encode_reply(reply)?;
  let memory = guest_memory(caller)?;
  caller.data_mut().allocating = true;
  let placed = place_async(&mut *caller, memory, &alloc, &header, &attached).await;
  caller.data_mut().allocating = false;
  Ok(placed?.unwrap_or(NO_REPLY))
}

/// What an import returns when the engine has no memory left to hold its reply.
/// The engine reads it as an error, which it can report, rather than a trap.
const NO_REPLY: u64 = 0;

fn encode_reply(
  reply: &impl serde::Serialize,
) -> wasmtime::Result<(Vec<u8>, Vec<Vec<u8>>)> {
  pocket_abi::buffers::encode(reply)
    .map_err(|error| wasmtime::Error::msg(format!("could not encode a reply: {error}")))
}

/// Returns the caller's allocator: a library's own export, or the engine's.
/// A caller that exports `pocket_lib_v1_alloc` is a library and must use
/// it, with the right type, as its memory is the one the reply goes into.
/// Fails, which traps, if that export is wrong or the engine hasn't finished
/// instantiating.
fn reply_allocator(
  caller: &mut Caller<'_, HostState>,
) -> wasmtime::Result<TypedFunc<u32, u32>> {
  if let Some(export) = caller.get_export(engine::library::ALLOC) {
    let alloc = export.into_func().ok_or_else(|| {
      wasmtime::Error::msg(format!(
        "the library's {} isn't a function",
        engine::library::ALLOC
      ))
    })?;
    return alloc.typed(&*caller);
  }
  caller.data().alloc.clone().ok_or_else(|| {
    wasmtime::Error::msg(format!(
      "the engine called {} before it finished instantiating",
      engine::MODULE
    ))
  })
}

/// Copies a reply into the engine's memory and returns its packed pointer
/// and length. `Ok(None)` means the engine's `alloc` returned null, so there
/// was no room. A trap in `alloc`, or a failed write, is an error: the engine
/// is not in a state to carry on, and the cause is the caller's to report.
async fn place_async<S>(
  mut store: S,
  memory: Memory,
  alloc: &TypedFunc<u32, u32>,
  header: &[u8],
  attached: &[Vec<u8>],
) -> wasmtime::Result<Option<u64>>
where
  S: AsContextMut<Data: Send>,
{
  let mut buffers = Vec::with_capacity(attached.len());
  for buffer in attached {
    let Some(placed) = put_async(&mut store, memory, alloc, buffer).await? else {
      return Ok(None);
    };
    buffers.push(placed);
  }
  let Some(descriptor) = engine::descriptor(&buffers, header) else {
    return Ok(None);
  };
  let Some((ptr, len)) = put_async(&mut store, memory, alloc, &descriptor).await? else {
    return Ok(None);
  };
  Ok(Some(engine::pack(ptr, len)))
}

async fn put_async<S>(
  store: &mut S,
  memory: Memory,
  alloc: &TypedFunc<u32, u32>,
  bytes: &[u8],
) -> wasmtime::Result<Option<(u32, u32)>>
where
  S: AsContextMut<Data: Send>,
{
  let Ok(len) = u32::try_from(bytes.len()) else {
    return Ok(None);
  };
  let ptr = alloc.call_async(&mut *store, len).await?;
  if ptr == 0 && len != 0 {
    return Ok(None);
  }
  memory.write(&mut *store, ptr as usize, bytes)?;
  Ok(Some((ptr, len)))
}

fn read_request<T: serde::de::DeserializeOwned>(
  caller: &mut Caller<'_, HostState>,
  header: (u32, u32),
  table: (u32, u32),
) -> Result<T, SysError> {
  let memory =
    guest_memory(caller).map_err(|error| SysError::invalid(error.to_string()))?;
  engine::decode_request(memory.data(&*caller), header, table)
}

fn trapped(error: wasmtime::Error) -> Error {
  match error.downcast_ref::<Trap>() {
    Some(Trap::StackOverflow) => Error::javascript(
      "the guest ran out of wasm stack; restore a snapshot to keep using this engine",
    ),
    Some(Trap::OutOfFuel) => Error::out_of_fuel(),
    _ => Error::host(error),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  /// A module that exports `memory` and an `alloc` whose body is `body`, as
  /// wasm bytecode ending in `end`.
  fn engine_with_alloc(body: &[u8]) -> (Store<()>, Memory, TypedFunc<u32, u32>) {
    let mut code = vec![0x00]; // no locals
    code.extend_from_slice(body);
    code.push(0x0b); // end
    let mut module = b"\0asm\x01\0\0\0".to_vec();
    // type 0: (i32) -> i32
    module.extend_from_slice(&[0x01, 0x06, 0x01, 0x60, 0x01, 0x7f, 0x01, 0x7f]);
    // function 0 has type 0
    module.extend_from_slice(&[0x03, 0x02, 0x01, 0x00]);
    // one memory of one page
    module.extend_from_slice(&[0x05, 0x03, 0x01, 0x00, 0x01]);
    // exports: memory, alloc
    module.extend_from_slice(&[0x07, 0x12, 0x02]);
    module.extend_from_slice(&[0x06]);
    module.extend_from_slice(b"memory");
    module.extend_from_slice(&[0x02, 0x00, 0x05]);
    module.extend_from_slice(b"alloc");
    module.extend_from_slice(&[0x00, 0x00]);
    // the body of function 0
    let size = u8::try_from(code.len()).expect("a small body");
    module.extend_from_slice(&[0x0a, size + 2, 0x01, size]);
    module.extend_from_slice(&code);

    let engine = Engine::default();
    let module = Module::new(&engine, module).expect("module");
    let mut store = Store::new(&engine, ());
    let instance = Instance::new(&mut store, &module, &[]).expect("instance");
    let memory = instance.get_memory(&mut store, "memory").expect("memory");
    let alloc = instance
      .get_typed_func::<u32, u32>(&mut store, "alloc")
      .expect("alloc");
    (store, memory, alloc)
  }

  #[test]
  fn a_trap_in_alloc_is_an_error() {
    // `unreachable`
    let (mut store, memory, alloc) = engine_with_alloc(&[0x00]);

    let error = block_on(place_async(
      &mut store,
      memory,
      &alloc,
      b"header",
      &[b"data".to_vec()],
    ))
    .expect_err("the trap should propagate");

    assert_eq!(
      error.downcast_ref::<Trap>(),
      Some(&Trap::UnreachableCodeReached)
    );
  }

  #[test]
  fn a_null_alloc_is_no_room_not_an_error() {
    // `i32.const 0`
    let (mut store, memory, alloc) = engine_with_alloc(&[0x41, 0x00]);

    let placed = block_on(place_async(
      &mut store,
      memory,
      &alloc,
      b"header",
      &[b"data".to_vec()],
    ))
    .expect("a null allocation is not a trap");

    assert_eq!(placed, None);
  }

  #[test]
  fn a_reply_is_copied_into_the_engines_memory() {
    // `i32.const 16`: every allocation lands at the same address, which is
    // enough to find the descriptor written last.
    let (mut store, memory, alloc) = engine_with_alloc(&[0x41, 0x10]);

    let packed = block_on(place_async(&mut store, memory, &alloc, b"header", &[]))
      .expect("place")
      .expect("room");

    assert_eq!(packed, (16 << 32) | (4 + 6));
    assert_eq!(&memory.data(&store)[16..20], &0_u32.to_le_bytes());
    assert_eq!(&memory.data(&store)[20..26], b"header");
  }
}
