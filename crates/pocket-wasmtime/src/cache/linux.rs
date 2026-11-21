use std::fmt::Write as _;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::io::{Read as _, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rustix::fs::{self, AtFlags, FileType, Mode, OFlags, Stat};
use rustix::process::geteuid;
use sha2::{Digest, Sha256};
use wasmtime::{Engine, Module};

const MAGIC: &[u8; 8] = b"PKTLIB01";

struct Feed(Sha256);

impl Hasher for Feed {
  fn finish(&self) -> u64 {
    0
  }

  fn write(&mut self, bytes: &[u8]) {
    self.0.update(bytes);
  }
}

fn entry(engine: &Engine, digest: &[u8; 32]) -> PathBuf {
  let mut feed = Feed(Sha256::new());
  feed.write(digest);
  engine.precompile_compatibility_hash().hash(&mut feed);
  let name = feed
    .0
    .finalize()
    .iter()
    .fold(String::with_capacity(64), |mut hex, byte| {
      let _ = write!(hex, "{byte:02x}");
      hex
    });
  PathBuf::from(format!("{name}.cwasm"))
}

fn owned(metadata: &Stat) -> bool {
  metadata.st_uid == geteuid().as_raw() && metadata.st_mode & 0o022 == 0
}

struct Directory(File);

struct Entry(File);

impl Directory {
  fn open(path: &Path) -> Option<Self> {
    if path.as_os_str().is_empty() {
      return None;
    }
    let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::DIRECTORY;
    let mut dir = File::from(
      fs::open(
        if path.is_absolute() { "/" } else { "." },
        flags,
        Mode::empty(),
      )
      .ok()?,
    );
    for component in path.components() {
      let metadata = fs::fstat(&dir).ok()?;
      if (metadata.st_uid != 0 && metadata.st_uid != geteuid().as_raw())
        || metadata.st_mode & 0o022 != 0
      {
        return None;
      }
      match component {
        Component::RootDir | Component::CurDir => {}
        Component::Normal(name) => {
          dir = File::from(fs::openat(&dir, name, flags, Mode::empty()).ok()?);
        }
        _ => return None,
      }
    }
    owned(&fs::fstat(&dir).ok()?).then_some(Self(dir))
  }

  fn read(&self, name: &Path) -> Option<Entry> {
    let file = File::from(
      fs::openat(
        &self.0,
        name,
        OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::NONBLOCK,
        Mode::empty(),
      )
      .ok()?,
    );
    let metadata = fs::fstat(&file).ok()?;
    (owned(&metadata)
      && FileType::from_raw_mode(metadata.st_mode) == FileType::RegularFile)
      .then_some(Entry(file))
  }

  fn create(&self, name: &Path) -> std::io::Result<File> {
    Ok(File::from(fs::openat(
      &self.0,
      name,
      OFlags::WRONLY | OFlags::CLOEXEC | OFlags::NOFOLLOW | OFlags::CREATE | OFlags::EXCL,
      Mode::RUSR | Mode::WUSR,
    )?))
  }
}

#[allow(
  unsafe_code,
  reason = "Entry holds an owner-validated regular file opened under a trusted directory"
)]
fn load(engine: &Engine, mut file: Entry) -> Option<Module> {
  let mut bytes = Vec::new();
  file.0.read_to_end(&mut bytes).ok()?;
  let (digest, artifact) = bytes.strip_prefix(MAGIC)?.split_first_chunk::<32>()?;
  if Sha256::digest(artifact).as_slice() != digest {
    return None;
  }
  // SAFETY: the directory is the embedder's and writable only by its owner,
  // the name binds the entry to this library and engine, and the digest
  // shows it is the whole artifact `save` wrote.
  unsafe { Module::deserialize(engine, artifact) }.ok()
}

