use super::files::{MAX_READ, endpoint, stream_metadata};
use super::spawn::Spawn;
use super::{Inner, OpenFile, Opened, Slot, Target, unsupported};
use crate::pipe::pipe;
use crate::vfs::Loc;
use pocket_abi::{
  Errno, Json, Kind, Metadata, OpenFlags, READDIR_PAGE, Reply, Request, SysError,
  SysResult, lock,
};
use pocket_contracts::VmBuffer;
use pocket_vfs::{Attr, FILE_READ_CHUNK};
use std::sync::{Arc, Mutex};

/// The most random bytes one `Random` request returns. A request for more is
/// answered with this many, and callers ask again for the rest.
const MAX_RANDOM: usize = 64 * 1024;

impl Inner {
  #[allow(clippy::too_many_lines)]
  pub(super) async fn handle(
    self: Arc<Self>,
    request: VmBuffer<Request>,
    call: Option<Slot>,
  ) -> SysResult<Reply> {
    if matches!(*request, Request::Fetch { .. }) {
      return self.fetch(request, call).await;
    }
    let room = match &*request {
      Request::Mkdir { .. }
      | Request::Remove { .. }
      | Request::Rename { .. }
      | Request::Copy { .. }
      | Request::Symlink { .. }
      | Request::Link { .. }
      | Request::SetAttr { .. } => self.record_room(&request, None)?,
      Request::Open { flags, .. } if flags.write || flags.append || flags.truncate => {
        self.record_room(&request, None)?
      }
      _ => None,
    };
    match &*request {
      Request::Cancel { .. } => Err(SysError::invalid("cancel must be submitted")),
      Request::Stat { path, follow } => {
        let loc = self
          .world
          .vfs
          .resolve(self.base(path.at)?, &path.path, *follow)
          .await?;
        Ok(Reply::Metadata(self.world.vfs.stat(loc).await?))
      }
      Request::Readdir {
        path,
        cursor,
        limit,
      } => {
        let dir = self
          .world
          .vfs
          .directory(self.base(path.at)?, &path.path)
          .await?;
        // A page holds at least one entry, which every backend relies on,
        // and a guest's holds no more than the usual page, so the length it
        // asks for doesn't decide how much the host builds.
        let limit = if self.pid == crate::process::HOST {
          *limit
        } else {
          (*limit).min(READDIR_PAGE)
        };
        let limit = limit.max(1);
        let (entries, next) = self.world.vfs.readdir(dir, cursor.clone(), limit).await?;
        Ok(Reply::Entries { entries, next })
      }
      Request::Mkdir {
        path,
        recursive,
        mode,
      } => {
        let umask = self.state().umask;
        let dir = self
          .world
          .vfs
          .mkdir(self.base(path.at)?, &path.path, *recursive, mode & !umask)
          .await?;
        self.wrote(&request, dir, room);
        Ok(Reply::Unit)
      }
      Request::Remove { path, kind } => {
        let dir = self
          .world
          .vfs
          .remove(self.base(path.at)?, &path.path, *kind)
          .await?;
        self.wrote(&request, dir, room);
        Ok(Reply::Unit)
      }
      Request::Rename { from, to, mode } => {
        let dir = self
          .world
          .vfs
          .rename(
            (self.base(from.at)?, &from.path),
            (self.base(to.at)?, &to.path),
            *mode,
          )
          .await?;
        self.wrote(&request, dir, room);
        Ok(Reply::Unit)
      }
      Request::Copy {
        from,
        to,
        recursive,
        no_replace,
      } => {
        let source = self
          .world
          .vfs
          .resolve(self.base(from.at)?, &from.path, true)
          .await?;
        let base = self.base(to.at)?;
        self
          .copy(source, base, to.path.clone(), *recursive, *no_replace)
          .await?;
        let walk = self.world.vfs.walk(base, &to.path, false).await?;
        self.wrote(&request, walk.dir, room);
        Ok(Reply::Unit)
      }
      Request::Symlink { target, path } => {
        let dir = self
          .world
          .vfs
          .symlink(self.base(path.at)?, target, &path.path)
          .await?;
        self.wrote(&request, dir, room);
        Ok(Reply::Unit)
      }
      Request::Readlink { path } => Ok(Reply::Path(
        self
          .world
          .vfs
          .readlink(self.base(path.at)?, &path.path)
          .await?,
      )),
      Request::Link { existing, new } => {
        let dir = self
          .world
          .vfs
          .link(
            (self.base(existing.at)?, &existing.path),
            (self.base(new.at)?, &new.path),
          )
          .await?;
        self.wrote(&request, dir, room);
        Ok(Reply::Unit)
      }
      Request::SetAttr {
        target,
        mode,
        atime,
        mtime,
        size,
      } => {
        let (loc, name) = self.attr_target(target).await?;
        self.world.vfs.writable(loc, &name)?;
        let attr = Attr {
          mode: *mode,
          atime: *atime,
          mtime: *mtime,
          size: *size,
          changed: None,
        };
        self.world.vfs.fs(loc).setattr(loc.node, attr).await?;
        self.wrote(&request, loc, room);
        Ok(Reply::Unit)
      }
      Request::Access { path, mode } => {
        let loc = self
          .world
          .vfs
          .resolve(self.base(path.at)?, &path.path, true)
          .await?;
        self.access(loc, &path.path, *mode).await?;
        Ok(Reply::Unit)
      }
      Request::ReadFile { path, max } => {
        let loc = self
          .world
          .vfs
          .resolve(self.base(path.at)?, &path.path, true)
          .await?;
        let metadata = self.world.vfs.stat(loc).await?;
        if metadata.kind == Kind::Directory {
          return Err(SysError::is_directory(&path.path));
        }
        // A guest reads no more at once than its calls may hold, however
        // big a sparse file says it is; it can read a larger one in parts.
        let max = if self.pid == crate::process::HOST {
          *max
        } else {
          let most = self.world.limits.call_bytes as u64;
          Some(max.map_or(most, |max| max.min(most)))
        };
        if max.is_some_and(|max| metadata.size > max) {
          return Err(SysError::new(
            Errno::Efbig,
            format!("{}: {} bytes exceeds the limit", path.path, metadata.size),
          ));
        }
        let max =
          max.map_or(usize::MAX, |max| usize::try_from(max).unwrap_or(usize::MAX));
        Ok(Reply::Bytes(
          self.read_reserved(loc, metadata.size, max, call).await?,
        ))
      }
      Request::WriteFile { .. } => self.write_file(request).await,
      Request::Mounts => Ok(Reply::Mounts(self.world.vfs.mounts())),
      Request::Control { .. } => self.control(request, call).await,
      Request::Open { path, flags, mode } => {
        // Before open_node, which can create the file.
        self.room(1)?;
        let (loc, name) = self
          .open_node(self.base(path.at)?, &path.path, *flags, *mode)
          .await?;
        if flags.write || flags.append || flags.truncate {
          self.wrote(&request, loc, room);
        }
        let fs = self.world.vfs.fs(loc);
        fs.open(loc.node).await?;
        let file = Arc::new(Mutex::new(OpenFile {
          locks: None,
          target: Target::Node(loc),
          offset: 0,
          flags: *flags,
          opened: Some(Opened(Arc::clone(fs))),
          name,
        }));
        self.truncate_open(loc, *flags).await?;
        let fd = self.allocate(file, None)?;
        Ok(Reply::Fd(fd))
      }
      Request::Lock {
        fd,
        kind,
        range,
        wait,
      } => {
        if *wait {
          return Err(SysError::unsupported("waiting for file locks"));
        }
        self.lock_file(*fd, Some(*kind), *range)
      }
      Request::Unlock { fd, range } => self.lock_file(*fd, None, *range),
      Request::Close { fd } => {
        let file = self.state().fds.remove(fd);
        file.ok_or_else(|| SysError::bad_fd(*fd))?;
        Ok(Reply::Unit)
      }
      Request::Read { fd, offset, len } => {
        self.pipe_call(*fd, call, &request);
        // A pipe holds little and gives what it has, but a file read can
        // fill all it asks for.
        if matches!(self.target(*fd), Ok(Target::Node(_))) {
          self.reserve(call, (*len).min(MAX_READ) as usize)?;
        }
        self.read(*fd, *offset, *len).await
      }
      Request::Write { .. } => self.write_fd(request, call, true).await,
      Request::Seek { fd, whence, delta } => self.seek(*fd, *whence, *delta).await,
      Request::Fstat { fd } => match self.target(*fd)? {
        Target::Node(loc) => Ok(Reply::Metadata(self.world.vfs.stat(loc).await?)),
        Target::Pipe(end) if !end.terminal() => Ok(Reply::Metadata(Metadata {
          kind: Kind::Pipe,
          size: end.buffered(),
          ..stream_metadata(*fd)
        })),
        _ => Ok(Reply::Metadata(stream_metadata(*fd))),
      },
      Request::Pipe => {
        self.room(2)?;
        let (read, write) = pipe();
        let read = self.allocate(endpoint(read), None)?;
        let write = self.allocate(endpoint(write), None)?;
        Ok(Reply::Pipe { read, write })
      }
      Request::Poll {
        interests,
        deadline,
      } => self.poll(interests, *deadline).await,
      Request::Spawn {
        program,
        args,
        env,
        cwd,
        stdio,
        fds,
      } => {
        let spawn = Spawn {
          call,
          program,
          args,
          env,
          cwd: cwd.as_deref(),
          stdio,
          fds,
        };
        Arc::clone(&self).spawn(spawn).await
      }
      Request::Wait { pid, no_hang } => self.reap(*pid, *no_hang).await,
      Request::Kill { pid, signal } => {
        if !lock(&self.world.table).running(*pid) {
          return Err(SysError::new(
            Errno::Esrch,
            format!("{pid}: no such process"),
          ));
        }
        let launcher = self
          .world
          .launcher
          .clone()
          .ok_or_else(|| unsupported(&request))?;
        launcher.kill(*pid, *signal)?;
        Ok(Reply::Unit)
      }
      Request::Exit { code } => {
        self.state().exit = Some(*code);
        Ok(Reply::Unit)
      }
      Request::Sync { fd, .. } => match self.target(*fd)? {
        Target::Node(loc) => {
          self.world.vfs.fs(loc).sync(loc.node).await?;
          self.sync_flush(loc).await?;
          Ok(Reply::Unit)
        }
        _ => Ok(Reply::Unit),
      },
      Request::Dup { fd, to } => {
        let file = self.file(*fd)?;
        if let Some(to) = to {
          let previous = self.state().fds.remove(to);
          drop(previous);
        }
        Ok(Reply::Fd(self.allocate(file, *to)?))
      }
      Request::Now { clock } => Ok(Reply::Time(self.world.clock.now(*clock))),
      Request::Random { len } => {
        let mut bytes = vec![0_u8; (*len as usize).min(MAX_RANDOM)];
        self
          .common()
          .entropy
          .fill(&mut bytes)
          .map_err(SysError::io)?;
        Ok(Reply::Bytes(bytes))
      }
      Request::Args => Ok(Reply::Strings(Vec::clone(&self.state().args))),
      Request::Environ => Ok(Reply::Pairs(Vec::clone(&self.state().environ))),
      Request::Cwd => {
        let cwd = self.state().cwd;
        Ok(Reply::Path(format!(
          "/{}",
          self.world.vfs.path_of(cwd).await?.join("/")
        )))
      }
      Request::Chdir { path } => {
        let loc = self
          .world
          .vfs
          .directory(self.base(path.at)?, &path.path)
          .await?;
        self.world.vfs.fs(loc).open(loc.node).await?;
        let previous = std::mem::replace(&mut self.state().cwd, loc);
        self.world.vfs.fs(previous).forget(previous.node);
        Ok(Reply::Unit)
      }
      Request::Umask { mask } => {
        let mut state = self.state();
        let previous = state.umask;
        if let Some(mask) = mask {
          state.umask = mask & 0o777;
        }
        Ok(Reply::Mask(previous))
      }
      Request::Yield => Ok(Reply::Unit),
      Request::Call { .. } => self.call(request, call).await,
      Request::List { namespace } => Ok(Reply::Tools(
        self
          .world
          .tools
          .iter()
          .filter(|tool| {
            namespace
              .as_ref()
              .is_none_or(|namespace| tool.name.starts_with(namespace.as_str()))
          })
          .cloned()
          .collect(),
      )),
      Request::Fetch { .. } => unreachable!("a fetch is served above"),
      Request::Watch { .. }
      | Request::Shutdown { .. }
      | Request::FetchHead { .. }
      | Request::Sleep { .. } => Err(unsupported(&request)),
    }
  }
}

