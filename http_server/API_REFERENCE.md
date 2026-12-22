# API Reference: fibre_http_server

An HTTP/1.1, HTTP/2 and HTTP/3 server on sans-I/O engines, with post-quantum TLS and each connection's SNI and certificate names handed to the handler.

## Contents

* [1. Features](#1-features)
* [2. Server](#2-server)
  * [`Server<H>`](#serverh)
  * [`ServerBuilder`](#serverbuilder)
* [3. Requests](#3-requests)
  * [`Handler`](#handler)
  * [`Request`](#request)
  * [`RequestBody`](#requestbody)
  * [`ConnInfo`](#conninfo)
* [4. Responses](#4-responses)
  * [`Response`](#response)
  * [`ResponseBody`](#responsebody)
  * [`BodySender`](#bodysender)
* [5. TLS](#5-tls)
  * [`Identity`](#identity)
  * [`TlsConfig`](#tlsconfig)
  * [`CertResolver`](#certresolver)
  * [`HandshakeFailure`](#handshakefailure)
* [6. Engines](#6-engines)
  * [`ServerEngine`](#serverengine)
  * [Engine types](#engine-types)
  * [`h1::Engine`](#h1engine)
  * [`h2::Engine`](#h2engine)
  * [`h3::Endpoint`](#h3endpoint)
  * [`h3::Origin`](#h3origin)
* [7. Error handling](#7-error-handling)
  * [`Error`](#error)

## 1. Features

| Feature | Default | Turns on |
|---|---|---|
| `http1` | yes | HTTP/1.1 through `ureq-proto`'s server |
| `http2` | yes | HTTP/2 through `h2`, offered as `h2` in ALPN |
| `http3` | no | HTTP/3 over QUIC through `quinn-proto`, `Server::serve_udp` and `Server::bind_udp` |

## 2. Server

### `Server<H>`

A server answering every request with one handler. `Clone` shares it. Serving spawns tasks on the current tokio runtime.

* `pub fn builder() -> ServerBuilder`: on `Server<()>`.
* `pub fn serve_tcp(&self, listener: TcpListener) -> Result<SocketAddr, Error>`: accepts on `listener` until `shutdown`. TLS with ALPN when the builder has `tls`, plain HTTP/1.1 otherwise.
* `pub fn bind_tcp(&self, addr: impl ToSocketAddrs) -> Result<SocketAddr, Error>`
* `pub async fn serve_connection(&self, sock: tokio::net::TcpStream, peer: SocketAddr, local: SocketAddr)`: serves one connection accepted elsewhere until it closes, with the TLS handshake when the builder has `tls`. Handlers see `peer` and `local` as its addresses. Counted by `closed` and `running`. After `shutdown` the connection is dropped at once.
* `pub fn serve_udp(&self, socket: UdpSocket) -> Result<SocketAddr, Error>`: under `http3`. HTTP/3 on `socket`. `Error::Tls` without `tls`.
* `pub fn serve_udp_until(&self, socket: UdpSocket, stop: impl Future<Output = ()> + Send + 'static) -> Result<SocketAddr, Error>`: under `http3`. `serve_udp` until `stop` completes, then this socket alone shuts down as `shutdown` would and closes once its connections finish.
* `pub fn bind_udp(&self, addr: impl ToSocketAddrs) -> Result<SocketAddr, Error>`: under `http3`.
* `pub fn shutdown(&self)`: stops every accept loop. Each connection takes no new request and closes once its requests in flight finish: HTTP/1.1 after the current response, which carries `Connection: close`; HTTP/2 and HTTP/3 after a GOAWAY.
* `pub async fn closed(&self)`: returns once every accept loop and connection has ended.
* `pub fn running(&self) -> usize`: accept loops and connections still running.

An HTTP/3 connection going away waits up to 2 s for the client to acknowledge its last responses before it closes.

### `ServerBuilder`

`Default`.

* `pub fn tls(self, tls: TlsConfig) -> ServerBuilder`
* `pub fn http2(self, on: bool) -> ServerBuilder`: whether ALPN offers `h2`. Default on with `http2`.
* `pub fn http2_max_concurrent_streams(self, max: u32) -> ServerBuilder`: default 256.
* `pub fn handshake_timeout(self, timeout: Duration) -> ServerBuilder`: default 10 s.
* `pub fn idle_timeout(self, timeout: Option<Duration>) -> ServerBuilder`: how long a TCP connection may sit with no request in progress. Default 60 s. `None` never closes it.
* `pub fn on_handshake_failure(self, f: impl Fn(&HandshakeFailure) + Send + Sync + 'static) -> ServerBuilder`: called once for each TLS handshake that fails or times out, over TCP or QUIC, on the connection's task.
* `pub fn build<H: Handler>(self, handler: H) -> Result<Server<H>, Error>`: `Error::Tls` when the TLS configuration cannot be built.

## 3. Requests

### `Handler`

* `fn call(&self, request: Request) -> impl Future<Output = Response> + Send`
* Implemented for every `Fn(Request) -> Fut + Send + Sync + 'static` where `Fut: Future<Output = Response> + Send`.

Each request runs `call` in its own task. A handler that panics or whose future is dropped resets its exchange: HTTP/2 and HTTP/3 send a stream reset, HTTP/1.1 closes the connection.

### `Request`

* `pub fn method(&self) -> &Method`
* `pub fn uri(&self) -> &Uri`: HTTP/2 and HTTP/3 carry scheme and authority. HTTP/1.1 carries the request target as sent, usually a path.
* `pub fn version(&self) -> Version`
* `pub fn headers(&self) -> &HeaderMap`
* `pub fn host(&self) -> Option<&str>`: the URI's host, else the Host header without its port.
* `pub fn conn(&self) -> &ConnInfo`
* `pub fn head(&self) -> &RequestHead`
* `pub fn body_mut(&mut self) -> &mut RequestBody`
* `pub fn into_body(self) -> RequestBody`
* `pub fn into_parts(self) -> (RequestHead, RequestBody, Arc<ConnInfo>)`

### `RequestBody`

Read on demand. Dropping it unread lets the connection discard the rest.

* `pub async fn chunk(&mut self) -> Result<Option<Bytes>, Error>`: `None` at the end. `Err` when the client reset the exchange or the connection ended first.
* `pub async fn bytes(&mut self) -> Result<Bytes, Error>`: the rest of the body.
* `pub fn trailers(&self) -> Option<&HeaderMap>`: once the body has been read to its end.

HTTP/1.1 reads at most 256 KiB of body ahead of the handler. HTTP/2 follows `h2`'s window, 64 KiB by default. HTTP/3 reads at most 1 MiB ahead.

### `ConnInfo`

The connection a request arrived on. `Clone`.

* `pub fn peer(&self) -> SocketAddr`
* `pub fn local(&self) -> SocketAddr`
* `pub fn server_name(&self) -> Option<&str>`: the SNI. `None` without TLS or when the client sent none.
* `pub fn cert_names(&self) -> &[String]`: the DNS names of the certificate presented, lowercase. Empty without TLS.
* `pub fn covers(&self, host: &str) -> bool`: an exact name or a `*.` wildcard matching one label. `false` without TLS.
* `pub fn version(&self) -> Version`: `HTTP_11`, `HTTP_2` or `HTTP_3`.
* `pub fn protocol(&self) -> Option<&str>`: the `:protocol` of an extended CONNECT over HTTP/2 or HTTP/3, such as `websocket`. The server announces extended CONNECT on both.
* `pub fn is_tls(&self) -> bool`

## 4. Responses

### `Response`

* `pub fn new(status: StatusCode) -> Response`: no headers, empty body.
* `pub fn ok(body: impl Into<ResponseBody>) -> Response`: 200.
* `pub fn header(self, name: impl TryInto<HeaderName>, value: impl TryInto<HeaderValue>) -> Response`: appends. Panics on an invalid name or value.
* `pub fn with_body(self, body: impl Into<ResponseBody>) -> Response`
* `pub fn status(&self) -> StatusCode`
* `pub fn headers(&self) -> &HeaderMap`
* `pub fn headers_mut(&mut self) -> &mut HeaderMap`

A 101 answering an HTTP/1.1 upgrade request switches the connection to a byte stream: the request body carries the client's bytes and the response body is sent unframed until it ends, which closes the connection. A 101 with an empty body closes the connection after the head. A whole or empty body gets `content-length` unless the response has `content-length` or `transfer-encoding` or its status is 1xx, 204 or 304. A streamed body has none: HTTP/1.1 sends it chunked. A response to HEAD sends no body. `connection`, `keep-alive`, `proxy-connection`, `transfer-encoding` and `upgrade` are dropped from HTTP/2 and HTTP/3 responses.

### `ResponseBody`

* `pub fn empty() -> ResponseBody`
* `pub fn channel(capacity: usize) -> (BodySender, ResponseBody)`: a streamed body. At least 1 chunk is queued.
* `From<Bytes>`, `From<Vec<u8>>`, `From<String>`, `From<&'static str>`, `From<&'static [u8]>`: a whole body.

### `BodySender`

The sending half of a streamed body. Dropping it ends the body.

* `pub async fn send(&self, data: impl Into<Bytes>) -> Result<(), Error>`: waits while `capacity` chunks are queued. `Error::Closed` once the exchange is gone.
* `pub async fn abort(self)`: resets the exchange. HTTP/1.1 closes the connection.

## 5. TLS

TLS 1.2 and 1.3 over TCP and TLS 1.3 over QUIC, on fibre_tls's providers.

### `Identity`

A certificate chain, its private key and the leaf's DNS names. `Clone`.

* `pub fn from_pem(chain_pem: &[u8], key_pem: &[u8]) -> Result<Identity, Error>`: leaf first.
* `pub fn from_der(chain: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>) -> Result<Identity, Error>`
* `pub fn with_names<S: Into<String>>(self, names: impl IntoIterator<Item = S>) -> Identity`: covers `names` instead of the names read from the certificate, lowercased.
* `pub fn names(&self) -> &[String]`: from the subject alternative names unless `with_names` set them, lowercase.
* `pub fn covers(&self, host: &str) -> bool`

### `TlsConfig`

`Clone`.

* `pub fn new(identity: Identity) -> TlsConfig`
* `pub fn from_resolver(resolver: Arc<dyn CertResolver>) -> TlsConfig`: asks `resolver` at every handshake. Identities added with `add` answer when it returns `None`.
* `pub fn add(self, identity: Identity) -> TlsConfig`
* `pub fn post_quantum(self, on: bool) -> TlsConfig`: default on, which prefers X25519MLKEM768. Off prefers P-384, then X25519.
* `pub fn identities(&self) -> &[Identity]`: those given to `new` and `add`.
* `pub fn select(&self, server_name: Option<&str>) -> Option<Identity>`: the resolver's answer, else the first identity covering `server_name`, else the first identity. `None` fails the handshake.

`ConnInfo::cert_names` and `ConnInfo::covers` use the identity the connection's handshake presented.

### `CertResolver`

`Send + Sync + 'static`.

* `fn resolve(&self, server_name: Option<&str>) -> Option<Identity>`: the identity a handshake presents for the client's SNI. Called once per handshake and again for the second ClientHello after a HelloRetryRequest.

### `HandshakeFailure`

`#[non_exhaustive]`, `Debug + Clone`. A TLS handshake that did not complete.

* `pub peer: SocketAddr`: the client's address. For `serve_connection`, the `peer` it was given.
* `pub server_name: Option<String>`: the SNI the client sent. `None` when it sent none or its ClientHello never arrived.
* `pub timed_out: bool`: the handshake outlasted the handshake timeout (for QUIC, the idle timeout).
* `pub quic: bool`: the connection was QUIC.

## 6. Engines

### `ServerEngine`

A server protocol engine over a stream transport: bytes in, events and bytes out, no I/O.

* `fn on_input(&mut self, input: Input<'_>, now: Instant, out: &mut Output)`: leaves a partial frame in `Input::Stream`.
* `fn on_eof(&mut self, out: &mut Output)`
* `fn respond(&mut self, id: ExchangeId, head: ResponseHead, end: bool, out: &mut Output) -> Result<(), Error>`: `end` means no body.
* `fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize`: bytes accepted. 0 means wait for `Event::Writable`. An exchange that has finished or gone takes everything.
* `fn consumed(&mut self, id: ExchangeId, n: usize, out: &mut Output)`
* `fn reset(&mut self, id: ExchangeId, out: &mut Output)`
* `fn shutdown(&mut self, out: &mut Output)`: no new requests. Closes once the open exchanges finish.
* `fn close(&mut self, out: &mut Output)`: resets every open exchange.
* `fn on_tick(&mut self, now: Instant, out: &mut Output)`
* `fn next_deadline(&self) -> Option<Instant>`
* `fn open_exchanges(&self) -> usize`

### Engine types

Module `engine`.

* `ExchangeId`, `Input`, `NetAction`, `RequestHead`, `ResponseHead`: re-exported from `fibre_http_core::engine`.
* `Event`: `Request(RequestHead)`, `Data(Bytes)`, `Trailers(HeaderMap)`, `End`, `Reset(Error)`, `Writable`. `#[non_exhaustive]`.
* `ConnEvent`: `Closed(Option<Error>)`. `#[non_exhaustive]`.
* `pub type Output = fibre_http_core::engine::Output<Event, ConnEvent>`

### `h1::Engine`

Under `http1`. One exchange at a time.

* `pub fn new() -> Engine`

A request head over 64 KiB is answered 431 and a malformed request 400, then the connection closes. A request with `Upgrade` and a `Connection` header naming `upgrade` has no `Event::End` until it is answered. Answered 101, the head is sent as given, later input arrives as `Event::Data` and `send_body` writes bytes unframed. `on_eof` then raises `Event::End` and `send_body` with `end` closes the connection. Answered otherwise, `Event::End` follows at once and the exchange is ordinary HTTP. `Expect: 100-continue` is answered `100 Continue` at once. A response given before the request body ends is sent once it ends. A response body shorter than its `content-length` closes the connection. `reset` closes the connection. `next_deadline` is always `None`.

### `h2::Engine`

Under `http2`.

* `pub fn new() -> Engine`
* `pub fn with_max_concurrent_streams(max: u32) -> Engine`

`reset` sends `RST_STREAM` with `CANCEL`. `shutdown` sends GOAWAY and closes once every stream ends. `next_deadline` is always `None`.

### `h3::Endpoint`

Under `http3`. Every QUIC connection on one UDP socket. Exchange ids are unique across the endpoint.

* `pub fn new(config: quinn_proto::ServerConfig) -> Endpoint`: `config`'s TLS offers `h3` as its only ALPN protocol.
* `pub fn on_datagram(&mut self, now: Instant, from: SocketAddr, data: BytesMut, out: &mut Output)`
* `pub fn take_transmits(&mut self) -> VecDeque<(SocketAddr, Bytes)>`: datagrams to send, each with its destination.
* `pub fn origin(&self, id: ExchangeId) -> Option<Origin>`
* `pub fn connections(&self) -> usize`
* `pub fn respond(&mut self, id: ExchangeId, head: ResponseHead, end: bool, out: &mut Output) -> Result<(), Error>`
* `pub fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize`: at most 256 KiB per call.
* `pub fn consumed(&mut self, id: ExchangeId, n: usize, out: &mut Output)`
* `pub fn reset(&mut self, id: ExchangeId, out: &mut Output)`: `H3_REQUEST_CANCELLED` both ways.
* `pub fn shutdown(&mut self, out: &mut Output)`: GOAWAY on every connection and refuses new ones. Raises `ConnEvent::Closed(None)` and `NetAction::Close` once the last connection is gone.
* `pub fn close(&mut self, out: &mut Output)`
* `pub fn on_tick(&mut self, now: Instant, out: &mut Output)`
* `pub fn next_deadline(&mut self) -> Option<Instant>`
* `pub fn open_exchanges(&self) -> usize`

QPACK uses the static table only and advertises a dynamic table capacity of 0. A request stream that breaks framing is reset with `H3_GENERAL_PROTOCOL_ERROR`. A request stream opened after GOAWAY is refused with `H3_REQUEST_REJECTED`.

### `h3::Origin`

* `pub remote: SocketAddr`
* `pub server_name: Option<String>`: the SNI.

## 7. Error handling

### `Error`

`fibre_http_core::Error`, re-exported. `#[non_exhaustive]`, `Clone`, `PartialEq`. Implements `std::error::Error` and `From<std::io::Error>`.

| Variant | Meaning |
|---|---|
| `Protocol(String)` | The client broke the protocol or a response head could not be sent |
| `Reset(u32)` | The client reset the exchange with this HTTP/2 or HTTP/3 error code |
| `Closed` | The connection ended before the exchange did or the exchange is gone |
| `Refused` | Not raised by the server |
| `Timeout` | A deadline passed |
| `Io(String)` | A socket error |
| `Tls(String)` | A certificate, key or TLS configuration could not be used |
