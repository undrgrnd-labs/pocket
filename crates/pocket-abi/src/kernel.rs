use crate::errno::SysResult;
use crate::reply::Reply;
use crate::request::Request;
use crate::types::CallId;
use crate::waiting::Blocked;

/// What a program's engine calls to get anything done outside itself: the
/// whole interface between an engine and the sandbox.
///
/// There are two ways to make a call. [`submit`](Self::submit) starts it and
/// lets the engine carry on, so a program can have many calls in flight and
/// wait for them with promises. [`block`](Self::block) and
/// [`begin`](Self::begin) run one call to completion before returning, for
/// the places where the engine can't carry on without the answer, such as
/// the libc underneath it. A kernel may refuse a request for any reason with
/// a [`SysError`](crate::SysError); that's the call failing, not the kernel.
pub trait Kernel {
  /// Starts `request` as call `call` and returns its result if there is one
  /// already, or `None` if the call is pending, in which case its
  /// [`Completion`](crate::Completion), carrying the same `call`, reaches the
  /// engine in a later [`tick`](crate::Runner::tick). The engine chooses
  /// `call`, and it names the call until its completion is delivered: every
  /// call in flight needs an id of its own.
  ///
  /// The sandbox's kernel answers [`Request::Cancel`] at once instead of
  /// making it a call: if the call it names is still pending, that call
  /// then completes with `ECANCELED`.
  fn submit(&mut self, call: CallId, request: Request) -> Option<SysResult<Reply>>;

  /// Runs `request` to completion and returns its result, waiting on this
  /// thread for as long as that takes. The sandbox's kernel refuses, with
  /// `EBUSY`, a request that a policy holds for approval: that can only wait
  /// as a submitted call.
  fn block(&mut self, request: Request) -> SysResult<Reply>;

  /// Starts `request` like [`block`](Self::block), but returns the call as
  /// [`Blocked`] instead of waiting: either its result already, or a
  /// [`Waiting`](crate::Waiting) to poll, so the caller chooses how to wait
  /// for it, such as in a future that lets other work run. The default
  /// runs `block` and returns what it returns.
  fn begin(&mut self, request: Request) -> Blocked {
    Blocked::Ready(self.block(request))
  }

  /// Returns the library of the package named `name`, if the process may
  /// use one. A process may invoke the library of any package its machine
  /// has, from any of its JavaScript. The default has none.
  fn library(&self, _name: &str) -> Option<Library> {
    None
  }
}

/// A package library: its wasm, and the SHA-256 of that wasm, which a host
/// that compiles libraries caches them by. Clones share the bytes.
#[derive(Clone)]
pub struct Library {
  digest: [u8; 32],
  wasm: std::sync::Arc<[u8]>,
}

impl Library {
  /// The library whose wasm is `wasm`, hashing it once here.
  pub fn new(wasm: impl Into<std::sync::Arc<[u8]>>) -> Self {
    use sha2::Digest;
    let wasm = wasm.into();
    Self {
      digest: sha2::Sha256::digest(&wasm).into(),
      wasm,
    }
  }

  /// The SHA-256 of [`wasm`](Self::wasm).
  pub fn digest(&self) -> &[u8; 32] {
    &self.digest
  }

  /// The library's wasm module.
  pub fn wasm(&self) -> &[u8] {
    &self.wasm
  }
}

impl std::fmt::Debug for Library {
  fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    use std::fmt::Write;
    let digest = self.digest.iter().fold(String::new(), |mut hex, byte| {
      let _ = write!(hex, "{byte:02x}");
      hex
    });
    formatter
      .debug_struct("Library")
      .field("digest", &digest)
      .field("bytes", &self.wasm.len())
      .finish()
  }
}

impl<K: Kernel + ?Sized> Kernel for Box<K> {
  fn submit(&mut self, call: CallId, request: Request) -> Option<SysResult<Reply>> {
    (**self).submit(call, request)
  }

  fn block(&mut self, request: Request) -> SysResult<Reply> {
    (**self).block(request)
  }

  fn begin(&mut self, request: Request) -> Blocked {
    (**self).begin(request)
  }

  fn library(&self, name: &str) -> Option<Library> {
    (**self).library(name)
  }
}