// The requests that carry a payload take it out of the request with its
// share of the charge, rather than copy it, and hand it on charged; the
// request is only read afterwards for its opcode and name.
impl Inner {
  async fn write_file(&self, mut request: VmBuffer<Request>) -> SysResult<Reply> {
    let room = self.record_room(&request, None)?;
    let data = request.split_off(|request| match request {
      Request::WriteFile { data, .. } => std::mem::take(data),
      _ => unreachable!("write_file is called for WriteFile"),
    });
    let Request::WriteFile {
      path,
      flags,
      mode,
      atomic,
      ..
    } = &*request
    else {
      unreachable!("write_file is called for WriteFile")
    };
    let base = self.base(path.at)?;
    if *atomic {
      let dir = self.atomic_write(base, &path.path, data, *mode).await?;
      self.wrote(&request, dir, room);
      return Ok(Reply::Unit);
    }
    let flags = OpenFlags {
      write: true,
      ..*flags
    };
    let (loc, _) = self.open_node(base, &path.path, flags, *mode).await?;
    self.truncate_open(loc, flags).await?;
    if flags.append {
      self.append(loc, data).await?;
    } else {
      self.write_all(loc, 0, data).await?;
    }
    self.wrote(&request, loc, room);
    Ok(Reply::Unit)
  }

