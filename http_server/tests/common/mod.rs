#![allow(dead_code)]

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use bytes::Bytes;
use fibre_http::AsyncClient;
use fibre_http_server::{Identity, Request, Response, ResponseBody, Server, TlsConfig};
use http::StatusCode;
use tokio::sync::Notify;

pub const BIG: usize = 4 * 1024 * 1024;
pub const STREAM_CHUNKS: usize = 64;
pub const STREAM_CHUNK: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Proto {
  /// HTTP/1.1 over plain TCP.
  H1,
  /// HTTP/1.1 over TLS, with h2 left out of ALPN.
  H1Tls,
  /// HTTP/2 over TLS, agreed through ALPN.
  H2,
  H3,
}

impl Proto {
  pub fn version(self) -> http::Version {
    match self {
      Proto::H1 | Proto::H1Tls => http::Version::HTTP_11,
      Proto::H2 => http::Version::HTTP_2,
      Proto::H3 => http::Version::HTTP_3,
    }
  }

  pub fn tls(self) -> bool {
    self != Proto::H1
  }
}

pub struct Cert {
  pub der: Vec<u8>,
  pub identity: Identity,
}

pub fn cert(names: &[&str]) -> Cert {
  let ck = rcgen::generate_simple_self_signed(names.iter().map(|n| n.to_string()).collect::<Vec<_>>()).unwrap();
  let identity = Identity::from_pem(ck.cert.pem().as_bytes(), ck.signing_key.serialize_pem().as_bytes()).unwrap();
  Cert { der: ck.cert.der().to_vec(), identity }
}

#[derive(Default)]
pub struct State {
  /// Requests to `/hold` that have arrived.
  pub held: AtomicUsize,
  pub arrived: Notify,
  pub release: Notify,
  /// Requests to `/gather` that have arrived.
  pub gathered: AtomicUsize,
  pub all_gathered: Notify,
}

pub fn pattern(n: usize) -> Vec<u8> {
  (0..n).map(|i| (i % 251) as u8).collect()
}

fn query_number(req: &Request) -> usize {
  req.uri().query().and_then(|q| q.parse().ok()).unwrap_or(0)
}

/// The test routes. `/hello` answers `hello`. `/len` reads the body and answers its length and byte sum. `/echo` answers the body. `/big` answers `BIG` patterned bytes. `/stream` streams `STREAM_CHUNKS` chunks. `/info` describes the connection. `/strict` answers 421 for a host the certificate does not cover. `/unavailable` answers 503 without reading the body. `/hold` waits for `release`. `/gather?k` waits until `k` of them have arrived and answers the client's port.
pub async fn route(st: Arc<State>, mut req: Request) -> Response {
  match req.uri().path() {
    "/hello" => Response::ok("hello"),
    "/len" => {
      let body = req.body_mut().bytes().await.unwrap();
      let sum: u64 = body.iter().map(|b| *b as u64).sum();
      Response::ok(format!("{}:{}", body.len(), sum))
    }
    "/echo" => {
      let body = req.body_mut().bytes().await.unwrap();
      Response::ok(body)
    }
    "/big" => Response::ok(Bytes::from(pattern(BIG))),
    "/stream" => {
      let (tx, body) = ResponseBody::channel(4);
      tokio::spawn(async move {
        let all = pattern(STREAM_CHUNKS * STREAM_CHUNK);
        for chunk in all.chunks(STREAM_CHUNK) {
          if tx.send(Bytes::copy_from_slice(chunk)).await.is_err() {
            return;
          }
        }
      });
      Response::ok(body)
    }
    "/info" => {
      let c = req.conn();
      Response::ok(format!("{}|{}|{}|{:?}|{}", c.peer().ip(), c.server_name().unwrap_or("-"), c.cert_names().join(","), c.version(), c.is_tls()))
    }
    "/strict" => {
      let host = req.host().unwrap_or("").to_owned();
      if req.conn().is_tls() && !req.conn().covers(&host) { Response::new(StatusCode::MISDIRECTED_REQUEST) } else { Response::ok(host) }
    }
    "/unavailable" => Response::new(StatusCode::SERVICE_UNAVAILABLE).header("retry-after", "1"),
    "/hold" => {
      let released = st.release.notified();
      st.held.fetch_add(1, Ordering::SeqCst);
      st.arrived.notify_waiters();
      released.await;
      Response::ok("held")
    }
    "/gather" => {
      let want = query_number(&req);
      let all = st.all_gathered.notified();
      if st.gathered.fetch_add(1, Ordering::SeqCst) + 1 >= want {
        st.all_gathered.notify_waiters();
      } else {
        let _ = tokio::time::timeout(Duration::from_secs(10), all).await;
      }
      Response::ok(req.conn().peer().port().to_string())
    }
    _ => Response::new(StatusCode::NOT_FOUND),
  }
}

pub fn handler(st: Arc<State>) -> impl Fn(Request) -> std::pin::Pin<Box<dyn std::future::Future<Output = Response> + Send>> + Send + Sync + 'static {
  move |req| Box::pin(route(st.clone(), req))
}

pub struct Harness<H> {
  pub server: Server<H>,
  pub base: String,
  pub client: AsyncClient,
  pub state: Arc<State>,
  pub cert: Cert,
}

pub fn client(proto: Proto, cert: &Cert) -> AsyncClient {
  let mut b = AsyncClient::builder().no_proxy().timeout(Duration::from_secs(20)).add_root_certificate(cert.der.clone());
  if proto == Proto::H3 {
    b = b.http3_prior_knowledge();
  }
  b.build_async().unwrap()
}

pub fn start(proto: Proto) -> Harness<impl fibre_http_server::Handler> {
  start_with(proto, cert(&["localhost"]), |b| b)
}

pub fn start_with(proto: Proto, cert: Cert, tune: impl FnOnce(fibre_http_server::ServerBuilder) -> fibre_http_server::ServerBuilder) -> Harness<impl fibre_http_server::Handler> {
  let state = Arc::new(State::default());
  let mut builder = Server::builder();
  if proto.tls() {
    builder = builder.tls(TlsConfig::new(cert.identity.clone()));
  }
  if proto == Proto::H1Tls {
    builder = builder.http2(false);
  }
  let server = tune(builder).build(handler(state.clone())).unwrap();
  let base = match proto {
    Proto::H1 => format!("http://127.0.0.1:{}", server.bind_tcp("127.0.0.1:0").unwrap().port()),
    Proto::H1Tls | Proto::H2 => format!("https://localhost:{}", server.bind_tcp("127.0.0.1:0").unwrap().port()),
    Proto::H3 => format!("https://localhost:{}", bind_udp(&server)),
  };
  let client = client(proto, &cert);
  Harness { server, base, client, state, cert }
}

#[cfg(feature = "http3")]
fn bind_udp<H: fibre_http_server::Handler>(server: &Server<H>) -> u16 {
  server.bind_udp("127.0.0.1:0").unwrap().port()
}

#[cfg(not(feature = "http3"))]
fn bind_udp<H: fibre_http_server::Handler>(_server: &Server<H>) -> u16 {
  panic!("HTTP/3 needs the http3 feature")
}

/// Waits until `n` requests to `/hold` have arrived.
pub async fn held(st: &State, n: usize) {
  tokio::time::timeout(Duration::from_secs(10), async {
    loop {
      let arrived = st.arrived.notified();
      if st.held.load(Ordering::SeqCst) >= n {
        return;
      }
      arrived.await;
    }
  })
  .await
  .expect("held requests arrive");
}
