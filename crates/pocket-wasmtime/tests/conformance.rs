use pocket_abi::testing::{Calls, Driven, Queue};
use pocket_abi::{
  CallId, Completion, ErrorKind, Exit, Kernel, Reply, Request, Runner, SysError,
  Timestamp, Transition,
};
use pocket_sandbox::Sandbox;
use pocket_vfs::HostDir;
use pocket_wasmtime::WasmRunner;
use serde_json::Value;
use sha2::{Digest, Sha256};

/// A runner over `queue`, paired with the calls the queue records.
fn driven(queue: Queue, limits: pocket_abi::Limits) -> Driven<WasmRunner> {
  let calls = queue.calls();
  let runner = WasmRunner::with_limits(Box::new(queue), limits).expect("wasm");

  Driven::new(runner, calls)
}

fn name_of(call: &(CallId, Request)) -> &str {
  match &call.1 {
    Request::Call { name, .. } => name,
    other => other.name(),
  }
}

fn reply(text: &str) -> Reply {
  Reply::Json(serde_json::from_str(text).expect("json"))
}

fn done(output: &str) -> Transition {
  Transition::Exited(Exit::Done(output.to_owned()))
}

fn digest(bytes: &[u8]) -> [u8; 32] {
  Sha256::digest(bytes).into()
}

fn package() -> std::path::PathBuf {
  std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
    .join("tests")
    .join("fixtures")
    .join("package")
}

fn sandboxed(sandbox: &Sandbox, source: &str) -> Exit {
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("wasm");
  runner.start(source).expect("start");
  sandbox
    .root()
    .run(&mut runner)
    .expect("run")
    .exited()
    .expect("exited")
}

#[test]
fn guest_reads_reach_mounted_host_directories() {
  let directory = tempfile::tempdir().expect("tempdir");
  std::fs::write(
    directory.path().join("notes.md"),
    "TODO one\nnope\nTODO two\n",
  )
  .expect("write");
  let sandbox = Sandbox::builder()
    .mount("/notes", HostDir::open(directory.path()).expect("host dir"))
    .build()
    .expect("sandbox");

  let source = r#"
    const fs = await import("node:fs");
    const text = fs.readFileSync("/notes/notes.md", "utf8");
    text.split("\n").filter((line) => line.startsWith("TODO")).length;
  "#;
  assert_eq!(sandboxed(&sandbox, source), Exit::Done("2".to_owned()));
}

