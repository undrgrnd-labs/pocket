use pocket_abi::preview1::{
  CWD_FD as CWD, FDFLAGS_APPEND, LOOKUP_FOLLOW, ROOT, clock, fdstat, filestat, filetype,
  nanos, open_flags, prestat, whence,
};
use pocket_abi::{
  AttrTarget, Clock, Fd, Kind, Metadata, PathRef, READDIR_PAGE, RemoveKind, RenameMode,
  Reply, Request, TimeSet, Timestamp, Whence, mode,
};

use crate::guest::{
  BADF, Guest, INVAL, IO, MAX_TRANSFER, NOSYS, NOTSUP, RANGE, Status, count, take,
};
use crate::{Append, Cursor, Paging};

const FST_ATIM: u32 = 1;
const FST_ATIM_NOW: u32 = 2;
const FST_MTIM: u32 = 4;
const FST_MTIM_NOW: u32 = 8;
const EVENT_CLOCK: u8 = 0;
const SUBSCRIPTION_BYTES: u32 = 48;
/// The most subscriptions one `poll_oneoff` takes; more is `EINVAL`.
pub(crate) const MAX_SUBSCRIPTIONS: u32 = 4096;
const EVENT_BYTES: u32 = 32;
const ABSTIME: u16 = 1;
/// The bytes of a dirent before its name.
const DIRENT_BYTES: usize = 24;

fn at(fd: Fd, path: String) -> PathRef {
  PathRef {
    at: (fd != CWD).then_some(fd),
    path,
  }
}

fn times(flags: u32, set: u32, now: u32, value: u64) -> Option<TimeSet> {
  if flags & now != 0 {
    Some(TimeSet::Now)
  } else if flags & set != 0 {
    Some(TimeSet::At(Timestamp::from_nanos(u128::from(value))))
  } else {
    None
  }
}

