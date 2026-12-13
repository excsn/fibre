//! HTTP/3 server endpoint over quinn-proto, which is QUIC with no I/O and no clock.
//!
//! One endpoint serves every QUIC connection that arrives on one UDP socket. Datagrams go in with their source through [`Endpoint::on_datagram`] and come out with their destination from [`Endpoint::take_transmits`]. Exchange ids are unique across the endpoint, so `respond`, `send_body` and the rest take an id alone.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Instant;

use bytes::{Buf, Bytes, BytesMut};
use fibre_http_core::h3::{
  FRAME_DATA, FRAME_GOAWAY, FRAME_HEADERS, H3_GENERAL_PROTOCOL_ERROR, H3_NO_ERROR, H3_REQUEST_CANCELLED, H3_REQUEST_REJECTED, NOT_ON_A_REQUEST, SETTINGS_ENABLE_CONNECT_PROTOCOL, STREAM_CONTROL, control_stream_preface_with, frame, frame_header, get_varint,
  put_frame_header, put_varint, qpack,
};
use http::header::{CONNECTION, TRANSFER_ENCODING, UPGRADE};
use http::uri::{Authority, Scheme};
use http::{HeaderMap, HeaderName, HeaderValue, Method, Uri, Version};
use quinn_proto::{ConnectionError, ConnectionHandle, DatagramEvent, Dir, EndpointConfig, Event as QuicEvent, ReadError, ServerConfig, StreamEvent, StreamId, VarInt, WriteError};

use crate::Error;
use crate::engine::{ConnEvent, Event, ExchangeId, NetAction, Output, RequestHead, ResponseHead};

/// Request bytes read from a stream and not yet consumed by the handler. Past this the stream is not read, so QUIC flow control holds the client back.
const RECV_WINDOW: usize = 1024 * 1024;
/// The most of one `send_body` call taken at once.
const SEND_CHUNK: usize = 256 * 1024;
/// How long a connection going away waits for the client to acknowledge its last responses before it closes anyway. A client that does not read its socket while idle may never send the acknowledgement.
const ACK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

struct Exchange {
  conn: ConnectionHandle,
  stream: StreamId,
  input: BytesMut,
  /// Bytes left in the DATA frame being read.
  data_left: u64,
  /// The request head has arrived.
  head: bool,
  /// The request has been read to its end.
  request_done: bool,
  unconsumed: usize,
  /// The stream was left unread because `unconsumed` reached `RECV_WINDOW`.
  paused: bool,
  /// Response frames quinn-proto has not taken yet.
  out: BytesMut,
  responded: bool,
  /// Finish the send side once `out` is empty.
  finish: bool,
  /// The send side is finished or was stopped: the response is over.
  answered: bool,
  wants_writable: bool,
}

enum Uni {
  Unknown(BytesMut),
  Control,
  Discard,
}

struct Conn {
  conn: quinn_proto::Connection,
  control: Option<(StreamId, BytesMut)>,
  uni: HashMap<StreamId, Uni>,
  streams: HashMap<StreamId, ExchangeId>,
  /// Streams whose response is finished but not yet acknowledged by the client. Closing the connection before then would lose it.
  unacked: std::collections::HashSet<StreamId>,
  /// The id after the last request stream accepted, which a GOAWAY carries.
  next_stream: u64,
  going_away: bool,
  /// When the last exchange of a connection going away ended.
  drained_at: Option<Instant>,
  closing: bool,
  presented: Option<crate::tls::Presented>,
  established: bool,
}

/// Where an exchange's connection comes from.
#[derive(Debug, Clone)]
pub struct Origin {
  pub remote: SocketAddr,
  /// The server name the client sent (SNI).
  pub server_name: Option<String>,
}

pub struct Endpoint {
  endpoint: quinn_proto::Endpoint,
  conns: HashMap<ConnectionHandle, Conn>,
  exchanges: HashMap<ExchangeId, Exchange>,
  next_id: u64,
  buf: Vec<u8>,
  transmits: VecDeque<(SocketAddr, Bytes)>,
  shutting_down: bool,
  closed: bool,
  per_connection: Option<crate::tls::QuicTls>,
  on_handshake_failure: Option<crate::tls::HandshakeObserver>,
}

