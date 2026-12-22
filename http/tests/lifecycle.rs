//! Connections before, between and after requests: opening, sitting idle and closing.
#![cfg(all(feature = "http1", feature = "http2", feature = "rustls"))]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

use bytes::Bytes;
use fibre_http::{ClientBuilder, Error, Pool, SyncClient};
use tokio_rustls::rustls;

const MS: fn(u64) -> Duration = Duration::from_millis;

struct Server {
  addr: SocketAddr,
  accepted: Arc<AtomicUsize>,
  open: Arc<AtomicUsize>,
}

impl Server {
  fn accepted(&self) -> usize {
    self.accepted.load(SeqCst)
  }

  fn open(&self) -> usize {
    self.open.load(SeqCst)
  }
}

fn runtime() -> tokio::runtime::Runtime {
  tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

/// Runs `serve` for each connection and counts them. `serve` gets the connection's number, from 0.
fn serve<F, Fut>(listener: TcpListener, serve: F) -> Server
where
  F: Fn(usize, tokio::net::TcpStream) -> Fut + Send + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  let addr = listener.local_addr().unwrap();
  let (accepted, open) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
  let server = Server { addr, accepted: accepted.clone(), open: open.clone() };
  listener.set_nonblocking(true).unwrap();
  std::thread::spawn(move || {
    runtime().block_on(async move {
      let listener = tokio::net::TcpListener::from_std(listener).unwrap();
      while let Ok((socket, _)) = listener.accept().await {
        let _ = socket.set_nodelay(true);
        let n = accepted.fetch_add(1, SeqCst);
        open.fetch_add(1, SeqCst);
        let (served, open) = (serve(n, socket), open.clone());
        tokio::spawn(async move {
          served.await;
          open.fetch_sub(1, SeqCst);
        });
      }
    });
  });
  server
}

fn local() -> TcpListener {
  TcpListener::bind("127.0.0.1:0").unwrap()
}

/// Reads until the client goes away and answers nothing.
async fn silent(mut socket: tokio::net::TcpStream) {
  use tokio::io::AsyncReadExt;
  let mut buf = [0u8; 1024];
  while socket.read(&mut buf).await.unwrap_or(0) > 0 {}
}

/// What an HTTP/2 server does after an answer when the connection has been quiet for a while.
#[derive(Clone, Copy)]
enum Quiet {
  Stay,
  Close(Duration),
  GoAway(Duration),
}

async fn h2<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(socket: S, quiet: Quiet) {
  let Ok(mut connection) = h2::server::handshake(socket).await else { return };
  let limit = match quiet {
    Quiet::Stay => Duration::from_secs(60),
    Quiet::Close(d) | Quiet::GoAway(d) => d,
  };
  loop {
    match tokio::time::timeout(limit, connection.accept()).await {
      Ok(Some(Ok((request, mut respond)))) => {
        tokio::spawn(async move {
          let mut body = request.into_body();
          while let Some(Ok(chunk)) = body.data().await {
            let _ = body.flow_control().release_capacity(chunk.len());
          }
          if let Ok(mut send) = respond.send_response(http::Response::new(()), false) {
            let _ = send.send_data(Bytes::from_static(b"hello"), true);
          }
        });
      }
      Ok(_) => return,
      Err(_) => {
        if let Quiet::GoAway(_) = quiet {
          connection.graceful_shutdown();
          let _ = tokio::time::timeout(MS(50), connection.accept()).await;
        }
        return;
      }
    }
  }
}

fn h2c(quiet: Quiet) -> Server {
  serve(local(), move |_, socket| h2(socket, quiet))
}

