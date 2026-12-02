use std::sync::{Arc, Mutex};

use pocket_abi::{
  Clock, Effect, Errno, ExitStatus, MountCaps, OpenFlags, Pid, Reply, Request, Stdio,
  SysError, SysResult, Timestamp, ToolDescriptor, lock,
};
use pocket_sandbox::{
  Caller, ClockState, DirStore, Executable, Host, Launched, Launcher, Limits, Manifests,
  ManualClock, MemoryManifests, OutboxEntry, Process, ProcessImage, Sandbox,
};
use pocket_vfs::{MemoryStore, Op};
use serde_json::{Value, json};

fn random(sandbox: &Sandbox, len: u32) -> Vec<u8> {
  sandbox
    .root()
    .request(Request::Random { len })
    .unwrap()
    .bytes()
    .unwrap()
}

fn now(sandbox: &Sandbox, clock: Clock) -> Timestamp {
  match sandbox.root().request(Request::Now { clock }).unwrap() {
    Reply::Time(time) => time,
    reply => panic!("expected time, got {reply:?}"),
  }
}

fn nanos(value: u64) -> Timestamp {
  Timestamp::from_nanos(u128::from(value))
}

#[test]
fn seeded_entropy_continues_after_reopened_checkpoint_and_fork() {
  let dir = tempfile::tempdir().unwrap();
  let store = DirStore::open(dir.path()).unwrap();
  let sandbox = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(store.manifests("source").unwrap())
    .seed(42)
    .build()
    .unwrap();
  let first = random(&sandbox, 13);
  sandbox
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  let expected = random(&sandbox, 21);
  assert_ne!(&expected[..first.len()], first);
  drop(sandbox);
  drop(store);

  let store = DirStore::open(dir.path()).unwrap();
  let restored = Sandbox::builder()
    .root(MemoryStore::durable(MountCaps::VERSIONED, store.clone()).open())
    .manifests(store.manifests("source").unwrap())
    .seed(999)
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  assert_eq!(random(&restored, 21), expected);

  let files = MemoryStore::new(MountCaps::VERSIONED);
  let log = MemoryManifests::new("parent");
  let parent = Sandbox::builder()
    .root(files.open())
    .manifests(log.clone())
    .seed(7)
    .build()
    .unwrap();
  random(&parent, 19);
  parent
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  let child = Sandbox::builder()
    .root(files.open())
    .manifests(log.fork("child"))
    .build()
    .unwrap();
  child.restore_process().unwrap();
  assert_eq!(random(&parent, 31), random(&child, 31));
  let next = random(&parent, 17);
  assert_eq!(random(&child, 17), next);
}

#[test]
fn a_draft_preserves_rng_and_virtual_time_without_builder_configuration() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let log = MemoryManifests::new("draft");
  let source = Sandbox::builder()
    .root(files.open())
    .manifests(log.clone())
    .seed(123)
    .virtual_time(nanos(1_000_000))
    .build()
    .unwrap();
  random(&source, 7);
  source.root().delay_until(nanos(20_000_000));
  let draft = source.draft(vec![ProcessImage::root("image")]).unwrap();
  let expected = random(&source, 32);
  drop(source);

  let restored = Sandbox::builder()
    .root(files.open())
    .manifests(log)
    .build()
    .unwrap();
  restored.swap_in(&draft).unwrap();
  restored.resume(&draft, None).unwrap();
  assert_eq!(random(&restored, 32), expected);
  assert_eq!(now(&restored, Clock::Realtime), nanos(20_000_000));
  assert_eq!(now(&restored, Clock::Monotonic), nanos(20_000_000));
  assert_eq!(restored.root().delay_until(nanos(30_000_000)), None);
  assert_eq!(now(&restored, Clock::Realtime), nanos(30_000_000));
}

