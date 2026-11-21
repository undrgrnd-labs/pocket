use std::future::{Future, poll_fn};
use std::pin::pin;
use std::sync::{Arc, Barrier};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use pocket_abi::time::Instant;
use pocket_abi::{
  Blocked, Errno, Exit, Gate, Interest, Kernel, Reply, Request, Runner, Timestamp,
  Waiting,
};
use pocket_sandbox::{Cutoff, ManualClock, Process, Sandbox};
use pocket_wasmtime::WasmRunner;

fn nanos(value: u128) -> Timestamp {
  Timestamp::from_nanos(value)
}

fn empty_poll(deadline: Option<Timestamp>) -> Request {
  Request::Poll {
    interests: Vec::new(),
    deadline,
  }
}

fn immediate(process: &mut Process, request: Request) -> Reply {
  match process.begin(request) {
    Blocked::Ready(result) => result.expect("poll reply"),
    Blocked::Waiting(_) => panic!("virtual poll waited on the host clock"),
  }
}

#[test]
fn a_virtual_poll_expires_without_spinning_on_the_host_deadline() {
  let start = nanos(1_000_000);
  let deadline = nanos(start.as_nanos() + 1);
  let sandbox = Sandbox::builder().virtual_time(start).build().unwrap();
  let mut process = sandbox.root();
  let result = match process.begin(empty_poll(Some(deadline))) {
    Blocked::Ready(result) => result,
    Blocked::Waiting(mut waiting) => {
      let host_deadline = waiting.deadline().expect("poll deadline");
      let cancel = process.clone();
      let mut polls = 0;
      Waiting::new(poll_fn(move |context| {
        polls += 1;
        if polls == 64 {
          assert!(Instant::now() >= host_deadline);
          assert_eq!(cancel.now(), start);
          eprintln!("Poll remained pending after {polls} polls past its host deadline; virtual time stayed at {start:?}");
          cancel.cut(Cutoff::All);
        }
        waiting.poll(context.waker())
      }))
      .by(host_deadline)
      .wait()
    }
  };
  assert_eq!(result, Ok(Reply::Ready(Vec::new())));
  assert_eq!(process.now(), deadline);
}

#[test]
fn virtual_poll_deadlines_preserve_nanoseconds_and_never_rewind() {
  for offset in [0, 1, 999_999, 1_000_001, 5_000_000_001] {
    let start = nanos(1_000_000);
    let deadline = nanos(start.as_nanos() + offset);
    let sandbox = Sandbox::builder().virtual_time(start).build().unwrap();
    let mut process = sandbox.root();
    assert_eq!(
      immediate(&mut process, empty_poll(Some(deadline))),
      Reply::Ready(Vec::new())
    );
    assert_eq!(process.now(), deadline);
    for past in [nanos(0), start] {
      assert_eq!(
        immediate(&mut process, empty_poll(Some(past))),
        Reply::Ready(Vec::new())
      );
      assert_eq!(process.now(), deadline);
    }
  }
}

#[test]
fn submitted_virtual_polls_advance_to_the_exact_deadline() {
  let sandbox = Sandbox::builder().virtual_time(nanos(500)).build().unwrap();
  let mut process = sandbox.root();
  let deadline = nanos(501);
  assert_eq!(
    process.submit(1, empty_poll(Some(deadline))),
    Some(Ok(Reply::Ready(Vec::new())))
  );
  assert_eq!(process.now(), deadline);
  assert_eq!(process.outstanding(), 0);
  assert_eq!(process.in_flight(), []);
}

#[test]
fn virtual_polls_accept_deadlines_beyond_the_host_instant_range() {
  let start = nanos(500);
  let deadline = Timestamp {
    seconds: u64::MAX,
    nanos: 999_999_999,
  };
  let sandbox = Sandbox::builder().virtual_time(start).build().unwrap();
  let mut process = sandbox.root();
  assert_eq!(
    immediate(
      &mut process,
      Request::Poll {
        interests: vec![(1, Interest::Writable)],
        deadline: Some(deadline),
      }
    ),
    Reply::Ready(vec![(1, Interest::Writable)])
  );
  assert_eq!(process.now(), start);
  assert_eq!(
    immediate(&mut process, empty_poll(Some(deadline))),
    Reply::Ready(Vec::new())
  );
  assert_eq!(process.now(), deadline);
  assert_eq!(
    process.submit(1, empty_poll(Some(deadline))),
    Some(Ok(Reply::Ready(Vec::new())))
  );
  assert_eq!(process.now(), deadline);
}

#[test]
fn unreadable_pipes_expire_and_invalid_descriptors_do_not_advance_time() {
  let start = nanos(500);
  let sandbox = Sandbox::builder().virtual_time(start).build().unwrap();
  let mut process = sandbox.root();
  let deadline = nanos(501);
  assert_eq!(
    process
      .block(Request::Poll {
        interests: vec![(u32::MAX, Interest::Readable)],
        deadline: Some(deadline),
      })
      .unwrap_err()
      .errno,
    Errno::Ebadf
  );
  assert_eq!(process.now(), start);
  let Reply::Pipe { read, .. } = process.block(Request::Pipe).unwrap() else {
    panic!("pipe reply");
  };
  assert_eq!(
    immediate(
      &mut process,
      Request::Poll {
        interests: vec![(read, Interest::Readable)],
        deadline: Some(deadline),
      }
    ),
    Reply::Ready(Vec::new())
  );
  assert_eq!(process.now(), deadline);
  let later = nanos(502);
  assert_eq!(
    process.request(empty_poll(Some(later))),
    Ok(Reply::Ready(Vec::new()))
  );
  assert_eq!(process.now(), later);
}