impl Guest<'_> {
  fn path(&self, ptr: u32, len: u32) -> Status<String> {
    self.string(ptr, len)
  }

  /// The program's arguments. A kernel that has none answers ENOSYS, which
  /// wasi-libc's `_start` needs to read as an empty list; any other failure
  /// is the guest's to see.
  async fn args(&mut self) -> Status<Vec<String>> {
    if self.wasi.args.is_none() {
      let args = match self.call(Request::Args).await {
        Ok(Reply::Strings(args)) => args,
        Ok(_) => return Err(IO),
        Err(NOSYS) => Vec::new(),
        Err(errno) => return Err(errno),
      };
      self.wasi.args = Some(args);
    }
    Ok(self.wasi.args.clone().unwrap_or_default())
  }

  /// The program's environment, with the same ENOSYS rule as [`Self::args`].
  async fn environ(&mut self) -> Status<Vec<String>> {
    if self.wasi.environ.is_none() {
      let environ = match self.call(Request::Environ).await {
        Ok(Reply::Pairs(pairs)) => pairs
          .into_iter()
          .map(|(name, value)| format!("{name}={value}"))
          .collect(),
        Ok(_) => return Err(IO),
        Err(NOSYS) => Vec::new(),
        Err(errno) => return Err(errno),
      };
      self.wasi.environ = Some(environ);
    }
    Ok(self.wasi.environ.clone().unwrap_or_default())
  }

  fn sizes(&mut self, strings: &[String], count: u32, size: u32) -> Status<()> {
    let total: usize = strings.iter().map(|value| value.len() + 1).sum();
    self.u32(count, crate::guest::count(strings.len())?)?;
    self.u32(size, crate::guest::count(total)?)
  }

  fn strings(&mut self, strings: &[String], pointers: u32, buffer: u32) -> Status<()> {
    let mut offset = buffer;
    for (index, value) in strings.iter().enumerate() {
      self.u32(pointers + 4 * count(index)?, offset)?;
      let mut bytes = value.as_bytes().to_vec();
      bytes.push(0);
      self.write(offset, &bytes)?;
      offset += count(bytes.len())?;
    }
    Ok(())
  }

  pub(crate) async fn args_sizes_get(&mut self, count: u32, size: u32) -> Status<()> {
    let args = self.args().await?;
    self.sizes(&args, count, size)
  }

  pub(crate) async fn args_get(&mut self, pointers: u32, buffer: u32) -> Status<()> {
    let args = self.args().await?;
    self.strings(&args, pointers, buffer)
  }

  pub(crate) async fn environ_sizes_get(&mut self, count: u32, size: u32) -> Status<()> {
    let environ = self.environ().await?;
    self.sizes(&environ, count, size)
  }

  pub(crate) async fn environ_get(&mut self, pointers: u32, buffer: u32) -> Status<()> {
    let environ = self.environ().await?;
    self.strings(&environ, pointers, buffer)
  }

  async fn now(&mut self, clock: Clock) -> Status<u64> {
    Ok(nanos(take(
      self.call(Request::Now { clock }).await?.time(),
    )?))
  }

  pub(crate) fn clock_res_get(&mut self, id: u32, out: u32) -> Status<()> {
    if id > 3 {
      return Err(INVAL);
    }
    self.u64(out, 1)
  }

  pub(crate) async fn clock_time_get(&mut self, id: u32, out: u32) -> Status<()> {
    let clock = clock(id).ok_or(INVAL)?;
    let now = self.now(clock).await?;
    self.u64(out, now)
  }

  /// What `fd` refers to. wasi-libc's `openat` reads the directory fd's rights
  /// first, so `CWD` answers for the working directory.
  async fn metadata(&mut self, fd: Fd) -> Status<Metadata> {
    if fd == CWD {
      let path = at(fd, ".".to_owned());
      return take(
        self
          .call(Request::Stat { path, follow: true })
          .await?
          .metadata(),
      );
    }
    take(self.call_stdio(fd, Request::Fstat { fd }).await?.metadata())
  }

  fn filestat(&mut self, out: u32, metadata: &Metadata) -> Status<()> {
    self.write(out, &filestat(metadata))
  }

  async fn set_attr(
    &mut self,
    target: AttrTarget,
    atime: Option<TimeSet>,
    mtime: Option<TimeSet>,
    size: Option<u64>,
  ) -> Status<()> {
    take(
      self
        .call(Request::SetAttr {
          target,
          mode: None,
          atime,
          mtime,
          size,
        })
        .await?
        .unit(),
    )
  }

  pub(crate) async fn fd_allocate(
    &mut self,
    fd: Fd,
    offset: u64,
    len: u64,
  ) -> Status<()> {
    let end = offset.checked_add(len).ok_or(INVAL)?;
    if end > self.metadata(fd).await?.size {
      self
        .set_attr(AttrTarget::Fd(fd), None, None, Some(end))
        .await?;
    }
    Ok(())
  }

  pub(crate) async fn fd_close(&mut self, fd: Fd) -> Status<()> {
    take(self.call(Request::Close { fd }).await?.unit())?;
    self.wasi.forget(fd);
    Ok(())
  }

  pub(crate) async fn fd_sync(&mut self, fd: Fd, data_only: bool) -> Status<()> {
    take(
      self
        .call_stdio(fd, Request::Sync { fd, data_only })
        .await?
        .unit(),
    )
  }

  pub(crate) async fn fd_fdstat_get(&mut self, fd: Fd, out: u32) -> Status<()> {
    let kind = self.metadata(fd).await?.kind;
    let flags = if self.wasi.append.contains_key(&fd) {
      FDFLAGS_APPEND
    } else {
      0
    };
    self.write(out, &fdstat(kind, flags))
  }

  pub(crate) async fn fd_fdstat_set_flags(&mut self, fd: Fd, flags: u32) -> Status<()> {
    self.metadata(fd).await?;
    let wanted = flags & u32::from(FDFLAGS_APPEND) != 0;
    match (self.wasi.append.get(&fd).copied(), wanted) {
      (Some(Append::Kernel), false) => return Err(NOTSUP),
      (Some(Append::Emulated), false) => {
        self.wasi.append.remove(&fd);
      }
      (None, true) => {
        self.wasi.append.insert(fd, Append::Emulated);
      }
      (Some(_), true) | (None, false) => {}
    }
    Ok(())
  }

  pub(crate) async fn fd_filestat_get(&mut self, fd: Fd, out: u32) -> Status<()> {
    let metadata = self.metadata(fd).await?;
    self.filestat(out, &metadata)
  }

  pub(crate) async fn fd_filestat_set_size(&mut self, fd: Fd, size: u64) -> Status<()> {
    self
      .set_attr(AttrTarget::Fd(fd), None, None, Some(size))
      .await
  }

  pub(crate) async fn fd_filestat_set_times(
    &mut self,
    fd: Fd,
    atime: u64,
    mtime: u64,
    flags: u32,
  ) -> Status<()> {
    self
      .set_attr(
        AttrTarget::Fd(fd),
        times(flags, FST_ATIM, FST_ATIM_NOW, atime),
        times(flags, FST_MTIM, FST_MTIM_NOW, mtime),
        None,
      )
      .await
  }

  pub(crate) fn fd_prestat_get(&mut self, fd: Fd, out: u32) -> Status<()> {
    if self.wasi.preopen != Some(fd) {
      return Err(BADF);
    }
    self.write(out, &prestat(count(ROOT.len())?))
  }

  pub(crate) fn fd_prestat_dir_name(&mut self, fd: Fd, ptr: u32, len: u32) -> Status<()> {
    if self.wasi.preopen != Some(fd) {
      return Err(BADF);
    }
    let shown = ROOT.len().min(len as usize);
    self.write(ptr, &ROOT.as_bytes()[..shown])
  }

  pub(crate) async fn fd_read(
    &mut self,
    fd: Fd,
    vectors: u32,
    count: u32,
    offset: Option<u64>,
    out: u32,
  ) -> Status<()> {
    let mut total = 0_usize;
    for (ptr, len) in self.vectors(vectors, count)? {
      // The buffer is checked before the call, so a bad one asks the kernel
      // for nothing, and the length is capped so a large one can't either.
      self.range(ptr, len)?;
      if len == 0 {
        continue;
      }
      let wanted = (len as usize).min(MAX_TRANSFER - total);
      if wanted == 0 {
        break;
      }
      let request = Request::Read {
        fd,
        offset: offset.map(|offset| offset + total as u64),
        len: crate::guest::count(wanted)?,
      };
      let bytes = take(self.call_stdio(fd, request).await?.bytes())?;
      if bytes.len() > wanted {
        return Err(IO);
      }
      self.write(ptr, &bytes)?;
      total += bytes.len();
      if bytes.len() < wanted {
        break;
      }
    }
    self.u32(out, crate::guest::count(total)?)
  }

  pub(crate) async fn fd_write(
    &mut self,
    fd: Fd,
    vectors: u32,
    count: u32,
    offset: Option<u64>,
    out: u32,
  ) -> Status<()> {
    let mut data = Vec::new();
    for (ptr, len) in self.vectors(vectors, count)? {
      let bytes = self.bytes(ptr, len)?;
      let room = MAX_TRANSFER - data.len();
      data.extend_from_slice(&bytes[..bytes.len().min(room)]);
    }
    if data.is_empty() {
      return self.u32(out, 0);
    }
    if offset.is_none() && self.wasi.append.get(&fd) == Some(&Append::Emulated) {
      take(
        self
          .call(Request::Seek {
            fd,
            whence: Whence::End,
            delta: 0,
          })
          .await?
          .count(),
      )?;
    }
    let written = take(
      self
        .call_stdio(fd, Request::Write { fd, offset, data })
        .await?
        .count(),
    )?;
    self.u32(out, crate::guest::count(written)?)
  }

  /// Asks the kernel for the next page of `paging`'s directory, `limit`
  /// entries at most, and adds them to it.
  async fn page(&mut self, fd: Fd, paging: &mut Paging, limit: u32) -> Status<()> {
    let cursor = match std::mem::replace(&mut paging.cursor, Cursor::End) {
      Cursor::Start => None,
      Cursor::At(cursor) => Some(cursor),
      Cursor::End => return Ok(()),
    };
    let (entries, next) = take(
      self
        .call(Request::Readdir {
          path: at(fd, ".".to_owned()),
          cursor,
          limit,
        })
        .await?
        .entries(),
    )?;
    paging
      .entries
      .extend(entries.into_iter().map(|entry| (entry.name, entry.kind)));
    paging.cursor = next.map_or(Cursor::End, Cursor::At);
    Ok(())
  }

  /// Fills `buffer` with the directory's entries from `cookie` on, as
  /// dirents, the last of which may be cut short; a cookie is an entry's
  /// index, counting `.` and `..` first. Entries come from the kernel a
  /// page at a time, and the descriptor keeps only the page it's partway
  /// through (see [`Paging`]). A cookie of 0 starts over, and so does one
  /// before that page, or one for a descriptor whose page was let go.
  pub(crate) async fn fd_readdir(
    &mut self,
    fd: Fd,
    buffer: u32,
    len: u32,
    cookie: u64,
    out: u32,
  ) -> Status<()> {
    let len = self.range(buffer, len)?.len();
    let mut paging = match self.wasi.listings.remove(&fd) {
      Some(paging) if cookie != 0 && cookie >= paging.at => paging,
      _ => Paging::default(),
    };
    // Enough entries to fill the buffer if their names are a byte long.
    let limit = u32::try_from(len / DIRENT_BYTES + 1)
      .unwrap_or(u32::MAX)
      .min(READDIR_PAGE);
    let mut bytes = Vec::new();
    let mut index = cookie;
    while bytes.len() < len {
      let entry = match index {
        0 => (".".to_owned(), Kind::Directory),
        1 => ("..".to_owned(), Kind::Directory),
        _ => {
          paging.pass(index);
          while paging.entries.is_empty() && paging.cursor != Cursor::End {
            // Paging through to a cookie past this page takes whole pages,
            // which are let go as soon as they're passed.
            let limit = if paging.at < index {
              READDIR_PAGE
            } else {
              limit
            };
            self.page(fd, &mut paging, limit).await?;
            paging.pass(index);
          }
          match paging.entries.front() {
            Some(entry) => entry.clone(),
            None => break,
          }
        }
      };
      let (name, kind) = entry;
      index += 1;
      bytes.extend_from_slice(&index.to_le_bytes());
      bytes.extend_from_slice(&0_u64.to_le_bytes());
      bytes
        .extend_from_slice(&u32::try_from(name.len()).map_err(|_| INVAL)?.to_le_bytes());
      bytes.push(filetype(kind));
      bytes.extend_from_slice(&[0; 3]);
      bytes.extend_from_slice(name.as_bytes());
    }
    bytes.truncate(len);
    self.wasi.keep_paging(fd, paging);
    self.write(buffer, &bytes)?;
    self.u32(out, count(bytes.len())?)
  }

  pub(crate) async fn fd_renumber(&mut self, fd: Fd, to: Fd) -> Status<()> {
    take(self.call(Request::Dup { fd, to: Some(to) }).await?.fd())?;
    take(self.call(Request::Close { fd }).await?.unit())?;
    self.wasi.renumber(fd, to);
    Ok(())
  }

  pub(crate) async fn fd_seek(
    &mut self,
    fd: Fd,
    delta: i64,
    from: u32,
    out: u32,
  ) -> Status<()> {
    let whence = whence(from).ok_or(INVAL)?;
    let position = take(
      self
        .call_stdio(fd, Request::Seek { fd, whence, delta })
        .await?
        .count(),
    )?;
    self.u64(out, position)
  }

  pub(crate) async fn path_create_directory(
    &mut self,
    fd: Fd,
    ptr: u32,
    len: u32,
  ) -> Status<()> {
    let path = at(fd, self.path(ptr, len)?);
    take(
      self
        .call(Request::Mkdir {
          path,
          recursive: false,
          mode: mode::CREATE_DIR,
        })
        .await?
        .unit(),
    )
  }

  pub(crate) async fn path_filestat_get(
    &mut self,
    fd: Fd,
    flags: u32,
    ptr: u32,
    len: u32,
    out: u32,
  ) -> Status<()> {
    let path = at(fd, self.path(ptr, len)?);
    let request = Request::Stat {
      path,
      follow: flags & LOOKUP_FOLLOW != 0,
    };
    let metadata = take(self.call(request).await?.metadata())?;
    self.filestat(out, &metadata)
  }

  #[allow(clippy::too_many_arguments)]
  pub(crate) async fn path_filestat_set_times(
    &mut self,
    fd: Fd,
    flags: u32,
    ptr: u32,
    len: u32,
    atime: u64,
    mtime: u64,
    set: u32,
  ) -> Status<()> {
    let target = AttrTarget::Path {
      path: at(fd, self.path(ptr, len)?),
      follow: flags & LOOKUP_FOLLOW != 0,
    };
    self
      .set_attr(
        target,
        times(set, FST_ATIM, FST_ATIM_NOW, atime),
        times(set, FST_MTIM, FST_MTIM_NOW, mtime),
        None,
      )
      .await
  }

  pub(crate) async fn path_link(
    &mut self,
    existing: (Fd, u32, u32),
    new: (Fd, u32, u32),
  ) -> Status<()> {
    let request = Request::Link {
      existing: at(existing.0, self.path(existing.1, existing.2)?),
      new: at(new.0, self.path(new.1, new.2)?),
    };
    take(self.call(request).await?.unit())
  }

  #[allow(clippy::too_many_arguments)]
  pub(crate) async fn path_open(
    &mut self,
    fd: Fd,
    lookup: u32,
    ptr: u32,
    len: u32,
    oflags: u32,
    rights: u64,
    fdflags: u32,
    out: u32,
  ) -> Status<()> {
    let flags = open_flags(lookup, oflags, rights, fdflags);
    let append = flags.append;
    let path = at(fd, self.path(ptr, len)?);
    let opened = take(
      self
        .call(Request::Open {
          path,
          flags,
          mode: mode::CREATE_FILE,
        })
        .await?
        .fd(),
    )?;
    if append {
      self.wasi.append.insert(opened, Append::Kernel);
    }
    self.u32(out, opened)
  }

  /// `pocket.chdir`: libpocket's `chdir`, so the kernel holds the only cwd.
  pub(crate) async fn chdir(&mut self, ptr: u32, len: u32) -> Status<()> {
    let path = PathRef {
      at: None,
      path: self.path(ptr, len)?,
    };
    take(self.call(Request::Chdir { path }).await?.unit())
  }

  /// `pocket.getcwd`: stores the cwd's length at `out`, and copies it (without
  /// a NUL) to `ptr` when it fits in `size` bytes, failing with ERANGE if not.
  pub(crate) async fn getcwd(&mut self, ptr: u32, size: u32, out: u32) -> Status<()> {
    let cwd = take(self.call(Request::Cwd).await?.path())?;
    self.u32(out, count(cwd.len())?)?;
    if cwd.len() > size as usize {
      return Err(RANGE);
    }
    self.write(ptr, cwd.as_bytes())
  }

  pub(crate) async fn path_readlink(
    &mut self,
    fd: Fd,
    ptr: u32,
    len: u32,
    buffer: u32,
    size: u32,
    out: u32,
  ) -> Status<()> {
    let path = at(fd, self.path(ptr, len)?);
    let target = take(self.call(Request::Readlink { path }).await?.path())?;
    let shown = target.len().min(size as usize);
    self.write(buffer, &target.as_bytes()[..shown])?;
    self.u32(out, count(shown)?)
  }

  pub(crate) async fn path_remove(
    &mut self,
    fd: Fd,
    ptr: u32,
    len: u32,
    kind: RemoveKind,
  ) -> Status<()> {
    let path = at(fd, self.path(ptr, len)?);
    take(self.call(Request::Remove { path, kind }).await?.unit())
  }

  pub(crate) async fn path_rename(
    &mut self,
    from: (Fd, u32, u32),
    to: (Fd, u32, u32),
  ) -> Status<()> {
    let request = Request::Rename {
      from: at(from.0, self.path(from.1, from.2)?),
      to: at(to.0, self.path(to.1, to.2)?),
      mode: RenameMode::Replace,
    };
    take(self.call(request).await?.unit())
  }

  pub(crate) async fn path_symlink(
    &mut self,
    target: (u32, u32),
    fd: Fd,
    ptr: u32,
    len: u32,
  ) -> Status<()> {
    let request = Request::Symlink {
      target: self.path(target.0, target.1)?,
      path: at(fd, self.path(ptr, len)?),
    };
    take(self.call(request).await?.unit())
  }

  pub(crate) async fn poll_oneoff(
    &mut self,
    input: u32,
    output: u32,
    count: u32,
    out: u32,
  ) -> Status<()> {
    if count == 0 || count > MAX_SUBSCRIPTIONS {
      return Err(INVAL);
    }
    let now = u128::from(self.now(Clock::Monotonic).await?);
    // Read once, for every absolute realtime subscription.
    let mut realtime = None;
    let mut ready = Vec::new();
    let mut clocks = Vec::new();
    for index in 0..count {
      let base = input + SUBSCRIPTION_BYTES * index;
      let userdata = self.read_u64(base)?;
      match self.bytes(base + 8, 1)?[0] {
        EVENT_CLOCK => {
          let id = self.read_u32(base + 16)?;
          let timeout = u128::from(self.read_u64(base + 24)?);
          let deadline = match (self.read_u16(base + 40)? & ABSTIME != 0, id) {
            (false, _) => now + timeout,
            (true, 0) => {
              let wall = match realtime {
                Some(wall) => wall,
                None => *realtime.insert(u128::from(self.now(Clock::Realtime).await?)),
              };
              now + timeout.saturating_sub(wall)
            }
            (true, _) => timeout,
          };
          clocks.push((userdata, deadline));
        }
        tag @ (1 | 2) => ready.push((userdata, tag)),
        _ => return Err(INVAL),
      }
    }
    if ready.is_empty() {
      let deadline = clocks
        .iter()
        .map(|(_, deadline)| *deadline)
        .min()
        .ok_or(INVAL)?;
      if deadline > now {
        let until = Timestamp::from_nanos(deadline);
        take(self.call(Request::Sleep { until }).await?.unit())?;
      }
      ready.extend(
        clocks
          .iter()
          .filter(|(_, at)| *at <= deadline)
          .map(|(userdata, _)| (*userdata, EVENT_CLOCK)),
      );
    }
    for (index, (userdata, kind)) in ready.iter().enumerate() {
      let base = output + EVENT_BYTES * crate::guest::count(index)?;
      self.write(base, &[0; EVENT_BYTES as usize])?;
      self.u64(base, *userdata)?;
      self.u8(base + 10, *kind)?;
    }
    self.u32(out, crate::guest::count(ready.len())?)
  }

  pub(crate) async fn random_get(&mut self, ptr: u32, len: u32) -> Status<()> {
    // The destination is checked first, and the kernel may answer with less
    // than asked for, so a large buffer is filled in several calls.
    let range = self.range(ptr, len)?;
    let mut filled = range.start;
    while filled < range.end {
      let wanted = count(range.end - filled)?;
      let bytes = take(self.call(Request::Random { len: wanted }).await?.bytes())?;
      if bytes.is_empty() || bytes.len() > range.end - filled {
        return Err(IO);
      }
      self.memory[filled..filled + bytes.len()].copy_from_slice(&bytes);
      filled += bytes.len();
    }
    Ok(())
  }

  pub(crate) async fn sched_yield(&mut self) {
    let _ = self.call(Request::Yield).await;
  }
}

