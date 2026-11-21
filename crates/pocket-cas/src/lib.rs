//! Content-addressed file contents, kept as chunks on another filesystem.
//!
//! [`ChunkedFs`] wraps any [`Txn`] filesystem, the *lower* one, and shows the
//! same tree with one difference: a regular file's contents aren't stored in
//! the lower file. The lower file holds a small *chunkref* instead, its size
//! and the ids of the [`CHUNK`]-byte pieces it's made of, and each piece is a
//! file of its own under [`STORE`], named by its [`object_id`]. A file of at
//! most [`INLINE`] bytes keeps its bytes in the chunkref instead. Directories,
//! symlinks, modes, times and hard links pass straight through, and a file's
//! node id is its lower chunkref's.
//!
//! Over a [`Memory`](pocket_vfs::Memory) this gives copy-on-write pages
//! without changing it: chunk files never change once written, so a version
//! and the working tree share them, and writing to a file after a commit
//! copies its chunkref and the chunks it touches, not the whole file. A
//! durable store saves only the chunks that are new, since the others are
//! the same nodes it saved before.
//!
//! Writes go to chunks held in memory, and [`Txn::stage`] hashes them,
//! writes the new chunk files and chunkrefs to the lower filesystem, deletes
//! chunks nothing refers to any more, and then stages the lower filesystem.
//! [`Txn::checkout`] drops whatever wasn't staged, but a commit calls
//! [`Txn::adopt`], which keeps what was written since the stage: a commit can
//! run while a guest writes.
//!
//! A version is the lower filesystem's version, and its tree holds
//! [`STORE`], so whatever keeps a version, such as a generation, a draft or a
//! lease, keeps the chunks its files refer to. [`Txn::restore`] restores a
//! version in the lower filesystem, which carries its differences as writes,
//! chunks included, so it works whenever the lower filesystem's does.
//!
//! # Reference counts
//!
//! A chunk is deleted when no chunkref refers to it. The counts live in
//! memory: writes change them as chunkrefs are written at stage, and removals
//! as files disappear. They survive adopting or checking out the version this
//! just staged, which is what a commit does next, so a commit costs what it
//! changed. A fork starts without them, and checking out anything else, a
//! restore or a rollback, forgets them, as does [`Txn::restore`]: the counts
//! it had were for the tree it replaced. The next stage that changes
//! something rebuilds them by reading every chunkref in the tree, once,
//! after the lower filesystem has staged, so those reads aren't part of what
//! the commit validates. Chunks that finds unused go at the stage after.
//!
//! # Merging
//!
//! [`STORE`] is marked [`ADDRESSED`] on a lower filesystem that supports it,
//! so two sides that add the same chunk don't conflict, and nor does
//! reading a chunk the other side touched. Using an existing chunk again
//! touches it, so a side that deleted it as unused at the same time
//! conflicts instead of leaving a dangling reference. A lower filesystem
//! that merges without checking, last-writer-wins or leases, can't make
//! that guarantee, so over one of those unused chunks are never deleted.
//!
//! # Limits
//!
//! This is a prototype. It cuts files at fixed [`CHUNK`] offsets, so an
//! insertion near the start of a file makes every later chunk new, and it
//! doesn't compress. The reference counts are only in memory, and rebuilding
//! them reads every chunkref in the tree. The 256 fanout directories under
//! [`STORE`] are created together and never removed. Only tests use it
//! yet.

use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use futures_util::lock::Mutex;
use pocket_abi::{
  Conflicts, Errno, Kind, Metadata, MountCaps, MountFeatures, READDIR_PAGE, RemoveKind,
  RenameMode, SysError, SysResult, TimeSet, mode,
};
use pocket_vfs::{
  ADDRESSED, Attr, FILE_READ_CHUNK, FileSystem, MemoryBudget, MemoryReservation, NodeId,
  Op, Page, ReadSet, Staged, Txn, Version, WallClock, check_id, object_id, span,
};
use serde::{Deserialize, Serialize};

/// The size of a chunk. The last chunk of a file can be shorter, and so can
/// any other: the bytes a chunk doesn't have, up to its full size, are zeros.
pub const CHUNK: usize = 256 * 1024;

/// The largest file kept in its chunkref rather than in chunks.
pub const INLINE: usize = 16 * 1024;

/// The directory in the lower filesystem's root that holds the chunks, as
/// `STORE/ab/cdef…` for the chunk `abcdef…`. It's hidden from the tree
/// [`ChunkedFs`] shows.
pub const STORE: &str = ".pocket-cas";

/// The first byte of a lower file holding a small file's bytes.
const INLINED: u8 = b'i';

/// The first byte of a lower file holding a [`ChunkRef`].
const CHUNKED: u8 = b'c';

/// A filesystem that keeps file contents as content-addressed chunks on
/// another filesystem. See [the crate docs](crate).
pub struct ChunkedFs {
  inner: Arc<Inner>,
}

impl fmt::Debug for ChunkedFs {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("ChunkedFs")
      .field("caps", &self.inner.lower.caps())
      .finish_non_exhaustive()
  }
}

struct Inner {
  locks: SysResult<Arc<dyn pocket_vfs::FileLockView>>,
  lower: Arc<dyn Txn>,
  state: Mutex<State>,
  /// Set by anything that changes the tree, and cleared when a stage begins,
  /// so a checkout can tell whether the lower tree is still the one it
  /// staged. A write sets it before it takes the state lock, so it can land
  /// while a stage or checkout holds the lock: clearing it only at the
  /// start, and in a checkout once it has been read, never erases a mark.
  touched: AtomicBool,
  resident: Arc<AtomicU64>,
  budget: MemoryBudget,
}

#[derive(Default)]
struct State {
  /// The contents of every file read or written since the last checkout.
  files: HashMap<NodeId, Contents>,
  /// How many chunkrefs refer to each chunk, if known.
  refs: Option<Refs>,
  /// Files removed while open, with the chunks they refer to, which are
  /// released once the file is gone.
  orphans: HashMap<NodeId, Vec<String>>,
  /// Whether something was removed since the last stage.
  removed: bool,
  /// The version the last stage produced, if nothing has changed since.
  staged: Option<Version>,
}

