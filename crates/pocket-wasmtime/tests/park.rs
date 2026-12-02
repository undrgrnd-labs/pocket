use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pocket_abi::testing::{Driven, Queue};
use pocket_abi::{
  Completion, Errno, Exit, Limits, Reply, Request, Runner, SysError, Timestamp,
  Transition,
};
use pocket_sandbox::{KernelState, ProcessImage, Sandbox, Verdict};
use pocket_wasmtime::{WasmRunner, WasmSlice};
use serde_json::{Value, json};

const PAUSED: &str = r#"
  globalThis.state = Array.from({ length: 200 }, (_, i) => ({ i, label: `item-${i}` }));
  const reply = await call("pause", {});
  `${state.length}:${state[199].label}:${reply.resumed}`;
"#;

#[test]
fn a_parked_engine_resumes_on_another_thread() {
  let queue = Queue::new();
  let calls = queue.calls();
  let mut runner = Driven::new(WasmRunner::new(Box::new(queue)).expect("runner"), calls);
  runner.start(PAUSED).expect("start");
  let pending = runner.pending(&[]);
  let raw = runner.snapshot().expect("snapshot").len();
  let image = runner.park().expect("park");
  drop(runner);
  assert!(
    image.len() * 8 < raw,
    "park image {} vs raw {raw}",
    image.len()
  );

  let call = pending[0].0;
  let exit = std::thread::spawn(move || {
    let mut runner =
      WasmRunner::unpark(Box::new(Queue::new()), Limits::default(), None, &image)
        .expect("unpark");
    runner.tick(&[Completion::ok(
      call,
      Reply::Json(json!({ "resumed": true }).into()),
    )])
  })
  .join()
  .expect("thread")
  .expect("tick");
  assert_eq!(
    exit,
    Transition::Exited(Exit::Done(r#""200:item-199:true""#.to_owned()))
  );
}

fn finish(mut slice: WasmSlice) -> (WasmRunner, Transition) {
  loop {
    match slice {
      WasmSlice::Suspended(ticking) | WasmSlice::Blocked(ticking) => {
        slice = ticking.resume();
      }
      WasmSlice::Done(runner, result) => return (runner, result.expect("tick")),
    }
  }
}

fn kernel(sandbox: &Sandbox) -> KernelState {
  sandbox
    .draft(vec![ProcessImage::root("engine")])
    .expect("capture descriptors")
    .kernel
    .expect("kernel state")
}

fn descriptors(sandbox: &Sandbox) -> usize {
  kernel(sandbox).processes[0].fds.len()
}

fn repeated_unpark(fuel_per_slice: Option<u64>) {
  let sandbox = Sandbox::builder()
    .virtual_time(Timestamp::ZERO)
    .build()
    .expect("sandbox");
  let mut runner = match fuel_per_slice {
    Some(fuel) => WasmRunner::sliced(Box::new(sandbox.root()), Limits::default(), fuel),
    None => WasmRunner::new(Box::new(sandbox.root())),
  }
  .expect("runner");
  runner
    .launch(
      r#"
      const fs = await import("node:fs");
      fs.writeFileSync("/note.txt", "preserved");
      const fd = fs.openSync("/note.txt", "r");
      for (let i = 0; i < 256; i++) {
        await new Promise(resolve => setTimeout(resolve, 1));
        if (fs.fstatSync(fd).size !== 9) throw new Error("lost open file");
      }
      fs.closeSync(fd);
      fs.readFileSync("/note.txt", "utf8");
      "#,
    )
    .expect("launch");
  let (mut runner, mut transition) = finish(runner.slice(Vec::new()));
  assert_eq!(descriptors(&sandbox), 5);

  for cycle in 0..256 {
    let Transition::Idle { wake_at } = transition else {
      panic!("expected timer at cycle {cycle}, got {transition:?}");
    };
    let image = runner.park().expect("park");
    drop(runner);
    runner = WasmRunner::unpark(
      Box::new(sandbox.root()),
      Limits::default(),
      fuel_per_slice,
      &image,
    )
    .expect("unpark");
    assert_eq!(descriptors(&sandbox), 5, "cycle {cycle}");
    let completions = sandbox.root().wait(wake_at);
    (runner, transition) = finish(runner.slice(completions));
  }

  assert_eq!(
    transition,
    Transition::Exited(Exit::Done(r#""preserved""#.to_owned()))
  );
  assert_eq!(descriptors(&sandbox), 3);
}

#[test]
fn repeated_unpark_preserves_live_process_descriptors() {
  repeated_unpark(None);
}

#[test]
fn repeated_sliced_unpark_preserves_live_process_descriptors() {
  repeated_unpark(Some(2_000_000));
}

#[test]
fn unpark_does_not_initialize_or_mutate_the_live_kernel() {
  let requests = Arc::new(AtomicUsize::new(0));
  let observed = Arc::clone(&requests);
  let sandbox = Sandbox::builder()
    .virtual_time(Timestamp::ZERO)
    .seed(42)
    .policy(move |_: &Request| {
      observed.fetch_add(1, Ordering::SeqCst);
      Verdict::Allow
    })
    .build()
    .expect("sandbox");
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("runner");
  let image = runner.park().expect("park");
  drop(runner);
  let before = kernel(&sandbox);
  let boot_requests = requests.load(Ordering::SeqCst);
  assert!(boot_requests > 0);

  let mut malformed = image.clone();
  let header = u32::from_le_bytes(image[40..44].try_into().expect("header length"));
  let first_page = 44 + header as usize + 12;
  malformed[first_page..first_page + 4].copy_from_slice(&u32::MAX.to_le_bytes());
  let error = WasmRunner::unpark(
    Box::new(sandbox.root()),
    Limits::default(),
    None,
    &malformed,
  )
  .expect_err("malformed page index");
  assert!(error.message.contains("page outside memory"), "{error}");
  assert_eq!(requests.load(Ordering::SeqCst), boot_requests);
  assert_eq!(kernel(&sandbox), before);

  let mut runner =
    WasmRunner::unpark(Box::new(sandbox.root()), Limits::default(), None, &image)
      .expect("unpark");
  assert_eq!(requests.load(Ordering::SeqCst), boot_requests);
  assert_eq!(kernel(&sandbox), before);
  runner.start("1 + 1").expect("start");
  assert_eq!(
    runner.tick(&[]).expect("tick"),
    Transition::Exited(Exit::Done("2".to_owned()))
  );
  assert_eq!(descriptors(&sandbox), 3);
}

#[test]
fn fresh_engines_still_report_preopen_failures() {
  let sandbox = Sandbox::builder()
    .policy(|request: &Request| match request {
      Request::Open { .. } => Verdict::Deny(SysError::new(Errno::Eacces, "root denied")),
      _ => Verdict::Allow,
    })
    .build()
    .expect("sandbox");
  let mut runner = WasmRunner::new(Box::new(Queue::new())).expect("runner");
  let snapshot = runner.snapshot().expect("snapshot");
  for result in [
    WasmRunner::new(Box::new(sandbox.root())),
    WasmRunner::sliced(Box::new(sandbox.root()), Limits::default(), 2_000_000),
    WasmRunner::from_snapshot(Box::new(sandbox.root()), Limits::default(), &snapshot),
  ] {
    let error = result.expect_err("preopen failure");
    assert_eq!(error.errno(), Some(Errno::Eacces), "{error}");
    assert!(error.message.contains("root denied"), "{error}");
  }
  assert_eq!(descriptors(&sandbox), 3);
}

#[test]
fn a_sliced_engine_parks_while_a_timer_is_pending() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let mut runner =
    WasmRunner::sliced(Box::new(sandbox.root()), Limits::default(), 2_000_000)
      .expect("runner");
  runner
    .launch(
      r#"
      const fs = await import("node:fs");
      fs.writeFileSync("/note.txt", "before");
      let spin = 0;
      for (let i = 0; i < 200000; i++) spin += i % 7;
      await new Promise((resolve) => setTimeout(resolve, 20));
      [fs.readFileSync("/note.txt", "utf8"), spin];
      "#,
    )
    .expect("launch");

  let (mut runner, mut transition) = finish(runner.slice(Vec::new()));
  while let Transition::Idle {
    wake_at: Some(Timestamp::ZERO),
  } = transition
  {
    (runner, transition) = finish(runner.slice(Vec::new()));
  }
  let Transition::Idle { wake_at } = transition else {
    panic!("expected a timer wait, got {transition:?}");
  };
  let image = runner.park().expect("park");
  drop(runner);

  let completions = sandbox.root().wait(wake_at);
  let runner = WasmRunner::unpark(
    Box::new(sandbox.root()),
    Limits::default(),
    Some(2_000_000),
    &image,
  )
  .expect("unpark");
  let (_, transition) = finish(runner.slice(completions));
  let mut spin = 0_u64;
  for i in 0..200_000_u64 {
    spin += i % 7;
  }
  assert_eq!(
    transition,
    Transition::Exited(Exit::Done(format!(r#"["before",{spin}]"#)))
  );
}

#[test]
fn corrupted_or_mismatched_images_are_rejected() {
  let mut runner = WasmRunner::new(Box::new(Queue::new())).expect("runner");
  runner.start(PAUSED).expect("start");
  runner.tick(&[]).expect("tick");
  let image = runner.park().expect("park");

  let mut bad = image.clone();
  bad[0] = b'X';
  assert!(
    WasmRunner::unpark(Box::new(Queue::new()), Limits::default(), None, &bad).is_err()
  );

  let mut truncated = image.clone();
  truncated.truncate(image.len() - 16);
  assert!(
    WasmRunner::unpark(Box::new(Queue::new()), Limits::default(), None, &truncated)
      .is_err()
  );

  let other = Limits {
    quickjs_heap_bytes: 64 * 1024 * 1024,
    ..Limits::default()
  };
  let error = WasmRunner::unpark(Box::new(Queue::new()), other, None, &image)
    .expect_err("different limits");
  assert!(error.message.contains("base"), "{error:?}");
  let _: Value = json!(null);
}

/// A park image of a paused engine, and the offsets of its memory length
/// (u64) and page count (u32).
fn image() -> (Vec<u8>, usize) {
  let mut runner = WasmRunner::new(Box::new(Queue::new())).expect("runner");
  runner.start(PAUSED).expect("start");
  runner.tick(&[]).expect("tick");
  let image = runner.park().expect("park");
  // magic (8), base digest (32), header length (4), header, then the lengths.
  let header = u32::from_le_bytes(image[40..44].try_into().expect("four bytes"));
  (image, 44 + header as usize)
}

fn unpark(image: &[u8]) -> Result<WasmRunner, pocket_abi::Error> {
  WasmRunner::unpark(Box::new(Queue::new()), Limits::default(), None, image)
}

#[test]
fn a_park_image_claiming_more_memory_than_the_limit_is_refused() {
  let (mut image, lengths) = image();
  assert!(unpark(&image).is_ok());
  for claimed in [
    u64::MAX,
    1 << 40,
    Limits::default().wasm_memory_bytes as u64 + 1,
  ] {
    image[lengths..lengths + 8].copy_from_slice(&claimed.to_le_bytes());
    let error = unpark(&image).expect_err("refused");
    assert!(error.message.contains("malformed"), "{error:?}");
  }
}

#[test]
fn a_park_image_claiming_more_pages_than_it_holds_is_refused() {
  let (mut image, lengths) = image();
  for claimed in [u32::MAX, 1 << 24] {
    image[lengths + 8..lengths + 12].copy_from_slice(&claimed.to_le_bytes());
    let error = unpark(&image).expect_err("refused");
    assert!(error.message.contains("page count"), "{error:?}");
  }
}

/// Times `unpark` of an engine that grew its memory. Run with
/// `cargo test -p pocket-wasmtime --release --test park -- --ignored --nocapture`.
#[test]
#[ignore = "timing measurement"]
fn timing_of_unparking_an_engine_with_a_large_heap() {
  let mut runner = WasmRunner::new(Box::new(Queue::new())).expect("runner");
  runner
    .start(
      r#"
      globalThis.blob = Array.from({ length: 200_000 }, (_, i) => ({ i, label: `item-${i}` }));
      await call("pause", {});
      blob.length;
    "#,
    )
    .expect("start");
  runner.tick(&[]).expect("tick");
  let memory = runner.memory_image().len();
  let image = runner.park().expect("park");
  drop(runner);

  // The fastest of several, which a busy machine disturbs least.
  let fastest = (0..10)
    .map(|_| {
      let start = std::time::Instant::now();
      let runner =
        WasmRunner::unpark(Box::new(Queue::new()), Limits::default(), None, &image)
          .expect("unpark");
      let took = start.elapsed();
      drop(runner);
      took
    })
    .min()
    .expect("runs");
  println!(
    "unpark of {} MiB memory from a {} KiB image: {fastest:?} at best of 10",
    memory >> 20,
    image.len() >> 10,
  );
}