impl Endpoint {
  /// An endpoint that accepts connections with `config`, whose TLS configuration offers `h3` as its only ALPN protocol.
  pub fn new(config: ServerConfig) -> Self {
    let endpoint = quinn_proto::Endpoint::new(Arc::new(EndpointConfig::default()), Some(Arc::new(config)), true, None);
    Self {
      endpoint,
      conns: HashMap::new(),
      exchanges: HashMap::new(),
      next_id: 1,
      buf: Vec::with_capacity(1500),
      transmits: VecDeque::new(),
      shutting_down: false,
      closed: false,
      per_connection: None,
      on_handshake_failure: None,
    }
  }

  /// An endpoint that gives each connection its own copy of `tls`, so the identity its handshake presented is known.
  pub(crate) fn per_connection(tls: crate::tls::QuicTls, on_handshake_failure: Option<crate::tls::HandshakeObserver>) -> Self {
    let mut endpoint = Self::new(tls.quic.clone());
    endpoint.per_connection = Some(tls);
    endpoint.on_handshake_failure = on_handshake_failure;
    endpoint
  }

  /// The certificate names the connection of an exchange presented. Empty for an endpoint built with [`Endpoint::new`].
  pub(crate) fn cert_names(&self, id: ExchangeId) -> Arc<[String]> {
    let presented = self.exchanges.get(&id).and_then(|ex| self.conns.get(&ex.conn)).and_then(|c| c.presented.as_ref());
    presented.map(|p| p.names()).unwrap_or_else(|| Arc::from(Vec::new()))
  }

  /// Hands the endpoint one datagram from `from`.
  pub fn on_datagram(&mut self, now: Instant, from: SocketAddr, data: BytesMut, out: &mut Output) {
    if self.closed {
      return;
    }
    self.buf.clear();
    match self.endpoint.handle(now, from, None, None, data, &mut self.buf) {
      Some(DatagramEvent::ConnectionEvent(handle, event)) => {
        if let Some(c) = self.conns.get_mut(&handle) {
          c.conn.handle_event(event);
          self.process(handle, now, out);
        }
      }
      Some(DatagramEvent::NewConnection(incoming)) => {
        if self.shutting_down {
          let t = self.endpoint.refuse(incoming, &mut self.buf);
          self.transmits.push_back((t.destination, Bytes::copy_from_slice(&self.buf[..t.size])));
          return;
        }
        let (config, presented) = match self.per_connection.as_ref().map(|t| t.for_connection()).transpose() {
          Ok(Some((config, presented))) => (Some(config), Some(presented)),
          Ok(None) => (None, None),
          Err(_) => {
            let t = self.endpoint.refuse(incoming, &mut self.buf);
            self.transmits.push_back((t.destination, Bytes::copy_from_slice(&self.buf[..t.size])));
            return;
          }
        };
        match self.endpoint.accept(incoming, now, &mut self.buf, config) {
          Ok((handle, conn)) => {
            self.conns.insert(handle, Conn { conn, control: None, uni: HashMap::new(), streams: HashMap::new(), unacked: Default::default(), next_stream: 0, going_away: false, drained_at: None, closing: false, presented, established: false });
            self.process(handle, now, out);
          }
          Err(e) => {
            if let Some(t) = e.response {
              self.transmits.push_back((t.destination, Bytes::copy_from_slice(&self.buf[..t.size])));
            }
          }
        }
      }
      Some(DatagramEvent::Response(t)) => self.transmits.push_back((t.destination, Bytes::copy_from_slice(&self.buf[..t.size]))),
      None => {}
    }
    self.check_closed(out);
  }

  /// Datagrams to send, each with its destination.
  pub fn take_transmits(&mut self) -> VecDeque<(SocketAddr, Bytes)> {
    std::mem::take(&mut self.transmits)
  }

  /// The connection an exchange arrived on.
  pub fn origin(&self, id: ExchangeId) -> Option<Origin> {
    let ex = self.exchanges.get(&id)?;
    let c = self.conns.get(&ex.conn)?;
    let server_name = c.conn.crypto_session().handshake_data().and_then(|d| d.downcast::<quinn_proto::crypto::rustls::HandshakeData>().ok()).and_then(|d| d.server_name);
    Some(Origin { remote: c.conn.remote_address(), server_name })
  }

