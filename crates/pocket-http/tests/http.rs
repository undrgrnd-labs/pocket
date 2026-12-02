//! Runs `pocket-http` against a local server that echoes requests, fails on
//! demand, redirects, sends large bodies and stalls.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use axum::Router;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use pocket_abi::testing::eventually;
use pocket_abi::{Errno, SysError, SysResult};
use pocket_contracts::Op;
use pocket_contracts::{Budget, FetchRequest, FetchResponse, Network, VmBuffer};
use pocket_http::{Exchange, Http};
use serde_json::{Value, json};

#[derive(Clone, Default)]
struct Hits(Arc<Mutex<HashMap<String, usize>>>);

impl Hits {
  /// Counts a hit on `key` and returns how many came before it.
  fn hit(&self, key: &str) -> usize {
    let mut hits = self.0.lock().expect("hits");
    let count = hits.entry(key.to_owned()).or_default();
    *count += 1;
    *count - 1
  }
}

async fn echo(method: Method, uri: Uri, headers: HeaderMap, body: Bytes) -> Response {
  let headers: Vec<(String, String)> = headers
    .iter()
    .map(|(name, value)| (name.to_string(), value.to_str().unwrap_or("").to_owned()))
    .collect();
  let reply = json!({
    "method": method.as_str(),
    "path": uri.path(),
    "headers": headers,
    "body": String::from_utf8_lossy(&body),
  });
  ([("content-type", "application/json")], reply.to_string()).into_response()
}

/// Fails with `status` the first `times` hits on `key`, then echoes.
async fn flaky(
  State(hits): State<Hits>,
  Path((key, status, times)): Path<(String, u16, usize)>,
  method: Method,
  uri: Uri,
  headers: HeaderMap,
  body: Bytes,
) -> Response {
  if hits.hit(&key) < times {
    let status = StatusCode::from_u16(status).expect("status");
    return (status, [("retry-after", "0")], "try again").into_response();
  }
  echo(method, uri, headers, body).await
}

/// A short body after 40 headers of 1,000 bytes each.
async fn headers() -> Response {
  let mut response = "short".into_response();
  for index in 0..40 {
    response.headers_mut().insert(
      axum::http::HeaderName::try_from(format!("x-filler-{index}")).expect("name"),
      "v".repeat(1_000).parse().expect("value"),
    );
  }
  response
}

async fn count(State(hits): State<Hits>, Path(key): Path<String>) -> String {
  hits
    .0
    .lock()
    .expect("hits")
    .get(&key)
    .copied()
    .unwrap_or(0)
    .to_string()
}

/// Counts a hit on `key` and refuses it with a 503 and no `Retry-After`, so a
/// client waits out its own backoff before it tries again.
async fn overloaded(State(hits): State<Hits>, Path(key): Path<String>) -> Response {
  hits.hit(&key);
  (StatusCode::SERVICE_UNAVAILABLE, "overloaded").into_response()
}

/// What the server's `/hold/{key}` route has seen: requests wait there until
/// the test releases them, so the test decides how long they take and counts
/// how many it saw at once. Each key has its own gate, so tests running side
/// by side never release each other's requests.
#[derive(Default)]
struct Holds(Mutex<HashMap<String, Held>>);

#[derive(Clone)]
struct Held {
  arrived: usize,
  now: usize,
  peak: usize,
  release: Arc<tokio::sync::Semaphore>,
}

impl Default for Held {
  fn default() -> Self {
    Self {
      arrived: 0,
      now: 0,
      peak: 0,
      release: Arc::new(tokio::sync::Semaphore::new(0)),
    }
  }
}

fn holds() -> &'static Holds {
  static HOLDS: OnceLock<Holds> = OnceLock::new();
  HOLDS.get_or_init(Holds::default)
}

impl Holds {
  fn seen(&self, key: &str) -> Held {
    self
      .0
      .lock()
      .expect("holds")
      .get(key)
      .cloned()
      .unwrap_or_default()
  }

  /// Counts a request arriving under `key`, and returns the gate it waits on.
  fn arrive(&self, key: &str) -> Arc<tokio::sync::Semaphore> {
    let mut seen = self.0.lock().expect("holds");
    let held = seen.entry(key.to_owned()).or_default();
    held.arrived += 1;
    held.now += 1;
    held.peak = held.peak.max(held.now);
    Arc::clone(&held.release)
  }