#[test]
fn concurrent_virtual_polls_and_timers_never_rewind_time() {
  let sandbox = Sandbox::builder().virtual_time(nanos(0)).build().unwrap();
  let barrier = Arc::new(Barrier::new(16));
  let threads: Vec<_> = (1..=16_u128)
    .map(|index| {
      let mut process = sandbox.root();
      let barrier = Arc::clone(&barrier);
      std::thread::spawn(move || {
        let deadline = nanos(index);
        barrier.wait();
        if index.is_multiple_of(2) {
          assert_eq!(process.delay_until(deadline), None);
        } else {
          assert_eq!(
            immediate(&mut process, empty_poll(Some(deadline))),
            Reply::Ready(Vec::new())
          );
        }
        assert!(process.now() >= deadline);
      })
    })
    .collect();
  for thread in threads {
    thread.join().unwrap();
  }
  assert_eq!(sandbox.root().now(), nanos(16));
}

#[test]
fn javascript_block_and_submit_share_virtual_poll_expiry() {
  let sandbox = Sandbox::builder().virtual_time(nanos(0)).build().unwrap();
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).unwrap();
  runner
    .start(
      r#"
      const first = __tick.block({op: "poll", interests: [], deadline: {seconds: 0, nanos: 1}});
      const second = await __tick.submit({op: "poll", interests: [], deadline: {seconds: 0, nanos: 2}});
      const now = __tick.block({op: "now", clock: "monotonic"});
      [first.value, second.value, now.value];
      "#,
    )
    .unwrap();
  assert_eq!(
    sandbox.root().run(&mut runner).unwrap().exited().unwrap(),
    Exit::Done(r#"[[],[],{"seconds":0,"nanos":2}]"#.to_owned())
  );
  assert_eq!(sandbox.root().now(), nanos(2));
}

#[test]
fn ready_descriptors_take_priority_over_virtual_poll_deadlines() {
  let start = nanos(500);
  let sandbox = Sandbox::builder().virtual_time(start).build().unwrap();
  let mut process = sandbox.root();
  let Reply::Pipe { read, write } = process.block(Request::Pipe).unwrap() else {
    panic!("pipe reply");
  };
  let request = Request::Poll {
    interests: vec![(read, Interest::Readable), (write, Interest::Writable)],
    deadline: Some(nanos(999_999)),
  };
  let expected = Reply::Ready(vec![(write, Interest::Writable)]);
  assert_eq!(immediate(&mut process, request.clone()), expected);
  assert_eq!(process.submit(1, request), Some(Ok(expected)));
  assert_eq!(process.now(), start);
}

#[test]
fn virtual_polls_without_deadlines_wait_for_descriptor_readiness() {
  let start = nanos(500);
  let sandbox = Sandbox::builder().virtual_time(start).build().unwrap();
  let mut process = sandbox.root();
  let Reply::Pipe { read, write } = process.block(Request::Pipe).unwrap() else {
    panic!("pipe reply");
  };
  let request = Request::Poll {
    interests: vec![(read, Interest::Readable)],
    deadline: None,
  };
  let Blocked::Waiting(mut waiting) = process.begin(request.clone()) else {
    panic!("empty pipe must wait");
  };
  assert_eq!(waiting.deadline(), None);
  assert_eq!(waiting.poll(Waker::noop()), Poll::Pending);
  assert_eq!(process.submit(1, request), None);
  assert_eq!(process.now(), start);
  process.block(Request::Close { fd: write }).unwrap();
  let expected = Reply::Ready(vec![(read, Interest::Readable)]);
  assert_eq!(waiting.wait(), Ok(expected.clone()));
  assert_eq!(process.wait(None)[0].result, Ok(expected));
  assert_eq!(process.now(), start);
}

#[test]
fn native_poll_deadlines_reach_the_sliced_driver() {
  let start = nanos(500);
  let clock = ManualClock::new(start);
  let sandbox = Sandbox::builder().clock(clock.function()).build().unwrap();
  let mut process = sandbox.root();
  let deadline = nanos(5_000_000_500);
  let before = Instant::now();
  let Blocked::Waiting(waiting) = process.begin(empty_poll(Some(deadline))) else {
    panic!("native poll must wait");
  };
  let after = Instant::now();
  let host_deadline = waiting.deadline().expect("native deadline");
  assert!(host_deadline >= before + Duration::from_secs(5));
  assert!(host_deadline <= after + Duration::from_secs(5));
  assert_eq!(process.now(), start);
  let gate = Arc::new(Gate::default());
  gate.admit(Waker::noop());
  let mut future = pin!(gate.wait(waiting));
  let mut context = Context::from_waker(Waker::noop());
  assert_eq!(future.as_mut().poll(&mut context), Poll::Pending);
  assert_eq!(gate.deadline(), Some(host_deadline));
  clock.set(deadline);
  assert_eq!(
    future.as_mut().poll(&mut context),
    Poll::Ready(Ok(Reply::Ready(Vec::new())))
  );
  assert_eq!(gate.deadline(), None);
}

#[test]
fn native_poll_waits_for_its_monotonic_deadline() {
  let sandbox = Sandbox::builder().build().unwrap();
  let mut process = sandbox.root();
  let before = process
    .block(Request::Now {
      clock: pocket_abi::Clock::Monotonic,
    })
    .and_then(Reply::time)
    .unwrap();
  let deadline = nanos(before.as_nanos() + 2_000_000);
  assert_eq!(
    process.block(empty_poll(Some(deadline))),
    Ok(Reply::Ready(Vec::new()))
  );
  let after = process
    .block(Request::Now {
      clock: pocket_abi::Clock::Monotonic,
    })
    .and_then(Reply::time)
    .unwrap();
  assert!(after >= deadline);
}
