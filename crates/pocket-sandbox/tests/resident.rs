use pocket_abi::{Effect, MountCaps, Reply, Request, ToolDescriptor};
use pocket_sandbox::{Caller, Draft, Host, MemoryManifests, ProcessImage, Sandbox};
use pocket_vfs::{MemoryStore, Op};
use serde_json::{Value, json};

struct Tools;

impl Host for Tools {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new(
      "probe",
      [Effect::Pure, Effect::Immediate { idempotent: true }],
    )]
  }

  fn call(&self, _: &Caller, _: &str, _: Value, _: Effect) -> Op<Value> {
    Op::ok(Value::Null)
  }
}

#[test]
fn completed_tool_arguments_remain_counted_after_commit() {
  let sandbox = Sandbox::builder().host(Tools).build().unwrap();
  let before = sandbox.resident();
  let payload = "x".repeat(1 << 16);
  for _ in 0..16 {
    assert_eq!(
      sandbox
        .request(Request::Call {
          name: "probe".into(),
          arguments: json!({ "data": payload }),
          effect: None,
        })
        .unwrap(),
      Reply::Json(Value::Null)
    );
  }
  let retained = (16 * payload.len()) as u64;
  assert!(sandbox.resident() >= before + retained);
  assert_eq!(sandbox.clone().resident(), sandbox.resident());
  let effects = sandbox.effects();
  assert_eq!(effects.len(), 16);
  sandbox.commit().unwrap();
  sandbox.abort().unwrap();
  sandbox.trim();
  assert!(sandbox.resident() >= retained);
  assert_eq!(sandbox.effects(), effects);
}

#[test]
fn nested_values_are_counted_once_across_sandbox_handles() {
  let sandbox = Sandbox::builder().host(Tools).build().unwrap();
  let before = sandbox.resident();
  let payload = "x".repeat(1 << 16);
  let numbers = vec![Value::Null; 1 << 12];
  let retained = (payload.len() + numbers.len() * size_of::<Value>()) as u64;
  let request = Request::Call {
    name: "probe".into(),
    arguments: json!({ "outer": [{ "inner": payload }, numbers] }),
    effect: None,
  };
  sandbox.root().request(request.clone()).unwrap();
  let one = sandbox.resident() - before;
  assert!(one >= retained);
  assert!(one < retained + 4096, "{one}");
  sandbox.request(request).unwrap();
  let two = sandbox.resident() - before;
  assert!(two >= retained * 2);
  assert!(two < retained * 2 + 4096, "{two}");
  assert_eq!(sandbox.effects().len(), 2);
}

#[test]
fn empty_tool_arguments_still_count_history_storage() {
  let sandbox = Sandbox::builder().host(Tools).build().unwrap();
  let before = sandbox.resident();
  for _ in 0..1025 {
    sandbox
      .request(Request::Call {
        name: "probe".into(),
        arguments: Value::Null,
        effect: None,
      })
      .unwrap();
  }
  assert!(
    sandbox.resident()
      >= before + 1025 * size_of::<pocket_sandbox::EffectRecord>() as u64
  );
  assert_eq!(sandbox.effects().len(), 1025);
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
  assert_eq!(restored.effects(), source.effects());
  assert_eq!(history_bytes(&restored), history + owned_names as u64);
  let committed = restored.commit().unwrap();
  assert_eq!(committed.effects, draft.effects);
  assert_eq!(history_bytes(&restored), history + owned_names as u64);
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
