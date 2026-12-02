//! A real HTTP [`Network`] for pocket sandboxes, closed by default.
//!
//! Nothing gets out until an [`allow`](Builder::allow) rule admits it. A rule
//! is an origin and a path prefix: `https://api.example.com/v1` admits
//! `https://api.example.com/v1/models` but not `/v10`, another port, or
//! `api.example.com.evil.test`. A path with a segment that a server might
//! route out of the prefix, such as `..;` or `%2e%2e%2f`, is outside every
//! prefix. Redirects come back to the guest instead of
//! being followed, so a redirect can't carry a request past the rules; a guest
//! that follows one asks again and is checked again.
//!
//! Credentials stay on the host. A [`header`](Builder::header) rule sets a
//! header on every request it matches, replacing whatever the guest sent, and
//! nothing the guest or an [`Observer`] sees ever carries it.
//!
//! The rest is what an embedder otherwise writes for every demo: a
//! [`Rewrite`] that changes a request before it's checked and sent (pinning a
//! model, attaching data), a [`Gate`] that can refuse a request before it's
//! sent (a budget, a rate limit), an [`Observer`] that sees every finished
//! exchange (metering, tracing), [`Stats`], a concurrency cap, a timeout, a
//! response size cap, and retries that only repeat what's safe to repeat.
//!
//! An embedder running many machines gives each one a [`caller`](Http::caller):
//! a handle on the same client, rules, credentials and concurrency cap, with
//! its own name, hooks, cap of its own, and [`Stats`]. Observers see
//! which caller each exchange came from. Unless it sets its own cap, a caller
//! gets a quarter of the client's, so no one tenant can take every place.
//!
//! ```no_run
//! # use pocket_contracts::{FetchRequest, Network};
//! # use pocket_abi::SysResult;
//! let http = pocket_http::Http::builder()
//!   .allow("https://openrouter.ai/api/v1/chat/completions")
//!   .header("https://openrouter.ai/", "authorization", "Bearer sk-or-...")
//!   .concurrency(24)
//!   .build();
//! let ada = http
//!   .caller("ada")
//!   .rewrite(|request: &mut FetchRequest| -> SysResult<()> {
//!     // Pin Ada's model in the JSON body.
//!     Ok(())
//!   })
//!   .build();
//! // `ada` is a `Network`: hand it to Ada's machine.
//! let network: &dyn Network = &ada;
//! ```

use std::error::Error as _;
use std::fmt;
use std::io;
use std::net::IpAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use pocket_abi::{Errno, SysError, SysResult};
use pocket_contracts::{Budget, Op};
use pocket_contracts::{
  FetchRequest, FetchResponse, HeapSize, Network, VmBuffer, allocated, method_effect,
};
use reqwest::{Method, Url};
use tokio::runtime::{Handle, Runtime};
use tokio::sync::Semaphore;
use tokio::task::JoinHandle;

/// Headers a guest may not set: the client owns them.
const RESERVED: &[&str] = &[
  "host",
  "content-length",
  "transfer-encoding",
  "connection",
  "keep-alive",
  "upgrade",
  "te",
  "trailer",
  "proxy-authorization",
  "proxy-connection",
];

/// Changes a request before the rules check it and it's sent: pinning a
/// model, attaching data, adding a header. The rules then judge the request as
/// rewritten, so a rewrite can't send anything they don't admit, and headers
/// the client owns are still dropped. Return an error to refuse the request.
/// Closures work too.
pub trait Rewrite: Send + Sync {
  fn rewrite(&self, request: &mut FetchRequest) -> SysResult<()>;
}

impl<F> Rewrite for F
where
  F: Fn(&mut FetchRequest) -> SysResult<()> + Send + Sync,
{
  fn rewrite(&self, request: &mut FetchRequest) -> SysResult<()> {
    self(request)
  }
}

/// Decides whether a request may go out, before anything is sent. Return an
/// error to refuse it; `EACCES` is the usual one. Closures work too.
pub trait Gate: Send + Sync {
  fn admit(&self, request: &FetchRequest) -> SysResult<()>;
}

impl<F> Gate for F
where
  F: Fn(&FetchRequest) -> SysResult<()> + Send + Sync,
{
  fn admit(&self, request: &FetchRequest) -> SysResult<()> {
    self(request)
  }
}

