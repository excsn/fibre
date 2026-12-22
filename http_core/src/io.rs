//! Transports, all non-blocking: a plain TCP socket, TLS over one or a connected UDP socket carrying datagrams.

use std::io::{self, Read, Write};
use std::net::{TcpStream, UdpSocket};
use std::os::fd::{AsRawFd, RawFd};

use bytes::{Buf, BytesMut};

use crate::wait::Interest;

/// The writing side of a connection's socket.
#[non_exhaustive]
pub enum Writer {
  Tcp(TcpStream),
  /// Each `write` sends one datagram.
  Udp(UdpSocket),
  #[cfg(shuttle)]
  Model(std::sync::Arc<model::Pipe>),
}

impl Writer {
  pub fn write(&self, buf: &[u8]) -> io::Result<usize> {
    match self {
      Writer::Tcp(s) => (&*s).write(buf),
      Writer::Udp(s) => s.send(buf),
      #[cfg(shuttle)]
      Writer::Model(pipe) => {
        pipe.send(buf);
        Ok(buf.len())
      }
    }
  }
}

#[non_exhaustive]
pub enum Io {
  Plain(TcpStream),
  /// A UDP socket connected to its peer. QUIC's TLS runs inside the engine.
  Udp(UdpSocket),
  #[cfg(feature = "rustls")]
  /// A client or a server side of TLS over TCP.
  Tls(Box<(TcpStream, rustls::Connection)>),
  #[cfg(feature = "native-tls")]
  Native(Box<native::NativeIo>),
  /// TLS inside another transport, such as the TLS connection to a proxy.
  #[cfg(any(feature = "rustls", feature = "native-tls"))]
  Nested(Box<Nested>),
  #[cfg(shuttle)]
  Model(std::sync::Arc<model::Pipe>),
}

impl Io {
  pub fn fd(&self) -> RawFd {
    match self {
      Io::Plain(s) => s.as_raw_fd(),
      Io::Udp(s) => s.as_raw_fd(),
      #[cfg(feature = "rustls")]
      Io::Tls(t) => t.0.as_raw_fd(),
      #[cfg(feature = "native-tls")]
      Io::Native(n) => n.sock.as_raw_fd(),
      #[cfg(any(feature = "rustls", feature = "native-tls"))]
      Io::Nested(n) => n.under.fd(),
      #[cfg(shuttle)]
      Io::Model(_) => -1,
    }
  }

  pub fn waitable(&self) -> crate::wait::Waitable {
    match self {
      #[cfg(shuttle)]
      Io::Model(pipe) => crate::wait::Waitable::Model(pipe.clone()),
      _ => crate::wait::Waitable::Fd(self.fd()),
    }
  }

  /// Whether reads and writes are datagrams, with no end of stream.
  pub fn is_datagram(&self) -> bool {
    matches!(self, Io::Udp(_))
  }

