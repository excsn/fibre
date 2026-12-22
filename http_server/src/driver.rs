//! Connection drivers: one task per TCP connection and one per UDP socket move bytes between the socket and an engine and hand each request to the handler.
//!
//! Handlers run as their own tasks and reach the driver through one command channel per connection. A response body goes to the engine as fast as the engine takes it. A streamed body's sender waits until its last chunk was taken.

use std::collections::{HashMap, VecDeque};
use std::io::ErrorKind;
use std::sync::Arc;
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use fibre::mpsc::{UnboundedAsyncReceiver, UnboundedAsyncSender};
use fibre::oneshot;
use fibre_http_core::engine::Input;
use fibre_http_core::io::{Io, Writer};
use fibre_http_core::wait::{Interest, Registration};
use http::header::{CONTENT_LENGTH, TRANSFER_ENCODING};
use http::{HeaderValue, Method, StatusCode};

use crate::Error;
use crate::engine::{ConnEvent, Event, ExchangeId, NetAction, Output, ResponseHead, ServerEngine};
use crate::request::{BodyKind, Chunk, ConnInfo, Handler, Piece, Request, RequestBody};

const READ_CHUNK: usize = 16 * 1024;
/// Unparsed input past which the socket is left unread until the engine takes some.
const MAX_INPUT: usize = 256 * 1024;
/// Sealed output past which response bodies wait for the socket.
const MAX_WIRE: usize = 256 * 1024;

pub(crate) enum Command {
  Respond(ExchangeId, ResponseHead, BodyKind),
  Chunk(ExchangeId, Bytes, bool, Option<oneshot::Sender<bool>>),
  Consumed(ExchangeId, usize),
  /// The handler dropped the request body: what it never read counts as consumed. So does the rest as it arrives.
  Discard(ExchangeId),
  Reset(ExchangeId),
}

/// What the dispatcher needs from an engine to answer requests.
pub(crate) trait Answer {
  fn respond(&mut self, id: ExchangeId, head: ResponseHead, end: bool, out: &mut Output) -> Result<(), Error>;
  fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize;
  fn consumed(&mut self, id: ExchangeId, n: usize, out: &mut Output);
  fn reset(&mut self, id: ExchangeId, out: &mut Output);
}

impl Answer for Box<dyn ServerEngine + Send> {
  fn respond(&mut self, id: ExchangeId, head: ResponseHead, end: bool, out: &mut Output) -> Result<(), Error> {
    (**self).respond(id, head, end, out)
  }
  fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize {
    (**self).send_body(id, data, end, out)
  }
  fn consumed(&mut self, id: ExchangeId, n: usize, out: &mut Output) {
    (**self).consumed(id, n, out)
  }
  fn reset(&mut self, id: ExchangeId, out: &mut Output) {
    (**self).reset(id, out)
  }
}

#[cfg(feature = "http3")]
impl Answer for crate::h3::Endpoint {
  fn respond(&mut self, id: ExchangeId, head: ResponseHead, end: bool, out: &mut Output) -> Result<(), Error> {
    crate::h3::Endpoint::respond(self, id, head, end, out)
  }
  fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize {
    crate::h3::Endpoint::send_body(self, id, data, end, out)
  }
  fn consumed(&mut self, id: ExchangeId, n: usize, out: &mut Output) {
    crate::h3::Endpoint::consumed(self, id, n, out)
  }
  fn reset(&mut self, id: ExchangeId, out: &mut Output) {
    crate::h3::Endpoint::reset(self, id, out)
  }
}

struct Pending {
  data: Bytes,
  end: bool,
  ack: Option<oneshot::Sender<bool>>,
}

struct Exchange {
  body: Option<UnboundedAsyncSender<Piece>>,
  /// Request body bytes handed to the handler and those it reported read.
  delivered: usize,
  read: usize,
  method: Method,
  sending: VecDeque<Pending>,
  responded: bool,
  response_done: bool,
  request_done: bool,
}

/// Resets an exchange whose handler ended without answering, by panic or cancellation.
struct Unanswered {
  id: ExchangeId,
  cmd: Option<UnboundedAsyncSender<Command>>,
}

