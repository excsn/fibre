//! X25519MLKEM768, the hybrid post-quantum key exchange of
//! draft-ietf-tls-ecdhe-mlkem, as a rustls group on ring: ring's X25519 beside
//! libcrux's ML-KEM-768.
//!
//! [`crypto_provider`] is rustls' ring provider with the group offered first and X25519 second.
//! [`classical_crypto_provider`] is rustls' ring provider with X25519 offered first.

use std::sync::{Arc, LazyLock};

use rustls::NamedGroup;
use rustls::crypto::CryptoProvider;

mod kx;
mod wipe;

pub use kx::X25519MLKEM768;

/// [`classical_crypto_provider`] with [`X25519MLKEM768`] in front: the hybrid, then X25519, then ring's other groups in ring's order.
///
/// A client on it sends an X25519 share beside the hybrid share, so a server without the hybrid that has X25519 agrees it with no HelloRetryRequest.
pub fn crypto_provider() -> Arc<CryptoProvider> {
  static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| {
    let mut provider = classical(rustls::crypto::ring::default_provider());
    provider.kx_groups.insert(0, X25519MLKEM768);
    Arc::new(provider)
  });
  PROVIDER.clone()
}

/// rustls' ring provider without [`X25519MLKEM768`]: X25519 first, then ring's other groups in ring's order.
///
/// A client on it sends a share for its first group only.
/// rustls 0.23.48 lists secp384r1 before X25519, so as shipped a server without P-384 would answer with a HelloRetryRequest.
pub fn classical_crypto_provider() -> Arc<CryptoProvider> {
  static PROVIDER: LazyLock<Arc<CryptoProvider>> = LazyLock::new(|| Arc::new(classical(rustls::crypto::ring::default_provider())));
  PROVIDER.clone()
}

fn classical(mut provider: CryptoProvider) -> CryptoProvider {
  provider.kx_groups.retain(|group| group.name() != NamedGroup::X25519);
  provider.kx_groups.insert(0, rustls::crypto::ring::kx_group::X25519);
  provider
}

#[cfg(test)]
mod tests {
  use rustls::HandshakeKind::{Full, FullWithHelloRetryRequest};
  use rustls::NamedGroup::{X25519, secp256r1, secp384r1};
  use rustls::{ClientConfig, ClientConnection, Connection, HandshakeKind, RootCertStore, ServerConfig, ServerConnection};

  use super::*;

  /// ring's provider with its groups in the order rustls 0.23.48 ships them.
  fn ring_as_in_rustls_0_23_48() -> CryptoProvider {
    use rustls::crypto::ring::kx_group::{SECP256R1, SECP384R1, X25519};
    CryptoProvider { kx_groups: vec![SECP384R1, X25519, SECP256R1], ..rustls::crypto::ring::default_provider() }
  }

  fn names(provider: &CryptoProvider) -> Vec<NamedGroup> {
    provider.kx_groups.iter().map(|group| group.name()).collect()
  }

  /// An in-memory TLS 1.3 handshake against a ring server with `server_groups`: the group agreed and whether the server sent a HelloRetryRequest.
  fn handshake(client: CryptoProvider, server_groups: &[NamedGroup]) -> (Option<NamedGroup>, Option<HandshakeKind>) {
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let mut roots = RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let client = ClientConfig::builder_with_provider(Arc::new(client))
      .with_protocol_versions(&[&rustls::version::TLS13])
      .unwrap()
      .with_root_certificates(roots)
      .with_no_client_auth();

    let mut server = rustls::crypto::ring::default_provider();
    server.kx_groups = server_groups.iter().map(|name| *rustls::crypto::ring::ALL_KX_GROUPS.iter().find(|group| group.name() == *name).unwrap()).collect();
    let key = rustls::pki_types::PrivateKeyDer::try_from(cert.signing_key.serialize_der()).unwrap();
    let server = ServerConfig::builder_with_provider(Arc::new(server))
      .with_protocol_versions(&[&rustls::version::TLS13])
      .unwrap()
      .with_no_client_auth()
      .with_single_cert(vec![cert.cert.der().clone()], key)
      .unwrap();

    let mut client = Connection::from(ClientConnection::new(Arc::new(client), "localhost".try_into().unwrap()).unwrap());
    let mut server = Connection::from(ServerConnection::new(Arc::new(server)).unwrap());
    while client.is_handshaking() || server.is_handshaking() {
      transfer(&mut client, &mut server);
      transfer(&mut server, &mut client);
    }
    (server.negotiated_key_exchange_group().map(|group| group.name()), client.handshake_kind())
  }

  fn transfer(from: &mut Connection, to: &mut Connection) {
    let mut bytes = Vec::new();
    while from.wants_write() {
      from.write_tls(&mut bytes).unwrap();
    }
    let mut unread = &bytes[..];
    while !unread.is_empty() {
      to.read_tls(&mut unread).unwrap();
      to.process_new_packets().unwrap();
    }
  }

  #[test]
  fn the_classical_provider_agrees_x25519_without_a_hello_retry_when_ring_lists_p384_first() {
    for server in [&[X25519][..], &[X25519, secp256r1]] {
      assert_eq!(handshake(ring_as_in_rustls_0_23_48(), server), (Some(X25519), Some(FullWithHelloRetryRequest)));
      assert_eq!(handshake(classical(ring_as_in_rustls_0_23_48()), server), (Some(X25519), Some(Full)));
    }
  }

  #[test]
  fn the_classical_provider_agrees_x25519_with_a_p384_server_when_ring_lists_p384_first() {
    let server = [X25519, secp256r1, secp384r1];
    assert_eq!(handshake(ring_as_in_rustls_0_23_48(), &server), (Some(secp384r1), Some(Full)));
    assert_eq!(handshake(classical(ring_as_in_rustls_0_23_48()), &server), (Some(X25519), Some(Full)));
  }

  #[test]
  fn the_provider_offers_the_hybrid_before_the_classical_groups() {
    let names = names(&crypto_provider());
    assert_eq!(names[0], NamedGroup::X25519MLKEM768);
    assert_eq!(names[1..], self::names(&classical_crypto_provider())[..]);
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
  fn the_classical_provider_offers_x25519_first_then_the_other_ring_groups() {
    let others: Vec<NamedGroup> = names(&rustls::crypto::ring::default_provider()).into_iter().filter(|name| *name != X25519).collect();
    assert_eq!(names(&classical_crypto_provider()), [&[X25519][..], &others].concat());
    assert_eq!(names(&classical(ring_as_in_rustls_0_23_48())), [X25519, secp384r1, secp256r1]);
  }
}
