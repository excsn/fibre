//! Connections the caller accepted and handed over with `serve_connection` and certificates chosen per connection by a `CertResolver`.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Cert, Proto, State, cert};
use fibre_http::AsyncClient;
use fibre_http_server::{CertResolver, Handler, Identity, Request, Response, Server, TlsConfig};
use http::StatusCode;

const LIMIT: Duration = Duration::from_secs(30);
const ANNOUNCED_PEER: &str = "203.0.113.9:4444";
const ANNOUNCED_LOCAL: &str = "198.51.100.7:443";

macro_rules! per_protocol {
  ($mod_name:ident, $proto:ident; $($name:ident),* $(,)?) => {
    mod $mod_name {
      $(#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
      async fn $name() {
        tokio::time::timeout(super::LIMIT, super::$name(super::Proto::$proto)).await.expect("finishes in time");
      })*
    }
  };
}

macro_rules! handed_over {
  ($mod_name:ident, $proto:ident) => {
    per_protocol!($mod_name, $proto; a_handed_over_connection_is_served_with_the_addresses_given, graceful_shutdown_waits_for_a_handed_over_request);
  };
}

macro_rules! resolved {
  ($mod_name:ident, $proto:ident) => {
    per_protocol!($mod_name, $proto;
      a_resolver_picks_the_certificate_per_connection_and_can_change,
      the_certificate_names_are_those_presented_in_the_handshake,
      a_resolver_with_no_certificate_fails_only_that_handshake,
    );
  };
}

handed_over!(handed_over_h1, H1);
handed_over!(handed_over_h1_tls, H1Tls);
handed_over!(handed_over_h2, H2);
resolved!(resolver_h1_tls, H1Tls);
resolved!(resolver_h2, H2);
#[cfg(feature = "http3")]
resolved!(resolver_h3, H3);

/// `/info` answers `peer|local|sni|certificate names|version`. `/hold` waits for `release`.
async fn route(st: Arc<State>, req: Request) -> Response {
  match req.uri().path() {
    "/info" => {
      let c = req.conn();
      Response::ok(format!("{}|{}|{}|{}|{:?}", c.peer(), c.local(), c.server_name().unwrap_or("-"), c.cert_names().join(","), c.version()))
    }
    "/hold" => {
      let released = st.release.notified();
      st.held.fetch_add(1, Ordering::SeqCst);
      st.arrived.notify_waiters();
      released.await;
      Response::ok("held")
    }
    _ => Response::new(StatusCode::NOT_FOUND),
  }
}

fn handler(st: Arc<State>) -> impl Handler {
  move |req| {
    let st = st.clone();
    async move { route(st, req).await }
  }
}

fn client(proto: Proto, roots: &[&Cert]) -> AsyncClient {
  let mut b = AsyncClient::builder().no_proxy().timeout(Duration::from_secs(10));
  for root in roots {
    b = b.add_root_certificate(root.der.clone());
  }
  if proto == Proto::H3 {
    b = b.http3_prior_knowledge();
  }
  b.build_async().unwrap()
}

fn builder(proto: Proto, tls: Option<TlsConfig>) -> fibre_http_server::ServerBuilder {
  let mut b = Server::builder();
  if let Some(tls) = tls {
    b = b.tls(tls);
  }
  if proto == Proto::H1Tls {
    b = b.http2(false);
  }
  b
}

/// Accepts on a listener of the test's own and hands each connection over with the announced addresses.
async fn hand_over<H: Handler>(server: &Server<H>) -> u16 {
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let port = listener.local_addr().unwrap().port();
  let server = server.clone();
  tokio::spawn(async move {
    while let Ok((sock, _)) = listener.accept().await {
      let server = server.clone();
      tokio::spawn(async move {
        server.serve_connection(sock, ANNOUNCED_PEER.parse().unwrap(), ANNOUNCED_LOCAL.parse().unwrap()).await;
      });
    }
  });
  port
}

fn base(proto: Proto, port: u16) -> String {
  match proto {
    Proto::H1 => format!("http://127.0.0.1:{port}"),
    _ => format!("https://localhost:{port}"),
  }
}

async fn a_handed_over_connection_is_served_with_the_addresses_given(proto: Proto) {
  let cert = cert(&["localhost"]);
  let tls = proto.tls().then(|| TlsConfig::new(cert.identity.clone()));
  let server = builder(proto, tls).build(handler(Arc::new(State::default()))).unwrap();
  let port = hand_over(&server).await;
  let c = client(proto, &[&cert]);

  for _ in 0..2 {
    let r = c.get(format!("{}/info", base(proto, port))).send().await.unwrap();
    assert_eq!(r.version(), proto.version());
    let expected = match proto {
      Proto::H1 => format!("{ANNOUNCED_PEER}|{ANNOUNCED_LOCAL}|-||HTTP/1.1"),
      _ => format!("{ANNOUNCED_PEER}|{ANNOUNCED_LOCAL}|localhost|localhost|{:?}", proto.version()),
    };
    assert_eq!(r.text().await.unwrap(), expected);
  }
}

