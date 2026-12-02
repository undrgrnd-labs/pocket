//! The engine's tick protocol, driven one tick at a time.

use pocket_abi::testing::{Driven, Queue};
use pocket_abi::{
  CallId, Completion, Errno, ErrorKind, Exit, Reply, Request, Runner, SysError,
  Transition,
};
use pocket_wasmtime::WasmRunner;
use serde_json::{Value, json};

fn start(source: &str) -> Driven<WasmRunner> {
  let queue = Queue::new();
  let calls = queue.calls();
  let mut runner = Driven::new(WasmRunner::new(Box::new(queue)).expect("runtime"), calls);
  runner.start(source).expect("start");
  runner
}

fn arguments(request: &Request) -> Value {
  match request {
    Request::Call { arguments, .. } => arguments.to_value().expect("arguments are JSON"),
    other => panic!("expected a host call, got {other:?}"),
  }
}

fn answer((id, request): &(CallId, Request)) -> Completion {
  Completion::ok(
    *id,
    Reply::Json(json!({ "echo": arguments(request) }).into()),
  )
}

fn done(output: &str) -> Transition {
  Transition::Exited(Exit::Done(output.to_owned()))
}

#[test]
fn synchronous_source_finishes_immediately() {
  let mut runner = start("1 + 1");

  assert_eq!(runner.tick(&[]).expect("tick"), done("2"));
}

