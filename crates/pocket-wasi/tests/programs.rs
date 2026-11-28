mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};

use pocket_abi::testing::Queue;
use pocket_abi::{Blocked, CallId, Errno, Kernel, Reply, Request, SysResult, Timestamp};
use pocket_sandbox::Sandbox;
use pocket_sandbox::testing::{Legacy, Store};
use pocket_vfs::{BlobFs, HostDir};
use pocket_wasi::Program;

fn probe() -> &'static Program {
  static PROGRAM: OnceLock<Program> = OnceLock::new();
  PROGRAM.get_or_init(|| {
    Program::with_fuel(common::probe(), Some(2_000_000_000)).expect("compile")
  })
}

fn sandbox(args: &[&str]) -> Sandbox {
  Sandbox::builder()
    .args(args.iter().copied())
    .build()
    .expect("sandbox")
}

fn run(sandbox: &Sandbox) -> i32 {
  probe().run(Box::new(sandbox.root())).expect("run")
}

fn stdout(sandbox: &Sandbox) -> Vec<String> {
  String::from_utf8(sandbox.stdout())
    .expect("utf-8")
    .lines()
    .map(str::to_owned)
    .collect()
}

fn read(sandbox: &Sandbox, path: &str) -> Result<String, Errno> {
  sandbox
    .read_file(path)
    .map(|bytes| String::from_utf8(bytes).expect("utf-8"))
    .map_err(|error| error.errno)
}

#[test]
fn std_fs_runs_on_the_sandbox_namespace() {
  let sandbox = sandbox(&["probe", "files"]);

  assert_eq!(
    run(&sandbox),
    0,
    "{}",
    String::from_utf8_lossy(&sandbox.stderr())
  );
  assert_eq!(
    stdout(&sandbox),
    [
      "alpha beta",
      "b.txt,link",
      "10 true true",
      "b.txt",
      "alpha beta",
      "true",
      "beta",
      "alp!",
      "NotFound AlreadyExists DirectoryNotEmpty NotADirectory",
      "301",
      "true",
      "cwd",
      "true",
    ]
  );
  assert_eq!(read(&sandbox, "/relative.txt"), Ok("cwd".to_owned()));
}

#[test]
fn append_from_open_stays_and_append_set_later_toggles() {
  let sandbox = sandbox(&["probe", "append"]);

  assert_eq!(
    run(&sandbox),
    0,
    "{}",
    String::from_utf8_lossy(&sandbox.stderr())
  );
  assert_eq!(stdout(&sandbox), ["1 58 1", "0 1", "0 0", "Xbcd"]);
}

#[test]
fn mounted_host_directories_are_read_only() {
  let directory = tempfile::tempdir().expect("tempdir");
  std::fs::write(directory.path().join("input.txt"), "from the host\n").expect("write");
  let sandbox = Sandbox::builder()
    .args(["probe", "mounted"])
    .mount("/data", HostDir::open(directory.path()).expect("host dir"))
    .build()
    .expect("sandbox");

  assert_eq!(run(&sandbox), 0);
  assert_eq!(stdout(&sandbox), ["from the host", "ReadOnlyFilesystem"]);
  assert!(!directory.path().join("output.txt").exists());
  assert_eq!(read(&sandbox, "/out.txt"), Ok("written".to_owned()));
}

#[test]
fn a_failed_program_leaves_nothing_after_abort() {
  let sandbox = sandbox(&["probe", "exit"]);
  sandbox.commit().expect("baseline");

  assert_eq!(run(&sandbox), 3);
  assert_eq!(read(&sandbox, "/partial.txt"), Ok("half done".to_owned()));

  sandbox.abort().expect("abort");
  assert_eq!(read(&sandbox, "/partial.txt"), Err(Errno::Enoent));
}

#[test]
fn committed_program_output_survives_a_restore() {
  let store = pocket_vfs::MemoryStore::default();
  let manifests = pocket_sandbox::MemoryManifests::new("programs");
  let sandbox = Sandbox::builder()
    .root(store.open())
    .manifests(manifests.clone())
    .args(["probe", "exit"])
    .build()
    .expect("sandbox");
  assert_eq!(run(&sandbox), 3);
  sandbox.commit().expect("commit");

  let restored = Sandbox::builder()
    .root(store.open())
    .manifests(manifests)
    .build()
    .expect("restored");
  assert_eq!(read(&restored, "/partial.txt"), Ok("half done".to_owned()));
}

