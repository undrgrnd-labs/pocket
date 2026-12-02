use std::collections::VecDeque;
use std::fmt;
use std::future::poll_fn;
use std::sync::{Arc, Mutex, MutexGuard};
use std::task::{Context, Poll, Waker};

use pocket_abi::{Errno, Interest, SysError, SysResult, lock};

use crate::wait::WaitList;

pub(crate) const CAPACITY: usize = 64 << 10;

#[derive(Default)]
struct Buffer {
  bytes: VecDeque<u8>,
  readers: usize,
  writers: usize,
  waiters: WaitList,
}

impl Buffer {
  fn wait(&mut self, key: &mut Option<u64>, context: &Context<'_>) {
    self.waiters.register(key, context.waker());
  }

  /// The waiters to wake, which the caller wakes once it has dropped the
  /// pipe's lock, so a waker never runs under it.
  #[must_use]
  fn waiters(&mut self) -> Vec<Waker> {
    self.waiters.take()
  }

  fn readable(&self) -> bool {
    !self.bytes.is_empty() || self.writers == 0
  }

  fn writable(&self) -> bool {
    self.bytes.len() < CAPACITY || self.readers == 0
  }
}

/// What the host has read from a pipe it drains: bytes that have left the
/// kernel, kept for the host to look at. It keeps at most `limit` bytes, the
/// most recent ones, so a guest that never stops writing can't grow it
/// without bound; the host empties it by taking what's there.
pub(crate) struct Retained {
  bytes: VecDeque<u8>,
  limit: usize,
}

impl Retained {
  pub(crate) fn new(limit: usize) -> Self {
    Self {
      bytes: VecDeque::new(),
      limit,
    }
  }

  fn push(&mut self, data: &[u8]) {
    // Only the last `limit` bytes can survive, so the rest needn't be copied.
    let data = &data[data.len().saturating_sub(self.limit)..];
    let excess = (self.bytes.len() + data.len()).saturating_sub(self.limit);
    self.bytes.drain(..excess.min(self.bytes.len()));
    self.bytes.extend(data);
  }

  fn all(&mut self) -> Vec<u8> {
    self.bytes.iter().copied().collect()
  }

  fn take(&mut self) -> Vec<u8> {
    std::mem::take(&mut self.bytes).into()
  }
}

pub(crate) type Drained = Arc<Mutex<Retained>>;

#[derive(Default)]
struct Pipe {
  buffer: Mutex<Buffer>,
  /// One of the sandbox's own stdio pipes, which `fstat` reports as a
  /// character stream, as the terminal it stands for.
  terminal: bool,
  /// Where the host's read end puts what it reads, on a pipe the host
  /// drains. The host reads such a pipe whenever the kernel asks, so a writer
  /// never waits for it: see [`End::write`].
  drained: Option<Drained>,
}

fn wake(waiters: Vec<Waker>) {
  for waiter in waiters {
    waiter.wake();
  }
}

impl Pipe {
  fn buffer(&self) -> MutexGuard<'_, Buffer> {
    lock(&self.buffer)
  }

  /// Moves everything buffered to the host, on a pipe the host drains. The
  /// pipe's lock is held throughout, so bytes reach the host in the order
  /// they were written. It returns the waiters to wake.
  #[must_use]
  fn drain(&self, buffer: &mut Buffer) -> Vec<Waker> {
    if let Some(drained) = &self.drained
      && !buffer.bytes.is_empty()
    {
      lock(drained).push(buffer.bytes.make_contiguous());
      buffer.bytes.clear();
      return buffer.waiters();
    }
    Vec::new()
  }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Side {
  Read,
  Write,
}

pub(crate) struct End {
  pipe: Arc<Pipe>,
  side: Side,
}

impl fmt::Debug for End {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("End")
      .field("side", &self.side)
      .finish_non_exhaustive()
  }
}

pub(crate) fn pipe() -> (Arc<End>, Arc<End>) {
  ends(Pipe::default())
}

