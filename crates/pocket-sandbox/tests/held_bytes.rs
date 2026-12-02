//! What a guest's calls make the host hold stays within what they're
//! charged: the data of writes a slow mount hasn't taken, the arguments of
//! held and blocking tool calls, and the wakers of calls a guest cancels.
//! A counting allocator measures what the thread that runs the sandbox
//! holds.

#![allow(unsafe_code)]

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;

use pocket_abi::{
  Blocked, Effect, Errno, Interest, Json, Kernel, Kind, Metadata, MountCaps, OpenFlags,
  Reply, Request, Stdio, SysResult, ToolDescriptor,
};
use pocket_sandbox::VmBytes;
use pocket_sandbox::{
  Caller, Executable, Host, Launched, Launcher, Limits, Policy, Process, Sandbox,
  Verdict, VmBuffer,
};
use pocket_vfs::{Attr, FileSystem, Memory, NodeId, Op, Txn};
use serde_json::{Value, json};

thread_local! {
  static HELD: Cell<isize> = const { Cell::new(0) };
}

fn add(bytes: usize, sign: isize) {
  HELD.with(|held| held.set(held.get() + sign * bytes.cast_signed()));
}

fn held() -> isize {
  HELD.with(Cell::get)
}

/// The system allocator, counting what each thread holds.
struct Counting;

// SAFETY: every call goes to `System`; the counts only add up sizes.
unsafe impl GlobalAlloc for Counting {
  unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
    add(layout.size(), 1);
    // SAFETY: the caller's contract, passed on.
    unsafe { System.alloc(layout) }
  }

  unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
    add(layout.size(), -1);
    // SAFETY: the caller's contract, passed on.
    unsafe { System.dealloc(pointer, layout) }
  }

  unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
    add(size, 1);
    add(layout.size(), -1);
    // SAFETY: the caller's contract, passed on.
    unsafe { System.realloc(pointer, layout, size) }
  }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

const MIB: usize = 1 << 20;

/// A mount whose writes wait until `open`, like a busy disk or a remote
/// store; everything else is a `Memory`.
#[derive(Clone)]
struct Slow {
  fs: Arc<Memory>,
  open: Arc<AtomicBool>,
}

impl FileSystem for Slow {
  fn caps(&self) -> MountCaps {
    self.fs.caps()
  }

  fn root(&self) -> NodeId {
    self.fs.root()
  }

  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId> {
    self.fs.lookup(dir, name)
  }

  fn parent(&self, dir: NodeId) -> Op<Option<(NodeId, String)>> {
    self.fs.parent(dir)
  }

  fn getattr(&self, node: NodeId) -> Op<Metadata> {
    self.fs.getattr(node)
  }

  fn create(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<NodeId> {
    self.fs.create(dir, name, kind, mode, exclusive)
  }

  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    self.fs.read(node, offset, len)
  }

  fn setattr(&self, node: NodeId, attr: Attr) -> Op<()> {
    self.fs.setattr(node, attr)
  }

  fn write(&self, node: NodeId, offset: u64, data: VmBytes) -> Op<u64> {
    let open = Arc::clone(&self.open);
    let fs = Arc::clone(&self.fs);
    Op::later(async move {
      std::future::poll_fn(|_| {
        if open.load(Ordering::Acquire) {
          Poll::Ready(())
        } else {
          Poll::Pending
        }
      })
      .await;
      fs.write(node, offset, data).await
    })
  }
}

impl Txn for Slow {}