  /// Connections open, including those draining.
  pub fn connections(&self) -> usize {
    self.conns.len()
  }

  fn process(&mut self, handle: ConnectionHandle, now: Instant, out: &mut Output) {
    loop {
      self.endpoint_events(handle);
      let Some(c) = self.conns.get_mut(&handle) else { return };
      let Some(event) = c.conn.poll() else { break };
      match event {
        QuicEvent::Connected => {
          c.established = true;
          self.open_control(handle)
        }
        QuicEvent::ConnectionLost { reason } => {
          if !c.established
            && !self.shutting_down
            && let Some(observer) = &self.on_handshake_failure
          {
            let server_name = c.presented.as_ref().and_then(|p| p.server_name());
            let timed_out = matches!(reason, ConnectionError::TimedOut);
            observer(&crate::tls::HandshakeFailure { peer: c.conn.remote_address(), server_name, timed_out, quic: true });
          }
          self.lost(handle, map_lost(&reason), out)
        }
        QuicEvent::Stream(StreamEvent::Opened { dir: Dir::Uni }) => {
          let mut opened = Vec::new();
          while let Some(stream) = c.conn.streams().accept(Dir::Uni) {
            c.uni.insert(stream, Uni::Unknown(BytesMut::new()));
            opened.push(stream);
          }
          for stream in opened {
            self.read_uni(handle, stream);
          }
        }
        QuicEvent::Stream(StreamEvent::Opened { dir: Dir::Bi }) => self.accept_requests(handle, out),
        QuicEvent::Stream(StreamEvent::Readable { id: stream }) => match c.streams.get(&stream).copied() {
          Some(id) => self.read_exchange(id, out),
          None => self.read_uni(handle, stream),
        },
        QuicEvent::Stream(StreamEvent::Writable { id: stream }) => match c.streams.get(&stream).copied() {
          Some(id) => self.write_exchange(id, out),
          None => write_control(c),
        },
        QuicEvent::Stream(StreamEvent::Finished { id: stream }) => {
          c.unacked.remove(&stream);
        }
        QuicEvent::Stream(StreamEvent::Stopped { id: stream, error_code }) => {
          c.unacked.remove(&stream);
          let Some(id) = c.streams.get(&stream).copied() else { continue };
          let Some(ex) = self.exchanges.get_mut(&id) else { continue };
          ex.out.clear();
          ex.finish = false;
          ex.answered = true;
          if ex.request_done {
            self.retire(id);
          } else {
            self.fail(id, Error::Reset(error_code.into_inner() as u32), out);
          }
        }
        _ => {}
      }
    }
    self.settle(handle, now);
    self.transmit(handle, now);
  }

  fn endpoint_events(&mut self, handle: ConnectionHandle) {
    let Some(c) = self.conns.get_mut(&handle) else { return };
    while let Some(event) = c.conn.poll_endpoint_events() {
      if let Some(reply) = self.endpoint.handle_event(handle, event) {
        c.conn.handle_event(reply);
      }
    }
  }

  fn transmit(&mut self, handle: ConnectionHandle, now: Instant) {
    loop {
      self.endpoint_events(handle);
      let Some(c) = self.conns.get_mut(&handle) else { return };
      self.buf.clear();
      let Some(t) = c.conn.poll_transmit(now, 1, &mut self.buf) else { break };
      self.transmits.push_back((t.destination, Bytes::copy_from_slice(&self.buf[..t.size])));
    }
    if self.conns.get(&handle).is_some_and(|c| c.conn.is_drained()) {
      self.conns.remove(&handle);
    }
  }

  /// Closes a connection that is going away once its last exchange is over.
  fn settle(&mut self, handle: ConnectionHandle, now: Instant) {
    let Some(c) = self.conns.get_mut(&handle) else { return };
    if !c.going_away || c.closing || !c.streams.is_empty() {
      return;
    }
    let since = *c.drained_at.get_or_insert(now);
    if c.unacked.is_empty() || now >= since + ACK_WAIT {
      c.closing = true;
      c.conn.close(now, code(H3_NO_ERROR), Bytes::new());
    }
  }

