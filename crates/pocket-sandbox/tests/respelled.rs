//! A mount hides what it covers however the guest reaches it: under any
//! spelling the host matches, through a hard link, a symlink or a renamed
//! parent. The guest reaches the mount instead, and never the host files
//! under it.

use pocket_abi::{AttrTarget, DirEntry, Errno, Kind, Reply, Request};
use pocket_contracts::VmBytes;
use pocket_sandbox::Sandbox;
use pocket_vfs::{FileSystem, HostDir, Memory};

/// A Memory filesystem holding `key`, which reads "mount".
fn marked() -> Memory {
  let fs = Memory::new();
  let key = fs
    .create(fs.root(), "key", Kind::File, 0o644, true)
    .wait()
    .expect("key");
  fs.write(key, 0, VmBytes::unbudgeted(b"mount".to_vec()))
    .wait()
    .expect("write");
  fs
}

/// Makes `relative` in `dir`, with a `key` in it that reads "hidden".
fn hidden_at(dir: &std::path::Path, relative: &str) {
  std::fs::create_dir_all(dir.join(relative)).unwrap();
  std::fs::write(dir.join(relative).join("key"), "hidden").unwrap();
}

/// A sandbox with a writable `HostDir` root at `dir` and a [marked] Memory
/// mount at each of `mounts`.
fn sandbox(dir: &tempfile::TempDir, mounts: &[&str]) -> Sandbox {
  mounts
    .iter()
    .fold(
      Sandbox::builder().root(HostDir::writable(dir.path()).expect("host dir")),
      |builder, path| builder.mount(path, marked()),
    )
    .build()
    .expect("sandbox")
}

fn read(sandbox: &Sandbox, path: &str) -> Result<Vec<u8>, Errno> {
  match sandbox.request(Request::ReadFile {
    path: path.into(),
    max: None,
  }) {
    Ok(Reply::Bytes(bytes)) => Ok(bytes),
    Ok(other) => panic!("{path}: {other:?}"),
    Err(error) => Err(error.errno),
  }
}

fn dev(sandbox: &Sandbox, path: &str) -> u64 {
  sandbox
    .request(Request::Stat {
      path: path.into(),
      follow: true,
    })
    .and_then(Reply::metadata)
    .unwrap_or_else(|error| panic!("{path}: {error}"))
    .dev
}

/// The names in the directory at `path`, sorted.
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
  let mut names: Vec<_> = entries
    .into_iter()
    .map(|entry: DirEntry| entry.name)
    .collect();
  names.sort();
  names
}

fn on_host(dir: &tempfile::TempDir, relative: &str) -> Vec<u8> {
  std::fs::read(dir.path().join(relative)).unwrap()
}

/// Checks that `path`, a directory a mount hides, is that mount wherever
/// the guest reaches it from: reads, listings, writes, removals and renames
/// all land on the mount, which `mount` names by its own path, and the host
/// files under it stay as they were.
fn assert_is_the_mount(
  dir: &tempfile::TempDir,
  sandbox: &Sandbox,
  path: &str,
  mount: &str,
  host: &str,
) {
  assert_eq!(
    read(sandbox, &format!("{path}/key")).as_deref(),
    Ok(&b"mount"[..]),
    "{path}"
  );
  assert_eq!(dev(sandbox, path), dev(sandbox, mount), "{path}");
  assert_eq!(names(sandbox, path), ["key"], "{path}");

  sandbox
    .request(Request::write_file(
      format!("{path}/key").as_str(),
      "written",
    ))
    .unwrap_or_else(|error| panic!("{path}: {error}"));
  assert_eq!(
    read(sandbox, &format!("{mount}/key")).as_deref(),
    Ok(&b"written"[..])
  );
  sandbox
    .request(Request::write_file(
      format!("{mount}/key").as_str(),
      "mount",
    ))
    .unwrap();

  for request in [
    Request::Remove {
      path: path.into(),
      kind: pocket_abi::RemoveKind::Recursive,
    },
    Request::Rename {
      from: path.into(),
      to: "/elsewhere".into(),
      mode: pocket_abi::RenameMode::default(),
    },
  ] {
    let refused = sandbox
      .request(request)
      .map(drop)
      .map_err(|error| error.errno);
    assert_eq!(refused, Err(Errno::Ebusy), "{path}");
  }
  assert_eq!(on_host(dir, &format!("{host}/key")), b"hidden");
}