#[derive(Default)]
struct Refs {
  counts: HashMap<String, u64>,
  /// Chunks whose count reached zero since the last stage.
  unused: BTreeSet<String>,
}

impl Refs {
  fn add(&mut self, ids: &[String]) {
    for id in ids {
      *self.counts.entry(id.clone()).or_default() += 1;
    }
  }

  fn release(&mut self, ids: &[String]) {
    for id in ids {
      if let Some(count) = self.counts.get_mut(id) {
        *count = count.saturating_sub(1);
        if *count == 0 {
          self.unused.insert(id.clone());
        }
      }
    }
  }

  fn is_unused(&self, id: &str) -> bool {
    self.counts.get(id).is_none_or(|count| *count == 0)
  }
}

struct Contents {
  account: Account,
  size: u64,
  /// Chunk `i` covers bytes `i * CHUNK..(i + 1) * CHUNK`. Missing chunks
  /// past the end of this list are holes.
  chunks: Vec<Slot>,
  /// The chunks the chunkref in the lower file refers to.
  stored: Vec<String>,
  /// Whether this differs from the lower file.
  dirty: bool,
}

enum Slot {
  /// All zeros, stored nowhere.
  Hole,
  /// A chunk file in [`STORE`].
  Stored(String),
  /// Bytes held here: written since the last stage, or a small file's.
  Held(Vec<u8>),
}

/// What a lower file holds, after [`CHUNKED`], in place of the contents of
/// a file too big to inline.
#[derive(Serialize, Deserialize)]
struct ChunkRef {
  size: u64,
  chunks: Vec<Option<String>>,
}

fn corrupt(error: impl fmt::Display) -> SysError {
  SysError::io(format!("not a chunkref: {error}"))
}

impl Contents {
  fn parse(data: &[u8]) -> SysResult<Self> {
    let (chunks, stored, size) = match data.split_first() {
      None => (Vec::new(), Vec::new(), 0),
      Some((&INLINED, bytes)) => (
        vec![Slot::Held(bytes.to_vec())],
        Vec::new(),
        length(bytes.len()),
      ),
      Some((&CHUNKED, json)) => {
        let chunkref: ChunkRef = serde_json::from_slice(json).map_err(corrupt)?;
        let mut chunks = Vec::with_capacity(chunkref.chunks.len());
        let mut stored = Vec::new();
        for chunk in chunkref.chunks {
          chunks.push(match chunk {
            None => Slot::Hole,
            Some(id) => {
              check_id(&id).map_err(|error| corrupt(error.message))?;
              stored.push(id.clone());
              Slot::Stored(id)
            }
          });
        }
        (chunks, stored, chunkref.size)
      }
      Some((tag, _)) => return Err(corrupt(format!("unknown tag {tag}"))),
    };
    Ok(Self {
      account: Account::default(),
      size,
      chunks,
      stored,
      dirty: false,
    })
  }
}

#[derive(Default)]
struct Account {
  counter: Option<Arc<AtomicU64>>,
  reservation: Option<MemoryReservation>,
  bytes: u64,
}

impl Drop for Account {
  fn drop(&mut self) {
    if let Some(counter) = &self.counter {
      counter.fetch_sub(self.bytes, Ordering::Relaxed);
    }
  }
}

impl Contents {
  fn resident(&self) -> u64 {
    let slots = self.chunks.len() * size_of::<Slot>();
    let buffers: usize = self
      .chunks
      .iter()
      .map(|slot| match slot {
        Slot::Hole => 0,
        Slot::Stored(id) => id.len(),
        Slot::Held(bytes) => bytes.len(),
      })
      .sum();
    (size_of::<Self>()
      + slots
      + buffers
      + self.stored.iter().map(String::len).sum::<usize>()) as u64
  }

  fn admission(&self) -> u64 {
    self
      .resident()
      .saturating_add(
        self
          .chunks
          .iter()
          .filter(|slot| matches!(slot, Slot::Held(_)))
          .count() as u64
          * 128,
      )
      .saturating_add(self.inline(self.size))
  }

  fn inline(&self, size: u64) -> u64 {
    if size == 0 || size > length(INLINE) {
      return 0;
    }
    match self.chunks.first() {
      Some(Slot::Held(bytes)) => size.saturating_sub(length(bytes.len())),
      Some(_) => size + 128,
      None => size + 128 + length(size_of::<Slot>()),
    }
  }

  fn attach(&mut self, inner: &Inner) -> SysResult<()> {
    let bytes = self.resident();
    self.account.reservation = Some(inner.budget.reserve(self.admission())?);
    self.account.counter = Some(Arc::clone(&inner.resident));
    self.account.bytes = bytes;
    inner.resident.fetch_add(bytes, Ordering::Relaxed);
    Ok(())
  }

  fn reserve(&mut self, bytes: u64) -> SysResult<()> {
    if let Some(reservation) = &mut self.account.reservation {
      reservation.resize(reservation.bytes().max(bytes))?;
    }
    Ok(())
  }
}

struct Accounted<'a>(&'a mut Contents);

impl std::ops::Deref for Accounted<'_> {
  type Target = Contents;
  fn deref(&self) -> &Contents {
    self.0
  }
}

impl std::ops::DerefMut for Accounted<'_> {
  fn deref_mut(&mut self) -> &mut Contents {
    self.0
  }
}

impl Drop for Accounted<'_> {
  fn drop(&mut self) {
    let bytes = self.0.resident();
    let admitted = self.0.admission();
    if let Some(counter) = &self.0.account.counter {
      if bytes >= self.0.account.bytes {
        counter.fetch_add(bytes - self.0.account.bytes, Ordering::Relaxed);
      } else {
        counter.fetch_sub(self.0.account.bytes - bytes, Ordering::Relaxed);
      }
    }
    self.0.account.bytes = bytes;
    if let Some(reservation) = &mut self.0.account.reservation {
      reservation
        .resize(admitted)
        .expect("chunk buffers were admitted before allocation");
    }
  }
}

