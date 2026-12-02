use pocket_contracts::VmBytes;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use pocket_abi::{Conflicts, Errno, Kind, MountCaps, SysError, SysResult};
use pocket_vfs::{
  ADDRESSED, FileSystem, Memory, MemoryObjects, MemoryStore, Objects, Op, Txn,
};

/// Objects that count the gets made of them.
#[derive(Default)]
struct Counting {
  objects: MemoryObjects,
  gets: AtomicU64,
}

impl Objects for Counting {
  fn get(&self, id: &str) -> Op<Vec<u8>> {
    self.gets.fetch_add(1, Ordering::Relaxed);
    self.objects.get(id)
  }

  fn put(&self, data: Vec<u8>) -> Op<String> {
    self.objects.put(data)
  }

  fn reserve(&self) -> Op<u64> {
    self.objects.reserve()
  }
}

#[test]
fn a_durable_checkout_loads_each_file_on_first_read() {
  let objects = Arc::new(Counting::default());
  let fs = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  let root = fs.root();
  for (name, size) in [("a", 10), ("b", 20_000), ("c", 3)] {
    let node = fs
      .create(root, name, Kind::File, 0o644, false)
      .wait()
      .unwrap();
    fs.write(node, 0, VmBytes::unbudgeted(vec![7; size]))
      .wait()
      .unwrap();
  }
  let version = fs.stage().wait().unwrap().unwrap().next;

  // A store with nothing cached, as in a later process.
  let reopened = MemoryStore::durable(MountCaps::VERSIONED, objects.clone());
  let before = objects.gets.load(Ordering::Relaxed);
  let fs = reopened.checkout(Some(&version)).unwrap();
  let b = fs.lookup(root, "b").wait().unwrap();
  assert_eq!(fs.getattr(b).wait().unwrap().size, 20_000);
  assert_eq!(
    objects.gets.load(Ordering::Relaxed) - before,
    1,
    "only the tree"
  );

  assert_eq!(fs.read(b, 19_998, 10).wait().unwrap(), [7, 7]);
  fs.read(b, 0, 10).wait().unwrap();
  assert_eq!(
    objects.gets.load(Ordering::Relaxed) - before,
    2,
    "and b, once"
  );

  // Writing to a loaded file, and staging, still work.
  fs.write(b, 0, VmBytes::unbudgeted(vec![1])).wait().unwrap();
  let next = fs.stage().wait().unwrap().unwrap().next;
  let fs = reopened.checkout(Some(&next)).unwrap();
  let b = fs.lookup(root, "b").wait().unwrap();
  assert_eq!(fs.read(b, 0, 2).wait().unwrap(), [1, 7]);
}

/// Two working trees at a version holding `dir`, marked addressed or not,
/// each of which creates `dir/same` with the same contents. Returns how
/// the second one's rebase went.
fn both_create(addressed: bool) -> SysResult<()> {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let ours = store.open();
  let root = ours.root();
  let dir = ours
    .create(root, "dir", Kind::Directory, 0o755, false)
    .wait()
    .unwrap();
  if addressed {
    ours
      .control(
        dir,
        ADDRESSED,
        Some(pocket_contracts::VmBuffer::unbudgeted(
          serde_json::Value::Bool(true).into(),
        )),
      )
      .wait()
      .unwrap();
  }
  let base = ours.stage().wait().unwrap().unwrap().next;
  ours.checkout(Some(&base)).wait().unwrap();
  let theirs = store.checkout(Some(&base)).unwrap();
  for fs in [&ours, &theirs] {
    let node = fs
      .create(dir, "same", Kind::File, 0o444, true)
      .wait()
      .unwrap();
    fs.write(node, 0, VmBytes::unbudgeted(b"contents".to_vec()))
      .wait()
      .unwrap();
  }
  let head = theirs.stage().wait().unwrap().unwrap().next;
  let staged = ours.stage().wait().unwrap().unwrap();
  ours.rebase(&staged, &head).wait().map(drop)
}

#[test]
fn identical_creations_merge_only_in_an_addressed_directory() {
  both_create(true).unwrap();
  // Elsewhere an exclusive create is a lock, and two can't both hold it.
  assert_eq!(both_create(false).unwrap_err().errno, Errno::Estale);
}

/// Writes `text` to the file `name` at the root of `fs`.
fn put_file(fs: &Memory, name: &str, text: &str) {
  let root = fs.root();
  let node = fs
    .create(root, name, Kind::File, 0o644, false)
    .wait()
    .unwrap();
  fs.write(node, 0, VmBytes::unbudgeted(text.as_bytes().to_vec()))
    .wait()
    .unwrap();
}

fn file(fs: &Memory, name: &str) -> SysResult<String> {
  let node = fs.lookup(fs.root(), name).wait()?;
  Ok(String::from_utf8(fs.read(node, 0, 1024).wait()?).unwrap())
}

fn gets(objects: &Counting) -> u64 {
  objects.gets.load(Ordering::Relaxed)
}

#[test]
fn a_durable_store_evicts_old_trees_and_loads_them_again() {
  let objects = Arc::new(Counting::default());
  let store = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).with_cache(2);
  let fs = store.open();
  let mut versions = Vec::new();
  for index in 0..5 {
    put_file(&fs, "n.txt", &index.to_string());
    let version = fs.stage().wait().unwrap().unwrap().next;
    fs.checkout(Some(&version)).wait().unwrap();
    versions.push(version);
  }
  assert_eq!(store.versions(), 2);

  let before = gets(&objects);
  let old = store.checkout(Some(&versions[0])).unwrap();
  assert_eq!(file(&old, "n.txt").unwrap(), "0");
  assert!(gets(&objects) > before, "the evicted tree loaded again");
  assert_eq!(store.versions(), 2);

  // A store without objects can't evict: its trees are the only copy.
  let memory = MemoryStore::new(MountCaps::VERSIONED).with_cache(1);
  let fs = memory.open();
  for index in 0..3 {
    put_file(&fs, "n.txt", &index.to_string());
    fs.stage().wait().unwrap();
  }
  assert_eq!(memory.versions(), 3);
}

#[test]
fn a_rebase_loads_its_evicted_base_head_and_next() {
  let objects = Arc::new(Counting::default());
  let store = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).with_cache(1);
  let seed = store.open();
  put_file(&seed, "shared.txt", "base");
  let base = seed.stage().wait().unwrap().unwrap().next;

  let ours = store.checkout(Some(&base)).unwrap();
  let theirs = store.checkout(Some(&base)).unwrap();
  put_file(&theirs, "theirs.txt", "from them");
  let head = theirs.stage().wait().unwrap().unwrap().next;
  put_file(&ours, "ours.txt", "from us");
  let staged = ours.stage().wait().unwrap().unwrap();
  // A stage elsewhere evicts the last of them.
  let other = store.open();
  put_file(&other, "unrelated.txt", "x");
  other.stage().wait().unwrap();
  assert_eq!(store.versions(), 1);

  let before = gets(&objects);
  let merged = ours.rebase(&staged, &head).wait().unwrap();
  assert!(
    gets(&objects) >= before + 3,
    "base, head and next all loaded again"
  );
  ours.checkout(Some(&merged)).wait().unwrap();
  assert_eq!(file(&ours, "shared.txt").unwrap(), "base");
  assert_eq!(file(&ours, "theirs.txt").unwrap(), "from them");
  assert_eq!(file(&ours, "ours.txt").unwrap(), "from us");

  // The merged tree loads intact in a store that never saw it.
  let fresh = MemoryStore::durable(MountCaps::VERSIONED, objects.clone())
    .checkout(Some(&merged))
    .unwrap();
  assert_eq!(file(&fresh, "theirs.txt").unwrap(), "from them");
  assert_eq!(file(&fresh, "ours.txt").unwrap(), "from us");
}

#[test]
fn a_restored_tree_keeps_its_base_and_counts_every_difference_as_written() {
  let objects = Arc::new(MemoryObjects::default());
  let store = MemoryStore::durable(MountCaps::VERSIONED, objects.clone());
  let seed = store.open();
  put_file(&seed, "kept.txt", "kept");
  put_file(&seed, "edited.txt", "before");
  put_file(&seed, "removed.txt", "gone soon");
  let base = seed.stage().wait().unwrap().unwrap().next;

  let work = store.checkout(Some(&base)).unwrap();
  let edited = work.lookup(work.root(), "edited.txt").wait().unwrap();
  work
    .write(edited, 0, VmBytes::unbudgeted(b"after!".to_vec()))
    .wait()
    .unwrap();
  put_file(&work, "added.txt", "new");
  work
    .unlink(work.root(), "removed.txt", pocket_abi::RemoveKind::File)
    .wait()
    .unwrap();
  let draft = work.stage().wait().unwrap().unwrap().next;

  // Another process, with only the objects, restores the draft over the base.
  let reopened = MemoryStore::durable(MountCaps::VERSIONED, objects);
  let restored = reopened.checkout(Some(&base)).unwrap();
  assert!(restored.restores());
  restored.restore(Some(&base), &draft).wait().unwrap();
  assert_eq!(restored.base(), Some(base.clone()));
  assert!(restored.is_dirty());
  assert_eq!(file(&restored, "edited.txt").unwrap(), "after!");
  assert_eq!(file(&restored, "added.txt").unwrap(), "new");
  assert_eq!(file(&restored, "kept.txt").unwrap(), "kept");
  assert_eq!(
    file(&restored, "removed.txt").unwrap_err().errno,
    Errno::Enoent
  );

  // The head moved on meanwhile: the restored writes rebase onto it.
  let other = reopened.checkout(Some(&base)).unwrap();
  put_file(&other, "theirs.txt", "theirs");
  let head = other.stage().wait().unwrap().unwrap().next;
  let staged = restored.stage().wait().unwrap().unwrap();
  assert_eq!(staged.base, Some(base));
  let merged = restored.rebase(&staged, &head).wait().unwrap();
  let result = reopened.checkout(Some(&merged)).unwrap();
  assert_eq!(file(&result, "theirs.txt").unwrap(), "theirs");
  assert_eq!(file(&result, "edited.txt").unwrap(), "after!");
  assert_eq!(file(&result, "added.txt").unwrap(), "new");
  assert_eq!(
    file(&result, "removed.txt").unwrap_err().errno,
    Errno::Enoent
  );
}

#[test]
fn restoring_a_version_over_itself_writes_nothing() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let seed = store.open();
  put_file(&seed, "a.txt", "a");
  let version = seed.stage().wait().unwrap().unwrap().next;
  let work = store.checkout(Some(&version)).unwrap();
  work.restore(Some(&version), &version).wait().unwrap();
  assert!(!work.is_dirty());
  assert!(work.stage().wait().unwrap().unwrap().is_unchanged());
}

