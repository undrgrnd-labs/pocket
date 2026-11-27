//! A command blocked in an import unwinds out of `_start`, is imaged, and
//! rewinds into the same import: in place, or restored from its image into a
//! fresh instance over the same kernel, which issues the blocked call again.

mod common;

use std::sync::{Arc, OnceLock};
use std::task::Waker;
use std::time::{Duration, Instant};

use pocket_abi::{Fd, Request};
use pocket_sandbox::{Process, Sandbox};
use pocket_wasi::{Command, CommandImage, CommandSlice, Program, Unwind, Unwound};

const FIXTURE: &[u8] = include_bytes!("../../pocket-fixture/fixture.wasm");
const FUEL_PER_SLICE: u64 = 1_000_000;
/// How long a test waits for a command to block or exit.
const PATIENCE: Duration = Duration::from_secs(10);

fn fixture() -> Arc<Program> {
  static PROGRAM: OnceLock<Arc<Program>> = OnceLock::new();
  Arc::clone(PROGRAM.get_or_init(|| Arc::new(Program::new(FIXTURE).expect("fixture"))))
}

fn probe() -> Arc<Program> {
  static PROGRAM: OnceLock<Arc<Program>> = OnceLock::new();
  Arc::clone(
    PROGRAM.get_or_init(|| Arc::new(Program::new(common::probe()).expect("probe"))),
  )
}

/// A sandbox whose root reads stdin from a pipe, and the pipe's write end,
/// which the root holds too, so the test writes and closes it as the root.
fn piped(args: &[&str]) -> (Sandbox, Process, Fd) {
  let sandbox = Sandbox::builder()
    .args(args.iter().copied())
    .build()
    .expect("sandbox");
  let root = sandbox.root();
  let (read, write) = match root.request(Request::Pipe).expect("pipe") {
    pocket_abi::Reply::Pipe { read, write } => (read, write),
    other => panic!("{other:?}"),
  };
  root
    .request(Request::Dup {
      fd: read,
      to: Some(0),
    })
    .expect("dup");
  root.request(Request::Close { fd: read }).expect("close");
  (sandbox, root, write)
}

fn feed(root: &Process, fd: Fd, data: &[u8]) {
  let written = root
    .request(Request::Write {
      fd,
      offset: None,
      data: data.to_vec(),
    })
    .expect("write")
    .count()
    .expect("count");
  assert_eq!(written, data.len() as u64);
}

fn close(root: &Process, fd: Fd) {
  root.request(Request::Close { fd }).expect("close");
}

/// Runs `command` until it's blocked in a call it can unwind out of. A
/// quick call on a store that does I/O, such as the `cwd` libpocket makes
/// at start-up, can block too, for a moment, and isn't one.
fn block(mut command: Command) -> Command {
  let deadline = Instant::now() + PATIENCE;
  // Blocked twice running, so a wake that was already due has been seen.
  let mut settled = false;
  loop {
    command = match command.resume_with(Waker::noop()) {
      CommandSlice::Blocked(command) if command.refusal().is_none() => {
        if settled {
          return command;
        }
        settled = true;
        command
      }
      CommandSlice::Blocked(command) => {
        settled = false;
        std::thread::sleep(Duration::from_millis(1));
        command
      }
      CommandSlice::Suspended(command) => {
        settled = false;
        command
      }
      CommandSlice::Exited(result) => panic!("exited before blocking: {result:?}"),
    };
    assert!(Instant::now() < deadline, "the command never blocked");
  }
}

/// Runs `command` to its exit.
fn finish(mut command: Command) -> i32 {
  let deadline = Instant::now() + PATIENCE;
  loop {
    command = match command.resume_with(Waker::noop()) {
      CommandSlice::Suspended(command) => command,
      CommandSlice::Blocked(command) => {
        std::thread::sleep(Duration::from_millis(2));
        command
      }
      CommandSlice::Exited(result) => return result.expect("exit"),
    };
    assert!(Instant::now() < deadline, "the command never exited");
  }
}

fn unwind(command: Command) -> Unwound {
  match command.unwind() {
    Unwind::Unwound(unwound) => *unwound,
    Unwind::Refused(_, error) => panic!("refused: {error}"),
    Unwind::Exited(result) => panic!("exited while unwinding: {result:?}"),
  }
}