#[test]
fn relative_paths_and_chdir_use_the_kernels_working_directory() {
  let sandbox = Sandbox::builder()
    .args(["probe", "cwd"])
    .build()
    .expect("sandbox");
  sandbox.mkdir_all("/work/inner").expect("mkdir");
  for (path, data) in [("/note.txt", "root"), ("/work/note.txt", "work")] {
    sandbox
      .write_file(path, data.as_bytes(), 0o644)
      .expect("write");
  }
  // The program runs as the root process, whose cwd the host's requests
  // don't share.
  sandbox
    .root()
    .request(Request::Chdir {
      path: "/work".into(),
    })
    .expect("chdir");

  assert_eq!(
    run(&sandbox),
    0,
    "{}",
    String::from_utf8_lossy(&sandbox.stderr())
  );
  assert_eq!(
    stdout(&sandbox),
    ["/work", "work", "root", "/work/inner", "NotFound"]
  );
  assert_eq!(
    read(&sandbox, "/work/inner/made.txt"),
    Ok("here".to_owned())
  );
}

#[test]
fn arguments_and_environment_come_from_the_kernel() {
  let sandbox = Sandbox::builder()
    .args(["probe", "env", "x y"])
    .env("GREETING", "hello")
    .build()
    .expect("sandbox");

  assert_eq!(run(&sandbox), 0);
  assert_eq!(stdout(&sandbox), ["probe env x y", "hello"]);
}

/// A kernel that counts the calls it made the guest wait for.
struct Waits {
  inner: Box<dyn Kernel + Send>,
  waits: Arc<AtomicUsize>,
}

impl Kernel for Waits {
  fn submit(&mut self, call: CallId, request: Request) -> Option<SysResult<Reply>> {
    self.inner.submit(call, request)
  }

  fn block(&mut self, request: Request) -> SysResult<Reply> {
    self.inner.block(request)
  }

  fn begin(&mut self, request: Request) -> Blocked {
    let blocked = self.inner.begin(request);
    if matches!(blocked, Blocked::Waiting(_)) {
      self.waits.fetch_add(1, Ordering::SeqCst);
    }
    blocked
  }
}

#[test]
fn sleeps_advance_virtual_time() {
  let start = Timestamp::from_millis(1_700_000_000_000);
  let sandbox = Sandbox::builder()
    .args(["probe", "time"])
    .virtual_time(start)
    .build()
    .expect("sandbox");

  // The guest's five-second sleep must not take real time. That's checked by
  // what the kernel does, not by a stopwatch: a sleep it answers at once
  // never makes the guest wait. The output shows the clock moved by the sleep.
  let waits = Arc::new(AtomicUsize::new(0));
  let kernel = Waits {
    inner: Box::new(sandbox.root()),
    waits: Arc::clone(&waits),
  };
  assert_eq!(probe().run(Box::new(kernel)).expect("run"), 0);
  assert_eq!(
    waits.load(Ordering::SeqCst),
    0,
    "a sleep made the guest wait"
  );
  assert_eq!(stdout(&sandbox), ["1700000000", "5", "1700000005"]);
  assert_eq!(sandbox.now(), Timestamp::from_millis(1_700_000_005_000));
}

#[test]
fn stdio_is_wired_to_the_sandbox() {
  let sandbox = sandbox(&["probe", "streams"]);

  assert_eq!(run(&sandbox), 0);
  assert_eq!(stdout(&sandbox), ["stdin=0"]);
  assert_eq!(sandbox.stderr(), b"to stderr\n");
}

#[test]
fn panics_and_runaway_loops_are_errors() {
  let panicked = sandbox(&["probe", "panic"]);
  assert!(probe().run(Box::new(panicked.root())).is_err());
  assert!(String::from_utf8_lossy(&panicked.stderr()).contains("probe failed"));

  let spinning = sandbox(&["probe", "spin"]);
  let error = probe().run(Box::new(spinning.root())).expect_err("fuel");
  assert!(error.message.contains("fuel"), "{error:?}");
}

#[test]
fn a_kernel_without_files_still_runs_programs() {
  assert_eq!(probe().run(Box::new(Queue::new())).expect("run"), 64);
}

