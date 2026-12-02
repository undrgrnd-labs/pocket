//! What a sandbox lets its guests hold on the host: calls in flight, the
//! data those calls keep, the outbox, child processes, and buffered output.

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use pocket_abi::{
  CallId, Effect, Errno, Fd, Kernel, OpenFlags, Pid, Reply, Request, Stdio, SysError,
  SysResult, ToolDescriptor,
};
use pocket_sandbox::VmBuffer;
use pocket_sandbox::{
  Budget, Caller, Executable, FetchRequest, FetchResponse, Host, Image, Launched,
  Launcher, Limits, Network, Policy, Sandbox, Verdict,
};
use pocket_vfs::Op;
use serde_json::{Value, json};

const MIB: usize = 1 << 20;

fn errno(reply: Option<SysResult<Reply>>) -> Errno {
  reply.expect("answered at once").expect_err("refused").errno
}

fn pipe(kernel: &mut impl Kernel) -> (Fd, Fd) {
  match kernel.submit(1, Request::Pipe) {
    Some(Ok(Reply::Pipe { read, write })) => (read, write),
    other => panic!("{other:?}"),
  }
}

fn write(fd: Fd, bytes: usize) -> Request {
  Request::Write {
    fd,
    offset: None,
    data: vec![7; bytes],
  }
}

fn read(fd: Fd) -> Request {
  Request::Read {
    fd,
    offset: None,
    len: 1 << 20,
  }
}

