use pocket_abi::{
  Effect, Errno, Kernel, MountCaps, OpenFlags, Reply, Request, ToolDescriptor,
};
use pocket_sandbox::{
  Caller, Draft, EffectRecord, Host, Limits, MemoryManifests, ProcessImage, Sandbox,
};
use pocket_vfs::{MemoryStore, Op};
use serde_json::{Value, json};

struct Tools;

impl Host for Tools {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new(
      "probe",
      [
        Effect::Pure,
        Effect::Immediate { idempotent: true },
        Effect::Staged,
      ],
    )]
  }

  fn call(&self, _: &Caller, _: &str, _: Value, _: Effect) -> Op<Value> {
    Op::ok(Value::Null)
  }
}

/// Tool calls used to leave a copy of their arguments in the effect log,
/// whatever their class, and nothing ever let go of it.
#[test]
fn tool_arguments_are_not_kept() {
  let sandbox = Sandbox::builder().host(Tools).build().unwrap();
  let before = sandbox.resident();
  let payload = "x".repeat(1 << 16);
  for effect in [None, Some(Effect::Immediate { idempotent: true })] {
    for index in 0..16 {
      assert_eq!(
        sandbox
          .request(Request::Call {
            name: "probe".into(),
            arguments: json!({ "data": payload, "index": index }),
            effect,
          })
          .unwrap(),
        Reply::Json(Value::Null)
      );
    }
  }
  // Only the `Immediate` calls are recorded, each as a digest.
  let effects = sandbox.unrecorded();
  assert_eq!(effects.len(), 16);
  let arguments = effects[0].arguments.as_ref().expect("a digest");
  assert!(arguments.bytes > payload.len() as u64);
  assert_eq!(arguments.sha256.len(), 64);
  assert_ne!(effects[0].arguments, effects[1].arguments);
  let held = sandbox.resident() - before;
  assert!(held >= 16 * size_of::<EffectRecord>() as u64, "{held}");
  assert!(held < 16 * 1024, "{held}");
  assert_eq!(sandbox.clone().resident(), sandbox.resident());

  // A generation takes them in, and the sandbox lets them go.
  assert_eq!(sandbox.commit().unwrap().effects, effects);
  assert_eq!(sandbox.unrecorded(), []);
  assert_eq!(history_bytes(&sandbox), 0);
  assert!(!sandbox.interrupted());
}

#[test]
fn staged_values_are_counted_once_across_sandbox_handles() {
  let sandbox = Sandbox::builder().host(Tools).build().unwrap();
  let before = sandbox.resident();
  let payload = "x".repeat(1 << 16);
  let numbers = vec![Value::Null; 1 << 12];
  let retained = (payload.len() + numbers.len() * size_of::<Value>()) as u64;
  let request = Request::Call {
    name: "probe".into(),
    arguments: json!({ "outer": [{ "inner": payload }, numbers] }),
    effect: Some(Effect::Staged),
  };
  sandbox.root().request(request.clone()).unwrap();
  let one = sandbox.resident() - before;
  assert!(one >= retained);
  assert!(one < retained + 4096, "{one}");
  sandbox.request(request).unwrap();
  let two = sandbox.resident() - before;
  assert!(two >= retained * 2);
  assert!(two < retained * 2 + 4096, "{two}");
  assert_eq!(sandbox.outbox().len(), 2);
}

#[test]
fn every_kept_effect_record_is_counted() {
  let sandbox = Sandbox::builder().host(Tools).build().unwrap();
  let before = sandbox.resident();
  for index in 0..1025 {
    sandbox
      .request(Request::Call {
        name: "probe".into(),
        arguments: Value::from(index),
        effect: Some(Effect::Immediate { idempotent: true }),
      })
      .unwrap();
  }
  assert!(sandbox.resident() >= before + 1025 * size_of::<EffectRecord>() as u64);
  assert_eq!(sandbox.unrecorded().len(), 1025);
}