  /// Reads plaintext. `Ok(0)` is the end of the stream, except on a datagram transport, where each read is one datagram. A TLS stream that ends without the peer's `close_notify` may have been cut off and fails with `UnexpectedEof`.
  pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    match self {
      Io::Plain(s) => s.read(buf),
      Io::Udp(s) => s.recv(buf),
      #[cfg(feature = "rustls")]
      Io::Tls(t) => {
        let (sock, tls) = &mut **t;
        tls_read(sock, tls, buf)
      }
      #[cfg(feature = "native-tls")]
      Io::Native(n) => n.read(buf),
      #[cfg(any(feature = "rustls", feature = "native-tls"))]
      Io::Nested(n) => n.read(buf),
      #[cfg(shuttle)]
      Io::Model(pipe) => pipe.read(buf),
    }
  }

  /// Moves `pending` plaintext into `wire` as bytes ready for the socket: itself, or ciphertext under TLS.
  pub fn seal(&mut self, pending: &mut BytesMut, wire: &mut BytesMut) -> io::Result<()> {
    match self {
      Io::Plain(_) | Io::Udp(_) => {
        wire.extend_from_slice(pending);
        pending.clear();
        Ok(())
      }
      #[cfg(feature = "rustls")]
      Io::Tls(t) => tls_seal(&mut t.1, pending, wire),
      #[cfg(feature = "native-tls")]
      Io::Native(n) => n.seal(pending, wire),
      #[cfg(any(feature = "rustls", feature = "native-tls"))]
      Io::Nested(n) => n.seal(pending, wire),
      #[cfg(shuttle)]
      Io::Model(_) => {
        wire.extend_from_slice(pending);
        pending.clear();
        Ok(())
      }
    }
  }

  /// A second handle on the socket, for writing while the connection lock is released.
  pub fn writer(&self) -> io::Result<Writer> {
    match self {
      Io::Plain(s) => Ok(Writer::Tcp(s.try_clone()?)),
      Io::Udp(s) => Ok(Writer::Udp(s.try_clone()?)),
      #[cfg(feature = "rustls")]
      Io::Tls(t) => Ok(Writer::Tcp(t.0.try_clone()?)),
      #[cfg(feature = "native-tls")]
      Io::Native(n) => Ok(Writer::Tcp(n.sock.try_clone()?)),
      #[cfg(any(feature = "rustls", feature = "native-tls"))]
      Io::Nested(n) => n.under.io.writer(),
      #[cfg(shuttle)]
      Io::Model(pipe) => Ok(Writer::Model(pipe.clone())),
    }
  }

  /// Moves the TLS handshake on. Returns what to wait for, or `None` once it is done.
  pub fn handshake(&mut self) -> io::Result<Option<Interest>> {
    match self {
      Io::Plain(_) | Io::Udp(_) => Ok(None),
      #[cfg(feature = "rustls")]
      Io::Tls(t) => {
        let (sock, tls) = &mut **t;
        tls_handshake(sock, tls)
      }
      #[cfg(feature = "native-tls")]
      Io::Native(n) => n.handshake(),
      #[cfg(any(feature = "rustls", feature = "native-tls"))]
      Io::Nested(n) => n.handshake(),
      #[cfg(shuttle)]
      Io::Model(_) => Ok(None),
    }
  }

  pub fn alpn(&self) -> Option<Vec<u8>> {
    match self {
      Io::Plain(_) | Io::Udp(_) => None,
      #[cfg(feature = "rustls")]
      Io::Tls(t) => t.1.alpn_protocol().map(<[u8]>::to_vec),
      #[cfg(feature = "native-tls")]
      Io::Native(n) => n.alpn(),
      #[cfg(any(feature = "rustls", feature = "native-tls"))]
      Io::Nested(n) => n.alpn(),
      #[cfg(shuttle)]
      Io::Model(_) => None,
    }
  }

  /// The server name the client sent (SNI), on the server side of TLS once the handshake has read it.
  pub fn server_name(&self) -> Option<&str> {
    match self {
      #[cfg(feature = "rustls")]
      Io::Tls(t) => match &t.1 {
        rustls::Connection::Server(s) => s.server_name(),
        rustls::Connection::Client(_) => None,
      },
      _ => None,
    }
  }

  /// Whether a non-blocking peek on an idle connection finds it closed or holding bytes nobody asked for.
  pub fn idle_unusable(&self) -> bool {
    if self.is_datagram() {
      return false;
    }
    let mut byte = 0u8;
    let n = unsafe { libc::recv(self.fd(), (&mut byte as *mut u8).cast(), 1, libc::MSG_PEEK | libc::MSG_DONTWAIT) };
    n >= 0
  }

  /// Writes bytes `seal` made to the socket.
  fn send(&mut self, wire: &[u8]) -> io::Result<usize> {
    match self {
      Io::Plain(s) => s.write(wire),
      Io::Udp(s) => s.send(wire),
      #[cfg(feature = "rustls")]
      Io::Tls(t) => t.0.write(wire),
      #[cfg(feature = "native-tls")]
      Io::Native(n) => n.sock.write(wire),
      #[cfg(any(feature = "rustls", feature = "native-tls"))]
      Io::Nested(n) => n.under.io.send(wire),
      #[cfg(shuttle)]
      Io::Model(pipe) => {
        pipe.send(wire);
        Ok(wire.len())
      }
    }
  }
}

