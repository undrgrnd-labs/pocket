//! `HostDir` on its own: the host-specific parts that the shared conformance
//! suite can't say, such as read-only mounts, staying inside the directory,
//! open handles outliving their path, modes, times and errors from the host.

use pocket_contracts::VmBytes;
use std::future::IntoFuture;

use pocket_abi::{
  DirEntry, Errno, Kind, LockScope, MountCaps, RemoveKind, RenameMode, SysResult,
  TimeSet, Timestamp, block_on,
};
use pocket_vfs::{Attr, FileSystem, HostDir, NodeId, Op};

fn wait<T: Send + 'static>(op: Op<T>) -> SysResult<T> {
  block_on(op.into_future())
}

fn errno<T>(result: SysResult<T>) -> Errno {
  result.err().expect("an error").errno
}

/// A host directory holding `a.txt` ("alpha"), `sub/b.txt` ("beta") and an
/// empty `empty/`.
fn host() -> tempfile::TempDir {
  let dir = tempfile::tempdir().expect("tempdir");
  std::fs::write(dir.path().join("a.txt"), "alpha").unwrap();
  std::fs::create_dir(dir.path().join("sub")).unwrap();
  std::fs::write(dir.path().join("sub/b.txt"), "beta").unwrap();
  std::fs::create_dir(dir.path().join("empty")).unwrap();
  dir
}

fn writable(dir: &tempfile::TempDir) -> HostDir {
  HostDir::writable(dir.path()).expect("open")
}

fn lookup(fs: &HostDir, dir: NodeId, name: &str) -> NodeId {
  wait(fs.lookup(dir, name)).unwrap()
}

fn names(page: &[DirEntry]) -> Vec<&str> {
  page.iter().map(|entry| entry.name.as_str()).collect()
}

fn on_host(dir: &tempfile::TempDir, name: &str) -> Vec<u8> {
  std::fs::read(dir.path().join(name)).unwrap()
}

#[test]
fn opening_a_missing_directory_or_a_file_is_an_error() {
  let dir = host();
  assert_eq!(
    errno(HostDir::open(dir.path().join("nope")).map(drop)),
    Errno::Enoent
  );
  assert!(HostDir::open(dir.path().join("a.txt")).is_err());
}

#[test]
fn a_read_only_mount_reads_and_refuses_every_change() {
  let dir = host();
  let fs = HostDir::open(dir.path()).unwrap();
  assert_eq!(fs.caps(), MountCaps::LIVE_READ_ONLY);
  assert_eq!(fs.features().exclusive_create, LockScope::None);
  assert!(!fs.features().hardlinks);

  let root = fs.root();
  let a = lookup(&fs, root, "a.txt");
  assert_eq!(wait(fs.read(a, 0, 100)).unwrap(), b"alpha");
  let denied = Errno::Erofs;
  assert_eq!(
    errno(wait(fs.create(root, "n", Kind::File, 0o644, false))),
    denied
  );
  assert_eq!(
    errno(wait(fs.create(root, "n", Kind::Directory, 0o755, false))),
    denied
  );
  assert_eq!(
    errno(wait(fs.write(a, 0, VmBytes::unbudgeted(b"x".to_vec())))),
    denied
  );
  assert_eq!(
    errno(wait(fs.append(a, VmBytes::unbudgeted(b"x".to_vec())))),
    denied
  );
  assert_eq!(
    errno(wait(fs.setattr(
      a,
      Attr {
        size: Some(0),
        ..Attr::default()
      }
    ))),
    denied
  );
  assert_eq!(errno(wait(fs.symlink(root, "s", "a.txt"))), denied);
  assert_eq!(errno(wait(fs.link(a, root, "h"))), denied);
  assert_eq!(
    errno(wait(fs.rename(
      (root, "a.txt"),
      (root, "z"),
      RenameMode::Replace
    ))),
    denied
  );
  assert_eq!(
    errno(wait(fs.unlink(root, "a.txt", RemoveKind::File))),
    denied
  );
  assert_eq!(on_host(&dir, "a.txt"), b"alpha");
  assert!(!dir.path().join("n").exists());
}

#[test]
fn a_writable_mount_says_so() {
  let dir = host();
  let fs = writable(&dir);
  assert_eq!(fs.caps(), MountCaps::EXTERNAL);
  assert_eq!(fs.features().exclusive_create, LockScope::Global);
  assert_eq!(fs.features().hardlinks, cfg!(unix));
  assert!(fs.blocking());
}

#[test]
fn lookup_and_getattr_describe_host_entries() {
  let dir = host();
  let fs = HostDir::open(dir.path()).unwrap();
  let root = fs.root();
  let a = lookup(&fs, root, "a.txt");
  let metadata = wait(fs.getattr(a)).unwrap();
  assert_eq!(
    (metadata.kind, metadata.size, metadata.nlink),
    (Kind::File, 5, 1)
  );
  assert_eq!((metadata.uid, metadata.gid), (1000, 1000));
  assert!(metadata.modified.as_nanos() > 0);

  let sub = lookup(&fs, root, "sub");
  assert_eq!(wait(fs.kind(sub)).unwrap(), Kind::Directory);
  let b = lookup(&fs, sub, "b.txt");
  assert_eq!(wait(fs.read(b, 0, 10)).unwrap(), b"beta");
  assert_eq!(wait(fs.parent(b)).unwrap(), Some((sub, "b.txt".to_owned())));
  assert_eq!(wait(fs.parent(root)).unwrap(), None);
  assert_eq!(lookup(&fs, root, "a.txt"), a, "a path keeps its id");

  assert_eq!(errno(wait(fs.lookup(root, "missing"))), Errno::Enoent);
  assert_eq!(errno(wait(fs.lookup(a, "child"))), Errno::Enotdir);
  assert_eq!(errno(wait(fs.getattr(9999))), Errno::Estale);
}

