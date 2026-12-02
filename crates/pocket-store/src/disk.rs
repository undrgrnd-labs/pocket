mod record;
mod replies;

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs::{self, File, OpenOptions, TryLockError};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use pocket_abi::{
  Errno, RecoveryAction, RecoveryIssue, SysError, SysResult, TransactionOutcome, lock,
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::manifest::{
  Draft, FsDraft, Manifest, Manifests, Promotion, Retention, SavedReply,
  check_filesystem_draft, check_name, check_next, check_parent, delivery_key, fold,
  is_listed_name, random_id,
};
use crate::store::Collected;
use pocket_contracts::OutboxEntry;
use pocket_vfs::Op;
use pocket_vfs::{Objects, check_id, object_id};
use record::{Read, Record};

static TEMPORARY: AtomicU64 = AtomicU64::new(0);
/// Tells apart the [`DirManifests`] of one process, so each records its own
/// working trees' base in the lease.
static INSTANCES: AtomicU64 = AtomicU64::new(0);

/// Flushes `file`, at `path`, to disk. A failure is an error: the caller is
/// about to report something as saved, and it might not be.
fn sync(path: &Path, file: &File) -> SysResult<()> {
  #[cfg(any(test, feature = "testing"))]
  crate::testing::sync(path)?;
  file
    .sync_all()
    .map_err(|error| SysError::from_io(path, &error))
}

/// Makes the entries in the directory at `path` durable: a file created,
/// renamed or linked into it can vanish in a crash until this succeeds.
fn sync_dir(path: &Path) -> SysResult<()> {
  let dir = File::open(path).map_err(|error| SysError::from_io(path, &error))?;
  sync(path, &dir)
}

/// Hands `file`, at `path`, to the drive, without making the drive flush
/// its cache: [`flush_drive`] does that afterwards for every file at once.
/// On Apple's platforms [`File::sync_all`] is an `F_FULLFSYNC`, which
/// flushes the drive's whole cache and takes milliseconds, so a batch of
/// objects does a plain `fsync` for each and one flush at the end.
/// Elsewhere a plain `fsync` is already a full one, so this is [`sync`].
fn sync_lazily(path: &Path, file: &File) -> SysResult<()> {
  #[cfg(target_vendor = "apple")]
  {
    #[cfg(any(test, feature = "testing"))]
    crate::testing::sync(path)?;
    rustix::fs::fsync(file).map_err(|error| SysError::from_io(path, &error.into()))
  }
  #[cfg(not(target_vendor = "apple"))]
  sync(path, file)
}

/// Makes everything [`sync_lazily`] handed to the drive durable, with
/// `file`, at `path`, as the handle to flush through.
#[cfg_attr(
  not(target_vendor = "apple"),
  allow(
    clippy::unnecessary_wraps,
    reason = "only Apple's platforms have a flush that can fail"
  )
)]
fn flush_drive(path: &Path, file: &File) -> SysResult<()> {
  #[cfg(target_vendor = "apple")]
  {
    sync(path, file)
  }
  #[cfg(not(target_vendor = "apple"))]
  {
    let _ = (path, file);
    Ok(())
  }
}

/// `path`'s parent, or the current directory for a relative path with none.
fn parent(path: &Path) -> &Path {
  path
    .parent()
    .filter(|parent| !parent.as_os_str().is_empty())
    .unwrap_or(Path::new("."))
}

/// A file in `tmp/`, deleted when dropped. Once it's been renamed into place
/// there's nothing left to delete, so dropping it then does nothing.
struct Temporary(PathBuf);

impl Temporary {
  fn path(&self) -> &Path {
    &self.0
  }
}

impl Drop for Temporary {
  fn drop(&mut self) {
    let _ = fs::remove_file(&self.0);
  }
}

/// A path in `dir` that no other temporary file in any process has.
fn unique(dir: &Path, suffix: &str) -> PathBuf {
  dir.join(format!(
    "{}-{}.{suffix}",
    std::process::id(),
    TEMPORARY.fetch_add(1, Ordering::Relaxed)
  ))
}

/// Writes `data` to a new file in `dir` and syncs it. The file is deleted
/// if that fails, and when the result is dropped.
fn temporary(dir: &Path, data: &[u8]) -> SysResult<Temporary> {
  stage(dir, data, true)
}

/// Writes `data` to a new file in `dir`, synced if `durable`.
fn stage(dir: &Path, data: &[u8], durable: bool) -> SysResult<Temporary> {
  let path = unique(dir, "tmp");
  let mut file = OpenOptions::new()
    .write(true)
    .create_new(true)
    .open(&path)
    .map_err(|error| SysError::from_io(&path, &error))?;
  let staged = Temporary(path);
  file
    .write_all(data)
    .map_err(|error| SysError::from_io(staged.path(), &error))?;
  if durable {
    sync(staged.path(), &file)?;
  }
  Ok(staged)
}

fn check_context(context: &str) -> SysResult<()> {
  check_name("context", context)
}

/// Removes the file at `path`, which may already be gone.
fn remove(path: &Path) -> SysResult<()> {
  match fs::remove_file(path) {
    Ok(()) => Ok(()),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(()),
    Err(error) => Err(SysError::from_io(path, &error)),
  }
}

/// What a live lease keeps: see [`DirStore`'s docs](DirStore#leases).
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Roots {
  /// Objects pinned with [`Objects::pin`], such as parked engine images.
  objects: BTreeSet<String>,
  /// `(context, generation)` pairs that live working trees are based on.
  generations: BTreeSet<(String, u64)>,
  /// Tree records that live working trees staged and haven't committed,
  /// kept with the file objects they refer to, as a generation's are.
  trees: BTreeSet<String>,
}

impl Roots {
  fn extend(&mut self, other: Self) {
    self.objects.extend(other.objects);
    self.generations.extend(other.generations);
    self.trees.extend(other.trees);
  }
}

/// A roots file has no version field: one without it is version 1, which is
/// what this version writes.
impl record::Kind for Roots {
  const WHAT: &'static str = "lease";
  const UNVERSIONED: Option<u64> = Some(1);
  const VERSIONS: &'static [u64] = &[1];
}

/// What the live leases keep, as [`DirStore::leases`] reads them.
#[derive(Debug, Default)]
struct Leases {
  roots: Roots,
  /// What the leases' roots files hold that this version doesn't read:
  /// fields it doesn't know, and whole files a newer version wrote or that
  /// don't read as roots.
  unread: Vec<Value>,
  /// Whether some lease's roots file is one this version can't read in
  /// full, so `roots` may miss what it keeps.
  newer: bool,
  /// Dead leases deleted.
  reaped: u64,
}

impl Leases {
  /// Adds the roots file `data`, at `path`, of a live lease.
  fn add(&mut self, path: &Path, data: &[u8]) -> SysResult<()> {
    match record::read::<Roots>(path, data) {
      Ok(Read::Current(roots)) => {
        self.unread.extend(roots.unknown());
        self.roots.extend(roots.into_typed());
      }
      Ok(Read::Newer(newer)) => {
        self.newer = true;
        self.unread.push(newer.raw);
      }
      Err(error) => {
        let raw = serde_json::from_slice(data).map_err(|_| error)?;
        self.newer = true;
        self.unread.push(raw);
      }
    }
    Ok(())
  }

  /// Fails with `ENOSYS` if some lease keeps what this version can't tell,
  /// for `doing` something that must count everything leases keep.
  fn complete(&self, doing: &str) -> SysResult<()> {
    if self.newer {
      return Err(SysError::unsupported(format!(
        "{doing} with a live lease that a newer version wrote, whose roots this version can't read in full"
      )));
    }
    Ok(())
  }
}

/// This process's lease in a store: `leases/<id>.lock`, which it holds
/// locked for as long as the lease lives, and `leases/<id>.roots`, which
/// lists what the lease keeps. Dropping it deletes both.
#[derive(Debug)]
struct Lease {
  id: String,
  leases: PathBuf,
  tmp: PathBuf,
  /// Held locked, which is what tells a collector the owner is alive.
  _lock: File,
  /// Pinned objects, with how many pins each has.
  pins: BTreeMap<String, usize>,
  /// The base generation of each [`DirManifests`] instance's working trees.
  bases: BTreeMap<u64, (String, u64)>,
  /// Each [`DirManifests`] instance's working trees' latest staged and
  /// uncommitted version, by mount path, where it's an object id.
  staged: BTreeMap<u64, BTreeMap<String, String>>,
  /// Whether the roots file lags behind the roots, because writing it
  /// failed. The next change writes it again.
  stale: bool,
}

impl Lease {
  /// Takes a new lease in the store at `root`. The lock file is locked
  /// before it's renamed into `leases/`, so no collector ever sees it
  /// unlocked and takes it for a dead one.
  fn take(root: &Path) -> SysResult<Self> {
    let since = SystemTime::now()
      .duration_since(UNIX_EPOCH)
      .unwrap_or_default()
      .as_nanos();
    let id = format!(
      "{}-{since}-{}",
      std::process::id(),
      TEMPORARY.fetch_add(1, Ordering::Relaxed)
    );
    let tmp = root.join("tmp");
    let leases = root.join("leases");
    let staging = Temporary(tmp.join(format!("{id}.lock")));
    let lock = OpenOptions::new()
      .write(true)
      .create_new(true)
      .open(staging.path())
      .map_err(|error| SysError::from_io(staging.path(), &error))?;
    lock
      .try_lock()
      .map_err(|error| SysError::io(format!("{}: {error}", staging.path().display())))?;
    let path = leases.join(format!("{id}.lock"));
    fs::rename(staging.path(), &path)
      .map_err(|error| SysError::from_io(&path, &error))?;
    Ok(Self {
      id,
      leases,
      tmp,
      _lock: lock,
      pins: BTreeMap::new(),
      bases: BTreeMap::new(),
      staged: BTreeMap::new(),
      stale: false,
    })
  }

  fn roots_path(&self) -> PathBuf {
    self.leases.join(format!("{}.roots", self.id))
  }

  fn roots(&self) -> Roots {
    Roots {
      objects: self.pins.keys().cloned().collect(),
      generations: self.bases.values().cloned().collect(),
      trees: self
        .staged
        .values()
        .flat_map(|mounts| mounts.values().cloned())
        .collect(),
    }
  }

  /// Writes the roots file, through a rename so a reader sees the old list
  /// or the new one and never half of either. It isn't synced: a lease
  /// means nothing once its process is gone, crash or not.
  fn save(&mut self) -> SysResult<()> {
    self.stale = true;
    let data = Record::new(self.roots()).encode();
    let staged = stage(&self.tmp, &data, false)?;
    let path = self.roots_path();
    fs::rename(staged.path(), &path).map_err(|error| SysError::from_io(&path, &error))?;
    self.stale = false;
    Ok(())
  }
}

impl Drop for Lease {
  fn drop(&mut self) {
    let _ = fs::remove_file(self.roots_path());
    let _ = fs::remove_file(self.leases.join(format!("{}.lock", self.id)));
  }
}