#[cfg(test)]
mod tests {
  use std::future::Future;
  use std::pin::pin;
  use std::task::{Context, Poll, Waker};

  use pocket_abi::{
    CallId, DirEntry, Kernel, Kind, Reply, Request, SysResult, Timestamp,
  };

  use super::{ABSTIME, EVENT_CLOCK, MAX_SUBSCRIPTIONS, SUBSCRIPTION_BYTES};
  use crate::guest::{FAULT, Guest, INVAL, MAX_TRANSFER, OVERFLOW, count};
  use crate::{LISTING_BYTES, Paging, Wasi};

  const MEMORY: usize = 4 << 20;
  const TABLE: u32 = 64;
  const OUT: u32 = 8;

  /// A kernel that answers reads, writes and random bytes as a real one
  /// does, and keeps what it was asked for.
  #[derive(Default)]
  struct Spy {
    calls: usize,
    /// The largest buffer it was given or asked to produce.
    largest: usize,
    /// What a write reports having written, if not all of it.
    written: Option<u64>,
    /// The entries every directory has, and how long their names are.
    directory: (usize, usize),
  }

  impl Kernel for Spy {
    fn submit(&mut self, _call: CallId, _request: Request) -> Option<SysResult<Reply>> {
      None
    }

    fn block(&mut self, request: Request) -> SysResult<Reply> {
      self.calls += 1;
      Ok(match request {
        Request::Read { len, .. } => {
          self.largest = self.largest.max(len as usize);
          Reply::Bytes(vec![1; len as usize])
        }
        Request::Write { data, .. } => {
          self.largest = self.largest.max(data.len());
          Reply::Count(self.written.unwrap_or(data.len() as u64))
        }
        Request::Now { .. } => Reply::Time(Timestamp::from_nanos(1_000_000)),
        Request::Random { len } => {
          // In pieces, as the sandbox answers.
          let len = (len as usize).min(64 * 1024);
          self.largest = self.largest.max(len);
          Reply::Bytes(vec![7; len])
        }
        Request::Readdir { cursor, limit, .. } => {
          let (entries, width) = self.directory;
          let start = cursor.map_or(0, |cursor| cursor.parse().expect("a cursor"));
          let end = (start + limit as usize).min(entries);
          Reply::Entries {
            entries: (start..end)
              .map(|index| DirEntry {
                name: format!("{index:0>width$}"),
                kind: Kind::File,
              })
              .collect(),
            next: (end < entries).then(|| end.to_string()),
          }
        }
        _ => Reply::Unit,
      })
    }
  }