#[test]
fn native_monotonic_time_resumes_from_capture_and_realtime_follows_the_host() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let log = MemoryManifests::new("clock");
  let source_clock = ManualClock::new(nanos(500));
  let source = Sandbox::builder()
    .root(files.open())
    .manifests(log.clone())
    .clock(source_clock.function())
    .build()
    .unwrap();
  source_clock.set(nanos(1500));
  source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  drop(source);

  let host_clock = ManualClock::new(nanos(50));
  let restored = Sandbox::builder()
    .root(files.open())
    .manifests(log)
    .clock(host_clock.function())
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  assert_eq!(now(&restored, Clock::Monotonic), nanos(1500));
  assert_eq!(now(&restored, Clock::Realtime), nanos(50));
  host_clock.set(nanos(75));
  assert_eq!(now(&restored, Clock::Monotonic), nanos(1525));
  assert_eq!(now(&restored, Clock::Realtime), nanos(75));
}

#[test]
fn a_virtual_destination_keeps_its_own_clock_when_the_saved_one_was_native() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let log = MemoryManifests::new("virtual-destination");
  let source_clock = ManualClock::new(nanos(1500));
  let source = Sandbox::builder()
    .root(files.open())
    .manifests(log.clone())
    .clock(source_clock.function())
    .build()
    .unwrap();
  source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  drop(source);

  let restored = Sandbox::builder()
    .root(files.open())
    .manifests(log)
    .virtual_time(nanos(9000))
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  assert_eq!(now(&restored, Clock::Monotonic), nanos(9000));
  assert_eq!(restored.root().delay_until(nanos(12_000)), None);
  assert_eq!(now(&restored, Clock::Realtime), nanos(12_000));
}

struct Exits;

impl Launcher for Exits {
  fn launch(&self, _: Executable, launched: Launched) -> SysResult<()> {
    launched.exit(23);
    Ok(())
  }
}

fn spawn_request() -> Request {
  Request::Spawn {
    program: "/child".into(),
    args: Vec::new(),
    env: Vec::new(),
    cwd: None,
    stdio: [Stdio::Null; 3],
    fds: Vec::new(),
  }
}

fn child(process: &Process) -> Pid {
  process
    .request(spawn_request())
    .unwrap()
    .spawned()
    .unwrap()
    .0
}

fn wait(process: &Process, pid: Pid) -> ExitStatus {
  process
    .request(Request::Wait {
      pid: Some(pid),
      no_hang: true,
    })
    .unwrap()
    .waited()
    .unwrap()
    .unwrap()
    .1
}

#[test]
fn exited_children_parentage_and_pid_allocation_survive_recovery() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let log = MemoryManifests::new("processes");
  let source = Sandbox::builder()
    .exec("/")
    .root(files.open())
    .manifests(log.clone())
    .launcher(Exits)
    .build()
    .unwrap();
  source
    .request(Request::WriteFile {
      path: "/child".into(),
      data: b"#!/interpreter\nexit\n".to_vec(),
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o755,
      atomic: false,
    })
    .unwrap();
  let reaped = child(&source.root());
  assert_eq!(wait(&source.root(), reaped).code, 23);
  let zombie = child(&source.root());
  let host_child = source
    .request(spawn_request())
    .unwrap()
    .spawned()
    .unwrap()
    .0;
  source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  drop(source);

  let restricted = Sandbox::builder()
    .exec("/")
    .root(files.open())
    .manifests(log.clone())
    .limits(Limits {
      processes: 1,
      ..Limits::default()
    })
    .build()
    .unwrap();
  assert_eq!(
    restricted.restore_process().unwrap_err().errno,
    Errno::Eagain
  );

  let restored = Sandbox::builder()
    .exec("/")
    .root(files.open())
    .manifests(log)
    .launcher(Exits)
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  assert_eq!(
    restored
      .request(Request::Wait {
        pid: Some(zombie),
        no_hang: true
      })
      .unwrap_err()
      .errno,
    Errno::Echild
  );
  assert_eq!(wait(&restored.root(), zombie).code, 23);
  assert_eq!(
    restored
      .root()
      .request(Request::Wait {
        pid: Some(reaped),
        no_hang: true
      })
      .unwrap_err()
      .errno,
    Errno::Echild
  );
  assert_eq!(
    restored
      .request(Request::Wait {
        pid: Some(host_child),
        no_hang: true
      })
      .unwrap()
      .waited()
      .unwrap()
      .unwrap()
      .1
      .code,
    23
  );
  assert!(child(&restored.root()) > host_child);
}