/// A directory of content-addressed objects and per-context manifest logs.
///
/// # Garbage collection
///
/// Nothing deletes objects as a side effect: a commit only adds them. Call
/// [`collect`](Self::collect) to delete the ones nothing can reach any more.
/// There are three kinds of root:
///
/// - **Generations.** Every generation still in some context's log, forks
///   included. Each one's mount versions keep their tree records and the
///   file objects those refer to, and its [`images`](Manifest::images) keep
///   their engine images. An image stored as pages
///   ([`PageTable`](pocket_vfs::PageTable)) keeps its pages too, wherever
///   it's a root: in a generation, a draft or a lease. A log keeps every generation until it's pruned
///   ([`DirManifests::prune`]) or deleted ([`DirManifests::delete`]), and
///   pruning keeps the generations that handles name
///   ([`DirManifests::keep`]): those are the durable roots.
/// - **Drafts.** Each context's draft slot, `contexts/<ctx>/draft`
///   ([`Manifests::save_draft`]). A draft's mount versions keep their tree
///   records and file objects, its images keep their engine images, and
///   pruning keeps its base generation. The draft stops being a root when a
///   swap-in consumes it or the next generation supersedes it.
/// - **Leases.** What live processes are using that no generation may name:
///   see [below](#leases).
///
/// Mount versions that aren't objects in this store are skipped: a git
/// mount's versions are commits in its own repository, and a scratch mount's
/// are counters. A mount version or image that is an object here but doesn't
/// read as a tree record or page table stops the collection before it
/// deletes anything, because its roots can't be enumerated, as does a
/// manifest, draft or lease file that isn't JSON at all.
///
/// A record this version can't read in full doesn't stop it, so one
/// context in a mixed-version fleet doesn't stop collection for every
/// other: a manifest, draft, filesystem draft or lease in a format past
/// what this version reads, the fields of one it doesn't know, or JSON that
/// doesn't read as the record it should be. The collection keeps every
/// object such a part names by id, as a value or a key, with as much of what
/// those reach as it can find, and reports the context in
/// [`Collected::newer`].
///
/// # Versions
///
/// Every record kept as JSON (generations, the draft slot, the filesystem
/// draft and lease roots) has a version: its `format`, the slot's
/// `storageFormat`, or, for lease roots, none, which is version 1. A newer
/// version raises it for a change older ones must not ignore. Fields it adds
/// without raising it are ones an older version may ignore, so this one
/// reads such a record, and keeps those fields, as they were, whenever it
/// copies or rewrites it: a fork, a promotion, a prune, a cancelled draft
/// and a reply saved into one. A record in a format past what this version
/// reads fails to read with `EIO`, and whatever would copy, rewrite or
/// remove it fails with `ENOSYS` and leaves it as it was.
///
/// # Leases
///
/// A process using a store takes a lease in it the first time it has
/// something to keep: a `leases/<id>.lock` file it holds locked, and a
/// `leases/<id>.roots` file listing what it keeps. Clones of a `DirStore`
/// share one lease, which ends when the last of them is dropped, or when the
/// process dies and the lock with it. A lease keeps:
///
/// - **Pinned objects** ([`Objects::pin`]). The scheduler parks idle tasks'
///   engines in its `park_store` and remembers the image's id only in
///   memory. It pins the image there while the task is parked, so the task
///   can be resumed however long it waits. The pin is in this lease only if
///   `park_store` is this store, as it is for the private scheduler of a
///   durable machine; a scheduler shared between machines uses whatever
///   store it was configured with.
///   A pinned page table keeps its pages.
/// - **Working-tree bases** ([`Manifests::based_on`]). A working tree reuses
///   the object ids of the files it checked out without writing them again,
///   so the generation it's based on must outlive it. Each [`DirManifests`]
///   records the generation its sandbox's working trees are based on, and a
///   prune keeps it, as does a collection.
/// - **Staged versions** ([`Manifests::staged`]). A working tree also
///   remembers the ids of the files it saved for a staged version, and when
///   a commit fails and it stages again, however much later, it reuses them
///   without writing them again. Each [`DirManifests`] records its working
///   trees' latest staged version of each mount until a commit, checkout or
///   rollback lets go of it, and a collection keeps that tree record and the
///   file objects it refers to, as it does a generation's.
///
/// A collection reads every lease. One whose lock it can take belongs to a
/// process that has died, so it deletes both files and ignores what they
/// listed.
///
/// # The grace period
///
/// Collection runs online, while other processes commit, so it never deletes
/// an object modified less than [`GRACE`](DirStore::GRACE) ago. The only live objects no root
/// covers are those of **commits in flight**, for the moments before a
/// lease or a manifest names them: a commit writes a mount's objects and its
/// tree record before the lease records the staged version, the scheduler's
/// checkpoint writes its engine image just before committing the manifest
/// that names it, and a parked image is written moments before it's pinned.
/// A commit that takes longer than the grace period to stage its mounts can
/// find objects it wrote early deleted. Writing an object that already
/// exists refreshes its modification time, under a lock the collector also
/// takes, so a commit that reuses an old unreachable object by writing it is
/// safe.
///
/// [`GRACE`](Self::GRACE) is a quarter of an hour: a commit links its
/// manifest within seconds of writing its objects, so that leaves two orders
/// of magnitude to spare for a slow disk or a large tree.
///
/// # Durability
///
/// Every write is synced before it's reported done: an object or manifest
/// file before it's renamed or linked into place, and the directory it lands
/// in after. A sync that fails is an `EIO`, not something to shrug off,
/// because the caller is about to rely on the write surviving a crash.
/// Leases are the exception: they describe live processes, which a crash
/// ends anyway.
///
/// A manifest link whose directory sync fails has still happened: the
/// generation is visible, but may not survive a crash. The commit reports
/// `EIO` all the same, so treat that as an outcome nobody knows yet, not as
/// a commit that didn't happen.
#[derive(Debug, Clone)]
pub struct DirStore {
  root: PathBuf,
  /// Directories this process has created or found, and whose entries it
  /// has synced, so each is synced once rather than on every write. One
  /// whose sync failed isn't here, so the next write tries again.
  durable: Arc<Mutex<BTreeSet<PathBuf>>>,
  /// This process's lease, shared by every clone, taken the first time
  /// there's something to keep.
  lease: Arc<Mutex<Option<Lease>>>,
  /// Objects this process knows are durable: it wrote them, or found them
  /// and synced their directory. [`Objects::has`] vouches only for these,
  /// so finding the same pages of memory over and over costs no sync. It's
  /// bounded by [`SYNCED`]: past that it starts again, which only costs a
  /// directory sync per object put again.
  synced: Arc<Mutex<HashSet<String>>>,
}

/// How many object ids [`DirStore`] remembers as durable.
const SYNCED: usize = 1 << 16;

impl DirStore {
  /// The default grace period for [`collect`](Self::collect): 15 minutes.
  /// It only needs to cover commits in flight; see
  /// [the type's docs](Self#the-grace-period).
  pub const GRACE: Duration = Duration::from_mins(15);

  /// Opens the store in directory `root`, creating it and what's inside it
  /// if they're missing, so a store that already has objects and contexts
  /// opens as it was.
  pub fn open(root: impl Into<PathBuf>) -> SysResult<Self> {
    let root = root.into();
    let above = parent(&root);
    fs::create_dir_all(above).map_err(|error| SysError::from_io(above, &error))?;
    let store = Self {
      root,
      durable: Arc::default(),
      lease: Arc::default(),
      synced: Arc::default(),
    };
    for dir in ["objects", "contexts", "tmp", "blocks", "leases"] {
      store.create_dir(&store.root.join(dir))?;
    }
    let lock = store.root.join("collect.lock");
    OpenOptions::new()
      .write(true)
      .create(true)
      .truncate(false)
      .open(&lock)
      .map_err(|error| SysError::from_io(&lock, &error))?;
    Ok(store)
  }

  /// Creates the directory at `path`, and any missing parents up to and
  /// including the store's root, and syncs each one's entry into its parent.
  /// A directory that's already there is synced too, the first time this
  /// process sees it: another process, or an earlier attempt whose sync
  /// failed, may have created it without making it durable.
  fn create_dir(&self, path: &Path) -> SysResult<()> {
    let known = |path: &Path| lock(&self.durable).contains(path);
    if known(path) {
      return Ok(());
    }
    let above = parent(path);
    if path != self.root && path.starts_with(&self.root) {
      self.create_dir(above)?;
    }
    match fs::create_dir(path) {
      Ok(()) => {}
      Err(error) if error.kind() == ErrorKind::AlreadyExists && path.is_dir() => {}
      Err(error) => return Err(SysError::from_io(path, &error)),
    }
    sync_dir(path)?;
    sync_dir(above)?;
    lock(&self.durable).insert(path.to_owned());
    Ok(())
  }

  /// Forgets the directories under `path`, which was deleted, here or by
  /// another store, so they're created again if they're needed.
  fn forget_dirs(&self, path: &Path) {
    lock(&self.durable).retain(|dir| !dir.starts_with(path));
  }

