//! HTTP/2 server engine over `h2::server`, polled by hand over in-memory buffers.
//!
//! Each exchange has its own flag waker, so only the exchanges `h2` woke are polled again. A request body is pulled: `h2` grants the client more window only as the handler consumes what it read.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Instant;

use ::h2::server::{Builder, Connection, SendResponse};
use ::h2::{Reason, RecvStream, SendStream};
use bytes::Bytes;
use fibre_http_core::h2::{Flag, MemIo};
use http::Version;
use http::header::{CONNECTION, TRANSFER_ENCODING, UPGRADE};

use crate::Error;
use crate::engine::{ConnEvent, Event, ExchangeId, Input, NetAction, Output, RequestHead, ResponseHead, ServerEngine};

const MAX_ROUNDS: usize = 64;

struct Exchange {
  flag: Arc<Flag>,
  body: Option<RecvStream>,
  reading_trailers: bool,
  respond: Option<SendResponse<Bytes>>,
  send: Option<SendStream<Bytes>>,
  wants_capacity: bool,
  /// The response has been sent to its end.
  answered: bool,
}

type Handshake = Pin<Box<dyn Future<Output = Result<Connection<MemIo, Bytes>, ::h2::Error>> + Send>>;

pub struct Engine {
  io: MemIo,
  handshake: Option<Handshake>,
  conn: Option<Connection<MemIo, Bytes>>,
  conn_flag: Arc<Flag>,
  exchanges: BTreeMap<ExchangeId, Exchange>,
  next_id: u64,
  shutting_down: bool,
  closed: bool,
}

impl Engine {
  pub fn new() -> Self {
    Self::with_builder(&Builder::new())
  }

  /// An engine that lets a client open at most `max` streams at once.
  pub fn with_max_concurrent_streams(max: u32) -> Self {
    let mut builder = Builder::new();
    builder.max_concurrent_streams(max);
    Self::with_builder(&builder)
  }

  fn with_builder(builder: &Builder) -> Self {
    let mut builder = builder.clone();
    builder.enable_connect_protocol();
    let io = MemIo::default();
    let handshake: Handshake = Box::pin(builder.handshake::<MemIo, Bytes>(io.clone()));
    Self { io, handshake: Some(handshake), conn: None, conn_flag: Flag::raised(), exchanges: BTreeMap::new(), next_id: 1, shutting_down: false, closed: false }
  }

  fn drive(&mut self, out: &mut Output) {
    for _ in 0..MAX_ROUNDS {
      let mut progressed = false;
      if self.conn_flag.take() {
        progressed |= self.poll_conn(out);
      }
      let woken: Vec<ExchangeId> = self.exchanges.iter().filter(|(_, ex)| ex.flag.take()).map(|(id, _)| *id).collect();
      for id in woken {
        self.poll_exchange(id, out);
        progressed = true;
      }
      let bytes = self.io.take_output();
      if !bytes.is_empty() {
        out.net.push(NetAction::Send(Bytes::from(bytes)));
        progressed = true;
      }
      let pending = self.conn_flag.is_raised() || self.exchanges.values().any(|ex| ex.flag.is_raised());
      if !progressed && !pending {
        break;
      }
    }
  }

  fn poll_conn(&mut self, out: &mut Output) -> bool {
    let waker = Waker::from(self.conn_flag.clone());
    let mut cx = Context::from_waker(&waker);
    if let Some(handshake) = self.handshake.as_mut() {
      match handshake.as_mut().poll(&mut cx) {
        Poll::Ready(Ok(mut conn)) => {
          if self.shutting_down {
            conn.graceful_shutdown();
          }
          self.conn = Some(conn);
          self.handshake = None;
        }
        Poll::Ready(Err(e)) => {
          self.handshake = None;
          self.end(Some(map_error(&e)), out);
          return true;
        }
        Poll::Pending => return false,
      }
    }
    let mut progressed = false;
    loop {
      let Some(conn) = self.conn.as_mut() else { return progressed };
      match conn.poll_accept(&mut cx) {
        Poll::Ready(Some(Ok((request, respond)))) => {
          progressed = true;
          let id = ExchangeId(self.next_id);
          self.next_id += 1;
          let (parts, body) = request.into_parts();
          let ended = body.is_end_stream();
          let protocol = parts.extensions.get::<::h2::ext::Protocol>().map(|p| p.as_str().to_owned());
          let mut head = RequestHead::new(parts.method, parts.uri, Version::HTTP_2, parts.headers);
          head.protocol = protocol;
          out.events.push((id, Event::Request(head)));
          if ended {
            out.events.push((id, Event::End));
          }
          let ex = Exchange { flag: Flag::raised(), body: (!ended).then_some(body), reading_trailers: false, respond: Some(respond), send: None, wants_capacity: false, answered: false };
          self.exchanges.insert(id, ex);
        }
        Poll::Ready(Some(Err(e))) => {
          self.end(Some(map_error(&e)), out);
          return true;
        }
        Poll::Ready(None) => {
          // h2 returns `None` once the connection is closed.
          let ids: Vec<ExchangeId> = self.exchanges.keys().copied().collect();
          for id in ids {
            self.poll_exchange(id, out);
          }
          self.end(None, out);
          return true;
        }
        Poll::Pending => return progressed,
      }
    }
  }