impl Drop for Unanswered {
  fn drop(&mut self) {
    if let Some(mut cmd) = self.cmd.take() {
      let _ = cmd.try_send(Command::Reset(self.id));
    }
  }
}

/// The exchanges of one connection or endpoint and the handler that answers them.
pub(crate) struct Dispatch<H> {
  handler: Arc<H>,
  cmd: UnboundedAsyncSender<Command>,
  exchanges: HashMap<ExchangeId, Exchange>,
}

impl<H: Handler> Dispatch<H> {
  pub(crate) fn new(handler: Arc<H>) -> (Self, UnboundedAsyncReceiver<Command>) {
    let (cmd, rx) = fibre::mpsc::unbounded_async();
    (Self { handler, cmd, exchanges: HashMap::new() }, rx)
  }

  pub(crate) fn is_idle(&self) -> bool {
    self.exchanges.is_empty()
  }

  /// Handles the events in `out` and every event the engine raises while they are handled.
  pub(crate) fn events<E: Answer>(&mut self, engine: &mut E, out: &mut Output, info: &mut dyn FnMut(&E, ExchangeId) -> Arc<ConnInfo>, room: bool) {
    while !out.events.is_empty() {
      for (id, event) in std::mem::take(&mut out.events) {
        match event {
          Event::Request(head) => {
            let conn = info(engine, id);
            self.spawn(id, head, conn);
          }
          Event::Data(data) => {
            let n = data.len();
            let taken = match self.exchanges.get_mut(&id) {
              Some(ex) => {
                let sent = ex.body.as_mut().is_some_and(|tx| tx.try_send(Piece::Data(data)).is_ok());
                if sent {
                  ex.delivered += n;
                }
                sent
              }
              None => false,
            };
            if !taken {
              engine.consumed(id, n, out);
            }
          }
          Event::Trailers(trailers) => {
            if let Some(tx) = self.exchanges.get_mut(&id).and_then(|ex| ex.body.as_mut()) {
              let _ = tx.try_send(Piece::Trailers(trailers));
            }
          }
          Event::End => {
            if let Some(ex) = self.exchanges.get_mut(&id) {
              if let Some(mut tx) = ex.body.take() {
                let _ = tx.try_send(Piece::End);
              }
              ex.request_done = true;
            }
            self.retire(id);
          }
          Event::Reset(e) => {
            if let Some(mut ex) = self.exchanges.remove(&id) {
              if let Some(mut tx) = ex.body.take() {
                let _ = tx.try_send(Piece::Failed(e));
              }
              for p in ex.sending.drain(..) {
                if let Some(ack) = p.ack {
                  let _ = ack.send(false);
                }
              }
            }
          }
          Event::Writable => {
            if room {
              self.flush(id, engine, out);
            }
          }
        }
      }
    }
  }

  fn spawn(&mut self, id: ExchangeId, head: crate::engine::RequestHead, conn: Arc<ConnInfo>) {
    let (tx, rx) = fibre::mpsc::unbounded_async();
    let method = head.method.clone();
    self.exchanges.insert(id, Exchange { body: Some(tx), delivered: 0, read: 0, method, sending: VecDeque::new(), responded: false, response_done: false, request_done: false });
    let request = Request { head, body: RequestBody::new(id, rx, self.cmd.clone()), conn };
    let handler = self.handler.clone();
    let mut guard = Unanswered { id, cmd: Some(self.cmd.clone()) };
    tokio::spawn(async move {
      let response = handler.call(request).await;
      if let Some(mut cmd) = guard.cmd.take() {
        let _ = cmd.try_send(Command::Respond(id, response.head, response.body.0));
      }
    });
  }

  fn retire(&mut self, id: ExchangeId) {
    if self.exchanges.get(&id).is_some_and(|ex| ex.request_done && ex.response_done) {
      self.exchanges.remove(&id);
    }
  }

