use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use pocket_abi::{Errno, Kind, MountCaps, RemoveKind, SysError, SysResult};
use pocket_cas::{CHUNK, ChunkedFs, INLINE, STORE};
use pocket_vfs::{
  Attr, FileSystem, Memory, MemoryObjects, MemoryStore, NodeId, Objects, Op, Page, Txn,
  Version,
};

/// Deterministic bytes that don't repeat within a chunk.
fn noise(seed: u64, len: usize) -> Vec<u8> {
  let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
  (0..len)
    .map(|_| {
      state ^= state << 13;
      state ^= state >> 7;
      state ^= state << 17;
      state.to_le_bytes()[0]
    })
    .collect()
}

/// Asserts two buffers match, without printing megabytes when they don't.
fn same(actual: &[u8], expected: &[u8], what: &str) {
  assert_eq!(actual.len(), expected.len(), "{what}: length");
  if let Some(at) = actual.iter().zip(expected).position(|(a, b)| a != b) {
    panic!("{what}: first difference at byte {at}");
  }
}

fn create(fs: &dyn FileSystem, name: &str) -> NodeId {
  fs.create(fs.root(), name, Kind::File, 0o644, false)
    .wait()
    .unwrap()
}

fn read(fs: &dyn FileSystem, node: NodeId) -> Vec<u8> {
  let size = fs.getattr(node).wait().unwrap().size;
  fs.read(node, 0, u32::try_from(size).unwrap())
    .wait()
    .unwrap()
}

fn chunked() -> (ChunkedFs, Arc<Memory>) {
  let lower = Arc::new(MemoryStore::new(MountCaps::VERSIONED).open());
  (ChunkedFs::over(lower.clone()), lower)
}

/// How many chunk files the lower filesystem holds.
fn chunks(lower: &Memory) -> usize {
  let Ok(store) = lower.lookup(lower.root(), STORE).wait() else {
    return 0;
  };
  let (fanouts, _) = lower.readdir(store, None, 1024).wait().unwrap();
  fanouts
    .iter()
    .map(|fanout| {
      let dir = lower.lookup(store, &fanout.name).wait().unwrap();
      lower.readdir(dir, None, 1024).wait().unwrap().0.len()
    })
    .sum()
}

#[test]
fn contents_match_a_plain_memory_through_random_writes_and_truncates() {
  let (fs, lower) = chunked();
  let plain = Memory::new();
  let ours = create(&fs, "file");
  let theirs = create(&plain, "file");
  let mut seed = 7_u64;
  let mut next = |bound: u64| {
    seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
    (seed >> 33) % bound
  };
  let limit = 3 * CHUNK as u64 + 1000;
  for step in 0..300 {
    match next(10) {
      0..=4 => {
        let offset = next(limit);
        let data = noise(step, usize::try_from(next(CHUNK as u64 / 2)).unwrap());
        assert_eq!(
          fs.write(ours, offset, data.clone()).wait().unwrap(),
          plain.write(theirs, offset, data).wait().unwrap()
        );
      }
      5 | 6 => {
        let data = noise(step, usize::try_from(next(5000)).unwrap());
        assert_eq!(
          fs.append(ours, data.clone()).wait().unwrap(),
          plain.append(theirs, data).wait().unwrap()
        );
      }
      7 | 8 => {
        let attr = Attr {
          size: Some(next(limit)),
          ..Attr::default()
        };
        fs.setattr(ours, attr).wait().unwrap();
        plain.setattr(theirs, attr).wait().unwrap();
      }
      _ => {
        commit(&fs);
        // One file, so no more chunks than it spans: nothing leaked.
        let size = fs.getattr(ours).wait().unwrap().size;
        assert!(chunks(&lower) <= usize::try_from(size.div_ceil(CHUNK as u64)).unwrap());
      }
    }
    let expected = read(&plain, theirs);
    assert_eq!(
      read(&fs, ours).len(),
      expected.len(),
      "size after step {step}"
    );
    if step % 10 == 0 {
      assert!(read(&fs, ours) == expected, "contents after step {step}");
      let offset = next(limit);
      let len = u32::try_from(next(CHUNK as u64 * 2)).unwrap();
      assert!(
        fs.read(ours, offset, len).wait().unwrap()
          == plain.read(theirs, offset, len).wait().unwrap(),
        "range read after step {step}"
      );
    }
  }
  fs.unlink(fs.root(), "file", RemoveKind::File)
    .wait()
    .unwrap();
  commit(&fs);
  assert_eq!(chunks(&lower), 0);
}

#[test]
fn a_checkout_brings_back_each_staged_version() {
  let (fs, _) = chunked();
  let node = create(&fs, "file");
  let first = noise(1, 2 * CHUNK + 10);
  fs.write(node, 0, first.clone()).wait().unwrap();
  let one = fs.stage().wait().unwrap().unwrap().next;
  fs.checkout(Some(&one)).wait().unwrap();

  fs.write(node, CHUNK as u64, b"changed".to_vec())
    .wait()
    .unwrap();
  let two = fs.stage().wait().unwrap().unwrap().next;

  fs.write(node, 0, b"never staged".to_vec()).wait().unwrap();
  fs.checkout(Some(&one)).wait().unwrap();
  same(&read(&fs, node), &first, "first version");
  fs.checkout(Some(&two)).wait().unwrap();
  let mut second = first;
  second[CHUNK..CHUNK + 7].copy_from_slice(b"changed");
  same(&read(&fs, node), &second, "second version");
}