  fn open_control(&mut self, handle: ConnectionHandle) {
    let Some(c) = self.conns.get_mut(&handle) else { return };
    let Some(stream) = c.conn.streams().open(Dir::Uni) else { return };
    c.control = Some((stream, BytesMut::from(&control_stream_preface_with(&[(SETTINGS_ENABLE_CONNECT_PROTOCOL, 1)])[..])));
    if self.shutting_down {
      go_away(c);
    }
    write_control(c);
  }

  fn accept_requests(&mut self, handle: ConnectionHandle, out: &mut Output) {
    let mut accepted = Vec::new();
    {
      let Some(c) = self.conns.get_mut(&handle) else { return };
      while let Some(stream) = c.conn.streams().accept(Dir::Bi) {
        let n = VarInt::from(stream).into_inner();
        if c.going_away {
          let _ = c.conn.recv_stream(stream).stop(code(H3_REQUEST_REJECTED));
          let _ = c.conn.send_stream(stream).reset(code(H3_REQUEST_REJECTED));
          continue;
        }
        c.next_stream = c.next_stream.max(n + 4);
        let id = ExchangeId(self.next_id);
        self.next_id += 1;
        c.streams.insert(stream, id);
        accepted.push((id, stream));
      }
    }
    for (id, stream) in accepted {
      let ex = Exchange {
        conn: handle,
        stream,
        input: BytesMut::new(),
        data_left: 0,
        head: false,
        request_done: false,
        unconsumed: 0,
        paused: false,
        out: BytesMut::new(),
        responded: false,
        finish: false,
        answered: false,
        wants_writable: false,
      };
      self.exchanges.insert(id, ex);
      self.read_exchange(id, out);
    }
  }

  fn read_exchange(&mut self, id: ExchangeId, out: &mut Output) {
    let Some(ex) = self.exchanges.get_mut(&id) else { return };
    if ex.request_done {
      return;
    }
    let Some(c) = self.conns.get_mut(&ex.conn) else { return };
    let mut fin = false;
    let mut reset = None;
    {
      let mut recv = c.conn.recv_stream(ex.stream);
      if let Ok(mut chunks) = recv.read(true) {
        loop {
          let room = RECV_WINDOW.saturating_sub(ex.unconsumed + ex.input.len());
          if room == 0 {
            ex.paused = true;
            break;
          }
          match chunks.next(room) {
            Ok(Some(chunk)) => ex.input.extend_from_slice(&chunk.bytes),
            Ok(None) => {
              fin = true;
              break;
            }
            Err(ReadError::Blocked) => break,
            Err(ReadError::Reset(code)) => {
              reset = Some(code.into_inner());
              break;
            }
          }
        }
        let _ = chunks.finalize();
      }
    }
    if let Some(code) = reset {
      return self.fail(id, Error::Reset(code as u32), out);
    }
    if let Err(e) = self.frames(id, out) {
      return self.reject(id, e, out);
    }
    if fin {
      let ex = &self.exchanges[&id];
      if !ex.head || !ex.input.is_empty() || ex.data_left > 0 {
        return self.reject(id, Error::Protocol("the request ended inside a frame or before its head".into()), out);
      }
      let ex = self.exchanges.get_mut(&id).expect("exchange is open");
      ex.request_done = true;
      out.events.push((id, Event::End));
      if ex.answered {
        self.retire(id);
      }
    }
  }

  /// Turns the complete frames in an exchange's input into events.
  fn frames(&mut self, id: ExchangeId, out: &mut Output) -> Result<(), Error> {
    let ex = self.exchanges.get_mut(&id).expect("exchange is open");
    loop {
      if ex.data_left > 0 {
        let take = (ex.input.len() as u64).min(ex.data_left) as usize;
        if take == 0 {
          return Ok(());
        }
        ex.data_left -= take as u64;
        ex.unconsumed += take;
        out.events.push((id, Event::Data(ex.input.split_to(take).freeze())));
        continue;
      }
      let Some((kind, len, header)) = frame_header(&ex.input) else { return Ok(()) };
      if kind == FRAME_DATA {
        if !ex.head {
          return Err(Error::Protocol("DATA before the request head".into()));
        }
        ex.input.advance(header);
        ex.data_left = len;
        continue;
      }
      if NOT_ON_A_REQUEST.contains(&kind) {
        return Err(Error::Protocol(format!("frame type {kind:#x} on a request stream")));
      }
      if ((ex.input.len() - header) as u64) < len {
        return Ok(());
      }
      let payload = ex.input.split_to(header + len as usize).split_off(header);
      if kind != FRAME_HEADERS {
        continue;
      }
      let fields = qpack::decode(&payload).map_err(|e| Error::Protocol(e.0.into()))?;
      if ex.head {
        let mut trailers = HeaderMap::new();
        for (n, v) in fields {
          if n.first() == Some(&b':') {
            return Err(Error::Protocol("pseudo-header in trailers".into()));
          }
          trailers.append(header_name(&n)?, header_value(&v)?);
        }
        out.events.push((id, Event::Trailers(trailers)));
        continue;
      }
      ex.head = true;
      out.events.push((id, Event::Request(request_head(fields)?)));
    }
  }

