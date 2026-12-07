use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use bytes::Bytes;
use fibre_http::{AsyncClient, Error, Pool, SyncClient};
use http::{Response, Version};

#[derive(Clone, Copy, PartialEq)]
enum H1Mode {
  KeepAlive,
  /// Closes every connection after one response without saying so.
  SilentClose,
}

struct H1Server {
  addr: SocketAddr,
  accepted: Arc<AtomicUsize>,
}

fn h1_server(mode: H1Mode) -> H1Server {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let addr = listener.local_addr().unwrap();
  let accepted = Arc::new(AtomicUsize::new(0));
  let count = accepted.clone();
  std::thread::spawn(move || {
    for stream in listener.incoming() {
      let Ok(stream) = stream else { return };
      count.fetch_add(1, Ordering::SeqCst);
      std::thread::spawn(move || serve_h1(stream, mode));
    }
  });
  H1Server { addr, accepted }
}

fn serve_h1(stream: TcpStream, mode: H1Mode) {
  let mut reader = BufReader::new(stream.try_clone().unwrap());
  let mut writer = stream;
  loop {
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
      return;
    }
    let path = line.split_whitespace().nth(1).unwrap_or("/").to_string();
    let mut length = 0usize;
    loop {
      let mut h = String::new();
      if reader.read_line(&mut h).unwrap_or(0) == 0 {
        return;
      }
      if h == "\r\n" {
        break;
      }
      let lower = h.to_ascii_lowercase();
      if let Some(v) = lower.strip_prefix("content-length:") {
        length = v.trim().parse().unwrap();
      }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).unwrap();
    let close = path == "/close";
    let response: Vec<u8> = match path.as_str() {
      "/echo" => [format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n", body.len()).into_bytes(), body].concat(),
      "/chunked" => b"HTTP/1.1 200 OK\r\ntransfer-encoding: chunked\r\n\r\n5\r\nhello\r\n6\r\n world\r\n0\r\n\r\n".to_vec(),
      "/close" => b"HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 3\r\n\r\nbye".to_vec(),
      "/redirect" => b"HTTP/1.1 302 Found\r\nlocation: /chunked\r\ncontent-length: 4\r\n\r\nmove".to_vec(),
      "/nested/redirect" => b"HTTP/1.1 301 Moved\r\nlocation: ../redirect\r\ncontent-length: 0\r\n\r\n".to_vec(),
      "/loop" => b"HTTP/1.1 302 Found\r\nlocation: /loop\r\ncontent-length: 0\r\n\r\n".to_vec(),
      "/see-other" => b"HTTP/1.1 303 See Other\r\nlocation: /method\r\ncontent-length: 0\r\n\r\n".to_vec(),
      "/temporary" => b"HTTP/1.1 307 Temporary Redirect\r\nlocation: /echo\r\ncontent-length: 0\r\n\r\n".to_vec(),
      "/permanent" => b"HTTP/1.1 308 Permanent Redirect\r\nlocation: /echo\r\ncontent-length: 0\r\n\r\n".to_vec(),
      "/method" => {
        let m = line.split_whitespace().next().unwrap_or("").to_string();
        format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n\r\n{m}", m.len()).into_bytes()
      }
      "/stall" => {
        std::thread::sleep(Duration::from_secs(5));
        return;
      }
      _ => b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello".to_vec(),
    };
    if writer.write_all(&response).is_err() {
      return;
    }
    if close || mode == H1Mode::SilentClose {
      return;
    }
  }
}

fn url(addr: SocketAddr, path: &str) -> String {
  format!("http://{addr}{path}")
}

#[test]
fn sync_get_h1() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = SyncClient::new();
  let r = client.get(url(s.addr, "/")).send().unwrap();
  assert_eq!(r.status(), 200);
  assert_eq!(r.version(), Version::HTTP_11);
  assert_eq!(r.text().unwrap(), "hello");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_get_h1() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = AsyncClient::new();
  let r = client.get(url(s.addr, "/chunked")).send().await.unwrap();
  assert_eq!(r.text().await.unwrap(), "hello world");
}

#[test]
fn keep_alive_reuses_one_connection() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = SyncClient::new();
  for _ in 0..20 {
    assert_eq!(client.get(url(s.addr, "/")).send().unwrap().text().unwrap(), "hello");
  }
  assert_eq!(s.accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn post_body_is_echoed() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = SyncClient::new();
  let body = vec![b'x'; 100_000];
  let r = client.post(url(s.addr, "/echo")).body(body.clone()).send().unwrap();
  assert_eq!(r.bytes().unwrap(), Bytes::from(body));
}