/// Which chunk byte `at` is in, and where in it.
fn position(at: u64) -> SysResult<(usize, usize)> {
  let index = usize::try_from(at / CHUNK as u64).map_err(|_| too_big())?;
  let offset = usize::try_from(at % CHUNK as u64).map_err(|_| too_big())?;
  Ok((index, offset))
}

fn too_big() -> SysError {
  SysError::new(Errno::Efbig, "the file is too large")
}

/// A length as a file offset. A `usize` is never wider than 64 bits here.
fn length(len: usize) -> u64 {
  len as u64
}

fn missing(id: &str) -> SysError {
  SysError::io(format!("chunk {id} is missing"))
}

fn is_gone(error: &SysError) -> bool {
  matches!(error.errno, Errno::Estale | Errno::Enoent)
}

impl Inner {
  fn root(&self) -> NodeId {
    self.lower.root()
  }

  fn reserved(&self, dir: NodeId, name: &str) -> bool {
    dir == self.root() && name == STORE
  }

  fn touch(&self) {
    self.touched.store(true, Ordering::Relaxed);
  }

  async fn regular(&self, node: NodeId, what: &str) -> SysResult<Metadata> {
    let metadata = self.lower.getattr(node).await?;
    match metadata.kind {
      Kind::File => Ok(metadata),
      Kind::Directory => Err(SysError::is_directory(what)),
      _ => Err(SysError::invalid("not a regular file")),
    }
  }

  /// The lower node's metadata, or `None` if it no longer exists.
  async fn exists(&self, node: NodeId) -> SysResult<Option<Metadata>> {
    match self.lower.getattr(node).await {
      Ok(metadata) => Ok(Some(metadata)),
      Err(error) if is_gone(&error) => Ok(None),
      Err(error) => Err(error),
    }
  }

  async fn read_all(&self, node: NodeId) -> SysResult<Vec<u8>> {
    let mut data = Vec::new();
    loop {
      let part = self
        .lower
        .read(node, length(data.len()), FILE_READ_CHUNK)
        .await?;
      if part.is_empty() {
        return Ok(data);
      }
      data.extend(part);
    }
  }

  async fn list(&self, dir: NodeId) -> SysResult<Vec<pocket_abi::DirEntry>> {
    let mut entries = Vec::new();
    let mut cursor = None;
    loop {
      let (page, next) = self.lower.readdir(dir, cursor, READDIR_PAGE).await?;
      entries.extend(page);
      match next {
        Some(next) => cursor = Some(next),
        None => return Ok(entries),
      }
    }
  }

