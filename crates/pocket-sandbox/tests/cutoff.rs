use std::task::Waker;

use pocket_abi::{Blocked, Errno, Kernel, Reply, Request};
use pocket_sandbox::{Cutoff, Sandbox};

fn errno(sandbox: &Sandbox, request: Request) -> Option<Errno> {
  sandbox
    .root()
    .request(request)
    .err()
    .map(|error| error.errno)
}

fn write(fd: u32, data: &[u8]) -> Request {
  Request::Write {
    fd,
    offset: None,
    data: data.to_vec(),
  }
}

fn read(fd: u32) -> Request {
  Request::Read {
    fd,
    offset: None,
    len: 64,
  }
}

#[test]
fn each_cutoff_takes_away_more() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  assert_eq!(sandbox.root().cutoff(), None);
  assert_eq!(errno(&sandbox, write(1, b"before\n")), None);

  sandbox.root().cut(Cutoff::Stdio);
  assert_eq!(sandbox.root().cutoff(), Some(Cutoff::Stdio));
  assert_eq!(errno(&sandbox, write(1, b"after\n")), Some(Errno::Epipe));
  assert_eq!(errno(&sandbox, write(2, b"after\n")), Some(Errno::Epipe));
  assert_eq!(
    sandbox.root().request(read(0)).and_then(Reply::bytes),
    Ok(Vec::new())
  );
  assert_eq!(sandbox.stdout(), b"before\n");
  assert_eq!(errno(&sandbox, Request::Cwd), None);
  assert_eq!(errno(&sandbox, Request::Pipe), None);

  sandbox.root().cut(Cutoff::All);
  sandbox.root().cut(Cutoff::Stdio);
  assert_eq!(sandbox.root().cutoff(), Some(Cutoff::All));
  assert_eq!(errno(&sandbox, Request::Pipe), Some(Errno::Ecanceled));
  assert_eq!(errno(&sandbox, read(0)), Some(Errno::Ecanceled));
  assert_eq!(errno(&sandbox, Request::Cwd), None);
  assert_eq!(errno(&sandbox, Request::Args), None);
  assert_eq!(errno(&sandbox, Request::Close { fd: 1 }), None);
}

#[test]
fn a_cut_wakes_a_blocked_read() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let (read_end, write_end) = match sandbox.root().request(Request::Pipe).expect("pipe") {
    Reply::Pipe { read, write } => (read, write),
    other => panic!("expected a pipe, got {other:?}"),
  };
  // Starting the read without waiting on it shows it blocked, with no
  // thread to guess about.
  let Blocked::Waiting(mut blocked) = sandbox.root().begin(read(read_end)) else {
    panic!("a read of an empty pipe should block");
  };
  assert!(blocked.poll(Waker::noop()).is_pending());
  sandbox.root().cut(Cutoff::Stdio);
  assert!(blocked.poll(Waker::noop()).is_pending());
  sandbox.root().cut(Cutoff::All);
  assert_eq!(
    blocked.wait().map_err(|error| error.errno),
    Err(Errno::Ecanceled)
  );
  assert_eq!(errno(&sandbox, Request::Close { fd: write_end }), None);
}

#[test]
fn a_cut_wakes_a_read_blocked_on_another_thread() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let (read_end, _write_end) = match sandbox.root().request(Request::Pipe).expect("pipe")
  {
    Reply::Pipe { read, write } => (read, write),
    other => panic!("expected a pipe, got {other:?}"),
  };
  let reader = {
    let sandbox = sandbox.clone();
    std::thread::spawn(move || {
      sandbox
        .root()
        .request(read(read_end))
        .map_err(|error| error.errno)
    })
  };
  // The cut may land before the read starts or while it waits; both end the
  // same way, so no timing decides the result.
  sandbox.root().cut(Cutoff::All);
  assert_eq!(reader.join().expect("reader"), Err(Errno::Ecanceled));
}
