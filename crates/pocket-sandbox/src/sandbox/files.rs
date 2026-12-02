use super::{Inner, MAX_FDS, OpenFile, Shared, Target};
use crate::EffectRecord;
use crate::pipe::{End, Side};
use crate::vfs::Loc;
use pocket_abi::{
  AccessMode, AttrTarget, Effect, Errno, Fd, Kind, Metadata, OWNER, OpenFlags,
  READDIR_PAGE, RemoveKind, RenameMode, Reply, Request, SysError, SysResult, Timestamp,
  Whence, lock,
};
use pocket_contracts::{VmBuffer, VmBytes};
use pocket_vfs::{Attr, FILE_READ_CHUNK, Replaced};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

/// The most one `Read` returns, so that the length a guest asks for doesn't
/// decide how much the host allocates. A read may return less than asked
/// anyway, and a guest that wants more reads again.
pub(crate) const MAX_READ: u32 = FILE_READ_CHUNK;

impl Inner {
  pub(super) fn unlocked(&self) -> SysResult<()> {
    for file in self.state().fds.values() {
      if lock(file).locks.as_ref().is_some_and(|locks| locks.held()) {
        return Err(SysError::new(Errno::Ebusy, "open files hold locks"));
      }
    }
    Ok(())
  }

  pub(super) fn lock_file(
    &self,
    fd: Fd,
    kind: Option<pocket_abi::LockKind>,
    range: Option<(u64, u64)>,
  ) -> SysResult<Reply> {
    let file = self.file(fd)?;
    let mut file = lock(&file);
    let Target::Node(loc) = file.target else {
      return Err(SysError::invalid("only files can be locked"));
    };
    if let Some(kind) = kind {
      if (kind == pocket_abi::LockKind::Shared && !file.flags.read)
        || (kind == pocket_abi::LockKind::Exclusive
          && !(file.flags.write || file.flags.append))
      {
        return Err(SysError::bad_fd(fd));
      }
      if file.locks.is_none() {
        file.locks = Some(self.world.vfs.fs(loc).lock_handle(loc.node)?);
      }
      file.locks.as_mut().expect("lock owner").lock(kind, range)?;
    } else if let Some(locks) = &mut file.locks {
      locks.unlock(range)?;
    }
    Ok(Reply::Unit)
  }

  pub(super) fn base(&self, at: Option<Fd>) -> SysResult<Loc> {
    let state = self.state();
    match at {
      None => Ok(state.cwd),
      Some(fd) => {
        match lock(state.fds.get(&fd).ok_or_else(|| SysError::bad_fd(fd))?).target {
          Target::Node(loc) => Ok(loc),
          _ => Err(SysError::not_directory(fd)),
        }
      }
    }
  }

  pub(super) fn file(&self, fd: Fd) -> SysResult<Shared<OpenFile>> {
    self
      .state()
      .fds
      .get(&fd)
      .cloned()
      .ok_or_else(|| SysError::bad_fd(fd))
  }

  pub(super) fn target(&self, fd: Fd) -> SysResult<Target> {
    let file = self.file(fd)?;
    let target = lock(&file).target.clone();
    Ok(target)
  }

  /// Records `effect`, admitted for `request`, if it's `Immediate`: the
  /// other classes need no record (see [`EffectRecord`]). Before the effect
  /// acts, a record the budget has no room for refuses it with `EAGAIN`.
  pub(super) fn record(&self, request: &Request, effect: Effect) -> SysResult<()> {
    self.keep_record(request, effect, true)
  }

  fn keep_record(
    &self,
    request: &Request,
    effect: Effect,
    refuse: bool,
  ) -> SysResult<()> {
    if !matches!(effect, Effect::Immediate { .. }) {
      return Ok(());
    }
    // Digesting the arguments can take a while, so it's done unlocked.
    let record = EffectRecord::new(request, effect);
    self
      .common()
      .record_effect(record, &self.world.budget, refuse)
  }

