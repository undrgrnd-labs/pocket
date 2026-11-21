#![allow(
  unsafe_code,
  reason = "the submit, block and invoke imports are the boundary the host serves"
)]

use pocket_abi::{
  CallId, Kernel, Reply, Request, Submission, Submitted, SysError, SysResult, buffers,
  engine,
};

use crate::v1::{block, invoke, submit};

#[derive(Debug, Default)]
pub struct ImportedKernel;

fn exchange<T: serde::de::DeserializeOwned>(
  request: &impl serde::Serialize,
  call: unsafe extern "C" fn(u32, u32, u32, u32) -> u64,
) -> SysResult<T> {
  let (encoded, attached) =
    buffers::encode(request).map_err(|error| SysError::io(error.to_string()))?;

  let too_large = |_| SysError::invalid("the request is too large");
  let mut table = Vec::with_capacity(attached.len() * 2);
  for buffer in &attached {
    table.push(buffer.as_ptr() as u32);
    table.push(u32::try_from(buffer.len()).map_err(too_large)?);
  }
  let count = u32::try_from(attached.len()).map_err(too_large)?;
  let ptr = encoded.as_ptr() as u32;
  let len = u32::try_from(encoded.len()).map_err(too_large)?;

  // SAFETY: `call` is the host's `submit`, `block` or `invoke` import. `ptr` and `len` describe
  // `encoded`, and `table` and `count` the pairs of pointer and length for `attached`.
  // All of them stay alive until the call returns, and the host only reads them during
  // it.
  let packed = unsafe { call(ptr, len, table.as_ptr() as u32, count) };
  drop((encoded, attached, table));

  let (header, attached) = adopt(packed).map_err(SysError::io)?;
  buffers::decode(&header, attached).map_err(|error| SysError::io(error.to_string()))
}

unsafe fn take(ptr: u32, len: u32) -> Vec<u8> {
  if len == 0 {
    return Vec::new();
  }
  // SAFETY: the host allocated this block with `pocket_v1_alloc`, as one `len`-byte
  // block, and gives its ownership to the engine here. `take` is called once per block,
  // so it is freed once.
  unsafe {
    Box::from_raw(std::ptr::slice_from_raw_parts_mut(
      ptr as usize as *mut u8,
      len as usize,
    ))
  }
  .into_vec()
}

pub(crate) fn adopt(packed: u64) -> Result<(Vec<u8>, Vec<Vec<u8>>), String> {
  let (ptr, len) = engine::unpack(packed);
  if ptr == 0 {
    // The host answers 0 when `pocket_v1_alloc` found no room for its reply.
    return Err("the engine ran out of memory for the host's reply".to_owned());
  }
  if len < 4 {
    return Err("the host returned a malformed reply".to_owned());
  }
  // SAFETY: the host's reply is a pointer and length of a block it allocated with
  // `pocket_v1_alloc`, which `take` frees. `ptr` isn't 0 and `len` is at least 4
  // (checked above).
  let mut descriptor = unsafe { take(ptr, len) };
  let word = |at: usize| {
    u32::from_le_bytes([
      descriptor[at],
      descriptor[at + 1],
      descriptor[at + 2],
      descriptor[at + 3],
    ])
  };
  let count = word(0) as usize;
  let start = 4 + count * 8;
  if descriptor.len() < start {
    return Err("the host returned a malformed reply".to_owned());
  }
  let attached = (0..count)
    .map(|index| {
      let at = 4 + index * 8;
      // SAFETY: each entry of the descriptor names a block the host allocated with
      // `pocket_v1_alloc`, and each is taken once.
      unsafe { take(word(at), word(at + 4)) }
    })
    .collect();
  descriptor.drain(..start);
  Ok((descriptor, attached))
}

/// Calls the library of package `library` with `request` through the host's
/// `invoke`, and returns its reply.
pub(crate) fn invoke_library(library: String, request: Vec<u8>) -> SysResult<Vec<u8>> {
  let invocation = engine::Invocation { library, request };
  exchange::<Result<engine::Invoked, SysError>>(&invocation, invoke)?
    .map(|invoked| invoked.reply)
}

impl Kernel for ImportedKernel {
  fn submit(&mut self, call: CallId, request: Request) -> Option<SysResult<Reply>> {
    let submission = Submission { id: call, request };
    match exchange::<Submitted>(&submission, submit) {
      Ok(Submitted::Ready(result)) => Some(result),
      Ok(Submitted::Pending) => None,
      Err(error) => Some(Err(error)),
    }
  }

  fn block(&mut self, request: Request) -> SysResult<Reply> {
    exchange::<Result<Reply, SysError>>(&request, block)?
  }
}
