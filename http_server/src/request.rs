//! What a handler receives and returns: the request with its body and connection, then the response with its body.

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;

use bytes::{Bytes, BytesMut};
use fibre::mpsc::{BoundedAsyncReceiver, BoundedAsyncSender, UnboundedAsyncReceiver, UnboundedAsyncSender};
use http::header::{HOST, HeaderName, HeaderValue};
use http::{HeaderMap, Method, StatusCode, Uri, Version};

use crate::Error;
use crate::driver::Command;
use crate::engine::{ExchangeId, RequestHead, ResponseHead};

/// Answers requests. A closure `Fn(Request) -> impl Future<Output = Response>` is one.
pub trait Handler: Send + Sync + 'static {
  fn call(&self, request: Request) -> impl Future<Output = Response> + Send;
}

impl<F, Fut> Handler for F
where
  F: Fn(Request) -> Fut + Send + Sync + 'static,
  Fut: Future<Output = Response> + Send,
{
  fn call(&self, request: Request) -> impl Future<Output = Response> + Send {
    self(request)
  }
}

/// The connection a request arrived on.
#[derive(Debug, Clone)]
pub struct ConnInfo {
  pub(crate) peer: SocketAddr,
  pub(crate) local: SocketAddr,
  pub(crate) server_name: Option<String>,
  pub(crate) cert_names: Arc<[String]>,
  pub(crate) version: Version,
  pub(crate) tls: bool,
}

impl ConnInfo {
  /// The client's address.
  pub fn peer(&self) -> SocketAddr {
    self.peer
  }

  /// The server's address the connection arrived on.
  pub fn local(&self) -> SocketAddr {
    self.local
  }

  /// The name the client sent in its TLS handshake (SNI). `None` without TLS or when the client sent none.
  pub fn server_name(&self) -> Option<&str> {
    self.server_name.as_deref()
  }

  /// The DNS names of the certificate the connection presented, lowercase. Empty without TLS.
  pub fn cert_names(&self) -> &[String] {
    &self.cert_names
  }

  /// Whether the connection's certificate covers `host`. A request whose host it does not cover can be answered 421 (RFC 9110 section 15.5.20). Always `false` without TLS.
  pub fn covers(&self, host: &str) -> bool {
    crate::tls::covers(&self.cert_names, host)
  }

  /// The protocol: `HTTP_11`, `HTTP_2` or `HTTP_3`.
  pub fn version(&self) -> Version {
    self.version
  }

  pub fn is_tls(&self) -> bool {
    self.tls
  }
}

pub(crate) enum Piece {
  Data(Bytes),
  Trailers(HeaderMap),
  End,
  Failed(Error),
}

/// A request: its head, its body and the connection it arrived on.
pub struct Request {
  pub(crate) head: RequestHead,
  pub(crate) body: RequestBody,
  pub(crate) conn: Arc<ConnInfo>,
}

impl Request {
  pub fn method(&self) -> &Method {
    &self.head.method
  }

  /// The target. HTTP/2 and HTTP/3 requests carry the scheme and authority. An HTTP/1.1 request carries the path, with the authority in its Host header.
  pub fn uri(&self) -> &Uri {
    &self.head.uri
  }

  pub fn version(&self) -> Version {
    self.head.version
  }

  /// The `:protocol` of an extended CONNECT over HTTP/2 or HTTP/3, such as `websocket`. Answering it 200 opens a stream: the request body carries the client's bytes and the response body carries yours.
  pub fn protocol(&self) -> Option<&str> {
    self.head.protocol.as_deref()
  }

  pub fn headers(&self) -> &HeaderMap {
    &self.head.headers
  }

  /// The host the request is for, without a port: the URI's authority or else the Host header.
  pub fn host(&self) -> Option<&str> {
    if let Some(host) = self.head.uri.host() {
      return Some(host);
    }
    let value = self.head.headers.get(HOST)?.to_str().ok()?;
    if let Some(rest) = value.strip_prefix('[') {
      return rest.split_once(']').map(|(ip, _)| ip);
    }
    Some(value.rsplit_once(':').filter(|(_, port)| port.bytes().all(|b| b.is_ascii_digit())).map_or(value, |(host, _)| host))
  }

  pub fn conn(&self) -> &ConnInfo {
    &self.conn
  }

  pub fn head(&self) -> &RequestHead {
    &self.head
  }

  pub fn body_mut(&mut self) -> &mut RequestBody {
    &mut self.body
  }

  pub fn into_body(self) -> RequestBody {
    self.body
  }

  pub fn into_parts(self) -> (RequestHead, RequestBody, Arc<ConnInfo>) {
    (self.head, self.body, self.conn)
  }
}

/// A request body, read in the chunks the client sent. Reading is what lets the client send more: HTTP/2 and HTTP/3 grant flow-control window, HTTP/1.1 reads further from the socket. Dropping it discards the rest.
pub struct RequestBody {
  id: ExchangeId,
  rx: UnboundedAsyncReceiver<Piece>,
  cmd: UnboundedAsyncSender<Command>,
  trailers: Option<HeaderMap>,
  done: bool,
}

