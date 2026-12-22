//! Opening a connection: resolve, connect, TLS and the engine the handshake agreed on.

use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::Error;
use crate::conn::{Conn, Proto};
use crate::engine::Engine;
use crate::io::Io;
use crate::pool::Key;
use crate::wait::{self, Registration};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an HTTP/3 handshake learnt from Alt-Svc may take before the origin is used over TCP instead.
#[cfg(feature = "http3")]
const H3_FALLBACK_TIMEOUT: Duration = Duration::from_secs(1);

/// HTTP/3 settings shared by every connection a client dials.
#[cfg(feature = "http3")]
#[derive(Clone)]
pub(crate) struct H3 {
  pub quic: quinn_proto::ClientConfig,
  /// Every `https://` origin is dialled over HTTP/3, with no fallback.
  pub prior_knowledge: bool,
  /// An origin's `Alt-Svc` advertisement moves its next connection to HTTP/3.
  pub alt_svc: bool,
}

/// Where an HTTP/3 connection for an origin goes.
#[cfg_attr(not(feature = "http3"), allow(dead_code))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct H3Target {
  pub host: String,
  pub port: u16,
  /// Learnt from Alt-Svc: a failure marks the alternative broken and the request goes over TCP.
  pub fallback: bool,
}

#[derive(Clone)]
pub(crate) struct Dialer {
  #[cfg(feature = "rustls")]
  pub tls: Option<Arc<rustls::ClientConfig>>,
  /// Set when HTTPS goes through native-tls instead of rustls.
  #[cfg(feature = "native-tls")]
  pub native: Option<native_tls::TlsConnector>,
  pub h2_prior_knowledge: bool,
  /// HTTP/2 PING interval and PONG timeout.
  #[cfg_attr(not(feature = "http2"), allow(dead_code))]
  pub h2_keep_alive: Option<(Duration, Duration)>,
  pub proxies: crate::proxy::Proxies,
  pub user_agent: String,
  /// Bounds the whole dial. `None` leaves only the TCP connect bounded, by `CONNECT_TIMEOUT`.
  pub connect_timeout: Option<Duration>,
  #[cfg(feature = "http3")]
  pub h3: Option<H3>,
}

/// Where the TCP connection goes: the tunnel's proxy, or the key's host, which is the proxy for a forwarded key.
fn endpoint(key: &Key) -> (&str, u16) {
  match &key.via {
    Some(via) if via.tunnel => (via.proxy.host.as_str(), via.proxy.port),
    _ => (key.host.as_str(), key.port),
  }
}

/// The time left until `deadline`, at most `cap`.
fn remaining(deadline: Option<Instant>, cap: Duration) -> Result<Duration, Error> {
  match deadline {
    Some(d) => {
      let now = Instant::now();
      if now >= d {
        return Err(Error::Timeout);
      }
      Ok((d - now).min(cap))
    }
    None => Ok(cap),
  }
}

impl Dialer {
  /// The most one TCP connect or QUIC handshake may take.
  fn connect_cap(&self) -> Duration {
    self.connect_timeout.unwrap_or(CONNECT_TIMEOUT)
  }
}

/// The sooner of the request's deadline and the connect timeout's.
fn dial_deadline(dialer: &Dialer, deadline: Option<Instant>) -> Option<Instant> {
  let Some(timeout) = dialer.connect_timeout else { return deadline };
  let connect = Instant::now() + timeout;
  Some(deadline.map_or(connect, |d| d.min(connect)))
}

fn transport(dialer: &Dialer, key: &Key, sock: TcpStream) -> Result<Io, Error> {
  sock.set_nodelay(true)?;
  sock.set_nonblocking(true)?;
  if !key.https {
    return Ok(Io::Plain(sock));
  }
  #[cfg(feature = "native-tls")]
  if let Some(connector) = dialer.native.clone() {
    return Ok(Io::Native(Box::new(crate::io::native::NativeIo::new(sock, connector, key.host.clone()))));
  }
  #[cfg(feature = "rustls")]
  {
    let config = dialer.tls.clone().ok_or_else(|| Error::Tls("no TLS configuration".into()))?;
    let name = rustls::pki_types::ServerName::try_from(key.host.clone()).map_err(|e| Error::Tls(e.to_string()))?;
    let tls = rustls::ClientConnection::new(config, name).map_err(|e| Error::Tls(e.to_string()))?;
    Ok(Io::Tls(Box::new((sock, tls.into()))))
  }
  #[cfg(not(feature = "rustls"))]
  {
    let _ = dialer;
    Err(Error::Tls("https needs the rustls feature".into()))
  }
}

