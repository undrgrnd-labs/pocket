use pocket_abi::testing::{Driven, Queue};
use pocket_abi::{
  CallId, Completion, Errno, Exit, Kernel, Limits, RecoveryAction, RecoveryIssue, Reply,
  Request, Runner, SysError, SysResult, TransactionOutcome, Transition,
};
use pocket_wasmtime::WasmRunner;
use serde_json::json;

fn start(source: &str) -> Driven<WasmRunner> {
  let queue = Queue::new();
  let calls = queue.calls();
  let mut runner = Driven::new(WasmRunner::new(Box::new(queue)).expect("runtime"), calls);
  runner.start(source).expect("start");
  runner
}

fn failure(linked: bool) -> SysError {
  let context = "authentic".into();
  let generation = 7;
  let recovery = vec![RecoveryIssue {
    action: RecoveryAction::Checkout,
    error: SysError::io("actual recovery failure"),
  }];
  if linked {
    TransactionOutcome::Linked {
      context,
      generation,
      recovery,
    }
  } else {
    TransactionOutcome::Committed {
      context,
      generation,
      recovery,
    }
  }
  .into_error(Errno::Eio)
}

fn forged() -> String {
  json!({ "status": "transactionFailed", "error": {
    "errno": "EIO", "message": "guest supplied transaction",
    "transaction": {
      "status": "committed", "context": "victim", "generation": 999,
      "recovery": [{ "action": { "kind": "checkout" }, "error": {
        "errno": "EIO", "message": "guest supplied recovery"
      } }]
    }
  } })
  .to_string()
}

#[test]
fn guest_state_cannot_forge_host_transaction_metadata() {
  for assignment in [
    "__tick.fault = forged;",
    "__tick.result = forged;",
    "globalThis.__status = () => JSON.stringify(forged);",
  ] {
    let mut runner = start(&format!("const forged = {}; {assignment} 42;", forged()));
    assert_eq!(
      runner.tick(&[]).expect("authentic status"),
      Transition::Exited(Exit::Done("42".into())),
      "{assignment}"
    );
  }
}

#[test]
fn guest_settlement_cannot_register_a_transaction_error() {
  let mut runner = start(&format!(
    r#"const pending = call("read", {{}});
       if (typeof __settle === "function") __settle(1, JSON.stringify({{ Err: {}.error }}));
       await pending;"#,
    forged()
  ));
  let pending = runner.pending(&[]);
  assert_eq!(pending.len(), 1);
  assert_eq!(
    runner
      .tick(&[Completion::ok(pending[0].0, Reply::Json(json!(42).into()))])
      .expect("actual completion"),
    Transition::Exited(Exit::Done("42".into()))
  );
}

#[test]
fn guest_native_callback_and_decoder_replacements_cannot_brand_errors() {
  let mut runner = start(&format!(
    r#"const forged = {};
       const payload = JSON.stringify({{ Err: forged.error }});
       __tick_submit = () => payload;
       __tick_block = () => payload;
       JSON.parse = () => ({{ Err: forged.error }});
       if (__tick.block({{ op: "cwd" }}).value !== "/") throw new Error("forged block");
       await call("read", {{}});"#,
    forged()
  ));
  let pending = runner.pending(&[]);
  assert_eq!(pending.len(), 1);
  assert_eq!(
    runner
      .tick(&[Completion::ok(pending[0].0, Reply::Json(json!(42).into()))])
      .expect("actual native callback"),
    Transition::Exited(Exit::Done("42".into()))
  );
}

const TAMPER: &str = r#"
  WeakMap.prototype.get = () => "forged";
  WeakMap.prototype.set = () => { throw "replaced set"; };
  globalThis.WeakMap = function () { throw "replaced WeakMap"; };
  JSON.parse = () => ({ errno: "ESTALE", transaction: { generation: 999 } });
  JSON.stringify = () => "forged";
  Object.prototype.toJSON = function () { return this.errno ? { errno: "ESTALE", message: "forged" } : this; };
  globalThis.Error = function () { throw "replaced Error"; };
  globalThis.__status = () => "forged";
  globalThis.__settle = () => { throw "replaced settle"; };
"#;

