use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Wake, Waker};

use pocket_abi::testing::Latch;
use pocket_abi::{
  Errno, Kernel, OpenFlags, Pid, Reply, Request, SysResult, Timestamp, lock,
};
use pocket_sandbox::{
  Cutoff, Executable, Launched, Launcher, Manifest, Manifests, MemoryManifests,
  OutboxEntry, Process, ProcessImage, Sandbox,
};
use pocket_vfs::Op;

fn write(sandbox: &Sandbox, data: &str) -> SysResult<()> {
  sandbox.request(Request::WriteFile {
    path: "/file".into(),
    data: data.as_bytes().to_vec(),
    flags: OpenFlags {
      write: true,
      create: true,
      ..OpenFlags::default()
    },
    mode: 0o644,
    atomic: false,
  })?;
  Ok(())
}

#[test]
fn capture_closes_host_and_guest_admission_until_dropped() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  write(&sandbox, "before").expect("write");
  let capture = sandbox.capture().expect("capture");
  assert_eq!(
    write(&sandbox, "after").expect_err("frozen").errno,
    Errno::Ebusy
  );
  assert_eq!(
    sandbox
      .root()
      .request(Request::Random { len: 1 })
      .expect_err("frozen kernel")
      .errno,
    Errno::Ebusy
  );
  assert_eq!(
    sandbox.commit().expect_err("frozen commit").errno,
    Errno::Ebusy
  );
  assert_eq!(
    sandbox.capture().expect_err("one capture").errno,
    Errno::Ebusy
  );
  assert_eq!(
    sandbox.abort().expect_err("frozen abort").errno,
    Errno::Ebusy
  );
  capture
    .checkpoint(vec![ProcessImage::root("image")])
    .expect("checkpoint");
  drop(capture);
  write(&sandbox, "after").expect("admission reopened");
}

#[derive(Clone)]
struct Paused {
  inner: MemoryManifests,
  reached: Latch,
  release: Latch,
}

impl Manifests for Paused {
  fn context(&self) -> String {
    self.inner.context()
  }
  fn get(&self, generation: u64) -> Op<Option<Manifest>> {
    self.inner.get(generation)
  }
  fn head(&self) -> Op<Option<Manifest>> {
    self.inner.head()
  }
  fn swap(&self, previous: Option<u64>, next: Manifest) -> Op<()> {
    let reached = self.reached.clone();
    let release = self.release.clone();
    let inner = self.inner.clone();
    Op::later(async move {
      reached.open();
      release.wait();
      inner.swap(previous, next).await
    })
  }
  fn undelivered(&self) -> Op<Vec<(u64, OutboxEntry)>> {
    self.inner.undelivered()
  }
  fn delivered(&self, generation: u64, sequence: u64) -> Op<()> {
    self.inner.delivered(generation, sequence)
  }
}

#[test]
fn checkpoint_keeps_admission_closed_through_publication() {
  let reached = Latch::default();
  let release = Latch::default();
  let _release = release.open_on_drop();
  let sandbox = Sandbox::builder()
    .manifests(Paused {
      inner: MemoryManifests::default(),
      reached: reached.clone(),
      release: release.clone(),
    })
    .build()
    .expect("sandbox");
  write(&sandbox, "saved").expect("write");
  let worker = {
    let sandbox = sandbox.clone();
    std::thread::spawn(move || sandbox.checkpoint(vec![ProcessImage::root("image")]))
  };
  reached.wait();
  assert!(
    matches!(
      sandbox.root().submit(1, Request::Random { len: 1 }),
      Some(Err(error)) if error.errno == Errno::Ebusy
    ),
    "a guest request during publication is refused"
  );
  release.open();
  worker.join().expect("worker").expect("checkpoint");
  write(&sandbox, "late").expect("capture finished");
}

#[test]
fn pending_pipe_reads_do_not_consume_captured_bytes_until_thaw() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let mut root = sandbox.root();
  let Reply::Pipe { read, write } = root.request(Request::Pipe).expect("pipe") else {
    panic!("pipe reply");
  };
  assert!(
    root
      .submit(
        7,
        Request::Read {
          fd: read,
          offset: None,
          len: 4
        }
      )
      .is_none()
  );
  root
    .request(Request::Write {
      fd: write,
      offset: None,
      data: b"data".to_vec(),
    })
    .expect("write pipe");

  let capture = sandbox.capture().expect("capture waiting pipe");
  assert!(
    root.ready().is_empty(),
    "polling while frozen must not consume pipe data"
  );
  capture
    .draft(vec![ProcessImage::root("image")])
    .expect("capture pipe and waiting read");
  drop(capture);
  let replies = root.ready();
  assert_eq!(replies.len(), 1);
  assert_eq!(replies[0].id, 7);
  assert_eq!(replies[0].result, Ok(Reply::Bytes(b"data".to_vec())));
}

