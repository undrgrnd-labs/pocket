//! Package libraries, instantiated in the engine's store on a process's
//! first `invoke`. Sharing the store means fuel, interrupts and the memory
//! limit apply to them, and their `block` calls run as the invoking process.
//!
//! A library is third-party code, compiled here with Cranelift, so nothing it
//! does may panic the host or reach past its limits. It is checked against
//! `pocket_abi::engine::library` before it is compiled, has no start
//! function, so instantiating it runs none of its code, and everything that
//! goes wrong after that is an errno for the engine or a trap that ends the
//! program.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};

use pocket_abi::engine::{self, Invocation, Invoked, library};
use pocket_abi::{
  Blocked, Errno, Error, Library, Reply, Request, SysError, SysResult, lock,
};
use wasmtime::{
  Caller, Engine, Instance, Linker, Memory, Module, ResourceLimiter, Trap, TypedFunc,
};

use crate::HostState;

#[derive(Clone)]
pub(crate) struct Linked {
  memory: Memory,
  alloc: TypedFunc<u32, u32>,
  dealloc: TypedFunc<(u32, u32), ()>,
  invoke: TypedFunc<(u32, u32), u64>,
}

/// A library compiled, or refused, once for every runner that shares an
/// engine.
type Compiled = Arc<OnceLock<Result<Module, SysError>>>;
/// An engine's stack size, which selects the engine, and a library digest.
type Key = (usize, [u8; 32]);

/// Compiled libraries, keyed by engine stack size and library digest. Each
/// entry is its own cell, so compiling one library holds up only the callers
/// that want the same one, and a library that fails stays failed.
static COMPILED: OnceLock<Mutex<HashMap<Key, Compiled>>> = OnceLock::new();

fn compiled(
  engine: &Engine,
  stack: usize,
  library: &Library,
  dir: Option<&Path>,
) -> Result<Module, SysError> {
  let cell = {
    let mut cache = lock(COMPILED.get_or_init(Mutex::default));
    Arc::clone(cache.entry((stack, *library.digest())).or_default())
  };
  cell.get_or_init(|| compile(engine, library, dir)).clone()
}

fn compile(
  engine: &Engine,
  library: &Library,
  dir: Option<&Path>,
) -> Result<Module, SysError> {
  library::check(library.wasm()).map_err(|error| {
    SysError::new(Errno::Enoexec, format!("not a pocket library: {error}"))
  })?;
  let build = || Module::new(engine, library.wasm());
  match dir {
    Some(dir) => crate::cache::compiled(dir, engine, library.digest(), build),
    None => build(),
  }
  .map_err(|error| {
    SysError::new(
      Errno::Enoexec,
      format!("the library doesn't compile: {error:#}"),
    )
  })
}

fn linker(engine: &Engine, sliced: bool) -> wasmtime::Result<Linker<HostState>> {
  let mut linker = Linker::new(engine);
  if sliced {
    linker.func_wrap_async(engine::MODULE, engine::BLOCK, crate::serve_block_async)?;
    linker.func_wrap_async(engine::MODULE, library::READ_INTO, serve_read_into_async)?;
  } else {
    linker.func_wrap(engine::MODULE, engine::BLOCK, crate::serve_block)?;
    linker.func_wrap(engine::MODULE, library::READ_INTO, serve_read_into)?;
  }
  linker.func_wrap(
    engine::MODULE,
    engine::INTERRUPTED,
    crate::serve_interrupted,
  )?;
  Ok(linker)
}

fn read_destination(
  caller: &mut Caller<'_, HostState>,
  ptr: u32,
  len: u32,
) -> SysResult<Memory> {
  let memory =
    crate::guest_memory(caller).map_err(|error| SysError::invalid(error.to_string()))?;
  engine::region(memory.data(&*caller), ptr, len)
    .ok_or_else(|| SysError::invalid("read destination is outside library memory"))?;
  Ok(memory)
}

fn copy_read(
  caller: &mut Caller<'_, HostState>,
  memory: Memory,
  ptr: u32,
  len: u32,
  reply: SysResult<Reply>,
) -> SysResult<u32> {
  let bytes = reply?.bytes()?;
  let count = u32::try_from(bytes.len())
    .ok()
    .filter(|count| *count <= len)
    .ok_or_else(|| SysError::io("read exceeded the destination length"))?;
  memory
    .write(&mut *caller, ptr as usize, &bytes)
    .map_err(|_| SysError::invalid("read destination is outside library memory"))?;
  Ok(count)
}