#[test]
fn readdir_sorts_pages_and_resumes_from_a_cursor() {
  let dir = tempfile::tempdir().unwrap();
  for name in ["e", "b", "d", "a", "c"] {
    std::fs::write(dir.path().join(name), "").unwrap();
  }
  std::fs::create_dir(dir.path().join("f")).unwrap();
  let fs = HostDir::open(dir.path()).unwrap();
  let root = fs.root();
  let (all, next) = wait(fs.readdir(root, None, 100)).unwrap();
  assert_eq!(names(&all), ["a", "b", "c", "d", "e", "f"]);
  assert_eq!(all[5].kind, Kind::Directory);
  assert_eq!(next, None);

  for limit in [1, 2, 4, 6, 7] {
    let (mut seen, mut cursor) = (Vec::new(), None);
    for _ in 0..10 {
      let (entries, next) = wait(fs.readdir(root, cursor, limit)).unwrap();
      assert!(entries.len() <= limit as usize);
      seen.extend(entries.into_iter().map(|entry| entry.name));
      cursor = next;
      if cursor.is_none() {
        break;
      }
    }
    assert_eq!(seen, ["a", "b", "c", "d", "e", "f"], "limit {limit}");
  }

  // A limit of zero still returns an entry rather than looping.
  let (entries, next) = wait(fs.readdir(root, None, 0)).unwrap();
  assert_eq!(names(&entries), ["a"]);
  assert_eq!(next.as_deref(), Some("a"));
  // A cursor past the end is an empty last page.
  let (entries, next) = wait(fs.readdir(root, Some("z".into()), 10)).unwrap();
  assert!(entries.is_empty() && next.is_none());

  let a = lookup(&fs, root, "a");
  assert_eq!(errno(wait(fs.readdir(a, None, 10))), Errno::Enotdir);
}

#[test]
fn reads_stop_at_the_end_of_the_file() {
  let dir = host();
  let fs = HostDir::open(dir.path()).unwrap();
  let a = lookup(&fs, fs.root(), "a.txt");
  assert_eq!(wait(fs.read(a, 1, 3)).unwrap(), b"lph");
  assert_eq!(wait(fs.read(a, 3, 100)).unwrap(), b"ha");
  assert_eq!(wait(fs.read(a, 5, 10)).unwrap(), b"");
  assert_eq!(wait(fs.read(a, 500, 10)).unwrap(), b"");
  assert_eq!(wait(fs.read(a, 0, 0)).unwrap(), b"");
  // The same through an open handle.
  wait(fs.open(a)).unwrap();
  assert_eq!(wait(fs.read(a, 3, 100)).unwrap(), b"ha");
  fs.forget(a);
}

#[cfg(unix)]
#[test]
fn readdir_refuses_names_that_cannot_be_resolved_losslessly() {
  use std::os::unix::ffi::OsStrExt;

  let dir = tempfile::tempdir().unwrap();
  for name in [b"\xff".as_slice(), b"\xfe".as_slice()] {
    std::fs::write(dir.path().join(std::ffi::OsStr::from_bytes(name)), name).unwrap();
  }
  std::fs::write(dir.path().join("\u{fffd}"), "valid replacement character").unwrap();
  std::fs::write(dir.path().join("a"), "ordinary").unwrap();
  let fs = HostDir::open(dir.path()).unwrap();
  for cursor in [None, Some("a".to_owned()), Some("\u{10ffff}".to_owned())] {
    for limit in [100, 0, 1] {
      let error = wait(fs.readdir(fs.root(), cursor.clone(), limit)).unwrap_err();
      assert_eq!(error.errno, Errno::Einval);
      assert!(error.message.contains("UTF-8"));
    }
  }
  assert_eq!(
    wait(fs.read(lookup(&fs, fs.root(), "\u{fffd}"), 0, 100)).unwrap(),
    b"valid replacement character"
  );
  for name in [b"\xff".as_slice(), b"\xfe".as_slice()] {
    std::fs::remove_file(dir.path().join(std::ffi::OsStr::from_bytes(name))).unwrap();
  }
  let (first, cursor) = wait(fs.readdir(fs.root(), None, 1)).unwrap();
  assert_eq!(names(&first), ["a"]);
  let (last, cursor) = wait(fs.readdir(fs.root(), cursor, 1)).unwrap();
  assert_eq!(names(&last), ["\u{fffd}"]);
  assert_eq!(cursor, None);
  assert_eq!(
    wait(fs.read(lookup(&fs, fs.root(), &last[0].name), 0, 100)).unwrap(),
    b"valid replacement character"
  );
}