  fn lease(&self) -> MutexGuard<'_, Option<Lease>> {
    lock(&self.lease)
  }

  /// Applies `change` to this process's lease, taking one if there's none
  /// yet, and writes its roots file if `change` says the roots changed or
  /// an earlier write failed.
  fn with_lease(&self, change: impl FnOnce(&mut Lease) -> bool) -> SysResult<()> {
    let mut slot = self.lease();
    let lease = match &mut *slot {
      Some(lease) => lease,
      None => slot.insert(Lease::take(&self.root)?),
    };
    if change(lease) || lease.stale {
      lease.save()
    } else {
      Ok(())
    }
  }

  /// Records `base` as the generation the working trees of the
  /// [`DirManifests`] instance `instance` are based on, or forgets it.
  fn set_base(&self, instance: u64, base: Option<(String, u64)>) -> SysResult<()> {
    if let Some(base) = base {
      return self
        .with_lease(|lease| lease.bases.insert(instance, base.clone()) != Some(base));
    }
    if self.lease().is_none() {
      return Ok(());
    }
    self.with_lease(|lease| lease.bases.remove(&instance).is_some())
  }

  /// Records each mount's latest staged version, in `versions`, for the
  /// working trees of the [`DirManifests`] instance `instance`, replacing
  /// what that mount staged before. Versions that aren't object ids, such as
  /// a scratch mount's counters, aren't kept here, so they're left out.
  fn set_staged(&self, instance: u64, versions: Vec<(String, String)>) -> SysResult<()> {
    let versions: Vec<_> = versions
      .into_iter()
      .filter(|(_, id)| check_id(id).is_ok())
      .collect();
    if versions.is_empty() {
      return Ok(());
    }
    self.with_lease(|lease| {
      let mounts = lease.staged.entry(instance).or_default();
      let mut changed = false;
      for (path, id) in versions {
        changed |= mounts.insert(path, id.clone()) != Some(id);
      }
      changed
    })
  }

  /// Forgets everything the working trees of `instance` staged.
  fn clear_staged(&self, instance: u64) -> SysResult<()> {
    if self.lease().is_none() {
      return Ok(());
    }
    self.with_lease(|lease| lease.staged.remove(&instance).is_some())
  }

  /// The roots of every live lease, this process's among them, and how many
  /// dead ones it deleted. A lease whose lock it can take belongs to a
  /// process that has died.
  fn leases(&self) -> SysResult<Leases> {
    let mut leases = Leases::default();
    let own = self.lease().as_ref().map(|lease| {
      leases.roots.extend(lease.roots());
      lease.id.clone()
    });
    for entry in read_dir(&self.root.join("leases"))? {
      let name = entry.file_name();
      let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".lock")) else {
        continue;
      };
      if own.as_deref() == Some(id) {
        continue;
      }
      let path = entry.path();
      let listed = self.root.join("leases").join(format!("{id}.roots"));
      let lock = match File::open(&path) {
        Ok(lock) => lock,
        Err(error) if error.kind() == ErrorKind::NotFound => continue,
        Err(error) => return Err(SysError::from_io(&path, &error)),
      };
      match lock.try_lock() {
        Ok(()) => {
          remove(&listed)?;
          remove(&path)?;
          leases.reaped += 1;
        }
        Err(TryLockError::WouldBlock) => {
          if let Some(data) = read_if_there(&listed)? {
            leases.add(&listed, &data)?;
          }
        }
        Err(TryLockError::Error(error)) => return Err(SysError::from_io(&path, &error)),
      }
    }
    Ok(leases)
  }

  fn lock(&self) -> SysResult<File> {
    let path = self.root.join("collect.lock");
    File::open(&path).map_err(|error| SysError::from_io(&path, &error))
  }

  /// Deletes the objects no generation of any context and no live lease can
  /// reach, and temporary files a crash left behind, unless they were
  /// modified less than [`GRACE`](Self::GRACE) ago. It also deletes the
  /// leases of processes that have died. See
  /// [the type's docs](Self#garbage-collection) for what is a root and what
  /// the grace period protects. Marker files in `delivered/` and `blocks/`
  /// are left alone: they're tiny, and deleting one would redeliver an
  /// effect or hand out a node id block twice.
  pub fn collect(&self) -> SysResult<Collected> {
    self.collect_with_grace(Self::GRACE)
  }

  /// [`collect`](Self::collect) with a grace period of `grace` instead of
  /// [`GRACE`](Self::GRACE), for tests that don't want to wait. A grace
  /// period shorter than the time a commit in flight takes can delete the
  /// objects that commit has written and not yet linked, and
  /// `Duration::ZERO` always can, so don't use this on a store in use.
  pub fn collect_with_grace(&self, grace: Duration) -> SysResult<Collected> {
    // The cutoff comes from before the roots are read, so a commit that
    // links its manifest after they're read is safe if it began writing less
    // than `grace` before that.
    let cutoff = SystemTime::now()
      .checked_sub(grace)
      .unwrap_or(SystemTime::UNIX_EPOCH);
    // The leases are read before the logs and the draft slots, and again
    // after them, and what either read names is a root. Each move of a root
    // records it in its new place before it leaves the old one, so a root
    // that moves once during the scan is found in one place or the other:
    //
    // - A working tree records its base in its lease before it moves on from
    //   it, and a prune keeps that generation, so a base the first read
    //   misses is a generation still linked when the logs are read.
    // - A commit links its generation, and records it as the base, before
    //   the lease lets go of what it staged, so staged trees the first read
    //   finds are kept whether or not their generation is in the log yet.
    // - A swap-out saves its draft before its working trees let go of what
    //   they staged, and the slots are read after the first read.
    // - A swap-in, and a sandbox recovering a filesystem draft, record the
    //   draft's trees in the lease before the slot is emptied or the commit
    //   that clears the filesystem draft links. A draft that's gone when its
    //   slot is read is in the lease by then, and the second read finds it,
    //   or the generation that superseded it, as the base.
    //
    // A root that moves twice during the scan can still be missed: a draft
    // swapped in before its slot is read, then swapped out again or
    // committed after its log is read, by a sandbox dropped before the
    // second read. That takes a whole swap-in and step within one
    // collection's scan.
    let leased = self.leases()?;
    let reaped = leased.reaped;
    #[cfg(any(test, feature = "testing"))]
    crate::testing::after_leases();
    let Reached {
      objects: reachable,
      reaped: reaped_later,
      newer,
    } = self.reachable(leased)?;
    let mut collected = Collected {
      leases: reaped + reaped_later,
      newer,
      ..Collected::default()
    };
    let lock = self.lock()?;
    let objects = self.root.join("objects");
    for fanout in read_dir(&objects)? {
      let Some(prefix) = fanout.file_name().to_str().map(str::to_owned) else {
        continue;
      };
      if prefix.len() != 2 || !fanout.path().is_dir() {
        continue;
      }
      for entry in read_dir(&fanout.path())? {
        let Some(id) = entry
          .file_name()
          .to_str()
          .map(|rest| format!("{prefix}{rest}"))
          .filter(|id| check_id(id).is_ok())
        else {
          continue;
        };
        if reachable.contains(&id) {
          collected.kept += 1;
          continue;
        }
        // Under the lock, an object is either refreshed by a write that
        // reuses it before this looks at its age, or rewritten after it's
        // gone.
        let path = entry.path();
        lock
          .lock()
          .map_err(|error| SysError::from_io(&path, &error))?;
        let freed = remove_if_older(&path, cutoff);
        let _ = lock.unlock();
        match freed? {
          Some(bytes) => {
            collected.removed += 1;
            collected.freed += bytes;
          }
          None => collected.kept += 1,
        }
      }
    }
    for entry in read_dir(&self.root.join("tmp"))? {
      let path = entry.path();
      // A context being deleted moves here first, as a directory.
      let freed = if path.is_dir() {
        remove_dir_if_older(&path, cutoff)?
      } else {
        remove_if_older(&path, cutoff)?
      };
      if let Some(bytes) = freed {
        collected.temporaries += 1;
        collected.freed += bytes;
      }
    }
    Ok(collected)
  }

  /// Every object id some generation of some context refers to, counting
  /// the generations and staged trees `leased` names, and those the leases
  /// name once the logs and slots are read, as well as every generation in a
  /// log, how many dead leases the second read of the leases deleted, and
  /// the contexts with records from a newer version ([`Collected::newer`]).
  fn reachable(&self, mut leased: Leases) -> SysResult<Reached> {
    let mut reachable = crate::reach::Reachable::default();
    let mut newer = BTreeSet::new();
    for entry in read_dir(&self.root.join("contexts"))? {
      let Some(context) = entry.file_name().to_str().map(str::to_owned) else {
        continue;
      };
      if !is_listed_name(&context) || !entry.path().is_dir() {
        continue;
      }
      let manifests = self.log(&context);
      for generation in manifests.list()? {
        let path = manifests.generation_path(generation);
        if let Some(data) = read_if_there(&path)?
          && self.mark_generation(&mut reachable, &context, generation, &path, &data)?
        {
          newer.insert(context.clone());
        }
      }
      {
        let _slot = manifests.lock_slot()?;
        let path = manifests.draft_path();
        if let Some(data) = read_if_there(&path)? {
          let read = replies::read_slot(&path, &data).map(|read| match read {
            Read::Current(slot) => Read::Current(slot.draft),
            Read::Newer(newer) => Read::Newer(newer),
          });
          if self.mark_record(&mut reachable, &data, read, |reachable, draft| {
            reachable.draft(self, &context, draft)
          })? {
            newer.insert(context.clone());
          }
        }
      }
      let path = manifests.filesystem_draft_path();
      if let Some(data) = read_if_there(&path)? {
        let read = record::read::<FsDraft>(&path, &data);
        if self.mark_record(&mut reachable, &data, read, |reachable, draft| {
          for mount in &draft.mounts {
            if let Some(version) = &mount.version {
              reachable.tree(self, &version.0, || {
                format!("context {context}'s filesystem draft mounts {}", mount.path)
              })?;
            }
          }
          Ok(())
        })? {
          newer.insert(context.clone());
        }
      }
    }
    // What moved from a slot into a lease since the leases were first read.
    let moved = self.leases()?;
    let reaped = moved.reaped;
    leased.roots.extend(moved.roots);
    leased.unread.extend(moved.unread);
    // What a newer process's lease keeps that this version can't read.
    reachable.named(self, &leased.unread)?;
    let leased = leased.roots;
    // A pinned object may be an engine image, which keeps its pages.
    for id in &leased.objects {
      reachable.image(self, id, || "pinned by a live process".to_owned())?;
    }
    // Every generation a lease names is normally still in its log, since a
    // prune keeps it, and so was marked above. One that isn't, because a
    // prune in another process raced the lease, has nothing left to mark.
    for id in &leased.trees {
      reachable.tree(self, id, || "staged by a live working tree".to_owned())?;
    }
    for (context, generation) in &leased.generations {
      if !is_listed_name(context)
        || reachable
          .generations
          .contains(&(context.clone(), *generation))
      {
        continue;
      }
      let path = self
        .root
        .join("contexts")
        .join(context)
        .join("generations")
        .join(format!("{generation:020}.json"));
      if let Some(data) = read_if_there(&path)?
        && self.mark_generation(&mut reachable, context, *generation, &path, &data)?
      {
        newer.insert(context.clone());
      }
    }
    Ok(Reached {
      objects: reachable.objects,
      reaped,
      newer: newer.into_iter().collect(),
    })
  }

  /// Marks what `generation` of `context`'s log, read from `path` as
  /// `data`, refers to, as [`mark_record`](Self::mark_record) does.
  fn mark_generation(
    &self,
    reachable: &mut crate::reach::Reachable,
    context: &str,
    generation: u64,
    path: &Path,
    data: &[u8],
  ) -> SysResult<bool> {
    reachable
      .generations
      .insert((context.to_owned(), generation));
    let read = record::read::<Manifest>(path, data);
    self.mark_record(reachable, data, read, |reachable, manifest| {
      reachable.mark(self, context, manifest)
    })
  }

  /// Marks what the record `read` from `data` refers to: with
  /// `mark` for what this version reads of it, and, for what it doesn't,
  /// every object that names by id
  /// ([`Reachable::named`](crate::reach::Reachable::named)). That's the
  /// fields it doesn't know of a record it reads, and the whole of one a
  /// newer version wrote, or one that's JSON but doesn't read as this
  /// version's record, so neither stops the collection for every other
  /// context. Returns whether there was any such part. A file that isn't
  /// JSON at all names nothing that can be found, so it fails, as its roots
  /// can't be enumerated.
  fn mark_record<T: record::Kind>(
    &self,
    reachable: &mut crate::reach::Reachable,
    data: &[u8],
    read: SysResult<Read<Record<T>>>,
    mark: impl FnOnce(&mut crate::reach::Reachable, &T) -> SysResult<()>,
  ) -> SysResult<bool> {
    let unread = match read {
      Ok(Read::Current(record)) => {
        mark(reachable, record.typed())?;
        record.unknown()
      }
      Ok(Read::Newer(newer)) => vec![newer.raw],
      Err(error) => vec![serde_json::from_slice(data).map_err(|_| error)?],
    };
    if unread.is_empty() {
      return Ok(false);
    }
    reachable.named(self, &unread)?;
    Ok(true)
  }

  /// The directory the store lives in.
  pub fn root(&self) -> &Path {
    &self.root
  }

  /// The manifest log of `context`, created empty if it's new. A context's
  /// name is made of lowercase ASCII letters, digits, `-`, `_` and `.`, and
  /// isn't `.` or `..`; anything else fails with `EINVAL`. Lowercase only, so
  /// two names can't share one directory on a case-insensitive filesystem.
  /// Each call gives a handle of its own, which records its own
  /// working-tree base and staged versions for [`collect`](Self::collect).
  ///
  /// A context deleted since this store last created it, by another
  /// `DirStore` on the same directory, in this process or another, is
  /// created again.
  pub fn manifests(&self, context: &str) -> SysResult<DirManifests> {
    check_context(context)?;
    let manifests = self.log(context);
    match self.create_log(&manifests) {
      // The directories this store remembers creating are gone: someone
      // else deleted the context. Forget them, and create them again.
      Err(error) if error.errno == Errno::Enoent => {
        self.forget_dirs(&manifests.dir);
        self.create_log(&manifests)?;
      }
      result => result?,
    }
    Ok(manifests)
  }

  /// Creates what the log `manifests` keeps in its directory, if it's
  /// missing.
  fn create_log(&self, manifests: &DirManifests) -> SysResult<()> {
    self.create_dir(&manifests.generations_dir())?;
    self.create_dir(&manifests.dir.join("delivered"))?;
    manifests.create_incarnation()
  }

  /// The log of `context`, a valid name, without creating anything.
  fn log(&self, context: &str) -> DirManifests {
    DirManifests {
      store: self.clone(),
      context: context.to_owned(),
      dir: self.root.join("contexts").join(context),
      instance: INSTANCES.fetch_add(1, Ordering::Relaxed),
    }
  }

  pub(crate) fn object(&self, id: &str) -> PathBuf {
    self.root.join("objects").join(&id[..2]).join(&id[2..])
  }

  fn get_object(&self, id: &str) -> SysResult<Vec<u8>> {
    check_id(id)?;
    let path = self.object(id);
    let data = fs::read(&path).map_err(|error| SysError::from_io(&path, &error))?;
    if object_id(&data) != id {
      return Err(SysError::io(format!(
        "{}: contents don't match the object id",
        path.display()
      )));
    }
    Ok(data)
  }

  fn reserve_block(&self) -> SysResult<u64> {
    let dir = self.root.join("blocks");
    let mut reserved = BTreeSet::new();
    for entry in fs::read_dir(&dir).map_err(|error| SysError::from_io(&dir, &error))? {
      let entry = entry.map_err(|error| SysError::from_io(&dir, &error))?;
      if let Some(block) = entry
        .file_name()
        .to_str()
        .and_then(|name| name.parse::<u64>().ok())
      {
        reserved.insert(block);
      }
    }
    let mut candidate = 0;
    for block in reserved {
      if block != candidate {
        break;
      }
      candidate = candidate
        .checked_add(1)
        .ok_or_else(|| SysError::new(Errno::Edquot, "node ID blocks are exhausted"))?;
    }
    loop {
      let path = dir.join(format!("{candidate:020}"));
      match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(_) => {
          sync_dir(&dir)?;
          return Ok(candidate);
        }
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {
          candidate = candidate.checked_add(1).ok_or_else(|| {
            SysError::new(Errno::Edquot, "node ID blocks are exhausted")
          })?;
        }
        Err(error) => return Err(SysError::from_io(&path, &error)),
      }
    }
  }

  fn reserve_imported_blocks(&self, blocks: BTreeSet<u64>) -> SysResult<()> {
    let dir = self.root.join("blocks");
    for block in blocks {
      let path = dir.join(format!("{block:020}"));
      match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::AlreadyExists => {}
        Err(error) => return Err(SysError::from_io(&path, &error)),
      }
    }
    sync_dir(&dir)
  }

  fn put_object(&self, data: &[u8]) -> SysResult<String> {
    let id = object_id(data);
    let path = self.object(&id);
    let parent = parent(&path);
    if !(path.exists() && self.refresh(&path)?) {
      self.create_dir(parent)?;
      let staged = temporary(&self.root.join("tmp"), data)?;
      fs::rename(staged.path(), &path)
        .map_err(|error| SysError::from_io(&path, &error))?;
    }
    // Synced even when the object was already here: whoever installed it may
    // not have synced it yet, and a manifest that refers to it mustn't
    // outlive it in a crash.
    sync_dir(parent)?;
    self.synced(&id);
    Ok(id)
  }

  /// Stores every one of `data`, as [`put_object`] does each, but makes
  /// them durable together: each new object is written to `tmp/` and
  /// handed to the drive, the drive flushed once, every object renamed into
  /// place, each directory they landed in handed to the drive, and the
  /// drive flushed once more. An object already here is refreshed, and its
  /// directory synced with the rest unless this process already knows it's
  /// durable.
  ///
  /// It saves nothing over `put_object` but on Apple's platforms, where
  /// each full sync costs milliseconds: see [`sync_lazily`].
  ///
  /// [`put_object`]: Self::put_object
  fn put_objects(&self, data: &[Vec<u8>]) -> SysResult<Vec<String>> {
    let tmp = self.root.join("tmp");
    let mut ids = Vec::with_capacity(data.len());
    let mut staged = Vec::new();
    let mut dirs = BTreeSet::new();
    for data in data {
      let id = object_id(data);
      let path = self.object(&id);
      let dir = parent(&path).to_owned();
      let known = lock(&self.synced).contains(&id);
      if !(path.exists() && self.refresh(&path)?) {
        self.create_dir(&dir)?;
        let temporary = Temporary(unique(&tmp, "tmp"));
        let mut file = OpenOptions::new()
          .write(true)
          .create_new(true)
          .open(temporary.path())
          .map_err(|error| SysError::from_io(temporary.path(), &error))?;
        file
          .write_all(data)
          .map_err(|error| SysError::from_io(temporary.path(), &error))?;
        sync_lazily(temporary.path(), &file)?;
        staged.push((temporary, file, path));
        dirs.insert(dir);
      } else if !known {
        dirs.insert(dir);
      }
      ids.push(id);
    }
    // The objects' contents are durable before any of them has a name.
    if let Some((temporary, file, _)) = staged.last() {
      flush_drive(temporary.path(), file)?;
    }
    for (temporary, _, path) in &staged {
      fs::rename(temporary.path(), path)
        .map_err(|error| SysError::from_io(path, &error))?;
    }
    let mut last = None;
    for dir in &dirs {
      let handle = File::open(dir).map_err(|error| SysError::from_io(dir, &error))?;
      sync_lazily(dir, &handle)?;
      last = Some((dir, handle));
    }
    if let Some((dir, handle)) = last {
      flush_drive(dir, &handle)?;
    }
    for id in &ids {
      self.synced(id);
    }
    Ok(ids)
  }

  /// Whether object `id` is here and this process knows it's durable,
  /// because it wrote it or synced its directory since. One that's here is
  /// refreshed, as [`put_object`] would an object that's already here, so
  /// a collection keeps it. One that's here but not known to be durable
  /// comes back `false`: putting it again costs a directory sync and no
  /// write, and does that sync in a batch with the rest.
  ///
  /// [`put_object`]: Self::put_object
  fn has_object(&self, id: &str) -> SysResult<bool> {
    check_id(id)?;
    let known = lock(&self.synced).contains(id);
    if !known {
      return Ok(false);
    }
    self.refresh(&self.object(id))
  }

  /// Remembers that object `id` is durable.
  fn synced(&self, id: &str) {
    let mut synced = lock(&self.synced);
    if synced.len() >= SYNCED {
      synced.clear();
    }
    synced.insert(id.to_owned());
  }

  /// The first `len` bytes of object `id`, or fewer if it's shorter, or
  /// `None` if it isn't here. Unlike [`get_object`](Self::get_object) it
  /// doesn't check the contents against the id.
  fn object_prefix(&self, id: &str, len: usize) -> SysResult<Option<Vec<u8>>> {
    use std::io::Read;
    check_id(id)?;
    let path = self.object(id);
    let file = match File::open(&path) {
      Ok(file) => file,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
      Err(error) => return Err(SysError::from_io(&path, &error)),
    };
    let mut prefix = Vec::with_capacity(len);
    file
      .take(len as u64)
      .read_to_end(&mut prefix)
      .map_err(|error| SysError::from_io(&path, &error))?;
    Ok(Some(prefix))
  }

  /// Marks an existing object as just written, so a collection running now
  /// keeps it for another grace period. False if it's gone.
  fn refresh(&self, path: &Path) -> SysResult<bool> {
    let lock = self.lock()?;
    lock
      .lock_shared()
      .map_err(|error| SysError::from_io(path, &error))?;
    let refreshed = match OpenOptions::new().write(true).open(path) {
      Ok(file) => file
        .set_modified(SystemTime::now())
        .map(|()| true)
        .map_err(|error| SysError::from_io(path, &error)),
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(false),
      Err(error) => Err(SysError::from_io(path, &error)),
    };
    let _ = lock.unlock();
    refreshed
  }
}

