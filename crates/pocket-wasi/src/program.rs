use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::task::{Poll, Waker};
use std::time::Instant;

use pocket_abi::{
  Error, Gate, Kernel, Slice, Sliced, Timestamp, WASM_PAGE_BYTES, block_on,
};
use serde::{Deserialize, Serialize};
use wasmtime::{
  Config, Engine, ExternType, Instance, Linker, Memory, Module, Mutability,
  ResourceLimiter, Store, StoreLimits, StoreLimitsBuilder, Trap, Val,
};

use crate::checkpoint::{Buffer, Phase, UNWIND_FUEL, WasiState};
use crate::{Exited, Wasi, WasiView, add_to_linker, add_to_linker_async};

/// Wasm pages Asyncify's data buffer takes: room for the locals of every
/// frame on the stack when a command unwinds. jq blocked in a read saves
/// under 300 bytes. Asyncify traps if they don't fit, which ends the
/// command.
const BUFFER_PAGES: u32 = 1;

/// The most elements a table may hold: 8 MiB of funcrefs. A linker's
/// indirect-call table takes a few thousand, but a module can declare billions
/// and the memory limit doesn't count tables.
const MAX_TABLE_ELEMENTS: usize = 1 << 20;

/// The most tables a command may declare. Toolchains emit one, or a few with
/// reference types.
const MAX_TABLES: usize = 8;

struct Process {
  wasi: Wasi,
  kernel: Box<dyn Kernel + Send>,
  limits: Limits,
  gate: Option<Arc<Gate>>,
}

/// The store's limits, which also keep the size of linear memory where a
/// command can read it while its store is out of reach, suspended in an
/// import.
struct Limits {
  store: StoreLimits,
  memory: Arc<AtomicU64>,
  /// The size before the growth in progress, to go back to if it fails.
  before: u64,
}

impl ResourceLimiter for Limits {
  fn memory_growing(
    &mut self,
    current: usize,
    desired: usize,
    maximum: Option<usize>,
  ) -> wasmtime::Result<bool> {
    let allowed = self.store.memory_growing(current, desired, maximum)?;
    if allowed {
      self.before = current as u64;
      self.memory.store(desired as u64, Ordering::Relaxed);
    }
    Ok(allowed)
  }

  fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
    self.memory.store(self.before, Ordering::Relaxed);
    self.store.memory_grow_failed(error)
  }

  fn table_growing(
    &mut self,
    current: usize,
    desired: usize,
    maximum: Option<usize>,
  ) -> wasmtime::Result<bool> {
    self.store.table_growing(current, desired, maximum)
  }

  fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
    self.store.table_grow_failed(error)
  }

  fn instances(&self) -> usize {
    self.store.instances()
  }

  fn tables(&self) -> usize {
    self.store.tables()
  }

  fn memories(&self) -> usize {
    self.store.memories()
  }
}

impl WasiView for Process {
  fn wasi(&mut self) -> (&mut Wasi, &mut (dyn Kernel + Send)) {
    (&mut self.wasi, &mut *self.kernel)
  }

  fn gate(&self) -> Option<Arc<Gate>> {
    self.gate.clone()
  }
}

/// The largest module [`Program::new`] accepts, in bytes: see
/// [`pocket_abi::MAX_WASM_BYTES`], which the sandbox also checks at exec.
pub use pocket_abi::MAX_WASM_BYTES;

/// The one engine every program is compiled with. An engine holds the
/// compiler's state, its code registry and its signature tables, so one per
/// program would pile up for every module a guest ever ran; programs
/// differ in their modules, not in how they're compiled.
fn engine() -> Result<Engine, Error> {
  static ENGINE: OnceLock<Result<Engine, Error>> = OnceLock::new();
  ENGINE
    .get_or_init(|| {
      let mut config = Config::new();
      config.consume_fuel(true);
      // A trap's backtrace walks every frame on every fiber below it, so a
      // module that nests calls between the host and wasm makes each trap
      // cost more than the last. Errors name their cause without one.
      config.wasm_backtrace_max_frames(None);
      Engine::new(&config).map_err(Error::host)
    })
    .clone()
}

/// A WASI module, compiled and checked, that commands can be started from.
///
/// It must have been linked with libpocket and run through
/// `scripts/asyncify.sh`; see [`new`](Self::new). A program is shared
/// between its commands through an `Arc`, which also lets a swapped-out
/// command's image be restored into a program the scheduler already compiled.
#[derive(Clone)]
pub struct Program {
  engine: Engine,
  module: Module,
  wasm: Arc<[u8]>,
  fuel: Option<u64>,
  memory_bytes: usize,
}