  /// Room in the sandbox's budget for the record of `request`, a write that
  /// may reach a mount whose writes are `Immediate` effects, taken before
  /// it acts: past the limit the write is refused with `EAGAIN` rather than
  /// make the effect log grow past it. `loc` is where it writes, if that's
  /// known before it acts. A write that can't reach such a mount needs no
  /// room.
  pub(super) fn record_room(
    &self,
    request: &Request,
    loc: Option<Loc>,
  ) -> SysResult<Option<VmBuffer<EffectRecord>>> {
    let effect = match loc {
      Some(loc) => match self.world.vfs.caps(loc).write_effect() {
        Some(effect @ Effect::Immediate { .. }) => effect,
        _ => return Ok(None),
      },
      None if self.world.vfs.writes_effects() => Effect::Immediate { idempotent: false },
      None => return Ok(None),
    };
    let record = EffectRecord::new(request, effect);
    VmBuffer::new(&self.world.budget, record)
      .map(Some)
      .map_err(super::effects::log_full)
  }

  /// Notes that `request` wrote to `loc`, recording its effect, if that's
  /// `Immediate`, in `room`, the room [`record_room`](Self::record_room)
  /// took for it.
  pub(super) fn wrote(
    &self,
    request: &Request,
    loc: Loc,
    room: Option<VmBuffer<EffectRecord>>,
  ) {
    if !self.world.vfs.caps(loc).is_transient() {
      super::writeback::update_bytes(&self.world.dirty_bytes, |bytes| {
        bytes.saturating_add(1)
      });
    }
    match (self.world.vfs.caps(loc).write_effect(), room) {
      (Some(effect @ Effect::Immediate { .. }), Some(mut room)) => {
        room.update(|record| record.effect = effect);
        self.common().keep_effect(room);
      }
      // The write has happened, so its record is kept whatever the budget.
      (Some(effect), None) => {
        let _ = self.keep_record(request, effect, false);
      }
      _ => {}
    }
  }

  pub(super) fn unique(&self) -> SysResult<u64> {
    self.common().next_sequence()
  }

  /// Fails with `EMFILE` unless the table has room for `count` more fds.
  pub(super) fn room(&self, count: usize) -> SysResult<()> {
    if self.state().fds.len().saturating_add(count) > MAX_FDS {
      return Err(too_many_files());
    }
    Ok(())
  }

  /// Puts `file` at `at`, replacing what was there, or at the lowest free fd.
  /// Fails with `EMFILE` when that would take the table past [`MAX_FDS`].
  pub(super) fn allocate(&self, file: Shared<OpenFile>, at: Option<Fd>) -> SysResult<Fd> {
    let mut state = self.state();
    let fd = at.unwrap_or_else(|| lowest_free(&state.fds));
    if state.fds.len() >= MAX_FDS && !state.fds.contains_key(&fd) {
      return Err(too_many_files());
    }
    state.fds.insert(fd, file);
    Ok(fd)
  }

  /// Drops `fds` from the table, as a failed call undoes its allocations.
  pub(super) fn close_all(&self, fds: &[Fd]) {
    let mut state = self.state();
    for fd in fds {
      state.fds.remove(fd);
    }
  }

  /// Reads the whole of `loc`, failing with `EFBIG` as soon as it holds more
  /// than `max` bytes, however big its reported `size` said it was.
  pub(super) async fn read_up_to(
    &self,
    loc: Loc,
    size: u64,
    max: usize,
  ) -> SysResult<Vec<u8>> {
    let fs = self.world.vfs.fs(loc);
    // The reported size is only a hint: a mount can report anything, such as
    // a sparse host file of many terabytes.
    let hint = size.min(u64::from(FILE_READ_CHUNK));
    let mut bytes = Vec::with_capacity(usize::try_from(hint).unwrap_or_default());
    loop {
      let chunk = fs
        .read(loc.node, bytes.len() as u64, FILE_READ_CHUNK)
        .await?;
      if chunk.is_empty() {
        return Ok(bytes);
      }
      if bytes.len().saturating_add(chunk.len()) > max {
        return Err(SysError::new(
          Errno::Efbig,
          format!("the file is larger than {max} bytes"),
        ));
      }
      bytes.extend_from_slice(&chunk);
    }
  }