fn save(dir: &Directory, path: &Path, module: &Module) {
  static NEXT: AtomicU64 = AtomicU64::new(0);
  let Ok(artifact) = module.serialize() else {
    return;
  };
  let mut bytes = Vec::with_capacity(MAGIC.len() + 32 + artifact.len());
  bytes.extend_from_slice(MAGIC);
  bytes.extend_from_slice(&Sha256::digest(&artifact));
  bytes.extend_from_slice(&artifact);
  let temporary = path.with_extension(format!(
    "{}.{}.tmp",
    std::process::id(),
    NEXT.fetch_add(1, Ordering::Relaxed)
  ));
  let Ok(mut file) = dir.create(&temporary) else {
    return;
  };
  if file.write_all(&bytes).is_err()
    || fs::renameat(&dir.0, &temporary, &dir.0, path).is_err()
  {
    let _ = fs::unlinkat(&dir.0, &temporary, AtFlags::empty());
  }
}

pub(super) fn compiled(
  dir: &Path,
  engine: &Engine,
  digest: &[u8; 32],
  compile: impl FnOnce() -> wasmtime::Result<Module>,
) -> wasmtime::Result<Module> {
  let Some(dir) = Directory::open(dir) else {
    return compile();
  };
  let path = entry(engine, digest);
  if let Some(module) = dir.read(&path).and_then(|file| load(engine, file)) {
    return Ok(module);
  }
  let module = compile()?;
  save(&dir, &path, &module);
  Ok(module)
}

#[cfg(test)]
mod tests {
  use std::cell::Cell;
  use std::os::unix::fs::{PermissionsExt, symlink};

  use super::*;

  const EMPTY: &[u8] = b"\0asm\x01\0\0\0";
  const DIGEST: [u8; 32] = [7; 32];

  fn fueled() -> Engine {
    let mut config = wasmtime::Config::new();
    config.consume_fuel(true);
    Engine::new(&config).expect("engine")
  }

