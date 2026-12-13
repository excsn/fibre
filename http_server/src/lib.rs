//! HTTP/1.1, HTTP/2 and HTTP/3 server on sans-I/O engines, with post-quantum TLS through fibre_tls and the connection's SNI and certificate names handed to every request.

mod driver;
pub mod engine;
#[cfg(feature = "http1")]
pub mod h1;
#[cfg(feature = "http2")]
pub mod h2;
#[cfg(feature = "http3")]
pub mod h3;
#[cfg(feature = "http3")]
mod quic;
mod request;
mod server;
mod tls;

pub use fibre_http_core::Error;
pub use request::{BodySender, ConnInfo, Handler, Request, RequestBody, Response, ResponseBody};
pub use server::{Server, ServerBuilder};
pub use tls::{CertResolver, HandshakeFailure, Identity, TlsConfig};