#[test]
fn programs_see_unsupported_operations_on_a_get_and_put_backend() {
  let legacy = Legacy(Store::with(&[("in.txt", "from the mainframe\n")]));
  let sandbox = Sandbox::builder()
    .args(["probe", "minimal"])
    .mount("/legacy", BlobFs::new(legacy.clone()))
    .build()
    .expect("sandbox");

  assert_eq!(
    run(&sandbox),
    0,
    "{}",
    String::from_utf8_lossy(&sandbox.stderr())
  );
  assert_eq!(
    stdout(&sandbox),
    [
      "from the mainframe",
      "first second",
      "Unsupported",
      "Unsupported",
      "Unsupported",
    ]
  );
  assert_eq!(legacy.0.text("out.txt").as_deref(), Some("first second"));
  assert_eq!(
    legacy.0.text("in.txt").as_deref(),
    Some("from the mainframe\n")
  );
  assert_eq!(legacy.0.text("moved.txt"), None);
}

#[test]
fn a_module_with_an_enormous_table_does_not_start() {
  // The memory limit doesn't count tables: 4 billion funcrefs would be 32 GiB.
  let mut module = walrus::Module::from_buffer(common::probe()).expect("parse probe");
  module
    .tables
    .add_local(false, 4_000_000_000, None, walrus::RefType::FUNCREF);
  let program = Program::new(&module.emit_wasm()).expect("compiles");
  let error = program
    .run(Box::new(Queue::new()))
    .expect_err("the table is over the limit");
  assert!(error.message.contains("table"), "{error:?}");
}

#[test]
fn a_module_with_a_start_function_is_refused() {
  // A start function runs on every instantiation, restores included, outside
  // any slice or fuel limit, so one that loops would hold the caller's thread.
  let mut module = walrus::Module::from_buffer(common::probe()).expect("parse probe");
  let mut spin = walrus::FunctionBuilder::new(&mut module.types, &[], &[]);
  spin.func_body().loop_(None, |body| {
    let again = body.id();
    body.br(again);
  });
  let spin = spin.finish(Vec::new(), &mut module.funcs);
  module.start = Some(spin);
  let error = Program::new(&module.emit_wasm()).expect_err("refused");
  assert!(error.message.contains("start function"), "{error:?}");
}

#[test]
fn a_module_without_the_exports_is_refused_before_it_compiles() {
  // One function whose body doesn't validate: an `i32.add` with nothing to
  // add. Compiling would fail on it, so a refusal that names the missing
  // export came before any compiling.
  let mut wasm = b"\0asm\x01\0\0\0".to_vec();
  wasm.extend_from_slice(&[1, 4, 1, 0x60, 0, 0]);
  wasm.extend_from_slice(&[3, 2, 1, 0]);
  wasm.extend_from_slice(&[10, 5, 1, 3, 0, 0x6a, 0x0b]);
  let error = Program::new(&wasm).expect_err("refused");
  assert!(
    error
      .message
      .contains("does not export asyncify_start_unwind"),
    "{error:?}"
  );

  // The probe without each of the other exports Program checks for.
  for (export, why) in [
    ("__stack_pointer", "does not export __stack_pointer"),
    ("__pocket_v1", "does not export __pocket_v1"),
  ] {
    let mut module = walrus::Module::from_buffer(common::probe()).expect("parse probe");
    let id = module
      .exports
      .iter()
      .find(|candidate| candidate.name == export)
      .map(walrus::Export::id)
      .expect("the probe exports it");
    module.exports.delete(id);
    let error = Program::new(&module.emit_wasm()).expect_err("refused");
    assert!(error.message.contains(why), "{error:?}");
  }

  // A __stack_pointer that isn't a mutable i32.
  let mut module = walrus::Module::from_buffer(common::probe()).expect("parse probe");
  let id = module
    .exports
    .iter()
    .find(|candidate| candidate.name == "__stack_pointer")
    .map(walrus::Export::id)
    .expect("the probe exports it");
  module.exports.delete(id);
  let constant = module.globals.add_local(
    walrus::ValType::I32,
    false,
    false,
    walrus::ConstExpr::Value(walrus::ir::Value::I32(0)),
  );
  module.exports.add("__stack_pointer", constant);
  let error = Program::new(&module.emit_wasm()).expect_err("refused");
  assert!(error.message.contains("not a mutable i32"), "{error:?}");
}