/// HTTP/1.1. Ends a connection quiet for `idle`.
fn h1(idle: Duration) -> Server {
  serve(local(), move |_, socket| async move {
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt};
    let mut socket = tokio::io::BufReader::new(socket);
    loop {
      let mut length = 0;
      loop {
        let mut line = String::new();
        match tokio::time::timeout(idle, socket.read_line(&mut line)).await {
          Ok(Ok(n)) if n > 0 => {}
          _ => return,
        }
        if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
          length = value.trim().parse().unwrap();
        }
        if line == "\r\n" {
          break;
        }
      }
      let mut body = vec![0u8; length];
      if socket.read_exact(&mut body).await.is_err() {
        return;
      }
      tokio::time::sleep(MS(30)).await;
      if socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello").await.is_err() {
        return;
      }
    }
  })
}

/// HTTP/2 over TLS as `localhost`. The first `hang` connections never answer the handshake. The rest wait `delay` before it.
fn tls(listener: TcpListener, hang: usize, delay: Duration) -> (Server, Vec<u8>) {
  let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
  let root = cert.cert.der().to_vec();
  let key = rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
  let mut config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![cert.cert.der().clone()], key)
    .unwrap();
  config.alpn_protocols = vec![b"h2".to_vec()];
  let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
  let server = serve(listener, move |n, socket| {
    let acceptor = acceptor.clone();
    async move {
      if n < hang {
        return silent(socket).await;
      }
      tokio::time::sleep(delay).await;
      if let Ok(socket) = acceptor.accept(socket).await {
        h2(socket, Quiet::Stay).await;
      }
    }
  });
  (server, root)
}

fn builder(pool: &Pool) -> ClientBuilder {
  SyncClient::builder().no_proxy().pool(pool).timeout(Duration::from_secs(5))
}

#[derive(Clone, Copy, Debug)]
enum Mode {
  Blocking,
  Async,
}

const MODES: [Mode; 2] = [Mode::Blocking, Mode::Async];

type Outcome = (Result<String, Error>, Duration);

fn request(client: &SyncClient, method: &http::Method, url: &str) -> fibre_http::RequestBuilder<fibre_http::Blocking> {
  let request = client.request(method.clone(), url);
  if method == http::Method::POST { request.body("x") } else { request }
}

/// Sends one request per entry of `timeouts` at once, the first 20 ms ahead of the others.
fn send_all(client: &SyncClient, mode: Mode, method: http::Method, url: &str, timeouts: &[Option<Duration>]) -> Vec<Outcome> {
  let after = |i: usize| if i == 0 { Duration::ZERO } else { MS(20) };
  match mode {
    Mode::Blocking => {
      let callers: Vec<_> = timeouts
        .iter()
        .enumerate()
        .map(|(i, timeout)| {
          let (client, method, url, timeout) = (client.clone(), method.clone(), url.to_string(), *timeout);
          std::thread::spawn(move || {
            std::thread::sleep(after(i));
            let started = Instant::now();
            let mut request = request(&client, &method, &url);
            if let Some(timeout) = timeout {
              request = request.timeout(timeout);
            }
            (request.send().and_then(|r| r.text()), started.elapsed())
          })
        })
        .collect();
      callers.into_iter().map(|c| c.join().unwrap()).collect()
    }
    Mode::Async => runtime().block_on(async {
      let callers: Vec<_> = timeouts
        .iter()
        .enumerate()
        .map(|(i, timeout)| {
          let (client, method, url, timeout) = (client.clone().to_async(), method.clone(), url.to_string(), *timeout);
          tokio::spawn(async move {
            tokio::time::sleep(after(i)).await;
            let started = Instant::now();
            let mut request = client.request(method.clone(), &url);
            if method == http::Method::POST {
              request = request.body("x");
            }
            if let Some(timeout) = timeout {
              request = request.timeout(timeout);
            }
            let result = match request.send().await {
              Ok(r) => r.text().await,
              Err(e) => Err(e),
            };
            (result, started.elapsed())
          })
        })
        .collect();
      let mut outcomes = Vec::new();
      for caller in callers {
        outcomes.push(caller.await.unwrap());
      }
      outcomes
    }),
  }
}

