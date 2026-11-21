//! A process blocked in an import can be checkpointed with Asyncify: the
//! fixture suspends inside its first `fd_read`, unwinds out of `_start`, and
//! its memory and stack pointer move to a fresh instance, which rewinds back
//! into the same read.

use pocket_abi::Kernel;
use pocket_sandbox::Sandbox;
use pocket_wasi::{Exited, Program, Wasi, WasiView, add_to_linker};
use wasmtime::{Caller, Engine, Extern, Linker, Module, Store, Val};

const FIXTURE: &[u8] = include_bytes!("../../pocket-fixture/fixture.wasm");
const INPUT: &[u8] = b"resumed in a fresh instance\n";
const BUFFER_PAGES: u32 = 4;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
  Suspend,
  Rewind,
  Input,
  Eof,
}

struct Process {
  wasi: Wasi,
  kernel: Box<dyn Kernel + Send>,
  phase: Phase,
  buffer: u32,
}

impl WasiView for Process {
  fn wasi(&mut self) -> (&mut Wasi, &mut (dyn Kernel + Send)) {
    (&mut self.wasi, &mut *self.kernel)
  }
}

fn control(caller: &mut Caller<'_, Process>, name: &str, args: &[Val]) {
  let func = caller
    .get_export(name)
    .and_then(Extern::into_func)
    .expect(name);
  func.call(&mut *caller, args, &mut []).expect(name);
}

/// Stdin is the only fd the fixture reads: the first read suspends, the read replayed by
/// the rewind gets the input, and the one after that gets end of file.
fn fd_read(
  mut caller: Caller<'_, Process>,
  fd: u32,
  iovs: u32,
  _iovs_len: u32,
  nread: u32,
) -> i32 {
  assert_eq!(fd, 0);
  let memory = caller
    .get_export("memory")
    .and_then(Extern::into_memory)
    .expect("memory");
  let data: &[u8] = match caller.data().phase {
    Phase::Suspend => {
      caller.data_mut().phase = Phase::Rewind;
      let buffer = caller.data().buffer.cast_signed();
      control(&mut caller, "asyncify_start_unwind", &[Val::I32(buffer)]);
      return 0;
    }
    Phase::Rewind => {
      control(&mut caller, "asyncify_stop_rewind", &[]);
      caller.data_mut().phase = Phase::Input;
      INPUT
    }
    Phase::Input => {
      caller.data_mut().phase = Phase::Eof;
      &[]
    }
    Phase::Eof => &[],
  };
  let mut iov = [0u8; 8];
  memory.read(&caller, iovs as usize, &mut iov).expect("iov");
  let ptr = u32::from_le_bytes(iov[..4].try_into().unwrap()) as usize;
  let len = u32::from_le_bytes(iov[4..].try_into().unwrap()) as usize;
  assert!(
    len >= data.len(),
    "the fixture's read buffer is smaller than the input"
  );
  memory.write(&mut caller, ptr, data).expect("data");
  memory
    .write(
      &mut caller,
      nread as usize,
      &u32::try_from(data.len()).expect("len").to_le_bytes(),
    )
    .expect("nread");
  0
}

fn process(engine: &Engine, phase: Phase, buffer: u32) -> (Store<Process>, Sandbox) {
  let sandbox = Sandbox::builder()
    .args(["fixture", "upper"])
    .build()
    .expect("sandbox");
  let mut kernel: Box<dyn Kernel + Send> = Box::new(sandbox.root());
  let wasi = Wasi::new(&mut *kernel).expect("preopen");
  let process = Process {
    wasi,
    kernel,
    phase,
    buffer,
  };
  (Store::new(engine, process), sandbox)
}

fn exit_code(result: wasmtime::Result<()>) -> i32 {
  match result {
    Ok(()) => 0,
    Err(error) => match error.downcast_ref::<Exited>() {
      Some(Exited(code)) => *code,
      None => panic!("{error:#}"),
    },
  }
}

