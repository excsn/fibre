//! Opening a connection: resolve, connect, TLS and the engine the handshake agreed on.

use std::collections::VecDeque;
use std::io;
use std::net::{SocketAddr, TcpStream, ToSocketAddrs};
use std::os::fd::{AsRawFd, FromRawFd, RawFd};
use std::sync::Arc;
use std::task::Poll;
use std::time::{Duration, Instant};

use crate::Error;
use crate::conn::{Conn, Proto};
use crate::engine::Engine;
use crate::io::{Carrier, Io};
use crate::pool::Key;
use crate::proxy::{Kind, Tunnel};
use crate::wait::{Interest, Registration};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
/// How long an attempt may take before another starts beside it, the Connection Attempt Delay of RFC 8305 section 5.
const BACKUP_AFTER: Duration = Duration::from_millis(250);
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

/// How TLS connections are made.
#[derive(Clone, Default)]
pub(crate) struct Tls {
  #[cfg(feature = "rustls")]
  pub rustls: Option<Arc<rustls::ClientConfig>>,
  /// Set when TLS goes through native-tls instead of rustls.
  #[cfg(feature = "native-tls")]
  pub native: Option<native_tls::TlsConnector>,
}

impl Tls {
  /// TLS to `host` over `io`, its handshake still to come.
  fn over(&self, io: Io, host: &str) -> Result<Io, Error> {
    #[cfg(feature = "native-tls")]
    if let Some(connector) = self.native.clone() {
      return Ok(match io {
        Io::Plain(sock) => Io::Native(Box::new(crate::io::native::NativeIo::new(sock, connector, host.to_owned()))),
        io => Io::Nested(Box::new(crate::io::Nested::native(io, connector, host.to_owned()))),
      });
    }
    #[cfg(feature = "rustls")]
    {
      let config = self.rustls.clone().ok_or_else(|| Error::Tls("no TLS configuration".into()))?;
      let name = rustls::pki_types::ServerName::try_from(host.to_owned()).map_err(|e| Error::Tls(e.to_string()))?;
      let tls = rustls::ClientConnection::new(config, name).map_err(|e| Error::Tls(e.to_string()))?;
      Ok(match io {
        Io::Plain(sock) => Io::Tls(Box::new((sock, tls.into()))),
        io => Io::Nested(Box::new(crate::io::Nested::rustls(io, tls.into()))),
      })
    }
    #[cfg(not(feature = "rustls"))]
    {
      let _ = (io, host);
      Err(Error::Tls("https needs the rustls feature".into()))
    }
  }
}

#[derive(Clone)]
pub(crate) struct Dialer {
  pub tls: Tls,
  /// For the TLS connection to an `https://` proxy: HTTP/1.1 only and no client certificate. Set when there is such a proxy.
  pub proxy_tls: Option<Tls>,
  pub h2_prior_knowledge: bool,
  /// HTTP/2 PING interval and PONG timeout.
  #[cfg_attr(not(feature = "http2"), allow(dead_code))]
  pub h2_keep_alive: Option<(Duration, Duration)>,
  pub proxies: crate::proxy::Proxies,
  pub user_agent: String,
  /// Bounds the whole dial. `None` is `CONNECT_TIMEOUT`.
  pub connect_timeout: Option<Duration>,
  #[cfg(feature = "http3")]
  pub h3: Option<H3>,
}

/// Where the TCP connection goes: the proxy or the key's host.
fn endpoint(key: &Key) -> (&str, u16) {
  match &key.via {
    Some(via) => (via.proxy.host.as_str(), via.proxy.port),
    None => (key.host.as_str(), key.port),
  }
}

/// The origin, when the proxy is given its address and not its name.
fn looked_up_here(key: &Key) -> Option<(&str, u16)> {
  key.via.as_ref().filter(|v| v.proxy.kind == Kind::Socks5).map(|_| (key.host.as_str(), key.port))
}