#[test]
fn calls_in_flight_are_capped_and_room_returns_when_one_finishes() {
  let sandbox = Sandbox::builder()
    .limits(Limits {
      calls: 3,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let (reader, _writer) = pipe(&mut root);
  // Nothing is written, so each read waits.
  for call in 10..13 {
    assert!(root.submit(call, read(reader)).is_none());
  }
  assert_eq!(root.in_flight().len(), 3);
  assert_eq!(errno(root.submit(13, read(reader))), Errno::Eagain);
  assert_eq!(root.in_flight().len(), 3, "a refused call isn't in flight");

  // Canceling is always possible, and frees a place once its reply is taken.
  let canceled = root.submit(14, Request::Cancel { call: 10 });
  assert!(matches!(canceled, Some(Ok(Reply::Unit))));
  let replies = root.wait(None);
  assert_eq!(replies.len(), 1);
  assert_eq!(replies[0].id, 10);
  assert!(root.submit(15, read(reader)).is_none());
  assert_eq!(errno(root.submit(16, read(reader))), Errno::Eagain);
}

#[test]
fn pending_writes_cannot_hold_more_than_the_byte_limit() {
  let sandbox = Sandbox::builder()
    .limits(Limits {
      call_bytes: 6 * MIB,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let (reader, writer) = pipe(&mut root);
  // The first write fills the pipe and is answered at once with what fit,
  // and nobody reads, so each of the next waits with its megabyte, held
  // twice: in the request, and in the record a swap-in would issue it again
  // from.
  assert!(matches!(
    root.submit(10, write(writer, MIB)),
    Some(Ok(Reply::Count(_)))
  ));
  for call in 11..14 {
    assert!(root.submit(call, write(writer, MIB)).is_none(), "{call}");
  }
  assert_eq!(
    errno(root.submit(14, write(writer, MIB))),
    Errno::Eagain,
    "a fourth waiting write passes the limit"
  );
  // A call without data isn't refused for them.
  assert!(matches!(
    root.submit(15, Request::Fstat { fd: reader }),
    Some(Ok(Reply::Metadata(_)))
  ));

  // Once the pipe is read from, the writes finish and give their bytes back.
  let mut finished = 0;
  while finished < 3 {
    assert!(matches!(
      root.submit(20, read(reader)),
      Some(Ok(Reply::Bytes(_)))
    ));
    finished += root.wait(None).len();
  }
  assert_eq!(root.in_flight().len(), 0);
  assert!(root.submit(30, write(writer, MIB)).is_none());
}

#[test]
fn one_call_larger_than_the_limit_runs_when_nothing_else_is_in_flight() {
  let sandbox = Sandbox::builder()
    .limits(Limits {
      call_bytes: MIB,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let reply = root.submit(
    10,
    Request::WriteFile {
      path: "/big".into(),
      data: vec![1; 4 * MIB],
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
      atomic: false,
    },
  );
  assert!(matches!(reply, Some(Ok(Reply::Unit))), "{reply:?}");
}

#[test]
fn held_calls_count_against_the_limits() {
  let sandbox = Sandbox::builder()
    .policy(Hold)
    .limits(Limits {
      calls: 2,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  assert!(root.submit(10, Request::Yield).is_none());
  assert!(root.submit(11, Request::Yield).is_none());
  assert_eq!(errno(root.submit(12, Request::Yield)), Errno::Eagain);
}

struct Hold;

impl Policy for Hold {
  fn check(&self, _: &Request) -> Verdict {
    Verdict::Hold
  }
}

/// A fetch with `pairs` headers named `x` with empty values: next to no
/// text, but a vec with room for each pair.
fn fetch_with_headers(pairs: usize) -> Request {
  Request::Fetch {
    method: "GET".to_owned(),
    url: "https://example.com/".to_owned(),
    headers: vec![("x".to_owned(), String::new()); pairs],
    body: pocket_abi::Body::Empty,
    response: pocket_abi::ResponseMode::Buffered,
    effect: None,
  }
}

/// Counting only the text of headers, many held fetches of short headers
/// once made the host hold a hundred times what they were charged.
#[test]
fn held_fetches_are_charged_what_their_headers_take_in_memory() {
  let call_bytes = 4 * MIB;
  let sandbox = Sandbox::builder()
    .policy(Hold)
    .limits(Limits {
      call_bytes,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let pairs = 20_000;
  // What one request's headers take, measured from their allocations: the
  // vec's room for each pair, and the one byte each name holds.
  let headers = fetch_with_headers(pairs);
  let Request::Fetch { headers: list, .. } = &headers else {
    unreachable!()
  };
  let taken = list.capacity() * size_of::<(String, String)>()
    + list
      .iter()
      .map(|(name, value)| name.capacity() + value.capacity())
      .sum::<usize>();
  assert!(taken > 20 * pairs, "{taken}");

  let mut held = 0;
  for call in 0..100 {
    match root.submit(call, fetch_with_headers(pairs)) {
      None => held += 1,
      Some(Err(error)) => {
        assert_eq!(error.errno, Errno::Eagain, "{error}");
        break;
      }
      Some(Ok(reply)) => panic!("{reply:?}"),
    }
  }
  assert!(held >= 1);
  assert_eq!(sandbox.held().len(), held);
  // Each held fetch is charged at least what its headers take, in its
  // request and in the record a draft would carry, and no more fit than
  // the limit allows.
  assert!(
    root.call_bytes() >= held * 2 * taken,
    "{} charged for {held} fetches of {taken} bytes",
    root.call_bytes()
  );
  assert!(held * taken <= call_bytes, "{held} held");

  // Rejecting them gives it all back.
  for call in sandbox.held() {
    sandbox
      .reject(&call, SysError::new(Errno::Eacces, "no"))
      .expect("reject");
  }
  assert_eq!(root.wait(None).len(), held);
  assert_eq!(root.call_bytes(), 0);
}

fn tool_call(bytes: usize) -> Request {
  Request::Call {
    name: "notes.add".to_owned(),
    arguments: json!({ "text": "x".repeat(bytes) }).into(),
    effect: None,
  }
}

#[test]
fn a_held_tool_call_counts_its_arguments_until_it_is_rejected() {
  let sandbox = Sandbox::builder()
    .policy(Hold)
    .limits(Limits {
      call_bytes: 3 * MIB,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  assert!(root.submit(10, tool_call(2 * MIB)).is_none(), "held");
  assert_eq!(
    errno(root.submit(11, tool_call(2 * MIB))),
    Errno::Eagain,
    "the held call's arguments take up the room"
  );
  let held = sandbox.held();
  assert_eq!(held.len(), 1);
  sandbox
    .reject(&held[0], SysError::denied("no"))
    .expect("reject");
  assert_eq!(root.wait(None).len(), 1);
  assert!(
    root.submit(12, tool_call(2 * MIB)).is_none(),
    "the rejected call gave its bytes back"
  );
}

/// A host with one tool, `notes.add`, whose calls are staged.
struct Notes;

impl Host for Notes {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new("notes.add", [Effect::Staged])]
  }

  fn call(
    &self,
    _: &Caller,
    _: &str,
    _: VmBuffer<pocket_abi::Json>,
    _: Effect,
  ) -> Op<Value> {
    Op::ok(json!({ "ok": true }))
  }
}

#[test]
fn the_outbox_counts_against_the_sandbox_and_a_commit_makes_room() {
  let sandbox = Sandbox::builder()
    .host(Notes)
    .limits(Limits {
      // Two entries, and room for a third call's arguments while it runs,
      // in its request and its record, but not for staging them too.
      sandbox_bytes: 9 * MIB / 2,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  for call in 10..12 {
    let reply = root.submit(call, tool_call(MIB));
    assert!(matches!(reply, Some(Ok(Reply::Json(_)))), "{reply:?}");
  }
  assert_eq!(sandbox.outbox().len(), 2);
  assert!(
    sandbox.resident() >= 2 * MIB as u64,
    "resident() counts the outbox: {}",
    sandbox.resident()
  );
  let refused = root.submit(12, tool_call(MIB));
  assert_eq!(errno(refused), Errno::Eagain, "the outbox is full");
  assert_eq!(sandbox.outbox().len(), 2, "a refused call isn't staged");

  // The sandbox's budget covers every call, not only staged ones: with the
  // process holding nothing, a write still doesn't fit beside the outbox.
  let (_reader, writer) = pipe(&mut root);
  assert_eq!(
    errno(root.submit(20, write(writer, 3 * MIB))),
    Errno::Eagain
  );

  sandbox.commit().expect("commit");
  assert_eq!(sandbox.outbox().len(), 0);
  let reply = root.submit(13, tool_call(MIB));
  assert!(matches!(reply, Some(Ok(Reply::Json(_)))), "{reply:?}");
}

/// A network whose responses are `size` bytes, read against the budget it's
/// given as a real one reads them.
struct Sized(usize);

impl Network for Sized {
  fn fetch(
    &self,
    _: VmBuffer<FetchRequest>,
    budget: Budget,
  ) -> Op<VmBuffer<FetchResponse>> {
    let size = self.0;
    Op::later(async move {
      VmBuffer::new(
        &budget,
        FetchResponse {
          status: 200,
          headers: Vec::new(),
          body: vec![0; size],
        },
      )
    })
  }
}

fn get() -> Request {
  Request::Fetch {
    method: "GET".to_owned(),
    url: "https://example.com/".to_owned(),
    headers: Vec::new(),
    body: pocket_abi::Body::Empty,
    response: pocket_abi::ResponseMode::Buffered,
    effect: None,
  }
}

#[test]
fn a_fetch_reads_its_response_against_the_process_budget() {
  let sandbox = Sandbox::builder()
    .network(Sized(2 * MIB))
    .limits(Limits {
      call_bytes: 3 * MIB,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let (_reader, writer) = pipe(&mut root);
  assert!(matches!(
    root.submit(10, write(writer, MIB)),
    Some(Ok(Reply::Count(_)))
  ));
  // The pipe is full, so this one waits with its 2 MiB.
  assert!(root.submit(11, write(writer, 2 * MIB)).is_none());
  assert_eq!(
    errno(root.submit(12, get())),
    Errno::Eagain,
    "no room for the body beside the waiting write"
  );

  // Alone, the response fits.
  let canceled = root.submit(13, Request::Cancel { call: 11 });
  assert!(matches!(canceled, Some(Ok(Reply::Unit))));
  assert_eq!(root.wait(None).len(), 1);
  let reply = root.submit(14, get());
  assert!(
    matches!(reply, Some(Ok(Reply::Response { .. }))),
    "{reply:?}"
  );
}

/// A network that reads each `size`-byte response on a thread of its own, as
/// pocket-http does, whether or not anything polls the fetch, and keeps the
/// process's budget so a test can see what it holds.
#[derive(Clone)]
struct Threaded {
  size: usize,
  budget: Arc<Mutex<Option<Budget>>>,
  finished: mpsc::SyncSender<()>,
}

impl Network for Threaded {
  fn fetch(
    &self,
    _: VmBuffer<FetchRequest>,
    budget: Budget,
  ) -> Op<VmBuffer<FetchResponse>> {
    *self.budget.lock().expect("budget") = Some(budget.clone());
    let (sender, receiver) = futures_channel::oneshot::channel();
    let (size, finished) = (self.size, self.finished.clone());
    std::thread::spawn(move || {
      let response = VmBuffer::new(
        &budget,
        FetchResponse {
          status: 200,
          headers: Vec::new(),
          body: vec![0; size],
        },
      );
      let _ = sender.send(response);
      let _ = finished.send(());
    });
    Op::later(async move {
      receiver
        .await
        .unwrap_or_else(|_| Err(SysError::io("the reader went away")))
    })
  }
}

#[test]
fn a_fetch_response_stays_charged_until_its_reply_is_taken() {
  let (finished, done) = mpsc::sync_channel(8);
  let network = Threaded {
    size: 2 * MIB,
    budget: Arc::default(),
    finished,
  };
  let sandbox = Sandbox::builder()
    .network(network.clone())
    .limits(Limits {
      call_bytes: 3 * MIB,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  for call in 10..14 {
    assert!(root.submit(call, get()).is_none(), "read on another thread");
    // Each response arrives before the next fetch starts, and nothing polls
    // for it.
    done.recv().expect("read");
  }
  let budget = network
    .budget
    .lock()
    .expect("budget")
    .clone()
    .expect("fetched");
  // Besides the requests' own few bytes, which are counted while they're
  // in flight.
  assert!(
    (2 * MIB..3 * MIB).contains(&budget.used()),
    "the response that arrived is still counted, and left no room for more: {budget:?}"
  );

  let mut replies = Vec::new();
  while replies.len() < 4 {
    replies.extend(root.wait(None));
  }
  replies.sort_by_key(|completion| completion.id);
  assert!(
    matches!(replies[0].result, Ok(Reply::Response { .. })),
    "{:?}",
    replies[0].result
  );
  for refused in &replies[1..] {
    let error = refused.result.as_ref().expect_err("no room");
    assert_eq!(error.errno, Errno::Eagain, "{error}");
  }
  assert_eq!(budget.used(), 0, "taking the reply let its bytes go");
}

type Guest = Box<dyn FnOnce() -> i32 + Send>;

/// Runs each child as the guest registered under its script's name, on a
/// thread of its own.
#[derive(Clone, Default)]
struct Guests(Arc<Mutex<HashMap<String, Guest>>>);

impl Launcher for Guests {
  fn launch(&self, executable: Executable, launched: Launched) -> SysResult<()> {
    let Image::Script { source, .. } = executable.image else {
      return Err(SysError::unsupported("only scripts"));
    };
    let name = source.lines().last().unwrap_or_default().trim().to_owned();
    let guest = self
      .0
      .lock()
      .expect("guests")
      .remove(&name)
      .ok_or_else(|| SysError::not_found(name))?;
    std::thread::spawn(move || launched.exit(guest()));
    Ok(())
  }
}

fn spawn(sandbox: &Sandbox, name: &str) -> SysResult<Pid> {
  let reply = sandbox.request(Request::Spawn {
    program: format!("/bin/{name}"),
    args: Vec::new(),
    env: Vec::new(),
    cwd: None,
    stdio: [Stdio::Null, Stdio::Null, Stdio::Null],
    fds: Vec::new(),
  })?;
  reply.spawned().map(|(pid, _)| pid)
}

#[test]
fn a_sandbox_refuses_children_past_its_process_limit() {
  let guests = Guests::default();
  let sandbox = Sandbox::builder()
    .exec("/")
    .launcher(guests.clone())
    .limits(Limits {
      // The root and two children.
      processes: 3,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  sandbox
    .request(Request::Mkdir {
      path: "/bin".into(),
      recursive: true,
      mode: 0o755,
    })
    .expect("mkdir");
  let names = ["a", "b", "c", "d"];
  let mut releases = Vec::new();
  for name in names {
    sandbox
      .request(Request::WriteFile {
        path: format!("/bin/{name}").into(),
        data: format!("#!/no/interpreter\n{name}\n").into_bytes(),
        flags: OpenFlags {
          write: true,
          create: true,
          ..OpenFlags::default()
        },
        mode: 0o755,
        atomic: false,
      })
      .expect("install");
    let (release, wait) = mpsc::channel::<()>();
    releases.push(release);
    guests.0.lock().expect("guests").insert(
      name.to_owned(),
      Box::new(move || {
        let _ = wait.recv();
        0
      }),
    );
  }
  let first = spawn(&sandbox, "a").expect("first child");
  spawn(&sandbox, "b").expect("second child");
  let refused = spawn(&sandbox, "c").expect_err("a third child");
  assert_eq!(refused.errno, Errno::Eagain, "{refused}");

  // A child that has exited still holds its place until someone waits for it.
  releases[0].send(()).expect("release");
  let status = sandbox
    .request(Request::Wait {
      pid: Some(first),
      no_hang: false,
    })
    .and_then(Reply::waited)
    .expect("wait")
    .expect("a status");
  assert_eq!(status.0, first);
  spawn(&sandbox, "d").expect("room again");
  for release in &releases {
    let _ = release.send(());
  }
}

#[test]
fn output_is_bounded_and_taking_it_empties_the_buffer() {
  let sandbox = Sandbox::builder()
    .limits(Limits {
      stdio_bytes: 100,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  for chunk in 0..50_u8 {
    let reply = root.submit(
      CallId::from(chunk) + 10,
      Request::Write {
        fd: 1,
        offset: None,
        data: vec![chunk; 10],
      },
    );
    assert!(matches!(reply, Some(Ok(_))), "{reply:?}");
  }
  let out = sandbox.stdout();
  assert_eq!(out.len(), 100, "only the most recent output is kept");
  assert_eq!(&out[..10], &[40; 10]);
  assert_eq!(&out[90..], &[49; 10]);
  assert_eq!(sandbox.stdout(), out, "reading it doesn't empty it");

  assert_eq!(sandbox.take_stdout(), out);
  assert_eq!(sandbox.stdout(), b"");
  root.submit(
    100,
    Request::Write {
      fd: 1,
      offset: None,
      data: b"after".to_vec(),
    },
  );
  assert_eq!(sandbox.take_stdout(), b"after");
  assert_eq!(sandbox.take_stdout(), b"");
  assert_eq!(sandbox.take_stderr(), b"");
}

#[test]
fn a_call_id_in_flight_cannot_be_submitted_again() {
  let sandbox = Sandbox::builder()
    .limits(Limits {
      calls: 4,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let (reader, _writer) = pipe(&mut root);
  assert!(root.submit(10, read(reader)).is_none());
  for _ in 0..100 {
    assert_eq!(errno(root.submit(10, read(reader))), Errno::Ebusy);
  }
  assert_eq!(root.in_flight().len(), 1);

  // The id is free again once its reply is taken.
  assert!(matches!(
    root.submit(11, Request::Cancel { call: 10 }),
    Some(Ok(Reply::Unit))
  ));
  let replies = root.wait(None);
  assert_eq!(replies.len(), 1);
  assert_eq!(replies[0].id, 10);
  assert_eq!(root.in_flight().len(), 0);
  assert!(root.submit(10, read(reader)).is_none());
}

fn install(sandbox: &Sandbox, path: &str, data: Vec<u8>) {
  sandbox
    .request(Request::WriteFile {
      path: path.into(),
      data,
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o755,
      atomic: false,
    })
    .expect("install");
}

/// A sandbox whose calls may keep `call_bytes`, with a pipe whose writer
/// waits holding `held` bytes, so that much of the budget is taken.
fn with_writer_waiting(
  call_bytes: usize,
  held: usize,
) -> (Sandbox, pocket_sandbox::Process, Fd) {
  let sandbox = Sandbox::builder()
    .limits(Limits {
      call_bytes,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let (reader, writer) = pipe(&mut root);
  // The first write fills the pipe and is answered at once; the next waits.
  assert!(matches!(
    root.submit(10, write(writer, 64 << 10)),
    Some(Ok(Reply::Count(_)))
  ));
  assert!(root.submit(11, write(writer, held)).is_none());
  (sandbox, root, reader)
}

#[test]
fn a_read_file_takes_its_reply_out_of_the_byte_limit() {
  // The waiting write holds its megabyte twice, in its request and its
  // record.
  let (sandbox, mut root, reader) = with_writer_waiting(3 * MIB, MIB);
  install(&sandbox, "/file", vec![1; MIB]);
  install(&sandbox, "/empty", Vec::new());
  assert_eq!(
    errno(root.submit(20, Request::read_file("/file"))),
    Errno::Eagain,
    "a megabyte more passes the limit"
  );
  assert!(matches!(
    root.submit(21, Request::read_file("/empty")),
    Some(Ok(Reply::Bytes(bytes))) if bytes.is_empty()
  ));

  // Once the write finishes and its reply is taken, there's room.
  while root.in_flight().iter().any(|call| call.call == 11) {
    root.submit(30, read(reader));
    root.wait(None);
  }
  assert!(matches!(
    root.submit(22, Request::read_file("/file")),
    Some(Ok(Reply::Bytes(bytes))) if bytes.len() == MIB
  ));
}

#[test]
fn a_file_read_takes_its_length_out_of_the_byte_limit_and_a_pipe_read_doesnt() {
  let (sandbox, mut root, _reader) = with_writer_waiting(3 * MIB, MIB);
  install(&sandbox, "/file", vec![1; MIB]);
  let Some(Ok(Reply::Fd(fd))) = root.submit(
    20,
    Request::Open {
      path: "/file".into(),
      flags: OpenFlags::read_only(),
      mode: 0,
    },
  ) else {
    panic!("open");
  };
  assert_eq!(errno(root.submit(21, read(fd))), Errno::Eagain);
  let small = Request::Read {
    fd,
    offset: None,
    len: 0,
  };
  assert!(matches!(root.submit(22, small), Some(Ok(_))));
  let (other, _writer) = pipe(&mut root);
  assert!(root.submit(23, read(other)).is_none(), "waits, not refused");
}

#[test]
fn one_batch_of_replies_holds_no_more_than_the_byte_limit() {
  let sandbox = Sandbox::builder()
    .limits(Limits {
      call_bytes: 100 << 10,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let mut writers = Vec::new();
  for call in 0..4 {
    let (reader, writer) = pipe(&mut root);
    assert!(root.submit(10 + call, read(reader)).is_none());
    writers.push(writer);
  }
  for writer in writers {
    let wrote = root.block(write(writer, 40 << 10)).expect("write");
    assert_eq!(wrote, Reply::Count(40 << 10));
  }
  let mut batches = Vec::new();
  while !root.in_flight().is_empty() {
    batches.push(root.wait(None).len());
  }
  // 40 KiB, 80 KiB, then a third reaches 120 KiB, past 100 KiB, and ends it.
  assert_eq!(batches, [3, 1]);
}

#[test]
fn a_sandbox_dropped_with_a_call_in_flight_is_freed() {
  let fs: Arc<dyn pocket_vfs::Txn> = Arc::new(pocket_vfs::Memory::new());
  let mount = Arc::downgrade(&fs);
  let sandbox = Sandbox::builder()
    .mount_shared("/data", fs)
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let (reader, _writer) = pipe(&mut root);
  assert!(root.submit(10, read(reader)).is_none());
  let clone = root.clone();
  drop(root);
  drop(sandbox);
  assert!(mount.upgrade().is_some(), "a handle on the root keeps it");
  drop(clone);
  assert!(
    mount.upgrade().is_none(),
    "the call in flight kept the sandbox"
  );
}

/// Starts each child with a read of its standard input in flight, which
/// nobody writes, and has it exit at once.
struct ExitsReading;

impl Launcher for ExitsReading {
  fn launch(&self, _: Executable, launched: Launched) -> SysResult<()> {
    let mut child = launched.process().clone();
    assert!(child.submit(7, read(0)).is_none());
    drop(child);
    launched.exit(0);
    Ok(())
  }
}

#[test]
fn a_child_that_exits_with_a_call_in_flight_does_not_keep_the_sandbox() {
  let fs: Arc<dyn pocket_vfs::Txn> = Arc::new(pocket_vfs::Memory::new());
  let mount = Arc::downgrade(&fs);
  let sandbox = Sandbox::builder()
    .exec("/")
    .mount_shared("/data", fs)
    .launcher(ExitsReading)
    .build()
    .expect("sandbox");
  sandbox
    .request(Request::Mkdir {
      path: "/bin".into(),
      recursive: true,
      mode: 0o755,
    })
    .expect("mkdir");
  install(&sandbox, "/bin/child", b"#!/no/interpreter\n".to_vec());
  let reply = sandbox
    .request(Request::Spawn {
      program: "/bin/child".into(),
      args: Vec::new(),
      env: Vec::new(),
      cwd: None,
      stdio: [Stdio::Pipe, Stdio::Null, Stdio::Null],
      fds: Vec::new(),
    })
    .expect("spawn");
  let (pid, pipes) = reply.spawned().expect("spawned");
  // The parent's end of the child's stdin, which nobody writes or closes.
  assert!(pipes[0].is_some());
  let status = sandbox
    .request(Request::Wait {
      pid: Some(pid),
      no_hang: false,
    })
    .and_then(Reply::waited)
    .expect("wait");
  assert_eq!(status.map(|(_, status)| status.code), Some(0));
  drop(sandbox);
  assert!(
    mount.upgrade().is_none(),
    "the child's call kept the sandbox"
  );
}
