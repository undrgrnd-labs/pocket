use pocket_abi::{Effect, Errno, SysError, SysResult};

use crate::{Budget, HeapSize, Op, VmBuffer};

/// An HTTP request a process made, as the sandbox hands it to a [`Network`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchRequest {
  /// The method, in upper case.
  pub method: String,
  pub url: String,
  pub headers: Vec<(String, String)>,
  pub body: Vec<u8>,
}

impl HeapSize for FetchRequest {
  fn heap_size(&self) -> usize {
    self.method.heap_size()
      + self.url.heap_size()
      + self.headers.heap_size()
      + self.body.heap_size()
  }
}

/// What a [`Network`] got back, with the whole body read.
#[derive(Debug, Default)]
pub struct FetchResponse {
  pub status: u16,
  pub headers: Vec<(String, String)>,
  pub body: Vec<u8>,
}

impl HeapSize for FetchResponse {
  fn heap_size(&self) -> usize {
    self.headers.heap_size() + self.body.heap_size()
  }
}

impl FetchResponse {
  /// A response charged to nothing, as a network that keeps no count gives.
  pub fn unbudgeted(
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
  ) -> VmBuffer<Self> {
    VmBuffer::unbudgeted(Self {
      status,
      headers,
      body,
    })
  }
}

/// The effect class a fetch has by its method alone: `GET`, `HEAD` and
/// `OPTIONS` are live reads, `PUT` and `DELETE` are idempotent `Immediate`
/// effects, and anything else, such as `POST`, is a non-idempotent one.
/// `TRACE` and `CONNECT` fail with `EACCES`.
pub fn method_effect(method: &str) -> SysResult<Effect> {
  match method.to_ascii_uppercase().as_str() {
    "GET" | "HEAD" | "OPTIONS" => Ok(Effect::LIVE_READ),
    "PUT" | "DELETE" => Ok(Effect::Immediate { idempotent: true }),
    "TRACE" | "CONNECT" => Err(SysError::new(
      Errno::Eacces,
      format!("{method} requests are denied by default"),
    )),
    _ => Ok(Effect::Immediate { idempotent: false }),
  }
}

/// Settles the effect class of a fetch whose method gives `base` when the
/// process asked for `requested`, if it asked for one. A process can only
/// declare `base` or an effect that's more severe (see `Effect::rank`),
/// never a milder one and never `Staged`; any other request fails with
/// `EINVAL`.
fn admit(base: Effect, requested: Option<Effect>) -> SysResult<Effect> {
  match requested {
    None => Ok(base),
    Some(requested) if requested == base => Ok(base),
    Some(requested) if requested.rank() > base.rank() && requested != Effect::Staged => {
      Ok(requested)
    }
    Some(requested) => Err(SysError::invalid(format!(
      "effect {requested:?} is not allowed where policy declares {base:?}"
    ))),
  }
}

/// Where a sandbox's fetches go. Without one, `Fetch` requests fail as
/// unsupported.
///
/// The sandbox calls [`classify`](Self::classify) to find a fetch's effect
/// class, refuses an `Immediate` one in a contained sandbox, and records the
/// effect. A `Staged` fetch isn't made: the sandbox answers it with a `202`
/// and no body, and puts it in the outbox. Any other is made with
/// [`fetch`](Self::fetch). Delivering the outbox later calls `fetch` for each
/// staged fetch.
pub trait Network: Send + Sync {
  /// The effect class of `request`, given the effect the process `requested`.
  /// The default takes the method's class from [`method_effect`] and lets
  /// the process ask for a more severe one, but never `Staged`: a network
  /// that wants some fetches staged overrides this.
  fn classify(
    &self,
    request: &FetchRequest,
    requested: Option<Effect>,
  ) -> SysResult<Effect> {
    admit(method_effect(&request.method)?, requested)
  }

  /// Makes the request and returns the response, whatever its status. An
  /// `Err` means no response came back. A staged fetch being delivered
  /// carries an `idempotency-key` header, the same on every attempt at it.
  ///
  /// The request comes charged to the budget of the process that made it,
  /// and the network holds it that way for as long as it keeps it. The
  /// response is read against `budget`, the bytes that process may still
  /// have the host keep: the network reads it into one [`VmBuffer`]
  /// charged to it as the headers and body arrive, and fails with what
  /// [`VmBuffer::new`] or [`VmBuffer::extend_within`] returns, `EAGAIN`,
  /// once they don't fit, rather than read further. The buffer holds the
  /// bytes until the sandbox counts the response as the call's reply,
  /// however long that waits. A fetch the host makes for itself, such as
  /// delivering the outbox, gets [`Budget::unlimited`].
  fn fetch(
    &self,
    request: VmBuffer<FetchRequest>,
    budget: Budget,
  ) -> Op<VmBuffer<FetchResponse>>;
}