#[test]
fn connection_close_response_opens_a_new_connection() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = SyncClient::new();
  assert_eq!(client.get(url(s.addr, "/close")).send().unwrap().text().unwrap(), "bye");
  assert_eq!(client.get(url(s.addr, "/")).send().unwrap().text().unwrap(), "hello");
  assert_eq!(s.accepted.load(Ordering::SeqCst), 2);
}

#[test]
fn silently_closed_idle_connection_is_found_by_peek() {
  let s = h1_server(H1Mode::SilentClose);
  let pool = Pool::builder().peek_after(Duration::ZERO).build();
  let client = SyncClient::builder().pool(&pool).build_sync().unwrap();
  for _ in 0..3 {
    assert_eq!(client.get(url(s.addr, "/")).send().unwrap().text().unwrap(), "hello");
    std::thread::sleep(Duration::from_millis(20));
  }
  assert_eq!(s.accepted.load(Ordering::SeqCst), 3);
}

#[test]
fn silently_closed_idle_connection_is_retried_without_peek() {
  let s = h1_server(H1Mode::SilentClose);
  let pool = Pool::builder().peek_after(Duration::from_secs(3600)).build();
  let client = SyncClient::builder().pool(&pool).build_sync().unwrap();
  for _ in 0..3 {
    assert_eq!(client.get(url(s.addr, "/")).send().unwrap().text().unwrap(), "hello");
    std::thread::sleep(Duration::from_millis(20));
  }
}

#[test]
fn timeout_ends_a_stalled_request() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = SyncClient::new();
  let started = Instant::now();
  let r = client.get(url(s.addr, "/stall")).timeout(Duration::from_millis(300)).send();
  assert!(matches!(r, Err(Error::Timeout)), "{:?}", r.err());
  assert!(started.elapsed() < Duration::from_secs(2));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sync_and_async_clients_share_one_pool() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = AsyncClient::new();
  assert_eq!(client.get(url(s.addr, "/")).send().await.unwrap().text().await.unwrap(), "hello");
  let blocking = client.clone().to_sync();
  let target = url(s.addr, "/");
  let text = tokio::task::spawn_blocking(move || blocking.get(target).send().unwrap().text().unwrap()).await.unwrap();
  assert_eq!(text, "hello");
  assert_eq!(client.get(url(s.addr, "/")).send().await.unwrap().text().await.unwrap(), "hello");
  assert_eq!(s.accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn async_body_reads_on_a_blocking_thread() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = AsyncClient::new();
  let body = vec![b'y'; 50_000];
  let r = client.post(url(s.addr, "/echo")).body(body.clone()).send().await.unwrap();
  let r = r.to_sync();
  let got = tokio::task::spawn_blocking(move || {
    let mut out = Vec::new();
    r.into_body().read_to_end(&mut out).unwrap();
    out
  })
  .await
  .unwrap();
  assert_eq!(got, body);
}

mod h2c {
  use super::*;

  pub struct H2Server {
    pub addr: SocketAddr,
    pub accepted: Arc<AtomicUsize>,
  }

  pub fn server() -> H2Server {
    server_with(None)
  }