  fn end(&mut self, error: Option<Error>, out: &mut Output) {
    for (id, ex) in std::mem::take(&mut self.exchanges) {
      if !ex.answered || ex.body.is_some() {
        out.events.push((id, Event::Reset(error.clone().unwrap_or(Error::Closed))));
      }
    }
    if !self.closed {
      self.closed = true;
      self.conn = None;
      self.handshake = None;
      out.net.push(NetAction::Close);
      out.conn.push(ConnEvent::Closed(error));
    }
  }

  fn fail_exchange(&mut self, id: ExchangeId, e: Error, out: &mut Output) {
    self.exchanges.remove(&id);
    out.events.push((id, Event::Reset(e)));
  }

  fn poll_exchange(&mut self, id: ExchangeId, out: &mut Output) {
    let Some(ex) = self.exchanges.get_mut(&id) else { return };
    let waker = Waker::from(ex.flag.clone());
    let mut cx = Context::from_waker(&waker);

    if let Some(body) = ex.body.as_mut() {
      while !ex.reading_trailers {
        match body.poll_data(&mut cx) {
          Poll::Ready(Some(Ok(data))) if data.is_empty() => {}
          Poll::Ready(Some(Ok(data))) => out.events.push((id, Event::Data(data))),
          Poll::Ready(Some(Err(e))) => return self.fail_exchange(id, map_error(&e), out),
          Poll::Ready(None) => ex.reading_trailers = true,
          Poll::Pending => break,
        }
      }
      if ex.reading_trailers {
        match body.poll_trailers(&mut cx) {
          Poll::Ready(Ok(trailers)) => {
            if let Some(trailers) = trailers {
              out.events.push((id, Event::Trailers(trailers)));
            }
            out.events.push((id, Event::End));
            ex.body = None;
          }
          Poll::Ready(Err(e)) => return self.fail_exchange(id, map_error(&e), out),
          Poll::Pending => {}
        }
      }
    }

    let reset = match (ex.respond.as_mut(), ex.send.as_mut()) {
      (Some(respond), _) => respond.poll_reset(&mut cx),
      (None, Some(send)) => send.poll_reset(&mut cx),
      (None, None) => Poll::Pending,
    };
    if let Poll::Ready(result) = reset {
      let error = match result {
        Ok(reason) => Error::Reset(u32::from(reason)),
        Err(e) => map_error(&e),
      };
      return self.fail_exchange(id, error, out);
    }

    if ex.wants_capacity {
      if let Some(send) = ex.send.as_mut() {
        if let Poll::Ready(Some(Ok(n))) = send.poll_capacity(&mut cx) {
          if n > 0 {
            ex.wants_capacity = false;
            out.events.push((id, Event::Writable));
          }
        }
      }
    }

    if ex.answered && ex.body.is_none() {
      self.exchanges.remove(&id);
    }
  }
}

impl Default for Engine {
  fn default() -> Self {
    Self::new()
  }
}

fn map_error(e: &::h2::Error) -> Error {
  if e.is_reset() {
    Error::Reset(e.reason().map(u32::from).unwrap_or(0))
  } else if e.is_io() {
    Error::Closed
  } else if e.is_go_away() && e.reason() == Some(Reason::NO_ERROR) {
    Error::Closed
  } else {
    Error::Protocol(e.to_string())
  }
}

