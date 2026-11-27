//! A mount hides the host directory under it, however the guest spells the
//! mount point and however the host spells the directory, on a host that
//! matches names by case or normalisation.

use pocket_abi::{DirEntry, Errno, Reply, Request};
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

/// The names in the directory at `path`.
fn names(sandbox: &Sandbox, path: &str) -> Vec<String> {
  let Reply::Entries { entries, .. } = sandbox
    .request(Request::Readdir {
      path: path.into(),
      cursor: None,
      limit: 1000,
    })
    .expect("readdir")
  else {
    panic!("expected entries");
  };
  entries
    .into_iter()
    .map(|entry: DirEntry| entry.name)
    .collect()
}

/// A writable `HostDir` root with an empty Memory mount at `/secrets` and at
/// a composed `/café`, and the host directories they hide spelled as `Secrets`
/// and a decomposed `café`, made before the sandbox is built or, if `later`,
/// after. Each pair of spellings comes with whether this host matches one to
/// the other: the case does on a host that folds case, and the normalisation
/// on macOS.
fn spelled_apart(later: bool) -> (tempfile::TempDir, Sandbox, Vec<(&'static str, bool)>) {
  let dir = tempfile::tempdir().expect("tempdir");
  let make = |dir: &std::path::Path| {
    for host in ["Secrets", "cafe\u{301}"] {
      std::fs::create_dir(dir.join(host)).unwrap();
      std::fs::write(dir.join(host).join("key"), "hidden").unwrap();
    }
  };
  if !later {
    make(dir.path());
  }
  let sandbox = Sandbox::builder()
    .root(HostDir::writable(dir.path()).expect("host dir"))
    .mount("/secrets", Memory::new())
    .mount("/caf\u{e9}", Memory::new())
    .build()
    .expect("sandbox");
  if later {
    make(dir.path());
  }
  let hidden = ["Secrets", "cafe\u{301}"]
    .into_iter()
    .zip(["secrets", "caf\u{e9}"])
    .map(|(host, mount)| (host, dir.path().join(mount).join("key").exists()))
    .collect();
  (dir, sandbox, hidden)
}

/// Checks that each host directory in `hidden` that this host matches to its
/// mount point can't be read, listed, written, made or removed under its
/// on-disk spelling, and is still as it was.
fn assert_hidden(dir: &tempfile::TempDir, sandbox: &Sandbox, hidden: &[(&str, bool)]) {
  let listed = names(sandbox, "/");
  for &(host, matched) in hidden {
    if !matched {
      eprintln!("{host:?}: this host keeps it apart from its mount point");
      continue;
    }
    let path = format!("/{host}/key");
    let read = sandbox.request(Request::ReadFile {
      path: path.as_str().into(),
      max: None,
    });
    assert_eq!(
      read.err().map(|error| error.errno),
      Some(Errno::Enoent),
      "{path:?}"
    );
    let stat = sandbox.request(Request::Stat {
      path: format!("/{host}").as_str().into(),
      follow: true,
    });
    assert_eq!(
      stat.err().map(|error| error.errno),
      Some(Errno::Enoent),
      "{host:?}"
    );
    let listing = sandbox.request(Request::Readdir {
      path: format!("/{host}").as_str().into(),
      cursor: None,
      limit: 1000,
    });
    assert!(listing.is_err(), "{host:?}: {listing:?}");
    assert!(!listed.iter().any(|name| name == host), "{listed:?}");

    let wrote = sandbox.request(Request::write_file(path.as_str(), "overwritten"));
    assert!(wrote.is_err(), "{path:?}: {wrote:?}");
    for request in [
      Request::Mkdir {
        path: format!("/{host}").as_str().into(),
        recursive: true,
        mode: 0o755,
      },
      Request::Remove {
        path: format!("/{host}").as_str().into(),
        kind: pocket_abi::RemoveKind::Recursive,
      },
      Request::Remove {
        path: path.as_str().into(),
        kind: pocket_abi::RemoveKind::File,
      },
    ] {
      let done = sandbox.request(request);
      assert!(done.is_err(), "{host:?}: {done:?}");
    }
    assert_eq!(
      std::fs::read(dir.path().join(host).join("key")).unwrap(),
      b"hidden"
    );
  }
  for mount in ["secrets", "caf\u{e9}"] {
    assert!(listed.iter().any(|name| name == mount), "{listed:?}");
  }
}

#[test]
fn a_mount_hides_a_host_directory_spelled_differently_from_its_mount_point() {
  let (dir, sandbox, hidden) = spelled_apart(false);
  assert_hidden(&dir, &sandbox, &hidden);
}

#[test]
fn a_mount_hides_a_host_directory_made_after_it_under_another_spelling() {
  let (dir, sandbox, hidden) = spelled_apart(true);
  assert_hidden(&dir, &sandbox, &hidden);
}

#[test]
fn a_mount_hides_a_host_directory_spelled_differently_below_the_root() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::create_dir_all(dir.path().join("Home/Secrets")).unwrap();
  std::fs::write(dir.path().join("Home/Secrets/key"), "hidden").unwrap();
  let sandbox = Sandbox::builder()
    .root(HostDir::writable(dir.path()).expect("host dir"))
    .mount("/home/secrets", Memory::new())
    .build()
    .expect("sandbox");
  if !dir.path().join("home/secrets/key").exists() {
    eprintln!("this host keeps case apart");
    return;
  }
  for path in [
    "/Home/Secrets/key",
    "/Home/secrets/key",
    "/home/Secrets/key",
  ] {
    let read = sandbox.request(Request::ReadFile {
      path: path.into(),
      max: None,
    });
    assert_eq!(
      read.err().map(|error| error.errno),
      Some(Errno::Enoent),
      "{path:?}"
    );
  }
  assert_eq!(names(&sandbox, "/Home"), Vec::<String>::new());
}

#[test]
fn a_name_that_only_folds_like_a_mount_point_is_its_own_where_names_do_not_fold() {
  let sandbox = Sandbox::builder()
    .root(Memory::new())
    .mount("/secrets", Memory::new())
    .build()
    .expect("sandbox");
  sandbox
    .request(Request::Mkdir {
      path: "/Secrets".into(),
      recursive: false,
      mode: 0o755,
    })
    .expect("mkdir");
  sandbox
    .request(Request::write_file("/Secrets/key", "mine"))
    .expect("write");
  let read = sandbox.request(Request::ReadFile {
    path: "/Secrets/key".into(),
    max: None,
  });
  assert!(
    matches!(&read, Ok(Reply::Bytes(bytes)) if bytes == b"mine"),
    "{read:?}"
  );
  let mut listed = names(&sandbox, "/");
  listed.sort();
  assert_eq!(listed, ["Secrets", "secrets"]);
}