fn read_count(result: SysResult<u32>) -> i64 {
  result.map_or_else(|error| -i64::from(error.errno.wasi()), i64::from)
}

fn serve_read_into(
  mut caller: Caller<'_, HostState>,
  fd: u32,
  offset: u64,
  ptr: u32,
  len: u32,
) -> i64 {
  let result = read_destination(&mut caller, ptr, len).and_then(|memory| {
    let reply = caller.data_mut().kernel.block(Request::Read {
      fd,
      offset: Some(offset),
      len,
    });
    copy_read(&mut caller, memory, ptr, len, reply)
  });
  read_count(result)
}

fn serve_read_into_async(
  mut caller: Caller<'_, HostState>,
  (fd, offset, ptr, len): (u32, u64, u32, u32),
) -> Box<dyn Future<Output = wasmtime::Result<i64>> + Send + '_> {
  Box::new(async move {
    let memory = match read_destination(&mut caller, ptr, len) {
      Ok(memory) => memory,
      Err(error) => return Ok(read_count(Err(error))),
    };
    let begun = caller.data_mut().kernel.begin(Request::Read {
      fd,
      offset: Some(offset),
      len,
    });
    let reply = match begun {
      Blocked::Ready(result) => result,
      Blocked::Waiting(waiting) => Arc::clone(&caller.data().gate).wait(waiting).await,
    };
    Ok(read_count(copy_read(&mut caller, memory, ptr, len, reply)))
  })
}

fn linked(
  instance: &Instance,
  caller: &mut Caller<'_, HostState>,
) -> wasmtime::Result<Linked> {
  Ok(Linked {
    memory: instance
      .get_memory(&mut *caller, library::MEMORY)
      .ok_or_else(|| wasmtime::Error::msg("the library exports no memory"))?,
    alloc: instance.get_typed_func(&mut *caller, library::ALLOC)?,
    dealloc: instance.get_typed_func(&mut *caller, library::DEALLOC)?,
    invoke: instance.get_typed_func(&mut *caller, library::INVOKE)?,
  })
}

/// Where a process stands with the library it invokes.
enum Found {
  Linked(Linked),
  Instantiate(Module),
  Failed(SysError),
}

fn find(caller: &Caller<'_, HostState>, name: &str) -> Found {
  let state = caller.data();
  match state.libraries.get(name) {
    Some(Ok(linked)) => Found::Linked(linked.clone()),
    Some(Err(error)) => Found::Failed(error.clone()),
    None => match state.kernel.library(name) {
      None => Found::Failed(SysError::not_found(format!("library {name}"))),
      Some(library) => match compiled(
        caller.engine(),
        state.stack,
        &library,
        state.library_cache.as_deref(),
      ) {
        Ok(module) => Found::Instantiate(module),
        Err(error) => Found::Failed(error),
      },
    },
  }
}

/// Records how instantiating library `name` went, so the process doesn't try
/// again: a store keeps whatever a failed instantiation made, so each try
/// would cost memory. A trap is the engine's to report, as in any call.
fn settle(
  caller: &mut Caller<'_, HostState>,
  name: &str,
  instance: wasmtime::Result<Instance>,
) -> wasmtime::Result<Result<Linked, SysError>> {
  let refused = std::mem::take(&mut caller.data_mut().limits.refused);
  let linked = match instance {
    Err(error) if error.downcast_ref::<Trap>().is_some() => return Err(error),
    Err(error) if refused => Err(SysError::new(
      Errno::Enomem,
      format!("the library doesn't fit in the process's memory limit: {error:#}"),
    )),
    Err(error) => Err(SysError::new(
      Errno::Enoexec,
      format!("the library doesn't instantiate: {error:#}"),
    )),
    Ok(instance) => linked(&instance, caller).map_err(|error| {
      SysError::new(
        Errno::Enoexec,
        format!("the library doesn't link: {error:#}"),
      )
    }),
  };
  caller
    .data_mut()
    .libraries
    .insert(name.to_owned(), linked.clone());
  Ok(linked)
}

fn request_len(invocation: &Invocation) -> Result<u32, SysError> {
  u32::try_from(invocation.request.len())
    .map_err(|_| SysError::invalid("the request exceeds a library's address space"))
}

/// Copies the request into the library's memory, at `ptr` from its `alloc`.
fn put_request(
  caller: &mut Caller<'_, HostState>,
  linked: &Linked,
  ptr: u32,
  request: &[u8],
) -> Result<(), SysError> {
  if ptr == 0 && !request.is_empty() {
    return Err(SysError::new(
      Errno::Enomem,
      "the library had no room for the request",
    ));
  }
  linked
    .memory
    .write(&mut *caller, ptr as usize, request)
    .map_err(|_| SysError::io("the library's alloc returned memory outside its memory"))
}

