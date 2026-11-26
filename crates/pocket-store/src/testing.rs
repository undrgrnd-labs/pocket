//! Failures and pauses for tests to put into a [`DirStore`]: a real disk
//! can't be made to fail a sync on demand, and a collection runs too quickly
//! to interleave other work with by timing alone.
//!
//! Faults are per process and pauses per thread. Nothing here does anything
//! until a test asks it to.

use std::cell::RefCell;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use pocket_abi::{SysError, SysResult, lock};

use crate::{DirManifests, DirStore};

/// Paths under which a sync fails, the paths whose syncs are being watched,
/// and the watched paths synced so far.
static FAILING: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static WATCHED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
static SYNCED: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

thread_local! {
  static AFTER_LEASES: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::new(None);
}

pub(crate) fn sync(path: &Path) -> SysResult<()> {
  if lock(&FAILING).iter().any(|prefix| path.starts_with(prefix)) {
    return Err(SysError::io(format!(
      "{}: injected sync failure",
      path.display()
    )));
  }
  if lock(&WATCHED).iter().any(|watched| watched == path) {
    lock(&SYNCED).push(path.to_owned());
  }
  Ok(())
}

/// Makes syncs under `prefix` fail with `EIO` until [`heal`] is called with
/// it.
pub fn fail(prefix: &Path) {
  lock(&FAILING).push(prefix.to_owned());
}

/// Lets syncs under `prefix` succeed again.
pub fn heal(prefix: &Path) {
  lock(&FAILING).retain(|failing| failing != prefix);
}

/// Starts recording syncs of `path` afresh, for [`synced`].
pub fn watch(path: &Path) {
  lock(&WATCHED).push(path.to_owned());
  lock(&SYNCED).retain(|synced| synced != path);
}

/// Whether `path` has been synced since [`watch`] was last called on it.
pub fn synced(path: &Path) -> bool {
  lock(&SYNCED).iter().any(|synced| synced == path)
}

/// Runs `hook` once, the next time a collection on this thread has read the
/// leases and not yet the logs or the draft slots.
pub fn set_after_leases(hook: impl FnOnce() + 'static) {
  AFTER_LEASES.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
}

pub(crate) fn after_leases() {
  if let Some(hook) = AFTER_LEASES.with(|slot| slot.borrow_mut().take()) {
    hook();
  }
}

/// Where `store` keeps object `id`.
pub fn object_path(store: &DirStore, id: &str) -> PathBuf {
  store.object(id)
}

/// The directory `log` keeps its generations in.
pub fn generations_dir(log: &DirManifests) -> PathBuf {
  log.generations_dir()
}

/// The file `log` keeps its filesystem draft in.
pub fn filesystem_draft_path(log: &DirManifests) -> PathBuf {
  log.filesystem_draft_path()
}