#[test]
fn guest_writes_stay_in_the_sandbox() {
  let directory = tempfile::tempdir().expect("tempdir");
  let sandbox = Sandbox::builder()
    .mount("/host", HostDir::open(directory.path()).expect("host dir"))
    .build()
    .expect("sandbox");

  let exit = sandboxed(
    &sandbox,
    r#"
    const fs = await import("node:fs");
    fs.writeFileSync("/draft.md", "uncommitted");
    let denied;
    try {
      fs.writeFileSync("/host/draft.md", "leak");
    } catch (error) {
      denied = error.code;
    }
    [fs.readFileSync("/draft.md", "utf8"), denied];
    "#,
  );

  assert_eq!(exit, Exit::Done(r#"["uncommitted","EROFS"]"#.to_owned()));
  assert!(!directory.path().join("draft.md").exists());
}

#[test]
fn syscall_errors_carry_codes() {
  let sandbox = Sandbox::builder().build().expect("sandbox");

  let exit = sandboxed(
    &sandbox,
    r#"
    const fs = await import("node:fs/promises");
    try {
      await fs.readFile("/missing.md", "utf8");
      "unreachable";
    } catch (error) {
      error.code;
    }
    "#,
  );

  assert_eq!(exit, Exit::Done(r#""ENOENT""#.to_owned()));
}

#[test]
fn wasm_guests_see_posix_file_semantics() {
  let sandbox = Sandbox::builder().build().expect("sandbox");

  let exit = sandboxed(
    &sandbox,
    r#"
    const fs = await import("node:fs");
    fs.mkdirSync("/repo/.git", { recursive: true });
    fs.writeFileSync("/repo/.git/index", "v1");
    const fd = fs.openSync("/repo/.git/index", "r");
    const lock = fs.openSync("/repo/.git/index.lock", "wx");
    fs.writeSync(lock, "v2");
    fs.closeSync(lock);
    let second;
    try {
      fs.openSync("/repo/.git/index.lock", "wx");
    } catch (error) {
      second = error.code;
    }
    const before = fs.statSync("/repo/.git/index");
    fs.renameSync("/repo/.git/index.lock", "/repo/.git/index");
    const after = fs.statSync("/repo/.git/index");
    const buffer = Buffer.alloc(2);
    fs.readSync(fd, buffer, 0, 2, 0);
    [second, buffer.toString(), fs.readFileSync("/repo/.git/index", "utf8"), before.ino !== after.ino];
    "#,
  );

  assert_eq!(exit, Exit::Done(r#"["EEXIST","v1","v2",true]"#.to_owned()));
}

#[test]
fn virtual_time_skips_idle_waits() {
  let start = Timestamp::from_millis(1_700_000_000_000);
  let sandbox = Sandbox::builder()
    .virtual_time(start)
    .build()
    .expect("sandbox");

  let exit = sandboxed(
    &sandbox,
    "
    const before = Date.now();
    await new Promise((resolve) => setTimeout(resolve, 3_600_000));
    Date.now() - before;
    ",
  );

  assert_eq!(exit, Exit::Done("3600000".to_owned()));
  assert_eq!(sandbox.now(), Timestamp::from_millis(1_700_003_600_000));
}

fn clocked(milliseconds: u64) -> Driven<WasmRunner> {
  let kernel = Queue::new().with_clock(Timestamp::from_millis(milliseconds));

  driven(kernel, pocket_abi::Limits::default())
}

#[test]
fn host_owns_date_now() {
  let mut runner = clocked(1_700_000_000_000);
  runner.start("Date.now()").expect("start");

  assert_eq!(runner.tick(&[]).expect("tick"), done("1700000000000"));
}

#[test]
fn host_owns_date_constructor() {
  let mut runner = clocked(1_700_000_000_000);
  runner.start("new Date().toISOString()").expect("start");

  assert_eq!(
    runner.tick(&[]).expect("tick"),
    done(r#""2023-11-14T22:13:20.000Z""#)
  );
}

#[test]
fn entropy_is_reproducible() {
  let sample = r#"[Math.random(), Math.random()].join(",")"#;

  let mut first = clocked(1_700_000_000_000);
  first.start(sample).expect("start");
  let first = first.tick(&[]).expect("tick");

  let mut second = clocked(1_700_000_000_000);
  second.start(sample).expect("start");
  let second = second.tick(&[]).expect("tick");

  assert_eq!(first, second);
  assert!(matches!(first, Transition::Exited(Exit::Done(_))));
}

fn mounted_package() -> Sandbox {
  Sandbox::builder()
    .mount("/package", HostDir::open(package()).expect("host dir"))
    .build()
    .expect("sandbox")
}

#[test]
fn package_imports_resolve() {
  let mut runner = WasmRunner::new(Box::new(mounted_package().root())).expect("wasm");

  runner
    .start(
      r#"
      const bundle = await import("/package/index.mjs");
      [bundle.kind, JSON.stringify(bundle.schema)].join(" ");
      "#,
    )
    .expect("start");

  assert_eq!(
    runner.tick(&[]).expect("tick"),
    done(
      r#""function {\"type\":\"object\",\"properties\":{\"name\":{\"type\":\"string\"}},\"required\":[\"name\"]}""#
    )
  );
}

#[test]
fn imports_cannot_escape_the_sandbox() {
  let mut runner = WasmRunner::new(Box::new(mounted_package().root())).expect("wasm");

  runner
    .start(
      r#"
      try {
        await import("/package/../../../../etc/passwd");
        "escaped";
      } catch {
        "blocked";
      }
      "#,
    )
    .expect("start");

  assert_eq!(runner.tick(&[]).expect("tick"), done(r#""blocked""#));
}

#[test]
fn fuel_tracks_work_done() {
  let mut runner = clocked(0);
  runner.start("1 + 1").expect("start");
  runner.tick(&[]).expect("tick");
  let trivial = runner.fuel_used();

  let mut runner = clocked(0);
  runner
    .start("let total = 0; for (let i = 0; i < 100000; i++) total += i; total")
    .expect("start");
  runner.tick(&[]).expect("tick");
  let loop_heavy = runner.fuel_used();

  println!("startup+trivial: {trivial}  with 100k loop: {loop_heavy}");
  assert!(loop_heavy > trivial);
}

#[test]
fn runaway_scripts_are_trapped() {
  let mut runner = clocked(0);

  let started = std::time::Instant::now();
  let error = runner.start("while (true) {}").expect_err("runaway");
  let elapsed = started.elapsed();

  println!("trapped after {elapsed:?}");
  assert_eq!(error, pocket_abi::Error::out_of_fuel());
}

#[test]
fn an_interrupt_stops_a_spinning_tick_long_before_its_fuel_runs_out() {
  let mut runner = limited(pocket_abi::Limits {
    fuel_per_tick: u64::MAX / 4,
    ..pocket_abi::Limits::default()
  });
  let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
  runner.set_interrupt(Some(std::sync::Arc::clone(&flag)));
  runner
    .start(r#"await call("noop", {}); while (true) {}"#)
    .expect("start");
  let pending = runner.pending(&[]);

  let setter = std::sync::Arc::clone(&flag);
  let interrupter = std::thread::spawn(move || {
    std::thread::sleep(std::time::Duration::from_millis(100));
    setter.store(true, std::sync::atomic::Ordering::Relaxed);
  });
  let started = std::time::Instant::now();
  let transition = runner
    .tick(&[Completion::ok(
      pending[0].0,
      Reply::Json(Value::Null.into()),
    )])
    .expect("interrupted tick");
  interrupter.join().expect("interrupter");

  assert_eq!(
    transition,
    Transition::Exited(Exit::Failed("interrupted by the host".to_owned()))
  );
  assert!(started.elapsed() < std::time::Duration::from_secs(3));
}

#[test]
fn an_interrupt_stops_a_spinning_start() {
  let mut runner = clocked(0);
  runner.set_interrupt(Some(std::sync::Arc::new(
    std::sync::atomic::AtomicBool::new(true),
  )));
  let error = runner.start("while (true) {}").expect_err("interrupted");
  assert_eq!(error.kind, ErrorKind::Javascript);
  assert_eq!(error.message, "interrupted by the host");
}

#[test]
fn runaway_ticks_are_trapped() {
  let mut runner = clocked(0);
  runner
    .start(r#"await call("noop", {}); while (true) {}"#)
    .expect("start");

  let pending = runner.pending(&[]);

  let error = runner
    .tick(&[Completion::ok(
      pending[0].0,
      Reply::Json(Value::Null.into()),
    )])
    .expect_err("runaway");

  assert_eq!(error, pocket_abi::Error::out_of_fuel());
}

fn limited(limits: pocket_abi::Limits) -> Driven<WasmRunner> {
  driven(Queue::new(), limits)
}

#[test]
fn oversized_results_are_rejected() {
  let mut runner = limited(pocket_abi::Limits {
    result_bytes: 64,
    ..pocket_abi::Limits::default()
  });
  runner.start(r#""x".repeat(1000)"#).expect("start");

  let error = runner.tick(&[]).expect_err("oversized");
  assert!(error.message.contains("exceeds 64 bytes"), "{error:?}");
}

#[test]
fn results_within_the_cap_pass() {
  let mut runner = limited(pocket_abi::Limits {
    result_bytes: 64,
    ..pocket_abi::Limits::default()
  });
  runner.start(r#""x".repeat(8)"#).expect("start");

  assert_eq!(runner.tick(&[]).expect("tick"), done(r#""xxxxxxxx""#));
}

fn result_of(source: &str) -> Transition {
  let mut runner = limited(pocket_abi::Limits::default());
  runner.start(source).expect("start");
  runner.tick(&[]).expect("tick")
}

fn unrepresentable(source: &str) -> String {
  match result_of(source) {
    Transition::Exited(Exit::Failed(message)) => {
      assert!(
        message.starts_with("the program's result can't be represented as JSON: "),
        "{message}"
      );
      message
    }
    other => panic!("expected a failure, got {other:?}"),
  }
}

#[test]
fn object_results_are_json() {
  assert_eq!(
    result_of("({ a: [1, \"two\"], b: null, skipped: () => 1 })"),
    done(r#"{"a":[1,"two"],"b":null}"#)
  );
}

#[test]
fn function_and_symbol_results_are_null() {
  assert_eq!(result_of("() => 1"), done("null"));
  assert_eq!(result_of("globalThis.f ??= () => 1;"), done("null"));
  assert_eq!(result_of("Symbol('s')"), done("null"));
  assert_eq!(result_of("undefined"), done("null"));
}

#[test]
fn bigint_results_fail_clearly() {
  unrepresentable("1n");
}

#[test]
fn circular_results_fail_clearly() {
  unrepresentable("const a = {}; a.self = a; a;");
}

#[test]
fn a_throwing_to_json_fails_clearly() {
  let message = unrepresentable("({ toJSON() { throw new Error('no json'); } })");
  assert!(message.ends_with("no json"), "{message}");
}

#[test]
fn heap_exhaustion_is_caught() {
  let mut runner = limited(pocket_abi::Limits {
    quickjs_heap_bytes: 2 * 1024 * 1024,
    ..pocket_abi::Limits::default()
  });
  // Out of memory is uncatchable, so a program that runs out in its
  // synchronous top level fails `start`; one that gets past it fails a tick.
  let outcome = runner
    .start("const held = []; for (;;) held.push(new Array(10000).fill(0));")
    .and_then(|()| runner.tick(&[]));
  match outcome {
    Ok(Transition::Exited(Exit::Failed(message))) => {
      assert!(message.contains("memory"), "{message}");
    }
    Err(error) => assert!(error.message.contains("memory"), "{error:?}"),
    other => panic!("expected an allocation failure, got {other:?}"),
  }
}

#[test]
fn an_error_thrown_in_a_microtask_fails_the_program() {
  let mut runner = limited(pocket_abi::Limits::default());
  runner
    .start("queueMicrotask(() => { throw new Error('thrown in a job'); });")
    .expect("start");

  match runner.tick(&[]).expect("tick") {
    Transition::Exited(Exit::Failed(message)) => {
      assert!(message.contains("thrown in a job"), "{message}");
    }
    other => panic!("the error was dropped: {other:?}"),
  }
}

#[test]
fn initialization_is_deterministic() {
  let first = clocked(0);
  let second = clocked(0);

  assert_eq!(first.memory_image().len(), second.memory_image().len());
  assert_eq!(digest(first.memory_image()), digest(second.memory_image()));
}

#[test]
fn initialization_precedes_work() {
  let mut runner = clocked(0);
  let booted = digest(runner.memory_image());

  runner.start("1 + 1").expect("start");
  runner.tick(&[]).expect("tick");

  assert_ne!(
    booted,
    digest(runner.memory_image()),
    "running a script should change the heap"
  );
}

#[test]
fn initialization_costs_fuel() {
  let runner = clocked(0);

  assert!(runner.fuel_used() > 0, "boot should consume fuel");
  println!("boot fuel: {}", runner.fuel_used());
}

#[test]
fn heap_state_rewinds_on_restore() {
  let mut runner = clocked(0);
  runner
    .start(
      r#"
      globalThis.log = ["a"];
      await call("checkpoint", {});
      globalThis.log.push("b");
      globalThis.log.join(",");
      "#,
    )
    .expect("start");

  let pending = runner.pending(&[]);

  let snapshot = runner.snapshot().expect("snapshot");
  println!("snapshot: {} bytes", snapshot.len());

  let resolved = Completion::ok(pending[0].0, Reply::Json(Value::Null.into()));
  assert_eq!(
    runner
      .tick(std::slice::from_ref(&resolved))
      .expect("second tick"),
    done(r#""a,b""#)
  );

  runner.restore(&snapshot).expect("restore");
  assert_eq!(
    runner.tick(&[resolved]).expect("tick after restore"),
    done(r#""a,b""#),
    "the suspended closure should resume from the snapshot"
  );
}

#[test]
fn restore_rejects_later_writes() {
  let mut runner = clocked(0);
  runner
    .start(
      r#"
      globalThis.seen = [];
      await call("step", {});
      globalThis.seen.push("after");
      globalThis.seen.length;
      "#,
    )
    .expect("start");

  let pending = runner.pending(&[]);
  let snapshot = runner.snapshot().expect("snapshot");

  let resolved = Completion::ok(pending[0].0, Reply::Json(Value::Null.into()));
  runner
    .tick(std::slice::from_ref(&resolved))
    .expect("second tick");

  runner.restore(&snapshot).expect("restore");
  assert_eq!(
    runner.tick(&[resolved]).expect("tick after restore"),
    done("1"),
    "seen should hold exactly one entry, not two"
  );
}

#[test]
fn snapshots_resume_in_fresh_instances() {
  let mut original = clocked(0);
  original
    .start(
      r#"
      const captured = { greeting: "hello", count: 0 };
      await call("pause", {});
      captured.count += 1;
      `${captured.greeting}:${captured.count}`;
      "#,
    )
    .expect("start");

  let pending = original.pending(&[]);
  let snapshot = original.snapshot().expect("snapshot");
  drop(original);

  let syscalls = Queue::new();
  let mut resumed = WasmRunner::from_snapshot(
    Box::new(syscalls),
    pocket_abi::Limits::default(),
    &snapshot,
  )
  .expect("resume");

  assert_eq!(
    resumed
      .tick(&[Completion::ok(
        pending[0].0,
        Reply::Json(Value::Null.into())
      )])
      .expect("tick after resume"),
    done(r#""hello:1""#),
    "locals captured before the snapshot should still be live"
  );
}

fn packaged() -> WasmRunner {
  WasmRunner::new(Box::new(mounted_package().root())).expect("wasm")
}

/// `path.resolve` reads the engine's libc cwd, which libpocket sends to the
/// kernel, so it agrees with `process.cwd()` and the kernel's own idea.
#[test]
fn resolve_follows_the_kernels_working_directory() {
  let sandbox = Sandbox::builder()
    .mount("/package", HostDir::open(package()).expect("host dir"))
    .cwd("/package")
    .build()
    .expect("sandbox");
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("wasm");

  runner
    .start(
      r#"
      const { resolve } = await import("path");
      [resolve("."), process.cwd(), resolve("index.mjs")].join(" ");
      "#,
    )
    .expect("start");

  assert_eq!(
    runner.tick(&[]).expect("tick"),
    done(r#""/package /package /package/index.mjs""#)
  );
}

#[test]
fn chdir_moves_resolve() {
  let mut runner = packaged();

  runner
    .start(
      r#"
      const { resolve } = await import("path");
      const before = resolve(".");
      process.chdir("/package");
      [before, resolve("."), process.cwd()].join(" ");
      "#,
    )
    .expect("start");

  assert_eq!(
    runner.tick(&[]).expect("tick"),
    done(r#""/ /package /package""#)
  );
}

struct Split {
  files: Sandbox,
  calls: Queue,
}

impl Kernel for Split {
  fn submit(
    &mut self,
    call: CallId,
    request: Request,
  ) -> Option<pocket_abi::SysResult<Reply>> {
    match request {
      Request::Call { .. } => self.calls.submit(call, request),
      other => self.files.root().submit(call, other),
    }
  }

  fn block(&mut self, request: Request) -> pocket_abi::SysResult<Reply> {
    self.files.root().block(request)
  }
}

fn split() -> (Split, Calls) {
  let calls = Queue::new();
  let recorded = calls.calls();
  let split = Split {
    files: mounted_package(),
    calls,
  };

  (split, recorded)
}

#[test]
fn snapshots_survive_file_access() {
  let (kernel, calls) = split();
  let mut original = Driven::new(WasmRunner::new(Box::new(kernel)).expect("wasm"), calls);
  original
    .start(
      r#"
      const before = await import("/package/index.mjs");
      await call("pause", {});
      const after = await import("path");
      [before.kind, after.join("a", "b")].join(" ");
      "#,
    )
    .expect("start");

  let pending = original.pending(&[]);
  let snapshot = original.snapshot().expect("snapshot");
  drop(original);

  let mut resumed = WasmRunner::from_snapshot(
    Box::new(split().0),
    pocket_abi::Limits::default(),
    &snapshot,
  )
  .expect("resume");

  assert_eq!(
    resumed
      .tick(&[Completion::ok(
        pending[0].0,
        Reply::Json(Value::Null.into())
      )])
      .expect("tick after resume"),
    done(r#""function a/b""#),
    "module loading before and after a snapshot should both work"
  );
}

const CHURN: &str = r#"
  globalThis.state = { n: 0 };
  for (let round = 0; round < 3; round++) {
    await call("step", {});
    for (let i = 0; i < 3000; i++) { const o = { a: {} }; o.a.self = o; }
    globalThis.state.n = round;
  }
  globalThis.state.n;
"#;

fn dirty_pages(
  before: &pocket_wasmtime::Snapshot,
  after: &pocket_wasmtime::Snapshot,
) -> usize {
  const PAGE: usize = 64 * 1024;
  let left = before.memory();
  let right = after.memory();
  let pages = left.len().max(right.len()).div_ceil(PAGE);

  (0..pages)
    .filter(|index| {
      let start = index * PAGE;
      let end = (start + PAGE).min(left.len().min(right.len()));
      start >= end || left[start..end] != right[start..end]
    })
    .count()
}

fn churn_pages(collect: bool) -> (usize, usize) {
  let mut runner = clocked(0);
  runner.start(CHURN).expect("start");

  let mut snapshots = Vec::new();
  let mut resolutions = Vec::new();

  for _ in 0..2 {
    let pending = runner.pending(&resolutions);

    if collect {
      runner.collect().expect("collect");
    }
    snapshots.push(runner.snapshot().expect("snapshot"));
    resolutions = vec![Completion::ok(
      pending[0].0,
      Reply::Json(Value::Null.into()),
    )];
  }

  let total = snapshots[0].len().div_ceil(64 * 1024);
  (dirty_pages(&snapshots[0], &snapshots[1]), total)
}

#[test]
fn gc_before_snapshot_changes_diff_size() {
  let (plain, total) = churn_pages(false);
  let (collected, _) = churn_pages(true);

  // Pages are counted, not timed, so the comparison is exact: collecting
  // first must not leave more pages for the diff to carry.
  assert!(total > 0);
  assert!(
    collected <= plain,
    "{collected} dirty pages with gc, {plain} without, of {total}"
  );
}

const WORKLOAD: &str = r#"
  await call("begin", {});

  const rows = [];
  for (let i = 0; i < 4000; i++) {
    rows.push({
      id: i,
      name: `row-${i}`,
      tags: ["alpha", "beta"],
      payload: { nested: { value: i * 2 } },
    });
  }

  const shaped = rows
    .filter((row) => row.id % 3 === 0)
    .map((row) => ({ ...row, label: row.name.toUpperCase() }));

  const encoded = JSON.stringify(shaped);
  await call("finish", {});
  JSON.parse(encoded).length;
"#;

fn workload(zero_on_free: bool) -> (u64, usize, usize) {
  let limits = pocket_abi::Limits {
    zero_on_free,
    ..pocket_abi::Limits::default()
  };

  let mut runner = limited(limits);
  let booted = runner.fuel_used();
  runner.start(WORKLOAD).expect("start");

  let first = runner.pending(&[]);
  let before = runner.snapshot().expect("snapshot");

  let second =
    runner.pending(&[Completion::ok(first[0].0, Reply::Json(Value::Null.into()))]);
  let after = runner.snapshot().expect("snapshot");

  assert_eq!(
    runner
      .tick(&[Completion::ok(second[0].0, Reply::Json(Value::Null.into()))])
      .expect("third tick"),
    done("1334")
  );

  let total = after.len().div_ceil(64 * 1024);
  (
    runner.fuel_used() - booted,
    dirty_pages(&before, &after),
    total,
  )
}

#[test]
fn zeroing_cost_on_a_real_workload() {
  let (plain_fuel, plain_pages, total) = workload(false);
  let (zeroed_fuel, zeroed_pages, _) = workload(true);

  // Fuel and pages are counted, not timed, so these bounds are exact on any
  // machine. Zeroing costs fuel (about 1% here) and never dirties more pages.
  let overhead = zeroed_fuel.saturating_mul(1000) / plain_fuel.max(1);
  assert!(total > 0);
  assert!(
    zeroed_fuel >= plain_fuel,
    "zeroing cost nothing: {zeroed_fuel} fuel against {plain_fuel}"
  );
  assert!(
    overhead < 1250,
    "zeroing cost {overhead}/1000 of baseline: {zeroed_fuel} fuel against {plain_fuel}"
  );
  assert!(
    zeroed_pages <= plain_pages,
    "{zeroed_pages} dirty pages with zeroing, {plain_pages} without, of {total}"
  );
}

const DEEP: &str = "function down(n) { return n === 0 ? 0 : 1 + down(n - 1) } down(400)";

fn cramped() -> Driven<WasmRunner> {
  limited(pocket_abi::Limits {
    wasm_stack_bytes: 128 * 1024,
    ..pocket_abi::Limits::default()
  })
}

#[test]
fn stack_limits_are_enforced() {
  let mut roomy = limited(pocket_abi::Limits::default());
  roomy.start(DEEP).expect("start");
  assert_eq!(roomy.tick(&[]).expect("tick"), done("400"));

  let error = cramped().start(DEEP).expect_err("stack");
  assert_eq!(error.kind, ErrorKind::Javascript);
  assert!(error.message.contains("wasm stack"), "{error:?}");
}

#[test]
fn traps_do_not_wedge() {
  let mut runner = cramped();
  runner.start(DEEP).expect_err("stack");

  let error = runner.start("1 + 1").expect_err("wedged");
  assert!(error.message.contains("trapped"), "{error:?}");
}

#[test]
fn restore_revives_a_trap() {
  let mut runner = cramped();
  let snapshot = runner.snapshot().expect("snapshot");

  runner.start(DEEP).expect_err("stack");
  runner.restore(&snapshot).expect("restore");

  runner.start("1 + 1").expect("start");
  assert_eq!(runner.tick(&[]).expect("tick"), done("2"));
}

#[test]
fn timer_errors_fail_cleanly() {
  let mut runner = clocked(1_700_000_000_000);
  runner
    .start(
      r#"
      setTimeout(() => { throw new Error("boom") }, 0);
      await new Promise((resolve) => setTimeout(resolve, 0));
      "finished"
      "#,
    )
    .expect("start");

  match runner.tick(&[]).expect("tick") {
    Transition::Exited(Exit::Failed(message)) => {
      assert!(message.contains("boom"), "{message}");
    }
    other => panic!("expected a failure, got {other:?}"),
  }
}

#[test]
fn snapshots_record_the_stack() {
  let mut runner = limited(pocket_abi::Limits::default());
  let snapshot = runner.snapshot().expect("snapshot");

  assert!(snapshot.stack_pointer().is_some());
}

#[test]
fn restore_rewinds_the_stack() {
  let mut runner = cramped();
  let rested = runner.snapshot().expect("snapshot");

  runner.start(DEEP).expect_err("stack");
  let trapped = runner.snapshot().expect("snapshot");
  assert_ne!(trapped.stack_pointer(), rested.stack_pointer());

  runner.restore(&rested).expect("restore");
  let restored = runner.snapshot().expect("snapshot");
  assert_eq!(restored.stack_pointer(), rested.stack_pointer());
}

fn suspended(source: &str) -> (Driven<WasmRunner>, Vec<(CallId, Request)>) {
  let mut runner = clocked(0);
  runner.start(source).expect("start");
  let pending = runner.pending(&[]);

  (runner, pending)
}

const DETACHED: &str = r#"
  let seen = 0;
  (async () => { await call("bg", {}); seen = 1; })();
  const first = await call("fg", {});
  [first, seen];
"#;

#[test]
fn module_top_level_await() {
  let mut runner = clocked(0);
  runner
    .define_module(
      "slow:config",
      r#"
      export const value = await call("load", {});
      export const doubled = value + value;
      "#,
      "",
    )
    .expect("define");
  runner
    .start(r#"const { value, doubled } = await import("slow:config"); [value, doubled];"#)
    .expect("start");

  let pending = runner.pending(&[]);
  assert_eq!(pending.len(), 1);
  assert_eq!(name_of(&pending[0]), "load");

  assert_eq!(
    runner
      .tick(&[Completion::ok(pending[0].0, reply("21"))])
      .expect("second tick"),
    done("[21,42]")
  );
}

#[test]
fn shared_promises_call_once() {
  let (mut runner, pending) = suspended(
    r#"
    const shared = call("once", {});
    const a = await shared;
    const b = await shared;
    [a, b];
    "#,
  );

  assert_eq!(pending.len(), 1);
  assert_eq!(
    runner
      .tick(&[Completion::ok(pending[0].0, reply("7"))])
      .expect("second tick"),
    done("[7,7]")
  );
}

#[test]
fn detached_work_keeps_running() {
  let (mut runner, pending) = suspended(DETACHED);
  assert_eq!(pending.len(), 2);

  let resolutions = pending
    .iter()
    .map(|call| Completion::ok(call.0, reply(r#""R""#)))
    .collect::<Vec<_>>();
  assert_eq!(
    runner.tick(&resolutions).expect("second tick"),
    done(r#"["R",1]"#)
  );
}

#[test]
fn results_abandon_detached_work() {
  let (mut runner, pending) = suspended(DETACHED);
  let foreground = pending
    .iter()
    .find(|call| name_of(call) == "fg")
    .expect("a foreground call");

  assert_eq!(
    runner
      .tick(&[Completion::ok(foreground.0, reply(r#""R""#))])
      .expect("second tick"),
    done(r#"["R",0]"#)
  );
}

#[test]
fn never_settling_promises_ignored() {
  let mut runner = clocked(0);
  runner
    .start(
      r#"
      const never = new Promise(() => {});
      (async () => { await never; })();
      "done";
      "#,
    )
    .expect("start");

  assert_eq!(runner.tick(&[]).expect("tick"), done(r#""done""#));
}

#[test]
fn unawaited_calls_are_dropped() {
  let mut runner = clocked(0);
  runner
    .start(r#"(async () => { await call("bg", {}); })(); "immediate";"#)
    .expect("start");

  assert_eq!(runner.tick(&[]).expect("tick"), done(r#""immediate""#));
}

#[test]
fn detached_rejections_are_reported() {
  let (mut runner, pending) = suspended(
    r#"
    (async () => { throw new Error("background boom"); })();
    await call("fg", {});
    "survived";
    "#,
  );

  match runner
    .tick(&[Completion::ok(
      pending[0].0,
      Reply::Json(Value::Null.into()),
    )])
    .expect("second tick")
  {
    Transition::Exited(Exit::Failed(message)) => {
      assert!(message.contains("background boom"), "{message}");
    }
    other => panic!("expected a failure, got {other:?}"),
  }
}

#[test]
fn late_handlers_clear_rejections() {
  let (mut runner, pending) = suspended(
    r#"
    const late = call("late", {});
    await call("fg", {});
    try { await late; } catch (error) { }
    "survived";
    "#,
  );

  let late = pending
    .iter()
    .find(|call| name_of(call) == "late")
    .expect("late");
  let foreground = pending
    .iter()
    .find(|call| name_of(call) == "fg")
    .expect("fg");

  assert_eq!(
    runner
      .tick(&[Completion::err(late.0, SysError::io("late boom"))])
      .expect("second tick"),
    Transition::Idle { wake_at: None }
  );
  assert_eq!(
    runner
      .tick(&[Completion::ok(
        foreground.0,
        Reply::Json(Value::Null.into())
      )])
      .expect("third tick"),
    done(r#""survived""#)
  );
}

fn snapshot_of(source: &str) -> pocket_wasmtime::Snapshot {
  let mut runner = limited(pocket_abi::Limits::default());
  runner.start(source).expect("start");
  runner.tick(&[]).expect("tick");

  runner.snapshot().expect("snapshot")
}

#[test]
fn snapshots_encode_as_bytes() {
  let snapshot = snapshot_of(
    "globalThis.rows = Array.from({ length: 20000 }, (_, i) => i); rows.length",
  );
  let encoded = snapshot.encode().expect("encode");

  assert!(
    encoded.len() > snapshot.len() && encoded.len() < snapshot.len() + 128,
    "wire {} for a heap of {}",
    encoded.len(),
    snapshot.len()
  );
  assert_eq!(
    pocket_wasmtime::Snapshot::decode(&encoded).expect("decode"),
    snapshot
  );
}

#[test]
fn snapshots_encode_straight_from_memory_in_the_same_format() {
  let mut runner = limited(pocket_abi::Limits::default());
  runner
    .start("globalThis.bytes = Uint8Array.from({ length: 10000 }, (_, i) => i % 251)")
    .expect("start");
  runner.tick(&[]).expect("tick");

  let snapshot = runner.snapshot().expect("snapshot");
  let direct = runner.encode_snapshot().expect("encode from memory");
  assert_eq!(direct, snapshot.encode().expect("encode the copy"));
  assert_eq!(
    pocket_wasmtime::Snapshot::decode(&direct).expect("decode"),
    snapshot
  );
}

#[test]
fn foreign_snapshots_are_rejected() {
  let mut encoded = snapshot_of("1 + 1").encode().expect("encode");
  encoded[12] ^= 0xff;

  let error = pocket_wasmtime::Snapshot::decode(&encoded).expect_err("foreign engine");
  assert!(
    error.message.contains("different engine build"),
    "{error:?}"
  );
}

#[test]
fn malformed_snapshots_are_rejected() {
  let encoded = snapshot_of("1 + 1").encode().expect("encode");

  let mut alien = encoded.clone();
  alien[0] = b'X';
  assert!(
    pocket_wasmtime::Snapshot::decode(&alien)
      .expect_err("magic")
      .message
      .contains("not a tick snapshot")
  );

  let mut ancient = encoded.clone();
  ancient[6] = 9;
  assert!(
    pocket_wasmtime::Snapshot::decode(&ancient)
      .expect_err("version")
      .message
      .contains("version 9")
  );

  assert!(
    pocket_wasmtime::Snapshot::decode(&encoded[..encoded.len() - 1])
      .expect_err("truncated")
      .message
      .contains("carries")
  );

  assert!(
    pocket_wasmtime::Snapshot::decode(&[1, 2, 3])
      .expect_err("stub")
      .message
      .contains("too short")
  );
}

#[test]
fn restore_checks_the_preopens() {
  let mut mounted = packaged();
  let snapshot = mounted.snapshot().expect("snapshot");
  assert_eq!(snapshot.preopens().len(), 1);

  let error = limited(pocket_abi::Limits::default())
    .restore(&snapshot)
    .expect_err("preopens");
  assert!(error.message.contains("preopens"), "{error:?}");
}

#[test]
fn restore_checks_the_limits() {
  let plain = pocket_abi::Limits {
    zero_on_free: false,
    ..pocket_abi::Limits::default()
  };
  let snapshot = limited(plain).snapshot().expect("snapshot");

  let zeroing = pocket_abi::Limits {
    zero_on_free: true,
    ..pocket_abi::Limits::default()
  };
  let error = limited(zeroing).restore(&snapshot).expect_err("limits");

  assert!(error.message.contains("zero_on_free"), "{error:?}");
}

#[test]
fn modules_written_by_the_guest_are_importable() {
  let sandbox = Sandbox::builder().build().expect("sandbox");

  let exit = sandboxed(
    &sandbox,
    r#"
    const fs = await import("node:fs");
    fs.mkdirSync("/generated", { recursive: true });
    fs.writeFileSync("/generated/answer.mjs", "export const answer = 6 * 7;");
    const { answer } = await import("/generated/answer.mjs");
    answer;
    "#,
  );

  assert_eq!(exit, Exit::Done("42".to_owned()));
}

#[test]
fn a_failed_invocation_leaves_no_files_after_abort() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  sandbox.commit().expect("baseline");

  let exit = sandboxed(
    &sandbox,
    r#"
    const fs = await import("node:fs");
    fs.writeFileSync("/report.md", "half written");
    throw new Error("tool failed");
    "#,
  );
  assert!(
    matches!(exit, Exit::Failed(ref message) if message.contains("tool failed")),
    "{exit:?}"
  );

  sandbox.abort().expect("abort");
  let error = sandbox
    .request(Request::Stat {
      path: "/report.md".into(),
      follow: true,
    })
    .expect_err("discarded");
  assert_eq!(error.errno, pocket_abi::Errno::Enoent);
}

#[test]
fn the_engine_provides_every_module_it_lists_as_builtin() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let names = serde_json::to_string(pocket_abi::engine::BUILTIN_MODULES).expect("json");
  let exit = sandboxed(
    &sandbox,
    &format!(
      r#"
      const names = {names};
      for (const name of names) {{
        await import(name);
        await import("node:" + name);
      }}
      names.length;
      "#
    ),
  );
  assert_eq!(
    exit,
    Exit::Done(pocket_abi::engine::BUILTIN_MODULES.len().to_string())
  );
}