  /// Writes all of `data` at `offset`. The mount holds `data`, charged, until
  /// it has written it.
  pub(super) async fn write_all(
    &self,
    loc: Loc,
    offset: u64,
    data: VmBytes,
  ) -> SysResult<u64> {
    let length = data.len() as u64;
    let written = self.world.vfs.fs(loc).write(loc.node, offset, data).await?;
    if written != length {
      return Err(SysError::io(format!(
        "short write: {written} of {length} bytes"
      )));
    }
    Ok(written)
  }

  /// Appends all of `data` in one step, returning the offset it starts at.
  pub(super) async fn append(&self, loc: Loc, data: VmBytes) -> SysResult<u64> {
    self.world.vfs.fs(loc).append(loc.node, data).await
  }

  /// Opens or creates the node at `path` from `base`, as `flags` say, and
  /// returns it with the directory and name it was found under, if it had
  /// one.
  pub(super) async fn open_node(
    &self,
    base: Loc,
    path: &str,
    flags: OpenFlags,
    mode: u32,
  ) -> SysResult<(Loc, Option<(Loc, String)>)> {
    let follow = !(flags.no_follow || flags.create && flags.exclusive);
    let walk = self.world.vfs.walk(base, path, follow).await?;
    let name = walk
      .entry(path)
      .ok()
      .map(|name| (walk.dir, name.to_owned()));
    let writes = flags.write || flags.append || flags.truncate;
    let loc = match walk.target {
      Some(loc) => {
        if flags.create && flags.exclusive {
          return Err(SysError::exists(path));
        }
        match self.world.vfs.kind(loc).await? {
          Kind::Directory if writes => return Err(SysError::is_directory(path)),
          Kind::Symlink => {
            return Err(SysError::new(
              Errno::Eloop,
              format!("{path}: is a symbolic link"),
            ));
          }
          kind if flags.directory && kind != Kind::Directory => {
            return Err(SysError::not_directory(path));
          }
          _ => loc,
        }
      }
      None if flags.create => {
        self.world.vfs.writable(walk.dir, path)?;
        let umask = self.state().umask;
        let node = self
          .world
          .vfs
          .fs(walk.dir)
          .create(
            walk.dir.node,
            walk.entry(path)?,
            Kind::File,
            mode & !umask,
            flags.exclusive,
          )
          .await?;
        Loc {
          mount: walk.dir.mount,
          node,
        }
      }
      None => return Err(SysError::not_found(path)),
    };

    if writes {
      self.world.vfs.writable(loc, path)?;
    }
    Ok((loc, name))
  }

  pub(super) async fn truncate_open(&self, loc: Loc, flags: OpenFlags) -> SysResult<()> {
    if flags.truncate && (flags.write || flags.append) {
      self
        .world
        .vfs
        .fs(loc)
        .setattr(
          loc.node,
          Attr {
            size: Some(0),
            ..Attr::default()
          },
        )
        .await?;
    }
    Ok(())
  }

