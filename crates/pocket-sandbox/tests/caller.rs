//! A host call knows which process, in which sandbox, made it.

use std::sync::{Arc, Mutex};

use pocket_abi::{Effect, Pid, Reply, Request, ToolDescriptor};
use pocket_sandbox::{Caller, Host, MemoryManifests, Sandbox};
use pocket_vfs::Op;
use serde_json::{Value, json};

/// Reads `/note.txt` in whichever sandbox calls it, and notes who called.
#[derive(Default)]
struct Reader {
  callers: Mutex<Vec<(Pid, String)>>,
}

impl Host for Reader {
  fn tools(&self) -> Vec<ToolDescriptor> {
    vec![ToolDescriptor::new("note.read", [Effect::Pure])]
  }

  fn call(
    &self,
    caller: &Caller,
    _name: &str,
    _arguments: Value,
    _effect: Effect,
  ) -> Op<Value> {
    self
      .callers
      .lock()
      .unwrap()
      .push((caller.pid(), caller.context()));
    let read = caller.request(Request::read_file("/note.txt"));
    Op::Ready(
      read
        .and_then(Reply::bytes)
        .map(|bytes| Value::String(String::from_utf8(bytes).expect("utf-8"))),
    )
  }
}

fn sandbox(host: Arc<dyn Host>, context: &str, note: &str) -> Sandbox {
  let sandbox = Sandbox::builder()
    .host_shared(host)
    .manifests(MemoryManifests::new(context))
    .build()
    .expect("sandbox");
  sandbox
    .write_file("/note.txt", note.as_bytes(), 0o644)
    .expect("write");
  sandbox
}

fn call(sandbox: &Sandbox, name: &str) -> Value {
  sandbox
    .root()
    .request(Request::Call {
      name: name.to_owned(),
      arguments: json!({}),
      effect: None,
    })
    .and_then(Reply::json)
    .expect("call")
}

#[test]
fn a_shared_host_acts_on_the_sandbox_that_called_it() {
  let reader = Arc::new(Reader::default());
  let first = sandbox(reader.clone(), "first", "one");
  let second = sandbox(reader.clone(), "second", "two");

  assert_eq!(call(&first, "note.read"), json!("one"));
  assert_eq!(call(&second, "note.read"), json!("two"));
  assert_eq!(
    *reader.callers.lock().unwrap(),
    [(1, "first".to_owned()), (1, "second".to_owned())]
  );
}
