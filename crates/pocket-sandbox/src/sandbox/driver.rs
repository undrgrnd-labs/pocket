use std::sync::{Arc, Weak};

use pocket_abi::{Errno, SysError, SysResult, lock};

use super::{Inner, Process, SandboxId};

/// Exclusive process ownership until the program ends or is dropped.
#[derive(Debug)]
pub struct ProcessDriver {
  identity: Arc<()>,
  origin: SandboxId,
  processes: Vec<Weak<Inner>>,
}

impl ProcessDriver {
  /// The original sandbox identity, unchanged across rebuilt processes.
  pub fn origin(&self) -> SandboxId {
    self.origin.clone()
  }

  /// Reserves another process while retaining previously owned live processes.
  pub fn attach(&mut self, process: &Process) -> SysResult<()> {
    let identity = Arc::downgrade(&self.identity);
    let mut driver = lock(&process.inner.driver);
    if let Some(owned) = driver.as_ref() {
      return if owned.ptr_eq(&identity) {
        Ok(())
      } else {
        Err(SysError::new(
          Errno::Ebusy,
          format!("process {} already has a driver", process.inner.pid),
        ))
      };
    }
    *driver = Some(identity);
    self.processes.retain(|process| process.strong_count() > 0);
    self.processes.push(Arc::downgrade(&process.inner));
    Ok(())
  }
}

impl Drop for ProcessDriver {
  fn drop(&mut self) {
    for inner in self.processes.iter().filter_map(Weak::upgrade) {
      let process = Process::owned(inner);
      process.abandon();
      *lock(&process.inner.driver) = None;
    }
  }
}

impl Process {
  /// Reserves this process for one program until its driver drops.
  pub fn claim_driver(&self) -> SysResult<ProcessDriver> {
    let mut driver = ProcessDriver {
      identity: Arc::new(()),
      origin: SandboxId(Arc::downgrade(&self.inner)),
      processes: Vec::new(),
    };
    driver.attach(self)?;
    Ok(driver)
  }
}
