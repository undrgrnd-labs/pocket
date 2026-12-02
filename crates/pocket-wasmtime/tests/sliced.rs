use pocket_abi::{Effect, Exit, Limits, Timestamp, ToolDescriptor, Transition};
use pocket_sandbox::{Caller, Host, Sandbox};
use pocket_vfs::Op;
use pocket_wasmtime::{WasmRunner, WasmSlice};
use serde_json::Value;

const FUEL_PER_SLICE: u64 = 2_000_000;

struct Echo;

impl Host for Echo {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new("echo", [Effect::Pure])]
  }

  fn call(
    &self,
    _caller: &Caller,
    _name: &str,
    arguments: pocket_sandbox::VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    let arguments = arguments.to_value().expect("arguments are JSON");
    Op::ok(arguments)
  }
}

fn sliced(sandbox: &Sandbox, source: &str, limits: Limits) -> WasmRunner {
  let mut runner =
    WasmRunner::sliced(Box::new(sandbox.root()), limits, FUEL_PER_SLICE).expect("runner");
  runner.launch(source).expect("launch");
  runner
}

fn drive(
  sandbox: &Sandbox,
  mut runner: WasmRunner,
) -> (Result<Exit, pocket_abi::Error>, u32) {
  let mut suspensions = 0;
  let mut completions = Vec::new();
  loop {
    let mut slice = runner.slice(std::mem::take(&mut completions));
    let (next, result) = loop {
      match slice {
        WasmSlice::Suspended(ticking) | WasmSlice::Blocked(ticking) => {
          suspensions += 1;
          slice = ticking.resume();
        }
        WasmSlice::Done(runner, result) => break (runner, result),
      }
    };
    runner = next;
    match result {
      Ok(Transition::Exited(exit)) => return (Ok(exit), suspensions),
      Ok(Transition::Idle { wake_at }) => completions = sandbox.root().wait(wake_at),
      Err(error) => return (Err(error), suspensions),
    }
  }
}

fn expected(rounds: u64) -> String {
  let mut total = 0_u64;
  for i in 0..rounds {
    total = (total + i * 7) % 1_000_003;
  }
  total.to_string()
}

const HEAVY: &str = "let total = 0; for (let i = 0; i < 2000000; i++) total = (total + i * 7) % 1000003; total;";

#[test]
fn heavy_launched_code_is_sliced_and_still_correct() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let (exit, suspensions) = drive(&sandbox, sliced(&sandbox, HEAVY, Limits::default()));
  assert_eq!(exit.expect("exit"), Exit::Done(expected(2_000_000)));
  assert!(suspensions > 10, "only {suspensions} suspensions");
}

#[test]
fn a_suspended_tick_moves_to_another_thread() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let slice = sliced(&sandbox, HEAVY, Limits::default()).slice(Vec::new());
  let WasmSlice::Suspended(ticking) = slice else {
    panic!("the loop should suspend");
  };
  let (runner, result) = std::thread::spawn(move || {
    let mut slice = ticking.resume();
    loop {
      match slice {
        WasmSlice::Suspended(ticking) | WasmSlice::Blocked(ticking) => {
          slice = ticking.resume();
        }
        WasmSlice::Done(runner, result) => return (runner, result),
      }
    }
  })
  .join()
  .expect("thread");
  match result.expect("tick") {
    Transition::Exited(exit) => assert_eq!(exit, Exit::Done(expected(2_000_000))),
    Transition::Idle {
      wake_at: Some(Timestamp::ZERO),
    }
    | Transition::Idle { .. } => {
      let (exit, _) = drive(&sandbox, runner);
      assert_eq!(exit.expect("exit"), Exit::Done(expected(2_000_000)));
    }
  }
}

#[test]
fn files_and_host_calls_work_through_async_imports() {
  let sandbox = Sandbox::builder().host(Echo).build().expect("sandbox");
  let source = r#"
    const fs = await import("node:fs");
    fs.writeFileSync("/data.bin", Buffer.from([1, 2, 3, 250]));
    let spin = 0;
    for (let i = 0; i < 300000; i++) spin += i % 3;
    const echoed = await call("echo", { spin });
    const bytes = Array.from(fs.readFileSync("/data.bin"));
    [echoed.spin, bytes];
  "#;
  let (exit, suspensions) = drive(&sandbox, sliced(&sandbox, source, Limits::default()));
  let mut spin = 0_u64;
  for i in 0..300_000_u64 {
    spin += i % 3;
  }
  assert_eq!(
    exit.expect("exit"),
    Exit::Done(format!("[{spin},[1,2,3,250]]"))
  );
  assert!(suspensions > 0);
}

#[test]
fn the_per_tick_fuel_quota_still_stops_runaways() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let limits = Limits {
    fuel_per_tick: 50_000_000,
    ..Limits::default()
  };
  let (exit, suspensions) = drive(&sandbox, sliced(&sandbox, "while (true) {}", limits));
  let error = exit.expect_err("runaway");
  assert_eq!(error, pocket_abi::Error::out_of_fuel());
  assert!(suspensions > 5, "only {suspensions} suspensions");
}

#[derive(Clone, Default)]
struct Latch(std::sync::Arc<std::sync::Mutex<(bool, Option<std::task::Waker>)>>);

impl Latch {
  fn open(&self) {
    let mut state = self.0.lock().expect("latch");
    state.0 = true;
    if let Some(waker) = state.1.take() {
      waker.wake();
    }
  }
}

impl Future for Latch {
  type Output = pocket_abi::SysResult<pocket_abi::Reply>;