#[test]
fn readdir_unicode_names_resolve_to_the_original_files_on_every_page() {
  let dir = tempfile::tempdir().unwrap();
  let mut expected = ["a", "z", "中", "🦀", "\u{fffd}"];
  expected.sort_unstable();
  for name in expected {
    std::fs::write(dir.path().join(name), name).unwrap();
  }
  let fs = HostDir::open(dir.path()).unwrap();
  for limit in [0, 1, 2, 5, 100] {
    let (mut seen, mut cursor) = (Vec::new(), None);
    for _ in 0..=expected.len() {
      let (entries, next) = wait(fs.readdir(fs.root(), cursor, limit)).unwrap();
      for entry in entries {
        let node = lookup(&fs, fs.root(), &entry.name);
        assert_eq!(entry.kind, Kind::File);
        assert_eq!(wait(fs.read(node, 0, 100)).unwrap(), entry.name.as_bytes());
        seen.push(entry.name);
      }
      cursor = next;
      if cursor.is_none() {
        break;
      }
    }
    assert_eq!(cursor, None);
    assert_eq!(seen, expected, "limit {limit}");
  }
}

#[test]
fn a_directory_cannot_be_read() {
  let dir = host();
  let fs = HostDir::open(dir.path()).unwrap();
  let sub = lookup(&fs, fs.root(), "sub");
  assert!(wait(fs.read(sub, 0, 10)).is_err());
}

#[test]
fn writes_land_on_the_host_and_a_gap_reads_as_zeros() {
  let dir = host();
  let fs = writable(&dir);
  let a = lookup(&fs, fs.root(), "a.txt");
  assert_eq!(
    wait(fs.write(a, 1, VmBytes::unbudgeted(b"LP".to_vec()))).unwrap(),
    2
  );
  assert_eq!(on_host(&dir, "a.txt"), b"aLPha");
  wait(fs.write(a, 8, VmBytes::unbudgeted(b"!".to_vec()))).unwrap();
  assert_eq!(on_host(&dir, "a.txt"), b"aLPha\0\0\0!");
  assert_eq!(wait(fs.getattr(a)).unwrap().size, 9);
}

#[test]
fn append_returns_the_old_end_and_works_with_or_without_an_open_handle() {
  let dir = host();
  let fs = writable(&dir);
  let a = lookup(&fs, fs.root(), "a.txt");
  assert_eq!(
    wait(fs.append(a, VmBytes::unbudgeted(b"-1".to_vec()))).unwrap(),
    5
  );
  wait(fs.open(a)).unwrap();
  assert_eq!(
    wait(fs.append(a, VmBytes::unbudgeted(b"-2".to_vec()))).unwrap(),
    7
  );
  fs.forget(a);
  assert_eq!(on_host(&dir, "a.txt"), b"alpha-1-2");
}

#[test]
fn create_makes_files_and_directories_and_respects_exclusive() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let new = wait(fs.create(root, "new", Kind::File, 0o640, true)).unwrap();
  assert_eq!(on_host(&dir, "new"), b"");
  assert_eq!(wait(fs.getattr(new)).unwrap().kind, Kind::File);
  assert_eq!(
    errno(wait(fs.create(root, "new", Kind::File, 0o640, true))),
    Errno::Eexist
  );

  // Without exclusive, creating what exists opens it and keeps its contents
  // and mode.
  wait(fs.write(new, 0, VmBytes::unbudgeted(b"data".to_vec()))).unwrap();
  assert_eq!(
    wait(fs.create(root, "new", Kind::File, 0o600, false)).unwrap(),
    new
  );
  assert_eq!(on_host(&dir, "new"), b"data");
  #[cfg(unix)]
  assert_eq!(wait(fs.getattr(new)).unwrap().mode, 0o640);

  let made = wait(fs.create(root, "dir", Kind::Directory, 0o750, true)).unwrap();
  assert!(dir.path().join("dir").is_dir());
  assert_eq!(
    wait(fs.create(root, "dir", Kind::Directory, 0o750, false)).unwrap(),
    made
  );
  assert_eq!(
    errno(wait(fs.create(root, "dir", Kind::Directory, 0o750, true))),
    Errno::Eexist
  );
  assert_eq!(
    errno(wait(fs.create(
      root,
      "a.txt",
      Kind::Directory,
      0o750,
      false
    ))),
    Errno::Eexist
  );
  assert!(wait(fs.create(root, "dir", Kind::File, 0o644, false)).is_err());
  assert_eq!(
    errno(wait(fs.create(root, "other", Kind::Pipe, 0o644, false))),
    Errno::Enosys
  );
  assert_eq!(
    errno(wait(fs.create(
      lookup(&fs, root, "a.txt"),
      "x",
      Kind::File,
      0o644,
      false
    ))),
    Errno::Enotdir
  );
}

#[cfg(unix)]
#[test]
fn a_file_created_after_lookup_can_be_opened_read_only() {
  use std::os::unix::fs::PermissionsExt;

  let dir = host();
  let fs = writable(&dir);
  assert_eq!(errno(wait(fs.lookup(fs.root(), "raced"))), Errno::Enoent);
  let path = dir.path().join("raced");
  std::fs::write(&path, b"another creator's data").unwrap();
  std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o444)).unwrap();
  let node = wait(fs.create(fs.root(), "raced", Kind::File, 0o600, false))
    .expect("finding an existing file must not require write permission");
  wait(fs.open(node)).unwrap();
  assert_eq!(
    wait(fs.read(node, 0, 64)).unwrap(),
    b"another creator's data"
  );
  assert_eq!(wait(fs.getattr(node)).unwrap().mode, 0o444);
  fs.forget(node);
  assert_eq!(std::fs::read(path).unwrap(), b"another creator's data");
}