fn one(client: &SyncClient, mode: Mode, method: http::Method, url: &str) -> Result<String, Error> {
  send_all(client, mode, method, url, &[None]).remove(0).0
}

fn all_answered(outcomes: &[Outcome], within: Duration) -> bool {
  outcomes.iter().all(|(r, took)| r.as_deref() == Ok("hello") && *took < within)
}

fn wait_until(limit: Duration, what: impl Fn() -> bool) -> bool {
  let started = Instant::now();
  while started.elapsed() < limit {
    if what() {
      return true;
    }
    std::thread::sleep(MS(5));
  }
  what()
}

#[test]
fn an_idle_http2_connection_past_its_timeout_is_not_reused() {
  for mode in MODES {
    let s = h2c(Quiet::Stay);
    let pool = Pool::builder().idle_timeout(MS(100)).build();
    let client = builder(&pool).http2_prior_knowledge().build_sync().unwrap();
    let url = format!("http://{}/", s.addr);
    assert_eq!(one(&client, mode, http::Method::GET, &url).as_deref(), Ok("hello"));
    assert_eq!(one(&client, mode, http::Method::GET, &url).as_deref(), Ok("hello"));
    assert_eq!(s.accepted(), 1, "{mode:?}");
    std::thread::sleep(MS(400));
    assert_eq!(one(&client, mode, http::Method::GET, &url).as_deref(), Ok("hello"));
    assert_eq!(s.accepted(), 2, "{mode:?}");
  }
}

#[test]
fn idle_connections_close_at_their_timeout_with_no_further_request() {
  for mode in MODES {
    let pool = Pool::builder().idle_timeout(MS(200)).build();
    let h1_client = builder(&pool).build_sync().unwrap();
    let h2_client = builder(&pool).http2_prior_knowledge().build_sync().unwrap();
    let servers: Vec<_> = (0..10).map(|i| if i % 2 == 0 { h1(Duration::from_secs(60)) } else { h2c(Quiet::Stay) }).collect();
    let ask = || {
      for (i, s) in servers.iter().enumerate() {
        let client = if i % 2 == 0 { &h1_client } else { &h2_client };
        assert_eq!(one(client, mode, http::Method::GET, &format!("http://{}/", s.addr)).as_deref(), Ok("hello"));
      }
    };
    let open = || servers.iter().map(Server::open).sum::<usize>();
    // The second round finds a pool that has been emptied once.
    for round in 0..2 {
      ask();
      assert!(wait_until(Duration::from_secs(2), || open() == 0), "{mode:?} round {round}: {} open", open());
    }
  }
}

#[test]
fn a_connection_in_use_outlives_the_idle_timeout() {
  let s = serve(local(), |_, socket| async move {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut socket = socket;
    let mut buf = [0u8; 1024];
    let _ = socket.read(&mut buf).await;
    tokio::time::sleep(MS(500)).await;
    let _ = socket.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 5\r\n\r\nhello").await;
    silent(socket).await;
  });
  for mode in MODES {
    let client = builder(&Pool::builder().idle_timeout(MS(50)).build()).build_sync().unwrap();
    assert_eq!(one(&client, mode, http::Method::GET, &format!("http://{}/", s.addr)).as_deref(), Ok("hello"), "{mode:?}");
  }
}

#[test]
fn a_get_is_answered_after_the_server_closed_every_idle_connection() {
  for mode in MODES {
    let s = h1(MS(150));
    let client = builder(&Pool::default()).build_sync().unwrap();
    let url = format!("http://{}/", s.addr);
    assert!(all_answered(&send_all(&client, mode, http::Method::GET, &url, &[None; 6]), MS(2000)), "{mode:?}");
    assert!(wait_until(Duration::from_secs(2), || s.open() == 0));
    assert_eq!(one(&client, mode, http::Method::GET, &url).as_deref(), Ok("hello"), "{mode:?}");
  }
}

