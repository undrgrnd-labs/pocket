use std::sync::Arc;

use pocket_sandbox::Sandbox;
use pocket_vfs::Memory;

#[test]
fn sandbox_identity_distinguishes_incarnations_and_accepts_clones() {
  let sandbox = Sandbox::builder().build().unwrap();
  let clone = sandbox.clone();
  let other = Sandbox::builder().build().unwrap();
  assert_eq!(sandbox.identity(), clone.identity());
  assert_ne!(sandbox.identity(), other.identity());
  let mut driver = sandbox.root().claim_driver().unwrap();
  driver.attach(&other.root()).unwrap();
  assert_eq!(driver.origin(), sandbox.identity());
  assert_ne!(driver.origin(), other.identity());
}

#[test]
fn program_identity_does_not_retain_sandbox_state() {
  let root = Arc::new(Memory::new());
  let alive = Arc::downgrade(&root);
  let sandbox = Sandbox::builder()
    .mount_shared("/data", root)
    .build()
    .unwrap();
  let identity = sandbox.identity();
  let driver = sandbox.root().claim_driver().unwrap();
  drop(sandbox);
  assert!(alive.upgrade().is_none());
  assert_eq!(driver.origin(), identity);
  assert_ne!(Sandbox::builder().build().unwrap().identity(), identity);
}