  fn leave(&self, key: &str) {
    self
      .0
      .lock()
      .expect("holds")
      .entry(key.to_owned())
      .or_default()
      .now -= 1;
  }

  /// Lets `count` requests held under `key`, now or later, finish.
  fn release(&self, key: &str, count: usize) {
    let mut seen = self.0.lock().expect("holds");
    seen
      .entry(key.to_owned())
      .or_default()
      .release
      .add_permits(count);
  }
}

async fn hold(Path(key): Path<String>) -> &'static str {
  let holds = holds();
  let release = holds.arrive(&key);
  release.acquire().await.expect("open").forget();
  holds.leave(&key);
  "done"
}

fn server() -> &'static str {
  static BASE: OnceLock<String> = OnceLock::new();
  BASE.get_or_init(|| {
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
      let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("server runtime");
      runtime.block_on(async move {
        let app = Router::new()
          .route("/echo", any(echo))
          .route("/echo/{*rest}", any(echo))
          .route("/allowed", any(echo))
          .route("/allowed/{*rest}", any(echo))
          .route("/allowedx", any(echo))
          .route("/flaky/{key}/{status}/{times}", any(flaky))
          .route("/overloaded/{key}", any(overloaded))
          .route("/count/{key}", any(count))
          .route(
            "/redirect",
            any(|| async {
              (
                StatusCode::FOUND,
                [("location", "/flaky/auth-redirect/200/0")],
                "redirect",
              )
            }),
          )
          .route("/big", any(|| async { "x".repeat(100_000) }))
          .route("/headers", any(headers))
          .route("/hold/{key}", any(hold))
          .route(
            "/slow",
            any(|| async {
              tokio::time::sleep(Duration::from_secs(3)).await;
              "late"
            }),
          )
          .with_state(Hits::default());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
          .await
          .expect("bind");
        sender
          .send(format!("http://{}", listener.local_addr().expect("addr")))
          .expect("send base");
        axum::serve(listener, app).await.expect("serve");
      });
    });
    receiver.recv().expect("server base")
  })
}

fn url(path: &str) -> String {
  format!("{}{path}", server())
}

fn userinfo_url(path: &str) -> String {
  url(path).replacen("http://", "http://guest:chosen@", 1)
}

fn request(
  method: &str,
  path: &str,
  headers: &[(&str, &str)],
  body: &str,
) -> FetchRequest {
  FetchRequest {
    method: method.to_owned(),
    url: url(path),
    headers: headers
      .iter()
      .map(|(name, value)| ((*name).to_owned(), (*value).to_owned()))
      .collect(),
    body: body.as_bytes().to_vec(),
  }
}

fn fetch(http: &Http, request: FetchRequest) -> SysResult<VmBuffer<FetchResponse>> {
  http
    .fetch(VmBuffer::unbudgeted(request), Budget::unlimited())
    .wait()
}

fn json_body(response: &FetchResponse) -> Value {
  serde_json::from_slice(&response.body).expect("json body")
}

fn header<'a>(echoed: &'a Value, name: &str) -> Vec<&'a str> {
  echoed["headers"]
    .as_array()
    .expect("headers")
    .iter()
    .filter(|pair| pair[0] == name)
    .map(|pair| pair[1].as_str().expect("value"))
    .collect()
}

fn fast() -> pocket_http::Builder {
  Http::builder().retries(2, Duration::from_millis(10))
}

#[test]
fn rules_admit_their_prefix_and_methods_only() {
  let http = Http::builder()
    .allow(&url("/allowed"))
    .allow_methods(&url("/echo"), &["GET"])
    .build();
  let ok =
    |method: &str, path: &str| fetch(&http, request(method, path, &[], "")).is_ok();
  assert!(ok("GET", "/allowed"));
  assert!(ok("POST", "/allowed/deeper"));
  assert!(!ok("GET", "/allowedx"));
  assert!(ok("GET", "/echo/x"));
  assert!(!ok("POST", "/echo/x"));
  let port: u16 = server()
    .rsplit(':')
    .next()
    .and_then(|p| p.parse().ok())
    .expect("port");
  let other_port = FetchRequest {
    url: format!("http://127.0.0.1:{}/allowed", port.wrapping_add(1).max(1)),
    ..request("GET", "/allowed", &[], "")
  };
  assert_eq!(
    fetch(&http, other_port).expect_err("port").errno,
    Errno::Eacces
  );
  let file = FetchRequest {
    url: "file:///etc/passwd".to_owned(),
    ..request("GET", "/", &[], "")
  };
  assert_eq!(fetch(&http, file).expect_err("scheme").errno, Errno::Eacces);
}

