//! Certificates and the TLS configuration a server builds from them, on fibre_tls's post-quantum provider.

use std::fmt;
use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use rustls::server::{ClientHello, ResolvesServerCert};
use rustls::sign::CertifiedKey;

use crate::Error;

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

/// The certificates a server presents, chosen by the name the client sends (SNI).
#[derive(Debug, Clone)]
pub struct TlsConfig {
  identities: Vec<Identity>,
  post_quantum: bool,
}

impl TlsConfig {
  /// A configuration presenting `identity`.
  pub fn new(identity: Identity) -> Self {
    Self { identities: vec![identity], post_quantum: true }
  }

  /// Adds another certificate. A client's SNI picks the first identity covering it. A client with no SNI gets the first identity. So does one no identity covers.
  pub fn add(mut self, identity: Identity) -> Self {
    self.identities.push(identity);
    self
  }

  /// Whether the hybrid post-quantum key exchange X25519MLKEM768 is preferred, on by default. Off, X25519 is preferred. Both offer the classical groups to a client that has no hybrid.
  pub fn post_quantum(mut self, on: bool) -> Self {
    self.post_quantum = on;
    self
  }

  pub fn identities(&self) -> &[Identity] {
    &self.identities
  }

  /// The identity presented to a client that sent `server_name`.
  pub fn select(&self, server_name: Option<&str>) -> &Identity {
    server_name.and_then(|n| self.identities.iter().find(|i| i.covers(n))).unwrap_or(&self.identities[0])
  }

  fn provider(&self) -> Arc<CryptoProvider> {
    if self.post_quantum { fibre_tls::crypto_provider() } else { fibre_tls::classical_crypto_provider() }
  }

  /// A rustls server configuration offering `alpn`, TLS 1.2 and 1.3.
  pub(crate) fn rustls(&self, alpn: Vec<Vec<u8>>) -> Result<Arc<rustls::ServerConfig>, Error> {
    let mut config = rustls::ServerConfig::builder_with_provider(self.provider())
      .with_safe_default_protocol_versions()
      .map_err(|e| Error::Tls(e.to_string()))?
      .with_no_client_auth()
      .with_cert_resolver(Arc::new(Resolver(self.clone())));
    config.alpn_protocols = alpn;
    Ok(Arc::new(config))
  }

  /// A QUIC server configuration offering `h3` over TLS 1.3.
  #[cfg(feature = "http3")]
  pub(crate) fn quic(&self) -> Result<quinn_proto::ServerConfig, Error> {
    let mut config = rustls::ServerConfig::builder_with_provider(self.provider())
      .with_protocol_versions(&[&rustls::version::TLS13])
      .map_err(|e| Error::Tls(e.to_string()))?
      .with_no_client_auth()
      .with_cert_resolver(Arc::new(Resolver(self.clone())));
    config.alpn_protocols = vec![b"h3".to_vec()];
    let crypto = quinn_proto::crypto::rustls::QuicServerConfig::try_from(config).map_err(|e| Error::Tls(e.to_string()))?;
    Ok(quinn_proto::ServerConfig::with_crypto(Arc::new(crypto)))
  }
}

#[derive(Debug)]
struct Resolver(TlsConfig);

impl ResolvesServerCert for Resolver {
  fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
    Some(self.0.select(hello.server_name()).key.clone())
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
}