impl fmt::Debug for Program {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Program")
      .field("fuel", &self.fuel)
      .field("memory_bytes", &self.memory_bytes)
      .finish_non_exhaustive()
  }
}

impl Program {
  /// Compiles `wasm` with no fuel limit.
  ///
  /// It fails if the module isn't ready to run here or doesn't compile. It
  /// must export Asyncify's four controls and a mutable `i32`
  /// `__stack_pointer` (what linking with `--export=__stack_pointer` adds;
  /// `scripts/asyncify.sh` adds the controls), and `__pocket_v1`
  /// (what linking `libpocket.a` adds). The error names the missing export
  /// and the fix. A module with a start function is refused too: it would
  /// run on every instantiation, including each restore, outside any slice
  /// or fuel limit a command runs under. These checks read only the
  /// sections before the module's code, before it's compiled, so a module
  /// they refuse costs no compile.
  pub fn new(wasm: &[u8]) -> Result<Self, Error> {
    Self::with_fuel(wasm, None)
  }

  /// Compiles `wasm` as [`new`](Self::new) does, with `fuel` as the most a
  /// command may use over its whole run, or `None` for no limit. A command
  /// that runs out ends as failed with "the guest ran out of fuel". The run
  /// spans swaps: a command's image records the fuel it has used, and a
  /// [restore](Unwound::restore) counts that against the limit.
  pub fn with_fuel(wasm: &[u8], fuel: Option<u64>) -> Result<Self, Error> {
    Self::check_size(wasm.len())?;
    ready_to_run(wasm)?;
    let engine = engine()?;
    let module = Module::new(&engine, wasm).map_err(Error::host)?;
    Ok(Self {
      engine,
      module,
      wasm: Arc::from(wasm),
      fuel,
      memory_bytes: 256 << 20,
    })
  }

  /// Refuses a module of `len` bytes if it's past [`MAX_WASM_BYTES`], which
  /// [`new`](Self::new) does before it compiles anything.
  pub fn check_size(len: usize) -> Result<(), Error> {
    if len > MAX_WASM_BYTES {
      return Err(Error::host(format!(
        "the module is {len} bytes, past the limit of {MAX_WASM_BYTES}"
      )));
    }
    Ok(())
  }

  /// Limits each command's linear memory to `bytes`. The default is
  /// 256 MiB.
  pub fn memory_limit(mut self, bytes: usize) -> Self {
    self.memory_bytes = bytes;
    self
  }

  /// The module's bytes, which a command's image carries.
  pub fn wasm(&self) -> &[u8] {
    &self.wasm
  }

  /// A store for a process: a fresh one opens its preopen in `kernel`, and
  /// one about to be restored from an image takes the image's.
  fn store(
    &self,
    mut kernel: Box<dyn Kernel + Send>,
    gate: Option<Arc<Gate>>,
    fresh: bool,
  ) -> Result<Store<Process>, Error> {
    let wasi = if fresh {
      Wasi::new(&mut *kernel)?
    } else {
      Wasi::detached()
    };
    let mut store = Store::new(
      &self.engine,
      Process {
        wasi,
        kernel,
        limits: Limits {
          store: StoreLimitsBuilder::new()
            .memory_size(self.memory_bytes)
            .table_elements(MAX_TABLE_ELEMENTS)
            .instances(1)
            .tables(MAX_TABLES)
            .memories(1)
            .build(),
          memory: Arc::default(),
          before: 0,
        },
        gate,
      },
    );
    store.limiter(|process| &mut process.limits);
    store
      .set_fuel(self.fuel.unwrap_or(u64::MAX))
      .map_err(Error::host)?;
    Ok(store)
  }

  /// Runs the program to its end over `kernel`, on this thread, and returns
  /// its exit status. Waits for the kernel block the thread, and the
  /// program can't be unwound; for that, use [`command`](Self::command).
  pub fn run(&self, kernel: Box<dyn Kernel + Send>) -> Result<i32, Error> {
    let mut store = self.store(kernel, None, true)?;
    let mut linker = Linker::new(&self.engine);
    add_to_linker(&mut linker).map_err(Error::host)?;
    let instance = linker
      .instantiate(&mut store, &self.module)
      .map_err(Error::host)?;
    let start = instance
      .get_typed_func::<(), ()>(&mut store, "_start")
      .map_err(Error::host)?;
    exit(start.call(&mut store, ()))
  }