/// Sees every exchange that was sent, once it finishes. Closures work too.
pub trait Observer: Send + Sync {
  fn exchange(&self, exchange: &Exchange<'_>);
}

impl<F> Observer for F
where
  F: Fn(&Exchange<'_>) + Send + Sync,
{
  fn exchange(&self, exchange: &Exchange<'_>) {
    self(exchange);
  }
}

/// One finished exchange, as an [`Observer`] sees it.
#[derive(Debug)]
pub struct Exchange<'a> {
  /// The [`caller`](Http::caller) that sent it, or `None` for the client's
  /// own handle. A caller of a caller is named by its own name.
  pub caller: Option<&'a str>,
  /// The request as sent, after every [`Rewrite`], but without injected
  /// headers: secrets never reach an observer.
  pub request: &'a FetchRequest,
  /// The response the guest gets, or the error it gets instead.
  pub outcome: Result<&'a FetchResponse, &'a SysError>,
  /// How many times it was sent, retries included.
  pub attempts: u32,
  /// From the first attempt to the end of the last response body.
  pub latency: Duration,
}

/// Running counters for one [`Http`] handle and its clones. The client's own
/// handle counts every request, its callers' included; a caller's counts its
/// own and its callers'.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Stats {
  /// Requests that got past the rewrites, the rules and the gates.
  pub requests: u64,
  /// Requests a rewrite, the rules or a gate refused.
  pub refused: u64,
  /// Exchanges that ended with a response, whatever its status.
  pub responses: u64,
  /// Exchanges that ended with an error and no response.
  pub failures: u64,
  /// Attempts beyond the first.
  pub retries: u64,
  pub in_flight: u64,
  pub bytes_sent: u64,
  pub bytes_received: u64,
  /// Summed over finished exchanges.
  pub latency_ms: u64,
}

#[derive(Default)]
struct Counters {
  requests: AtomicU64,
  refused: AtomicU64,
  responses: AtomicU64,
  failures: AtomicU64,
  retries: AtomicU64,
  in_flight: AtomicU64,
  bytes_sent: AtomicU64,
  bytes_received: AtomicU64,
  latency_ms: AtomicU64,
}

impl Counters {
  fn snapshot(&self) -> Stats {
    let get = |counter: &AtomicU64| counter.load(Ordering::Relaxed);
    Stats {
      requests: get(&self.requests),
      refused: get(&self.refused),
      responses: get(&self.responses),
      failures: get(&self.failures),
      retries: get(&self.retries),
      in_flight: get(&self.in_flight),
      bytes_sent: get(&self.bytes_sent),
      bytes_received: get(&self.bytes_received),
      latency_ms: get(&self.latency_ms),
    }
  }
}

/// An origin and a path prefix that ends on a segment boundary.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Scope {
  scheme: String,
  host: String,
  port: u16,
  path: String,
}

impl Scope {
  fn parse(rule: &str) -> Self {
    let url =
      Url::parse(rule).unwrap_or_else(|error| panic!("bad URL rule {rule:?}: {error}"));
    let (scheme, host, port) = origin(&url)
      .unwrap_or_else(|| panic!("URL rule {rule:?} needs an http(s) scheme and a host"));
    Self {
      scheme,
      host,
      port,
      path: url.path().to_owned(),
    }
  }

  /// Whether the host is `localhost` or a loopback address, where nothing
  /// crosses a network.
  fn is_loopback(&self) -> bool {
    self.host == "localhost"
      || self
        .host
        .trim_matches(['[', ']'])
        .parse::<IpAddr>()
        .is_ok_and(|ip| ip.is_loopback())
  }

  fn covers(&self, url: &Url) -> bool {
    let Some((scheme, host, port)) = origin(url) else {
      return false;
    };
    if scheme != self.scheme || host != self.host || port != self.port {
      return false;
    }
    let path = url.path();
    let prefix = self.path.trim_end_matches('/');
    if prefix.is_empty() {
      return true;
    }
    // A server or proxy may route a segment such as `..;`, `..%5c` or
    // `%2e%2e%2f` out of the prefix, after it has been matched here. Such a
    // path is outside every prefix, rather than inside one by its spelling.
    if !path.split('/').all(plain_segment) {
      return false;
    }
    path == prefix
      || path
        .strip_prefix(prefix)
        .is_some_and(|rest| rest.starts_with('/'))
  }
}

/// Whether a path segment means only itself: once percent-decoded, it isn't
/// `.` or `..`, and holds no `/` or `\` that would split it, no `;` that
/// some servers cut it at, and no NUL.
fn plain_segment(segment: &str) -> bool {
  let decoded = percent_decode(segment);
  decoded != b"."
    && decoded != b".."
    && !decoded.iter().any(|byte| b"/\\;\0".contains(byte))
}

/// `text` with each `%XX` escape decoded, and any other `%` kept as it is.
fn percent_decode(text: &str) -> Vec<u8> {
  let bytes = text.as_bytes();
  let mut decoded = Vec::with_capacity(bytes.len());
  let mut index = 0;
  while index < bytes.len() {
    let escape = bytes
      .get(index + 1..index + 3)
      .filter(|hex| bytes[index] == b'%' && hex.iter().all(u8::is_ascii_hexdigit))
      .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
    if let Some(byte) = escape {
      decoded.push(byte);
      index += 3;
    } else {
      decoded.push(bytes[index]);
      index += 1;
    }
  }
  decoded
}

fn origin(url: &Url) -> Option<(String, String, u16)> {
  let scheme = url.scheme();
  if scheme != "http" && scheme != "https" {
    return None;
  }
  Some((
    scheme.to_owned(),
    url.host_str()?.to_ascii_lowercase(),
    url.port_or_known_default()?,
  ))
}

struct Allow {
  scope: Scope,
  methods: Option<Vec<String>>,
}

struct Inject {
  scope: Scope,
  name: String,
  value: String,
}