#[test]
fn the_chunk_store_is_hidden_and_reserved() {
  let (fs, lower) = chunked();
  let node = create(&fs, "file");
  let data = noise(9, CHUNK + 1);
  fs.write(node, 0, data.clone()).wait().unwrap();
  fs.stage().wait().unwrap();
  assert!(lower.lookup(lower.root(), STORE).wait().is_ok());

  let (entries, _) = fs.readdir(fs.root(), None, 100).wait().unwrap();
  let names: Vec<_> = entries.iter().map(|entry| entry.name.as_str()).collect();
  assert_eq!(names, ["file"]);
  assert_eq!(
    fs.lookup(fs.root(), STORE).wait().unwrap_err().errno,
    Errno::Enoent
  );
  assert_eq!(
    fs.unlink(fs.root(), STORE, RemoveKind::Recursive)
      .wait()
      .unwrap_err()
      .errno,
    Errno::Eacces
  );
  // The lower file holds a chunkref, not the data.
  assert!(read(&*lower, node).len() < 1000);
  same(&read(&fs, node), &data, "contents");
}

#[test]
fn chunks_nothing_refers_to_are_deleted_at_stage() {
  let (fs, lower) = chunked();
  let node = create(&fs, "file");
  fs.write(node, 0, noise(2, 3 * CHUNK)).wait().unwrap();
  fs.stage().wait().unwrap();
  assert_eq!(chunks(&lower), 3);

  // Rewriting one chunk replaces it.
  fs.write(node, 10, b"x".to_vec()).wait().unwrap();
  fs.stage().wait().unwrap();
  assert_eq!(chunks(&lower), 3);

  // Truncating drops the chunks past the end.
  let attr = Attr {
    size: Some(CHUNK as u64 + 1),
    ..Attr::default()
  };
  fs.setattr(node, attr).wait().unwrap();
  fs.stage().wait().unwrap();
  assert_eq!(chunks(&lower), 2);

  fs.unlink(fs.root(), "file", RemoveKind::File)
    .wait()
    .unwrap();
  fs.stage().wait().unwrap();
  assert_eq!(chunks(&lower), 0);
}

#[test]
fn identical_chunks_are_stored_once_and_zeros_not_at_all() {
  let (fs, lower) = chunked();
  let data = noise(3, 4 * CHUNK);
  for name in ["a", "b"] {
    let node = create(&fs, name);
    fs.write(node, 0, data.clone()).wait().unwrap();
  }
  let sparse = create(&fs, "sparse");
  fs.write(sparse, 100 * CHUNK as u64, b"end".to_vec())
    .wait()
    .unwrap();
  fs.stage().wait().unwrap();
  assert_eq!(chunks(&lower), 5);
  assert_eq!(
    fs.getattr(sparse).wait().unwrap().size,
    100 * CHUNK as u64 + 3
  );
}

/// Stages, then checks out what was staged, as a commit does.
fn commit(fs: &dyn Txn) -> Version {
  let version = fs.stage().wait().unwrap().unwrap().next;
  fs.checkout(Some(&version)).wait().unwrap();
  version
}

fn big(fs: &dyn FileSystem, name: &str, seed: u64) -> NodeId {
  let node = create(fs, name);
  fs.write(node, 0, noise(seed, 2 * CHUNK)).wait().unwrap();
  node
}

#[test]
fn removals_release_chunks_once_every_name_and_handle_is_gone() {
  let (fs, lower) = chunked();
  let root = fs.root();
  let node = big(&fs, "file", 10);
  commit(&fs);
  assert_eq!(chunks(&lower), 2);

  // A second name keeps the file.
  fs.link(node, root, "alias").wait().unwrap();
  fs.unlink(root, "file", RemoveKind::File).wait().unwrap();
  commit(&fs);
  assert_eq!(chunks(&lower), 2);

  // So does an open handle, and the file stays readable.
  fs.open(node).wait().unwrap();
  fs.unlink(root, "alias", RemoveKind::File).wait().unwrap();
  commit(&fs);
  assert_eq!(chunks(&lower), 2);
  assert_eq!(fs.read(node, 0, 10).wait().unwrap(), &noise(10, 10)[..]);

  fs.forget(node);
  commit(&fs);
  assert_eq!(chunks(&lower), 0);
}

#[test]
fn removing_a_tree_or_renaming_over_a_file_releases_its_chunks() {
  let (fs, lower) = chunked();
  let root = fs.root();
  let dir = fs
    .create(root, "dir", Kind::Directory, 0o755, false)
    .wait()
    .unwrap();
  for (index, name) in ["a", "b"].into_iter().enumerate() {
    let node = fs
      .create(dir, name, Kind::File, 0o644, false)
      .wait()
      .unwrap();
    fs.write(node, 0, noise(20 + index as u64, 2 * CHUNK))
      .wait()
      .unwrap();
  }
  big(&fs, "old", 30);
  big(&fs, "new", 31);
  commit(&fs);
  assert_eq!(chunks(&lower), 8);

  fs.unlink(root, "dir", RemoveKind::Recursive)
    .wait()
    .unwrap();
  commit(&fs);
  assert_eq!(chunks(&lower), 4);

  fs.rename(
    (root, "new"),
    (root, "old"),
    pocket_abi::RenameMode::Replace,
  )
  .wait()
  .unwrap();
  commit(&fs);
  assert_eq!(chunks(&lower), 2);
}

#[test]
fn after_a_restore_the_counts_are_rebuilt() {
  let (fs, lower) = chunked();
  let root = fs.root();
  big(&fs, "keep", 40);
  let first = commit(&fs);
  big(&fs, "later", 41);
  commit(&fs);
  assert_eq!(chunks(&lower), 4);

  // Going back to the first version forgets the counts; the next change
  // recounts and drops what only the later version had.
  fs.checkout(Some(&first)).wait().unwrap();
  assert_eq!(chunks(&lower), 2);
  big(&fs, "another", 42);
  commit(&fs);
  assert_eq!(chunks(&lower), 4);
  fs.unlink(root, "another", RemoveKind::File).wait().unwrap();
  commit(&fs);
  assert_eq!(chunks(&lower), 2);
}