#[test]
fn injected_headers_replace_the_guests_and_stay_hidden() {
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = Arc::clone(&seen);
  let http = Http::builder()
    .allow(&url("/echo"))
    .header(&url("/echo"), "AuThOrIzAtIoN", "Bearer host-secret")
    .rewrite(|request: &mut FetchRequest| -> SysResult<()> {
      assert!(!format!("{request:?}").contains("host-secret"));
      request.url = userinfo_url("/echo");
      request.headers.push((
        "AUTHORIZATION".to_owned(),
        "Bearer rewrite-guest".to_owned(),
      ));
      Ok(())
    })
    .gate(|request: &FetchRequest| -> SysResult<()> {
      assert!(!format!("{request:?}").contains("host-secret"));
      Ok(())
    })
    .observer(move |exchange: &Exchange<'_>| {
      log
        .lock()
        .expect("log")
        .push(format!("{:?}", exchange.request));
    })
    .build();
  let response = fetch(
    &http,
    request(
      "POST",
      "/echo",
      &[
        ("authorization", "Bearer guest"),
        ("Authorization", "Bearer second-guest"),
        ("x-trace", "1"),
        ("host", "evil.test"),
      ],
      "{}",
    ),
  )
  .expect("fetch");
  let echoed = json_body(&response);
  assert_eq!(header(&echoed, "authorization"), ["Bearer host-secret"]);
  assert_eq!(header(&echoed, "x-trace"), ["1"]);
  assert!(header(&echoed, "host")[0].starts_with("127.0.0.1"));
  let seen = seen.lock().expect("seen");
  assert_eq!(seen.len(), 1);
  assert!(!seen[0].contains("host-secret"), "{}", seen[0]);
  assert!(!String::from_utf8_lossy(&response.body).contains("guest"));
}

#[test]
fn authorization_ownership_matches_the_origin_and_path() {
  let http = Http::builder()
    .allow(server())
    .allow(&server().replace("127.0.0.1", "localhost"))
    .header(&url("/allowed"), "Authorization", "Bearer host-secret")
    .build();
  for (target, expected) in [
    (userinfo_url("/allowed"), "Bearer host-secret"),
    (userinfo_url("/allowed/deeper"), "Bearer host-secret"),
    (userinfo_url("/allowedx"), "Basic Z3Vlc3Q6Y2hvc2Vu"),
    (userinfo_url("/echo"), "Basic Z3Vlc3Q6Y2hvc2Vu"),
    (
      userinfo_url("/allowed").replace("127.0.0.1", "localhost"),
      "Basic Z3Vlc3Q6Y2hvc2Vu",
    ),
  ] {
    let response = fetch(
      &http,
      FetchRequest {
        url: target.clone(),
        ..request("GET", "/", &[], "")
      },
    )
    .expect("fetch");
    assert_eq!(
      header(&json_body(&response), "authorization"),
      [expected],
      "{target}"
    );
  }
}

#[test]
fn authorization_preserves_unowned_and_repeated_host_values() {
  let http = Http::builder()
    .allow(server())
    .header(&url("/allowed"), "Authorization", "Bearer first-host")
    .header(&url("/allowed"), "AUTHORIZATION", "Bearer second-host")
    .build();
  for (path, expected) in [
    ("/allowed", ["Bearer first-host", "Bearer second-host"]),
    ("/echo", ["Basic Z3Vlc3Q6Y2hvc2Vu", "Bearer direct-guest"]),
  ] {
    let response = fetch(
      &http,
      FetchRequest {
        url: userinfo_url(path),
        ..request(
          "POST",
          path,
          &[("Authorization", "Bearer direct-guest")],
          "body",
        )
      },
    )
    .expect("fetch");
    let echoed = json_body(&response);
    assert_eq!(header(&echoed, "authorization"), expected);
    assert_eq!(echoed["method"], "POST");
    assert_eq!(echoed["body"], "body");
    assert_eq!(
      header(&echoed, "user-agent"),
      [concat!("pocket-http/", env!("CARGO_PKG_VERSION"))]
    );
  }
}