/// The hooks a [`Builder`] or [`Caller`] collects, each in the order added.
#[derive(Default)]
struct Hooks {
  rewrites: Vec<Arc<dyn Rewrite>>,
  gates: Vec<Arc<dyn Gate>>,
  observers: Vec<Arc<dyn Observer>>,
}

/// The hooks, limit and counters of one handle: the client's own, or a
/// caller's with, through `parent`, everything above it.
struct Layer {
  caller: Option<String>,
  hooks: Hooks,
  /// The client's cap, or the caller's own.
  permits: Semaphore,
  counters: Counters,
  parent: Option<Arc<Layer>>,
}

impl Layer {
  /// This layer, then each one above it, ending with the client's.
  fn chain(&self) -> impl Iterator<Item = &Layer> {
    std::iter::successors(Some(self), |layer| layer.parent.as_deref())
  }

  fn add(&self, counter: fn(&Counters) -> &AtomicU64, n: u64) {
    for layer in self.chain() {
      counter(&layer.counters).fetch_add(n, Ordering::Relaxed);
    }
  }

  fn sub(&self, counter: fn(&Counters) -> &AtomicU64, n: u64) {
    for layer in self.chain() {
      counter(&layer.counters).fetch_sub(n, Ordering::Relaxed);
    }
  }

  /// Runs every rewrite, the caller's before the client's, so the client's
  /// see and can override what callers did.
  fn rewrite(&self, request: &mut FetchRequest) -> SysResult<()> {
    for layer in self.chain() {
      for rewrite in &layer.hooks.rewrites {
        rewrite.rewrite(request)?;
      }
    }
    Ok(())
  }

  fn admit(&self, request: &FetchRequest) -> SysResult<()> {
    for layer in self.chain() {
      for gate in &layer.hooks.gates {
        gate.admit(request)?;
      }
    }
    Ok(())
  }

  fn observe(&self, exchange: &Exchange<'_>) {
    for layer in self.chain() {
      for observer in &layer.hooks.observers {
        observer.exchange(exchange);
      }
    }
  }
}

/// Configures an [`Http`].
pub struct Builder {
  allow: Vec<Allow>,
  inject: Vec<Inject>,
  hooks: Hooks,
  handle: Option<Handle>,
  concurrency: usize,
  timeout: Duration,
  retries: u32,
  backoff: Duration,
  retry_non_idempotent: bool,
  max_response_bytes: usize,
  user_agent: String,
}

impl fmt::Debug for Builder {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Builder")
      .field(
        "allow",
        &self.allow.iter().map(|a| &a.scope).collect::<Vec<_>>(),
      )
      .field(
        "inject",
        &self.inject.iter().map(|i| &i.name).collect::<Vec<_>>(),
      )
      .field("concurrency", &self.concurrency)
      .field("timeout", &self.timeout)
      .field("retries", &self.retries)
      .finish_non_exhaustive()
  }
}

impl Default for Builder {
  fn default() -> Self {
    Self {
      allow: Vec::new(),
      inject: Vec::new(),
      hooks: Hooks::default(),
      handle: None,
      concurrency: 64,
      timeout: Duration::from_secs(60),
      retries: 2,
      backoff: Duration::from_millis(500),
      retry_non_idempotent: false,
      max_response_bytes: 32 * 1024 * 1024,
      user_agent: format!("pocket-http/{}", env!("CARGO_PKG_VERSION")),
    }
  }
}

impl Builder {
  /// Admits every method under `url`, an origin plus an optional path
  /// prefix. Panics on a URL that isn't http(s) with a host.
  pub fn allow(mut self, url: &str) -> Self {
    self.allow.push(Allow {
      scope: Scope::parse(url),
      methods: None,
    });
    self
  }

  /// Admits only these methods under `url`.
  pub fn allow_methods(mut self, url: &str, methods: &[&str]) -> Self {
    self.allow.push(Allow {
      scope: Scope::parse(url),
      methods: Some(methods.iter().map(|m| m.to_ascii_uppercase()).collect()),
    });
    self
  }

  /// Sets header `name` to `value` on every request under `url`, replacing
  /// the guest's. Use it for credentials: guests and observers never see it.
  /// Panics on a bad URL, and on an `http://` one unless its host is
  /// `localhost` or a loopback address, so a credential can't be scoped to
  /// cleartext.
  pub fn header(mut self, url: &str, name: &str, value: impl Into<String>) -> Self {
    let scope = Scope::parse(url);
    assert!(
      scope.scheme == "https" || scope.is_loopback(),
      "header rule {url:?} would send the header in cleartext: use https, or a loopback host"
    );
    self.inject.push(Inject {
      scope,
      name: name.to_ascii_lowercase(),
      value: value.into(),
    });
    self
  }

  /// Changes every request before the rules check it, after any caller's
  /// rewrites. Rewrites run in the order they were added.
  pub fn rewrite(mut self, rewrite: impl Rewrite + 'static) -> Self {
    self.hooks.rewrites.push(Arc::new(rewrite));
    self
  }

  /// Asked about every request that passed the rules, before it's sent.
  /// Every gate must admit it, a caller's before the client's.
  pub fn gate(mut self, gate: impl Gate + 'static) -> Self {
    self.hooks.gates.push(Arc::new(gate));
    self
  }