#[test]
fn unstaged_writes_are_dropped_by_a_rollback() {
  let (fs, lower) = chunked();
  let node = big(&fs, "file", 50);
  let version = commit(&fs);
  fs.write(node, 0, b"scratch".to_vec()).wait().unwrap();
  fs.checkout(Some(&version)).wait().unwrap();
  same(&read(&fs, node), &noise(50, 2 * CHUNK), "rolled back");
  fs.write(node, 0, b"kept".to_vec()).wait().unwrap();
  // The rollback forgot the counts, so this commit rebuilds them, and the
  // chunk it replaced goes at the next one.
  commit(&fs);
  assert_eq!(chunks(&lower), 3);
  commit(&fs);
  assert_eq!(chunks(&lower), 2);
  assert_eq!(fs.read(node, 0, 4).wait().unwrap(), b"kept");
}

#[test]
fn small_files_live_in_their_chunkref() {
  let (fs, lower) = chunked();
  let node = create(&fs, "file");
  let small = noise(60, INLINE);
  fs.write(node, 0, small.clone()).wait().unwrap();
  commit(&fs);
  assert_eq!(chunks(&lower), 0);
  same(&read(&fs, node), &small, "inline");

  // Growing past the limit moves it into chunks, and shrinking back out.
  fs.append(node, b"!".to_vec()).wait().unwrap();
  commit(&fs);
  assert_eq!(chunks(&lower), 1);
  let attr = Attr {
    size: Some(10),
    ..Attr::default()
  };
  fs.setattr(node, attr).wait().unwrap();
  commit(&fs);
  assert_eq!(chunks(&lower), 0);
  same(&read(&fs, node), &small[..10], "shrunk");
}

/// Objects that count the bytes put into them.
#[derive(Default)]
struct Counting {
  objects: MemoryObjects,
  bytes: AtomicU64,
}

impl Objects for Counting {
  fn get(&self, id: &str) -> Op<Vec<u8>> {
    self.objects.get(id)
  }

  fn put(&self, data: Vec<u8>) -> Op<String> {
    self.bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
    self.objects.put(data)
  }

  fn reserve(&self) -> Op<u64> {
    self.objects.reserve()
  }
}

/// Bytes a durable store saves to commit a 10-byte edit in the middle of a
/// file of `size` bytes, after the file was committed once.
fn saved_for_a_small_edit(fs: &dyn Txn, size: usize, counting: &Counting) -> u64 {
  let node = create(fs, "big");
  fs.write(node, 0, noise(4, size)).wait().unwrap();
  let version = fs.stage().wait().unwrap().unwrap().next;
  fs.checkout(Some(&version)).wait().unwrap();
  let before = counting.bytes.load(Ordering::Relaxed);
  fs.write(node, size as u64 / 2, b"0123456789".to_vec())
    .wait()
    .unwrap();
  fs.stage().wait().unwrap();
  counting.bytes.load(Ordering::Relaxed) - before
}

#[test]
fn a_small_edit_to_a_big_file_saves_one_chunk() {
  let size = 16 << 20;
  let counting = Arc::new(Counting::default());
  let plain = MemoryStore::durable(MountCaps::VERSIONED, counting.clone()).open();
  let whole = saved_for_a_small_edit(&plain, size, &counting);

  let counting = Arc::new(Counting::default());
  let fs =
    ChunkedFs::new(MemoryStore::durable(MountCaps::VERSIONED, counting.clone()).open());
  let chunked = saved_for_a_small_edit(&fs, size, &counting);

  eprintln!(
    "a 10-byte edit to a 16 MiB file saved {whole} bytes plain, {chunked} chunked"
  );
  assert!(whole >= size as u64);
  assert!(chunked < 2 * CHUNK as u64, "{chunked}");
}

/// Timings for the report, not assertions: run with
/// `cargo test --release -p pocket-cas -- --ignored --nocapture`.
#[test]
#[ignore = "prints timings"]
fn timings() {
  use std::time::Instant;

  fn first_write_after_commit(fs: &dyn Txn, size: usize) -> std::time::Duration {
    let node = create(fs, "big");
    fs.write(node, 0, noise(6, size)).wait().unwrap();
    let version = fs.stage().wait().unwrap().unwrap().next;
    fs.checkout(Some(&version)).wait().unwrap();
    let start = Instant::now();
    fs.write(node, size as u64 / 2, b"x".to_vec())
      .wait()
      .unwrap();
    start.elapsed()
  }
  fn commit_one_edit_among(
    fs: &dyn Txn,
    files: usize,
    size: usize,
  ) -> std::time::Duration {
    let nodes: Vec<_> = (0..files)
      .map(|index| {
        let node = create(fs, &format!("f{index}"));
        fs.write(node, 0, noise(index as u64, size)).wait().unwrap();
        node
      })
      .collect();
    let version = fs.stage().wait().unwrap().unwrap().next;
    fs.checkout(Some(&version)).wait().unwrap();
    fs.write(nodes[0], 0, b"edit".to_vec()).wait().unwrap();
    let start = Instant::now();
    fs.stage().wait().unwrap();
    start.elapsed()
  }

  let size = 64 << 20;
  let plain = MemoryStore::new(MountCaps::VERSIONED).open();
  let (fs, _) = chunked();
  eprintln!(
    "first 1-byte write after a commit, 64 MiB file: plain {:?}, chunked {:?}",
    first_write_after_commit(&plain, size),
    first_write_after_commit(&fs, size)
  );

  for (files, size) in [
    (100, 2000),
    (1000, 2000),
    (10_000, 2000),
    (10, CHUNK + 1),
    (100, CHUNK + 1),
    (1000, CHUNK + 1),
  ] {
    let plain = MemoryStore::new(MountCaps::VERSIONED).open();
    let (fs, _) = chunked();
    eprintln!(
      "commit one edit among {files} files of {size} bytes: plain {:?}, chunked {:?}",
      commit_one_edit_among(&plain, files, size),
      commit_one_edit_among(&fs, files, size)
    );
  }
}

