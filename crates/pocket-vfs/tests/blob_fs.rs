//! `BlobFs` on its own: how it maps a tree onto a flat object store, what it
//! caches, which errors it gives, and what it does when the store can't list
//! or delete. The shared conformance suite covers the behaviour every backend
//! has in common; this covers the rest.

use pocket_contracts::VmBytes;
use std::collections::BTreeMap;
use std::future::IntoFuture;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use pocket_abi::{
  DirEntry, Errno, Kind, RemoveKind, RenameMode, SysError, SysResult, TimeSet, Timestamp,
  block_on,
};
use pocket_vfs::{Attr, BlobFs, Blobs, FileSystem, MemoryBudget, NodeId, Op};

fn wait<T: Send + 'static>(op: Op<T>) -> SysResult<T> {
  block_on(op.into_future())
}

fn errno<T>(result: SysResult<T>) -> Errno {
  result.err().expect("an error").errno
}

/// A store in memory, with switches for what it supports and for failing.
#[derive(Clone)]
struct Store {
  objects: Arc<Mutex<BTreeMap<String, Vec<u8>>>>,
  gets: Arc<AtomicUsize>,
  puts: Arc<AtomicUsize>,
  ranges_read: Arc<AtomicUsize>,
  fail_puts: Arc<AtomicBool>,
  deletes: bool,
  lists: bool,
  ranges: bool,
}

impl Store {
  fn new(deletes: bool, lists: bool) -> Self {
    Self {
      objects: Arc::default(),
      gets: Arc::default(),
      puts: Arc::default(),
      ranges_read: Arc::default(),
      fail_puts: Arc::default(),
      deletes,
      lists,
      ranges: false,
    }
  }

  /// One that does everything, and reads ranges too.
  fn ranged() -> Self {
    Self {
      ranges: true,
      ..Self::full()
    }
  }

  /// One that does everything.
  fn full() -> Self {
    Self::new(true, true)
  }

  /// One that can only get and put, like a plain HTTP object store.
  fn plain() -> Self {
    Self::new(false, false)
  }

  fn seed(&self, key: &str, data: &[u8]) {
    self
      .objects
      .lock()
      .unwrap()
      .insert(key.into(), data.to_vec());
  }

  fn object(&self, key: &str) -> Option<Vec<u8>> {
    self.objects.lock().unwrap().get(key).cloned()
  }

  fn keys(&self) -> Vec<String> {
    self.objects.lock().unwrap().keys().cloned().collect()
  }

  fn gets(&self) -> usize {
    self.gets.load(Ordering::Relaxed)
  }

  fn puts(&self) -> usize {
    self.puts.load(Ordering::Relaxed)
  }

  fn ranges_read(&self) -> usize {
    self.ranges_read.load(Ordering::Relaxed)
  }
}

impl Blobs for Store {
  fn get(&self, key: &str, max: u64) -> Op<Option<Vec<u8>>> {
    self.gets.fetch_add(1, Ordering::Relaxed);
    Op::from(pocket_vfs::get_within(
      key,
      self.object(key).as_deref(),
      max,
    ))
  }

  fn put(&self, key: &str, data: Vec<u8>) -> Op<()> {
    if self.fail_puts.load(Ordering::Relaxed) {
      return Op::err(SysError::io("the store is down"));
    }
    self.puts.fetch_add(1, Ordering::Relaxed);
    self.objects.lock().unwrap().insert(key.into(), data);
    Op::ok(())
  }

  fn ranges(&self) -> bool {
    self.ranges
  }

  fn get_range(&self, key: &str, offset: u64, len: u32) -> Op<Option<(Vec<u8>, u64)>> {
    assert!(self.ranges, "a range read from a store that can't");
    self.ranges_read.fetch_add(1, Ordering::Relaxed);
    Op::ok(self.object(key).map(|data| {
      let start = usize::try_from(offset).unwrap().min(data.len());
      let end = (start + len as usize).min(data.len());
      (data[start..end].to_vec(), data.len() as u64)
    }))
  }

  fn deletes(&self) -> bool {
    self.deletes
  }

  fn delete(&self, key: &str) -> Op<()> {
    if !self.deletes {
      return Op::err(SysError::unsupported("deleting"));
    }
    self.objects.lock().unwrap().remove(key);
    Op::ok(())
  }

  fn list(&self, prefix: &str) -> Op<Vec<String>> {
    if !self.lists {
      return Op::err(SysError::unsupported("listing"));
    }
    Op::ok(
      self
        .keys()
        .into_iter()
        .filter(|key| key.starts_with(prefix))
        .collect(),
    )
  }
}

fn create_file(fs: &BlobFs, dir: NodeId, name: &str, data: &[u8]) -> NodeId {
  let node = wait(fs.create(dir, name, Kind::File, 0o644, true)).unwrap();
  if !data.is_empty() {
    wait(fs.write(node, 0, VmBytes::unbudgeted(data.to_vec()))).unwrap();
  }
  node
}

fn names(page: &[DirEntry]) -> Vec<&str> {
  page.iter().map(|entry| entry.name.as_str()).collect()
}

fn read_all(fs: &BlobFs, node: NodeId) -> Vec<u8> {
  wait(fs.read(node, 0, u32::MAX)).unwrap()
}

