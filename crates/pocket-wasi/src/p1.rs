use pocket_abi::preview1::{
  CWD_FD as CWD, FDFLAGS_APPEND, LOOKUP_FOLLOW, ROOT, clock, fdstat, filestat, filetype,
  nanos, open_flags, prestat, whence,
};
use pocket_abi::{
  AttrTarget, Clock, Fd, Kind, Metadata, PathRef, READDIR_PAGE, RemoveKind, RenameMode,
  Reply, Request, TimeSet, Timestamp, Whence, mode,
};

use crate::Append;
use crate::guest::{
  BADF, Guest, INVAL, IO, MAX_TRANSFER, NOSYS, NOTSUP, RANGE, Status, count, take,
};

const FST_ATIM: u32 = 1;
const FST_ATIM_NOW: u32 = 2;
const FST_MTIM: u32 = 4;
const FST_MTIM_NOW: u32 = 8;
const EVENT_CLOCK: u8 = 0;
const SUBSCRIPTION_BYTES: u32 = 48;
const EVENT_BYTES: u32 = 32;
const ABSTIME: u16 = 1;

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

  async fn listing(&mut self, fd: Fd) -> Status<Vec<(String, Kind)>> {
    let mut listing = vec![
      (".".to_owned(), Kind::Directory),
      ("..".to_owned(), Kind::Directory),
    ];
    let mut cursor = None;
    loop {
      let (entries, next) = take(
        self
          .call(Request::Readdir {
            path: at(fd, ".".to_owned()),
            cursor,
            limit: READDIR_PAGE,
          })
          .await?
          .entries(),
      )?;
      listing.extend(entries.into_iter().map(|entry| (entry.name, entry.kind)));
      match next {
        Some(next) => cursor = Some(next),
        None => return Ok(listing),
      }
    }
  }

  pub(crate) async fn fd_readdir(
    &mut self,
    fd: Fd,
    buffer: u32,
    len: u32,
    cookie: u64,
    out: u32,
  ) -> Status<()> {
    if cookie == 0 || !self.wasi.listings.contains_key(&fd) {
      let listing = self.listing(fd).await?;
      self.wasi.listings.insert(fd, listing);
    }
    let start = usize::try_from(cookie).map_err(|_| INVAL)?;
    let mut bytes = Vec::new();
    if let Some(listing) = self.wasi.listings.get(&fd) {
      for (index, (name, kind)) in listing.iter().enumerate().skip(start) {
        if bytes.len() >= len as usize {
          break;
        }
        bytes.extend_from_slice(&(index as u64 + 1).to_le_bytes());
        bytes.extend_from_slice(&0_u64.to_le_bytes());
        bytes.extend_from_slice(
          &u32::try_from(name.len()).map_err(|_| INVAL)?.to_le_bytes(),
        );
        bytes.push(filetype(*kind));
        bytes.extend_from_slice(&[0; 3]);
        bytes.extend_from_slice(name.as_bytes());
      }
    }
    bytes.truncate(len as usize);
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
    if count == 0 {
      return Err(INVAL);
    }
    let now = u128::from(self.now(Clock::Monotonic).await?);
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
              now + timeout.saturating_sub(u128::from(self.now(Clock::Realtime).await?))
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

  use pocket_abi::{CallId, Kernel, Reply, Request, SysResult};

  use crate::Wasi;
  use crate::guest::{FAULT, Guest, INVAL, MAX_TRANSFER, OVERFLOW, count};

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
        Request::Random { len } => {
          // In pieces, as the sandbox answers.
          let len = (len as usize).min(64 * 1024);
          self.largest = self.largest.max(len);
          Reply::Bytes(vec![7; len])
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
  fn a_count_over_u32_is_overflow_not_io() {
    let mut harness = Harness::new(&[(2 * MIB, 16)]);
    harness.spy.written = Some(u64::from(u32::MAX) + 1);
    assert_eq!(
      ready(harness.guest().fd_write(1, TABLE, 1, None, OUT)),
      Err(OVERFLOW)
    );
    assert_eq!(count(usize::MAX), Err(OVERFLOW));
  }
}
