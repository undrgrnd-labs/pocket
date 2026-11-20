use std::sync::{Mutex, MutexGuard, PoisonError};

/// Locks `mutex`, taking the guard back from a poisoned one. Every lock in
/// pocket guards state that is consistent between operations, so a panic in
/// another thread leaves nothing to clean up and must not cascade.
pub fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
  mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