#[test]
fn authorization_is_not_carried_through_redirects() {
  let http = Http::builder()
    .allow(&url("/redirect"))
    .header(&url("/redirect"), "authorization", "Bearer host-secret")
    .build();
  let response = fetch(
    &http,
    FetchRequest {
      url: userinfo_url("/redirect"),
      ..request("GET", "/redirect", &[], "")
    },
  )
  .expect("redirect");
  assert_eq!(response.status, 302);
  assert_eq!(response.body, b"redirect");
  let location = response
    .headers
    .iter()
    .find(|(name, _)| name == "location")
    .expect("location");
  assert_eq!(location.1, "/flaky/auth-redirect/200/0");
  let error = fetch(&http, request("GET", &location.1, &[], ""))
    .expect_err("redirect target is not allowed");
  assert_eq!(error.errno, Errno::Eacces);
  let counter = Http::builder().allow(&url("/count")).build();
  let response =
    fetch(&counter, request("GET", "/count/auth-redirect", &[], "")).expect("count");
  assert_eq!(response.body, b"0");
}

#[test]
fn invalid_host_authorization_remains_a_hidden_error() {
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = Arc::clone(&seen);
  let http = Http::builder()
    .allow(&url("/echo"))
    .header(&url("/echo"), "authorization", "Bearer host-secret\r\n")
    .retries(0, Duration::ZERO)
    .observer(move |exchange: &Exchange<'_>| {
      log.lock().expect("log").push(format!("{exchange:?}"));
    })
    .build();
  let error = fetch(
    &http,
    FetchRequest {
      url: userinfo_url("/echo"),
      ..request("GET", "/echo", &[], "")
    },
  )
  .expect_err("invalid host header");
  assert_eq!(error.errno, Errno::Eio);
  assert!(!error.message.contains("host-secret"));
  let seen = seen.lock().expect("seen");
  assert_eq!(seen.len(), 1);
  assert!(!seen[0].contains("host-secret"));
}

#[test]
fn refused_requests_are_retried_and_unsafe_ones_are_not() {
  let http = fast().allow(server()).build();
  let response = fetch(&http, request("POST", "/flaky/a/503/2", &[], "")).expect("fetch");
  assert_eq!(response.status, 200);
  assert_eq!(http.stats().retries, 2);

  let response = fetch(&http, request("POST", "/flaky/b/502/1", &[], "")).expect("fetch");
  assert_eq!(
    response.status, 502,
    "a POST that may have landed isn't repeated"
  );
  let response = fetch(&http, request("GET", "/flaky/c/502/1", &[], "")).expect("fetch");
  assert_eq!(response.status, 200, "a GET is");

  let response = fetch(&http, request("GET", "/flaky/d/503/5", &[], "")).expect("fetch");
  assert_eq!(response.status, 503, "retries run out");
  let hits = fetch(&http, request("GET", "/count/d", &[], "")).expect("count");
  assert_eq!(hits.body, b"3");

  let unsafe_http = fast().allow(server()).retry_non_idempotent().build();
  let response =
    fetch(&unsafe_http, request("POST", "/flaky/e/502/1", &[], "")).expect("fetch");
  assert_eq!(response.status, 200);
}

#[test]
fn large_bodies_and_slow_servers_fail_cleanly() {
  let http = fast()
    .allow(server())
    .max_response_bytes(10_000)
    .timeout(Duration::from_millis(300))
    .build();
  let error = fetch(&http, request("GET", "/big", &[], "")).expect_err("too big");
  assert_eq!(error.errno, Errno::Efbig);
  let error = fetch(&http, request("POST", "/slow", &[], "")).expect_err("too slow");
  assert_eq!(error.errno, Errno::Etimedout);
  assert_eq!(http.stats().failures, 2);
}

#[test]
fn response_headers_count_against_the_response_cap() {
  let http = fast().allow(server()).max_response_bytes(10_000).build();
  let error = fetch(&http, request("GET", "/headers", &[], "")).expect_err("too big");
  assert_eq!(error.errno, Errno::Efbig, "{error}");
  let roomy = fast().allow(server()).max_response_bytes(100_000).build();
  let response = fetch(&roomy, request("GET", "/headers", &[], "")).expect("fits");
  assert_eq!(response.body, b"short");
}