  async fn contents<'a>(
    &self,
    files: &'a mut HashMap<NodeId, Contents>,
    node: NodeId,
  ) -> SysResult<&'a mut Contents> {
    match files.entry(node) {
      Entry::Occupied(entry) => Ok(entry.into_mut()),
      Entry::Vacant(entry) => {
        let mut contents = Contents::parse(&self.read_all(node).await?)?;
        contents.attach(self)?;
        Ok(entry.insert(contents))
      }
    }
  }

  /// The chunks the lower file `node` refers to.
  async fn stored(
    &self,
    files: &HashMap<NodeId, Contents>,
    node: NodeId,
  ) -> SysResult<Vec<String>> {
    match files.get(&node) {
      Some(contents) => Ok(contents.stored.clone()),
      None => Ok(Contents::parse(&self.read_all(node).await?)?.stored),
    }
  }

  async fn child(
    &self,
    dir: NodeId,
    name: &str,
    create: bool,
  ) -> SysResult<Option<NodeId>> {
    match self.lower.lookup(dir, name).await {
      Ok(node) => Ok(Some(node)),
      Err(error) if error.errno == Errno::Enoent && create => self
        .lower
        .create(dir, name, Kind::Directory, mode::DIR, false)
        .await
        .map(Some),
      Err(error) if error.errno == Errno::Enoent => Ok(None),
      Err(error) => Err(error),
    }
  }

  /// The chunk store. Creating it marks it content-addressed, for a lower
  /// filesystem that merges, and makes all 256 fanout directories up front,
  /// so two sides adding chunks never both create the same directory.
  async fn store(&self, create: bool) -> SysResult<Option<NodeId>> {
    let root = self.root();
    match self.lower.lookup(root, STORE).await {
      Ok(store) => return Ok(Some(store)),
      Err(error) if error.errno == Errno::Enoent && create => {}
      Err(error) if error.errno == Errno::Enoent => return Ok(None),
      Err(error) => return Err(error),
    }
    let store = self
      .lower
      .create(root, STORE, Kind::Directory, mode::DIR, true)
      .await?;
    match self
      .lower
      .control(store, ADDRESSED, Some(serde_json::Value::Bool(true)))
      .await
    {
      Ok(_) => {}
      Err(error) if error.errno == Errno::Enosys => {}
      Err(error) => return Err(error),
    }
    for fanout in 0..=u8::MAX {
      self
        .lower
        .create(
          store,
          &format!("{fanout:02x}"),
          Kind::Directory,
          mode::DIR,
          false,
        )
        .await?;
    }
    Ok(Some(store))
  }

  /// The directory chunk `id` lives in.
  async fn fanout(&self, id: &str, create: bool) -> SysResult<Option<NodeId>> {
    let Some(store) = self.store(create).await? else {
      return Ok(None);
    };
    self.child(store, &id[..2], create).await
  }

  /// Whether unreferenced chunks can be deleted. A lower filesystem that
  /// merges without checking can't be trusted with it: one side could
  /// delete a chunk the other side has just started using again.
  fn deletes(&self) -> bool {
    !matches!(
      self.lower.caps().conflicts,
      Conflicts::LastWriterWins | Conflicts::Leases
    )
  }

  async fn chunk(&self, id: &str) -> SysResult<NodeId> {
    let dir = self.fanout(id, false).await?.ok_or_else(|| missing(id))?;
    self.lower.lookup(dir, &id[2..]).await.map_err(|error| {
      if error.errno == Errno::Enoent {
        missing(id)
      } else {
        error
      }
    })
  }

  /// `len` bytes of chunk `id` from `offset`, padded with zeros.
  async fn read_chunk(&self, id: &str, offset: usize, len: usize) -> SysResult<Vec<u8>> {
    let node = self.chunk(id).await?;
    let mut data = Vec::with_capacity(len);
    while data.len() < len {
      let want = u32::try_from(len - data.len()).unwrap_or(u32::MAX);
      let part = self
        .lower
        .read(node, length(offset + data.len()), want)
        .await?;
      if part.is_empty() {
        break;
      }
      data.extend(part);
    }
    data.resize(len, 0);
    Ok(data)
  }

  async fn write_all(&self, node: NodeId, data: &[u8]) -> SysResult<()> {
    let mut offset = 0;
    while offset < data.len() {
      let written = self
        .lower
        .write(node, length(offset), data[offset..].to_vec())
        .await?;
      let written = usize::try_from(written)
        .map_err(|_| SysError::io("invalid chunk write length"))?;
      if written == 0 || written > data.len() - offset {
        return Err(SysError::io("incomplete chunk write"));
      }
      offset += written;
    }
    Ok(())
  }

  async fn store_chunk(&self, data: &[u8]) -> SysResult<String> {
    let id = object_id(data);
    let dir = self.fanout(&id, true).await?.ok_or_else(|| missing(&id))?;
    match self.lower.lookup(dir, &id[2..]).await {
      // Touched, so a side that deleted it as unused at the same time
      // conflicts with this one using it again.
      Ok(node) if self.lower.getattr(node).await?.size == length(data.len()) => {
        self
          .lower
          .setattr(
            node,
            Attr {
              mtime: Some(TimeSet::Now),
              ..Attr::default()
            },
          )
          .await?;
      }
      Ok(_) => {
        self.lower.unlink(dir, &id[2..], RemoveKind::File).await?;
        self.write_chunk(dir, &id, data).await?;
      }
      Err(error) if error.errno == Errno::Enoent => {
        self.write_chunk(dir, &id, data).await?;
      }
      Err(error) => return Err(error),
    }
    Ok(id)
  }

  async fn write_chunk(&self, dir: NodeId, id: &str, data: &[u8]) -> SysResult<()> {
    let node = self
      .lower
      .create(dir, &id[2..], Kind::File, 0o444, true)
      .await?;
    if let Err(error) = self.write_all(node, data).await {
      let _ = self.lower.unlink(dir, &id[2..], RemoveKind::File).await;
      return Err(error);
    }
    Ok(())
  }

  /// Deletes the chunks in `ids`, if [`deletes`](Self::deletes) allows it.
  /// The fanout directories stay, empty or not.
  async fn delete_chunks(&self, ids: impl IntoIterator<Item = String>) -> SysResult<()> {
    if !self.deletes() {
      return Ok(());
    }
    for id in ids {
      let Some(dir) = self.fanout(&id, false).await? else {
        continue;
      };
      match self.lower.unlink(dir, &id[2..], RemoveKind::File).await {
        Ok(()) => {}
        Err(error) if error.errno == Errno::Enoent => {}
        Err(error) => return Err(error),
      }
    }
    Ok(())
  }

  /// Bytes `offset..end` of `contents`.
  async fn gather(
    &self,
    contents: &Contents,
    offset: u64,
    end: u64,
  ) -> SysResult<Vec<u8>> {
    let mut data = Vec::new();
    let mut at = offset;
    while at < end {
      let (index, start) = position(at)?;
      let take = usize::try_from(end - at)
        .unwrap_or(usize::MAX)
        .min(CHUNK - start);
      match contents.chunks.get(index) {
        None | Some(Slot::Hole) => data.resize(data.len() + take, 0),
        Some(Slot::Held(bytes)) => {
          let have = bytes.get(start..).unwrap_or_default();
          let have = &have[..have.len().min(take)];
          data.extend_from_slice(have);
          data.resize(data.len() + take - have.len(), 0);
        }
        Some(Slot::Stored(id)) => data.extend(self.read_chunk(id, start, take).await?),
      }
      at += length(take);
    }
    Ok(data)
  }

  async fn read(&self, node: NodeId, offset: u64, len: u32) -> SysResult<Vec<u8>> {
    self.regular(node, "read").await?;
    let mut state = self.state.lock().await;
    let contents = self.contents(&mut state.files, node).await?;
    let end = offset.saturating_add(u64::from(len)).min(contents.size);
    self.gather(contents, offset, end).await
  }

  /// Makes chunk `index` of `contents` one held in memory, loading it if
  /// it's stored.
  async fn held<'a>(
    &self,
    contents: &'a mut Contents,
    index: usize,
  ) -> SysResult<&'a mut Vec<u8>> {
    while contents.chunks.len() <= index {
      contents.chunks.push(Slot::Hole);
    }
    let slot = &mut contents.chunks[index];
    match slot {
      Slot::Held(_) => {}
      Slot::Hole => *slot = Slot::Held(Vec::new()),
      Slot::Stored(id) => {
        let data = self.read_all(self.chunk(id).await?).await?;
        *slot = Slot::Held(data);
      }
    }
    match slot {
      Slot::Held(data) => Ok(data),
      _ => Err(SysError::io("a chunk didn't load")),
    }
  }

  async fn write(
    &self,
    node: NodeId,
    offset: Option<u64>,
    data: &[u8],
  ) -> SysResult<u64> {
    self.regular(node, "write").await?;
    let mut state = self.state.lock().await;
    let mut contents = Accounted(self.contents(&mut state.files, node).await?);
    let offset = offset.unwrap_or(contents.size);
    // Checked before `held` pushes a hole for every chunk up to the offset.
    let end = length(span(offset, length(data.len()))?.end);
    let last = usize::try_from(end.div_ceil(CHUNK as u64)).map_err(|_| too_big())?;
    let slots = last.saturating_sub(contents.chunks.len()) * size_of::<Slot>();
    let mut growth = slots as u64;
    let mut planned = 0;
    while planned < data.len() {
      let (index, start) = position(offset + length(planned))?;
      let take = (data.len() - planned).min(CHUNK - start);
      growth = growth.saturating_add(match contents.chunks.get(index) {
        Some(Slot::Held(bytes)) => (start + take).saturating_sub(bytes.len()) as u64,
        Some(Slot::Stored(_)) => CHUNK as u64 + 128,
        _ => (start + take) as u64 + 128,
      });
      planned += take;
    }
    let reserve = contents.admission().saturating_add(growth);
    contents.reserve(reserve)?;
    let mut written = 0;
    while written < data.len() {
      let (index, start) = position(offset + length(written))?;
      let take = (data.len() - written).min(CHUNK - start);
      let chunk = self.held(&mut contents, index).await?;
      if chunk.len() < start + take {
        chunk.resize(start + take, 0);
      }
      chunk[start..start + take].copy_from_slice(&data[written..written + take]);
      written += take;
    }
    contents.size = contents.size.max(end);
    contents.dirty = true;
    drop(contents);
    drop(state);
    self
      .lower
      .setattr(
        node,
        Attr {
          mtime: Some(TimeSet::Now),
          ..Attr::default()
        },
      )
      .await?;
    Ok(offset)
  }

  async fn truncate(&self, node: NodeId, size: u64) -> SysResult<()> {
    self.regular(node, "truncate").await?;
    span(0, size)?;
    let mut state = self.state.lock().await;
    let mut contents = Accounted(self.contents(&mut state.files, node).await?);
    let mut reserve = contents.admission().saturating_add(contents.inline(size));
    if size < contents.size
      && size > 0
      && matches!(
        contents.chunks.get(position(size - 1)?.0),
        Some(Slot::Stored(_))
      )
    {
      reserve = reserve.saturating_add(CHUNK as u64 + 128);
    }
    contents.reserve(reserve)?;
    if size < contents.size {
      let keep = usize::try_from(size.div_ceil(CHUNK as u64)).map_err(|_| too_big())?;
      contents.chunks.truncate(keep);
      if keep > 0 && contents.chunks.len() == keep {
        let span = usize::try_from(size - length(keep - 1) * length(CHUNK))
          .map_err(|_| too_big())?;
        let longer = match &contents.chunks[keep - 1] {
          Slot::Hole => false,
          Slot::Held(data) => data.len() > span,
          Slot::Stored(id) => {
            self.lower.getattr(self.chunk(id).await?).await?.size > length(span)
          }
        };
        if longer {
          self.held(&mut contents, keep - 1).await?.truncate(span);
        }
      }
    }
    contents.size = size;
    contents.dirty = true;
    Ok(())
  }

  async fn setattr(&self, node: NodeId, mut attr: Attr) -> SysResult<()> {
    if let Some(size) = attr.size.take() {
      self.truncate(node, size).await?;
      attr.mtime.get_or_insert(TimeSet::Now);
    }
    self.lower.setattr(node, attr).await
  }

  async fn getattr(&self, node: NodeId) -> SysResult<Metadata> {
    let mut metadata = self.lower.getattr(node).await?;
    if metadata.kind == Kind::File {
      let mut state = self.state.lock().await;
      metadata.size = self.contents(&mut state.files, node).await?.size;
    }
    Ok(metadata)
  }

  /// The files that removing `name` from `dir` might delete, with the
  /// chunks they refer to: the file itself, or every file under a directory
  /// removed recursively.
  async fn victims(
    &self,
    files: &HashMap<NodeId, Contents>,
    dir: NodeId,
    name: &str,
    recursive: bool,
  ) -> SysResult<Vec<(NodeId, Vec<String>)>> {
    let node = match self.lower.lookup(dir, name).await {
      Ok(node) => node,
      Err(error) if error.errno == Errno::Enoent => return Ok(Vec::new()),
      Err(error) => return Err(error),
    };
    let mut victims = Vec::new();
    let mut seen = BTreeSet::new();
    let mut pending = vec![(node, self.lower.getattr(node).await?.kind)];
    while let Some((node, kind)) = pending.pop() {
      match kind {
        Kind::File if seen.insert(node) => {
          victims.push((node, self.stored(files, node).await?));
        }
        Kind::Directory if recursive => {
          for entry in self.list(node).await? {
            pending.push((self.lower.lookup(node, &entry.name).await?, entry.kind));
          }
        }
        _ => {}
      }
    }
    Ok(victims)
  }

  /// Releases the chunks of the `victims` a removal deleted. One still open
  /// waits in `orphans` until it's gone.
  async fn release(
    &self,
    state: &mut State,
    victims: Vec<(NodeId, Vec<String>)>,
  ) -> SysResult<()> {
    for (node, ids) in victims {
      match self.exists(node).await? {
        None => {
          state.files.remove(&node);
          if let Some(refs) = &mut state.refs {
            refs.release(&ids);
          }
        }
        Some(metadata) if metadata.nlink == 0 => {
          state.orphans.insert(node, ids);
        }
        Some(_) => {}
      }
    }
    Ok(())
  }

  async fn unlink(&self, dir: NodeId, name: &str, kind: RemoveKind) -> SysResult<()> {
    let mut state = self.state.lock().await;
    let victims = if state.refs.is_some() {
      self
        .victims(&state.files, dir, name, kind == RemoveKind::Recursive)
        .await?
    } else {
      Vec::new()
    };
    self.lower.unlink(dir, name, kind).await?;
    state.removed = true;
    self.release(&mut state, victims).await
  }

  async fn rename(
    &self,
    from: (NodeId, &str),
    to: (NodeId, &str),
    mode: RenameMode,
  ) -> SysResult<()> {
    let mut state = self.state.lock().await;
    let victims = if state.refs.is_some() && mode != RenameMode::Exchange {
      self.victims(&state.files, to.0, to.1, false).await?
    } else {
      Vec::new()
    };
    self.lower.rename(from, to, mode).await?;
    state.removed = true;
    self.release(&mut state, victims).await
  }

  /// Writes `contents`' new chunks and its chunkref to the lower file
  /// `node`, keeping the file's modification time, and moves its references
  /// from the chunks it referred to to the ones it refers to now.
  async fn flush(
    &self,
    node: NodeId,
    contents: &mut Contents,
    refs: Option<&mut Refs>,
  ) -> SysResult<()> {
    let mut contents = Accounted(contents);
    let (data, ids) = if contents.size <= length(INLINE) {
      let bytes = self.gather(&contents, 0, contents.size).await?;
      let mut data = Vec::with_capacity(bytes.len() + 1);
      data.push(INLINED);
      data.extend_from_slice(&bytes);
      contents.chunks = if bytes.is_empty() {
        Vec::new()
      } else {
        vec![Slot::Held(bytes)]
      };
      (data, Vec::new())
    } else {
      for slot in &mut contents.chunks {
        if let Slot::Held(bytes) = slot {
          *slot = if bytes.iter().all(|byte| *byte == 0) {
            Slot::Hole
          } else {
            Slot::Stored(self.store_chunk(bytes).await?)
          };
        }
      }
      while matches!(contents.chunks.last(), Some(Slot::Hole)) {
        contents.chunks.pop();
      }
      let chunkref = ChunkRef {
        size: contents.size,
        chunks: contents
          .chunks
          .iter()
          .map(|slot| match slot {
            Slot::Stored(id) => Some(id.clone()),
            _ => None,
          })
          .collect(),
      };
      let mut data = vec![CHUNKED];
      serde_json::to_writer(&mut data, &chunkref)
        .map_err(|error| SysError::io(error.to_string()))?;
      let ids = chunkref.chunks.into_iter().flatten().collect();
      (data, ids)
    };
    let stored = std::mem::replace(&mut contents.stored, ids);
    let Some(metadata) = self.exists(node).await? else {
      // Removed and closed since it was written: its old chunks were
      // released then, and its new ones are only needed if something else
      // refers to them.
      if let Some(refs) = refs {
        refs.unused.extend(contents.stored.iter().cloned());
      }
      return Ok(());
    };
    if let Some(refs) = refs {
      refs.add(&contents.stored);
      refs.release(&stored);
    }
    let size = length(data.len());
    self.write_all(node, &data).await?;
    self
      .lower
      .setattr(
        node,
        Attr {
          size: Some(size),
          mtime: Some(TimeSet::At(metadata.modified)),
          changed: Some(TimeSet::At(metadata.changed)),
          ..Attr::default()
        },
      )
      .await
  }

  /// Counts every chunkref in the lower tree, plus the files removed while
  /// open, and marks the chunks none of them refer to for deletion at the
  /// next stage.
  async fn recount(&self, state: &mut State) -> SysResult<()> {
    let root = self.root();
    let mut refs = Refs::default();
    let mut seen = BTreeSet::new();
    let mut pending = vec![root];
    while let Some(dir) = pending.pop() {
      for entry in self.list(dir).await? {
        if self.reserved(dir, &entry.name) {
          continue;
        }
        match entry.kind {
          Kind::Directory => pending.push(self.lower.lookup(dir, &entry.name).await?),
          Kind::File => {
            let node = self.lower.lookup(dir, &entry.name).await?;
            if seen.insert(node) {
              refs.add(&self.stored(&state.files, node).await?);
            }
          }
          _ => {}
        }
      }
    }
    let unreached: Vec<NodeId> = state
      .files
      .keys()
      .copied()
      .filter(|node| !seen.contains(node))
      .collect();
    for node in unreached {
      if self.exists(node).await?.is_some() {
        let stored = state.files[&node].stored.clone();
        state.orphans.insert(node, stored);
      } else {
        state.files.remove(&node);
      }
    }
    for ids in state.orphans.values() {
      refs.add(ids);
    }
    let mut unused = Vec::new();
    if let Some(store) = self.store(false).await? {
      for fanout in self.list(store).await? {
        let dir = self.lower.lookup(store, &fanout.name).await?;
        for chunk in self.list(dir).await? {
          let id = format!("{}{}", fanout.name, chunk.name);
          if refs.is_unused(&id) {
            unused.push(id);
          }
        }
      }
    }
    refs.unused.extend(unused);
    state.refs = Some(refs);
    Ok(())
  }

  async fn stage(&self) -> SysResult<Option<Staged>> {
    let mut state = self.state.lock().await;
    let state = &mut *state;
    // Before anything is read or written, so a change made while this runs
    // is still marked when it ends.
    self.touched.store(false, Ordering::Relaxed);
    let mut flushed = false;
    for (node, contents) in &mut state.files {
      if contents.dirty {
        self.flush(*node, contents, state.refs.as_mut()).await?;
        contents.dirty = false;
        flushed = true;
      }
    }
    let gone: Vec<NodeId> = {
      let mut gone = Vec::new();
      for node in state.orphans.keys() {
        if self.exists(*node).await?.is_none() {
          gone.push(*node);
        }
      }
      gone
    };
    for node in gone {
      let ids = state.orphans.remove(&node).unwrap_or_default();
      state.files.remove(&node);
      if let Some(refs) = &mut state.refs {
        refs.release(&ids);
      }
    }
    if let Some(refs) = &mut state.refs {
      let unused: Vec<String> = std::mem::take(&mut refs.unused)
        .into_iter()
        .filter(|id| refs.is_unused(id))
        .collect();
      for id in &unused {
        refs.counts.remove(id);
      }
      self.delete_chunks(unused).await?;
    }
    let recount = state.refs.is_none() && (flushed || state.removed);
    state.removed = false;
    let staged = self.lower.stage().await?;
    // Counted after staging, so reading every file isn't part of what this
    // commit validates; the checkout that follows a commit forgets them.
    if recount {
      self.recount(state).await?;
    }
    state.staged = staged.as_ref().map(|staged| staged.next.clone());
    Ok(staged)
  }

  async fn checkout(&self, version: Option<Version>) -> SysResult<()> {
    let mut state = self.state.lock().await;
    // Read and cleared together, before the lower checkout, so a change
    // made during it is marked for the next one.
    let touched = self.touched.swap(false, Ordering::Relaxed);
    let ours = state.staged.is_some() && state.staged == version && !touched;
    let result = self.lower.checkout(version.as_ref()).await;
    if result
      .as_ref()
      .is_err_and(|error| error.errno == Errno::Ebusy)
    {
      self.touched.fetch_or(touched, Ordering::Relaxed);
      return result;
    }
    if result.is_err() || !ours {
      state.files.clear();
      state.orphans.clear();
      state.removed = false;
      state.refs = version.is_none().then(Refs::default);
    }
    state.staged = None;
    result
  }

  /// Makes `version`, which a commit recorded for the tree `staged` was
  /// staged from, the base, and keeps what was written since the stage.
  ///
  /// If `version` is what this staged, the contents held here, the counts
  /// and the removed files still describe the lower tree plus those writes,
  /// so they all stay, and so do the lower tree's own writes since the
  /// stage. Otherwise a rebase merged another commit into it: the contents
  /// written since the stage go to the lower tree first, so the lower
  /// filesystem keeps them, and what this layer knew is dropped, as a
  /// checkout drops it.
  async fn adopt(&self, staged: Staged, version: Version) -> SysResult<()> {
    let mut state = self.state.lock().await;
    let state = &mut *state;
    let touched = self.touched.swap(false, Ordering::Relaxed);
    let ours = state.staged.as_ref() == Some(&staged.next) && staged.next == version;
    if !ours && touched {
      for (node, contents) in &mut state.files {
        if contents.dirty {
          self.flush(*node, contents, None).await?;
          contents.dirty = false;
        }
      }
    }
    let result = self.lower.adopt(&staged, &version).await;
    if result.is_err() || !ours {
      state.files.clear();
      state.orphans.clear();
      state.removed = false;
      state.refs = None;
    }
    state.staged = None;
    result
  }

  /// Restores `version` over `base` in the lower filesystem, which carries
  /// the writes, and forgets everything this layer knew about the tree it
  /// replaced, as a checkout of another version does: the contents it had
  /// read or held, the files removed while open, and the counts, which the
  /// next stage that changes something rebuilds from the restored tree.
  async fn restore(&self, base: Option<Version>, version: Version) -> SysResult<()> {
    let mut state = self.state.lock().await;
    let result = self.lower.restore(base.as_ref(), &version).await;
    if result
      .as_ref()
      .is_err_and(|error| error.errno == Errno::Ebusy)
    {
      return result;
    }
    state.files.clear();
    state.orphans.clear();
    state.removed = false;
    state.refs = None;
    state.staged = None;
    self.touched.store(false, Ordering::Relaxed);
    result
  }
}

