//! Standard input, output and error: kernel pipes whose other ends the host
//! holds. Children here are closures on threads, run by a launcher that
//! looks them up by the name their script holds.

use std::collections::HashMap;
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

use pocket_abi::{
  Blocked, Errno, ExitStatus, Fd, Interest, Kernel, Kind, Pid, Reply, Request, Stdio,
  SysError, SysResult,
};
use pocket_sandbox::{Executable, Image, Launched, Launcher, Process, Sandbox};

type Guest = Box<dyn FnOnce(&Process) -> i32 + Send>;

/// Runs each child as the guest registered under its script's name.
#[derive(Clone, Default)]
struct Guests(Arc<Mutex<HashMap<String, Guest>>>);

impl Guests {
  fn add(&self, name: &str, guest: impl FnOnce(&Process) -> i32 + Send + 'static) {
    self
      .0
      .lock()
      .expect("guests")
      .insert(name.to_owned(), Box::new(guest));
  }
}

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
    std::thread::spawn(move || {
      let code = guest(launched.process());
      launched.exit(code);
    });
    Ok(())
  }
}

fn sandbox(guests: &Guests) -> Sandbox {
  Sandbox::builder()
    .exec("/")
    .launcher(guests.clone())
    .build()
    .expect("sandbox")
}

/// Installs `/bin/<name>`, a script whose interpreter doesn't exist, so the
/// launcher gets it as a script and runs the guest called `name`.
fn install(sandbox: &Sandbox, name: &str) {
  let _ = sandbox.mkdir_all("/bin");
  sandbox
    .write_file(
      &format!("/bin/{name}"),
      format!("#!/no/interpreter\n{name}\n").as_bytes(),
      0o755,
    )
    .expect("install");
}

fn spawn(process: &Process, name: &str, stdio: [Stdio; 3]) -> (Pid, [Option<Fd>; 3]) {
  process
    .request(Request::Spawn {
      program: format!("/bin/{name}"),
      args: Vec::new(),
      env: Vec::new(),
      cwd: None,
      stdio,
      fds: Vec::new(),
    })
    .and_then(Reply::spawned)
    .expect("spawn")
}

fn wait(process: &Process, pid: Pid) -> ExitStatus {
  process
    .request(Request::Wait {
      pid: Some(pid),
      no_hang: false,
    })
    .and_then(Reply::waited)
    .expect("wait")
    .expect("a status")
    .1
}

fn write(process: &Process, fd: Fd, data: &[u8]) -> SysResult<u64> {
  process
    .request(Request::Write {
      fd,
      offset: None,
      data: data.to_vec(),
    })
    .and_then(Reply::count)
}

fn write_all(process: &Process, fd: Fd, mut data: &[u8]) -> SysResult<()> {
  while !data.is_empty() {
    let written = write(process, fd, data)?;
    data = &data[usize::try_from(written).expect("count")..];
  }
  Ok(())
}

fn read(process: &Process, fd: Fd) -> Vec<u8> {
  process
    .request(Request::Read {
      fd,
      offset: None,
      len: 1 << 16,
    })
    .and_then(Reply::bytes)
    .expect("read")
}

fn read_all(process: &Process, fd: Fd) -> Vec<u8> {
  let mut bytes = Vec::new();
  loop {
    let chunk = read(process, fd);
    if chunk.is_empty() {
      return bytes;
    }
    bytes.extend(chunk);
  }
}

/// `len` bytes counting up from `seed`, so a lost or reordered byte shows.
fn pattern(seed: u8, len: usize) -> Vec<u8> {
  (0..len)
    .map(|index| seed.wrapping_add(u8::try_from(index % 251).expect("byte")))
    .collect()
}

const MIB: usize = 1 << 20;

#[test]
fn several_mib_in_one_write_is_taken_whole() {
  let sandbox = sandbox(&Guests::default());
  let root = sandbox.root();
  let big = pattern(1, 4 * MIB);
  assert_eq!(write(&root, 1, &big), Ok(big.len() as u64));
  let more = pattern(2, 3 * MIB);
  assert_eq!(write(&root, 2, &more), Ok(more.len() as u64));

  assert_eq!(sandbox.stdout(), big);
  assert_eq!(sandbox.stderr(), more);
}

#[test]
fn interleaved_output_keeps_its_order_on_each_stream() {
  let sandbox = sandbox(&Guests::default());
  let root = sandbox.root();
  let (mut out, mut err) = (Vec::<u8>::new(), Vec::<u8>::new());
  for round in 0..40_u8 {
    // Sizes either side of a pipe's capacity, so some fit and some don't.
    let chunk = pattern(round, 50_000 + usize::from(round) * 1_500);
    write_all(&root, 1, &chunk).expect("stdout");
    out.extend(&chunk);
    let chunk = pattern(round.wrapping_mul(7), 30_000 + usize::from(round) * 2_500);
    write_all(&root, 2, &chunk).expect("stderr");
    err.extend(&chunk);
    if round % 10 == 0 {
      // Reading in the middle drains and must not lose or repeat anything.
      assert_eq!(sandbox.stdout(), out);
    }
  }
  assert!(out.len() > 2 * MIB && err.len() > 2 * MIB);
  assert_eq!(sandbox.stdout(), out);
  assert_eq!(sandbox.stderr(), err);
}

