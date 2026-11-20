use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use pocket_abi::{
  CallId, Errno, Exit, Kernel, Reply, Request, Runner, SysError, SysResult,
};
use pocket_sandbox::Sandbox;
use pocket_wasmtime::WasmRunner;
use serde_json::json;

#[derive(Clone, Copy)]
enum Writes {
  Short,
  Zero,
  Oversized,
  Error,
}

struct Limited {
  sandbox: Sandbox,
  writes: Writes,
  requests: Arc<Mutex<Vec<Request>>>,
}

impl Kernel for Limited {
  fn submit(&mut self, _call: CallId, request: Request) -> Option<SysResult<Reply>> {
    Some(self.block(request))
  }

  fn block(&mut self, mut request: Request) -> SysResult<Reply> {
    let mut requests = self.requests.lock().expect("requests");
    requests.push(request.clone());
    assert!(requests.len() < 200, "write retries must make progress");
    drop(requests);
    if let Request::Write { data, .. } = &mut request {
      if data.len() < 8 {
        match self.writes {
          Writes::Short => {}
          Writes::Zero => return Ok(Reply::Count(0)),
          Writes::Oversized => return Ok(Reply::Count(data.len() as u64 + 1)),
          Writes::Error => return Err(SysError::new(Errno::Eacces, "access denied")),
        }
      }
      data.truncate(2);
    }
    self.sandbox.root().block(request)
  }
}

const SURFACES: &str = r#"
  const fs = await import("node:fs");
  const fsp = await import("node:fs/promises");
  let callbacks = 0;
  async function invoke(surface, name, ...args) {
    if (surface === "sync") return fs[`${name}Sync`](...args);
    if (surface === "promise") return fsp[name](...args);
    return new Promise((resolve, reject) => {
      fs[name](...args, (error, value) => {
        callbacks += 1;
        if (error) reject(error);
        else resolve(value);
      });
    });
  }
  const surfaces = ["sync", "callback", "promise"];
"#;

fn run(writes: Writes, source: &str) -> (Exit, Vec<Request>) {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  let requests = Arc::new(Mutex::new(Vec::new()));
  let kernel = Limited {
    sandbox: sandbox.clone(),
    writes,
    requests: requests.clone(),
  };
  let mut runner = WasmRunner::new(Box::new(kernel)).expect("runner");
  requests.lock().expect("requests").clear();
  runner
    .start(&format!("{SURFACES}\n{source}"))
    .expect("start");
  let exit = sandbox
    .root()
    .run(&mut runner)
    .expect("run")
    .exited()
    .expect("exit");
  let requests = requests.lock().expect("requests").clone();
  (exit, requests)
}

#[test]
fn fd_write_file_retries_short_writes_on_every_surface() {
  let (exit, requests) = run(
    Writes::Short,
    r#"
    const results = [];
    for (const name of ["writeFile", "appendFile"]) {
      for (const surface of surfaces) {
        const path = `/${name}-${surface}`;
        const fd = fs.openSync(path, "w+");
        const values = [];
        values.push(await invoke(surface, name, fd, "abcdefgh"));
        values.push(await invoke(surface, name, fd, "c3a9cf80", { encoding: "hex", flag: "w" }));
        values.push(await invoke(surface, name, fd, new Uint8Array([0, 120, 121, 0]).subarray(1, 3)));
        values.push(await invoke(surface, name, fd, ""));
        values.push(await invoke(surface, name, fd, new ArrayBuffer(0)));
        results.push([fs.readFileSync(path, "utf8"), fs.fstatSync(fd).size, values.every(value => value === undefined)]);
        fs.closeSync(fd);
      }
    }
    [results, callbacks];
    "#,
  );
  assert_eq!(
    exit,
    Exit::Done(json!([vec![json!(["abcdefghéπxy", 14, true]); 6], 10]).to_string())
  );
  let lengths: Vec<_> = requests
    .iter()
    .filter_map(|request| match request {
      Request::Write { data, offset, .. } => {
        assert_eq!(*offset, None);
        Some(data.len())
      }
      _ => None,
    })
    .collect();
  assert_eq!(lengths, [8, 6, 4, 2, 4, 2, 2].repeat(6));
  assert_eq!(
    requests
      .iter()
      .filter(|request| matches!(request, Request::Open { .. }))
      .count(),
    6
  );
  let written_fds: BTreeSet<_> = requests
    .iter()
    .filter_map(|request| match request {
      Request::Write { fd, .. } => Some(*fd),
      _ => None,
    })
    .collect();
  assert_eq!(
    requests
      .iter()
      .filter(
        |request| matches!(request, Request::Close { fd } if written_fds.contains(fd))
      )
      .count(),
    6
  );
  assert!(
    !requests
      .iter()
      .any(|request| matches!(request, Request::WriteFile { .. } | Request::Seek { .. }))
  );
}

#[test]
fn fd_write_file_rejects_no_progress_and_preserves_later_errors() {
  for (writes, code) in [
    (Writes::Zero, "EIO"),
    (Writes::Oversized, "EIO"),
    (Writes::Error, "EACCES"),
  ] {
    let (exit, requests) = run(
      writes,
      r#"
      const results = [];
      for (const name of ["writeFile", "appendFile"]) {
        for (const surface of surfaces) {
          const path = `/${name}-${surface}`;
          const fd = fs.openSync(path, "w+");
          let code = "success";
          try { await invoke(surface, name, fd, "abcdefgh"); }
          catch (error) { code = error.code; }
          results.push([code, fs.readFileSync(path, "utf8"), fs.fstatSync(fd).size]);
          fs.closeSync(fd);
        }
      }
      [results, callbacks];
      "#,
    );
    assert_eq!(
      exit,
      Exit::Done(json!([vec![json!([code, "ab", 2]); 6], 2]).to_string())
    );
    let lengths: Vec<_> = requests
      .iter()
      .filter_map(|request| match request {
        Request::Write { data, .. } => Some(data.len()),
        _ => None,
      })
      .collect();
    assert_eq!(lengths, [8, 6].repeat(6));
  }
}

#[test]
fn fd_append_file_preserves_position_append_flags_and_pathname_writes() {
  let (exit, requests) = run(
    Writes::Short,
    r#"
    const results = [];
    for (const surface of surfaces) {
      for (const flag of ["r+", "a+"]) {
        const path = `/${surface}-${flag}`;
        await invoke(surface, "writeFile", path, "abcdef");
        const fd = fs.openSync(path, flag);
        fs.readSync(fd, Buffer.alloc(1), 0, 1, null);
        await invoke(surface, "appendFile", fd, "1234", { flag: "w" });
        const tail = fs.readFileSync(fd, "utf8");
        const content = fs.readFileSync(path, "utf8");
        fs.closeSync(fd);
        await invoke(surface, "appendFile", path, "21", "hex");
        results.push([content, tail, fs.readFileSync(path, "utf8")]);
      }
    }
    [results, callbacks];
    "#,
  );
  let expected: Vec<_> = [
    json!(["a1234f", "f", "a1234f!"]),
    json!(["abcdef1234", "", "abcdef1234!"]),
  ]
  .into_iter()
  .cycle()
  .take(6)
  .collect();
  assert_eq!(exit, Exit::Done(json!([expected, 6]).to_string()));
  assert!(!requests.iter().any(|request| matches!(
    request,
    Request::Seek { .. }
      | Request::Write {
        offset: Some(_),
        ..
      }
  )));
}
