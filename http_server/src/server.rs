//! The server: accept loops on TCP and UDP, TLS with ALPN and graceful shutdown.

use std::net::{SocketAddr, TcpListener};
#[cfg(feature = "http3")]
use std::net::UdpSocket;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use fibre_http_core::io::Io;
use fibre_http_core::wait::Registration;
use http::Version;
use tokio::sync::{Notify, watch};

use crate::Error;
use crate::driver::{StreamConfig, run_stream};
use crate::engine::ServerEngine;
use crate::request::{ConnInfo, Handler};
use crate::tls::{HandshakeFailure, HandshakeObserver, Presented, TlsConfig};

const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

pub struct ServerBuilder {
  tls: Option<TlsConfig>,
  http2: bool,
  h2_max_streams: u32,
  handshake_timeout: Duration,
  idle_timeout: Option<Duration>,
  on_handshake_failure: Option<HandshakeObserver>,
}

impl Default for ServerBuilder {
  fn default() -> Self {
    Self { tls: None, http2: true, h2_max_streams: 256, handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT, idle_timeout: Some(DEFAULT_IDLE_TIMEOUT), on_handshake_failure: None }
  }
}

impl ServerBuilder {
  /// Serves TCP connections over TLS with these certificates. HTTP/3 needs it too. Without it TCP connections are plain HTTP/1.1.
  pub fn tls(mut self, tls: TlsConfig) -> Self {
    self.tls = Some(tls);
    self
  }

  /// Whether TLS offers `h2` through ALPN, on by default with the `http2` feature.
  pub fn http2(mut self, on: bool) -> Self {
    self.http2 = on;
    self
  }

  /// The most requests one HTTP/2 connection carries at once, 256 by default.
  pub fn http2_max_concurrent_streams(mut self, max: u32) -> Self {
    self.h2_max_streams = max;
    self
  }

  /// How long a TLS handshake may take before the connection is dropped, 10 s by default.
  pub fn handshake_timeout(mut self, timeout: Duration) -> Self {
    self.handshake_timeout = timeout;
    self
  }

  /// How long a TCP connection may sit with no request in progress before it is closed, 60 s by default. `None` keeps it open.
  pub fn idle_timeout(mut self, timeout: Option<Duration>) -> Self {
    self.idle_timeout = timeout;
    self
  }

  /// Called once for each TLS handshake that fails or times out, over TCP or QUIC, on the task that ran it. Keep it short: it holds up that task.
  pub fn on_handshake_failure(mut self, f: impl Fn(&HandshakeFailure) + Send + Sync + 'static) -> Self {
    self.on_handshake_failure = Some(Arc::new(f));
    self
  }

  pub fn build<H: Handler>(self, handler: H) -> Result<Server<H>, Error> {
    #[allow(unused_mut)]
    let mut alpn = Vec::new();
    #[cfg(feature = "http2")]
    if self.http2 {
      alpn.push(b"h2".to_vec());
    }
    #[cfg(feature = "http1")]
    alpn.push(b"http/1.1".to_vec());
    let tcp_tls = self.tls.as_ref().map(|t| t.rustls(alpn)).transpose()?;
    let (stop, _) = watch::channel(false);
    Ok(Server {
      inner: Arc::new(Inner {
        handler: Arc::new(handler),
        tls: self.tls,
        tcp_tls,
        h2_max_streams: self.h2_max_streams,
        handshake_timeout: self.handshake_timeout,
        idle_timeout: self.idle_timeout,
        on_handshake_failure: self.on_handshake_failure,
        stop,
        tasks: AtomicUsize::new(0),
        done: Notify::new(),
      }),
    })
  }
}

struct Inner<H> {
  handler: Arc<H>,
  tls: Option<TlsConfig>,
  tcp_tls: Option<Arc<rustls::ServerConfig>>,
  #[cfg_attr(not(feature = "http2"), allow(dead_code))]
  h2_max_streams: u32,
  handshake_timeout: Duration,
  idle_timeout: Option<Duration>,
  on_handshake_failure: Option<HandshakeObserver>,
  stop: watch::Sender<bool>,
  /// Accept loops and connections still running.
  tasks: AtomicUsize,
  done: Notify,
}

