//! Values the host keeps on a guest's behalf, each charged to a [`Budget`]
//! for what it actually takes in memory.

use std::borrow::Cow;
use std::collections::BTreeMap;
use std::fmt;
use std::ops::Deref;

use pocket_abi::{
  AttrTarget, Body, DirEntry, Errno, Metadata, MountInfo, PathRef, Reply, Request,
  SysError, SysResult, ToolDescriptor,
};
use serde_json::Value;

use crate::{Budget, Charge};

/// The bytes a value's own heap allocations take, measured from what they
/// hold room for (a `String`'s or a `Vec`'s capacity, not its length), and
/// counting each element's allocations in turn. The value's inline size,
/// `size_of`, isn't included: whatever holds the value counts that.
///
/// A `serde_json` object is a `BTreeMap`, whose nodes aren't visible from
/// outside, so it counts each entry at half again its key's and value's
/// inline size, for the room a node keeps spare.
pub trait HeapSize {
  fn heap_size(&self) -> usize;
}

/// Something the host keeps on a guest's behalf, with a [`Charge`] against a
/// [`Budget`] for the bytes it takes: its inline size and its
/// [heap size](HeapSize), as measured when it's made.
///
/// Every value that came from a guest or the network and that the host
/// holds for longer than one call into it is held in one of these. Making
/// one charges the budget ([`new`](Self::new), refused with `EAGAIN` past
/// the limit, or [`kept`](Self::kept), for bytes already here), dropping it
/// gives the bytes back, and moving it moves the charge. It can only be
/// read through [`Deref`]: a change goes through a method that measures it
/// again, and growing a buffer of bytes charges the growth before
/// allocating it ([`extend_from_slice`](VmBuffer::extend_from_slice)).
pub struct VmBuffer<T: HeapSize> {
  value: T,
  charge: Charge,
}

/// Bytes the host keeps on a guest's behalf.
pub type VmBytes = VmBuffer<Vec<u8>>;

fn measure<T: HeapSize>(value: &T) -> usize {
  size_of::<T>().saturating_add(value.heap_size())
}

impl<T: HeapSize> VmBuffer<T> {
  /// `value`, charged to `budget`, or `EAGAIN` if the budget has no room
  /// for it; the value is dropped then.
  pub fn new(budget: &Budget, value: T) -> SysResult<Self> {
    let charge = budget.take(measure(&value))?;
    Ok(Self { value, charge })
  }

  /// `value`, charged to `budget` whatever its limit, for bytes the host
  /// has already and refusing wouldn't free: a reply that arrived, what a
  /// draft brought back, or a copy the host made of something it admitted.
  /// What's past the limit refuses the next [`new`](Self::new) charge
  /// instead.
  pub fn kept(budget: &Budget, value: T) -> Self {
    let mut charge = budget.charge();
    charge.set(measure(&value));
    Self { value, charge }
  }

  /// `value`, held by `charge`, room set aside for it before it was read,
  /// made to hold the value's measured size whatever the limit, since the
  /// bytes are here.
  pub fn reserved(mut charge: Charge, value: T) -> Self {
    charge.set(measure(&value));
    Self { value, charge }
  }

  /// `value`, held against nothing: for values that aren't kept for a guest,
  /// such as what the host fetches for itself.
  pub fn unbudgeted(value: T) -> Self {
    Self::kept(&Budget::unlimited(), value)
  }

  /// The bytes this holds against its budget.
  pub fn size(&self) -> usize {
    self.charge.size()
  }

  /// Whether this is charged to `budget` itself; see [`Budget::holds`].
  pub fn charged_to(&self, budget: &Budget) -> bool {
    budget.holds(&self.charge)
  }

  /// Changes the value with `change` and charges what it takes now,
  /// whatever the limit, since the change has been made. For changes that
  /// rewrite in place rather than grow.
  pub fn update<R>(&mut self, change: impl FnOnce(&mut T) -> R) -> R {
    let result = change(&mut self.value);
    self.charge.set(measure(&self.value));
    result
  }

  /// The value `change` makes of this one, which keeps its charge, measured
  /// again whatever the limit: for turning a value into another that holds
  /// the same allocations.
  pub fn map<U: HeapSize>(self, change: impl FnOnce(T) -> U) -> VmBuffer<U> {
    let Self { value, charge } = self;
    VmBuffer::reserved(charge, change(value))
  }

  /// This value, charged to `budget` instead, whatever its limit.
  pub fn move_to(self, budget: &Budget) -> Self {
    Self::kept(budget, self.value)
  }

  /// The value, which the budget no longer counts: for handing it on to
  /// what holds it under a budget of its own, or to the guest.
  pub fn into_inner(self) -> T {
    self.value
  }

