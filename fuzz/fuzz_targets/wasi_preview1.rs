//! The WASI preview1 imports `pocket-wasi` serves, called with arbitrary
//! arguments and arbitrary memory, as a hostile guest would call them.
//!
//! A small module imports every function the linker offers and exports one
//! `call(index, a0, ..., a9)` that forwards to import `index`, so each call
//! comes from inside the guest, where the imports can see its memory. Imports
//! may fail with any errno, but must never panic or read outside the memory.
//! The kernel is a real sandbox with a few files in it, on virtual time so a
//! `poll_oneoff` that sleeps returns at once.

#![no_main]

use std::sync::OnceLock;

use arbitrary::Arbitrary;
use libfuzzer_sys::fuzz_target;
use pocket_abi::{Kernel, OpenFlags, Request, Timestamp};
use pocket_sandbox::Sandbox;
use pocket_wasi::{Wasi, WasiView, add_to_linker};
use wasm_encoder::{
  CodeSection, EntityType, ExportKind, ExportSection, Function, FunctionSection,
  ImportSection, Instruction, MemorySection, MemoryType, Module as Encoded, TypeSection,
  ValType,
};
use wasmtime::{Config, Engine, Linker, Module, Store, TypedFunc};

/// Arguments per `call`: `path_open` takes nine.
const ARGS: usize = 10;
const PAGES: u64 = 2;
const MAX_CALLS: usize = 64;
const MAX_MEMORY: usize = 8 << 10;

#[derive(Debug, Arbitrary)]
enum Arg {
  /// A file descriptor, a flag or a small count.
  Small(u8),
  /// An address in the guest's memory.
  Pointer(u16),
  Wide(u64),
}

impl Arg {
  fn value(&self) -> i64 {
    match self {
      Arg::Small(value) => i64::from(*value),
      Arg::Pointer(value) => i64::from(*value),
      Arg::Wide(value) => value.cast_signed(),
    }
  }
}

#[derive(Debug, Arbitrary)]
struct Call {
  import: u8,
  args: [Arg; ARGS],
}

#[derive(Debug, Arbitrary)]
struct Input<'a> {
  memory: &'a [u8],
  calls: Vec<Call>,
}

struct Host {
  /// Kept so the sandbox lives as long as the kernel that serves its root.
  _sandbox: Option<Sandbox>,
  wasi: Wasi,
  kernel: Box<dyn Kernel + Send>,
}

impl WasiView for Host {
  fn wasi(&mut self) -> (&mut Wasi, &mut (dyn Kernel + Send)) {
    (&mut self.wasi, &mut *self.kernel)
  }
}

struct Fixture {
  engine: Engine,
  module: Module,
  imports: usize,
}

fn fixture() -> &'static Fixture {
  static FIXTURE: OnceLock<Fixture> = OnceLock::new();
  FIXTURE.get_or_init(|| {
    let engine = Engine::new(&Config::new()).expect("engine");
    let mut linker = Linker::<Host>::new(&engine);
    add_to_linker(&mut linker).expect("imports");
    // The imports in a fixed order, with their signatures.
    let mut store = Store::new(&engine, host());
    let items: Vec<_> = linker
      .iter(&mut store)
      .filter_map(|(module, name, item)| {
        Some((module.to_owned(), name.to_owned(), item.into_func()?))
      })
      .collect();
    let mut imports: Vec<_> = items
      .into_iter()
      .map(|(module, name, func)| (module, name, func.ty(&store)))
      .collect();
    imports.sort_by(|left, right| (&left.0, &left.1).cmp(&(&right.0, &right.1)));
    let count = imports.len();
    let wasm = driver(&imports);
    let module = Module::new(&engine, wasm).expect("the driver module");
    Fixture {
      engine,
      module,
      imports: count,
    }
  })
}

fn value_type(ty: &wasmtime::ValType) -> ValType {
  match ty {
    wasmtime::ValType::I32 => ValType::I32,
    wasmtime::ValType::I64 => ValType::I64,
    other => panic!("an import takes {other}"),
  }
}

