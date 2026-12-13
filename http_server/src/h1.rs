//! HTTP/1.1 server engine over `ureq-proto`'s server state machine.
//!
//! One exchange at a time. An `Upgrade` request answered 101 turns the connection into a byte stream: the bytes after the request arrive as the request body and the response body goes out as it is, until either side ends it. A pipelined request waits in the input until the response before it is complete. `ureq-proto` sends the response head only once the request body has been read, so a response given early waits for the end of the body. A `Expect: 100-continue` request is answered `100 Continue` at once.

use std::time::Instant;

use bytes::{Buf, Bytes};
use http::header::{CONNECTION, UPGRADE};
use http::{HeaderValue, Version};
use ureq_proto::server::state::{Cleanup, ProvideResponse, RecvBody, RecvRequest, SendBody};
use ureq_proto::server::{RecvRequestResult, Reply, SendResponseResult};

use crate::Error;
use crate::engine::{ConnEvent, Event, ExchangeId, Input, NetAction, Output, RequestHead, ResponseHead, ServerEngine};

const SCRATCH: usize = 16 * 1024;
/// The most bytes a request head may take before the connection is answered 431 and closed.
const MAX_HEAD: usize = 64 * 1024;
/// Request body bytes handed to the handler and not yet consumed. Past this the body is left unread.
const WINDOW: usize = 256 * 1024;

enum State {
  Recv(Reply<RecvRequest>),
  Body(Reply<RecvBody>),
  /// The request is read and the response head has not been given.
  Provide(Reply<ProvideResponse>),
  SendBody(Reply<SendBody>),
  /// Answered 101: bytes pass both ways unframed.
  Upgraded,
  /// Held only while a step moves the state machine on.
  Taken,
  Closed,
}

pub struct Engine {
  state: State,
  current: Option<ExchangeId>,
  next_id: u64,
  /// A response given while the request body was still arriving.
  early: Option<(ResponseHead, bool)>,
  unconsumed: usize,
  /// Close once the current exchange completes.
  closing: bool,
  /// The current request asked to upgrade and has no body, so its end waits for the answer: a 101 keeps it open as the stream from the client.
  upgrade: bool,
  scratch: Vec<u8>,
}

impl Engine {
  pub fn new() -> Self {
    Self { state: State::Recv(fresh()), current: None, next_id: 1, early: None, unconsumed: 0, closing: false, upgrade: false, scratch: vec![0; SCRATCH] }
  }

  fn shut(&mut self, error: Option<Error>, out: &mut Output) {
    if !matches!(self.state, State::Closed) {
      self.state = State::Closed;
      out.net.push(NetAction::Close);
      out.conn.push(ConnEvent::Closed(error));
    }
  }

  fn fail(&mut self, error: Error, out: &mut Output) {
    if let Some(id) = self.current.take() {
      out.events.push((id, Event::Reset(error.clone())));
    }
    self.shut(Some(error), out);
  }

  /// Answers a request that could not be read with `status` and closes.
  fn refuse(&mut self, status: &str, error: Error, out: &mut Output) {
    out.net.push(NetAction::Send(Bytes::from(format!("HTTP/1.1 {status}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"))));
    self.fail(error, out);
  }

  fn provide(&mut self, reply: Reply<ProvideResponse>, mut head: ResponseHead, end: bool, out: &mut Output) {
    let id = self.current;
    if self.closing {
      head.headers.insert(CONNECTION, HeaderValue::from_static("close"));
    }
    let mut builder = http::Response::builder().status(head.status).version(Version::HTTP_11);
    if let Some(headers) = builder.headers_mut() {
      *headers = head.headers;
    }
    let Ok(response) = builder.body(()) else { return self.fail(Error::Protocol("invalid response head".into()), out) };
    let mut send = match reply.provide(response) {
      Ok(send) => send,
      Err(e) => return self.fail(protocol(e), out),
    };
    let mut written = Vec::new();
    while !send.is_finished() {
      match send.write(&mut self.scratch) {
        Ok(n) => written.extend_from_slice(&self.scratch[..n]),
        Err(e) => return self.fail(protocol(e), out),
      }
    }
    out.net.push(NetAction::Send(Bytes::from(written)));
    match send.proceed() {
      SendResponseResult::SendBody(body) => {
        self.state = State::SendBody(body);
        if end {
          self.write_body(&[], true, out);
        } else if let Some(id) = id {
          out.events.push((id, Event::Writable));
        }
      }
      SendResponseResult::Cleanup(done) => self.cleanup(done, out),
    }
  }