  /// Told about every exchange that was sent, once it finishes, callers'
  /// included.
  pub fn observer(mut self, observer: impl Observer + 'static) -> Self {
    self.hooks.observers.push(Arc::new(observer));
    self
  }

  /// Runs requests on this Tokio runtime instead of a private one.
  pub fn handle(mut self, handle: Handle) -> Self {
    self.handle = Some(handle);
    self
  }

  /// How many requests may be on the wire at once, across every caller; the
  /// rest wait their turn. Defaults to 64.
  pub fn concurrency(mut self, requests: usize) -> Self {
    self.concurrency = requests.max(1);
    self
  }

  /// The limit for one attempt, connection to last byte. Defaults to 60
  /// seconds. Running out fails with `ETIMEDOUT`.
  pub fn timeout(mut self, timeout: Duration) -> Self {
    self.timeout = timeout;
    self
  }

  /// How many times to try again, and the first wait, doubled each time.
  /// Defaults to 2 retries from 500 ms. A `Retry-After` of up to 30 seconds
  /// is honored instead.
  pub fn retries(mut self, retries: u32, backoff: Duration) -> Self {
    self.retries = retries;
    self.backoff = backoff;
    self
  }

  /// Also retries requests that may have taken effect: a non-idempotent
  /// method that failed in transit or got a 502 or 504, which can repeat its
  /// effect. Off by default. A 429 or 503 is always retried, since the server
  /// refused the request.
  pub fn retry_non_idempotent(mut self) -> Self {
    self.retry_non_idempotent = true;
    self
  }

  /// A larger response, its headers' names and values and its body
  /// together, fails with `EFBIG`. Defaults to 32 MiB.
  pub fn max_response_bytes(mut self, bytes: usize) -> Self {
    self.max_response_bytes = bytes;
    self
  }

  /// The `User-Agent` sent when the guest sends none.
  pub fn user_agent(mut self, agent: impl Into<String>) -> Self {
    self.user_agent = agent.into();
    self
  }

  pub fn build(self) -> Http {
    let (runtime, handle) = if let Some(handle) = self.handle {
      (None, handle)
    } else {
      let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("pocket-http")
        .enable_all()
        .build()
        .expect("pocket-http runtime");
      let handle = runtime.handle().clone();
      (Some(runtime), handle)
    };
    let client = reqwest::Client::builder()
      .redirect(reqwest::redirect::Policy::none())
      .timeout(self.timeout)
      .pool_max_idle_per_host(self.concurrency)
      .user_agent(self.user_agent)
      .build()
      .expect("pocket-http client");
    Http {
      inner: Arc::new(Inner {
        client,
        handle,
        runtime,
        allow: self.allow,
        inject: self.inject,
        concurrency: self.concurrency,
        retries: self.retries,
        backoff: self.backoff,
        retry_non_idempotent: self.retry_non_idempotent,
        max_response_bytes: self.max_response_bytes,
      }),
      layer: Arc::new(Layer {
        caller: None,
        hooks: self.hooks,
        permits: Semaphore::new(self.concurrency),
        counters: Counters::default(),
        parent: None,
      }),
    }
  }
}

/// Configures a caller: a handle on the same client for one machine or
/// tenant. See [`Http::caller`].
pub struct Caller {
  parent: Http,
  name: String,
  hooks: Hooks,
  concurrency: Option<usize>,
}

impl fmt::Debug for Caller {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Caller")
      .field("name", &self.name)
      .field("concurrency", &self.concurrency)
      .finish_non_exhaustive()
  }
}

impl Caller {
  /// Changes this caller's requests, before the client's rewrites.
  pub fn rewrite(mut self, rewrite: impl Rewrite + 'static) -> Self {
    self.hooks.rewrites.push(Arc::new(rewrite));
    self
  }

  /// Asked about this caller's requests, before the client's gates.
  pub fn gate(mut self, gate: impl Gate + 'static) -> Self {
    self.hooks.gates.push(Arc::new(gate));
    self
  }

  /// Told about this caller's exchanges, as well as the client's observers.
  pub fn observer(mut self, observer: impl Observer + 'static) -> Self {
    self.hooks.observers.push(Arc::new(observer));
    self
  }

  /// How many of this caller's requests may be on the wire at once, within
  /// the client's cap. Defaults to a quarter of the client's cap, at least
  /// one, so that no one caller can take every place; raise it for a caller
  /// that should have more.
  pub fn concurrency(mut self, requests: usize) -> Self {
    self.concurrency = Some(requests.max(1));
    self
  }

  pub fn build(self) -> Http {
    let share = self
      .concurrency
      .unwrap_or_else(|| self.parent.inner.default_share());
    Http {
      inner: self.parent.inner,
      layer: Arc::new(Layer {
        caller: Some(self.name),
        hooks: self.hooks,
        permits: Semaphore::new(share),
        counters: Counters::default(),
        parent: Some(self.parent.layer),
      }),
    }
  }
}

