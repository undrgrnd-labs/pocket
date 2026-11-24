//! Package libraries built by hand, given to a sandbox directly rather than
//! through a package, so that the runner's own checks are what refuse the
//! bad ones. Every refusal must be an errno the program sees, never a panic
//! or a trap.

use pocket_abi::{Errno, Exit, Library, Limits, Runner, Transition};
use pocket_sandbox::{Run, Sandbox};
use pocket_wasmtime::{WasmRunner, WasmSlice};
use wasm_encoder::{
  CodeSection, ConstExpr, EntityType, ExportKind, ExportSection, Function,
  FunctionSection, GlobalSection, GlobalType, ImportSection, Instruction, MemorySection,
  MemoryType, Module, StartSection, TableSection, TableType, TypeSection, ValType,
};

const BLOCK: u32 = 1;
const ALLOC: u32 = 3;
const DEALLOC: u32 = 4;
const INVOKE: u32 = 5;
const WRONG_ALLOC: u32 = 6;

/// A library to build: the parts of a well-formed one, which a test changes.
struct Parts {
  imports_block: bool,
  alloc_type: u32,
  alloc: Vec<Instruction<'static>>,
  invoke: Vec<Instruction<'static>>,
  memory_pages: u64,
  memory_is_a_global: bool,
  start: bool,
  table_elements: u64,
}

impl Default for Parts {
  /// A library whose `alloc` always answers 1024 and whose `invoke` replies
  /// with the request, in place.
  fn default() -> Self {
    Self {
      imports_block: true,
      alloc_type: ALLOC,
      alloc: vec![Instruction::I32Const(1024)],
      invoke: vec![
        Instruction::LocalGet(0),
        Instruction::I64ExtendI32U,
        Instruction::I64Const(32),
        Instruction::I64Shl,
        Instruction::LocalGet(1),
        Instruction::I64ExtendI32U,
        Instruction::I64Or,
      ],
      memory_pages: 1,
      memory_is_a_global: false,
      start: false,
      table_elements: 0,
    }
  }
}

impl Parts {
  fn build(self) -> Library {
    use ValType::{I32, I64};
    let mut types = TypeSection::new();
    types.ty().function([], []);
    types.ty().function([I32, I32, I32, I32], [I64]);
    types.ty().function([], [I32]);
    types.ty().function([I32], [I32]);
    types.ty().function([I32, I32], []);
    types.ty().function([I32, I32], [I64]);
    types.ty().function([I32], [I64]);
    let mut imports = ImportSection::new();
    let mut first = 0;
    if self.imports_block {
      imports.import("pocket_v1", "block", EntityType::Function(BLOCK));
      first += 1;
    }
    let body = |instructions: &[Instruction<'_>]| {
      let mut function = Function::new([]);
      for instruction in instructions {
        function.instruction(instruction);
      }
      function.instruction(&Instruction::End);
      function
    };
    let mut functions = FunctionSection::new();
    let mut exports = ExportSection::new();
    let mut code = CodeSection::new();
    let defined = [
      ("pocket_lib_v1_alloc", self.alloc_type, self.alloc),
      ("pocket_lib_v1_dealloc", DEALLOC, Vec::new()),
      ("pocket_lib_v1_invoke", INVOKE, self.invoke),
    ];
    for (index, (name, ty, instructions)) in (first..).zip(defined) {
      functions.function(ty);
      exports.export(name, ExportKind::Func, index);
      code.function(&body(&instructions));
    }
    if self.start {
      // Calls `block` while the library is still being instantiated.
      functions.function(0);
      code.function(&body(&[
        Instruction::I32Const(0),
        Instruction::I32Const(0),
        Instruction::I32Const(0),
        Instruction::I32Const(0),
        Instruction::Call(0),
        Instruction::Drop,
      ]));
    }
    let mut tables = TableSection::new();
    if self.table_elements > 0 {
      tables.table(TableType {
        element_type: wasm_encoder::RefType::FUNCREF,
        table64: false,
        minimum: self.table_elements,
        maximum: None,
        shared: false,
      });
    }
    let mut memories = MemorySection::new();
    memories.memory(MemoryType {
      minimum: self.memory_pages,
      maximum: None,
      memory64: false,
      shared: false,
      page_size_log2: None,
    });
    let mut globals = GlobalSection::new();
    if self.memory_is_a_global {
      globals.global(
        GlobalType {
          val_type: I32,
          mutable: false,
          shared: false,
        },
        &ConstExpr::i32_const(0),
      );
      exports.export("memory", ExportKind::Global, 0);
    } else {
      exports.export("memory", ExportKind::Memory, 0);
    }
    let mut module = Module::new();
    module
      .section(&types)
      .section(&imports)
      .section(&functions)
      .section(&tables)
      .section(&memories)
      .section(&globals)
      .section(&exports);
    if self.start {
      module.section(&StartSection {
        function_index: first + 3,
      });
    }
    module.section(&code);
    Library::new(module.finish())
  }
}

