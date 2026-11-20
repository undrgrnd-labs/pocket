use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use pocket_abi::{Errno, SysError, SysResult, lock};

/// A byte quota shared by stores and filesystem wrappers.
#[derive(Debug, Clone)]
pub struct MemoryBudget(Arc<Budget>);

#[derive(Debug)]
struct Budget {
  limit: u64,
  used: AtomicU64,
}

impl MemoryBudget {
  /// A budget that admits at most `bytes`.
  pub fn new(bytes: u64) -> Self {
    Self(Arc::new(Budget {
      limit: bytes,
      used: AtomicU64::new(0),
    }))
  }

  /// Bytes currently reserved.
  pub fn used(&self) -> u64 {
    self.0.used.load(Ordering::Relaxed)
  }

  /// The most bytes that can be reserved.
  pub fn limit(&self) -> u64 {
    self.0.limit
  }

  /// Reserves `bytes`, or fails with `EDQUOT`.
  pub fn reserve(&self, bytes: u64) -> SysResult<MemoryReservation> {
    self.acquire(bytes)?;
    Ok(MemoryReservation {
      budget: self.clone(),
      bytes,
    })
  }

  fn acquire(&self, bytes: u64) -> SysResult<()> {
    let mut used = self.0.used.load(Ordering::Relaxed);
    loop {
      let next = used
        .checked_add(bytes)
        .filter(|next| *next <= self.0.limit)
        .ok_or_else(|| {
          SysError::new(
            Errno::Edquot,
            "the shared filesystem memory quota is exhausted",
          )
        })?;
      match self.0.used.compare_exchange_weak(
        used,
        next,
        Ordering::Relaxed,
        Ordering::Relaxed,
      ) {
        Ok(_) => return Ok(()),
        Err(current) => used = current,
      }
    }
  }
}

/// Bytes reserved from a budget until dropped.
#[derive(Debug)]
pub struct MemoryReservation {
  budget: MemoryBudget,
  bytes: u64,
}

impl MemoryReservation {
  /// Bytes this reservation holds.
  pub fn bytes(&self) -> u64 {
    self.bytes
  }

  /// Grows or shrinks the reservation; growth can fail.
  pub fn resize(&mut self, bytes: u64) -> SysResult<()> {
    if bytes > self.bytes {
      self.budget.acquire(bytes - self.bytes)?;
    } else {
      self
        .budget
        .0
        .used
        .fetch_sub(self.bytes - bytes, Ordering::Relaxed);
    }
    self.bytes = bytes;
    Ok(())
  }
}

impl Drop for MemoryReservation {
  fn drop(&mut self) {
    self.budget.0.used.fetch_sub(self.bytes, Ordering::Relaxed);
  }
}

/// A shared limit on concurrent tree saves.
#[derive(Debug, Clone)]
pub struct PersistenceLimit(Arc<Persistence>);

#[derive(Debug)]
struct Persistence {
  maximum: usize,
  active: Mutex<usize>,
  ready: Condvar,
}

impl PersistenceLimit {
  /// A limit of `maximum` saves, which must be nonzero.
  pub fn new(maximum: usize) -> SysResult<Self> {
    if maximum == 0 {
      return Err(SysError::invalid("persistence concurrency must be nonzero"));
    }
    Ok(Self(Arc::new(Persistence {
      maximum,
      active: Mutex::new(0),
      ready: Condvar::new(),
    })))
  }

  pub(crate) fn enter(&self) -> PersistencePermit {
    let mut active = lock(&self.0.active);
    while *active >= self.0.maximum {
      active = self
        .0
        .ready
        .wait(active)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
    *active += 1;
    PersistencePermit(self.clone())
  }
}

pub(crate) struct PersistencePermit(PersistenceLimit);

impl Drop for PersistencePermit {
  fn drop(&mut self) {
    *lock(&self.0.0.active) -= 1;
    self.0.0.ready.notify_one();
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn failed_resize_preserves_the_existing_reservation() {
    let budget = MemoryBudget::new(10);
    let mut first = budget.reserve(7).unwrap();
    let second = budget.reserve(3).unwrap();
    assert_eq!(first.resize(8).unwrap_err().errno, Errno::Edquot);
    assert_eq!(first.bytes(), 7);
    assert_eq!(budget.used(), 10);
    drop(second);
    first.resize(8).unwrap();
    drop(first);
    assert_eq!(budget.used(), 0);
  }

  #[test]
  fn persistence_permits_are_shared_and_returned_on_drop() {
    let limit = PersistenceLimit::new(2).unwrap();
    let running = Arc::new(AtomicU64::new(0));
    let peak = Arc::new(AtomicU64::new(0));
    let workers: Vec<_> = (0..8)
      .map(|_| {
        let (limit, running, peak) =
          (limit.clone(), Arc::clone(&running), Arc::clone(&peak));
        std::thread::spawn(move || {
          let _permit = limit.enter();
          let now = running.fetch_add(1, Ordering::SeqCst) + 1;
          peak.fetch_max(now, Ordering::SeqCst);
          std::thread::yield_now();
          running.fetch_sub(1, Ordering::SeqCst);
        })
      })
      .collect();
    for worker in workers {
      worker.join().unwrap();
    }
    assert!(peak.load(Ordering::SeqCst) <= 2);
    assert_eq!(*lock(&limit.0.active), 0);
    assert!(PersistenceLimit::new(0).is_err());
  }
}
