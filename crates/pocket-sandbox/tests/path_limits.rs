use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use pocket_abi::{Errno, Kind, Metadata, MountCaps, RemoveKind, Reply, Request};
use pocket_sandbox::Sandbox;
use pocket_vfs::{FileSystem, Memory, NodeId, Op, Txn};

#[derive(Clone, Default)]
struct Counted {
  fs: Arc<Memory>,
  lookups: Arc<AtomicUsize>,
}

impl FileSystem for Counted {
  fn caps(&self) -> MountCaps {
    self.fs.caps()
  }

  fn root(&self) -> NodeId {
    self.fs.root()
  }

  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId> {
    self.lookups.fetch_add(1, Ordering::Relaxed);
    self.fs.lookup(dir, name)
  }

  fn parent(&self, dir: NodeId) -> Op<Option<(NodeId, String)>> {
    self.fs.parent(dir)
  }

  fn getattr(&self, node: NodeId) -> Op<Metadata> {
    self.fs.getattr(node)
  }

  fn create(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<NodeId> {
    self.fs.create(dir, name, kind, mode, exclusive)
  }

  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    self.fs.read(node, offset, len)
  }

  fn write(&self, node: NodeId, offset: u64, data: pocket_contracts::VmBytes) -> Op<u64> {
    self.fs.write(node, offset, data)
  }
}

impl Txn for Counted {}

fn stat(path: String) -> Request {
  Request::Stat {
    path: path.into(),
    follow: true,
  }
}

fn directory(fs: &Memory, parent: NodeId, name: &str) -> NodeId {
  fs.create(parent, name, Kind::Directory, 0o755, true)
    .wait()
    .expect("directory")
}

#[test]
fn paths_over_4096_bytes_are_rejected_before_lookup_or_creation() {
  let counted = Counted::default();
  let sandbox = Sandbox::builder()
    .root(counted.clone())
    .build()
    .expect("sandbox");
  for path in ["/".repeat(4097), "./".repeat(2049), "é/".repeat(1366)] {
    counted.lookups.store(0, Ordering::Relaxed);
    assert_eq!(
      sandbox
        .request(stat(path.clone()))
        .expect_err("limit")
        .errno,
      Errno::Enametoolong
    );
    assert_eq!(counted.lookups.load(Ordering::Relaxed), 0);
    assert_eq!(
      sandbox
        .request(Request::Mkdir {
          path: path.into(),
          recursive: true,
          mode: 0o755,
        })
        .expect_err("mkdir limit")
        .errno,
      Errno::Enametoolong
    );
  }
}

#[test]
fn paths_at_the_limit_and_repeated_dots_still_resolve() {
  let fs = Memory::new();
  let name = "x".repeat(255);
  let mut parent = fs.root();
  for _ in 0..16 {
    parent = directory(&fs, parent, &name);
  }
  directory(&fs, parent, "child");
  let sandbox = Sandbox::builder().root(fs).build().expect("sandbox");
  let path = format!("/{}", vec![name; 16].join("/"));
  assert_eq!(path.len(), 4096);
  let metadata = sandbox
    .request(stat(path.clone()))
    .and_then(Reply::metadata)
    .expect("maximum path");
  assert_eq!(metadata.ino, parent);
  sandbox
    .request(stat("./".repeat(2048)))
    .expect("bounded dots");
  sandbox
    .request(Request::Chdir { path: path.into() })
    .expect("maximum cwd");
  let cwd = sandbox
    .request(stat(".".to_owned()))
    .and_then(Reply::metadata)
    .expect("bounded cwd");
  assert_eq!(cwd.ino, parent);
  assert_eq!(
    sandbox
      .request(stat("child".to_owned()))
      .expect_err("resolved limit")
      .errno,
    Errno::Enametoolong
  );
  sandbox.request(stat("..".to_owned())).expect("parent");
}