struct Inner {
  client: reqwest::Client,
  handle: Handle,
  /// The private runtime, if the embedder didn't supply a handle.
  runtime: Option<Runtime>,
  allow: Vec<Allow>,
  inject: Vec<Inject>,
  /// The client's cap on requests on the wire.
  concurrency: usize,
  retries: u32,
  backoff: Duration,
  retry_non_idempotent: bool,
  max_response_bytes: usize,
}

impl Drop for Inner {
  fn drop(&mut self) {
    // The last handle may go away on a Tokio thread, where dropping a
    // runtime in place panics.
    if let Some(runtime) = self.runtime.take() {
      runtime.shutdown_background();
    }
  }
}

/// An HTTP [`Network`]. Clones share the client, rules, limits and stats;
/// [`caller`](Self::caller) makes a handle with its own name, hooks and stats
/// on the same client.
#[derive(Clone)]
pub struct Http {
  inner: Arc<Inner>,
  layer: Arc<Layer>,
}

impl fmt::Debug for Http {
  fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    formatter
      .debug_struct("Http")
      .field("caller", &self.layer.caller)
      .field("stats", &self.stats())
      .finish_non_exhaustive()
  }
}

impl Http {
  pub fn builder() -> Builder {
    Builder::default()
  }

  /// Starts a handle for one caller, such as one machine. Its requests go
  /// through this handle's client, rules, credentials, hooks and concurrency
  /// cap, plus the caller's own hooks, which run first, and its own cap: a
  /// quarter of the client's unless [`Caller::concurrency`] sets another. Observers see `name` on its exchanges, and its [`Stats`] count
  /// only its requests while this handle's count them too.
  pub fn caller(&self, name: impl Into<String>) -> Caller {
    Caller {
      parent: self.clone(),
      name: name.into(),
      hooks: Hooks::default(),
      concurrency: None,
    }
  }

  /// This handle's caller name, or `None` for the client's own handle.
  pub fn name(&self) -> Option<&str> {
    self.layer.caller.as_deref()
  }

  /// This handle's counters: everyone's for the client's handle, a caller's
  /// own for a caller's.
  pub fn stats(&self) -> Stats {
    self.layer.counters.snapshot()
  }
}

fn refuse(message: impl Into<String>) -> SysError {
  SysError::new(Errno::Eacces, message)
}

/// Aborts a spawned task when dropped, so dropping an [`Op`] cancels the
/// request instead of leaving it running unseen.
struct AbortOnDrop<T>(JoinHandle<T>);

impl<T> Drop for AbortOnDrop<T> {
  fn drop(&mut self) {
    self.0.abort();
  }
}

/// The bookkeeping for one request that got past the checks: counted in
/// flight from the start, and finished exactly once, by [`finish`](Self::finish)
/// or, if the task is aborted first, by drop, which reports `ECANCELED`.
///
/// The request's body is taken out while it's in flight, still charged, and
/// shared by every attempt rather than copied for each; it goes back into
/// the request before the observers see it.
struct Flight {
  layer: Arc<Layer>,
  request: VmBuffer<FetchRequest>,
  body: Option<VmBuffer<Shared>>,
  began: Instant,
  attempts: u32,
  finished: bool,
}

/// A request body every attempt sends without copying it: each takes a
/// reference to the one allocation, which is charged for its capacity and
/// for the count `Bytes` keeps beside it once it's shared.
struct Shared {
  bytes: Bytes,
  capacity: usize,
}

impl HeapSize for Shared {
  fn heap_size(&self) -> usize {
    allocated(self.capacity) + allocated(3 * size_of::<usize>())
  }
}

impl Flight {
  fn begin(layer: Arc<Layer>, mut request: VmBuffer<FetchRequest>) -> Self {
    layer.add(|c| &c.requests, 1);
    layer.add(|c| &c.in_flight, 1);
    let body = request
      .split_off(|request| std::mem::take(&mut request.body))
      .map(|body| Shared {
        capacity: body.capacity(),
        bytes: Bytes::from(body),
      });
    Self {
      layer,
      request,
      body: Some(body),
      began: Instant::now(),
      attempts: 0,
      finished: false,
    }
  }

  /// The body every attempt sends.
  fn body(&self) -> Bytes {
    self
      .body
      .as_ref()
      .map_or_else(Bytes::new, |body| body.bytes.clone())
  }

  /// Counts the outcome, tells the observers and hands the outcome back.
  fn finish(
    &mut self,
    outcome: SysResult<VmBuffer<FetchResponse>>,
  ) -> SysResult<VmBuffer<FetchResponse>> {
    self.finished = true;
    if let Some(body) = self.body.take() {
      // The attempts' references are gone, so this takes the allocation
      // back without copying it.
      self.request.absorb(body, |request, body| {
        request.body = Vec::from(body.bytes);
      });
    }
    let layer = &self.layer;
    let latency = self.began.elapsed();
    layer.add(
      |c| &c.latency_ms,
      u64::try_from(latency.as_millis()).unwrap_or(u64::MAX),
    );
    match &outcome {
      Ok(response) => {
        layer.add(|c| &c.responses, 1);
        layer.add(|c| &c.bytes_received, response.body.len() as u64);
      }
      Err(_) => layer.add(|c| &c.failures, 1),
    }
    layer.sub(|c| &c.in_flight, 1);
    layer.observe(&Exchange {
      caller: layer.caller.as_deref(),
      request: &self.request,
      outcome: outcome.as_deref(),
      attempts: self.attempts,
      latency,
    });
    outcome
  }
}