  /// The program as a command over `kernel`, run in slices of
  /// `fuel_per_slice` and blocking in imports through a [`Gate`]. A command
  /// blocked in an import can [unwind](Command::unwind) out of `_start`, to
  /// be saved and rewound.
  pub fn command(
    self: &Arc<Self>,
    kernel: Box<dyn Kernel + Send>,
    fuel_per_slice: u64,
  ) -> Result<Command, Error> {
    let gate = Arc::new(Gate::default());
    let store = self.sliced(kernel, &gate, fuel_per_slice, true)?;
    let memory = Arc::clone(&store.data().limits.memory);
    let program = Arc::clone(self);
    let future = async move {
      let mut store = store;
      let instance = match program.instantiate(&mut store).await {
        Ok(instance) => instance,
        Err(error) => return Ran::Exited(Err(error)),
      };
      run(program, store, instance).await
    };
    Ok(Command {
      sliced: Sliced::new(future, gate),
      memory,
    })
  }

  /// The program over `kernel`, instantiated but not started, for
  /// [`Unwound::restore`] to fill from an image and
  /// [`rewind`](Unwound::rewind) into the import it was unwound in. Its
  /// WASI layer opens nothing in `kernel`, since the image says which
  /// descriptor is its preopen; rewound without a restore, it starts from
  /// the top with no preopen.
  pub fn unwound(
    self: &Arc<Self>,
    kernel: Box<dyn Kernel + Send>,
    fuel_per_slice: u64,
  ) -> Result<Unwound, Error> {
    let gate = Arc::new(Gate::default());
    let mut store = self.sliced(kernel, &gate, fuel_per_slice, false)?;
    let instance = block_on(self.instantiate(&mut store))?;
    Unwound::new(Arc::clone(self), store, instance, gate)
  }

  fn sliced(
    &self,
    kernel: Box<dyn Kernel + Send>,
    gate: &Arc<Gate>,
    fuel_per_slice: u64,
    fresh: bool,
  ) -> Result<Store<Process>, Error> {
    let mut store = self.store(kernel, Some(Arc::clone(gate)), fresh)?;
    store
      .fuel_async_yield_interval(Some(fuel_per_slice.max(1)))
      .map_err(Error::host)?;
    store.data_mut().wasi.checkpoint.journaled = true;
    Ok(store)
  }

  /// Instantiates the module in `store` and grows its memory by Asyncify's
  /// buffer, before the program allocates anything, so the buffer is pages
  /// the program never uses.
  async fn instantiate(&self, store: &mut Store<Process>) -> Result<Instance, Error> {
    let mut linker = Linker::new(&self.engine);
    add_to_linker_async(&mut linker).map_err(Error::host)?;
    let instance = linker
      .instantiate_async(&mut *store, &self.module)
      .await
      .map_err(Error::host)?;
    let memory = instance
      .get_memory(&mut *store, "memory")
      .ok_or_else(|| Error::host("the module does not export its memory"))?;
    let pages = memory
      .grow(&mut *store, BUFFER_PAGES.into())
      .map_err(|error| Error::host(format!("reserving Asyncify's buffer: {error:#}")))?;
    let start = u32::try_from(pages)
      .ok()
      .and_then(|pages| pages.checked_mul(WASM_PAGE_BYTES))
      .ok_or_else(|| Error::host("Asyncify's buffer is past 4 GiB"))?;
    store.data_mut().wasi.checkpoint.buffer = Some(Buffer {
      start,
      end: start + BUFFER_PAGES * WASM_PAGE_BYTES,
    });
    Ok(instance)
  }
}

/// How a command's run ended: it exited, or it unwound out of `_start`.
enum Ran {
  Exited(Result<i32, Error>),
  Unwound(Box<Unwound>),
}

/// Runs `instance`'s `_start`: from the top, or rewinding into the import
/// it unwound in, if it did.
async fn run(
  program: Arc<Program>,
  mut store: Store<Process>,
  instance: Instance,
) -> Ran {
  let started = rewind(&mut store, &instance).await;
  let result = match started {
    Ok(()) => match instance.get_typed_func::<(), ()>(&mut store, "_start") {
      Ok(start) => start.call_async(&mut store, ()).await,
      Err(error) => Err(error),
    },
    Err(error) => Err(error),
  };
  if store.data().wasi.checkpoint.phase == Phase::Unwinding {
    let stopped = match result {
      Ok(()) => {
        match instance.get_typed_func::<(), ()>(&mut store, "asyncify_stop_unwind") {
          Ok(stop) => crate::control(&mut store, &stop, ()).await,
          Err(error) => Err(error),
        }
      }
      Err(error) => Err(error),
    };
    if let Err(error) = stopped {
      return Ran::Exited(Err(not_unwound(&store, &error)));
    }
    let checkpoint = &mut store.data_mut().wasi.checkpoint;
    checkpoint.phase = Phase::Unwound;
    let reserve = std::mem::take(&mut checkpoint.unwind_reserve);
    let fuel = store.get_fuel().map(|fuel| fuel.saturating_add(reserve));
    if let Err(error) = fuel.and_then(|fuel| store.set_fuel(fuel)) {
      return Ran::Exited(Err(Error::host(error)));
    }
    let gate = store.data().gate.clone().unwrap_or_default();
    return match Unwound::new(program, store, instance, gate) {
      Ok(unwound) => Ran::Unwound(Box::new(unwound)),
      Err(error) => Ran::Exited(Err(error)),
    };
  }
  Ran::Exited(exit(result))
}

