use std::sync::{Arc, Barrier};

use pocket_abi::Errno;
use pocket_sandbox::Sandbox;

#[test]
fn cloned_process_handles_share_one_driver_reservation() {
  let sandbox = Sandbox::builder().build().unwrap();
  let root = sandbox.root();
  let barrier = Arc::new(Barrier::new(3));
  let threads: Vec<_> = (0..2)
    .map(|_| {
      let root = root.clone();
      let barrier = Arc::clone(&barrier);
      std::thread::spawn(move || {
        barrier.wait();
        let driver = root.claim_driver();
        barrier.wait();
        driver
      })
    })
    .collect();
  barrier.wait();
  barrier.wait();
  let drivers: Vec<_> = threads
    .into_iter()
    .map(|thread| thread.join().unwrap())
    .collect();
  assert_eq!(drivers.iter().filter(|driver| driver.is_ok()).count(), 1);
  assert_eq!(
    drivers
      .iter()
      .find_map(|driver| driver.as_ref().err())
      .unwrap()
      .errno,
    Errno::Ebusy
  );
  assert_eq!(root.claim_driver().unwrap_err().errno, Errno::Ebusy);
  drop(drivers);
  root.claim_driver().unwrap();
}

#[test]
fn a_driver_retains_old_process_reservations_when_attaching() {
  let first = Sandbox::builder().build().unwrap();
  let second = Sandbox::builder().build().unwrap();
  let mut driver = first.root().claim_driver().unwrap();
  driver.attach(&first.root()).unwrap();
  let occupied = second.root().claim_driver().unwrap();
  assert_eq!(
    driver.attach(&second.root()).unwrap_err().errno,
    Errno::Ebusy
  );
  assert_eq!(first.root().claim_driver().unwrap_err().errno, Errno::Ebusy);
  drop(occupied);
  driver.attach(&second.root()).unwrap();
  for process in [first.root(), second.root()] {
    assert_eq!(process.claim_driver().unwrap_err().errno, Errno::Ebusy);
  }
  drop(driver);
  first.root().claim_driver().unwrap();
  second.root().claim_driver().unwrap();
}