/// Images `unwound`, then restores the image into a fresh instance of
/// `program` over `root`, ready to rewind.
fn reimage(program: &Arc<Program>, root: &Process, mut unwound: Unwound) -> Unwound {
  let bytes = unwound.encode().expect("encode");
  drop(unwound);
  let image = CommandImage::decode(&bytes).expect("decode");
  let mut fresh = program
    .unwound(Box::new(root.clone()), FUEL_PER_SLICE)
    .expect("instance");
  fresh.restore(&image).expect("restore");
  fresh
}

fn stdout(sandbox: &Sandbox) -> String {
  String::from_utf8(sandbox.stdout()).expect("utf-8")
}

#[test]
fn a_command_blocked_on_a_pipe_rewinds_in_place() {
  let (sandbox, root, input) = piped(&["fixture", "upper"]);
  let command = fixture()
    .command(Box::new(root.clone()), FUEL_PER_SLICE)
    .expect("command");
  feed(&root, input, b"one\n");
  let command = block(command);
  assert_eq!(stdout(&sandbox), "ONE\n");
  assert_eq!(command.refusal(), None);

  let unwound = unwind(command);
  assert!(unwound.is_unwound());
  let command = unwound.rewind();
  feed(&root, input, b"two\n");
  close(&root, input);
  assert_eq!(finish(command), 0);
  assert_eq!(stdout(&sandbox), "ONE\nTWO\n");
}

#[test]
fn a_command_blocked_on_a_pipe_resumes_from_its_image() {
  let (sandbox, root, input) = piped(&["fixture", "cat"]);
  let command = fixture()
    .command(Box::new(root.clone()), FUEL_PER_SLICE)
    .expect("command");
  feed(&root, input, b"first\n");
  let unwound = unwind(block(command));

  let restored = reimage(&fixture(), &root, unwound);
  let command = block(restored.rewind());
  feed(&root, input, b"second\n");
  let command = block(command);
  feed(&root, input, b"third\n");
  close(&root, input);
  assert_eq!(finish(command), 0);
  assert_eq!(stdout(&sandbox), "first\nsecond\nthird\n");
}

#[test]
fn a_rewound_import_replays_the_replies_it_already_had() {
  let (sandbox, root, input) = piped(&["probe", "readv"]);
  // The first buffer fills, so the read moves on to the second and waits.
  feed(&root, input, b"abcd");
  let command = probe()
    .command(Box::new(root.clone()), FUEL_PER_SLICE)
    .expect("command");
  let restored = reimage(&probe(), &root, unwind(block(command)));
  // Unwound again from the same import, before it returns: the replayed
  // reply must still be in its journal.
  let restored = reimage(&probe(), &root, unwind(block(restored.rewind())));
  let command = block(restored.rewind());
  feed(&root, input, b"efg");
  close(&root, input);
  assert_eq!(
    finish(command),
    0,
    "{}",
    String::from_utf8_lossy(&sandbox.stderr())
  );
  assert_eq!(stdout(&sandbox), "7 abcdefg\n");
}