#[cfg(feature = "rustls")]
fn tls_read(under: &mut impl Read, tls: &mut rustls::Connection, buf: &mut [u8]) -> io::Result<usize> {
  loop {
    match tls.reader().read(buf) {
      Ok(n) => return Ok(n),
      Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
      Err(e) => return Err(e),
    }
    tls.read_tls(under)?;
    tls.process_new_packets().map_err(io::Error::other)?;
  }
}

#[cfg(feature = "rustls")]
fn tls_seal(tls: &mut rustls::Connection, pending: &mut BytesMut, wire: &mut BytesMut) -> io::Result<()> {
  let mut out = Vec::new();
  let mut from = 0;
  // rustls holds at most its buffer limit of ciphertext, 64 KiB by default, so plaintext goes in a piece at a
  // time with the ciphertext taken out between pieces.
  while from < pending.len() {
    let taken = tls.writer().write(&pending[from..])?;
    from += taken;
    let drained = tls.wants_write();
    while tls.wants_write() {
      tls.write_tls(&mut out)?;
    }
    if taken == 0 && !drained {
      return Err(io::ErrorKind::WriteZero.into());
    }
  }
  pending.clear();
  while tls.wants_write() {
    tls.write_tls(&mut out)?;
  }
  wire.extend_from_slice(&out);
  Ok(())
}

#[cfg(feature = "rustls")]
fn tls_handshake(under: &mut (impl Read + Write), tls: &mut rustls::Connection) -> io::Result<Option<Interest>> {
  loop {
    while tls.wants_write() {
      match tls.write_tls(under) {
        Ok(_) => {}
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Some(Interest::WRITE)),
        Err(e) => return Err(e),
      }
    }
    if !tls.is_handshaking() {
      return Ok(None);
    }
    match tls.read_tls(under) {
      Ok(0) => return Err(io::ErrorKind::UnexpectedEof.into()),
      Ok(_) => {
        tls.process_new_packets().map_err(io::Error::other)?;
      }
      Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(Some(Interest::READ)),
      Err(e) => return Err(e),
    }
  }
}

/// An `Io` as the byte stream another protocol runs over, such as a proxy's handshake or TLS to the origin behind it.
///
/// `write` takes all it is given and keeps what the socket has no room for. The next `write` or `flush` sends that first and fails with `WouldBlock` while some is left.
pub struct Carrier {
  io: Io,
  wire: BytesMut,
}

impl Carrier {
  /// `io` past its handshake.
  pub fn new(io: Io) -> Self {
    Self { io, wire: BytesMut::new() }
  }

  pub fn fd(&self) -> RawFd {
    self.io.fd()
  }

  /// The transport again, once `flush` has succeeded.
  pub fn into_io(self) -> Io {
    debug_assert!(self.wire.is_empty());
    self.io
  }
}

impl Read for Carrier {
  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    self.io.read(buf)
  }
}

impl Write for Carrier {
  fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
    self.flush()?;
    self.io.seal(&mut BytesMut::from(buf), &mut self.wire)?;
    match self.flush() {
      Err(e) if e.kind() != io::ErrorKind::WouldBlock => Err(e),
      _ => Ok(buf.len()),
    }
  }

  fn flush(&mut self) -> io::Result<()> {
    while !self.wire.is_empty() {
      match self.io.send(&self.wire)? {
        0 => return Err(io::ErrorKind::WriteZero.into()),
        n => self.wire.advance(n),
      }
    }
    Ok(())
  }
}

#[cfg(any(feature = "rustls", feature = "native-tls"))]
enum Inner {
  #[cfg(feature = "rustls")]
  Rustls(rustls::Connection),
  #[cfg(feature = "native-tls")]
  Native(native::NativeTls),
}

