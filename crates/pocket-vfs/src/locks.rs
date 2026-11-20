use std::sync::{Arc, Mutex, MutexGuard, Weak};

use pocket_abi::{Errno, LockKind, SysError, SysResult, lock};

use crate::NodeId;

/// Maximum lock regions per live memory filesystem.
pub const MAX_FILE_LOCK_REGIONS: usize = 4096;

/// Locks belong to this handle until unlocked or dropped.
pub trait FileLock: std::fmt::Debug + Send + Sync {
  /// Locks `(offset, length)`; zero length extends indefinitely.
  fn lock(&mut self, kind: LockKind, range: Option<(u64, u64)>) -> SysResult<()>;
  /// Unlocks a range, or every range when omitted.
  fn unlock(&mut self, range: Option<(u64, u64)>) -> SysResult<()>;
  fn held(&self) -> bool;
}

/// An exclusive locking domain retained by its file handles.
pub trait FileLockView: std::fmt::Debug + Send + Sync {
  fn lock_handle(&self, node: NodeId) -> SysResult<Box<dyn FileLock>>;
}

#[derive(Debug, Clone, Copy)]
struct Region {
  node: NodeId,
  owner: usize,
  start: u64,
  end: u64,
  kind: LockKind,
}

#[derive(Debug, Default)]
struct State {
  regions: Vec<Region>,
  view: Weak<()>,
}

#[derive(Debug, Default)]
pub(crate) struct LockTable(Mutex<State>);

impl LockTable {
  pub(crate) fn open(self: &Arc<Self>, node: NodeId) -> SysResult<Box<dyn FileLock>> {
    let state = lock(&self.0);
    allowed(&state, None)?;
    Ok(self.handle(node, None))
  }

  fn handle(self: &Arc<Self>, node: NodeId, view: Option<Arc<()>>) -> Box<dyn FileLock> {
    Box::new(MemoryLock {
      table: Arc::clone(self),
      node,
      owner: Arc::new(()),
      view,
    })
  }

  pub(crate) fn claim(self: &Arc<Self>) -> SysResult<Arc<dyn FileLockView>> {
    let mut state = lock(&self.0);
    if state.view.strong_count() > 0 || !state.regions.is_empty() {
      return Err(SysError::new(
        Errno::Ebusy,
        "another filesystem view holds file locks",
      ));
    }
    let token = Arc::new(());
    state.view = Arc::downgrade(&token);
    Ok(Arc::new(MemoryView {
      table: Arc::clone(self),
      token,
    }))
  }

  pub(crate) fn idle(&self) -> SysResult<impl Sized + '_> {
    let state = lock(&self.0);
    if !state.regions.is_empty() {
      return Err(SysError::new(Errno::Ebusy, "the filesystem has file locks"));
    }
    Ok(state)
  }
}

#[derive(Debug)]
struct MemoryView {
  table: Arc<LockTable>,
  token: Arc<()>,
}

impl FileLockView for MemoryView {
  fn lock_handle(&self, node: NodeId) -> SysResult<Box<dyn FileLock>> {
    Ok(self.table.handle(node, Some(Arc::clone(&self.token))))
  }
}

fn allowed(state: &State, view: Option<&Arc<()>>) -> SysResult<()> {
  if state.view.strong_count() > 0
    && view.is_none_or(|view| !std::ptr::eq(state.view.as_ptr(), Arc::as_ptr(view)))
  {
    return Err(SysError::unsupported(
      "file locks belong to another filesystem view",
    ));
  }
  Ok(())
}

#[derive(Debug)]
struct MemoryLock {
  table: Arc<LockTable>,
  node: NodeId,
  owner: Arc<()>,
  view: Option<Arc<()>>,
}

impl MemoryLock {
  fn owner(&self) -> usize {
    Arc::as_ptr(&self.owner) as usize
  }

  fn state(&self) -> MutexGuard<'_, State> {
    lock(&self.table.0)
  }

  fn remove(&self, regions: &mut Vec<Region>, start: u64, end: u64) {
    let mut split = Vec::new();
    regions.retain_mut(|region| {
      if region.owner != self.owner() || region.start > end || start > region.end {
        return true;
      }
      if region.start < start {
        if region.end > end {
          split.push(Region {
            start: end + 1,
            ..*region
          });
        }
        region.end = start - 1;
        true
      } else if region.end > end {
        region.start = end + 1;
        true
      } else {
        false
      }
    });
    regions.extend(split);
  }
}

impl FileLock for MemoryLock {
  fn lock(&mut self, kind: LockKind, range: Option<(u64, u64)>) -> SysResult<()> {
    let (mut start, mut end) = bounds(range)?;
    let mut state = self.state();
    allowed(&state, self.view.as_ref())?;
    let regions = &mut state.regions;
    if regions.iter().any(|region| {
      region.node == self.node
        && region.owner != self.owner()
        && region.start <= end
        && start <= region.end
        && (kind == LockKind::Exclusive || region.kind == LockKind::Exclusive)
    }) {
      return Err(SysError::again("the file range is locked"));
    }
    let mut updated = regions.clone();
    self.remove(&mut updated, start, end);
    updated.retain(|region| {
      if region.owner == self.owner()
        && region.kind == kind
        && region.start <= end.saturating_add(1)
        && start <= region.end.saturating_add(1)
      {
        start = start.min(region.start);
        end = end.max(region.end);
        false
      } else {
        true
      }
    });
    updated.push(Region {
      node: self.node,
      owner: self.owner(),
      start,
      end,
      kind,
    });
    replace(regions, updated)
  }

  fn unlock(&mut self, range: Option<(u64, u64)>) -> SysResult<()> {
    let (start, end) = bounds(range)?;
    let mut state = self.state();
    let mut updated = state.regions.clone();
    self.remove(&mut updated, start, end);
    replace(&mut state.regions, updated)
  }

  fn held(&self) -> bool {
    self
      .state()
      .regions
      .iter()
      .any(|region| region.owner == self.owner())
  }
}

impl Drop for MemoryLock {
  fn drop(&mut self) {
    self
      .state()
      .regions
      .retain(|region| region.owner != self.owner());
  }
}

fn bounds(range: Option<(u64, u64)>) -> SysResult<(u64, u64)> {
  match range {
    None => Ok((0, u64::MAX)),
    Some((start, 0)) => Ok((start, u64::MAX)),
    Some((start, len)) => start
      .checked_add(len - 1)
      .map(|end| (start, end))
      .ok_or_else(|| SysError::invalid("the lock range overflows")),
  }
}

fn replace(regions: &mut Vec<Region>, updated: Vec<Region>) -> SysResult<()> {
  if updated.len() > MAX_FILE_LOCK_REGIONS {
    return Err(SysError::new(Errno::Enomem, "too many file lock regions"));
  }
  *regions = updated;
  Ok(())
}
