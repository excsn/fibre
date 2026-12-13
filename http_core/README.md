# Fibre HTTP Core

The pieces the [fibre_http](https://crates.io/crates/fibre_http) client and the [fibre_http_server](https://crates.io/crates/fibre_http_server) server share.

A client build compiles no server code and a server build compiles no client code. Each depends on this crate. This crate depends on neither of them.

## What is in it

- **Engine types.** `ExchangeId`, `RequestHead`, `ResponseHead`, `NetAction`, `Input` and `Output<E, C>`, which carries a client's or a server's events. A protocol engine on either side takes bytes in and gives these out, with no I/O and no clock.
- **Transports.** `io::Io` is a non-blocking TCP socket, TLS over one or a connected UDP socket. TLS is rustls on either side or native-tls as a client.
- **The hybrid wait.** `wait` waits on a socket with `poll(2)` for a blocking caller and with tokio's reactor for an async one. `notify` is a wake-up blocking threads and async tasks wait on alike.
- **HTTP/2 by hand.** `h2::MemIo` and `h2::Flag` let the `h2` crate run over in-memory buffers and be polled with flag wakers, client or server.
- **HTTP/3 framing.** QUIC varints, frame headers, the control stream's opening bytes and QPACK with the static table only.
- **`Error`.** The errors both sides share: `Protocol`, `Reset`, `Closed`, `Refused`, `Timeout`, `Io` and `Tls`.

## Features

| Feature | Default | Turns on |
|---|---|---|
| `http2` | no | `h2::MemIo` and `h2::Flag` |
| `http3` | no | HTTP/3 framing and QPACK |
| `rustls` | no | `Io::Tls` over rustls |
| `native-tls` | no | `Io::Native`, a native-tls client |

## Getting Started

Most programs use the client or the server and never name this crate. A program that writes its own engine or driver depends on it directly:

```toml
[dependencies]
fibre_http_core = { version = "0", features = ["http3"] }
```

- [Usage guide](README.USAGE.md)
- [API reference](API_REFERENCE.md)

## Project Status: Beta

The API follows what the client and server need and may still change.

## Limitations

- Unix only. Windows is not supported.
- QPACK has no dynamic table. An endpoint using this crate advertises a dynamic table capacity of 0.

## License

MPL-2.0.