  /// Writes `data` as body bytes, then the body's end when `end`. Returns how much was taken.
  fn write_body(&mut self, data: &[u8], end: bool, out: &mut Output) -> usize {
    let State::SendBody(body) = &mut self.state else { return 0 };
    let mut taken = 0;
    let mut written = Vec::new();
    let mut failed = None;
    while taken < data.len() {
      match body.write(&data[taken..], &mut self.scratch) {
        Ok((used, n)) => {
          taken += used;
          written.extend_from_slice(&self.scratch[..n]);
          if used == 0 && n == 0 {
            break;
          }
        }
        Err(e) => {
          failed = Some(protocol(e));
          break;
        }
      }
    }
    if failed.is_none() && end && !body.is_finished() {
      match body.write(&[], &mut self.scratch) {
        Ok((_, n)) => written.extend_from_slice(&self.scratch[..n]),
        Err(e) => failed = Some(protocol(e)),
      }
    }
    if !written.is_empty() {
      out.net.push(NetAction::Send(Bytes::from(written)));
    }
    if let Some(error) = failed {
      self.fail(error, out);
      return taken;
    }
    if end {
      let finished = matches!(&self.state, State::SendBody(b) if b.is_finished());
      if !finished {
        // A body shorter than its content-length cannot be completed, so the connection ends with it.
        self.fail(Error::Protocol("response body ended before its content-length".into()), out);
        return taken;
      }
      let State::SendBody(body) = std::mem::replace(&mut self.state, State::Taken) else { unreachable!() };
      self.cleanup(body.proceed(), out);
    }
    taken
  }

  fn cleanup(&mut self, done: Reply<Cleanup>, out: &mut Output) {
    self.current = None;
    self.unconsumed = 0;
    if self.closing || done.must_close_connection() {
      self.shut(None, out);
    } else {
      self.state = State::Recv(fresh());
    }
  }

  /// Takes request body bytes from `input` while the window allows.
  fn read_body(&mut self, input: &mut bytes::BytesMut, out: &mut Output) -> bool {
    let State::Body(body) = &mut self.state else { return false };
    let mut progressed = false;
    while !body.is_ended() {
      let room = WINDOW.saturating_sub(self.unconsumed);
      if room == 0 || input.is_empty() {
        break;
      }
      let mut decoded = vec![0u8; input.len().min(room).max(1)];
      match body.read(input, &mut decoded) {
        Ok((used, n)) => {
          input.advance(used);
          if n > 0 {
            decoded.truncate(n);
            self.unconsumed += n;
            if let Some(id) = self.current {
              out.events.push((id, Event::Data(Bytes::from(decoded))));
            }
          }
          if used == 0 && n == 0 {
            break;
          }
          progressed = true;
        }
        Err(e) => {
          self.refuse("400 Bad Request", protocol(e), out);
          return true;
        }
      }
    }
    let ended = matches!(&self.state, State::Body(b) if b.is_ended());
    if ended {
      let State::Body(body) = std::mem::replace(&mut self.state, State::Taken) else { unreachable!() };
      if let Some(id) = self.current {
        out.events.push((id, Event::End));
      }
      match body.proceed() {
        Ok(provide) => {
          self.state = State::Provide(provide);
          if let Some((head, end)) = self.early.take() {
            let State::Provide(provide) = std::mem::replace(&mut self.state, State::Taken) else { unreachable!() };
            self.provide(provide, head, end, out);
          }
        }
        Err(e) => self.fail(protocol(e), out),
      }
      return true;
    }
    progressed
  }

  fn read_request(&mut self, input: &mut bytes::BytesMut, out: &mut Output) -> bool {
    let State::Recv(reply) = &mut self.state else { return false };
    match reply.try_request(input) {
      Ok((used, Some(request))) => {
        input.advance(used);
        let id = ExchangeId(self.next_id);
        self.next_id += 1;
        self.current = Some(id);
        let (parts, ()) = request.into_parts();
        let head = RequestHead { method: parts.method, uri: parts.uri, version: parts.version, headers: parts.headers, protocol: None };
        let upgrade = asks_upgrade(&head);
        out.events.push((id, Event::Request(head)));
        let State::Recv(reply) = std::mem::replace(&mut self.state, State::Taken) else { unreachable!() };
        match reply.proceed() {
          Some(RecvRequestResult::Send100(send100)) => match send100.accept(&mut self.scratch) {
            Ok((n, body)) => {
              out.net.push(NetAction::Send(Bytes::copy_from_slice(&self.scratch[..n])));
              self.state = State::Body(body);
            }
            Err(e) => self.fail(protocol(e), out),
          },
          Some(RecvRequestResult::RecvBody(body)) => self.state = State::Body(body),
          Some(RecvRequestResult::ProvideResponse(provide)) => {
            if upgrade {
              self.upgrade = true;
            } else {
              out.events.push((id, Event::End));
            }
            self.state = State::Provide(provide);
          }
          None => self.fail(Error::Protocol("request could not proceed".into()), out),
        }
        true
      }
      Ok((_, None)) => {
        if input.len() > MAX_HEAD {
          self.refuse("431 Request Header Fields Too Large", Error::Protocol(format!("request head over {MAX_HEAD} bytes")), out);
          return true;
        }
        false
      }
      Err(e) => {
        self.refuse("400 Bad Request", protocol(e), out);
        true
      }
    }
  }
}

