use std::collections::HashMap;
use std::io::{Read, Write};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use flate2::Compression;
use flate2::read::DeflateDecoder;
use flate2::write::DeflateEncoder;
use pocket_abi::{
  CallId, Clock, Error, Kernel, Limits, Reply, Request, SysError, SysResult, Timestamp,
  lock, splitmix64,
};
use sha2::{Digest, Sha256};

use crate::{BoxedKernel, Snapshot, WasmRunner};

const MAGIC: &[u8; 8] = b"PKPARK01";
/// The unit a parked image diffs memory in.
const PARK_PAGE_BYTES: usize = 4096;
/// The fixed part of a parked image: magic, base digest, header length,
/// memory length, page count.
const FIXED_BYTES: usize = MAGIC.len() + 32 + 4 + 8 + 4;

struct Base {
  memory: Vec<u8>,
  digest: [u8; 32],
}

type Bases = Mutex<HashMap<String, Arc<Base>>>;

fn bases() -> MutexGuard<'static, HashMap<String, Arc<Base>>> {
  static BASES: OnceLock<Bases> = OnceLock::new();
  lock(BASES.get_or_init(Bases::default))
}

fn base(limits: &Limits) -> Result<Arc<Base>, Error> {
  let key = serde_json::to_string(limits).expect("plain data encodes as JSON");
  if let Some(base) = bases().get(&key) {
    return Ok(Arc::clone(base));
  }
  let base = Arc::new(build_base(limits)?);
  bases().insert(key, Arc::clone(&base));
  Ok(base)
}

/// The kernel a base engine boots under. It answers the requests the guest
/// makes about itself (time, random bytes, environment, arguments, working
/// directory), with the same fixed values every time so that every process
/// boots the same base. The base never serves a call: asynchronous requests
/// stay pending and blocking ones fail.
struct Booting {
  seed: u64,
}

impl Booting {
  const SEED: u64 = 0x9E37_79B9_7F4A_7C15;

  fn local(&mut self, request: &Request) -> Option<SysResult<Reply>> {
    Some(Ok(match request {
      Request::Now {
        clock: Clock::Realtime | Clock::Monotonic,
      } => Reply::Time(Timestamp::ZERO),
      Request::Random { len } => {
        let len = *len as usize;
        let mut bytes = Vec::with_capacity(len);
        while bytes.len() < len {
          bytes.extend_from_slice(&splitmix64(&mut self.seed).to_le_bytes());
        }
        bytes.truncate(len);
        Reply::Bytes(bytes)
      }
      Request::Environ => Reply::Pairs(Vec::new()),
      Request::Args => Reply::Strings(Vec::new()),
      Request::Cwd => Reply::Path("/".to_owned()),
      Request::Yield => Reply::Unit,
      _ => return None,
    }))
  }
}

impl Kernel for Booting {
  fn submit(&mut self, _call: CallId, request: Request) -> Option<SysResult<Reply>> {
    self.local(&request)
  }

  fn block(&mut self, request: Request) -> SysResult<Reply> {
    self.local(&request).unwrap_or_else(|| {
      Err(SysError::unsupported(format!(
        "blocking {}",
        request.name()
      )))
    })
  }
}

fn build_base(limits: &Limits) -> Result<Base, Error> {
  let fresh = WasmRunner::with_limits(
    Box::new(Booting {
      seed: Booting::SEED,
    }),
    *limits,
  )?;
  let memory = fresh.memory_image().to_vec();
  let digest = Sha256::digest(&memory).into();
  Ok(Base { memory, digest })
}

fn io(error: &std::io::Error) -> Error {
  SysError::from_io(Path::new("park image"), error).into()
}

fn malformed(what: &str) -> Error {
  Error::host(format!("the park image is malformed: {what}"))
}

struct Reader<'a> {
  bytes: &'a [u8],
  at: usize,
}

impl<'a> Reader<'a> {
  fn take(&mut self, len: usize, what: &str) -> Result<&'a [u8], Error> {
    let end = self.at.checked_add(len).ok_or_else(|| malformed(what))?;
    let slice = self
      .bytes
      .get(self.at..end)
      .ok_or_else(|| malformed(what))?;
    self.at = end;
    Ok(slice)
  }

  fn u32(&mut self, what: &str) -> Result<u32, Error> {
    let bytes = self.take(4, what)?;
    Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
  }

  fn u64(&mut self, what: &str) -> Result<u64, Error> {
    let bytes = self.take(8, what)?;
    let mut word = [0; 8];
    word.copy_from_slice(bytes);
    Ok(u64::from_le_bytes(word))
  }
}

