use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};

use pocket_abi::time::Duration;
use pocket_abi::{Errno, MountCaps, Request, SysError, SysResult, block_on, lock};

use super::{Builder, Inner, Sandbox, Target};
use crate::{FsDraft, Manifest, Manifests, MountReads, MountVersion, Vfs};

/// Automatic persistence of uncommitted files.
#[derive(Debug, Clone, Copy)]
pub struct WritebackPolicy {
  /// Flush after this many accepted write bytes; zero disables.
  pub bytes: u64,
  /// Flush at this interval, even while the guest is idle.
  pub interval: Option<Duration>,
}

#[derive(Debug, Default)]
struct Signal {
  pulse: Mutex<Pulse>,
  changed: Condvar,
}

#[derive(Debug, Default)]
struct Pulse {
  attached: bool,
  stopped: bool,
  requested: u64,
  completed: u64,
}

impl Signal {
  fn request(&self) {
    lock(&self.pulse).requested += 1;
    self.changed.notify_all();
  }

  fn stop(&self) {
    lock(&self.pulse).stopped = true;
    self.changed.notify_all();
  }

  #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
  fn finish(&self, target: u64) {
    lock(&self.pulse).completed = target;
    self.changed.notify_all();
  }

  #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
  fn wait(&self, seen: u64, interval: Option<Duration>) -> Option<u64> {
    let pulse = lock(&self.pulse);
    let waiting = |pulse: &mut Pulse| !pulse.stopped && pulse.requested == seen;
    let pulse = match interval {
      Some(interval) => {
        self
          .changed
          .wait_timeout_while(pulse, interval, waiting)
          .unwrap_or_else(std::sync::PoisonError::into_inner)
          .0
      }
      None => self
        .changed
        .wait_while(pulse, waiting)
        .unwrap_or_else(std::sync::PoisonError::into_inner),
    };
    (!pulse.stopped).then_some(pulse.requested)
  }
}

/// A manual trigger that replaces the writeback interval timer.
#[derive(Debug, Clone, Default)]
pub struct WritebackTicks(Arc<Signal>);

impl WritebackTicks {
  /// Creates a trigger to pass to [`Builder::writeback_ticks`].
  pub fn new() -> Self {
    Self::default()
  }

  /// Runs one writeback pass and returns once it has finished.
  pub fn tick(&self) {
    let mut pulse = lock(&self.0.pulse);
    if !pulse.attached || pulse.stopped {
      return;
    }
    pulse.requested += 1;
    let target = pulse.requested;
    self.0.changed.notify_all();
    while pulse.completed < target && !pulse.stopped {
      pulse = self
        .0
        .changed
        .wait(pulse)
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    }
  }
}

impl Builder {
  /// Enables automatic writeback of uncommitted files.
  pub fn writeback(mut self, policy: WritebackPolicy) -> Self {
    self.writeback = Some(policy);
    self
  }

  /// Drives writeback passes from `ticks` instead of the interval.
  pub fn writeback_ticks(mut self, ticks: WritebackTicks) -> Self {
    self.writeback_ticks = Some(ticks);
    self
  }

  /// Whether to recover the latest saved uncommitted files. Default true.
  pub fn recover_filesystem(mut self, recover: bool) -> Self {
    self.recover_filesystem = recover;
    self
  }
}

impl Sandbox {
  /// Persists uncommitted files so a new sandbox can recover them.
  pub fn flush(&self) -> SysResult<()> {
    let _admission = self.root.inner.world.capture.admit()?;
    block_on(self.root.inner.flush())
  }

  /// Flushes uncommitted files, then closes every handle to this sandbox.
  pub fn flush_and_close(&self) -> SysResult<()> {
    let _capture = self.capture()?;
    if !self.in_flight().is_empty() {
      return Err(SysError::new(
        Errno::Ebusy,
        "calls are still in flight during close",
      ));
    }
    block_on(self.root.inner.flush())?;
    self.root.inner.world.capture.shut();
    Ok(())
  }

  /// The latest background writeback failure, cleared by a flush.
  pub fn writeback_error(&self) -> Option<SysError> {
    lock(&self.root.inner.world.writeback_error).clone()
  }
}