impl crate::reach::Stored for DirStore {
  fn object(&self, id: &str) -> SysResult<Option<Vec<u8>>> {
    match self.get_object(id) {
      Ok(record) => Ok(Some(record)),
      Err(error) if error.errno == Errno::Enoent => Ok(None),
      Err(error) => Err(error),
    }
  }

  fn prefix(&self, id: &str, len: usize) -> SysResult<Option<Vec<u8>>> {
    self.object_prefix(id, len)
  }
}

/// What [`DirStore::reachable`] found.
struct Reached {
  objects: BTreeSet<String>,
  reaped: u64,
  newer: Vec<String>,
}

/// The contents of the file at `path`, or `None` if there's none.
fn read_if_there(path: &Path) -> SysResult<Option<Vec<u8>>> {
  match fs::read(path) {
    Ok(data) => Ok(Some(data)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(SysError::from_io(path, &error)),
  }
}

fn read_dir(dir: &Path) -> SysResult<Vec<fs::DirEntry>> {
  fs::read_dir(dir)
    .and_then(Iterator::collect)
    .map_err(|error| SysError::from_io(dir, &error))
}

/// Deletes the file at `path` if it was last modified before `cutoff`,
/// returning its size.
fn remove_if_older(path: &Path, cutoff: SystemTime) -> SysResult<Option<u64>> {
  let metadata = match fs::symlink_metadata(path) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(SysError::from_io(path, &error)),
  };
  if !metadata.is_file()
    || metadata
      .modified()
      .map_or(true, |modified| modified >= cutoff)
  {
    return Ok(None);
  }
  match fs::remove_file(path) {
    Ok(()) => Ok(Some(metadata.len())),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(SysError::from_io(path, &error)),
  }
}

/// Deletes the directory at `path` and everything in it if the directory
/// was last modified before `cutoff`, returning the bytes its files held.
fn remove_dir_if_older(path: &Path, cutoff: SystemTime) -> SysResult<Option<u64>> {
  let metadata = match fs::symlink_metadata(path) {
    Ok(metadata) => metadata,
    Err(error) if error.kind() == ErrorKind::NotFound => return Ok(None),
    Err(error) => return Err(SysError::from_io(path, &error)),
  };
  if !metadata.is_dir()
    || metadata
      .modified()
      .map_or(true, |modified| modified >= cutoff)
  {
    return Ok(None);
  }
  let bytes = size(path);
  match fs::remove_dir_all(path) {
    Ok(()) => Ok(Some(bytes)),
    Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
    Err(error) => Err(SysError::from_io(path, &error)),
  }
}

/// The bytes the files under `path` hold, as far as they can be read.
fn size(path: &Path) -> u64 {
  fs::read_dir(path)
    .into_iter()
    .flatten()
    .flatten()
    .map(|entry| match entry.file_type() {
      Ok(kind) if kind.is_dir() => size(&entry.path()),
      Ok(_) => entry.metadata().map_or(0, |metadata| metadata.len()),
      Err(_) => 0,
    })
    .sum()
}

impl Objects for DirStore {
  fn get(&self, id: &str) -> Op<Vec<u8>> {
    self.get_object(id).into()
  }

  fn put(&self, data: Vec<u8>) -> Op<String> {
    self.put_object(&data).into()
  }

  fn reserve(&self) -> Op<u64> {
    self.reserve_block().into()
  }

  fn reserve_imported(&self, blocks: BTreeSet<u64>) -> Op<()> {
    self.reserve_imported_blocks(blocks).into()
  }

  fn put_all(&self, data: Vec<Vec<u8>>) -> Op<Vec<String>> {
    self.put_objects(&data).into()
  }

  fn has(&self, id: &str) -> Op<bool> {
    self.has_object(id).into()
  }

  fn blocking(&self) -> bool {
    true
  }

  /// Adds `id` to this process's lease. If the lease can't be written, the
  /// pin isn't taken and this fails: another process's collector can't see
  /// it, so the caller must not rely on it.
  fn pin(&self, id: &str) -> SysResult<()> {
    let pinned = self.with_lease(|lease| {
      let pins = lease.pins.entry(id.to_owned()).or_default();
      *pins += 1;
      *pins == 1
    });
    if pinned.is_err() {
      // Take the count back. The roots file still lags, and the next change
      // to the lease writes it again.
      self.unpin(id);
    }
    pinned
  }

  fn unpin(&self, id: &str) {
    if self.lease().is_none() {
      return;
    }
    let _ = self.with_lease(|lease| match lease.pins.get_mut(id) {
      Some(pins) if *pins > 1 => {
        *pins -= 1;
        false
      }
      Some(_) => lease.pins.remove(id).is_some(),
      None => false,
    });
  }
}

/// One context's log of generations in a [`DirStore`]:
/// `contexts/<context>/` holds a file per generation, delivery markers,
/// handles, and the fork's parent and origin.
///
/// Each instance records the generation its sandbox's working trees are
/// based on in the store's lease ([`Manifests::based_on`]), and forgets it
/// when dropped. A clone is a new instance with no base of its own, for
/// another sandbox.
#[derive(Debug)]
pub struct DirManifests {
  store: DirStore,
  context: String,
  dir: PathBuf,
  instance: u64,
}

impl Clone for DirManifests {
  fn clone(&self) -> Self {
    self.store.log(&self.context)
  }
}

impl Drop for DirManifests {
  fn drop(&mut self) {
    let _ = self.store.clear_staged(self.instance);
    let _ = self.store.set_base(self.instance, None);
  }
}

impl record::Kind for Manifest {
  const WHAT: &'static str = "manifest";
  const VERSIONS: &'static [u64] = &[1, Manifest::FORMAT as u64];

  /// Format 2 as earlier builds wrote it: effect records holding a tool
  /// call's arguments whole, as `input`, which this version doesn't keep,
  /// and held requests' bytes as arrays of numbers.
  fn upgrade(raw: &mut Map<String, Value>) {
    record::each(raw, "effects", |effect| {
      if let Some(effect) = effect.as_object_mut() {
        effect.remove("input");
      }
    });
    record::each(raw, "held", |held| {
      record::upgrade_request(held.get_mut("request"));
    });
  }

  fn validate(&self) -> SysResult<()> {
    self.validate_format()
  }
}

impl record::Kind for Draft {
  const WHAT: &'static str = "draft";
  const VERSIONS: &'static [u64] =
    &[1, Draft::FORMAT as u64, Draft::CANCELLED_FORMAT as u64];

  /// What earlier builds wrote, as for a [`Manifest`], and bytes in the
  /// requests of calls in flight and in saved replies as arrays of numbers.
  fn upgrade(raw: &mut Map<String, Value>) {
    <Manifest as record::Kind>::upgrade(raw);
    record::each(raw, "calls", |call| {
      record::upgrade_request(call.get_mut("request"));
    });
    record::each(raw, "replies", |reply| {
      record::upgrade_result(reply.get_mut("result"));
    });
  }

  fn validate(&self) -> SysResult<()> {
    self.validate_format()
  }
}

impl record::Kind for FsDraft {
  const WHAT: &'static str = "filesystem draft";
  const VERSIONS: &'static [u64] = &[FsDraft::FORMAT as u64];

  fn validate(&self) -> SysResult<()> {
    self.validate_format()
  }
}

/// Fails with `EINVAL` unless `data`, about to be written to `path`, reads
/// back through `read` as it will be read later. A record that can't be read
/// would wedge its context, and stop `DirStore::collect` for the whole store,
/// so it's refused rather than written.
fn readable<T>(
  path: &Path,
  data: &[u8],
  read: impl FnOnce(&Path, &[u8]) -> SysResult<T>,
) -> SysResult<()> {
  read(path, data).map(drop).map_err(|error| {
    SysError::invalid(format!(
      "{}: refusing to write a record that wouldn't read back: {}",
      path.display(),
      error.message
    ))
  })
}

/// Reads a record of kind `T` that this version wrote and so must read.
fn reads_back<T: record::Kind>(path: &Path, data: &[u8]) -> SysResult<()> {
  record::read::<T>(path, data)?.current(path).map(drop)
}

/// A superseded draft's effects, as [`superseded`](crate::manifest::superseded)
/// gives them, as they were read.
fn superseded(
  draft: &Record<Draft>,
  previous: Option<u64>,
  own: Option<&str>,
) -> Vec<Value> {
  let typed = draft.typed();
  if typed.base != previous || own == Some(typed.id.as_str()) {
    return Vec::new();
  }
  draft.list("effects")
}

/// One effect record as it was read, for a prune's
/// [`fold`](crate::manifest::fold), which counts a run of records that are
/// the same in everything but their count, fields this version doesn't know
/// included, as one.
struct RawEffect(Value);

impl crate::manifest::Absorb for RawEffect {
  fn absorb(&mut self, next: &Self) -> bool {
    let count = |effect: &Value| effect.get("count").and_then(Value::as_u64).unwrap_or(1);
    let rest = |effect: &Value| {
      let mut effect = effect.as_object().cloned().unwrap_or_default();
      effect.remove("count");
      effect
    };
    if rest(&self.0) != rest(&next.0) {
      return false;
    }
    let total = count(&self.0).saturating_add(count(&next.0));
    if let Some(effect) = self.0.as_object_mut() {
      effect.insert("count".to_owned(), total.into());
    }
    true
  }
}

impl crate::manifest::Folded for Record<Manifest> {
  type Effect = RawEffect;

  fn take_effects(&mut self) -> Vec<RawEffect> {
    self.list("effects").into_iter().map(RawEffect).collect()
  }

  fn set_effects(&mut self, effects: Vec<RawEffect>) -> SysResult<()> {
    self.set(
      "effects",
      Value::Array(effects.into_iter().map(|effect| effect.0).collect()),
    )
  }
}

impl DirManifests {
  pub(crate) fn generations_dir(&self) -> PathBuf {
    self.dir.join("generations")
  }

  fn generation_path(&self, generation: u64) -> PathBuf {
    self
      .generations_dir()
      .join(format!("{generation:020}.json"))
  }

  fn delivered_path(&self, generation: u64, sequence: u64) -> PathBuf {
    self
      .dir
      .join("delivered")
      .join(format!("{generation:020}-{sequence:020}"))
  }

  fn incarnation_path(&self) -> PathBuf {
    self.dir.join("incarnation")
  }

  /// Gives a log that was just created, and has no generation yet, its
  /// incarnation id. A log that has generations and no id predates ids,
  /// and keeps its keys as they were. Two processes creating the log at once
  /// agree on whichever id was linked first.
  fn create_incarnation(&self) -> SysResult<()> {
    let path = self.incarnation_path();
    if path.exists() || !self.list()?.is_empty() {
      return Ok(());
    }
    let staged = temporary(&self.store.root.join("tmp"), random_id()?.as_bytes())?;
    match fs::hard_link(staged.path(), &path) {
      Ok(()) => sync_dir(&self.dir),
      Err(error) if error.kind() == ErrorKind::AlreadyExists => Ok(()),
      Err(error) => Err(SysError::from_io(&path, &error)),
    }
  }

  /// See [`Manifests::incarnation`].
  fn incarnation_id(&self) -> SysResult<String> {
    let path = self.incarnation_path();
    match fs::read_to_string(&path) {
      Ok(id) => Ok(id.trim().to_owned()),
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(String::new()),
      Err(error) => Err(SysError::from_io(&path, &error)),
    }
  }

  /// Records that the entry is no longer undelivered, with `text` in its
  /// marker for whoever looks at the file.
  fn mark(&self, generation: u64, sequence: u64, text: &str) -> SysResult<()> {
    let path = self.delivered_path(generation, sequence);
    fs::write(&path, text).map_err(|error| SysError::from_io(&path, &error))?;
    sync_dir(parent(&path))
  }

  fn origin_path(&self) -> PathBuf {
    self.dir.join("origin")
  }

  fn parent_path(&self) -> PathBuf {
    self.dir.join("parent")
  }

  fn handles_dir(&self) -> PathBuf {
    self.dir.join("handles")
  }

  fn children_dir(&self) -> PathBuf {
    self.dir.join("children")
  }

  fn draft_path(&self) -> PathBuf {
    self.dir.join("draft")
  }

  /// The draft in this context's slot, if any, with the replies saved for
  /// it. One a newer version wrote fails with `EIO`.
  fn read_draft(&self) -> SysResult<Option<Draft>> {
    let Some(slot) = self.read_slot()? else {
      return Ok(None);
    };
    let slot = slot.current(&self.draft_path())?;
    self.with_replies(slot).map(Some)
  }

  /// What the slot holds, if anything, to change or remove it while
  /// `doing`: `ENOSYS` if a newer version wrote it, which this version
  /// would change without knowing all of it, or remove without knowing
  /// whether it may.
  fn writable_slot(&self, doing: &str) -> SysResult<Option<replies::Slot>> {
    self
      .read_slot()?
      .map(|slot| slot.writable(&self.draft_path(), doing))
      .transpose()
  }

  pub(crate) fn filesystem_draft_path(&self) -> PathBuf {
    self.dir.join("filesystem-draft")
  }

