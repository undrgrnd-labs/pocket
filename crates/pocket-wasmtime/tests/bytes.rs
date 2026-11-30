use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use pocket_abi::{Exit, Runner, lock};
use pocket_sandbox::VmBuffer;
use pocket_sandbox::{Budget, FetchRequest, FetchResponse, Network, Run, Sandbox};
use pocket_vfs::{BlobFs, Blobs, Op};
use pocket_wasmtime::WasmRunner;

struct Later<T>(Option<T>, bool);

impl<T: Unpin> Future for Later<T> {
  type Output = T;

  fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<T> {
    if self.1 {
      return Poll::Ready(self.0.take().expect("polled after completion"));
    }
    self.1 = true;
    context.waker().wake_by_ref();
    Poll::Pending
  }
}

fn later<T: Send + Unpin + 'static>(value: T) -> Op<T> {
  Op::later(async move { Ok(Later(Some(value), false).await) })
}

fn every_byte() -> Vec<u8> {
  (0..=255).collect()
}

#[derive(Debug, Clone, Default)]
struct Slow(Arc<Mutex<BTreeMap<String, Vec<u8>>>>);

impl Blobs for Slow {
  fn get(&self, key: &str, max: u64) -> Op<Option<Vec<u8>>> {
    match pocket_vfs::get_within(key, lock(&self.0).get(key).map(Vec::as_slice), max) {
      Ok(found) => later(found),
      Err(error) => Op::err(error),
    }
  }

  fn put(&self, key: &str, data: Vec<u8>) -> Op<()> {
    lock(&self.0).insert(key.to_owned(), data);
    later(())
  }
}

#[derive(Debug, Clone, Default)]
struct Echo(Arc<Mutex<Vec<Vec<u8>>>>);

impl Network for Echo {
  fn fetch(
    &self,
    request: VmBuffer<FetchRequest>,
    _budget: Budget,
  ) -> Op<VmBuffer<FetchResponse>> {
    lock(&self.0).push(request.into_inner().body);
    later(FetchResponse::unbudgeted(200, Vec::new(), every_byte()))
  }
}

const SCRIPT: &str = r#"
  const fs = await import("node:fs");
  const fsp = await import("node:fs/promises");
  const all = Buffer.from(Array.from({ length: 256 }, (_, i) => i));
  fs.writeFileSync("/all.bin", all);
  const whole = fs.readFileSync("/all.bin");
  const fd = fs.openSync("/all.bin", "r+");
  const part = Buffer.alloc(4);
  fs.readSync(fd, part, 0, 4, 252);
  fs.writeSync(fd, Buffer.from([9, 9]), 0, 2, 1);
  const chunked = fs.readFileSync(fd);
  fs.closeSync(fd);
  await fsp.writeFile("/later/blob.bin", all);
  const slow = await fsp.readFile("/later/blob.bin");
  const response = await fetch("https://example.com/echo", { method: "POST", body: "héllo" });
  const body = Buffer.from(await response.arrayBuffer());
  [
    whole.length, whole[0], whole[255],
    Array.from(part),
    chunked.length,
    Array.from(fs.readFileSync("/all.bin").subarray(0, 4)),
    slow.length, slow[200],
    body.length, body[129],
    await response.text().then((text) => text.length),
  ];
"#;

fn run() -> (Exit, Vec<Vec<u8>>) {
  let network = Echo::default();
  let sandbox = Sandbox::builder()
    .mount("/later", BlobFs::new(Slow::default()))
    .network(network.clone())
    .build()
    .expect("sandbox");
  let mut runner = WasmRunner::new(Box::new(sandbox.root())).expect("wasm");
  runner.start(SCRIPT).expect("start");
  let Run::Exited(exit) = sandbox.root().run(&mut runner).expect("run") else {
    panic!("unexpected hold");
  };
  let sent = network.0.lock().expect("lock").clone();
  (exit, sent)
}

#[test]
fn binary_data_crosses_every_path() {
  let (exit, sent) = run();
  assert_eq!(
    exit,
    Exit::Done(
      "[256,0,255,[252,253,254,255],256,[0,9,9,3],256,200,256,129,256]".to_owned()
    )
  );
  assert_eq!(sent, ["héllo".as_bytes().to_vec()]);
}