/// Two working trees on one versioned store, both at a first version that
/// has `file`, a big file.
fn forks() -> (ChunkedFs, ChunkedFs, NodeId) {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let ours = ChunkedFs::new(store.open());
  let node = big(&ours, "file", 70);
  let base = commit(&ours);
  let theirs = ChunkedFs::new(store.checkout(Some(&base)).unwrap());
  (ours, theirs, node)
}

/// Stages `second` and rebases it onto what `first` staged, as a commit
/// that lost the race does.
fn race(first: &ChunkedFs, second: &ChunkedFs) -> SysResult<Version> {
  let head = first.stage().wait().unwrap().unwrap().next;
  let staged = second.stage().wait().unwrap().unwrap();
  second.rebase(&staged, &head).wait()
}

#[test]
fn forks_that_write_the_same_new_content_merge() {
  let (ours, theirs, _) = forks();
  let data = noise(71, 2 * CHUNK);
  for (fs, name) in [(&ours, "mine"), (&theirs, "yours")] {
    let node = create(fs, name);
    fs.write(node, 0, data.clone()).wait().unwrap();
  }
  let merged = race(&ours, &theirs).unwrap();
  theirs.checkout(Some(&merged)).wait().unwrap();
  for name in ["mine", "yours"] {
    let node = theirs.lookup(theirs.root(), name).wait().unwrap();
    same(&read(&theirs, node), &data, name);
  }
}

#[test]
fn reading_a_chunk_the_other_side_reused_merges() {
  let (ours, theirs, node) = forks();
  // We read the file; they copy it, reusing its chunks.
  read(&ours, node);
  let remark = create(&ours, "remark");
  ours.write(remark, 0, b"read it".to_vec()).wait().unwrap();
  let copy = create(&theirs, "copy");
  theirs.write(copy, 0, noise(70, 2 * CHUNK)).wait().unwrap();
  race(&theirs, &ours).unwrap();
}

#[test]
fn deleting_a_chunk_the_other_side_reused_conflicts_whoever_commits_first() {
  for deleter_first in [true, false] {
    let (ours, theirs, _) = forks();
    // We remove the only file using its chunks, so we delete them; they
    // copy its contents, using the same chunks again.
    ours
      .unlink(ours.root(), "file", RemoveKind::File)
      .wait()
      .unwrap();
    let copy = create(&theirs, "copy");
    theirs.write(copy, 0, noise(70, 2 * CHUNK)).wait().unwrap();
    let result = if deleter_first {
      race(&ours, &theirs)
    } else {
      race(&theirs, &ours)
    };
    let error = result.unwrap_err();
    assert_eq!(error.errno, Errno::Estale, "deleter first: {deleter_first}");
  }
}

#[test]
fn staging_keeps_the_change_time() {
  let (fs, _) = chunked();
  let node = big(&fs, "file", 80);
  let before = fs.getattr(node).wait().unwrap();
  std::thread::sleep(std::time::Duration::from_millis(5));
  commit(&fs);
  let after = fs.getattr(node).wait().unwrap();
  assert_eq!(after.changed, before.changed);
  assert_eq!(after.modified, before.modified);
}

/// A first version with `file` and `gone`, both big, and a draft over it,
/// staged by a working tree that started there without counts: `file`'s
/// second chunk rewritten, `new` added, and `gone` removed.
fn drafted(store: &MemoryStore) -> (Version, Version) {
  let seed = ChunkedFs::new(store.open());
  big(&seed, "file", 90);
  big(&seed, "gone", 91);
  let base = commit(&seed);
  let work = ChunkedFs::new(store.checkout(Some(&base)).unwrap());
  let node = work.lookup(work.root(), "file").wait().unwrap();
  work
    .write(node, CHUNK as u64, b"changed".to_vec())
    .wait()
    .unwrap();
  big(&work, "new", 92);
  work
    .unlink(work.root(), "gone", RemoveKind::File)
    .wait()
    .unwrap();
  let draft = work.stage().wait().unwrap().unwrap().next;
  (base, draft)
}

fn file(fs: &dyn FileSystem, name: &str) -> SysResult<Vec<u8>> {
  let node = fs.lookup(fs.root(), name).wait()?;
  Ok(read(fs, node))
}

/// Checks that `fs` holds what [`drafted`] wrote.
fn holds_the_draft(fs: &dyn FileSystem) {
  let mut edited = noise(90, 2 * CHUNK);
  edited[CHUNK..CHUNK + 7].copy_from_slice(b"changed");
  same(&file(fs, "file").unwrap(), &edited, "file");
  same(&file(fs, "new").unwrap(), &noise(92, 2 * CHUNK), "new");
  assert_eq!(file(fs, "gone").unwrap_err().errno, Errno::Enoent);
}