#[derive(Clone, Default)]
struct Publishes(Arc<Mutex<Vec<String>>>);

impl Host for Publishes {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor {
      name: "send".into(),
      description: String::new(),
      input_schema: json!({}),
      output_schema: json!({}),
      effects: vec![Effect::Staged],
      default_effect: Effect::Staged,
    }]
  }

  fn call(
    &self,
    _: &Caller,
    _: &str,
    _: pocket_contracts::VmBuffer<pocket_abi::Json>,
    _: Effect,
  ) -> Op<Value> {
    Op::ok(Value::Null)
  }

  fn publish(&self, _: &OutboxEntry, key: &str) -> Op<()> {
    lock(&self.0).push(key.to_owned());
    Op::err(SysError::io("lost acknowledgement"))
  }
}

fn stage(sandbox: &Sandbox) {
  sandbox
    .root()
    .request(Request::Call {
      name: "send".into(),
      arguments: Value::Null.into(),
      effect: Some(Effect::Staged),
    })
    .unwrap();
}

#[test]
fn checkpoint_effect_sequences_continue_and_delivery_retries_keep_their_identity() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let log = MemoryManifests::new("parent");
  let host = Publishes::default();
  let source = Sandbox::builder()
    .root(files.open())
    .manifests(log.clone())
    .host(host.clone())
    .build()
    .unwrap();
  stage(&source);
  let saved = source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  let sequence = saved.outbox[0].sequence;
  source.deliver().unwrap();
  let original = lock(&host.0)[0].clone();
  drop(source);

  let restored = Sandbox::builder()
    .root(files.open())
    .manifests(log.clone())
    .host(host.clone())
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  restored.deliver().unwrap();
  assert_eq!(lock(&host.0)[1], original);
  stage(&restored);
  let next = restored
    .checkpoint(vec![ProcessImage::root("next")])
    .unwrap();
  assert!(next.outbox[0].sequence > sequence);

  let fork = Sandbox::builder()
    .root(files.open())
    .manifests(log.fork("child"))
    .host(host.clone())
    .build()
    .unwrap();
  fork.restore_process().unwrap();
  stage(&fork);
  let forked = fork.checkpoint(vec![ProcessImage::root("fork")]).unwrap();
  assert!(forked.outbox[0].sequence > next.outbox[0].sequence);
  fork.deliver().unwrap();
  assert_ne!(lock(&host.0).last().unwrap(), &original);
}

#[test]
fn legacy_kernel_state_remains_readable_and_invalid_runtime_is_rejected() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let source = Sandbox::builder().root(files.open()).build().unwrap();
  source
    .root()
    .request(Request::Mkdir {
      path: "/saved".into(),
      recursive: false,
      mode: 0o755,
    })
    .unwrap();
  source
    .root()
    .request(Request::Chdir {
      path: "/saved".into(),
    })
    .unwrap();
  let manifest = source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  let mut legacy = serde_json::to_value(&manifest).unwrap();
  legacy["kernel"]["version"] = json!(1);
  legacy["kernel"].as_object_mut().unwrap().remove("runtime");
  legacy["kernel"]["processes"][0]
    .as_object_mut()
    .unwrap()
    .remove("finished");
  let old = MemoryManifests::new("old");
  old
    .swap(None, serde_json::from_value(legacy).unwrap())
    .wait()
    .unwrap();
  let restored = Sandbox::builder()
    .root(files.open())
    .manifests(old)
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  assert_eq!(
    restored.root().request(Request::Cwd).unwrap(),
    Reply::Path("/saved".into())
  );

  for invalid in 0..5 {
    let mut saved = manifest.clone();
    let kernel = saved.kernel.as_mut().unwrap();
    match invalid {
      0 => kernel.runtime = None,
      1 => kernel.runtime.as_mut().unwrap().table.next = 1,
      2 => {
        let table = &mut kernel.runtime.as_mut().unwrap().table;
        table.entries.push(table.entries[0].clone());
      }
      3 => {
        let clock = &mut kernel.runtime.as_mut().unwrap().clock;
        clock.virtual_time = true;
        clock.realtime = nanos(1);
        clock.monotonic = nanos(2);
      }
      _ => kernel.runtime.as_mut().unwrap().clock.monotonic.nanos = 1_000_000_000,
    }
    let log = MemoryManifests::new(format!("invalid-{invalid}"));
    log.swap(None, saved).wait().unwrap();
    let restored = Sandbox::builder()
      .root(files.open())
      .manifests(log)
      .build()
      .unwrap();
    assert_eq!(restored.restore_process().unwrap_err().errno, Errno::Einval);
    assert_eq!(
      restored.root().request(Request::Cwd).unwrap(),
      Reply::Path("/".into())
    );
  }
}