#[test]
fn a_get_is_answered_after_every_idle_connection_closed_unchecked() {
  for mode in MODES {
    let s = h1(MS(150));
    let pool = Pool::builder().peek_after(Duration::from_secs(3600)).max_per_host(6).build();
    let client = builder(&pool).build_sync().unwrap();
    let url = format!("http://{}/", s.addr);
    assert!(all_answered(&send_all(&client, mode, http::Method::GET, &url, &[None; 6]), MS(2000)), "{mode:?}");
    assert!(wait_until(Duration::from_secs(2), || s.open() == 0));
    assert_eq!(one(&client, mode, http::Method::GET, &url).as_deref(), Ok("hello"), "{mode:?}");
  }
}

fn a_post_after_the_server_closed(server: fn() -> Server, prior_knowledge: bool) {
  for mode in MODES {
    let s = server();
    let mut builder = builder(&Pool::default());
    if prior_knowledge {
      builder = builder.http2_prior_knowledge();
    }
    let client = builder.build_sync().unwrap();
    let url = format!("http://{}/", s.addr);
    for round in 0..4 {
      assert_eq!(one(&client, mode, http::Method::POST, &url).as_deref(), Ok("hello"), "{mode:?} round {round}");
      assert!(wait_until(Duration::from_secs(2), || s.open() == 0));
    }
  }
}

#[test]
fn a_post_is_answered_after_the_server_closed_an_idle_http1_connection() {
  a_post_after_the_server_closed(|| h1(MS(150)), false);
}

#[test]
fn a_post_is_answered_after_the_server_closed_an_idle_http2_connection() {
  a_post_after_the_server_closed(|| h2c(Quiet::Close(MS(150))), true);
}

#[test]
fn a_post_is_answered_after_an_idle_http2_connection_got_a_goaway() {
  a_post_after_the_server_closed(|| h2c(Quiet::GoAway(MS(150))), true);
}

#[test]
fn callers_waiting_on_one_connection_attempt_share_its_failure() {
  for mode in MODES {
    let (s, root) = tls(local(), usize::MAX, Duration::ZERO);
    let client = builder(&Pool::default()).add_root_certificate(root).connect_timeout(MS(400)).build_sync().unwrap();
    let outcomes = send_all(&client, mode, http::Method::GET, &format!("https://localhost:{}/", s.addr.port()), &[None; 6]);
    assert!(outcomes.iter().all(|(r, took)| matches!(r, Err(Error::Timeout)) && *took < MS(700)), "{mode:?}: {outcomes:?}");
  }
}

#[test]
fn a_caller_that_gives_up_leaves_its_connection_attempt_to_the_others() {
  for mode in MODES {
    let (s, root) = tls(local(), 0, MS(150));
    let client = builder(&Pool::default()).add_root_certificate(root).build_sync().unwrap();
    let mut timeouts = [None; 6];
    timeouts[0] = Some(MS(60));
    let outcomes = send_all(&client, mode, http::Method::GET, &format!("https://localhost:{}/", s.addr.port()), &timeouts);
    assert!(matches!(outcomes[0].0, Err(Error::Timeout)), "{mode:?}: {outcomes:?}");
    assert!(all_answered(&outcomes[1..], MS(1000)), "{mode:?}: {outcomes:?}");
    assert_eq!(s.accepted(), 1, "{mode:?}");
  }
}

#[test]
fn a_request_long_after_an_abandoned_attempt_starts_its_own() {
  for mode in MODES {
    let (s, root) = tls(local(), 1, Duration::ZERO);
    let client = builder(&Pool::default()).add_root_certificate(root).connect_timeout(MS(200)).build_sync().unwrap();
    let url = format!("https://localhost:{}/", s.addr.port());
    let first = send_all(&client, mode, http::Method::GET, &url, &[Some(MS(50))]);
    assert!(matches!(first[0].0, Err(Error::Timeout)), "{mode:?}: {first:?}");
    std::thread::sleep(MS(400));
    assert_eq!(one(&client, mode, http::Method::GET, &url).as_deref(), Ok("hello"), "{mode:?}");
  }
}

