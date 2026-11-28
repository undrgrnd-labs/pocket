use std::collections::BTreeSet;

use pocket_abi::{SysError, SysResult};
use pocket_vfs::{MemoryStore, PageTable, check_id};

use crate::manifest::{Draft, Manifest};

/// Reads objects for [`Reachable`].
pub trait Stored {
  fn object(&self, id: &str) -> SysResult<Option<Vec<u8>>>;

  fn prefix(&self, id: &str, len: usize) -> SysResult<Option<Vec<u8>>>;
}

/// The objects a collection has found reachable so far.
#[derive(Debug, Default)]
pub struct Reachable {
  pub objects: BTreeSet<String>,
  /// Tree records already walked.
  trees: BTreeSet<String>,
  /// Engine images already walked.
  images: BTreeSet<String>,
  /// Generations already marked.
  pub generations: BTreeSet<(String, u64)>,
}

impl Reachable {
  /// Marks what `manifest`, a generation of `context`, refers to: each
  /// mount's tree record and the file objects in it, and its engine images.
  pub fn mark(
    &mut self,
    store: &dyn Stored,
    context: &str,
    manifest: &Manifest,
  ) -> SysResult<()> {
    let generation = manifest.generation;
    self.generations.insert((context.to_owned(), generation));
    for mount in &manifest.mounts {
      let Some(pocket_vfs::Version(id)) = &mount.version else {
        continue;
      };
      self.tree(store, id, || {
        format!(
          "context {context} generation {generation} mounts {id} at {}",
          mount.path
        )
      })?;
    }
    for image in &manifest.images {
      self.image(store, &image.memory, || {
        format!(
          "context {context} generation {generation} has image {} for pid {}",
          image.memory, image.pid
        )
      })?;
    }
    Ok(())
  }

  /// Marks what `context`'s draft keeps: its mount versions and engine
  /// images. Its base generation is in the log, which a prune keeps it in.
  pub fn draft(
    &mut self,
    store: &dyn Stored,
    context: &str,
    draft: &Draft,
  ) -> SysResult<()> {
    for mount in &draft.mounts {
      let Some(pocket_vfs::Version(id)) = &mount.version else {
        continue;
      };
      self.tree(store, id, || {
        format!("context {context}'s draft mounts {id} at {}", mount.path)
      })?;
    }
    for image in &draft.images {
      self.image(store, &image.memory, || {
        format!(
          "context {context}'s draft has image {} for pid {}",
          image.memory, image.pid
        )
      })?;
    }
    Ok(())
  }

  /// Marks engine image `id` and, if it's a [`PageTable`], the pages it
  /// refers to. An image stored as one blob refers to nothing else, and is
  /// told apart by its first bytes, so only a page table is read whole.
  /// `describe` says where it came from, for an error.
  pub fn image(
    &mut self,
    store: &dyn Stored,
    id: &str,
    describe: impl FnOnce() -> String,
  ) -> SysResult<()> {
    self.objects.insert(id.to_owned());
    if check_id(id).is_err() || !self.images.insert(id.to_owned()) {
      return Ok(());
    }
    let Some(prefix) = store.prefix(id, pocket_vfs::pages::MAGIC.len())? else {
      return Ok(());
    };
    if !PageTable::is_page_table(&prefix) {
      return Ok(());
    }
    let Some(record) = store.object(id)? else {
      return Ok(());
    };
    let pages = PageTable::references(&record)
      .map_err(|error| SysError::io(format!("{}: {error}", describe())))?;
    self.objects.extend(pages.into_iter().flatten());
    Ok(())
  }

  /// Marks every object that `data`, a JSON record this version can't read
  /// in full, names anywhere in it by its id, a string
  /// [`check_id`] takes, along with what each reaches as a tree record or a
  /// page table. It reads nothing else of the record, so it keeps whatever
  /// a newer format refers to by id, wherever it puts it. An id that names
  /// no object here is skipped, and an object that doesn't read as either
  /// kind is kept by itself. `describe` says where `data` came from, for an
  /// error.
  pub fn named(
    &mut self,
    store: &dyn Stored,
    data: &[u8],
    describe: impl Fn() -> String,
  ) -> SysResult<()> {
    let value: serde_json::Value = serde_json::from_slice(data)
      .map_err(|error| SysError::io(format!("{}: {error}", describe())))?;
    let mut ids = BTreeSet::new();
    ids_in(&value, &mut ids);
    for id in ids {
      let Some(prefix) = store.prefix(&id, pocket_vfs::pages::MAGIC.len())? else {
        continue;
      };
      if PageTable::is_page_table(&prefix) {
        self.image(store, &id, &describe)?;
        continue;
      }
      // A tree record is JSON; anything else stands alone.
      if prefix.first() == Some(&b'{')
        && let Some(record) = store.object(&id)?
        && let Ok(Some(_)) = MemoryStore::metadata_references(&record)
      {
        self.tree(store, &id, &describe)?;
      } else {
        self.objects.insert(id);
      }
    }
    Ok(())
  }

  /// Marks the mount version `id`, if it's a tree record in `store`, and the
  /// file objects it refers to. `describe` says where it came from, for an
  /// error.
  pub fn tree(
    &mut self,
    store: &dyn Stored,
    id: &str,
    describe: impl FnOnce() -> String,
  ) -> SysResult<()> {
    if check_id(id).is_err() {
      return Ok(());
    }
    let description = describe();
    let mut pending = vec![(id.to_owned(), true)];
    while let Some((id, root)) = pending.pop() {
      if !self.trees.insert(id.clone()) {
        continue;
      }
      let record = match store.object(&id)? {
        Some(record) => record,
        None if root => continue,
        None => return Err(SysError::not_found(format!("{description}: object {id}"))),
      };
      let (pages, files) = MemoryStore::metadata_references(&record)
        .map_err(|error| SysError::io(format!("{description}: {error}")))?
        .ok_or_else(|| SysError::io(format!("{description}: not a tree record")))?;
      self.objects.insert(id);
      self.objects.extend(files);
      pending.extend(pages.into_iter().map(|page| (page, false)));
    }
    Ok(())
  }
}

/// Adds to `ids` every string in `value`, at any depth, that is an object
/// id.
fn ids_in(value: &serde_json::Value, ids: &mut BTreeSet<String>) {
  match value {
    serde_json::Value::String(text) if check_id(text).is_ok() => {
      ids.insert(text.clone());
    }
    serde_json::Value::Array(values) => {
      for value in values {
        ids_in(value, ids);
      }
    }
    serde_json::Value::Object(map) => {
      for value in map.values() {
        ids_in(value, ids);
      }
    }
    _ => {}
  }
}