#[cfg(unix)]
#[test]
fn newly_created_restrictive_files_keep_the_creators_access() {
  use std::os::unix::fs::PermissionsExt;

  let dir = host();
  let fs = writable(&dir);
  let node = wait(fs.create(fs.root(), "private", Kind::File, 0o7000, true)).unwrap();
  assert_eq!(wait(fs.getattr(node)).unwrap().mode, 0);
  wait(fs.open(node)).unwrap();
  wait(fs.write(node, 0, VmBytes::unbudgeted(b"created".to_vec()))).unwrap();
  assert_eq!(wait(fs.read(node, 0, 64)).unwrap(), b"created");
  assert_eq!(
    errno(wait(fs.create(
      fs.root(),
      "private",
      Kind::File,
      0o666,
      true
    ))),
    Errno::Eexist
  );
  assert_eq!(wait(fs.getattr(node)).unwrap().mode, 0);
  fs.forget(node);
  let path = dir.path().join("private");
  std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
  assert_eq!(std::fs::read(path).unwrap(), b"created");
}

#[cfg(unix)]
#[test]
fn file_creation_refuses_symlink_and_directory_collisions() {
  use std::os::unix::fs::{PermissionsExt, symlink};

  let dir = host();
  let fs = writable(&dir);
  let target = dir.path().join("a.txt");
  std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444)).unwrap();
  symlink("a.txt", dir.path().join("link")).unwrap();
  symlink("missing", dir.path().join("dangling")).unwrap();
  for name in ["link", "dangling"] {
    assert_eq!(
      errno(wait(fs.create(fs.root(), name, Kind::File, 0o600, false))),
      Errno::Eloop
    );
    assert_eq!(
      errno(wait(fs.create(fs.root(), name, Kind::File, 0o600, true))),
      Errno::Eexist
    );
  }
  assert_eq!(
    errno(wait(fs.create(fs.root(), "sub", Kind::File, 0o600, false))),
    Errno::Eisdir
  );
  assert_eq!(std::fs::read(&target).unwrap(), b"alpha");
  assert_eq!(
    std::fs::metadata(target).unwrap().permissions().mode() & 0o7777,
    0o444
  );
  assert!(!dir.path().join("missing").exists());
  assert_eq!(
    std::fs::read_link(dir.path().join("link")).unwrap(),
    std::path::Path::new("a.txt")
  );
}

#[cfg(unix)]
#[test]
fn concurrent_create_collisions_preserve_read_only_files() {
  use std::os::unix::fs::PermissionsExt;

  let dir = host();
  let fs = writable(&dir);
  let looked = std::sync::Barrier::new(9);
  let created = std::sync::Barrier::new(9);
  let nodes = std::thread::scope(|scope| {
    let pending: Vec<_> = (0..8)
      .map(|_| {
        scope.spawn(|| {
          assert_eq!(errno(wait(fs.lookup(fs.root(), "raced"))), Errno::Enoent);
          looked.wait();
          created.wait();
          wait(fs.create(fs.root(), "raced", Kind::File, 0o600, false)).unwrap()
        })
      })
      .collect();
    looked.wait();
    let path = dir.path().join("raced");
    std::fs::write(&path, b"winner").unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444)).unwrap();
    created.wait();
    pending
      .into_iter()
      .map(|thread| thread.join().unwrap())
      .collect::<Vec<_>>()
  });
  assert_eq!(nodes, vec![nodes[0]; 8]);
  assert_eq!(wait(fs.getattr(nodes[0])).unwrap().mode, 0o444);
  wait(fs.open(nodes[0])).unwrap();
  assert_eq!(wait(fs.read(nodes[0], 0, 64)).unwrap(), b"winner");
  fs.forget(nodes[0]);
}

#[cfg(unix)]
#[test]
fn modes_are_the_hosts_with_only_the_permission_bits() {
  use std::os::unix::fs::PermissionsExt;
  let dir = host();
  let fs = HostDir::writable(dir.path()).unwrap().host_exec();
  let root = fs.root();
  let script = wait(fs.create(root, "run.sh", Kind::File, 0o755, true)).unwrap();
  assert_eq!(wait(fs.getattr(script)).unwrap().mode, 0o755);
  let sub = wait(fs.create(root, "private", Kind::Directory, 0o700, true)).unwrap();
  assert_eq!(wait(fs.getattr(sub)).unwrap().mode, 0o700);

  wait(fs.setattr(
    script,
    Attr {
      mode: Some(0o100_600),
      ..Attr::default()
    },
  ))
  .unwrap();
  assert_eq!(
    wait(fs.getattr(script)).unwrap().mode,
    0o600,
    "type bits are dropped"
  );
  let host = std::fs::metadata(dir.path().join("run.sh")).unwrap();
  assert_eq!(host.permissions().mode() & 0o7777, 0o600);
}

