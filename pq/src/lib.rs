//! X25519MLKEM768, the hybrid post-quantum key exchange of
//! draft-ietf-tls-ecdhe-mlkem, as a rustls group on ring: ring's X25519 beside
//! libcrux's ML-KEM-768.
//!
//! [`crypto_provider`] is rustls' ring provider with the group offered first.
//! [`classical_crypto_provider`] is the same provider without it.

use std::sync::{Arc, LazyLock};

use rustls::crypto::CryptoProvider;

mod kx;
mod wipe;

pub use kx::X25519MLKEM768;

/// rustls' ring provider with [`X25519MLKEM768`] first in its key exchange groups.
///
/// A client on it sends an X25519 share beside the hybrid share, so a server without the hybrid agrees X25519 with no HelloRetryRequest.
pub fn crypto_provider() -> Arc<CryptoProvider> {
  static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups.insert(0, X25519MLKEM768);
    Arc::new(provider)
  });
  PROVIDER.clone()
}

/// rustls' ring provider as rustls ships it, without [`X25519MLKEM768`].
pub fn classical_crypto_provider() -> Arc<CryptoProvider> {
  static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| Arc::new(rustls::crypto::ring::default_provider()));
  PROVIDER.clone()
}

#[cfg(test)]
mod tests {
  use rustls::NamedGroup;

  use super::*;

  #[test]
  fn the_provider_offers_the_hybrid_before_the_ring_groups() {
    let names: Vec<NamedGroup> = crypto_provider().kx_groups.iter().map(|group| group.name()).collect();
    let ring: Vec<NamedGroup> = rustls::crypto::ring::default_provider().kx_groups.iter().map(|group| group.name()).collect();
    assert_eq!(names[0], NamedGroup::X25519MLKEM768);
    assert_eq!(names[1..], ring[..]);
  }

  #[test]
  fn the_classical_provider_has_only_the_ring_groups() {
    let names: Vec<NamedGroup> = classical_crypto_provider().kx_groups.iter().map(|group| group.name()).collect();
    let ring: Vec<NamedGroup> = rustls::crypto::ring::default_provider().kx_groups.iter().map(|group| group.name()).collect();
    assert_eq!(names, ring);
    assert!(!names.contains(&NamedGroup::X25519MLKEM768));
  }
}