impl Drop for Flight {
  fn drop(&mut self) {
    if !self.finished {
      let _ = self.finish(Err(SysError::new(
        Errno::Ecanceled,
        "the fetch was cancelled",
      )));
    }
  }
}

impl Network for Http {
  /// Sends the request, after every [`Rewrite`], the rules and every
  /// [`Gate`]. Dropping the returned [`Op`] cancels the request, including
  /// any retry still to come; observers then see it fail with `ECANCELED`.
  ///
  /// A request that is refused before anything is sent fails with:
  /// - `EACCES`: no rule admits it, it isn't an http(s) URL, or a gate
  ///   refused it (a rewrite or gate may return any error of its own);
  /// - `EINVAL`: the URL or the method doesn't parse.
  ///
  /// One that was sent and failed has exactly one of these errnos, never
  /// both a DNS and a connection error, say:
  /// - `ENOENT`: the host name didn't resolve (curl's "Could not resolve
  ///   host");
  /// - `ECONNREFUSED`: the host refused the connection;
  /// - `EHOSTUNREACH`: no route to the host or its network;
  /// - `ETIMEDOUT`: an attempt ran past [`Builder::timeout`];
  /// - `ECONNRESET`: the connection dropped, or the body failed to arrive or
  ///   decode, after the request was sent;
  /// - `EFBIG`: the response's headers and body are over
  ///   [`Builder::max_response_bytes`];
  /// - `EIO`: anything else, including a failed TLS handshake or an invalid
  ///   certificate; the message carries the cause.
  ///
  /// An HTTP error status isn't a failure: it comes back as a response.
  fn fetch(
    &self,
    mut request: VmBuffer<FetchRequest>,
    budget: Budget,
  ) -> Op<VmBuffer<FetchResponse>> {
    let inner = Arc::clone(&self.inner);
    let layer = Arc::clone(&self.layer);
    let checked = request
      .update(|request| layer.rewrite(request))
      .and_then(|()| inner.check(&request))
      .and_then(|target| layer.admit(&request).map(|()| target));
    let target = match checked {
      Ok(target) => target,
      Err(error) => {
        layer.add(|c| &c.refused, 1);
        return Op::err(error);
      }
    };
    let mut flight = Flight::begin(layer, request);
    let mut task = AbortOnDrop(inner.handle.clone().spawn(async move {
      let body = flight.body();
      let outcome = inner
        .exchange(
          &flight.layer,
          (&flight.request, body),
          &mut flight.attempts,
          target,
          &budget,
        )
        .await;
      flight.finish(outcome)
    }));
    Op::later(async move {
      (&mut task.0)
        .await
        .map_err(|error| SysError::io(format!("fetch task failed: {error}")))?
    })
  }
}

/// A request that passed the rules: where it goes and how.
struct Target {
  url: Url,
  method: Method,
}

impl Inner {
  /// What a caller gets of the client's cap unless it sets its own: a
  /// quarter, and at least one, so no one caller can take every place.
  fn default_share(&self) -> usize {
    (self.concurrency / 4).max(1)
  }

  /// Parses the URL and method and applies the rules.
  fn check(&self, request: &FetchRequest) -> SysResult<Target> {
    let url = Url::parse(&request.url)
      .map_err(|error| SysError::invalid(format!("{}: {error}", request.url)))?;
    if origin(&url).is_none() {
      return Err(refuse(format!(
        "{}: only http(s) URLs are fetched",
        request.url
      )));
    }
    let name = request.method.to_ascii_uppercase();
    let method = Method::from_bytes(name.as_bytes())
      .map_err(|error| SysError::invalid(format!("{}: {error}", request.method)))?;
    let admitted = self.allow.iter().any(|allow| {
      allow.scope.covers(&url)
        && allow
          .methods
          .as_ref()
          .is_none_or(|methods| methods.contains(&name))
    });
    if !admitted {
      return Err(refuse(format!("{name} {} isn't allowed", request.url)));
    }
    Ok(Target { url, method })
  }