  /// The filesystem draft, if there's one and it's based on the head. One a
  /// newer version wrote fails with `EIO`.
  fn read_filesystem_draft(&self) -> SysResult<Option<FsDraft>> {
    let path = self.filesystem_draft_path();
    let Some(data) = read_if_there(&path)? else {
      return Ok(None);
    };
    let draft = record::read::<FsDraft>(&path, &data)?
      .current(&path)?
      .into_typed();
    if self.list()?.last().copied() == draft.base {
      Ok(Some(draft))
    } else {
      Ok(None)
    }
  }

  fn write_filesystem_draft(&self, draft: FsDraft) -> SysResult<()> {
    let _slot = self.lock_slot()?;
    check_filesystem_draft(self.list()?.last().copied(), &draft)?;
    let data = Record::new(draft).encode();
    readable(&self.filesystem_draft_path(), &data, reads_back::<FsDraft>)?;
    self.record(&self.dir, "filesystem-draft", &data)
  }

  fn remove_filesystem_draft(&self) -> SysResult<()> {
    remove(&self.filesystem_draft_path())?;
    sync_dir(&self.dir)
  }

  /// Locks this context's draft slot against every other change to it, in
  /// this process and any other, until the result is dropped.
  fn lock_slot(&self) -> SysResult<File> {
    let path = self.dir.join("draft.lock");
    let file = OpenOptions::new()
      .create(true)
      .truncate(false)
      .write(true)
      .open(&path)
      .map_err(|error| SysError::from_io(&path, &error))?;
    file
      .lock()
      .map_err(|error| SysError::from_io(&path, &error))?;
    Ok(file)
  }

  /// Empties the slot. The caller holds the slot's lock.
  fn remove_draft(&self) -> SysResult<()> {
    let path = self.draft_path();
    match fs::remove_file(&path) {
      Ok(()) => {}
      Err(error) if error.kind() == ErrorKind::NotFound => {}
      Err(error) => return Err(SysError::from_io(&path, &error)),
    }
    sync_dir(&self.dir)?;
    let _ = self.clean_replies(None);
    Ok(())
  }

  fn save_draft_locked(&self, draft: Draft) -> SysResult<()> {
    draft.validate_format()?;
    let _slot = self.lock_slot()?;
    self.check_draft_discard("replacing")?;
    self.write_draft(&Record::new(draft))
  }

  /// Fails unless the slot's draft may be dropped, while `doing` so.
  fn check_draft_discard(&self, doing: &str) -> SysResult<()> {
    if let Some(slot) = self.writable_slot(doing)? {
      slot
        .draft
        .typed()
        .discardable(self.list()?.last().copied())?;
    }
    Ok(())
  }

  fn clear_draft_locked(&self) -> SysResult<()> {
    let _slot = self.lock_slot()?;
    self.check_draft_discard("clearing")?;
    self.remove_draft()
  }

  fn cancel_draft_locked(&self, id: &str) -> SysResult<bool> {
    let _slot = self.lock_slot()?;
    let Some(slot) = self.writable_slot("cancelling")? else {
      return Ok(false);
    };
    let draft = slot.draft.typed();
    if draft.id != id {
      return Ok(false);
    }
    if draft.base == self.list()?.last().copied() && !draft.effects.is_empty() {
      slot.check_rewritable(&self.draft_path(), "cancelling")?;
      let mut draft = slot.draft;
      draft.update(Draft::cancel);
      self.write_draft(&draft)?;
    } else {
      self.remove_draft()?;
    }
    Ok(true)
  }

  fn clear_filesystem_draft_locked(&self) -> SysResult<()> {
    let _slot = self.lock_slot()?;
    self.remove_filesystem_draft()
  }

  fn save_reply_locked(&self, id: &str, reply: &SavedReply) -> SysResult<bool> {
    let _slot = self.lock_slot()?;
    match self.writable_slot("saving a reply into")? {
      Some(slot) if slot.draft.typed().id == id && !slot.draft.typed().cancelled => {
        self.append_slot_reply(slot, reply)?;
        Ok(true)
      }
      _ => Ok(false),
    }
  }

  fn take_draft_locked(&self, id: &str) -> SysResult<Option<Draft>> {
    let _slot = self.lock_slot()?;
    match self.writable_slot("taking")? {
      Some(slot) if slot.draft.typed().id == id && !slot.draft.typed().cancelled => {
        let draft = self.with_replies(slot)?;
        self.remove_draft()?;
        Ok(Some(draft))
      }
      _ => Ok(None),
    }
  }

  fn list(&self) -> SysResult<Vec<u64>> {
    let dir = self.generations_dir();
    let mut generations = Vec::new();
    let entries = match fs::read_dir(&dir) {
      Ok(entries) => entries,
      // A context deleted under a collection has no generations.
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(generations),
      Err(error) => return Err(SysError::from_io(&dir, &error)),
    };
    for entry in entries {
      let entry = entry.map_err(|error| SysError::from_io(&dir, &error))?;
      let name = entry.file_name();
      if let Some(generation) = name
        .to_str()
        .and_then(|name| name.strip_suffix(".json"))
        .and_then(|stem| stem.parse().ok())
      {
        generations.push(generation);
      }
    }
    generations.sort_unstable();
    Ok(generations)
  }

  /// `generation`'s manifest, if the log has it, as [`record::read`] reads
  /// it.
  fn read_record(&self, generation: u64) -> SysResult<Option<Read<Record<Manifest>>>> {
    let path = self.generation_path(generation);
    read_if_there(&path)?
      .map(|data| record::read(&path, &data))
      .transpose()
  }

  /// `generation`'s manifest, if the log has it. One a newer version wrote
  /// fails with `EIO`.
  fn read(&self, generation: u64) -> SysResult<Option<Manifest>> {
    let path = self.generation_path(generation);
    self
      .read_record(generation)?
      .map(|read| Ok(read.current(&path)?.into_typed()))
      .transpose()
  }

  /// `generation`'s manifest, if the log has it, to copy or rewrite it
  /// while `doing`: `ENOSYS` if a newer version wrote it.
  fn writable(
    &self,
    generation: u64,
    doing: &str,
  ) -> SysResult<Option<Record<Manifest>>> {
    let path = self.generation_path(generation);
    self
      .read_record(generation)?
      .map(|read| read.writable(&path, doing))
      .transpose()
  }

  fn current(&self) -> SysResult<Option<Manifest>> {
    match self.list()?.last() {
      Some(generation) => self.read(*generation),
      None => Ok(None),
    }
  }

  /// [`writable`](Self::writable) for the head.
  fn writable_head(&self, doing: &str) -> SysResult<Option<Record<Manifest>>> {
    match self.list()?.last() {
      Some(generation) => self.writable(*generation, doing),
      None => Ok(None),
    }
  }

  /// `manifest` as the bytes its generation file holds, checked to read
  /// back.
  fn encode_manifest(
    &self,
    manifest: &Record<Manifest>,
  ) -> SysResult<(PathBuf, Vec<u8>)> {
    let path = self.generation_path(manifest.typed().generation);
    let data = manifest.encode();
    readable(&path, &data, reads_back::<Manifest>)?;
    Ok((path, data))
  }

  fn link(&self, manifest: &Record<Manifest>) -> SysResult<()> {
    let generation = manifest.typed().generation;
    let (path, data) = self.encode_manifest(manifest)?;
    let staged = temporary(&self.store.root.join("tmp"), &data)?;
    let linked = fs::hard_link(staged.path(), &path);
    drop(staged);
    match linked {
      Ok(()) => self.sync_generation(generation),
      Err(error) if error.kind() == ErrorKind::AlreadyExists => Err(SysError::new(
        Errno::Estale,
        format!("generation {generation} was committed by someone else"),
      )),
      Err(error) => Err(SysError::from_io(&path, &error)),
    }
  }

  fn sync_generation(&self, generation: u64) -> SysResult<()> {
    sync_dir(&self.generations_dir()).map_err(|error| {
      let errno = error.errno;
      TransactionOutcome::Linked {
        context: self.context.clone(),
        generation,
        recovery: vec![RecoveryIssue {
          action: RecoveryAction::SyncGeneration,
          error,
        }],
      }
      .into_error(errno)
    })
  }

  fn confirm_existing(&self, generation: u64) -> SysResult<()> {
    let _slot = self.lock_slot()?;
    if self.read_record(generation)?.is_none() {
      return Err(SysError::not_found(format!(
        "{}: generation {generation}",
        self.context
      )));
    }
    self.sync_generation(generation)
  }

  /// Rewrites an existing generation's file with `manifest`, through a
  /// rename, for a prune that moved effects into it.
  fn replace(&self, manifest: &Record<Manifest>) -> SysResult<()> {
    let (path, data) = self.encode_manifest(manifest)?;
    let staged = temporary(&self.store.root.join("tmp"), &data)?;
    fs::rename(staged.path(), &path).map_err(|error| SysError::from_io(&path, &error))?;
    sync_dir(&self.generations_dir())
  }

  /// Writes `data` to the file `name` in `dir`, which is created if needed,
  /// through a rename.
  fn record(&self, dir: &Path, name: &str, data: impl AsRef<[u8]>) -> SysResult<()> {
    self.store.create_dir(dir)?;
    let staged = temporary(&self.store.root.join("tmp"), data.as_ref())?;
    let path = dir.join(name);
    fs::rename(staged.path(), &path).map_err(|error| SysError::from_io(&path, &error))?;
    sync_dir(dir)
  }