  /// Appends `bytes` to the bytes `select` picks out of the value,
  /// charging the room they grow to first, or refusing with `EAGAIN`, and
  /// adding nothing, if the budget hasn't it.
  pub fn extend_within(
    &mut self,
    select: impl Fn(&mut T) -> &mut Vec<u8>,
    bytes: &[u8],
  ) -> SysResult<()> {
    let target = select(&mut self.value);
    let needed = target.len().saturating_add(bytes.len());
    if needed > target.capacity() {
      let capacity = needed.max(target.capacity().saturating_mul(2));
      let more = capacity - target.capacity();
      self.charge.grow(more)?;
      let target = select(&mut self.value);
      if let Err(error) = target.try_reserve_exact(capacity - target.len()) {
        self.charge.set(measure(&self.value));
        return Err(SysError::new(Errno::Enomem, error.to_string()));
      }
    }
    select(&mut self.value).extend_from_slice(bytes);
    self.charge.set(measure(&self.value));
    Ok(())
  }
}

impl VmBuffer<Vec<u8>> {
  /// An empty buffer charged to `budget`.
  pub fn empty(budget: &Budget) -> Self {
    Self::kept(budget, Vec::new())
  }

  /// Appends `bytes`, charging the room the buffer grows to first, or
  /// refusing with `EAGAIN`, and adding nothing, if the budget hasn't it.
  pub fn extend_from_slice(&mut self, bytes: &[u8]) -> SysResult<()> {
    self.extend_within(|bytes| bytes, bytes)
  }
}

impl<T: HeapSize> Deref for VmBuffer<T> {
  type Target = T;

  fn deref(&self) -> &T {
    &self.value
  }
}

impl<T: HeapSize + PartialEq<U>, U> PartialEq<U> for VmBuffer<T> {
  fn eq(&self, other: &U) -> bool {
    self.value == *other
  }
}

impl<T: HeapSize + Default> Default for VmBuffer<T> {
  fn default() -> Self {
    Self::unbudgeted(T::default())
  }
}

impl<T: HeapSize + fmt::Debug> fmt::Debug for VmBuffer<T> {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    self.value.fmt(formatter)
  }
}

macro_rules! no_heap {
  ($($type:ty),* $(,)?) => {
    $(impl HeapSize for $type {
      fn heap_size(&self) -> usize {
        0
      }
    })*
  };
}

no_heap!(
  (),
  bool,
  u8,
  u16,
  u32,
  u64,
  usize,
  i32,
  i64,
  pocket_abi::Effect,
  pocket_abi::Timestamp,
  pocket_abi::Stdio,
  pocket_abi::Interest,
  pocket_abi::ExitStatus,
  Errno,
);

impl HeapSize for String {
  fn heap_size(&self) -> usize {
    self.capacity()
  }
}

impl HeapSize for str {
  fn heap_size(&self) -> usize {
    0
  }
}

impl HeapSize for Cow<'_, str> {
  fn heap_size(&self) -> usize {
    match self {
      Cow::Borrowed(_) => 0,
      Cow::Owned(text) => text.capacity(),
    }
  }
}

impl<T: HeapSize> HeapSize for Vec<T> {
  fn heap_size(&self) -> usize {
    self.iter().map(HeapSize::heap_size).fold(
      self.capacity().saturating_mul(size_of::<T>()),
      usize::saturating_add,
    )
  }
}

impl<T: HeapSize, const N: usize> HeapSize for [T; N] {
  fn heap_size(&self) -> usize {
    self
      .iter()
      .map(HeapSize::heap_size)
      .fold(0, usize::saturating_add)
  }
}

impl<T: HeapSize> HeapSize for Option<T> {
  fn heap_size(&self) -> usize {
    self.as_ref().map_or(0, HeapSize::heap_size)
  }
}

impl<T: HeapSize> HeapSize for Box<T> {
  fn heap_size(&self) -> usize {
    size_of::<T>().saturating_add((**self).heap_size())
  }
}

impl<A: HeapSize, B: HeapSize> HeapSize for (A, B) {
  fn heap_size(&self) -> usize {
    self.0.heap_size().saturating_add(self.1.heap_size())
  }
}

impl<T: HeapSize, E: HeapSize> HeapSize for Result<T, E> {
  fn heap_size(&self) -> usize {
    match self {
      Ok(value) => value.heap_size(),
      Err(error) => error.heap_size(),
    }
  }
}

impl<K: HeapSize, V: HeapSize> HeapSize for BTreeMap<K, V> {
  fn heap_size(&self) -> usize {
    map_entries::<K, V>(self.len()).saturating_add(
      self
        .iter()
        .map(|(key, value)| key.heap_size() + value.heap_size())
        .sum(),
    )
  }
}

