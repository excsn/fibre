# Usage Guide: fibre_http_server

How to serve HTTP/1.1, HTTP/2 and HTTP/3 with fibre_http_server, from a first handler to graceful shutdown.

## Table of Contents

* [Core Concepts](#core-concepts)
* [Quick Start](#quick-start)
  * [Plain HTTP/1.1](#plain-http11)
  * [HTTPS with HTTP/2 and HTTP/3](#https-with-http2-and-http3)
* [Writing a Handler](#writing-a-handler)
* [Reading the Request Body](#reading-the-request-body)
* [Sending a Response](#sending-a-response)
  * [Whole bodies](#whole-bodies)
  * [Streamed bodies](#streamed-bodies)
* [Routing by Host and Answering 421](#routing-by-host-and-answering-421)
* [Upgrading an HTTP/1.1 Connection](#upgrading-an-http11-connection)
* [WebSockets over HTTP/2 and HTTP/3](#websockets-over-http2-and-http3)
* [Configuring TLS](#configuring-tls)
  * [Certificates that change while serving](#certificates-that-change-while-serving)
  * [Counting failed handshakes](#counting-failed-handshakes)
* [Tuning Connections](#tuning-connections)
* [Serving a Connection You Accepted](#serving-a-connection-you-accepted)
* [Shutting Down Gracefully](#shutting-down-gracefully)
* [Driving an Engine Yourself](#driving-an-engine-yourself)
* [Error Handling](#error-handling)

## Core Concepts

* **Server**: one handler and the accept loops serving it. Cloning shares it.
* **Handler**: an async function from `Request` to `Response`. Each request runs it in its own task.
* **Request**: the head, a body read on demand and the connection it arrived on.
* **ConnInfo**: the connection's peer address, local address, SNI, certificate names and protocol.
* **Response**: a status, headers and a body that is empty, whole or streamed.
* **BodySender**: the half of a streamed response body the handler writes to.
* **Identity**: a certificate chain and key, with the DNS names the certificate covers.
* **TlsConfig**: the identities a server presents, picked by the client's SNI.
* **CertResolver**: your own pick of the identity for each handshake, for certificates that change while serving.
* **ALPN**: how TLS agrees HTTP/2 or HTTP/1.1 with the client.
* **Engine**: a protocol state machine with no I/O. The server runs one per TCP connection and one HTTP/3 endpoint per UDP socket.
* **Driver**: the task that moves bytes between a socket and its engine and hands requests to the handler.
* **Graceful shutdown**: no new connections or requests while every request in flight finishes.

## Quick Start

### Plain HTTP/1.1

```rust
use fibre_http_server::{Request, Response, Server};

#[tokio::main]
async fn main() -> Result<(), fibre_http_server::Error> {
  let server = Server::builder().build(|req: Request| async move { Response::ok(format!("you asked for {}", req.uri())) })?;
  let addr = server.bind_tcp("127.0.0.1:8080")?;
  println!("listening on http://{addr}");
  server.closed().await;
  Ok(())
}
```

### HTTPS with HTTP/2 and HTTP/3

TCP offers `h2` and `http/1.1` through ALPN. UDP serves HTTP/3 with the same certificates. Bind both to the same port so clients can switch to HTTP/3.

```rust
use fibre_http_server::{Identity, Request, Response, Server, TlsConfig};

#[tokio::main]
async fn main() -> Result<(), fibre_http_server::Error> {
  let identity = Identity::from_pem(&std::fs::read("cert.pem")?, &std::fs::read("key.pem")?)?;
  let server = Server::builder()
    .tls(TlsConfig::new(identity))
    .build(|req: Request| async move { Response::ok(format!("{:?}", req.version())).header("alt-svc", "h3=\":443\"") })?;
  server.bind_tcp("0.0.0.0:443")?;
  server.bind_udp("0.0.0.0:443")?;
  server.closed().await;
  Ok(())
}
```

`bind_udp` needs the `http3` feature.

## Writing a Handler

A closure works. So does a type implementing `Handler`, which is the way to carry state:

```rust
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use fibre_http_server::{Handler, Request, Response};

struct Counter(Arc<AtomicU64>);

impl Handler for Counter {
  async fn call(&self, _req: Request) -> Response {
    let n = self.0.fetch_add(1, Ordering::Relaxed) + 1;
    Response::ok(n.to_string())
  }
}

let server = Server::builder().build(Counter(Arc::new(AtomicU64::new(0))))?;
```

A handler that panics resets only its own exchange. Over HTTP/1.1 that closes the connection.

## Reading the Request Body

Read it in chunks as they arrive:

```rust
async fn upload(mut req: Request) -> Response {
  let mut total = 0;
  while let Some(chunk) = req.body_mut().chunk().await.unwrap_or(None) {
    total += chunk.len();
  }
  Response::ok(format!("{total} bytes"))
}
```

Or whole:

```rust
let body = req.body_mut().bytes().await?;
```

The client sends more only as the handler reads. Dropping the body unread is fine: the connection discards the rest. Trailers are available once the body has ended:

```rust
let body = req.body_mut().bytes().await?;
if let Some(trailers) = req.body_mut().trailers() {
  println!("{trailers:?}");
}
```

## Sending a Response

### Whole bodies

```rust
use http::StatusCode;

Response::ok("hello");
Response::ok(bytes::Bytes::from(vec![0u8; 4096])).header("content-type", "application/octet-stream");
Response::new(StatusCode::SERVICE_UNAVAILABLE).header("retry-after", "5");
```

A whole or empty body gets its `content-length` unless one is set. A 503 needs no body read first: answer and drop the request.

### Streamed bodies

`ResponseBody::channel` returns a sender and the body. Return the response at once and send from another task. Dropping the sender ends the body.

```rust
use fibre_http_server::{Request, Response, ResponseBody};

async fn ticks(_req: Request) -> Response {
  let (tx, body) = ResponseBody::channel(4);
  tokio::spawn(async move {
    for i in 0..10 {
      if tx.send(format!("tick {i}\n")).await.is_err() {
        return;
      }
      tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
  });
  Response::ok(body).header("content-type", "text/plain")
}
```

`send` waits while 4 chunks are queued, so a slow client slows the sender. `abort` resets the exchange instead of ending it cleanly.

## Routing by Host and Answering 421

`Request::host` reads `:authority` or the Host header. `ConnInfo::covers` says whether the connection's certificate covers a host. A request for a host the connection cannot serve gets 421, so the client retries on a new connection:

```rust
use http::StatusCode;

async fn route(req: Request) -> Response {
  let Some(host) = req.host().map(str::to_owned) else { return Response::new(StatusCode::BAD_REQUEST) };
  if req.conn().is_tls() && !req.conn().covers(&host) {
    return Response::new(StatusCode::MISDIRECTED_REQUEST);
  }
  match host.as_str() {
    "api.example.com" => Response::ok("api"),
    _ => Response::new(StatusCode::NOT_FOUND),
  }
}
```

The rest of the connection is there too:

```rust
let c = req.conn();
println!("{} via {:?}, sni {:?}, certificate {:?}", c.peer(), c.version(), c.server_name(), c.cert_names());
```

## Upgrading an HTTP/1.1 Connection

An HTTP/1.1 request with `Upgrade` and `Connection: upgrade`, such as a WebSocket handshake, can be answered 101 with a streamed body. After the 101 the request body carries the client's bytes and the response body carries yours, both unframed:

```rust
use http::StatusCode;

async fn tunnel(mut req: Request) -> Response {
  let (tx, body) = ResponseBody::channel(8);
  tokio::spawn(async move {
    while let Ok(Some(bytes)) = req.body_mut().chunk().await {
      if tx.send(bytes).await.is_err() {
        return;
      }
    }
  });
  Response::new(StatusCode::SWITCHING_PROTOCOLS).header("upgrade", "websocket").header("connection", "upgrade").with_body(body)
}
```

The request body ends when the client closes its side. Ending the response body closes the connection. Any other answer to an upgrade request is an ordinary response and the connection stays HTTP.

## WebSockets over HTTP/2 and HTTP/3

HTTP/2 and HTTP/3 carry a WebSocket on one stream with an extended CONNECT (RFC 8441, RFC 9220). The server announces it. `Request::protocol` names what the client asked for. A 200 opens the stream: the request body carries the client's bytes and the response body carries yours, as in an upgrade:

```rust
async fn handle(mut req: Request) -> Response {
  if req.method() != Method::CONNECT || req.protocol() != Some("websocket") {
    return Response::new(StatusCode::BAD_REQUEST);
  }
  let (tx, body) = ResponseBody::channel(4);
  tokio::spawn(async move {
    while let Ok(Some(chunk)) = req.body_mut().chunk().await {
      if tx.send(chunk).await.is_err() {
        return;
      }
    }
  });
  Response::ok("").with_body(body)
}
```

Ending the response body ends the stream, not the connection.

## Configuring TLS

One identity per certificate. The client's SNI picks the first identity covering it. A client with no SNI gets the first:

```rust
use fibre_http_server::{Identity, TlsConfig};

let main = Identity::from_pem(&std::fs::read("example.com.pem")?, &std::fs::read("example.com.key")?)?;
let other = Identity::from_pem(&std::fs::read("other.test.pem")?, &std::fs::read("other.test.key")?)?;
println!("{:?}", other.names());
let tls = TlsConfig::new(main).add(other);
```

X25519MLKEM768 is preferred by default. Turn it off to prefer X25519:

```rust
let tls = TlsConfig::new(identity).post_quantum(false);
```

### Certificates that change while serving

A `CertResolver` is asked for the certificate at every handshake, so certificates can be replaced without rebuilding the server. Returning `None` fails that handshake:

```rust
use std::sync::{Arc, RwLock};
use fibre_http_server::{CertResolver, Identity, TlsConfig};

struct Current(RwLock<Option<Identity>>);

impl CertResolver for Current {
  fn resolve(&self, server_name: Option<&str>) -> Option<Identity> {
    self.0.read().unwrap().clone().filter(|i| server_name.is_none_or(|n| i.covers(n)))
  }
}

let current = Arc::new(Current(RwLock::new(Some(identity))));
let tls = TlsConfig::from_resolver(current.clone());
*current.0.write().unwrap() = Some(renewed);
```

`ConnInfo::cert_names` holds the names of the certificate the handshake presented, so a later change does not alter what a connection already open reports.

### Counting failed handshakes

A handshake that fails or times out never reaches the handler. `on_handshake_failure` is called once for each, over TCP and QUIC, with the client's address and the name it asked for:

```rust
use fibre_http_server::{HandshakeFailure, Server};

let server = Server::builder()
  .tls(tls)
  .on_handshake_failure(|f: &HandshakeFailure| {
    let kind = if f.timed_out { "timeout" } else { "failure" };
    eprintln!("handshake {kind} from {} for {:?}", f.peer, f.server_name);
  })
  .build(handler)?;
```

It runs on the connection's task, so keep it short.

## Tuning Connections

```rust
use std::time::Duration;

let server = Server::builder()
  .tls(tls)
  .http2_max_concurrent_streams(100)
  .handshake_timeout(Duration::from_secs(5))
  .idle_timeout(Some(Duration::from_secs(30)))
  .build(handler)?;
```

`http2(false)` leaves `h2` out of ALPN, so TLS clients speak HTTP/1.1. A listener or socket you opened yourself goes in with `serve_tcp` or `serve_udp`:

```rust
let listener = std::net::TcpListener::bind("[::]:8443")?;
server.serve_tcp(listener)?;
```

## Serving a Connection You Accepted

A proxy often reads from a connection before HTTP starts: a PROXY protocol header or a peek at the ClientHello to decide whether to terminate TLS at all. Accept it yourself and hand it over with `serve_connection`, passing the addresses the handlers should see. It returns when the connection closes:

```rust
let listener = tokio::net::TcpListener::bind("0.0.0.0:443").await?;
loop {
  let (sock, peer) = listener.accept().await?;
  let local = sock.local_addr()?;
  let server = server.clone();
  tokio::spawn(async move {
    let (client, destination) = read_proxy_header(&sock, peer, local).await;
    server.serve_connection(sock, client, destination).await;
  });
}
```

`shutdown` and `closed` cover these connections too. After `shutdown`, `serve_connection` drops the connection at once.

## Shutting Down Gracefully

`shutdown` stops accepting and asks every connection to finish what it has. `closed` waits until they have:

```rust
tokio::signal::ctrl_c().await.ok();
server.shutdown();
if tokio::time::timeout(std::time::Duration::from_secs(30), server.closed()).await.is_err() {
  eprintln!("{} connections still open", server.running());
}
```

HTTP/1.1 sends `Connection: close` on the response in flight. HTTP/2 and HTTP/3 send GOAWAY, so a client sends its next request elsewhere.

One HTTP/3 socket can be shut down on its own, for an address that is going away. `serve_udp_until` shuts that socket down when its future completes and leaves the others serving:

```rust
let stop = tokio_util::sync::CancellationToken::new();
server.serve_udp_until(std::net::UdpSocket::bind("192.0.2.10:443")?, stop.clone().cancelled_owned())?;
stop.cancel();
```

## Driving an Engine Yourself

The engines are public for drivers of your own. Feed bytes in, answer `Event::Request` and send what lands in `out.net`:

```rust
use bytes::BytesMut;
use fibre_http_server::engine::{Event, Input, NetAction, Output, ResponseHead, ServerEngine};
use fibre_http_server::h1::Engine;

let mut engine = Engine::new();
let mut out = Output::default();
let mut input = BytesMut::from(&b"GET / HTTP/1.1\r\nhost: a.test\r\n\r\n"[..]);
engine.on_input(Input::Stream(&mut input), std::time::Instant::now(), &mut out);
let (id, Event::Request(head)) = out.events.remove(0) else { unreachable!() };
println!("{} {}", head.method, head.uri);
let head = ResponseHead { status: http::StatusCode::NO_CONTENT, version: http::Version::HTTP_11, headers: Default::default() };
engine.respond(id, head, true, &mut out)?;
for action in out.net.drain(..) {
  if let NetAction::Send(bytes) = action {
    socket_write(&bytes);
  }
}
```

`h3::Endpoint` has the same calls for QUIC, with `on_datagram` and `take_transmits` in place of a byte stream.

## Error Handling

The body of a request fails when the client gives up on it:

```rust
use fibre_http_server::Error;

match req.body_mut().bytes().await {
  Ok(body) => Response::ok(body),
  Err(Error::Reset(code)) => {
    eprintln!("client reset the request with {code:#x}");
    Response::new(http::StatusCode::BAD_REQUEST)
  }
  Err(Error::Closed) => Response::new(http::StatusCode::BAD_REQUEST),
  Err(e) => {
    eprintln!("{e}");
    Response::new(http::StatusCode::INTERNAL_SERVER_ERROR)
  }
}
```

`BodySender::send` returns `Error::Closed` once the exchange is gone, which is the signal to stop producing. Building a server fails with `Error::Tls` when a certificate or key cannot be used. Binding fails with `Error::Io`.