  /// Sends the request until it succeeds or the retries run out, counting
  /// the attempts in `attempts` as it goes.
  async fn exchange(
    &self,
    layer: &Layer,
    (request, body): (&FetchRequest, Bytes),
    attempts: &mut u32,
    target: Target,
    budget: &Budget,
  ) -> SysResult<VmBuffer<FetchResponse>> {
    // A caller's own cap first, so a caller waiting on it doesn't hold one
    // of the client's places meanwhile.
    let mut permits = Vec::new();
    for layer in layer.chain() {
      let Ok(permit) = layer.permits.acquire().await else {
        return Err(SysError::io("pocket-http is shutting down"));
      };
      permits.push(permit);
    }
    // `method_effect` knows which methods repeat safely; it errors on the
    // ones that are denied by default, which count as unsafe.
    let safe = self.retry_non_idempotent
      || method_effect(&request.method).is_ok_and(|effect| !effect.interrupts());
    let mut delay = self.backoff;
    loop {
      *attempts += 1;
      layer.add(|c| &c.bytes_sent, body.len() as u64);
      let result = self
        .attempt(
          (request, body.clone()),
          &target.url,
          target.method.clone(),
          budget,
        )
        .await;
      let retry = *attempts <= self.retries
        && match &result {
          Ok((response, _)) => match response.status {
            429 | 503 => true,
            502 | 504 => safe,
            _ => false,
          },
          // An unknown host or a refused connection never sent anything.
          Err(error) => match error.errno {
            Errno::Enoent | Errno::Econnrefused | Errno::Ehostunreach => true,
            // Too large, for the client or for the process's budget: the
            // same response would be again.
            Errno::Efbig | Errno::Eagain => false,
            _ => safe,
          },
        };
      if !retry {
        return result.map(|(response, _)| response);
      }
      let wait = match &result {
        Ok((_, Some(after))) => (*after).min(Duration::from_secs(30)),
        _ => delay,
      };
      tokio::time::sleep(wait).await;
      // Counted once the wait is over, so a cancel during it counts nothing.
      layer.add(|c| &c.retries, 1);
      delay = delay.saturating_mul(2);
    }
  }

  /// The response's status and headers, read into a buffer charged to
  /// `budget`, and how many bytes of the response's cap the headers take.
  /// They're charged before they're copied out of the response.
  fn headers(
    &self,
    response: &reqwest::Response,
    budget: &Budget,
    over: &impl Fn(SysError) -> SysError,
    too_big: &impl Fn() -> SysError,
  ) -> SysResult<(VmBuffer<FetchResponse>, usize)> {
    let header_bytes: usize = response
      .headers()
      .iter()
      .map(|(name, value)| name.as_str().len() + value.len())
      .sum();
    if header_bytes > self.max_response_bytes {
      return Err(too_big());
    }
    let header_room = allocated(response.headers().len() * size_of::<(String, String)>())
      + response
        .headers()
        .iter()
        .map(|(name, value)| {
          // A value that isn't UTF-8 can grow by two bytes for each byte
          // replaced.
          allocated(name.as_str().len()) + allocated(value.len() * 3)
        })
        .sum::<usize>();
    let mut read = VmBuffer::new(
      budget,
      FetchResponse {
        status: response.status().as_u16(),
        headers: Vec::new(),
        body: Vec::new(),
      },
    )
    .map_err(over)?;
    read
      .grow_with(header_room, |read| {
        read.headers = response
          .headers()
          .iter()
          .map(|(name, value)| {
            (
              name.as_str().to_owned(),
              String::from_utf8_lossy(value.as_bytes()).into_owned(),
            )
          })
          .collect();
      })
      .map_err(over)?;
    Ok((read, header_bytes))
  }

  /// Sends once. Returns the response and any `Retry-After` it carried.
  async fn attempt(
    &self,
    (request, body): (&FetchRequest, Bytes),
    url: &Url,
    method: Method,
    budget: &Budget,
  ) -> SysResult<(VmBuffer<FetchResponse>, Option<Duration>)> {
    let mut outgoing = self
      .client
      .request(method, url.clone())
      .build()
      .map_err(|error| transport(url, &error))?;
    for inject in &self.inject {
      if inject.scope.covers(url) {
        outgoing.headers_mut().remove(inject.name.as_str());
      }
    }
    let mut builder = reqwest::RequestBuilder::from_parts(self.client.clone(), outgoing);
    for (name, value) in &request.headers {
      let lower = name.to_ascii_lowercase();
      if RESERVED.contains(&lower.as_str())
        || self
          .inject
          .iter()
          .any(|inject| inject.name == lower && inject.scope.covers(url))
      {
        continue;
      }
      builder = builder.header(name, value);
    }
    for inject in &self.inject {
      if inject.scope.covers(url) {
        builder = builder.header(&inject.name, &inject.value);
      }
    }
    let mut response = builder
      .body(body)
      .send()
      .await
      .map_err(|error| transport(url, &error))?;
    // What this attempt reads is held in a buffer charged to the process's
    // budget, which goes back as the response, so the bytes stay counted
    // until the sandbox takes them as the reply.
    let over =
      |error: SysError| SysError::new(error.errno, format!("{url}: {}", error.message));
    let too_big = || {
      SysError::new(
        Errno::Efbig,
        format!("{url}: response is over {} bytes", self.max_response_bytes),
      )
    };
    let retry_after = response
      .headers()
      .get(reqwest::header::RETRY_AFTER)
      .and_then(|value| value.to_str().ok())
      .and_then(|value| value.trim().parse::<u64>().ok())
      .map(Duration::from_secs);
    let (mut read, header_bytes) = self.headers(&response, budget, &over, &too_big)?;
    while let Some(chunk) = response
      .chunk()
      .await
      .map_err(|error| transport(url, &error))?
    {
      if header_bytes + read.body.len() + chunk.len() > self.max_response_bytes {
        return Err(too_big());
      }
      read
        .extend_within(|response| &mut response.body, &chunk)
        .map_err(over)?;
    }
    Ok((read, retry_after))
  }
}