/// What `entries` entries of a `BTreeMap` from `K` to `V` take in its
/// nodes, with the half again a node keeps spare.
fn map_entries<K, V>(entries: usize) -> usize {
  entries
    .saturating_mul(size_of::<K>() + size_of::<V>())
    .saturating_mul(3)
    / 2
}

impl HeapSize for Value {
  fn heap_size(&self) -> usize {
    // Walked without recursing, so a value however deep can't overflow the
    // stack.
    let mut bytes = 0_usize;
    let mut stack = vec![self];
    while let Some(value) = stack.pop() {
      bytes = bytes.saturating_add(match value {
        Value::Null | Value::Bool(_) | Value::Number(_) => 0,
        Value::String(text) => text.capacity(),
        Value::Array(items) => {
          stack.extend(items);
          items.capacity().saturating_mul(size_of::<Value>())
        }
        Value::Object(map) => {
          stack.extend(map.values());
          map.keys().map(String::capacity).fold(
            map_entries::<String, Value>(map.len()),
            usize::saturating_add,
          )
        }
      });
    }
    bytes
  }
}

impl HeapSize for SysError {
  fn heap_size(&self) -> usize {
    self.message.capacity().saturating_add(
      self
        .transaction
        .as_ref()
        .map_or(0, |outcome| size_of_val(&**outcome)),
    )
  }
}

impl HeapSize for PathRef {
  fn heap_size(&self) -> usize {
    self.path.heap_size()
  }
}

impl HeapSize for Body {
  fn heap_size(&self) -> usize {
    match self {
      Self::Bytes(bytes) => bytes.heap_size(),
      Self::Empty | Self::Stream => 0,
    }
  }
}

impl HeapSize for AttrTarget {
  fn heap_size(&self) -> usize {
    match self {
      Self::Path { path, .. } => path.heap_size(),
      Self::Fd(_) => 0,
    }
  }
}

impl HeapSize for Request {
  fn heap_size(&self) -> usize {
    match self {
      Self::Cancel { .. }
      | Self::Mounts
      | Self::Close { .. }
      | Self::Read { .. }
      | Self::Seek { .. }
      | Self::Fstat { .. }
      | Self::Sync { .. }
      | Self::Dup { .. }
      | Self::Pipe
      | Self::Shutdown { .. }
      | Self::Lock { .. }
      | Self::Unlock { .. }
      | Self::FetchHead { .. }
      | Self::Now { .. }
      | Self::Sleep { .. }
      | Self::Random { .. }
      | Self::Args
      | Self::Environ
      | Self::Cwd
      | Self::Umask { .. }
      | Self::Wait { .. }
      | Self::Kill { .. }
      | Self::Exit { .. }
      | Self::Yield => 0,
      Self::Stat { path, .. }
      | Self::Readdir {
        path, cursor: None, ..
      }
      | Self::Mkdir { path, .. }
      | Self::Remove { path, .. }
      | Self::Readlink { path }
      | Self::Access { path, .. }
      | Self::ReadFile { path, .. }
      | Self::Watch { path, .. }
      | Self::Open { path, .. }
      | Self::Chdir { path } => path.heap_size(),
      Self::Readdir {
        path,
        cursor: Some(cursor),
        ..
      } => path.heap_size() + cursor.heap_size(),
      Self::Rename { from, to, .. } | Self::Copy { from, to, .. } => {
        from.heap_size() + to.heap_size()
      }
      Self::Link { existing, new } => existing.heap_size() + new.heap_size(),
      Self::Symlink { target, path } => target.heap_size() + path.heap_size(),
      Self::SetAttr { target, .. } => target.heap_size(),
      Self::WriteFile { path, data, .. } => path.heap_size() + data.heap_size(),
      Self::Control { path, name, value } => {
        path.heap_size() + name.heap_size() + value.heap_size()
      }
      Self::Write { data, .. } => data.heap_size(),
      Self::Poll { interests, .. } => interests.heap_size(),
      Self::Fetch {
        method,
        url,
        headers,
        body,
        ..
      } => method.heap_size() + url.heap_size() + headers.heap_size() + body.heap_size(),
      Self::Spawn {
        program,
        args,
        env,
        cwd,
        stdio,
        fds,
      } => {
        program.heap_size()
          + args.heap_size()
          + env.heap_size()
          + cwd.heap_size()
          + stdio.heap_size()
          + fds.heap_size()
      }
      Self::Call {
        name, arguments, ..
      } => name.heap_size() + arguments.heap_size(),
      Self::List { namespace } => namespace.heap_size(),
    }
  }
}

impl HeapSize for Metadata {
  fn heap_size(&self) -> usize {
    self.version.heap_size()
  }
}

