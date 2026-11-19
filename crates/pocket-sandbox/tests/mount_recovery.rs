use pocket_abi::{Errno, Fork, MountCaps, OpenFlags, Reply, Request};
use pocket_sandbox::{MemoryManifests, ProcessImage, Sandbox};
use pocket_vfs::{HostDir, Memory, MemoryStore, Txn};

fn write(sandbox: &Sandbox, path: &str, text: &str) {
  sandbox
    .request(Request::WriteFile {
      path: path.into(),
      data: text.as_bytes().to_vec(),
      flags: OpenFlags {
        write: true,
        create: true,
        truncate: true,
        ..OpenFlags::default()
      },
      mode: 0o644,
      atomic: false,
    })
    .unwrap();
}

fn read(sandbox: &Sandbox, path: &str) -> Vec<u8> {
  sandbox
    .request(Request::ReadFile {
      path: path.into(),
      max: None,
    })
    .and_then(Reply::bytes)
    .unwrap()
}

fn checkpoint(sandbox: &Sandbox) -> pocket_abi::SysResult<pocket_sandbox::Manifest> {
  sandbox.checkpoint(vec![ProcessImage::root("image")])
}

#[test]
fn transient_descriptors_and_working_directories_are_rejected() {
  for directory in [false, true] {
    let sandbox = Sandbox::builder()
      .mount("/tmp", Memory::transient())
      .build()
      .unwrap();
    if directory {
      sandbox
        .root()
        .request(Request::Chdir {
          path: "/tmp".into(),
        })
        .unwrap();
    } else {
      write(&sandbox, "/tmp/data", "scratch");
      sandbox
        .root()
        .request(Request::Open {
          path: "/tmp/data".into(),
          flags: OpenFlags::read_only(),
          mode: 0,
        })
        .unwrap();
    }
    assert_eq!(sandbox.draftable().unwrap_err().errno, Errno::Ebusy);
    assert_eq!(checkpoint(&sandbox).unwrap_err().errno, Errno::Ebusy);
    assert_eq!(
      sandbox
        .draft(vec![ProcessImage::root("image")])
        .unwrap_err()
        .errno,
      Errno::Ebusy
    );
    assert!(sandbox.head().unwrap().is_none());
    assert!(sandbox.drafted().unwrap().is_none());
  }
}

#[test]
fn unused_transient_mount_is_recreated_empty_with_its_binding() {
  let roots = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("scratch");
  let build = || {
    Sandbox::builder()
      .root(roots.open())
      .mount("/tmp", Memory::transient())
      .mount_identity("/tmp", "scratch-space")
      .manifests(manifests.clone())
      .build()
      .unwrap()
  };
  let sandbox = build();
  write(&sandbox, "/tmp/data", "discarded");
  let saved = checkpoint(&sandbox).unwrap();
  let scratch = saved
    .mounts
    .iter()
    .find(|mount| mount.path == "/tmp")
    .unwrap();
  assert!(scratch.version.is_none());
  assert_eq!(scratch.recovery.as_ref().unwrap().id, "scratch-space");
  let restored = build();
  restored.restore_process().unwrap();
  assert_eq!(
    restored
      .request(Request::ReadFile {
        path: "/tmp/data".into(),
        max: None
      })
      .unwrap_err()
      .errno,
    Errno::Enoent
  );
  let draft = restored.draft(vec![ProcessImage::root("image")]).unwrap();
  assert!(
    draft
      .mounts
      .iter()
      .any(|mount| mount.path == "/tmp" && mount.version.is_none())
  );
}