/// One way to reach the origin.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Route {
  /// Where the TCP connection goes.
  addr: SocketAddr,
  /// The origin's address, for a proxy that is given one.
  target: Option<SocketAddr>,
}

/// Every address of the origin through every address of the proxy. With no `targets`, `addrs` alone.
fn routes(addrs: Vec<SocketAddr>, targets: Option<Vec<SocketAddr>>) -> Vec<Route> {
  match targets {
    None => addrs.into_iter().map(|addr| Route { addr, target: None }).collect(),
    Some(targets) => targets.into_iter().flat_map(|t| addrs.iter().map(move |&addr| Route { addr, target: Some(t) })).collect(),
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
  /// The most opening one connection may take.
  fn connect_cap(&self) -> Duration {
    self.connect_timeout.unwrap_or(CONNECT_TIMEOUT)
  }
}

/// The sooner of the request's deadline and the connect timeout's.
#[cfg(feature = "http3")]
fn dial_deadline(dialer: &Dialer, deadline: Option<Instant>) -> Option<Instant> {
  let Some(timeout) = dialer.connect_timeout else { return deadline };
  let connect = crate::after(Instant::now(), timeout);
  Some(deadline.map_or(connect, |d| d.min(connect)))
}

#[cfg_attr(not(all(feature = "http1", feature = "http2")), allow(unreachable_code, unused_variables))]
fn finish(dialer: &Dialer, key: &Key, io: Io, reg: Registration) -> Result<Arc<Conn>, Error> {
  let h2 = match io.alpn() {
    Some(p) => p == b"h2",
    None => !key.https && dialer.h2_prior_knowledge && key.forwarded().is_none(),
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
  Ok(Conn::new(engine, io, proto, reg)?)
}

/// The ways a connection for `key` can go.
pub(crate) fn resolve_sync(key: &Key) -> Result<Vec<Route>, Error> {
  let targets = looked_up_here(key).map(|origin| origin.to_socket_addrs()).transpose()?;
  Ok(routes(endpoint(key).to_socket_addrs()?.collect(), targets.map(Iterator::collect)))
}

/// [`resolve_sync`] without blocking, within the connect timeout and `deadline`.
pub(crate) async fn resolve_async(dialer: &Dialer, key: &Key, deadline: Option<Instant>) -> Result<Vec<Route>, Error> {
  let lookups = async {
    let targets = match looked_up_here(key) {
      Some((host, port)) => Some(lookup_async(host, port).await?),
      None => None,
    };
    let (host, port) = endpoint(key);
    Ok(routes(lookup_async(host, port).await?, targets))
  };
  match tokio::time::timeout(remaining(deadline, dialer.connect_cap())?, lookups).await {
    Ok(found) => found,
    Err(_) => Err(Error::Timeout),
  }
}

/// A connection being opened. It belongs to no caller: whoever needs it moves it on with `advance`, waits with `wait_sync` or `wait_async` and can hand it to another caller at any point.
pub(crate) struct Opening {
  dialer: Dialer,
  key: Key,
  untried: VecDeque<Route>,
  attempts: Vec<Attempt>,
  last_start: Instant,
  deadline: Instant,
  /// Whether an attempt that is slow while no other address is left gets a second one at its own.
  repeat: bool,
  failed: Option<Failed>,
}

struct Failed {
  error: Error,
  /// The address could not be connected to, so the next one is worth trying.
  unreachable: bool,
}

impl Opening {
  /// Opens a connection by one of `routes`, within the connect timeout from `since`.
  pub(crate) fn new(dialer: &Dialer, key: &Key, routes: Vec<Route>, since: Instant) -> Self {
    let deadline = crate::after(since, dialer.connect_cap());
    Self { dialer: dialer.clone(), key: key.clone(), untried: routes.into(), attempts: Vec::new(), last_start: since, deadline, repeat: true, failed: None }
  }

  /// Opens another connection to the address the socket `peer` is connected to, which needs no lookup.
  pub(crate) fn beside(dialer: &Dialer, key: &Key, peer: RawFd) -> io::Result<Self> {
    // SAFETY: the caller's connection keeps `peer` open. `ManuallyDrop` leaves closing it to that connection.
    let sock = std::mem::ManuallyDrop::new(unsafe { TcpStream::from_raw_fd(peer) });
    Ok(Self { repeat: false, ..Self::new(dialer, key, vec![Route { addr: sock.peer_addr()?, target: None }], Instant::now()) })
  }

  pub(crate) fn deadline(&self) -> Instant {
    self.deadline
  }

  /// Whether a slow attempt gets another beside it.
  fn has_backup(&self) -> bool {
    !self.untried.is_empty() || (self.repeat && self.attempts.len() == 1)
  }

  fn next_route(&mut self) -> Option<Route> {
    self.untried.pop_front().or_else(|| {
      let [running] = &self.attempts[..] else { return None };
      std::mem::take(&mut self.repeat).then_some(running.route)
    })
  }

  /// Does what can be done without waiting. `None` while the connection is not open yet.
  pub(crate) fn advance(&mut self) -> Result<Option<Arc<Conn>>, Error> {
    let now = Instant::now();
    let mut i = 0;
    while i < self.attempts.len() {
      match self.attempts[i].advance(&self.dialer, &self.key) {
        Ok(Some(conn)) => return Ok(Some(conn)),
        Ok(None) => i += 1,
        Err(failed) => {
          self.attempts.remove(i);
          self.failed = Some(failed);
        }
      }
    }
    if now >= self.deadline {
      return Err(Error::Timeout);
    }
    loop {
      if self.attempts.is_empty() {
        if let Some(failed) = self.failed.take_if(|f| !f.unreachable || self.untried.is_empty()) {
          return Err(failed.error);
        }
      } else if !self.has_backup() || now < self.last_start + BACKUP_AFTER {
        return Ok(None);
      }
      let Some(route) = self.next_route() else {
        return Err(Error::Io(format!("no address for {}", endpoint(&self.key).0)));
      };
      self.last_start = now;
      match connect(route.addr) {
        Ok(sock) => self.attempts.push(Attempt { route, reg: Registration::default(), step: Some(Step::Connecting(sock)), interest: Interest::WRITE }),
        Err(e) => self.failed = Some(Failed { error: e.into(), unreachable: true }),
      }
    }
  }

  /// When there is something to do even if no socket is ready.
  fn wake_at(&self, deadline: Option<Instant>) -> Instant {
    let mut at = self.deadline;
    if self.has_backup() {
      at = at.min(self.last_start + BACKUP_AFTER);
    }
    deadline.map_or(at, |d| d.min(at))
  }

  /// Waits until `advance` has something to do or `deadline` passes.
  pub(crate) fn wait_sync(&self, deadline: Option<Instant>) -> io::Result<()> {
    let mut fds: Vec<_> = self
      .attempts
      .iter()
      .filter_map(|a| Some(libc::pollfd { fd: a.fd()?, events: if a.interest.write { libc::POLLOUT } else { libc::POLLIN }, revents: 0 }))
      .collect();
    let left = self.wake_at(deadline).saturating_duration_since(Instant::now());
    let timeout = left.as_millis().clamp(1, i32::MAX as u128) as i32;
    // SAFETY: `fds` is valid for its length.
    if unsafe { libc::poll(fds.as_mut_ptr(), fds.len() as libc::nfds_t, timeout) } < 0 {
      let e = io::Error::last_os_error();
      if e.kind() != io::ErrorKind::Interrupted {
        return Err(e);
      }
    }
    Ok(())
  }

  /// [`Opening::wait_sync`] on the tokio runtime.
  pub(crate) async fn wait_async(&self, deadline: Option<Instant>) -> io::Result<()> {
    let until = Some(self.wake_at(deadline));
    let mut waits: Vec<_> = self.attempts.iter().filter_map(|a| Some(Box::pin(a.reg.wait(a.fd()?, a.interest, until)))).collect();
    std::future::poll_fn(|cx| {
      for wait in &mut waits {
        if let Poll::Ready(ready) = wait.as_mut().poll(cx) {
          return Poll::Ready(ready.map(|_| ()));
        }
      }
      Poll::Pending
    })
    .await
  }
}

/// One socket on its way to being a connection.
struct Attempt {
  route: Route,
  /// Ahead of `step`, so it goes before the socket it registers closes.
  reg: Registration,
  step: Option<Step>,
  interest: Interest,
}

enum Step {
  Connecting(TcpStream),
  /// The TLS handshake with an `https://` proxy.
  Greeting(Io),
  Tunnelling(Carrier, Tunnel),
  Handshaking(Io),
}

impl Attempt {
  fn fd(&self) -> Option<RawFd> {
    self.step.as_ref().map(|step| match step {
      Step::Connecting(sock) => sock.as_raw_fd(),
      Step::Tunnelling(carrier, _) => carrier.fd(),
      Step::Greeting(io) | Step::Handshaking(io) => io.fd(),
    })
  }

  /// The step after `io` reaches the proxy or, with none, the origin.
  fn reached(&self, dialer: &Dialer, key: &Key, io: Io) -> Result<Step, Error> {
    match key.via.as_ref().filter(|v| v.tunnel) {
      Some(via) => Ok(Step::Tunnelling(Carrier::new(io), Tunnel::new(&via.proxy, &key.host, key.port, self.route.target, &dialer.user_agent)?)),
      None => secure(dialer, key, io),
    }
  }

  fn advance(&mut self, dialer: &Dialer, key: &Key) -> Result<Option<Arc<Conn>>, Failed> {
    let reached = |error: Error| Failed { error, unreachable: false };
    let unreachable = |e: io::Error| Failed { error: e.into(), unreachable: true };
    loop {
      match self.step.take() {
        Some(Step::Connecting(sock)) => {
          if !writable(sock.as_raw_fd()).map_err(unreachable)? {
            self.step = Some(Step::Connecting(sock));
            return Ok(None);
          }
          if let Some(e) = sock.take_error().map_err(unreachable)? {
            return Err(unreachable(e));
          }
          sock.set_nodelay(true).map_err(|e| reached(e.into()))?;
          let io = Io::Plain(sock);
          self.step = Some(match key.via.as_ref().filter(|v| v.proxy.kind == Kind::Https) {
            Some(via) => {
              let tls = dialer.proxy_tls.as_ref().ok_or_else(|| reached(Error::Tls("no TLS configuration for the proxy".into())))?;
              Step::Greeting(tls.over(io, &via.proxy.host).map_err(reached)?)
            }
            None => self.reached(dialer, key, io).map_err(reached)?,
          });
        }
        Some(Step::Greeting(mut io)) => {
          if let Some(interest) = io.handshake().map_err(|e| reached(Error::Tls(format!("proxy: {e}"))))? {
            self.interest = interest;
            self.step = Some(Step::Greeting(io));
            return Ok(None);
          }
          self.step = Some(self.reached(dialer, key, io).map_err(reached)?);
        }
        Some(Step::Tunnelling(mut carrier, mut tunnel)) => {
          if let Some(interest) = tunnel.advance(&mut carrier).map_err(|r| Failed { error: r.error, unreachable: r.unreachable })? {
            self.interest = interest;
            self.step = Some(Step::Tunnelling(carrier, tunnel));
            return Ok(None);
          }
          self.reg.forget();
          self.step = Some(secure(dialer, key, carrier.into_io()).map_err(reached)?);
        }
        Some(Step::Handshaking(mut io)) => {
          if let Some(interest) = io.handshake().map_err(|e| reached(Error::Tls(e.to_string())))? {
            self.interest = interest;
            self.step = Some(Step::Handshaking(io));
            return Ok(None);
          }
          return finish(dialer, key, io, std::mem::take(&mut self.reg)).map(Some).map_err(reached);
        }
        None => return Err(reached(Error::Closed)),
      }
    }
  }
}

/// The step after `io` carries bytes to the origin or to a proxy that takes requests for it.
fn secure(dialer: &Dialer, key: &Key, io: Io) -> Result<Step, Error> {
  Ok(Step::Handshaking(if key.https { dialer.tls.over(io, &key.host)? } else { io }))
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

/// A non-blocking socket connecting to `addr`.
fn connect(addr: SocketAddr) -> io::Result<TcpStream> {
  let check = |r: libc::c_int| if r < 0 { Err(io::Error::last_os_error()) } else { Ok(r) };
  // SAFETY: `sockaddr_storage` is large enough and aligned for either address and all zeroes is a valid one. `sock` owns the new descriptor.
  unsafe {
    let mut storage: libc::sockaddr_storage = std::mem::zeroed();
    let (family, len) = match addr {
      SocketAddr::V4(v4) => {
        let sin = &mut *(&raw mut storage).cast::<libc::sockaddr_in>();
        sin.sin_family = libc::AF_INET as libc::sa_family_t;
        sin.sin_port = v4.port().to_be();
        sin.sin_addr.s_addr = u32::from_ne_bytes(v4.ip().octets());
        (libc::AF_INET, size_of::<libc::sockaddr_in>())
      }
      SocketAddr::V6(v6) => {
        let sin6 = &mut *(&raw mut storage).cast::<libc::sockaddr_in6>();
        sin6.sin6_family = libc::AF_INET6 as libc::sa_family_t;
        sin6.sin6_port = v6.port().to_be();
        sin6.sin6_addr.s6_addr = v6.ip().octets();
        sin6.sin6_flowinfo = v6.flowinfo();
        sin6.sin6_scope_id = v6.scope_id();
        (libc::AF_INET6, size_of::<libc::sockaddr_in6>())
      }
    };
    let sock = TcpStream::from_raw_fd(check(libc::socket(family, libc::SOCK_STREAM, 0))?);
    let fd = sock.as_raw_fd();
    check(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC))?;
    #[cfg(target_vendor = "apple")]
    {
      let on: libc::c_int = 1;
      check(libc::setsockopt(fd, libc::SOL_SOCKET, libc::SO_NOSIGPIPE, (&raw const on).cast(), size_of::<libc::c_int>() as libc::socklen_t))?;
    }
    sock.set_nonblocking(true)?;
    match check(libc::connect(fd, (&raw const storage).cast(), len as libc::socklen_t)) {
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

#[cfg(feature = "http3")]
fn h3_deadline(dialer: &Dialer, target: &H3Target, deadline: Option<Instant>) -> Result<Instant, Error> {
  let limit = if target.fallback { H3_FALLBACK_TIMEOUT } else { dialer.connect_cap() };
  Ok(crate::after(Instant::now(), remaining(dial_deadline(dialer, deadline), limit)?))
}

/// A QUIC connection to `addr`, not yet through its handshake.
#[cfg(feature = "http3")]
fn h3_conn(h3: &H3, key: &Key, addr: SocketAddr, reg: Registration) -> Result<Arc<Conn>, Error> {
  let local: SocketAddr = if addr.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { (std::net::Ipv6Addr::UNSPECIFIED, 0).into() };
  let sock = std::net::UdpSocket::bind(local)?;
  sock.connect(addr)?;
  sock.set_nonblocking(true)?;
  let engine = crate::h3::Engine::new(h3.quic.clone(), &key.host, addr, Instant::now())?;
  Ok(Conn::new(Box::new(engine), Io::Udp(sock), Proto::H3, reg)?)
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