/// A durable version holding files `a` (10 KiB of 1s) and `b` (20 KiB of
/// 2s), in a store reopened with nothing loaded, as in a later process.
fn stored_files(objects: &Arc<Counting>) -> (MemoryStore, pocket_vfs::Version) {
  let fs = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  let root = fs.root();
  for (name, byte, size) in [("a", 1, 10_240), ("b", 2, 20_480)] {
    let node = fs
      .create(root, name, Kind::File, 0o644, false)
      .wait()
      .unwrap();
    fs.write(node, 0, VmBytes::unbudgeted(vec![byte; size]))
      .wait()
      .unwrap();
  }
  let version = fs.stage().wait().unwrap().unwrap().next;
  (
    MemoryStore::durable(MountCaps::VERSIONED, objects.clone()),
    version,
  )
}

fn read_all(fs: &Memory, name: &str) -> Vec<u8> {
  let node = fs.lookup(fs.root(), name).wait().unwrap();
  fs.read(node, 0, 1 << 20).wait().unwrap()
}

#[test]
fn loaded_files_are_counted_and_trimmed_files_load_again() {
  let objects = Arc::new(Counting::default());
  let (store, version) = stored_files(&objects);
  let fs = store.checkout(Some(&version)).unwrap();
  assert_eq!(store.loaded_bytes(), 0);
  let before = fs.resident();

  assert_eq!(read_all(&fs, "a"), vec![1; 10_240]);
  assert_eq!(read_all(&fs, "b"), vec![2; 20_480]);
  assert_eq!(store.loaded_bytes(), 30_720);
  assert!(
    fs.resident() >= before + 30_720,
    "one working tree holds the file cache and its read-set metadata"
  );

  let gets_before = gets(&objects);
  assert!(fs.trim() >= 30_720);
  assert_eq!(store.loaded_bytes(), 0);
  assert_eq!(store.evicted(), (2, 30_720));
  assert!(fs.resident() < before + 30_720);

  // They load again, correctly, once each.
  assert_eq!(read_all(&fs, "b"), vec![2; 20_480]);
  assert_eq!(read_all(&fs, "b"), vec![2; 20_480]);
  assert_eq!(read_all(&fs, "a"), vec![1; 10_240]);
  assert_eq!(gets(&objects) - gets_before, 2);
  assert_eq!(store.loaded_bytes(), 30_720);
}

#[test]
fn written_bytes_are_never_trimmed() {
  let objects = Arc::new(Counting::default());
  let (store, version) = stored_files(&objects);
  let fs = store.checkout(Some(&version)).unwrap();
  // Without the cached tree, which a trim drops, only the working tree's
  // own memory counts.
  fs.trim();
  let before = fs.resident();

  // Writing to a stored file makes it the working tree's own.
  let a = fs.lookup(fs.root(), "a").wait().unwrap();
  fs.write(a, 0, VmBytes::unbudgeted(vec![9; 4]))
    .wait()
    .unwrap();
  put_file(&fs, "new", "fresh and uncommitted");
  assert!(fs.resident() >= before + 10_240 + 21);
  assert_eq!(
    store.loaded_bytes(),
    0,
    "the load it copied from went with the stored node"
  );

  fs.trim();
  assert!(fs.resident() >= before + 10_240 + 21, "the writes stay");
  let gets_before = gets(&objects);
  let a = read_all(&fs, "a");
  assert_eq!(&a[..5], &[9, 9, 9, 9, 1]);
  assert_eq!(a.len(), 10_240);
  assert_eq!(file(&fs, "new").unwrap(), "fresh and uncommitted");
  assert_eq!(gets(&objects), gets_before, "nothing loaded again");
}

#[test]
fn a_bounded_file_cache_drops_the_oldest_loads() {
  let objects = Arc::new(Counting::default());
  let (store, version) = stored_files(&objects);
  let store = store.with_file_cache(25_000);
  let fs = store.checkout(Some(&version)).unwrap();
  read_all(&fs, "a");
  assert_eq!(store.loaded_bytes(), 10_240);
  read_all(&fs, "b");
  assert_eq!(store.loaded_bytes(), 20_480, "a went to make room for b");
  let gets_before = gets(&objects);
  assert_eq!(read_all(&fs, "a"), vec![1; 10_240]);
  assert_eq!(gets(&objects) - gets_before, 1);
}

#[test]
fn a_store_without_objects_trims_nothing() {
  let fs = Memory::new();
  put_file(&fs, "only", "copy");
  let resident = fs.resident();
  assert!(resident > 0);
  assert_eq!(fs.trim(), 0);
  assert_eq!(fs.resident(), resident);
  assert_eq!(file(&fs, "only").unwrap(), "copy");
}

#[test]
fn working_trees_share_their_stores_memory() {
  let objects = Arc::new(Counting::default());
  let (store, version) = stored_files(&objects);
  let one = store.checkout(Some(&version)).unwrap();
  read_all(&one, "b");
  let alone = one.resident();
  let two = store.checkout(Some(&version)).unwrap();
  assert!(one.resident() < alone, "the load is shared out");
  assert!(two.resident() >= 20_480 / 2);
  drop(two);
  assert_eq!(one.resident(), alone);
}

/// Writes `text` over the start of the existing file `name` at the root.
fn overwrite(fs: &Memory, name: &str, text: &str) {
  let node = fs.lookup(fs.root(), name).wait().unwrap();
  fs.write(node, 0, VmBytes::unbudgeted(text.as_bytes().to_vec()))
    .wait()
    .unwrap();
}

#[test]
fn a_write_after_staging_is_still_checked_against_a_rebased_commit() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let seed = store.open();
  put_file(&seed, "f.txt", "base");
  let base = seed.stage().wait().unwrap().unwrap().next;
  let ours = store.checkout(Some(&base)).unwrap();
  let theirs = store.checkout(Some(&base)).unwrap();

  // We stage something else, and write f.txt while our commit runs.
  put_file(&ours, "a.txt", "a");
  let staged = ours.stage().wait().unwrap().unwrap();
  overwrite(&ours, "f.txt", "ours");
  // They commit their own f.txt first, so our commit rebases onto theirs.
  overwrite(&theirs, "f.txt", "them");
  let head = theirs.stage().wait().unwrap().unwrap().next;
  let version = ours.rebase(&staged, &head).wait().unwrap();
  ours.adopt(&staged, &version).wait().unwrap();

  // Our write stays, on the version we staged, not on theirs.
  assert_eq!(file(&ours, "f.txt").unwrap(), "ours");
  assert_eq!(ours.base(), Some(staged.next.clone()));
  // So the next commit rebases it onto theirs, and both wrote f.txt.
  let next = ours.stage().wait().unwrap().unwrap();
  assert_eq!(next.base, Some(staged.next));
  let error = ours.rebase(&next, &version).wait().unwrap_err();
  assert_eq!(error.errno, Errno::Estale, "{error}");
}

#[test]
fn a_write_after_staging_that_conflicts_with_nothing_lands_on_the_rebased_commit() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let seed = store.open();
  put_file(&seed, "f.txt", "base");
  let base = seed.stage().wait().unwrap().unwrap().next;
  let ours = store.checkout(Some(&base)).unwrap();
  let theirs = store.checkout(Some(&base)).unwrap();

  put_file(&ours, "a.txt", "a");
  let staged = ours.stage().wait().unwrap().unwrap();
  put_file(&ours, "late.txt", "late");
  overwrite(&ours, "a.txt", "b");
  put_file(&theirs, "b.txt", "b");
  overwrite(&theirs, "f.txt", "them");
  let head = theirs.stage().wait().unwrap().unwrap().next;
  let version = ours.rebase(&staged, &head).wait().unwrap();
  ours.adopt(&staged, &version).wait().unwrap();

  assert_eq!(ours.base(), Some(version.clone()));
  for (name, text) in [
    ("a.txt", "b"),
    ("late.txt", "late"),
    ("b.txt", "b"),
    ("f.txt", "them"),
  ] {
    assert_eq!(file(&ours, name).unwrap(), text, "{name}");
  }
  // The late writes are what the next commit adds to that version.
  let next = ours.stage().wait().unwrap().unwrap();
  assert_eq!(next.base, Some(version.clone()));
  let committed = store.checkout(Some(&next.next)).unwrap();
  assert_eq!(file(&committed, "late.txt").unwrap(), "late");
  assert_eq!(file(&committed, "f.txt").unwrap(), "them");
  let previous = store.checkout(Some(&version)).unwrap();
  assert_eq!(file(&previous, "a.txt").unwrap(), "a");
}

#[test]
fn a_read_after_staging_of_a_file_the_rebase_changed_keeps_the_staged_base() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let seed = store.open();
  put_file(&seed, "f.txt", "base");
  let base = seed.stage().wait().unwrap().unwrap().next;
  let ours = store.checkout(Some(&base)).unwrap();
  let theirs = store.checkout(Some(&base)).unwrap();

  put_file(&ours, "a.txt", "a");
  let staged = ours.stage().wait().unwrap().unwrap();
  assert_eq!(file(&ours, "f.txt").unwrap(), "base");
  overwrite(&theirs, "f.txt", "them");
  let head = theirs.stage().wait().unwrap().unwrap().next;
  let version = ours.rebase(&staged, &head).wait().unwrap();
  ours.adopt(&staged, &version).wait().unwrap();

  // What we read is gone from the head, so the read stays to be checked.
  assert_eq!(ours.base(), Some(staged.next.clone()));
  overwrite(&ours, "a.txt", "b");
  let next = ours.stage().wait().unwrap().unwrap();
  assert_eq!(
    ours.rebase(&next, &version).wait().unwrap_err().errno,
    Errno::Estale
  );
}

#[test]
fn a_rebased_commit_with_nothing_touched_since_staging_checks_the_head_out() {
  let store = MemoryStore::new(MountCaps::VERSIONED);
  let seed = store.open();
  put_file(&seed, "f.txt", "base");
  let base = seed.stage().wait().unwrap().unwrap().next;
  let ours = store.checkout(Some(&base)).unwrap();
  let theirs = store.checkout(Some(&base)).unwrap();

  put_file(&ours, "a.txt", "a");
  let staged = ours.stage().wait().unwrap().unwrap();
  put_file(&theirs, "b.txt", "b");
  let head = theirs.stage().wait().unwrap().unwrap().next;
  let version = ours.rebase(&staged, &head).wait().unwrap();
  ours.adopt(&staged, &version).wait().unwrap();

  assert_eq!(ours.base(), Some(version));
  assert_eq!(file(&ours, "b.txt").unwrap(), "b");
  assert!(!ours.is_dirty());
}

/// Objects that run a hook, once, the next time something is read from
/// them.
#[derive(Default)]
struct Hooked {
  objects: MemoryObjects,
  hook: std::sync::Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

impl Objects for Hooked {
  fn get(&self, id: &str) -> Op<Vec<u8>> {
    let hook = self.hook.lock().unwrap().take();
    if let Some(hook) = hook {
      hook();
    }
    self.objects.get(id)
  }

  fn put(&self, data: Vec<u8>) -> Op<String> {
    self.objects.put(data)
  }