impl RequestBody {
  pub(crate) fn new(id: ExchangeId, rx: UnboundedAsyncReceiver<Piece>, cmd: UnboundedAsyncSender<Command>) -> Self {
    Self { id, rx, cmd, trailers: None, done: false }
  }

  /// The next chunk. `None` at the end of the body.
  pub async fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
    loop {
      if self.done {
        return Ok(None);
      }
      match self.rx.recv().await {
        Ok(Piece::Data(data)) => {
          let _ = self.cmd.try_send(Command::Consumed(self.id, data.len()));
          return Ok(Some(data));
        }
        Ok(Piece::Trailers(trailers)) => self.trailers = Some(trailers),
        Ok(Piece::End) => self.done = true,
        Ok(Piece::Failed(e)) => return Err(e),
        Err(_) => return Err(Error::Closed),
      }
    }
  }

  /// The whole body.
  pub async fn bytes(&mut self) -> Result<Bytes, Error> {
    let mut all = BytesMut::new();
    while let Some(chunk) = self.chunk().await? {
      all.extend_from_slice(&chunk);
    }
    Ok(all.freeze())
  }

  /// The trailers, once the body has been read to its end.
  pub fn trailers(&self) -> Option<&HeaderMap> {
    self.trailers.as_ref()
  }
}

impl Drop for RequestBody {
  fn drop(&mut self) {
    if !self.done {
      let _ = self.cmd.try_send(Command::Discard(self.id));
    }
  }
}

pub(crate) enum Chunk {
  Data(Bytes),
  Abort,
}

pub(crate) enum BodyKind {
  Empty,
  Full(Bytes),
  Stream(BoundedAsyncReceiver<Chunk>),
}

/// A response body: empty, whole or streamed through a [`BodySender`].
pub struct ResponseBody(pub(crate) BodyKind);

impl ResponseBody {
  pub fn empty() -> Self {
    Self(BodyKind::Empty)
  }

  /// A body streamed through the returned sender. `capacity` chunks wait between the sender and the connection. The body ends when the sender is dropped.
  pub fn channel(capacity: usize) -> (BodySender, ResponseBody) {
    let (tx, rx) = fibre::mpsc::bounded_async(capacity.max(1));
    (BodySender { tx }, ResponseBody(BodyKind::Stream(rx)))
  }
}

impl From<Bytes> for ResponseBody {
  fn from(b: Bytes) -> Self {
    Self(BodyKind::Full(b))
  }
}

impl From<Vec<u8>> for ResponseBody {
  fn from(b: Vec<u8>) -> Self {
    Self(BodyKind::Full(Bytes::from(b)))
  }
}

impl From<String> for ResponseBody {
  fn from(s: String) -> Self {
    Self(BodyKind::Full(Bytes::from(s)))
  }
}

impl From<&'static str> for ResponseBody {
  fn from(s: &'static str) -> Self {
    Self(BodyKind::Full(Bytes::from_static(s.as_bytes())))
  }
}

impl From<&'static [u8]> for ResponseBody {
  fn from(s: &'static [u8]) -> Self {
    Self(BodyKind::Full(Bytes::from_static(s)))
  }
}

/// Streams a response body. Dropping it ends the body.
pub struct BodySender {
  tx: BoundedAsyncSender<Chunk>,
}

impl BodySender {
  /// Sends the next chunk. Waits while `capacity` chunks are queued. `Error::Closed` once the exchange is gone.
  pub async fn send(&self, data: impl Into<Bytes>) -> Result<(), Error> {
    self.tx.send(Chunk::Data(data.into())).await.map_err(|_| Error::Closed)
  }

  /// Cancels the response: HTTP/2 and HTTP/3 reset the stream, HTTP/1.1 closes the connection.
  pub async fn abort(self) {
    let _ = self.tx.send(Chunk::Abort).await;
  }
}

/// A response: status, headers and body.
pub struct Response {
  pub(crate) head: ResponseHead,
  pub(crate) body: ResponseBody,
}

impl Response {
  /// A response with `status`, no headers and an empty body.
  pub fn new(status: StatusCode) -> Self {
    Self { head: ResponseHead { status, version: Version::HTTP_11, headers: HeaderMap::new() }, body: ResponseBody::empty() }
  }

  /// A 200 response with `body`.
  pub fn ok(body: impl Into<ResponseBody>) -> Self {
    Self::new(StatusCode::OK).with_body(body)
  }

  /// Adds a header. Panics if `name` or `value` is not a valid header name or value.
  pub fn header(mut self, name: impl TryInto<HeaderName>, value: impl TryInto<HeaderValue>) -> Self {
    let name = name.try_into().ok().expect("valid header name");
    let value = value.try_into().ok().expect("valid header value");
    self.head.headers.append(name, value);
    self
  }

  pub fn with_body(mut self, body: impl Into<ResponseBody>) -> Self {
    self.body = body.into();
    self
  }

  pub fn status(&self) -> StatusCode {
    self.head.status
  }

  pub fn headers(&self) -> &HeaderMap {
    &self.head.headers
  }

  pub fn headers_mut(&mut self) -> &mut HeaderMap {
    &mut self.head.headers
  }
}