  pub(super) async fn atomic_write(
    &self,
    base: Loc,
    path: &str,
    data: VmBytes,
    mode: u32,
  ) -> SysResult<Loc> {
    let walk = self.world.vfs.walk(base, path, true).await?;
    let name = walk.entry(path)?.to_owned();
    let dir = walk.dir;
    self.world.vfs.writable(dir, path)?;
    let mode = match walk.target {
      Some(existing) => {
        let metadata = self.world.vfs.stat(existing).await?;
        if metadata.kind == Kind::Directory {
          return Err(SysError::is_directory(path));
        }
        metadata.mode
      }
      None => mode & !self.state().umask,
    };

    let fs = self.world.vfs.fs(dir);
    let data = match fs.replace(dir.node, &name, data, mode).await? {
      Replaced::Done(_) => return Ok(dir),
      Replaced::Declined(data) => data,
    };
    let temporary = format!(".{name}.tick-{}", self.unique()?);
    let node = fs
      .create(dir.node, &temporary, Kind::File, mode, true)
      .await?;
    let staged = Loc {
      mount: dir.mount,
      node,
    };
    let outcome = match self.write_all(staged, 0, data).await {
      Ok(_) => {
        fs.rename(
          (dir.node, &temporary),
          (dir.node, &name),
          RenameMode::Replace,
        )
        .await
      }
      Err(error) => Err(error),
    };
    if let Err(error) = outcome {
      let _ = fs.unlink(dir.node, &temporary, RemoveKind::File).await;
      return Err(error);
    }
    Ok(dir)
  }

  /// Copies `source` to `to`, as a tree when `recursive`. A directory can't
  /// be copied into itself: that fails with `EINVAL` before anything is
  /// created.
  pub(super) async fn copy(
    &self,
    source: Loc,
    base: Loc,
    to: String,
    recursive: bool,
    no_replace: bool,
  ) -> SysResult<()> {
    // Where the source tree is, when a directory is copied: no directory
    // the copy writes into may be in it.
    let tree = if recursive && self.world.vfs.kind(source).await? == Kind::Directory {
      let tree = self.world.vfs.path_of(source).await?;
      self
        .reject_copy_into_self(&tree, base, &to, no_replace)
        .await?;
      Some(tree)
    } else {
      None
    };
    // Directories are walked with an explicit stack, so a deep tree costs
    // heap and not call stack. A directory's remaining entries stay behind as
    // a `Page` frame, so only one page of a large directory is held at once.
    let mut work = vec![Work::Node { source, to }];
    while let Some(item) = work.pop() {
      match item {
        Work::Node { source, to } => {
          let metadata = self.world.vfs.stat(source).await?;
          match metadata.kind {
            Kind::Directory if !recursive => return Err(SysError::is_directory(&to)),
            Kind::Directory => {
              match self.world.vfs.mkdir(base, &to, false, metadata.mode).await {
                Ok(_) => {}
                Err(error) if error.errno == Errno::Eexist && !no_replace => {
                  // An existing destination can be a symlink, here or
                  // anywhere below the top, that leads back into the tree.
                  let dir = self.world.vfs.directory(base, &to).await?;
                  if let Some(tree) = &tree
                    && self.world.vfs.path_of(dir).await?.starts_with(tree)
                  {
                    return Err(into_itself(&to));
                  }
                }
                Err(error) => return Err(error),
              }
              work.push(Work::Page {
                source,
                to,
                cursor: None,
              });
            }
            Kind::Symlink => {
              let target = self.world.vfs.fs(source).readlink(source.node).await?;
              self.world.vfs.symlink(base, &target, &to).await?;
            }
            _ => {
              self
                .copy_file(source, &metadata, base, &to, no_replace)
                .await?;
            }
          }
        }
        Work::Page { source, to, cursor } => {
          let (entries, next) =
            self.world.vfs.readdir(source, cursor, READDIR_PAGE).await?;
          if next.is_some() {
            work.push(Work::Page {
              source,
              to: to.clone(),
              cursor: next,
            });
          }
          for entry in entries {
            let node = self
              .world
              .vfs
              .fs(source)
              .lookup(source.node, &entry.name)
              .await?;
            work.push(Work::Node {
              source: Loc {
                mount: source.mount,
                node,
              },
              to: format!("{to}/{}", entry.name),
            });
          }
        }
      }
    }
    Ok(())
  }