/// One of the sandbox's own stdio pipes. With `drained`, the host drains it
/// into `drained`, as it does stdout and stderr; without, the host writes to
/// it, as it does stdin.
pub(crate) fn terminal(drained: Option<Drained>) -> (Arc<End>, Arc<End>) {
  ends(Pipe {
    terminal: true,
    drained,
    ..Pipe::default()
  })
}

fn ends(pipe: Pipe) -> (Arc<End>, Arc<End>) {
  let pipe = Arc::new(pipe);
  {
    let mut buffer = pipe.buffer();
    buffer.readers = 1;
    buffer.writers = 1;
  }
  (
    Arc::new(End {
      pipe: Arc::clone(&pipe),
      side: Side::Read,
    }),
    Arc::new(End {
      pipe,
      side: Side::Write,
    }),
  )
}

fn broken() -> SysError {
  SysError::new(Errno::Epipe, "the pipe has no readers")
}

impl End {
  pub(crate) fn side(&self) -> Side {
    self.side
  }

  /// Whether this is one of the sandbox's own stdio pipes.
  pub(crate) fn terminal(&self) -> bool {
    self.pipe.terminal
  }

  /// Moves what's buffered to the host, on a pipe the host drains.
  pub(crate) fn drain(&self) {
    let waiters = self.pipe.drain(&mut self.pipe.buffer());
    wake(waiters);
  }

  /// What the host has drained from this pipe and not taken, after draining
  /// what's buffered now, a copy of at most the retained limit's worth of
  /// the most recent bytes; empty on a pipe the host doesn't drain.
  pub(crate) fn drained(&self) -> Vec<u8> {
    self.retained(Retained::all)
  }

  /// Like [`drained`](Self::drained), but empties what the host has kept, so
  /// the next call returns only what was written since.
  pub(crate) fn take_drained(&self) -> Vec<u8> {
    self.retained(Retained::take)
  }

  /// Reads only bytes already outside the kernel pipe.
  pub(crate) fn kept(&self, take: bool) -> Vec<u8> {
    self.pipe.drained.as_ref().map_or_else(Vec::new, |drained| {
      let mut drained = lock(drained);
      if take { drained.take() } else { drained.all() }
    })
  }

  fn retained(&self, read: impl FnOnce(&mut Retained) -> Vec<u8>) -> Vec<u8> {
    let waiters = self.pipe.drain(&mut self.pipe.buffer());
    wake(waiters);
    self
      .pipe
      .drained
      .as_ref()
      .map_or_else(Vec::new, |drained| read(&mut lock(drained)))
  }

