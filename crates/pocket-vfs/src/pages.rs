//! The record of a paged engine image: a header and a list of pages, each
//! an object named by its contents.
//!
//! An engine image stored this way is two kinds of object. Each page of
//! linear memory is an object of its own, named by its SHA-256
//! ([`object_id`](crate::object_id)), so two images that hold the same page
//! share one object. The [`PageTable`] record ties them together: the engine's
//! header, the length of linear memory, and one entry per page, either the
//! page's digest or a hole for a page of zeros, which isn't stored at all.
//!
//! The record lives here, beside [`Objects`](crate::Objects), because
//! whatever collects a store's garbage has to follow a record to its pages
//! without knowing anything about engines: see [`PageTable::references`].
//!
//! # Format
//!
//! All integers are little-endian.
//!
//! | bytes      | field                                              |
//! |------------|----------------------------------------------------|
//! | 8          | [`MAGIC`], `PKPAGES` and a format version          |
//! | 4          | page size in bytes                                 |
//! | 4          | header length `h`                                  |
//! | `h`        | the engine's header, opaque here                   |
//! | 8          | linear memory length `n`                           |
//! | 4          | page count, `n` divided by the page size, rounded up |
//! | 32 × count | each page's SHA-256, or 32 zero bytes for a hole   |
//!
//! The last page is short when the page size doesn't divide `n`.

use std::collections::BTreeSet;
use std::fmt::Write;

use pocket_abi::{SysError, SysResult};

/// The first bytes of every page table record. Its last byte is the format
/// version.
pub const MAGIC: &[u8; 8] = b"PKPAGES1";

/// A page's SHA-256, which names it in the store.
pub type Digest = [u8; 32];

/// The digest a hole stands for in the record. No page has it, since
/// finding a SHA-256 preimage of all zeros is out of reach.
const HOLE: Digest = [0; 32];

/// A paged engine image's record: see the [module docs](self).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PageTable {
  /// The size of every page but possibly the last, in bytes.
  pub page_size: u32,
  /// The engine's header: everything but linear memory, in whatever form
  /// the engine encodes it.
  pub header: Vec<u8>,
  /// The length of linear memory, in bytes.
  pub length: u64,
  /// One entry per page: its digest, or `None` for a page of zeros.
  pub pages: Vec<Option<Digest>>,
}

fn malformed(what: &str) -> SysError {
  SysError::io(format!("the page table is malformed: {what}"))
}

impl PageTable {
  /// Recognizes page table records, including unsupported format versions.
  pub fn is_page_table(record: &[u8]) -> bool {
    record.starts_with(b"PKPAGES")
  }

  /// The number of pages `length` bytes of memory take at `page_size`.
  pub fn pages_for(length: u64, page_size: u32) -> u64 {
    length.div_ceil(u64::from(page_size.max(1)))
  }

  /// The bytes of memory page `index` covers: `page_size` of them, or fewer
  /// for the last page.
  pub fn page_range(&self, index: usize) -> std::ops::Range<usize> {
    let size = self.page_size as usize;
    let length = usize::try_from(self.length).unwrap_or(usize::MAX);
    let start = index.saturating_mul(size).min(length);
    start..start.saturating_add(size).min(length)
  }

  pub fn encode(&self) -> Vec<u8> {
    let mut record = Vec::with_capacity(28 + self.header.len() + 32 * self.pages.len());
    record.extend_from_slice(MAGIC);
    record.extend_from_slice(&self.page_size.to_le_bytes());
    let header = u32::try_from(self.header.len()).unwrap_or(u32::MAX);
    record.extend_from_slice(&header.to_le_bytes());
    record.extend_from_slice(&self.header);
    record.extend_from_slice(&self.length.to_le_bytes());
    let count = u32::try_from(self.pages.len()).unwrap_or(u32::MAX);
    record.extend_from_slice(&count.to_le_bytes());
    for page in &self.pages {
      record.extend_from_slice(page.as_ref().unwrap_or(&HOLE));
    }
    record
  }

  /// Reads a record [`encode`](Self::encode) wrote. Fails with `EIO` if it
  /// isn't one, or is one of a format version this doesn't know.
  pub fn decode(record: &[u8]) -> SysResult<Self> {
    let mut reader = Reader { bytes: record };
    if reader.take(MAGIC.len(), "magic")? != MAGIC {
      return Err(malformed("it doesn't start with PKPAGES1"));
    }
    let page_size = reader.u32("page size")?;
    if page_size == 0 {
      return Err(malformed("the page size is zero"));
    }
    let header = reader.u32("header length")? as usize;
    let header = reader.take(header, "header")?.to_vec();
    let length = reader.u64("memory length")?;
    let count = reader.u32("page count")?;
    if u64::from(count) != Self::pages_for(length, page_size) {
      return Err(malformed(&format!(
        "{count} pages of {page_size} bytes don't cover {length} bytes"
      )));
    }
    if reader.bytes.len() != count as usize * 32 {
      return Err(malformed("the page list's length doesn't match its count"));
    }
    let pages = reader
      .bytes
      .as_chunks::<32>()
      .0
      .iter()
      .map(|digest| (*digest != HOLE).then_some(*digest))
      .collect();
    Ok(Self {
      page_size,
      header,
      length,
      pages,
    })
  }