  fn reserve(&self) -> Op<u64> {
    self.objects.reserve()
  }
}

#[test]
fn a_write_made_while_adopt_loads_a_tree_survives_it() {
  let objects = Arc::new(Hooked::default());
  let store = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).with_cache(1);
  let seed = store.open();
  put_file(&seed, "f.txt", "base");
  let base = seed.stage().wait().unwrap().unwrap().next;
  let ours = Arc::new(store.checkout(Some(&base)).unwrap());
  let theirs = store.checkout(Some(&base)).unwrap();

  put_file(&ours, "a.txt", "a");
  let staged = ours.stage().wait().unwrap().unwrap();
  put_file(&theirs, "b.txt", "b");
  let head = theirs.stage().wait().unwrap().unwrap().next;
  let version = ours.rebase(&staged, &head).wait().unwrap();
  // A stage elsewhere evicts the rebased version, so adopting loads it.
  let other = store.open();
  put_file(&other, "unrelated.txt", "x");
  other.stage().wait().unwrap();

  // While adopt loads it, a guest writes. The hook gives the write a while
  // to land: it can't while adopt holds the tree, so it lands after.
  let writer = Arc::new(std::sync::Mutex::new(None));
  let (handle, guest) = (writer.clone(), ours.clone());
  *objects.hook.lock().unwrap() = Some(Box::new(move || {
    let (done, landed) = std::sync::mpsc::channel();
    *handle.lock().unwrap() = Some(std::thread::spawn(move || {
      put_file(&guest, "late.txt", "late");
      let _ = done.send(());
    }));
    let _ = landed.recv_timeout(std::time::Duration::from_millis(300));
  }));
  ours.adopt(&staged, &version).wait().unwrap();
  let writer = writer.lock().unwrap().take().expect("adopt loaded a tree");
  writer.join().unwrap();

  assert_eq!(file(&ours, "late.txt").unwrap(), "late");
  assert_eq!(file(&ours, "b.txt").unwrap(), "b");
  let next = ours.stage().wait().unwrap().unwrap().next;
  let reopened = MemoryStore::durable(MountCaps::VERSIONED, objects.clone())
    .checkout(Some(&next))
    .unwrap();
  assert_eq!(file(&reopened, "late.txt").unwrap(), "late");
}

/// Objects whose next `get` or `reserve`, once armed, blocks until released,
/// like a slow disk, and says when it has started to.
struct Stalling {
  objects: MemoryObjects,
  armed: AtomicU64,
  failing: AtomicU64,
  entered: std::sync::mpsc::Sender<()>,
  released: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
}

const GETS: u64 = 1;
const RESERVES: u64 = 2;
const PUTS: u64 = 4;

impl Stalling {
  fn stall(&self, call: u64) {
    if self.armed.fetch_and(!call, Ordering::SeqCst) & call == 0 {
      return;
    }
    self.entered.send(()).unwrap();
    let (released, wake) = &*self.released;
    let mut released = released.lock().unwrap();
    while !*released {
      released = wake.wait(released).unwrap();
    }
  }
}

impl Objects for Stalling {
  fn get(&self, id: &str) -> Op<Vec<u8>> {
    self.stall(GETS);
    if self.failing.fetch_and(!GETS, Ordering::SeqCst) & GETS != 0 {
      return Op::err(SysError::io("injected object read failure"));
    }
    self.objects.get(id)
  }

  fn put(&self, data: Vec<u8>) -> Op<String> {
    self.stall(PUTS);
    if self.failing.fetch_and(!PUTS, Ordering::SeqCst) & PUTS != 0 {
      return Op::err(SysError::io("injected object write failure"));
    }
    self.objects.put(data)
  }

  fn reserve(&self) -> Op<u64> {
    self.stall(RESERVES);
    self.objects.reserve()
  }
}

struct Stall {
  objects: Arc<Stalling>,
  entered: std::sync::mpsc::Receiver<()>,
}

impl Stall {
  fn new(objects: MemoryObjects) -> Self {
    let (entered, receiver) = std::sync::mpsc::channel();
    Self {
      objects: Arc::new(Stalling {
        objects,
        armed: AtomicU64::new(0),
        failing: AtomicU64::new(0),
        entered,
        released: Arc::default(),
      }),
      entered: receiver,
    }
  }

  fn arm(&self, call: u64) {
    *self.objects.released.0.lock().unwrap() = false;
    self.objects.armed.fetch_or(call, Ordering::SeqCst);
  }

  fn fail(&self, call: u64) {
    self.objects.failing.fetch_or(call, Ordering::SeqCst);
  }

  fn release(&self) {
    let (released, wake) = &*self.objects.released;
    *released.lock().unwrap() = true;
    wake.notify_all();
  }
}

/// Runs `work` on a thread and waits for it, failing if it takes so long
/// that it must be stuck behind something.
fn promptly<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
  let (sender, receiver) = std::sync::mpsc::channel();
  std::thread::spawn(move || sender.send(work()));
  receiver
    .recv_timeout(std::time::Duration::from_secs(10))
    .expect("blocked behind a slow read of the objects")
}

#[test]
fn a_slow_tree_load_does_not_hold_up_the_store() {
  let objects = MemoryObjects::default();
  let seed = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  put_file(&seed, "a.txt", "a");
  let version = seed.stage().wait().unwrap().unwrap().next;

  let stall = Stall::new(objects);
  let store = Arc::new(MemoryStore::durable(
    MountCaps::VERSIONED,
    stall.objects.clone(),
  ));
  stall.arm(GETS);
  let loading = std::thread::spawn({
    let (store, version) = (Arc::clone(&store), version.clone());
    move || store.checkout(Some(&version)).map(|_| ())
  });
  stall.entered.recv().unwrap();

  // The load is stuck in the objects, and the store's other users go on.
  let counted = promptly({
    let store = Arc::clone(&store);
    move || store.versions()
  });
  assert_eq!(counted, 0);

  stall.release();
  loading.join().unwrap().unwrap();
  assert_eq!(store.versions(), 1);
}

#[test]
fn a_slow_node_id_reservation_does_not_hold_up_other_mounts() {
  let stall = Stall::new(MemoryObjects::default());
  let store = Arc::new(MemoryStore::durable(
    MountCaps::VERSIONED,
    stall.objects.clone(),
  ));
  stall.arm(RESERVES);
  let first = std::thread::spawn({
    let fs = store.open();
    move || put_file(&fs, "first.txt", "1")
  });
  stall.entered.recv().unwrap();

  // The first mount waits for its block of ids, and a second asks for its own.
  promptly({
    let fs = store.open();
    move || put_file(&fs, "second.txt", "2")
  });

  stall.release();
  first.join().unwrap();
}

#[test]
fn staging_does_not_hold_the_work_lock_during_persistence() {
  let stall = Stall::new(MemoryObjects::default());
  let store = MemoryStore::durable(MountCaps::VERSIONED, stall.objects.clone());
  let fs = Arc::new(store.open());
  put_file(&fs, "file", "before");
  let node = fs.lookup(fs.root(), "file").wait().unwrap();
  stall.arm(PUTS);
  let staging = std::thread::spawn({
    let fs = Arc::clone(&fs);
    move || fs.stage().wait().unwrap().unwrap()
  });
  stall.entered.recv().unwrap();
  let (sent, completed) = std::sync::mpsc::channel();
  let writing = std::thread::spawn({
    let fs = Arc::clone(&fs);
    move || {
      sent
        .send(
          fs.write(node, 0, VmBytes::unbudgeted(b"after!".to_vec()))
            .wait(),
        )
        .unwrap();
    }
  });
  let concurrent = completed.recv_timeout(std::time::Duration::from_secs(5));
  stall.release();
  let staged = staging.join().unwrap();
  writing.join().unwrap();
  assert!(concurrent.is_ok(), "writing waited for persistence");
  concurrent.unwrap().unwrap();
  let saved = store.checkout(Some(&staged.next)).unwrap();
  assert_eq!(saved.read(node, 0, 6).wait().unwrap(), b"before");
  assert_eq!(fs.read(node, 0, 6).wait().unwrap(), b"after!");
}

fn while_staging<T: Send + 'static>(
  stall: &Stall,
  fs: &Arc<Memory>,
  operation: impl FnOnce(Arc<Memory>) -> T + Send + 'static,
) -> (SysResult<Option<pocket_vfs::Staged>>, T) {
  let saving = std::thread::spawn({
    let fs = Arc::clone(fs);
    move || fs.stage().wait()
  });
  stall
    .entered
    .recv_timeout(std::time::Duration::from_secs(10))
    .unwrap();
  let (sent, completed) = std::sync::mpsc::channel();
  let writing = std::thread::spawn({
    let fs = Arc::clone(fs);
    move || sent.send(operation(fs)).ok()
  });
  let result = completed.recv_timeout(std::time::Duration::from_secs(5));
  stall.release();
  let staged = saving.join().unwrap();
  writing.join().unwrap();
  (staged, result.expect("operation waited for the save"))
}

#[test]
fn staging_tracks_reads_and_writes_while_objects_are_saved() {
  let stall = Stall::new(MemoryObjects::default());
  let fs =
    Arc::new(MemoryStore::durable(MountCaps::VERSIONED, stall.objects.clone()).open());
  put_file(&fs, "watched", "base");
  put_file(&fs, "changed", "before");
  let base = fs.stage().wait().unwrap().unwrap();
  fs.adopt(&base, &base.next).wait().unwrap();
  let watched = fs.lookup(fs.root(), "watched").wait().unwrap();
  let changed = fs.lookup(fs.root(), "changed").wait().unwrap();
  fs.read(watched, 0, 4).wait().unwrap();
  fs.write(changed, 0, VmBytes::unbudgeted(b"staged".to_vec()))
    .wait()
    .unwrap();
  stall.arm(PUTS);
  let (staged, ()) = while_staging(&stall, &fs, move |fs| {
    assert_eq!(fs.read(watched, 0, 4).wait().unwrap(), b"base");
    fs.write(changed, 0, VmBytes::unbudgeted(b"during".to_vec()))
      .wait()
      .unwrap();
    put_file(&fs, "new", "late");
  });
  let staged = staged.unwrap().unwrap();
  fs.adopt(&staged, &staged.next).wait().unwrap();
  assert_eq!(fs.read(changed, 0, 6).wait().unwrap(), b"during");
  assert!(fs.reads().nodes.contains(&watched));
  let next = fs.stage().wait().unwrap().unwrap();
  assert!(next.writes.contains(&changed));
  assert_eq!(file(&fs, "new").unwrap(), "late");
  let saved = fs.store().checkout(Some(&staged.next)).unwrap();
  assert_eq!(saved.read(changed, 0, 6).wait().unwrap(), b"staged");
  assert_eq!(
    saved.lookup(saved.root(), "new").wait().unwrap_err().errno,
    Errno::Enoent
  );
}

