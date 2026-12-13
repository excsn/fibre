//! Driving the `h2` crate by hand: an in-memory transport and a waker that raises a flag.
//!
//! `h2` reads and writes a [`MemIo`] instead of a socket. The engine copies bytes it read into it, polls `h2` and takes back what `h2` wrote. Each future `h2` hands out is polled with its own [`Flag`] waker, so only the ones `h2` woke are polled again.

use std::collections::VecDeque;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll, Wake, Waker};

use parking_lot::Mutex;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

#[derive(Default)]
struct Bufs {
  inbound: VecDeque<u8>,
  outbound: Vec<u8>,
  eof: bool,
  read_waker: Option<Waker>,
}

/// Two byte buffers that `h2` reads from and writes to. Clones share the buffers.
#[derive(Clone, Default)]
pub struct MemIo(Arc<Mutex<Bufs>>);

impl MemIo {
  /// Appends bytes read from the peer and wakes `h2` if it was waiting for them.
  pub fn push(&self, data: &[u8]) {
    let waker = {
      let mut b = self.0.lock();
      b.inbound.extend(data.iter());
      b.read_waker.take()
    };
    if let Some(w) = waker {
      w.wake();
    }
  }

  /// Marks the end of the peer's bytes. `h2` reads end of stream once the inbound bytes are gone.
  pub fn set_eof(&self) {
    let waker = {
      let mut b = self.0.lock();
      b.eof = true;
      b.read_waker.take()
    };
    if let Some(w) = waker {
      w.wake();
    }
  }

  /// Takes every byte `h2` has written.
  pub fn take_output(&self) -> Vec<u8> {
    std::mem::take(&mut self.0.lock().outbound)
  }
}

impl AsyncRead for MemIo {
  fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
    let mut b = self.0.lock();
    if b.inbound.is_empty() {
      if b.eof {
        return Poll::Ready(Ok(()));
      }
      b.read_waker = Some(cx.waker().clone());
      return Poll::Pending;
    }
    let n = buf.remaining().min(b.inbound.len());
    let (front, back) = b.inbound.as_slices();
    let from_front = n.min(front.len());
    buf.put_slice(&front[..from_front]);
    buf.put_slice(&back[..n - from_front]);
    b.inbound.drain(..n);
    Poll::Ready(Ok(()))
  }
}

impl AsyncWrite for MemIo {
  fn poll_write(self: Pin<&mut Self>, _cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
    self.0.lock().outbound.extend_from_slice(data);
    Poll::Ready(Ok(data.len()))
  }

  fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }

  fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
    Poll::Ready(Ok(()))
  }
}

/// A waker that only raises a flag. The engine polls again whatever has its flag raised.
pub struct Flag(AtomicBool);

impl Flag {
  /// A raised flag, so the first drive polls what it guards.
  pub fn raised() -> Arc<Self> {
    Arc::new(Flag(AtomicBool::new(true)))
  }

  pub fn raise(&self) {
    self.0.store(true, Ordering::Release);
  }

  pub fn is_raised(&self) -> bool {
    self.0.load(Ordering::Acquire)
  }

  /// Lowers the flag. Returns whether it was raised.
  pub fn take(&self) -> bool {
    self.0.swap(false, Ordering::AcqRel)
  }
}

impl Wake for Flag {
  fn wake(self: Arc<Self>) {
    self.raise();
  }

  fn wake_by_ref(self: &Arc<Self>) {
    self.raise();
  }
}