#[test]
fn response_headers_are_charged_to_the_budget() {
  let http = fast().allow(server()).build();
  let budget = Budget::new("process", 1 << 20);
  let response = http
    .fetch(
      VmBuffer::unbudgeted(request("GET", "/headers", &[], "")),
      budget.clone(),
    )
    .wait()
    .expect("fetch");
  let headers: usize = response
    .headers
    .iter()
    .map(|(name, value)| name.len() + value.len())
    .sum();
  assert!(headers >= 40_000, "{headers}");
  assert!(
    budget.used() >= headers,
    "{budget:?} for {headers} header bytes"
  );
  drop(response);
  assert_eq!(budget.used(), 0);

  // Alone, one response may pass the budget, so something else holds part
  // of it.
  let small = Budget::new("process", 10_000);
  let _held = small.take(10).expect("room");
  let error = http
    .fetch(
      VmBuffer::unbudgeted(request("GET", "/headers", &[], "")),
      small.clone(),
    )
    .wait()
    .expect_err("no room for the headers");
  assert_eq!(error.errno, Errno::Eagain, "{error}");
  assert_eq!(
    small.used(),
    10,
    "the refused headers gave their bytes back"
  );
}

#[test]
fn every_attempt_sends_the_whole_body_and_it_is_charged_once() {
  let http = fast().allow(server()).build();
  let budget = Budget::new("process", 1 << 20);
  let body = "b".repeat(200_000);
  let request = VmBuffer::new(&budget, request("PUT", "/flaky/body/503/2", &[], &body))
    .expect("room");
  let charged = budget.used();
  assert!(
    charged >= body.len() && charged < 2 * body.len(),
    "{charged}"
  );
  let response = http.fetch(request, budget.clone()).wait().expect("fetch");
  assert_eq!(http.stats().retries, 2);
  assert_eq!(json_body(&response)["body"], body.as_str());
}

#[test]
fn a_body_past_the_budget_fails_and_is_not_retried() {
  let http = fast().allow(server()).build();
  let budget = Budget::new("process", 1_000);
  let _held = budget.take(10).expect("room");
  let error = http
    .fetch(
      VmBuffer::unbudgeted(request("GET", "/big", &[], "")),
      budget.clone(),
    )
    .wait()
    .expect_err("over the budget");
  assert_eq!(error.errno, Errno::Eagain, "{error}");
  assert_eq!(http.stats().retries, 0);
  assert_eq!(budget.used(), 10, "the refused body gave its bytes back");
  let response = http
    .fetch(
      VmBuffer::unbudgeted(request("GET", "/big", &[], "")),
      Budget::new("process", 1_000),
    )
    .wait()
    .expect("alone, one response may pass the budget");
  assert!(response.body.len() > 1_000);
}

#[test]
fn a_response_holds_its_bytes_against_the_budget_until_it_is_dropped() {
  let http = fast().allow(server()).build();
  let budget = Budget::new("process", 150_000);
  let first = http
    .fetch(
      VmBuffer::unbudgeted(request("GET", "/big", &[], "")),
      budget.clone(),
    )
    .wait()
    .expect("room for one");
  assert!(
    budget.used() >= first.body.len(),
    "{budget:?} for a body of {}",
    first.body.len()
  );
  let error = http
    .fetch(
      VmBuffer::unbudgeted(request("GET", "/big", &[], "")),
      budget.clone(),
    )
    .wait()
    .expect_err("no room beside the first");
  assert_eq!(error.errno, Errno::Eagain, "{error}");
  drop(first);
  assert_eq!(budget.used(), 0);
}

#[test]
fn the_gate_can_refuse_after_the_rules_admit() {
  let left = Mutex::new(2_usize);
  let http = Http::builder()
    .allow(&url("/echo"))
    .gate(move |_: &FetchRequest| {
      let mut left = left.lock().expect("budget");
      *left = left
        .checked_sub(1)
        .ok_or_else(|| SysError::new(Errno::Eacces, "budget spent"))?;
      Ok(())
    })
    .build();
  for _ in 0..2 {
    fetch(&http, request("GET", "/echo", &[], "")).expect("within budget");
  }
  let error = fetch(&http, request("GET", "/echo", &[], "")).expect_err("over budget");
  assert_eq!(error.errno, Errno::Eacces);
  assert_eq!(error.message, "budget spent");
  let stats = http.stats();
  assert_eq!((stats.requests, stats.refused, stats.responses), (2, 1, 2));
}