/// A module that imports every function and exports `memory` and
/// `call(index, a0, ..., a9) -> errno`.
fn driver(imports: &[(String, String, wasmtime::FuncType)]) -> Vec<u8> {
  let mut types = TypeSection::new();
  let mut section = ImportSection::new();
  for (index, (module, name, ty)) in imports.iter().enumerate() {
    let params: Vec<_> = ty.params().map(|ty| value_type(&ty)).collect();
    assert!(params.len() <= ARGS, "{name} takes {} arguments", params.len());
    let index = u32::try_from(index).expect("index");
    let results: Vec<_> = ty.results().map(|ty| value_type(&ty)).collect();
    types.ty().function(params, results);
    section.import(module, name, EntityType::Function(index));
  }
  let driver = u32::try_from(imports.len()).expect("count");
  let mut params = vec![ValType::I32];
  params.extend([ValType::I64; ARGS]);
  types.ty().function(params, [ValType::I32]);

  let mut body = Function::new([]);
  for (index, (_, _, ty)) in imports.iter().enumerate() {
    let index = i32::try_from(index).expect("index");
    body.instruction(&Instruction::LocalGet(0));
    body.instruction(&Instruction::I32Const(index));
    body.instruction(&Instruction::I32Eq);
    body.instruction(&Instruction::If(wasm_encoder::BlockType::Empty));
    for (position, param) in ty.params().enumerate() {
      body.instruction(&Instruction::LocalGet(1 + u32::try_from(position).expect("position")));
      if matches!(param, wasmtime::ValType::I32) {
        body.instruction(&Instruction::I32WrapI64);
      }
    }
    body.instruction(&Instruction::Call(u32::try_from(index).expect("index")));
    if ty.results().len() == 0 {
      body.instruction(&Instruction::I32Const(0));
    }
    body.instruction(&Instruction::Return);
    body.instruction(&Instruction::End);
  }
  body.instruction(&Instruction::I32Const(-1));
  body.instruction(&Instruction::End);

  let mut functions = FunctionSection::new();
  functions.function(driver);
  let mut memory = MemorySection::new();
  memory.memory(MemoryType {
    minimum: PAGES,
    maximum: Some(PAGES),
    memory64: false,
    shared: false,
    page_size_log2: None,
  });
  let mut exports = ExportSection::new();
  exports.export("memory", ExportKind::Memory, 0);
  exports.export("call", ExportKind::Func, driver);
  let mut code = CodeSection::new();
  code.function(&body);

  let mut module = Encoded::new();
  module
    .section(&types)
    .section(&section)
    .section(&functions)
    .section(&memory)
    .section(&exports)
    .section(&code);
  module.finish()
}

/// A kernel with a few files, a directory and a link to read and change.
fn host() -> Host {
  let sandbox = Sandbox::builder()
    .args(["fuzz", "one", "two"])
    .env("FUZZ", "1")
    .virtual_time(Timestamp::from_nanos(1_700_000_000_000_000_000))
    .build()
    .expect("sandbox");
  let write = |path: &str, data: &[u8]| {
    let _ = sandbox.request(Request::WriteFile {
      path: path.into(),
      data: data.to_vec(),
      flags: OpenFlags {
        write: true,
        create: true,
        truncate: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
      atomic: false,
    });
  };
  write("/a.txt", b"alpha");
  write("/dir/b.txt", b"beta");
  let _ = sandbox.request(Request::Symlink {
    target: "a.txt".to_owned(),
    path: "/link".into(),
  });
  let mut kernel: Box<dyn Kernel + Send> = Box::new(sandbox.root());
  let wasi = Wasi::new(&mut *kernel).expect("wasi");
  Host {
    _sandbox: Some(sandbox),
    wasi,
    kernel,
  }
}

fuzz_target!(|input: Input<'_>| {
  let fixture = fixture();
  let mut store = Store::new(&fixture.engine, host());
  let linker = {
    let mut linker = Linker::new(&fixture.engine);
    add_to_linker(&mut linker).expect("imports");
    linker
  };
  let instance = linker
    .instantiate(&mut store, &fixture.module)
    .expect("instance");
  let memory = instance.get_memory(&mut store, "memory").expect("memory");
  let image = &input.memory[..input.memory.len().min(MAX_MEMORY)];
  memory.write(&mut store, 0, image).expect("memory image");
  let call: TypedFunc<(i32, i64, i64, i64, i64, i64, i64, i64, i64, i64, i64), i32> =
    instance.get_typed_func(&mut store, "call").expect("call");
  for call_input in input.calls.iter().take(MAX_CALLS) {
    let [a0, a1, a2, a3, a4, a5, a6, a7, a8, a9] = &call_input.args;
    let index = i32::from(call_input.import) % i32::try_from(fixture.imports).expect("count");
    let arguments = (
      index,
      a0.value(),
      a1.value(),
      a2.value(),
      a3.value(),
      a4.value(),
      a5.value(),
      a6.value(),
      a7.value(),
      a8.value(),
      a9.value(),
    );
    // A trap is `proc_exit` ending the program, so the sequence ends.
    if call.call(&mut store, arguments).is_err() {
      break;
    }
  }
});