  pub(crate) fn command<E: Answer>(&mut self, cmd: Command, engine: &mut E, out: &mut Output, room: bool) {
    match cmd {
      Command::Respond(id, mut head, body) => {
        let Some(ex) = self.exchanges.get_mut(&id) else { return };
        if ex.responded {
          return;
        }
        ex.responded = true;
        let head_only = ex.method == Method::HEAD;
        let body = if head_only {
          if let BodyKind::Full(b) = &body {
            if body_allowed(head.status) && !head.headers.contains_key(CONTENT_LENGTH) && !head.headers.contains_key(TRANSFER_ENCODING) {
              head.headers.insert(CONTENT_LENGTH, HeaderValue::from(b.len()));
            }
          }
          BodyKind::Empty
        } else {
          body
        };
        match body {
          BodyKind::Empty => {
            if body_allowed(head.status) && !head_only && !head.headers.contains_key(CONTENT_LENGTH) && !head.headers.contains_key(TRANSFER_ENCODING) {
              head.headers.insert(CONTENT_LENGTH, HeaderValue::from(0));
            }
            ex.response_done = true;
            if engine.respond(id, head, true, out).is_err() {
              engine.reset(id, out);
            }
            self.retire(id);
          }
          BodyKind::Full(data) => {
            if body_allowed(head.status) && !head.headers.contains_key(CONTENT_LENGTH) && !head.headers.contains_key(TRANSFER_ENCODING) {
              head.headers.insert(CONTENT_LENGTH, HeaderValue::from(data.len()));
            }
            let end = data.is_empty();
            if engine.respond(id, head, end, out).is_err() {
              engine.reset(id, out);
              return;
            }
            if end {
              ex.response_done = true;
              self.retire(id);
            } else {
              ex.sending.push_back(Pending { data, end: true, ack: None });
              if room {
                self.flush(id, engine, out);
              }
            }
          }
          BodyKind::Stream(rx) => {
            if engine.respond(id, head, false, out).is_err() {
              engine.reset(id, out);
              return;
            }
            let mut cmd = self.cmd.clone();
            tokio::spawn(async move {
              loop {
                match rx.recv().await {
                  Ok(Chunk::Data(data)) if data.is_empty() => {}
                  Ok(Chunk::Data(data)) => {
                    let (ack, mut done) = oneshot::oneshot();
                    if cmd.try_send(Command::Chunk(id, data, false, Some(ack))).is_err() {
                      return;
                    }
                    if !matches!(done.recv().await, Ok(true)) {
                      return;
                    }
                  }
                  Ok(Chunk::Abort) => {
                    let _ = cmd.try_send(Command::Reset(id));
                    return;
                  }
                  Err(_) => {
                    let _ = cmd.try_send(Command::Chunk(id, Bytes::new(), true, None));
                    return;
                  }
                }
              }
            });
          }
        }
      }
      Command::Chunk(id, data, end, ack) => {
        let Some(ex) = self.exchanges.get_mut(&id) else {
          if let Some(ack) = ack {
            let _ = ack.send(false);
          }
          return;
        };
        ex.sending.push_back(Pending { data, end, ack });
        if room {
          self.flush(id, engine, out);
        }
      }
      Command::Consumed(id, n) => {
        if let Some(ex) = self.exchanges.get_mut(&id) {
          ex.read += n;
        }
        engine.consumed(id, n, out);
      }
      Command::Discard(id) => {
        let Some(ex) = self.exchanges.get_mut(&id) else { return };
        ex.body = None;
        let unread = ex.delivered.saturating_sub(ex.read);
        ex.read = ex.delivered;
        if unread > 0 {
          engine.consumed(id, unread, out);
        }
      }
      Command::Reset(id) => {
        if let Some(mut ex) = self.exchanges.remove(&id) {
          for p in ex.sending.drain(..) {
            if let Some(ack) = p.ack {
              let _ = ack.send(false);
            }
          }
          engine.reset(id, out);
        }
      }
    }
  }