#[test]
fn callers_share_the_client_and_keep_their_own_counts() {
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = Arc::clone(&seen);
  let ada_seen = Arc::new(Mutex::new(0));
  let ada_log = Arc::clone(&ada_seen);
  let http = Http::builder()
    .allow(&url("/echo"))
    .header(&url("/echo"), "authorization", "Bearer host-secret")
    .observer(move |exchange: &Exchange<'_>| {
      log
        .lock()
        .expect("log")
        .push(exchange.caller.map(str::to_owned));
    })
    .build();
  let ada = http
    .caller("ada")
    .observer(move |_: &Exchange<'_>| *ada_log.lock().expect("ada") += 1)
    .build();
  let bruno = http.caller("bruno").build();
  assert_eq!((ada.name(), http.name()), (Some("ada"), None));

  for _ in 0..2 {
    let echoed = json_body(&fetch(&ada, request("GET", "/echo", &[], "")).expect("ada"));
    assert_eq!(header(&echoed, "authorization"), ["Bearer host-secret"]);
  }
  fetch(&bruno, request("GET", "/echo", &[], "")).expect("bruno");
  fetch(&http, request("GET", "/echo", &[], "")).expect("client");
  let refused = fetch(&bruno, request("GET", "/big", &[], "")).expect_err("rules");
  assert_eq!(
    refused.errno,
    Errno::Eacces,
    "callers keep the client's rules"
  );

  assert_eq!(ada.stats().requests, 2);
  assert_eq!((bruno.stats().requests, bruno.stats().refused), (1, 1));
  assert_eq!((http.stats().requests, http.stats().refused), (4, 1));
  assert_eq!(
    *ada_seen.lock().expect("ada"),
    2,
    "a caller sees only its own"
  );
  let mut callers = seen.lock().expect("seen").clone();
  callers.sort();
  assert_eq!(
    callers,
    [
      None,
      Some("ada".to_owned()),
      Some("ada".to_owned()),
      Some("bruno".to_owned())
    ]
  );
}

#[test]
fn every_gate_must_admit_a_callers_request() {
  let spent = Arc::new(Mutex::new(false));
  let closed = Arc::clone(&spent);
  let http = Http::builder()
    .allow(&url("/echo"))
    .gate(move |_: &FetchRequest| {
      if *closed.lock().expect("closed") {
        Err(SysError::new(Errno::Eacces, "the studio's budget is spent"))
      } else {
        Ok(())
      }
    })
    .build();
  let ada = http
    .caller("ada")
    .gate(|_: &FetchRequest| Err(SysError::new(Errno::Eacces, "ada's budget is spent")))
    .build();
  let bruno = http.caller("bruno").build();

  let error = fetch(&ada, request("GET", "/echo", &[], "")).expect_err("ada's gate");
  assert_eq!(error.message, "ada's budget is spent");
  fetch(&bruno, request("GET", "/echo", &[], "")).expect("bruno has budget");
  *spent.lock().expect("spent") = true;
  let error = fetch(&bruno, request("GET", "/echo", &[], "")).expect_err("client gate");
  assert_eq!(error.message, "the studio's budget is spent");
}

#[test]
fn rewrites_run_callers_first_and_the_rules_judge_the_result() {
  let sent = Arc::new(Mutex::new(Vec::new()));
  let log = Arc::clone(&sent);
  let http = Http::builder()
    .allow(&url("/echo"))
    .header(&url("/echo"), "authorization", "Bearer host-secret")
    .rewrite(|request: &mut FetchRequest| -> SysResult<()> {
      let mut body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
      body["seen_by_client"] = json!(body["model"].clone());
      request.body = body.to_string().into_bytes();
      Ok(())
    })
    .observer(move |exchange: &Exchange<'_>| {
      log.lock().expect("log").push(format!(
        "{:?} {}",
        exchange.request.headers,
        String::from_utf8_lossy(&exchange.request.body)
      ));
    })
    .build();
  let ada = http
    .caller("ada")
    .rewrite(|request: &mut FetchRequest| -> SysResult<()> {
      let mut body: Value = serde_json::from_slice(&request.body).unwrap_or_default();
      body["model"] = json!("pinned/model");
      request.body = body.to_string().into_bytes();
      request
        .headers
        .push(("host".to_owned(), "evil.test".to_owned()));
      Ok(())
    })
    .build();

  let response = fetch(
    &ada,
    request("POST", "/echo", &[], r#"{"model":"guest/choice"}"#),
  )
  .expect("fetch");
  let echoed = json_body(&response);
  let body: Value =
    serde_json::from_str(echoed["body"].as_str().expect("body")).expect("json");
  assert_eq!(
    body,
    json!({ "model": "pinned/model", "seen_by_client": "pinned/model" })
  );
  assert!(
    header(&echoed, "host")[0].starts_with("127.0.0.1"),
    "a rewrite can't set the client's headers"
  );
  let sent = sent.lock().expect("sent");
  assert!(
    sent[0].contains("pinned/model"),
    "observers see what was sent"
  );
  assert!(!sent[0].contains("host-secret"), "{}", sent[0]);

  let escape = http
    .caller("escape")
    .rewrite(|request: &mut FetchRequest| -> SysResult<()> {
      request.url = request.url.replace("/echo", "/big");
      Ok(())
    })
    .build();
  let error = fetch(&escape, request("GET", "/echo", &[], "")).expect_err("rules");
  assert_eq!(error.errno, Errno::Eacces);
  let refusing = http
    .caller("refusing")
    .rewrite(|_: &mut FetchRequest| -> SysResult<()> {
      Err(SysError::invalid("no images allowed"))
    })
    .build();
  let error = fetch(&refusing, request("GET", "/echo", &[], "")).expect_err("rewrite");
  assert_eq!(error.message, "no images allowed");
  assert_eq!(http.stats().refused, 2);
}