fn reply_of(memory: &[u8], packed: u64) -> Result<Invoked, SysError> {
  let (ptr, len) = engine::unpack(packed);
  engine::region(memory, ptr, len)
    .map(|reply| Invoked {
      reply: reply.to_vec(),
    })
    .ok_or_else(|| SysError::io("the library's reply is outside its memory"))
}

/// Serves the engine's `invoke` on a runner that isn't sliced. `Err` is a
/// trap, which ends the program; `Ok(Err)` is the errno the engine gets.
pub(crate) fn invoke(
  caller: &mut Caller<'_, HostState>,
  invocation: &Invocation,
) -> wasmtime::Result<Result<Invoked, SysError>> {
  let linked = match find(caller, &invocation.library) {
    Found::Linked(linked) => linked,
    Found::Failed(error) => return Ok(Err(error)),
    Found::Instantiate(module) => {
      caller.data_mut().limits.refused = false;
      let instance = linker(caller.engine(), false)?.instantiate(&mut *caller, &module);
      match settle(caller, &invocation.library, instance)? {
        Ok(linked) => linked,
        Err(error) => return Ok(Err(error)),
      }
    }
  };
  let len = match request_len(invocation) {
    Ok(len) => len,
    Err(error) => return Ok(Err(error)),
  };
  let ptr = linked.alloc.call(&mut *caller, len)?;
  if let Err(error) = put_request(caller, &linked, ptr, &invocation.request) {
    return Ok(Err(error));
  }
  let packed = linked.invoke.call(&mut *caller, (ptr, len))?;
  let reply = reply_of(linked.memory.data(&*caller), packed);
  linked.dealloc.call(&mut *caller, engine::unpack(packed))?;
  Ok(reply)
}

/// [`invoke`] for a sliced runner, whose calls into wasm may yield.
pub(crate) async fn invoke_async(
  caller: &mut Caller<'_, HostState>,
  invocation: &Invocation,
) -> wasmtime::Result<Result<Invoked, SysError>> {
  let linked = match find(caller, &invocation.library) {
    Found::Linked(linked) => linked,
    Found::Failed(error) => return Ok(Err(error)),
    Found::Instantiate(module) => {
      caller.data_mut().limits.refused = false;
      let instance = linker(caller.engine(), true)?
        .instantiate_async(&mut *caller, &module)
        .await;
      match settle(caller, &invocation.library, instance)? {
        Ok(linked) => linked,
        Err(error) => return Ok(Err(error)),
      }
    }
  };
  let len = match request_len(invocation) {
    Ok(len) => len,
    Err(error) => return Ok(Err(error)),
  };
  let ptr = linked.alloc.call_async(&mut *caller, len).await?;
  if let Err(error) = put_request(caller, &linked, ptr, &invocation.request) {
    return Ok(Err(error));
  }
  let packed = linked.invoke.call_async(&mut *caller, (ptr, len)).await?;
  let reply = reply_of(linked.memory.data(&*caller), packed);
  linked
    .dealloc
    .call_async(&mut *caller, engine::unpack(packed))
    .await?;
  Ok(reply)
}

/// What one table element is charged against the memory limit: a pointer,
/// as Wasmtime stores a function reference.
const TABLE_ELEMENT_BYTES: usize = size_of::<usize>();

/// What Wasmtime reports, with no growth allowed first, when a memory of
/// 1-byte pages is asked to grow past 4 GiB. Every other failure follows the
/// growth this limiter allowed, and undoes its charge; this one mustn't undo
/// an earlier growth that succeeded. A test pins the message.
const PAST_MEMORY_TYPE: &str = "memory growth exceeds memory type's limits";
/// The same for a table whose new size overflows.
const PAST_TABLE_SIZE: &str = "overflow calculating new table size";

/// Applies one limit to the sum of all the memories and tables in a store:
/// the engine's and its libraries'.
pub(crate) struct Memories {
  limit: usize,
  /// Bytes of linear memory.
  memory: usize,
  /// Table elements, in bytes at [`TABLE_ELEMENT_BYTES`] each.
  tables: usize,
  /// What `memory` was before the growth last allowed, until it's known
  /// whether Wasmtime carried that growth out.
  undo_memory: Option<usize>,
  /// The same for `tables`.
  undo_tables: Option<usize>,
  /// Set when the limit refuses anything, so that a failed instantiation can
  /// tell running out of room from a bad module.
  pub(crate) refused: bool,
}