#[test]
fn live_mounts_are_rejected_only_under_a_descriptor_or_working_directory() {
  for (writable, directory) in
    [(false, false), (false, true), (true, false), (true, true)]
  {
    let host = tempfile::tempdir().unwrap();
    std::fs::write(host.path().join("data"), "live").unwrap();
    let fs = if writable {
      HostDir::writable(host.path())
    } else {
      HostDir::open(host.path())
    }
    .unwrap();
    let sandbox = Sandbox::builder().mount("/host", fs).build().unwrap();
    sandbox.draftable().unwrap();
    let saved = checkpoint(&sandbox).unwrap();
    assert_eq!(saved.generation, 1);
    let live = saved.mounts.iter().find(|mount| mount.path == "/host");
    let recovery = live.and_then(|mount| mount.recovery.as_ref()).unwrap();
    assert_eq!(recovery.provider, "pocket-vfs.host-dir");
    if directory {
      sandbox
        .root()
        .request(Request::Chdir {
          path: "/host".into(),
        })
        .unwrap();
    } else {
      sandbox
        .root()
        .request(Request::Open {
          path: "/host/data".into(),
          flags: OpenFlags::read_only(),
          mode: 0,
        })
        .unwrap();
    }
    assert_eq!(sandbox.draftable().unwrap_err().errno, Errno::Enosys);
    let error = checkpoint(&sandbox).unwrap_err();
    assert_eq!(error.errno, Errno::Enosys);
    assert!(error.message.contains("live mount"));
    assert_eq!(
      sandbox
        .draft(vec![ProcessImage::root("image")])
        .unwrap_err()
        .errno,
      Errno::Enosys
    );
    assert_eq!(sandbox.head().unwrap().unwrap().generation, 1);
    assert!(sandbox.drafted().unwrap().is_none());
    assert_eq!(sandbox.commit().unwrap().generation, 2);
  }
}

#[test]
fn restore_validates_provider_identity_version_permissions_and_fork_policy() {
  let sandbox = Sandbox::builder()
    .mount_identity("/", "workspace-42")
    .build()
    .unwrap();
  write(&sandbox, "/data", "checkpoint");
  let saved = checkpoint(&sandbox).unwrap();
  let metadata = saved.mounts[0].recovery.as_ref().unwrap();
  assert_eq!(metadata.id, "workspace-42");
  assert_eq!(metadata.provider, "pocket-vfs.memory");
  assert_eq!(metadata.provider_version, 1);
  assert_eq!(metadata.caps, MountCaps::SCRATCH);
  let encoded = serde_json::to_vec(&saved).unwrap();
  assert_eq!(
    serde_json::from_slice::<pocket_sandbox::Manifest>(&encoded).unwrap(),
    saved
  );
  write(&sandbox, "/data", "uncommitted");
  for field in 0..5 {
    let mut changed = saved.clone();
    let metadata = changed.mounts[0].recovery.as_mut().unwrap();
    match field {
      0 => metadata.id = "other-workspace".to_owned(),
      1 => metadata.provider = "other-provider".to_owned(),
      2 => metadata.provider_version += 1,
      3 => metadata.caps.writes = pocket_abi::Writes::ReadOnly,
      _ => metadata.caps.fork = Fork::Empty,
    }
    assert_eq!(sandbox.checkout(&changed).unwrap_err().errno, Errno::Estale);
    assert_eq!(read(&sandbox, "/data"), b"uncommitted");
  }
}

#[test]
fn restore_rejects_missing_saved_files_and_duplicate_mounts() {
  let roots = MemoryStore::new(MountCaps::VERSIONED);
  let files = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("topology");
  let sandbox = Sandbox::builder()
    .root(roots.open())
    .mount("/data", files.open())
    .manifests(manifests.clone())
    .build()
    .unwrap();
  let saved = checkpoint(&sandbox).unwrap();
  assert!(saved.version("/data").is_some());
  assert_eq!(
    Sandbox::builder()
      .root(roots.open())
      .manifests(manifests)
      .build()
      .unwrap_err()
      .errno,
    Errno::Einval
  );
  let mut duplicate = saved.clone();
  duplicate.mounts.push(saved.mounts[0].clone());
  assert_eq!(
    sandbox.checkout(&duplicate).unwrap_err().errno,
    Errno::Einval
  );
}