#[test]
fn a_restore_brings_a_draft_back_on_its_base_and_the_counts_are_rebuilt() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let (base, draft) = drafted(&store);
  let lower = Arc::new(store.checkout(Some(&base)).unwrap());
  let fs = ChunkedFs::over(lower.clone());
  // Read first, so the restore has the base's contents to forget.
  same(&file(&fs, "file").unwrap(), &noise(90, 2 * CHUNK), "base");
  assert!(fs.restores());
  fs.restore(Some(&base), &draft).wait().unwrap();
  assert_eq!(fs.base(), Some(base.clone()));
  holds_the_draft(&fs);
  // The draft kept the chunks only the base used: its tree had no counts,
  // so it couldn't tell they were unused before it staged.
  assert_eq!(chunks(&lower), 7);

  let later = create(&fs, "later");
  fs.write(later, 0, b"later".to_vec()).wait().unwrap();
  let staged = fs.stage().wait().unwrap().unwrap();
  assert_eq!(staged.base, Some(base));
  assert!(!staged.is_unchanged());
  fs.checkout(Some(&staged.next)).wait().unwrap();
  // That stage counted the restored tree, after the lower one staged, so
  // the next deletes what nothing refers to: `gone`'s chunks and `file`'s
  // old second chunk.
  assert_eq!(chunks(&lower), 7);
  commit(&fs);
  assert_eq!(chunks(&lower), 4);
  holds_the_draft(&fs);

  let fresh = ChunkedFs::new(store.checkout(Some(&staged.next)).unwrap());
  holds_the_draft(&fresh);
  assert_eq!(file(&fresh, "later").unwrap(), b"later");
}

#[test]
fn a_commit_after_a_restore_keeps_the_drafts_files() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let (base, draft) = drafted(&store);

  // Checking the draft out would make it the base: a commit would have no
  // changes to carry onto the head.
  let checked_out = ChunkedFs::new(store.checkout(Some(&base)).unwrap());
  checked_out.checkout(Some(&draft)).wait().unwrap();
  assert!(checked_out.stage().wait().unwrap().unwrap().is_unchanged());

  let fs = ChunkedFs::new(store.checkout(Some(&base)).unwrap());
  fs.restore(Some(&base), &draft).wait().unwrap();
  let staged = fs.stage().wait().unwrap().unwrap();
  assert_eq!(staged.base, Some(base.clone()));
  assert!(!staged.is_unchanged());
  // A sandbox commit rebases onto the head, here still the base.
  let committed = fs.rebase(&staged, &base).wait().unwrap();
  holds_the_draft(&ChunkedFs::new(store.checkout(Some(&committed)).unwrap()));
}

#[test]
fn a_restored_draft_rebases_onto_a_head_that_moved() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let (base, draft) = drafted(&store);
  let other = ChunkedFs::new(store.checkout(Some(&base)).unwrap());
  big(&other, "theirs", 93);
  let head = other.stage().wait().unwrap().unwrap().next;

  let fs = ChunkedFs::new(store.checkout(Some(&base)).unwrap());
  fs.restore(Some(&base), &draft).wait().unwrap();
  let staged = fs.stage().wait().unwrap().unwrap();
  let merged = fs.rebase(&staged, &head).wait().unwrap();
  let result = ChunkedFs::new(store.checkout(Some(&merged)).unwrap());
  holds_the_draft(&result);
  same(
    &file(&result, "theirs").unwrap(),
    &noise(93, 2 * CHUNK),
    "theirs",
  );
}

#[test]
fn restoring_reads_puts_them_in_the_lower_filesystem() {
  let (fs, lower) = chunked();
  let reads = pocket_vfs::ReadSet {
    names: [(fs.root(), "notes.txt".to_owned())].into(),
    nodes: [fs.root()].into(),
  };
  fs.restore_reads(&reads).wait().unwrap();
  assert_eq!(lower.reads(), reads);
}

#[test]
fn huge_offsets_and_sizes_are_refused_without_allocating() {
  use pocket_abi::MAX_FILE_SIZE;

  let (fs, lower) = chunked();
  let node = create(&fs, "file");
  fs.write(node, 0, b"abc".to_vec()).wait().unwrap();
  for huge in [
    MAX_FILE_SIZE + 1,
    1 << 40,
    u64::MAX / 2,
    u64::MAX - 1,
    u64::MAX,
  ] {
    let error = fs
      .write(node, huge, b"x".to_vec())
      .wait()
      .expect_err("write");
    assert_eq!(error.errno, Errno::Efbig, "write at {huge}");
    let error = fs
      .write(node, huge - 1, b"xy".to_vec())
      .wait()
      .expect_err("write");
    assert_eq!(error.errno, Errno::Efbig, "write across {huge}");
    let error = fs
      .setattr(
        node,
        Attr {
          size: Some(huge),
          ..Attr::default()
        },
      )
      .wait()
      .expect_err("truncate");
    assert_eq!(error.errno, Errno::Efbig, "truncate to {huge}");
  }
  assert_eq!(read(&fs, node), b"abc");
  assert_eq!(chunks(&lower), 0);
}

/// What `fs` shows for `name`, read through a fresh tree at `version`.
fn committed(store: &MemoryStore, version: &Version, name: &str) -> SysResult<Vec<u8>> {
  file(
    &ChunkedFs::new(store.checkout(Some(version)).unwrap()),
    name,
  )
}

