//! HTTP/1.1 engine over `ureq-proto`.
//!
//! Every response reaches the caller, redirects included. Following a redirect is a policy above the engine. `ureq-proto` consumes 1xx responses before the final one, so this engine never emits `Event::Informational`.

use std::time::Instant;

use bytes::{Buf, Bytes, BytesMut};
use ureq_proto::BodyMode;
use ureq_proto::client::state::{Await100, Prepare, RecvBody, RecvResponse, SendBody};
use ureq_proto::client::{Await100Result, Call, RecvBodyResult, RecvResponseResult, SendRequestResult};

use crate::Error;
use crate::engine::{self, Capacity, ConnEvent, Event, ExchangeId, Input, NetAction, OpenError, Output, RequestHead, ResponseHead};

const WRITE_CHUNK: usize = 16 * 1024;
/// How long a request with `Expect: 100-continue` waits for the 100 before sending its body anyway.
const EXPECT_WAIT: std::time::Duration = std::time::Duration::from_secs(1);
/// The most bytes a response head may take before it is refused.
const MAX_HEAD: usize = 64 * 1024;

enum State {
  Idle,
  Await100(Call<Await100>, Instant),
  Exchange {
    /// The request body, until its end has been sent.
    send: Option<Call<SendBody>>,
    /// The response. `None` while the request body is being sent and no answer has arrived.
    recv: Option<Recv>,
  },
  Closed,
}

enum Recv {
  Head(Call<RecvResponse>),
  Body(Call<RecvBody>),
}

/// What reading a response came to.
enum Received {
  More(Recv),
  End { must_close: bool },
  Failed(Error),
}

pub struct Engine {
  state: State,
  /// Request lines carry the whole URI, for a forward proxy.
  absolute: bool,
  current: Option<ExchangeId>,
  /// The request in flight said `Connection: close`.
  closing: bool,
  next_id: u64,
  scratch: Vec<u8>,
}

impl Engine {
  pub fn new() -> Self {
    Self { state: State::Idle, absolute: false, current: None, closing: false, next_id: 1, scratch: vec![0; WRITE_CHUNK] }
  }

  /// An engine whose request lines carry the whole URI, as a forward proxy needs.
  pub fn absolute_form() -> Self {
    Self { absolute: true, ..Self::new() }
  }

  fn fail(&mut self, error: Error, out: &mut Output) {
    if let Some(id) = self.current.take() {
      out.events.push((id, Event::Reset(error.clone())));
    }
    self.shut(Some(error), out);
  }

  fn shut(&mut self, error: Option<Error>, out: &mut Output) {
    if !matches!(self.state, State::Closed) {
      self.state = State::Closed;
      self.current = None;
      out.net.push(NetAction::Close);
      out.conn.push(ConnEvent::Closed(error));
    }
  }

  fn finish(&mut self, must_close: bool, out: &mut Output) {
    if let Some(id) = self.current.take() {
      out.events.push((id, Event::End));
    }
    if must_close {
      self.shut(None, out);
    } else {
      self.state = State::Idle;
    }
  }

  /// Leaves the wait for `100 Continue`: the body may go, or the server answered without wanting it.
  fn end_await(&mut self, call: Call<Await100>, out: &mut Output) {
    match call.proceed() {
      Ok(Await100Result::SendBody(call)) => {
        self.state = State::Exchange { send: Some(call), recv: None };
        if let Some(id) = self.current {
          out.events.push((id, Event::Writable));
        }
      }
      Ok(Await100Result::RecvResponse(call)) => self.state = State::Exchange { send: None, recv: Some(Recv::Head(call)) },
      Err(e) => self.fail(protocol(e), out),
    }
  }