#[test]
fn setattr_truncates_extends_and_sets_times() {
  let dir = host();
  let fs = writable(&dir);
  let a = lookup(&fs, fs.root(), "a.txt");
  let size = |size| Attr {
    size: Some(size),
    ..Attr::default()
  };
  wait(fs.setattr(a, size(2))).unwrap();
  assert_eq!(on_host(&dir, "a.txt"), b"al");
  wait(fs.setattr(a, size(4))).unwrap();
  assert_eq!(on_host(&dir, "a.txt"), b"al\0\0");

  let at = Timestamp::from_nanos(1_600_000_000_000_000_000);
  wait(fs.setattr(
    a,
    Attr {
      mtime: Some(TimeSet::At(at)),
      ..Attr::default()
    },
  ))
  .unwrap();
  assert_eq!(wait(fs.getattr(a)).unwrap().modified, at);
  // Times on a directory work too.
  let sub = lookup(&fs, fs.root(), "sub");
  wait(fs.setattr(
    sub,
    Attr {
      mtime: Some(TimeSet::At(at)),
      ..Attr::default()
    },
  ))
  .unwrap();
  assert_eq!(wait(fs.getattr(sub)).unwrap().modified, at);

  // Truncating a directory is a host error, not a panic.
  assert!(wait(fs.setattr(sub, size(0))).is_err());
}

#[test]
fn an_open_handle_outlives_the_path_until_it_is_forgotten() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let a = lookup(&fs, root, "a.txt");
  wait(fs.open(a)).unwrap();
  wait(fs.open(a)).unwrap();
  wait(fs.unlink(root, "a.txt", RemoveKind::File)).unwrap();
  assert!(!dir.path().join("a.txt").exists());

  // The path is gone but the file isn't.
  assert_eq!(wait(fs.read(a, 0, 10)).unwrap(), b"alpha");
  assert_eq!(wait(fs.getattr(a)).unwrap().size, 5);
  wait(fs.write(a, 0, VmBytes::unbudgeted(b"ALPHA".to_vec()))).unwrap();
  assert_eq!(wait(fs.read(a, 0, 10)).unwrap(), b"ALPHA");
  assert_eq!(errno(wait(fs.lookup(root, "a.txt"))), Errno::Enoent);

  fs.forget(a);
  assert_eq!(
    wait(fs.read(a, 0, 10)).unwrap(),
    b"ALPHA",
    "one open is left"
  );
  fs.forget(a);
  assert_eq!(errno(wait(fs.getattr(a))), Errno::Estale);
  assert_eq!(errno(wait(fs.read(a, 0, 10))), Errno::Estale);
  // Forgetting more than was opened changes nothing.
  fs.forget(a);
}

#[test]
fn a_read_only_mount_can_still_open_files_to_read_them() {
  let dir = host();
  let fs = HostDir::open(dir.path()).unwrap();
  let a = lookup(&fs, fs.root(), "a.txt");
  wait(fs.open(a)).unwrap();
  assert_eq!(wait(fs.read(a, 0, 10)).unwrap(), b"alpha");
  assert_eq!(
    errno(wait(fs.write(a, 0, VmBytes::unbudgeted(b"x".to_vec())))),
    Errno::Erofs
  );
  fs.forget(a);
  // A directory is held by nothing at all.
  wait(fs.open(fs.root())).unwrap();
  fs.forget(fs.root());
}

#[test]
fn rename_moves_the_file_and_its_node_follows() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let a = lookup(&fs, root, "a.txt");
  let sub = lookup(&fs, root, "sub");
  wait(fs.rename((root, "a.txt"), (sub, "moved.txt"), RenameMode::Replace)).unwrap();
  assert_eq!(on_host(&dir, "sub/moved.txt"), b"alpha");
  assert!(!dir.path().join("a.txt").exists());
  assert_eq!(
    wait(fs.read(a, 0, 10)).unwrap(),
    b"alpha",
    "the old id reads the new path"
  );
  assert_eq!(lookup(&fs, sub, "moved.txt"), a);
  assert_eq!(
    wait(fs.parent(a)).unwrap(),
    Some((sub, "moved.txt".to_owned()))
  );
}

#[test]
fn renaming_a_directory_moves_the_nodes_under_it() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let sub = lookup(&fs, root, "sub");
  let b = lookup(&fs, sub, "b.txt");
  wait(fs.rename((root, "sub"), (root, "renamed"), RenameMode::Replace)).unwrap();
  assert_eq!(wait(fs.read(b, 0, 10)).unwrap(), b"beta");
  assert_eq!(on_host(&dir, "renamed/b.txt"), b"beta");
  assert_eq!(errno(wait(fs.lookup(root, "sub"))), Errno::Enoent);
}

