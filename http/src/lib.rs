//! HTTP client whose handles switch between blocking and async with `to_sync` and `to_async`, sharing one connection pool.

#[cfg(feature = "http3")]
mod altsvc;
mod body;
mod client;
mod conn;
mod decode;
mod diag;
mod dial;
pub mod engine;
mod error;
#[cfg(feature = "http1")]
pub mod h1;
#[cfg(feature = "http2")]
pub mod h2;
#[cfg(feature = "http3")]
pub mod h3;
mod pool;
mod proxy;
mod response;

use fibre_http_core::{io, notify, sync, wait};

/// `now + d`, or a time that never comes when `d` is too long to add.
fn after(now: std::time::Instant, d: std::time::Duration) -> std::time::Instant {
  const NEVER: std::time::Duration = std::time::Duration::from_secs(100 * 365 * 24 * 60 * 60);
  now + d.min(NEVER)
}

/// Whether `method` defines a meaning for a request body, so an empty one is sent with `content-length: 0` (RFC 9110, section 8.6; RFC 10008 for `QUERY`).
pub(crate) fn carries_body(method: &http::Method) -> bool {
  use http::Method;
  matches!(*method, Method::POST | Method::PUT | Method::PATCH | Method::QUERY)
}

pub use body::{AsyncBody, SyncBody};
pub use client::{Async, AsyncClient, Blocking, ClientBuilder, RequestBuilder, SyncClient};
/// Connection driver counters, for measuring how callers share connections.
#[cfg(feature = "diagnostics")]
pub mod diagnostics {
  pub use crate::diag::{Snapshot, reset, snapshot};
}
pub use error::Error;
pub use pool::{Pool, PoolBuilder};
pub use proxy::Proxy;
pub use response::Response;