impl ChunkedFs {
  pub fn new(lower: impl Txn + 'static) -> Self {
    Self::over(Arc::new(lower))
  }

  /// A `ChunkedFs` over `lower`, which the caller can keep a handle to, to
  /// look at what's stored.
  pub fn over(lower: Arc<dyn Txn>) -> Self {
    Self {
      inner: Arc::new(Inner {
        locks: lower.lock_view(),
        lower,
        state: Mutex::new(State::default()),
        touched: AtomicBool::new(false),
        resident: Arc::new(AtomicU64::new(0)),
        budget: MemoryBudget::new(u64::MAX),
      }),
    }
  }

  /// Shares a memory quota for chunks with other mounts.
  #[must_use]
  pub fn with_memory_budget(mut self, budget: MemoryBudget) -> Self {
    Arc::get_mut(&mut self.inner)
      .expect("configure a new chunked filesystem")
      .budget = budget;
    self
  }

  fn later<T, F>(&self, run: impl FnOnce(Arc<Inner>) -> F) -> Op<T>
  where
    T: Send + 'static,
    F: Future<Output = SysResult<T>> + Send + 'static,
  {
    Op::later(run(Arc::clone(&self.inner)))
  }

  /// Refuses changes to the chunk store's name, and notes any other change.
  fn change(&self, dir: NodeId, name: &str) -> SysResult<()> {
    if self.inner.reserved(dir, name) {
      return Err(SysError::denied(format!("{STORE} is reserved")));
    }
    self.inner.touch();
    Ok(())
  }
}