#[test]
fn writes_a_slow_mount_has_not_taken_stay_charged() {
  let slow = Slow {
    fs: Arc::new(Memory::new()),
    open: Arc::default(),
  };
  let limits = Limits {
    call_bytes: 4 * MIB,
    ..Limits::default()
  };
  let sandbox = Sandbox::builder()
    .limits(limits)
    .mount("/slow", slow.clone())
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let fd = root
    .request(Request::Open {
      path: "/slow/file".into(),
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
    })
    .and_then(Reply::fd)
    .expect("fd");
  let before = held();
  let mut refused = None;
  for call in 0..64 {
    match root.submit(
      call,
      Request::Write {
        fd,
        offset: Some(0),
        data: vec![7; MIB],
      },
    ) {
      None => {}
      Some(Err(error)) => {
        refused = Some(error);
        break;
      }
      Some(Ok(reply)) => panic!("finished early: {reply:?}"),
    }
  }
  let grown = held() - before;
  let error = refused.expect("the budget fills up");
  assert_eq!(error.errno, Errno::Eagain, "{error}");
  assert!(root.call_bytes() >= 3 * MIB, "{}", root.call_bytes());
  assert!(
    grown < (limits.call_bytes + MIB).cast_signed(),
    "waiting writes hold {grown} bytes against call_bytes {}",
    limits.call_bytes
  );
  slow.open.store(true, Ordering::Release);
}

/// What a 1 MiB guest header `{"op":"call",...,"arguments":[{"a":0},...]}`
/// carries: about 131,000 one-key objects.
fn objects() -> Json {
  Json::from_value(&Value::Array(vec![json!({ "a": 0 }); 131_000]))
}

struct Hold;

impl Policy for Hold {
  fn check(&self, _: &Request) -> Verdict {
    Verdict::Hold
  }
}

#[test]
fn held_tool_calls_hold_no_more_than_they_are_charged() {
  let sandbox = Sandbox::builder()
    .policy(Hold)
    .limits(Limits::default())
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let arguments = objects();
  let before = held();
  let mut count = 0;
  for id in 0..64 {
    let call = Request::Call {
      name: "t".into(),
      arguments: arguments.clone(),
      effect: None,
    };
    match root.submit(id, call) {
      None => count += 1,
      Some(Err(error)) => {
        assert_eq!(error.errno, Errno::Eagain, "{error}");
        break;
      }
      Some(Ok(reply)) => panic!("{reply:?}"),
    }
  }
  let grown = held() - before;
  let charged = root.call_bytes();
  assert!(count > 0);
  assert!(
    grown <= charged.cast_signed() + 64 * 1024,
    "{count} held calls hold {grown} bytes for {charged} charged"
  );
}

/// A tool that never answers, like a slow model call, and keeps the
/// arguments it's given while it works.
#[derive(Clone, Default)]
struct Slower(Arc<Mutex<Vec<(usize, usize)>>>);

impl Host for Slower {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new("t", [Effect::LIVE_READ])]
  }

  fn call(&self, _: &Caller, _: &str, arguments: VmBuffer<Json>, _: Effect) -> Op<Value> {
    self
      .0
      .lock()
      .expect("calls")
      .push((arguments.size(), arguments.len()));
    Op::later(async move {
      std::future::pending::<()>().await;
      drop(arguments);
      Ok(Value::Null)
    })
  }
}

#[test]
fn a_blocking_call_past_the_budget_is_refused_and_the_host_gets_its_arguments_charged() {
  let limits = Limits {
    call_bytes: MIB,
    sandbox_bytes: 2 * MIB,
    ..Limits::default()
  };
  let host = Slower::default();
  let sandbox = Sandbox::builder()
    .limits(limits)
    .host(host.clone())
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let call = |arguments: Json| Request::Call {
    name: "t".into(),
    arguments,
    effect: None,
  };

  // Too big for `call_bytes`: refused, not kept past it.
  let before = held();
  let big = Json::from_value(&Value::String("x".repeat(2 * MIB)));
  match root.begin(call(big)) {
    Blocked::Ready(Err(error)) => assert_eq!(error.errno, Errno::Eagain, "{error}"),
    other => panic!("expected EAGAIN, got {other:?}"),
  }
  assert!(host.0.lock().expect("calls").is_empty());
  assert!(held() - before < 64 * 1024, "{}", held() - before);

  // One that fits waits on the host, which holds its arguments charged.
  let arguments = Json::from_value(&Value::String("y".repeat(MIB / 2)));
  let blocked = root.begin(call(arguments));
  assert!(matches!(blocked, Blocked::Waiting(_)), "{blocked:?}");
  let calls = host.0.lock().expect("calls").clone();
  let [(size, len)] = calls[..] else {
    panic!("{calls:?}")
  };
  assert!(size >= len && len > MIB / 2, "{size} charged for {len}");
  assert!(root.call_bytes() >= len, "{}", root.call_bytes());
  drop(blocked);
}

