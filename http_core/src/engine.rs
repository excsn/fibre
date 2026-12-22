//! What a protocol engine exchanges with its driver: request and response heads, bytes in and actions out.
//!
//! An engine does no I/O and reads no clock. A driver feeds it the bytes it read and the time. The driver carries out the [`NetAction`]s it returns.

use bytes::{Bytes, BytesMut};
use http::{HeaderMap, Method, StatusCode, Uri, Version};

/// One request and its response on a connection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ExchangeId(pub u64);

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct RequestHead {
  pub method: Method,
  pub uri: Uri,
  pub version: Version,
  pub headers: HeaderMap,
  /// The `:protocol` of an extended CONNECT over HTTP/2 (RFC 8441) or HTTP/3 (RFC 9220), such as `websocket`.
  pub protocol: Option<String>,
  /// A body follows whose length is not known, whatever the method and headers say.
  pub streamed: bool,
}

impl RequestHead {
  /// A head with no `:protocol`, whose body is the one its headers and method imply.
  pub fn new(method: Method, uri: Uri, version: Version, headers: HeaderMap) -> Self {
    Self { method, uri, version, headers, protocol: None, streamed: false }
  }
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct ResponseHead {
  pub status: StatusCode,
  pub version: Version,
  pub headers: HeaderMap,
}

impl ResponseHead {
  pub fn new(status: StatusCode, version: Version, headers: HeaderMap) -> Self {
    Self { status, version, headers }
  }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum NetAction {
  /// Bytes for a stream transport.
  Send(Bytes),
  /// One datagram for a datagram transport, sent as it is.
  Datagram(Bytes),
  Flush,
  Close,
}

/// What a transport delivered.
#[derive(Debug)]
#[non_exhaustive]
pub enum Input<'a> {
  /// Bytes read from a stream transport, such as TCP or TLS. The engine takes what it can and leaves a partial frame there for the next call. Empty after `consumed`, so output the engine deferred goes out.
  Stream(&'a mut BytesMut),
  /// One datagram, as received.
  Datagram(BytesMut),
}

/// What one engine call produced: bytes to send, events for exchanges of type `E` and connection events of type `C`.
#[derive(Debug)]
pub struct Output<E, C> {
  pub net: Vec<NetAction>,
  pub events: Vec<(ExchangeId, E)>,
  pub conn: Vec<C>,
}

impl<E, C> Default for Output<E, C> {
  fn default() -> Self {
    Self { net: Vec::new(), events: Vec::new(), conn: Vec::new() }
  }
}

impl<E, C> Output<E, C> {
  pub fn is_empty(&self) -> bool {
    self.net.is_empty() && self.events.is_empty() && self.conn.is_empty()
  }
}