#[test]
fn a_process_blocked_in_a_read_resumes_in_a_fresh_instance() {
  let engine = Engine::default();
  let module = Module::new(&engine, FIXTURE).expect("fixture");
  let mut linker: Linker<Process> = Linker::new(&engine);
  add_to_linker(&mut linker).expect("wasi");
  linker.allow_shadowing(true);
  linker
    .func_wrap("wasi_snapshot_preview1", "fd_read", fd_read)
    .expect("fd_read");

  // Run until the first read, which unwinds out of _start into a buffer placed
  // in fresh pages past everything the program has allocated.
  let (mut store, first) = process(&engine, Phase::Suspend, 0);
  let instance = linker.instantiate(&mut store, &module).expect("instance");
  let memory = instance.get_memory(&mut store, "memory").expect("memory");
  let buffer = u32::try_from(memory.grow(&mut store, BUFFER_PAGES.into()).expect("grow"))
    .expect("pages")
    * 65536;
  let end = buffer + BUFFER_PAGES * 65536;
  memory
    .write(&mut store, buffer as usize, &(buffer + 8).to_le_bytes())
    .expect("buffer start");
  memory
    .write(&mut store, buffer as usize + 4, &end.to_le_bytes())
    .expect("buffer end");
  store.data_mut().buffer = buffer;
  let start = instance
    .get_typed_func::<(), ()>(&mut store, "_start")
    .expect("_start");
  start.call(&mut store, ()).expect("unwound");
  instance
    .get_typed_func::<(), ()>(&mut store, "asyncify_stop_unwind")
    .expect("stop_unwind")
    .call(&mut store, ())
    .expect("stop_unwind");
  assert_eq!(first.stdout(), b"");

  let mut saved = [0u8; 4];
  memory
    .read(&store, buffer as usize, &mut saved)
    .expect("saved");
  assert!(
    u32::from_le_bytes(saved) > buffer + 8,
    "no frames were saved"
  );

  // The checkpoint: linear memory and the shadow stack pointer.
  let image = memory.data(&store).to_vec();
  let stack_pointer = instance
    .get_global(&mut store, "__stack_pointer")
    .expect("__stack_pointer")
    .get(&mut store);
  drop(store);

  let (mut store, second) = process(&engine, Phase::Rewind, buffer);
  let instance = linker.instantiate(&mut store, &module).expect("instance");
  let memory = instance.get_memory(&mut store, "memory").expect("memory");
  let pages = (image.len() - memory.data_size(&store)) as u64 / 65536;
  memory.grow(&mut store, pages).expect("grow");
  memory.data_mut(&mut store).copy_from_slice(&image);
  instance
    .get_global(&mut store, "__stack_pointer")
    .expect("__stack_pointer")
    .set(&mut store, stack_pointer)
    .expect("set __stack_pointer");
  instance
    .get_typed_func::<i32, ()>(&mut store, "asyncify_start_rewind")
    .expect("start_rewind")
    .call(&mut store, buffer.cast_signed())
    .expect("start_rewind");
  let start = instance
    .get_typed_func::<(), ()>(&mut store, "_start")
    .expect("_start");

  assert_eq!(exit_code(start.call(&mut store, ())), 0);
  assert_eq!(
    String::from_utf8(second.stdout()).expect("utf-8"),
    "RESUMED IN A FRESH INSTANCE\n"
  );
}

#[test]
fn modules_without_asyncify_are_refused() {
  let empty = b"\0asm\x01\0\0\0";
  let error = Program::new(empty).expect_err("refused");
  assert!(error.message.contains("asyncify_start_unwind"), "{error:?}");
}

#[test]
fn modules_without_libpocket_are_refused() {
  assert!(Program::new(FIXTURE).is_ok());
  let mut module = walrus::Module::from_buffer(FIXTURE).expect("parse the fixture");
  let marker = module
    .exports
    .iter()
    .find(|export| export.name == "__pocket_v1")
    .map(walrus::Export::id)
    .expect("the fixture links libpocket");
  module.exports.delete(marker);
  let error = Program::new(&module.emit_wasm()).expect_err("refused");
  assert!(error.message.contains("libpocket"), "{error:?}");
}
