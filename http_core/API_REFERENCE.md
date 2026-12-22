# API Reference: fibre_http_core

The engine types, transports, hybrid wait and HTTP/2 and HTTP/3 codec pieces fibre_http and fibre_http_server share.

## Contents

* [1. Features](#1-features)
* [2. Engine types](#2-engine-types)
  * [`ExchangeId`](#exchangeid)
  * [`RequestHead`](#requesthead)
  * [`ResponseHead`](#responsehead)
  * [`NetAction`](#netaction)
  * [`Input`](#input)
  * [`Output<E, C>`](#outpute-c)
* [3. Transports](#3-transports)
  * [`Io`](#io)
  * [`Writer`](#writer)
  * [`Carrier`](#carrier)
  * [`Nested`](#nested)
  * [`native::NativeIo`](#nativenativeio)
* [4. Waiting](#4-waiting)
  * [`Interest`](#interest)
  * [`Registration`](#registration)
  * [`Waitable`](#waitable)
  * [Functions](#functions)
* [5. Wake-ups](#5-wake-ups)
  * [`Notify`](#notify)
  * [`Signal`](#signal)
  * [`Waiter`](#waiter)
* [6. HTTP/2](#6-http2)
  * [`MemIo`](#memio)
  * [`Flag`](#flag)
* [7. HTTP/3](#7-http3)
  * [Frames and varints](#frames-and-varints)
  * [`qpack`](#qpack)
* [8. Error handling](#8-error-handling)
  * [`Error`](#error)

## 1. Features

| Feature | Default | Turns on |
|---|---|---|
| `http2` | no | The `h2` module |
| `http3` | no | The `h3` module |
| `rustls` | no | `Io::Tls` |
| `native-tls` | no | `Io::Native` and the `io::native` module |

## 2. Engine types

Module `engine`.

### `ExchangeId`

One request and its response on a connection.

* `pub struct ExchangeId(pub u64)`: `Copy`, `Eq`, `Ord`, `Hash`.

### `RequestHead`

* `pub struct RequestHead { pub method: Method, pub uri: Uri, pub version: Version, pub headers: HeaderMap, pub protocol: Option<String>, pub streamed: bool }`: `#[non_exhaustive]`. `protocol` is the `:protocol` of an extended CONNECT over HTTP/2 or HTTP/3, such as `websocket`. `streamed` says a body of unknown length follows, whatever the method.
* `pub fn new(method: Method, uri: Uri, version: Version, headers: HeaderMap) -> Self`: `protocol` is `None`.

### `ResponseHead`

* `pub struct ResponseHead { pub status: StatusCode, pub version: Version, pub headers: HeaderMap }`: `#[non_exhaustive]`.
* `pub fn new(status: StatusCode, version: Version, headers: HeaderMap) -> Self`

### `NetAction`

What an engine asks its driver to do. `#[non_exhaustive]`.

* `Send(Bytes)`: bytes for a stream transport.
* `Datagram(Bytes)`: one datagram, sent as it is.
* `Flush`
* `Close`

### `Input`

What a transport delivered. `#[non_exhaustive]`.

* `Stream(&'a mut BytesMut)`: the engine takes what it can and leaves a partial frame in place.
* `Datagram(BytesMut)`: one datagram.

### `Output<E, C>`

What one engine call produced, with exchange events of type `E` and connection events of type `C`.

* `pub net: Vec<NetAction>`
* `pub events: Vec<(ExchangeId, E)>`
* `pub conn: Vec<C>`
* `impl<E, C> Default`
* `pub fn is_empty(&self) -> bool`

## 3. Transports

Module `io`. Every socket is non-blocking.

### `Io`

`#[non_exhaustive]`.

* `Plain(TcpStream)`
* `Udp(UdpSocket)`: connected to its peer. Each read and write is one datagram.
* `Tls(Box<(TcpStream, rustls::Connection)>)`: under `rustls`. Either side of TLS.
* `Native(Box<native::NativeIo>)`: under `native-tls`. Client side only.
* `Nested(Box<Nested>)`: under `rustls` or `native-tls`. TLS inside another transport.
* `pub fn fd(&self) -> RawFd`
* `pub fn waitable(&self) -> Waitable`
* `pub fn is_datagram(&self) -> bool`
* `pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>`: plaintext. `Ok(0)` is the end of the stream, except on `Udp`. `WouldBlock` once the socket and the TLS buffers are both empty. `UnexpectedEof` when a TLS peer closes without `close_notify`.
* `pub fn seal(&mut self, pending: &mut BytesMut, wire: &mut BytesMut) -> io::Result<()>`: moves `pending` plaintext into `wire` as bytes for the socket.
* `pub fn writer(&self) -> io::Result<Writer>`: a second handle on the socket.
* `pub fn handshake(&mut self) -> io::Result<Option<Interest>>`: moves the TLS handshake on. `None` once it is done, otherwise what to wait for.
* `pub fn alpn(&self) -> Option<Vec<u8>>`: the protocol the handshake agreed.
* `pub fn server_name(&self) -> Option<&str>`: the SNI the client sent, on the server side of `Tls`.
* `pub fn idle_unusable(&self) -> bool`: a non-blocking peek finds the peer closed or bytes waiting. Always `false` on `Udp`.

### `Writer`

The writing side of a socket. `#[non_exhaustive]`.

* `pub fn write(&self, buf: &[u8]) -> io::Result<usize>`: on `Udp`, one datagram.

### `Carrier`

An `Io` as a byte stream for another protocol, such as a proxy's handshake. Implements `Read` and `Write`. `write` takes all it is given. While earlier bytes wait for the socket, `write` and `flush` fail with `WouldBlock`.

* `pub fn new(io: Io) -> Carrier`: `io` past its handshake.
* `pub fn fd(&self) -> RawFd`
* `pub fn into_io(self) -> Io`: the transport again, once `flush` has succeeded.

### `Nested`

TLS inside another transport, for `Io::Nested`. Client side only.

* `pub fn rustls(under: Io, tls: rustls::Connection) -> Nested`: under `rustls`.
* `pub fn native(under: Io, connector: TlsConnector, host: String) -> Nested`: under `native-tls`.

### `native::NativeIo`

Under `native-tls`. native-tls over two in-memory buffers, with ciphertext moved to and from the socket.

* `pub fn new(sock: TcpStream, connector: TlsConnector, host: String) -> NativeIo`
* `pub fn handshake(&mut self) -> io::Result<Option<Interest>>`
* `pub fn read(&mut self, buf: &mut [u8]) -> io::Result<usize>`
* `pub fn seal(&mut self, pending: &mut BytesMut, wire: &mut BytesMut) -> io::Result<()>`
* `pub fn alpn(&self) -> Option<Vec<u8>>`

## 4. Waiting

Module `wait`.

### `Interest`

* `pub struct Interest { pub read: bool, pub write: bool }`
* `pub const READ: Interest`
* `pub const WRITE: Interest`

### `Registration`

A socket's registration with a tokio runtime. Registers on the first wait and again when that runtime has gone. `Default`.

* `pub async fn wait(&self, fd: RawFd, interest: Interest, deadline: Option<Instant>) -> io::Result<bool>`: `false` at the deadline. Needs a tokio runtime with I/O enabled. Clears the readiness it returns, so the caller reads or writes until `WouldBlock`.
* `pub async fn wait_on(&self, w: &Waitable, interest: Interest, deadline: Option<Instant>) -> io::Result<bool>`
* `pub fn forget(&self)`: drops the registration. Drop it before closing the socket.

### `Waitable`

What a connection waits on. `Clone`. `#[non_exhaustive]`.

* `Fd(RawFd)`
* `Model(Arc<io::model::Pipe>)`: under `--cfg shuttle` only.

### Functions

* `pub fn block(fd: RawFd, interest: Interest, deadline: Option<Instant>) -> io::Result<bool>`: `poll(2)` until ready or the deadline. `false` at the deadline.
* `pub fn block_on(w: &Waitable, interest: Interest, deadline: Option<Instant>) -> io::Result<bool>`

## 5. Wake-ups

Module `notify`.

### `Notify`

A wake-up blocking threads and async tasks wait on alike. `Default`.

* `pub fn epoch(&self) -> u64`: read before looking for the awaited change.
* `pub fn notify_all(&self)`: raises the epoch, then wakes every waiter.
* `pub fn wait_sync(&self, seen: u64, limit: Duration)`: parks until a notify after `seen` or `limit`.
* `pub async fn wait_async(&self, seen: u64, limit: Duration)`

### `Signal`

A one-shot wake. A `fire` before `wait` is kept. `Default`.

* `pub fn fire(&self)`
* `pub async fn wait(&self)`

### `Waiter`

One parked waiter. `Default` is `None`.

* `None`, `Thread(Thread)`, `Task(Waker)`, `Signal(Arc<Signal>)`
* `pub fn wake(&mut self)`: wakes and resets to `None`.
* `pub fn is_some(&self) -> bool`

## 6. HTTP/2

Module `h2`, under `http2`.

### `MemIo`

Two byte buffers that the `h2` crate reads from and writes to. Implements tokio's `AsyncRead` and `AsyncWrite`. `Clone` shares the buffers. `Default`.

* `pub fn push(&self, data: &[u8])`: appends bytes from the peer and wakes a pending read.
* `pub fn set_eof(&self)`: the peer's bytes have ended.
* `pub fn take_output(&self) -> Vec<u8>`: every byte `h2` has written.

### `Flag`

A waker that raises a flag. Implements `Wake`.

* `pub fn raised() -> Arc<Flag>`
* `pub fn raise(&self)`
* `pub fn is_raised(&self) -> bool`
* `pub fn take(&self) -> bool`: lowers the flag and returns whether it was raised.

## 7. HTTP/3

Module `h3`, under `http3`.

### Frames and varints

* `pub const FRAME_DATA: u64`, `FRAME_HEADERS`, `FRAME_SETTINGS`, `FRAME_GOAWAY`
* `pub const STREAM_CONTROL: u64`
* `pub const H3_NO_ERROR: u32`, `H3_GENERAL_PROTOCOL_ERROR`, `H3_FRAME_UNEXPECTED`, `H3_REQUEST_REJECTED`, `H3_REQUEST_CANCELLED`, `H3_REQUEST_INCOMPLETE`, `H3_MESSAGE_ERROR`: RFC 9114 section 8.1.
* `pub const NOT_ON_A_REQUEST: [u64; 8]`: frame types never allowed on a request stream.
* `pub fn get_varint(b: &mut &[u8]) -> Option<u64>`: advances `b`. `None` for a partial varint.
* `pub fn put_varint(out: &mut Vec<u8>, v: u64)`: shortest form. `v` below 2^62.
* `pub fn put_frame_header(out: &mut Vec<u8>, kind: u64, len: usize)`
* `pub fn frame(kind: u64, payload: &[u8]) -> Vec<u8>`
* `pub fn frame_header(b: &[u8]) -> Option<(u64, u64, usize)>`: type, payload length and header length. `None` until the header is whole.
* `pub fn control_stream_preface() -> Vec<u8>`: the control stream type and an empty SETTINGS frame.
* `pub fn control_stream_preface_with(settings: &[(u64, u64)]) -> Vec<u8>`: the same with a SETTINGS frame carrying `settings`.
* `pub const SETTINGS_ENABLE_CONNECT_PROTOCOL: u64`: 0x08, RFC 9220.

### `qpack`

Field sections with the static table only. A dynamic table reference fails to decode.

* `pub struct DecodeError(pub &'static str)`
* `pub fn begin(out: &mut Vec<u8>)`: Required Insert Count 0 and Delta Base 0.
* `pub fn field(out: &mut Vec<u8>, name: &str, value: &[u8])`: `name` lowercase.
* `pub fn decode(b: &[u8]) -> Result<Vec<(Vec<u8>, Vec<u8>)>, DecodeError>`: decodes Huffman literals.

## 8. Error handling

### `Error`

`#[non_exhaustive]`, `Clone`, `PartialEq`. Implements `std::error::Error`. `From<std::io::Error>` maps `TimedOut` to `Timeout` and the rest to `Io`.

| Variant | Meaning |
|---|---|
| `Protocol(String)` | The peer broke the protocol |
| `Reset(u32)` | The peer reset the exchange with this HTTP/2 or HTTP/3 error code |
| `Closed` | The connection ended before the exchange did |
| `Refused` | The peer never processed the exchange |
| `Timeout` | A deadline passed |
| `Io(String)` | A socket error |
| `Tls(String)` | The TLS handshake or configuration failed |
