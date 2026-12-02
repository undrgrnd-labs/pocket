use std::sync::{Arc, Mutex};

use pocket_abi::Runner;
use pocket_abi::{
  Body, Effect, Errno, Exit, Kernel, Reply, Request, ResponseMode, SysResult,
  ToolDescriptor,
};
use pocket_sandbox::VmBuffer;
use pocket_sandbox::{
  Budget, Caller, FetchRequest, FetchResponse, Host, Network, Sandbox,
};
use pocket_vfs::Op;
use pocket_wasmtime::WasmRunner;
use serde_json::{Value, json};

#[derive(Default, Clone)]
struct Recorder {
  requests: Arc<Mutex<Vec<FetchRequest>>>,
}

impl Network for Recorder {
  fn fetch(
    &self,
    request: VmBuffer<FetchRequest>,
    _budget: Budget,
  ) -> Op<VmBuffer<FetchResponse>> {
    let body = format!("{} {}", request.method, request.url).into_bytes();
    self
      .requests
      .lock()
      .expect("lock")
      .push(request.uncharged());
    Op::ok(FetchResponse::unbudgeted(
      200,
      vec![
        ("set-cookie".to_owned(), "a=1".to_owned()),
        ("set-cookie".to_owned(), "b=2".to_owned()),
      ],
      body,
    ))
  }
}

struct Never;

impl Network for Never {
  fn fetch(
    &self,
    _request: VmBuffer<FetchRequest>,
    _budget: Budget,
  ) -> Op<VmBuffer<FetchResponse>> {
    Op::later(std::future::pending::<SysResult<VmBuffer<FetchResponse>>>())
  }
}

struct Tools;

impl Host for Tools {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![
      ToolDescriptor::new(
        "tickets.create",
        [Effect::Immediate { idempotent: false }, Effect::Staged],
      ),
      ToolDescriptor::new("tickets.search", [Effect::LIVE_READ]),
    ]
  }

  fn call(
    &self,
    _caller: &Caller,
    name: &str,
    arguments: VmBuffer<pocket_abi::Json>,
    effect: Effect,
  ) -> Op<Value> {
    let arguments = arguments.to_value().expect("arguments are JSON");
    Op::ok(
      json!({ "tool": name, "arguments": arguments, "staged": effect == Effect::Staged }),
    )
  }
}

fn fetch(method: &str, effect: Option<Effect>) -> Request {
  Request::Fetch {
    method: method.to_owned(),
    url: "https://api.example.com/items".to_owned(),
    headers: Vec::new(),
    body: Body::Empty,
    response: ResponseMode::Buffered,
    effect,
  }
}

fn call(name: &str, effect: Option<Effect>) -> Request {
  Request::Call {
    name: name.to_owned(),
    arguments: json!({ "title": "flaky test" }).into(),
    effect,
  }
}

#[test]
fn fetch_methods_map_to_effect_classes() {
  let sandbox = Sandbox::builder()
    .network(Recorder::default())
    .build()
    .expect("sandbox");

  sandbox.request(fetch("GET", None)).expect("get");
  sandbox.request(fetch("PUT", None)).expect("put");
  assert!(!sandbox.interrupted());
  sandbox.request(fetch("POST", None)).expect("post");

  // A read needs no record: only `Immediate` effects are kept.
  let effects: Vec<Effect> = sandbox
    .unrecorded()
    .into_iter()
    .map(|record| record.effect)
    .collect();
  assert_eq!(
    effects,
    [
      Effect::Immediate { idempotent: true },
      Effect::Immediate { idempotent: false },
    ]
  );
  assert!(sandbox.interrupted());
}

#[test]
fn trace_and_connect_are_denied_and_effects_cannot_be_lowered() {
  let sandbox = Sandbox::builder()
    .network(Recorder::default())
    .build()
    .expect("sandbox");

  assert_eq!(
    sandbox
      .request(fetch("TRACE", None))
      .expect_err("trace")
      .errno,
    Errno::Eacces
  );
  assert_eq!(
    sandbox
      .request(fetch("CONNECT", None))
      .expect_err("connect")
      .errno,
    Errno::Eacces
  );
  assert_eq!(
    sandbox
      .request(fetch("POST", Some(Effect::LIVE_READ)))
      .expect_err("lowered")
      .errno,
    Errno::Einval
  );
  assert_eq!(sandbox.unrecorded(), []);
}