/// TLS over a transport that has a protocol of its own.
#[cfg(any(feature = "rustls", feature = "native-tls"))]
pub struct Nested {
  under: Carrier,
  inner: Inner,
}

#[cfg(any(feature = "rustls", feature = "native-tls"))]
impl Nested {
  #[cfg(feature = "rustls")]
  pub fn rustls(under: Io, tls: rustls::Connection) -> Self {
    Self { under: Carrier::new(under), inner: Inner::Rustls(tls) }
  }

  #[cfg(feature = "native-tls")]
  pub fn native(under: Io, connector: native_tls::TlsConnector, host: String) -> Self {
    Self { under: Carrier::new(under), inner: Inner::Native(native::NativeTls::new(connector, host)) }
  }

  fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
    match &mut self.inner {
      #[cfg(feature = "rustls")]
      Inner::Rustls(tls) => tls_read(&mut self.under, tls, buf),
      #[cfg(feature = "native-tls")]
      Inner::Native(tls) => tls.read(&mut self.under, buf),
    }
  }

  fn seal(&mut self, pending: &mut BytesMut, wire: &mut BytesMut) -> io::Result<()> {
    let mut sealed = BytesMut::new();
    match &mut self.inner {
      #[cfg(feature = "rustls")]
      Inner::Rustls(tls) => tls_seal(tls, pending, &mut sealed)?,
      #[cfg(feature = "native-tls")]
      Inner::Native(tls) => tls.seal(pending, &mut sealed)?,
    }
    wire.extend_from_slice(&self.under.wire.split());
    self.under.io.seal(&mut sealed, wire)
  }

  fn handshake(&mut self) -> io::Result<Option<Interest>> {
    let waits_for = match &mut self.inner {
      #[cfg(feature = "rustls")]
      Inner::Rustls(tls) => tls_handshake(&mut self.under, tls)?,
      #[cfg(feature = "native-tls")]
      Inner::Native(tls) => tls.handshake(&mut self.under)?,
    };
    match self.under.flush() {
      Ok(()) => Ok(waits_for),
      Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(Some(Interest::WRITE)),
      Err(e) => Err(e),
    }
  }

  fn alpn(&self) -> Option<Vec<u8>> {
    match &self.inner {
      #[cfg(feature = "rustls")]
      Inner::Rustls(tls) => tls.alpn_protocol().map(<[u8]>::to_vec),
      #[cfg(feature = "native-tls")]
      Inner::Native(tls) => tls.alpn(),
    }
  }
}

#[cfg(feature = "native-tls")]
pub mod native {
  //! native-tls owns the stream it encrypts, so it gets two byte buffers and this moves ciphertext between them and the socket.

  use std::collections::VecDeque;
  use std::io::{self, Read, Write};
  use std::net::TcpStream;

  use bytes::BytesMut;
  use native_tls::{HandshakeError, MidHandshakeTlsStream, TlsConnector, TlsStream};

  use crate::wait::Interest;

  #[derive(Default)]
  pub struct Mem {
    inbound: VecDeque<u8>,
    outbound: Vec<u8>,
    eof: bool,
    /// The TLS library asked for more after `eof`, so no `close_notify` had come.
    cut_off: bool,
  }

