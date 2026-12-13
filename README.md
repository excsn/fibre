# Fibre

[![License: MPL-2.0](https://img.shields.io/badge/License-MPL%202.0-brightgreen.svg)](https://opensource.org/licenses/MPL-2.0)
[![Crates.io](https://img.shields.io/crates/v/fibre?label=fibre)](https://crates.io/crates/fibre)
[![Crates.io](https://img.shields.io/crates/v/fibre_cache?label=fibre_cache)](https://crates.io/crates/fibre_cache)
[![Crates.io](https://img.shields.io/crates/v/fibre_ioc?label=fibre_ioc)](https://crates.io/crates/fibre_ioc)

`fibre` is a workspace of high-performance, concurrent building blocks for Rust, designed to enable the development of best in class low-latency, low-overhead applications.

## Core Philosophy

*   **Performance-Oriented Design**: The libraries are designed from the ground up for speed and low overhead, using techniques like lock-free data structures and per-shard locking.
*   **Seamless Sync/Async Integration**: First-class support for both synchronous (`std::thread`) and asynchronous (`async/await`) Rust allows components to be integrated into any application architecture.
*   **Specialized, Not Generalized**: The project's philosophy is that the best performance comes from using the right tool for the job. We provide specialized implementations for specific concurrency patterns.
*   **Ergonomic and Safe API**: While performance is critical, the APIs are designed to be consistent, predictable and safe, leveraging Rust's type system to prevent common concurrency errors.

## Crates in this Workspace

*   **[`fibre`](./channels/README.md)**: A library of specialized, high-performance and memory-efficient sync/async channels (`spsc`, `mpsc`, `spmc`, `mpmc`).
*   **[`fibre_cache`](./cache/README.md)**: A comprehensive, flexible and high-performance concurrent caching library with modern eviction policies.
*   **[`fibre_http`](./http/README.md)**: An HTTP/1.1, HTTP/2 and HTTP/3 client whose blocking and async handles share one connection pool and switch with `to_sync` and `to_async`.
*   **[`fibre_http_core`](./http_core/README.md)**: What the HTTP client and server share: engine types, transports, the hybrid wait and the HTTP/2 and HTTP/3 codec pieces.
*   **[`fibre_http_server`](./http_server/README.md)**: An HTTP/1.1, HTTP/2 and HTTP/3 server with TLS by SNI and the post-quantum key exchange, handing each request and its connection's details to a handler.
*   **[`fibre_ioc`](./ioc/README.md)**: A flexible, thread-safe and dynamic Inversion of Control (IoC) container with support for optional dependencies and a single-threaded, non-`Send`/`Sync` variant.
*   **[`fibre_logging`](./logging/README.md)**: A flexible, multimode sync/async logging library that unifies the log and tracing ecosystems, driven by external configuration and featuring powerful debug instrumentation.
*   **[`fibre_stats`](./stats/README.md)**: Metrics for applications and libraries: counters, gauges, timers and states defined once with `metric!`, registered automatically, aggregated per second in process and handed to a sink in batches.
*   **[`fibre_tls`](./tls/README.md)**: X25519MLKEM768, the hybrid post-quantum TLS key exchange, for rustls on the ring provider.
*   **[`fibre_tracing`](./tracing/README.md)**: Span collection for the tracing ecosystem, turning one unit of work into a trace an application can read back while it runs, keep in memory and hand to an exporter.

## Notable Users

[Hi Stakes Markets Game](https://www.histakesgame.com) -  The worlds most advanced financial simulator, available on iPhone and Android.

## Documentation

Detailed documentation and usage guides can be found within each crate's directory:

*   **`fibre` (Channels)**: [Usage Guide](./channels/README.USAGE.md) | [API Reference (docs.rs)](https://docs.rs/fibre)
*   **`fibre_cache` (Cache)**: [Usage Guide](./cache/README.USAGE.md) | [API Reference (docs.rs)](https://docs.rs/fibre_cache)
*   **`fibre_http` (HTTP client)**: [Usage Guide](./http/README.USAGE.md) | [API Reference](./http/API_REFERENCE.md)
*   **`fibre_http_core` (HTTP shared parts)**: [Usage Guide](./http_core/README.USAGE.md) | [API Reference](./http_core/API_REFERENCE.md)
*   **`fibre_http_server` (HTTP server)**: [Usage Guide](./http_server/README.USAGE.md) | [API Reference](./http_server/API_REFERENCE.md)
*   **`fibre_ioc` (IoC Container)**: [Usage Guide](./ioc/README.USAGE.md) | [API Reference (docs.rs)](https://docs.rs/fibre_ioc)
*   **`fibre_logging` (Logging)**: [Usage Guide](./logging/README.USAGE.md) | [API Reference (docs.rs)](https://docs.rs/fibre_logging)
*   **`fibre_stats` (Metrics)**: [Usage Guide](./stats/README.USAGE.md) | [API Reference](./stats/API_REFERENCE.md) | [docs.rs](https://docs.rs/fibre_stats)
*   **`fibre_tls` (Post-quantum TLS)**: [Usage Guide](./tls/README.USAGE.md) | [API Reference](./tls/API_REFERENCE.md)
*   **`fibre_tracing` (Tracing)**: [Usage Guide](./tracing/README.USAGE.md) | [API Reference](./tracing/API_REFERENCE.md) | [docs.rs](https://docs.rs/fibre_tracing)

## License

This project is distributed under the terms of the **Mozilla Public License Version 2.0 (MPL-2.0)**. See [LICENSE](./LICENSE) for details.