  /// Serves a `Control`. A value to set goes to the mount still charged.
  async fn control(
    &self,
    mut request: VmBuffer<Request>,
    call: Option<Slot>,
  ) -> SysResult<Reply> {
    let Request::Control { path, name, value } = &*request else {
      unreachable!("control is called for Control")
    };
    if name.is_empty() {
      return Err(SysError::invalid("a control needs a name"));
    }
    if name == pocket_vfs::ADDRESSED
      && value.is_some()
      && self.pid != crate::process::HOST
    {
      return Err(SysError::new(
        Errno::Eacces,
        "only the host may mark content-addressed memory",
      ));
    }
    let loc = self
      .world
      .vfs
      .resolve(self.base(path.at)?, &path.path, true)
      .await?;
    let fs = self.world.vfs.fs(loc);
    let effect = fs.control_effect(loc.node, name, value.as_ref())?;
    let name = name.clone();
    self.admit(&request, effect)?;
    self.record(&request, effect)?;
    self.admitted(call, effect);
    let value = request
      .split_off(|request| match request {
        Request::Control { value, .. } => value.take(),
        _ => unreachable!("control is called for Control"),
      })
      .transpose();
    let reply = fs.control(loc.node, &name, value).await?;
    Ok(Reply::Json(Json::from_value(&reply)))
  }