  /// The numbers in every file in `dir`, by file name, or nothing if there's
  /// no `dir`.
  fn numbers(dir: &Path) -> SysResult<BTreeMap<String, u64>> {
    let entries = match fs::read_dir(dir) {
      Ok(entries) => entries,
      Err(error) if error.kind() == ErrorKind::NotFound => return Ok(BTreeMap::new()),
      Err(error) => return Err(SysError::from_io(dir, &error)),
    };
    let mut numbers = BTreeMap::new();
    for entry in entries {
      let entry = entry.map_err(|error| SysError::from_io(dir, &error))?;
      let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
        continue;
      };
      if !is_listed_name(&name) {
        continue;
      }
      let path = entry.path();
      let text =
        fs::read_to_string(&path).map_err(|error| SysError::from_io(&path, &error))?;
      let number = text
        .trim()
        .parse()
        .map_err(|_| SysError::io(format!("{}: not a generation", path.display())))?;
      numbers.insert(name, number);
    }
    Ok(numbers)
  }

  /// Every generation in the log, oldest first.
  pub fn generations(&self) -> SysResult<Vec<u64>> {
    self.list()
  }

  fn lock_handles(&self) -> SysResult<File> {
    let path = self.dir.join("handles.lock");
    let file = OpenOptions::new()
      .read(true)
      .write(true)
      .create(true)
      .truncate(false)
      .open(&path)
      .map_err(|error| SysError::from_io(&path, &error))?;
    file
      .lock()
      .map_err(|error| SysError::from_io(&path, &error))?;
    Ok(file)
  }

  /// Pins `generation` under `name`, in `handles/<name>`, so a prune keeps
  /// it, replacing any generation the name pinned before. Fails with
  /// `ENOENT` if the log has no such generation, and `EINVAL` if `name`
  /// isn't a name [`DirStore::manifests`] would take for a context.
  pub fn keep(&self, name: &str, generation: u64) -> SysResult<()> {
    self.keep_alias(name, name, generation).map(drop)
  }

  /// Atomically pins a generation, preserving an existing unambiguous alias.
  pub fn keep_alias(
    &self,
    name: &str,
    alias: &str,
    generation: u64,
  ) -> SysResult<String> {
    check_name("handle", name)?;
    check_name("handle", alias)?;
    let _guard = self.lock_handles()?;
    let exists = |name: &str| {
      let path = self.handles_dir().join(name);
      match path.try_exists() {
        Ok(exists) => Ok(exists),
        Err(error) if error.kind() == ErrorKind::InvalidFilename => Ok(false),
        Err(error) => Err(SysError::from_io(&path, &error)),
      }
    };
    let name = if name != alias && exists(alias)? {
      if exists(name)? {
        return Err(SysError::new(
          Errno::Eexist,
          format!("handles {name} and {alias} both exist"),
        ));
      }
      alias
    } else {
      name
    };
    if self.read(generation)?.is_none() {
      return Err(SysError::not_found(format!(
        "{} has no generation {generation}",
        self.context
      )));
    }
    self.record(&self.handles_dir(), name, generation.to_string())?;
    Ok(name.to_owned())
  }

  /// Drops the handle `name`. Fails with `ENOENT` if there's none.
  pub fn release(&self, name: &str) -> SysResult<()> {
    check_name("handle", name)?;
    let _guard = self.lock_handles()?;
    self.remove_handle(name)
  }

  /// Releases a handle only while it pins the expected generation.
  pub fn release_at(&self, name: &str, generation: u64) -> SysResult<()> {
    check_name("handle", name)?;
    let _guard = self.lock_handles()?;
    let path = self.handles_dir().join(name);
    let text =
      fs::read_to_string(&path).map_err(|error| SysError::from_io(&path, &error))?;
    let pinned = text
      .trim()
      .parse::<u64>()
      .map_err(|_| SysError::io(format!("{}: not a generation", path.display())))?;
    if pinned != generation {
      return Err(SysError::not_found(format!(
        "handle {name} at generation {generation}"
      )));
    }
    self.remove_handle(name)
  }

  fn remove_handle(&self, name: &str) -> SysResult<()> {
    let dir = self.handles_dir();
    let path = dir.join(name);
    match fs::remove_file(&path) {
      Ok(()) => sync_dir(&dir),
      Err(error) if error.kind() == ErrorKind::NotFound => {
        Err(SysError::not_found(format!("handle {name}")))
      }
      Err(error) => Err(SysError::from_io(&path, &error)),
    }
  }

  /// Every handle, by name, with the generation it pins.
  pub fn handles(&self) -> SysResult<BTreeMap<String, u64>> {
    Self::numbers(&self.handles_dir())
  }

  /// The contexts forked from this one that still exist, with the
  /// generation each started from. A fork records itself in `children/`
  /// last, and a deletion removes its record last, so a record whose
  /// context is gone is left over from a crash, and is deleted here.
  fn children(&self) -> SysResult<BTreeMap<String, u64>> {
    let mut children = Self::numbers(&self.children_dir())?;
    let contexts = self.store.root.join("contexts");
    let mut gone = Vec::new();
    for child in children.keys() {
      if !contexts.join(child).is_dir() {
        gone.push(child.clone());
      }
    }
    for child in gone {
      children.remove(&child);
      remove(&self.children_dir().join(&child))?;
    }
    Ok(children)
  }

  /// Drops the generations `retention` doesn't keep, and returns them,
  /// oldest first. See [`Retention`] for what's kept; generations that live
  /// working trees in any process are based on count as pinned.
  ///
  /// Each generation that takes in a dropped one's effects is rewritten
  /// before anything is deleted, so a crash part way through can leave an
  /// effect recorded twice, but never lose one. Prune a log from one
  /// process at a time: two at once can also record an effect twice.
  ///
  /// A generation it rewrites keeps every field this version doesn't know,
  /// in the generation and in each effect record it moves. It fails with
  /// `ENOSYS`, before it changes anything, if a generation it would read or
  /// rewrite, the draft or filesystem draft, or a live lease, is in a format
  /// a newer version wrote, since it can't tell what that keeps or how to
  /// change it. Prune with the newer version instead.
  pub fn prune(&self, retention: Retention) -> SysResult<Vec<u64>> {
    let _slot = self.lock_slot()?;
    let _handles = self.lock_handles()?;
    let generations = self.list()?;
    let candidates = retention.dropped(&generations, &BTreeSet::new());
    if candidates.is_empty() {
      return Ok(candidates);
    }
    let mut pinned: BTreeSet<u64> = self.handles()?.into_values().collect();
    pinned.extend(self.origin()?);
    if let Some(slot) = self.writable_slot("pruning under")? {
      pinned.extend(slot.draft.typed().base);
    }
    let path = self.filesystem_draft_path();
    if let Some(data) = read_if_there(&path)? {
      let draft =
        record::read::<FsDraft>(&path, &data)?.writable(&path, "pruning under")?;
      pinned.extend(draft.typed().base);
    }
    pinned.extend(self.children()?.into_values());
    let leased = self.store.leases()?;
    leased.complete("pruning")?;
    pinned.extend(
      leased
        .roots
        .generations
        .iter()
        .filter(|(context, _)| *context == self.context)
        .map(|(_, generation)| *generation),
    );
    let mut manifests = BTreeMap::new();
    for &generation in &candidates {
      if pinned.contains(&generation) {
        continue;
      }
      let Some(manifest) = self.writable(generation, "pruning")? else {
        continue;
      };
      if manifest
        .typed()
        .outbox
        .iter()
        .any(|entry| !self.delivered_path(generation, entry.sequence).exists())
      {
        pinned.insert(generation);
      }
      manifests.insert(generation, manifest);
    }
    let dropped = retention.dropped(&generations, &pinned);
    if dropped.is_empty() {
      return Ok(dropped);
    }
    let changed = fold(&generations, &dropped, |generation| {
      match manifests.get(&generation) {
        Some(manifest) => Ok(Some(manifest.clone())),
        None => self.writable(generation, "pruning"),
      }
    })?;
    for manifest in &changed {
      self.replace(manifest)?;
    }
    for &generation in &dropped {
      remove(&self.generation_path(generation))?;
    }
    sync_dir(&self.generations_dir())?;
    // Only now: a marker deleted while its generation is still linked would
    // deliver the entry again.
    for generation in &dropped {
      for entry in manifests
        .get(generation)
        .map_or(&[][..], |manifest| &manifest.typed().outbox[..])
      {
        remove(&self.delivered_path(*generation, entry.sequence))?;
      }
    }
    Ok(dropped)
  }

  /// Deletes this context's log: every generation, handle and delivery
  /// marker. A fork's parent no longer keeps the generation it started
  /// from, and promoting it fails. Fails with `EBUSY` while a working tree
  /// in any process, other than this instance's, is based on one of its
  /// generations.
  ///
  /// The outbox entries it never delivered go with it, from a contained
  /// fork or any other: only [`promote`](Self::promote) sends them on.
  pub fn delete(&self) -> SysResult<()> {
    self.store.set_base(self.instance, None)?;
    let leased = self.store.leases()?;
    leased.complete("deleting a context")?;
    if let Some((_, generation)) = leased
      .roots
      .generations
      .iter()
      .find(|(context, _)| *context == self.context)
    {
      return Err(SysError::new(
        Errno::Ebusy,
        format!(
          "a working tree is still based on {} generation {generation}",
          self.context
        ),
      ));
    }
    let parent = self.parent()?;
    // Moved aside first, so the context vanishes at once, and a crash
    // leaves a directory in tmp/ for a collection to delete.
    let grave = unique(&self.store.root.join("tmp"), "deleted");
    match fs::rename(&self.dir, &grave) {
      Ok(()) => {}
      Err(error) if error.kind() == ErrorKind::NotFound => {
        return Err(SysError::not_found(format!("context {}", self.context)));
      }
      Err(error) => return Err(SysError::from_io(&self.dir, &error)),
    }
    self.store.forget_dirs(&self.dir);
    sync_dir(&self.store.root.join("contexts"))?;
    fs::remove_dir_all(&grave).map_err(|error| SysError::from_io(&grave, &error))?;
    if let Some(parent) = parent
      && is_listed_name(&parent)
    {
      let children = self.store.log(&parent).children_dir();
      remove(&children.join(&self.context))?;
    }
    Ok(())
  }

  /// [`commit`](Self::commit), with the effects of the draft it supersedes
  /// taken in first, under the slot's lock, so no draft can be saved or
  /// taken between reading the slot and clearing it: see
  /// [`Manifests::swap_superseding`].
  fn commit_superseding(
    &self,
    previous: Option<u64>,
    mut next: Record<Manifest>,
    own: Option<&str>,
  ) -> SysResult<Record<Manifest>> {
    let _slot = self.lock_slot()?;
    if let Some(slot) = self.writable_slot("superseding")? {
      let mut effects = superseded(&slot.draft, previous, own);
      if !effects.is_empty() {
        effects.extend(next.list("effects"));
        next.set("effects", Value::Array(effects))?;
      }
    }
    self.link_next(previous, &next)?;
    // One left behind by a failure here is refused as stale when it's
    // swapped in, so this can't fail the commit.
    let _ = self.remove_draft();
    let _ = self.remove_filesystem_draft();
    Ok(next)
  }

  fn commit(&self, previous: Option<u64>, next: Manifest) -> SysResult<()> {
    let _slot = self.lock_slot()?;
    self.check_draft_discard("superseding")?;
    self.link_next(previous, &Record::new(next))?;
    // The new generation supersedes the draft. One left behind by a failure
    // here is refused as stale when it's swapped in, so this can't fail the
    // commit.
    let _ = self.remove_draft();
    let _ = self.remove_filesystem_draft();
    Ok(())
  }

  /// Links `next` as the generation after `previous`, if that's the head.
  fn link_next(&self, previous: Option<u64>, next: &Record<Manifest>) -> SysResult<()> {
    let current = self.list()?.last().copied();
    check_next(current, previous, next.typed())?;
    self.link(next)
  }

  /// The context this log was forked from, if any.
  pub fn parent(&self) -> SysResult<Option<String>> {
    let path = self.parent_path();
    match fs::read_to_string(&path) {
      Ok(text) => Ok(Some(text)),
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
      Err(error) => Err(SysError::from_io(&path, &error)),
    }
  }

  /// The parent's generation this log was forked from, if it had any.
  pub fn origin(&self) -> SysResult<Option<u64>> {
    let path = self.origin_path();
    match fs::read_to_string(&path) {
      Ok(text) => text
        .trim()
        .parse()
        .map(Some)
        .map_err(|_| SysError::io(format!("{}: not a generation", path.display()))),
      Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
      Err(error) => Err(SysError::from_io(&path, &error)),
    }
  }

  /// A new log named `context`, starting from this one's head with its outbox
  /// cleared, that remembers it was forked from here. The fork's generation
  /// keeps every field of the head this version doesn't know. Fails with
  /// `EEXIST` if the context already exists, `EINVAL` if `context` isn't a
  /// name [`DirStore::manifests`] takes, and `ENOSYS` if the head is in a
  /// format a newer version wrote.
  pub fn fork(&self, context: &str) -> SysResult<Self> {
    let head = self.writable_head("forking")?;
    self.seed(context, head)
  }

  /// A fork named `context`, starting from `generation` rather than the head.
  pub fn fork_at(&self, context: &str, generation: u64) -> SysResult<Self> {
    let manifest = self.writable(generation, "forking")?.ok_or_else(|| {
      SysError::not_found(format!("{} generation {generation}", self.context))
    })?;
    self.seed(context, Some(manifest))
  }

  fn seed(&self, context: &str, head: Option<Record<Manifest>>) -> SysResult<Self> {
    check_context(context)?;
    // Creating the directory is what claims the name: of two forks to one
    // name, in this process or two, only one creates it.
    let dir = self.store.root.join("contexts").join(context);
    match fs::create_dir(&dir) {
      Ok(()) => {}
      Err(error) if error.kind() == ErrorKind::AlreadyExists => {
        return Err(SysError::exists(format!("context {context}")));
      }
      Err(error) => return Err(SysError::from_io(&dir, &error)),
    }
    let child = self.store.manifests(context)?;
    let parent = child.parent_path();
    let staged = temporary(&self.store.root.join("tmp"), self.context.as_bytes())?;
    fs::rename(staged.path(), &parent)
      .map_err(|error| SysError::from_io(&parent, &error))?;
    if let Some(head) = &head {
      let origin = child.origin_path();
      let staged = temporary(
        &self.store.root.join("tmp"),
        head.typed().generation.to_string().as_bytes(),
      )?;
      fs::rename(staged.path(), &origin)
        .map_err(|error| SysError::from_io(&origin, &error))?;
    }
    sync_dir(&child.dir)?;
    if let Some(mut head) = head {
      let origin = head.typed().generation;
      head.update(|head| head.outbox.clear());
      child.link(&head)?;
      self.record(&self.children_dir(), context, origin.to_string())?;
    }
    Ok(child)
  }

  /// Makes `child`'s head the generation after the one it was forked from,
  /// recording every effect the child's generations since the fork recorded,
  /// as [`MemoryManifests::promote`](crate::MemoryManifests::promote) does,
  /// and taking over the outbox entries it hasn't delivered: they go into the
  /// new generation, renumbered, keeping the keys they had in the child
  /// ([`OutboxEntry::key`]), and get a marker in the child's log, so they're
  /// delivered from here and not from the child. The new generation
  /// supersedes this log's draft and takes in its effects, as
  /// [`Manifests::swap_superseding`] does with no draft of its own: see
  /// [`promote_over`](Self::promote_over). Fails with `EINVAL` unless
  /// `child` was forked from this context, and with `ESTALE` if this log has
  /// moved on since the fork.
  ///
  /// The new generation keeps every field this version doesn't know, of the
  /// child's head and of each effect record and outbox entry it takes in. It
  /// fails with `ENOSYS` if a generation of the child it reads, or the draft
  /// it would supersede, is in a format a newer version wrote.
  ///
  /// If a marker can't be written, the promotion has happened all the same:
  /// it returns the new generation, with why in
  /// [`Promotion::recovery`](crate::Promotion::recovery).
  pub fn promote(&self, child: &Self) -> SysResult<Promotion> {
    self.promote_over(child, None)
  }

  /// [`promote`](Self::promote) for a sandbox that took or swapped in the
  /// draft `own`, whose effects it holds and records itself, so the
  /// promotion leaves them out if it supersedes that draft.
  pub fn promote_over(&self, child: &Self, own: Option<&str>) -> SysResult<Promotion> {
    if !same_directory(&self.store.root, &child.store.root)? {
      return Err(crate::store::foreign());
    }
    check_parent(&self.context, &child.context, child.parent()?.as_deref())?;
    let mut manifest = child
      .writable_head("promoting")?
      .ok_or_else(|| SysError::invalid("the fork has nothing to promote"))?;
    let origin = child.origin()?;
    let incarnation = child.incarnation_id()?;
    let mut effects = Vec::new();
    let mut carried = Vec::new();
    for generation in child.list()? {
      if Some(generation) <= origin {
        continue;
      }
      if let Some(manifest) = child.writable(generation, "promoting")? {
        effects.extend(manifest.list("effects"));
        for (entry, raw) in manifest.typed().outbox.iter().zip(manifest.list("outbox")) {
          if !child.delivered_path(generation, entry.sequence).exists() {
            carried.push((generation, entry.clone(), raw));
          }
        }
      }
    }
    // Renumbered, each keeping the key it had in the fork, as `carry` makes
    // them.
    let outbox = carried
      .iter()
      .zip(1_u64..)
      .map(|((generation, entry, raw), sequence)| {
        let mut raw = raw.clone();
        raw["sequence"] = sequence.into();
        raw["key"] =
          delivery_key(&child.context, &incarnation, *generation, entry).into();
        raw
      })
      .collect();
    let generation = origin.map_or(1, |generation| generation + 1);
    manifest.update(|manifest| manifest.generation = generation);
    manifest.set("outbox", Value::Array(outbox))?;
    manifest.set("effects", Value::Array(effects))?;
    let manifest = match self.commit_superseding(origin, manifest, own) {
      Ok(manifest) => manifest.into_typed(),
      Err(mut error) => {
        if let Some(outcome) = error.transaction.as_mut()
          && outcome.context() == self.context
          && outcome.generation() == generation
        {
          outcome.extend(carried.iter().map(|(generation, entry, _)| RecoveryIssue {
            action: RecoveryAction::MarkChildOutbox {
              context: child.context.clone(), generation: *generation, sequence: entry.sequence,
            },
            error: SysError::again("the fork's outbox remains owned by the child until promotion durability is confirmed"),
          }));
          return Err(
            (*error.transaction.take().expect("linked promotion"))
              .into_error(error.errno),
          );
        }
        return Err(error);
      }
    };
    let recovery = carried.iter().filter_map(|(generation, entry, _)| {
      let error = child.mark(*generation, entry.sequence, "promoted\n").err()?;
      Some(RecoveryIssue {
        action: RecoveryAction::MarkChildOutbox {
          context: child.context.clone(), generation: *generation, sequence: entry.sequence,
        },
        error: SysError::new(error.errno, format!(
          "generation {} is promoted, but the fork's outbox entry {generation}:{} couldn't be marked as taken over, so the fork may still deliver it, under the same key: {}",
          manifest.generation, entry.sequence, error.message
        )),
      })
    }).collect();
    Ok(Promotion { manifest, recovery })
  }
}