#[test]
fn parent_walks_use_linear_filesystem_lookups() {
  let counted = Counted::default();
  let depth = 200;
  let mut parent = counted.fs.root();
  for _ in 0..depth {
    parent = directory(&counted.fs, parent, "d");
  }
  let sandbox = Sandbox::builder()
    .root(counted.clone())
    .build()
    .expect("sandbox");
  counted.lookups.store(0, Ordering::Relaxed);
  sandbox
    .request(stat(format!(
      "/{}{}",
      "d/".repeat(depth),
      "../".repeat(depth)
    )))
    .expect("absolute parents");
  assert!(counted.lookups.load(Ordering::Relaxed) <= depth * 2);
  sandbox
    .request(Request::Chdir {
      path: format!("/{}", "d/".repeat(depth)).into(),
    })
    .expect("deep cwd");
  counted.lookups.store(0, Ordering::Relaxed);
  let root = sandbox
    .request(stat("../".repeat(depth + 1)))
    .and_then(Reply::metadata)
    .expect("relative parents");
  assert_eq!(root.ino, counted.fs.root());
  assert!(counted.lookups.load(Ordering::Relaxed) <= depth * 2);
}

#[test]
fn symlink_targets_and_expanded_pending_paths_are_bounded() {
  let sandbox = Sandbox::builder().build().expect("sandbox");
  for (name, target, remaining) in [
    ("long", "/".repeat(4097), String::new()),
    (
      "expanded",
      "d/".repeat(1000),
      format!("/{}", "x/".repeat(1100)),
    ),
  ] {
    sandbox
      .request(Request::Symlink {
        path: format!("/{name}").into(),
        target,
      })
      .expect("symlink");
    assert_eq!(
      sandbox
        .request(stat(format!("/{name}{remaining}")))
        .expect_err("expanded limit")
        .errno,
      Errno::Enametoolong
    );
  }
}

#[test]
fn parents_cross_mounts_and_absolute_and_relative_symlinks() {
  let root = Memory::new();
  let parent = directory(&root, root.root(), "parent");
  let mounted = Memory::new();
  directory(&mounted, mounted.root(), "child");
  mounted
    .symlink(mounted.root(), "relative", "child/../..")
    .wait()
    .expect("relative symlink");
  mounted
    .symlink(mounted.root(), "absolute", "/parent/mounted/child/../..")
    .wait()
    .expect("absolute symlink");
  let sandbox = Sandbox::builder()
    .root(root)
    .mount("/parent/mounted", mounted)
    .build()
    .expect("sandbox");
  for path in [
    "/parent/mounted/child/../..",
    "/parent/mounted/relative",
    "/parent/mounted/absolute",
  ] {
    let metadata = sandbox
      .request(stat(path.to_owned()))
      .and_then(Reply::metadata)
      .expect("parent across mount");
    assert_eq!(metadata.ino, parent);
    assert_eq!(metadata.dev, 1);
  }
  sandbox
    .request(Request::Chdir {
      path: "/parent/mounted/child".into(),
    })
    .expect("cwd in mount");
  let metadata = sandbox
    .request(stat("../..".to_owned()))
    .and_then(Reply::metadata)
    .expect("relative parent across mount");
  assert_eq!(metadata.ino, parent);
  assert_eq!(metadata.dev, 1);
}

#[test]
fn a_mounted_cwd_keeps_working_after_its_mount_ancestor_is_removed() {
  let root = Memory::new();
  directory(&root, root.root(), "parent");
  let mounted = Memory::new();
  mounted
    .create(mounted.root(), "kept", Kind::File, 0o644, true)
    .wait()
    .expect("file");
  let sandbox = Sandbox::builder()
    .root(root)
    .mount("/parent/mounted", mounted)
    .build()
    .expect("sandbox");
  sandbox
    .request(Request::Chdir {
      path: "/parent/mounted".into(),
    })
    .expect("mounted cwd");
  sandbox
    .request(Request::Remove {
      path: "/parent".into(),
      kind: RemoveKind::Recursive,
    })
    .expect("remove mount ancestor");
  for path in ["kept", "./kept"] {
    let metadata = sandbox
      .request(stat(path.to_owned()))
      .and_then(Reply::metadata)
      .expect("file relative to mounted cwd");
    assert_eq!(metadata.kind, Kind::File);
  }
}