impl Memories {
  pub(crate) fn new(limit: usize) -> Self {
    Self {
      limit,
      memory: 0,
      tables: 0,
      undo_memory: None,
      undo_tables: None,
      refused: false,
    }
  }

  /// The bytes of linear memory in the store: the engine's and every
  /// library's.
  pub(crate) fn memory(&self) -> usize {
    self.memory
  }

  /// Whether `memory` bytes of memory and `tables` of tables fit.
  fn fits(&mut self, memory: usize, tables: usize) -> bool {
    let fits = memory
      .checked_add(tables)
      .is_some_and(|total| total <= self.limit);
    self.refused |= !fits;
    fits
  }
}

impl ResourceLimiter for Memories {
  fn memory_growing(
    &mut self,
    current: usize,
    desired: usize,
    maximum: Option<usize>,
  ) -> wasmtime::Result<bool> {
    // Wasmtime would allow this and then fail it. Refusing it here means no
    // growth this allows fails afterwards except for want of host memory.
    if maximum.is_some_and(|maximum| desired > maximum) {
      return Ok(false);
    }
    let next = self.memory.saturating_sub(current).saturating_add(desired);
    if !self.fits(next, self.tables) {
      return Ok(false);
    }
    self.undo_memory = Some(self.memory);
    self.memory = next;
    Ok(true)
  }

  fn memory_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
    // A failure with nothing allowed first leaves the last allowed growth,
    // which succeeded, alone.
    let undo = self.undo_memory.take();
    if error.to_string() != PAST_MEMORY_TYPE
      && let Some(memory) = undo
    {
      self.memory = memory;
    }
    Ok(())
  }

  fn table_growing(
    &mut self,
    current: usize,
    desired: usize,
    maximum: Option<usize>,
  ) -> wasmtime::Result<bool> {
    if maximum.is_some_and(|maximum| desired > maximum) {
      return Ok(false);
    }
    let next = self
      .tables
      .saturating_sub(current.saturating_mul(TABLE_ELEMENT_BYTES))
      .saturating_add(desired.saturating_mul(TABLE_ELEMENT_BYTES));
    if !self.fits(self.memory, next) {
      return Ok(false);
    }
    self.undo_tables = Some(self.tables);
    self.tables = next;
    Ok(true)
  }

  fn table_grow_failed(&mut self, error: wasmtime::Error) -> wasmtime::Result<()> {
    let undo = self.undo_tables.take();
    if error.to_string() != PAST_TABLE_SIZE
      && let Some(tables) = undo
    {
      self.tables = tables;
    }
    Ok(())
  }
}

/// Fails, with `ENOSYS`, if the process has library instances, because
/// images don't include library memories yet.
pub(crate) fn imageable(state: &HostState) -> Result<(), Error> {
  if state.libraries.values().any(Result::is_ok) {
    Err(Error::from(SysError::new(
      Errno::Enosys,
      "this process has instantiated a package library, and images can't hold a library's memory yet",
    )))
  } else {
    Ok(())
  }
}

#[cfg(test)]
mod read_tests {
  use std::collections::BTreeMap;
  use std::task::Poll;

  use pocket_abi::{CallId, Kernel, Waiting, block_on};
  use wasm_encoder::{
    CodeSection, EntityType, ExportKind, ExportSection, Function, FunctionSection,
    ImportSection, Instruction, MemorySection, MemoryType, TypeSection, ValType,
  };
  use wasmtime::Store;

  use super::*;

  struct Reads {
    calls: Arc<Mutex<Vec<Request>>>,
    reply: SysResult<Reply>,
    delayed: bool,
  }

  impl Kernel for Reads {
    fn submit(&mut self, _id: CallId, request: Request) -> Option<SysResult<Reply>> {
      Some(self.block(request))
    }

    fn block(&mut self, request: Request) -> SysResult<Reply> {
      lock(&self.calls).push(request);
      self.reply.clone()
    }

    fn begin(&mut self, request: Request) -> Blocked {
      let reply = self.block(request);
      if self.delayed {
        let mut reply = Some(reply);
        let mut pending = true;
        Blocked::Waiting(Waiting::new(std::future::poll_fn(move |context| {
          if std::mem::take(&mut pending) {
            context.waker().wake_by_ref();
            Poll::Pending
          } else {
            Poll::Ready(reply.take().expect("one reply"))
          }
        })))
      } else {
        Blocked::Ready(reply)
      }
    }
  }