  pub(super) async fn write_fd(
    &self,
    request: VmBuffer<Request>,
    call: Option<Slot>,
    wait_for_pipe: bool,
  ) -> SysResult<Reply> {
    // A pipe write records the whole request, so it does that first.
    let Request::Write { fd, offset, .. } = *request else {
      unreachable!("write_fd is called for Write")
    };
    self.pipe_call(fd, call, &request);
    // The data stays charged while a pipe write waits for room.
    let data = request.map(|request| match request {
      Request::Write { data, .. } => data,
      _ => unreachable!("write_fd is called for Write"),
    });
    let request = Request::Write {
      fd,
      offset,
      data: Vec::new(),
    };
    let room = match self.target(fd) {
      Ok(Target::Node(loc)) => self.record_room(&request, Some(loc))?,
      _ => None,
    };
    let (reply, loc) = self.write(fd, offset, data, wait_for_pipe).await?;
    if let Some(loc) = loc {
      self.wrote(&request, loc, room);
    }
    Ok(reply)
  }
}
impl Inner {
  /// Reads the whole file at `loc`, of about `size` bytes, failing with
  /// `EFBIG` past `max`, as [`read_up_to`](Self::read_up_to) does for the
  /// submitted `call`. It sets aside room in the process's
  /// [`Limits::call_bytes`](crate::Limits::call_bytes) for what it reads
  /// before it reads it, so that many reads at once can't make the host
  /// hold more than that, and fails with `EAGAIN` if there isn't room.
  async fn read_reserved(
    &self,
    loc: Loc,
    size: u64,
    max: usize,
    call: Option<Slot>,
  ) -> SysResult<Vec<u8>> {
    if call.is_none() {
      return self.read_up_to(loc, size, max).await;
    }
    let mut reserved = usize::try_from(size).unwrap_or(usize::MAX).min(max);
    self.reserve(call, reserved)?;
    let fs = self.world.vfs.fs(loc);
    let mut bytes = Vec::with_capacity(reserved.min(FILE_READ_CHUNK as usize));
    loop {
      // Up to what's set aside; past it, one byte says whether the file grew
      // since its size was read, and if it did, more is set aside first.
      let room = reserved.saturating_sub(bytes.len());
      let len = u32::try_from(room)
        .unwrap_or(u32::MAX)
        .clamp(1, FILE_READ_CHUNK);
      let chunk = fs.read(loc.node, bytes.len() as u64, len).await?;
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
      if bytes.len() > reserved {
        reserved = bytes
          .len()
          .saturating_add(FILE_READ_CHUNK as usize)
          .min(max);
        self.reserve(call, reserved)?;
      }
    }
  }
}
