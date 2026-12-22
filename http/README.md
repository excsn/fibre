# Fibre HTTP

Simple High Performance Multi-mode Sync/Async HTTP 1/2/3 client.

## Why Fibre HTTP

- **Fast.** Level with hyper on HTTP/1.1. Ahead of it on a shared HTTP/2 connection.
- **Faster blocking calls.** Ahead of reqwest's blocking client on HTTP/1.1.
- **One pool for sync and async code.** `to_sync()` and `to_async()` switch a client for free. Threads and tasks can share one HTTP/2 connection.
- **Bodies switch too.** Start a request in async code and read the body on a blocking thread.
- **No background runtime.** A blocking call does its own I/O on its own thread.
- **Not tied to a runtime.** Async callers can use connections another runtime opened.

## Performance

Requests a second for 64-byte GETs to a local hyper server with N concurrent callers, on an Apple M4 Pro. Each figure is the median of 10-second runs on 2026-12-21.

| | N | Fibre HTTP async | Fibre HTTP blocking | hyper | reqwest async | reqwest blocking |
|---|---|---|---|---|---|---|
| HTTP/1.1 | 1 | 44,681 | 46,228 | 45,984 | 39,592 | 29,604 |
| HTTP/1.1 | 8 | 146,495 | 136,273 | 146,075 | 129,416 | 90,503 |
| HTTP/1.1 | 32 | 165,482 | 119,155 | 171,769 | 169,674 | 102,624 |
| h2c | 1 | 39,111 | 42,531 | 42,948 | 34,625 | 26,128 |
| h2c | 8 | 101,988 | 83,696 | 84,954 | 76,642 | 86,012 |
| h2c | 32 | 138,286 | 161,854 | 85,710 | 80,866 | 126,062 |

HTTP/3 against a local quinn and h3 server, with the h3 crate on quinn as the other client. The Fibre HTTP figures are from 2026-12-21 and the h3 on quinn figures from 2026-11-22.

| | N | Fibre HTTP async | Fibre HTTP blocking | h3 on quinn |
|---|---|---|---|---|
| HTTP/3 | 1 | 30,850 | 31,525 | 30,039 |
| HTTP/3 | 4 | 53,740 | 51,475 | 49,539 |
| HTTP/3 | 8 | 61,441 | 58,576 | 49,175 |

## Features

- HTTP/1.1 keep-alive and HTTP/2 multiplexing, by ALPN or h2c prior knowledge.
- HTTP/3 over QUIC, learnt from `Alt-Svc` with fallback to TCP or by prior knowledge.
- HTTP/2 keepalive pings.
- One pool across clients and modes, with per-origin limits and idle expiry.
- HTTP proxies with `CONNECT` for HTTPS.
- rustls by default, offering the post-quantum key exchange X25519MLKEM768 first through [fibre_tls](https://crates.io/crates/fibre_tls). native-tls optional. Client certificates for mutual TLS.
- Per-request deadlines, browser-style redirects and safe retries.
- Streamed request bodies and `Expect: 100-continue`.
- Engine types, transports and codec pieces shared with [fibre_http_server](https://crates.io/crates/fibre_http_server) through [fibre_http_core](https://crates.io/crates/fibre_http_core), so a client build compiles no server code.

| Feature | Default |
|---|---|
| `http1`, `http2`, `rustls`, `webpki-roots` | on |
| `http3`, `native-roots`, `native-tls`, `hickory`, `gzip`, `zstd`, `json`, `cookies` | off |

## Getting Started

```toml
[dependencies]
fibre_http = "0"
```

```rust
use fibre_http::AsyncClient;

#[tokio::main]
async fn main() -> Result<(), fibre_http::Error> {
  let client = AsyncClient::new();
  let page = client.get("https://example.com/").send().await?.text().await?;
  println!("async: {} bytes", page.len());

  let blocking = client.clone().to_sync();
  let page = tokio::task::spawn_blocking(move || blocking.get("https://example.com/").send()?.text()).await.unwrap()?;
  println!("blocking, same pool: {} bytes", page.len());
  Ok(())
}
```

- [Usage guide](README.USAGE.md)
- [API reference](API_REFERENCE.md)

## Project Status: Beta

The API may still change.

## Limitations

- Unix only. Windows is not supported.
- HTTP/3 does not go through proxies and has no 0-RTT.
- HTTP/1.1 response trailers are dropped.

## License

MPL-2.0.