impl Inner {
  pub(super) async fn flush(&self) -> SysResult<()> {
    let _persistence = self.world.persistence.lock().await;
    self.flush_locked().await
  }

  async fn flush_locked(&self) -> SysResult<()> {
    let before = self.world.dirty_bytes.load(Ordering::Acquire);
    let mounted: Vec<_> = self
      .world
      .vfs
      .mounted()
      .into_iter()
      .filter(|(_, txn)| !txn.caps().is_transient())
      .collect();
    for (path, txn) in &mounted {
      if versioned(txn.caps()) && !txn.restores() {
        return Err(SysError::unsupported(format!(
          "{path} cannot restore uncommitted files after a sync"
        )));
      }
    }
    let head = self.world.manifests.head().await?;
    let staged = self.stage_mounts(&mounted).await?;
    let mut mounts = Vec::new();
    let mut reads = Vec::new();
    let mut changed = false;
    for ((path, txn), staged) in mounted.iter().zip(staged) {
      let base = staged
        .as_ref()
        .and_then(|stage| stage.base.clone())
        .or_else(|| txn.base());
      let current = head.as_ref().and_then(|head| head.version(path));
      if current != base.as_ref() && versioned(txn.caps()) {
        return Err(SysError::new(
          Errno::Estale,
          format!(
            "{path} moved since its files were checked out; commit or check out before syncing"
          ),
        ));
      }
      if let Some(staged) = staged {
        changed |= !staged.is_unchanged();
        if !staged.reads.is_empty() {
          reads.push(MountReads {
            path: path.clone(),
            reads: staged.reads,
          });
        }
        mounts.push(MountVersion {
          path: path.clone(),
          version: Some(staged.next),
          recovery: self.world.vfs.recovery(path),
        });
      }
    }
    if changed {
      self
        .world
        .manifests
        .save_filesystem_draft(FsDraft {
          format: FsDraft::FORMAT,
          base: head.as_ref().map(|head| head.generation),
          mounts,
          reads,
        })
        .await?;
    }
    update_bytes(&self.world.dirty_bytes, |current| {
      current.saturating_sub(before)
    });
    *lock(&self.world.writeback_error) = None;
    Ok(())
  }

  pub(super) async fn writeback_after(&self, bytes: u64) {
    let Some(policy) = self.world.writeback else {
      return;
    };
    update_bytes(&self.world.dirty_bytes, |current| {
      current.saturating_add(bytes)
    });
    if policy.bytes == 0 || self.world.dirty_bytes.load(Ordering::Acquire) < policy.bytes
    {
      return;
    }
    let Some(_persistence) = self.world.persistence.try_lock() else {
      if let Some(worker) = &*lock(&self.world.writeback_worker) {
        worker.signal.request();
      }
      return;
    };
    if let Err(error) = self.flush_locked().await {
      *lock(&self.world.writeback_error) = Some(error);
    }
  }
}

pub(super) fn write_bytes(inner: &Inner, request: &Request) -> u64 {
  match request {
    Request::WriteFile { data, .. } => data.len() as u64,
    Request::Write { fd, data, .. }
      if matches!(inner.target(*fd), Ok(Target::Node(_))) =>
    {
      data.len() as u64
    }
    _ => 0,
  }
}

pub(super) fn update_bytes(bytes: &AtomicU64, change: impl Fn(u64) -> u64) {
  let _ = bytes.try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
    Some(change(current))
  });
}

fn versioned(caps: MountCaps) -> bool {
  matches!(caps.writes, pocket_abi::Writes::Staged { .. }) && !caps.is_transient()
}