  pub fn server_with(max_streams: Option<u32>) -> H2Server {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let count = accepted.clone();
    std::thread::spawn(move || {
      let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
      rt.block_on(async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        loop {
          let (sock, _) = listener.accept().await.unwrap();
          count.fetch_add(1, Ordering::SeqCst);
          tokio::spawn(serve_limited(sock, max_streams));
        }
      });
    });
    H2Server { addr, accepted }
  }

  pub async fn serve<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(io: T) {
    serve_limited(io, None).await
  }

  pub async fn serve_limited<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static>(io: T, max_streams: Option<u32>) {
    let mut builder = h2::server::Builder::new();
    if let Some(n) = max_streams {
      builder.max_concurrent_streams(n);
    }
    let Ok(mut conn) = builder.handshake(io).await else { return };
    while let Some(Ok((req, mut respond))) = conn.accept().await {
      tokio::spawn(async move {
        let path = req.uri().path().to_string();
        let mut body = req.into_body();
        if path == "/early" {
          let resp = Response::builder().status(405).body(()).unwrap();
          let _ = respond.send_response(resp, true);
          tokio::time::sleep(Duration::from_secs(30)).await;
          drop(body);
          return;
        }
        let mut got = Vec::new();
        while let Some(Ok(chunk)) = body.data().await {
          let _ = body.flow_control().release_capacity(chunk.len());
          got.extend_from_slice(&chunk);
        }
        if path == "/slow" {
          tokio::time::sleep(Duration::from_millis(400)).await;
        }
        let reply: Bytes = match path.as_str() {
          "/echo" => Bytes::from(got),
          "/big" => Bytes::from(vec![7u8; 200_000]),
          _ => Bytes::from_static(b"hello"),
        };
        let mut send = respond.send_response(Response::new(()), false).unwrap();
        let _ = send.send_data(reply, true);
      });
    }
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn h2c_concurrent_async_requests_share_one_connection() {
  let s = h2c::server();
  let client = AsyncClient::builder().http2_prior_knowledge().build_async().unwrap();
  let mut tasks = Vec::new();
  for _ in 0..64 {
    let c = client.clone();
    let u = url(s.addr, "/");
    tasks.push(tokio::spawn(async move {
      let r = c.get(u).send().await.unwrap();
      assert_eq!(r.version(), Version::HTTP_2);
      r.text().await.unwrap()
    }));
  }
  for t in tasks {
    assert_eq!(t.await.unwrap(), "hello");
  }
  assert_eq!(s.accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn h2c_threads_and_tasks_share_one_connection() {
  let s = h2c::server();
  let pool = Pool::default();
  let sync = SyncClient::builder().pool(&pool).http2_prior_knowledge().build_sync().unwrap();
  let warm = sync.get(url(s.addr, "/")).send().unwrap().text().unwrap();
  assert_eq!(warm, "hello");
  let mut threads = Vec::new();
  for _ in 0..4 {
    let c = sync.clone();
    let u = url(s.addr, "/echo");
    threads.push(std::thread::spawn(move || {
      for i in 0..25 {
        let body = format!("thread {i}");
        assert_eq!(c.post(&u).body(body.clone()).send().unwrap().text().unwrap(), body);
      }
    }));
  }
  let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
  let asynch = sync.clone().to_async();
  rt.block_on(async {
    let mut tasks = Vec::new();
    for i in 0..50 {
      let c = asynch.clone();
      let u = url(s.addr, "/echo");
      tasks.push(tokio::spawn(async move {
        let body = format!("task {i}");
        assert_eq!(c.post(u).body(body.clone()).send().await.unwrap().text().await.unwrap(), body);
      }));
    }
    for t in tasks {
      t.await.unwrap();
    }
  });
  for t in threads {
    t.join().unwrap();
  }
  assert_eq!(s.accepted.load(Ordering::SeqCst), 1);
}

/// A server answers before reading the request body and never asks for the rest. The request ends with that answer and the connection keeps serving.
#[test]
fn h2c_a_response_before_the_whole_body_ends_the_upload() {
  let s = h2c::server();
  let pool = Pool::default();
  let client = SyncClient::builder().pool(&pool).http2_prior_knowledge().timeout(Duration::from_secs(10)).build_sync().unwrap();
  let (tx, rx) = std::sync::mpsc::channel();
  let c = client.clone();
  let u = url(s.addr, "/early");
  std::thread::spawn(move || {
    let r = c.post(u).body(vec![1u8; 1024 * 1024]).send().map(|r| r.status().as_u16());
    let _ = tx.send(r);
  });
  let r = rx.recv_timeout(Duration::from_secs(15)).expect("the request returned");
  assert_eq!(r, Ok(405));
  assert_eq!(client.get(url(s.addr, "/")).send().unwrap().text().unwrap(), "hello");
  assert_eq!(pool.connections_opened(), 1);
}

#[test]
fn h2c_large_body_flows() {
  let s = h2c::server();
  let client = SyncClient::builder().http2_prior_knowledge().build_sync().unwrap();
  let got = client.get(url(s.addr, "/big")).send().unwrap().bytes().unwrap();
  assert_eq!(got.len(), 200_000);
  let up = vec![3u8; 300_000];
  let echoed = client.post(url(s.addr, "/echo")).body(up.clone()).send().unwrap().bytes().unwrap();
  assert_eq!(echoed.len(), up.len());
}

mod tls {
  use super::*;
  use tokio_rustls::rustls;

  pub struct TlsServer {
    pub addr: SocketAddr,
    pub root: Vec<u8>,
  }

  pub fn server(alpn: &[&[u8]]) -> TlsServer {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let root = cert.cert.der().to_vec();
    let key = rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
      .with_safe_default_protocol_versions()
      .unwrap()
      .with_no_client_auth()
      .with_single_cert(vec![cert.cert.der().clone()], key)
      .unwrap();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    TlsServer { addr: listen(config), root }
  }

  pub struct MtlsServer {
    pub addr: SocketAddr,
    pub root: Vec<u8>,
    pub client_chain: Vec<u8>,
    pub client_key: Vec<u8>,
  }

  /// A server that refuses a connection without a client certificate signed by its own client CA.
  pub fn server_requiring_client_cert() -> MtlsServer {
    server_requiring_client_cert_for(rcgen::KeyPair::generate().unwrap())
  }

  /// As `server_requiring_client_cert`, with the client certificate issued for `client_key`.
  pub fn server_requiring_client_cert_for(client_key: rcgen::KeyPair) -> MtlsServer {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let root = cert.cert.der().to_vec();
    let key = rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
    let ca_key = rcgen::KeyPair::generate().unwrap();
    let mut ca_params = rcgen::CertificateParams::new(Vec::<String>::new()).unwrap();
    ca_params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
    let ca_cert = ca_params.self_signed(&ca_key).unwrap();
    let issuer = rcgen::Issuer::new(ca_params, &ca_key);
    let client_cert = rcgen::CertificateParams::new(vec!["client".to_string()]).unwrap().signed_by(&client_key, &issuer).unwrap();
    let mut client_roots = rustls::RootCertStore::empty();
    client_roots.add(ca_cert.der().clone()).unwrap();
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(Arc::new(client_roots), provider.clone()).build().unwrap();
    let mut config = rustls::ServerConfig::builder_with_provider(provider)
      .with_safe_default_protocol_versions()
      .unwrap()
      .with_client_cert_verifier(verifier)
      .with_single_cert(vec![cert.cert.der().clone()], key)
      .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    MtlsServer { addr: listen(config), root, client_chain: client_cert.pem().into_bytes(), client_key: client_key.serialize_pem().into_bytes() }
  }

  /// What a server saw of one handshake: the group it agreed and how many ClientHellos arrived. A second ClientHello follows a HelloRetryRequest.
  pub struct Handshake {
    pub group: Option<rustls::NamedGroup>,
    pub client_hellos: usize,
  }

  pub struct ReportingServer {
    pub addr: SocketAddr,
    pub root: Vec<u8>,
    pub handshakes: std::sync::mpsc::Receiver<Handshake>,
  }

  /// A server on rustls with aws-lc-rs, an X25519MLKEM768 independent of fibre_tls, preferring `groups` in that order and reporting every handshake.
  pub fn reporting_server(groups: &[rustls::NamedGroup]) -> ReportingServer {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let root = cert.cert.der().to_vec();
    let key = rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = groups.iter().map(|name| *rustls::crypto::aws_lc_rs::ALL_KX_GROUPS.iter().find(|group| group.name() == *name).unwrap()).collect();
    let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
      .with_protocol_versions(&[&rustls::version::TLS13])
      .unwrap()
      .with_no_client_auth()
      .with_single_cert(vec![cert.cert.der().clone()], key)
      .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
    let (report, handshakes) = std::sync::mpsc::channel();
    ReportingServer { addr: listen_reporting(config, Some(report)), root, handshakes }
  }

  /// A socket that keeps a copy of every byte read from it.
  struct Recording {
    socket: tokio::net::TcpStream,
    read: Vec<u8>,
  }

  impl tokio::io::AsyncRead for Recording {
    fn poll_read(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &mut tokio::io::ReadBuf<'_>) -> std::task::Poll<std::io::Result<()>> {
      let before = buf.filled().len();
      let this = &mut *self;
      let poll = std::pin::Pin::new(&mut this.socket).poll_read(cx, buf);
      this.read.extend_from_slice(&buf.filled()[before..]);
      poll
    }
  }

  impl tokio::io::AsyncWrite for Recording {
    fn poll_write(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>, buf: &[u8]) -> std::task::Poll<std::io::Result<usize>> {
      std::pin::Pin::new(&mut self.socket).poll_write(cx, buf)
    }

    fn poll_flush(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
      std::pin::Pin::new(&mut self.socket).poll_flush(cx)
    }

    fn poll_shutdown(mut self: std::pin::Pin<&mut Self>, cx: &mut std::task::Context<'_>) -> std::task::Poll<std::io::Result<()>> {
      std::pin::Pin::new(&mut self.socket).poll_shutdown(cx)
    }
  }

  /// Plaintext handshake records a client sent before its first encrypted record: one per ClientHello.
  fn client_hellos(bytes: &[u8]) -> usize {
    let mut hellos = 0;
    let mut at = 0;
    while at + 5 <= bytes.len() {
      match bytes[at] {
        22 => hellos += 1,
        23 => break,
        _ => {}
      }
      at += 5 + u16::from_be_bytes([bytes[at + 3], bytes[at + 4]]) as usize;
    }
    hellos
  }

  fn listen(config: rustls::ServerConfig) -> SocketAddr {
    listen_reporting(config, None)
  }

  fn listen_reporting(config: rustls::ServerConfig, report: Option<std::sync::mpsc::Sender<Handshake>>) -> SocketAddr {
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
      let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
      rt.block_on(async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        loop {
          let (sock, _) = listener.accept().await.unwrap();
          let acceptor = acceptor.clone();
          let report = report.clone();
          tokio::spawn(async move {
            let Ok(tls) = acceptor.accept(Recording { socket: sock, read: Vec::new() }).await else { return };
            if let Some(report) = report {
              let (io, conn) = tls.get_ref();
              let _ = report.send(Handshake { group: conn.negotiated_key_exchange_group().map(|group| group.name()), client_hellos: client_hellos(&io.read) });
            }
            if tls.get_ref().1.alpn_protocol() == Some(b"h2") {
              h2c::serve(tls).await;
            } else {
              serve_h1_async(tls).await;
            }
          });
        }
      });
    });
    addr
  }

  async fn serve_h1_async<T: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(io: T) {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt};
    let mut io = tokio::io::BufReader::new(io);
    loop {
      let mut line = String::new();
      if io.read_line(&mut line).await.unwrap_or(0) == 0 {
        return;
      }
      loop {
        let mut h = String::new();
        if io.read_line(&mut h).await.unwrap_or(0) == 0 || h == "\r\n" {
          break;
        }
      }
      if io.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello").await.is_err() {
        return;
      }
      let _ = io.flush().await;
    }
  }
}

