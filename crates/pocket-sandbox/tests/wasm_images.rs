//! Which Wasm images a process may exec. Nothing here compiles anything: the
//! launcher counts the images it's handed, and a refused exec never reaches
//! it, which is what keeps a module the host didn't provide away from the
//! compiler.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pocket_abi::{Errno, Request, Stdio};
use pocket_sandbox::{Builder, Executable, Image, Launched, Launcher, Sandbox};

/// A module header with nothing after it. The sandbox only looks at the
/// magic, and this launcher never compiles.
const HOST: &[u8] = b"\0asm\x01\0\0\0";
const OTHER: &[u8] = b"\0asm\x01\0\0\0\0\x05\x04mine";

#[derive(Clone, Default)]
struct Counting(Arc<AtomicUsize>);

impl Launcher for Counting {
  fn launch(
    &self,
    executable: Executable,
    launched: Launched,
  ) -> pocket_abi::SysResult<()> {
    assert!(matches!(executable.image, Image::Wasm(_)));
    self.0.fetch_add(1, Ordering::SeqCst);
    launched.exit(0);
    Ok(())
  }
}

fn install(sandbox: &Sandbox, path: &str, data: &[u8], mode: u32) {
  sandbox
    .write_file(path, data, mode)
    .unwrap_or_else(|error| panic!("installing {path}: {error}"));
}

/// A sandbox with the host's image at `/host` and a process's own at
/// `/guest`, both executable, built as `configure` says.
fn sandbox(configure: impl FnOnce(Builder) -> Builder) -> (Sandbox, Counting) {
  let launches = Counting::default();
  let sandbox = configure(Sandbox::builder().exec("/").launcher(launches.clone()))
    .build()
    .expect("sandbox");
  install(&sandbox, "/host", HOST, 0o755);
  install(&sandbox, "/guest", OTHER, 0o755);
  (sandbox, launches)
}

fn spawn(sandbox: &Sandbox, program: &str) -> Result<(), Errno> {
  sandbox
    .request(Request::Spawn {
      program: program.to_owned(),
      args: Vec::new(),
      env: Vec::new(),
      cwd: None,
      stdio: [Stdio::Null, Stdio::Null, Stdio::Null],
      fds: Vec::new(),
    })
    .map(|_| ())
    .map_err(|error| error.errno)
}

#[test]
fn no_wasm_runs_unless_the_host_named_it() {
  let (sandbox, launches) = sandbox(|builder| builder);
  assert_eq!(spawn(&sandbox, "/host"), Err(Errno::Eacces));
  assert_eq!(spawn(&sandbox, "/guest"), Err(Errno::Eacces));
  assert_eq!(launches.0.load(Ordering::SeqCst), 0);
}

#[test]
fn only_the_named_image_runs_wherever_it_is() {
  let (sandbox, launches) = sandbox(|builder| builder.trust_wasm(HOST));
  assert_eq!(spawn(&sandbox, "/guest"), Err(Errno::Eacces));
  assert_eq!(launches.0.load(Ordering::SeqCst), 0);
  assert_eq!(spawn(&sandbox, "/host"), Ok(()));
  install(&sandbox, "/copy", HOST, 0o755);
  assert_eq!(spawn(&sandbox, "/copy"), Ok(()));
  assert_eq!(launches.0.load(Ordering::SeqCst), 2);
}

#[test]
fn a_changed_image_is_not_the_one_the_host_named() {
  let (sandbox, launches) = sandbox(|builder| builder.trust_wasm(HOST));
  install(&sandbox, "/host", OTHER, 0o755);
  assert_eq!(spawn(&sandbox, "/host"), Err(Errno::Eacces));
  assert_eq!(launches.0.load(Ordering::SeqCst), 0);
}

#[test]
fn guest_wasm_runs_when_the_host_allows_it() {
  let (sandbox, launches) = sandbox(Builder::allow_guest_wasm);
  assert_eq!(spawn(&sandbox, "/guest"), Ok(()));
  assert_eq!(launches.0.load(Ordering::SeqCst), 1);
}

#[test]
fn a_digest_names_an_image_as_well_as_its_bytes() {
  let digest = pocket_vfs::object_id(HOST);
  let (sandbox, launches) = sandbox(|builder| builder.trust_digest(digest));
  assert_eq!(spawn(&sandbox, "/host"), Ok(()));
  assert_eq!(spawn(&sandbox, "/guest"), Err(Errno::Eacces));
  assert_eq!(launches.0.load(Ordering::SeqCst), 1);
}

#[test]
fn a_script_that_names_a_wasm_interpreter_is_held_to_the_same_rule() {
  let (sandbox, launches) = sandbox(|builder| builder);
  install(&sandbox, "/run", b"#!/guest\nbody\n", 0o755);
  assert_eq!(spawn(&sandbox, "/run"), Err(Errno::Eacces));
  assert_eq!(launches.0.load(Ordering::SeqCst), 0);
}

#[test]
fn trust_granted_after_the_build_lasts_with_the_log() {
  let log = pocket_sandbox::MemoryManifests::default();
  let root = pocket_vfs::MemoryStore::default();
  let launches = Counting::default();
  let build = || {
    Sandbox::builder()
      .exec("/")
      .root(root.open())
      .manifests(log.clone())
      .launcher(launches.clone())
      .build()
      .expect("sandbox")
  };
  let sandbox = build();
  install(&sandbox, "/host", HOST, 0o755);
  assert_eq!(spawn(&sandbox, "/host"), Err(Errno::Eacces));
  sandbox.trust_wasm(HOST);
  assert_eq!(spawn(&sandbox, "/host"), Ok(()));
  sandbox.commit().expect("commit");
  drop(sandbox);

  // A sandbox built on the log later trusts it without being told.
  let sandbox = build();
  assert_eq!(spawn(&sandbox, "/host"), Ok(()));
  install(&sandbox, "/guest", OTHER, 0o755);
  assert_eq!(spawn(&sandbox, "/guest"), Err(Errno::Eacces));
  assert_eq!(launches.0.load(Ordering::SeqCst), 2);
}

#[test]
fn an_image_too_large_to_exec_is_refused_before_it_is_read() {
  let (sandbox, launches) = sandbox(Builder::allow_guest_wasm);
  let mut wasm = HOST.to_vec();
  wasm.resize(pocket_abi::MAX_WASM_BYTES + 1, 0);
  install(&sandbox, "/big.wasm", &wasm, 0o755);
  assert_eq!(spawn(&sandbox, "/big.wasm"), Err(Errno::Efbig));

  let mut script = b"#!/bin/sh\n".to_vec();
  script.resize(pocket_abi::MAX_SCRIPT_BYTES + 1, b' ');
  install(&sandbox, "/big.sh", &script, 0o755);
  assert_eq!(spawn(&sandbox, "/big.sh"), Err(Errno::Efbig));

  // Neither Wasm nor a script, whatever its size: not run, and not read.
  let mut other = b"ELF".to_vec();
  other.resize(pocket_abi::MAX_SCRIPT_BYTES + 1, 0);
  install(&sandbox, "/other", &other, 0o755);
  assert_eq!(spawn(&sandbox, "/other"), Err(Errno::Enoexec));
  assert_eq!(launches.0.load(Ordering::SeqCst), 0);

  // At the limit, a Wasm image still runs.
  wasm.truncate(pocket_abi::MAX_WASM_BYTES);
  install(&sandbox, "/big.wasm", &wasm, 0o755);
  assert_eq!(spawn(&sandbox, "/big.wasm"), Ok(()));
  assert_eq!(launches.0.load(Ordering::SeqCst), 1);
}
