//! Wakers waiting for something to change, each under a key its waiter
//! holds, so a waiter that goes away takes its waker with it.

use std::collections::BTreeMap;
use std::task::Waker;

/// The wakers waiting on one thing, such as a pipe or a process's children.
///
/// A waiter registers under a key it keeps, and removes that key when it
/// stops waiting, whether it got what it waited for or was dropped, so the
/// list holds one waker for each waiter that is still waiting and never
/// grows with waiters that gave up. Waking takes every waker out; a waiter
/// that still waits registers again under the same key.
#[derive(Default)]
pub(crate) struct WaitList {
  next: u64,
  waiting: BTreeMap<u64, Waker>,
}

impl WaitList {
  /// Registers `waker` under `key`, making a key for a waiter that has
  /// none, and replacing the waker it registered before if it changed.
  pub(crate) fn register(&mut self, key: &mut Option<u64>, waker: &Waker) {
    let id = *key.get_or_insert_with(|| {
      self.next += 1;
      self.next
    });
    match self.waiting.get_mut(&id) {
      Some(current) if current.will_wake(waker) => {}
      Some(current) => waker.clone_into(current),
      None => {
        self.waiting.insert(id, waker.clone());
      }
    }
  }

  /// Removes the waker registered under `key`, if it's still here.
  pub(crate) fn remove(&mut self, key: u64) {
    self.waiting.remove(&key);
  }

  /// Takes every waker out, to wake once the caller has let go of whatever
  /// lock guards this list, so a waker never runs under it.
  #[must_use]
  pub(crate) fn take(&mut self) -> Vec<Waker> {
    std::mem::take(&mut self.waiting).into_values().collect()
  }

  /// How many waiters are registered.
  #[cfg(test)]
  pub(crate) fn len(&self) -> usize {
    self.waiting.len()
  }

  /// Whether no waiter is registered.
  #[cfg(test)]
  pub(crate) fn is_empty(&self) -> bool {
    self.waiting.is_empty()
  }
}

#[cfg(test)]
mod tests {
  use super::WaitList;
  use std::task::Waker;

  #[test]
  fn a_waiter_registers_once_under_its_key_and_removes_itself() {
    let mut list = WaitList::default();
    let mut key = None;
    list.register(&mut key, Waker::noop());
    list.register(&mut key, Waker::noop());
    assert_eq!(list.len(), 1);
    let mut other = None;
    list.register(&mut other, Waker::noop());
    assert_eq!(list.len(), 2);
    list.remove(key.expect("a key"));
    assert_eq!(list.len(), 1);
    assert_eq!(list.take().len(), 1);
    assert!(list.is_empty());
  }
}