#[test]
fn repeated_response_headers_survive() {
  let sandbox = Sandbox::builder()
    .network(Recorder::default())
    .build()
    .expect("sandbox");

  let Reply::Response { headers, .. } = sandbox.request(fetch("GET", None)).expect("get")
  else {
    panic!("expected a response");
  };
  assert_eq!(
    headers
      .iter()
      .filter(|(name, _)| name == "set-cookie")
      .count(),
    2
  );
}

#[test]
fn host_calls_must_use_a_declared_effect() {
  let sandbox = Sandbox::builder().host(Tools).build().expect("sandbox");

  assert_eq!(
    sandbox
      .request(call("tickets.search", Some(Effect::Staged)))
      .expect_err("undeclared")
      .errno,
    Errno::Einval
  );
  assert_eq!(
    sandbox
      .request(call("tickets.missing", None))
      .expect_err("missing")
      .errno,
    Errno::Enoent
  );

  sandbox.request(call("tickets.search", None)).expect("read");
  assert!(!sandbox.interrupted());
}

#[test]
fn staged_host_calls_land_in_the_outbox() {
  let sandbox = Sandbox::builder().host(Tools).build().expect("sandbox");

  let receipt = sandbox
    .request(call("tickets.create", Some(Effect::Staged)))
    .expect("staged")
    .json()
    .expect("json")
    .to_value()
    .expect("JSON");
  assert_eq!(receipt["staged"], true);

  let outbox = sandbox.outbox();
  assert_eq!(outbox.len(), 1);
  assert_eq!(outbox[0].tool, "tickets.create");
  assert_eq!(outbox[0].arguments, json!({ "title": "flaky test" }));
  assert!(!sandbox.interrupted());

  sandbox
    .request(call("tickets.create", None))
    .expect("immediate");
  assert!(sandbox.interrupted());
}

#[test]
fn list_filters_tools_by_namespace() {
  let sandbox = Sandbox::builder().host(Tools).build().expect("sandbox");

  let Reply::Tools(tools) = sandbox
    .request(Request::List {
      namespace: Some("tickets.".to_owned()),
    })
    .expect("list")
  else {
    panic!("expected tools");
  };
  assert_eq!(tools.len(), 2);
  assert_eq!(tools[0].effects.len(), 2);
}

#[test]
fn slow_calls_are_pending_and_can_be_canceled() {
  let sandbox = Sandbox::builder().network(Never).build().expect("sandbox");

  assert!(sandbox.root().submit(7, fetch("GET", None)).is_none());
  assert_eq!(sandbox.root().outstanding(), 1);
  assert_eq!(
    sandbox.root().submit(8, Request::Cancel { call: 7 }),
    Some(Ok(Reply::Unit))
  );

  let completions = sandbox.root().ready();
  assert_eq!(completions.len(), 1);
  assert_eq!(completions[0].id, 7);
  assert_eq!(
    completions[0].result.as_ref().expect_err("canceled").errno,
    Errno::Ecanceled
  );
  assert_eq!(sandbox.root().outstanding(), 0);
}

#[test]
fn ready_backends_complete_inline() {
  let sandbox = Sandbox::builder().build().expect("sandbox");

  let reply = sandbox.root().submit(1, Request::Cwd).expect("inline");
  assert_eq!(reply, Ok(Reply::Path("/".to_owned())));
}

fn javascript(sandbox: &Sandbox, source: &str) -> Exit {
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("runner");
  runner.start(source).expect("start");
  sandbox
    .root()
    .run(&mut runner)
    .expect("run")
    .exited()
    .expect("exited")
}

fn done(output: &str) -> Exit {
  Exit::Done(output.to_owned())
}

