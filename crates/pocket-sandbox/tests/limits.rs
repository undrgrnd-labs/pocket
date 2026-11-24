//! What a sandbox lets its guests hold on the host: calls in flight, the
//! data those calls keep, child processes, and buffered output.

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use pocket_abi::{
  CallId, Errno, Fd, Kernel, OpenFlags, Pid, Reply, Request, Stdio, SysError, SysResult,
};
use pocket_sandbox::{Executable, Image, Launched, Launcher, Limits, Sandbox};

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
      call_bytes: 3 * MIB,
      ..Limits::default()
    })
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let (reader, writer) = pipe(&mut root);
  // The first write fills the pipe and is answered at once with what fit,
  // and nobody reads, so each of the next waits with its megabyte.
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
    "a fourth megabyte passes the limit"
  );
  // A call without data isn't counted against the bytes.
  assert!(root.submit(15, Request::Fstat { fd: reader }).is_some());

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
  struct Hold;
  impl pocket_sandbox::Policy for Hold {
    fn check(&self, _: &Request) -> pocket_sandbox::Verdict {
      pocket_sandbox::Verdict::Hold
    }
  }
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