  impl Read for Mem {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
      if self.inbound.is_empty() {
        self.cut_off = self.eof;
        return if self.eof { Ok(0) } else { Err(io::ErrorKind::WouldBlock.into()) };
      }
      let n = buf.len().min(self.inbound.len());
      for (slot, byte) in buf.iter_mut().zip(self.inbound.drain(..n)) {
        *slot = byte;
      }
      Ok(n)
    }
  }

  impl Write for Mem {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
      self.outbound.extend_from_slice(buf);
      Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
      Ok(())
    }
  }

  enum State {
    Start(TlsConnector, String),
    Mid(MidHandshakeTlsStream<Mem>),
    Ready(TlsStream<Mem>),
    Failed,
  }

  pub struct NativeIo {
    pub sock: TcpStream,
    tls: NativeTls,
  }

  /// The TLS side alone, over any stream that does not block.
  pub(super) struct NativeTls {
    state: State,
  }

  /// Writes `mem`'s ciphertext to the socket. Returns whether all of it went.
  fn write_out(sock: &mut impl Write, mem: &mut Mem) -> io::Result<bool> {
    while !mem.outbound.is_empty() {
      match sock.write(&mem.outbound) {
        Ok(0) => return Err(io::ErrorKind::WriteZero.into()),
        Ok(n) => {
          mem.outbound.drain(..n);
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
        Err(e) => return Err(e),
      }
    }
    Ok(true)
  }

  /// Reads ciphertext from the socket into `mem`. Returns whether anything arrived, the end included.
  fn read_in(sock: &mut impl Read, mem: &mut Mem) -> io::Result<bool> {
    let mut buf = [0u8; 16 * 1024];
    match sock.read(&mut buf) {
      Ok(0) => {
        mem.eof = true;
        Ok(true)
      }
      Ok(n) => {
        mem.inbound.extend(&buf[..n]);
        Ok(true)
      }
      Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(false),
      Err(e) => Err(e),
    }
  }

  fn failure(e: native_tls::Error) -> io::Error {
    io::Error::other(e.to_string())
  }

  impl NativeIo {
    pub fn new(sock: TcpStream, connector: TlsConnector, host: String) -> Self {
      Self { sock, tls: NativeTls::new(connector, host) }
    }

    pub fn handshake(&mut self) -> io::Result<Option<Interest>> {
      self.tls.handshake(&mut self.sock)
    }

    pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
      self.tls.read(&mut self.sock, buf)
    }

    pub fn seal(&mut self, pending: &mut BytesMut, wire: &mut BytesMut) -> io::Result<()> {
      self.tls.seal(pending, wire)
    }

    pub fn alpn(&self) -> Option<Vec<u8>> {
      self.tls.alpn()
    }
  }

  impl NativeTls {
    pub(super) fn new(connector: TlsConnector, host: String) -> Self {
      Self { state: State::Start(connector, host) }
    }

    pub(super) fn handshake(&mut self, under: &mut (impl Read + Write)) -> io::Result<Option<Interest>> {
      loop {
        self.state = match std::mem::replace(&mut self.state, State::Failed) {
          State::Start(connector, host) => match connector.connect(&host, Mem::default()) {
            Ok(tls) => State::Ready(tls),
            Err(HandshakeError::WouldBlock(mid)) => State::Mid(mid),
            Err(HandshakeError::Failure(e)) => return Err(failure(e)),
          },
          State::Mid(mut mid) => {
            if !write_out(under, mid.get_mut())? {
              self.state = State::Mid(mid);
              return Ok(Some(Interest::WRITE));
            }
            if !read_in(under, mid.get_mut())? {
              self.state = State::Mid(mid);
              return Ok(Some(Interest::READ));
            }
            match mid.handshake() {
              Ok(tls) => State::Ready(tls),
              Err(HandshakeError::WouldBlock(mid)) => State::Mid(mid),
              Err(HandshakeError::Failure(e)) => return Err(failure(e)),
            }
          }
          State::Ready(mut tls) => {
            let drained = write_out(under, tls.get_mut())?;
            self.state = State::Ready(tls);
            return Ok(if drained { None } else { Some(Interest::WRITE) });
          }
          State::Failed => return Err(io::Error::other("tls handshake failed")),
        };
      }
    }

    pub(super) fn read(&mut self, under: &mut (impl Read + Write), buf: &mut [u8]) -> io::Result<usize> {
      let State::Ready(tls) = &mut self.state else { return Err(io::ErrorKind::NotConnected.into()) };
      loop {
        match tls.read(buf) {
          // Security.framework reports a close without a notify as a clean end.
          Ok(0) if tls.get_ref().cut_off => return Err(io::ErrorKind::UnexpectedEof.into()),
          Ok(n) => return Ok(n),
          Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
            write_out(under, tls.get_mut())?;
            if tls.get_ref().eof && tls.get_ref().inbound.is_empty() {
              return Err(io::ErrorKind::UnexpectedEof.into());
            }
            if !read_in(under, tls.get_mut())? {
              return Err(io::ErrorKind::WouldBlock.into());
            }
          }
          Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => return Err(io::ErrorKind::UnexpectedEof.into()),
          Err(e) => return Err(e),
        }
      }
    }

    pub(super) fn seal(&mut self, pending: &mut BytesMut, wire: &mut BytesMut) -> io::Result<()> {
      let State::Ready(tls) = &mut self.state else { return Err(io::ErrorKind::NotConnected.into()) };
      if !pending.is_empty() {
        tls.write_all(pending)?;
        pending.clear();
      }
      wire.extend_from_slice(&tls.get_mut().outbound);
      tls.get_mut().outbound.clear();
      Ok(())
    }

    pub(super) fn alpn(&self) -> Option<Vec<u8>> {
      match &self.state {
        State::Ready(tls) => tls.negotiated_alpn().ok().flatten(),
        _ => None,
      }
    }
  }
}