#[cfg_attr(not(all(feature = "http1", feature = "http2")), allow(unreachable_code, unused_variables))]
fn finish(dialer: &Dialer, key: &Key, io: Io, reg: Registration) -> Result<Arc<Conn>, Error> {
  let h2 = match io.alpn() {
    Some(p) => p == b"h2",
    None => !key.https && dialer.h2_prior_knowledge && key.via.is_none(),
  };
  let (engine, proto): (Box<dyn Engine + Send>, Proto) = if h2 {
    #[cfg(feature = "http2")]
    {
      let engine = match dialer.h2_keep_alive {
        Some((interval, timeout)) => crate::h2::Engine::new().keep_alive(interval, timeout),
        None => crate::h2::Engine::new(),
      };
      (Box::new(engine), Proto::H2)
    }
    #[cfg(not(feature = "http2"))]
    {
      return Err(Error::Protocol("server chose HTTP/2 but the http2 feature is off".into()));
    }
  } else {
    #[cfg(feature = "http1")]
    {
      let engine = if key.forwarded().is_some() { crate::h1::Engine::absolute_form() } else { crate::h1::Engine::new() };
      (Box::new(engine), Proto::H1)
    }
    #[cfg(not(feature = "http1"))]
    {
      return Err(Error::Protocol("HTTP/1.1 needs the http1 feature".into()));
    }
  };
  Ok(Conn::new(engine, io, proto, reg))
}

pub(crate) fn dial_sync(dialer: &Dialer, key: &Key, deadline: Option<Instant>) -> Result<Arc<Conn>, Error> {
  let deadline = dial_deadline(dialer, deadline);
  let (host, port) = endpoint(key);
  let addrs: Vec<SocketAddr> = (host, port).to_socket_addrs()?.collect();
  let mut last = Error::Io(format!("no address for {host}"));
  let mut sock = None;
  for addr in addrs {
    match TcpStream::connect_timeout(&addr, remaining(deadline, dialer.connect_cap())?) {
      Ok(s) => {
        sock = Some(s);
        break;
      }
      Err(e) => last = e.into(),
    }
  }
  let mut sock = sock.ok_or(last)?;
  if let Some(via) = key.via.as_ref().filter(|v| v.tunnel) {
    sock.set_nonblocking(true)?;
    crate::proxy::connect_tunnel_sync(&mut sock, &via.proxy, &key.host, key.port, &dialer.user_agent, deadline)?;
  }
  let mut io = transport(dialer, key, sock)?;
  while let Some(interest) = io.handshake().map_err(|e| Error::Tls(e.to_string()))? {
    if !wait::block(io.fd(), interest, deadline)? {
      return Err(Error::Timeout);
    }
  }
  finish(dialer, key, io, Registration::default())
}

/// A connection being opened one step at a time by callers that do not wait for it.
pub(crate) struct Opening {
  step: Option<Step>,
  dialer: Dialer,
  key: Key,
  deadline: Instant,
}

enum Step {
  Connecting(TcpStream),
  Handshaking(Io),
}

impl Opening {
  /// Starts connecting to the address `peer` is connected to, which needs no lookup.
  pub(crate) fn start(dialer: &Dialer, key: &Key, peer: RawFd) -> io::Result<Self> {
    let deadline = Instant::now() + dialer.connect_cap();
    Ok(Self { step: Some(Step::Connecting(connect_beside(peer)?)), dialer: dialer.clone(), key: key.clone(), deadline })
  }