#[test]
fn a_new_file_is_an_empty_object_until_written() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  let node = wait(fs.create(root, "a", Kind::File, 0o600, true)).unwrap();
  assert_eq!(store.object("a"), Some(Vec::new()));
  let metadata = wait(fs.getattr(node)).unwrap();
  assert_eq!(
    (metadata.kind, metadata.size, metadata.mode),
    (Kind::File, 0, 0o600)
  );

  wait(fs.write(node, 0, VmBytes::unbudgeted(b"hello".to_vec()))).unwrap();
  assert_eq!(store.object("a").as_deref(), Some(&b"hello"[..]));
}

#[test]
fn modes_live_only_in_this_filesystem_and_the_store_keeps_just_bytes() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let node = wait(fs.create(fs.root(), "run", Kind::File, 0o755, true)).unwrap();
  wait(fs.setattr(
    node,
    Attr {
      mode: Some(0o100_700),
      ..Attr::default()
    },
  ))
  .unwrap();
  assert_eq!(
    wait(fs.getattr(node)).unwrap().mode,
    0o700,
    "file type bits go"
  );

  // Another instance over the same store has only the bytes.
  let other = BlobFs::new(store);
  let found = wait(other.lookup(other.root(), "run")).unwrap();
  assert_eq!(wait(other.getattr(found)).unwrap().mode, 0o644);
}

#[test]
fn a_file_is_fetched_once_and_then_served_from_memory() {
  let store = Store::full();
  store.seed("big", &[7; 1000]);
  let fs = BlobFs::new(store.clone());
  let node = wait(fs.lookup(fs.root(), "big")).unwrap();
  assert_eq!(store.gets(), 1);
  assert_eq!(wait(fs.getattr(node)).unwrap().size, 1000);
  assert_eq!(wait(fs.read(node, 0, 10)).unwrap(), [7; 10]);
  assert_eq!(wait(fs.read(node, 990, 100)).unwrap(), [7; 10]);
  assert_eq!(store.gets(), 1, "only the lookup went to the store");
}

#[test]
fn reads_are_clamped_to_the_file() {
  let store = Store::full();
  let fs = BlobFs::new(store);
  let node = create_file(&fs, fs.root(), "f", b"0123456789");
  assert_eq!(wait(fs.read(node, 2, 3)).unwrap(), b"234");
  assert_eq!(wait(fs.read(node, 8, 100)).unwrap(), b"89");
  assert_eq!(wait(fs.read(node, 10, 4)).unwrap(), b"");
  assert_eq!(wait(fs.read(node, u64::MAX, 4)).unwrap(), b"");
  assert_eq!(wait(fs.read(node, 0, 0)).unwrap(), b"");
}

#[test]
fn a_write_past_the_end_fills_the_gap_with_zeros() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let node = create_file(&fs, fs.root(), "f", b"ab");
  assert_eq!(
    wait(fs.write(node, 5, VmBytes::unbudgeted(b"xy".to_vec()))).unwrap(),
    2
  );
  assert_eq!(read_all(&fs, node), b"ab\0\0\0xy");
  assert_eq!(store.object("f").unwrap(), b"ab\0\0\0xy");

  // An overwrite in the middle leaves the rest alone.
  wait(fs.write(node, 1, VmBytes::unbudgeted(b"Z".to_vec()))).unwrap();
  assert_eq!(read_all(&fs, node), b"aZ\0\0\0xy");
}

#[test]
fn an_offset_too_large_for_memory_is_refused_without_touching_the_store() {
  if usize::BITS >= 64 {
    // Every u64 offset fits a usize here, so there is nothing to refuse.
    return;
  }
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let node = create_file(&fs, fs.root(), "f", b"ab");
  let puts = store.puts();
  assert_eq!(
    errno(wait(fs.write(node, u64::MAX, VmBytes::unbudgeted(vec![1])))),
    Errno::Efbig
  );
  assert_eq!(store.puts(), puts);
}

#[test]
fn append_returns_where_the_data_starts() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let node = create_file(&fs, fs.root(), "log", b"one\n");
  assert_eq!(
    wait(fs.append(node, VmBytes::unbudgeted(b"two\n".to_vec()))).unwrap(),
    4
  );
  assert_eq!(
    wait(fs.append(node, VmBytes::unbudgeted(b"three\n".to_vec()))).unwrap(),
    8
  );
  assert_eq!(store.object("log").unwrap(), b"one\ntwo\nthree\n");
}

#[test]
fn truncating_and_extending_go_to_the_store() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let node = create_file(&fs, fs.root(), "f", b"abcdef");
  let size = |size| Attr {
    size: Some(size),
    ..Attr::default()
  };
  wait(fs.setattr(node, size(3))).unwrap();
  assert_eq!(store.object("f").unwrap(), b"abc");
  wait(fs.setattr(node, size(5))).unwrap();
  assert_eq!(store.object("f").unwrap(), b"abc\0\0");

  // Resizing to the size it already has is no write at all.
  let puts = store.puts();
  wait(fs.setattr(node, size(5))).unwrap();
  assert_eq!(store.puts(), puts);
}

#[test]
fn a_modification_time_is_kept_in_memory_and_not_the_store() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let node = create_file(&fs, fs.root(), "f", b"x");
  let puts = store.puts();
  let at = Timestamp::from_nanos(1_700_000_000_000_000_000);
  wait(fs.setattr(
    node,
    Attr {
      mtime: Some(TimeSet::At(at)),
      ..Attr::default()
    },
  ))
  .unwrap();
  assert_eq!(wait(fs.getattr(node)).unwrap().modified, at);
  assert_eq!(store.puts(), puts);
}