  async fn copy_file(
    &self,
    source: Loc,
    metadata: &Metadata,
    base: Loc,
    to: &str,
    no_replace: bool,
  ) -> SysResult<()> {
    // The file goes across a chunk at a time, so the host holds one chunk
    // however big the file is. The first is read before the destination is
    // opened and truncated, and a destination that is the source itself
    // isn't written at all.
    let fs = self.world.vfs.fs(source);
    let chunk = fs.read(source.node, 0, FILE_READ_CHUNK).await?;
    let flags = OpenFlags {
      exclusive: no_replace,
      ..OpenFlags::create_truncate()
    };
    let (destination, entry) = self.open_node(base, to, flags, metadata.mode).await?;
    let existing = self.world.vfs.stat(destination).await?;
    if (existing.dev, existing.ino) == (metadata.dev, metadata.ino) {
      // Copying a file onto itself leaves it as it was.
    } else if existing.dev != metadata.dev && existing.size > 0 {
      // On another mount, the destination may still be the source: two
      // mounts can show one host directory, and nothing here can tell. So
      // the copy goes to a new file beside the destination, which then
      // replaces it, and the source is never truncated under the copy.
      match entry.filter(|(dir, _)| dir.mount == destination.mount) {
        Some((dir, name)) => {
          self
            .copy_beside(source, chunk, dir, &name, metadata)
            .await?;
        }
        // The destination is a mount's root, which can't be replaced.
        None => {
          return Err(SysError::new(
            Errno::Ebusy,
            format!("{to}: is a mount point"),
          ));
        }
      }
      return Ok(());
    } else {
      self.truncate_open(destination, flags).await?;
      self.copy_into(source, chunk, destination).await?;
    }
    self
      .world
      .vfs
      .fs(destination)
      .setattr(
        destination.node,
        Attr {
          mode: Some(metadata.mode),
          ..Attr::default()
        },
      )
      .await
  }

  /// Writes `source` to `destination` from the start, a chunk at a time,
  /// beginning with `chunk`, which the caller has read already.
  async fn copy_into(
    &self,
    source: Loc,
    mut chunk: Vec<u8>,
    destination: Loc,
  ) -> SysResult<()> {
    let fs = self.world.vfs.fs(source);
    let mut offset = 0;
    while !chunk.is_empty() {
      // Counted against the process while the destination writes it.
      let held = lock(&self.pending).calls.kept(chunk);
      offset += self.write_all(destination, offset, held).await?;
      chunk = fs.read(source.node, offset, FILE_READ_CHUNK).await?;
    }
    Ok(())
  }

  /// Copies `source` into a new file in `dir` and renames it over `name`, so
  /// the old `name` isn't touched until the whole copy is written. If the
  /// copy fails, the new file is removed and `name` stays as it was.
  async fn copy_beside(
    &self,
    source: Loc,
    chunk: Vec<u8>,
    dir: Loc,
    name: &str,
    metadata: &Metadata,
  ) -> SysResult<()> {
    static COPIES: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let copy = COPIES.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let temporary = format!(".{name}.copy-{copy}");
    let fs = self.world.vfs.fs(dir);
    let node = fs
      .create(dir.node, &temporary, Kind::File, metadata.mode, true)
      .await?;
    let written = self
      .copy_into(
        source,
        chunk,
        Loc {
          mount: dir.mount,
          node,
        },
      )
      .await;
    let renamed = match written {
      Ok(()) => {
        fs.rename(
          (dir.node, &temporary),
          (dir.node, name),
          RenameMode::Replace,
        )
        .await
      }
      Err(error) => Err(error),
    };
    if renamed.is_err() {
      let _ = fs.unlink(dir.node, &temporary, RemoveKind::File).await;
    }
    renamed
  }

  /// Fails with `EINVAL` if `to` is the directory at `tree` or something
  /// under it. Copying would create the destination inside the tree it's
  /// still listing and never finish. Unless `no_replace`, an existing `to`
  /// is copied into wherever it leads, so a final symlink is followed.
  async fn reject_copy_into_self(
    &self,
    tree: &[String],
    base: Loc,
    to: &str,
    no_replace: bool,
  ) -> SysResult<()> {
    let vfs = &self.world.vfs;
    let walk = vfs.walk(base, to, !no_replace).await?;
    let mut destination = vfs.path_of(walk.dir).await?;
    destination.extend(walk.name);
    if destination.starts_with(tree) {
      return Err(into_itself(to));
    }
    Ok(())
  }