  /// Offers queued response body to the engine until it takes less than offered.
  fn flush<E: Answer>(&mut self, id: ExchangeId, engine: &mut E, out: &mut Output) {
    loop {
      let Some(ex) = self.exchanges.get_mut(&id) else { return };
      let Some(front) = ex.sending.front_mut() else { return };
      let len = front.data.len();
      let n = engine.send_body(id, front.data.clone(), front.end, out);
      let Some(ex) = self.exchanges.get_mut(&id) else { return };
      let Some(front) = ex.sending.front_mut() else { return };
      if n >= len && (len > 0 || front.end) {
        let p = ex.sending.pop_front().expect("front exists");
        if let Some(ack) = p.ack {
          let _ = ack.send(true);
        }
        if p.end {
          ex.response_done = true;
          self.retire(id);
          return;
        }
      } else {
        front.data = front.data.slice(n..);
        return;
      }
    }
  }

  pub(crate) fn has_queued(&self) -> bool {
    self.exchanges.values().any(|ex| !ex.sending.is_empty())
  }

  /// Offers queued response body for every exchange.
  pub(crate) fn flush_all<E: Answer>(&mut self, engine: &mut E, out: &mut Output) {
    let ids: Vec<ExchangeId> = self.exchanges.iter().filter(|(_, ex)| !ex.sending.is_empty()).map(|(id, _)| *id).collect();
    for id in ids {
      self.flush(id, engine, out);
    }
  }

  /// Fails every exchange: the connection is gone.
  pub(crate) fn abandon(&mut self, error: Error) {
    for (_, mut ex) in self.exchanges.drain() {
      if let Some(mut tx) = ex.body.take() {
        let _ = tx.try_send(Piece::Failed(error.clone()));
      }
      for p in ex.sending.drain(..) {
        if let Some(ack) = p.ack {
          let _ = ack.send(false);
        }
      }
    }
  }
}

fn body_allowed(status: StatusCode) -> bool {
  !(status.is_informational() || status == StatusCode::NO_CONTENT || status == StatusCode::NOT_MODIFIED)
}

pub(crate) struct StreamConfig {
  pub idle_timeout: Option<Duration>,
}