#[test]
fn a_failing_store_fails_the_write_and_leaves_the_file_as_it_was() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let node = create_file(&fs, fs.root(), "f", b"before");
  store.fail_puts.store(true, Ordering::Relaxed);
  assert_eq!(
    errno(wait(fs.write(
      node,
      0,
      VmBytes::unbudgeted(b"after!".to_vec())
    ))),
    Errno::Eio
  );
  assert_eq!(
    errno(wait(fs.append(node, VmBytes::unbudgeted(b"more".to_vec())))),
    Errno::Eio
  );
  assert_eq!(
    errno(wait(fs.setattr(
      node,
      Attr {
        size: Some(1),
        ..Attr::default()
      }
    ))),
    Errno::Eio
  );
  assert_eq!(
    errno(wait(fs.create(fs.root(), "g", Kind::File, 0o644, true))),
    Errno::Eio
  );
  assert_eq!(read_all(&fs, node), b"before");
  assert_eq!(store.object("f").unwrap(), b"before");
  assert_eq!(store.object("g"), None);
}

#[test]
fn lookup_finds_files_directories_implied_by_keys_and_nothing_else() {
  let store = Store::full();
  store.seed("docs/guide/intro.md", b"hi");
  let fs = BlobFs::new(store);
  let root = fs.root();
  let docs = wait(fs.lookup(root, "docs")).unwrap();
  assert_eq!(wait(fs.kind(docs)).unwrap(), Kind::Directory);
  let guide = wait(fs.lookup(docs, "guide")).unwrap();
  let intro = wait(fs.lookup(guide, "intro.md")).unwrap();
  assert_eq!(read_all(&fs, intro), b"hi");
  assert_eq!(
    wait(fs.parent(intro)).unwrap(),
    Some((guide, "intro.md".to_owned()))
  );
  assert_eq!(
    wait(fs.parent(guide)).unwrap(),
    Some((docs, "guide".to_owned()))
  );
  assert_eq!(wait(fs.parent(root)).unwrap(), None);

  assert_eq!(errno(wait(fs.lookup(root, "missing"))), Errno::Enoent);
  // A key that only starts with the name is not that directory.
  assert_eq!(errno(wait(fs.lookup(root, "doc"))), Errno::Enoent);
}

#[test]
fn a_store_that_cannot_list_has_no_directories_unless_they_were_made() {
  let store = Store::plain();
  store.seed("docs/intro.md", b"hi");
  let fs = BlobFs::new(store);
  let root = fs.root();
  assert_eq!(errno(wait(fs.lookup(root, "docs"))), Errno::Enoent);

  let docs = wait(fs.create(root, "docs", Kind::Directory, 0o755, true)).unwrap();
  assert_eq!(wait(fs.getattr(docs)).unwrap().kind, Kind::Directory);
  // Its files are still found by key.
  let intro = wait(fs.lookup(docs, "intro.md")).unwrap();
  assert_eq!(read_all(&fs, intro), b"hi");
}

#[test]
fn directories_declared_up_front_exist_in_an_empty_store() {
  let fs = BlobFs::new(Store::plain()).directory("/a/b/");
  let a = wait(fs.lookup(fs.root(), "a")).unwrap();
  let b = wait(fs.lookup(a, "b")).unwrap();
  assert_eq!(wait(fs.kind(b)).unwrap(), Kind::Directory);
  assert_eq!(wait(fs.getattr(b)).unwrap().kind, Kind::Directory);
}

#[test]
fn readdir_merges_the_store_with_local_files_in_name_order() {
  let store = Store::full();
  store.seed("d", b"");
  store.seed("b/inner", b"");
  store.seed("a", b"");
  let fs = BlobFs::new(store);
  let root = fs.root();
  create_file(&fs, root, "c", b"");
  let (entries, next) = wait(fs.readdir(root, None, 100)).unwrap();
  assert_eq!(names(&entries), ["a", "b", "c", "d"]);
  assert_eq!(entries[1].kind, Kind::Directory);
  assert_eq!(entries[0].kind, Kind::File);
  assert_eq!(next, None);
}

#[test]
fn readdir_pages_with_a_cursor_and_visits_every_entry_once() {
  let store = Store::full();
  for name in ["e", "a", "d", "b", "c"] {
    store.seed(name, b"");
  }
  let fs = BlobFs::new(store);
  let root = fs.root();
  for limit in [1, 2, 3, 5, 6] {
    let mut seen = Vec::new();
    let mut cursor = None;
    let mut pages = 0;
    loop {
      let (entries, next) = wait(fs.readdir(root, cursor, limit)).unwrap();
      assert!(entries.len() <= limit as usize);
      seen.extend(entries.into_iter().map(|entry| entry.name));
      pages += 1;
      assert!(pages <= 10, "the cursor never ends");
      match next {
        Some(next) => cursor = Some(next),
        None => break,
      }
    }
    assert_eq!(seen, ["a", "b", "c", "d", "e"], "limit {limit}");
  }
}

#[test]
fn a_store_that_cannot_list_cannot_list_directories() {
  let fs = BlobFs::new(Store::plain());
  let root = fs.root();
  create_file(&fs, root, "x", b"");
  // The error says so, rather than showing only what this instance made.
  assert_eq!(errno(wait(fs.readdir(root, None, 10))), Errno::Enosys);
}