/// Waits until the server holds `count` requests under `key`.
fn until_held(key: &str, count: usize) {
  eventually(
    &format!("the server to hold {count} requests under {key}"),
    || holds().seen(key).arrived >= count,
  );
}

/// Sends a request to `/hold/{key}` through each of `callers` at once, and
/// returns them still waiting.
fn held(callers: &[&Http], key: &str) -> Vec<Op<VmBuffer<FetchResponse>>> {
  callers
    .iter()
    .map(|caller| {
      caller.fetch(
        VmBuffer::unbudgeted(request("GET", &format!("/hold/{key}"), &[], "")),
        Budget::unlimited(),
      )
    })
    .collect()
}

/// Waits for every request in `pending`, and checks they all succeeded.
fn all_ok(pending: Vec<Op<VmBuffer<FetchResponse>>>) {
  let results: Vec<_> = pending.into_iter().map(Op::wait).collect();
  assert!(results.iter().all(Result::is_ok), "{results:?}");
}

#[test]
fn a_caller_can_have_its_own_cap_within_the_clients() {
  let http = Http::builder().allow(&url("/hold")).concurrency(8).build();
  let ada = http.caller("ada").concurrency(1).build();
  let bruno = http.caller("bruno").build();
  let mut pending = held(&[&ada, &ada], "ada");
  pending.extend(held(&[&bruno, &bruno], "bruno"));
  // Both of bruno's requests are held at once with one of ada's, while her
  // second waits for the first: a request that reached the server by now would
  // show in her count. (A broken cap lets it through, so this can only pass
  // wrongly on a machine too slow to deliver it, never fail.)
  until_held("bruno", 2);
  until_held("ada", 1);
  assert_eq!(holds().seen("ada").arrived, 1, "ada's cap is 1");
  holds().release("ada", 2);
  holds().release("bruno", 2);
  all_ok(pending);
  assert_eq!(holds().seen("ada").peak, 1, "ada's requests took turns");
  assert_eq!(holds().seen("bruno").peak, 2, "bruno's ran alongside");

  let one = Http::builder().allow(&url("/hold")).concurrency(1).build();
  let (a, b) = (one.caller("a").build(), one.caller("b").build());
  let pending = held(&[&a, &b], "shared");
  until_held("shared", 1);
  holds().release("shared", 2);
  all_ok(pending);
  assert_eq!(holds().seen("shared").arrived, 2);
  assert_eq!(
    holds().seen("shared").peak,
    1,
    "callers share the client's cap"
  );
}

/// How many times the server has seen `key`, asked through a handle of its
/// own so it isn't counted or observed with the one under test.
fn hits_on(key: &str) -> usize {
  let probe = Http::builder().allow(server()).build();
  let hits =
    fetch(&probe, request("GET", &format!("/count/{key}"), &[], "")).expect("count");
  String::from_utf8_lossy(&hits.body).parse().expect("count")
}

fn wait_for_hits(key: &str, at_least: usize) {
  eventually(&format!("{key} to be hit"), || hits_on(key) >= at_least);
}