impl FileSystem for ChunkedFs {
  fn caps(&self) -> MountCaps {
    self.inner.lower.caps()
  }

  fn features(&self) -> MountFeatures {
    let mut features = self.inner.lower.features();
    if self.inner.locks.is_err() {
      features.locks = pocket_abi::LockScope::None;
    }
    features
  }

  fn blocking(&self) -> bool {
    self.inner.lower.blocking()
  }

  /// The lower filesystem's ids: this layer adds no nodes of its own.
  fn stable_ids(&self) -> bool {
    self.inner.lower.stable_ids()
  }

  fn root(&self) -> NodeId {
    self.inner.root()
  }

  fn lookup(&self, dir: NodeId, name: &str) -> Op<NodeId> {
    if self.inner.reserved(dir, name) {
      return Op::err(SysError::not_found(name));
    }
    self.inner.lower.lookup(dir, name)
  }

  fn parent(&self, dir: NodeId) -> Op<Option<(NodeId, String)>> {
    self.inner.lower.parent(dir)
  }

  fn getattr(&self, node: NodeId) -> Op<Metadata> {
    self.later(|inner| async move { inner.getattr(node).await })
  }

  fn kind(&self, node: NodeId) -> Op<Kind> {
    self.inner.lower.kind(node)
  }

  fn create(
    &self,
    dir: NodeId,
    name: &str,
    kind: Kind,
    mode: u32,
    exclusive: bool,
  ) -> Op<NodeId> {
    if let Err(error) = self.change(dir, name) {
      return Op::err(error);
    }
    self.inner.lower.create(dir, name, kind, mode, exclusive)
  }

