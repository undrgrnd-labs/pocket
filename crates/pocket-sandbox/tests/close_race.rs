//! A `Close` that lands while a write waits on an offloaded mount.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::task::Waker;
use std::time::Duration;

use pocket_abi::testing::eventually;
use pocket_abi::{Kernel, OpenFlags, Reply, Request};
use pocket_sandbox::Sandbox;
use pocket_vfs::{BlobFs, Blobs, Op};

const LONG: Duration = Duration::from_secs(10);

/// A mount whose `put` waits, on the blocking pool, for the test to let it go,
/// once armed.
struct Held {
  armed: Arc<AtomicBool>,
  entered: Mutex<Sender<()>>,
  release: Mutex<Receiver<()>>,
}

impl Blobs for Held {
  fn get(&self, _key: &str, _max: u64) -> Op<Option<Vec<u8>>> {
    Op::ok(None)
  }

  fn put(&self, _key: &str, _data: Vec<u8>) -> Op<()> {
    if self.armed.load(Ordering::SeqCst) {
      self
        .entered
        .lock()
        .expect("entered")
        .send(())
        .expect("entered");
      self
        .release
        .lock()
        .expect("release")
        .recv_timeout(LONG)
        .expect("release");
    }
    Op::ok(())
  }

  fn blocking(&self) -> bool {
    true
  }
}

#[test]
fn a_write_racing_a_close_reports_success() {
  let armed = Arc::new(AtomicBool::new(false));
  let (entered, waiting) = mpsc::channel();
  let (release, released) = mpsc::channel();
  let held = Held {
    armed: Arc::clone(&armed),
    entered: Mutex::new(entered),
    release: Mutex::new(released),
  };
  let sandbox = Sandbox::builder()
    .mount("/held", BlobFs::new(held))
    .build()
    .expect("sandbox");
  let mut root = sandbox.root();
  let fd = root
    .request(Request::Open {
      path: "/held/out.txt".into(),
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
    })
    .and_then(Reply::fd)
    .expect("open");

  armed.store(true, Ordering::SeqCst);
  let write = Request::Write {
    fd,
    offset: None,
    data: b"data".to_vec(),
  };
  assert_eq!(root.submit(1, write), None, "the write waits on the mount");
  waiting
    .recv_timeout(LONG)
    .expect("the write reached the mount");

  assert_eq!(
    root.submit(2, Request::Close { fd }),
    Some(Ok(Reply::Unit)),
    "the close lands while the write is in flight"
  );
  release.send(()).expect("release");

  let mut reply = None;
  eventually("the write to complete", || {
    reply = root
      .poll_completions(Waker::noop())
      .into_iter()
      .find(|completion| completion.id == 1)
      .map(|completion| completion.result);
    reply.is_some()
  });
  let reply = reply.expect("completed");
  assert_eq!(
    reply,
    Ok(Reply::Count(4)),
    "the write happened, so it succeeded"
  );
}