impl HeapSize for DirEntry {
  fn heap_size(&self) -> usize {
    self.name.heap_size()
  }
}

impl HeapSize for MountInfo {
  fn heap_size(&self) -> usize {
    self.path.heap_size()
  }
}

impl HeapSize for ToolDescriptor {
  fn heap_size(&self) -> usize {
    self.name.heap_size()
      + self.description.heap_size()
      + self.input_schema.heap_size()
      + self.output_schema.heap_size()
      + self.effects.heap_size()
  }
}

impl HeapSize for Reply {
  fn heap_size(&self) -> usize {
    match self {
      Self::Unit
      | Self::Count(_)
      | Self::Fd(_)
      | Self::Pipe { .. }
      | Self::Time(_)
      | Self::Mask(_)
      | Self::Pid(_)
      | Self::Spawned { .. }
      | Self::Waited(_) => 0,
      Self::Metadata(metadata) => metadata.heap_size(),
      Self::Entries { entries, next } => entries.heap_size() + next.heap_size(),
      Self::Path(path) => path.heap_size(),
      Self::Bytes(bytes) => bytes.heap_size(),
      Self::Ready(ready) => ready.heap_size(),
      Self::Mounts(mounts) => mounts.heap_size(),
      Self::Response { headers, body, .. } => headers.heap_size() + body.heap_size(),
      Self::Head { headers, .. } | Self::Pairs(headers) => headers.heap_size(),
      Self::Strings(strings) => strings.heap_size(),
      Self::Json(value) => value.heap_size(),
      Self::Tools(tools) => tools.heap_size(),
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_buffer_is_charged_its_capacity_and_gives_it_back_when_dropped() {
    let budget = Budget::new("process", 1 << 20);
    let mut bytes = Vec::with_capacity(1000);
    bytes.push(1_u8);
    let buffer = VmBuffer::new(&budget, bytes).unwrap();
    assert_eq!(budget.used(), size_of::<Vec<u8>>() + 1000);
    assert_eq!(buffer.size(), budget.used());
    drop(buffer);
    assert_eq!(budget.used(), 0);
  }

  #[test]
  fn empty_strings_are_charged_for_the_room_they_take_in_their_vec() {
    let budget = Budget::new("process", usize::MAX);
    let pairs = vec![(String::new(), String::new()); 1000];
    let held = VmBuffer::new(&budget, pairs).unwrap();
    assert!(held.size() >= 1000 * size_of::<(String, String)>());
  }

  #[test]
  fn past_the_limit_a_new_buffer_is_refused_and_a_kept_one_counted() {
    let budget = Budget::new("process", 100);
    let _first = VmBuffer::new(&budget, vec![0_u8; 50]).unwrap();
    let error = VmBuffer::new(&budget, vec![0_u8; 50]).unwrap_err();
    assert_eq!(error.errno, Errno::Eagain);
    let used = budget.used();
    let kept = VmBuffer::kept(&budget, vec![0_u8; 50]);
    assert_eq!(budget.used(), used + kept.size());
  }

  #[test]
  fn growing_bytes_charges_the_growth_before_allocating_it() {
    let budget = Budget::new("process", 1000);
    let _other = budget.take(1).unwrap();
    let mut bytes = VmBuffer::empty(&budget);
    bytes.extend_from_slice(&[0; 400]).unwrap();
    assert!(bytes.capacity() >= 400);
    assert_eq!(bytes.size(), size_of::<Vec<u8>>() + bytes.capacity());
    let error = bytes.extend_from_slice(&[0; 600]).unwrap_err();
    assert_eq!(error.errno, Errno::Eagain);
    assert_eq!(bytes.len(), 400, "nothing is added");
    assert_eq!(budget.used(), 1 + bytes.size());
  }

  #[test]
  fn a_mapped_buffer_keeps_its_charge_and_a_moved_one_changes_budget() {
    let first = Budget::new("first", 1 << 20);
    let second = Budget::new("second", 1 << 20);
    let buffer = VmBuffer::new(&first, "text".to_owned()).unwrap();
    let wrapped = buffer.map(Some);
    assert!(wrapped.charged_to(&first));
    let moved = wrapped.move_to(&second);
    assert_eq!(first.used(), 0);
    assert_eq!(second.used(), moved.size());
    assert_eq!(moved.into_inner().as_deref(), Some("text"));
    assert_eq!(second.used(), 0);
  }

  #[test]
  fn json_is_measured_by_its_elements() {
    let empty = Value::Array(vec![Value::Null; 100]);
    assert!(empty.heap_size() >= 100 * size_of::<Value>());
    let deep = (0..1000).fold(Value::Null, |inner, _| Value::Array(vec![inner]));
    assert!(deep.heap_size() >= 1000 * size_of::<Value>());
  }
}
