//! Certificates and the TLS configuration a server builds from them, on fibre_tls's post-quantum provider.

use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

use crate::Error;

/// A TLS handshake that did not complete, as reported to [`ServerBuilder::on_handshake_failure`](crate::ServerBuilder::on_handshake_failure).
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct HandshakeFailure {
  /// The client's address. For a connection given to `serve_connection`, the `peer` it was given.
  pub peer: SocketAddr,
  /// The name the client asked for (SNI). `None` when it sent none or its ClientHello never arrived.
  pub server_name: Option<String>,
  /// The handshake outlasted the handshake timeout (for QUIC, the idle timeout).
  pub timed_out: bool,
  /// The connection was QUIC, for HTTP/3.
  pub quic: bool,
}

pub(crate) type HandshakeObserver = Arc<dyn Fn(&HandshakeFailure) + Send + Sync>;

/// A certificate chain, its private key and the DNS names the leaf certificate covers.
#[derive(Clone)]
pub struct Identity {
  key: Arc<CertifiedKey>,
  names: Arc<[String]>,
}

impl fmt::Debug for Identity {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Identity").field("names", &self.names).finish_non_exhaustive()
  }
}

impl Identity {
  /// An identity from a PEM certificate chain with the leaf first plus a PEM private key. The names are read from the leaf's subject alternative names.
  pub fn from_pem(chain_pem: &[u8], key_pem: &[u8]) -> Result<Self, Error> {
    let chain = CertificateDer::pem_slice_iter(chain_pem).collect::<Result<Vec<_>, _>>().map_err(|e| Error::Tls(format!("certificate chain: {e}")))?;
    let key = PrivateKeyDer::from_pem_slice(key_pem).map_err(|e| Error::Tls(format!("private key: {e}")))?;
    Self::from_der(chain, key)
  }

  /// An identity from a DER certificate chain with the leaf first plus a DER private key.
  pub fn from_der(chain: Vec<CertificateDer<'static>>, key: PrivateKeyDer<'static>) -> Result<Self, Error> {
    let leaf = chain.first().ok_or_else(|| Error::Tls("certificate chain: no certificate".into()))?;
    let names: Arc<[String]> = {
      let cert = webpki::EndEntityCert::try_from(leaf).map_err(|e| Error::Tls(format!("certificate: {e}")))?;
      cert.valid_dns_names().map(|n| n.to_ascii_lowercase()).collect()
    };
    let signing = fibre_tls::crypto_provider().key_provider.load_private_key(key).map_err(|e| Error::Tls(format!("private key: {e}")))?;
    Ok(Self { key: Arc::new(CertifiedKey::new(chain, signing)), names })
  }

  /// The same certificate covering `names` instead of those read from it, such as a certificate's common name when it has no subject alternative names. They are lowercased.
  pub fn with_names<S: Into<String>>(mut self, names: impl IntoIterator<Item = S>) -> Self {
    self.names = names.into_iter().map(|n| n.into().to_ascii_lowercase()).collect();
    self
  }

  /// The DNS names the leaf certificate covers, lowercase. A wildcard name keeps its `*.`.
  pub fn names(&self) -> &[String] {
    &self.names
  }

  /// Whether the certificate covers `host`: an exact name or a wildcard matching one label.
  pub fn covers(&self, host: &str) -> bool {
    covers(&self.names, host)
  }
}

/// Whether `names` cover `host`, as RFC 6125 section 6.4.3 matches a wildcard: `*.a.test` covers `b.a.test` and not `a.test` or `c.b.a.test`.
pub(crate) fn covers(names: &[String], host: &str) -> bool {
  let host = host.trim_end_matches('.').to_ascii_lowercase();
  names.iter().any(|name| match name.strip_prefix("*.") {
    Some(suffix) => host.split_once('.').is_some_and(|(label, rest)| !label.is_empty() && rest == suffix),
    None => *name == host,
  })
}

/// Picks the certificate a connection presents from the name the client sends (SNI). It runs once per TLS handshake, so the answer may change while the server runs. `None` fails that handshake.
pub trait CertResolver: Send + Sync + 'static {
  fn resolve(&self, server_name: Option<&str>) -> Option<Identity>;
}