  fn symlink(&self, dir: NodeId, name: &str, target: &str) -> Op<NodeId> {
    if let Err(error) = self.change(dir, name) {
      return Op::err(error);
    }
    self.inner.lower.symlink(dir, name, target)
  }

  fn readlink(&self, node: NodeId) -> Op<String> {
    self.inner.lower.readlink(node)
  }

  fn link(&self, node: NodeId, dir: NodeId, name: &str) -> Op<()> {
    if let Err(error) = self.change(dir, name) {
      return Op::err(error);
    }
    self.inner.lower.link(node, dir, name)
  }

  fn read(&self, node: NodeId, offset: u64, len: u32) -> Op<Vec<u8>> {
    self.later(|inner| async move { inner.read(node, offset, len).await })
  }

  fn write(&self, node: NodeId, offset: u64, data: Vec<u8>) -> Op<u64> {
    self.inner.touch();
    let written = length(data.len());
    self.later(|inner| async move {
      inner.write(node, Some(offset), &data).await?;
      Ok(written)
    })
  }

  fn append(&self, node: NodeId, data: Vec<u8>) -> Op<u64> {
    self.inner.touch();
    self.later(|inner| async move { inner.write(node, None, &data).await })
  }

  fn setattr(&self, node: NodeId, attr: Attr) -> Op<()> {
    self.inner.touch();
    self.later(|inner| async move { inner.setattr(node, attr).await })
  }