  pub(super) async fn attr_target(
    &self,
    target: &AttrTarget,
  ) -> SysResult<(Loc, String)> {
    match target {
      AttrTarget::Path { path, follow } => {
        let base = self.base(path.at)?;
        Ok((
          self.world.vfs.resolve(base, &path.path, *follow).await?,
          path.path.clone(),
        ))
      }
      AttrTarget::Fd(fd) => match self.target(*fd)? {
        Target::Node(loc) => Ok((loc, fd.to_string())),
        _ => Err(SysError::invalid(format!("{fd}: not a file"))),
      },
    }
  }

  pub(super) async fn access(
    &self,
    loc: Loc,
    path: &str,
    mode: AccessMode,
  ) -> SysResult<()> {
    if mode.write {
      self.world.vfs.writable(loc, path)?;
    }
    let metadata = self.world.vfs.stat(loc).await?;
    let denied = (mode.read && metadata.mode & 0o444 == 0)
      || (mode.write && metadata.mode & 0o222 == 0)
      || (mode.execute && metadata.mode & 0o111 == 0);
    if denied {
      return Err(SysError::denied(format!("{path}: permission denied")));
    }
    Ok(())
  }

  pub(super) async fn read(
    &self,
    fd: Fd,
    offset: Option<u64>,
    len: u32,
  ) -> SysResult<Reply> {
    let len = len.min(MAX_READ);
    let file = self.file(fd)?;
    let (target, position, readable) = {
      let file = lock(&file);
      (
        file.target.clone(),
        offset.unwrap_or(file.offset),
        file.flags.read,
      )
    };
    if !readable {
      return Err(SysError::bad_fd(fd));
    }
    let loc = match target {
      Target::Node(loc) => loc,
      Target::Null | Target::Severed => {
        return Ok(Reply::Bytes(Vec::new()));
      }
      Target::Pipe(end) if end.side() == Side::Read => {
        return Ok(Reply::Bytes(end.read(len).await?));
      }
      Target::Pipe(_) => return Err(SysError::bad_fd(fd)),
    };
    let bytes = self.world.vfs.fs(loc).read(loc.node, position, len).await?;
    if offset.is_none() {
      lock(&file).offset = position + bytes.len() as u64;
    }
    Ok(Reply::Bytes(bytes))
  }

  /// Writes to `fd`, and returns the reply along with the file it wrote when
  /// that is a node. The caller records the effect with that `Loc`, not by
  /// looking `fd` up again: a `Close` that lands while the write waits on an
  /// offloaded mount would make that lookup fail for a write that happened.
  pub(super) async fn write(
    &self,
    fd: Fd,
    offset: Option<u64>,
    data: VmBytes,
    wait_for_pipe: bool,
  ) -> SysResult<(Reply, Option<Loc>)> {
    let file = self.file(fd)?;
    let (target, current, flags) = {
      let file = lock(&file);
      (file.target.clone(), file.offset, file.flags)
    };
    if !(flags.write || flags.append) {
      return Err(SysError::bad_fd(fd));
    }
    let loc = match target {
      Target::Node(loc) => loc,
      Target::Null => return Ok((Reply::Count(data.len() as u64), None)),
      Target::Severed => return Err(crate::cutoff::broken()),
      Target::Pipe(end) if end.side() == Side::Write => {
        let written = if wait_for_pipe {
          end.write(&data).await?
        } else {
          end.try_write(&data)?
        };
        return Ok((Reply::Count(written), None));
      }
      Target::Pipe(_) => return Err(SysError::bad_fd(fd)),
    };
    self.world.vfs.writable(loc, &fd.to_string())?;
    let (position, written) = if flags.append {
      let length = data.len() as u64;
      (self.append(loc, data).await?, length)
    } else {
      let position = offset.unwrap_or(current);
      (position, self.write_all(loc, position, data).await?)
    };
    if offset.is_none() || flags.append {
      lock(&file).offset = position
        .checked_add(written)
        .ok_or_else(|| SysError::new(Errno::Efbig, format!("{fd}: offset overflow")))?;
    }
    Ok((Reply::Count(written), Some(loc)))
  }