#[test]
fn create_follows_open_semantics() {
  let store = Store::full();
  store.seed("old", b"kept");
  let fs = BlobFs::new(store.clone());
  let root = fs.root();

  // A non-exclusive create of a file that exists in the store opens it.
  let old = wait(fs.create(root, "old", Kind::File, 0o644, false)).unwrap();
  assert_eq!(read_all(&fs, old), b"kept");
  assert_eq!(
    errno(wait(fs.create(root, "old", Kind::File, 0o644, true))),
    Errno::Eexist
  );

  let dir = wait(fs.create(root, "dir", Kind::Directory, 0o755, true)).unwrap();
  assert_eq!(
    wait(fs.create(root, "dir", Kind::Directory, 0o755, false)).unwrap(),
    dir
  );
  assert_eq!(
    errno(wait(fs.create(root, "dir", Kind::Directory, 0o755, true))),
    Errno::Eexist
  );
  assert_eq!(
    errno(wait(fs.create(root, "dir", Kind::File, 0o644, false))),
    Errno::Eisdir
  );
  assert_eq!(
    errno(wait(fs.create(root, "old", Kind::Directory, 0o755, false))),
    Errno::Eexist
  );
  assert_eq!(
    errno(wait(fs.create(root, "link", Kind::Symlink, 0o777, false))),
    Errno::Enosys
  );
}

#[test]
fn a_directory_cannot_be_read_and_unknown_nodes_are_stale() {
  let fs = BlobFs::new(Store::full());
  let dir = wait(fs.create(fs.root(), "d", Kind::Directory, 0o755, true)).unwrap();
  assert_eq!(errno(wait(fs.read(dir, 0, 10))), Errno::Eisdir);
  assert_eq!(wait(fs.getattr(dir)).unwrap().kind, Kind::Directory);
  assert_eq!(errno(wait(fs.getattr(9999))), Errno::Estale);
  assert_eq!(errno(wait(fs.read(9999, 0, 1))), Errno::Estale);
  assert_eq!(errno(wait(fs.lookup(9999, "x"))), Errno::Estale);
}

#[test]
fn symlinks_hard_links_and_exchange_are_not_offered() {
  let fs = BlobFs::new(Store::full());
  let features = fs.features();
  assert!(!features.symlinks && !features.hardlinks);
  assert!(!features.exec_bit && !features.atomic_rename);
  let node = create_file(&fs, fs.root(), "f", b"");
  assert_eq!(errno(wait(fs.symlink(fs.root(), "s", "f"))), Errno::Enosys);
  assert_eq!(errno(wait(fs.link(node, fs.root(), "h"))), Errno::Enosys);
  assert_eq!(errno(wait(fs.readlink(node))), Errno::Enosys);
}

#[test]
fn replace_writes_a_whole_file_with_the_given_mode() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let pocket_vfs::Replaced::Done(id) = wait(fs.replace(
    fs.root(),
    "conf",
    VmBytes::unbudgeted(b"v1".to_vec()),
    0o600,
  ))
  .unwrap() else {
    panic!("a node")
  };
  assert_eq!(store.object("conf").unwrap(), b"v1");
  assert_eq!(wait(fs.getattr(id)).unwrap().mode, 0o600);
  wait(fs.replace(
    fs.root(),
    "conf",
    VmBytes::unbudgeted(b"v2 is longer".to_vec()),
    0o640,
  ))
  .unwrap();
  assert_eq!(read_all(&fs, id), b"v2 is longer");
  assert_eq!(wait(fs.getattr(id)).unwrap().mode, 0o640);
}

#[test]
fn unlink_removes_the_object_and_forgets_the_file() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  create_file(&fs, root, "f", b"x");
  wait(fs.unlink(root, "f", RemoveKind::File)).unwrap();
  assert_eq!(store.object("f"), None);
  assert_eq!(errno(wait(fs.lookup(root, "f"))), Errno::Enoent);
}

#[test]
fn unlink_checks_the_kind_it_was_asked_to_remove() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  create_file(&fs, root, "f", b"x");
  wait(fs.create(root, "d", Kind::Directory, 0o755, true)).unwrap();
  assert_eq!(
    errno(wait(fs.unlink(root, "f", RemoveKind::EmptyDir))),
    Errno::Enotdir
  );
  assert_eq!(
    errno(wait(fs.unlink(root, "d", RemoveKind::File))),
    Errno::Eisdir
  );
  wait(fs.unlink(root, "d", RemoveKind::EmptyDir)).unwrap();
  assert_eq!(errno(wait(fs.lookup(root, "d"))), Errno::Enoent);
}

#[test]
fn a_directory_with_files_in_the_store_is_not_empty() {
  let store = Store::full();
  store.seed("d/remote", b"x");
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  wait(fs.lookup(root, "d")).unwrap();
  assert_eq!(
    errno(wait(fs.unlink(root, "d", RemoveKind::EmptyDir))),
    Errno::Enotempty
  );

  // One made here counts too, even where the store can't be listed.
  let plain = BlobFs::new(Store::plain());
  let made = wait(plain.create(plain.root(), "d", Kind::Directory, 0o755, true)).unwrap();
  create_file(&plain, made, "local", b"");
  assert_eq!(
    errno(wait(plain.unlink(plain.root(), "d", RemoveKind::EmptyDir))),
    Errno::Enotempty
  );
}

