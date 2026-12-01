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

  /// Marks every object that `values`, the parts of a JSON record this
  /// version doesn't read, name anywhere in them by id, a string
  /// [`check_id`] takes, as a value or as a key, along with what each
  /// reaches as a tree record or a page table. It reads nothing else of the
  /// record, so it keeps whatever a newer format refers to by id, wherever it
  /// puts it.
  ///
  /// Any string can look like an id, including one a guest chose, so it
  /// follows them as far as they go and no further: an id that names no
  /// object here is skipped, an object that doesn't read as either kind is
  /// kept by itself, and a page or file a tree record names that's missing
  /// or doesn't read is skipped. Only failing to read the store fails it.
  pub fn named(
    &mut self,
    store: &dyn Stored,
    values: &[serde_json::Value],
  ) -> SysResult<()> {
    let mut ids = BTreeSet::new();
    for value in values {
      ids_in(value, &mut ids);
    }
    for id in ids {
      let Some(prefix) = store.prefix(&id, pocket_vfs::pages::MAGIC.len())? else {
        continue;
      };
      self.objects.insert(id.clone());
      if PageTable::is_page_table(&prefix) {
        if self.images.insert(id.clone())
          && let Some(record) = store.object(&id)?
          && let Ok(pages) = PageTable::references(&record)
        {
          self.objects.extend(pages.into_iter().flatten());
        }
      } else if prefix.first() == Some(&b'{') {
        self.walk(store, &id, None)?;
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
    self.walk(store, id, Some(&description))
  }

  /// Marks the tree record `id` and what it refers to. With a description
  /// of where it came from, a page that's missing or a record that doesn't
  /// read fails; without one, it's skipped, and what was found is kept.
  fn walk(
    &mut self,
    store: &dyn Stored,
    id: &str,
    strict: Option<&str>,
  ) -> SysResult<()> {
    let mut pending = vec![(id.to_owned(), true)];
    while let Some((id, root)) = pending.pop() {
      if !self.trees.insert(id.clone()) {
        continue;
      }
      let record = match store.object(&id)? {
        Some(record) => record,
        None if root => continue,
        None => match strict {
          Some(description) => {
            return Err(SysError::not_found(format!("{description}: object {id}")));
          }
          None => continue,
        },
      };
      let references = match (MemoryStore::metadata_references(&record), strict) {
        (Ok(Some(references)), _) => references,
        (Ok(None), Some(description)) => {
          return Err(SysError::io(format!("{description}: not a tree record")));
        }
        (Err(error), Some(description)) => {
          return Err(SysError::io(format!("{description}: {error}")));
        }
        (_, None) => {
          self.objects.insert(id);
          continue;
        }
      };
      let (pages, files) = references;
      self.objects.insert(id);
      self.objects.extend(files);
      pending.extend(pages.into_iter().map(|page| (page, false)));
    }
    Ok(())
  }
}

/// Adds to `ids` every string in `value`, at any depth, that is an object
/// id, whether it's a value or a key.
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
      for (key, value) in map {
        if check_id(key).is_ok() {
          ids.insert(key.clone());
        }
        ids_in(value, ids);
      }
    }
    _ => {}
  }
}