/// An in-memory connection for the shuttle models: the client side is an `Io`, the server side is driven by the model.
#[cfg(shuttle)]
pub mod model {
  use std::collections::VecDeque;
  use std::io;
  use std::task::Poll;

  use crate::notify::Waiter;
  use crate::sync::{Mutex, thread};
  use crate::wait::Interest;

  #[derive(Default)]
  struct State {
    to_client: VecDeque<u8>,
    to_server: Vec<u8>,
    eof: bool,
    client_waiters: Vec<Waiter>,
    server_waiters: Vec<Waiter>,
  }

  #[derive(Default)]
  pub struct Pipe {
    state: Mutex<State>,
  }

  fn wake(waiters: &mut Vec<Waiter>) {
    for mut w in waiters.drain(..) {
      w.wake();
    }
  }

  impl Pipe {
    pub fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
      let mut st = self.state.lock();
      if st.to_client.is_empty() {
        return if st.eof { Ok(0) } else { Err(io::ErrorKind::WouldBlock.into()) };
      }
      let n = buf.len().min(st.to_client.len());
      for (slot, b) in buf.iter_mut().zip(st.to_client.drain(..n)) {
        *slot = b;
      }
      Ok(n)
    }

    pub fn send(&self, data: &[u8]) {
      let mut st = self.state.lock();
      st.to_server.extend_from_slice(data);
      wake(&mut st.server_waiters);
    }

    fn ready(st: &State, interest: Interest) -> bool {
      interest.write || !st.to_client.is_empty() || st.eof
    }

    pub fn block(&self, interest: Interest) {
      loop {
        {
          let mut st = self.state.lock();
          if Self::ready(&st, interest) {
            return;
          }
          st.client_waiters.push(Waiter::Thread(thread::current()));
        }
        thread::park();
      }
    }

    pub async fn wait_async(&self, interest: Interest) {
      std::future::poll_fn(|cx| {
        let mut st = self.state.lock();
        if Self::ready(&st, interest) {
          return Poll::Ready(());
        }
        st.client_waiters.push(Waiter::Task(cx.waker().clone()));
        Poll::Pending
      })
      .await
    }

    /// Server side: waits for request bytes and takes them all. Empty once the client side is closed.
    pub fn take_requests(&self) -> Vec<u8> {
      loop {
        {
          let mut st = self.state.lock();
          if !st.to_server.is_empty() || st.eof {
            return std::mem::take(&mut st.to_server);
          }
          st.server_waiters.push(Waiter::Thread(thread::current()));
        }
        thread::park();
      }
    }

    /// Server side: delivers response bytes to the client.
    pub fn respond(&self, data: &[u8]) {
      let mut st = self.state.lock();
      st.to_client.extend(data);
      wake(&mut st.client_waiters);
    }

    /// Ends both directions.
    pub fn close(&self) {
      let mut st = self.state.lock();
      st.eof = true;
      wake(&mut st.client_waiters);
      wake(&mut st.server_waiters);
    }
  }
}
