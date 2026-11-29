use std::sync::Arc;

use pocket_abi::{
  Blocked, Clock, Errno, Gate, Kernel, Reply, Request, SysError, SysResult, Timestamp,
};

use crate::Wasi;
use crate::checkpoint::{Pending, Phase};

/// The most iovecs one `fd_read` or `fd_write` takes, as `IOV_MAX` does in
/// libc. More is `EINVAL`.
pub(crate) const MAX_VECTORS: u32 = 1024;

/// The most bytes one `fd_read` or `fd_write` moves. A guest can point any
/// number of iovecs at the same memory, so the sum of their lengths is not
/// bounded by its memory. A transfer that reaches this is short, which
/// callers already handle.
pub(crate) const MAX_TRANSFER: usize = 1 << 20;

pub(crate) use pocket_abi::preview1::{
  BADF, FAULT, INVAL, IO, NOSYS, NOTSUP, OVERFLOW, RANGE, Status, count, stdio, take,
};

pub(crate) struct Guest<'a> {
  pub(crate) memory: &'a mut [u8],
  pub(crate) wasi: &'a mut Wasi,
  pub(crate) kernel: &'a mut (dyn Kernel + Send),
  pub(crate) gate: Option<Arc<Gate>>,
}

impl Guest<'_> {
  async fn serve(&mut self, request: Request) -> SysResult<Reply> {
    let Some(gate) = self.gate.clone() else {
      return match self.kernel.begin(request) {
        Blocked::Ready(result) => result,
        Blocked::Waiting(waiting) => waiting.wait(),
      };
    };
    let opcode = request.opcode();
    if let Some(result) = self.wasi.checkpoint.replayed(opcode) {
      return result;
    }
    let request = self.resumed(request);
    let pending = Pending::of(&request);
    let result = match self.kernel.begin(request) {
      Blocked::Ready(result) => result,
      Blocked::Waiting(waiting) => {
        gate.refuse(self.refusal(pending));
        self.wasi.checkpoint.pending = Some(pending);
        let result = gate.wait(waiting).await;
        if gate.unwinding() {
          if let Err(error) = self.unwind(pending) {
            // The call is gone, so the import fails it; the command goes on.
            gate.rewind();
            return Err(error);
          }
          return result;
        }
        self.wasi.checkpoint.pending = None;
        result
      }
    };
    self.wasi.checkpoint.record(opcode, &result);
    result
  }

  /// Why the command can't be unwound while blocked in `pending`, if it
  /// can't. A read or write must be of a pipe, which this asks the kernel.
  fn refusal(&mut self, pending: Pending) -> Option<String> {
    if self.wasi.checkpoint.buffer.is_none() {
      return Some("the command has no Asyncify buffer to unwind into".to_owned());
    }
    if self.wasi.checkpoint.overflowed() {
      return Some(
        "the import made more kernel calls than its journal keeps, so it can't be \
         replayed"
          .to_owned(),
      );
    }
    let kind = match pending {
      Pending::Transfer { fd, .. } => match self.kernel.begin(Request::Fstat { fd }) {
        Blocked::Ready(Ok(Reply::Metadata(metadata))) => Some(metadata.kind),
        _ => None,
      },
      _ => None,
    };
    pending.refusal(kind)
  }

  /// The time on `clock`, if the kernel answers at once, as it does.
  fn clock(&mut self, clock: Clock) -> Option<Timestamp> {
    match self.kernel.begin(Request::Now { clock }) {
      Blocked::Ready(Ok(Reply::Time(time))) => Some(time),
      _ => None,
    }
  }

  /// Sets up the unwind out of the import blocked in `pending`, once the
  /// gate has dropped the call: Asyncify's buffer header, and for a sleep,
  /// when it ends on the realtime clock. The import then returns, and the
  /// closure around it starts the unwind.
  fn unwind(&mut self, pending: Pending) -> SysResult<()> {
    let buffer = self.wasi.checkpoint.buffer.ok_or_else(|| {
      SysError::new(Errno::Einval, "the command has no Asyncify buffer")
    })?;
    if let Pending::Sleep { until } = pending {
      let (Some(monotonic), Some(realtime)) =
        (self.clock(Clock::Monotonic), self.clock(Clock::Realtime))
      else {
        return Err(SysError::io("the clocks didn't answer"));
      };
      let left = until.as_nanos().saturating_sub(monotonic.as_nanos());
      self.wasi.checkpoint.wake_at =
        Some(Timestamp::from_nanos(realtime.as_nanos() + left));
    }
    let mut header = [0; 8];
    header[..4].copy_from_slice(&(buffer.start + 8).to_le_bytes());
    header[4..].copy_from_slice(&buffer.end.to_le_bytes());
    let start = buffer.start as usize;
    self
      .memory
      .get_mut(start..start + 8)
      .ok_or_else(|| SysError::io("the Asyncify buffer is out of bounds"))?
      .copy_from_slice(&header);
    self.wasi.checkpoint.phase = Phase::Unwinding;
    Ok(())
  }

  /// `request`, or for the sleep a rewound import was unwound in, the same
  /// sleep ending when it would have on the realtime clock, translated to
  /// this sandbox's monotonic clock.
  fn resumed(&mut self, request: Request) -> Request {
    let Request::Sleep { .. } = request else {
      return request;
    };
    let Some(wake_at) = self.wasi.checkpoint.wake_at.take() else {
      return request;
    };
    let (Some(monotonic), Some(realtime)) =
      (self.clock(Clock::Monotonic), self.clock(Clock::Realtime))
    else {
      return request;
    };
    let left = wake_at.as_nanos().saturating_sub(realtime.as_nanos());
    Request::Sleep {
      until: Timestamp::from_nanos(monotonic.as_nanos() + left),
    }
  }

  pub(crate) async fn call(&mut self, request: Request) -> Status<Reply> {
    take(self.serve(request).await)
  }

  pub(crate) async fn call_stdio(&mut self, fd: u32, request: Request) -> Status<Reply> {
    stdio(fd, self.serve(request).await)
  }

  pub(crate) fn range(&self, ptr: u32, len: u32) -> Status<std::ops::Range<usize>> {
    let start = ptr as usize;
    let end = start.checked_add(len as usize).ok_or(FAULT)?;
    if end > self.memory.len() {
      return Err(FAULT);
    }
    Ok(start..end)
  }

  pub(crate) fn bytes(&self, ptr: u32, len: u32) -> Status<&[u8]> {
    let range = self.range(ptr, len)?;
    Ok(&self.memory[range])
  }

  pub(crate) fn string(&self, ptr: u32, len: u32) -> Status<String> {
    String::from_utf8(self.bytes(ptr, len)?.to_vec()).map_err(|_| INVAL)
  }

  pub(crate) fn write(&mut self, ptr: u32, data: &[u8]) -> Status<()> {
    let len = u32::try_from(data.len()).map_err(|_| OVERFLOW)?;
    let range = self.range(ptr, len)?;
    self.memory[range].copy_from_slice(data);
    Ok(())
  }

  pub(crate) fn u8(&mut self, ptr: u32, value: u8) -> Status<()> {
    self.write(ptr, &[value])
  }

  pub(crate) fn u32(&mut self, ptr: u32, value: u32) -> Status<()> {
    self.write(ptr, &value.to_le_bytes())
  }

  pub(crate) fn u64(&mut self, ptr: u32, value: u64) -> Status<()> {
    self.write(ptr, &value.to_le_bytes())
  }

  /// The `N` bytes at `ptr`.
  fn array<const N: usize>(&self, ptr: u32) -> Status<[u8; N]> {
    self
      .memory
      .get(ptr as usize..)
      .and_then(<[u8]>::first_chunk::<N>)
      .copied()
      .ok_or(FAULT)
  }

  pub(crate) fn read_u16(&self, ptr: u32) -> Status<u16> {
    Ok(u16::from_le_bytes(self.array(ptr)?))
  }

  pub(crate) fn read_u32(&self, ptr: u32) -> Status<u32> {
    Ok(u32::from_le_bytes(self.array(ptr)?))
  }

  pub(crate) fn read_u64(&self, ptr: u32) -> Status<u64> {
    Ok(u64::from_le_bytes(self.array(ptr)?))
  }

  pub(crate) fn vectors(&self, ptr: u32, count: u32) -> Status<Vec<(u32, u32)>> {
    if count > MAX_VECTORS {
      return Err(INVAL);
    }
    (0..count)
      .map(|index| {
        let entry = ptr
          .checked_add(index.checked_mul(8).ok_or(FAULT)?)
          .ok_or(FAULT)?;
        Ok((self.read_u32(entry)?, self.read_u32(entry + 4)?))
      })
      .collect()
  }
}
