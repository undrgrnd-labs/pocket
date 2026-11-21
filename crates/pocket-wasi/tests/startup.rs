//! What a process sees when the kernel fails the requests it makes at startup.

use pocket_abi::preview1::IO;
use pocket_abi::testing::Queue;
use pocket_abi::{CallId, Errno, Kernel, Reply, Request, SysError, SysResult};
use pocket_wasi::{Program, Wasi, WasiView, add_to_linker};
use walrus::{FunctionBuilder, ValType};
use wasmtime::{Engine, Linker, Module, Store};

const FIXTURE: &[u8] = include_bytes!("../../pocket-fixture/fixture.wasm");

/// A kernel with no files that fails the request named `name` with `errno`.
struct Failing {
  inner: Queue,
  name: &'static str,
  errno: Errno,
}

impl Failing {
  fn new(name: &'static str, errno: Errno) -> Self {
    Self {
      inner: Queue::new(),
      name,
      errno,
    }
  }
}

impl Kernel for Failing {
  fn submit(&mut self, _call: CallId, request: Request) -> Option<SysResult<Reply>> {
    Some(self.block(request))
  }

  fn block(&mut self, request: Request) -> SysResult<Reply> {
    if request.name() == self.name {
      return Err(SysError::new(self.errno, "refused"));
    }
    self.inner.block(request)
  }
}

struct Process {
  wasi: Wasi,
  kernel: Box<dyn Kernel + Send>,
}

impl WasiView for Process {
  fn wasi(&mut self) -> (&mut Wasi, &mut (dyn Kernel + Send)) {
    (&mut self.wasi, &mut *self.kernel)
  }
}

/// What `export` returns when it calls the import of the same name, which
/// asks for the sizes of the arguments or the environment.
fn sizes_errno(kernel: Failing, export: &str) -> i32 {
  // A module that imports both calls and exports a function for each.
  let mut wasm = walrus::Module::default();
  let sizes = wasm
    .types
    .add(&[ValType::I32, ValType::I32], &[ValType::I32]);
  let (args, _) = wasm.add_import_func("wasi_snapshot_preview1", "args_sizes_get", sizes);
  let (environ, _) =
    wasm.add_import_func("wasi_snapshot_preview1", "environ_sizes_get", sizes);
  let memory = wasm.memories.add_local(false, false, 1, None, None);
  wasm.exports.add("memory", memory);
  for (name, import) in [("args_sizes_get", args), ("environ_sizes_get", environ)] {
    let mut function = FunctionBuilder::new(&mut wasm.types, &[], &[ValType::I32]);
    function.func_body().i32_const(0).i32_const(4).call(import);
    let function = function.finish(Vec::new(), &mut wasm.funcs);
    wasm.exports.add(name, function);
  }
  let engine = Engine::default();
  let module = Module::new(&engine, wasm.emit_wasm()).expect("module");
  let mut linker: Linker<Process> = Linker::new(&engine);
  add_to_linker(&mut linker).expect("wasi");
  let mut store = Store::new(
    &engine,
    Process {
      wasi: Wasi::detached(),
      kernel: Box::new(kernel),
    },
  );
  let instance = linker.instantiate(&mut store, &module).expect("instance");
  instance
    .get_typed_func::<(), i32>(&mut store, export)
    .expect("export")
    .call(&mut store, ())
    .expect("call")
}

#[test]
fn a_preopen_that_fails_to_open_fails_the_start_with_its_errno() {
  let error = Wasi::new(&mut Failing::new("open", Errno::Eacces)).expect_err("refused");
  assert_eq!(error.errno, Errno::Eacces);

  let error = Program::new(FIXTURE)
    .expect("fixture")
    .run(Box::new(Failing::new("open", Errno::Eio)))
    .expect_err("the program shouldn't start");
  assert!(error.message.contains(Errno::Eio.name()), "{error:?}");
}

#[test]
fn a_kernel_that_cant_open_files_just_has_no_preopen() {
  let wasi = Wasi::new(&mut Failing::new("open", Errno::Enosys)).expect("no preopen");
  assert_eq!(wasi.preopen(), None);
}

#[test]
fn arguments_and_environment_pass_a_kernel_error_on_but_read_enosys_as_empty() {
  for name in ["args", "environ"] {
    let export = format!("{name}_sizes_get");
    assert_eq!(
      sizes_errno(Failing::new(name, Errno::Eio), &export),
      i32::from(IO)
    );
    assert_eq!(sizes_errno(Failing::new(name, Errno::Enosys), &export), 0);
  }
}