#[test]
fn rename_modes() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let rename = |from, to, mode| wait(fs.rename((root, from), (root, to), mode));
  std::fs::write(dir.path().join("b.txt"), "other").unwrap();
  assert_eq!(
    errno(rename("a.txt", "b.txt", RenameMode::NoReplace)),
    Errno::Eexist
  );
  assert_eq!(
    errno(rename("a.txt", "b.txt", RenameMode::Exchange)),
    Errno::Enosys
  );
  assert_eq!(on_host(&dir, "a.txt"), b"alpha");
  rename("a.txt", "b.txt", RenameMode::Replace).unwrap();
  assert_eq!(on_host(&dir, "b.txt"), b"alpha");
  assert_eq!(
    errno(rename("missing", "x", RenameMode::Replace)),
    Errno::Enoent
  );
  // A directory can't replace a file, or a non-empty directory.
  assert!(rename("empty", "b.txt", RenameMode::Replace).is_err());
  assert!(rename("empty", "sub", RenameMode::Replace).is_err());
}

#[test]
fn unlink_checks_the_kind_and_forgets_the_nodes_it_removes() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let sub = lookup(&fs, root, "sub");
  let b = lookup(&fs, sub, "b.txt");
  assert_eq!(
    errno(wait(fs.unlink(root, "sub", RemoveKind::File))),
    Errno::Eisdir
  );
  assert_eq!(
    errno(wait(fs.unlink(root, "a.txt", RemoveKind::EmptyDir))),
    Errno::Enotdir
  );
  assert_eq!(
    errno(wait(fs.unlink(root, "sub", RemoveKind::EmptyDir))),
    Errno::Enotempty
  );
  assert_eq!(
    errno(wait(fs.unlink(root, "missing", RemoveKind::File))),
    Errno::Enoent
  );
  wait(fs.unlink(root, "empty", RemoveKind::EmptyDir)).unwrap();
  assert!(!dir.path().join("empty").exists());

  wait(fs.unlink(root, "sub", RemoveKind::Recursive)).unwrap();
  assert!(!dir.path().join("sub").exists());
  assert_eq!(errno(wait(fs.getattr(sub))), Errno::Estale);
  assert_eq!(errno(wait(fs.getattr(b))), Errno::Estale);
  assert_eq!(on_host(&dir, "a.txt"), b"alpha");
}

#[cfg(unix)]
#[test]
fn symlinks_and_hard_links_are_made_on_the_host() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let link = wait(fs.symlink(root, "ln", "a.txt")).unwrap();
  assert_eq!(wait(fs.getattr(link)).unwrap().kind, Kind::Symlink);
  assert_eq!(wait(fs.readlink(link)).unwrap(), "a.txt");
  assert_eq!(
    std::fs::read_link(dir.path().join("ln")).unwrap().to_str(),
    Some("a.txt")
  );

  let a = lookup(&fs, root, "a.txt");
  wait(fs.link(a, root, "hard")).unwrap();
  assert_eq!(wait(fs.getattr(a)).unwrap().nlink, 2);
  wait(fs.write(
    lookup(&fs, root, "hard"),
    0,
    VmBytes::unbudgeted(b"A".to_vec()),
  ))
  .unwrap();
  assert_eq!(on_host(&dir, "a.txt"), b"Alpha");

  let a_ino = wait(fs.getattr(a)).unwrap().ino;
  assert_eq!(
    wait(fs.getattr(lookup(&fs, root, "hard"))).unwrap().ino,
    a_ino
  );
  assert_eq!(errno(wait(fs.readlink(a))), Errno::Einval);
}

#[cfg(unix)]
#[test]
fn nothing_reaches_outside_the_directory() {
  let outside = tempfile::tempdir().unwrap();
  std::fs::write(outside.path().join("secret"), "outside").unwrap();
  let dir = host();
  // A link planted on the host that points out of the directory.
  std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).unwrap();
  std::os::unix::fs::symlink("../", dir.path().join("up")).unwrap();
  let fs = writable(&dir);
  let root = fs.root();

  assert!(wait(fs.lookup(root, "..")).is_err());
  assert!(wait(fs.lookup(root, "../secret")).is_err());
  let absolute = outside.path().join("secret");
  assert!(wait(fs.lookup(root, absolute.to_str().unwrap())).is_err());

  // The link itself is a node, but nothing can be opened through it.
  let escape = lookup(&fs, root, "escape");
  assert_eq!(wait(fs.getattr(escape)).unwrap().kind, Kind::Symlink);
  assert!(wait(fs.lookup(escape, "secret")).is_err());
  let up = lookup(&fs, root, "up");
  assert!(wait(fs.lookup(up, "secret")).is_err());

  // Writing through a name that climbs out fails and creates nothing.
  assert!(wait(fs.create(root, "../planted", Kind::File, 0o644, false)).is_err());
  assert!(!outside.path().join("planted").exists());
  assert!(!dir.path().parent().unwrap().join("planted").exists());
  assert!(
    wait(fs.rename((root, "a.txt"), (root, "../moved"), RenameMode::Replace)).is_err()
  );
  assert!(dir.path().join("a.txt").exists());
}

/// A mount over `root/` in a fresh directory that also holds `outside`, the
/// file an escaping symlink would reach.
#[cfg(unix)]
fn beside_outside() -> (tempfile::TempDir, std::path::PathBuf, HostDir) {
  let outer = tempfile::tempdir().unwrap();
  let root = outer.path().join("root");
  std::fs::create_dir(&root).unwrap();
  std::fs::write(outer.path().join("outside"), "outside").unwrap();
  let fs = HostDir::writable(&root).unwrap();
  (outer, root, fs)
}