pub(super) async fn recover(
  vfs: &Vfs,
  manifests: &dyn Manifests,
  head: Option<&Manifest>,
) -> SysResult<Vec<String>> {
  let Some(draft) = manifests.filesystem_draft().await? else {
    return Ok(Vec::new());
  };
  if draft.base != head.map(|head| head.generation) {
    return Err(SysError::new(
      Errno::Estale,
      "filesystem draft belongs to another generation",
    ));
  }
  let mounted = vfs.mounted();
  vfs.validate_recovery(&draft.mounts)?;
  for mount in &draft.mounts {
    let Some((_, txn)) = mounted.iter().find(|(path, _)| *path == mount.path) else {
      continue;
    };
    if !txn.restores() {
      return Err(SysError::unsupported(format!(
        "{} cannot restore filesystem drafts",
        mount.path
      )));
    }
  }
  let mut recovered = Vec::new();
  let mut versions = Vec::new();
  for mount in &draft.mounts {
    let Some((_, txn)) = mounted.iter().find(|(path, _)| *path == mount.path) else {
      continue;
    };
    if let Some(version) = &mount.version {
      txn
        .restore(head.and_then(|head| head.version(&mount.path)), version)
        .await?;
      versions.push((mount.path.clone(), version.clone()));
    }
    if let Some(reads) = draft.reads.iter().find(|reads| reads.path == mount.path) {
      txn.restore_reads(&reads.reads).await?;
    }
    recovered.push(mount.path.clone());
  }
  manifests.staged(versions).await?;
  Ok(recovered)
}

impl Inner {
  pub(super) async fn forget_recovered(&self) -> SysResult<()> {
    let recovered = std::mem::take(&mut *lock(&self.world.filesystem_recovered));
    if recovered.is_empty() {
      return Ok(());
    }
    let head = self.world.manifests.head().await?;
    for (path, txn) in self.world.vfs.mounted() {
      if recovered.contains(&path) {
        txn
          .checkout(head.as_ref().and_then(|head| head.version(&path)))
          .await?;
      }
    }
    Ok(())
  }

  pub(super) async fn sync_flush(&self, loc: super::Loc) -> SysResult<()> {
    if !versioned(self.world.vfs.caps(loc)) {
      return Ok(());
    }
    self.flush().await
  }
}

pub(super) struct Worker {
  signal: Arc<Signal>,
}

impl Drop for Worker {
  fn drop(&mut self) {
    self.signal.stop();
  }
}

pub(super) fn start(
  inner: &Arc<Inner>,
  ticks: Option<WritebackTicks>,
) -> SysResult<Option<Worker>> {
  let policy = inner.world.writeback;
  if policy.is_none() && ticks.is_none() {
    return Ok(None);
  }
  let policy = policy.unwrap_or(WritebackPolicy {
    bytes: 0,
    interval: None,
  });
  if policy.interval.is_some_and(|interval| interval.is_zero()) {
    return Err(SysError::invalid(
      "writeback interval must be greater than zero",
    ));
  }
  if policy.bytes == 0 && policy.interval.is_none() && ticks.is_none() {
    return Ok(None);
  }
  #[cfg(all(target_family = "wasm", target_os = "unknown"))]
  {
    drop(ticks);
    Err(SysError::unsupported(
      "automatic writeback needs a native host; use flush or guest Sync explicitly",
    ))
  }

  #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
  {
    let manual = ticks.is_some();
    let signal = ticks.map_or_else(Arc::default, |ticks| ticks.0);
    lock(&signal.pulse).attached = true;
    let worker = Arc::clone(&signal);
    let weak = Arc::downgrade(inner);
    std::thread::Builder::new()
      .name("pocket-writeback".into())
      .spawn(move || {
        let mut seen = 0;
        let mut retry = false;
        loop {
          let wait = if manual {
            None
          } else if retry {
            Some(Duration::from_millis(10))
          } else {
            policy.interval
          };
          let Some(target) = worker.wait(seen, wait) else {
            break;
          };
          seen = target;
          let Some(inner) = weak.upgrade() else { break };
          let result = inner
            .world
            .capture
            .enter()
            .and_then(|_admission| block_on(inner.flush()));
          retry = result
            .as_ref()
            .is_err_and(|error| error.errno == Errno::Ebusy);
          let closed = match result {
            Err(error) if error.errno == Errno::Ebadf => true,
            Err(error) if error.errno == Errno::Ebusy => false,
            Err(error) => {
              *lock(&inner.world.writeback_error) = Some(error);
              false
            }
            Ok(()) => false,
          };
          drop(inner);
          worker.finish(seen);
          if closed {
            break;
          }
        }
        worker.stop();
      })
      .map_err(|error| SysError::io(format!("start writeback worker: {error}")))?;
    Ok(Some(Worker { signal }))
  }
}