/// Maps a reqwest error to the errno `Network::fetch` documents for it.
fn transport(url: &Url, error: &reqwest::Error) -> SysError {
  let errno = if error.is_timeout() {
    Errno::Etimedout
  } else if error.is_connect() {
    connect_errno(error)
  } else if error.is_body() || error.is_decode() {
    Errno::Econnreset
  } else {
    Errno::Eio
  };
  SysError::new(errno, format!("{url}: {error}"))
}

/// Tells a failure to connect apart by walking the error's sources: the
/// resolver's error, which hyper-util wraps with the message "dns error", and
/// the socket's `io::Error`. Whatever is left failed after the socket
/// opened, which is the TLS handshake.
fn connect_errno(error: &reqwest::Error) -> Errno {
  for source in std::iter::successors(error.source(), |source| (*source).source()) {
    if source.to_string() == "dns error" {
      return Errno::Enoent;
    }
    if let Some(error) = source.downcast_ref::<io::Error>() {
      match error.kind() {
        io::ErrorKind::ConnectionRefused => return Errno::Econnrefused,
        io::ErrorKind::HostUnreachable | io::ErrorKind::NetworkUnreachable => {
          return Errno::Ehostunreach;
        }
        io::ErrorKind::TimedOut => return Errno::Etimedout,
        io::ErrorKind::ConnectionReset => return Errno::Econnreset,
        _ => {}
      }
    }
  }
  Errno::Eio
}

#[cfg(test)]
mod tests {
  use super::{Scope, Url};

  fn covers(rule: &str, url: &str) -> bool {
    Scope::parse(rule).covers(&Url::parse(url).expect("url"))
  }

  #[test]
  fn scopes_match_whole_origins_and_path_segments() {
    let rule = "https://api.example.com/v1";
    assert!(covers(rule, "https://api.example.com/v1"));
    assert!(covers(rule, "https://api.example.com/v1/models?x=1"));
    assert!(covers(rule, "https://API.example.com:443/v1/"));
    assert!(!covers(rule, "https://api.example.com/v10"));
    assert!(!covers(rule, "https://api.example.com/"));
    assert!(!covers(rule, "https://api.example.com.evil.test/v1"));
    assert!(!covers(
      rule,
      "https://evil.test/https://api.example.com/v1"
    ));
    assert!(!covers(rule, "https://api.example.com:8443/v1"));
    assert!(!covers(rule, "http://api.example.com/v1"));
    assert!(!covers(rule, "https://user@api.example.com.evil.test/v1"));
  }

  #[test]
  #[should_panic(expected = "cleartext")]
  fn a_credential_cant_be_scoped_to_plain_http() {
    let _ = crate::Http::builder().header("http://api.example.com", "authorization", "x");
  }

  #[test]
  fn a_credential_can_be_scoped_to_https_or_a_loopback_host() {
    for url in [
      "https://api.example.com",
      "http://localhost:8080",
      "http://127.0.0.1:8080",
      "http://127.1",
      "http://[::1]:8080",
    ] {
      let _ = crate::Http::builder().header(url, "authorization", "x");
    }
  }

  #[test]
  #[should_panic(expected = "cleartext")]
  fn a_name_that_ends_in_localhost_isnt_loopback() {
    let _ = crate::Http::builder().header("http://localhost.evil.test", "a", "x");
  }

  #[test]
  fn a_bare_origin_covers_every_path() {
    assert!(covers("http://127.0.0.1:8080", "http://127.0.0.1:8080/a/b"));
    assert!(covers("http://127.0.0.1:8080/", "http://127.0.0.1:8080/"));
    assert!(!covers("http://127.0.0.1:8080", "http://127.0.0.1:8081/"));
  }

  #[test]
  fn dot_segments_cannot_climb_out_of_a_prefix() {
    assert!(!covers(
      "https://api.example.com/v1",
      "https://api.example.com/v1/../admin"
    ));
    assert!(!covers(
      "https://api.example.com/v1",
      "https://api.example.com/v1/%2e%2e/admin"
    ));
  }

  #[test]
  fn segments_a_server_may_route_elsewhere_are_outside_every_prefix() {
    let rule = "http://api.example.com/v1";
    for path in [
      "/v1/..;/admin",
      "/v1/.%2e;/admin",
      "/v1/..%5cadmin",
      "/v1/..%5Cadmin",
      "/v1/..%2Fadmin",
      "/v1/%2e%2e%2fadmin",
      "/v1/%2E%2E/admin",
      "/v1/models;jsessionid=1",
      "/v1/a%00b",
      "/v1;/x",
    ] {
      let url = format!("http://api.example.com{path}");
      assert!(!covers(rule, &url), "{url}");
    }
    // Only the decoded segment matters: a `%` that isn't an escape, or an
    // escape of an ordinary byte, is fine.
    assert!(covers(rule, "http://api.example.com/v1/100%25/a%20b"));
    assert!(covers(rule, "http://api.example.com/v1/50%off"));
    // An origin rule has no prefix for a segment to climb out of.
    assert!(covers(
      "http://api.example.com",
      "http://api.example.com/..;/x"
    ));
  }
}
