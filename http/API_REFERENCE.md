# API Reference: fibre_http

An HTTP/1.1, HTTP/2 and HTTP/3 client whose blocking and async handles share one connection pool.

## Contents

* [1. Features](#1-features)
* [2. Clients](#2-clients)
  * [`SyncClient`](#syncclient)
  * [`AsyncClient`](#asyncclient)
  * [`ClientBuilder`](#clientbuilder)
* [3. Requests](#3-requests)
  * [`RequestBuilder<M>`](#requestbuilderm)
  * [`Blocking` and `Async`](#blocking-and-async)
* [4. Responses](#4-responses)
  * [`Response<B>`](#responseb)
  * [`SyncBody`](#syncbody)
  * [`AsyncBody`](#asyncbody)
* [5. Pool](#5-pool)
  * [`Pool`](#pool)
  * [`PoolBuilder`](#poolbuilder)
* [6. Proxies](#6-proxies)
  * [`Proxy`](#proxy)
* [7. Engines](#7-engines)
  * [`Engine`](#engine)
  * [Engine types](#engine-types)
  * [`h1::Engine`](#h1engine)
  * [`h2::Engine`](#h2engine)
  * [`h3::Engine`](#h3engine)
* [8. Error handling](#8-error-handling)
  * [`Error`](#error)

## 1. Features

| Feature | Default | Turns on |
|---|---|---|
| `http1` | yes | HTTP/1.1 through `ureq-proto` |
| `http2` | yes | HTTP/2 through `h2` |
| `http3` | no | HTTP/3 over QUIC through `quinn-proto`. Turns on `rustls` |
| `rustls` | yes | TLS through rustls with the ring provider, offering X25519MLKEM768 first through `fibre_tls` |
| `webpki-roots` | yes | The bundled Mozilla root list, for rustls |
| `native-roots` | no | The OS root store, for rustls |
| `native-tls` | no | TLS through the platform library. The default TLS when `rustls` is off |
| `hickory` | no | The hickory resolver for async lookups |
| `gzip` | no | gzip response decoding |
| `zstd` | no | zstd response decoding |
| `json` | no | `RequestBuilder::json` and `Response::json` |
| `cookies` | no | `ClientBuilder::cookie_store` |

## 2. Clients

### `SyncClient`

A blocking client. `Clone` shares the configuration and the pool.

* `pub fn new() -> SyncClient`
* `pub fn builder() -> ClientBuilder`
* `pub fn to_async(self) -> AsyncClient`: the same client with async methods.
* `pub fn get(&self, url: impl AsRef<str>) -> RequestBuilder<Blocking>`
* `pub fn post(&self, url: impl AsRef<str>) -> RequestBuilder<Blocking>`
* `pub fn put(&self, url: impl AsRef<str>) -> RequestBuilder<Blocking>`
* `pub fn patch(&self, url: impl AsRef<str>) -> RequestBuilder<Blocking>`
* `pub fn delete(&self, url: impl AsRef<str>) -> RequestBuilder<Blocking>`
* `pub fn head(&self, url: impl AsRef<str>) -> RequestBuilder<Blocking>`
* `pub fn request(&self, method: http::Method, url: impl AsRef<str>) -> RequestBuilder<Blocking>`

### `AsyncClient`

An async client on tokio. `Clone` shares the configuration and the pool.

* `pub fn new() -> AsyncClient`
* `pub fn builder() -> ClientBuilder`
* `pub fn to_sync(self) -> SyncClient`: the same client with blocking methods.
* `pub fn get`, `post`, `put`, `patch`, `delete`, `head`, `request`: as on `SyncClient`, returning `RequestBuilder<Async>`.

### `ClientBuilder`

Configuration for both clients. `Default` is the configuration `new()` uses.

* `pub fn pool(self, pool: &Pool) -> Self`: shares `pool`. Clients share its connections only when their TLS, HTTP/2 and HTTP/3 settings are equal. Default: a pool of the client's own.
* `pub fn timeout(self, timeout: Duration) -> Self`: one deadline per request, from checkout through the end of the body. Default: none.
* `pub fn connect_timeout(self, timeout: Duration) -> Self`: the most time opening one connection may take: the TCP connect, a proxy tunnel and the TLS or QUIC handshake, plus the name lookup on the async client. Past it every request waiting for that connection fails with `Error::Timeout`. Default: 30 s.
* `pub fn redirects(self, n: usize) -> Self`: the most redirects followed. Default: 10. `0` returns every redirect as the response. One to a scheme other than `http` or `https` is returned as the response.
* `pub fn decompress(self, on: bool) -> Self`: decode gzip and zstd bodies and send `Accept-Encoding`. A request with a `Range` header is left out of both. Default: `true`, with effect only under `gzip` or `zstd`.
* `pub fn default_headers(self, headers: http::HeaderMap) -> Self`: sent on every request. A request header of the same name replaces them.
* `pub fn max_response_size(self, bytes: usize) -> Self`: the most bytes a body may decode to. Decoding stops there. Default: no limit.
* `pub fn user_agent(self, value: &str) -> Result<Self, Error>`. Default: `fibre_http/<version>`.
* `pub fn http2_prior_knowledge(self) -> Self`: HTTP/2 without TLS to `http://` origins.
* `pub fn http2_keep_alive_interval(self, interval: Duration) -> Self`: send a PING after `interval` with nothing read while a request is in flight. Off by default. Idle pooled connections are not pinged.
* `pub fn http2_keep_alive_timeout(self, timeout: Duration) -> Self`: how long to wait for the PONG, 20 s by default. Without one the connection closes and its requests fail with `Error::Timeout`.
* `pub fn http3_prior_knowledge(self) -> Self`: under `http3`. HTTP/3 to every `https://` origin not reached through a proxy, with no TCP connection and no fallback. No effect with `use_native_tls`.
* `pub fn http3_alt_svc(self, on: bool) -> Self`: under `http3`. Whether a response's `Alt-Svc: h3=...` moves its origin's next connection to HTTP/3. Default: `true`. No effect with `use_native_tls`.
* `pub fn add_root_certificate(self, der: Vec<u8>) -> Self`: trusts a DER root beside the default roots.
* `pub fn no_bundled_roots(self) -> Self`: trusts only added roots.
* `pub fn identity(self, cert_chain_pem: Vec<u8>, key_pem: Vec<u8>) -> Self`: presents a PEM certificate chain and its PEM key when a server asks for a client certificate. With rustls the key may be RSA, ECDSA or Ed25519. With native-tls on macOS it must be RSA in PKCS#8. A chain or key that does not parse fails the build with `Error::Tls`.
* `pub fn post_quantum(self, on: bool) -> Self`: under `rustls`. Whether rustls offers the hybrid post-quantum key exchange X25519MLKEM768 first, with a P-384 share beside it. Default: `true`. Off, P-384 is offered first, then X25519. Applies to HTTP/3 too. No effect with `use_native_tls`.
* `pub fn use_native_tls(self) -> Self`: under `native-tls`.
* `pub fn cookie_store(self, on: bool) -> Self`: under `cookies`. Default: `false`.
* `pub fn proxy(self, proxy: Proxy) -> Self`: every request through `proxy`, in place of the environment's.
* `pub fn no_proxy_for(self, list: &str) -> Self`: hosts in `NO_PROXY` form that skip the proxy.
* `pub fn no_proxy(self) -> Self`: no proxy, whatever the environment says.
* `pub fn build_sync(self) -> Result<SyncClient, Error>`
* `pub fn build_async(self) -> Result<AsyncClient, Error>`

Unless `proxy` or `no_proxy` is called, the proxies come from `http_proxy`, `https_proxy`, `all_proxy` and `no_proxy`, lowercase before uppercase, read when the client is built. `HTTP_PROXY` is ignored while `REQUEST_METHOD` is set. A value `Proxy::parse` would refuse fails each request it applies to with `Error::Url`, which names the variable.

## 3. Requests

### `RequestBuilder<M>`

One request, sent with `send`.

* `pub fn header(self, name: &str, value: &str) -> Self`: appends. An invalid name or value fails at `send`.
* `pub fn basic_auth(self, username: &str, password: Option<&str>) -> Self`: sets `Authorization` to RFC 7617 Basic credentials, replacing any already set. `None` sends an empty password.
* `pub fn protocol(self, protocol: &str) -> Self`: an extended CONNECT carrying `:protocol`, such as `websocket`, over HTTP/2 or HTTP/3 from the async client. The method becomes CONNECT. The request body is sent while the response is read, so after a 2xx both bodies stay open as a stream.
* `pub fn query<K: AsRef<str>, V: AsRef<str>>(self, pairs: &[(K, V)]) -> Self`: appends form-encoded pairs to the URL's query.
* `pub fn body(self, body: impl Into<Bytes>) -> Self`
* `pub fn form<K: AsRef<str>, V: AsRef<str>>(self, pairs: &[(K, V)]) -> Self`: sets `Content-Type: application/x-www-form-urlencoded` unless one is set.
* `pub fn json<T: Serialize + ?Sized>(self, value: &T) -> Self`: under `json`. Sets `Content-Type: application/json` unless one is set.
* `pub fn timeout(self, timeout: Duration) -> Self`: replaces the client's timeout for this request.

On `RequestBuilder<Blocking>`:

* `pub fn body_reader(self, reader: impl Read + Send + 'static, length: Option<u64>) -> Self`: with `None` the body goes out chunked over HTTP/1.1. A reader that gives more or less than `length` fails the request with `Error::Protocol`.
* `pub fn send(self) -> Result<Response<SyncBody>, Error>`

On `RequestBuilder<Async>`:

* `pub fn body_stream(self, stream: impl Stream<Item = Result<Bytes, io::Error>> + Send + 'static, length: Option<u64>) -> Self`
* `pub async fn send(self) -> Result<Response<AsyncBody>, Error>`

`Content-Length` is set from a known body length unless the caller set it. A request sent with a reader or a stream is never retried. A 307 or 308 to it is returned instead of followed. A reader or stream body on `GET`, `HEAD`, `DELETE` or `OPTIONS` fails at `send`. A request with `Expect: 100-continue` holds its body until the server answers 100 or 1 s passes. When the whole response or a reset arrives while the body is waiting for flow-control credit, the rest of the body is not sent and the response is returned.

### `Blocking` and `Async`

Marker types selecting `RequestBuilder`'s `send`.

## 4. Responses

### `Response<B>`

Status, headers and a body `B`.

* `pub fn status(&self) -> http::StatusCode`
* `pub fn version(&self) -> http::Version`
* `pub fn headers(&self) -> &http::HeaderMap`: `Content-Encoding` and `Content-Length` are removed when the body is decoded.
* `pub fn body_mut(&mut self) -> &mut B`
* `pub fn into_body(self) -> B`
* `pub fn error_for_status(self) -> Result<Self, Error>`: `Error::Status` for 4xx and 5xx.
* `impl<T: Into<Bytes>, B: From<Bytes>> From<http::Response<T>> for Response<B>`: a response whose body is already in memory, with no connection behind it.
* `impl<B> Debug for Response<B>`: prints the status, version and headers, not the body.

On `Response<SyncBody>`: `pub fn to_async(self) -> Response<AsyncBody>`, `pub fn bytes(self) -> Result<Bytes, Error>`, `pub fn text(self) -> Result<String, Error>` (UTF-8), `pub fn json<T: DeserializeOwned>(self) -> Result<T, Error>` (under `json`).

On `Response<AsyncBody>`: `pub fn to_sync(self) -> Response<SyncBody>`, `pub async fn bytes`, `pub async fn text`, `pub async fn json`.

### `SyncBody`

A body read with blocking calls. Implements `std::io::Read`.

* `impl From<Bytes> for SyncBody`: a body already in memory, with no connection behind it.
* `pub fn to_async(self) -> AsyncBody`: the same exchange, read with async calls from here on.
* `pub fn chunk(&mut self) -> Result<Option<Bytes>, Error>`: `None` at the end.
* `pub fn bytes(self) -> Result<Bytes, Error>`
* `pub fn trailers(&self) -> Option<&http::HeaderMap>`: after the end, over HTTP/2 and HTTP/3.

Dropping a body before its end resets the exchange: an HTTP/1.1 connection closes, an HTTP/2 or HTTP/3 stream is cancelled. Bytes already received are read first, so a short body that has arrived whole returns its connection to the pool.

### `AsyncBody`

A body read with async calls.

* `impl From<Bytes> for AsyncBody`: a body already in memory, with no connection behind it.
* `pub fn to_sync(self) -> SyncBody`
* `pub async fn chunk(&mut self) -> Result<Option<Bytes>, Error>`
* `pub async fn bytes(self) -> Result<Bytes, Error>`
* `pub fn trailers(&self) -> Option<&http::HeaderMap>`

## 5. Pool

### `Pool`

Connections by origin, shared by every client built with it, blocking and async alike. `Clone` shares it. `Default` is `Pool::builder().build()`.

* `pub fn builder() -> PoolBuilder`
* `pub fn connections_opened(&self) -> usize`: connections dialled since it was built.

A client gets a connection only from clients with the same connection settings: roots, `identity`, `post_quantum`, `use_native_tls`, `http2_prior_knowledge`, the HTTP/2 keep-alive and the HTTP/3 settings. Timeouts, headers and the other request settings may differ.

### `PoolBuilder`

* `pub fn max_per_host(self, n: usize) -> Self`: connections per origin for both protocols. Clients with different connection settings have this many each. Default: 32. At least 1.
* `pub fn idle_timeout(self, d: Duration) -> Self`: a connection idle this long is closed. Default: 90 s.
* `pub fn peek_after(self, d: Duration) -> Self`: a connection idle at least this long is checked for a server close before reuse. Default: zero, which checks every time.
* `pub fn build(self) -> Pool`

The pool runs one thread, which closes idle connections at `idle_timeout`. It starts with the first connection and ends once the pool holds none.

Requests that wait for the same new connection share its outcome. Over TCP, one that gives up leaves the connection opening for the others. A TCP connection still not open after 250 ms, with any tunnel and TLS handshake counted, gets a second attempt beside it, at the next address if there is one. The first to open is used. The second attempt does not count towards `max_per_host`.

An HTTP/2 connection takes up to the server's `SETTINGS_MAX_CONCURRENT_STREAMS` exchanges. Another opens when the open ones are full or when each already has 8 blocking callers, up to `max_per_host`. The one opened for blocking callers goes to the same address. No caller waits for it: each request moves it on until it is open. Through a proxy tunnel another opens only when the open ones are full. Async requests open another only when the open ones are full. An HTTP/3 connection takes up to the server's bidirectional stream limit the same way.

An `https://` origin whose response carried `Alt-Svc: h3` gets its next connection over HTTP/3 while its TCP connections keep serving, until the advertisement's `ma` passes (24 hours without one). `Alt-Svc: clear` forgets it. A QUIC handshake that fails or takes over 1 s leaves the origin on TCP for 5 minutes, doubling with each failure in a row up to 64 times.

## 6. Proxies

### `Proxy`

A proxy at `scheme://[user:pass@]host[:port]`. No scheme is `http`. Userinfo is percent-decoded. `Debug` leaves it out.

| Scheme | Port when absent | Connection to the proxy | Credentials |
|---|---|---|---|
| `http` | 80 | HTTP | `Proxy-Authorization: Basic` |
| `https` | 443 | HTTP over TLS, checked against the client's roots and never sent its `identity` | `Proxy-Authorization: Basic` |
| `socks5` | 1080 | SOCKS5, given an address the client looked up | RFC 1929 |
| `socks5h` | 1080 | SOCKS5, given the name to look up | RFC 1929 |

* `pub fn parse(url: &str) -> Result<Proxy, Error>`: any other scheme, a missing host or a bad port fails with `Error::Url`, which never quotes the URL. So does a SOCKS user that is empty or over 255 bytes or a password over 255.

Through an `http` or `https` proxy, `http://` requests go to the proxy in absolute form and `https://` requests go through `CONNECT`. Through a SOCKS proxy both go straight to the origin over the tunnel. HTTP/3 is not used through a proxy.

## 7. Engines

### `Engine`

A protocol engine: bytes or datagrams in, events and bytes or datagrams out, no I/O.

* `fn capacity(&self) -> Capacity`
* `fn open(&mut self, head: RequestHead, now: Instant, out: &mut Output) -> Result<ExchangeId, OpenError>`
* `fn send_body(&mut self, id: ExchangeId, data: Bytes, end: bool, out: &mut Output) -> usize`: bytes accepted, possibly fewer than offered.
* `fn consumed(&mut self, id: ExchangeId, n: usize, out: &mut Output)`: `n` body bytes were read.
* `fn reset(&mut self, id: ExchangeId, out: &mut Output)`
* `fn on_input(&mut self, input: Input<'_>, now: Instant, out: &mut Output)`: a stream engine leaves a partial frame in `Input::Stream`.
* `fn on_eof(&mut self, out: &mut Output)`: the peer closed a stream transport.
* `fn on_broken(&mut self, out: &mut Output)`: the transport failed or was cut off, so a body that only a close would end is not complete. The default calls `on_eof`.
* `fn on_tick(&mut self, now: Instant, out: &mut Output)`
* `fn next_deadline(&self) -> Option<Instant>`
* `fn close(&mut self, out: &mut Output)`

### Engine types

`ExchangeId`, `Input`, `NetAction`, `RequestHead` and `ResponseHead` are re-exported from `fibre_http_core::engine`.

* `ExchangeId(pub u64)`
* `Input<'a>`: `Stream(&'a mut BytesMut)` or `Datagram(BytesMut)`. `#[non_exhaustive]`. A stream engine is called with an empty `Stream` after `consumed`.
* `Capacity`: `Unique { available: bool }` or `Shared { open: usize, max: usize }`. `#[non_exhaustive]`.
* `RequestHead { method, uri, version, headers, protocol, streamed }`: `#[non_exhaustive]`, built with `RequestHead::new(method, uri, version, headers)`.
* `ResponseHead { status, version, headers }`: `#[non_exhaustive]`, built with `ResponseHead::new(status, version, headers)`.
* `OpenError`: `Full`, `GoingAway`, `Closed`. `#[non_exhaustive]`.
* `NetAction`: `Send(Bytes)`, `Datagram(Bytes)`, `Flush`, `Close`. `#[non_exhaustive]`. `Datagram` is one UDP datagram.
* `Event`: `Informational(ResponseHead)`, `Head(ResponseHead)`, `Data(Bytes)`, `Trailers(HeaderMap)`, `End`, `Reset(Error)`, `Writable`. `#[non_exhaustive]`.
* `ConnEvent`: `GoingAway`, `Closed(Option<Error>)`. `#[non_exhaustive]`.
* `pub type Output = fibre_http_core::engine::Output<Event, ConnEvent>`: `{ net, events, conn }`, `pub fn is_empty(&self) -> bool`.

### `h1::Engine`

Under `http1`. One exchange at a time.

* `pub fn new() -> Engine`
* `pub fn absolute_form() -> Engine`: request lines carry the whole URI, for a forward proxy.

Never emits `Event::Informational`. A response head over 64 KiB is an error. Bytes after a complete response close the connection.

A response that arrives while the request body is still being sent is read then. Once it is complete the rest of the body is not taken and the connection closes. A body that ends short of its `Content-Length` ends the exchange in `Event::Reset(Error::Protocol)`.

### `h2::Engine`

Under `http2`.

* `pub fn new() -> Engine`
* `pub fn keep_alive(self, interval: Duration, timeout: Duration) -> Engine`: PING after `interval` with nothing read while an exchange is open. With no PONG within `timeout`, every open exchange gets `Event::Reset(Error::Timeout)` and the connection closes.

The engine refuses server push. It lets the server send 4 MiB on a stream and 1 GiB on the connection before `consumed` gives the room back.

`next_deadline` is `None` without keep-alive or with no exchange open. Otherwise it is the next PING or the PONG deadline.

### `h3::Engine`

Under `http3`. Takes `Input::Datagram` and emits `NetAction::Datagram`. Every call emits whatever QUIC has ready to send.

* `pub fn new(config: quinn_proto::ClientConfig, server_name: &str, remote: SocketAddr, now: Instant) -> Result<Engine, Error>`: verifies the server as `server_name`. `config`'s TLS configuration offers `h3` as its only ALPN protocol.

`capacity` has `max` 0 until the QUIC handshake completes. QPACK uses the static table only, with a dynamic table capacity of 0 offered to the server. Response body read past 1 MiB unconsumed per exchange waits on `consumed`. Response fields over 256 KiB or a body that is not its `Content-Length` fail the exchange with `Error::Protocol`. One `send_body` call takes at most 256 KiB. Requests on streams at or past a GOAWAY's stream ID end in `Event::Reset(Error::Refused)`. `next_deadline` is QUIC's next timer.

## 8. Error handling

### `Error`

`#[non_exhaustive]`, `Clone`, `PartialEq`. Implements `std::error::Error`.

| Variant | Meaning |
|---|---|
| `Protocol(String)` | The peer broke the protocol or the request could not be built |
| `Reset(u32)` | The peer reset the exchange with this HTTP/2 or HTTP/3 error code |
| `Closed` | The connection ended before the exchange did. A body with no length that ends without a clean close, or over TLS without `close_notify`, fails with this or `Io` |
| `Refused` | The peer never processed the exchange (GOAWAY, `REFUSED_STREAM` or `H3_REQUEST_REJECTED`); safe to send again |
| `Timeout` | The request's deadline passed |
| `Io(String)` | A socket or body reader error |
| `Tls(String)` | The TLS handshake or configuration failed |
| `Url(String)` | The URL or a proxy URL is invalid |
| `Decode(String)` | The body could not be decoded |
| `TooManyRedirects` | More redirects than `redirects` allows |
| `TooLarge` | The body passed `max_response_size` |
| `Status(u16)` | From `error_for_status` |
| `ProxyAuth` | The proxy answered `CONNECT` with 407 or a SOCKS proxy refused the credentials |

A request that fails with `Refused` is sent again on another connection. One that fails with `Closed` or `Io` on a reused connection before its response head is sent again when its method is idempotent. A request makes at most three attempts and fails with the error of the last one. Neither retry applies to a reader or stream body.