  /// The object ids of the distinct pages this table refers to.
  pub fn page_ids(&self) -> BTreeSet<String> {
    self.pages.iter().flatten().map(hex).collect()
  }

  /// The object ids `record` refers to, if it's a page table: each distinct
  /// page. `None` if it's some other object, which refers to nothing. A
  /// store collecting garbage marks these alongside the record itself.
  /// Fails with `EIO` for a record that starts like a page table but
  /// doesn't parse as one.
  pub fn references(record: &[u8]) -> SysResult<Option<BTreeSet<String>>> {
    if !Self::is_page_table(record) {
      return Ok(None);
    }
    Ok(Some(Self::decode(record)?.page_ids()))
  }
}

/// The object id a page with `digest` is stored under: its digest in
/// lowercase hex, as [`object_id`](crate::object_id) gives it.
pub fn hex(digest: &Digest) -> String {
  digest
    .iter()
    .fold(String::with_capacity(64), |mut id, byte| {
      let _ = write!(id, "{byte:02x}");
      id
    })
}

struct Reader<'a> {
  bytes: &'a [u8],
}

impl<'a> Reader<'a> {
  fn take(&mut self, len: usize, what: &str) -> SysResult<&'a [u8]> {
    if self.bytes.len() < len {
      return Err(malformed(&format!("it ends inside the {what}")));
    }
    let (taken, rest) = self.bytes.split_at(len);
    self.bytes = rest;
    Ok(taken)
  }

  fn u32(&mut self, what: &str) -> SysResult<u32> {
    let mut word = [0; 4];
    word.copy_from_slice(self.take(4, what)?);
    Ok(u32::from_le_bytes(word))
  }

  fn u64(&mut self, what: &str) -> SysResult<u64> {
    let mut word = [0; 8];
    word.copy_from_slice(self.take(8, what)?);
    Ok(u64::from_le_bytes(word))
  }
}

#[cfg(test)]
mod tests {
  use pocket_abi::Errno;
  use sha2::{Digest as _, Sha256};

  use super::*;
  use crate::object_id;

  fn table() -> PageTable {
    PageTable {
      page_size: 4,
      header: b"header".to_vec(),
      length: 10,
      pages: vec![Some(Sha256::digest(b"abcd").into()), None, Some([7; 32])],
    }
  }

  #[test]
  fn a_table_round_trips() {
    let table = table();
    let record = table.encode();
    assert!(PageTable::is_page_table(&record));
    assert_eq!(PageTable::decode(&record).unwrap(), table);
  }

  #[test]
  fn the_last_page_is_short() {
    let table = table();
    assert_eq!(table.page_range(0), 0..4);
    assert_eq!(table.page_range(2), 8..10);
  }

  #[test]
  fn page_ids_are_object_ids_and_skip_holes() {
    let ids = table().page_ids();
    assert_eq!(ids.len(), 2);
    assert!(ids.contains(&object_id(b"abcd")));
  }

  #[test]
  fn references_ignore_other_objects() {
    assert_eq!(PageTable::references(b"just a blob").unwrap(), None);
    let record = table().encode();
    assert_eq!(
      PageTable::references(&record).unwrap(),
      Some(table().page_ids())
    );
  }

  #[test]
  fn references_refuse_unsupported_or_truncated_page_tables() {
    for version in [b'0', b'2', u8::MAX] {
      let mut record = table().encode();
      record[7] = version;
      assert_eq!(
        PageTable::references(&record).unwrap_err().errno,
        Errno::Eio
      );
    }
    let record = table().encode();
    for cut in [7, 8, 12, record.len() - 1] {
      assert_eq!(
        PageTable::references(&record[..cut]).unwrap_err().errno,
        Errno::Eio,
        "cut at {cut}"
      );
    }
    for record in [b"".as_slice(), b"PKPAGE", b"PKPAGE blob", b"PKIMAGE1"] {
      assert_eq!(PageTable::references(record).unwrap(), None);
    }
  }

  #[test]
  fn a_truncated_or_inconsistent_table_is_refused() {
    let record = table().encode();
    for cut in [4, 12, 20, record.len() - 1] {
      let error = PageTable::decode(&record[..cut]).unwrap_err();
      assert_eq!(error.errno, Errno::Eio, "cut at {cut}");
    }
    let mut short = table();
    short.pages.pop();
    let error = PageTable::decode(&short.encode()).unwrap_err();
    assert!(error.message.contains("don't cover"), "{error}");
  }
}