#[test]
fn another_spelling_of_a_mount_point_is_the_mount() {
  let dir = tempfile::tempdir().expect("tempdir");
  hidden_at(dir.path(), "secrets");
  hidden_at(dir.path(), "caf\u{e9}");
  let sandbox = sandbox(&dir, &["/secrets", "/caf\u{e9}"]);
  for (path, mount, host) in [
    ("/secrets", "/secrets", "secrets"),
    ("/SECRETS", "/secrets", "secrets"),
    ("/Secrets", "/secrets", "secrets"),
    ("/caf\u{e9}", "/caf\u{e9}", "caf\u{e9}"),
    ("/cafe\u{301}", "/caf\u{e9}", "caf\u{e9}"),
    ("/CAF\u{c9}", "/caf\u{e9}", "caf\u{e9}"),
  ] {
    if dir.path().join(&path[1..]).exists() {
      assert_is_the_mount(&dir, &sandbox, path, mount, host);
    } else {
      // This host keeps the spelling apart, so nothing is there.
      assert_eq!(read(&sandbox, &format!("{path}/key")), Err(Errno::Enoent));
    }
  }
}

/// Host directories spelled `Secrets` and a decomposed `café`, made before
/// the sandbox is built or, if `later`, after, under mounts at `/secrets`
/// and a composed `/café`.
fn spelled_apart(later: bool) {
  let dir = tempfile::tempdir().expect("tempdir");
  let hosts = ["Secrets", "cafe\u{301}"];
  if !later {
    for host in hosts {
      hidden_at(dir.path(), host);
    }
  }
  let sandbox = sandbox(&dir, &["/secrets", "/caf\u{e9}"]);
  if later {
    for host in hosts {
      hidden_at(dir.path(), host);
    }
  }
  for (host, mount) in hosts.into_iter().zip(["/secrets", "/caf\u{e9}"]) {
    if !dir.path().join(&mount[1..]).exists() {
      eprintln!("{host:?}: this host keeps it apart from its mount point");
      let path = format!("/{host}/key");
      assert_eq!(read(&sandbox, &path).as_deref(), Ok(&b"hidden"[..]));
      continue;
    }
    assert_is_the_mount(&dir, &sandbox, &format!("/{host}"), mount, host);
  }
}

#[test]
fn a_mount_hides_a_host_directory_spelled_differently_from_its_mount_point() {
  spelled_apart(false);
}

#[test]
fn a_mount_hides_a_host_directory_made_after_it_under_another_spelling() {
  spelled_apart(true);
}

#[test]
fn a_mount_hides_a_host_directory_spelled_differently_below_the_root() {
  let dir = tempfile::tempdir().expect("tempdir");
  hidden_at(dir.path(), "Home/Secrets");
  let sandbox = sandbox(&dir, &["/home/secrets"]);
  if !dir.path().join("home/secrets/key").exists() {
    eprintln!("this host keeps case apart");
    return;
  }
  for path in ["/Home/Secrets", "/Home/secrets", "/home/Secrets"] {
    assert_is_the_mount(&dir, &sandbox, path, "/home/secrets", "Home/Secrets");
  }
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
  assert_eq!(read(&sandbox, "/Secrets/key").as_deref(), Ok(&b"mine"[..]));
  assert_eq!(names(&sandbox, "/"), ["Secrets", "secrets"]);
}

#[test]
fn a_renamed_parent_of_a_mount_point_still_leads_to_the_mount() {
  let dir = tempfile::tempdir().expect("tempdir");
  hidden_at(dir.path(), "data/secrets");
  let sandbox = sandbox(&dir, &["/data/secrets"]);
  let mounted = dev(&sandbox, "/data/secrets");
  sandbox
    .request(Request::Rename {
      from: "/data".into(),
      to: "/moved".into(),
      mode: pocket_abi::RenameMode::default(),
    })
    .expect("rename the mount point's parent");
  assert_eq!(on_host(&dir, "moved/secrets/key"), b"hidden");
  // The mount's own path now runs through a parent that isn't there, and
  // the hidden directory's new path is the mount.
  assert_eq!(dev(&sandbox, "/moved/secrets"), mounted);
  assert_is_the_mount(
    &dir,
    &sandbox,
    "/moved/secrets",
    "/moved/secrets",
    "moved/secrets",
  );
}

