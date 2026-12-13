//! TLS handshakes that do not complete are reported through `on_handshake_failure`, for accepted, handed-over and QUIC connections.

mod common;

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{Proto, cert};
use fibre_http::AsyncClient;
use fibre_http_server::{CertResolver, HandshakeFailure, Identity, Request, Response, Server, ServerBuilder, TlsConfig};

const LIMIT: Duration = Duration::from_secs(30);
const ANNOUNCED_PEER: &str = "203.0.113.9:4444";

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

per_protocol!(h1_tls, H1Tls; a_refused_certificate_is_reported_with_the_name_asked_for);
per_protocol!(h2, H2; a_refused_certificate_is_reported_with_the_name_asked_for);
#[cfg(feature = "http3")]
per_protocol!(h3, H3; a_refused_certificate_is_reported_with_the_name_asked_for);
per_protocol!(handed_over_h1_tls, H1Tls; a_handed_over_failure_is_reported_with_the_announced_peer, a_silent_client_is_reported_as_timed_out);
#[cfg(feature = "http3")]
per_protocol!(h3_client, H3; a_client_that_rejects_the_certificate_is_reported_at_once);

struct NoCertificate;

impl CertResolver for NoCertificate {
  fn resolve(&self, _server_name: Option<&str>) -> Option<Identity> {
    None
  }
}

#[derive(Clone, Default)]
struct Reports(Arc<Mutex<Vec<HandshakeFailure>>>);

impl Reports {
  fn builder(&self, proto: Proto, tls: TlsConfig) -> ServerBuilder {
    let reports = self.clone();
    let mut b = Server::builder().tls(tls).on_handshake_failure(move |f: &HandshakeFailure| reports.0.lock().unwrap().push(f.clone()));
    if proto == Proto::H1Tls {
      b = b.http2(false);
    }
    b
  }

  async fn first(&self) -> HandshakeFailure {
    for _ in 0..500 {
      if let Some(f) = self.0.lock().unwrap().first().cloned() {
        return f;
      }
      tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("no handshake failure reported within 5 s");
  }
}

fn handler() -> impl fibre_http_server::Handler {
  |_req: Request| async { Response::ok("unreachable") }
}

fn client(proto: Proto) -> AsyncClient {
  let mut b = AsyncClient::builder().no_proxy().timeout(Duration::from_secs(5)).add_root_certificate(cert(&["localhost"]).der);
  if proto == Proto::H3 {
    b = b.http3_prior_knowledge();
  }
  b.build_async().unwrap()
}

#[cfg(feature = "http3")]
fn bind_udp<H: fibre_http_server::Handler>(server: &Server<H>) -> u16 {
  server.bind_udp("127.0.0.1:0").unwrap().port()
}

#[cfg(not(feature = "http3"))]
fn bind_udp<H: fibre_http_server::Handler>(_server: &Server<H>) -> u16 {
  panic!("HTTP/3 needs the http3 feature")
}

async fn a_refused_certificate_is_reported_with_the_name_asked_for(proto: Proto) {
  let reports = Reports::default();
  let server = reports.builder(proto, TlsConfig::from_resolver(Arc::new(NoCertificate))).build(handler()).unwrap();
  let port = match proto {
    Proto::H3 => bind_udp(&server),
    _ => server.bind_tcp("127.0.0.1:0").unwrap().port(),
  };

  assert!(client(proto).get(format!("https://localhost:{port}/")).send().await.is_err());
  let failure = reports.first().await;
  assert_eq!(failure.server_name.as_deref(), Some("localhost"));
  assert!(!failure.timed_out);
  assert_eq!(failure.quic, proto == Proto::H3);
  assert_eq!(failure.peer.ip().to_string(), "127.0.0.1");
}

async fn hand_over<H: fibre_http_server::Handler>(server: &Server<H>) -> u16 {
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let port = listener.local_addr().unwrap().port();
  let server = server.clone();
  tokio::spawn(async move {
    while let Ok((sock, _)) = listener.accept().await {
      let server = server.clone();
      tokio::spawn(async move {
        let local: SocketAddr = "198.51.100.7:443".parse().unwrap();
        server.serve_connection(sock, ANNOUNCED_PEER.parse().unwrap(), local).await;
      });
    }
  });
  port
}

async fn a_handed_over_failure_is_reported_with_the_announced_peer(proto: Proto) {
  let reports = Reports::default();
  let server = reports.builder(proto, TlsConfig::from_resolver(Arc::new(NoCertificate))).build(handler()).unwrap();
  let port = hand_over(&server).await;

  assert!(client(proto).get(format!("https://localhost:{port}/")).send().await.is_err());
  let failure = reports.first().await;
  assert_eq!(failure.peer.to_string(), ANNOUNCED_PEER);
  assert_eq!(failure.server_name.as_deref(), Some("localhost"));
  assert!(!failure.timed_out);
}

async fn a_silent_client_is_reported_as_timed_out(proto: Proto) {
  let reports = Reports::default();
  let tls = TlsConfig::new(cert(&["localhost"]).identity);
  let server = reports.builder(proto, tls).handshake_timeout(Duration::from_millis(200)).build(handler()).unwrap();
  let port = hand_over(&server).await;

  let _silent = tokio::net::TcpStream::connect(("127.0.0.1", port)).await.unwrap();
  let failure = reports.first().await;
  assert!(failure.timed_out);
  assert_eq!(failure.server_name, None);
  assert_eq!(failure.peer.to_string(), ANNOUNCED_PEER);
}

async fn a_client_that_rejects_the_certificate_is_reported_at_once(proto: Proto) {
  let reports = Reports::default();
  let server = reports.builder(proto, TlsConfig::new(cert(&["localhost"]).identity)).build(handler()).unwrap();
  let port = bind_udp(&server);

  assert!(client(proto).get(format!("https://localhost:{port}/")).send().await.is_err(), "the client trusts another certificate");
  let failure = reports.first().await;
  assert!(!failure.timed_out, "the client's close reached the server, so it did not wait out its idle timeout");
}