#[cfg(unix)]
fn directory(fs: &HostDir, dir: NodeId, name: &str) -> NodeId {
  wait(fs.create(dir, name, Kind::Directory, 0o755, true)).unwrap()
}

#[cfg(unix)]
#[test]
fn a_symlink_is_judged_from_where_its_directory_really_is() {
  let (_outer, root, fs) = beside_outside();
  let top = fs.root();
  let a = directory(&fs, top, "A");
  let b = directory(&fs, a, "B");

  // Another mount of the same directory, or a host tool, moves `A` away and
  // puts a link to the root in its place: the route recorded for `b`, `A/B`,
  // now runs through a symlink to `root/B`, one level shallower, which isn't
  // `b` at all.
  let other = HostDir::writable(&root).unwrap();
  let other_top = other.root();
  wait(other.rename((other_top, "A"), (other_top, "old"), RenameMode::Replace)).unwrap();
  directory(&other, other_top, "B");
  wait(other.symlink(other_top, "A", ".")).unwrap();
  assert!(wait(fs.symlink(b, "x", "../../outside")).is_err());

  // Nothing is looked up through a symlink.
  let through = lookup(&fs, top, "A");
  assert!(wait(fs.lookup(through, "B")).is_err());

  // The `B` now in the root is judged from there.
  let shallow = lookup(&fs, top, "B");
  assert_ne!(shallow, b);
  assert_eq!(
    errno(wait(fs.symlink(shallow, "y", "../../outside"))),
    Errno::Eacces
  );
  // A target that names a link and then climbs climbs from where the link
  // leads, so it's refused wherever it sits.
  wait(fs.symlink(shallow, "here", ".")).unwrap();
  assert_eq!(
    errno(wait(fs.symlink(shallow, "z", "here/../../outside"))),
    Errno::Eacces
  );
  for name in ["B/x", "B/y", "B/z", "old/B/x"] {
    assert!(
      std::fs::symlink_metadata(root.join(name)).is_err(),
      "{name}"
    );
  }

  // `b` itself, found again where it is, is two levels down.
  assert_eq!(lookup(&fs, lookup(&fs, top, "old"), "B"), b);
  wait(fs.symlink(b, "fine", "../../outside")).unwrap();
}

#[cfg(unix)]
#[test]
fn moving_a_symlink_shallower_cannot_point_it_out_of_the_directory() {
  let (_outer, root, fs) = beside_outside();
  let top = fs.root();
  let a = directory(&fs, top, "A");
  let b = directory(&fs, a, "B");
  wait(fs.symlink(a, "up", "../file")).unwrap();
  wait(fs.symlink(b, "up", "../../outside")).unwrap();
  wait(fs.symlink(b, "down", "c/d")).unwrap();

  // The link itself, a directory holding one, or a hard link to it.
  for (from, to) in [((a, "up"), (top, "up")), ((a, "B"), (top, "B"))] {
    assert_eq!(
      errno(wait(fs.rename(from, to, RenameMode::Replace))),
      Errno::Eacces
    );
  }
  let up = lookup(&fs, a, "up");
  assert_eq!(errno(wait(fs.link(up, top, "up"))), Errno::Eacces);
  assert!(std::fs::symlink_metadata(root.join("up")).is_err());
  assert!(!root.join("B").exists());

  // Deeper is fine, and so is shallower once nothing would climb out.
  let deeper = directory(&fs, b, "deeper");
  wait(fs.rename((a, "up"), (deeper, "up"), RenameMode::Replace)).unwrap();
  wait(fs.unlink(b, "up", RemoveKind::File)).unwrap();
  wait(fs.rename((b, "down"), (top, "down"), RenameMode::Replace)).unwrap();
  wait(fs.rename((a, "B"), (top, "B"), RenameMode::Replace)).unwrap();
  assert_eq!(
    std::fs::read_link(root.join("B/deeper/up"))
      .unwrap()
      .to_str(),
    Some("../file")
  );
}

/// Whether the host matches `a.txt` when asked for `A.TXT`.
fn host_folds_case(dir: &tempfile::TempDir) -> bool {
  dir.path().join("A.TXT").exists()
}

#[test]
fn every_spelling_the_host_matches_is_the_same_node() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let file = lookup(&fs, root, "a.txt");
  let sub = lookup(&fs, root, "sub");
  if !host_folds_case(&dir) {
    assert_eq!(errno(wait(fs.lookup(root, "A.TXT"))), Errno::Enoent);
    return;
  }
  assert_eq!(lookup(&fs, root, "A.TXT"), file);
  assert_eq!(lookup(&fs, root, "SUB"), sub);
  assert_eq!(
    lookup(&fs, lookup(&fs, root, "Sub"), "B.txt"),
    lookup(&fs, sub, "b.txt")
  );
  // Making what is there under another spelling finds it, as on the host.
  assert_eq!(
    wait(fs.create(root, "A.TXT", Kind::File, 0o644, false)).unwrap(),
    file
  );
  assert_eq!(
    errno(wait(fs.create(root, "SUB", Kind::Directory, 0o755, true))),
    Errno::Eexist
  );
  assert_eq!(on_host(&dir, "a.txt"), b"alpha");

  // Respelling a name in place keeps the node.
  wait(fs.rename((root, "a.txt"), (root, "A.txt"), RenameMode::Replace)).unwrap();
  let names: Vec<_> = std::fs::read_dir(dir.path())
    .unwrap()
    .map(|entry| entry.unwrap().file_name().into_string().unwrap())
    .collect();
  assert!(names.contains(&"A.txt".to_owned()), "{names:?}");
  assert_eq!(lookup(&fs, root, "a.txt"), file);
  assert_eq!(wait(fs.read(file, 0, 10)).unwrap(), b"alpha");
}