/// The error for a command that failed between the import starting
/// Asyncify's unwind and the unwind's end. Its own fuel running out is that
/// error as ever; anything else, the unwind's fuel running out among them,
/// means the module's Asyncify controls don't unwind.
fn not_unwound(store: &Store<Process>, error: &wasmtime::Error) -> Error {
  let out_of_fuel = matches!(error.downcast_ref::<Trap>(), Some(Trap::OutOfFuel));
  if out_of_fuel && store.data().wasi.checkpoint.unwind_reserve == 0 {
    return Error::out_of_fuel();
  }
  let why = if out_of_fuel {
    format!("it was still running after {UNWIND_FUEL} fuel")
  } else {
    format!("{error:#}")
  };
  Error::host(format!(
    "the command didn't unwind out of _start: {why}; its Asyncify exports may \
     not be Binaryen's (run it through scripts/asyncify.sh)"
  ))
}

/// Starts Asyncify's rewind if the command was unwound, so `_start` goes
/// back into the import it left.
async fn rewind(store: &mut Store<Process>, instance: &Instance) -> wasmtime::Result<()> {
  let checkpoint = &mut store.data_mut().wasi.checkpoint;
  if checkpoint.phase != Phase::Unwound {
    return Ok(());
  }
  let Some(buffer) = checkpoint.buffer else {
    return Err(wasmtime::Error::msg(
      "the unwound command has no Asyncify buffer",
    ));
  };
  checkpoint.phase = Phase::Rewinding;
  let start = instance.get_typed_func::<i32, ()>(&mut *store, "asyncify_start_rewind")?;
  crate::control(&mut *store, &start, buffer.start.cast_signed()).await
}

/// The exports a module needs before a process blocked in an import can be
/// checkpointed: Asyncify's unwind and rewind controls (scripts/asyncify.sh adds
/// them), and the shadow stack pointer, which Asyncify does not save.
const ASYNCIFY_EXPORTS: [&str; 4] = [
  "asyncify_start_unwind",
  "asyncify_stop_unwind",
  "asyncify_start_rewind",
  "asyncify_stop_rewind",
];

/// The export libpocket adds (`libpocket/src/abi.c`). Without libpocket a
/// guest's wasi-libc resolves relative paths against its own cwd, `/`, rather
/// than the process's, and nothing would fail loudly.
const LIBPOCKET_EXPORT: &str = "__pocket_v1";

/// Checks what [`Program::new`] requires of a module's exports, and that it
/// has no start function, from the sections before its code. Reading those
/// costs next to nothing next to compiling the module, so a module that
/// would be refused is refused before any of its code is compiled.
fn ready_to_run(wasm: &[u8]) -> Result<(), Error> {
  use wasmparser::{ExternalKind, Payload, TypeRef};

  let mut globals = Vec::new();
  let mut exports = Vec::new();
  for payload in wasmparser::Parser::new(0).parse_all(wasm) {
    match payload.map_err(Error::host)? {
      Payload::ImportSection(imports) => {
        for import in imports.into_imports() {
          if let TypeRef::Global(global) = import.map_err(Error::host)?.ty {
            globals.push(global);
          }
        }
      }
      Payload::GlobalSection(section) => {
        for global in section {
          globals.push(global.map_err(Error::host)?.ty);
        }
      }
      Payload::ExportSection(section) => {
        for export in section {
          let export = export.map_err(Error::host)?;
          exports.push((export.name.to_owned(), export.kind, export.index));
        }
      }
      Payload::StartSection { .. } => {
        // Instantiating runs a start function, and a restore instantiates on
        // the caller's thread, so one that loops or sleeps would hold that
        // thread for good, and any calls it makes would repeat on every
        // restore. wasi-libc commands start from `_start` instead, which runs
        // as part of the command.
        return Err(Error::host(
          "the module has a start function, which a command may not have; \
           start from _start instead",
        ));
      }
      // Sections after the code section can't add an export or a start
      // function.
      Payload::CodeSectionStart { .. } => break,
      _ => {}
    }
  }
  let export = |name: &str| {
    exports
      .iter()
      .find(|(export, ..)| export == name)
      .map(|(_, kind, index)| (*kind, *index))
  };
  for name in ASYNCIFY_EXPORTS {
    if !matches!(export(name), Some((ExternalKind::Func, _))) {
      return Err(Error::host(format!(
        "the module does not export {name}; run it through scripts/asyncify.sh"
      )));
    }
  }
  let Some((ExternalKind::Global, index)) = export("__stack_pointer") else {
    return Err(Error::host(
      "the module does not export __stack_pointer; link it with --export=__stack_pointer",
    ));
  };
  let stack_pointer = usize::try_from(index)
    .ok()
    .and_then(|index| globals.get(index));
  if !stack_pointer.is_some_and(|global| {
    global.content_type == wasmparser::ValType::I32 && global.mutable
  }) {
    return Err(Error::host(
      "the module's __stack_pointer export is not a mutable i32 global",
    ));
  }
  if !matches!(export(LIBPOCKET_EXPORT), Some((ExternalKind::Func, _))) {
    return Err(Error::host(format!(
      "the module does not export {LIBPOCKET_EXPORT}; link it with \
       crates/pocket-wasi/libpocket/libpocket.a (see include/pocket.h)"
    )));
  }
  Ok(())
}

