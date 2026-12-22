//! Scripted servers and one way to send a request from either client.
#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use fibre_http::{Error, SyncClient};
use http::HeaderMap;

pub const MS: fn(u64) -> Duration = Duration::from_millis;

pub fn runtime() -> tokio::runtime::Runtime {
  tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap()
}

/// Runs `serve(n, socket)` on a thread per connection, `n` counting from 0.
pub fn serve(serve: impl Fn(usize, TcpStream) + Send + Sync + 'static) -> SocketAddr {
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  let addr = listener.local_addr().unwrap();
  let serve = Arc::new(serve);
  std::thread::spawn(move || {
    for (n, socket) in listener.incoming().enumerate() {
      let serve = serve.clone();
      if let Ok(socket) = socket {
        std::thread::spawn(move || serve(n, socket));
      }
    }
  });
  addr
}

/// The request line and headers, or `None` at the end of the connection.
pub fn head(reader: &mut impl BufRead) -> Option<String> {
  let mut all = String::new();
  loop {
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
      return None;
    }
    if line == "\r\n" {
      return Some(all);
    }
    all.push_str(&line);
  }
}

/// The value of the header `name` in a head read by [`head`].
pub fn header<'a>(head: &'a str, name: &str) -> Option<&'a str> {
  head.lines().skip(1).filter_map(|l| l.split_once(':')).find(|(n, _)| n.eq_ignore_ascii_case(name)).map(|(_, v)| v.trim())
}

/// The request body `head` describes, by length or chunked.
pub fn body(head: &str, reader: &mut impl BufRead) -> Option<Vec<u8>> {
  let mut body = Vec::new();
  if header(head, "transfer-encoding") == Some("chunked") {
    loop {
      let mut size = String::new();
      reader.read_line(&mut size).ok()?;
      let n = usize::from_str_radix(size.trim(), 16).ok()?;
      let from = body.len();
      body.resize(from + n, 0);
      reader.read_exact(&mut body[from..]).ok()?;
      reader.read_line(&mut size).ok()?;
      if n == 0 {
        return Some(body);
      }
    }
  }
  body.resize(header(head, "content-length").map_or(0, |v| v.parse().unwrap()), 0);
  reader.read_exact(&mut body).ok()?;
  Some(body)
}

fn answer_all<S: Read>(reader: &mut BufReader<S>, mut write: impl FnMut(&mut S, &[u8]) -> bool, answer: &dyn Fn(&str, &[u8]) -> Vec<u8>) {
  while let Some(head) = head(reader) {
    let Some(body) = body(&head, reader) else { return };
    if !write(reader.get_mut(), &answer(&head, &body)) {
      return;
    }
  }
}

/// A keep-alive HTTP/1.1 server that sends what `answer(head, body)` returns.
pub fn h1(answer: impl Fn(&str, &[u8]) -> Vec<u8> + Send + Sync + 'static) -> SocketAddr {
  serve(move |_, socket| answer_all(&mut BufReader::new(socket), |s, bytes| s.write_all(bytes).is_ok(), &answer))
}

/// A response with `headers`, each ended by `\r\n`, and a `content-length`.
pub fn response(status: u16, headers: &str, body: &[u8]) -> Vec<u8> {
  [format!("HTTP/1.1 {status} X\r\n{headers}content-length: {}\r\n\r\n", body.len()).as_bytes(), body].concat()
}

pub fn ok(body: impl AsRef<[u8]>) -> Vec<u8> {
  response(200, "", body.as_ref())
}

pub fn redirect(location: &str) -> Vec<u8> {
  response(302, &format!("location: {location}\r\n"), b"")
}

/// A certificate for `localhost` that signs itself.
#[cfg(feature = "rustls")]
pub struct Cert {
  pub der: Vec<u8>,
  pub config: Arc<rustls::ServerConfig>,
}

#[cfg(feature = "rustls")]
pub fn cert() -> Cert {
  let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
  let der = cert.cert.der().to_vec();
  let key = rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
  let config = rustls::ServerConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
    .with_safe_default_protocol_versions()
    .unwrap()
    .with_no_client_auth()
    .with_single_cert(vec![der.clone().into()], key)
    .unwrap();
  Cert { der, config: Arc::new(config) }
}