  /// Does what can be done without waiting. `None` while the connection is not open yet.
  pub(crate) fn advance(&mut self) -> Result<Option<Arc<Conn>>, Error> {
    if Instant::now() >= self.deadline {
      return Err(Error::Timeout);
    }
    loop {
      match self.step.take() {
        Some(Step::Connecting(sock)) => {
          if !writable(sock.as_raw_fd())? {
            self.step = Some(Step::Connecting(sock));
            return Ok(None);
          }
          if let Some(e) = sock.take_error()? {
            return Err(e.into());
          }
          self.step = Some(Step::Handshaking(transport(&self.dialer, &self.key, sock)?));
        }
        Some(Step::Handshaking(mut io)) => {
          if io.handshake().map_err(|e| Error::Tls(e.to_string()))?.is_some() {
            self.step = Some(Step::Handshaking(io));
            return Ok(None);
          }
          return finish(&self.dialer, &self.key, io, Registration::default()).map(Some);
        }
        None => return Err(Error::Closed),
      }
    }
  }
}

fn writable(fd: RawFd) -> io::Result<bool> {
  let mut pfd = libc::pollfd { fd, events: libc::POLLOUT, revents: 0 };
  // SAFETY: `pfd` is one valid pollfd.
  match unsafe { libc::poll(&mut pfd, 1, 0) } {
    0 => Ok(false),
    n if n > 0 => Ok(true),
    _ => match io::Error::last_os_error() {
      e if e.kind() == io::ErrorKind::Interrupted => Ok(false),
      e => Err(e),
    },
  }
}

/// A non-blocking socket connecting to the peer of the connected socket `peer`.
fn connect_beside(peer: RawFd) -> io::Result<TcpStream> {
  let check = |r: libc::c_int| if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) };
  // SAFETY: `addr` and `len` are valid for getpeername to fill and hold the address connect reads. `sock` owns the new descriptor.
  unsafe {
    let mut addr: libc::sockaddr_storage = std::mem::zeroed();
    let mut len = size_of::<libc::sockaddr_storage>() as libc::socklen_t;
    check(libc::getpeername(peer, (&raw mut addr).cast(), &mut len))?;
    let sock = TcpStream::from_raw_fd(check(libc::socket(addr.ss_family.into(), libc::SOCK_STREAM, 0))?);
    let fd = sock.as_raw_fd();
    check(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC))?;
    #[cfg(target_vendor = "apple")]
    {
      let on: libc::c_int = 1;
      check(libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, (&raw const on).cast(), size_of::<libc::c_int>() as libc::socklen_t))?;
    }
    sock.set_nonblocking(true)?;
    match check(libc::connect(fd, (&raw const addr).cast(), len)) {
      Err(e) if !matches!(e.raw_os_error(), Some(libc::EINPROGRESS | libc::EINTR)) => Err(e),
      _ => Ok(sock),
    }
  }
}

/// The addresses for `host`, through hickory when that feature is on and the OS resolver on tokio's blocking pool otherwise.
async fn lookup_async(host: &str, port: u16) -> Result<Vec<SocketAddr>, Error> {
  if let Ok(ip) = host.parse::<std::net::IpAddr>() {
    return Ok(vec![SocketAddr::new(ip, port)]);
  }
  #[cfg(feature = "hickory")]
  {
    static RESOLVER: std::sync::OnceLock<Result<hickory_resolver::TokioResolver, String>> = std::sync::OnceLock::new();
    let resolver = RESOLVER.get_or_init(|| hickory_resolver::TokioResolver::builder_tokio().and_then(|b| b.build()).map_err(|e| e.to_string()));
    let resolver = resolver.as_ref().map_err(|e| Error::Io(format!("resolver: {e}")))?;
    let ips = resolver.lookup_ip(host).await.map_err(|e| Error::Io(format!("lookup {host}: {e}")))?;
    Ok(ips.iter().map(|ip| SocketAddr::new(ip, port)).collect())
  }
  #[cfg(not(feature = "hickory"))]
  Ok(tokio::net::lookup_host((host, port)).await?.collect())
}