#[test]
fn a_sleep_ends_when_it_would_have_after_a_restore() {
  let sandbox = Sandbox::builder()
    .args(["probe", "nap"])
    .build()
    .expect("sandbox");
  let root = sandbox.root();
  let started = Instant::now();
  let command = probe()
    .command(Box::new(root.clone()), FUEL_PER_SLICE)
    .expect("command");
  let command = block(command);
  assert_eq!(stdout(&sandbox), "before\n");
  assert!(command.deadline().is_some());

  let unwound = unwind(command);
  let wake_at = unwound.wake_at().expect("a sleep's wake time");
  let left = wake_at.as_nanos().saturating_sub(sandbox.now().as_nanos());
  assert!(left <= 300_000_000, "{left}ns left of a 300ms sleep");
  let restored = reimage(&probe(), &root, unwound);
  assert_eq!(restored.wake_at(), Some(wake_at));

  assert_eq!(finish(restored.rewind()), 0);
  assert_eq!(stdout(&sandbox), "before\nafter\n");
  let elapsed = started.elapsed();
  assert!(elapsed >= Duration::from_millis(300), "{elapsed:?}");
  assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

#[test]
fn a_command_that_is_running_or_never_started_refuses_to_unwind() {
  let (_sandbox, root, input) = piped(&["fixture", "cat"]);
  let command = fixture()
    .command(Box::new(root.clone()), FUEL_PER_SLICE)
    .expect("command");
  let command = match command.unwind() {
    Unwind::Refused(command, error) => {
      assert!(error.to_string().contains("isn't blocked"), "{error}");
      command
    }
    other => panic!("{other:?}"),
  };
  close(&root, input);
  assert_eq!(finish(command), 0);

  let mut fresh = fixture()
    .unwound(Box::new(root.clone()), FUEL_PER_SLICE)
    .expect("instance");
  assert!(!fresh.is_unwound());
  let error = fresh.encode().expect_err("nothing to image");
  assert!(
    error.to_string().contains("only a command unwound"),
    "{error}"
  );
}

#[test]
fn an_image_restores_only_into_its_own_module() {
  let (_sandbox, root, input) = piped(&["fixture", "cat"]);
  let command = fixture()
    .command(Box::new(root.clone()), FUEL_PER_SLICE)
    .expect("command");
  feed(&root, input, b"1");
  let bytes = unwind(block(command)).encode().expect("encode");
  let image = CommandImage::decode(&bytes).expect("decode");
  assert_eq!(image.wasm(), FIXTURE);
  assert!(pocket_wasi::is_command_image(&bytes));

  let mut other = probe()
    .unwound(Box::new(root.clone()), FUEL_PER_SLICE)
    .expect("instance");
  let error = other.restore(&image).expect_err("wrong module");
  assert!(error.to_string().contains("different module"), "{error}");

  let error = CommandImage::decode(&bytes[..bytes.len() - 1]).expect_err("truncated");
  assert!(error.to_string().contains("truncated"), "{error}");
  let mut newer = bytes.clone();
  newer[6] = 2;
  let error = CommandImage::decode(&newer).expect_err("newer");
  assert!(error.to_string().contains("version 2"), "{error}");
}

/// Runs `command` until it blocks in a call it can unwind out of, as
/// [`block`] does, or exits.
fn block_or_exit(
  mut command: Command,
) -> Result<Command, Result<i32, pocket_abi::Error>> {
  let deadline = Instant::now() + PATIENCE;
  let mut settled = false;
  loop {
    command = match command.resume_with(Waker::noop()) {
      CommandSlice::Blocked(command) if command.refusal().is_none() => {
        if settled {
          return Ok(command);
        }
        settled = true;
        command
      }
      CommandSlice::Blocked(command) | CommandSlice::Suspended(command) => {
        settled = false;
        command
      }
      CommandSlice::Exited(result) => return Err(result),
    };
    assert!(Instant::now() < deadline, "the command never blocked");
  }
}

/// Feeds `cat` a line and swaps it out and back in, `rounds` times or until
/// it exits, and returns the fuel it had used after each round, and how it
/// exited, if it did.
fn swapped(
  program: &Arc<Program>,
  rounds: usize,
) -> (Vec<u64>, Option<Result<i32, pocket_abi::Error>>) {
  let (_sandbox, root, input) = piped(&["fixture", "cat"]);
  let mut command = program
    .command(Box::new(root.clone()), FUEL_PER_SLICE)
    .expect("command");
  let mut used = Vec::new();
  for _ in 0..rounds {
    feed(&root, input, b"a line\n");
    command = match block_or_exit(command) {
      Ok(command) => command,
      Err(exited) => return (used, Some(exited)),
    };
    let mut unwound = unwind(command);
    used.push(unwound.fuel_used().expect("fuel"));
    let bytes = unwound.encode().expect("encode");
    let image = CommandImage::decode(&bytes).expect("decode");
    assert_eq!(image.fuel_used(), *used.last().expect("a round"));
    let restored = reimage(program, &root, unwound);
    assert_eq!(restored.fuel_used().expect("fuel"), image.fuel_used());
    command = restored.rewind();
  }
  (used, None)
}

#[test]
fn a_restored_command_has_only_the_fuel_it_had_left() {
  // What the start and each round cost, with no limit.
  let (used, exited) = swapped(&fixture(), 3);
  assert!(exited.is_none(), "{exited:?}");
  let (start, round) = (used[0], used[2] - used[1]);
  assert!(round > 0 && used[1] - used[0] == round, "{used:?}");

  // A limit that covers the start and two and a half rounds runs out in the
  // third, however often the command was swapped out and back in.
  let limit = start + round * 5 / 2;
  let limited = Arc::new(Program::with_fuel(FIXTURE, Some(limit)).expect("fixture"));
  let (used, exited) = swapped(&limited, 8);
  assert_eq!(used, [start, start + round, start + 2 * round]);
  let error = exited.expect("it ran out").expect_err("out of fuel");
  assert!(error.message.contains("fuel"), "{error:?}");
}

/// How a module that exports Asyncify's controls by name, without having
/// been through Asyncify, misbehaves once an import asks it to unwind.
#[derive(Debug, Clone, Copy)]
enum Fake {
  /// `_start` carries on past the import and spins.
  Spins,
  /// `_start` carries on and calls the import again, and again.
  CallsAgain,
  /// `asyncify_start_unwind` spins.
  StartSpins,
  /// `_start` returns, and `asyncify_stop_unwind` spins.
  StopSpins,
  /// `_start` returns, but `asyncify_get_state` says it isn't unwinding.
  NotUnwinding,
  /// `_start` returns, so the command unwinds, but `asyncify_start_rewind`
  /// calls the import.
  StartRewindCalls,
  /// `_start` returns, so the command unwinds, but `asyncify_stop_rewind`
  /// calls the import. If the import, still rewinding, called it again, the
  /// two would nest without end.
  StopRewindCalls,
}

impl Fake {
  const ALL: [Self; 5] = [
    Self::Spins,
    Self::CallsAgain,
    Self::StartSpins,
    Self::StopSpins,
    Self::NotUnwinding,
  ];

  /// What the error that ends the command says, past that it didn't
  /// unwind.
  fn why(self) -> &'static str {
    match self {
      Self::Spins | Self::StartSpins | Self::StopSpins => "still running",
      Self::CallsAgain => "called an import",
      Self::NotUnwinding => "asyncify_get_state is 0",
      Self::StartRewindCalls | Self::StopRewindCalls => {
        "called an import from inside one of its Asyncify controls"
      }
    }
  }
}