#[test]
fn a_recursive_unlink_deletes_every_key_under_the_directory_and_no_neighbours() {
  let store = Store::full();
  store.seed("d/a", b"");
  store.seed("d/sub/b", b"");
  store.seed("d2/keep", b"");
  store.seed("d.txt", b"");
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  let dir = wait(fs.lookup(root, "d")).unwrap();
  create_file(&fs, dir, "new", b"x");
  wait(fs.unlink(root, "d", RemoveKind::Recursive)).unwrap();
  assert_eq!(store.keys(), ["d.txt", "d2/keep"]);
  assert_eq!(errno(wait(fs.lookup(root, "d"))), Errno::Enoent);
  wait(fs.lookup(root, "d2")).unwrap();
}

#[test]
fn a_store_that_cannot_delete_cannot_unlink_or_rename() {
  let store = Store::plain();
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  create_file(&fs, root, "f", b"x");
  assert_eq!(
    errno(wait(fs.unlink(root, "f", RemoveKind::File))),
    Errno::Enosys
  );
  assert_eq!(
    errno(wait(fs.rename(
      (root, "f"),
      (root, "g"),
      RenameMode::Replace
    ))),
    Errno::Enosys
  );
  assert_eq!(store.object("f").unwrap(), b"x");
  assert_eq!(store.object("g"), None);
}

#[test]
fn rename_copies_then_deletes_and_keeps_the_node() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  let node = create_file(&fs, root, "from", b"payload");
  wait(fs.rename((root, "from"), (root, "to"), RenameMode::Replace)).unwrap();
  assert_eq!(store.keys(), ["to"]);
  assert_eq!(wait(fs.lookup(root, "to")).unwrap(), node);
  assert_eq!(read_all(&fs, node), b"payload");
  assert_eq!(errno(wait(fs.lookup(root, "from"))), Errno::Enoent);
}

#[test]
fn rename_into_a_new_directory_creates_it_and_replaces_what_was_there() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  create_file(&fs, root, "from", b"new");
  let dir = wait(fs.create(root, "dir", Kind::Directory, 0o755, true)).unwrap();
  create_file(&fs, dir, "to", b"old");
  wait(fs.rename((root, "from"), (dir, "to"), RenameMode::Replace)).unwrap();
  assert_eq!(store.object("dir/to").unwrap(), b"new");
  assert_eq!(store.object("from"), None);
  let to = wait(fs.lookup(dir, "to")).unwrap();
  assert_eq!(read_all(&fs, to), b"new");
}

#[test]
fn rename_refuses_what_a_blob_store_cannot_do() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  create_file(&fs, root, "f", b"1");
  create_file(&fs, root, "g", b"2");
  wait(fs.create(root, "d", Kind::Directory, 0o755, true)).unwrap();

  let rename = |from, to, mode| wait(fs.rename((root, from), (root, to), mode));
  assert_eq!(errno(rename("d", "e", RenameMode::Replace)), Errno::Exdev);
  assert_eq!(errno(rename("f", "d", RenameMode::Replace)), Errno::Eisdir);
  assert_eq!(
    errno(rename("f", "g", RenameMode::NoReplace)),
    Errno::Eexist
  );
  assert_eq!(errno(rename("f", "g", RenameMode::Exchange)), Errno::Enosys);
  assert_eq!(
    errno(rename("missing", "h", RenameMode::Replace)),
    Errno::Enoent
  );
  assert_eq!(store.object("f").unwrap(), b"1");
  assert_eq!(store.object("g").unwrap(), b"2");
}

#[test]
fn the_filesystem_is_blocking_only_when_the_store_is() {
  struct Slow(Store);
  impl Blobs for Slow {
    fn get(&self, key: &str, max: u64) -> Op<Option<Vec<u8>>> {
      self.0.get(key, max)
    }
    fn put(&self, key: &str, data: Vec<u8>) -> Op<()> {
      self.0.put(key, data)
    }
    fn blocking(&self) -> bool {
      true
    }
  }
  assert!(!BlobFs::new(Store::full()).blocking());
  assert!(BlobFs::new(Slow(Store::full())).blocking());
}

fn resize(size: u64) -> Attr {
  Attr {
    size: Some(size),
    ..Attr::default()
  }
}

#[test]
fn an_object_cannot_grow_past_the_mount_limit() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone()).with_max_object_size(1024);
  let node = create_file(&fs, fs.root(), "f", b"abc");
  let puts = store.puts();
  assert_eq!(errno(wait(fs.setattr(node, resize(1025)))), Errno::Efbig);
  assert_eq!(
    errno(wait(fs.write(node, 1024, VmBytes::unbudgeted(vec![1])))),
    Errno::Efbig
  );
  assert_eq!(
    errno(wait(fs.write(node, 1000, VmBytes::unbudgeted(vec![1; 25])))),
    Errno::Efbig
  );
  assert_eq!(
    errno(wait(fs.append(node, VmBytes::unbudgeted(vec![1; 1022])))),
    Errno::Efbig
  );
  assert_eq!(
    errno(wait(fs.replace(
      fs.root(),
      "g",
      VmBytes::unbudgeted(vec![0; 1025]),
      0o644
    ))),
    Errno::Efbig
  );
  assert_eq!(store.puts(), puts, "nothing reached the store");
  assert_eq!(read_all(&fs, node), b"abc");

  // Up to the limit is fine.
  wait(fs.setattr(node, resize(1024))).unwrap();
  assert_eq!(store.object("f").unwrap().len(), 1024);
}