#[test]
fn writes_after_the_stage_survive_adopting_what_was_staged() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let fs = ChunkedFs::new(store.open());
  let node = big(&fs, "file", 100);
  let staged = fs.stage().wait().unwrap().unwrap();

  // A guest writes after the commit staged its tree and before it adopts it.
  let edit = noise(101, 100);
  fs.write(node, CHUNK as u64, edit.clone()).wait().unwrap();
  let later = big(&fs, "later", 102);
  fs.adopt(&staged, &staged.next).wait().unwrap();

  let mut expected = noise(100, 2 * CHUNK);
  expected[CHUNK..CHUNK + 100].copy_from_slice(&edit);
  same(&read(&fs, node), &expected, "edited file");
  same(&read(&fs, later), &noise(102, 2 * CHUNK), "new file");

  // They weren't in the commit, and the next one has them.
  same(
    &committed(&store, &staged.next, "file").unwrap(),
    &noise(100, 2 * CHUNK),
    "first commit",
  );
  assert_eq!(
    committed(&store, &staged.next, "later").unwrap_err().errno,
    Errno::Enoent
  );
  let next = fs.stage().wait().unwrap().unwrap();
  assert_eq!(next.base.as_ref(), Some(&staged.next));
  same(
    &committed(&store, &next.next, "file").unwrap(),
    &expected,
    "second commit",
  );
  same(
    &committed(&store, &next.next, "later").unwrap(),
    &noise(102, 2 * CHUNK),
    "second commit's new file",
  );
}

#[test]
fn a_removal_after_the_stage_survives_adopting_it() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let fs = ChunkedFs::new(store.open());
  big(&fs, "gone", 103);
  big(&fs, "kept", 104);
  let staged = fs.stage().wait().unwrap().unwrap();

  fs.unlink(fs.root(), "gone", RemoveKind::File)
    .wait()
    .unwrap();
  fs.adopt(&staged, &staged.next).wait().unwrap();
  assert_eq!(
    fs.lookup(fs.root(), "gone").wait().unwrap_err().errno,
    Errno::Enoent
  );

  let next = fs.stage().wait().unwrap().unwrap().next;
  assert_eq!(
    committed(&store, &next, "gone").unwrap_err().errno,
    Errno::Enoent
  );
  same(
    &committed(&store, &next, "kept").unwrap(),
    &noise(104, 2 * CHUNK),
    "kept",
  );
}

#[test]
fn writes_after_the_stage_survive_adopting_a_rebased_version() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let first = ChunkedFs::new(store.open());
  big(&first, "file", 105);
  let base = commit(&first);
  let ours = ChunkedFs::new(store.checkout(Some(&base)).unwrap());
  let theirs = ChunkedFs::new(store.checkout(Some(&base)).unwrap());

  big(&theirs, "theirs", 106);
  let head = theirs.stage().wait().unwrap().unwrap().next;
  big(&ours, "ours", 107);
  let staged = ours.stage().wait().unwrap().unwrap();
  let merged = ours.rebase(&staged, &head).wait().unwrap();
  assert_ne!(merged, staged.next);

  // The write lands after the stage and before the commit adopts the merge.
  let late = big(&ours, "late", 108);
  ours.adopt(&staged, &merged).wait().unwrap();

  assert_eq!(ours.base(), Some(merged.clone()));
  for (name, seed) in [("ours", 107), ("theirs", 106), ("late", 108)] {
    let node = ours.lookup(ours.root(), name).wait().unwrap();
    same(&read(&ours, node), &noise(seed, 2 * CHUNK), name);
  }
  assert_eq!(read(&ours, late).len(), 2 * CHUNK);

  let next = ours.stage().wait().unwrap().unwrap();
  assert_eq!(next.base.as_ref(), Some(&merged));
  for (name, seed) in [("ours", 107), ("theirs", 106), ("late", 108)] {
    same(
      &committed(&store, &next.next, name).unwrap(),
      &noise(seed, 2 * CHUNK),
      name,
    );
  }
  assert_eq!(
    committed(&store, &merged, "late").unwrap_err().errno,
    Errno::Enoent
  );
}

#[test]
fn a_checkout_of_what_was_staged_drops_a_write_since_the_stage() {
  // A checkout, unlike an adopt, replaces the tree, so it must not keep what
  // this layer knew about a tree that changed after the stage.
  let (fs, _) = chunked();
  let node = big(&fs, "file", 109);
  let staged = fs.stage().wait().unwrap().unwrap();
  fs.write(node, 0, b"late".to_vec()).wait().unwrap();
  fs.checkout(Some(&staged.next)).wait().unwrap();
  same(&read(&fs, node), &noise(109, 2 * CHUNK), "checked out");
}

#[test]
fn resident_counts_dirty_chunks_and_trim_keeps_them() {
  let (fs, lower) = chunked();
  let node = create(&fs, "dirty");
  let bytes = noise(42, CHUNK + 19);
  fs.write(node, 0, bytes.clone()).wait().unwrap();
  assert!(fs.resident() >= lower.resident() + bytes.len() as u64);
  let before = fs.resident();
  assert_eq!(fs.trim(), 0);
  assert_eq!(fs.resident(), before);
  same(&read(&fs, node), &bytes, "trim preserves dirty chunks");
  let staged = fs.stage().wait().unwrap().unwrap();
  fs.adopt(&staged, &staged.next).wait().unwrap();
  assert!(fs.trim() > 0, "clean decoded chunkrefs can be evicted");
  same(&read(&fs, node), &bytes, "clean chunkrefs reload");
}

#[test]
fn shared_chunk_quota_rejects_growth_without_losing_accepted_data() {
  let budget = pocket_vfs::MemoryBudget::new(2048);
  let first = ChunkedFs::new(Memory::new()).with_memory_budget(budget.clone());
  let second = ChunkedFs::new(Memory::new()).with_memory_budget(budget.clone());
  let a = create(&first, "a");
  let b = create(&second, "b");
  first.write(a, 0, vec![1; 1000]).wait().unwrap();
  assert_eq!(
    second.write(b, 0, vec![2; 1000]).wait().unwrap_err().errno,
    Errno::Edquot
  );
  assert_eq!(second.getattr(b).wait().unwrap().size, 0);
  same(
    &read(&first, a),
    &vec![1; 1000],
    "accepted bytes survive quota rejection",
  );
  drop(first);
  second.write(b, 0, vec![2; 1000]).wait().unwrap();
  drop(second);
  assert_eq!(budget.used(), 0);
}