#[test]
fn exhausted_process_ids_fail_without_wrapping_or_replacing_an_entry() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let source = Sandbox::builder()
    .exec("/")
    .root(files.open())
    .build()
    .unwrap();
  source
    .request(Request::WriteFile {
      path: "/child".into(),
      data: b"#!/interpreter\nexit\n".to_vec(),
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o755,
      atomic: false,
    })
    .unwrap();
  let mut manifest = source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  manifest
    .kernel
    .as_mut()
    .unwrap()
    .runtime
    .as_mut()
    .unwrap()
    .table
    .next = Pid::MAX;
  let log = MemoryManifests::new("exhausted");
  log.swap(None, manifest).wait().unwrap();
  let restored = Sandbox::builder()
    .exec("/")
    .root(files.open())
    .manifests(log)
    .launcher(Exits)
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  for _ in 0..2 {
    assert_eq!(
      restored.root().request(spawn_request()).unwrap_err().errno,
      Errno::Eagain
    );
  }
  let saved = restored
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  let table = &saved.kernel.unwrap().runtime.unwrap().table;
  assert_eq!(table.next, Pid::MAX);
  assert_eq!(table.entries.len(), 2);
}

#[test]
fn restored_clocks_saturate_without_moving_backwards() {
  let maximum = Timestamp {
    seconds: u64::MAX,
    nanos: 999_999_999,
  };
  let clock = ManualClock::new(Timestamp {
    nanos: 999_999_998,
    ..maximum
  });
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let log = MemoryManifests::new("maximum-clock");
  let source = Sandbox::builder()
    .root(files.open())
    .manifests(log.clone())
    .clock(clock.function())
    .build()
    .unwrap();
  source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  let host = ManualClock::new(Timestamp::ZERO);
  let restored = Sandbox::builder()
    .root(files.open())
    .manifests(log)
    .clock(host.function())
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  host.set(nanos(2));
  assert_eq!(now(&restored, Clock::Monotonic), maximum);
  host.set(nanos(500));
  assert_eq!(now(&restored, Clock::Monotonic), maximum);
  clock.advance_millis(1);
  assert_eq!(clock.now(), maximum);
  clock.advance_millis(u64::MAX);
  assert_eq!(clock.now(), maximum);
}

#[test]
fn a_finished_root_restores_without_becoming_a_live_process() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let source = Sandbox::builder().root(files.open()).build().unwrap();
  let manifest = source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  let mut finished = manifest.clone();
  let kernel = finished.kernel.as_mut().unwrap();
  kernel.processes[0].fds.clear();
  kernel.processes[0].finished = true;
  kernel.processes[0].exit = Some(23);
  kernel.files.clear();
  kernel.pipes.clear();
  kernel
    .runtime
    .as_mut()
    .unwrap()
    .table
    .entries
    .retain(|entry| entry.pid != 1);
  let log = MemoryManifests::new("finished");
  log.swap(None, finished).wait().unwrap();
  let restored = Sandbox::builder()
    .root(files.open())
    .manifests(log.clone())
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  assert!(restored.process(1).is_none());
  restored.restore_process().unwrap();
  assert!(restored.process(1).is_none());
}