/// A program that invokes library `lib` with "hi" and ends with its reply,
/// or with the code of the error it threw.
const INVOKE_HI: &str = r#"
  try {
    String.fromCharCode(...__tick_invoke("lib", new Uint8Array([104, 105])));
  } catch (error) {
    error.code;
  }
"#;

fn sandbox(library: Library) -> Sandbox {
  Sandbox::builder()
    .library("lib", library)
    .build()
    .expect("sandbox")
}

/// Runs `source` to its end on a runner that isn't sliced.
fn run(library: Library, source: &str) -> String {
  let sandbox = sandbox(library);
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("runner");
  runner.start(source).expect("start");
  match sandbox.root().run(&mut runner).expect("run") {
    Run::Exited(Exit::Done(output)) => output,
    other => panic!("expected the program to finish, got {other:?}"),
  }
}

/// Runs `source` to its end on a sliced runner.
fn run_sliced(library: Library, source: &str) -> String {
  let sandbox = sandbox(library);
  let mut runner =
    WasmRunner::sliced(Box::new(sandbox.root()), Limits::default(), 1_000_000)
      .expect("runner");
  runner.launch(source).expect("launch");
  let mut completions = Vec::new();
  loop {
    let mut slice = runner.slice(std::mem::take(&mut completions));
    let (next, result) = loop {
      match slice {
        WasmSlice::Suspended(ticking) | WasmSlice::Blocked(ticking) => {
          slice = ticking.resume();
        }
        WasmSlice::Done(runner, result) => break (runner, result),
      }
    };
    runner = next;
    match result.expect("tick") {
      Transition::Exited(Exit::Done(output)) => return output,
      Transition::Exited(exit) => panic!("expected the program to finish, got {exit:?}"),
      Transition::Idle { wake_at } => completions = sandbox.root().wait(wake_at),
    }
  }
}