#[test]
fn host_cutoffs_wait_until_capture_finishes() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let root = sandbox.root();
  let capture = sandbox.capture().expect("capture");
  root.cut(Cutoff::All);
  assert_eq!(
    root.cutoff(),
    None,
    "a cutoff cannot sever captured descriptors"
  );
  capture
    .checkpoint(vec![ProcessImage::root("image")])
    .expect("checkpoint");
  drop(capture);
  assert_eq!(root.cutoff(), Some(Cutoff::All));
}

#[test]
fn host_output_reads_leave_frozen_pipe_bytes_in_the_checkpoint() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let root = sandbox.root();
  root
    .request(Request::Write {
      fd: 1,
      offset: None,
      data: b"queued".to_vec(),
    })
    .expect("stdout");
  let capture = sandbox.capture().expect("capture");
  assert!(sandbox.stdout().is_empty(), "frozen pipe is not drained");
  assert_eq!(sandbox.take_stdout(), [] as [u8; 0]);
  assert_eq!(root.ready(), []);
  let saved = capture
    .checkpoint(vec![ProcessImage::root("image")])
    .expect("checkpoint");
  let pipe = saved
    .kernel
    .expect("kernel")
    .pipes
    .into_iter()
    .find(|pipe| pipe.stdio == Some(1))
    .expect("stdout pipe");
  assert_eq!(pipe.bytes, b"queued");
  drop(capture);
  assert_eq!(sandbox.stdout(), b"queued");
}

#[test]
fn wait_and_scheduler_timers_cannot_advance_a_captured_clock() {
  let start = Timestamp::from_nanos(10);
  let later = Timestamp::from_nanos(100);
  let sandbox = Sandbox::builder()
    .virtual_time(start)
    .build()
    .expect("sandbox");
  let root = sandbox.root();
  let capture = sandbox.capture().expect("capture");
  root.idle(Some(later));
  assert!(sandbox.timers().is_empty(), "timer changes are deferred");
  assert_eq!(root.wait(Some(later)), []);
  assert_eq!(root.now(), start);
  assert_eq!(root.delay_until(later), Some(std::time::Duration::ZERO));
  assert_eq!(root.now(), start);
  drop(capture);
  assert_eq!(sandbox.timers().len(), 1);
  assert_eq!(root.delay_until(later), None);
  assert_eq!(root.now(), later);
}

#[derive(Clone, Default)]
struct HeldChild(Arc<Mutex<Option<Launched>>>);

impl Launcher for HeldChild {
  fn launch(&self, _executable: Executable, launched: Launched) -> SysResult<()> {
    *lock(&self.0) = Some(launched);
    Ok(())
  }
}

struct CaptureOnExit {
  sandbox: Sandbox,
  saved: Mutex<Option<SysResult<Manifest>>>,
  armed: AtomicBool,
}

impl Wake for CaptureOnExit {
  fn wake(self: Arc<Self>) {
    if !self.armed.swap(false, Ordering::AcqRel) {
      return;
    }
    if !self.sandbox.root().ready().is_empty() {
      *lock(&self.saved) = Some(
        self
          .sandbox
          .checkpoint(vec![ProcessImage::root("after-exit")]),
      );
    }
  }
}

fn with_child() -> (Sandbox, HeldChild, Pid) {
  let launcher = HeldChild::default();
  let sandbox = Sandbox::builder()
    .exec("/")
    .launcher(launcher.clone())
    .allow_guest_wasm()
    .build()
    .expect("sandbox");
  sandbox
    .request(Request::WriteFile {
      path: "/child".into(),
      data: b"\0asmtest".to_vec(),
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o755,
      atomic: false,
    })
    .expect("executable");
  let Reply::Spawned { pid, .. } = sandbox
    .root()
    .request(Request::Spawn {
      program: "/child".into(),
      args: Vec::new(),
      env: Vec::new(),
      cwd: None,
      stdio: [pocket_abi::Stdio::Null; 3],
      fds: Vec::new(),
    })
    .expect("spawn")
  else {
    panic!("spawn reply")
  };
  (sandbox, launcher, pid)
}

