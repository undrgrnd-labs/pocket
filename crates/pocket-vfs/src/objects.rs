use std::collections::{BTreeSet, HashMap};
use std::fmt::Write;
use std::sync::{Arc, Mutex};

use pocket_abi::{Errno, SysError, SysResult, lock};
use sha2::{Digest, Sha256};

use crate::Op;

/// A store of immutable blobs named by their content: an object's id is the
/// [`object_id`] of its bytes, so storing the same bytes twice stores them
/// once. It is where a durable [`Memory`](crate::Memory) keeps its file
/// contents and tree records, and where a scheduler keeps the images of
/// engines it parks. The store may delete objects nothing refers to; see
/// [`pin`](Self::pin).
pub trait Objects: Send + Sync {
  /// The bytes of object `id`, or `ENOENT` if the store has none.
  fn get(&self, id: &str) -> Op<Vec<u8>>;

  /// Stores `data` and returns its id. Once it returns, the object is as
  /// durable as the store makes anything.
  fn put(&self, data: Vec<u8>) -> Op<String>;

  /// Hands out the index of a block of node ids that nobody using this store
  /// has been given or will be. A durable [`Memory`](crate::Memory) numbers
  /// the nodes it creates from a block it reserves here, a block being about
  /// a million ids, so that sandboxes or runs sharing the store never give
  /// two nodes the same id, and a node can keep its id in every version that
  /// holds it. Each call returns an index no earlier call did, and a store
  /// that outlives its process must not repeat one after a restart. The
  /// indexes need not be consecutive.
  fn reserve(&self) -> Op<u64>;

  /// Excludes imported blocks from future node ID reservations.
  fn reserve_imported(&self, blocks: BTreeSet<u64>) -> Op<()> {
    if blocks.is_empty() {
      Op::ok(())
    } else {
      Op::err(SysError::new(
        Errno::Enosys,
        "importing node ID blocks is not supported",
      ))
    }
  }

  /// Stores every one of `data` and returns their ids, in order: what
  /// [`put`](Self::put) does for each, but a store that makes writes
  /// durable can do it once for the whole batch. The default puts them one
  /// at a time.
  fn put_all(&self, data: Vec<Vec<u8>>) -> Op<Vec<String>> {
    let puts: Vec<_> = data.into_iter().map(|data| self.put(data)).collect();
    Op::later(async move {
      let mut ids = Vec::with_capacity(puts.len());
      for put in puts {
        ids.push(put.await?);
      }
      Ok(ids)
    })
  }

  /// Whether the store holds object `id` and can vouch for it, so a caller
  /// that names its objects by [`object_id`] can skip writing it again. An
  /// object this says it has counts as just written: a collection keeps it
  /// as it would one [`put`](Self::put) stored now, and it's as durable as
  /// a `put` would leave it. A store may say `false` for an object it holds
  /// but hasn't made durable itself: putting it again costs little.
  ///
  /// The default is `false`, which is right for any store.
  fn has(&self, _id: &str) -> Op<bool> {
    Op::ok(false)
  }

  fn blocking(&self) -> bool {
    false
  }

  /// Keeps object `id` from garbage collection until a matching
  /// [`unpin`](Self::unpin), although nothing durable refers to it yet: a
  /// scheduler pins the image of an engine it parks here. Pins count, so an
  /// object pinned twice needs two unpins. A store that never deletes
  /// objects, as the default assumes, has nothing to do.
  ///
  /// If the store can't make the pin durable it fails and takes no pin, and
  /// the caller must treat the object as unpinned: keep it somewhere else
  /// rather than rely on the store to keep it.
  fn pin(&self, _id: &str) -> SysResult<()> {
    Ok(())
  }

  /// Drops one [`pin`](Self::pin) on `id`.
  fn unpin(&self, _id: &str) {}
}

impl<T: Objects + ?Sized> Objects for Arc<T> {
  fn get(&self, id: &str) -> Op<Vec<u8>> {
    (**self).get(id)
  }

  fn put(&self, data: Vec<u8>) -> Op<String> {
    (**self).put(data)
  }

  fn reserve(&self) -> Op<u64> {
    (**self).reserve()
  }

  fn reserve_imported(&self, blocks: BTreeSet<u64>) -> Op<()> {
    (**self).reserve_imported(blocks)
  }

  fn put_all(&self, data: Vec<Vec<u8>>) -> Op<Vec<String>> {
    (**self).put_all(data)
  }

  fn has(&self, id: &str) -> Op<bool> {
    (**self).has(id)
  }

  fn blocking(&self) -> bool {
    (**self).blocking()
  }

  fn pin(&self, id: &str) -> SysResult<()> {
    (**self).pin(id)
  }

  fn unpin(&self, id: &str) {
    (**self).unpin(id);
  }
}

pub fn object_id(data: &[u8]) -> String {
  Sha256::digest(data)
    .iter()
    .fold(String::with_capacity(64), |mut id, byte| {
      let _ = write!(id, "{byte:02x}");
      id
    })
}

/// Checks that `id` is an [`object_id`]: 64 lowercase hex digits.
pub fn check_id(id: &str) -> SysResult<()> {
  if id.len() == 64
    && id
      .bytes()
      .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
  {
    Ok(())
  } else {
    Err(SysError::invalid(format!("{id:?} is not an object id")))
  }
}

#[derive(Debug, Clone, Default)]
pub struct MemoryObjects {
  objects: Arc<Mutex<HashMap<String, Arc<Vec<u8>>>>>,
  blocks: Arc<Mutex<(u64, BTreeSet<u64>)>>,
}

impl MemoryObjects {
  pub fn len(&self) -> usize {
    lock(&self.objects).len()
  }

  pub fn is_empty(&self) -> bool {
    self.len() == 0
  }
}

impl Objects for MemoryObjects {
  fn get(&self, id: &str) -> Op<Vec<u8>> {
    let objects = lock(&self.objects);
    Op::Ready(
      objects
        .get(id)
        .map(|data| data.as_ref().clone())
        .ok_or_else(|| SysError::not_found(format!("object {id}"))),
    )
  }

  fn put(&self, data: Vec<u8>) -> Op<String> {
    let id = object_id(&data);
    lock(&self.objects)
      .entry(id.clone())
      .or_insert_with(|| Arc::new(data));
    Op::ok(id)
  }

  fn reserve(&self) -> Op<u64> {
    let mut blocks = lock(&self.blocks);
    let (next, imported) = &mut *blocks;
    loop {
      let block = *next;
      let Some(after) = block.checked_add(1) else {
        return Op::err(SysError::new(Errno::Edquot, "node ID blocks are exhausted"));
      };
      *next = after;
      if !imported.remove(&block) {
        return Op::ok(block);
      }
    }
  }

  fn reserve_imported(&self, blocks: BTreeSet<u64>) -> Op<()> {
    let mut reservations = lock(&self.blocks);
    let (next, imported) = &mut *reservations;
    imported.extend(blocks.into_iter().filter(|block| block >= next));
    Op::ok(())
  }

  fn has(&self, id: &str) -> Op<bool> {
    let objects = lock(&self.objects);
    Op::ok(objects.contains_key(id))
  }
}
