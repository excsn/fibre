//! The HTTP/3 driver: one task per UDP socket moves datagrams between the socket and the endpoint and hands each request to the handler.

use std::collections::VecDeque;
use std::io::ErrorKind;
use std::net::SocketAddr;
use std::os::fd::AsRawFd;
use std::sync::Arc;
use std::time::Instant;

use bytes::{Bytes, BytesMut};
use fibre_http_core::wait::{Interest, Registration};

use crate::Error;
use crate::driver::Dispatch;
use crate::engine::{ConnEvent, ExchangeId, Output};
use crate::request::{ConnInfo, Handler};

const DATAGRAM_MAX: usize = 64 * 1024;
/// Datagrams read in one pass before the endpoint's output goes out.
const DATAGRAMS_PER_TURN: usize = 64;

/// Runs an HTTP/3 endpoint on one UDP socket until it has shut down.
pub(crate) async fn run_quic<H: Handler>(mut endpoint: crate::h3::Endpoint, sock: std::net::UdpSocket, cert: crate::tls::TlsConfig, handler: Arc<H>, mut shutdown: tokio::sync::watch::Receiver<bool>) {
  let fd = sock.as_raw_fd();
  let local = sock.local_addr().unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
  let reg = Registration::default();
  let (mut dispatch, mut cmd_rx) = Dispatch::new(handler);
  let mut out = Output::default();
  let mut buf = vec![0u8; DATAGRAM_MAX];
  let mut queue: VecDeque<(SocketAddr, Bytes)> = VecDeque::new();
  let mut shutting = false;
  let mut closed = false;
  let mut info_of = |ep: &crate::h3::Endpoint, id: ExchangeId| {
    let origin = ep.origin(id);
    let server_name = origin.as_ref().and_then(|o| o.server_name.clone());
    let cert_names = cert.select(server_name.as_deref()).names().into();
    Arc::new(ConnInfo {
      peer: origin.map(|o| o.remote).unwrap_or(local),
      local,
      server_name,
      cert_names,
      version: http::Version::HTTP_3,
      tls: true,
    })
  };

  loop {
    let now = Instant::now();
    if !shutting && *shutdown.borrow() {
      shutting = true;
      endpoint.shutdown(&mut out);
    }
    let mut read_blocked = false;
    for _ in 0..DATAGRAMS_PER_TURN {
      match sock.recv_from(&mut buf) {
        Ok((n, from)) => endpoint.on_datagram(now, from, BytesMut::from(&buf[..n]), &mut out),
        Err(e) if e.kind() == ErrorKind::WouldBlock => {
          read_blocked = true;
          break;
        }
        Err(e) if e.kind() == ErrorKind::Interrupted => {}
        Err(_) => {}
      }
    }
    dispatch.events(&mut endpoint, &mut out, &mut info_of, true);
    while let Ok(cmd) = cmd_rx.try_recv() {
      dispatch.command(cmd, &mut endpoint, &mut out, true);
      dispatch.events(&mut endpoint, &mut out, &mut info_of, true);
    }
    if endpoint.next_deadline().is_some_and(|d| d <= now) {
      endpoint.on_tick(now, &mut out);
      dispatch.events(&mut endpoint, &mut out, &mut info_of, true);
    }
    for event in std::mem::take(&mut out.conn) {
      let ConnEvent::Closed(_) = event;
      closed = true;
    }
    out.net.clear();

    queue.extend(endpoint.take_transmits());
    let mut write_blocked = false;
    while let Some((to, data)) = queue.front() {
      match sock.send_to(data, *to) {
        Ok(_) => {
          queue.pop_front();
        }
        Err(e) if e.kind() == ErrorKind::WouldBlock => {
          write_blocked = true;
          break;
        }
        Err(e) if e.kind() == ErrorKind::Interrupted => {}
        // A full interface queue or an unreachable peer drops the datagram, as the network can. QUIC sends it again.
        Err(_) => {
          queue.pop_front();
        }
      }
    }
    if closed && queue.is_empty() {
      break;
    }
    if !out.events.is_empty() {
      continue;
    }

    let deadline = endpoint.next_deadline();
    tokio::select! {
      ready = reg.wait(fd, Interest { read: read_blocked, write: write_blocked }, None), if read_blocked || write_blocked => {
        if ready.is_err() {
          break;
        }
      }
      cmd = cmd_rx.recv() => {
        if let Ok(cmd) = cmd {
          dispatch.command(cmd, &mut endpoint, &mut out, true);
          dispatch.events(&mut endpoint, &mut out, &mut info_of, true);
        }
      }
      _ = tokio::time::sleep_until(deadline.unwrap_or(now).into()), if deadline.is_some() => {}
      _ = shutdown.changed(), if !shutting => {}
    }
  }
  dispatch.abandon(Error::Closed);
  drop(reg);
  drop(sock);
}