fn exit(result: wasmtime::Result<()>) -> Result<i32, Error> {
  match result {
    Ok(()) => Ok(0),
    Err(error) => match error.downcast_ref::<Exited>() {
      Some(Exited(code)) => Ok(*code),
      None if matches!(error.downcast_ref::<Trap>(), Some(Trap::OutOfFuel)) => {
        Err(Error::out_of_fuel())
      }
      None => Err(Error::host(error)),
    },
  }
}

/// One run of a [`Program`], started by [`Program::command`] or
/// [rewound](Unwound::rewind) from an [`Unwound`] one: its `_start`, in
/// progress.
///
/// Each [`resume_with`](Self::resume_with) runs it for one slice, and the
/// result says whether it's suspended, blocked in an import or done. A
/// command blocked in an import can [unwind](Self::unwind).
pub struct Command {
  sliced: Sliced<Ran>,
  /// The size of its linear memory, which its store's limiter keeps.
  memory: Arc<AtomicU64>,
}

impl fmt::Debug for Command {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Command")
      .field("blocked", &self.is_blocked())
      .finish_non_exhaustive()
  }
}

/// How a slice of a [`Command`] ended.
#[derive(Debug)]
pub enum CommandSlice {
  /// It used its slice's fuel, and is ready to go on at once.
  Suspended(Command),
  /// It's blocked in an import, waiting for a reply or a timer
  /// ([`deadline`](Command::deadline)). The waker it was resumed with
  /// fires when there's something to do.
  Blocked(Command),
  /// It ended: its exit status, or the error that stopped it.
  Exited(Result<i32, Error>),
}

/// What [`Command::unwind`] made of a command.
#[derive(Debug)]
pub enum Unwind {
  /// Out of `_start`, ready to be saved, and to be rewound.
  Unwound(Box<Unwound>),
  /// It couldn't unwind now, and carries on as it was.
  Refused(Command, Error),
  /// It ended while unwinding: Asyncify's buffer was too small, say.
  Exited(Result<i32, Error>),
}

impl Command {
  /// Runs the command for one slice, until it uses up its fuel, blocks or
  /// ends. `waker` is woken when a blocked import's wait is over.
  pub fn resume_with(self, waker: &Waker) -> CommandSlice {
    let Self { sliced, memory } = self;
    match sliced.resume_with(waker) {
      Slice::Done(Ran::Exited(result)) => CommandSlice::Exited(result),
      Slice::Done(Ran::Unwound(_)) => CommandSlice::Exited(Err(Error::host(
        "the command unwound when nothing asked it to",
      ))),
      Slice::Blocked(sliced) => CommandSlice::Blocked(Self { sliced, memory }),
      Slice::Suspended(sliced) => CommandSlice::Suspended(Self { sliced, memory }),
    }
  }

  /// Whether the command is blocked in an import's wait now.
  pub fn is_blocked(&self) -> bool {
    self.sliced.is_blocked()
  }

  /// When the wait the command is blocked in ends on its own, such as a
  /// sleep, if it's blocked in one with a deadline.
  pub fn deadline(&self) -> Option<Instant> {
    self.sliced.deadline()
  }

  /// The bytes of the command's linear memory, as of its last growth.
  pub fn memory_size(&self) -> u64 {
    self.memory.load(Ordering::Relaxed)
  }