/// A module that passes [`Program::new`]'s checks, with Asyncify's controls
/// that do nothing but what `fake` says, and a `_start` that reads stdin.
fn fake_asyncify(fake: Fake) -> Vec<u8> {
  use walrus::ir::{MemArg, StoreKind};
  use walrus::{ConstExpr, FunctionBuilder, ValType, ir::Value};

  let mut wasm = walrus::Module::default();
  let i32 = ValType::I32;
  let read_type = wasm.types.add(&[i32, i32, i32, i32], &[i32]);
  let (fd_read, _) = wasm.add_import_func("wasi_snapshot_preview1", "fd_read", read_type);
  let memory = wasm.memories.add_local(false, false, 2, None, None);
  wasm.exports.add("memory", memory);
  let stack_pointer =
    wasm
      .globals
      .add_local(i32, true, false, ConstExpr::Value(Value::I32(65536)));
  wasm.exports.add("__stack_pointer", stack_pointer);

  let spin = |builder: &mut walrus::InstrSeqBuilder<'_>| {
    builder.loop_(None, |body| {
      let id = body.id();
      body.br(id);
    });
  };
  // One iovec at 0, of 10 bytes at 100; the count read goes to 50.
  let read = |builder: &mut walrus::InstrSeqBuilder<'_>| {
    builder
      .i32_const(0)
      .i32_const(0)
      .i32_const(1)
      .i32_const(50)
      .call(fd_read)
      .drop();
  };
  for (name, params) in [
    ("__pocket_v1", &[][..]),
    ("asyncify_start_unwind", &[i32][..]),
    ("asyncify_stop_unwind", &[][..]),
    ("asyncify_start_rewind", &[i32][..]),
    ("asyncify_stop_rewind", &[][..]),
  ] {
    let mut function = FunctionBuilder::new(&mut wasm.types, params, &[]);
    match (name, fake) {
      ("asyncify_start_unwind", Fake::StartSpins)
      | ("asyncify_stop_unwind", Fake::StopSpins) => spin(&mut function.func_body()),
      ("asyncify_start_rewind", Fake::StartRewindCalls)
      | ("asyncify_stop_rewind", Fake::StopRewindCalls) => {
        read(&mut function.func_body());
      }
      _ => {}
    }
    let args = params.iter().map(|_| wasm.locals.add(i32)).collect();
    let function = function.finish(args, &mut wasm.funcs);
    wasm.exports.add(name, function);
  }
  if let Fake::NotUnwinding = fake {
    let mut get_state = FunctionBuilder::new(&mut wasm.types, &[], &[i32]);
    get_state.func_body().i32_const(0);
    let get_state = get_state.finish(Vec::new(), &mut wasm.funcs);
    wasm.exports.add("asyncify_get_state", get_state);
  }

  let store = MemArg {
    align: 4,
    offset: 0,
  };
  let mut start = FunctionBuilder::new(&mut wasm.types, &[], &[]);
  let mut body = start.func_body();
  body
    .i32_const(0)
    .i32_const(100)
    .store(memory, StoreKind::I32 { atomic: false }, store)
    .i32_const(4)
    .i32_const(10)
    .store(memory, StoreKind::I32 { atomic: false }, store);
  read(&mut body);
  match fake {
    Fake::Spins | Fake::StartSpins => spin(&mut body),
    Fake::CallsAgain => {
      body.loop_(None, |again| {
        read(again);
        let id = again.id();
        again.br(id);
      });
    }
    Fake::StopSpins
    | Fake::NotUnwinding
    | Fake::StartRewindCalls
    | Fake::StopRewindCalls => {}
  }
  let start = start.finish(Vec::new(), &mut wasm.funcs);
  wasm.exports.add("_start", start);
  wasm.emit_wasm()
}

