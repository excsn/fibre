# Usage Guide: fibre_http_core

How to build an engine or a driver on the pieces fibre_http and fibre_http_server share.

## Table of Contents

* [Core Concepts](#core-concepts)
* [Quick Start](#quick-start)
* [Carrying Engine Output](#carrying-engine-output)
* [Reading and Writing a Transport](#reading-and-writing-a-transport)
  * [Plain TCP](#plain-tcp)
  * [The server side of TLS](#the-server-side-of-tls)
* [Waiting on a Socket](#waiting-on-a-socket)
* [Waking Blocking and Async Waiters](#waking-blocking-and-async-waiters)
* [Polling h2 by Hand](#polling-h2-by-hand)
* [Encoding HTTP/3 Frames](#encoding-http3-frames)
* [Error Handling](#error-handling)

## Core Concepts

* **Engine**: a protocol state machine that takes bytes and the time and gives back events and bytes to send. It does no I/O.
* **Driver**: the code that owns a socket and an engine and moves bytes between them.
* **Exchange**: one request and its response, named by an `ExchangeId`.
* **`Output<E, C>`**: what one engine call produced. `E` is the side's exchange event and `C` its connection event.
* **`NetAction`**: what the engine asks the driver to do: send bytes, send a datagram or close.
* **`Input`**: what the driver hands the engine: a stream buffer or one datagram.
* **Transport (`Io`)**: a non-blocking socket, with TLS sealed in when there is any.
* **Sealing**: turning plaintext into the bytes the socket carries, which under TLS is ciphertext.
* **Hybrid wait**: `poll(2)` for a blocking caller, tokio's reactor for an async one, on the same socket.
* **`Registration`**: a socket's registration with a tokio runtime, made on the first async wait.
* **`MemIo`**: two in-memory buffers the `h2` crate reads and writes in place of a socket.
* **`Flag`**: a waker that raises a flag, so a driver polls only what `h2` woke.
* **QPACK static table**: header compression with no dynamic table, so no encoder or decoder stream is needed.

## Quick Start

An engine writes its output into an `Output` with its own event types. This one answers every chunk of input with `ok`:

```rust
use bytes::{Bytes, BytesMut};
use fibre_http_core::engine::{ExchangeId, Input, NetAction, Output};

enum Event { Saw(usize) }
enum ConnEvent { Closed }

fn on_input(input: Input<'_>, out: &mut Output<Event, ConnEvent>) {
  let Input::Stream(buf) = input else { return };
  if buf.is_empty() {
    return;
  }
  out.events.push((ExchangeId(1), Event::Saw(buf.len())));
  out.net.push(NetAction::Send(Bytes::from_static(b"ok")));
  buf.clear();
}

fn main() {
  let mut out = Output::default();
  let mut buf = BytesMut::from(&b"hello"[..]);
  on_input(Input::Stream(&mut buf), &mut out);
  assert_eq!(out.net, vec![NetAction::Send(Bytes::from_static(b"ok"))]);
  assert!(matches!(out.events[0], (ExchangeId(1), Event::Saw(5))));
}
```

## Carrying Engine Output

A side names its output type once and uses it everywhere:

```rust
pub type Output = fibre_http_core::engine::Output<Event, ConnEvent>;
```

A driver drains the three vectors after each call: `net` goes to the socket, `events` to the exchanges and `conn` to the connection.

```rust
for action in std::mem::take(&mut out.net) {
  match action {
    NetAction::Send(bytes) => pending.extend_from_slice(&bytes),
    NetAction::Close => closed = true,
    _ => {}
  }
}
```

## Reading and Writing a Transport

### Plain TCP

`read` returns plaintext and `WouldBlock` once the socket is empty. `seal` moves plaintext into the bytes the socket carries. `writer` is a second handle for writing.

```rust
use bytes::BytesMut;
use fibre_http_core::io::Io;

let sock = std::net::TcpStream::connect(addr)?;
sock.set_nonblocking(true)?;
let mut io = Io::Plain(sock);
let writer = io.writer()?;

let mut pending = BytesMut::from(&b"GET / HTTP/1.1\r\nhost: a.test\r\n\r\n"[..]);
let mut wire = BytesMut::new();
io.seal(&mut pending, &mut wire)?;
writer.write(&wire)?;

let mut buf = [0u8; 16 * 1024];
match io.read(&mut buf) {
  Ok(0) => println!("closed"),
  Ok(n) => println!("{n} bytes"),
  Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => println!("nothing yet"),
  Err(e) => return Err(e),
}
```

### The server side of TLS

`Io::Tls` holds a `rustls::Connection`, so the same transport serves either side. The handshake reports what to wait for. After it, `server_name` is the client's SNI and `alpn` the agreed protocol.

```rust
use fibre_http_core::io::Io;
use fibre_http_core::wait::Registration;

let conn = rustls::ServerConnection::new(config)?;
let mut io = Io::Tls(Box::new((sock, conn.into())));
let reg = Registration::default();
while let Some(interest) = io.handshake()? {
  reg.wait(io.fd(), interest, None).await?;
}
println!("sni {:?}, alpn {:?}", io.server_name(), io.alpn());
```

## Waiting on a Socket

A blocking caller waits with `wait::block`. An async caller waits with a `Registration`. Both return `false` at the deadline. Readiness is cleared when it is returned, so read or write until `WouldBlock` before waiting again.

```rust
use std::time::{Duration, Instant};
use fibre_http_core::wait::{self, Interest, Registration};

let deadline = Some(Instant::now() + Duration::from_secs(5));
if !wait::block(io.fd(), Interest::READ, deadline)? {
  println!("timed out");
}

let reg = Registration::default();
if !reg.wait(io.fd(), Interest { read: true, write: true }, deadline).await? {
  println!("timed out");
}
```

Drop the `Registration` before the socket closes.

## Waking Blocking and Async Waiters

`Notify` wakes threads and tasks alike. Read the epoch, look for the change and wait only if the epoch has not moved:

```rust
use std::time::Duration;
use fibre_http_core::notify::Notify;

let seen = notify.epoch();
if !ready() {
  notify.wait_sync(seen, Duration::from_millis(100));
}

let seen = notify.epoch();
if !ready() {
  notify.wait_async(seen, Duration::from_millis(100)).await;
}

notify.notify_all();
```

## Polling h2 by Hand

`h2` runs over a `MemIo`. Push what the socket read, poll with a `Flag` waker, then take what `h2` wrote:

```rust
use std::task::{Context, Waker};
use fibre_http_core::h2::{Flag, MemIo};

let io = MemIo::default();
let mut handshake = Box::pin(h2::server::handshake::<MemIo>(io.clone()));
let flag = Flag::raised();

io.push(&bytes_from_socket);
if flag.take() {
  let waker = Waker::from(flag.clone());
  let _ = handshake.as_mut().poll(&mut Context::from_waker(&waker));
}
let to_socket = io.take_output();
```

`set_eof` tells `h2` the peer closed.

## Encoding HTTP/3 Frames

A response HEADERS frame with QPACK's static table:

```rust
use fibre_http_core::h3::{FRAME_HEADERS, frame, frame_header, qpack};

let mut block = Vec::new();
qpack::begin(&mut block);
qpack::field(&mut block, ":status", b"200");
qpack::field(&mut block, "content-type", b"text/plain");
let headers = frame(FRAME_HEADERS, &block);

let (kind, len, header) = frame_header(&headers).unwrap();
assert_eq!(kind, FRAME_HEADERS);
let fields = qpack::decode(&headers[header..header + len as usize]).unwrap();
assert_eq!(fields[0], (b":status".to_vec(), b"200".to_vec()));
```

Open the control stream with `control_stream_preface()`, which leaves the dynamic table capacity at 0.

## Error Handling

`Error` holds what both sides can end an exchange with. `Refused` means the peer never processed the exchange, so it can go again elsewhere.

```rust
use fibre_http_core::Error;

match error {
  Error::Refused => retry_elsewhere(),
  Error::Reset(code) => println!("reset with {code:#x}"),
  Error::Timeout => println!("deadline passed"),
  Error::Closed | Error::Io(_) => println!("connection gone"),
  Error::Protocol(why) | Error::Tls(why) => println!("{why}"),
  _ => {}
}
```

An `std::io::Error` converts with `?`: `TimedOut` becomes `Timeout` and the rest `Io`.