async fn graceful_shutdown_waits_for_a_handed_over_request(proto: Proto) {
  let cert = cert(&["localhost"]);
  let tls = proto.tls().then(|| TlsConfig::new(cert.identity.clone()));
  let state = Arc::new(State::default());
  let server = builder(proto, tls).build(handler(state.clone())).unwrap();
  let port = hand_over(&server).await;
  let c = client(proto, &[&cert]);

  let url = format!("{}/hold", base(proto, port));
  let in_flight = tokio::spawn(async move {
    let r = c.get(url).send().await?;
    let status = r.status();
    Ok::<_, fibre_http::Error>((status, r.text().await?))
  });
  common::held(&state, 1).await;
  server.shutdown();
  assert!(
    tokio::time::timeout(Duration::from_millis(200), server.closed()).await.is_err(),
    "closed waits for the handed-over connection, {} running",
    server.running()
  );
  state.release.notify_waiters();
  let (status, text) = in_flight.await.unwrap().unwrap();
  assert_eq!((status, text.as_str()), (StatusCode::OK, "held"));
  tokio::time::timeout(Duration::from_secs(10), server.closed()).await.expect("the connection closes after shutdown");
  assert_eq!(server.running(), 0);
}

/// Presents whichever identity is current.
struct Swappable(Mutex<Option<Identity>>);

impl CertResolver for Swappable {
  fn resolve(&self, _server_name: Option<&str>) -> Option<Identity> {
    self.0.lock().unwrap().clone()
  }
}

/// Presents `a` and `b` in turn, one per call. Counts the calls.
struct Alternating {
  a: Identity,
  b: Identity,
  calls: AtomicUsize,
}

impl CertResolver for Alternating {
  fn resolve(&self, _server_name: Option<&str>) -> Option<Identity> {
    let n = self.calls.fetch_add(1, Ordering::SeqCst);
    Some(if n % 2 == 0 { self.a.clone() } else { self.b.clone() })
  }
}

async fn serve(proto: Proto, tls: TlsConfig) -> (Server<impl Handler>, u16) {
  let server = builder(proto, Some(tls)).build(handler(Arc::new(State::default()))).unwrap();
  let port = match proto {
    Proto::H3 => bind_udp(&server),
    _ => server.bind_tcp("127.0.0.1:0").unwrap().port(),
  };
  (server, port)
}

#[cfg(feature = "http3")]
fn bind_udp<H: Handler>(server: &Server<H>) -> u16 {
  server.bind_udp("127.0.0.1:0").unwrap().port()
}

#[cfg(not(feature = "http3"))]
fn bind_udp<H: Handler>(_server: &Server<H>) -> u16 {
  panic!("HTTP/3 needs the http3 feature")
}

async fn names_seen(proto: Proto, port: u16, roots: &[&Cert]) -> String {
  let r = client(proto, roots).get(format!("https://localhost:{port}/info")).send().await.unwrap();
  assert_eq!(r.version(), proto.version());
  let text = r.text().await.unwrap();
  text.split('|').nth(3).unwrap().to_owned()
}

async fn a_resolver_picks_the_certificate_per_connection_and_can_change(proto: Proto) {
  let a = cert(&["localhost", "a.test"]);
  let b = cert(&["localhost", "b.test"]);
  let resolver = Arc::new(Swappable(Mutex::new(Some(a.identity.clone()))));
  let (_server, port) = serve(proto, TlsConfig::from_resolver(resolver.clone())).await;

  assert_eq!(names_seen(proto, port, &[&a, &b]).await, "localhost,a.test");
  *resolver.0.lock().unwrap() = Some(b.identity.clone());
  assert_eq!(names_seen(proto, port, &[&a, &b]).await, "localhost,b.test", "a new connection gets the new certificate");
  assert!(
    client(proto, &[&a]).get(format!("https://localhost:{port}/info")).send().await.is_err(),
    "a client trusting only the old certificate is refused the new one"
  );
}

async fn the_certificate_names_are_those_presented_in_the_handshake(proto: Proto) {
  let a = cert(&["localhost", "a.test"]);
  let b = cert(&["localhost", "b.test"]);
  let resolver = Arc::new(Alternating { a: a.identity.clone(), b: b.identity.clone(), calls: AtomicUsize::new(0) });
  let (_server, port) = serve(proto, TlsConfig::from_resolver(resolver.clone())).await;

  for (expected, calls) in [("localhost,a.test", 1), ("localhost,b.test", 2)] {
    assert_eq!(names_seen(proto, port, &[&a, &b]).await, expected);
    assert_eq!(resolver.calls.load(Ordering::SeqCst), calls, "the resolver runs once per connection");
  }
}

async fn a_resolver_with_no_certificate_fails_only_that_handshake(proto: Proto) {
  let a = cert(&["localhost"]);
  let resolver = Arc::new(Swappable(Mutex::new(None)));
  let (_server, port) = serve(proto, TlsConfig::from_resolver(resolver.clone())).await;

  assert!(client(proto, &[&a]).get(format!("https://localhost:{port}/info")).send().await.is_err());
  *resolver.0.lock().unwrap() = Some(a.identity.clone());
  assert_eq!(names_seen(proto, port, &[&a]).await, "localhost");
}