#[test]
fn a_symlink_to_what_a_mount_hides_leads_to_the_mount() {
  let dir = tempfile::tempdir().expect("tempdir");
  hidden_at(dir.path(), "real/secrets");
  // The mount point's path runs through a symlink the host made, and
  // another reaches the hidden directory directly.
  std::os::unix::fs::symlink("real", dir.path().join("data")).unwrap();
  std::os::unix::fs::symlink("real/secrets", dir.path().join("shortcut")).unwrap();
  let sandbox = sandbox(&dir, &["/data/secrets"]);
  sandbox
    .request(Request::Symlink {
      target: "real/secrets".into(),
      path: "/mine".into(),
    })
    .expect("symlink");
  for path in ["/real/secrets", "/shortcut", "/mine", "/data/secrets"] {
    assert_eq!(
      read(&sandbox, &format!("{path}/key")).as_deref(),
      Ok(&b"mount"[..]),
      "{path}"
    );
    assert_eq!(
      dev(&sandbox, path),
      dev(&sandbox, "/data/secrets"),
      "{path}"
    );
  }
  assert_is_the_mount(
    &dir,
    &sandbox,
    "/real/secrets",
    "/data/secrets",
    "real/secrets",
  );
}

#[test]
fn a_hard_link_to_a_file_a_mount_hides_leads_to_the_mount() {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(dir.path().join("passwd"), "hidden").unwrap();
  std::fs::create_dir(dir.path().join("etc")).unwrap();
  std::fs::hard_link(dir.path().join("passwd"), dir.path().join("etc/copy")).unwrap();
  let sandbox = sandbox(&dir, &["/passwd"]);
  for path in ["/passwd", "/etc/copy"] {
    assert_ne!(
      read(&sandbox, path).as_deref(),
      Ok(&b"hidden"[..]),
      "{path}"
    );
    assert_eq!(
      read(&sandbox, &format!("{path}/key")).as_deref(),
      Ok(&b"mount"[..]),
      "{path}"
    );
  }
  let removed = sandbox.request(Request::Remove {
    path: "/etc/copy".into(),
    kind: pocket_abi::RemoveKind::File,
  });
  assert_eq!(
    removed.map(drop).map_err(|error| error.errno),
    Err(Errno::Ebusy)
  );
  assert_eq!(on_host(&dir, "etc/copy"), b"hidden");
}

#[test]
fn changing_a_symlink_without_following_it_leaves_what_it_points_to_alone() {
  use std::os::unix::fs::PermissionsExt;

  let dir = tempfile::tempdir().expect("tempdir");
  hidden_at(dir.path(), "secrets");
  let key = dir.path().join("secrets/key");
  std::fs::set_permissions(&key, std::fs::Permissions::from_mode(0o600)).unwrap();
  // A link the host made into what the mount hides.
  std::os::unix::fs::symlink("secrets/key", dir.path().join("l")).unwrap();
  let sandbox = sandbox(&dir, &["/secrets"]);
  let changed = sandbox.request(Request::SetAttr {
    target: AttrTarget::Path {
      path: "/l".into(),
      follow: false,
    },
    mode: Some(0o777),
    atime: None,
    mtime: None,
    size: Some(0),
  });
  assert!(changed.is_err(), "{changed:?}");
  assert_eq!(on_host(&dir, "secrets/key"), b"hidden");
  let mode = std::fs::metadata(&key).unwrap().permissions().mode() & 0o7777;
  assert_eq!(mode, 0o600);
  // Followed, the link leads to the mount.
  assert_eq!(read(&sandbox, "/l").as_deref(), Ok(&b"mount"[..]));
}

#[test]
fn removing_a_directory_that_holds_what_a_mount_hides_is_refused() {
  let dir = tempfile::tempdir().expect("tempdir");
  hidden_at(dir.path(), "data/secrets");
  std::fs::write(dir.path().join("data/other"), "other").unwrap();
  let sandbox = sandbox(&dir, &["/data/secrets"]);
  let removed = sandbox.request(Request::Remove {
    path: "/data".into(),
    kind: pocket_abi::RemoveKind::Recursive,
  });
  assert_eq!(
    removed.map(drop).map_err(|error| error.errno),
    Err(Errno::Ebusy)
  );
  assert_eq!(on_host(&dir, "data/secrets/key"), b"hidden");
  assert_eq!(on_host(&dir, "data/other"), b"other");
}
