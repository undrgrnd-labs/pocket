//! Which mounts a process may exec from: none until the host names them.

use pocket_abi::{Errno, OpenFlags, Request, Stdio, SysResult};
use pocket_sandbox::{Builder, Executable, Launched, Launcher, Sandbox};

/// Starts every child and ends it at once.
struct Exits;

impl Launcher for Exits {
  fn launch(&self, _: Executable, launched: Launched) -> SysResult<()> {
    launched.exit(0);
    Ok(())
  }
}

fn sandbox(builder: Builder) -> Sandbox {
  builder
    .mount("/data", pocket_vfs::Memory::new())
    .launcher(Exits)
    .build()
    .expect("sandbox")
}

fn install(sandbox: &Sandbox, path: &str, data: &[u8]) {
  sandbox
    .request(Request::WriteFile {
      path: path.into(),
      data: data.to_vec(),
      flags: OpenFlags {
        write: true,
        create: true,
        ..OpenFlags::default()
      },
      mode: 0o755,
      atomic: false,
    })
    .expect("install");
}

fn spawn(sandbox: &Sandbox, program: &str) -> Result<(), Errno> {
  sandbox
    .request(Request::Spawn {
      program: program.into(),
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
fn no_mount_allows_exec_by_default() {
  let sandbox = sandbox(Sandbox::builder());
  install(&sandbox, "/tool", b"#!/no/interpreter\n");
  install(&sandbox, "/data/tool", b"#!/no/interpreter\n");

  assert_eq!(spawn(&sandbox, "/tool"), Err(Errno::Eacces));
  assert_eq!(spawn(&sandbox, "/data/tool"), Err(Errno::Eacces));
}

#[test]
fn only_the_mounts_named_allow_exec() {
  let sandbox = sandbox(Sandbox::builder().exec("/data"));
  install(&sandbox, "/tool", b"#!/no/interpreter\n");
  install(&sandbox, "/data/tool", b"#!/no/interpreter\n");

  assert_eq!(spawn(&sandbox, "/data/tool"), Ok(()));
  assert_eq!(spawn(&sandbox, "/tool"), Err(Errno::Eacces));
}

#[test]
fn the_root_allows_exec_when_named() {
  let sandbox = sandbox(Sandbox::builder().exec("/"));
  install(&sandbox, "/tool", b"#!/no/interpreter\n");

  assert_eq!(spawn(&sandbox, "/tool"), Ok(()));
}

#[test]
fn a_script_cannot_reach_an_interpreter_on_a_noexec_mount() {
  let sandbox = sandbox(Sandbox::builder().exec("/data"));
  // The interpreter is itself a script, so finding it is the only way the
  // spawn could get past it.
  install(&sandbox, "/interpreter", b"#!/no/interpreter\n");
  install(&sandbox, "/data/tool", b"#!/interpreter\n");

  assert_eq!(spawn(&sandbox, "/data/tool"), Err(Errno::Eacces));
}

#[test]
fn naming_a_path_with_nothing_mounted_fails_the_build() {
  let built = Sandbox::builder().exec("/nowhere").build();

  assert_eq!(built.err().map(|error| error.errno), Some(Errno::Einval));
}