#[test]
fn the_default_object_limit_is_well_below_the_file_size_limit() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let node = create_file(&fs, fs.root(), "f", b"");
  assert_eq!(
    errno(wait(fs.setattr(node, resize(BlobFs::MAX_OBJECT + 1)))),
    Errno::Efbig
  );
  assert_eq!(
    errno(wait(fs.write(
      node,
      BlobFs::MAX_OBJECT,
      VmBytes::unbudgeted(vec![1])
    ))),
    Errno::Efbig
  );
  assert_eq!(store.object("f").unwrap(), b"");
}

#[test]
fn cached_objects_stay_within_the_budget_and_the_least_recently_used_goes_first() {
  let store = Store::full();
  for name in ["a", "b", "c"] {
    store.seed(name, &[7; 1000]);
  }
  let budget = MemoryBudget::new(2500);
  // A lookup that loads an object it doesn't know the size of reserves room
  // for the largest object the mount writes, so that's kept to one object.
  let fs = BlobFs::new(store.clone())
    .with_memory_budget(budget.clone())
    .with_max_object_size(1000);
  let root = fs.root();
  let a = wait(fs.lookup(root, "a")).unwrap();
  let b = wait(fs.lookup(root, "b")).unwrap();
  // Reading a makes b the least recently used.
  wait(fs.read(a, 0, 1)).unwrap();
  let c = wait(fs.lookup(root, "c")).unwrap();
  assert_eq!(budget.used(), 2000);
  let gets = store.gets();
  wait(fs.read(a, 0, 1)).unwrap();
  wait(fs.read(c, 0, 1)).unwrap();
  assert_eq!(store.gets(), gets, "a and c are still cached");
  wait(fs.read(b, 0, 1)).unwrap();
  assert_eq!(store.gets(), gets + 1, "b was dropped");
  assert!(budget.used() <= 2500);

  // Sizes are still known without the contents.
  assert_eq!(wait(fs.getattr(a)).unwrap().size, 1000);
  for name in ["a", "b", "c"] {
    wait(fs.unlink(root, name, RemoveKind::File)).unwrap();
  }
  assert_eq!(budget.used(), 0, "unlinking frees what was cached");
}

#[test]
fn a_change_that_needs_more_than_the_budget_fails_with_edquot() {
  let store = Store::full();
  let budget = MemoryBudget::new(1000);
  let fs = BlobFs::new(store.clone())
    .with_memory_budget(budget.clone())
    .with_max_object_size(1 << 20);
  let node = create_file(&fs, fs.root(), "f", b"small");
  assert_eq!(
    errno(wait(fs.write(node, 0, VmBytes::unbudgeted(vec![1; 2000])))),
    Errno::Edquot
  );
  assert_eq!(errno(wait(fs.setattr(node, resize(5000)))), Errno::Edquot);
  assert_eq!(store.object("f").unwrap(), b"small");
  assert_eq!(read_all(&fs, node), b"small");
  assert!(budget.used() <= 1000);

  // An object too large for the budget can't be loaded whole, so a store
  // that can't read ranges can't serve it.
  store.seed("big", &[3; 5000]);
  assert_eq!(errno(wait(fs.lookup(fs.root(), "big"))), Errno::Edquot);
  assert!(budget.used() <= 1000);

  // One that can reads it a range at a time.
  let ranged = Store::ranged();
  ranged.seed("big", &[3; 5000]);
  let fs = BlobFs::new(ranged).with_memory_budget(budget.clone());
  let big = wait(fs.lookup(fs.root(), "big")).unwrap();
  assert_eq!(wait(fs.read(big, 4990, 100)).unwrap(), [3; 10]);
  assert!(budget.used() <= 1000);
}

#[test]
fn an_object_larger_than_the_mount_believes_is_loaded_only_within_its_reservation() {
  let store = Store::full();
  store.seed("f", b"small");
  for name in ["a", "b", "c"] {
    store.seed(name, &[7; 1000]);
  }
  let budget = MemoryBudget::new(2500);
  let fs = BlobFs::new(store.clone())
    .with_memory_budget(budget.clone())
    .with_max_object_size(1000);
  let root = fs.root();
  let f = wait(fs.lookup(root, "f")).unwrap();
  // Loading the others drops f's contents, the least recently used, but the
  // mount still believes it holds 5 bytes.
  for name in ["a", "b", "c"] {
    wait(fs.lookup(root, name)).unwrap();
  }
  assert_eq!(wait(fs.getattr(f)).unwrap().size, 5);

  // Another writer makes it far larger than the mount allows: the load asks
  // the store for no more than it set aside, and fails cleanly.
  store.seed("f", &vec![1; 100_000]);
  let gets = store.gets();
  assert_eq!(errno(wait(fs.read(f, 0, 10))), Errno::Efbig);
  assert_eq!(
    store.gets(),
    gets + 2,
    "once at its believed size, once at the cap"
  );
  assert!(budget.used() <= 2500, "{}", budget.used());

  // One that grew but still fits is loaded with room for it.
  store.seed("f", &[2; 600]);
  assert_eq!(wait(fs.read(f, 590, 100)).unwrap(), [2; 10]);
  assert_eq!(wait(fs.getattr(f)).unwrap().size, 600);
  assert!(budget.used() <= 2500, "{}", budget.used());
}