  /// A place in this end's pipe's wait list, given up when it's dropped.
  pub(crate) fn waiter(&self) -> Waiter<'_> {
    Waiter {
      pipe: &self.pipe,
      key: None,
    }
  }

  pub(crate) async fn read(&self, len: u32) -> SysResult<Vec<u8>> {
    let mut waiter = self.waiter();
    poll_fn(|context| {
      let mut buffer = self.pipe.buffer();
      if buffer.bytes.is_empty() {
        if buffer.writers == 0 || len == 0 {
          return Poll::Ready(Ok(Vec::new()));
        }
        buffer.wait(&mut waiter.key, context);
        return Poll::Pending;
      }
      let take = buffer.bytes.len().min(len as usize);
      let bytes: Vec<u8> = buffer.bytes.drain(..take).collect();
      let waiters = buffer.waiters();
      drop(buffer);
      wake(waiters);
      Poll::Ready(Ok(bytes))
    })
    .await
  }

  /// Writes as much of `data` as there's room for, waiting while the pipe
  /// is full. On a pipe the host drains, the host's end is always ready to
  /// read, so a write never waits and always takes all of `data`: whatever
  /// doesn't fit goes to the host, after everything buffered before it.
  pub(crate) async fn write(&self, data: &[u8]) -> SysResult<u64> {
    let mut waiter = self.waiter();
    poll_fn(|context| self.poll_write(data, Some((context, &mut waiter.key)))).await
  }

  pub(crate) fn try_write(&self, data: &[u8]) -> SysResult<u64> {
    match self.poll_write(data, None) {
      Poll::Ready(result) => result,
      Poll::Pending => Err(SysError::new(Errno::Eagain, "the pipe is full")),
    }
  }

  fn poll_write(
    &self,
    data: &[u8],
    context: Option<(&Context<'_>, &mut Option<u64>)>,
  ) -> Poll<SysResult<u64>> {
    let mut buffer = self.pipe.buffer();
    if buffer.readers == 0 {
      return Poll::Ready(Err(broken()));
    }
    let room = CAPACITY.saturating_sub(buffer.bytes.len());
    if let Some(drained) = &self.pipe.drained
      && data.len() > room
    {
      let mut drained = lock(drained);
      drained.push(buffer.bytes.make_contiguous());
      drained.push(data);
      drop(drained);
      buffer.bytes.clear();
      let waiters = buffer.waiters();
      drop(buffer);
      wake(waiters);
      return Poll::Ready(Ok(data.len() as u64));
    }
    if room == 0 && !data.is_empty() {
      if let Some((context, key)) = context {
        buffer.wait(key, context);
      }
      return Poll::Pending;
    }
    let take = room.min(data.len());
    buffer.bytes.extend(&data[..take]);
    let waiters = buffer.waiters();
    drop(buffer);
    wake(waiters);
    Poll::Ready(Ok(take as u64))
  }

  /// Whether this end is ready for `interest`; if it isn't, `waiter`
  /// waits for it to change.
  pub(crate) fn ready(
    &self,
    interest: Interest,
    waiter: &mut Waiter<'_>,
    context: &Context<'_>,
  ) -> bool {
    let mut buffer = self.pipe.buffer();
    let ready = match (self.side, interest) {
      (Side::Read, Interest::Readable) => buffer.readable(),
      (Side::Write, Interest::Writable) => {
        self.pipe.drained.is_some() || buffer.writable()
      }
      _ => true,
    };
    if !ready {
      buffer.wait(&mut waiter.key, context);
    }
    ready
  }

  pub(crate) fn buffered(&self) -> u64 {
    self.pipe.buffer().bytes.len() as u64
  }

  /// Tells this end's pipe from every other pipe alive, for as long as it is.
  pub(crate) fn pipe_id(&self) -> usize {
    Arc::as_ptr(&self.pipe) as usize
  }

  /// What's buffered in this end's pipe, and how many read and write ends
  /// it has.
  pub(crate) fn snapshot(&self) -> (Vec<u8>, usize, usize) {
    let buffer = self.pipe.buffer();
    (
      buffer.bytes.iter().copied().collect(),
      buffer.readers,
      buffer.writers,
    )
  }

  /// Puts `bytes` in this end's pipe after what's there, as a restore does
  /// with what a pipe held. It ignores the pipe's capacity, which the bytes
  /// fitted in when they were saved.
  pub(crate) fn fill(&self, bytes: &[u8]) {
    let mut buffer = self.pipe.buffer();
    buffer.bytes.extend(bytes);
    let waiters = buffer.waiters();
    drop(buffer);
    wake(waiters);
  }

  /// Another end on the same side of the same pipe, counted among its
  /// readers or writers until it's dropped.
  pub(crate) fn another(&self) -> Arc<Self> {
    {
      let mut buffer = self.pipe.buffer();
      match self.side {
        Side::Read => buffer.readers += 1,
        Side::Write => buffer.writers += 1,
      }
    }
    Arc::new(Self {
      pipe: Arc::clone(&self.pipe),
      side: self.side,
    })
  }
}

/// A place in a pipe's wait list, which a read, a write or a poll waits
/// in, given up when it's dropped, so a wait that's cancelled leaves
/// nothing behind on the pipe.
pub(crate) struct Waiter<'a> {
  pipe: &'a Pipe,
  key: Option<u64>,
}

impl Drop for Waiter<'_> {
  fn drop(&mut self) {
    if let Some(key) = self.key {
      self.pipe.buffer().waiters.remove(key);
    }
  }
}

impl Drop for End {
  fn drop(&mut self) {
    let mut buffer = self.pipe.buffer();
    match self.side {
      Side::Read => buffer.readers -= 1,
      Side::Write => buffer.writers -= 1,
    }
    let waiters = buffer.waiters();
    drop(buffer);
    wake(waiters);
  }
}

