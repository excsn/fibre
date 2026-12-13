//! Server protocol engines: requests in, responses out, with no I/O and no clock.
//!
//! A driver feeds an engine the bytes it read and the time. The engine raises an [`Event::Request`] for each request and the driver answers it with [`ServerEngine::respond`] and [`ServerEngine::send_body`].

use std::time::Instant;

use bytes::Bytes;
use http::HeaderMap;

use crate::Error;

pub use fibre_http_core::engine::{ExchangeId, Input, NetAction, RequestHead, ResponseHead};

#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum Event {
  /// A new request. Its body follows as `Data`, then `Trailers` if it has any, then `End`.
  Request(RequestHead),
  Data(Bytes),
  Trailers(HeaderMap),
  /// The request body is complete.
  End,
  /// The peer cancelled the exchange or the connection broke under it. Nothing more is sent for it.
  Reset(Error),
  /// A `send_body` that accepted less than offered can be called again.
  Writable,
}

#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum ConnEvent {
  /// The connection is finished. `None` is a clean close.
  Closed(Option<Error>),
}

/// What one engine call produced.
pub type Output = fibre_http_core::engine::Output<Event, ConnEvent>;

pub trait ServerEngine {
  fn on_input(&mut self, input: Input<'_>, now: Instant, out: &mut Output);

  /// The peer closed its side of the stream transport.
  fn on_eof(&mut self, out: &mut Output);

  /// Sends the response head. `end` means the response has no body.
  fn respond(&mut self, id: ExchangeId, head: ResponseHead, end: bool, out: &mut Output) -> Result<(), Error>;

  /// Returns how much of `data` was accepted. 0 means wait for `Event::Writable`. An exchange that has finished or gone takes everything and sends nothing.
  fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize;

  /// The handler has read `n` request body bytes of `id`, so the peer may send more.
  fn consumed(&mut self, id: ExchangeId, n: usize, out: &mut Output);

  /// Cancels the exchange. HTTP/1.1 has no way to cancel one exchange and closes the connection.
  fn reset(&mut self, id: ExchangeId, out: &mut Output);

  /// Takes no new requests and closes once the open exchanges finish.
  fn shutdown(&mut self, out: &mut Output);

  /// Closes now, resetting every open exchange.
  fn close(&mut self, out: &mut Output);

  fn on_tick(&mut self, now: Instant, out: &mut Output);

  fn next_deadline(&self) -> Option<Instant>;

  /// Exchanges whose request or response is still in progress.
  fn open_exchanges(&self) -> usize;
}
