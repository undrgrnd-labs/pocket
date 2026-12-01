use std::any::Any;
use std::collections::BTreeMap;
use std::sync::Arc;

use pocket_abi::SysResult;
use pocket_vfs::Objects;

use crate::manifest::{Manifests, MemoryManifests, Promotion, Retention};

pub trait Log: Manifests + Any {
  fn durable(&self) -> bool;

  fn fork(&self, context: &str) -> SysResult<Arc<dyn Log>>;

  fn fork_at(&self, context: &str, generation: u64) -> SysResult<Arc<dyn Log>>;

  /// Fails with `EINVAL` if `child` is another store's log.
  fn promote_over(&self, child: &dyn Log, own: Option<&str>) -> SysResult<Promotion>;

  /// Oldest first.
  fn generations(&self) -> SysResult<Vec<u64>>;

  fn keep(&self, name: &str, generation: u64) -> SysResult<()>;

  /// Atomically pins a generation, preserving an existing unambiguous alias.
  fn keep_alias(&self, name: &str, alias: &str, generation: u64) -> SysResult<String> {
    if name != alias && self.handles()?.contains_key(alias) {
      return Err(pocket_abi::SysError::unsupported(
        "alias-aware handle replacement",
      ));
    }
    self.keep(name, generation)?;
    Ok(name.to_owned())
  }

  fn release(&self, name: &str) -> SysResult<()>;

  /// Releases a handle only while it pins the expected generation.
  fn release_at(&self, name: &str, generation: u64) -> SysResult<()>;

  fn handles(&self) -> SysResult<BTreeMap<String, u64>>;

  fn prune(&self, retention: Retention) -> SysResult<Vec<u64>>;

  fn parent(&self) -> SysResult<Option<String>>;

  fn origin(&self) -> SysResult<Option<u64>>;

  /// Keeps handles `keep` names, or fails with `EBUSY` if it can't.
  fn delete_except(&self, keep: &dyn Fn(&str) -> bool) -> SysResult<()>;

  /// Whether [`delete_except`](Self::delete_except) can keep handles.
  fn keeps_on_delete(&self) -> bool;
}

/// What a collection did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Collected {
  /// Objects left in the store: the reachable ones and the unreachable ones
  /// still inside the grace period.
  pub kept: u64,
  /// Unreachable objects deleted.
  pub removed: u64,
  /// Abandoned temporary files deleted.
  pub temporaries: u64,
  /// Bytes freed by both.
  pub freed: u64,
  /// Leases whose processes had died, deleted.
  pub leases: u64,
  /// The contexts, by name and in order, holding a record this version
  /// can't read in full: a format it doesn't know, fields it doesn't, or
  /// JSON that doesn't read as the record it should be, as a newer version
  /// may write. The collection kept every object such a record names by its
  /// id, and what those reach, rather than fail for every context. Collect
  /// with the newer version to read them properly.
  pub newer: Vec<String>,
}

pub trait DurableStore: Send + Sync {
  fn objects(&self) -> Arc<dyn Objects>;

  fn log(&self, context: &str) -> SysResult<Arc<dyn Log>>;

  fn collect(&self) -> SysResult<Collected>;
}

pub(crate) fn foreign() -> pocket_abi::SysError {
  pocket_abi::SysError::invalid("logs of different stores can't promote into each other")
}

impl Log for MemoryManifests {
  fn durable(&self) -> bool {
    false
  }

  fn fork(&self, context: &str) -> SysResult<Arc<dyn Log>> {
    Ok(Arc::new(MemoryManifests::fork(self, context)))
  }

  fn fork_at(&self, context: &str, generation: u64) -> SysResult<Arc<dyn Log>> {
    Ok(Arc::new(MemoryManifests::fork_at(
      self, context, generation,
    )?))
  }

  fn promote_over(&self, child: &dyn Log, own: Option<&str>) -> SysResult<Promotion> {
    let child = (child as &dyn Any)
      .downcast_ref::<Self>()
      .ok_or_else(foreign)?;
    MemoryManifests::promote_over(self, child, own)
  }

  fn generations(&self) -> SysResult<Vec<u64>> {
    Ok(
      MemoryManifests::generations(self)
        .iter()
        .map(|manifest| manifest.generation)
        .collect(),
    )
  }

  fn keep(&self, name: &str, generation: u64) -> SysResult<()> {
    MemoryManifests::keep(self, name, generation)
  }

  fn keep_alias(&self, name: &str, alias: &str, generation: u64) -> SysResult<String> {
    MemoryManifests::keep_alias(self, name, alias, generation)
  }

  fn release(&self, name: &str) -> SysResult<()> {
    MemoryManifests::release(self, name)
  }

  fn release_at(&self, name: &str, generation: u64) -> SysResult<()> {
    MemoryManifests::release_at(self, name, generation)
  }

  fn handles(&self) -> SysResult<BTreeMap<String, u64>> {
    Ok(MemoryManifests::handles(self))
  }

  fn prune(&self, retention: Retention) -> SysResult<Vec<u64>> {
    Ok(MemoryManifests::prune(self, retention))
  }

  fn parent(&self) -> SysResult<Option<String>> {
    Ok(MemoryManifests::parent(self))
  }

  fn origin(&self) -> SysResult<Option<u64>> {
    Ok(MemoryManifests::origin(self))
  }

  fn delete_except(&self, keep: &dyn Fn(&str) -> bool) -> SysResult<()> {
    MemoryManifests::delete_except(self, keep);
    Ok(())
  }

  fn keeps_on_delete(&self) -> bool {
    true
  }
}