#[test]
fn failed_chunk_storage_keeps_the_accepted_dirty_buffer() {
  let lower = MemoryStore::new(MountCaps::VERSIONED)
    .with_dirty_budget(pocket_vfs::MemoryBudget::new(1024))
    .open();
  let fs = ChunkedFs::new(lower);
  let node = create(&fs, "data");
  let bytes = noise(91, CHUNK);
  fs.write(node, 0, bytes.clone()).wait().unwrap();
  assert_eq!(fs.stage().wait().unwrap_err().errno, Errno::Edquot);
  same(&read(&fs, node), &bytes, "failed stage retains its input");
  assert!(fs.resident() >= bytes.len() as u64);
}

#[test]
fn retrying_failed_chunk_storage_rewrites_the_entire_chunk() {
  let budget = pocket_vfs::MemoryBudget::new(2 * CHUNK as u64);
  let lower = MemoryStore::new(MountCaps::VERSIONED)
    .with_dirty_budget(budget.clone())
    .open();
  let fs = ChunkedFs::new(lower);
  let node = create(&fs, "data");
  let bytes = noise(93, CHUNK);
  fs.write(node, 0, bytes.clone()).wait().unwrap();
  let occupied = budget.reserve(budget.limit()).unwrap();
  assert_eq!(fs.stage().wait().unwrap_err().errno, Errno::Edquot);
  drop(occupied);
  let staged = fs.stage().wait().unwrap().unwrap();
  fs.adopt(&staged, &staged.next).wait().unwrap();
  same(
    &read(&fs, node),
    &bytes,
    "retry must not reuse an empty chunk left by failure",
  );
}

struct ShortWrites {
  memory: Arc<Memory>,
  maximum: Arc<AtomicUsize>,
  remaining: Arc<AtomicUsize>,
  unlinks: Arc<AtomicBool>,
}

impl FileSystem for ShortWrites {
  fn caps(&self) -> MountCaps {
    self.memory.caps()
  }
  fn root(&self) -> NodeId {
    self.memory.root()
  }
  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId> {
    self.memory.lookup(dir, name)
  }
  fn parent(&self, node: NodeId) -> Op<Option<(NodeId, String)>> {
    self.memory.parent(node)
  }
  fn getattr(&self, node: NodeId) -> Op<pocket_abi::Metadata> {
    self.memory.getattr(node)
  }
  fn create(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<NodeId> {
    self.memory.create(dir, name, kind, mode, exclusive)
  }
  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    self.memory.read(node, offset, len)
  }
  fn write(&self, node: NodeId, offset: u64, mut data: Vec<u8>) -> Op<u64> {
    data.truncate(self.maximum.load(Ordering::Relaxed));
    let remaining = self.remaining.load(Ordering::Relaxed);
    data.truncate(remaining);
    self
      .remaining
      .store(remaining - data.len(), Ordering::Relaxed);
    self.memory.write(node, offset, data)
  }
  fn setattr(&self, node: NodeId, attr: Attr) -> Op<()> {
    self.memory.setattr(node, attr)
  }
  fn readdir(&self, dir: NodeId, cursor: Option<String>, limit: u32) -> Op<Page> {
    self.memory.readdir(dir, cursor, limit)
  }
  fn unlink(&self, dir: NodeId, name: &str, kind: RemoveKind) -> Op<()> {
    if !self.unlinks.load(Ordering::Relaxed) {
      return Op::err(SysError::io("unlink refused"));
    }
    self.memory.unlink(dir, name, kind)
  }
}

impl Txn for ShortWrites {}

fn short(maximum: usize) -> (ChunkedFs, Arc<Memory>, Arc<AtomicUsize>) {
  let memory = Arc::new(MemoryStore::new(MountCaps::VERSIONED).open());
  let maximum = Arc::new(AtomicUsize::new(maximum));
  let fs = ChunkedFs::new(ShortWrites {
    memory: memory.clone(),
    maximum: maximum.clone(),
    remaining: Arc::new(AtomicUsize::new(usize::MAX)),
    unlinks: Arc::new(AtomicBool::new(true)),
  });
  (fs, memory, maximum)
}

#[test]
fn chunk_and_reference_storage_complete_short_writes() {
  let (fs, ..) = short(64);
  let node = create(&fs, "data");
  let bytes = noise(97, CHUNK + 37);
  fs.write(node, 0, bytes.clone()).wait().unwrap();
  fs.stage().wait().unwrap();
  fs.trim();
  same(
    &read(&fs, node),
    &bytes,
    "partial lower writes are completed",
  );
}

#[test]
fn a_failed_chunk_write_leaves_no_chunk_and_the_retry_stores_all_of_it() {
  let (fs, memory, maximum) = short(0);
  let node = create(&fs, "data");
  let bytes = noise(101, CHUNK);
  fs.write(node, 0, bytes.clone()).wait().unwrap();
  assert_eq!(fs.stage().wait().unwrap_err().errno, Errno::Eio);
  assert_eq!(chunks(&memory), 0);
  same(
    &read(&fs, node),
    &bytes,
    "a failed stage keeps accepted contents",
  );
  maximum.store(usize::MAX, Ordering::Relaxed);
  fs.stage().wait().unwrap();
  assert_eq!(chunks(&memory), 1);
  fs.trim();
  same(&read(&fs, node), &bytes, "the retried chunk is whole");
}