#[test]
fn a_cancelled_fetch_stops_retrying() {
  let seen = Arc::new(Mutex::new(Vec::new()));
  let log = Arc::clone(&seen);
  // The backoff outlasts `eventually`'s patience, so the cancel always lands
  // before the first retry, and a cancel that left the request running would
  // time out the wait for the observer below.
  let http = Http::builder()
    .allow(server())
    .retries(2, Duration::from_secs(60))
    .observer(move |exchange: &Exchange<'_>| {
      log.lock().expect("log").push((
        exchange.outcome.map_err(|error| error.errno).err(),
        exchange.attempts,
      ));
    })
    .build();
  let op = http.fetch(
    VmBuffer::unbudgeted(request("GET", "/overloaded/cancelled", &[], "")),
    Budget::unlimited(),
  );
  wait_for_hits("cancelled", 1);
  assert_eq!(http.stats().in_flight, 1);
  drop(op);

  eventually("the cancel to reach the observer", || {
    !seen.lock().expect("seen").is_empty()
  });
  assert_eq!(
    hits_on("cancelled"),
    1,
    "no second attempt after the cancel"
  );
  let stats = http.stats();
  assert_eq!((stats.in_flight, stats.failures, stats.retries), (0, 1, 0));
  assert_eq!(
    *seen.lock().expect("seen"),
    [(Some(Errno::Ecanceled), 1)],
    "observers hear about it once"
  );
}

#[test]
fn a_fetch_dropped_before_it_is_polled_is_cancelled_too() {
  let http = Http::builder().allow(server()).build();
  drop(http.fetch(
    VmBuffer::unbudgeted(request("GET", "/hold/never-polled", &[], "")),
    Budget::unlimited(),
  ));
  eventually("the dropped fetch to be counted", || {
    let stats = http.stats();
    (stats.in_flight, stats.failures) == (0, 1)
  });
  assert_eq!(holds().seen("never-polled").arrived, 0);
}

#[test]
fn a_method_that_isnt_a_token_is_refused_before_anything_is_counted() {
  let http = Http::builder().allow(server()).build();
  let error = fetch(&http, request("GE T", "/echo", &[], "")).expect_err("method");
  assert_eq!(error.errno, Errno::Einval);
  let stats = http.stats();
  assert_eq!((stats.refused, stats.requests, stats.failures), (1, 0, 0));
}

#[test]
fn each_way_to_fail_to_connect_has_its_own_errno() {
  let http = fast().allow("http://nosuch.invalid").build();
  let unknown = FetchRequest {
    url: "http://nosuch.invalid/".to_owned(),
    ..request("GET", "/", &[], "")
  };
  let error = fetch(&http, unknown).expect_err("unknown host");
  assert_eq!(error.errno, Errno::Enoent, "{error:?}");
  assert_eq!(http.stats().retries, 2, "an unknown host is tried again");

  // A port nothing listens on.
  let closed = {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.local_addr().expect("addr").port()
  };
  let http = fast().allow(&format!("http://127.0.0.1:{closed}")).build();
  let refused = FetchRequest {
    url: format!("http://127.0.0.1:{closed}/"),
    ..request("GET", "/", &[], "")
  };
  let error = fetch(&http, refused).expect_err("refused");
  assert_eq!(error.errno, Errno::Econnrefused, "{error:?}");

  // TLS to a server that speaks plain HTTP.
  let address = server().trim_start_matches("http://");
  let http = fast().allow(&format!("https://{address}")).build();
  let handshake = FetchRequest {
    url: format!("https://{address}/echo"),
    ..request("GET", "/", &[], "")
  };
  let error = fetch(&http, handshake).expect_err("handshake");
  assert_eq!(error.errno, Errno::Eio, "{error:?}");
}

#[test]
fn a_caller_gets_a_quarter_of_the_clients_cap_unless_it_asks_for_more() {
  let http = Http::builder().allow(&url("/hold")).concurrency(4).build();
  let (one, all) = (
    http.caller("one").build(),
    http.caller("all").concurrency(4).build(),
  );
  // A quarter of 4 is one place, so the two take turns. (A broken cap lets
  // the second through, so this can only pass wrongly, never fail.)
  let pending = held(&[&one, &one], "quarter");
  until_held("quarter", 1);
  assert_eq!(holds().seen("quarter").arrived, 1);
  holds().release("quarter", 2);
  all_ok(pending);
  assert_eq!(holds().seen("quarter").peak, 1);

  // A caller can ask for the whole cap, so both are held at once.
  let pending = held(&[&all, &all], "whole");
  until_held("whole", 2);
  holds().release("whole", 2);
  all_ok(pending);
  assert_eq!(holds().seen("whole").peak, 2);
}
