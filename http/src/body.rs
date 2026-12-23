//! Response bodies. `SyncBody` and `AsyncBody` hold the same exchange and switch with `to_async` and `to_sync`.

use std::io::{self, Read};
use std::time::Instant;

use bytes::{Buf, Bytes, BytesMut};
use http::HeaderMap;

use crate::Error;
use crate::decode::Decoder;
use crate::engine::{Event, ExchangeId};
use crate::pool::Lease;

pub(crate) struct BodyState {
  /// `None` once the exchange has ended. A body built from bytes never has one.
  lease: Option<Lease>,
  id: ExchangeId,
  deadline: Option<Instant>,
  done: bool,
  leftover: Bytes,
  trailers: Option<HeaderMap>,
  decoder: Option<Decoder>,
  limit: Option<usize>,
  received: usize,
  /// Events taken from the connection in one batch and not yet handled.
  queued: std::collections::VecDeque<Event>,
  /// A request body that goes on after the response head: an extended CONNECT's and the rest of a streamed one.
  upload: Option<Upload>,
}

/// A task sending a request body. It ends when this is dropped.
pub(crate) struct Upload(pub tokio::task::JoinHandle<()>);

impl Drop for Upload {
  fn drop(&mut self) {
    self.0.abort();
  }
}

/// How long the body of a redirect may keep the next request waiting.
const DRAIN_WAIT: std::time::Duration = std::time::Duration::from_millis(50);

impl BodyState {
  pub(crate) fn new(lease: Lease, id: ExchangeId, deadline: Option<Instant>, empty: bool, decoder: Option<Decoder>, limit: Option<usize>, queued: std::collections::VecDeque<Event>) -> Self {
    let mut state = Self { lease: Some(lease), id, deadline, done: false, leftover: Bytes::new(), trailers: None, decoder, limit, received: 0, queued, upload: None };
    if empty {
      state.drain_queued();
    }
    state
  }

  pub(crate) fn with_upload(mut self, upload: Option<Upload>) -> Self {
    self.upload = upload;
    self
  }

  /// A body whose bytes are already here, with no exchange behind it.
  fn buffered(bytes: Bytes) -> Self {
    Self { lease: None, id: ExchangeId(0), deadline: None, done: true, leftover: bytes, trailers: None, decoder: None, limit: None, received: 0, queued: std::collections::VecDeque::new(), upload: None }
  }

  /// Takes queued events without waiting. Returns whether the body reached its end.
  fn drain_queued(&mut self) -> bool {
    while let Some(event) = self.queued.pop_front().or_else(|| self.lease.as_ref().and_then(|l| l.conn.try_event(self.id))) {
      match event {
        Event::End => {
          self.finish();
          return true;
        }
        Event::Reset(_) => {
          self.done = true;
          return false;
        }
        Event::Trailers(t) => self.trailers = Some(t),
        _ => {}
      }
    }
    false
  }

  fn finish(&mut self) {
    self.done = true;
    if let Some(lease) = self.lease.take() {
      lease.release();
    }
  }

  fn fail(&mut self, e: Error) -> Error {
    self.done = true;
    if let Some(lease) = self.lease.take() {
      lease.conn.reset(self.id);
      lease.release();
    }
    e
  }

  fn counted(&mut self, out: Bytes) -> Option<Result<Option<Bytes>, Error>> {
    self.received += out.len();
    if self.limit.is_some_and(|l| self.received > l) {
      return Some(Err(self.fail(Error::TooLarge)));
    }
    Some(Ok(Some(out)))
  }

  fn on(&mut self, event: Result<Event, Error>) -> Option<Result<Option<Bytes>, Error>> {
    match event {
      Ok(Event::Data(b)) => match self.decoder.as_mut() {
        None => self.counted(b),
        Some(d) => match d.push(&b, room(self.limit, self.received)) {
          Ok(out) if out.is_empty() => None,
          Ok(out) => self.counted(out),
          Err(e) => Some(Err(self.fail(e))),
        },
      },
      Ok(Event::Trailers(t)) => {
        self.trailers = Some(t);
        None
      }
      Ok(Event::End) => {
        let room = room(self.limit, self.received);
        let tail = match self.decoder.as_mut().map(|d| d.finish(room)) {
          Some(Err(e)) => return Some(Err(self.fail(e))),
          Some(Ok(tail)) => tail,
          None => Bytes::new(),
        };
        if tail.is_empty() {
          self.finish();
          return Some(Ok(None));
        }
        let counted = self.counted(tail);
        if self.lease.is_some() {
          self.finish();
        }
        counted
      }
      Ok(Event::Reset(e)) | Err(e) => Some(Err(self.fail(e))),
      Ok(_) => None,
    }
  }

  fn hurry(&mut self) {
    let soon = Instant::now() + DRAIN_WAIT;
    self.deadline = Some(self.deadline.map_or(soon, |d| d.min(soon)));
  }