#[test]
fn mounts_with_nothing_saved_can_be_dropped() {
  for execution in [false, true] {
    let host = tempfile::tempdir().unwrap();
    let roots = MemoryStore::new(MountCaps::VERSIONED);
    let manifests = MemoryManifests::new("dropped");
    let sandbox = Sandbox::builder()
      .root(roots.open())
      .mount("/tmp", Memory::transient())
      .mount("/host", HostDir::open(host.path()).unwrap())
      .manifests(manifests.clone())
      .build()
      .unwrap();
    write(&sandbox, "/data", "kept");
    let saved = if execution {
      checkpoint(&sandbox).unwrap()
    } else {
      sandbox.commit().unwrap()
    };
    assert!(saved.version("/tmp").is_none() && saved.version("/host").is_none());
    let restored = Sandbox::builder()
      .root(roots.open())
      .manifests(manifests)
      .build()
      .unwrap();
    if execution {
      restored.restore_process().unwrap();
    }
    assert_eq!(read(&restored, "/data"), b"kept");
    assert_eq!(restored.commit().unwrap().mounts.len(), 1);
  }
}

#[test]
fn a_mount_added_after_a_checkpoint_starts_with_nothing_saved() {
  let roots = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("added");
  let sandbox = Sandbox::builder()
    .root(roots.open())
    .manifests(manifests.clone())
    .build()
    .unwrap();
  write(&sandbox, "/data", "kept");
  checkpoint(&sandbox).unwrap();
  let restored = Sandbox::builder()
    .root(roots.open())
    .mount("/extra", Memory::new())
    .mount("/tmp", Memory::transient())
    .manifests(manifests)
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  assert_eq!(read(&restored, "/data"), b"kept");
  write(&restored, "/extra/new", "added");
  let next = checkpoint(&restored).unwrap();
  assert!(next.version("/extra").is_some());
  assert!(next.mounts.iter().all(|mount| mount.recovery.is_some()));
  let mut changed = next.clone();
  let extra = changed
    .mounts
    .iter_mut()
    .find(|mount| mount.path == "/extra")
    .unwrap();
  extra.recovery.as_mut().unwrap().id = "elsewhere".to_owned();
  assert_eq!(
    restored.checkout(&changed).unwrap_err().errno,
    Errno::Estale
  );
}

#[test]
fn restore_selects_saved_image_instead_of_current_branch_head() {
  let roots = MemoryStore::new(MountCaps::VERSIONED);
  let manifests = MemoryManifests::new("main");
  let sandbox = Sandbox::builder()
    .root(roots.open())
    .manifests(manifests.clone())
    .build()
    .unwrap();
  write(&sandbox, "/data", "old image");
  let saved = checkpoint(&sandbox).unwrap();
  let pinned = manifests.fork("pinned");
  write(&sandbox, "/data", "new image");
  let newer = sandbox.commit().unwrap();
  assert_ne!(saved.version("/"), newer.version("/"));
  let root = roots.open();
  root.checkout(newer.version("/")).wait().unwrap();
  let restored = Sandbox::builder()
    .root(root)
    .manifests(pinned)
    .build()
    .unwrap();
  restored.restore_process().unwrap();
  assert_eq!(read(&restored, "/data"), b"old image");
}

#[test]
fn mount_binding_names_are_validated() {
  for identity in ["", "bad\nidentity"] {
    assert_eq!(
      Sandbox::builder()
        .mount_identity("/", identity)
        .build()
        .unwrap_err()
        .errno,
      Errno::Einval
    );
  }
  assert_eq!(
    Sandbox::builder()
      .mount_identity("/missing", "dataset")
      .build()
      .unwrap_err()
      .errno,
    Errno::Einval
  );
  assert_eq!(
    Sandbox::builder()
      .mount("/data", Memory::new())
      .mount_identity("/", "same")
      .mount_identity("/data", "same")
      .build()
      .unwrap_err()
      .errno,
    Errno::Einval
  );
}