#[cfg(feature = "rustls")]
pub type TlsStream = rustls::StreamOwned<rustls::ServerConnection, TcpStream>;

#[cfg(feature = "rustls")]
pub fn accept_tls(cert: &Arc<rustls::ServerConfig>, socket: TcpStream) -> TlsStream {
  rustls::StreamOwned::new(rustls::ServerConnection::new(cert.clone()).unwrap(), socket)
}

/// [`h1`] over TLS as `localhost`. Gives the port and the root to trust.
#[cfg(feature = "rustls")]
pub fn h1_tls(answer: impl Fn(&str, &[u8]) -> Vec<u8> + Send + Sync + 'static) -> (u16, Vec<u8>) {
  let Cert { der, config } = cert();
  let addr = serve(move |_, socket| {
    let mut reader = BufReader::new(accept_tls(&config, socket));
    answer_all(&mut reader, |s, bytes| s.write_all(bytes).and_then(|()| s.flush()).is_ok(), &answer);
  });
  (addr.port(), der)
}

/// An h2c server that runs `serve(request, respond)` as a task per request.
#[cfg(feature = "http2")]
pub fn h2c<F, Fut>(serve: F) -> SocketAddr
where
  F: Fn(http::Request<h2::RecvStream>, h2::server::SendResponse<Bytes>) -> Fut + Clone + Send + Sync + 'static,
  Fut: Future<Output = ()> + Send + 'static,
{
  let listener = TcpListener::bind("127.0.0.1:0").unwrap();
  listener.set_nonblocking(true).unwrap();
  let addr = listener.local_addr().unwrap();
  std::thread::spawn(move || {
    runtime().block_on(async move {
      let listener = tokio::net::TcpListener::from_std(listener).unwrap();
      while let Ok((socket, _)) = listener.accept().await {
        let serve = serve.clone();
        tokio::spawn(async move {
          let mut builder = h2::server::Builder::new();
          builder.enable_connect_protocol();
          let Ok(mut connection) = builder.handshake(socket).await else { return };
          while let Some(Ok((request, respond))) = connection.accept().await {
            tokio::spawn(serve(request, respond));
          }
        });
      }
    });
  });
  addr
}

/// The whole request body, with its window given back.
#[cfg(feature = "http2")]
pub async fn read_h2(mut body: h2::RecvStream) -> Vec<u8> {
  let mut all = Vec::new();
  while let Some(Ok(chunk)) = body.data().await {
    let _ = body.flow_control().release_capacity(chunk.len());
    all.extend_from_slice(&chunk);
  }
  all
}

#[cfg(feature = "http2")]
pub fn answer_h2(respond: &mut h2::server::SendResponse<Bytes>, body: impl Into<Bytes>) {
  if let Ok(mut send) = respond.send_response(http::Response::new(()), false) {
    let _ = send.send_data(body.into(), true);
  }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
  Blocking,
  Async,
}

pub const MODES: [Mode; 2] = [Mode::Blocking, Mode::Async];

#[derive(Clone)]
pub enum Body {
  None,
  Bytes(Bytes),
  /// `total` bytes from a reader or a stream, in pieces of 16 KiB, with this length stated.
  Pieces { total: usize, length: Option<u64> },
}