  /// Reads and discards up to `limit` bytes so a short body leaves its connection reusable. One that takes over `DRAIN_WAIT` is given up.
  pub(crate) fn drain_sync(mut self, limit: usize) {
    self.hurry();
    let mut read = 0;
    while read <= limit {
      match self.chunk_sync() {
        Ok(Some(c)) => read += c.len(),
        _ => return,
      }
    }
  }

  pub(crate) async fn drain_async(mut self, limit: usize) {
    self.hurry();
    let mut read = 0;
    while read <= limit {
      match self.chunk_async().await {
        Ok(Some(c)) => read += c.len(),
        _ => return,
      }
    }
  }

  fn chunk_sync(&mut self) -> Result<Option<Bytes>, Error> {
    if !self.leftover.is_empty() {
      return Ok(Some(std::mem::take(&mut self.leftover)));
    }
    loop {
      if self.done {
        return Ok(None);
      }
      if let Some(event) = self.queued.pop_front() {
        if let Some(r) = self.on(Ok(event)) {
          return r;
        }
        continue;
      }
      let Some(lease) = self.lease.as_ref() else { return Ok(None) };
      match lease.conn.next_events_sync(self.id, self.deadline) {
        Ok(events) => self.queued = events,
        Err(e) => {
          if let Some(r) = self.on(Err(e)) {
            return r;
          }
        }
      }
    }
  }

  async fn chunk_async(&mut self) -> Result<Option<Bytes>, Error> {
    if !self.leftover.is_empty() {
      return Ok(Some(std::mem::take(&mut self.leftover)));
    }
    loop {
      if self.done {
        return Ok(None);
      }
      if let Some(event) = self.queued.pop_front() {
        if let Some(r) = self.on(Ok(event)) {
          return r;
        }
        continue;
      }
      let Some(lease) = self.lease.as_ref() else { return Ok(None) };
      match lease.conn.next_events_async(self.id, self.deadline).await {
        Ok(events) => self.queued = events,
        Err(e) => {
          if let Some(r) = self.on(Err(e)) {
            return r;
          }
        }
      }
    }
  }
}

/// How much more a body may decode to.
fn room(limit: Option<usize>, received: usize) -> usize {
  limit.map_or(usize::MAX, |l| l.saturating_sub(received))
}

impl Drop for BodyState {
  fn drop(&mut self) {
    if !self.done && self.leftover.is_empty() && self.drain_queued() {
      return;
    }
    if !self.done || self.lease.is_some() {
      if let Some(lease) = self.lease.take() {
        lease.conn.reset(self.id);
        lease.release();
      }
    }
  }
}

pub struct SyncBody {
  state: BodyState,
}

pub struct AsyncBody {
  state: BodyState,
}

impl From<Bytes> for SyncBody {
  fn from(bytes: Bytes) -> Self {
    Self { state: BodyState::buffered(bytes) }
  }
}

impl From<Bytes> for AsyncBody {
  fn from(bytes: Bytes) -> Self {
    Self { state: BodyState::buffered(bytes) }
  }
}

impl SyncBody {
  pub(crate) fn from_state(state: BodyState) -> Self {
    Self { state }
  }

  pub fn to_async(self) -> AsyncBody {
    AsyncBody { state: self.state }
  }

  /// The next chunk, or `None` at the end.
  pub fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
    self.state.chunk_sync()
  }

  pub fn bytes(mut self) -> Result<Bytes, Error> {
    let mut all = BytesMut::new();
    while let Some(c) = self.chunk()? {
      all.extend_from_slice(&c);
    }
    Ok(all.freeze())
  }

  /// Trailers, once the body has been read to the end.
  pub fn trailers(&self) -> Option<&HeaderMap> {
    self.state.trailers.as_ref()
  }
}

impl Read for SyncBody {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    if self.state.leftover.is_empty() {
      match self.state.chunk_sync() {
        Ok(Some(c)) => self.state.leftover = c,
        Ok(None) => return Ok(0),
        Err(e) => return Err(io::Error::other(e)),
      }
    }
    let n = buf.len().min(self.state.leftover.len());
    buf[..n].copy_from_slice(&self.state.leftover[..n]);
    self.state.leftover.advance(n);
    Ok(n)
  }
}

impl AsyncBody {
  pub(crate) fn from_state(state: BodyState) -> Self {
    Self { state }
  }

  pub fn to_sync(self) -> SyncBody {
    SyncBody { state: self.state }
  }

  /// The next chunk, or `None` at the end.
  pub async fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
    self.state.chunk_async().await
  }

  pub async fn bytes(mut self) -> Result<Bytes, Error> {
    let mut all = BytesMut::new();
    while let Some(c) = self.chunk().await? {
      all.extend_from_slice(&c);
    }
    Ok(all.freeze())
  }

  /// Trailers, once the body has been read to the end.
  pub fn trailers(&self) -> Option<&HeaderMap> {
    self.state.trailers.as_ref()
  }
}