/// Counts a running task for `Server::closed`.
struct Task<H>(Arc<Inner<H>>);

impl<H> Task<H> {
  fn new(inner: &Arc<Inner<H>>) -> Self {
    inner.tasks.fetch_add(1, Ordering::SeqCst);
    Task(inner.clone())
  }
}

impl<H> Drop for Task<H> {
  fn drop(&mut self) {
    if self.0.tasks.fetch_sub(1, Ordering::SeqCst) == 1 {
      self.0.done.notify_waiters();
    }
  }
}

/// A server answering requests with one handler. Clones share it. Serving needs a tokio runtime.
pub struct Server<H> {
  inner: Arc<Inner<H>>,
}

impl<H> Clone for Server<H> {
  fn clone(&self) -> Self {
    Self { inner: self.inner.clone() }
  }
}

impl Server<()> {
  pub fn builder() -> ServerBuilder {
    ServerBuilder::default()
  }
}

impl<H: Handler> Server<H> {
  /// Accepts TCP connections on `listener` in a task on the current tokio runtime. Returns the address it listens on.
  pub fn serve_tcp(&self, listener: TcpListener) -> Result<SocketAddr, Error> {
    listener.set_nonblocking(true)?;
    let addr = listener.local_addr()?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    let task = Task::new(&self.inner);
    let mut stop = self.inner.stop.subscribe();
    tokio::spawn(async move {
      let inner = task.0.clone();
      loop {
        if *stop.borrow() {
          break;
        }
        tokio::select! {
          accepted = listener.accept() => {
            let Ok((sock, peer)) = accepted else {
              // Out of descriptors, for one: accepting again at once would spin.
              tokio::time::sleep(std::time::Duration::from_millis(10)).await;
              continue;
            };
            let conn = Task::new(&inner);
            tokio::spawn(async move {
              let inner = conn.0.clone();
              accept_tcp(inner, sock, peer, None).await;
              drop(conn);
            });
          }
          _ = stop.changed() => {}
        }
      }
      drop(listener);
      drop(task);
    });
    Ok(addr)
  }

  /// Binds `addr` and serves TCP on it. Returns the bound address.
  pub fn bind_tcp(&self, addr: impl std::net::ToSocketAddrs) -> Result<SocketAddr, Error> {
    self.serve_tcp(TcpListener::bind(addr)?)
  }

  /// Serves one TCP connection accepted elsewhere until it closes, TLS handshake included when the builder has `tls`. Handlers see `peer` and `local` as the connection's addresses, so a caller that read a PROXY header passes the addresses it announced. `shutdown` and `closed` cover the connection as they cover accepted ones.
  pub async fn serve_connection(&self, sock: tokio::net::TcpStream, peer: SocketAddr, local: SocketAddr) {
    if *self.inner.stop.borrow() {
      return;
    }
    let task = Task::new(&self.inner);
    accept_tcp(task.0.clone(), sock, peer, Some(local)).await;
    drop(task);
  }

  /// Serves HTTP/3 on `socket` in a task on the current tokio runtime. Needs `tls`. Returns the address it listens on.
  #[cfg(feature = "http3")]
  pub fn serve_udp(&self, socket: UdpSocket) -> Result<SocketAddr, Error> {
    self.serve_udp_until(socket, std::future::pending())
  }

  /// [`serve_udp`](Self::serve_udp) until `stop` completes. Then this socket alone shuts down as `shutdown` would: its connections get GOAWAY, and the socket closes once they have finished.
  #[cfg(feature = "http3")]
  pub fn serve_udp_until(&self, socket: UdpSocket, stop: impl std::future::Future<Output = ()> + Send + 'static) -> Result<SocketAddr, Error> {
    let tls = self.inner.tls.clone().ok_or_else(|| Error::Tls("HTTP/3 needs a TLS configuration".into()))?;
    socket.set_nonblocking(true)?;
    let addr = socket.local_addr()?;
    let endpoint = crate::h3::Endpoint::per_connection(tls.quic()?, self.inner.on_handshake_failure.clone());
    let task = Task::new(&self.inner);
    let (socket_stop, socket_stopped) = watch::channel(false);
    let mut server_stop = self.inner.stop.subscribe();
    let handler = self.inner.handler.clone();
    tokio::spawn(async move {
      let quic = crate::quic::run_quic(endpoint, socket, handler, socket_stopped);
      let stop_either = async {
        tokio::select! {
          _ = stop => {}
          _ = server_stop.wait_for(|stopped| *stopped) => {}
        }
        let _ = socket_stop.send(true);
        std::future::pending::<()>().await
      };
      tokio::select! {
        _ = quic => {}
        _ = stop_either => {}
      }
      drop(task);
    });
    Ok(addr)
  }