#[test]
fn a_composed_and_a_decomposed_name_the_host_matches_are_the_same_node() {
  let dir = host();
  std::fs::create_dir(dir.path().join("cafe\u{301}")).unwrap();
  let fs = writable(&dir);
  let root = fs.root();
  let decomposed = lookup(&fs, root, "cafe\u{301}");
  match wait(fs.lookup(root, "caf\u{e9}")) {
    Ok(composed) => assert_eq!(composed, decomposed),
    Err(error) => assert_eq!(error.errno, Errno::Enoent),
  }
}

#[cfg(unix)]
#[test]
fn renaming_one_hard_link_onto_another_leaves_both_and_one_node() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let a = lookup(&fs, root, "a.txt");
  wait(fs.link(a, root, "hard")).unwrap();
  assert_eq!(lookup(&fs, root, "hard"), a);
  wait(fs.rename((root, "hard"), (root, "a.txt"), RenameMode::Replace)).unwrap();
  assert_eq!(on_host(&dir, "a.txt"), b"alpha");
  assert_eq!(lookup(&fs, root, "a.txt"), a);
  assert_eq!(wait(fs.read(a, 0, 10)).unwrap(), b"alpha");
  wait(fs.unlink(root, "a.txt", RemoveKind::File)).unwrap();
  assert_eq!(errno(wait(fs.lookup(root, "a.txt"))), Errno::Enoent);
}

#[cfg(unix)]
#[test]
fn changing_a_symlink_never_changes_what_it_points_to() {
  use std::os::unix::fs::PermissionsExt;

  let dir = host();
  std::fs::set_permissions(
    dir.path().join("a.txt"),
    std::fs::Permissions::from_mode(0o600),
  )
  .unwrap();
  std::os::unix::fs::symlink("a.txt", dir.path().join("link")).unwrap();
  let before = std::fs::metadata(dir.path().join("a.txt")).unwrap();
  let fs = writable(&dir);
  let root = fs.root();
  let link = lookup(&fs, root, "link");

  let truncate = Attr {
    size: Some(0),
    ..Attr::default()
  };
  assert!(wait(fs.setattr(link, truncate)).is_err());
  // A link's mode is its own: macOS changes it, Linux can't.
  let _ = wait(fs.setattr(
    link,
    Attr {
      mode: Some(0o777),
      ..Attr::default()
    },
  ));
  wait(fs.setattr(
    link,
    Attr {
      mtime: Some(TimeSet::At(Timestamp::from_nanos(1_000_000_000))),
      ..Attr::default()
    },
  ))
  .unwrap();
  assert!(wait(fs.write(link, 0, VmBytes::unbudgeted(b"X".to_vec()))).is_err());
  assert!(wait(fs.read(link, 0, 10)).is_err());
  wait(fs.open(link)).unwrap();
  assert!(wait(fs.read(link, 0, 10)).is_err());
  fs.forget(link);

  let after = std::fs::metadata(dir.path().join("a.txt")).unwrap();
  assert_eq!(on_host(&dir, "a.txt"), b"alpha");
  assert_eq!(after.permissions().mode() & 0o7777, 0o600);
  assert_eq!(after.modified().unwrap(), before.modified().unwrap());
}

#[test]
fn a_node_whose_name_now_holds_another_file_is_stale() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let a = lookup(&fs, root, "a.txt");
  std::fs::write(dir.path().join("new"), "replaced").unwrap();
  std::fs::rename(dir.path().join("new"), dir.path().join("a.txt")).unwrap();
  assert_eq!(errno(wait(fs.read(a, 0, 10))), Errno::Estale);
  assert_eq!(
    errno(wait(fs.write(a, 0, VmBytes::unbudgeted(b"x".to_vec())))),
    Errno::Estale
  );
  assert_eq!(errno(wait(fs.getattr(a))), Errno::Estale);
  let replaced = lookup(&fs, root, "a.txt");
  assert_ne!(replaced, a);
  assert_eq!(wait(fs.read(replaced, 0, 10)).unwrap(), b"replaced");
}

#[test]
fn a_directory_the_host_moved_is_the_same_node_where_it_is_found_next() {
  let dir = host();
  let fs = writable(&dir);
  let root = fs.root();
  let sub = lookup(&fs, root, "sub");
  let b = lookup(&fs, sub, "b.txt");
  std::fs::rename(dir.path().join("sub"), dir.path().join("moved")).unwrap();
  assert_eq!(errno(wait(fs.read(b, 0, 10))), Errno::Enoent);
  assert_eq!(lookup(&fs, root, "moved"), sub);
  assert_eq!(wait(fs.read(b, 0, 10)).unwrap(), b"beta");
  assert_eq!(
    wait(fs.parent(sub)).unwrap(),
    Some((root, "moved".to_owned()))
  );
}
