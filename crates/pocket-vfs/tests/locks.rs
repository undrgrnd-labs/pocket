use pocket_abi::{Errno, Kind, LockKind};
use pocket_vfs::{FileSystem, MAX_FILE_LOCK_REGIONS, Memory, Txn};

fn database(fs: &Memory) -> u64 {
  fs.create(fs.root(), "db", Kind::File, 0o644, true)
    .wait()
    .unwrap()
}

#[test]
fn held_memory_locks_prevent_checkout_and_restore() {
  let fs = Memory::new();
  let node = database(&fs);
  let version = fs.stage().wait().unwrap().unwrap().next;
  let mut first = fs.lock_handle(node).unwrap();
  let mut second = fs.lock_handle(node).unwrap();
  first.lock(LockKind::Shared, None).unwrap();
  assert_eq!(fs.checkout(None).wait().unwrap_err().errno, Errno::Ebusy);
  assert_eq!(
    fs.restore(None, &version).wait().unwrap_err().errno,
    Errno::Ebusy
  );
  assert_eq!(
    second.lock(LockKind::Exclusive, None).unwrap_err().errno,
    Errno::Eagain
  );
  first.unlock(None).unwrap();
  fs.checkout(Some(&version)).wait().unwrap();
  fs.restore(None, &version).wait().unwrap();
  second.lock(LockKind::Exclusive, None).unwrap();
}

#[test]
fn file_lock_limits_preserve_existing_ranges_on_refusal() {
  let fs = Memory::new();
  let node = database(&fs);
  let mut first = fs.lock_handle(node).unwrap();
  let mut second = fs.lock_handle(node).unwrap();
  for index in 0..MAX_FILE_LOCK_REGIONS as u64 {
    first
      .lock(LockKind::Exclusive, Some((index * 4, 3)))
      .unwrap();
  }
  assert_eq!(first.unlock(Some((1, 1))).unwrap_err().errno, Errno::Enomem);
  assert_eq!(
    first
      .lock(LockKind::Shared, Some((1, 1)))
      .unwrap_err()
      .errno,
    Errno::Enomem
  );
  assert_eq!(
    second
      .lock(LockKind::Shared, Some((1, 1)))
      .unwrap_err()
      .errno,
    Errno::Eagain
  );
  assert_eq!(
    second
      .lock(LockKind::Exclusive, Some((u64::MAX, 1)))
      .unwrap_err()
      .errno,
    Errno::Enomem
  );
  drop(first);
  second.lock(LockKind::Exclusive, None).unwrap();
}

#[test]
fn locking_views_exclude_direct_owners_and_outlive_their_factory() {
  let fs = Memory::new();
  let node = database(&fs);
  let mut direct = fs.lock_handle(node).unwrap();
  direct.lock(LockKind::Shared, None).unwrap();
  assert_eq!(fs.lock_view().unwrap_err().errno, Errno::Ebusy);
  assert!(direct.held());
  direct.unlock(None).unwrap();
  let view = fs.lock_view().unwrap();
  assert_eq!(
    direct.lock(LockKind::Shared, None).unwrap_err().errno,
    Errno::Enosys
  );
  let mut owner = view.lock_handle(node).unwrap();
  drop(view);
  assert_eq!(fs.lock_view().unwrap_err().errno, Errno::Ebusy);
  owner.lock(LockKind::Exclusive, None).unwrap();
  assert_eq!(fs.lock_handle(node).unwrap_err().errno, Errno::Enosys);
  drop(owner);
  direct.lock(LockKind::Exclusive, None).unwrap();
}