  fn poll(
    self: std::pin::Pin<&mut Self>,
    context: &mut std::task::Context<'_>,
  ) -> std::task::Poll<Self::Output> {
    let mut state = self.0.lock().expect("latch");
    if state.0 {
      return std::task::Poll::Ready(Err(pocket_abi::SysError::not_found("delayed")));
    }
    state.1 = Some(context.waker().clone());
    std::task::Poll::Pending
  }
}

struct Delayed {
  queue: pocket_abi::testing::Queue,
  latch: Latch,
}

impl pocket_abi::Kernel for Delayed {
  fn submit(
    &mut self,
    call: pocket_abi::CallId,
    request: pocket_abi::Request,
  ) -> Option<pocket_abi::SysResult<pocket_abi::Reply>> {
    self.queue.submit(call, request)
  }

  fn block(
    &mut self,
    request: pocket_abi::Request,
  ) -> pocket_abi::SysResult<pocket_abi::Reply> {
    self.begin(request).wait()
  }

  fn begin(&mut self, request: pocket_abi::Request) -> pocket_abi::Blocked {
    if matches!(request, pocket_abi::Request::Stat { .. }) {
      return pocket_abi::Blocked::Waiting(pocket_abi::Waiting::new(self.latch.clone()));
    }
    pocket_abi::Blocked::Ready(self.queue.block(request))
  }
}

const STAT: &str = r#"
  const fs = await import("node:fs");
  let code = "none";
  try { fs.statSync("/delayed"); } catch (error) { code = error.code; }
  code;
"#;

struct Counting(std::thread::Thread, std::sync::atomic::AtomicUsize);

impl std::task::Wake for Counting {
  fn wake(self: std::sync::Arc<Self>) {
    self.1.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    self.0.unpark();
  }
}

fn delayed(latch: &Latch) -> WasmRunner {
  let kernel = Delayed {
    queue: pocket_abi::testing::Queue::new(),
    latch: latch.clone(),
  };
  let mut runner =
    WasmRunner::sliced(Box::new(kernel), Limits::default(), FUEL_PER_SLICE)
      .expect("runner");
  runner.launch(STAT).expect("launch");
  runner
}

fn settled(mut runner: WasmRunner, mut transition: Transition) -> Transition {
  while let Transition::Idle { .. } = transition {
    let mut slice = runner.slice(Vec::new());
    (runner, transition) = loop {
      match slice {
        WasmSlice::Suspended(ticking) | WasmSlice::Blocked(ticking) => {
          slice = ticking.resume();
        }
        WasmSlice::Done(runner, result) => break (runner, result.expect("tick")),
      }
    };
  }
  transition
}

#[test]
fn a_blocked_wasm_call_suspends_until_its_reply_arrives() {
  let latch = Latch::default();
  let counting = std::sync::Arc::new(Counting(
    std::thread::current(),
    std::sync::atomic::AtomicUsize::new(0),
  ));
  let waker = std::task::Waker::from(std::sync::Arc::clone(&counting));
  let mut slice = delayed(&latch).slice_with(Vec::new(), &waker);
  let mut releaser = None;
  let mut blocked = 0;
  let (runner, transition) = loop {
    match slice {
      WasmSlice::Blocked(ticking) => {
        blocked += 1;
        // Open the latch only once the call has blocked, from another thread
        // so that it's the waker that brings this one back. A thread parks
        // until unparked, so opening before this thread parks loses nothing.
        // A wake that never comes fails the test instead of hanging it.
        if releaser.is_none() {
          let opener = latch.clone();
          releaser = Some(std::thread::spawn(move || opener.open()));
        }
        let parked = std::time::Instant::now();
        std::thread::park_timeout(pocket_abi::testing::PATIENCE);
        assert!(
          parked.elapsed() < pocket_abi::testing::PATIENCE,
          "the waker never woke this thread"
        );
        slice = ticking.resume_with(&waker);
      }
      WasmSlice::Suspended(ticking) => slice = ticking.resume_with(&waker),
      WasmSlice::Done(runner, result) => break (runner, result.expect("tick")),
    }
  };
  releaser
    .expect("the call blocked")
    .join()
    .expect("releaser");
  assert_eq!(
    settled(runner, transition),
    Transition::Exited(Exit::Done(r#""ENOENT""#.to_owned()))
  );
  assert!(blocked >= 1);
  assert!(counting.1.load(std::sync::atomic::Ordering::SeqCst) >= 1);
}

fn until_blocked(mut slice: WasmSlice) -> pocket_wasmtime::WasmTicking {
  loop {
    match slice {
      WasmSlice::Suspended(ticking) => {
        slice = ticking.resume_with(std::task::Waker::noop());
      }
      WasmSlice::Blocked(ticking) => return ticking,
      WasmSlice::Done(_, result) => panic!("the stat should block, got {result:?}"),
    }
  }
}

#[test]
fn a_blocked_wasm_tick_moves_threads_and_drops_cleanly() {
  let latch = Latch::default();
  let ticking = until_blocked(delayed(&latch).slice(Vec::new()));
  assert!(ticking.is_blocked());
  let opener = latch.clone();
  let transition = std::thread::spawn(move || {
    opener.open();
    let mut slice = ticking.resume();
    loop {
      match slice {
        WasmSlice::Suspended(ticking) | WasmSlice::Blocked(ticking) => {
          slice = ticking.resume();
        }
        WasmSlice::Done(runner, result) => return settled(runner, result.expect("tick")),
      }
    }
  })
  .join()
  .expect("thread");
  assert_eq!(
    transition,
    Transition::Exited(Exit::Done(r#""ENOENT""#.to_owned()))
  );

  drop(until_blocked(delayed(&Latch::default()).slice(Vec::new())));
}
