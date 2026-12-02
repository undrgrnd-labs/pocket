use pocket_abi::{Effect, Errno, Reply, Request, ToolDescriptor};
use pocket_sandbox::{Caller, Host, Sandbox};
use pocket_vfs::Op;
use serde_json::Value;

struct Tools(Vec<ToolDescriptor>);

impl Host for Tools {
  fn tools(&self) -> Vec<ToolDescriptor> {
    self.0.clone()
  }

  fn call(
    &self,
    _caller: &Caller,
    _name: &str,
    arguments: pocket_contracts::VmBuffer<pocket_abi::Json>,
    _effect: Effect,
  ) -> Op<Value> {
    let arguments = arguments.to_value().expect("arguments are JSON");
    Op::ok(arguments)
  }
}

#[test]
fn fetch_is_reserved_for_network_delivery() {
  for effect in [Effect::Pure, Effect::Staged] {
    let result = Sandbox::builder()
      .host(Tools(vec![ToolDescriptor::new("fetch", [effect])]))
      .build();
    let error = result.expect_err("fetch must not be a host tool");
    assert_eq!(error.errno, Errno::Einval);
    assert!(error.message.contains("fetch"));
  }
}

#[test]
fn duplicate_tool_names_are_rejected() {
  let result = Sandbox::builder()
    .host(Tools(vec![
      ToolDescriptor::new("example.echo", [Effect::Pure]),
      ToolDescriptor::new("example.echo", [Effect::Staged]),
    ]))
    .build();
  let error = result.expect_err("tool names must be unambiguous");
  assert_eq!(error.errno, Errno::Einval);
  assert!(error.message.contains("example.echo"));
}

#[test]
fn distinct_names_preserve_the_host_descriptors() {
  let tools = vec![
    ToolDescriptor::new("fetch.data", [Effect::Pure]),
    ToolDescriptor::new("pocket.finish", [Effect::Staged]),
  ];
  let sandbox = Sandbox::builder()
    .host(Tools(tools.clone()))
    .build()
    .expect("distinct names");
  let Reply::Tools(listed) = sandbox
    .request(Request::List { namespace: None })
    .expect("list")
  else {
    panic!("expected tool descriptors");
  };
  assert_eq!(listed, tools);
}