#[test]
fn a_store_that_reads_ranges_serves_reads_without_loading_whole_objects() {
  let store = Store::ranged();
  store.seed("big", &vec![5; 100_000]);
  let budget = MemoryBudget::new(1 << 20);
  let fs = BlobFs::new(store.clone()).with_memory_budget(budget.clone());
  let node = wait(fs.lookup(fs.root(), "big")).unwrap();
  assert_eq!(wait(fs.getattr(node)).unwrap().size, 100_000);
  assert_eq!(wait(fs.read(node, 99_990, 100)).unwrap(), [5; 10]);
  assert_eq!(wait(fs.read(node, 1 << 40, 100)).unwrap(), b"");
  assert_eq!(store.gets(), 0);
  assert_eq!(store.ranges_read(), 3);
  assert_eq!(budget.used(), 0, "nothing was cached");
}

#[test]
fn renaming_a_file_onto_itself_keeps_it() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  let node = create_file(&fs, root, "f", b"kept");
  wait(fs.rename((root, "f"), (root, "f"), RenameMode::Replace)).unwrap();
  assert_eq!(store.object("f").unwrap(), b"kept");
  assert_eq!(read_all(&fs, node), b"kept");
  assert_eq!(
    errno(wait(fs.rename(
      (root, "f"),
      (root, "f"),
      RenameMode::NoReplace
    ))),
    Errno::Eexist
  );
  assert_eq!(
    errno(wait(fs.rename(
      (root, "x"),
      (root, "x"),
      RenameMode::Replace
    ))),
    Errno::Enoent
  );
}

#[test]
fn a_rename_that_must_not_replace_sees_objects_this_mount_has_not_looked_up() {
  let store = Store::full();
  store.seed("g", b"theirs");
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  create_file(&fs, root, "f", b"mine");
  assert_eq!(
    errno(wait(fs.rename(
      (root, "f"),
      (root, "g"),
      RenameMode::NoReplace
    ))),
    Errno::Eexist
  );
  assert_eq!(store.object("g").unwrap(), b"theirs");
  assert_eq!(store.object("f").unwrap(), b"mine");
}

#[test]
fn readdir_with_a_limit_of_zero_returns_one_entry() {
  let store = Store::full();
  store.seed("a", b"");
  store.seed("b", b"");
  let fs = BlobFs::new(store);
  let (entries, next) = wait(fs.readdir(fs.root(), None, 0)).unwrap();
  assert_eq!(names(&entries), ["a"]);
  assert_eq!(next.as_deref(), Some("a"));
}

/// A store whose gets read the object when they're asked but answer only
/// when they're awaited, like a store whose reply is still on its way.
#[derive(Clone)]
struct Deferred(Store);

impl Blobs for Deferred {
  fn get(&self, key: &str, max: u64) -> Op<Option<Vec<u8>>> {
    let found = wait(self.0.get(key, max));
    Op::later(async move { found })
  }

  fn put(&self, key: &str, data: Vec<u8>) -> Op<()> {
    self.0.put(key, data)
  }

  fn deletes(&self) -> bool {
    self.0.deletes()
  }

  fn delete(&self, key: &str) -> Op<()> {
    self.0.delete(key)
  }

  fn list(&self, prefix: &str) -> Op<Vec<String>> {
    self.0.list(prefix)
  }
}

#[test]
fn a_load_reserves_its_object_before_the_store_is_asked() {
  let store = Store::full();
  for index in 0..8 {
    store.seed(&format!("o{index}"), &[index; 1000]);
  }
  let budget = MemoryBudget::new(4000);
  let fs = BlobFs::new(Deferred(store.clone()))
    .with_memory_budget(budget.clone())
    .with_max_object_size(1000);
  let root = fs.root();
  let nodes: Vec<NodeId> = (0..8)
    .map(|index| wait(fs.lookup(root, &format!("o{index}"))).unwrap())
    .collect();
  // The last four are cached. A read of each of the first four makes room
  // by dropping one of them, so none of the eight is cached by the time the
  // last four are asked for.
  let gets = store.gets();
  let reads: Vec<_> = nodes.iter().map(|node| fs.read(*node, 0, 1)).collect();
  let loading = (store.gets() - gets) as u64 * 1000;
  assert!(
    loading <= budget.limit(),
    "{loading} bytes are loading against a budget of {}",
    budget.limit()
  );
  assert!(budget.used() <= budget.limit());

  let results: Vec<_> = reads.into_iter().map(wait).collect();
  for (index, result) in results.into_iter().enumerate() {
    if index < 4 {
      assert_eq!(result.unwrap(), [u8::try_from(index).unwrap()]);
    } else {
      assert_eq!(errno(result), Errno::Edquot, "read {index}");
    }
  }
  assert!(budget.used() <= budget.limit());
  // One at a time, every object can be read.
  for (index, node) in nodes.iter().enumerate() {
    assert_eq!(
      wait(fs.read(*node, 0, 1)).unwrap(),
      [u8::try_from(index).unwrap()]
    );
  }
}