  /// Why the command can't [unwind](Self::unwind) now, or `None` if it can:
  /// it must be blocked in an import, in a call that moved nothing while it
  /// waited (a pipe or terminal read or write, a sleep or a poll), so
  /// dropping the call and issuing it again on a rewind is the same as
  /// carrying on waiting.
  pub fn refusal(&self) -> Option<String> {
    self.sliced.gate().refusal()
  }

  /// Unwinds a command blocked in an import out of `_start` with Asyncify:
  /// the import drops its call and starts the unwind, and every frame on
  /// the stack saves its locals into Asyncify's buffer and returns. The
  /// result can be imaged, and rewound into the same import, which issues
  /// the call again. A command that can't unwind now (see
  /// [`refusal`](Self::refusal)) comes back as it was.
  pub fn unwind(mut self) -> Unwind {
    if let Some(refusal) = self.refusal() {
      return Unwind::Refused(self, Error::host(refusal));
    }
    self.sliced.gate().unwind();
    loop {
      match self.sliced.poll() {
        Poll::Ready(Ran::Unwound(unwound)) => return Unwind::Unwound(unwound),
        Poll::Ready(Ran::Exited(result)) => return Unwind::Exited(result),
        // The import couldn't unwind, failed its call, and the command went
        // on to block again.
        Poll::Pending if !self.sliced.gate().unwinding() => {
          return Unwind::Refused(
            self,
            Error::host("the command's import couldn't unwind"),
          );
        }
        // Out of fuel for the slice partway down the stack. The unwind
        // runs on at most UNWIND_FUEL, so this ends.
        Poll::Pending => {}
      }
    }
  }
}

/// A command stopped outside `_start`: unwound out of it by
/// [`Command::unwind`], or not started yet ([`Program::unwound`]). It can
/// be saved as an image ([`encode`](Self::encode)), filled from one
/// ([`restore`](Self::restore)), and [rewound](Self::rewind) to carry on.
pub struct Unwound {
  program: Arc<Program>,
  store: Store<Process>,
  instance: Instance,
  memory: Memory,
  gate: Arc<Gate>,
}

impl fmt::Debug for Unwound {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Unwound")
      .field("phase", &self.store.data().wasi.checkpoint.phase)
      .finish_non_exhaustive()
  }
}

/// A mutable global's value in an image.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
enum Value {
  I32(i32),
  I64(i64),
  /// The bits of an `f32` or `f64`, which keep NaNs as they were.
  F32(u32),
  F64(u64),
}

impl Value {
  fn of(name: &str, value: &Val) -> Result<Self, Error> {
    Ok(match value {
      Val::I32(value) => Self::I32(*value),
      Val::I64(value) => Self::I64(*value),
      Val::F32(bits) => Self::F32(*bits),
      Val::F64(bits) => Self::F64(*bits),
      _ => {
        return Err(Error::host(format!(
          "global {name} holds a reference or a vector, which a command's image \
           can't keep"
        )));
      }
    })
  }

  fn val(self) -> Val {
    match self {
      Self::I32(value) => Val::I32(value),
      Self::I64(value) => Val::I64(value),
      Self::F32(bits) => Val::F32(bits),
      Self::F64(bits) => Val::F64(bits),
    }
  }
}

/// Everything in a command's image but its module and memory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct State {
  /// Where Asyncify's buffer is in linear memory. The saved stack is in it.
  buffer: Buffer,
  /// Every exported mutable global, by name: `__stack_pointer` among them,
  /// which Asyncify doesn't save.
  globals: Vec<(String, Value)>,
  wasi: WasiState,
  /// The fuel the command had used when it was unwound, which a restore
  /// takes off the program's limit, so a command swapped out and back in
  /// doesn't start over with its whole allowance. An image from before this
  /// field was kept has none, and its command starts over as it used to.
  #[serde(default)]
  fuel_used: u64,
}

const IMAGE_MAGIC: &[u8; 6] = b"PKWASI";
const IMAGE_VERSION: u16 = 1;

/// A command's image, decoded: see [`Unwound::encode`] for the format.
#[derive(Debug, Clone, PartialEq)]
pub struct CommandImage {
  state: State,
  wasm: Vec<u8>,
  memory: Vec<u8>,
}

/// Whether `bytes` start like a command's image.
pub fn is_command_image(bytes: &[u8]) -> bool {
  bytes.starts_with(IMAGE_MAGIC)
}

struct Reader<'a> {
  bytes: &'a [u8],
  cursor: usize,
}

