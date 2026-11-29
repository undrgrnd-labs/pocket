//! Whole-file and whole-stream helpers for the host, which run the
//! [`Request`]s every embedder would otherwise write out.

use pocket_abi::{Fd, OpenFlags, READ_CHUNK, Reply, Request, SysResult, block_on, mode};

use super::{Process, STDERR, Sandbox};

/// What [`Sandbox::write_all`] sends in one write: a pipe takes no more than
/// this much at a time, so sending the rest of a large input would only be
/// copied and dropped.
const WRITE_CHUNK: usize = 1 << 16;

impl Sandbox {
  /// Reads the whole file at `path`, as the host.
  pub fn read_file(&self, path: &str) -> SysResult<Vec<u8>> {
    self
      .request(Request::read_file(path))
      .and_then(Reply::bytes)
  }

  /// Replaces the file at `path`, as the host, creating it with `mode` if
  /// it's missing.
  pub fn write_file(&self, path: &str, data: &[u8], mode: u32) -> SysResult<()> {
    self
      .request(Request::WriteFile {
        path: path.into(),
        data: data.to_vec(),
        flags: OpenFlags::create_truncate(),
        mode,
        atomic: false,
      })
      .map(drop)
  }

  /// Makes the directory `path`, and its parents where they're missing.
  pub fn mkdir_all(&self, path: &str) -> SysResult<()> {
    self
      .request(Request::Mkdir {
        path: path.into(),
        recursive: true,
        mode: mode::DIR,
      })
      .map(drop)
  }

  /// Writes all of `data` to `fd`, as the host.
  pub fn write_all(&self, fd: Fd, mut data: &[u8]) -> SysResult<()> {
    while !data.is_empty() {
      let written = self
        .request(Request::Write {
          fd,
          offset: None,
          data: data[..data.len().min(WRITE_CHUNK)].to_vec(),
        })
        .and_then(Reply::count)?;
      let written = usize::try_from(written)
        .unwrap_or(data.len())
        .min(data.len());
      data = &data[written..];
    }
    Ok(())
  }

  /// Closes `fd`, as the host.
  pub fn close(&self, fd: Fd) -> SysResult<()> {
    self.request(Request::Close { fd }).map(drop)
  }

  /// Reads `fd` to the end of the stream, as the host, and closes it. The fd
  /// is closed whether or not a read failed; the first error is the one
  /// returned.
  pub fn drain(&self, fd: Fd) -> SysResult<Vec<u8>> {
    let mut bytes = Vec::new();
    let result = loop {
      match self
        .request(Request::Read {
          fd,
          offset: None,
          len: READ_CHUNK,
        })
        .and_then(Reply::bytes)
      {
        Ok(chunk) if chunk.is_empty() => break Ok(()),
        Ok(chunk) => bytes.extend(chunk),
        Err(error) => break Err(error),
      }
    };
    let closed = self.close(fd);
    result.and(closed).map(|()| bytes)
  }
}

impl Process {
  /// Writes diagnostics without waiting for pipe readers.
  pub fn report(&self, message: &str) -> SysResult<()> {
    let _admission = self.inner.world.capture.admit()?;
    let mut data = message.trim_end().as_bytes().to_vec();
    data.push(b'\n');
    let request = Request::Write {
      fd: STDERR,
      offset: None,
      data,
    };
    if let Some(error) = self.inner.refused(&request) {
      return Err(error);
    }
    let request = self.inner.counted(request);
    block_on(self.inner.guarded_io(request, None, false)).map(drop)
  }
}

#[cfg(test)]
mod tests {
  use pocket_abi::{Reply, Request};

  use crate::Sandbox;

  /// Feeds `data` through a pipe with `write_all` while another thread
  /// drains it, and returns what came out.
  fn through_a_pipe(data: &[u8]) -> Vec<u8> {
    let sandbox = Sandbox::builder().build().expect("sandbox");
    let Reply::Pipe { read, write } = sandbox.request(Request::Pipe).expect("pipe")
    else {
      panic!("expected a pipe");
    };
    std::thread::scope(|scope| {
      let reader = scope.spawn(|| sandbox.drain(read).expect("drain"));
      sandbox.write_all(write, data).expect("write_all");
      sandbox.close(write).expect("close");
      reader.join().expect("reader")
    })
  }

  #[test]
  fn write_all_delivers_input_larger_than_a_pipe_in_order() {
    let data: Vec<u8> = (0..300_000_u32)
      .map(|index| u8::try_from(index % 251).expect("a byte"))
      .collect();
    assert_eq!(through_a_pipe(&data), data);
    assert_eq!(through_a_pipe(&[]), Vec::<u8>::new());
  }
}