  struct Harness {
    memory: Vec<u8>,
    wasi: Wasi,
    spy: Spy,
  }

  impl Harness {
    /// A guest memory with `vectors` as its iovec table.
    fn new(vectors: &[(u32, u32)]) -> Self {
      let mut memory = vec![0_u8; MEMORY];
      for (index, (ptr, len)) in vectors.iter().enumerate() {
        let entry = TABLE as usize + index * 8;
        memory[entry..entry + 4].copy_from_slice(&ptr.to_le_bytes());
        memory[entry + 4..entry + 8].copy_from_slice(&len.to_le_bytes());
      }
      Self {
        memory,
        wasi: Wasi::detached(),
        spy: Spy::default(),
      }
    }

    fn guest(&mut self) -> Guest<'_> {
      Guest {
        memory: &mut self.memory,
        wasi: &mut self.wasi,
        kernel: &mut self.spy,
        gate: None,
      }
    }

    fn count(&self) -> u32 {
      u32::from_le_bytes(
        self.memory[OUT as usize..OUT as usize + 4]
          .try_into()
          .expect("four bytes"),
      )
    }
  }

  /// The result of a future that never blocks, as every call is without a gate.
  fn ready<T>(future: impl Future<Output = T>) -> T {
    match pin!(future).poll(&mut Context::from_waker(Waker::noop())) {
      Poll::Ready(value) => value,
      Poll::Pending => panic!("the call blocked"),
    }
  }

  const MIB: u32 = 1 << 20;

  #[test]
  fn a_write_of_one_buffer_many_times_over_is_cut_short() {
    // 1,000 iovecs over the same 1 MiB are 1,000 MiB, from a 4 MiB memory.
    let mut harness = Harness::new(&[(2 * MIB, MIB); 1000]);
    for offset in [None, Some(0)] {
      let status = ready(harness.guest().fd_write(1, TABLE, 1000, offset, OUT));
      assert_eq!(status, Ok(()));
      assert_eq!(harness.count() as usize, MAX_TRANSFER);
      assert_eq!(harness.spy.largest, MAX_TRANSFER);
    }
  }

  #[test]
  fn a_write_with_more_than_a_thousand_vectors_is_refused() {
    let mut harness = Harness::new(&[(2 * MIB, 1); 1025]);
    assert_eq!(
      ready(harness.guest().fd_write(1, TABLE, 1025, None, OUT)),
      Err(INVAL)
    );
    assert_eq!(
      ready(harness.guest().fd_read(0, TABLE, u32::MAX, None, OUT)),
      Err(INVAL)
    );
    assert_eq!(harness.spy.calls, 0);
  }

  #[test]
  fn a_write_from_outside_memory_asks_the_kernel_for_nothing() {
    let mut harness = Harness::new(&[(2 * MIB, 16), (u32::MAX, 16)]);
    assert_eq!(
      ready(harness.guest().fd_write(1, TABLE, 2, None, OUT)),
      Err(FAULT)
    );
    assert_eq!(harness.spy.calls, 0);
  }

  #[test]
  fn a_read_into_outside_memory_asks_the_kernel_for_nothing() {
    for vector in [(u32::MAX - 1, u32::MAX), (MIB, u32::MAX), (4 * MIB, 1)] {
      let mut harness = Harness::new(&[vector]);
      assert_eq!(
        ready(harness.guest().fd_read(0, TABLE, 1, None, OUT)),
        Err(FAULT)
      );
      assert_eq!(harness.spy.calls, 0);
    }
  }

  #[test]
  fn a_read_asks_the_kernel_for_a_bounded_length() {
    // The whole of memory is a valid destination, but 3 MiB isn't asked for.
    let mut harness = Harness::new(&[(MIB, 3 * MIB)]);
    assert_eq!(
      ready(harness.guest().fd_read(0, TABLE, 1, None, OUT)),
      Ok(())
    );
    assert_eq!(harness.spy.largest, MAX_TRANSFER);
    assert_eq!(harness.count() as usize, MAX_TRANSFER);

    // Several vectors share the one cap.
    let mut harness = Harness::new(&[(2 * MIB, MIB / 2); 8]);
    assert_eq!(
      ready(harness.guest().fd_read(0, TABLE, 8, Some(0), OUT)),
      Ok(())
    );
    assert_eq!(harness.count() as usize, MAX_TRANSFER);
  }

  #[test]
  fn random_bytes_check_the_destination_first_and_fill_all_of_it() {
    let mut harness = Harness::new(&[]);
    assert_eq!(ready(harness.guest().random_get(MIB, u32::MAX)), Err(FAULT));
    assert_eq!(ready(harness.guest().random_get(u32::MAX, 16)), Err(FAULT));
    assert_eq!(harness.spy.calls, 0);

    assert_eq!(ready(harness.guest().random_get(MIB, 200_000)), Ok(()));
    assert_eq!(harness.spy.largest, 64 * 1024);
    assert!(
      harness.memory[MIB as usize..MIB as usize + 200_000]
        .iter()
        .all(|byte| *byte == 7)
    );
    assert_eq!(harness.memory[MIB as usize + 200_000], 0);
  }

  #[test]
  fn poll_oneoff_takes_a_bounded_number_of_subscriptions_and_reads_the_clock_once() {
    let mut harness = Harness::new(&[]);
    // Absolute realtime clock subscriptions, all already due.
    for index in 0..=MAX_SUBSCRIPTIONS {
      let base = (MIB + SUBSCRIPTION_BYTES * index) as usize;
      harness.memory[base..base + 8].copy_from_slice(&u64::from(index).to_le_bytes());
      harness.memory[base + 8] = EVENT_CLOCK;
      harness.memory[base + 16..base + 20].copy_from_slice(&0_u32.to_le_bytes());
      harness.memory[base + 24..base + 32].copy_from_slice(&0_u64.to_le_bytes());
      harness.memory[base + 40..base + 42].copy_from_slice(&ABSTIME.to_le_bytes());
    }
    let events = 3 * MIB;
    assert_eq!(
      ready(
        harness
          .guest()
          .poll_oneoff(MIB, events, MAX_SUBSCRIPTIONS, OUT)
      ),
      Ok(())
    );
    assert_eq!(harness.count(), MAX_SUBSCRIPTIONS);
    assert_eq!(
      harness.spy.calls, 2,
      "the monotonic clock once, and the realtime clock once for them all"
    );

    harness.spy.calls = 0;
    assert_eq!(
      ready(
        harness
          .guest()
          .poll_oneoff(MIB, events, MAX_SUBSCRIPTIONS + 1, OUT)
      ),
      Err(INVAL)
    );
    assert_eq!(harness.spy.calls, 0, "refused before the kernel is asked");
  }

  #[test]
  fn a_count_over_u32_is_overflow_not_io() {
    let mut harness = Harness::new(&[(2 * MIB, 16)]);
    harness.spy.written = Some(u64::from(u32::MAX) + 1);
    assert_eq!(
      ready(harness.guest().fd_write(1, TABLE, 1, None, OUT)),
      Err(OVERFLOW)
    );
    assert_eq!(count(usize::MAX), Err(OVERFLOW));
  }

  /// The names in the dirents `fd_readdir` wrote at `buffer`, with each
  /// one's next cookie, leaving out one that was cut short.
  fn dirents(harness: &Harness, buffer: u32) -> Vec<(u64, String)> {
    let bytes = &harness.memory[buffer as usize..][..harness.count() as usize];
    let mut dirents = Vec::new();
    let mut rest = bytes;
    while rest.len() >= 24 {
      let next = u64::from_le_bytes(rest[..8].try_into().expect("eight bytes"));
      let len = u32::from_le_bytes(rest[16..20].try_into().expect("four bytes")) as usize;
      let Some(name) = rest.get(24..24 + len) else {
        break;
      };
      dirents.push((next, String::from_utf8(name.to_vec()).expect("utf-8")));
      rest = &rest[24 + len..];
    }
    dirents
  }

  fn kept(wasi: &Wasi) -> usize {
    wasi.listings.values().map(Paging::bytes).sum()
  }

  #[test]
  fn fd_readdir_keeps_a_page_of_each_directory_not_the_whole_of_it() {
    // A directory of 20,000 long names, started on 100 descriptors, would
    // keep half a GiB if each kept the whole listing.
    let mut harness = Harness::new(&[]);
    harness.spy.directory = (20_000, 250);
    for fd in 10..110 {
      assert_eq!(
        ready(harness.guest().fd_readdir(fd, MIB, 64, 0, OUT)),
        Ok(())
      );
      assert_eq!(dirents(&harness, MIB)[0].1, ".");
    }
    assert!(
      kept(&harness.wasi) <= LISTING_BYTES,
      "{}",
      kept(&harness.wasi)
    );

    // A guest-sized buffer gets a page to suit, not a whole one.
    harness.wasi.listings.clear();
    assert_eq!(
      ready(harness.guest().fd_readdir(10, MIB, 4096, 2, OUT)),
      Ok(())
    );
    assert!(kept(&harness.wasi) < 64 << 10, "{}", kept(&harness.wasi));
  }

  /// Every name `fd` lists, read `len` bytes at a time from cookie 0, and
  /// with `between` run before each call after the first.
  fn list(
    harness: &mut Harness,
    fd: u32,
    len: u32,
    between: impl Fn(&mut Harness),
  ) -> Vec<String> {
    let mut names = Vec::new();
    let mut cookie = 0;
    loop {
      if cookie != 0 {
        between(harness);
      }
      assert_eq!(
        ready(harness.guest().fd_readdir(fd, MIB, len, cookie, OUT)),
        Ok(())
      );
      let dirents = dirents(harness, MIB);
      let Some((next, _)) = dirents.last() else {
        return names;
      };
      cookie = *next;
      names.extend(dirents.into_iter().map(|(_, name)| name));
    }
  }

  #[test]
  fn fd_readdir_lists_a_directory_through_its_cookies_across_pages() {
    let mut harness = Harness::new(&[]);
    harness.spy.directory = (3000, 6);
    let mut expected = vec![".".to_owned(), "..".to_owned()];
    expected.extend((0..3000).map(|index| format!("{index:0>6}")));
    // Buffers that end partway through a dirent, and a page or less.
    for len in [31, 50, 4096, 1 << 16] {
      assert_eq!(list(&mut harness, 10, len, |_| {}), expected, "{len}");
    }
    // A descriptor whose page was let go pages through again to its cookie.
    let calls = harness.spy.calls;
    let evicted = list(&mut harness, 10, 4096, |harness| {
      harness.wasi.listings.clear();
    });
    assert_eq!(evicted, expected);
    assert!(harness.spy.calls > calls);
    // Others' pages go before a descriptor's own: four pages of 683 names
    // of 400 bytes are past the limit.
    harness.wasi.listings.clear();
    harness.spy.directory = (3000, 400);
    for fd in 11..15 {
      let status = ready(harness.guest().fd_readdir(fd, MIB, 1 << 14, 0, OUT));
      assert_eq!(status, Ok(()));
    }
    assert!(harness.wasi.listings.contains_key(&14));
    assert_eq!(harness.wasi.listings.len(), 3);
    assert!(kept(&harness.wasi) <= LISTING_BYTES);
  }
}