impl<'a> Reader<'a> {
  fn take(&mut self, len: usize) -> Result<&'a [u8], Error> {
    let end = self
      .cursor
      .checked_add(len)
      .filter(|end| *end <= self.bytes.len())
      .ok_or_else(|| Error::host("the command's image is truncated"))?;
    let taken = &self.bytes[self.cursor..end];
    self.cursor = end;
    Ok(taken)
  }

  fn array<const N: usize>(&mut self) -> Result<[u8; N], Error> {
    let mut array = [0; N];
    array.copy_from_slice(self.take(N)?);
    Ok(array)
  }

  fn section(&mut self) -> Result<&'a [u8], Error> {
    let len = usize::try_from(u64::from_le_bytes(self.array()?)).map_err(|_| {
      Error::host("the command's image exceeds this host's address space")
    })?;
    self.take(len)
  }
}

impl CommandImage {
  /// Reads an image that [`Unwound::encode`] made, which [`is_command_image`]
  /// recognizes. It fails if the bytes are truncated, aren't an image, are of
  /// another version, or have a state that doesn't parse.
  pub fn decode(bytes: &[u8]) -> Result<Self, Error> {
    let mut reader = Reader { bytes, cursor: 0 };
    if reader.take(IMAGE_MAGIC.len()).ok() != Some(IMAGE_MAGIC.as_slice()) {
      return Err(Error::host("these bytes are not a command's image"));
    }
    let version = u16::from_le_bytes(reader.array()?);
    if version != IMAGE_VERSION {
      return Err(Error::host(format!(
        "the command's image is version {version}, but this build reads version \
         {IMAGE_VERSION}"
      )));
    }
    let state = serde_json::from_slice(reader.section()?).map_err(|error| {
      Error::host(format!("the command's image has a bad state: {error}"))
    })?;
    let wasm = reader.section()?.to_vec();
    let memory = reader.section()?.to_vec();
    if reader.cursor != bytes.len() {
      return Err(Error::host("the command's image has bytes past its memory"));
    }
    Ok(Self {
      state,
      wasm,
      memory,
    })
  }

  /// The module the command runs, which a restore compiles.
  pub fn wasm(&self) -> &[u8] {
    &self.wasm
  }

  /// The command's linear memory, with Asyncify's buffer and the saved
  /// stack in it.
  pub fn memory(&self) -> &[u8] {
    &self.memory
  }

  /// When the sleep the command was unwound in ends, on the realtime clock.
  pub fn wake_at(&self) -> Option<Timestamp> {
    self.state.wasi.wake_at
  }

  /// The fuel the command had used when it was unwound.
  pub fn fuel_used(&self) -> u64 {
    self.state.fuel_used
  }
}

fn section(bytes: &mut Vec<u8>, data: &[u8]) {
  bytes.extend_from_slice(&(data.len() as u64).to_le_bytes());
  bytes.extend_from_slice(data);
}

impl Unwound {
  fn new(
    program: Arc<Program>,
    mut store: Store<Process>,
    instance: Instance,
    gate: Arc<Gate>,
  ) -> Result<Self, Error> {
    let memory = instance
      .get_memory(&mut store, "memory")
      .ok_or_else(|| Error::host("the module does not export its memory"))?;
    Ok(Self {
      program,
      store,
      instance,
      memory,
      gate,
    })
  }

  /// The program the command is an instance of.
  pub fn program(&self) -> &Arc<Program> {
    &self.program
  }

  /// Whether the command was unwound out of an import, rather than never
  /// started.
  pub fn is_unwound(&self) -> bool {
    self.store.data().wasi.checkpoint.phase == Phase::Unwound
  }

  /// When the sleep the command was unwound in ends, on the realtime clock:
  /// whoever swaps it out should swap it back in by then.
  pub fn wake_at(&self) -> Option<Timestamp> {
    self.store.data().wasi.checkpoint.wake_at
  }

  /// The bytes of the command's linear memory, which an image holds whole.
  pub fn memory_size(&self) -> usize {
    self.memory.data_size(&self.store)
  }

  /// The command's image: its module, linear memory (Asyncify's buffer
  /// with the saved stack in it), mutable globals, and its WASI layer's
  /// state. Laid out as:
  ///
  /// ```text
  /// "PKWASI" | version: u16 = 1
  /// | state length: u64 | state: JSON
  /// | wasm length: u64 | the module
  /// | memory length: u64 | linear memory
  /// ```
  ///
  /// The state holds the buffer's place, the globals by name, the fuel the
  /// command has used, and the WASI layer's descriptor bookkeeping and the
  /// unwound import's journal.
  /// Integers are little-endian.
  pub fn encode(&mut self) -> Result<Vec<u8>, Error> {
    let state = State {
      buffer: self.buffer()?,
      globals: self.globals()?,
      wasi: self.store.data().wasi.state(),
      fuel_used: self.fuel_used()?,
    };
    let state = serde_json::to_vec(&state).expect("plain data encodes as JSON");
    let memory = self.memory.data(&self.store);
    let mut bytes = Vec::with_capacity(
      8 + 3 * 8 + state.len() + self.program.wasm.len() + memory.len(),
    );
    bytes.extend_from_slice(IMAGE_MAGIC);
    bytes.extend_from_slice(&IMAGE_VERSION.to_le_bytes());
    section(&mut bytes, &state);
    section(&mut bytes, &self.program.wasm);
    section(&mut bytes, memory);
    Ok(bytes)
  }