  fn counting<'a>(
    engine: &'a Engine,
    count: &'a Cell<u32>,
  ) -> impl FnOnce() -> wasmtime::Result<Module> + 'a {
    move || {
      count.set(count.get() + 1);
      Module::new(engine, EMPTY)
    }
  }

  struct Cache(tempfile::TempDir);

  impl Cache {
    fn path(&self) -> &Path {
      Path::new(self.0.path().file_name().expect("relative directory"))
    }
  }

  fn cache() -> Cache {
    Cache(tempfile::tempdir_in(".").expect("tempdir"))
  }

  #[test]
  fn a_compiled_library_loads_from_the_cache() {
    let dir = cache();
    let engine = fueled();
    let count = Cell::new(0);
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("first");
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("second");
    assert_eq!(count.get(), 1);
    assert_eq!(std::fs::read_dir(dir.path()).expect("entries").count(), 1);
  }

  #[test]
  fn a_corrupt_entry_is_compiled_again_and_replaced() {
    let dir = cache();
    let engine = fueled();
    let count = Cell::new(0);
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("first");
    let path = dir.path().join(entry(&engine, &DIGEST));
    let mut bytes = std::fs::read(&path).expect("entry");
    let last = bytes.len() - 1;
    bytes[last] ^= 1;
    std::fs::write(&path, &bytes).expect("corrupt");
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("again");
    assert_eq!(count.get(), 2);
    assert!(
      load(
        &engine,
        Directory::open(dir.path())
          .expect("trusted directory")
          .read(&entry(&engine, &DIGEST))
          .expect("trusted file")
      )
      .is_some()
    );
  }

  #[test]
  fn an_entry_from_another_engine_configuration_is_compiled_again() {
    let dir = cache();
    let engine = fueled();
    let other = Engine::default();
    let count = Cell::new(0);
    save(
      &Directory::open(dir.path()).expect("trusted directory"),
      &entry(&engine, &DIGEST),
      &Module::new(&other, EMPTY).expect("other"),
    );
    assert!(
      load(
        &engine,
        Directory::open(dir.path())
          .expect("trusted directory")
          .read(&entry(&engine, &DIGEST))
          .expect("trusted file")
      )
      .is_none()
    );
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("compiled");
    assert_eq!(count.get(), 1);
    assert!(
      load(
        &engine,
        Directory::open(dir.path())
          .expect("trusted directory")
          .read(&entry(&engine, &DIGEST))
          .expect("trusted file")
      )
      .is_some()
    );
  }

  #[test]
  fn engines_with_other_settings_use_other_entries() {
    assert_ne!(
      entry(&fueled(), &DIGEST),
      entry(&Engine::default(), &DIGEST)
    );
  }

  #[test]
  fn a_directory_others_can_write_is_not_used() {
    let dir = cache();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o777))
      .expect("chmod");
    let engine = fueled();
    let count = Cell::new(0);
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("first");
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("second");
    assert_eq!(count.get(), 2);
    assert_eq!(std::fs::read_dir(dir.path()).expect("entries").count(), 0);
  }

  #[test]
  fn foreign_ownership_is_rejected_for_opened_objects() {
    let dir = cache();
    let file = File::open(dir.path()).expect("directory");
    let mut metadata = fs::fstat(&file).expect("metadata");
    assert!(owned(&metadata));
    metadata.st_uid = geteuid().as_raw().wrapping_add(1);
    assert!(!owned(&metadata));
    let foreign = File::open("/usr").expect("system directory");
    let metadata = fs::fstat(&foreign).expect("metadata");
    if metadata.st_uid != geteuid().as_raw() {
      assert!(!owned(&metadata));
      assert!(Directory::open(Path::new("/usr")).is_none());
    }
    let foreign = File::open("/usr/bin/env").expect("system executable");
    let metadata = fs::fstat(&foreign).expect("metadata");
    if metadata.st_uid != geteuid().as_raw() {
      assert!(!owned(&metadata));
      assert!(
        Directory(File::open("/usr/bin").expect("system directory"))
          .read(Path::new("env"))
          .is_none()
      );
    }
  }

  #[test]
  fn a_symlink_directory_is_not_used() {
    let parent = cache();
    let dir = cache();
    let alias = parent.path().join("alias");
    symlink(std::fs::canonicalize(dir.path()).expect("target"), &alias).expect("link");
    let engine = fueled();
    let count = Cell::new(0);
    compiled(&alias, &engine, &DIGEST, counting(&engine, &count)).expect("first");
    compiled(&alias, &engine, &DIGEST, counting(&engine, &count)).expect("second");
    assert_eq!(count.get(), 2);
    assert_eq!(std::fs::read_dir(dir.path()).expect("entries").count(), 0);
  }

  #[test]
  fn a_symlink_entry_is_recompiled_without_following_it() {
    let dir = cache();
    let engine = fueled();
    let count = Cell::new(0);
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("first");
    let path = dir.path().join(entry(&engine, &DIGEST));
    let target = dir.path().join("original");
    std::fs::rename(&path, &target).expect("move");
    let original = std::fs::read(&target).expect("original");
    symlink("original", &path).expect("link");
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("again");
    assert_eq!(count.get(), 2);
    assert!(!std::fs::symlink_metadata(path).expect("entry").is_symlink());
    assert_eq!(std::fs::read(target).expect("target"), original);
  }

  #[test]
  fn writable_entries_are_recompiled_with_private_permissions() {
    for mode in [0o620, 0o602] {
      let dir = cache();
      let engine = fueled();
      let count = Cell::new(0);
      compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("first");
      let path = dir.path().join(entry(&engine, &DIGEST));
      std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode))
        .expect("chmod");
      compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("again");
      assert_eq!(count.get(), 2);
      assert_eq!(
        std::fs::metadata(path).expect("entry").permissions().mode() & 0o777,
        0o600
      );
    }
  }

  #[test]
  fn writable_ancestors_are_not_used() {
    for mode in [0o770, 0o707, 0o1777] {
      let parent = cache();
      let dir = parent.path().join("cache");
      std::fs::create_dir(&dir).expect("directory");
      std::fs::set_permissions(parent.path(), std::fs::Permissions::from_mode(mode))
        .expect("chmod");
      let engine = fueled();
      let count = Cell::new(0);
      compiled(&dir, &engine, &DIGEST, counting(&engine, &count)).expect("first");
      compiled(&dir, &engine, &DIGEST, counting(&engine, &count)).expect("second");
      assert_eq!(count.get(), 2);
      assert_eq!(std::fs::read_dir(dir).expect("entries").count(), 0);
    }
  }

  #[test]
  fn symlink_ancestors_and_parent_components_are_not_used() {
    let parent = cache();
    let dir = parent.path().join("cache");
    std::fs::create_dir(&dir).expect("directory");
    let alias = parent.path().join("alias");
    symlink(
      std::fs::canonicalize(parent.path()).expect("target"),
      &alias,
    )
    .expect("link");
    assert!(Directory::open(&alias.join("cache")).is_none());
    assert!(Directory::open(&dir.join("..").join("cache")).is_none());
    assert!(Directory::open(Path::new("")).is_none());
  }

  #[test]
  fn directory_replacement_does_not_redirect_writes() {
    let parent = cache();
    let path = parent.path().join("cache");
    let moved = parent.path().join("moved");
    std::fs::create_dir(&path).expect("directory");
    let engine = fueled();
    compiled(&path, &engine, &DIGEST, || {
      std::fs::rename(&path, &moved).expect("move");
      std::fs::create_dir(&path).expect("replacement");
      std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o777))
        .expect("chmod");
      Module::new(&engine, EMPTY)
    })
    .expect("compiled");
    assert_eq!(std::fs::read_dir(&path).expect("replacement").count(), 0);
    assert!(moved.join(entry(&engine, &DIGEST)).is_file());
  }

  #[test]
  fn entry_replacement_does_not_change_opened_bytes() {
    let dir = cache();
    let engine = fueled();
    let count = Cell::new(0);
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("first");
    let name = entry(&engine, &DIGEST);
    let opened = Directory::open(dir.path())
      .expect("directory")
      .read(&name)
      .expect("entry");
    std::fs::rename(dir.path().join(&name), dir.path().join("moved")).expect("move");
    std::fs::write(dir.path().join(&name), b"untrusted replacement")
      .expect("replacement");
    assert!(load(&engine, opened).is_some());
    assert_eq!(count.get(), 1);
  }

  #[test]
  fn special_entries_are_recompiled_without_blocking() {
    let dir = cache();
    let engine = fueled();
    let count = Cell::new(0);
    let name = entry(&engine, &DIGEST);
    let directory = Directory::open(dir.path()).expect("directory");
    fs::mknodat(
      &directory.0,
      &name,
      FileType::Fifo,
      Mode::RUSR | Mode::WUSR,
      0,
    )
    .expect("fifo");
    assert!(directory.read(&name).is_none());
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("compiled");
    assert_eq!(count.get(), 1);
    assert!(dir.path().join(&name).is_file());
    std::fs::remove_file(dir.path().join(&name)).expect("remove");
    std::fs::create_dir(dir.path().join(&name)).expect("entry directory");
    assert!(directory.read(&name).is_none());
    compiled(dir.path(), &engine, &DIGEST, counting(&engine, &count)).expect("fallback");
    assert_eq!(count.get(), 2);
  }

  #[test]
  fn absolute_paths_require_trusted_ancestors() {
    let dir = cache();
    let path = std::fs::canonicalize(dir.path()).expect("absolute path");
    let trusted = path.ancestors().all(|ancestor| {
      let metadata =
        fs::fstat(File::open(ancestor).expect("ancestor")).expect("metadata");
      (metadata.st_uid == 0 || metadata.st_uid == geteuid().as_raw())
        && metadata.st_mode & 0o022 == 0
    });
    let engine = fueled();
    let count = Cell::new(0);
    compiled(&path, &engine, &DIGEST, counting(&engine, &count)).expect("first");
    compiled(&path, &engine, &DIGEST, counting(&engine, &count)).expect("second");
    assert_eq!(count.get(), if trusted { 1 } else { 2 });
  }

  #[test]
  fn directory_replacement_does_not_redirect_reads() {
    let parent = cache();
    let path = parent.path().join("cache");
    let moved = parent.path().join("moved");
    std::fs::create_dir(&path).expect("directory");
    let engine = fueled();
    let count = Cell::new(0);
    compiled(&path, &engine, &DIGEST, counting(&engine, &count)).expect("first");
    let directory = Directory::open(&path).expect("directory");
    std::fs::rename(&path, &moved).expect("move");
    std::fs::create_dir(&path).expect("replacement");
    let name = entry(&engine, &DIGEST);
    std::fs::write(path.join(&name), b"untrusted replacement").expect("replacement");
    assert!(load(&engine, directory.read(&name).expect("original entry")).is_some());
    assert_eq!(count.get(), 1);
  }
}