  /// Reads a stream the client opened toward us. Its first varint names its type: the control stream is kept and read to its end, others are discarded.
  fn read_uni(&mut self, handle: ConnectionHandle, stream: StreamId) {
    let Some(c) = self.conns.get_mut(&handle) else { return };
    let mut data = BytesMut::new();
    {
      let mut recv = c.conn.recv_stream(stream);
      if let Ok(mut chunks) = recv.read(true) {
        while let Ok(Some(chunk)) = chunks.next(usize::MAX) {
          data.extend_from_slice(&chunk.bytes);
        }
        let _ = chunks.finalize();
      }
    }
    let Some(state) = c.uni.get_mut(&stream) else { return };
    if let Uni::Unknown(buf) = state {
      buf.extend_from_slice(&data);
      let mut b = &buf[..];
      let Some(kind) = get_varint(&mut b) else { return };
      *state = if kind == STREAM_CONTROL { Uni::Control } else { Uni::Discard };
    }
  }

  fn write_exchange(&mut self, id: ExchangeId, out: &mut Output) {
    let Some(ex) = self.exchanges.get_mut(&id) else { return };
    let Some(c) = self.conns.get_mut(&ex.conn) else { return };
    let mut send = c.conn.send_stream(ex.stream);
    while !ex.out.is_empty() {
      match send.write(&ex.out) {
        Ok(n) => ex.out.advance(n),
        Err(WriteError::Blocked) => break,
        Err(_) => {
          ex.out.clear();
          ex.finish = false;
          ex.answered = true;
        }
      }
    }
    if ex.out.is_empty() {
      if ex.finish {
        if send.finish().is_ok() {
          c.unacked.insert(ex.stream);
        }
        ex.finish = false;
        ex.answered = true;
      }
      if ex.wants_writable {
        ex.wants_writable = false;
        out.events.push((id, Event::Writable));
      }
    }
    if ex.answered && ex.request_done {
      self.retire(id);
    }
  }

  /// Forgets a finished exchange.
  fn retire(&mut self, id: ExchangeId) {
    if let Some(ex) = self.exchanges.remove(&id) {
      if let Some(c) = self.conns.get_mut(&ex.conn) {
        c.streams.remove(&ex.stream);
      }
    }
  }

  /// Ends one exchange with `error` and cancels its stream.
  fn fail(&mut self, id: ExchangeId, error: Error, out: &mut Output) {
    if let Some(ex) = self.exchanges.remove(&id) {
      if let Some(c) = self.conns.get_mut(&ex.conn) {
        c.streams.remove(&ex.stream);
        let _ = c.conn.send_stream(ex.stream).reset(code(H3_REQUEST_CANCELLED));
        let _ = c.conn.recv_stream(ex.stream).stop(code(H3_REQUEST_CANCELLED));
      }
      out.events.push((id, Event::Reset(error)));
    }
  }

  /// Ends one exchange whose request broke the protocol.
  fn reject(&mut self, id: ExchangeId, error: Error, out: &mut Output) {
    if let Some(ex) = self.exchanges.remove(&id) {
      if let Some(c) = self.conns.get_mut(&ex.conn) {
        c.streams.remove(&ex.stream);
        let _ = c.conn.send_stream(ex.stream).reset(code(H3_GENERAL_PROTOCOL_ERROR));
        let _ = c.conn.recv_stream(ex.stream).stop(code(H3_GENERAL_PROTOCOL_ERROR));
      }
      if ex.head {
        out.events.push((id, Event::Reset(error)));
      }
    }
  }