#[test]
fn a_library_answers_on_both_kinds_of_runner() {
  assert_eq!(run(Parts::default().build(), INVOKE_HI), r#""hi""#);
  assert_eq!(run_sliced(Parts::default().build(), INVOKE_HI), r#""hi""#);
}

#[test]
fn a_library_whose_memory_export_is_a_global_is_refused() {
  let library = || {
    Parts {
      memory_is_a_global: true,
      ..Parts::default()
    }
    .build()
  };
  assert_eq!(run(library(), INVOKE_HI), r#""ENOEXEC""#);
  assert_eq!(run_sliced(library(), INVOKE_HI), r#""ENOEXEC""#);
}

#[test]
fn a_library_with_a_start_function_is_refused() {
  let library = || {
    Parts {
      start: true,
      ..Parts::default()
    }
    .build()
  };
  assert_eq!(run(library(), INVOKE_HI), r#""ENOEXEC""#);
  assert_eq!(run_sliced(library(), INVOKE_HI), r#""ENOEXEC""#);
}

#[test]
fn a_library_with_the_wrong_signatures_is_refused() {
  let wrong_alloc = Parts {
    alloc_type: WRONG_ALLOC,
    alloc: vec![Instruction::I64Const(1024)],
    ..Parts::default()
  };
  assert_eq!(run(wrong_alloc.build(), INVOKE_HI), r#""ENOEXEC""#);
  // `block` imported with `alloc`'s type.
  let mut wrong_block = Parts::default().build().wasm().to_vec();
  let at = wrong_block
    .windows(5)
    .position(|window| window == b"block")
    .expect("the import");
  assert_eq!(wrong_block[at + 6], u8::try_from(BLOCK).expect("small"));
  wrong_block[at + 6] = u8::try_from(ALLOC).expect("small");
  assert_eq!(run(Library::new(wrong_block), INVOKE_HI), r#""ENOEXEC""#);
}

#[test]
fn a_library_too_big_for_the_memory_limit_is_out_of_memory() {
  let pages = u64::try_from(Limits::default().wasm_memory_bytes / 65536).expect("fits");
  let library = || {
    Parts {
      memory_pages: pages,
      ..Parts::default()
    }
    .build()
  };
  assert_eq!(run(library(), INVOKE_HI), r#""ENOMEM""#);
  assert_eq!(run_sliced(library(), INVOKE_HI), r#""ENOMEM""#);
}

#[test]
fn a_librarys_table_counts_against_the_memory_limit() {
  // 5500 pages, about 360 MB, fit beside the engine in the default 384 MiB.
  // 9 million table elements, at 8 bytes each, don't fit as well.
  let big = |table_elements| {
    Parts {
      memory_pages: 5500,
      table_elements,
      ..Parts::default()
    }
    .build()
  };
  assert_eq!(run(big(0), INVOKE_HI), r#""hi""#);
  assert_eq!(run(big(9_000_000), INVOKE_HI), r#""ENOMEM""#);
}

#[test]
fn a_library_with_no_room_for_the_request_is_out_of_memory() {
  let full = Parts {
    alloc: vec![Instruction::I32Const(0)],
    ..Parts::default()
  };
  assert_eq!(run(full.build(), INVOKE_HI), r#""ENOMEM""#);
}

#[test]
fn a_reply_outside_the_librarys_memory_is_an_io_error() {
  let library = || {
    Parts {
      invoke: vec![Instruction::I64Const(-1)],
      ..Parts::default()
    }
    .build()
  };
  assert_eq!(run(library(), INVOKE_HI), r#""EIO""#);
  assert_eq!(run_sliced(library(), INVOKE_HI), r#""EIO""#);
}

#[test]
fn a_library_that_failed_stays_failed_and_others_still_work() {
  let sandbox = Sandbox::builder()
    .library(
      "bad",
      Parts {
        start: true,
        ..Parts::default()
      }
      .build(),
    )
    .library("lib", Parts::default().build())
    .build()
    .expect("sandbox");
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("runner");
  runner
    .start(
      r#"
      const codes = [];
      for (const name of ["bad", "bad", "nope", "lib"]) {
        try {
          codes.push(__tick_invoke(name, new Uint8Array([1])).length);
        } catch (error) {
          codes.push(error.code);
        }
      }
      codes;
      "#,
    )
    .expect("start");
  match sandbox.root().run(&mut runner).expect("run") {
    Run::Exited(Exit::Done(output)) => {
      assert_eq!(output, r#"["ENOEXEC","ENOEXEC","ENOENT",1]"#);
    }
    other => panic!("expected the program to finish, got {other:?}"),
  }
}

#[test]
fn a_process_with_a_library_instance_cant_be_imaged_or_restored() {
  let sandbox = sandbox(Parts::default().build());
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("runner");
  let before = runner.snapshot().expect("no library yet");
  runner.start(INVOKE_HI).expect("start");
  assert!(matches!(
    sandbox.root().run(&mut runner).expect("run"),
    Run::Exited(Exit::Done(_))
  ));
  // The library's page counts as the process's memory, beside the engine's.
  assert_eq!(runner.memory_size(), runner.memory_image().len() + 65536);
  let refused = |result: Result<(), pocket_abi::Error>| {
    let error = result.expect_err("refused");
    assert_eq!(error.errno(), Some(Errno::Enosys), "{error}");
  };
  refused(runner.snapshot().map(drop));
  refused(runner.encode_snapshot().map(drop));
  refused(runner.park().map(drop));
  refused(runner.restore(&before));
}

#[test]
fn a_library_that_never_instantiated_leaves_the_process_imageable() {
  let bad = Parts {
    start: true,
    ..Parts::default()
  };
  let sandbox = sandbox(bad.build());
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("runner");
  runner.start(INVOKE_HI).expect("start");
  assert!(matches!(
    sandbox.root().run(&mut runner).expect("run"),
    Run::Exited(Exit::Done(_))
  ));
  runner.snapshot().expect("imageable");
}

#[test]
fn a_large_library_reply_remains_a_byte_array() {
  let library = Parts {
    memory_pages: 32,
    ..Parts::default()
  }
  .build();
  let output = run(
    library,
    r#"
    const request = new Uint8Array(1024 * 1024);
    for (let index = 0; index < request.length; index++) request[index] = index % 251;
    const reply = __tick_invoke("lib", request);
    [reply instanceof Uint8Array, reply.length, reply.every((byte, index) => byte === index % 251)];
  "#,
  );
  assert_eq!(output, "[true,1048576,true]");
}

/// Instructions that call `block` with an empty request, which the host
/// answers with an error it puts in the library's memory, through its
/// `alloc`.
fn call_block() -> Vec<Instruction<'static>> {
  vec![
    Instruction::I32Const(0),
    Instruction::I32Const(0),
    Instruction::I32Const(0),
    Instruction::I32Const(0),
    Instruction::Call(0),
    Instruction::Drop,
  ]
}

/// Runs `source` on both kinds of runner, expecting it to trap, and returns
/// the two errors.
fn trap_on_both(library: impl Fn() -> Library, source: &str) -> [String; 2] {
  let sandbox = sandbox(library());
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("runner");
  let plain = runner.start(source).expect_err("a trap").to_string();

  let sandbox = self::sandbox(library());
  let mut runner =
    WasmRunner::sliced(Box::new(sandbox.root()), Limits::default(), 1_000_000)
      .expect("runner");
  runner.launch(source).expect("launch");
  let mut slice = runner.slice(Vec::new());
  let sliced = loop {
    match slice {
      WasmSlice::Suspended(ticking) | WasmSlice::Blocked(ticking) => {
        slice = ticking.resume();
      }
      WasmSlice::Done(_, result) => break result.expect_err("a trap").to_string(),
    }
  };
  [plain, sliced]
}

/// Two imports deep, the engine's `invoke` and then the library's `block`,
/// which calls back into the library's `alloc`, is as deep as a
/// well-formed library goes, and works.
#[test]
fn a_library_may_block_while_it_is_invoked() {
  let library = || {
    let mut invoke = call_block();
    invoke.extend(Parts::default().invoke);
    Parts {
      // 1 KiB for each byte asked for, so that the reply to `block`, which
      // is longer, lands past the request, which `invoke` replies with.
      alloc: vec![
        Instruction::LocalGet(0),
        Instruction::I32Const(1024),
        Instruction::I32Mul,
      ],
      invoke,
      memory_pages: 64,
      ..Parts::default()
    }
    .build()
  };
  assert_eq!(run(library(), INVOKE_HI), r#""hi""#);
  assert_eq!(run_sliced(library(), INVOKE_HI), r#""hi""#);
}

/// Placing a reply calls the library's `alloc`, so an `alloc` that blocks
/// would place a reply, which would call `alloc` again, each on a fiber of
/// its own, until the host ran out of memory. Fuel and the stack limit
/// don't stop it, so the host refuses the call.
#[test]
fn a_library_whose_alloc_blocks_traps_instead_of_recursing() {
  let library = || {
    let mut alloc = call_block();
    alloc.push(Instruction::I32Const(1024));
    Parts {
      alloc,
      ..Parts::default()
    }
    .build()
  };
  for error in trap_on_both(library, INVOKE_HI) {
    assert!(
      error.contains("pocket_v1.block from inside its allocator"),
      "{error}"
    );
  }
}