#[test]
fn directories_are_paid_for_from_the_budget() {
  let budget = MemoryBudget::new(10_000);
  let fs = BlobFs::new(Store::full()).with_memory_budget(budget.clone());
  let root = fs.root();
  let mut made = Vec::new();
  let refused = loop {
    let name = format!("d{}", made.len());
    match wait(fs.create(root, &name, Kind::Directory, 0o755, true)) {
      Ok(_) => made.push(name),
      Err(error) => break error,
    }
    assert!(made.len() < 1000, "directories never ran out of budget");
  };
  assert_eq!(refused.errno, Errno::Edquot);
  assert_ne!(made, Vec::<String>::new());
  assert!(budget.used() <= budget.limit());
  let (entries, _) = wait(fs.readdir(root, None, u32::MAX)).unwrap();
  assert_eq!(entries.len(), made.len(), "the refused one wasn't noted");

  // Removing a directory makes room for another.
  wait(fs.unlink(root, &made[0], RemoveKind::EmptyDir)).unwrap();
  wait(fs.create(root, "again", Kind::Directory, 0o755, true)).unwrap();
  wait(fs.unlink(root, "again", RemoveKind::Recursive)).unwrap();
  for name in &made[1..] {
    wait(fs.unlink(root, name, RemoveKind::Recursive)).unwrap();
  }
  assert_eq!(budget.used(), 0);
}

#[test]
fn readdir_passes_over_what_is_below_each_entry() {
  let store = Store::full();
  let fs = BlobFs::new(store.clone());
  let root = fs.root();
  for path in ["a/b/c", "a-b/c", "b"] {
    let mut dir = root;
    for name in path.split('/') {
      dir = wait(fs.create(dir, name, Kind::Directory, 0o755, false)).unwrap();
    }
  }
  let a = wait(fs.lookup(root, "a")).unwrap();
  create_file(&fs, a, "inside", b"");
  create_file(&fs, root, "a.txt", b"");
  create_file(&fs, root, "a0", b"");

  let mut seen = Vec::new();
  let mut cursor = None;
  loop {
    let (entries, next) = wait(fs.readdir(root, cursor, 1)).unwrap();
    seen.extend(entries.into_iter().map(|entry| (entry.name, entry.kind)));
    match next {
      Some(next) => cursor = Some(next),
      None => break,
    }
  }
  let expected = [
    ("a", Kind::Directory),
    ("a-b", Kind::Directory),
    ("a.txt", Kind::File),
    ("a0", Kind::File),
    ("b", Kind::Directory),
  ];
  assert_eq!(
    seen,
    expected.map(|(name, kind)| (name.to_owned(), kind)),
    "{seen:?}"
  );
  let (entries, _) = wait(fs.readdir(a, None, 10)).unwrap();
  assert_eq!(names(&entries), ["b", "inside"]);
}

/// A mount on a store that answers when awaited, with `f`, 100 bytes of
/// zeros, known but not cached: its budget holds three objects, and three
/// others were looked up after it.
fn uncached() -> (Store, BlobFs, NodeId) {
  let store = Store::full();
  for name in ["f", "g", "h", "i"] {
    store.seed(name, &[0; 100]);
  }
  let fs = BlobFs::new(Deferred(store.clone()))
    .with_memory_budget(MemoryBudget::new(300))
    .with_max_object_size(100);
  let root = fs.root();
  let f = wait(fs.lookup(root, "f")).unwrap();
  for name in ["g", "h", "i"] {
    wait(fs.lookup(root, name)).unwrap();
  }
  (store, fs, f)
}

#[test]
fn a_read_in_flight_during_a_write_does_not_cache_what_the_write_replaced() {
  let (store, fs, f) = uncached();
  // The read gets the old object from the store, then the write finishes
  // before the read does.
  let read = fs.read(f, 0, 100);
  wait(fs.write(f, 0, VmBytes::unbudgeted(vec![1; 10]))).unwrap();
  assert_eq!(wait(read).unwrap(), [0; 100], "the read came first");

  let mut written = [0; 100];
  written[..10].fill(1);
  assert_eq!(read_all(&fs, f), written);
  // The next write builds on the last, not on what the read cached.
  wait(fs.write(f, 50, VmBytes::unbudgeted(vec![2]))).unwrap();
  written[50] = 2;
  assert_eq!(
    store.object("f").unwrap(),
    written,
    "the first write was kept"
  );
}

#[test]
fn a_write_whose_load_was_overtaken_by_another_write_builds_on_it() {
  let (store, fs, f) = uncached();
  let first = fs.write(f, 0, VmBytes::unbudgeted(vec![1]));
  wait(fs.write(f, 1, VmBytes::unbudgeted(vec![2]))).unwrap();
  wait(first).unwrap();
  let mut expected = [0; 100];
  expected[..2].copy_from_slice(&[1, 2]);
  assert_eq!(store.object("f").unwrap(), expected);
  assert_eq!(read_all(&fs, f), expected);
}

/// Makes 100,000 directories and lists them a page at a time. Run with
/// `cargo test -p pocket-vfs --release --test blob_fs -- --ignored --nocapture`.
#[test]
#[ignore = "timing measurement"]
fn timing_of_listing_many_directories() {
  let fs = BlobFs::new(Store::full());
  let root = fs.root();
  let count = 100_000;
  let start = std::time::Instant::now();
  for index in 0..count {
    let name = format!("d{index:06}");
    wait(fs.create(root, &name, Kind::Directory, 0o755, true)).unwrap();
  }
  println!("made {count} directories: {:?}", start.elapsed());

  let start = std::time::Instant::now();
  let (mut listed, mut cursor) = (0, None);
  loop {
    let (entries, next) = wait(fs.readdir(root, cursor, 128)).unwrap();
    listed += entries.len();
    match next {
      Some(next) => cursor = Some(next),
      None => break,
    }
  }
  assert_eq!(listed, count);
  println!("listed them 128 at a time: {:?}", start.elapsed());
}