#[test]
fn a_virtual_destination_never_moves_monotonic_time_backwards() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let log = MemoryManifests::new("virtual-behind");
  let source = Sandbox::builder()
    .root(files.open())
    .manifests(log.clone())
    .clock(ManualClock::new(nanos(50_000)).function())
    .build()
    .unwrap();
  source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  drop(source);

  let restored = Sandbox::builder()
    .root(files.open())
    .manifests(log)
    .virtual_time(nanos(9000))
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  assert_eq!(now(&restored, Clock::Monotonic), nanos(50_000));
  assert_eq!(restored.root().delay_until(nanos(60_000)), None);
  assert_eq!(now(&restored, Clock::Monotonic), nanos(60_000));
}

#[test]
fn a_native_sandbox_returns_to_native_time_after_a_virtual_restore() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let source = Sandbox::builder()
    .root(files.open())
    .clock(ManualClock::new(nanos(1500)).function())
    .build()
    .unwrap();
  let native = source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  let mut saved = native.clone();
  saved
    .kernel
    .as_mut()
    .unwrap()
    .runtime
    .as_mut()
    .unwrap()
    .clock = ClockState {
    realtime: nanos(1000),
    monotonic: nanos(1000),
    virtual_time: true,
  };
  let log = MemoryManifests::new("virtual-then-native");
  log.swap(None, saved).wait().unwrap();

  let host_clock = ManualClock::new(nanos(50));
  let restored = Sandbox::builder()
    .root(files.open())
    .manifests(log.clone())
    .clock(host_clock.function())
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  assert_eq!(now(&restored, Clock::Realtime), nanos(1000));

  log
    .swap(
      Some(1),
      pocket_sandbox::Manifest {
        generation: 2,
        ..native
      },
    )
    .wait()
    .unwrap();
  restored.restore_process().unwrap();
  assert_eq!(now(&restored, Clock::Monotonic), nanos(1500));
  assert_eq!(now(&restored, Clock::Realtime), nanos(50));
  assert_eq!(
    restored.root().delay_until(nanos(80)),
    Some(std::time::Duration::from_nanos(30))
  );
}

#[test]
fn a_restore_never_reissues_a_pid_this_sandbox_gave_out() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let log = MemoryManifests::new("pids");
  let source = Sandbox::builder()
    .exec("/")
    .root(files.open())
    .manifests(log.clone())
    .build()
    .unwrap();
  source
    .request(Request::WriteFile {
      path: "/child".into(),
      data: b"#!/interpreter\nexit\n".to_vec(),
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o755,
      atomic: false,
    })
    .unwrap();
  source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  drop(source);

  let restored = Sandbox::builder()
    .exec("/")
    .root(files.open())
    .manifests(log)
    .launcher(Exits)
    .build()
    .unwrap();
  let earlier = restored
    .request(spawn_request())
    .unwrap()
    .spawned()
    .unwrap()
    .0;
  restored
    .request(Request::Wait {
      pid: Some(earlier),
      no_hang: true,
    })
    .unwrap();
  restored.restore_process().unwrap();
  assert!(child(&restored.root()) > earlier);
}

#[test]
fn exhausted_effect_identities_fail_without_reusing_a_sequence() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let source = Sandbox::builder().root(files.open()).build().unwrap();
  let mut manifest = source
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  manifest
    .kernel
    .as_mut()
    .unwrap()
    .runtime
    .as_mut()
    .unwrap()
    .sequence = u64::MAX;
  let log = MemoryManifests::new("exhausted-effects");
  log.swap(None, manifest).wait().unwrap();
  let restored = Sandbox::builder()
    .root(files.open())
    .manifests(log)
    .host(Publishes::default())
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  for _ in 0..2 {
    let error = restored
      .root()
      .request(Request::Call {
        name: "send".into(),
        arguments: Value::Null.into(),
        effect: Some(Effect::Staged),
      })
      .unwrap_err();
    assert_eq!(error.errno, Errno::Eagain);
  }
  let saved = restored
    .checkpoint(vec![ProcessImage::root("image")])
    .unwrap();
  assert_eq!(saved.outbox, Vec::<OutboxEntry>::new());
  assert_eq!(saved.kernel.unwrap().runtime.unwrap().sequence, u64::MAX);
}