  fn lost(&mut self, handle: ConnectionHandle, error: Error, out: &mut Output) {
    let ids: Vec<ExchangeId> = self.exchanges.iter().filter(|(_, ex)| ex.conn == handle).map(|(id, _)| *id).collect();
    for id in ids {
      if let Some(ex) = self.exchanges.remove(&id) {
        if ex.head && !(ex.answered && ex.request_done) {
          out.events.push((id, Event::Reset(error.clone())));
        }
      }
    }
    if let Some(c) = self.conns.get_mut(&handle) {
      c.streams.clear();
    }
  }

  fn after(&mut self, id: ExchangeId, out: &mut Output) {
    let handle = self.exchanges.get(&id).map(|ex| ex.conn);
    if let Some(handle) = handle {
      self.process(handle, Instant::now(), out);
    }
    self.check_closed(out);
  }

  fn check_closed(&mut self, out: &mut Output) {
    if self.shutting_down && !self.closed && self.conns.is_empty() {
      self.closed = true;
      out.net.push(NetAction::Close);
      out.conn.push(ConnEvent::Closed(None));
    }
  }

  pub fn respond(&mut self, id: ExchangeId, head: ResponseHead, end: bool, out: &mut Output) -> Result<(), Error> {
    let ex = self.exchanges.get_mut(&id).ok_or(Error::Closed)?;
    if ex.responded {
      return Err(Error::Protocol("response already given".into()));
    }
    ex.responded = true;
    ex.out.extend_from_slice(&response_frame(&head));
    if end {
      ex.finish = true;
    }
    self.write_exchange(id, out);
    self.after(id, out);
    Ok(())
  }

  pub fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize {
    let Some(ex) = self.exchanges.get_mut(&id) else { return data.len() };
    if ex.answered {
      return data.len();
    }
    if !ex.responded || !ex.out.is_empty() {
      ex.wants_writable = true;
      return 0;
    }
    let n = data.len().min(SEND_CHUNK);
    if n > 0 {
      let mut header = Vec::with_capacity(16);
      put_frame_header(&mut header, FRAME_DATA, n);
      ex.out.extend_from_slice(&header);
      ex.out.extend_from_slice(&data[..n]);
    }
    if end && n == data.len() {
      ex.finish = true;
    } else if n < data.len() {
      ex.wants_writable = true;
    }
    self.write_exchange(id, out);
    self.after(id, out);
    n
  }

  pub fn consumed(&mut self, id: ExchangeId, n: usize, out: &mut Output) {
    let Some(ex) = self.exchanges.get_mut(&id) else { return };
    ex.unconsumed = ex.unconsumed.saturating_sub(n);
    if ex.paused && ex.unconsumed + ex.input.len() <= RECV_WINDOW / 2 {
      ex.paused = false;
      self.read_exchange(id, out);
      self.after(id, out);
    }
  }

  pub fn reset(&mut self, id: ExchangeId, out: &mut Output) {
    let handle = self.exchanges.get(&id).map(|ex| ex.conn);
    if let Some(ex) = self.exchanges.remove(&id) {
      if let Some(c) = self.conns.get_mut(&ex.conn) {
        c.streams.remove(&ex.stream);
        let _ = c.conn.send_stream(ex.stream).reset(code(H3_REQUEST_CANCELLED));
        let _ = c.conn.recv_stream(ex.stream).stop(code(H3_REQUEST_CANCELLED));
      }
    }
    if let Some(handle) = handle {
      self.process(handle, Instant::now(), out);
    }
  }

  /// Sends GOAWAY on every connection, refuses new ones and closes each connection once its exchanges finish. Raises `ConnEvent::Closed` when the last one is gone.
  pub fn shutdown(&mut self, out: &mut Output) {
    self.shutting_down = true;
    let now = Instant::now();
    let handles: Vec<ConnectionHandle> = self.conns.keys().copied().collect();
    for handle in handles {
      if let Some(c) = self.conns.get_mut(&handle) {
        if c.control.is_some() {
          go_away(c);
          write_control(c);
        } else {
          c.going_away = true;
        }
      }
      self.process(handle, now, out);
    }
    self.check_closed(out);
  }