  /// Reads as much of the response as `input` holds.
  fn receive(&mut self, mut recv: Recv, input: &mut BytesMut, out: &mut Output) -> Received {
    let done = |must_close| Received::End { must_close };
    loop {
      recv = match recv {
        Recv::Head(mut call) => match call.try_response(input, false) {
          Ok((used, Some(response))) => {
            input.advance(used);
            let (parts, ()) = response.into_parts();
            if let Some(id) = self.current {
              out.events.push((id, Event::Head(ResponseHead::new(parts.status, parts.version, parts.headers))));
            }
            match call.proceed() {
              Some(RecvResponseResult::RecvBody(call)) => Recv::Body(call),
              Some(RecvResponseResult::Redirect(call)) => return done(call.must_close_connection()),
              Some(RecvResponseResult::Cleanup(call)) => return done(call.must_close_connection()),
              None => return Received::Failed(Error::Protocol("response could not proceed".into())),
            }
          }
          Ok((0, None)) if input.len() > MAX_HEAD => return Received::Failed(Error::Protocol(format!("response head over {MAX_HEAD} bytes"))),
          Ok((0, None)) => return Received::More(Recv::Head(call)),
          Ok((used, None)) => {
            input.advance(used);
            Recv::Head(call)
          }
          Err(e) => return Received::Failed(protocol(e)),
        },
        Recv::Body(mut call) => {
          if !matches!(call.body_mode(), BodyMode::CloseDelimited) && call.can_proceed() {
            return match call.proceed() {
              Some(RecvBodyResult::Redirect(call)) => done(call.must_close_connection()),
              Some(RecvBodyResult::Cleanup(call)) => done(call.must_close_connection()),
              None => Received::Failed(Error::Protocol("body could not proceed".into())),
            };
          }
          if input.is_empty() {
            return Received::More(Recv::Body(call));
          }
          let mut decoded = vec![0u8; input.len()];
          match call.read(input, &mut decoded) {
            Ok((used, n)) => {
              input.advance(used);
              if n > 0 {
                decoded.truncate(n);
                if let Some(id) = self.current {
                  out.events.push((id, Event::Data(Bytes::from(decoded))));
                }
              }
              if used == 0 && n == 0 && !call.can_proceed() {
                return Received::More(Recv::Body(call));
              }
              Recv::Body(call)
            }
            Err(e) => return Received::Failed(protocol(e)),
          }
        }
      };
    }
  }
}

impl Default for Engine {
  fn default() -> Self {
    Self::new()
  }
}

/// `written` with the request line's target replaced by `uri`.
fn absolute_line(written: &[u8], uri: &str) -> Vec<u8> {
  let Some(end) = written.windows(2).position(|w| w == b"\r\n") else { return written.to_vec() };
  let line = String::from_utf8_lossy(&written[..end]);
  let mut parts = line.splitn(3, ' ');
  let (Some(method), Some(_), Some(version)) = (parts.next(), parts.next(), parts.next()) else { return written.to_vec() };
  let mut out = format!("{method} {uri} {version}").into_bytes();
  out.extend_from_slice(&written[end..]);
  out
}

fn protocol(e: ureq_proto::Error) -> Error {
  Error::Protocol(e.to_string())
}

/// Reads the answer to a request whose body is still being sent. `ureq-proto` starts on a response only after the whole request, so this is a request with nothing left to send. `closing` as in `Engine`.
fn early_response(closing: bool, scratch: &mut [u8]) -> Result<Recv, Error> {
  let mut request = http::Request::get("http://early.invalid/");
  if closing {
    request = request.header(http::header::CONNECTION, "close");
  }
  let mut call = Call::new(request.body(()).expect("a fixed request")).map_err(protocol)?.proceed();
  while !call.can_proceed() {
    call.write(scratch).map_err(protocol)?;
  }
  match call.proceed().map_err(protocol)? {
    Some(SendRequestResult::RecvResponse(call)) => Ok(Recv::Head(call)),
    _ => Err(Error::Protocol("response could not proceed".into())),
  }
}

fn request(head: RequestHead) -> Result<Call<Prepare>, ureq_proto::Error> {
  let mut builder = http::Request::builder().method(head.method).uri(head.uri).version(head.version);
  if let Some(headers) = builder.headers_mut() {
    *headers = head.headers;
    if head.streamed && !headers.contains_key(http::header::CONTENT_LENGTH) {
      headers.entry(http::header::TRANSFER_ENCODING).or_insert(http::HeaderValue::from_static("chunked"));
    }
  }
  let mut call = Call::new(builder.body(()).expect("request parts were already valid"))?;
  call.allow_non_standard_methods(true);
  Ok(call)
}

impl engine::Engine for Engine {
  fn capacity(&self) -> Capacity {
    Capacity::Unique { available: matches!(self.state, State::Idle) }
  }

  fn open(&mut self, head: RequestHead, now: Instant, out: &mut Output) -> Result<ExchangeId, OpenError> {
    match self.state {
      State::Idle => {}
      State::Closed => return Err(OpenError::Closed),
      _ => return Err(OpenError::Full),
    }
    let id = ExchangeId(self.next_id);
    self.next_id += 1;
    self.current = Some(id);

    self.closing = head.headers.get_all(http::header::CONNECTION).iter().any(|v| v.to_str().is_ok_and(|v| v.split(',').any(|t| t.trim().eq_ignore_ascii_case("close"))));

    let absolute = (self.absolute && head.method != http::Method::CONNECT).then(|| head.uri.to_string());
    let mut call = match request(head) {
      Ok(prepare) => prepare.proceed(),
      Err(e) => {
        self.fail(protocol(e), out);
        return Ok(id);
      }
    };
    let mut written = Vec::new();
    while !call.can_proceed() {
      match call.write(&mut self.scratch) {
        Ok(n) => written.extend_from_slice(&self.scratch[..n]),
        Err(e) => {
          self.fail(protocol(e), out);
          return Ok(id);
        }
      }
    }
    if let Some(uri) = absolute {
      written = absolute_line(&written, &uri);
    }
    out.net.push(NetAction::Send(Bytes::from(written)));

    match call.proceed() {
      Ok(Some(SendRequestResult::SendBody(call))) => self.state = State::Exchange { send: Some(call), recv: None },
      Ok(Some(SendRequestResult::RecvResponse(call))) => self.state = State::Exchange { send: None, recv: Some(Recv::Head(call)) },
      Ok(Some(SendRequestResult::Await100(call))) => self.state = State::Await100(call, now + EXPECT_WAIT),
      Ok(None) => self.fail(Error::Protocol("request head incomplete".into()), out),
      Err(e) => self.fail(protocol(e), out),
    }
    Ok(id)
  }

  fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize {
    if self.current != Some(id) {
      return 0;
    }
    let State::Exchange { send, .. } = &mut self.state else {
      return 0;
    };
    let Some(call) = send else {
      // The server answered before taking the body, so it is not sent; it counts as taken so the caller moves on.
      return data.len();
    };
    let mut taken = 0;
    let mut written = Vec::new();
    let mut failed = None;
    while taken < data.len() {
      match call.write(&data[taken..], &mut self.scratch) {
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
    if failed.is_none() && end {
      match call.write(&[], &mut self.scratch) {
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
      let State::Exchange { send, recv } = &mut self.state else { unreachable!() };
      match send.take().and_then(Call::<SendBody>::proceed) {
        Some(call) => {
          recv.get_or_insert(Recv::Head(call));
        }
        None => self.fail(Error::Protocol("the request body ended before its content-length".into()), out),
      }
    }
    taken
  }

  fn consumed(&mut self, _id: ExchangeId, _n: usize, _out: &mut Output) {}

  fn reset(&mut self, id: ExchangeId, out: &mut Output) {
    if self.current == Some(id) {
      self.current = None;
      self.shut(None, out);
    }
  }

  fn on_input(&mut self, input: Input<'_>, _now: Instant, out: &mut Output) {
    let Input::Stream(input) = input else { return };
    loop {
      match std::mem::replace(&mut self.state, State::Idle) {
        State::Await100(mut call, deadline) => match call.try_read_100(input) {
          Ok(used) => {
            input.advance(used);
            if !call.can_keep_await_100() {
              self.end_await(call, out);
              continue;
            }
            self.state = State::Await100(call, deadline);
            if used == 0 {
              return;
            }
          }
          Err(e) => {
            self.fail(protocol(e), out);
            return;
          }
        },
        State::Exchange { send, recv } => {
          if recv.is_none() && input.is_empty() {
            self.state = State::Exchange { send, recv };
            return;
          }
          let recv = match recv {
            Some(recv) => Ok(recv),
            None => early_response(self.closing, &mut self.scratch),
          };
          match recv.map_or_else(Received::Failed, |recv| self.receive(recv, input, out)) {
            Received::More(recv) => {
              self.state = State::Exchange { send, recv: Some(recv) };
              return;
            }
            // The rest of an answered request's body has no reader and nothing can follow it.
            Received::End { must_close } => self.finish(must_close || send.is_some(), out),
            Received::Failed(e) => {
              self.fail(e, out);
              return;
            }
          }
        }
        State::Idle if !input.is_empty() => {
          input.clear();
          self.shut(None, out);
          return;
        }
        other => {
          self.state = other;
          return;
        }
      }
    }
  }

  fn on_eof(&mut self, out: &mut Output) {
    match std::mem::replace(&mut self.state, State::Idle) {
      State::Exchange { recv: Some(Recv::Body(call)), .. } if matches!(call.body_mode(), BodyMode::CloseDelimited) => self.finish(true, out),
      State::Idle => self.shut(None, out),
      State::Closed => self.state = State::Closed,
      _ => self.fail(Error::Closed, out),
    }
  }

  fn on_broken(&mut self, out: &mut Output) {
    match self.state {
      State::Idle => self.shut(None, out),
      State::Closed => {}
      _ => self.fail(Error::Closed, out),
    }
  }

  fn on_tick(&mut self, now: Instant, out: &mut Output) {
    if let State::Await100(_, deadline) = &self.state {
      if now >= *deadline {
        let State::Await100(call, _) = std::mem::replace(&mut self.state, State::Idle) else { unreachable!() };
        self.end_await(call, out);
      }
    }
  }

  fn next_deadline(&self) -> Option<Instant> {
    match &self.state {
      State::Await100(_, deadline) => Some(*deadline),
      _ => None,
    }
  }

  fn close(&mut self, out: &mut Output) {
    if let Some(id) = self.current.take() {
      out.events.push((id, Event::Reset(Error::Closed)));
    }
    self.shut(None, out);
  }
}