impl WasmRunner {
  /// The engine as a parked image: a header, and only the 4 KiB pages of
  /// linear memory that differ from a freshly started engine's, compressed.
  /// An idle engine's image is far smaller than its [`Snapshot`], but it can
  /// only be [unparked](Self::unpark) where the same base is built again,
  /// from the same limits and engine.
  ///
  /// Laid out as, little-endian:
  ///
  /// ```text
  /// "PKPARK01" | SHA-256 of the base memory: 32 bytes
  /// | header length: u32 | header: a Snapshot encoded with no memory
  /// | memory length: u64 | changed page count: u32 | each page index: u32
  /// | the changed pages in order, deflate-compressed
  /// ```
  ///
  /// A page past the end of the base counts as unchanged if it's all zero.
  pub fn park(&mut self) -> Result<Vec<u8>, Error> {
    crate::library::imageable(self.store.data())?;
    let base = base(&self.limits)?;
    let header = self.header().encode()?;
    let memory = self.memory.data(&self.store);
    let mut changed = Vec::new();
    let mut payload = DeflateEncoder::new(Vec::new(), Compression::fast());
    for (index, page) in memory.chunks(PARK_PAGE_BYTES).enumerate() {
      let start = index * PARK_PAGE_BYTES;
      let same = match base.memory.get(start..start + page.len()) {
        Some(original) => original == page,
        None => page.iter().all(|byte| *byte == 0),
      };
      if !same {
        changed.push(u32::try_from(index).map_err(|_| malformed("page index"))?);
        payload.write_all(page).map_err(|error| io(&error))?;
      }
    }
    let payload = payload.finish().map_err(|error| io(&error))?;

    let mut image =
      Vec::with_capacity(FIXED_BYTES + header.len() + changed.len() * 4 + payload.len());
    image.extend_from_slice(MAGIC);
    image.extend_from_slice(&base.digest);
    image.extend_from_slice(
      &u32::try_from(header.len())
        .map_err(|_| malformed("header"))?
        .to_le_bytes(),
    );
    image.extend_from_slice(&header);
    image.extend_from_slice(&(memory.len() as u64).to_le_bytes());
    image.extend_from_slice(
      &u32::try_from(changed.len())
        .map_err(|_| malformed("page count"))?
        .to_le_bytes(),
    );
    for index in &changed {
      image.extend_from_slice(&index.to_le_bytes());
    }
    image.extend_from_slice(&payload);
    Ok(image)
  }

  /// Resumes a parked image over its unchanged live kernel.
  pub fn unpark(
    kernel: BoxedKernel,
    limits: Limits,
    fuel_per_slice: Option<u64>,
    image: &[u8],
  ) -> Result<Self, Error> {
    let mut reader = Reader {
      bytes: image,
      at: 0,
    };
    if reader.take(MAGIC.len(), "magic")? != MAGIC {
      return Err(Error::host("these bytes are not a park image"));
    }
    let digest = reader.take(32, "base digest")?;
    let base = base(&limits)?;
    if digest != base.digest {
      return Err(Error::host(
        "the park image was taken against a different base image",
      ));
    }
    let header_len = reader.u32("header length")? as usize;
    let header = Snapshot::decode(reader.take(header_len, "header")?)?;
    let memory_len = usize::try_from(reader.u64("memory length")?)
      .map_err(|_| malformed("memory length"))?;
    if memory_len > limits.wasm_memory_bytes {
      return Err(malformed("memory length is over the memory limit"));
    }
    let count = reader.u32("page count")? as usize;
    // Every changed page has an index here, so a count the rest of the image
    // can't hold is corrupt, and no larger than the memory has pages.
    if count > memory_len.div_ceil(PARK_PAGE_BYTES)
      || count > (image.len() - reader.at) / 4
    {
      return Err(malformed("page count"));
    }
    let mut indices = Vec::with_capacity(count);
    for _ in 0..count {
      indices.push(reader.u32("page index")? as usize);
    }
    let payload = &image[reader.at..];

    // The pages go straight into the new engine's memory, rather than into a
    // buffer that's then copied over it.
    let mut runner = Self::build(
      kernel,
      limits,
      fuel_per_slice.map(|fuel| fuel.max(1)),
      Some(&header),
    )?;
    runner.accepts(&header)?;
    runner.grow_to(memory_len)?;
    let memory = &mut runner.memory.data_mut(&mut runner.store)[..memory_len];
    let shared = base.memory.len().min(memory_len);
    memory[..shared].copy_from_slice(&base.memory[..shared]);
    memory[shared..].fill(0);
    let mut decoder = DeflateDecoder::new(payload);
    for index in indices {
      let start = index
        .checked_mul(PARK_PAGE_BYTES)
        .ok_or_else(|| malformed("page index"))?;
      let end = (start + PARK_PAGE_BYTES).min(memory_len);
      let page = memory
        .get_mut(start..end)
        .ok_or_else(|| malformed("page outside memory"))?;
      decoder.read_exact(page).map_err(|error| io(&error))?;
    }
    runner.restore_stack_pointer(&header)?;
    Ok(runner)
  }
}

#[cfg(test)]
mod tests {
  use pocket_abi::Limits;

  #[test]
  fn base_images_are_identical_across_builds() {
    let first = super::build_base(&Limits::default()).expect("first");
    let second = std::thread::spawn(|| super::build_base(&Limits::default()))
      .join()
      .expect("thread")
      .expect("second");
    assert_eq!(first.digest, second.digest);
  }
}