#[derive(Clone)]
pub struct Request {
  pub method: &'static str,
  pub url: String,
  pub headers: Vec<(&'static str, String)>,
  pub body: Body,
}

pub fn get(url: impl Into<String>) -> Request {
  Request { method: "GET", url: url.into(), headers: Vec::new(), body: Body::None }
}

pub fn post(url: impl Into<String>, body: Body) -> Request {
  Request { method: "POST", body, ..get(url) }
}

impl Request {
  pub fn header(mut self, name: &'static str, value: impl Into<String>) -> Self {
    self.headers.push((name, value.into()));
    self
  }
}

#[derive(Debug, PartialEq)]
pub struct Answer {
  pub status: u16,
  pub headers: HeaderMap,
  pub body: Bytes,
}

impl Answer {
  pub fn text(&self) -> &str {
    std::str::from_utf8(&self.body).unwrap()
  }
}

const PIECE: usize = 16 * 1024;

/// Sends `request` from `client`, or from its async twin, and reads the whole response.
pub fn send(mode: Mode, client: &SyncClient, request: &Request) -> Result<Answer, Error> {
  let method: http::Method = request.method.parse().unwrap();
  match mode {
    Mode::Blocking => {
      let mut r = client.request(method, &request.url);
      for (name, value) in &request.headers {
        r = r.header(name, value);
      }
      r = match &request.body {
        Body::None => r,
        Body::Bytes(b) => r.body(b.clone()),
        Body::Pieces { total, length } => r.body_reader(std::io::repeat(7).take(*total as u64), *length),
      };
      let response = r.send()?;
      Ok(Answer { status: response.status().as_u16(), headers: response.headers().clone(), body: response.bytes()? })
    }
    Mode::Async => runtime().block_on(async {
      let mut r = client.clone().to_async().request(method, &request.url);
      for (name, value) in &request.headers {
        r = r.header(name, value);
      }
      r = match &request.body {
        Body::None => r,
        Body::Bytes(b) => r.body(b.clone()),
        Body::Pieces { total, length } => {
          let total = *total;
          let pieces = (0..total.div_ceil(PIECE)).map(move |i| Ok(Bytes::from(vec![7u8; PIECE.min(total - i * PIECE)])));
          r.body_stream(futures_util::stream::iter(pieces), *length)
        }
      };
      let response = r.send().await?;
      Ok(Answer { status: response.status().as_u16(), headers: response.headers().clone(), body: response.bytes().await? })
    }),
  }
}

/// An HTTP/3 server that reads each request and sends the raw stream bytes `answer(path)` gives, then ends the stream.
#[cfg(feature = "http3")]
pub fn raw_h3(answer: impl Fn(&str) -> Vec<u8> + Clone + Send + Sync + 'static) -> (u16, Vec<u8>) {
  use fibre_http_core::h3::{control_stream_preface, get_varint, qpack};
  let Cert { der, config } = cert();
  let mut tls = (*config).clone();
  tls.alpn_protocols = vec![b"h3".to_vec()];
  let crypto = quinn::crypto::rustls::QuicServerConfig::try_from(tls).unwrap();
  let (tx, rx) = std::sync::mpsc::channel();
  std::thread::spawn(move || {
    runtime().block_on(async move {
      let endpoint = quinn::Endpoint::server(quinn::ServerConfig::with_crypto(Arc::new(crypto)), "127.0.0.1:0".parse().unwrap()).unwrap();
      tx.send(endpoint.local_addr().unwrap().port()).unwrap();
      while let Some(incoming) = endpoint.accept().await {
        let answer = answer.clone();
        tokio::spawn(async move {
          let Ok(connection) = incoming.await else { return };
          let mut control = connection.open_uni().await.unwrap();
          control.write_all(&control_stream_preface()).await.unwrap();
          while let Ok((mut send, mut recv)) = connection.accept_bi().await {
            let answer = answer.clone();
            tokio::spawn(async move {
              let request = recv.read_to_end(1 << 20).await.unwrap_or_default();
              let mut rest = &request[..];
              let (_, Some(len)) = (get_varint(&mut rest), get_varint(&mut rest)) else { return };
              let fields = qpack::decode(&rest[..len as usize]).unwrap();
              let path = fields.iter().find(|(n, _)| n == b":path").map(|(_, v)| String::from_utf8_lossy(v).into_owned()).unwrap();
              let _ = send.write_all(&answer(&path)).await;
              let _ = send.finish();
              let _ = send.stopped().await;
            });
          }
        });
      }
    });
  });
  (rx.recv().unwrap(), der)
}

#[cfg(feature = "http3")]
pub fn h3_frame(kind: u64, payload: &[u8]) -> Vec<u8> {
  let mut frame = Vec::new();
  fibre_http_core::h3::put_varint(&mut frame, kind);
  fibre_http_core::h3::put_varint(&mut frame, payload.len() as u64);
  frame.extend_from_slice(payload);
  frame
}

#[cfg(feature = "http3")]
pub fn h3_headers(fields: &[(&str, &str)]) -> Vec<u8> {
  use fibre_http_core::h3::{FRAME_HEADERS, qpack};
  let mut block = Vec::new();
  qpack::begin(&mut block);
  for (name, value) in fields {
    qpack::field(&mut block, name, value.as_bytes());
  }
  h3_frame(FRAME_HEADERS as u64, &block)
}