/// Unwinding a module whose Asyncify controls are fakes ends the command
/// with an error, promptly, rather than waiting forever for a stack that
/// never comes down.
#[test]
fn a_module_that_only_pretends_to_unwind_fails_instead_of_hanging() {
  for fake in Fake::ALL {
    let program = Arc::new(Program::new(&fake_asyncify(fake)).expect("accepted"));
    let (_sandbox, root, _input) = piped(&["fake"]);
    let command = program
      .command(Box::new(root.clone()), FUEL_PER_SLICE)
      .expect("command");
    let command = block(command);
    assert_eq!(command.refusal(), None);

    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
      let outcome = match command.unwind() {
        Unwind::Unwound(_) => Err("unwound".to_owned()),
        Unwind::Refused(_, error) => Err(format!("refused: {error}")),
        Unwind::Exited(Ok(code)) => Err(format!("exited {code}")),
        Unwind::Exited(Err(error)) => Ok(error.to_string()),
      };
      let _ = sender.send(outcome);
    });
    let outcome = receiver
      .recv_timeout(PATIENCE)
      .unwrap_or_else(|_| panic!("{fake:?}: unwind() never returned"));
    let error = outcome.unwrap_or_else(|other| panic!("{fake:?}: {other}"));
    assert!(error.contains("didn't unwind"), "{fake:?}: {error}");
    assert!(error.contains(fake.why()), "{fake:?}: {error}");
  }
}

/// Rewinding a module whose Asyncify rewind controls call an import ends
/// the command with an error, promptly. Each call between the host and wasm
/// runs on a fiber of its own, so a stop control that called the import,
/// which called the stop control again, used to nest fibers until the host
/// ran out of memory.
#[test]
fn a_module_whose_rewind_controls_call_imports_fails_instead_of_recursing() {
  for fake in [Fake::StartRewindCalls, Fake::StopRewindCalls] {
    let program = Arc::new(Program::new(&fake_asyncify(fake)).expect("accepted"));
    let (_sandbox, root, _input) = piped(&["fake"]);
    let command = program
      .command(Box::new(root.clone()), FUEL_PER_SLICE)
      .expect("command");
    let mut command = unwind(block(command)).rewind();
    let deadline = Instant::now() + PATIENCE;
    let error = loop {
      command = match command.resume_with(Waker::noop()) {
        CommandSlice::Suspended(command) | CommandSlice::Blocked(command) => command,
        CommandSlice::Exited(Err(error)) => break error.to_string(),
        CommandSlice::Exited(Ok(code)) => panic!("{fake:?}: exited {code}"),
      };
      assert!(
        Instant::now() < deadline,
        "{fake:?}: the command never exited"
      );
    };
    assert!(error.contains(fake.why()), "{fake:?}: {error}");
  }
}