impl ServerEngine for Engine {
  fn on_input(&mut self, input: Input<'_>, _now: Instant, out: &mut Output) {
    let Input::Stream(input) = input else { return };
    if !input.is_empty() {
      self.io.push(input);
      input.clear();
      self.conn_flag.raise();
    }
    self.drive(out);
  }

  fn on_eof(&mut self, out: &mut Output) {
    self.io.set_eof();
    self.conn_flag.raise();
    self.drive(out);
    if !self.closed {
      self.end(Some(Error::Closed), out);
    }
  }

  fn respond(&mut self, id: ExchangeId, head: ResponseHead, end: bool, out: &mut Output) -> Result<(), Error> {
    let ex = self.exchanges.get_mut(&id).ok_or(Error::Closed)?;
    let respond = ex.respond.as_mut().ok_or_else(|| Error::Protocol("response already given".into()))?;
    let mut builder = http::Response::builder().status(head.status).version(Version::HTTP_2);
    if let Some(headers) = builder.headers_mut() {
      *headers = head.headers;
      for name in [CONNECTION, TRANSFER_ENCODING, UPGRADE] {
        headers.remove(name);
      }
      headers.remove("keep-alive");
      headers.remove("proxy-connection");
    }
    let response = builder.body(()).map_err(|e| Error::Protocol(e.to_string()))?;
    let send = respond.send_response(response, end).map_err(|e| map_error(&e))?;
    ex.respond = None;
    if end {
      ex.answered = true;
    } else {
      ex.send = Some(send);
    }
    ex.flag.raise();
    self.conn_flag.raise();
    self.drive(out);
    Ok(())
  }

  fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize {
    let Some(ex) = self.exchanges.get_mut(&id) else { return data.len() };
    let Some(send) = ex.send.as_mut() else { return if ex.answered { data.len() } else { 0 } };
    if data.is_empty() {
      if end {
        let _ = send.send_data(Bytes::new(), true);
        ex.send = None;
        ex.answered = true;
        ex.flag.raise();
      }
      self.conn_flag.raise();
      self.drive(out);
      return 0;
    }
    send.reserve_capacity(data.len());
    if send.capacity() == 0 {
      self.conn_flag.raise();
      self.drive(out);
    }
    let Some(ex) = self.exchanges.get_mut(&id) else { return data.len() };
    let Some(send) = ex.send.as_mut() else { return data.len() };
    let n = send.capacity().min(data.len());
    if n == 0 {
      ex.wants_capacity = true;
      ex.flag.raise();
      return 0;
    }
    let last = end && n == data.len();
    if send.send_data(data.slice(..n), last).is_err() {
      return data.len();
    }
    if last {
      ex.send = None;
      ex.answered = true;
      ex.flag.raise();
    } else if n < data.len() {
      ex.wants_capacity = true;
      ex.flag.raise();
    }
    self.conn_flag.raise();
    self.drive(out);
    n
  }

  fn consumed(&mut self, id: ExchangeId, n: usize, out: &mut Output) {
    if let Some(body) = self.exchanges.get_mut(&id).and_then(|ex| ex.body.as_mut()) {
      let _ = body.flow_control().release_capacity(n);
      self.conn_flag.raise();
      self.drive(out);
    }
  }

  fn reset(&mut self, id: ExchangeId, out: &mut Output) {
    if let Some(mut ex) = self.exchanges.remove(&id) {
      if let Some(respond) = ex.respond.as_mut() {
        respond.send_reset(Reason::CANCEL);
      } else if let Some(send) = ex.send.as_mut() {
        send.send_reset(Reason::CANCEL);
      }
      drop(ex);
      self.conn_flag.raise();
      self.drive(out);
    }
  }

  fn shutdown(&mut self, out: &mut Output) {
    if self.shutting_down {
      return;
    }
    self.shutting_down = true;
    if let Some(conn) = self.conn.as_mut() {
      conn.graceful_shutdown();
    }
    self.conn_flag.raise();
    self.drive(out);
  }

  fn close(&mut self, out: &mut Output) {
    if let Some(conn) = self.conn.as_mut() {
      conn.abrupt_shutdown(Reason::NO_ERROR);
      self.conn_flag.raise();
      self.drive(out);
    }
    self.end(None, out);
  }

  fn on_tick(&mut self, _now: Instant, _out: &mut Output) {}

  fn next_deadline(&self) -> Option<Instant> {
    None
  }

  fn open_exchanges(&self) -> usize {
    self.exchanges.len()
  }
}