fn same_directory(left: &Path, right: &Path) -> SysResult<bool> {
  #[cfg(unix)]
  {
    use std::os::unix::fs::MetadataExt;

    let opened =
      |path: &Path| File::open(path).map_err(|error| SysError::from_io(path, &error));
    let left_file = opened(left)?;
    let right_file = opened(right)?;
    let left = left_file
      .metadata()
      .map_err(|error| SysError::from_io(left, &error))?;
    let right = right_file
      .metadata()
      .map_err(|error| SysError::from_io(right, &error))?;
    Ok(left.dev() == right.dev() && left.ino() == right.ino())
  }
  #[cfg(not(unix))]
  {
    let canonical = |path: &Path| {
      fs::canonicalize(path).map_err(|error| SysError::from_io(path, &error))
    };
    Ok(canonical(left)? == canonical(right)?)
  }
}

impl Manifests for DirManifests {
  fn context(&self) -> String {
    self.context.clone()
  }

  fn head(&self) -> Op<Option<Manifest>> {
    self.current().into()
  }

  fn get(&self, generation: u64) -> Op<Option<Manifest>> {
    self.read(generation).into()
  }

  fn confirm(&self, generation: u64) -> Op<()> {
    self.confirm_existing(generation).into()
  }

  fn swap(&self, previous: Option<u64>, next: Manifest) -> Op<()> {
    self.commit(previous, next).into()
  }

  fn swap_superseding(
    &self,
    previous: Option<u64>,
    next: Manifest,
    own: Option<String>,
  ) -> Op<Manifest> {
    self
      .commit_superseding(previous, Record::new(next), own.as_deref())
      .map(Record::into_typed)
      .into()
  }

  fn undelivered(&self) -> Op<Vec<(u64, OutboxEntry)>> {
    Op::Ready((|| {
      let mut undelivered = Vec::new();
      for generation in self.list()? {
        let Some(manifest) = self.read(generation)? else {
          continue;
        };
        for entry in manifest.outbox {
          if !self.delivered_path(generation, entry.sequence).exists() {
            undelivered.push((generation, entry));
          }
        }
      }
      Ok(undelivered)
    })())
  }

  fn delivered(&self, generation: u64, sequence: u64) -> Op<()> {
    self.mark(generation, sequence, "").into()
  }

  fn rejected(&self, generation: u64, sequence: u64) -> Op<()> {
    self.mark(generation, sequence, "rejected\n").into()
  }

  fn incarnation(&self) -> Op<String> {
    self.incarnation_id().into()
  }

  fn based_on(&self, generation: u64) -> Op<()> {
    self
      .store
      .set_base(self.instance, Some((self.context.clone(), generation)))
      .into()
  }

  fn staged(&self, versions: Vec<(String, pocket_vfs::Version)>) -> Op<()> {
    let versions = versions
      .into_iter()
      .map(|(path, version)| (path, version.0))
      .collect();
    self.store.set_staged(self.instance, versions).into()
  }

  fn unstaged(&self) -> Op<()> {
    self.store.clear_staged(self.instance).into()
  }
  fn draft(&self) -> Op<Option<Draft>> {
    (|| {
      let _slot = self.lock_slot()?;
      self.read_draft()
    })()
    .into()
  }

  fn save_draft(&self, draft: Draft) -> Op<()> {
    self.save_draft_locked(draft).into()
  }

  fn clear_draft(&self) -> Op<()> {
    self.clear_draft_locked().into()
  }

  fn cancel_draft(&self, id: &str) -> Op<bool> {
    self.cancel_draft_locked(id).into()
  }

  fn filesystem_draft(&self) -> Op<Option<FsDraft>> {
    self.read_filesystem_draft().into()
  }

  fn save_filesystem_draft(&self, draft: FsDraft) -> Op<()> {
    self.write_filesystem_draft(draft).into()
  }

  fn clear_filesystem_draft(&self) -> Op<()> {
    self.clear_filesystem_draft_locked().into()
  }

  fn save_reply(&self, draft: &str, reply: SavedReply) -> Op<bool> {
    self.save_reply_locked(draft, &reply).into()
  }

  fn take_draft(&self, id: &str) -> Op<Option<Draft>> {
    self.take_draft_locked(id).into()
  }
}

impl crate::store::Log for DirManifests {
  fn durable(&self) -> bool {
    true
  }

  fn fork(&self, context: &str) -> SysResult<Arc<dyn crate::store::Log>> {
    Ok(Arc::new(DirManifests::fork(self, context)?))
  }

  fn fork_at(
    &self,
    context: &str,
    generation: u64,
  ) -> SysResult<Arc<dyn crate::store::Log>> {
    Ok(Arc::new(DirManifests::fork_at(self, context, generation)?))
  }

  fn promote_over(
    &self,
    child: &dyn crate::store::Log,
    own: Option<&str>,
  ) -> SysResult<Promotion> {
    let child = (child as &dyn std::any::Any)
      .downcast_ref::<Self>()
      .ok_or_else(crate::store::foreign)?;
    DirManifests::promote_over(self, child, own)
  }

  fn generations(&self) -> SysResult<Vec<u64>> {
    DirManifests::generations(self)
  }

  fn keep(&self, name: &str, generation: u64) -> SysResult<()> {
    DirManifests::keep(self, name, generation)
  }

  fn keep_alias(&self, name: &str, alias: &str, generation: u64) -> SysResult<String> {
    DirManifests::keep_alias(self, name, alias, generation)
  }

  fn release(&self, name: &str) -> SysResult<()> {
    DirManifests::release(self, name)
  }

  fn release_at(&self, name: &str, generation: u64) -> SysResult<()> {
    DirManifests::release_at(self, name, generation)
  }

  fn handles(&self) -> SysResult<BTreeMap<String, u64>> {
    DirManifests::handles(self)
  }

  fn prune(&self, retention: Retention) -> SysResult<Vec<u64>> {
    DirManifests::prune(self, retention)
  }

  fn parent(&self) -> SysResult<Option<String>> {
    DirManifests::parent(self)
  }

  fn origin(&self) -> SysResult<Option<u64>> {
    DirManifests::origin(self)
  }

  fn delete_except(&self, keep: &dyn Fn(&str) -> bool) -> SysResult<()> {
    if DirManifests::handles(self)?.keys().any(|name| keep(name)) {
      return Err(SysError::new(
        Errno::Ebusy,
        "the log is on disk, so it can't keep some handles and drop the rest",
      ));
    }
    DirManifests::delete(self)
  }

  fn keeps_on_delete(&self) -> bool {
    false
  }
}

impl crate::store::DurableStore for DirStore {
  fn objects(&self) -> Arc<dyn Objects> {
    Arc::new(self.clone())
  }

  fn log(&self, context: &str) -> SysResult<Arc<dyn crate::store::Log>> {
    Ok(Arc::new(self.manifests(context)?))
  }

  fn collect(&self) -> SysResult<Collected> {
    DirStore::collect(self)
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::EffectRecord;

  /// Saves into `log` a draft with an `Immediate` effect and a staged
  /// outbox entry, as a sandbox that made a tool call and staged a fetch
  /// would.
  pub(super) fn effect_draft(log: &DirManifests) -> Draft {
    let draft = Draft {
      format: Draft::FORMAT,
      id: random_id().unwrap(),
      cancelled: false,
      base: None,
      mounts: Vec::new(),
      images: vec![crate::ProcessImage::root("image")],
      held: Vec::new(),
      outbox: vec![OutboxEntry {
        sequence: 2,
        tool: "fetch".into(),
        arguments: serde_json::json!({"method": "POST"}).into(),
        receipt: pocket_abi::Json::null(),
        key: None,
      }],
      sequence: 2,
      effects: vec![EffectRecord::new(
        &pocket_abi::Request::Call {
          name: "messages.post".into(),
          arguments: serde_json::json!({"message": "already sent"}).into(),
          effect: None,
        },
        pocket_abi::Effect::Immediate { idempotent: false },
      )],
      calls: Vec::new(),
      timers: Vec::new(),
      replies: Vec::new(),
      reads: Vec::new(),
      kernel: None,
    };
    log.save_draft(draft.clone()).wait().unwrap();
    draft
  }

  fn put(store: &DirStore, data: &[u8]) -> SysResult<String> {
    store.put_object(data)
  }

  fn fanout(store: &DirStore, data: &[u8]) -> PathBuf {
    store.object(&object_id(data)).parent().unwrap().to_owned()
  }

  fn temporaries(store: &DirStore) -> usize {
    read_dir(&store.root.join("tmp")).unwrap().len()
  }

  /// A call held with a 1 MiB body, as a manifest and a draft keep it.
  fn held_post() -> (crate::HeldCall, usize) {
    let body: Vec<u8> = (0..1_u32 << 20)
      .map(|index| u8::try_from(index % 251).expect("a byte"))
      .collect();
    let held = crate::HeldCall {
      pid: 1,
      call: 7,
      ticket: 1,
      request: pocket_abi::Request::Fetch {
        method: "POST".into(),
        url: "https://example.com/".into(),
        headers: Vec::new(),
        body: pocket_abi::Body::Bytes(body),
        response: pocket_abi::ResponseMode::Buffered,
        effect: None,
      },
    };
    (held, 1 << 20)
  }

  #[test]
  fn held_bodies_are_written_compactly_and_read_back() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let log = store.manifests("agent").unwrap();
    let (held, size) = held_post();
    let mut draft = effect_draft(&log);
    let manifest = Manifest {
      format: Manifest::FORMAT,
      generation: 1,
      held: vec![held.clone()],
      ..Manifest::default()
    };
    log.swap(None, manifest).wait().unwrap();
    let written = fs::metadata(log.generation_path(1)).unwrap().len();
    // As a pretty-printed array of numbers it was over 17 MB.
    assert!(written < (size as u64) * 4 / 3 + 4096, "{written}");
    assert_eq!(
      log.head().wait().unwrap().unwrap().held,
      std::slice::from_ref(&held)
    );

    draft.base = Some(1);
    draft.held = vec![held.clone()];
    log.save_draft(draft.clone()).wait().unwrap();
    let written = fs::metadata(log.draft_path()).unwrap().len();
    assert!(written < (size as u64) * 4 / 3 + 4096, "{written}");
    assert_eq!(log.draft().wait().unwrap().unwrap().held, [held]);
  }

  #[test]
  fn a_held_body_written_as_an_array_of_numbers_still_reads() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let log = store.manifests("agent").unwrap();
    let manifest = Manifest {
      format: Manifest::FORMAT,
      generation: 1,
      held: vec![crate::HeldCall {
        pid: 1,
        call: 7,
        ticket: 1,
        request: pocket_abi::Request::Fetch {
          method: "POST".into(),
          url: "https://example.com/".into(),
          headers: Vec::new(),
          body: pocket_abi::Body::Bytes(vec![104, 105]),
          response: pocket_abi::ResponseMode::Buffered,
          effect: None,
        },
      }],
      ..Manifest::default()
    };
    log.swap(None, manifest.clone()).wait().unwrap();
    let path = log.generation_path(1);
    let text = fs::read_to_string(&path).unwrap();
    assert!(text.contains(r#"{"bytes":"aGk="}"#), "{text}");
    fs::write(
      &path,
      text.replace(r#"{"bytes":"aGk="}"#, r#"{"bytes":[104,105]}"#),
    )
    .unwrap();
    let reopened = DirStore::open(dir.path()).unwrap();
    let log = reopened.manifests("agent").unwrap();
    assert_eq!(log.head().wait().unwrap().unwrap().held, manifest.held);
  }

  #[test]
  fn cancellation_write_failure_preserves_the_original_draft() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let log = store.manifests("cancel").unwrap();
    let draft = effect_draft(&log);
    let original = fs::read(log.draft_path()).unwrap();
    let tmp = store.root.join("tmp");
    crate::testing::fail(&tmp);
    let result = log.cancel_draft(&draft.id).wait();
    crate::testing::heal(&tmp);
    assert_eq!(result.unwrap_err().errno, Errno::Eio);
    assert_eq!(fs::read(log.draft_path()).unwrap(), original);
    assert_eq!(log.draft().wait().unwrap(), Some(draft.clone()));
    assert!(log.cancel_draft(&draft.id).wait().unwrap());
    assert!(log.draft().wait().unwrap().unwrap().cancelled);
    assert_eq!(log.head().wait().unwrap(), None);
  }

  #[test]
  fn cancellation_sync_failure_retains_history_and_can_retry() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let log = store.manifests("cancel").unwrap();
    let draft = effect_draft(&log);
    crate::testing::fail(&log.dir);
    let result = log.cancel_draft(&draft.id).wait();
    crate::testing::heal(&log.dir);
    assert_eq!(result.unwrap_err().errno, Errno::Eio);
    let retained = log.draft().wait().unwrap().unwrap();
    assert!(retained.cancelled);
    assert_eq!(retained.effects, draft.effects);
    assert_eq!(log.take_draft(&draft.id).wait().unwrap(), None);
    assert!(log.cancel_draft(&draft.id).wait().unwrap());
    let reopened = DirStore::open(dir.path()).unwrap();
    let log = reopened.manifests("cancel").unwrap();
    assert_eq!(log.draft().wait().unwrap(), Some(retained));
    assert_eq!(log.head().wait().unwrap(), None);
  }
  #[test]
  fn a_failed_object_sync_is_an_error_and_leaves_nothing_behind() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let tmp = store.root.join("tmp");
    crate::testing::fail(&tmp);
    let error = put(&store, b"lost").unwrap_err();
    crate::testing::heal(&tmp);
    assert_eq!(error.errno, Errno::Eio, "{error:?}");
    assert_eq!(temporaries(&store), 0);
    assert!(!store.object(&object_id(b"lost")).exists());

