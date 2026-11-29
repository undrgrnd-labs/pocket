use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use pocket_contracts::{Budget, FetchRequest, Network, VmBuffer};
use pocket_http::Http;

#[test]
fn injected_authorization_replaces_url_userinfo_authorization() {
  let listener = TcpListener::bind("127.0.0.1:0").expect("bind");
  let address = listener.local_addr().expect("address");
  let server = std::thread::spawn(move || {
    let (mut stream, _) = listener.accept().expect("accept");
    stream
      .set_read_timeout(Some(Duration::from_secs(5)))
      .expect("read timeout");
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
      let mut byte = [0];
      stream.read_exact(&mut byte).expect("request header");
      bytes.push(byte[0]);
      assert!(bytes.len() < 16 * 1024);
    }
    stream
      .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
      .expect("response");
    String::from_utf8(bytes).expect("request UTF-8")
  });
  let scope = format!("http://{address}/allowed");
  let http = Http::builder()
    .allow(&scope)
    .header(&scope, "authorization", "Bearer host-secret")
    .retries(0, Duration::ZERO)
    .timeout(Duration::from_secs(5))
    .build();
  let reply = http
    .fetch(
      VmBuffer::unbudgeted(FetchRequest {
        method: "GET".into(),
        url: format!("http://guest:chosen@{address}/allowed"),
        headers: vec![("Authorization".into(), "Bearer direct-guest-header".into())],
        body: Vec::new(),
      }),
      Budget::unlimited(),
    )
    .wait()
    .expect("fetch");
  assert_eq!(reply.status, 200);
  let wire = server.join().expect("server");
  let authorization = wire
    .lines()
    .filter_map(|line| line.split_once(':'))
    .filter(|(name, _)| name.eq_ignore_ascii_case("authorization"))
    .map(|(_, value)| value.trim().to_owned())
    .collect::<Vec<_>>();
  eprintln!("authorization fields on wire: {authorization:?}");
  assert_eq!(authorization, ["Bearer host-secret"]);
}