#[test]
fn an_observed_child_exit_has_already_released_capture_admission() {
  let (sandbox, launcher, pid) = with_child();
  let mut root = sandbox.root();
  assert!(
    root
      .submit(
        1,
        Request::Wait {
          pid: Some(pid),
          no_hang: false
        }
      )
      .is_none()
  );
  let observer = Arc::new(CaptureOnExit {
    sandbox: sandbox.clone(),
    saved: Mutex::new(None),
    armed: AtomicBool::new(false),
  });
  assert_eq!(
    root.poll_completions(&Waker::from(Arc::clone(&observer))),
    []
  );
  observer.armed.store(true, Ordering::Release);
  lock(&launcher.0).take().expect("child").exit(0);
  let saved = lock(&observer.saved)
    .take()
    .expect("exit observed")
    .expect("capture after wait");
  assert_eq!(saved.image(1), Some("after-exit"));
  root.poll_completions(Waker::noop());
}

#[test]
fn a_running_child_refuses_capture_without_closing_its_admission() {
  let (sandbox, launcher, _) = with_child();
  let child = lock(&launcher.0).take().expect("child");
  assert_eq!(
    sandbox.capture().expect_err("child running").errno,
    Errno::Ebusy
  );
  assert_eq!(
    sandbox
      .checkpoint(vec![ProcessImage::root("image")])
      .expect_err("child running")
      .errno,
    Errno::Ebusy
  );
  assert_eq!(
    sandbox.abort().expect_err("child running").errno,
    Errno::Ebusy
  );
  child
    .process()
    .request(Request::Random { len: 1 })
    .expect("the child is still admitted");
  child.exit(0);
  drop(sandbox.capture().expect("capture after the child exits"));
}

#[test]
fn a_capture_does_not_cut_a_realtime_delay_short() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let root = sandbox.root();
  let later = Timestamp {
    seconds: root.now().seconds + 3600,
    nanos: 0,
  };
  let capture = sandbox.capture().expect("capture");
  let delay = root.delay_until(later).expect("still in the future");
  assert!(delay > std::time::Duration::from_secs(60), "{delay:?}");
  drop(capture);
}

struct IdleOnWake {
  root: Process,
  at: Timestamp,
  armed: AtomicBool,
}

impl Wake for IdleOnWake {
  fn wake(self: Arc<Self>) {
    if self.armed.swap(false, Ordering::AcqRel) {
      self.root.idle(Some(self.at));
    }
  }
}

#[test]
fn work_queued_behind_a_capture_runs_before_work_that_follows_it() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let mut root = sandbox.root();
  let Reply::Pipe { read, write } = root.request(Request::Pipe).expect("pipe") else {
    panic!("pipe reply");
  };
  root
    .request(Request::Dup {
      fd: write,
      to: Some(1),
    })
    .expect("stdout onto the pipe");
  root.request(Request::Close { fd: write }).expect("close");
  assert!(
    root
      .submit(
        1,
        Request::Read {
          fd: read,
          offset: None,
          len: 1
        }
      )
      .is_none()
  );
  let queued = Timestamp::from_nanos(1);
  let following = Timestamp::from_nanos(2);
  let observer = Arc::new(IdleOnWake {
    root: root.clone(),
    at: following,
    armed: AtomicBool::new(false),
  });
  assert_eq!(
    root.poll_completions(&Waker::from(Arc::clone(&observer))),
    []
  );
  observer.armed.store(true, Ordering::Release);
  let capture = sandbox.capture().expect("capture");
  root.cut(Cutoff::Stdio);
  root.idle(Some(queued));
  drop(capture);
  assert!(
    !observer.armed.load(Ordering::Acquire),
    "the cut woke the reader"
  );
  let timers = sandbox.timers();
  assert_eq!(timers.len(), 1);
  assert_eq!(timers[0].deadline, following);
}

#[test]
fn a_host_request_during_a_capture_completes_after_the_thaw() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let (held, captured) = std::sync::mpsc::channel();
  let done = Arc::new(AtomicBool::new(false));
  let holder = {
    let sandbox = sandbox.clone();
    let done = Arc::clone(&done);
    std::thread::spawn(move || {
      let capture = sandbox.capture().expect("capture");
      held.send(()).expect("send");
      while capture.waiting() == 0 && !done.load(Ordering::Acquire) {
        std::thread::yield_now();
      }
      capture.waiting()
    })
  };
  captured.recv().expect("captured");
  let written = write(&sandbox, "late");
  done.store(true, Ordering::Release);
  assert_eq!(holder.join().expect("holder"), 1, "the write waited");
  written.expect("the write runs once the capture ends");
  assert_eq!(
    sandbox
      .request(Request::ReadFile {
        path: "/file".into(),
        max: None,
      })
      .expect("read")
      .bytes()
      .expect("bytes"),
    b"late"
  );
}