#[test]
fn staging_copy_on_write_respects_a_full_dirty_quota() {
  let stall = Stall::new(MemoryObjects::default());
  let budget = pocket_vfs::MemoryBudget::new(6);
  let fs = Arc::new(
    MemoryStore::durable(MountCaps::VERSIONED, stall.objects.clone())
      .with_dirty_budget(budget.clone())
      .open(),
  );
  put_file(&fs, "file", "before");
  let node = fs.lookup(fs.root(), "file").wait().unwrap();
  stall.arm(PUTS);
  let checked = budget.clone();
  let (staged, error) = while_staging(&stall, &fs, move |fs| {
    assert_eq!(checked.used(), 6);
    let error = fs
      .write(node, 0, VmBytes::unbudgeted(b"after!".to_vec()))
      .wait()
      .unwrap_err();
    assert_eq!(checked.used(), 6);
    assert_eq!(fs.read(node, 0, 6).wait().unwrap(), b"before");
    error
  });
  assert_eq!(error.errno, Errno::Edquot);
  staged.unwrap().unwrap();
  assert_eq!(budget.used(), 0);
  fs.write(node, 0, VmBytes::unbudgeted(b"after!".to_vec()))
    .wait()
    .unwrap();
  assert_eq!(budget.used(), 6);
}

#[test]
fn staging_retains_removed_dirty_bytes_until_persistence_finishes() {
  let stall = Stall::new(MemoryObjects::default());
  let budget = pocket_vfs::MemoryBudget::new(6);
  let fs = Arc::new(
    MemoryStore::durable(MountCaps::VERSIONED, stall.objects.clone())
      .with_dirty_budget(budget.clone())
      .open(),
  );
  put_file(&fs, "file", "before");
  let node = fs.lookup(fs.root(), "file").wait().unwrap();
  stall.arm(PUTS);
  let checked = budget.clone();
  let (staged, ()) = while_staging(&stall, &fs, move |fs| {
    fs.unlink(fs.root(), "file", pocket_abi::RemoveKind::File)
      .wait()
      .unwrap();
    assert_eq!(checked.used(), 6);
  });
  let staged = staged.unwrap().unwrap();
  assert_eq!(budget.used(), 0);
  fs.adopt(&staged, &staged.next).wait().unwrap();
  assert_eq!(
    fs.lookup(fs.root(), "file").wait().unwrap_err().errno,
    Errno::Enoent
  );
  let saved = fs.store().checkout(Some(&staged.next)).unwrap();
  assert_eq!(saved.read(node, 0, 6).wait().unwrap(), b"before");
}

#[test]
fn staging_truncation_and_metadata_changes_do_not_duplicate_payloads() {
  let stall = Stall::new(MemoryObjects::default());
  let budget = pocket_vfs::MemoryBudget::new(6);
  let fs = Arc::new(
    MemoryStore::durable(MountCaps::VERSIONED, stall.objects.clone())
      .with_dirty_budget(budget.clone())
      .open(),
  );
  put_file(&fs, "file", "before");
  let node = fs.lookup(fs.root(), "file").wait().unwrap();
  stall.arm(PUTS);
  let checked = budget.clone();
  let (staged, ()) = while_staging(&stall, &fs, move |fs| {
    fs.rename(
      (fs.root(), "file"),
      (fs.root(), "renamed"),
      pocket_abi::RenameMode::NoReplace,
    )
    .wait()
    .unwrap();
    assert_eq!(checked.used(), 6);
    fs.setattr(
      node,
      pocket_vfs::Attr {
        size: Some(0),
        ..Default::default()
      },
    )
    .wait()
    .unwrap();
    assert_eq!(checked.used(), 6);
  });
  staged.unwrap();
  assert_eq!(budget.used(), 0);
  assert_eq!(file(&fs, "renamed").unwrap(), "");
}

#[test]
fn staging_charges_the_retained_bytes_when_a_copy_shrinks() {
  let stall = Stall::new(MemoryObjects::default());
  let budget = pocket_vfs::MemoryBudget::new(12);
  let fs = Arc::new(
    MemoryStore::durable(MountCaps::VERSIONED, stall.objects.clone())
      .with_dirty_budget(budget.clone())
      .open(),
  );
  put_file(&fs, "file", "before");
  let node = fs.lookup(fs.root(), "file").wait().unwrap();
  stall.arm(PUTS);
  let checked = budget.clone();
  let (staged, ()) = while_staging(&stall, &fs, move |fs| {
    fs.setattr(
      node,
      pocket_vfs::Attr {
        size: Some(3),
        ..Default::default()
      },
    )
    .wait()
    .unwrap();
    assert_eq!(checked.used(), 9);
    assert_eq!(fs.read(node, 0, 6).wait().unwrap(), b"bef");
  });
  staged.unwrap();
  assert_eq!(budget.used(), 3);
  assert_eq!(file(&fs, "file").unwrap(), "bef");
}

#[test]
fn failed_staging_preserves_earlier_staging_and_concurrent_changes() {
  for failure in [PUTS, GETS] {
    let stall = Stall::new(MemoryObjects::default());
    let budget = pocket_vfs::MemoryBudget::new(64);
    let fs = Arc::new(
      MemoryStore::durable(MountCaps::VERSIONED, stall.objects.clone())
        .with_dirty_budget(budget.clone())
        .open(),
    );
    put_file(&fs, "first", "one");
    let first = fs.stage().wait().unwrap().unwrap();
    put_file(&fs, "second", "two");
    let node = fs.lookup(fs.root(), "second").wait().unwrap();
    stall.arm(failure);
    stall.fail(failure);
    let (failed, ()) = while_staging(&stall, &fs, move |fs| {
      fs.write(node, 0, VmBytes::unbudgeted(b"new".to_vec()))
        .wait()
        .unwrap();
      put_file(&fs, "third", "late");
    });
    assert_eq!(failed.unwrap_err().errno, Errno::Eio);
    assert_eq!(budget.used(), 7);
    fs.adopt(&first, &first.next).wait().unwrap();
    assert_eq!(file(&fs, "second").unwrap(), "new");
    assert_eq!(file(&fs, "third").unwrap(), "late");
    let next = fs.stage().wait().unwrap().unwrap();
    fs.adopt(&next, &next.next).wait().unwrap();
    assert!(!fs.is_dirty());
    assert_eq!(budget.used(), 0);
    assert_eq!(file(&fs, "second").unwrap(), "new");
  }
}

#[test]
fn staging_serializes_transaction_changes_without_blocking_file_writes() {
  for operation in ["stage", "checkout", "restore"] {
    let stall = Stall::new(MemoryObjects::default());
    let fs =
      Arc::new(MemoryStore::durable(MountCaps::VERSIONED, stall.objects.clone()).open());
    put_file(&fs, "file", "before");
    let base = fs.stage().wait().unwrap().unwrap();
    fs.adopt(&base, &base.next).wait().unwrap();
    let node = fs.lookup(fs.root(), "file").wait().unwrap();
    fs.write(node, 0, VmBytes::unbudgeted(b"staged".to_vec()))
      .wait()
      .unwrap();
    stall.arm(PUTS);
    let (staged, (waiting, result, blocked)) = while_staging(&stall, &fs, move |fs| {
      let (started, running) = std::sync::mpsc::channel();
      let (sent, result) = std::sync::mpsc::channel();
      let waiting = std::thread::spawn({
        let fs = Arc::clone(&fs);
        move || {
          started.send(()).unwrap();
          let changed = match operation {
            "stage" => fs.stage().wait(),
            "checkout" => fs.checkout(Some(&base.next)).wait().map(|()| None),
            "restore" => fs
              .restore(Some(&base.next), &base.next)
              .wait()
              .map(|()| None),
            _ => unreachable!(),
          };
          sent.send(changed).unwrap();
        }
      });
      running.recv().unwrap();
      let blocked = result
        .recv_timeout(std::time::Duration::from_millis(200))
        .is_err();
      fs.write(node, 0, VmBytes::unbudgeted(b"latest".to_vec()))
        .wait()
        .unwrap();
      (waiting, result, blocked)
    });
    let staged = staged.unwrap().unwrap();
    waiting.join().unwrap();
    assert!(blocked, "{operation} overtook the pending stage");
    let changed = result.recv().unwrap().unwrap();
    let saved = fs.store().checkout(Some(&staged.next)).unwrap();
    assert_eq!(saved.read(node, 0, 6).wait().unwrap(), b"staged");
    if let Some(changed) = changed {
      fs.adopt(&changed, &changed.next).wait().unwrap();
      assert!(!fs.is_dirty());
      assert_eq!(fs.read(node, 0, 6).wait().unwrap(), b"latest");
    } else {
      assert_eq!(fs.read(node, 0, 6).wait().unwrap(), b"before");
    }
  }
}

#[test]
fn large_tree_metadata_loads_only_the_pages_it_uses() {
  let objects = Arc::new(Counting::default());
  let source = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  for index in 0..512 {
    let node = source
      .create(
        source.root(),
        &format!("file-{index:04}"),
        Kind::File,
        0o600,
        true,
      )
      .wait()
      .unwrap();
    source
      .write(node, 0, VmBytes::unbudgeted(vec![7; 16]))
      .wait()
      .unwrap();
  }
  let version = source.stage().wait().unwrap().unwrap().next;
  let store = MemoryStore::durable(MountCaps::VERSIONED, objects.clone())
    .with_metadata_cache(64 << 10);
  let before = objects.gets.load(Ordering::Relaxed);
  let fs = store.checkout(Some(&version)).unwrap();
  assert_eq!(
    objects.gets.load(Ordering::Relaxed) - before,
    1,
    "checkout reads only the index"
  );
  assert_eq!(store.metadata_bytes(), 0);
  let node = fs.lookup(fs.root(), "file-0400").wait().unwrap();
  assert_eq!(
    objects.gets.load(Ordering::Relaxed) - before,
    2,
    "lookup loads the root's page"
  );
  assert_eq!(fs.getattr(node).wait().unwrap().size, 16);
  assert_eq!(
    objects.gets.load(Ordering::Relaxed) - before,
    3,
    "stat loads only the file's page"
  );
  assert_eq!(fs.read(node, 0, 16).wait().unwrap(), vec![7; 16]);
  assert_eq!(objects.gets.load(Ordering::Relaxed) - before, 4);
  assert!(store.metadata_bytes() > 0);
  assert!(fs.trim() > 0);
  assert_eq!(store.metadata_bytes(), 0);
  assert_eq!(fs.read(node, 0, 16).wait().unwrap(), vec![7; 16]);
}