  pub(super) async fn seek(
    &self,
    fd: Fd,
    whence: Whence,
    delta: i64,
  ) -> SysResult<Reply> {
    let file = self.file(fd)?;
    let (target, current) = {
      let file = lock(&file);
      (file.target.clone(), file.offset)
    };
    let Target::Node(loc) = target else {
      return Err(SysError::new(Errno::Espipe, format!("{fd}: cannot seek")));
    };
    let origin = match whence {
      Whence::Start => 0,
      Whence::Current => current,
      Whence::End => self.world.vfs.stat(loc).await?.size,
    };
    let position = origin.checked_add_signed(delta).ok_or_else(|| {
      if delta < 0 {
        SysError::invalid(format!("{fd}: seek before the start"))
      } else {
        SysError::new(Errno::Efbig, format!("{fd}: seek past the largest offset"))
      }
    })?;
    lock(&file).offset = position;
    Ok(Reply::Count(position))
  }
}

pub(super) fn stream_metadata(fd: Fd) -> Metadata {
  Metadata {
    kind: Kind::Stream,
    size: 0,
    mode: 0o600,
    ino: u64::from(fd),
    dev: 0,
    nlink: 1,
    uid: OWNER,
    gid: OWNER,
    modified: Timestamp::ZERO,
    changed: Timestamp::ZERO,
    accessed: None,
    version: None,
  }
}

pub(super) fn endpoint(end: Arc<End>) -> Shared<OpenFile> {
  let flags = match end.side() {
    Side::Read => OpenFlags::read_only(),
    Side::Write => OpenFlags {
      write: true,
      ..OpenFlags::default()
    },
  };
  Arc::new(Mutex::new(OpenFile {
    locks: None,
    target: Target::Pipe(end),
    offset: 0,
    flags,
    opened: None,
    name: None,
  }))
}

pub(super) fn severed() -> Shared<OpenFile> {
  Arc::new(Mutex::new(OpenFile {
    locks: None,
    target: Target::Severed,
    offset: 0,
    flags: OpenFlags {
      read: true,
      write: true,
      ..OpenFlags::default()
    },
    opened: None,
    name: None,
  }))
}

pub(super) fn null() -> Shared<OpenFile> {
  Arc::new(Mutex::new(OpenFile {
    locks: None,
    target: Target::Null,
    offset: 0,
    flags: OpenFlags {
      read: true,
      write: true,
      ..OpenFlags::default()
    },
    opened: None,
    name: None,
  }))
}

/// A step of a recursive [`Inner::copy`].
enum Work {
  /// Copy this node to `to`; a directory is created and then listed.
  Node { source: Loc, to: String },
  /// The next page of `source`'s entries, copied under `to`.
  Page {
    source: Loc,
    to: String,
    cursor: Option<String>,
  },
}

fn into_itself(to: &str) -> SysError {
  SysError::invalid(format!("{to}: can't copy a directory into itself"))
}

pub(super) fn too_many_files() -> SysError {
  SysError::new(Errno::Emfile, "too many open files")
}

/// The lowest fd not in `fds`. Descriptors are mostly dense from 0, so the
/// scan stops where the first gap is.
fn lowest_free<T>(fds: &BTreeMap<Fd, T>) -> Fd {
  (0..)
    .zip(fds.keys())
    .find_map(|(expected, &fd)| (fd != expected).then_some(expected))
    .unwrap_or_else(|| Fd::try_from(fds.len()).unwrap_or(Fd::MAX))
}