#[test]
fn node_fs_sync_and_async_share_one_namespace() {
  let sandbox = Sandbox::builder().build().expect("sandbox");

  let exit = javascript(
    &sandbox,
    r#"
    const fs = await import("node:fs");
    const fsp = await import("node:fs/promises");
    fs.mkdirSync("/work/src", { recursive: true });
    fs.writeFileSync("/work/src/a.txt", "alpha");
    await fsp.writeFile("/work/src/b.txt", "beta");
    await fsp.rename("/work/src/b.txt", "/work/src/c.txt");
    const names = fs.readdirSync("/work/src");
    const stats = await fsp.stat("/work/src/a.txt");
    [names, stats.isFile(), stats.size, await fsp.readFile("/work/src/c.txt", "utf8")];
    "#,
  );

  assert_eq!(exit, done(r#"[["a.txt","c.txt"],true,5,"beta"]"#));
  assert_eq!(
    sandbox.read_file("/work/src/a.txt").expect("read"),
    b"alpha"
  );
}

#[test]
fn node_fs_errors_carry_posix_codes() {
  let sandbox = Sandbox::builder().build().expect("sandbox");

  let exit = javascript(
    &sandbox,
    r#"
    const fs = await import("node:fs");
    const codes = [];
    for (const attempt of [
      () => fs.readFileSync("/missing"),
      () => fs.mkdirSync("/a/b"),
      () => { fs.writeFileSync("/f", "x"); fs.mkdirSync("/f/g"); },
      () => fs.writeFileSync("/f", "y", { flag: "wx" }),
    ]) {
      try {
        attempt();
        codes.push("ok");
      } catch (error) {
        codes.push(error.code);
      }
    }
    codes;
    "#,
  );

  assert_eq!(exit, done(r#"["ENOENT","ENOENT","ENOTDIR","EEXIST"]"#));
}

#[test]
fn file_descriptors_work_from_javascript() {
  let sandbox = Sandbox::builder().build().expect("sandbox");

  let exit = javascript(
    &sandbox,
    r#"
    const fs = await import("node:fs");
    const fd = fs.openSync("/data.bin", "w+");
    fs.writeSync(fd, "hello world");
    fs.renameSync("/data.bin", "/renamed.bin");
    const buffer = Buffer.alloc(5);
    const read = fs.readSync(fd, buffer, 0, 5, 6);
    fs.closeSync(fd);
    [read, buffer.toString("utf8"), fs.existsSync("/data.bin"), fs.readFileSync("/renamed.bin", "utf8")];
    "#,
  );

  assert_eq!(exit, done(r#"[5,"world",false,"hello world"]"#));
}

#[test]
fn timers_are_driven_by_the_run_loop() {
  let sandbox = Sandbox::builder().build().expect("sandbox");

  let exit = javascript(
    &sandbox,
    r#"
    const order = [];
    await Promise.all([
      new Promise((resolve) => setTimeout(() => { order.push("slow"); resolve(); }, 30)),
      new Promise((resolve) => setTimeout(() => { order.push("fast"); resolve(); }, 5)),
    ]);
    order;
    "#,
  );

  assert_eq!(exit, done(r#"["fast","slow"]"#));
}

#[test]
fn a_request_for_random_bytes_is_answered_in_bounded_pieces() {
  // 4 GiB would be allocated before the reply could be sent.
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let bytes = sandbox
    .request(Request::Random { len: u32::MAX })
    .expect("random")
    .bytes()
    .expect("bytes");
  assert!(
    !bytes.is_empty() && bytes.len() <= 64 * 1024,
    "{}",
    bytes.len()
  );

  let small = sandbox
    .request(Request::Random { len: 16 })
    .expect("random")
    .bytes()
    .expect("bytes");
  assert_eq!(small.len(), 16);
}

#[test]
fn wait_without_children_is_echild() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let error = sandbox
    .request(Request::Wait {
      pid: None,
      no_hang: false,
    })
    .expect_err("no children");
  assert_eq!(error.errno, Errno::Echild);
}