#[test]
fn small_edits_save_segments_and_checkpoints_reuse_unmodified_pages() {
  let objects = MemoryObjects::default();
  let source = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  for index in 0..256 {
    source
      .create(
        source.root(),
        &format!("file-{index}"),
        Kind::File,
        0o600,
        true,
      )
      .wait()
      .unwrap();
  }
  let before = source.stage().wait().unwrap().unwrap().next;
  let fs = MemoryStore::durable(MountCaps::VERSIONED, objects.clone())
    .checkout(Some(&before))
    .unwrap();
  let node = fs.lookup(fs.root(), "file-200").wait().unwrap();
  let pages = |version: &pocket_vfs::Version| {
    MemoryStore::metadata_references(&objects.get(&version.0).wait().unwrap())
      .unwrap()
      .unwrap()
      .0
  };
  let old = pages(&before);
  assert!(old.len() >= 4);

  // Each small edit saves only its changes, which need the version before;
  // every so often one saves the whole tree again, writing only the page
  // that changed.
  let mut parent = before.clone();
  let checkpoint = loop {
    fs.write(node, 0, VmBytes::unbudgeted(b"changed".to_vec()))
      .wait()
      .unwrap();
    let staged = fs.stage().wait().unwrap().unwrap();
    fs.adopt(&staged, &staged.next).wait().unwrap();
    let new = pages(&staged.next);
    if new != std::collections::BTreeSet::from([parent.0.clone()]) {
      break staged.next;
    }
    parent = staged.next;
  };
  let new = pages(&checkpoint);
  assert_eq!(old.intersection(&new).count(), old.len() - 1);
  let restored = MemoryStore::durable(MountCaps::VERSIONED, objects)
    .checkout(Some(&parent))
    .unwrap();
  assert_eq!(restored.read(node, 0, 7).wait().unwrap(), b"changed");
}

#[test]
fn dirty_quota_is_shared_and_rejections_leave_files_unchanged() {
  let budget = pocket_vfs::MemoryBudget::new(8);
  let first = MemoryStore::default()
    .with_dirty_budget(budget.clone())
    .open();
  let second = MemoryStore::default()
    .with_dirty_budget(budget.clone())
    .open();
  let a = first
    .create(first.root(), "a", Kind::File, 0o600, true)
    .wait()
    .unwrap();
  let b = second
    .create(second.root(), "b", Kind::File, 0o600, true)
    .wait()
    .unwrap();
  first
    .write(a, 0, VmBytes::unbudgeted(b"123456".to_vec()))
    .wait()
    .unwrap();
  assert_eq!(
    second
      .write(b, 0, VmBytes::unbudgeted(b"abc".to_vec()))
      .wait()
      .unwrap_err()
      .errno,
    Errno::Edquot
  );
  assert_eq!(second.getattr(b).wait().unwrap().size, 0);
  first
    .setattr(
      a,
      pocket_vfs::Attr {
        size: Some(2),
        ..Default::default()
      },
    )
    .wait()
    .unwrap();
  second
    .write(b, 0, VmBytes::unbudgeted(b"abc".to_vec()))
    .wait()
    .unwrap();
  assert_eq!(budget.used(), 5);
  drop(first);
  assert_eq!(budget.used(), 3);
  drop(second);
  assert_eq!(budget.used(), 0);
}

#[test]
fn staging_durable_bytes_returns_quota_without_committing() {
  let budget = pocket_vfs::MemoryBudget::new(8);
  let fs = MemoryStore::durable(MountCaps::VERSIONED, MemoryObjects::default())
    .with_dirty_budget(budget.clone())
    .open();
  let node = fs
    .create(fs.root(), "a", Kind::File, 0o600, true)
    .wait()
    .unwrap();
  fs.write(node, 0, VmBytes::unbudgeted(b"12345678".to_vec()))
    .wait()
    .unwrap();
  let staged = fs.stage().wait().unwrap().unwrap();
  assert_eq!(budget.used(), 0);
  assert_eq!(fs.base(), None);
  assert!(fs.is_dirty());
  fs.adopt(&staged, &staged.next).wait().unwrap();
  assert_eq!(budget.used(), 0);
  assert_eq!(fs.read(node, 0, 8).wait().unwrap(), b"12345678");
}

#[test]
fn file_cache_quotas_are_shared_between_stores() {
  let objects = MemoryObjects::default();
  let source = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  let node = source
    .create(source.root(), "a", Kind::File, 0o600, true)
    .wait()
    .unwrap();
  source
    .write(node, 0, VmBytes::unbudgeted(vec![9; 8]))
    .wait()
    .unwrap();
  let version = source.stage().wait().unwrap().unwrap().next;
  let budget = pocket_vfs::MemoryBudget::new(10);
  let first = MemoryStore::durable(MountCaps::VERSIONED, objects.clone())
    .with_cache_budget(budget.clone())
    .checkout(Some(&version))
    .unwrap();
  let second = MemoryStore::durable(MountCaps::VERSIONED, objects)
    .with_cache_budget(budget.clone())
    .checkout(Some(&version))
    .unwrap();
  first.read(node, 0, 8).wait().unwrap();
  assert_eq!(budget.used(), 8);
  assert_eq!(
    second.read(node, 0, 8).wait().unwrap_err().errno,
    Errno::Edquot
  );
  first.trim();
  second.read(node, 0, 8).wait().unwrap();
  assert_eq!(budget.used(), 8);
  drop(second);
  assert_eq!(budget.used(), 0);
}

#[test]
fn metadata_collection_distinguishes_pages_from_file_payloads() {
  let objects = MemoryObjects::default();
  let fs = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  for index in 0..100 {
    let node = fs
      .create(fs.root(), &index.to_string(), Kind::File, 0o600, true)
      .wait()
      .unwrap();
    fs.write(node, 0, VmBytes::unbudgeted(b"{\"format\":999}".to_vec()))
      .wait()
      .unwrap();
  }
  let version = fs.stage().wait().unwrap().unwrap().next;
  let (pages, files) =
    MemoryStore::metadata_references(&objects.get(&version.0).wait().unwrap())
      .unwrap()
      .unwrap();
  assert!(!pages.is_empty());
  // The index refers to the contents the steps that made the files set:
  // the one payload they share.
  assert_eq!(files.len(), 1);
  let mut payloads = std::collections::BTreeSet::new();
  for page in pages {
    let (children, files) =
      MemoryStore::metadata_references(&objects.get(&page).wait().unwrap())
        .unwrap()
        .unwrap();
    assert!(children.is_empty());
    payloads.extend(files);
  }
  assert_eq!(payloads.len(), 1);
  assert!(MemoryStore::metadata_references(b"{\"format\":999}").is_err());
}

fn indexed_metadata_page(objects: &MemoryObjects, bytes: Vec<u8>) -> pocket_vfs::Version {
  let page = objects.put(bytes).wait().unwrap();
  let index = serde_json::json!({
    "format": 2,
    "pages": [{ "object": page, "nodes": [{ "id": 1, "revision": 0, "nlink": 2, "metadata_bytes": 256 }] }]
  });
  pocket_vfs::Version(
    objects
      .put(serde_json::to_vec(&index).unwrap())
      .wait()
      .unwrap(),
  )
}

#[test]
fn metadata_size_and_decode_quota_are_checked_before_deserialization() {
  let objects = MemoryObjects::default();
  let oversized = indexed_metadata_page(&objects, vec![b' '; (4 << 20) + 1]);
  let fs = MemoryStore::durable(MountCaps::VERSIONED, objects.clone())
    .checkout(Some(&oversized))
    .unwrap();
  assert_eq!(
    fs.getattr(fs.root()).wait().unwrap_err().errno,
    Errno::Efbig
  );

  let invalid = indexed_metadata_page(&objects, b"invalid metadata".to_vec());
  let budget = pocket_vfs::MemoryBudget::new(1);
  let fs = MemoryStore::durable(MountCaps::VERSIONED, objects)
    .with_cache_budget(budget.clone())
    .checkout(Some(&invalid))
    .unwrap();
  assert_eq!(
    fs.getattr(fs.root()).wait().unwrap_err().errno,
    Errno::Edquot
  );
  assert_eq!(budget.used(), 0);
}

#[test]
fn zero_cache_capacity_reads_without_retaining_decoded_pages() {
  let objects = MemoryObjects::default();
  let source = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  for index in 0..100 {
    source
      .create(source.root(), &index.to_string(), Kind::File, 0o600, true)
      .wait()
      .unwrap();
  }
  let version = source.stage().wait().unwrap().unwrap().next;
  let store = MemoryStore::durable(MountCaps::VERSIONED, objects.clone())
    .with_metadata_cache(0)
    .with_file_cache(0);
  let fs = store.checkout(Some(&version)).unwrap();
  fs.lookup(fs.root(), "99").wait().unwrap();
  assert_eq!(store.metadata_bytes(), 0);
  fs.lookup(fs.root(), "99").wait().unwrap();
  assert_eq!(store.metadata_bytes(), 0);

  let fs = MemoryStore::durable(MountCaps::VERSIONED, objects)
    .with_cache_budget(pocket_vfs::MemoryBudget::new(0))
    .checkout(Some(&version))
    .unwrap();
  assert_eq!(
    fs.lookup(fs.root(), "99").wait().unwrap_err().errno,
    Errno::Edquot
  );
}

#[test]
fn oversized_directory_encoding_fails_without_discarding_accepted_data() {
  let fs = MemoryStore::durable(MountCaps::VERSIONED, MemoryObjects::default()).open();
  let node = fs
    .create(fs.root(), "data", Kind::File, 0o600, true)
    .wait()
    .unwrap();
  fs.write(node, 0, VmBytes::unbudgeted(b"kept".to_vec()))
    .wait()
    .unwrap();
  let suffix = "x".repeat(240);
  for index in 0..18_000 {
    fs.link(node, fs.root(), &format!("{index:05}-{suffix}"))
      .wait()
      .unwrap();
  }
  assert_eq!(fs.stage().wait().unwrap_err().errno, Errno::Efbig);
  assert_eq!(fs.read(node, 0, 4).wait().unwrap(), b"kept");
  assert!(fs.is_dirty());
}

#[test]
fn exhausted_persisted_revisions_fail_instead_of_wrapping() {
  let objects = MemoryObjects::default();
  let source = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  let version = source.stage().wait().unwrap().unwrap().next;
  let mut record: serde_json::Value =
    serde_json::from_slice(&objects.get(&version.0).wait().unwrap()).unwrap();
  record["nodes"][0]["revision"] = u64::MAX.into();
  let exhausted = pocket_vfs::Version(
    objects
      .put(serde_json::to_vec(&record).unwrap())
      .wait()
      .unwrap(),
  );
  let fs = MemoryStore::durable(MountCaps::VERSIONED, objects)
    .checkout(Some(&exhausted))
    .unwrap();
  fs.create(fs.root(), "new", Kind::File, 0o600, true)
    .wait()
    .unwrap();
  assert_eq!(fs.stage().wait().unwrap_err().errno, Errno::Edquot);
  assert!(fs.lookup(fs.root(), "new").wait().is_ok());
}