#[cfg(test)]
mod tests {
  use std::future::Future;
  use std::pin::pin;
  use std::task::{Context, Poll, Waker};

  use pocket_abi::Errno;

  use super::{CAPACITY, Retained, pipe, terminal};

  fn now<F: Future>(future: F) -> Poll<F::Output> {
    pin!(future).poll(&mut Context::from_waker(Waker::noop()))
  }

  #[test]
  fn a_full_pipe_waits_and_a_closed_one_breaks() {
    let (read, write) = pipe();
    let big = vec![7_u8; CAPACITY + 10];
    assert_eq!(now(write.write(&big)), Poll::Ready(Ok(CAPACITY as u64)));
    assert!(now(write.write(&big)).is_pending());
    drop(read);
    match now(write.write(b"x")) {
      Poll::Ready(Err(error)) => assert_eq!(error.errno, Errno::Epipe),
      other => panic!("expected EPIPE, got {other:?}"),
    }
  }

  #[test]
  fn a_nonblocking_write_does_not_register_a_waiter() {
    let (read, write) = pipe();
    assert_eq!(write.try_write(&vec![7; CAPACITY]), Ok(CAPACITY as u64));
    assert_eq!(write.try_write(b"later").unwrap_err().errno, Errno::Eagain);
    assert!(write.pipe.buffer().waiters.is_empty());
    assert_eq!(now(read.read(1)), Poll::Ready(Ok(vec![7])));
    assert_eq!(write.try_write(b"ab"), Ok(1));
    assert!(write.pipe.buffer().waiters.is_empty());
    drop(read);
    assert_eq!(write.try_write(b"closed").unwrap_err().errno, Errno::Epipe);
  }

  #[test]
  fn a_drained_pipe_never_waits_and_keeps_the_order() {
    let drained = std::sync::Arc::new(std::sync::Mutex::new(Retained::new(1 << 20)));
    let (read, write) = terminal(Some(std::sync::Arc::clone(&drained)));
    assert!(read.terminal() && write.terminal());
    let first = vec![1_u8; CAPACITY - 1];
    let second = vec![2_u8; CAPACITY + 10];
    assert_eq!(
      now(write.write(&first)),
      Poll::Ready(Ok(first.len() as u64))
    );
    assert_eq!(
      now(write.write(&second)),
      Poll::Ready(Ok(second.len() as u64))
    );
    assert_eq!(write.buffered(), 0);
    assert_eq!(now(write.write(b"tail")), Poll::Ready(Ok(4)));
    assert_eq!(write.buffered(), 4);
    let mut expected = first;
    expected.extend(second);
    expected.extend(b"tail");
    assert_eq!(read.drained(), expected);
    assert_eq!(write.buffered(), 0);
    let context = Context::from_waker(Waker::noop());
    let mut waiter = write.waiter();
    assert!(write.ready(pocket_abi::Interest::Writable, &mut waiter, &context));
  }

  #[test]
  fn a_drained_pipe_keeps_the_most_recent_bytes_and_empties_when_taken() {
    let drained = std::sync::Arc::new(std::sync::Mutex::new(Retained::new(10)));
    let (read, write) = terminal(Some(drained));
    assert_eq!(now(write.write(b"abcdef")), Poll::Ready(Ok(6)));
    assert_eq!(now(write.write(b"ghijkl")), Poll::Ready(Ok(6)));
    assert_eq!(read.drained(), b"cdefghijkl");
    assert_eq!(read.drained(), b"cdefghijkl");
    // One write bigger than the limit keeps only its own tail.
    let big: Vec<u8> = (0..=255).collect();
    assert_eq!(now(write.write(&big)), Poll::Ready(Ok(256)));
    assert_eq!(read.take_drained(), &big[246..]);
    assert_eq!(read.take_drained(), b"");
    assert_eq!(now(write.write(b"after")), Poll::Ready(Ok(5)));
    assert_eq!(read.take_drained(), b"after");
  }
}