#[test]
fn a_partial_chunk_left_by_a_failed_unlink_is_rewritten_on_retry() {
  let memory = Arc::new(MemoryStore::new(MountCaps::VERSIONED).open());
  let remaining = Arc::new(AtomicUsize::new(100));
  let unlinks = Arc::new(AtomicBool::new(false));
  let fs = ChunkedFs::new(ShortWrites {
    memory: memory.clone(),
    maximum: Arc::new(AtomicUsize::new(usize::MAX)),
    remaining: remaining.clone(),
    unlinks: unlinks.clone(),
  });
  let node = create(&fs, "data");
  let bytes = noise(103, CHUNK);
  fs.write(node, 0, bytes.clone()).wait().unwrap();
  assert_eq!(fs.stage().wait().unwrap_err().errno, Errno::Eio);
  assert_eq!(chunks(&memory), 1);
  remaining.store(usize::MAX, Ordering::Relaxed);
  assert_eq!(fs.stage().wait().unwrap_err().errno, Errno::Eio);
  unlinks.store(true, Ordering::Relaxed);
  fs.stage().wait().unwrap();
  fs.trim();
  same(
    &read(&fs, node),
    &bytes,
    "the retry replaced the partial chunk",
  );
}

#[test]
fn a_full_quota_still_flushes_a_small_file_grown_by_truncation() {
  let budget = pocket_vfs::MemoryBudget::new(1 << 20);
  let fs = ChunkedFs::new(Memory::new()).with_memory_budget(budget.clone());
  let node = create(&fs, "small");
  fs.setattr(
    node,
    Attr {
      size: Some(10_000),
      ..Attr::default()
    },
  )
  .wait()
  .unwrap();
  let occupied = budget.reserve(budget.limit() - budget.used()).unwrap();
  let staged = fs.stage().wait().unwrap().unwrap();
  fs.adopt(&staged, &staged.next).wait().unwrap();
  same(&read(&fs, node), &vec![0; 10_000], "the grown file flushed");
  drop(occupied);
}

#[test]
fn independent_chunked_views_cannot_lock_stale_cached_files() {
  use pocket_abi::LockKind;

  let lower = Arc::new(Memory::new());
  let first = ChunkedFs::over(lower.clone());
  let node = create(&first, "db");
  first.write(node, 0, b"before".to_vec()).wait().unwrap();
  first.stage().wait().unwrap();
  let second = ChunkedFs::over(lower.clone());
  assert_eq!(second.read(node, 0, 6).wait().unwrap(), b"before");
  first.write(node, 0, b"after!".to_vec()).wait().unwrap();
  first.stage().wait().unwrap();
  assert_eq!(second.read(node, 0, 6).wait().unwrap(), b"before");
  let mut owner = first.lock_handle(node).unwrap();
  owner.lock(LockKind::Exclusive, None).unwrap();
  assert_eq!(second.lock_handle(node).unwrap_err().errno, Errno::Ebusy);
  assert!(owner.held());
  drop(first);
  assert_eq!(lower.lock_handle(node).unwrap_err().errno, Errno::Enosys);
  drop(owner);
  assert_eq!(second.lock_handle(node).unwrap_err().errno, Errno::Ebusy);
  let fresh = ChunkedFs::over(lower);
  assert_eq!(fresh.read(node, 0, 6).wait().unwrap(), b"after!");
  fresh
    .lock_handle(node)
    .unwrap()
    .lock(LockKind::Exclusive, None)
    .unwrap();
}

#[test]
fn chunked_file_locks_preserve_dirty_cache_when_restoration_is_refused() {
  use pocket_abi::LockKind;

  let fs = ChunkedFs::new(Memory::new());
  let node = create(&fs, "db");
  fs.write(node, 0, b"before".to_vec()).wait().unwrap();
  let version = fs.stage().wait().unwrap().unwrap().next;
  fs.write(node, 0, b"after!".to_vec()).wait().unwrap();
  let mut owner = fs.lock_handle(node).unwrap();
  owner.lock(LockKind::Shared, None).unwrap();
  assert_eq!(
    fs.checkout(Some(&version)).wait().unwrap_err().errno,
    Errno::Ebusy
  );
  assert_eq!(fs.read(node, 0, 6).wait().unwrap(), b"after!");
  assert_eq!(
    fs.restore(None, &version).wait().unwrap_err().errno,
    Errno::Ebusy
  );
  assert_eq!(fs.read(node, 0, 6).wait().unwrap(), b"after!");
  owner.unlock(None).unwrap();
  let saved = fs.stage().wait().unwrap().unwrap().next;
  fs.checkout(Some(&version)).wait().unwrap();
  assert_eq!(fs.read(node, 0, 6).wait().unwrap(), b"before");
  fs.restore(None, &saved).wait().unwrap();
  assert_eq!(fs.read(node, 0, 6).wait().unwrap(), b"after!");
}

#[test]
fn filesystem_wrappers_preserve_control_classification() {
  let fs = ChunkedFs::new(pocket_vfs::Offload::new(
    Memory::new(),
    pocket_vfs::BlockingPool::inline(),
  ));
  assert_eq!(
    fs.control_effect(fs.root(), pocket_vfs::ADDRESSED, None)
      .unwrap(),
    pocket_abi::Effect::Read {
      isolation: pocket_abi::Isolation::Snapshot
    }
  );
  let mark = serde_json::Value::Bool(true);
  assert_eq!(
    fs.control_effect(fs.root(), pocket_vfs::ADDRESSED, Some(&mark))
      .unwrap(),
    pocket_abi::Effect::Staged
  );
  assert_eq!(
    fs.control(fs.root(), pocket_vfs::ADDRESSED, Some(mark.clone()))
      .wait()
      .unwrap(),
    mark
  );
  assert_eq!(
    fs.control_effect(fs.root(), "unknown", None)
      .unwrap_err()
      .errno,
    Errno::Enosys
  );
}