  fn module() -> Vec<u8> {
    let mut types = TypeSection::new();
    types.ty().function(
      [ValType::I32, ValType::I64, ValType::I32, ValType::I32],
      [ValType::I64],
    );
    let mut imports = ImportSection::new();
    imports.import(engine::MODULE, library::READ_INTO, EntityType::Function(0));
    let mut functions = FunctionSection::new();
    functions.function(0);
    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
      minimum: 1,
      maximum: Some(2),
      memory64: false,
      shared: false,
      page_size_log2: None,
    });
    let mut exports = ExportSection::new();
    exports.export("memory", ExportKind::Memory, 0);
    exports.export("read", ExportKind::Func, 1);
    let mut body = Function::new([]);
    for index in 0..4 {
      body.instruction(&Instruction::LocalGet(index));
    }
    body.instruction(&Instruction::Call(0));
    body.instruction(&Instruction::End);
    let mut code = CodeSection::new();
    code.function(&body);
    let mut module = wasm_encoder::Module::new();
    module
      .section(&types)
      .section(&imports)
      .section(&functions)
      .section(&memories)
      .section(&exports)
      .section(&code);
    module.finish()
  }

  fn check(
    sliced: bool,
    destination: (u32, u32),
    reply: SysResult<Reply>,
    expected: i64,
    expected_bytes: &[u8],
    called: bool,
  ) {
    let engine = Engine::default();
    let calls = Arc::new(Mutex::new(Vec::new()));
    let mut store = Store::new(
      &engine,
      HostState {
        kernel: Box::new(Reads {
          calls: Arc::clone(&calls),
          reply,
          delayed: sliced,
        }),
        gate: Arc::default(),
        alloc: None,
        interrupt: None,
        limits: Memories::new(2 * 65536),
        stack: pocket_abi::DEFAULT_WASM_STACK_BYTES,
        libraries: BTreeMap::new(),
        library_cache: None,
      },
    );
    let module = Module::new(&engine, module()).expect("module");
    let linker = linker(&engine, sliced).expect("linker");
    let instance = if sliced {
      block_on(linker.instantiate_async(&mut store, &module))
    } else {
      linker.instantiate(&mut store, &module)
    }
    .expect("instance");
    let memory = instance.get_memory(&mut store, "memory").expect("memory");
    memory.data_mut(&mut store).fill(0x7f);
    let read = instance
      .get_typed_func::<(u32, u64, u32, u32), i64>(&mut store, "read")
      .expect("read");
    let (ptr, len) = destination;
    let args = (17, (1_u64 << 40) + 3, ptr, len);
    let count = if sliced {
      block_on(read.call_async(&mut store, args))
    } else {
      read.call(&mut store, args)
    }
    .expect("call");
    assert_eq!(count, expected);
    let mut expected_memory = vec![0x7f; 65536];
    if !expected_bytes.is_empty() {
      let start = ptr as usize;
      expected_memory[start..start + expected_bytes.len()]
        .copy_from_slice(expected_bytes);
    }
    assert_eq!(memory.data(&store), expected_memory);
    let recorded = lock(&calls);
    if called {
      assert_eq!(
        *recorded,
        [Request::Read {
          fd: 17,
          offset: Some(args.1),
          len,
        }]
      );
    } else {
      assert!(recorded.is_empty());
    }
  }

  #[test]
  fn full_short_empty_and_delayed_reads_use_the_callers_destination() {
    for sliced in [false, true] {
      for (ptr, len, bytes) in [
        (1024, 4, &b"abcd"[..]),
        (1024, 4, &b"ab"[..]),
        (1024, 4, &b""[..]),
        (65536, 0, &b""[..]),
        (65532, 4, &b"abcd"[..]),
      ] {
        check(
          sliced,
          (ptr, len),
          Ok(Reply::Bytes(bytes.to_vec())),
          i64::try_from(bytes.len()).expect("small"),
          bytes,
          true,
        );
      }
    }
  }

  #[test]
  fn invalid_destinations_never_reach_the_kernel() {
    for sliced in [false, true] {
      for destination in [(65535, 2), (u32::MAX, 2), (65537, 0)] {
        check(
          sliced,
          destination,
          Ok(Reply::Bytes(b"ab".to_vec())),
          -i64::from(Errno::Einval.wasi()),
          &[],
          false,
        );
      }
    }
  }

  #[test]
  fn kernel_errors_and_invalid_replies_leave_memory_untouched() {
    for sliced in [false, true] {
      for (reply, errno) in [
        (Err(SysError::bad_fd(17)), Errno::Ebadf),
        (Err(SysError::denied("read denied")), Errno::Eacces),
        (Ok(Reply::Bytes(vec![1; 5])), Errno::Eio),
        (Ok(Reply::Unit), Errno::Eio),
      ] {
        check(
          sliced,
          (1024, 4),
          reply,
          -i64::from(errno.wasi()),
          &[],
          true,
        );
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use wasmtime::{MemoryType, Ref, RefType, Store, Table, TableType};

  const PAGE: usize = 65536;

  fn store(limit: usize) -> Store<Memories> {
    let mut store = Store::new(&Engine::default(), Memories::new(limit));
    store.limiter(|memories| memories);
    store
  }

  #[test]
  fn memories_share_one_limit() {
    let mut store = store(3 * PAGE);
    let first = Memory::new(&mut store, MemoryType::new(1, None)).expect("first");
    Memory::new(&mut store, MemoryType::new(1, None)).expect("second");
    first.grow(&mut store, 1).expect("the third page fits");
    assert!(first.grow(&mut store, 1).is_err(), "a fourth doesn't");
    assert!(store.data().refused);
    assert_eq!(store.data().memory(), 3 * PAGE);
  }

  #[test]
  fn a_growth_past_the_memory_type_leaves_the_last_growth_charged() {
    // Only a memory of 1-byte pages fails this way, which libraries can't
    // have, but the limiter must still hold.
    let mut config = wasmtime::Config::new();
    config.wasm_custom_page_sizes(true);
    let engine = Engine::new(&config).expect("engine");
    let mut store = Store::new(&engine, Memories::new(3 * PAGE));
    store.limiter(|memories| memories);
    let bytes = |pages: usize| u64::try_from(pages * PAGE).expect("fits");
    let ty = wasmtime::MemoryTypeBuilder::new()
      .page_size_log2(0)
      .min(bytes(1))
      .build()
      .expect("type");
    let memory = Memory::new(&mut store, ty).expect("memory");
    memory.grow(&mut store, bytes(1)).expect("grow");
    // Past 4 GiB: Wasmtime fails this without asking the limiter, and the
    // page just grown must stay charged.
    assert!(memory.grow(&mut store, u64::from(u32::MAX)).is_err());
    assert_eq!(store.data().memory(), 2 * PAGE);
    memory
      .grow(&mut store, bytes(1))
      .expect("the third page fits");
    assert!(memory.grow(&mut store, 1).is_err(), "a byte more doesn't");
  }

  #[test]
  fn a_growth_past_a_declared_maximum_charges_nothing() {
    let mut store = store(3 * PAGE);
    let memory = Memory::new(&mut store, MemoryType::new(1, Some(1))).expect("memory");
    assert!(memory.grow(&mut store, 1).is_err());
    assert_eq!(store.data().memory(), PAGE);
  }

  #[test]
  fn a_failed_growth_after_it_was_allowed_is_undone() {
    let mut memories = Memories::new(3 * PAGE);
    assert!(memories.memory_growing(0, PAGE, None).expect("growing"));
    assert!(
      memories
        .memory_growing(PAGE, 2 * PAGE, None)
        .expect("growing")
    );
    memories
      .memory_grow_failed(wasmtime::Error::msg("out of host memory"))
      .expect("failed");
    assert_eq!(memories.memory(), PAGE);
    // Only once: a second failure has nothing to undo.
    memories
      .memory_grow_failed(wasmtime::Error::msg("out of host memory"))
      .expect("failed");
    assert_eq!(memories.memory(), PAGE);
  }

  #[test]
  fn tables_count_against_the_limit() {
    let elements = u64::try_from(PAGE / TABLE_ELEMENT_BYTES).expect("fits");
    let mut store = store(2 * PAGE);
    Memory::new(&mut store, MemoryType::new(1, None)).expect("memory");
    let table = Table::new(
      &mut store,
      TableType::new(RefType::FUNCREF, 1, None),
      Ref::Func(None),
    )
    .expect("table");
    assert!(
      table.grow(&mut store, elements, Ref::Func(None)).is_err(),
      "a page of elements on top of a page of memory and one element"
    );
    table
      .grow(&mut store, elements - 1, Ref::Func(None))
      .expect("exactly the limit");
    assert!(Memory::new(&mut store, MemoryType::new(1, None)).is_err());
  }
}
