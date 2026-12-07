//! X25519MLKEM768, the hybrid post-quantum key exchange of
//! draft-ietf-tls-ecdhe-mlkem, as a rustls group on ring: ring's X25519 beside
//! libcrux's ML-KEM-768.
//!
//! [`crypto_provider`] is rustls' ring provider with the group offered first and X25519 second.
//! [`classical_crypto_provider`] is ring's provider as rustls ships it.

use std::sync::{Arc, LazyLock};

use rustls::NamedGroup;
use rustls::crypto::CryptoProvider;

mod kx;
mod wipe;

pub use kx::X25519MLKEM768;

/// rustls' ring provider with [`X25519MLKEM768`] first in its key exchange groups and X25519 second, then ring's other groups in ring's order.
///
/// A client on it sends an X25519 share beside the hybrid share, so a server without the hybrid that has X25519 agrees it with no HelloRetryRequest.
/// X25519 is placed second because a server picks the first group in the client's list that it supports. rustls 0.23.48 lists secp384r1 before X25519.
pub fn crypto_provider() -> Arc<CryptoProvider> {
  static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    let mut provider = rustls::crypto::ring::default_provider();
    provider.kx_groups.retain(|group| group.name() != NamedGroup::X25519);
    provider.kx_groups.splice(0..0, [X25519MLKEM768, rustls::crypto::ring::kx_group::X25519]);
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
  use super::*;

  #[test]
  fn the_provider_offers_the_hybrid_before_the_ring_groups() {
    let names: Vec<NamedGroup> = crypto_provider().kx_groups.iter().map(|group| group.name()).collect();
    let ring: Vec<NamedGroup> = rustls::crypto::ring::default_provider().kx_groups.iter().map(|group| group.name()).collect();
    assert_eq!(names[0], NamedGroup::X25519MLKEM768);
    assert_eq!(names[1..], ring[..]);
  }

  #[test]
  fn the_provider_offers_x25519_right_after_the_hybrid_then_the_other_ring_groups() {
    let names: Vec<NamedGroup> = crypto_provider().kx_groups.iter().map(|group| group.name()).collect();
    let others: Vec<NamedGroup> = rustls::crypto::ring::default_provider()
      .kx_groups
      .iter()
      .map(|group| group.name())
      .filter(|name| *name != NamedGroup::X25519)
      .collect();
    assert_eq!(names[..2], [NamedGroup::X25519MLKEM768, NamedGroup::X25519]);
    assert_eq!(names[2..], others[..]);
  }

  #[test]
  fn the_classical_provider_has_only_the_ring_groups() {
    let names: Vec<NamedGroup> = classical_crypto_provider().kx_groups.iter().map(|group| group.name()).collect();
    let ring: Vec<NamedGroup> = rustls::crypto::ring::default_provider().kx_groups.iter().map(|group| group.name()).collect();
    assert_eq!(names, ring);
    assert!(!names.contains(&NamedGroup::X25519MLKEM768));
  }
}