  /// Closes every connection now.
  pub fn close(&mut self, out: &mut Output) {
    self.shutting_down = true;
    let now = Instant::now();
    let handles: Vec<ConnectionHandle> = self.conns.keys().copied().collect();
    for handle in handles {
      self.lost(handle, Error::Closed, out);
      if let Some(c) = self.conns.get_mut(&handle) {
        c.closing = true;
        c.conn.close(now, code(H3_NO_ERROR), Bytes::new());
      }
      self.transmit(handle, now);
    }
    if !self.closed {
      self.closed = true;
      out.net.push(NetAction::Close);
      out.conn.push(ConnEvent::Closed(None));
    }
  }

  pub fn on_tick(&mut self, now: Instant, out: &mut Output) {
    let due: Vec<ConnectionHandle> = self
      .conns
      .iter_mut()
      .filter_map(|(h, c)| {
        let lingered = !c.closing && c.drained_at.is_some_and(|t| t + ACK_WAIT <= now);
        (lingered || c.conn.poll_timeout().is_some_and(|d| d <= now)).then_some(*h)
      })
      .collect();
    for handle in due {
      if let Some(c) = self.conns.get_mut(&handle) {
        if c.conn.poll_timeout().is_some_and(|d| d <= now) {
          c.conn.handle_timeout(now);
        }
      }
      self.process(handle, now, out);
    }
    self.check_closed(out);
  }

  pub fn next_deadline(&mut self) -> Option<Instant> {
    self
      .conns
      .values_mut()
      .filter_map(|c| {
        let linger = c.drained_at.filter(|_| !c.closing).map(|t| t + ACK_WAIT);
        [c.conn.poll_timeout(), linger].into_iter().flatten().min()
      })
      .min()
  }

  pub fn open_exchanges(&self) -> usize {
    self.exchanges.len()
  }
}

fn go_away(c: &mut Conn) {
  if c.going_away {
    return;
  }
  c.going_away = true;
  let mut id = Vec::with_capacity(8);
  put_varint(&mut id, c.next_stream);
  if let Some((_, frames)) = c.control.as_mut() {
    frames.extend_from_slice(&frame(FRAME_GOAWAY, &id));
  }
}

fn write_control(c: &mut Conn) {
  let Some((stream, frames)) = c.control.as_mut() else { return };
  if !frames.is_empty() {
    if let Ok(n) = c.conn.send_stream(*stream).write(frames) {
      frames.advance(n);
    }
  }
}

fn code(c: u32) -> VarInt {
  VarInt::from_u32(c)
}

fn map_lost(reason: &ConnectionError) -> Error {
  let crypto = |c: u64| (0x100..0x200).contains(&c);
  match reason {
    ConnectionError::TimedOut => Error::Timeout,
    ConnectionError::TransportError(e) if crypto(u64::from(e.code)) => Error::Tls(e.to_string()),
    ConnectionError::ConnectionClosed(c) if crypto(u64::from(c.error_code)) => Error::Tls(c.to_string()),
    ConnectionError::ApplicationClosed(c) if c.error_code.into_inner() == H3_NO_ERROR as u64 => Error::Closed,
    ConnectionError::Reset | ConnectionError::LocallyClosed => Error::Closed,
    other => Error::Protocol(other.to_string()),
  }
}

fn header_name(n: &[u8]) -> Result<HeaderName, Error> {
  HeaderName::from_bytes(n).map_err(|_| Error::Protocol("invalid header name".into()))
}

fn header_value(v: &[u8]) -> Result<HeaderValue, Error> {
  HeaderValue::from_bytes(v).map_err(|_| Error::Protocol("invalid header value".into()))
}