#[test]
fn await_suspends_until_resolved() {
  let mut runner = start(r#"const r = await call("fetch", { page: 1 }); r.echo.page"#);

  let pending = runner.pending(&[]);
  assert_eq!(
    pending,
    vec![(
      1,
      Request::Call {
        name: "fetch".to_owned(),
        arguments: json!({ "page": 1 }).into(),
        effect: None,
      }
    )]
  );

  assert_eq!(
    runner.tick(&[answer(&pending[0])]).expect("second tick"),
    done("1")
  );
}

#[test]
fn promise_all_batches_calls() {
  let mut runner = start(
    r#"
    const pages = await Promise.all([1, 2, 3].map((page) => call("fetch", { page })));
    pages.map((page) => page.echo.page);
    "#,
  );

  let pending = runner.pending(&[]);
  assert_eq!(
    pending.iter().map(|(id, _)| *id).collect::<Vec<_>>(),
    [1, 2, 3]
  );

  let completions = pending.iter().map(answer).collect::<Vec<_>>();
  assert_eq!(
    runner.tick(&completions).expect("second tick"),
    done("[1,2,3]")
  );
}

#[test]
fn sequential_awaits_step_separately() {
  let mut runner = start(
    r#"
    const first = await call("fetch", { page: 1 });
    const second = await call("fetch", { page: first.echo.page + 1 });
    second.echo.page;
    "#,
  );

  let first = runner.pending(&[]);
  assert_eq!(first.len(), 1);

  let second = runner.pending(&[answer(&first[0])]);
  assert_eq!(arguments(&second[0].1), json!({ "page": 2 }));

  assert_eq!(
    runner.tick(&[answer(&second[0])]).expect("third tick"),
    done("2")
  );
}

#[test]
fn rejected_call_carries_its_errno() {
  let mut runner = start(
    r#"
    try {
      await call("fetch", {});
      "unreachable";
    } catch (error) {
      [error.code, error.message];
    }
    "#,
  );

  let pending = runner.pending(&[]);
  let completion = Completion::err(pending[0].0, SysError::denied("upstream refused"));

  assert_eq!(
    runner.tick(&[completion]).expect("second tick"),
    done(r#"["EACCES","upstream refused"]"#)
  );
}

#[test]
fn uncaught_rejection_fails_entrypoint() {
  let mut runner = start(r#"await call("fetch", {})"#);

  let pending = runner.pending(&[]);
  let completion = Completion::err(pending[0].0, SysError::io("upstream refused"));

  match runner.tick(&[completion]).expect("second tick") {
    Transition::Exited(Exit::Failed(message)) => {
      assert!(message.contains("upstream refused"));
    }
    other => panic!("expected a failure, got {other:?}"),
  }
}

#[test]
fn an_unhandled_rejection_fails_a_settled_result_despite_pending_timers() {
  let mut runner = start(
    r#"
    Promise.reject(new Error("lost"));
    setTimeout(() => {}, 60_000);
    42;
    "#,
  );

  match runner.tick(&[]).expect("tick") {
    Transition::Exited(Exit::Failed(message)) => {
      assert!(message.contains("lost"), "{message}");
    }
    other => panic!("expected a failure, got {other:?}"),
  }
}

#[test]
fn state_survives_across_ticks() {
  let mut runner = start(
    r#"
    const seen = [];
    for (const page of [1, 2]) {
      const result = await call("fetch", { page });
      seen.push(result.echo.page);
    }
    seen.join(",");
    "#,
  );

  let mut completions = Vec::new();
  loop {
    let (transition, pending) = runner.tick_calls(&completions);
    if pending.is_empty() {
      assert_eq!(transition, done(r#""1,2""#));
      break;
    }
    completions = pending.iter().map(answer).collect();
  }
}

#[test]
fn unsettled_promise_reports_stalled() {
  let mut runner = start("await new Promise(() => {})");

  assert_eq!(
    runner.tick(&[]).expect_err("stalled").kind,
    ErrorKind::Stalled
  );
}

#[test]
fn tick_before_start_fails() {
  let mut runner = WasmRunner::new(Box::new(Queue::new())).expect("runtime");

  assert_eq!(
    runner.tick(&[]).expect_err("not started").kind,
    ErrorKind::NotStarted
  );
}

#[test]
fn llrt_path_import_resolves() {
  let mut runner = start(
    r#"
    const { join } = await import("path");
    join("bundles", "acme", "index.mjs");
    "#,
  );

  assert_eq!(
    runner.tick(&[]).expect("tick"),
    done(r#""bundles/acme/index.mjs""#)
  );
}

#[test]
fn set_timeout_idles_until_due() {
  let mut runner = start(
    r#"
    await new Promise((resolve) => setTimeout(resolve, 60));
    "slept";
    "#,
  );

  let Transition::Idle {
    wake_at: Some(wake_at),
  } = runner.tick(&[]).expect("first tick")
  else {
    panic!("expected the runner to idle with a wake time");
  };
  let now = std::time::SystemTime::now()
    .duration_since(std::time::UNIX_EPOCH)
    .expect("clock")
    .as_millis();
  assert!(u128::from(wake_at.as_millis()) > now);

  std::thread::sleep(std::time::Duration::from_millis(70));
  assert_eq!(runner.tick(&[]).expect("second tick"), done(r#""slept""#));
}

#[test]
fn zero_delay_timer_stays_inline() {
  let mut runner = start(
    r#"
    await new Promise((resolve) => setTimeout(resolve, 0));
    "inline";
    "#,
  );

  assert_eq!(runner.tick(&[]).expect("tick"), done(r#""inline""#));
}

#[test]
fn cleared_timer_never_fires() {
  let mut runner = start(
    r#"
    let fired = false;
    const id = setTimeout(() => { fired = true; }, 0);
    clearTimeout(id);
    await call("fetch", {});
    fired;
    "#,
  );

  let pending = runner.pending(&[]);
  assert_eq!(
    runner.tick(&[answer(&pending[0])]).expect("second tick"),
    done("false")
  );
}

#[test]
fn partial_resolution_waits() {
  let mut runner = start(
    r#"
    const pages = await Promise.all([1, 2].map((page) => call("fetch", { page })));
    pages.length;
    "#,
  );

  let pending = runner.pending(&[]);
  assert_eq!(pending.len(), 2);

  assert_eq!(
    runner.tick(&[answer(&pending[0])]).expect("second tick"),
    Transition::Idle { wake_at: None }
  );
  assert_eq!(
    runner.tick(&[answer(&pending[1])]).expect("third tick"),
    done("2")
  );
}

#[test]
fn async_file_reads_surface_as_typed_requests() {
  let mut runner = start(
    r#"
    const { readFile } = await import("node:fs/promises");
    await readFile("/notes.txt", "utf8");
    "#,
  );

  let pending = runner.pending(&[]);
  assert_eq!(pending.len(), 1);
  let (id, request) = &pending[0];
  assert_eq!(request.opcode(), 0x010C);
  assert!(matches!(request, Request::ReadFile { path, .. } if path.path == "/notes.txt"));

  let completion = Completion::ok(*id, Reply::Bytes(b"hello".to_vec()));
  assert_eq!(
    runner.tick(&[completion]).expect("second tick"),
    done(r#""hello""#)
  );
}

#[test]
fn controls_surface_as_typed_requests() {
  let mut runner = start(
    r#"
    const { control } = await import("node:fs/promises");
    await control("/repo", "git.commit.message", "Land the parser");
    "#,
  );

  let pending = runner.pending(&[]);
  assert_eq!(pending.len(), 1);
  let (id, request) = &pending[0];
  assert_eq!(request.opcode(), 0x0110);
  assert_eq!(
    request,
    &Request::Control {
      path: "/repo".into(),
      name: "git.commit.message".to_owned(),
      value: Some(json!("Land the parser").into()),
    }
  );

  let completion = Completion::ok(*id, Reply::Json(json!("Land the parser").into()));
  assert_eq!(
    runner.tick(&[completion]).expect("second tick"),
    done(r#""Land the parser""#)
  );
}

#[test]
fn reading_a_control_sends_no_value() {
  let mut runner = start(
    r#"
    const { control } = await import("node:fs/promises");
    await control("/repo", "git.head");
    "#,
  );

  let pending = runner.pending(&[]);
  assert!(matches!(
    &pending[0].1,
    Request::Control { value: None, .. }
  ));
}

#[test]
fn fetch_surfaces_as_a_typed_request() {
  let mut runner = start(
    r#"
    const response = await fetch("https://example.com/items", { method: "post", body: "{}" });
    [response.status, await response.text()];
    "#,
  );

  let pending = runner.pending(&[]);
  let (id, request) = &pending[0];
  match request {
    Request::Fetch { method, url, .. } => {
      assert_eq!(method, "POST");
      assert_eq!(url, "https://example.com/items");
    }
    other => panic!("expected a fetch, got {other:?}"),
  }

  let completion = Completion::ok(
    *id,
    Reply::Response {
      status: 201,
      headers: vec![("content-type".to_owned(), "text/plain".to_owned())],
      body: b"made".to_vec(),
    },
  );
  assert_eq!(
    runner.tick(&[completion]).expect("second tick"),
    done(r#"[201,"made"]"#)
  );
}

#[test]
fn sync_calls_without_a_kernel_backend_fail_with_enosys() {
  let mut runner = start(
    r#"
    const fs = await import("node:fs");
    let code = "unreachable";
    try {
      fs.readFileSync("/notes.txt");
    } catch (error) {
      code = error.code;
    }
    code;
    "#,
  );

  assert_eq!(
    runner.tick(&[]).expect("tick"),
    done(&format!(r#""{}""#, Errno::Enosys.name()))
  );
}

#[test]
fn runners_move_between_threads_between_ticks() {
  let mut runner = start(
    r#"
    const first = await call("first", { n: 1 });
    const second = await call("second", { n: 2 });
    first.echo.n + second.echo.n;
    "#,
  );
  let pending = runner.pending(&[]);

  let (mut runner, pending) = std::thread::spawn(move || {
    let next = runner.pending(&[answer(&pending[0])]);
    (runner, next)
  })
  .join()
  .expect("thread");

  let last = std::thread::spawn(move || runner.tick(&[answer(&pending[0])]))
    .join()
    .expect("thread")
    .expect("third tick");
  assert_eq!(last, done("3"));
}

#[test]
fn runners_on_one_thread_keep_their_own_kernels() {
  let mut left = start(r#"const r = await call("left", {}); "left done""#);
  let mut right = start(r#"const r = await call("right", {}); "right done""#);

  let left_calls = left.pending(&[]);
  let right_calls = right.pending(&[]);
  let name = |calls: &[(CallId, Request)]| match &calls[0].1 {
    Request::Call { name, .. } => name.clone(),
    other => panic!("{other:?}"),
  };
  assert_eq!(name(&left_calls), "left");
  assert_eq!(name(&right_calls), "right");
  assert_eq!(
    left.tick(&[answer(&left_calls[0])]).expect("left"),
    done(r#""left done""#)
  );
  assert_eq!(
    right.tick(&[answer(&right_calls[0])]).expect("right"),
    done(r#""right done""#)
  );
}

fn committed_failure() -> SysError {
  pocket_abi::TransactionOutcome::Committed {
    context: "guest".into(),
    generation: 9,
    recovery: vec![pocket_abi::RecoveryIssue {
      action: pocket_abi::RecoveryAction::Checkout,
      error: SysError::io("injected checkout failure"),
    }],
  }
  .into_error(Errno::Eio)
}

#[test]
fn caught_guest_errors_preserve_transaction_outcomes() {
  let mut runner =
    start(r#"try { await call("commit", {}); } catch (error) { error.transaction; }"#);
  let pending = runner.pending(&[]);
  let error = committed_failure();
  let expected = serde_json::to_value(&error.transaction).unwrap();
  let completion = Completion::err(pending[0].0, error);
  let Transition::Exited(Exit::Done(output)) = runner.tick(&[completion]).unwrap() else {
    panic!("guest result");
  };
  assert_eq!(serde_json::from_str::<Value>(&output).unwrap(), expected);
}

#[test]
fn uncaught_guest_errors_preserve_transaction_outcomes() {
  for source in [
    r#"await call("commit", {});"#,
    r#"call("commit", {}); await new Promise(() => {});"#,
    r#"let failure; try { await call("commit", {}); } catch (error) { failure = error; } setTimeout(() => { throw failure; }, 0); await new Promise(() => {});"#,
  ] {
    let mut runner = start(source);
    let pending = runner.pending(&[]);
    let original = committed_failure();
    let completion = Completion::err(pending[0].0, original.clone());
    let error = runner
      .tick(&[completion])
      .expect_err("uncaught transaction failure");
    assert_eq!(error.errno(), Some(Errno::Eio));
    assert_eq!(error.transaction, original.transaction);
  }
}

#[test]
fn malformed_syscall_transaction_metadata_is_rejected() {
  let mut runner = start(r#"await call("commit", {});"#);
  let pending = runner.pending(&[]);
  let invalid = pocket_abi::TransactionOutcome::Committed {
    context: "invalid".into(),
    generation: 1,
    recovery: Vec::new(),
  }
  .into_error(Errno::Eio);
  let error = runner
    .tick(&[Completion::err(pending[0].0, invalid)])
    .expect_err("invalid outcome");
  assert_eq!(error.kind, ErrorKind::Payload);
}

#[test]
fn application_transaction_fields_do_not_change_guest_failure_semantics() {
  for source in [
    r#"const error = new Error("business failure"); error.transaction = { order: 42 }; throw error;"#,
    r#"const error = new Error("business failure"); Object.defineProperty(error, "transaction", { get() { throw new Error("getter ran"); } }); throw error;"#,
    r#"Promise.reject(Object.assign(new Error("business failure"), { transaction: { order: 42 } })); await new Promise(() => {});"#,
    r#"setTimeout(() => { throw Object.assign(new Error("business failure"), { transaction: { order: 42 } }); }, 0); await new Promise(() => {});"#,
  ] {
    let mut runner = start(source);
    let Transition::Exited(Exit::Failed(message)) =
      runner.tick(&[]).expect("settled failure")
    else {
      panic!("application error should fail the guest");
    };
    assert!(message.contains("business failure"), "{message}");
  }
}

#[test]
fn throwing_exception_getters_do_not_derail_guest_settlement() {
  for source in [
    r#"const error = new Error("business failure"); Object.defineProperty(error, "stack", { get() { throw new Error("getter ran"); } }); throw error;"#,
    r#"throw { toString() { throw new Error("getter ran"); } };"#,
    r#"({ toJSON() { const error = new Error("conversion failed"); Object.defineProperty(error, "message", { get() { throw new Error("getter ran"); } }); throw error; } });"#,
  ] {
    let mut runner = start(source);
    let Transition::Exited(Exit::Failed(message)) =
      runner.tick(&[]).expect("settled failure")
    else {
      panic!("unprintable error should fail the guest");
    };
    assert!(message.contains("could not be described"), "{message}");
  }
}

#[test]
fn rethrown_syscall_errors_retain_their_original_transaction_outcomes() {
  for source in [
    r#"try { await call("commit", {}); } catch (error) { error.transaction.generation = 999; error.transaction.status = "linked"; error.transaction.recovery[0].error.message = "replaced"; error.errno = "ESTALE"; throw error; }"#,
    r#"try { await call("commit", {}); } catch (error) { delete error.transaction; throw error; }"#,
    r#"try { await call("commit", {}); } catch (error) { Object.defineProperty(error, "transaction", { get() { throw new Error("getter ran"); } }); Object.defineProperty(error, "message", { get() { throw new Error("getter ran"); } }); throw error; }"#,
    r#"let original; try { await call("commit", {}); } catch (error) { original = error; } ({ toJSON() { throw original; } });"#,
  ] {
    let mut runner = start(source);
    let pending = runner.pending(&[]);
    let original = committed_failure();
    let error = runner
      .tick(&[Completion::err(pending[0].0, original.clone())])
      .expect_err("original transaction outcome");
    assert_eq!(error.errno(), Some(original.errno));
    assert_eq!(error.transaction, original.transaction);
  }
}

#[test]
fn copied_syscall_properties_do_not_brand_an_application_error() {
  let mut runner = start(
    r#"try { await call("commit", {}); } catch (error) { throw Object.assign(new Error("copied failure"), error); }"#,
  );
  let pending = runner.pending(&[]);
  let Transition::Exited(Exit::Failed(message)) = runner
    .tick(&[Completion::err(pending[0].0, committed_failure())])
    .expect("application failure")
  else {
    panic!("copied properties should not create a transaction outcome");
  };
  assert!(message.contains("copied failure"), "{message}");
}