  /// The fuel the command has used over its whole run, across any swaps
  /// out and back in.
  pub fn fuel_used(&self) -> Result<u64, Error> {
    let left = self.store.get_fuel().map_err(Error::host)?;
    Ok(self.program.fuel.unwrap_or(u64::MAX).saturating_sub(left))
  }

  fn buffer(&self) -> Result<Buffer, Error> {
    let checkpoint = &self.store.data().wasi.checkpoint;
    match (checkpoint.phase, checkpoint.buffer) {
      (Phase::Unwound, Some(buffer)) => Ok(buffer),
      _ => Err(Error::host(
        "only a command unwound out of an import can be imaged",
      )),
    }
  }

  fn globals(&mut self) -> Result<Vec<(String, Value)>, Error> {
    let names: Vec<String> = self
      .program
      .module
      .exports()
      .filter(|export| {
        matches!(export.ty(), ExternType::Global(global) if global.mutability() == Mutability::Var)
      })
      .map(|export| export.name().to_owned())
      .collect();
    names
      .into_iter()
      .map(|name| {
        let global = self
          .instance
          .get_global(&mut self.store, &name)
          .ok_or_else(|| Error::host(format!("the instance has no global {name}")))?;
        let value = Value::of(&name, &global.get(&mut self.store))?;
        Ok((name, value))
      })
      .collect()
  }

  /// Puts back the command `image` saved, into a command of the same
  /// program that hasn't started ([`Program::unwound`]). Its kernel must
  /// already hold the descriptors the image's process had, as
  /// `Sandbox::swap_in` and `Sandbox::restore_process` put back. The fuel
  /// the command had used counts against the program's limit, so what it
  /// has left is what it had when it was unwound.
  pub fn restore(&mut self, image: &CommandImage) -> Result<(), Error> {
    if self.is_unwound() {
      return Err(Error::host("the command already holds an image"));
    }
    if *image.wasm != *self.program.wasm {
      return Err(Error::host(
        "the image is of a different module than the program's",
      ));
    }
    let present = self.memory.data_size(&self.store);
    if image.memory.len() < present {
      return Err(Error::host(format!(
        "the image has {} bytes of memory, fewer than the {present} the module starts with",
        image.memory.len()
      )));
    }
    let missing = image.memory.len() - present;
    if missing > 0 {
      let pages = u64::try_from(missing.div_ceil(WASM_PAGE_BYTES as usize))
        .map_err(|_| Error::host("the image exceeds the address space"))?;
      self
        .memory
        .grow(&mut self.store, pages)
        .map_err(Error::host)?;
    }
    if self.memory.data_size(&self.store) != image.memory.len() {
      return Err(Error::host(
        "the image's memory isn't a whole number of pages",
      ));
    }
    self
      .memory
      .write(&mut self.store, 0, &image.memory)
      .map_err(Error::host)?;
    for (name, value) in &image.state.globals {
      let global = self
        .instance
        .get_global(&mut self.store, name)
        .ok_or_else(|| Error::host(format!("the module has no global {name}")))?;
      global
        .set(&mut self.store, value.val())
        .map_err(Error::host)?;
    }
    let left = self
      .program
      .fuel
      .unwrap_or(u64::MAX)
      .saturating_sub(image.state.fuel_used);
    self.store.set_fuel(left).map_err(Error::host)?;
    let wasi = &mut self.store.data_mut().wasi;
    wasi.restore(image.state.wasi.clone());
    wasi.checkpoint.buffer = Some(image.state.buffer);
    Ok(())
  }

  /// Carries on: rewinds into the import the command was unwound in, which
  /// issues its call again, or starts it if it never ran.
  pub fn rewind(self) -> Command {
    let Self {
      program,
      store,
      instance,
      gate,
      ..
    } = self;
    gate.rewind();
    let memory = Arc::clone(&store.data().limits.memory);
    Command {
      sliced: Sliced::new(run(program, store, instance), gate),
      memory,
    }
  }
}