#[test]
fn stdout_never_blocks_through_either_calling_convention() {
  let sandbox = sandbox(&Guests::default());
  let mut root = sandbox.root();
  let mut expected = Vec::new();
  for round in 0..20_u8 {
    let chunk = pattern(round, 200_000);
    let request = Request::Write {
      fd: 1,
      offset: None,
      data: chunk.clone(),
    };
    if round % 2 == 0 {
      match root.begin(request) {
        Blocked::Ready(result) => assert_eq!(result, Ok(Reply::Count(200_000))),
        Blocked::Waiting(_) => panic!("a write to stdout waited"),
      }
    } else {
      let reply = root.submit(u64::from(round), request);
      assert_eq!(reply, Some(Ok(Reply::Count(200_000))));
    }
    expected.extend(chunk);
  }
  assert_eq!(sandbox.stdout(), expected);
}

#[test]
fn stdin_is_at_end_of_file_and_stdio_still_looks_like_a_terminal() {
  let guests = Guests::default();
  let sandbox = sandbox(&guests);
  let root = sandbox.root();
  assert_eq!(read(&root, 0), b"");
  assert_eq!(read(&root, 0), b"");
  assert_eq!(
    root.request(Request::Poll {
      interests: vec![(0, Interest::Readable), (1, Interest::Writable)],
      deadline: None,
    }),
    Ok(Reply::Ready(vec![
      (0, Interest::Readable),
      (1, Interest::Writable)
    ]))
  );
  for fd in 0..3 {
    let metadata = root
      .request(Request::Fstat { fd })
      .and_then(Reply::metadata)
      .expect("fstat");
    assert_eq!(metadata.kind, Kind::Stream);
  }
  let error = root
    .request(Request::Write {
      fd: 0,
      offset: None,
      data: b"x".to_vec(),
    })
    .expect_err("stdin isn't writable");
  assert_eq!(error.errno, Errno::Ebadf);
  let error = root
    .request(Request::Read {
      fd: 1,
      offset: None,
      len: 1,
    })
    .expect_err("stdout isn't readable");
  assert_eq!(error.errno, Errno::Ebadf);

  // A child that inherits stdin sees end-of-file too.
  install(&sandbox, "eof");
  guests.add("eof", |process| i32::from(!read(process, 0).is_empty()));
  let (pid, _) = spawn(
    &root,
    "eof",
    [Stdio::Inherit, Stdio::Inherit, Stdio::Inherit],
  );
  assert_eq!(wait(&root, pid).code, 0);
}

#[test]
fn a_child_inheriting_stdout_writes_to_the_same_stream_in_order() {
  let guests = Guests::default();
  let sandbox = sandbox(&guests);
  let root = sandbox.root();
  install(&sandbox, "child");
  let big = pattern(9, 3 * MIB);
  let theirs = big.clone();
  guests.add("child", move |process| {
    write_all(process, 1, b"child\n").expect("stdout");
    write_all(process, 2, b"child error\n").expect("stderr");
    // Far more than a pipe holds, with nobody reading until it exits.
    write_all(process, 1, &theirs).expect("stdout");
    0
  });

  write_all(&root, 1, b"before\n").expect("stdout");
  let (pid, pipes) = spawn(
    &root,
    "child",
    [Stdio::Inherit, Stdio::Inherit, Stdio::Inherit],
  );
  assert_eq!(pipes, [None, None, None]);
  assert_eq!(wait(&root, pid).code, 0);
  write_all(&root, 1, b"after\n").expect("stdout");

  let mut expected = b"before\nchild\n".to_vec();
  expected.extend(&big);
  expected.extend(b"after\n");
  assert_eq!(sandbox.stdout(), expected);
  assert_eq!(sandbox.stderr(), b"child error\n");
}

#[test]
fn a_child_redirected_to_a_pipe_reaches_its_parent_and_not_the_host() {
  let guests = Guests::default();
  let sandbox = sandbox(&guests);
  let root = sandbox.root();
  install(&sandbox, "child");
  let big = pattern(3, 2 * MIB);
  let theirs = big.clone();
  guests.add("child", move |process| {
    write_all(process, 1, &theirs).expect("stdout");
    write_all(process, 2, b"to the terminal\n").expect("stderr");
    0
  });

  let (pid, [_, out, _]) = spawn(
    &root,
    "child",
    [Stdio::Inherit, Stdio::Pipe, Stdio::Inherit],
  );
  let out = out.expect("a pipe");
  // End-of-file comes once the child, the only writer, has exited.
  assert_eq!(read_all(&root, out), big);
  assert_eq!(wait(&root, pid).code, 0);
  assert_eq!(sandbox.stdout(), b"");
  assert_eq!(sandbox.stderr(), b"to the terminal\n");
}

#[test]
fn closing_the_read_end_gives_the_writer_epipe() {
  let guests = Guests::default();
  let sandbox = sandbox(&guests);
  let root = sandbox.root();
  install(&sandbox, "child");
  let (closed, go) = mpsc::channel();
  guests.add("child", move |process| {
    go.recv().expect("go");
    match write(process, 1, b"anyone there?") {
      Err(error) if error.errno == Errno::Epipe => 0,
      other => {
        eprintln!("expected EPIPE, got {other:?}");
        1
      }
    }
  });

  let (pid, [_, out, _]) = spawn(
    &root,
    "child",
    [Stdio::Inherit, Stdio::Pipe, Stdio::Inherit],
  );
  root
    .request(Request::Close {
      fd: out.expect("a pipe"),
    })
    .expect("close");
  closed.send(()).expect("send");
  assert_eq!(wait(&root, pid).code, 0);
}
