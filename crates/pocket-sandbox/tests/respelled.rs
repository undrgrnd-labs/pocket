//! A mount hides the host directory under it, however the guest spells the
//! mount point, on a host that matches names by case or normalisation.

use pocket_abi::{Errno, Reply, Request};
use pocket_sandbox::Sandbox;
use pocket_vfs::{HostDir, Memory};

/// A writable `HostDir` root holding `secrets/key` and a composed `café/key`,
/// with an empty Memory mount over each.
fn hidden() -> (tempfile::TempDir, Sandbox) {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::create_dir(dir.path().join("secrets")).unwrap();
  std::fs::write(dir.path().join("secrets/key"), "hidden").unwrap();
  std::fs::create_dir(dir.path().join("caf\u{e9}")).unwrap();
  std::fs::write(dir.path().join("caf\u{e9}/key"), "hidden").unwrap();
  let sandbox = Sandbox::builder()
    .root(HostDir::writable(dir.path()).expect("host dir"))
    .mount("/secrets", Memory::new())
    .mount("/caf\u{e9}", Memory::new())
    .build()
    .expect("sandbox");
  (dir, sandbox)
}

#[test]
fn another_spelling_of_a_mount_point_does_not_reach_what_it_hides() {
  let (dir, sandbox) = hidden();
  for path in [
    "/secrets/key",
    "/SECRETS/key",
    "/Secrets/key",
    "/caf\u{e9}/key",
    "/cafe\u{301}/key",
    "/CAF\u{c9}/key",
  ] {
    let read = sandbox.request(Request::ReadFile {
      path: path.into(),
      max: None,
    });
    assert!(
      !matches!(&read, Ok(Reply::Bytes(bytes)) if bytes == b"hidden"),
      "{path:?} read the hidden file"
    );
    assert_eq!(
      read.err().map(|error| error.errno),
      Some(Errno::Enoent),
      "{path:?}"
    );
  }

  for path in ["/SECRETS/key", "/cafe\u{301}/key"] {
    let wrote = sandbox.request(Request::write_file(path, "overwritten"));
    assert!(wrote.is_err(), "{path:?}: {wrote:?}");
  }
  for path in ["/SECRETS", "/cafe\u{301}"] {
    let removed = sandbox.request(Request::Remove {
      path: path.into(),
      kind: pocket_abi::RemoveKind::Recursive,
    });
    assert!(removed.is_err(), "{path:?}: {removed:?}");
  }
  assert_eq!(
    std::fs::read(dir.path().join("secrets/key")).unwrap(),
    b"hidden"
  );
  assert_eq!(
    std::fs::read(dir.path().join("caf\u{e9}/key")).unwrap(),
    b"hidden"
  );
}
