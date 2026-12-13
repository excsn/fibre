# Fibre HTTP Server

HTTP/1.1, HTTP/2 and HTTP/3 server with post-quantum TLS, built on sans-I/O protocol engines.

## Why Fibre HTTP Server

- **Three protocols, one handler.** The same `async fn(Request) -> Response` answers HTTP/1.1, HTTP/2 agreed through ALPN and HTTP/3 over QUIC.
- **Knows its connection.** Every request carries the client's address, the SNI it sent and the DNS names of the certificate the connection presented, so a handler can answer 421 for a host the connection cannot serve.
- **Post-quantum TLS.** rustls on ring with X25519MLKEM768 preferred through [fibre_tls](https://crates.io/crates/fibre_tls), for TCP and QUIC alike. Several certificates, picked by SNI.
- **Bodies pull.** A request body arrives as the handler reads it: HTTP/2 and HTTP/3 grant window and HTTP/1.1 reads the socket only as fast as the handler consumes.
- **Graceful shutdown.** One call stops accepting, sends GOAWAY on HTTP/2 and HTTP/3 and lets requests in flight finish.
- **No client inside.** It shares engine types and transports with the [fibre_http](https://crates.io/crates/fibre_http) client through [fibre_http_core](https://crates.io/crates/fibre_http_core) and compiles none of the client.

## Features

- HTTP/1.1 keep-alive and pipelining through `ureq-proto`'s server state machine, with `Expect: 100-continue`.
- HTTP/2 through `h2`, polled by hand over in-memory buffers.
- HTTP/3 through `quinn-proto` with framing and a static-table QPACK of its own.
- Whole, empty and streamed response bodies, with `content-length` set for whole ones.
- Per-request cancellation: an HTTP/2 or HTTP/3 reset reaches the handler's body as an error.
- TLS handshake and idle timeouts.

| Feature | Default | Turns on |
|---|---|---|
| `http1` | yes | HTTP/1.1 |
| `http2` | yes | HTTP/2, offered through ALPN |
| `http3` | no | HTTP/3 over QUIC |

## Getting Started

```toml
[dependencies]
fibre_http_server = { version = "0", features = ["http3"] }
tokio = { version = "1", features = ["macros", "rt-multi-thread"] }
```

```rust
use fibre_http_server::{Identity, Request, Response, Server, TlsConfig};
use http::StatusCode;

#[tokio::main]
async fn main() -> Result<(), fibre_http_server::Error> {
  let identity = Identity::from_pem(&std::fs::read("cert.pem")?, &std::fs::read("key.pem")?)?;
  let server = Server::builder().tls(TlsConfig::new(identity)).build(|req: Request| async move {
    match req.host() {
      Some(host) if req.conn().covers(host) => Response::ok(format!("hello from {host}")),
      _ => Response::new(StatusCode::MISDIRECTED_REQUEST),
    }
  })?;
  server.bind_tcp("0.0.0.0:443")?;
  server.bind_udp("0.0.0.0:443")?;
  tokio::signal::ctrl_c().await.ok();
  server.shutdown();
  server.closed().await;
  Ok(())
}
```

- [Usage guide](README.USAGE.md)
- [API reference](API_REFERENCE.md)

## Project Status: Beta

The API may still change.

## Limitations

- Unix only. Windows is not supported.
- Serving needs a tokio runtime. Handlers are async.
- HTTP/1.1 sends a response head only once the request body has been read, so a full-duplex stream over HTTP/1.1 stalls once the unread body passes 256 KiB.
- No response trailers, no HTTP/2 server push and no HTTP/3 0-RTT.
- No h2c: plain TCP serves HTTP/1.1 only.
- Client certificates are not requested.

## License

MPL-2.0.