/// Runs one TCP connection, TLS done, until it closes.
pub(crate) async fn run_stream<H: Handler>(
  mut engine: Box<dyn ServerEngine + Send>,
  mut io: Io,
  reg: Registration,
  info: Arc<ConnInfo>,
  handler: Arc<H>,
  mut shutdown: tokio::sync::watch::Receiver<bool>,
  config: StreamConfig,
) {
  let fd = io.fd();
  let writer = match io.writer() {
    Ok(w) => w,
    Err(_) => return,
  };
  let (mut dispatch, mut cmd_rx) = Dispatch::new(handler);
  let mut out = Output::default();
  let mut input = BytesMut::new();
  let mut read_buf = vec![0u8; READ_CHUNK];
  let mut pending = BytesMut::new();
  let mut wire = BytesMut::new();
  let mut closed = false;
  let mut eof = false;
  let mut eof_told = false;
  let mut shutting = false;
  let mut last_active = Instant::now();
  let mut error = None;
  let mut info_of = |_: &Box<dyn ServerEngine + Send>, _: ExchangeId| info.clone();

  loop {
    let now = Instant::now();
    if !shutting && *shutdown.borrow() {
      shutting = true;
      engine.shutdown(&mut out);
    }

    let mut read_blocked = false;
    if !eof && !closed && input.len() < MAX_INPUT {
      loop {
        match io.read(&mut read_buf) {
          Ok(0) => {
            eof = true;
            break;
          }
          Ok(n) => {
            input.extend_from_slice(&read_buf[..n]);
            last_active = now;
            if input.len() >= MAX_INPUT {
              break;
            }
          }
          Err(e) if e.kind() == ErrorKind::WouldBlock => {
            read_blocked = true;
            break;
          }
          Err(e) if e.kind() == ErrorKind::Interrupted => {}
          // A client that ends TLS without a close_notify still gets its answer.
          Err(e) if e.kind() == ErrorKind::UnexpectedEof => {
            eof = true;
            break;
          }
          Err(e) => {
            error = Some(Error::from(e));
            engine.close(&mut out);
            break;
          }
        }
      }
    }
    engine.on_input(Input::Stream(&mut input), now, &mut out);
    if eof && !eof_told {
      eof_told = true;
      engine.on_eof(&mut out);
    }

    let room = wire.len() + pending.len() < MAX_WIRE;
    dispatch.events(&mut engine, &mut out, &mut info_of, room);
    while let Ok(cmd) = cmd_rx.try_recv() {
      last_active = now;
      dispatch.command(cmd, &mut engine, &mut out, room);
      dispatch.events(&mut engine, &mut out, &mut info_of, room);
    }
    if engine.next_deadline().is_some_and(|d| d <= now) {
      engine.on_tick(now, &mut out);
      dispatch.events(&mut engine, &mut out, &mut info_of, room);
    }
    engine.on_input(Input::Stream(&mut input), now, &mut out);
    dispatch.events(&mut engine, &mut out, &mut info_of, room);

    for action in std::mem::take(&mut out.net) {
      match action {
        NetAction::Send(b) => pending.extend_from_slice(&b),
        NetAction::Close => closed = true,
        _ => {}
      }
    }
    for event in std::mem::take(&mut out.conn) {
      let ConnEvent::Closed(e) = event;
      closed = true;
      if error.is_none() {
        error = e;
      }
    }

    if !pending.is_empty() {
      if let Err(e) = io.seal(&mut pending, &mut wire) {
        error.get_or_insert(Error::from(e));
        break;
      }
    }
    let write_blocked = match write_some(&writer, &mut wire) {
      Ok(blocked) => blocked,
      Err(e) => {
        error.get_or_insert(Error::from(e));
        break;
      }
    };
    if wire.len() < MAX_WIRE && dispatch.has_queued() {
      dispatch.flush_all(&mut engine, &mut out);
      dispatch.events(&mut engine, &mut out, &mut info_of, true);
      if !out.net.is_empty() || !out.conn.is_empty() {
        continue;
      }
    }
    if closed && wire.is_empty() {
      break;
    }
    if !out.net.is_empty() || !out.conn.is_empty() {
      continue;
    }
    // A read that stopped at MAX_INPUT left bytes in the socket. The edge that announced them is spent.
    if !read_blocked && !eof && !closed && input.len() < MAX_INPUT {
      continue;
    }

    let idle_deadline = match config.idle_timeout {
      Some(t) if !shutting && engine.open_exchanges() == 0 && dispatch.is_idle() => Some(last_active + t),
      _ => None,
    };
    if idle_deadline.is_some_and(|d| d <= now) {
      shutting = true;
      engine.shutdown(&mut out);
      continue;
    }
    let deadline = [engine.next_deadline(), idle_deadline].into_iter().flatten().min();
    let want_read = read_blocked && !eof && !closed;
    let want_write = write_blocked && !wire.is_empty();
    tokio::select! {
      ready = reg.wait(fd, Interest { read: want_read, write: want_write }, None), if want_read || want_write => {
        if let Err(e) = ready {
          error.get_or_insert(Error::from(e));
          break;
        }
      }
      cmd = cmd_rx.recv() => {
        if let Ok(cmd) = cmd {
          last_active = Instant::now();
          let room = wire.len() + pending.len() < MAX_WIRE;
          dispatch.command(cmd, &mut engine, &mut out, room);
          dispatch.events(&mut engine, &mut out, &mut info_of, room);
        }
      }
      _ = tokio::time::sleep_until(deadline.unwrap_or(now).into()), if deadline.is_some() => {}
      _ = shutdown.changed(), if !shutting => {}
    }
  }
  dispatch.abandon(error.unwrap_or(Error::Closed));
  drop(reg);
  drop(io);
}

/// Writes until the socket would block or `wire` is empty. Returns whether it would block.
fn write_some(writer: &Writer, wire: &mut BytesMut) -> std::io::Result<bool> {
  while !wire.is_empty() {
    match writer.write(wire) {
      Ok(0) => return Err(ErrorKind::WriteZero.into()),
      Ok(n) => {
        let _ = wire.split_to(n);
      }
      Err(e) if e.kind() == ErrorKind::WouldBlock => return Ok(true),
      Err(e) if e.kind() == ErrorKind::Interrupted => {}
      Err(e) => return Err(e),
    }
  }
  Ok(false)
}