impl Engine {
  /// Sends the 101 head as given and leaves HTTP. With `end` there is nothing to send, so the connection closes.
  fn switch(&mut self, head: ResponseHead, end: bool, out: &mut Output) {
    let mut written = format!("HTTP/1.1 101 {}\r\n", head.status.canonical_reason().unwrap_or("Switching Protocols")).into_bytes();
    for (name, value) in &head.headers {
      written.extend_from_slice(name.as_str().as_bytes());
      written.extend_from_slice(b": ");
      written.extend_from_slice(value.as_bytes());
      written.extend_from_slice(b"\r\n");
    }
    written.extend_from_slice(b"\r\n");
    out.net.push(NetAction::Send(Bytes::from(written)));
    self.state = State::Upgraded;
    if end {
      self.current = None;
      self.shut(None, out);
    }
  }

  /// Hands the client's bytes to the handler while the window allows.
  fn read_upgraded(&mut self, input: &mut bytes::BytesMut, out: &mut Output) {
    let room = WINDOW.saturating_sub(self.unconsumed);
    if room == 0 || input.is_empty() {
      return;
    }
    let data = input.split_to(input.len().min(room)).freeze();
    self.unconsumed += data.len();
    if let Some(id) = self.current {
      out.events.push((id, Event::Data(data)));
    }
  }
}

fn asks_upgrade(head: &RequestHead) -> bool {
  head.version == Version::HTTP_11
    && head.headers.contains_key(UPGRADE)
    && head.headers.get_all(CONNECTION).iter().filter_map(|v| v.to_str().ok()).flat_map(|v| v.split(',')).any(|t| t.trim().eq_ignore_ascii_case("upgrade"))
}

impl Default for Engine {
  fn default() -> Self {
    Self::new()
  }
}

fn fresh() -> Reply<RecvRequest> {
  Reply::new().expect("a new reply needs no input")
}

fn protocol(e: ureq_proto::Error) -> Error {
  Error::Protocol(e.to_string())
}

impl ServerEngine for Engine {
  fn on_input(&mut self, input: Input<'_>, _now: Instant, out: &mut Output) {
    let Input::Stream(input) = input else { return };
    loop {
      let progressed = match self.state {
        State::Recv(_) if self.closing => {
          self.shut(None, out);
          false
        }
        State::Recv(_) if input.is_empty() => false,
        State::Recv(_) => self.read_request(input, out),
        State::Body(_) => self.read_body(input, out),
        State::Upgraded => {
          self.read_upgraded(input, out);
          false
        }
        _ => false,
      };
      if !progressed {
        return;
      }
    }
  }

  fn on_eof(&mut self, out: &mut Output) {
    match self.state {
      State::Recv(_) => self.shut(None, out),
      State::Body(_) => self.fail(Error::Closed, out),
      // The client may half-close once its request is sent. The response still goes out, then the connection closes.
      State::Provide(_) | State::SendBody(_) => self.closing = true,
      State::Upgraded => {
        if let Some(id) = self.current {
          out.events.push((id, Event::End));
        }
      }
      State::Closed | State::Taken => {}
    }
  }

  fn respond(&mut self, id: ExchangeId, head: ResponseHead, end: bool, out: &mut Output) -> Result<(), Error> {
    if self.current != Some(id) {
      return Err(Error::Closed);
    }
    match std::mem::replace(&mut self.state, State::Taken) {
      State::Body(body) => {
        self.state = State::Body(body);
        if self.early.is_some() {
          return Err(Error::Protocol("response already given".into()));
        }
        self.early = Some((head, end));
        Ok(())
      }
      State::Provide(provide) => {
        if std::mem::take(&mut self.upgrade) {
          if head.status == http::StatusCode::SWITCHING_PROTOCOLS {
            self.switch(head, end, out);
            return Ok(());
          }
          out.events.push((id, Event::End));
        }
        self.provide(provide, head, end, out);
        Ok(())
      }
      other => {
        self.state = other;
        Err(Error::Protocol("response already given".into()))
      }
    }
  }

  fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize {
    if self.current != Some(id) {
      return data.len();
    }
    match self.state {
      State::SendBody(_) => self.write_body(&data, end, out),
      State::Upgraded => {
        if !data.is_empty() {
          out.net.push(NetAction::Send(data.clone()));
        }
        if end {
          self.current = None;
          self.shut(None, out);
        }
        data.len()
      }
      _ => 0,
    }
  }

  fn consumed(&mut self, id: ExchangeId, n: usize, _out: &mut Output) {
    if self.current == Some(id) {
      self.unconsumed = self.unconsumed.saturating_sub(n);
    }
  }

  fn reset(&mut self, id: ExchangeId, out: &mut Output) {
    if self.current == Some(id) {
      self.current = None;
      self.shut(None, out);
    }
  }

  fn shutdown(&mut self, out: &mut Output) {
    self.closing = true;
    if matches!(self.state, State::Recv(_)) && self.current.is_none() {
      self.shut(None, out);
    }
  }

  fn close(&mut self, out: &mut Output) {
    self.fail(Error::Closed, out);
  }

  fn on_tick(&mut self, _now: Instant, _out: &mut Output) {}

  fn next_deadline(&self) -> Option<Instant> {
    None
  }

  fn open_exchanges(&self) -> usize {
    usize::from(self.current.is_some())
  }
}
