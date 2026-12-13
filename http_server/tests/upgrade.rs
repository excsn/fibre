//! HTTP/1.1 Upgrade: a 101 answer turns the connection into a byte stream between the client and the handler.

use std::time::Duration;

use bytes::Bytes;
use fibre_http_server::{Request, Response, ResponseBody, Server};
use http::StatusCode;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

const LIMIT: Duration = Duration::from_secs(10);

/// `/echo` upgrades and answers each chunk as `echo:<chunk>`. `/bye` upgrades, sends `bye` and ends. `/refuse` answers 200 to an upgrade request.
async fn route(mut req: Request) -> Response {
  match req.uri().path() {
    "/echo" => {
      let (tx, body) = ResponseBody::channel(4);
      tokio::spawn(async move {
        while let Ok(Some(chunk)) = req.body_mut().chunk().await {
          let mut out = b"echo:".to_vec();
          out.extend_from_slice(&chunk);
          if tx.send(Bytes::from(out)).await.is_err() {
            return;
          }
        }
      });
      Response::new(StatusCode::SWITCHING_PROTOCOLS).header("upgrade", "test").header("connection", "upgrade").with_body(body)
    }
    "/bye" => {
      let (tx, body) = ResponseBody::channel(1);
      tokio::spawn(async move {
        let _ = tx.send("bye").await;
      });
      Response::new(StatusCode::SWITCHING_PROTOCOLS).header("upgrade", "test").header("connection", "upgrade").with_body(body)
    }
    "/refuse" => Response::ok("no"),
    _ => Response::new(StatusCode::NOT_FOUND),
  }
}

async fn connect() -> TcpStream {
  let server = Server::builder().build(route).unwrap();
  let addr = server.bind_tcp("127.0.0.1:0").unwrap();
  std::mem::forget(server);
  TcpStream::connect(addr).await.unwrap()
}

fn upgrade_request(path: &str) -> String {
  format!("GET {path} HTTP/1.1\r\nhost: a.test\r\nupgrade: test\r\nconnection: Upgrade\r\n\r\n")
}

/// Reads a response head and returns it with whatever followed it.
async fn read_head(s: &mut TcpStream) -> (String, Vec<u8>) {
  let mut buf = Vec::new();
  let mut chunk = [0u8; 4096];
  loop {
    if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
      let rest = buf.split_off(end + 4);
      return (String::from_utf8(buf).unwrap().to_ascii_lowercase(), rest);
    }
    let n = tokio::time::timeout(LIMIT, s.read(&mut chunk)).await.expect("a response head in time").unwrap();
    assert!(n > 0, "closed before a response head: {:?}", String::from_utf8_lossy(&buf));
    buf.extend_from_slice(&chunk[..n]);
  }
}

async fn read_exactly(s: &mut TcpStream, mut have: Vec<u8>, want: &[u8]) -> Vec<u8> {
  let mut chunk = [0u8; 4096];
  while have.len() < want.len() {
    let n = tokio::time::timeout(LIMIT, s.read(&mut chunk)).await.expect("bytes in time").unwrap();
    assert!(n > 0, "closed after {:?}", String::from_utf8_lossy(&have));
    have.extend_from_slice(&chunk[..n]);
  }
  assert_eq!(String::from_utf8_lossy(&have[..want.len()]), String::from_utf8_lossy(want));
  have.split_off(want.len())
}

async fn read_eof(s: &mut TcpStream) {
  let mut chunk = [0u8; 64];
  let n = tokio::time::timeout(LIMIT, s.read(&mut chunk)).await.expect("the connection closes in time").unwrap_or(0);
  assert_eq!(n, 0, "expected the end, got {:?}", String::from_utf8_lossy(&chunk[..n]));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_101_carries_bytes_both_ways_until_the_client_closes() {
  let mut s = connect().await;
  s.write_all(upgrade_request("/echo").as_bytes()).await.unwrap();
  let (head, rest) = read_head(&mut s).await;
  assert!(head.starts_with("http/1.1 101"), "{head}");
  assert!(head.contains("upgrade: test") && head.contains("connection: upgrade"), "{head}");
  assert!(!head.contains("content-length") && !head.contains("transfer-encoding"), "{head}");

  s.write_all(b"ping").await.unwrap();
  let rest = read_exactly(&mut s, rest, b"echo:ping").await;
  s.write_all(b"pong").await.unwrap();
  let rest = read_exactly(&mut s, rest, b"echo:pong").await;
  assert!(rest.is_empty());

  s.shutdown().await.unwrap();
  read_eof(&mut s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn bytes_sent_with_the_upgrade_request_reach_the_handler_after_the_101() {
  let mut s = connect().await;
  let mut first = upgrade_request("/echo").into_bytes();
  first.extend_from_slice(b"early");
  s.write_all(&first).await.unwrap();
  let (head, rest) = read_head(&mut s).await;
  assert!(head.starts_with("http/1.1 101"), "{head}");
  read_exactly(&mut s, rest, b"echo:early").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_handler_ending_the_stream_closes_the_connection() {
  let mut s = connect().await;
  s.write_all(upgrade_request("/bye").as_bytes()).await.unwrap();
  let (head, rest) = read_head(&mut s).await;
  assert!(head.starts_with("http/1.1 101"), "{head}");
  let rest = read_exactly(&mut s, rest, b"bye").await;
  assert!(rest.is_empty());
  read_eof(&mut s).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upgrade_request_answered_otherwise_stays_http() {
  let mut s = connect().await;
  s.write_all(upgrade_request("/refuse").as_bytes()).await.unwrap();
  let (head, rest) = read_head(&mut s).await;
  assert!(head.starts_with("http/1.1 200"), "{head}");
  let rest = read_exactly(&mut s, rest, b"no").await;
  assert!(rest.is_empty());

  s.write_all(b"GET /refuse HTTP/1.1\r\nhost: a.test\r\n\r\n").await.unwrap();
  let (head, rest) = read_head(&mut s).await;
  assert!(head.starts_with("http/1.1 200"), "the connection serves the next request: {head}");
  read_exactly(&mut s, rest, b"no").await;
}