#[test]
fn staging_keeps_unlinked_open_contents_charged_until_close() {
  let budget = pocket_vfs::MemoryBudget::new(8);
  let fs = MemoryStore::durable(MountCaps::VERSIONED, MemoryObjects::default())
    .with_dirty_budget(budget.clone())
    .open();
  let node = fs
    .create(fs.root(), "orphan", Kind::File, 0o600, true)
    .wait()
    .unwrap();
  fs.write(node, 0, VmBytes::unbudgeted(b"12345678".to_vec()))
    .wait()
    .unwrap();
  fs.open(node).wait().unwrap();
  fs.unlink(fs.root(), "orphan", pocket_abi::RemoveKind::File)
    .wait()
    .unwrap();
  fs.stage().wait().unwrap();
  assert_eq!(budget.used(), 8);
  assert_eq!(fs.read(node, 0, 8).wait().unwrap(), b"12345678");
  fs.forget(node);
  assert_eq!(budget.used(), 0);
}

#[test]
fn shared_metadata_quota_bounds_empty_files_without_partial_creation() {
  let budget = pocket_vfs::MemoryBudget::new(8 << 10);
  let first = MemoryStore::durable(MountCaps::VERSIONED, MemoryObjects::default())
    .with_metadata_budget(budget.clone())
    .open();
  let second = MemoryStore::durable(MountCaps::VERSIONED, MemoryObjects::default())
    .with_metadata_budget(budget.clone())
    .open();
  first.getattr(first.root()).wait().unwrap();
  second.getattr(second.root()).wait().unwrap();
  let mut created = 0;
  let rejected = loop {
    let name = format!("empty-{created}");
    match first
      .create(first.root(), &name, Kind::File, 0o600, true)
      .wait()
    {
      Ok(_) => created += 1,
      Err(error) => {
        assert_eq!(error.errno, Errno::Edquot);
        break name;
      }
    }
  };
  assert!(created > 0 && created < 100);
  assert_eq!(
    first
      .lookup(first.root(), &rejected)
      .wait()
      .unwrap_err()
      .errno,
    Errno::Enoent
  );
  let held = budget.used();
  assert_eq!(
    first
      .create(first.root(), &rejected, Kind::File, 0o600, true)
      .wait()
      .unwrap_err()
      .errno,
    Errno::Edquot
  );
  assert_eq!(
    budget.used(),
    held,
    "retry does not leak namespace admission"
  );
  assert_eq!(
    first
      .readdir(first.root(), None, 100)
      .wait()
      .unwrap()
      .0
      .len(),
    created
  );
  let before_stage = budget.used();
  first.stage().wait().unwrap();
  assert_eq!(
    budget.used(),
    before_stage,
    "staged names still occupy the namespace"
  );
  assert!(
    second
      .create(second.root(), &rejected, Kind::File, 0o600, true)
      .wait()
      .is_err()
  );
  drop(first);
  second
    .create(second.root(), &rejected, Kind::File, 0o600, true)
    .wait()
    .unwrap();
  drop(second);
  assert_eq!(budget.used(), 0);
}

#[test]
fn missing_path_read_sets_cannot_bypass_the_metadata_quota() {
  let budget = pocket_vfs::MemoryBudget::new(2048);
  let fs = MemoryStore::default()
    .with_metadata_budget(budget.clone())
    .open();
  let mut looked_up = 0;
  loop {
    let error = fs
      .lookup(fs.root(), &format!("missing-{looked_up}"))
      .wait()
      .unwrap_err();
    if error.errno == Errno::Edquot {
      break;
    }
    assert_eq!(error.errno, Errno::Enoent);
    looked_up += 1;
    assert!(looked_up < 100);
  }
  assert!(looked_up > 0);
  assert!(budget.used() <= budget.limit());
  drop(fs);
  assert_eq!(budget.used(), 0);
}

#[test]
fn compact_index_decode_requires_separate_admission() {
  let objects = MemoryObjects::default();
  let version =
    pocket_vfs::Version(objects.put(b"not valid json".to_vec()).wait().unwrap());
  let budget = pocket_vfs::MemoryBudget::new(1);
  let store =
    MemoryStore::durable(MountCaps::VERSIONED, objects).with_index_budget(budget.clone());
  assert_eq!(
    store.checkout(Some(&version)).unwrap_err().errno,
    Errno::Edquot
  );
  assert_eq!(budget.used(), 0);
}

#[test]
fn dropped_pages_leave_the_metadata_cache_count() {
  let objects = MemoryObjects::default();
  let source = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  for index in 0..100 {
    source
      .create(source.root(), &index.to_string(), Kind::File, 0o600, true)
      .wait()
      .unwrap();
  }
  let first = source.stage().wait().unwrap().unwrap();
  // A version of a tree of its own, which shares no pages with the first.
  let other = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  for index in 0..100 {
    other
      .create(
        other.root(),
        &format!("other-{index}"),
        Kind::File,
        0o600,
        true,
      )
      .wait()
      .unwrap();
  }
  other
    .create(other.root(), "extra", Kind::File, 0o600, true)
    .wait()
    .unwrap();
  let second = other.stage().wait().unwrap().unwrap().next;
  let store = MemoryStore::durable(MountCaps::VERSIONED, objects).with_cache(1);
  let fs = store.checkout(Some(&first.next)).unwrap();
  fs.lookup(fs.root(), "99").wait().unwrap();
  assert!(store.metadata_bytes() > 0);
  fs.checkout(Some(&second)).wait().unwrap();
  assert_eq!(store.metadata_bytes(), 0);
  fs.lookup(fs.root(), "extra").wait().unwrap();
  assert!(store.metadata_bytes() > 0);
}