/// RFC 9114 section 4.3.1: a request carries `:method`, `:scheme` and `:path`, with `:authority` or a Host header. RFC 9220: an extended CONNECT adds `:protocol` and carries all four.
fn request_head(fields: Vec<(Vec<u8>, Vec<u8>)>) -> Result<RequestHead, Error> {
  let mut method = None;
  let mut scheme = None;
  let mut authority = None;
  let mut path = None;
  let mut protocol = None;
  let mut headers = HeaderMap::with_capacity(fields.len());
  let invalid = |what: &str| Error::Protocol(format!("invalid {what}"));
  for (n, v) in fields {
    match n.as_slice() {
      b":method" => method = Some(Method::from_bytes(&v).map_err(|_| invalid(":method"))?),
      b":scheme" => scheme = Some(Scheme::try_from(v.as_slice()).map_err(|_| invalid(":scheme"))?),
      b":authority" => authority = Some(Authority::try_from(v.as_slice()).map_err(|_| invalid(":authority"))?),
      b":path" => path = Some(v),
      b":protocol" => protocol = Some(String::from_utf8(v).map_err(|_| invalid(":protocol"))?),
      n if n.first() == Some(&b':') => return Err(Error::Protocol("unknown pseudo-header in a request".into())),
      _ => {
        headers.append(header_name(&n)?, header_value(&v)?);
      }
    }
  }
  let method = method.ok_or_else(|| Error::Protocol("request without :method".into()))?;
  if protocol.is_some() && (method != Method::CONNECT || scheme.is_none() || authority.is_none()) {
    return Err(Error::Protocol(":protocol outside an extended CONNECT".into()));
  }
  let mut uri = Uri::builder();
  if let Some(scheme) = scheme {
    uri = uri.scheme(scheme);
  }
  if let Some(authority) = authority {
    uri = uri.authority(authority);
  }
  let path = path.ok_or_else(|| Error::Protocol("request without :path".into()))?;
  let uri = uri.path_and_query(path).build().map_err(|_| invalid(":path"))?;
  let mut head = RequestHead::new(method, uri, Version::HTTP_3, headers);
  head.protocol = protocol;
  Ok(head)
}

/// The HEADERS frame for `head`.
fn response_frame(head: &ResponseHead) -> Vec<u8> {
  let mut block = Vec::with_capacity(64);
  qpack::begin(&mut block);
  qpack::field(&mut block, ":status", head.status.as_str().as_bytes());
  for (name, value) in &head.headers {
    if [CONNECTION, TRANSFER_ENCODING, UPGRADE].contains(name) || name == "keep-alive" || name == "proxy-connection" {
      continue;
    }
    qpack::field(&mut block, name.as_str(), value.as_bytes());
  }
  frame(FRAME_HEADERS, &block)
}

#[cfg(test)]
mod tests {
  use super::*;
  use http::StatusCode;

  #[test]
  fn a_request_head_needs_method_and_path_and_keeps_the_authority() {
    let fields = |pairs: &[(&str, &str)]| pairs.iter().map(|(n, v)| (n.as_bytes().to_vec(), v.as_bytes().to_vec())).collect::<Vec<_>>();
    let head = request_head(fields(&[(":method", "POST"), (":scheme", "https"), (":authority", "a.test:8443"), (":path", "/p?q=1"), ("x-a", "1")])).unwrap();
    assert_eq!(head.method, Method::POST);
    assert_eq!(head.uri.to_string(), "https://a.test:8443/p?q=1");
    assert_eq!(head.headers["x-a"], "1");
    assert!(request_head(fields(&[(":method", "GET")])).is_err());
    assert!(request_head(fields(&[(":path", "/")])).is_err());
    assert!(request_head(fields(&[(":method", "GET"), (":path", "/"), (":protocol", "x")])).is_err());
    let connect = request_head(fields(&[(":method", "CONNECT"), (":protocol", "websocket"), (":scheme", "https"), (":authority", "a.test"), (":path", "/chat")])).unwrap();
    assert_eq!(connect.protocol.as_deref(), Some("websocket"));
    assert_eq!(connect.uri.path(), "/chat");
  }

  #[test]
  fn a_response_frame_carries_the_status_and_drops_connection_headers() {
    let mut headers = HeaderMap::new();
    headers.insert(CONNECTION, HeaderValue::from_static("close"));
    headers.insert("x-b", HeaderValue::from_static("2"));
    let f = response_frame(&ResponseHead { status: StatusCode::SERVICE_UNAVAILABLE, version: Version::HTTP_3, headers });
    let (kind, len, header) = frame_header(&f).unwrap();
    assert_eq!(kind, FRAME_HEADERS);
    let fields = qpack::decode(&f[header..header + len as usize]).unwrap();
    assert_eq!(fields, vec![(b":status".to_vec(), b"503".to_vec()), (b"x-b".to_vec(), b"2".to_vec())]);
  }
}