#[test]
fn a_connection_that_hangs_while_opening_gets_a_second_beside_it() {
  for mode in MODES {
    let (s, root) = tls(local(), 1, Duration::ZERO);
    let client = builder(&Pool::default()).add_root_certificate(root).build_sync().unwrap();
    let outcomes = send_all(&client, mode, http::Method::GET, &format!("https://localhost:{}/", s.addr.port()), &[None; 6]);
    assert!(all_answered(&outcomes, MS(1000)), "{mode:?}: {outcomes:?}");
    assert_eq!(s.accepted(), 2, "{mode:?}");
  }
}

#[test]
fn a_refused_connection_is_not_tried_again_at_the_same_address() {
  let listener = local();
  let addr = listener.local_addr().unwrap();
  drop(listener);
  for mode in MODES {
    let client = builder(&Pool::default()).build_sync().unwrap();
    let outcomes = send_all(&client, mode, http::Method::GET, &format!("http://{addr}/"), &[None]);
    assert!(matches!(outcomes[0].0, Err(Error::Io(_))) && outcomes[0].1 < MS(200), "{mode:?}: {outcomes:?}");
  }
}

#[test]
fn a_first_address_that_never_answers_does_not_hold_up_the_next() {
  let v4 = local();
  let port = v4.local_addr().unwrap().port();
  let v6 = match TcpListener::bind(("::1", port)) {
    Ok(v6) => v6,
    Err(e) => {
      eprintln!("SKIPPED: no second address on this machine: {e}");
      return;
    }
  };
  let first = std::net::ToSocketAddrs::to_socket_addrs(&("localhost", port)).unwrap().next().unwrap();
  let (dead, live) = if first.is_ipv6() { (v6, v4) } else { (v4, v6) };
  let dead = serve(dead, |_, socket| silent(socket));
  let (live, root) = tls(live, 0, Duration::ZERO);
  for mode in MODES {
    let client = builder(&Pool::default()).add_root_certificate(root.clone()).build_sync().unwrap();
    let outcomes = send_all(&client, mode, http::Method::GET, &format!("https://localhost:{port}/"), &[None; 6]);
    assert!(all_answered(&outcomes, MS(1000)), "{mode:?}: {outcomes:?}");
  }
  assert!(dead.accepted() >= 1);
  assert_eq!(live.accepted(), 2);
}

/// A tunnel is part of the opening, so callers share it like a direct connection.
#[test]
fn callers_waiting_on_one_tunnel_share_its_failure() {
  for mode in MODES {
    let proxy = local();
    let addr = proxy.local_addr().unwrap();
    std::thread::spawn(move || {
      for socket in proxy.incoming() {
        std::thread::spawn(move || {
          let mut socket = socket.unwrap();
          let mut reader = BufReader::new(socket.try_clone().unwrap());
          let mut line = String::new();
          while reader.read_line(&mut line).unwrap_or(0) > 2 {
            line.clear();
          }
          std::thread::sleep(MS(100));
          let _ = socket.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n");
          let _ = reader.read(&mut [0u8; 1]);
        });
      }
    });
    let proxy = fibre_http::Proxy::parse(&format!("http://{addr}")).unwrap();
    let client = SyncClient::builder().proxy(proxy).timeout(Duration::from_secs(5)).build_sync().unwrap();
    let outcomes = send_all(&client, mode, http::Method::GET, "https://origin.test/", &[None; 6]);
    assert!(outcomes.iter().all(|(r, took)| matches!(r, Err(Error::ProxyAuth)) && *took < MS(200)), "{mode:?}: {outcomes:?}");
  }
}