  /// Binds `addr` and serves HTTP/3 on it. Returns the bound address.
  #[cfg(feature = "http3")]
  pub fn bind_udp(&self, addr: impl std::net::ToSocketAddrs) -> Result<SocketAddr, Error> {
    self.serve_udp(UdpSocket::bind(addr)?)
  }

  /// Stops accepting connections and asks every open connection to finish what it has in progress and close: HTTP/1.1 closes after the current response, HTTP/2 and HTTP/3 send GOAWAY.
  pub fn shutdown(&self) {
    self.inner.stop.send_replace(true);
  }

  /// Waits until every accept loop and connection has ended.
  pub async fn closed(&self) {
    loop {
      let notified = self.inner.done.notified();
      if self.inner.tasks.load(Ordering::SeqCst) == 0 {
        return;
      }
      notified.await;
    }
  }

  /// Accept loops and connections still running.
  pub fn running(&self) -> usize {
    self.inner.tasks.load(Ordering::SeqCst)
  }
}

async fn accept_tcp<H: Handler>(inner: Arc<Inner<H>>, sock: tokio::net::TcpStream, peer: SocketAddr, local: Option<SocketAddr>) {
  let Ok(sock) = sock.into_std() else { return };
  let _ = sock.set_nodelay(true);
  if sock.set_nonblocking(true).is_err() {
    return;
  }
  let local = local.unwrap_or_else(|| sock.local_addr().unwrap_or(peer));
  let reg = Registration::default();
  let (io, alpn, server_name, cert_names) = match (&inner.tcp_tls, &inner.tls) {
    (Some(base), Some(tls)) => {
      let (config, presented) = Presented::config(tls, base);
      let Ok(conn) = rustls::ServerConnection::new(config) else { return };
      let mut io = Io::Tls(Box::new((sock, conn.into())));
      let deadline = Instant::now() + inner.handshake_timeout;
      let failed = |io: &Io, timed_out: bool| {
        if let Some(observer) = &inner.on_handshake_failure {
          observer(&HandshakeFailure { peer, server_name: io.server_name().map(str::to_owned), timed_out, quic: false });
        }
      };
      loop {
        match io.handshake() {
          Ok(None) => break,
          Ok(Some(interest)) => match reg.wait(io.fd(), interest, Some(deadline)).await {
            Ok(true) => {}
            Ok(false) => return failed(&io, true),
            Err(_) => return failed(&io, false),
          },
          Err(_) => return failed(&io, false),
        }
      }
      let server_name = io.server_name().map(str::to_owned);
      let alpn = io.alpn();
      (io, alpn, server_name, presented.names())
    }
    _ => (Io::Plain(sock), None, None, Arc::from(Vec::new())),
  };
  let tls = matches!(io, Io::Tls(_));
  let (engine, version): (Box<dyn ServerEngine + Send>, Version) = match alpn.as_deref() {
    #[cfg(feature = "http2")]
    Some(b"h2") => (Box::new(crate::h2::Engine::with_max_concurrent_streams(inner.h2_max_streams)), Version::HTTP_2),
    #[cfg(feature = "http1")]
    _ => (Box::new(crate::h1::Engine::new()), Version::HTTP_11),
    #[cfg(not(feature = "http1"))]
    _ => return,
  };
  let info = Arc::new(ConnInfo { peer, local, server_name, cert_names, version, tls });
  let config = StreamConfig { idle_timeout: inner.idle_timeout };
  run_stream(engine, io, reg, info, inner.handler.clone(), inner.stop.subscribe(), config).await;
}