  fn readdir(&self, dir: NodeId, cursor: Option<String>, limit: u32) -> Op<Page> {
    let hide = dir == self.inner.root();
    self
      .inner
      .lower
      .readdir(dir, cursor, limit)
      .map(move |(mut entries, next)| {
        if hide {
          entries.retain(|entry| entry.name != STORE);
        }
        Ok((entries, next))
      })
  }

  fn rename(&self, from: (NodeId, &str), to: (NodeId, &str), mode: RenameMode) -> Op<()> {
    if let Err(error) = self.change(from.0, from.1).and(self.change(to.0, to.1)) {
      return Op::err(error);
    }
    let (from, to) = ((from.0, from.1.to_owned()), (to.0, to.1.to_owned()));
    self.later(|inner| async move {
      inner.rename((from.0, &from.1), (to.0, &to.1), mode).await
    })
  }

  fn unlink(&self, dir: NodeId, name: &str, kind: RemoveKind) -> Op<()> {
    if let Err(error) = self.change(dir, name) {
      return Op::err(error);
    }
    let name = name.to_owned();
    self.later(|inner| async move { inner.unlink(dir, &name, kind).await })
  }

  fn open(&self, node: NodeId) -> Op<()> {
    self.inner.lower.open(node)
  }

  fn lock_handle(&self, node: NodeId) -> SysResult<Box<dyn pocket_vfs::FileLock>> {
    self
      .inner
      .locks
      .as_ref()
      .map_err(Clone::clone)?
      .lock_handle(node)
  }

  fn forget(&self, node: NodeId) {
    self.inner.lower.forget(node);
  }

  fn set_clock(&self, clock: WallClock) {
    self.inner.lower.set_clock(clock);
  }

  fn control_effect(
    &self,
    node: NodeId,
    name: &str,
    value: Option<&serde_json::Value>,
  ) -> SysResult<pocket_abi::Effect> {
    self.inner.lower.control_effect(node, name, value)
  }

  fn control(
    &self,
    node: NodeId,
    name: &str,
    value: Option<serde_json::Value>,
  ) -> Op<serde_json::Value> {
    self.inner.lower.control(node, name, value)
  }

  fn sync(&self, node: NodeId) -> Op<()> {
    self.inner.lower.sync(node)
  }
}

impl Txn for ChunkedFs {
  fn recovery_provider(&self) -> (String, u32) {
    let (provider, version) = self.inner.lower.recovery_provider();
    (format!("pocket-cas.chunked/{provider}/{version}"), 1)
  }

  fn resident(&self) -> u64 {
    let own = self.inner.resident.load(Ordering::Relaxed);
    let metadata = self.inner.state.try_lock().map_or(0, |state| {
      state
        .refs
        .as_ref()
        .map_or(0, |refs| refs.counts.len() as u64 * 128)
        + state
          .orphans
          .values()
          .map(|ids| ids.len() as u64 * 88)
          .sum::<u64>()
    });
    own
      .saturating_add(metadata)
      .saturating_add(self.inner.lower.resident())
  }

  fn trim(&self) -> u64 {
    let before = self.inner.resident.load(Ordering::Relaxed);
    if let Some(mut state) = self.inner.state.try_lock() {
      state.files.retain(|_, contents| contents.dirty);
    }
    before.saturating_sub(self.inner.resident.load(Ordering::Relaxed))
      + self.inner.lower.trim()
  }

  fn base(&self) -> Option<Version> {
    self.inner.lower.base()
  }

  fn stage(&self) -> Op<Option<Staged>> {
    self.later(|inner| async move { inner.stage().await })
  }

  fn rebase(&self, staged: &Staged, onto: &Version) -> Op<Version> {
    self.inner.lower.rebase(staged, onto)
  }

  fn adopt(&self, staged: &Staged, version: &Version) -> Op<()> {
    let (staged, version) = (staged.clone(), version.clone());
    self.later(|inner| async move { inner.adopt(staged, version).await })
  }

  fn checkout(&self, version: Option<&Version>) -> Op<()> {
    let version = version.cloned();
    self.later(|inner| async move { inner.checkout(version).await })
  }

  /// Whether the lower filesystem restores: a version here is the lower
  /// filesystem's, chunks and all.
  fn restores(&self) -> bool {
    self.inner.lower.restores()
  }

  fn restore(&self, base: Option<&Version>, version: &Version) -> Op<()> {
    let (base, version) = (base.cloned(), version.clone());
    self.later(|inner| async move { inner.restore(base, version).await })
  }

  /// The lower filesystem's reads: it holds the tree, and this layer
  /// validates nothing of its own.
  fn restore_reads(&self, reads: &ReadSet) -> Op<()> {
    self.inner.lower.restore_reads(reads)
  }
}