#[test]
fn tls_negotiates_http2() {
  let s = tls::server(&[b"h2", b"http/1.1"]);
  let client = SyncClient::builder().add_root_certificate(s.root.clone()).build_sync().unwrap();
  let r = client.get(format!("https://localhost:{}/", s.addr.port())).send().unwrap();
  assert_eq!(r.version(), Version::HTTP_2);
  assert_eq!(r.text().unwrap(), "hello");
}

#[test]
fn tls_sends_a_body_larger_than_the_tls_send_buffer() {
  let s = tls::server(&[b"h2", b"http/1.1"]);
  let client = SyncClient::builder().add_root_certificate(s.root.clone()).build_sync().unwrap();
  let up: Vec<u8> = (0..300_000u32).map(|n| (n % 251) as u8).collect();
  let echoed = client.post(format!("https://localhost:{}/echo", s.addr.port())).body(up.clone()).send().unwrap().bytes().unwrap();
  assert_eq!(echoed.as_ref(), up.as_slice());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_sends_a_body_larger_than_the_tls_send_buffer_async() {
  let s = tls::server(&[b"h2", b"http/1.1"]);
  let client = AsyncClient::builder().add_root_certificate(s.root.clone()).build_async().unwrap();
  let up: Vec<u8> = (0..300_000u32).map(|n| (n % 251) as u8).collect();
  let echoed = client.post(format!("https://localhost:{}/echo", s.addr.port())).body(up.clone()).send().await.unwrap().bytes().await.unwrap();
  assert_eq!(echoed.as_ref(), up.as_slice());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_falls_back_to_http1() {
  let s = tls::server(&[b"http/1.1"]);
  let client = AsyncClient::builder().add_root_certificate(s.root.clone()).build_async().unwrap();
  for _ in 0..3 {
    let r = client.get(format!("https://localhost:{}/", s.addr.port())).send().await.unwrap();
    assert_eq!(r.version(), Version::HTTP_11);
    assert_eq!(r.text().await.unwrap(), "hello");
  }
}

/// The handshake a server on `groups` saw from a client with `post_quantum` set, after a request through it.
fn handshake_with(groups: &[rustls::NamedGroup], post_quantum: bool) -> tls::Handshake {
  let s = tls::reporting_server(groups);
  let client = SyncClient::builder().add_root_certificate(s.root.clone()).post_quantum(post_quantum).build_sync().unwrap();
  let r = client.get(format!("https://localhost:{}/", s.addr.port())).send().unwrap();
  assert_eq!(r.text().unwrap(), "hello");
  s.handshakes.recv_timeout(Duration::from_secs(5)).unwrap()
}

#[test]
fn tls_agrees_x25519mlkem768_with_a_server_that_offers_it() {
  use rustls::NamedGroup::{X25519, X25519MLKEM768};
  let h = handshake_with(&[X25519MLKEM768, X25519], true);
  assert_eq!((h.group, h.client_hellos), (Some(X25519MLKEM768), 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_agrees_x25519mlkem768_with_a_server_that_offers_it_async() {
  use rustls::NamedGroup::{X25519, X25519MLKEM768};
  let s = tls::reporting_server(&[X25519MLKEM768, X25519]);
  let client = AsyncClient::builder().add_root_certificate(s.root.clone()).build_async().unwrap();
  let r = client.get(format!("https://localhost:{}/", s.addr.port())).send().await.unwrap();
  assert_eq!(r.text().await.unwrap(), "hello");
  let h = s.handshakes.recv_timeout(Duration::from_secs(5)).unwrap();
  assert_eq!((h.group, h.client_hellos), (Some(X25519MLKEM768), 1));
}

#[test]
fn tls_agrees_x25519_with_a_server_without_the_hybrid_in_one_client_hello() {
  use rustls::NamedGroup::{X25519, secp256r1};
  let h = handshake_with(&[X25519, secp256r1], true);
  assert_eq!((h.group, h.client_hellos), (Some(X25519), 1));
}

#[test]
fn tls_agrees_x25519_with_a_server_that_has_p384_but_no_hybrid_in_one_client_hello() {
  use rustls::NamedGroup::{X25519, secp256r1, secp384r1};
  let h = handshake_with(&[secp384r1, secp256r1, X25519], true);
  assert_eq!((h.group, h.client_hellos), (Some(X25519), 1));
}

#[test]
fn tls_with_post_quantum_off_agrees_x25519_with_a_server_that_offers_the_hybrid() {
  use rustls::NamedGroup::{X25519, X25519MLKEM768, secp384r1};
  let h = handshake_with(&[X25519MLKEM768, secp384r1, X25519], false);
  assert_eq!((h.group, h.client_hellos), (Some(X25519), 1));
}

#[test]
fn the_reporting_server_counts_the_second_client_hello_after_a_hello_retry() {
  let h = handshake_with(&[rustls::NamedGroup::secp384r1], true);
  assert_eq!((h.group, h.client_hellos), (Some(rustls::NamedGroup::secp384r1), 2));
}

#[test]
fn tls_rejects_an_untrusted_certificate() {
  let s = tls::server(&[b"h2"]);
  let client = SyncClient::new();
  let r = client.get(format!("https://localhost:{}/", s.addr.port())).send();
  assert!(matches!(r, Err(Error::Tls(_))), "{:?}", r.err());
}

#[test]
fn query_pairs_are_form_encoded() {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let addr = listener.local_addr().unwrap();
  let seen = std::thread::spawn(move || {
    let (stream, _) = listener.accept().unwrap();
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    loop {
      let mut h = String::new();
      reader.read_line(&mut h).unwrap();
      if h == "\r\n" {
        break;
      }
    }
    let mut w = stream;
    w.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n").unwrap();
    line
  });
  let client = SyncClient::new();
  client.get(url(addr, "/p?a=1")).query(&[("q", "a b&c"), ("é", "x/y")]).send().unwrap();
  assert_eq!(seen.join().unwrap(), "GET /p?a=1&q=a+b%26c&%C3%A9=x%2Fy HTTP/1.1\r\n");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_async_leader_hands_the_connection_to_a_parked_request() {
  let s = h2c::server();
  let client = AsyncClient::builder().http2_prior_knowledge().build_async().unwrap();
  assert_eq!(client.get(url(s.addr, "/")).send().await.unwrap().text().await.unwrap(), "hello");
  for _ in 0..20 {
    let slow = client.clone();
    let slow_url = url(s.addr, "/slow");
    let leader = tokio::spawn(async move { slow.get(slow_url).send().await.map(|r| r.status()) });
    tokio::time::sleep(Duration::from_millis(20)).await;
    let fast = client.clone();
    let fast_url = url(s.addr, "/echo");
    let follower = tokio::spawn(async move { fast.post(fast_url).body("still here").send().await?.text().await });
    tokio::time::sleep(Duration::from_millis(20)).await;
    leader.abort();
    let text = tokio::time::timeout(Duration::from_secs(5), follower).await.expect("the follower finished").unwrap().unwrap();
    assert_eq!(text, "still here");
  }
  assert_eq!(s.accepted.load(Ordering::SeqCst), 1);
}

#[test]
fn a_timed_out_async_leader_leaves_a_blocking_follower_working() {
  let s = h2c::server();
  let pool = Pool::default();
  let sync = SyncClient::builder().pool(&pool).http2_prior_knowledge().build_sync().unwrap();
  assert_eq!(sync.get(url(s.addr, "/")).send().unwrap().text().unwrap(), "hello");
  let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
  let asynch = sync.clone().to_async();
  for _ in 0..10 {
    let slow_url = url(s.addr, "/slow");
    let a = asynch.clone();
    let leader = rt.spawn(async move { tokio::time::timeout(Duration::from_millis(60), a.get(slow_url).send()).await.is_err() });
    std::thread::sleep(Duration::from_millis(20));
    let text = sync.post(url(s.addr, "/echo")).body("blocking").timeout(Duration::from_secs(5)).send().unwrap().text().unwrap();
    assert_eq!(text, "blocking");
    assert!(rt.block_on(leader).unwrap(), "the async request timed out");
  }
  assert_eq!(s.accepted.load(Ordering::SeqCst), 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_http1_request_does_not_poison_the_pool() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = AsyncClient::new();
  for _ in 0..5 {
    let c = client.clone();
    let u = url(s.addr, "/stall");
    let stalled = tokio::spawn(async move { c.get(u).send().await.map(|r| r.status()) });
    tokio::time::sleep(Duration::from_millis(30)).await;
    stalled.abort();
    let r = tokio::time::timeout(Duration::from_secs(5), client.get(url(s.addr, "/")).send()).await.expect("not stuck behind the dropped request").unwrap();
    assert_eq!(r.text().await.unwrap(), "hello");
  }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_wait_for_room_on_a_one_stream_http2_connection() {
  let s = h2c::server_with(Some(1));
  let pool = Pool::builder().max_per_host(1).build();
  let client = AsyncClient::builder().pool(&pool).http2_prior_knowledge().build_async().unwrap();
  assert_eq!(client.get(url(s.addr, "/")).send().await.unwrap().text().await.unwrap(), "hello");
  let started = Instant::now();
  let mut tasks = Vec::new();
  for i in 0..8 {
    let c = client.clone();
    let u = url(s.addr, "/echo");
    tasks.push(tokio::spawn(async move { c.post(u).body(format!("n{i}")).send().await.unwrap().text().await.unwrap() }));
  }
  for (i, t) in tasks.into_iter().enumerate() {
    assert_eq!(t.await.unwrap(), format!("n{i}"));
  }
  // Eight waits on the 100 ms fallback would take 800 ms; a notify wakes each at once.
  assert!(started.elapsed() < Duration::from_millis(400), "{:?}", started.elapsed());
  assert_eq!(s.accepted.load(Ordering::SeqCst), 1);
  assert_eq!(pool.connections_opened(), 1);
}

#[test]
fn redirects_are_followed() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = SyncClient::new();
  let r = client.get(url(s.addr, "/redirect")).send().unwrap();
  assert_eq!(r.status(), 200);
  assert_eq!(r.text().unwrap(), "hello world");
  let r = client.get(url(s.addr, "/nested/redirect")).send().unwrap();
  assert_eq!(r.text().unwrap(), "hello world");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn see_other_turns_a_post_into_a_get() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = AsyncClient::new();
  let r = client.post(url(s.addr, "/see-other")).body("data").send().await.unwrap();
  assert_eq!(r.text().await.unwrap(), "GET");
}

#[test]
fn temporary_and_permanent_redirects_keep_the_method_and_body() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = SyncClient::new();
  for path in ["/temporary", "/permanent"] {
    let r = client.post(url(s.addr, path)).body("kept").send().unwrap();
    assert_eq!(r.text().unwrap(), "kept", "{path}");
  }
}

#[test]
fn a_redirect_loop_stops_at_the_limit() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = SyncClient::builder().redirects(3).build_sync().unwrap();
  let r = client.get(url(s.addr, "/loop")).send();
  assert!(matches!(r, Err(Error::TooManyRedirects)), "{:?}", r.err());
}

#[test]
fn redirects_off_returns_the_redirect() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = SyncClient::builder().redirects(0).build_sync().unwrap();
  let r = client.get(url(s.addr, "/redirect")).send().unwrap();
  assert_eq!(r.status(), 302);
  assert_eq!(r.headers()["location"], "/chunked");
  assert_eq!(r.text().unwrap(), "move");
}

#[cfg(feature = "native-tls")]
#[test]
fn native_tls_negotiates_http2() {
  let s = tls::server(&[b"h2", b"http/1.1"]);
  let client = SyncClient::builder().use_native_tls().add_root_certificate(s.root.clone()).build_sync().unwrap();
  for _ in 0..3 {
    let r = client.get(format!("https://localhost:{}/", s.addr.port())).send().unwrap();
    assert_eq!(r.version(), Version::HTTP_2);
    assert_eq!(r.text().unwrap(), "hello");
  }
}

#[cfg(feature = "native-tls")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn native_tls_falls_back_to_http1() {
  let s = tls::server(&[b"http/1.1"]);
  let client = AsyncClient::builder().use_native_tls().add_root_certificate(s.root.clone()).build_async().unwrap();
  for _ in 0..3 {
    let r = client.get(format!("https://localhost:{}/", s.addr.port())).send().await.unwrap();
    assert_eq!(r.version(), Version::HTTP_11);
    assert_eq!(r.text().await.unwrap(), "hello");
  }
}

#[cfg(feature = "native-tls")]
#[test]
fn native_tls_rejects_an_untrusted_certificate() {
  let s = tls::server(&[b"h2"]);
  let client = SyncClient::builder().use_native_tls().build_sync().unwrap();
  let r = client.get(format!("https://localhost:{}/", s.addr.port())).send();
  assert!(matches!(r, Err(Error::Tls(_))), "{:?}", r.err());
}

#[cfg(feature = "hickory")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn hickory_resolves_localhost() {
  let s = h1_server(H1Mode::KeepAlive);
  let client = AsyncClient::new();
  let r = client.get(format!("http://localhost:{}/", s.addr.port())).send().await.unwrap();
  assert_eq!(r.text().await.unwrap(), "hello");
}

#[test]
fn tls_presents_the_client_identity_a_server_requires() {
  let s = tls::server_requiring_client_cert();
  let client = SyncClient::builder().add_root_certificate(s.root.clone()).identity(s.client_chain.clone(), s.client_key.clone()).build_sync().unwrap();
  let r = client.get(format!("https://localhost:{}/", s.addr.port())).send().unwrap();
  assert_eq!(r.text().unwrap(), "hello");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn tls_presents_the_client_identity_a_server_requires_async() {
  let s = tls::server_requiring_client_cert();
  let client = AsyncClient::builder().add_root_certificate(s.root.clone()).identity(s.client_chain.clone(), s.client_key.clone()).build_async().unwrap();
  let r = client.get(format!("https://localhost:{}/", s.addr.port())).send().await.unwrap();
  assert_eq!(r.text().await.unwrap(), "hello");
}

#[test]
fn tls_without_an_identity_is_refused_by_a_server_that_requires_one() {
  let s = tls::server_requiring_client_cert();
  let client = SyncClient::builder().add_root_certificate(s.root.clone()).build_sync().unwrap();
  let r = client.get(format!("https://localhost:{}/", s.addr.port())).timeout(Duration::from_secs(5)).send();
  assert!(r.is_err(), "{:?}", r.map(|r| r.status()));
}

#[test]
fn an_identity_that_is_not_pem_fails_the_build() {
  let r = SyncClient::builder().identity(b"not a pem chain".to_vec(), b"not a pem key".to_vec()).build_sync();
  assert!(matches!(r, Err(Error::Tls(_))), "{:?}", r.err());
}

/// macOS's Security.framework imports only RSA keys through `native_tls::Identity::from_pkcs8`; ECDSA and Ed25519 keys fail with "Unknown format in import".
#[cfg(feature = "native-tls")]
#[test]
fn native_tls_presents_an_rsa_client_identity_a_server_requires() {
  let key = rcgen::KeyPair::from_pem(include_str!("fixtures/client-rsa-key.pem")).unwrap();
  let s = tls::server_requiring_client_cert_for(key);
  let client = SyncClient::builder().use_native_tls().add_root_certificate(s.root.clone()).identity(s.client_chain.clone(), s.client_key.clone()).build_sync().unwrap();
  let r = client.get(format!("https://localhost:{}/", s.addr.port())).send().unwrap();
  assert_eq!(r.text().unwrap(), "hello");
}