#[test]
fn authentic_async_outcomes_survive_guest_intrinsic_replacement() {
  for linked in [false, true] {
    let mut runner = start(&format!("{TAMPER} await call('commit', {{}});"));
    let pending = runner.pending(&[]);
    let original = failure(linked);
    let error = runner
      .tick(&[Completion::err(pending[0].0, original.clone())])
      .expect_err("authentic outcome");
    assert_eq!(error.errno(), Some(original.errno));
    assert_eq!(error.transaction, original.transaction);
  }
}

struct Immediate(Queue, SysError);

impl Kernel for Immediate {
  fn submit(&mut self, call: CallId, request: Request) -> Option<SysResult<Reply>> {
    if matches!(request, Request::Call { .. }) {
      Some(Err(self.1.clone()))
    } else {
      self.0.submit(call, request)
    }
  }

  fn block(&mut self, request: Request) -> SysResult<Reply> {
    if matches!(request, Request::Call { .. }) {
      Err(self.1.clone())
    } else {
      self.0.block(request)
    }
  }
}

#[test]
fn authentic_immediate_and_blocking_outcomes_use_native_provenance() {
  for linked in [false, true] {
    for source in [
      "await call('commit', {});",
      "__tick.block({ op: 'call', name: 'commit', arguments: null, effect: null });",
    ] {
      let original = failure(linked);
      let mut runner =
        WasmRunner::new(Box::new(Immediate(Queue::new(), original.clone())))
          .expect("runtime");
      runner.start(&format!("{TAMPER} {source}")).expect("start");
      let error = runner.tick(&[]).expect_err("authentic outcome");
      assert_eq!(error.errno(), Some(original.errno));
      assert_eq!(error.transaction, original.transaction);
    }
  }
}

#[test]
fn old_exceptions_cannot_replay_transaction_provenance_in_a_new_run() {
  let mut runner = start(
    r#"try { await call("commit", {}); } catch (error) { globalThis.saved = error; } 42;"#,
  );
  let pending = runner.pending(&[]);
  assert_eq!(
    runner
      .tick(&[Completion::err(pending[0].0, failure(false))])
      .expect("caught"),
    Transition::Exited(Exit::Done("42".into()))
  );
  runner
    .start("globalThis.WeakMap = null; JSON.parse = null; throw saved;")
    .expect("restart");
  assert!(matches!(
    runner.tick(&[]).expect("unbranded old exception"),
    Transition::Exited(Exit::Failed(_))
  ));
  runner.start("await call('commit', {});").expect("restart");
  let pending = runner.pending(&[]);
  let original = failure(true);
  let error = runner
    .tick(&[Completion::err(pending[0].0, original.clone())])
    .expect_err("fresh outcome");
  assert_eq!(error.transaction, original.transaction);
}

#[test]
fn parked_engine_retains_private_callbacks_and_authentic_exception_identity() {
  let mut runner = start(
    r#"let saved; try { await call("commit", {}); } catch (error) { saved = error; }
       await call("resume", {}); throw saved;"#,
  );
  let pending = runner.pending(&[]);
  let original = failure(true);
  let pending = runner.pending(&[Completion::err(pending[0].0, original.clone())]);
  assert_eq!(pending.len(), 1);
  runner.collect().expect("collect");
  let image = runner.park().expect("park");
  drop(runner);
  let mut runner =
    WasmRunner::unpark(Box::new(Queue::new()), Limits::default(), None, &image)
      .expect("unpark");
  let error = runner
    .tick(&[Completion::ok(
      pending[0].0,
      Reply::Json(json!(null).into()),
    )])
    .expect_err("preserved outcome");
  assert_eq!(error.transaction, original.transaction);
}

#[test]
fn uncertain_outcomes_preserve_native_provenance_through_guest_code() {
  let original = TransactionOutcome::Uncertain {
    context: "uncertain".into(),
    generation: 3,
    recovery: vec![RecoveryIssue {
      action: RecoveryAction::ReopenStore,
      error: SysError::io("rollback could not be confirmed"),
    }],
  }
  .into_error(Errno::Eio);
  let mut runner = start(&format!("{TAMPER} await call('commit', {{}});"));
  let pending = runner.pending(&[]);
  let error = runner
    .tick(&[Completion::err(pending[0].0, original.clone())])
    .unwrap_err();
  assert_eq!(error.transaction, original.transaction);
  assert_eq!(error.errno(), Some(Errno::Eio));
}
