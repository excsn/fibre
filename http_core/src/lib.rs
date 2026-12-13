//! What fibre_http's client and fibre_http_server share: engine types, non-blocking transports, the hybrid wait and HTTP/2 and HTTP/3 codec pieces.

pub mod engine;
mod error;
#[cfg(feature = "http2")]
pub mod h2;
#[cfg(feature = "http3")]
pub mod h3;
pub mod io;
pub mod notify;
pub mod sync;
pub mod wait;

pub use error::Error;