/// Every write to a mount used to add a record, whatever its class, and
/// nothing ever let go of them.
#[test]
fn writes_leave_one_record_for_a_run_and_none_once_committed() {
  for caps in [MountCaps::VERSIONED, MountCaps::EXTERNAL] {
    let sandbox = Sandbox::builder()
      .root(MemoryStore::new(caps).open())
      .manifests(MemoryManifests::new("writes"))
      .build()
      .unwrap();
    let mut root = sandbox.root();
    let Some(Ok(Reply::Fd(fd))) = root.submit(
      0,
      Request::Open {
        path: "/f".into(),
        flags: OpenFlags::create_truncate(),
        mode: 0o644,
      },
    ) else {
      panic!("open")
    };
    let before = sandbox.resident();
    for call in 1..=1000 {
      let reply = root.submit(
        call,
        Request::Write {
          fd,
          offset: Some(0),
          data: vec![1],
        },
      );
      assert!(matches!(reply, Some(Ok(_))), "{reply:?}");
    }
    let effects = sandbox.unrecorded();
    if caps == MountCaps::VERSIONED {
      assert_eq!(effects, []);
    } else {
      // The open that created the file, then the run of writes.
      let runs: Vec<(&str, u64)> = effects
        .iter()
        .map(|record| (record.name.as_ref(), record.count))
        .collect();
      assert_eq!(runs, [("open", 1), ("write", 1000)]);
    }
    assert!(sandbox.resident() < before + 8192);
    let manifest = sandbox.commit().unwrap();
    assert_eq!(manifest.effects, effects);
    assert_eq!(sandbox.unrecorded(), []);

    // A write after the commit is a new record, not one the generation has.
    let reply = root.submit(
      1001,
      Request::Write {
        fd,
        offset: Some(0),
        data: vec![2],
      },
    );
    assert!(matches!(reply, Some(Ok(_))), "{reply:?}");
    let after = sandbox.unrecorded();
    assert_eq!(after.len(), usize::from(caps == MountCaps::EXTERNAL));
    assert!(after.iter().all(|record| record.count == 1));
  }
}

#[test]
fn an_immediate_call_the_effect_log_has_no_room_for_is_refused_until_a_commit() {
  let sandbox = Sandbox::builder()
    .host(Tools)
    .manifests(MemoryManifests::new("full"))
    .limits(Limits {
      sandbox_bytes: 4096,
      ..Limits::default()
    })
    .build()
    .unwrap();
  let call = |index: u64| {
    sandbox.request(Request::Call {
      name: "probe".into(),
      arguments: Value::from(index),
      effect: Some(Effect::Immediate { idempotent: true }),
    })
  };
  let mut index = 0;
  let error = loop {
    match call(index) {
      Ok(_) => index += 1,
      Err(error) => break error,
    }
    assert!(index < 1000, "the effect log is never full");
  };
  assert_eq!(error.errno, Errno::Eagain, "{error}");
  assert!(error.message.contains("commit"), "{error}");
  assert_eq!(sandbox.unrecorded().len() as u64, index);
  sandbox.commit().unwrap();
  call(index).expect("a commit makes room");
}

#[test]
fn deserialized_draft_effects_are_counted_after_swap_in() {
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let log = MemoryManifests::new("resident");
  let build = || {
    Sandbox::builder()
      .root(files.open())
      .manifests(log.clone())
      .host(Tools)
      .build()
      .unwrap()
  };
  let source = build();
  source
    .request(Request::Call {
      name: "probe".into(),
      arguments: json!({ "data": "x".repeat(1 << 16) }),
      effect: Some(Effect::Immediate { idempotent: true }),
    })
    .unwrap();
  let draft = source.draft(vec![ProcessImage::root("image")]).unwrap();
  let history = history_bytes(&source);
  let draft: Draft =
    serde_json::from_slice(&serde_json::to_vec(&draft).unwrap()).unwrap();
  let owned_names: usize = draft.effects.iter().map(|effect| effect.name.len()).sum();
  let restored = build();
  restored.swap_in(&draft).unwrap();
  assert_eq!(restored.unrecorded(), source.unrecorded());
  assert_eq!(history_bytes(&restored), history + owned_names as u64);
  let committed = restored.commit().unwrap();
  assert_eq!(committed.effects, draft.effects);
  assert_eq!(history_bytes(&restored), 0);
}

fn history_bytes(sandbox: &Sandbox) -> u64 {
  sandbox.resident()
    - sandbox
      .vfs()
      .mounted()
      .iter()
      .map(|(_, txn)| txn.resident())
      .sum::<u64>()
}