    put(&store, b"lost").unwrap();
    assert_eq!(store.get_object(&object_id(b"lost")).unwrap(), b"lost");
  }

  #[test]
  fn a_directory_whose_sync_failed_is_synced_again() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let fanout = fanout(&store, b"object");
    crate::testing::fail(&fanout);
    assert_eq!(put(&store, b"object").unwrap_err().errno, Errno::Eio);
    crate::testing::heal(&fanout);
    assert!(
      fanout.is_dir(),
      "the directory was created before its sync failed"
    );

    crate::testing::watch(&fanout);
    put(&store, b"object").unwrap();
    assert!(crate::testing::synced(&fanout));
  }

  #[test]
  fn an_object_already_there_is_synced_before_it_is_reused() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    put(&store, b"shared").unwrap();
    let fanout = fanout(&store, b"shared");

    // Another process installed it, and might not have synced it yet.
    let other = DirStore::open(dir.path()).unwrap();
    crate::testing::watch(&fanout);
    put(&other, b"shared").unwrap();
    assert!(crate::testing::synced(&fanout));
  }

  #[test]
  fn a_failed_manifest_sync_says_the_generation_may_be_linked() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let manifests = store.manifests("context").unwrap();
    let generations = manifests.generations_dir();
    crate::testing::fail(&generations);
    let manifest = Manifest {
      format: Manifest::FORMAT,
      generation: 1,
      ..Manifest::default()
    };
    let error = manifests.commit(None, manifest.clone()).unwrap_err();
    crate::testing::heal(&generations);
    assert_eq!(error.errno, Errno::Eio);
    assert!(error.message.contains("may not survive"), "{error:?}");
    assert_eq!(manifests.list().unwrap(), [1]);
    assert_eq!(temporaries(&store), 0);
    assert_eq!(
      serde_json::to_value(&error)
        .unwrap()
        .pointer("/transaction/status"),
      Some(&serde_json::json!("linked")),
      "a linked generation needs an explicit uncertain-durability outcome"
    );
  }

  #[test]
  fn a_promotion_whose_markers_fail_still_returns_its_generation() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let parent = store.manifests("main").unwrap();
    let generation = |generation, outbox| Manifest {
      format: Manifest::FORMAT,
      generation,
      mounts: Vec::new(),
      outbox,
      held: Vec::new(),
      images: Vec::new(),
      fences: Vec::new(),
      effects: Vec::new(),
      kernel: None,
      trusted_wasm: Vec::new(),
    };
    parent.commit(None, generation(1, Vec::new())).unwrap();
    let child = parent.fork("try").unwrap();
    let entry = OutboxEntry {
      sequence: 1,
      tool: "messages.post".to_owned(),
      arguments: pocket_abi::Json::null(),
      receipt: pocket_abi::Json::null(),
      key: None,
    };
    child.commit(Some(1), generation(2, vec![entry])).unwrap();

    let delivered = child.dir.join("delivered");
    crate::testing::fail(&delivered);
    let promoted = parent.promote(&child);
    crate::testing::heal(&delivered);
    let promoted = promoted.expect("the promotion happened");
    assert_eq!(promoted.manifest.generation, 2);
    assert_eq!(parent.list().unwrap(), [1, 2]);
    let unmarked = &promoted.recovery[0].error;
    assert_eq!(unmarked.errno, Errno::Eio);
    assert!(
      unmarked.message.contains("generation 2 is promoted"),
      "{unmarked:?}"
    );
  }
  #[test]
  fn a_linked_promotion_keeps_child_delivery_until_durability_is_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let parent = store.manifests("parent").unwrap();
    let first = Manifest {
      format: Manifest::FORMAT,
      generation: 1,
      ..Manifest::default()
    };
    parent.commit(None, first.clone()).unwrap();
    let child = parent.fork("child").unwrap();
    let outbox: Vec<_> = (1..=2)
      .map(|sequence| OutboxEntry {
        sequence,
        tool: "publish".into(),
        arguments: pocket_abi::Json::null(),
        receipt: pocket_abi::Json::null(),
        key: None,
      })
      .collect();
    let second = Manifest {
      generation: 2,
      outbox,
      ..first
    };
    child.commit(Some(1), second.clone()).unwrap();
    let before = child.undelivered().wait().unwrap();
    let incarnation = child.incarnation_id().unwrap();
    let keys: Vec<_> = before
      .iter()
      .map(|(generation, entry)| delivery_key("child", &incarnation, *generation, entry))
      .collect();
    let generations = parent.generations_dir();
    crate::testing::fail(&generations);
    let error = parent.promote(&child).unwrap_err();
    crate::testing::heal(&generations);
    let outcome = error.transaction.unwrap();
    assert!(matches!(*outcome, TransactionOutcome::Linked { .. }));
    assert_eq!(outcome.context(), "parent");
    assert_eq!(outcome.generation(), 2);
    assert_eq!(outcome.recovery().len(), 3);
    assert_eq!(outcome.recovery()[0].action, RecoveryAction::SyncGeneration);
    for (issue, sequence) in outcome.recovery()[1..].iter().zip(1..=2) {
      assert_eq!(
        issue.action,
        RecoveryAction::MarkChildOutbox {
          context: "child".into(),
          generation: 2,
          sequence
        }
      );
      assert!(!child.delivered_path(2, sequence).exists());
    }
    assert_eq!(child.undelivered().wait().unwrap(), before);
    crate::testing::fail(&generations);
    let unconfirmed = parent.confirm(2).wait().unwrap_err();
    crate::testing::heal(&generations);
    assert!(matches!(
      *unconfirmed.transaction.unwrap(),
      TransactionOutcome::Linked { generation: 2, .. }
    ));
    assert_eq!(child.undelivered().wait().unwrap(), before);
    parent.confirm(2).wait().unwrap();
    assert_eq!(parent.list().unwrap(), [1, 2]);
    for sequence in 1..=2 {
      child.delivered(2, sequence).wait().unwrap();
    }
    assert_eq!(
      child.undelivered().wait().unwrap(),
      Vec::<(u64, OutboxEntry)>::new()
    );
    let inherited: Vec<_> = parent
      .undelivered()
      .wait()
      .unwrap()
      .into_iter()
      .map(|(_, entry)| entry.key.unwrap())
      .collect();
    assert_eq!(inherited, keys);
    let retry = parent.promote(&child).unwrap_err();
    assert_eq!(retry.errno, Errno::Estale);
    assert!(retry.transaction.is_none());
    assert_eq!(parent.list().unwrap(), [1, 2]);
  }

  #[test]
  fn a_context_another_store_deleted_is_created_again() {
    let dir = tempfile::tempdir().unwrap();
    let host = DirStore::open(dir.path()).unwrap();
    let admin = DirStore::open(dir.path()).unwrap();
    drop(host.manifests("alice").unwrap());
    admin.manifests("alice").unwrap().delete().unwrap();

    let log = host.manifests("alice").unwrap();
    let first = Manifest {
      format: Manifest::FORMAT,
      generation: 1,
      ..Manifest::default()
    };
    log.commit(None, first).unwrap();
    assert_eq!(log.list().unwrap(), [1]);
    assert_ne!(log.incarnation_id().unwrap(), "");
    assert_eq!(admin.manifests("alice").unwrap().list().unwrap(), [1]);
  }

  /// A log with generations 1 to 3, the first holding an effect that a
  /// prune to the last two moves into generation 2.
  fn three_generations(store: &DirStore, context: &str) -> DirManifests {
    let log = store.manifests(context).unwrap();
    let generation = |generation, effects| Manifest {
      format: Manifest::FORMAT,
      generation,
      effects,
      ..Manifest::default()
    };
    let effect = EffectRecord {
      opcode: 1,
      name: "fetch".into(),
      effect: pocket_abi::Effect::Immediate { idempotent: false },
      tool: None,
      arguments: None,
      count: 1,
    };
    log.commit(None, generation(1, vec![effect])).unwrap();
    log.commit(Some(1), generation(2, Vec::new())).unwrap();
    log.commit(Some(2), generation(3, Vec::new())).unwrap();
    log
  }

  /// Rewrites generation `generation` of `log` with `change` made to its
  /// JSON, as a newer version might have written it.
  fn rewrite(
    log: &DirManifests,
    generation: u64,
    change: impl FnOnce(&mut Value),
  ) -> PathBuf {
    let path = log.generation_path(generation);
    let mut value: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    change(&mut value);
    fs::write(&path, serde_json::to_vec_pretty(&value).unwrap()).unwrap();
    path
  }

  #[test]
  fn a_prune_keeps_the_fields_a_newer_version_wrote_in_what_it_rewrites() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let log = three_generations(&store, "agent");
    let path = rewrite(&log, 2, |value| {
      value["futureAttestation"] = serde_json::json!({"signer": "host-7"});
    });

    assert_eq!(log.prune(Retention::last(2)).unwrap(), [1]);
    let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(
      after["futureAttestation"],
      serde_json::json!({"signer": "host-7"})
    );
    assert_eq!(log.read(2).unwrap().unwrap().effects.len(), 1);
  }

  #[test]
  fn a_prune_rewrites_what_an_earlier_version_of_this_format_wrote() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let log = three_generations(&store, "agent");
    let path = rewrite(&log, 2, |value| {
      let mut effect = serde_json::to_value(EffectRecord {
        opcode: 1,
        name: "call".into(),
        effect: pocket_abi::Effect::Immediate { idempotent: false },
        tool: Some("search".into()),
        arguments: None,
        count: 1,
      })
      .unwrap();
      effect["input"] = serde_json::json!({"q": "kept whole before"});
      value["effects"] = serde_json::json!([effect]);
    });
    assert_eq!(log.prune(Retention::last(2)).unwrap(), [1]);
    let effects = log.read(2).unwrap().unwrap().effects;
    assert_eq!(effects.len(), 2, "{effects:?}");
    // The effect record's old `input` is gone from what's written.
    let after: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert!(after["effects"][1].get("input").is_none(), "{after}");
  }

  #[test]
  fn bytes_an_earlier_version_wrote_as_numbers_read_as_base64_and_nothing_else_does() {
    let read = |request: Value| {
      let manifest = serde_json::json!({
        "format": 2, "generation": 1, "mounts": [], "outbox": [], "effects": [],
        "held": [{"pid": 1, "call": 1, "ticket": 1, "request": request}],
      });
      match record::from_value::<Manifest>(Path::new("m"), manifest).unwrap() {
        Read::Current(record) => record,
        Read::Newer(_) => unreachable!("format 2 is current"),
      }
    };
    let old = read(
      serde_json::json!({"op": "write", "fd": 3, "offset": null, "data": [1, 2, 255]}),
    );
    assert!(old.unknown().is_empty(), "{:?}", old.unknown());
    assert_eq!(
      serde_json::from_slice::<Value>(&old.encode()).unwrap()["held"][0]["request"]["data"],
      "AQL/"
    );
    let unknown =
      read(serde_json::json!({"op": "write", "fd": 3, "data": [1, 2, 255], "later": 1}));
    assert_eq!(unknown.unknown(), [serde_json::json!(1)]);
    // An array of numbers anywhere else is what it was.
    let elsewhere = read(
      serde_json::json!({"op": "call", "name": "t", "arguments": [1, 2], "later": [3]}),
    );
    assert_eq!(elsewhere.unknown(), [serde_json::json!([3])]);
  }

  #[test]
  fn a_collection_keeps_what_a_newer_generation_names_and_goes_on() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let kept = put(&store, b"named only by a newer format").unwrap();
    let held = put(&store, b"named only by a field this version lacks").unwrap();
    let garbage = put(&store, b"named by nothing").unwrap();
    let newer = three_generations(&store, "newer");
    rewrite(&newer, 3, |value| {
      value["format"] = (Manifest::FORMAT + 1).into();
      value["snapshots"] = serde_json::json!([{ "tree": kept }]);
    });
    let extended = three_generations(&store, "extended");
    rewrite(&extended, 2, |value| {
      value["attachments"] = serde_json::json!([held]);
    });
    three_generations(&store, "current");

    let collected = store.collect_with_grace(Duration::ZERO).unwrap();
    assert_eq!(collected.newer, ["extended", "newer"]);
    assert_eq!(collected.removed, 1);
    assert!(store.object(&kept).exists());
    assert!(store.object(&held).exists());
    assert!(!store.object(&garbage).exists());
  }

  #[test]
  fn a_failed_delivery_sync_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let store = DirStore::open(dir.path()).unwrap();
    let manifests = store.manifests("context").unwrap();
    let delivered = manifests.dir.join("delivered");
    crate::testing::fail(&delivered);
    let result = match manifests.delivered(1, 1) {
      Op::Ready(result) => result,
      Op::Later(_) => unreachable!("DirManifests is synchronous"),
    };
    crate::testing::heal(&delivered);
    assert_eq!(result.unwrap_err().errno, Errno::Eio);
  }
}