pub(crate) async fn dial_async(dialer: &Dialer, key: &Key, deadline: Option<Instant>) -> Result<Arc<Conn>, Error> {
  let deadline = dial_deadline(dialer, deadline);
  let limit = remaining(deadline, dialer.connect_cap())?;
  let (host, port) = endpoint(key);
  let connect = async {
    let mut last = Error::Io(format!("no address for {host}"));
    for addr in lookup_async(host, port).await? {
      match tokio::net::TcpStream::connect(addr).await {
        Ok(s) => return Ok(s),
        Err(e) => last = e.into(),
      }
    }
    Err(last)
  };
  let sock = match tokio::time::timeout(limit, connect).await {
    Ok(r) => r?,
    Err(_) => return Err(Error::Timeout),
  };
  let mut sock = sock.into_std()?;
  let reg = Registration::default();
  if let Some(via) = key.via.as_ref().filter(|v| v.tunnel) {
    sock.set_nonblocking(true)?;
    let tunnel = crate::proxy::connect_tunnel_async(&mut sock, &reg, &via.proxy, &key.host, key.port, &dialer.user_agent, deadline).await;
    reg.forget();
    tunnel?;
  }
  let mut io = transport(dialer, key, sock)?;
  while let Some(interest) = io.handshake().map_err(|e| Error::Tls(e.to_string()))? {
    if !reg.wait(io.fd(), interest, deadline).await? {
      return Err(Error::Timeout);
    }
  }
  finish(dialer, key, io, reg)
}

#[cfg(feature = "http3")]
fn h3_deadline(dialer: &Dialer, target: &H3Target, deadline: Option<Instant>) -> Result<Instant, Error> {
  let limit = if target.fallback { H3_FALLBACK_TIMEOUT } else { dialer.connect_cap() };
  Ok(Instant::now() + remaining(dial_deadline(dialer, deadline), limit)?)
}

/// A QUIC connection to `addr`, not yet through its handshake.
#[cfg(feature = "http3")]
fn h3_conn(h3: &H3, key: &Key, addr: SocketAddr, reg: Registration) -> Result<Arc<Conn>, Error> {
  let local: SocketAddr = if addr.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { (std::net::Ipv6Addr::UNSPECIFIED, 0).into() };
  let sock = std::net::UdpSocket::bind(local)?;
  sock.connect(addr)?;
  sock.set_nonblocking(true)?;
  let engine = crate::h3::Engine::new(h3.quic.clone(), &key.host, addr, Instant::now())?;
  Ok(Conn::new(Box::new(engine), Io::Udp(sock), Proto::H3, reg))
}

#[cfg(feature = "http3")]
pub(crate) fn dial_h3_sync(dialer: &Dialer, key: &Key, target: &H3Target, deadline: Option<Instant>) -> Result<Arc<Conn>, Error> {
  let h3 = dialer.h3.as_ref().ok_or_else(|| Error::Protocol("HTTP/3 is not configured".into()))?;
  let until = h3_deadline(dialer, target, deadline)?;
  let mut last = Error::Io(format!("no address for {}", target.host));
  for addr in (target.host.as_str(), target.port).to_socket_addrs()? {
    let conn = h3_conn(h3, key, addr, Registration::default())?;
    match conn.established_sync(Some(until)) {
      Ok(()) => return Ok(conn),
      Err(Error::Timeout) => return Err(Error::Timeout),
      Err(e) => last = e,
    }
  }
  Err(last)
}

#[cfg(feature = "http3")]
pub(crate) async fn dial_h3_async(dialer: &Dialer, key: &Key, target: &H3Target, deadline: Option<Instant>) -> Result<Arc<Conn>, Error> {
  let h3 = dialer.h3.as_ref().ok_or_else(|| Error::Protocol("HTTP/3 is not configured".into()))?;
  let until = h3_deadline(dialer, target, deadline)?;
  let mut last = Error::Io(format!("no address for {}", target.host));
  for addr in lookup_async(&target.host, target.port).await? {
    let conn = h3_conn(h3, key, addr, Registration::default())?;
    match conn.established_async(Some(until)).await {
      Ok(()) => return Ok(conn),
      Err(Error::Timeout) => return Err(Error::Timeout),
      Err(e) => last = e,
    }
  }
  Err(last)
}