/// Runs `round` many times and returns how much more the thread holds after
/// the last than after the first few.
fn growth(rounds: usize, mut round: impl FnMut()) -> isize {
  for _ in 0..100 {
    round();
  }
  let before = held();
  for _ in 0..rounds {
    round();
  }
  held() - before
}

/// Submits `request`, which waits, lets the scheduler poll it, cancels it,
/// and takes the cancelled reply.
fn cancelled(root: &mut Process, id: &mut u64, request: &Request) {
  *id += 2;
  let reply = root.submit(*id, request.clone());
  assert!(reply.is_none(), "{reply:?}");
  assert_eq!(root.ready(), []);
  let _ = root.submit(*id + 1, Request::Cancel { call: *id });
  assert_eq!(root.ready().len(), 1);
}

fn pipe(sandbox: &Sandbox) -> (u32, u32) {
  match sandbox.root().request(Request::Pipe).expect("pipe") {
    Reply::Pipe { read, write } => (read, write),
    other => panic!("{other:?}"),
  }
}

#[test]
fn cancelled_pipe_reads_and_polls_leave_no_wakers_behind() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let (read, write) = pipe(&sandbox);
  let mut root = sandbox.root();
  let mut id = 0;
  let reading = Request::Read {
    fd: read,
    offset: None,
    len: 1,
  };
  let grown = growth(20_000, || cancelled(&mut root, &mut id, &reading));
  assert!(grown < 4096, "cancelled reads left {grown} bytes");
  let polling = Request::Poll {
    interests: vec![(read, Interest::Readable)],
    deadline: None,
  };
  let grown = growth(20_000, || cancelled(&mut root, &mut id, &polling));
  assert!(grown < 4096, "cancelled polls left {grown} bytes");
  sandbox
    .root()
    .request(Request::Write {
      fd: write,
      offset: None,
      data: vec![1],
    })
    .expect("write");
}

/// Starts every child and leaves it running.
#[derive(Clone, Default)]
struct Running(Arc<Mutex<Vec<Launched>>>);

impl Launcher for Running {
  fn launch(&self, _: Executable, launched: Launched) -> SysResult<()> {
    self.0.lock().expect("children").push(launched);
    Ok(())
  }
}

#[test]
fn cancelled_waits_for_a_child_leave_no_wakers_behind() {
  let children = Running::default();
  let sandbox = Sandbox::builder()
    .exec("/")
    .launcher(children.clone())
    .build()
    .expect("sandbox");
  sandbox
    .request(Request::WriteFile {
      path: "/child".into(),
      data: b"#!/no/interpreter\n".to_vec(),
      flags: OpenFlags::create_truncate(),
      mode: 0o755,
      atomic: false,
    })
    .expect("install");
  let mut root = sandbox.root();
  root
    .request(Request::Spawn {
      program: "/child".into(),
      args: Vec::new(),
      env: Vec::new(),
      cwd: None,
      stdio: [Stdio::Null; 3],
      fds: Vec::new(),
    })
    .expect("spawn");
  let mut id = 0;
  let waiting = Request::Wait {
    pid: None,
    no_hang: false,
  };
  let grown = growth(20_000, || cancelled(&mut root, &mut id, &waiting));
  assert!(grown < 4096, "cancelled waits left {grown} bytes");
  for child in children.0.lock().expect("children").drain(..) {
    child.exit(0);
  }
}