/// The certificates a server presents, chosen by the name the client sends (SNI).
#[derive(Clone)]
pub struct TlsConfig {
  resolver: Option<Arc<dyn CertResolver>>,
  identities: Vec<Identity>,
  post_quantum: bool,
}

impl fmt::Debug for TlsConfig {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("TlsConfig").field("resolver", &self.resolver.is_some()).field("identities", &self.identities).field("post_quantum", &self.post_quantum).finish()
  }
}

impl TlsConfig {
  /// A configuration presenting `identity`.
  pub fn new(identity: Identity) -> Self {
    Self { resolver: None, identities: vec![identity], post_quantum: true }
  }

  /// A configuration asking `resolver` for each connection's certificate. Identities added with [`TlsConfig::add`] answer when it returns `None`.
  pub fn from_resolver(resolver: Arc<dyn CertResolver>) -> Self {
    Self { resolver: Some(resolver), identities: Vec::new(), post_quantum: true }
  }

  /// Adds another certificate. A client's SNI picks the first identity covering it. A client with no SNI gets the first identity. So does one no identity covers.
  pub fn add(mut self, identity: Identity) -> Self {
    self.identities.push(identity);
    self
  }

  /// Whether the hybrid post-quantum key exchange X25519MLKEM768 is preferred, on by default. Off, P-384 is preferred, then X25519. Both offer the classical groups to a client that has no hybrid.
  pub fn post_quantum(mut self, on: bool) -> Self {
    self.post_quantum = on;
    self
  }

  /// The identities added with [`TlsConfig::new`] and [`TlsConfig::add`].
  pub fn identities(&self) -> &[Identity] {
    &self.identities
  }

  /// The identity presented to a client that sent `server_name`: the resolver's answer, else the first identity covering the name, else the first identity. `None` when there is none.
  pub fn select(&self, server_name: Option<&str>) -> Option<Identity> {
    if let Some(identity) = self.resolver.as_ref().and_then(|r| r.resolve(server_name)) {
      return Some(identity);
    }
    server_name.and_then(|n| self.identities.iter().find(|i| i.covers(n))).or(self.identities.first()).cloned()
  }

  fn provider(&self) -> Arc<CryptoProvider> {
    if self.post_quantum { fibre_tls::crypto_provider() } else { fibre_tls::classical_crypto_provider() }
  }

  /// A rustls server configuration offering `alpn`, TLS 1.2 and 1.3. Each connection takes a copy from [`Presented::config`].
  pub(crate) fn rustls(&self, alpn: Vec<Vec<u8>>) -> Result<Arc<rustls::ServerConfig>, Error> {
    let mut config = rustls::ServerConfig::builder_with_provider(self.provider())
      .with_safe_default_protocol_versions()
      .map_err(|e| Error::Tls(e.to_string()))?
      .with_no_client_auth()
      .with_cert_resolver(Arc::new(Presenting { tls: self.clone(), presented: Presented::default() }));
    config.alpn_protocols = alpn;
    Ok(Arc::new(config))
  }

  /// The QUIC server configuration offering `h3` over TLS 1.3 that every connection copies.
  #[cfg(feature = "http3")]
  pub(crate) fn quic(&self) -> Result<QuicTls, Error> {
    let mut rustls = rustls::ServerConfig::builder_with_provider(self.provider())
      .with_protocol_versions(&[&rustls::version::TLS13])
      .map_err(|e| Error::Tls(e.to_string()))?
      .with_no_client_auth()
      .with_cert_resolver(Arc::new(Presenting { tls: self.clone(), presented: Presented::default() }));
    rustls.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn_proto::crypto::rustls::QuicServerConfig::try_from(rustls.clone()).map_err(|e| Error::Tls(e.to_string()))?;
    let quic = quinn_proto::ServerConfig::with_crypto(Arc::new(crypto));
    Ok(QuicTls { tls: self.clone(), rustls, quic })
  }
}