#[test]
fn trees_at_the_page_boundary_round_trip() {
  for files in [63, 64] {
    let objects = MemoryObjects::default();
    let source = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
    for index in 0..files {
      let node = source
        .create(
          source.root(),
          &format!("file-{index}"),
          Kind::File,
          0o600,
          true,
        )
        .wait()
        .unwrap();
      source
        .write(
          node,
          0,
          VmBytes::unbudgeted(format!("contents {index}").into_bytes()),
        )
        .wait()
        .unwrap();
    }
    let version = source.stage().wait().unwrap().unwrap().next;
    let (pages, payloads) =
      MemoryStore::metadata_references(&objects.get(&version.0).wait().unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(pages.is_empty(), files < 64, "{files} files");
    // Each file's contents, named by its node record or by the step that
    // set them.
    assert_eq!(payloads.len(), files);
    let fs = MemoryStore::durable(MountCaps::VERSIONED, objects.clone())
      .checkout(Some(&version))
      .unwrap();
    for index in [0, files - 1] {
      let node = fs
        .lookup(fs.root(), &format!("file-{index}"))
        .wait()
        .unwrap();
      assert_eq!(
        fs.read(node, 0, 64).wait().unwrap(),
        format!("contents {index}").into_bytes()
      );
    }
    let added = fs
      .create(fs.root(), "added", Kind::File, 0o600, true)
      .wait()
      .unwrap();
    fs.write(added, 0, VmBytes::unbudgeted(b"added".to_vec()))
      .wait()
      .unwrap();
    let next = fs.stage().wait().unwrap().unwrap().next;
    let reopened = MemoryStore::durable(MountCaps::VERSIONED, objects)
      .checkout(Some(&next))
      .unwrap();
    let node = reopened.lookup(reopened.root(), "added").wait().unwrap();
    assert_eq!(reopened.read(node, 0, 8).wait().unwrap(), b"added");
    let (entries, _) = reopened
      .readdir(reopened.root(), None, 1024)
      .wait()
      .unwrap();
    assert_eq!(entries.len(), files + 1);
  }
}

#[test]
fn a_format_one_record_of_more_than_a_page_still_loads() {
  let objects = MemoryObjects::default();
  let seed = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  let file = seed
    .create(seed.root(), "seed", Kind::File, 0o600, true)
    .wait()
    .unwrap();
  seed
    .write(file, 0, VmBytes::unbudgeted(b"legacy".to_vec()))
    .wait()
    .unwrap();
  let version = seed.stage().wait().unwrap().unwrap().next;
  let mut record: serde_json::Value =
    serde_json::from_slice(&objects.get(&version.0).wait().unwrap()).unwrap();
  assert_eq!(record["format"], 1);
  let nodes = record["nodes"].as_array_mut().unwrap();
  let template = nodes.iter().find(|node| node["id"] != 1).unwrap().clone();
  let root = nodes.iter().position(|node| node["id"] == 1).unwrap();
  for id in 1000..1100_u64 {
    let mut node = template.clone();
    node["id"] = id.into();
    nodes.push(node);
    nodes[root]["entries"][format!("legacy-{id}")] = id.into();
  }
  let record = serde_json::to_vec(&record).unwrap();
  let legacy = pocket_vfs::Version(objects.put(record.clone()).wait().unwrap());
  let (pages, payloads) = MemoryStore::metadata_references(&record).unwrap().unwrap();
  assert!(pages.is_empty());
  assert_eq!(payloads.len(), 1);
  let fs = MemoryStore::durable(MountCaps::VERSIONED, objects.clone())
    .checkout(Some(&legacy))
    .unwrap();
  let node = fs.lookup(fs.root(), "legacy-1099").wait().unwrap();
  assert_eq!(fs.read(node, 0, 16).wait().unwrap(), b"legacy");
  fs.write(node, 0, VmBytes::unbudgeted(b"edited".to_vec()))
    .wait()
    .unwrap();
  let next = fs.stage().wait().unwrap().unwrap().next;
  let (pages, _) =
    MemoryStore::metadata_references(&objects.get(&next.0).wait().unwrap())
      .unwrap()
      .unwrap();
  assert!(!pages.is_empty());
  let reopened = MemoryStore::durable(MountCaps::VERSIONED, objects)
    .checkout(Some(&next))
    .unwrap();
  let node = reopened
    .lookup(reopened.root(), "legacy-1099")
    .wait()
    .unwrap();
  assert_eq!(reopened.read(node, 0, 16).wait().unwrap(), b"edited");
  let seed = reopened.lookup(reopened.root(), "seed").wait().unwrap();
  assert_eq!(reopened.read(seed, 0, 16).wait().unwrap(), b"legacy");
}

#[test]
fn stores_that_never_opted_in_do_not_cap_metadata_or_indexes() {
  let fs = MemoryStore::new(MountCaps::VERSIONED).open();
  let target = "t".repeat(1 << 20);
  for index in 0..130 {
    fs.symlink(fs.root(), &format!("link-{index}"), &target)
      .wait()
      .unwrap();
  }
  for _ in 0..2 {
    let staged = fs.stage().wait().unwrap().unwrap();
    fs.adopt(&staged, &staged.next).wait().unwrap();
    fs.symlink(fs.root(), &staged.next.0, "t").wait().unwrap();
  }
}

#[test]
fn a_format_one_record_over_the_index_ceiling_still_loads() {
  let objects = MemoryObjects::default();
  let seed = MemoryStore::durable(MountCaps::VERSIONED, objects.clone()).open();
  seed.symlink(seed.root(), "link", "t").wait().unwrap();
  let version = seed.stage().wait().unwrap().unwrap().next;
  let mut record: serde_json::Value =
    serde_json::from_slice(&objects.get(&version.0).wait().unwrap()).unwrap();
  let target = "t".repeat((64 << 20) + 1);
  for node in record["nodes"].as_array_mut().unwrap() {
    if node["id"] != 1 {
      node["target"] = target.clone().into();
    }
  }
  let record = serde_json::to_vec(&record).unwrap();
  assert!(MemoryStore::metadata_references(&record).unwrap().is_some());
  let legacy = pocket_vfs::Version(objects.put(record).wait().unwrap());
  let fs = MemoryStore::durable(MountCaps::VERSIONED, objects)
    .checkout(Some(&legacy))
    .unwrap();
  let link = fs.lookup(fs.root(), "link").wait().unwrap();
  assert_eq!(fs.readlink(link).wait().unwrap().len(), target.len());
}

#[test]
fn recursive_unlink_handles_deep_trees() {
  const CHILD: &str = "POCKET_MEMORY_DEEP_UNLINK";
  if std::env::var_os(CHILD).is_none() {
    let output = std::process::Command::new(std::env::current_exe().unwrap())
      .args([
        "recursive_unlink_handles_deep_trees",
        "--exact",
        "--nocapture",
      ])
      .env(CHILD, "1")
      .output()
      .unwrap();
    assert!(
      output.status.success(),
      "{}{}",
      String::from_utf8_lossy(&output.stdout),
      String::from_utf8_lossy(&output.stderr)
    );
    return;
  }
  std::thread::Builder::new()
    .stack_size(2 * 1024 * 1024)
    .spawn(|| {
      let fs = Memory::new();
      let root = fs.root();
      let top = fs
        .create(root, "deep", Kind::Directory, 0o755, true)
        .wait()
        .unwrap();
      let mut parent = top;
      for _ in 0..10_000 {
        parent = fs
          .create(parent, "d", Kind::Directory, 0o755, true)
          .wait()
          .unwrap();
      }
      let linked = fs
        .create(parent, "linked", Kind::File, 0o600, true)
        .wait()
        .unwrap();
      fs.write(linked, 0, VmBytes::unbudgeted(b"linked".to_vec()))
        .wait()
        .unwrap();
      fs.link(linked, root, "kept").wait().unwrap();
      let orphan = fs
        .create(parent, "orphan", Kind::File, 0o600, true)
        .wait()
        .unwrap();
      fs.write(orphan, 0, VmBytes::unbudgeted(b"orphan".to_vec()))
        .wait()
        .unwrap();
      fs.open(orphan).wait().unwrap();
      fs.unlink(root, "deep", pocket_abi::RemoveKind::Recursive)
        .wait()
        .unwrap();
      assert_eq!(
        fs.lookup(root, "deep").wait().unwrap_err().errno,
        Errno::Enoent
      );
      assert_eq!(fs.getattr(parent).wait().unwrap_err().errno, Errno::Estale);
      assert_eq!(fs.read(linked, 0, 6).wait().unwrap(), b"linked");
      assert_eq!(fs.getattr(linked).wait().unwrap().nlink, 1);
      assert_eq!(fs.read(orphan, 0, 6).wait().unwrap(), b"orphan");
      assert_eq!(fs.getattr(orphan).wait().unwrap().nlink, 0);
      fs.forget(orphan);
      assert_eq!(fs.getattr(orphan).wait().unwrap_err().errno, Errno::Estale);
      fs.unlink(root, "kept", pocket_abi::RemoveKind::File)
        .wait()
        .unwrap();
      assert_eq!(fs.getattr(linked).wait().unwrap_err().errno, Errno::Estale);
      assert_eq!(fs.getattr(root).wait().unwrap().nlink, 2);
    })
    .unwrap()
    .join()
    .unwrap();
}

/// The directories [`directories`] makes, by name.
#[derive(Clone, Copy)]
struct Dirs {
  x: u64,
  d: u64,
  e: u64,
}

/// A store with conflict rule `conflicts`, a working tree on it, and a
/// version holding the directories `/X`, `/D` and `/E`, with the file
/// `/X/keep` in `X`. Returns the store, the working tree checked out at
/// that version, the version, and the directories' ids, which are the same
/// in every tree checked out from it. Moves made with the ids record no
/// reads beyond the rename's own.
fn directories(conflicts: Conflicts) -> (MemoryStore, Memory, pocket_vfs::Version, Dirs) {
  let store = MemoryStore::new(MountCaps {
    conflicts,
    ..MountCaps::VERSIONED
  });
  let fs = store.open();
  let root = fs.root();
  let [x, d, e] = ["X", "D", "E"].map(|name| {
    fs.create(root, name, Kind::Directory, 0o755, true)
      .wait()
      .unwrap()
  });
  let keep = fs
    .create(x, "keep", Kind::File, 0o644, true)
    .wait()
    .unwrap();
  fs.write(keep, 0, VmBytes::unbudgeted(b"precious".to_vec()))
    .wait()
    .unwrap();
  let base = fs.stage().wait().unwrap().unwrap().next;
  fs.checkout(Some(&base)).wait().unwrap();
  (store, fs, base, Dirs { x, d, e })
}

/// Moves the directory `/name` into the directory `into`.
fn move_into(fs: &Memory, name: &str, into: u64) {
  let root = fs.root();
  fs.rename((root, name), (into, name), pocket_abi::RenameMode::Replace)
    .wait()
    .unwrap();
}

/// Reads `keep` wherever `X` went, by walking the tree from the root.
fn find_keep(fs: &Memory) -> SysResult<String> {
  let mut pending = vec![fs.root()];
  while let Some(node) = pending.pop() {
    let (entries, _) = fs.readdir(node, None, 100).wait()?;
    for entry in entries {
      let child = fs.lookup(node, &entry.name).wait()?;
      if entry.name == "keep" {
        return Ok(String::from_utf8(fs.read(child, 0, 100).wait()?).unwrap());
      }
      if fs.getattr(child).wait()?.kind == Kind::Directory {
        pending.push(child);
      }
    }
  }
  Err(SysError::not_found("keep"))
}

const BOTH_RULES: [Conflicts; 2] = [Conflicts::LastWriterWins, Conflicts::ValidateReads];

#[test]
fn crossing_directory_moves_refuse_to_rebase() {
  for conflicts in BOTH_RULES {
    let (store, ours, base, dirs) = directories(conflicts);
    let theirs = store.checkout(Some(&base)).unwrap();
    // We move X into D, and they move D into X: together, neither would be
    // reachable from the root.
    move_into(&ours, "X", dirs.d);
    move_into(&theirs, "D", dirs.x);
    let head = theirs.stage().wait().unwrap().unwrap().next;
    let staged = ours.stage().wait().unwrap().unwrap();
    match ours.rebase(&staged, &head).wait() {
      Err(error) => assert_eq!(error.errno, Errno::Estale, "{conflicts:?}: {error}"),
      Ok(version) => {
        let merged = store.checkout(Some(&version)).unwrap();
        panic!(
          "{conflicts:?}: the rebase merged, and keep reads {:?}",
          find_keep(&merged)
        );
      }
    }
    // Both sides' own versions still have everything.
    for version in [&head, &staged.next] {
      let fs = store.checkout(Some(version)).unwrap();
      assert_eq!(find_keep(&fs).unwrap(), "precious", "{conflicts:?}");
    }
  }
}

#[test]
fn crossing_directory_moves_after_staging_keep_the_staged_base() {
  for conflicts in BOTH_RULES {
    let (store, ours, base, dirs) = directories(conflicts);
    let theirs = store.checkout(Some(&base)).unwrap();
    // Our commit stages something else, and we move X into D while it
    // runs; they move D into X and commit first.
    put_file(&ours, "a.txt", "a");
    let staged = ours.stage().wait().unwrap().unwrap();
    move_into(&ours, "X", dirs.d);
    move_into(&theirs, "D", dirs.x);
    let head = theirs.stage().wait().unwrap().unwrap().next;
    let version = ours.rebase(&staged, &head).wait().unwrap();
    ours.adopt(&staged, &version).wait().unwrap();

    // Our move can't land on their version, so the tree keeps ours, and
    // the next commit reports the conflict.
    assert_eq!(ours.base(), Some(staged.next.clone()), "{conflicts:?}");
    let next = ours.stage().wait().unwrap().unwrap();
    let error = ours.rebase(&next, &version).wait().unwrap_err();
    assert_eq!(error.errno, Errno::Estale, "{conflicts:?}: {error}");
    assert_eq!(find_keep(&ours).unwrap(), "precious", "{conflicts:?}");
  }
}

#[test]
fn a_move_into_a_directory_the_other_side_removed_refuses_to_rebase() {
  for conflicts in BOTH_RULES {
    for mover_first in [false, true] {
      let (store, mover, base, dirs) = directories(conflicts);
      let remover = store.checkout(Some(&base)).unwrap();
      // One side moves X into E; the other, seeing E empty, removes it.
      move_into(&mover, "X", dirs.e);
      remover
        .unlink(remover.root(), "E", pocket_abi::RemoveKind::EmptyDir)
        .wait()
        .unwrap();
      let (first, second) = if mover_first {
        (&mover, &remover)
      } else {
        (&remover, &mover)
      };
      let head = first.stage().wait().unwrap().unwrap().next;
      let staged = second.stage().wait().unwrap().unwrap();
      let label = format!("{conflicts:?}, mover first: {mover_first}");
      match second.rebase(&staged, &head).wait() {
        Err(error) => assert_eq!(error.errno, Errno::Estale, "{label}: {error}"),
        Ok(version) => {
          let merged = store.checkout(Some(&version)).unwrap();
          // A merge would only do if it kept X and what's in it.
          assert_eq!(find_keep(&merged).unwrap(), "precious", "{label}");
        }
      }
    }
  }
}

#[test]
fn moving_one_directory_to_two_places_refuses_to_rebase() {
  for conflicts in BOTH_RULES {
    let (store, ours, base, dirs) = directories(conflicts);
    let theirs = store.checkout(Some(&base)).unwrap();
    move_into(&ours, "X", dirs.d);
    move_into(&theirs, "X", dirs.e);
    let head = theirs.stage().wait().unwrap().unwrap().next;
    let staged = ours.stage().wait().unwrap().unwrap();
    let error = ours.rebase(&staged, &head).wait().unwrap_err();
    assert_eq!(error.errno, Errno::Estale, "{conflicts:?}: {error}");
  }
}

#[test]
fn a_moved_directory_merged_with_the_other_side_knows_its_parent() {
  for conflicts in BOTH_RULES {
    let (store, ours, base, dirs) = directories(conflicts);
    let theirs = store.checkout(Some(&base)).unwrap();
    // We move X into D; they add a file to X. Both land.
    move_into(&ours, "X", dirs.d);
    theirs
      .create(dirs.x, "new", Kind::File, 0o644, true)
      .wait()
      .unwrap();
    let head = theirs.stage().wait().unwrap().unwrap().next;
    let staged = ours.stage().wait().unwrap().unwrap();
    let version = ours.rebase(&staged, &head).wait().unwrap();
    let merged = store.checkout(Some(&version)).unwrap();
    assert_eq!(merged.lookup(dirs.d, "X").wait().unwrap(), dirs.x);
    merged.lookup(dirs.x, "new").wait().unwrap();
    assert_eq!(find_keep(&merged).unwrap(), "precious", "{conflicts:?}");
    assert_eq!(
      merged.parent(dirs.x).wait().unwrap(),
      Some((dirs.d, "X".to_owned())),
      "{conflicts:?}"
    );
  }
}

/// The rules under which a commit's writes win over the other side's: see
/// [`Conflicts::LastWriterWins`].
const WRITES_WIN: [Conflicts; 3] = [
  Conflicts::LastWriterWins,
  Conflicts::Leases,
  Conflicts::Private,
];

/// A store with conflict rule `conflicts`, a working tree on it, and a
/// version holding `/a/b/old` and `/a/b/kept`, a file each. Returns the
/// store, the working tree checked out at that version, the version, and
/// the ids of `/a` and `/a/b`.
fn nested(conflicts: Conflicts) -> (MemoryStore, Memory, pocket_vfs::Version, u64, u64) {
  let store = MemoryStore::new(MountCaps {
    conflicts,
    ..MountCaps::VERSIONED
  });
  let fs = store.open();
  let a = fs
    .create(fs.root(), "a", Kind::Directory, 0o755, true)
    .wait()
    .unwrap();
  let b = fs
    .create(a, "b", Kind::Directory, 0o755, true)
    .wait()
    .unwrap();
  for name in ["old", "kept"] {
    let file = fs.create(b, name, Kind::File, 0o644, true).wait().unwrap();
    fs.write(file, 0, VmBytes::unbudgeted(name.as_bytes().to_vec()))
      .wait()
      .unwrap();
  }
  let base = fs.stage().wait().unwrap().unwrap().next;
  fs.checkout(Some(&base)).wait().unwrap();
  (store, fs, base, a, b)
}

/// The names in directory `dir`.
fn names(fs: &Memory, dir: u64) -> Vec<String> {
  let (entries, _) = fs.readdir(dir, None, 100).wait().unwrap();
  let mut names: Vec<_> = entries.into_iter().map(|entry| entry.name).collect();
  names.sort();
  names
}

#[test]
fn a_write_into_a_directory_the_other_side_removed_puts_it_back() {
  for conflicts in WRITES_WIN {
    let (store, ours, base, a, b) = nested(conflicts);
    let theirs = store.checkout(Some(&base)).unwrap();
    // We add a file to /a/b and rewrite /a/b/kept; they remove /a whole and
    // commit first. Our new file lands, back where we made it; what only
    // they removed stays removed, and the rewritten file goes with it, as it
    // would had they unlinked only that.
    let new = ours
      .create(b, "new", Kind::File, 0o644, true)
      .wait()
      .unwrap();
    ours
      .write(new, 0, VmBytes::unbudgeted(b"ours".to_vec()))
      .wait()
      .unwrap();
    let kept = ours.lookup(b, "kept").wait().unwrap();
    ours
      .write(kept, 0, VmBytes::unbudgeted(b"KEPT".to_vec()))
      .wait()
      .unwrap();
    theirs
      .unlink(theirs.root(), "a", pocket_abi::RemoveKind::Recursive)
      .wait()
      .unwrap();
    let head = theirs.stage().wait().unwrap().unwrap().next;
    let staged = ours.stage().wait().unwrap().unwrap();
    let version = ours
      .rebase(&staged, &head)
      .wait()
      .unwrap_or_else(|error| panic!("{conflicts:?}: {error}"));

    let merged = store.checkout(Some(&version)).unwrap();
    let root = merged.root();
    assert_eq!(merged.lookup(root, "a").wait().unwrap(), a, "{conflicts:?}");
    assert_eq!(merged.lookup(a, "b").wait().unwrap(), b, "{conflicts:?}");
    assert_eq!(names(&merged, b), ["new"], "{conflicts:?}");
    let new = merged.lookup(b, "new").wait().unwrap();
    assert_eq!(
      merged.read(new, 0, 100).wait().unwrap(),
      b"ours",
      "{conflicts:?}"
    );
    assert_eq!(
      merged.getattr(root).wait().unwrap().nlink,
      3,
      "{conflicts:?}"
    );
    assert_eq!(merged.getattr(a).wait().unwrap().nlink, 3, "{conflicts:?}");

    // The working tree moves onto it, and the next commit goes through.
    ours.adopt(&staged, &version).wait().unwrap();
    put_file(&ours, "later", "later");
    let next = ours.stage().wait().unwrap().unwrap();
    assert_eq!(next.base, Some(version), "{conflicts:?}");
  }
}

#[test]
fn a_write_into_a_removed_directory_still_conflicts_where_reads_are_checked() {
  for conflicts in [Conflicts::ValidateReads, Conflicts::Merge] {
    let (store, ours, base, _, b) = nested(conflicts);
    let theirs = store.checkout(Some(&base)).unwrap();
    ours
      .create(b, "new", Kind::File, 0o644, true)
      .wait()
      .unwrap();
    theirs
      .unlink(theirs.root(), "a", pocket_abi::RemoveKind::Recursive)
      .wait()
      .unwrap();
    let head = theirs.stage().wait().unwrap().unwrap().next;
    let staged = ours.stage().wait().unwrap().unwrap();
    let error = ours.rebase(&staged, &head).wait().unwrap_err();
    assert_eq!(error.errno, Errno::Estale, "{conflicts:?}: {error}");
  }
}

#[test]
fn a_directory_put_back_yields_to_a_new_one_under_its_name() {
  for conflicts in WRITES_WIN {
    let (store, ours, base, _, b) = nested(conflicts);
    let theirs = store.checkout(Some(&base)).unwrap();
    ours
      .create(b, "new", Kind::File, 0o644, true)
      .wait()
      .unwrap();
    // They remove /a and make a new /a in its place.
    let root = theirs.root();
    theirs
      .unlink(root, "a", pocket_abi::RemoveKind::Recursive)
      .wait()
      .unwrap();
    theirs
      .create(root, "a", Kind::Directory, 0o755, true)
      .wait()
      .unwrap();
    let head = theirs.stage().wait().unwrap().unwrap().next;
    let staged = ours.stage().wait().unwrap().unwrap();
    let error = ours.rebase(&staged, &head).wait().unwrap_err();
    assert_eq!(error.errno, Errno::Estale, "{conflicts:?}: {error}");
  }
}

#[test]
fn a_directory_put_back_keeps_a_directory_made_before_it_and_moved_into_it() {
  for conflicts in WRITES_WIN {
    let store = MemoryStore::new(MountCaps {
      conflicts,
      ..MountCaps::VERSIONED
    });
    let fs = store.open();
    let root = fs.root();
    // `b` is made before `a`, so it has the lower id, and then moved into
    // `a`.
    let b = fs
      .create(root, "b", Kind::Directory, 0o755, true)
      .wait()
      .unwrap();
    let a = fs
      .create(root, "a", Kind::Directory, 0o755, true)
      .wait()
      .unwrap();
    fs.rename((root, "b"), (a, "b"), pocket_abi::RenameMode::Replace)
      .wait()
      .unwrap();
    let base = fs.stage().wait().unwrap().unwrap().next;

    let ours = store.checkout(Some(&base)).unwrap();
    let theirs = store.checkout(Some(&base)).unwrap();
    // We write in both; they remove `/a` whole and commit first.
    put_in(&ours, b, "new", "in b");
    put_in(&ours, a, "x", "in a");
    theirs
      .unlink(root, "a", pocket_abi::RemoveKind::Recursive)
      .wait()
      .unwrap();
    let head = theirs.stage().wait().unwrap().unwrap().next;
    let staged = ours.stage().wait().unwrap().unwrap();
    let version = ours
      .rebase(&staged, &head)
      .wait()
      .unwrap_or_else(|error| panic!("{conflicts:?}: {error}"));

    let merged = store.checkout(Some(&version)).unwrap();
    assert_eq!(merged.lookup(root, "a").wait().unwrap(), a, "{conflicts:?}");
    assert_eq!(merged.lookup(a, "b").wait().unwrap(), b, "{conflicts:?}");
    assert_eq!(names(&merged, a), ["b", "x"], "{conflicts:?}");
    assert_eq!(names(&merged, b), ["new"], "{conflicts:?}");
    assert_eq!(merged.getattr(a).wait().unwrap().nlink, 3, "{conflicts:?}");
    store.check(Some(&version)).unwrap();
  }
}

#[test]
fn crossing_file_moves_never_link_a_file_twice() {
  for conflicts in [
    Conflicts::LastWriterWins,
    Conflicts::Leases,
    Conflicts::Private,
    Conflicts::ValidateReads,
  ] {
    let store = MemoryStore::new(MountCaps {
      conflicts,
      ..MountCaps::VERSIONED
    });
    let fs = store.open();
    let root = fs.root();
    let [x, y, z] = ["x", "y", "z"].map(|name| {
      fs.create(root, name, Kind::Directory, 0o755, true)
        .wait()
        .unwrap()
    });
    put_in(&fs, x, "f", "moved");
    let base = fs.stage().wait().unwrap().unwrap().next;

    let ours = store.checkout(Some(&base)).unwrap();
    let theirs = store.checkout(Some(&base)).unwrap();
    // We move x/f to y/f; they move it to z/f and commit first.
    let mode = pocket_abi::RenameMode::Replace;
    ours.rename((x, "f"), (y, "f"), mode).wait().unwrap();
    theirs.rename((x, "f"), (z, "f"), mode).wait().unwrap();
    let head = theirs.stage().wait().unwrap().unwrap().next;
    let staged = ours.stage().wait().unwrap().unwrap();
    match ours.rebase(&staged, &head).wait() {
      Err(error) => assert_eq!(error.errno, Errno::Estale, "{conflicts:?}: {error}"),
      Ok(version) => {
        let merged = store.checkout(Some(&version)).unwrap();
        let linked: Vec<_> = [y, z]
          .into_iter()
          .filter_map(|dir| merged.lookup(dir, "f").wait().ok())
          .collect();
        assert_eq!(linked.len(), 1, "{conflicts:?}: f is linked {linked:?}");
        assert_eq!(
          merged.getattr(linked[0]).wait().unwrap().nlink,
          1,
          "{conflicts:?}"
        );
        store.check(Some(&version)).unwrap();
      }
    }
  }
}

/// Writes `text` to a new file `name` in directory `dir`.
fn put_in(fs: &Memory, dir: u64, name: &str, text: &str) {
  let node = fs
    .create(dir, name, Kind::File, 0o644, true)
    .wait()
    .unwrap();
  fs.write(node, 0, VmBytes::unbudgeted(text.as_bytes().to_vec()))
    .wait()
    .unwrap();
}