/// What an HTTP/3 endpoint copies for each connection it accepts.
#[cfg(feature = "http3")]
pub(crate) struct QuicTls {
  tls: TlsConfig,
  rustls: rustls::ServerConfig,
  pub(crate) quic: quinn_proto::ServerConfig,
}

#[cfg(feature = "http3")]
impl QuicTls {
  /// A copy whose TLS resolver records into a new `Presented`. Transport settings and the token key stay shared.
  pub(crate) fn for_connection(&self) -> Result<(Arc<quinn_proto::ServerConfig>, Presented), Error> {
    let (config, presented) = Presented::config(&self.tls, &self.rustls);
    let crypto = quinn_proto::crypto::rustls::QuicServerConfig::try_from(config).map_err(|e| Error::Tls(e.to_string()))?;
    let mut quic = self.quic.clone();
    quic.crypto = Arc::new(crypto);
    Ok((Arc::new(quic), presented))
  }
}

/// The name one connection asked for and the identity it was presented, set during its handshake. A handshake that reads a second ClientHello after a HelloRetryRequest resolves again. The later answer is the one presented.
#[derive(Debug, Clone, Default)]
pub(crate) struct Presented(Arc<Mutex<PresentedState>>);

#[derive(Debug, Default)]
struct PresentedState {
  server_name: Option<String>,
  identity: Option<Identity>,
}

impl Presented {
  /// The certificate names of the identity presented. Empty before the handshake picked one.
  pub(crate) fn names(&self) -> Arc<[String]> {
    self.0.lock().unwrap_or_else(|e| e.into_inner()).identity.as_ref().map(|i| i.names.clone()).unwrap_or_else(|| Arc::from(Vec::new()))
  }

  /// The name the ClientHello asked for. Kept when no certificate was found for it.
  pub(crate) fn server_name(&self) -> Option<String> {
    self.0.lock().unwrap_or_else(|e| e.into_inner()).server_name.clone()
  }

  /// A copy of `base` whose resolver records into a new `Presented`.
  pub(crate) fn config(tls: &TlsConfig, base: &rustls::ServerConfig) -> (Arc<rustls::ServerConfig>, Presented) {
    let presented = Presented::default();
    let mut config = base.clone();
    config.cert_resolver = Arc::new(Presenting { tls: tls.clone(), presented: presented.clone() });
    (Arc::new(config), presented)
  }
}

struct Presenting {
  tls: TlsConfig,
  presented: Presented,
}

impl fmt::Debug for Presenting {
  fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    f.debug_struct("Presenting").finish_non_exhaustive()
  }
}

impl ResolvesServerCert for Presenting {
  fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
    let server_name = hello.server_name().map(str::to_owned);
    let identity = self.tls.select(server_name.as_deref());
    let key = identity.as_ref().map(|i| i.key.clone());
    let mut state = self.presented.0.lock().unwrap_or_else(|e| e.into_inner());
    state.server_name = server_name;
    state.identity = identity;
    key
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn a_wildcard_covers_one_label_and_an_exact_name_covers_itself() {
    let names = vec!["a.test".to_string(), "*.b.test".to_string()];
    assert!(covers(&names, "a.test"));
    assert!(covers(&names, "A.Test."));
    assert!(covers(&names, "x.b.test"));
    assert!(!covers(&names, "b.test"));
    assert!(!covers(&names, "y.x.b.test"));
    assert!(!covers(&names, ".b.test"));
    assert!(!covers(&names, "c.test"));
  }

  #[test]
  fn names_given_replace_those_read_from_the_certificate() {
    let ck = rcgen::generate_simple_self_signed(vec!["san.test".to_string()]).unwrap();
    let identity = Identity::from_pem(ck.cert.pem().as_bytes(), ck.signing_key.serialize_pem().as_bytes()).unwrap();
    assert_eq!(identity.names(), ["san.test"]);

    let identity = identity.with_names(["CN.Test", "*.Wild.Test"]);
    assert_eq!(identity.names(), ["cn.test", "*.wild.test"]);
    assert!(identity.covers("cn.test") && identity.covers("x.wild.test") && !identity.covers("san.test"));
  }
}
