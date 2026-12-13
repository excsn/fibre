use std::sync::LazyLock;

use libcrux_ml_kem::mlkem768::{self, MlKem768Ciphertext, MlKem768PrivateKey, MlKem768PublicKey};
use rustls::crypto::ring::kx_group::X25519;
use rustls::crypto::{ActiveKeyExchange, CompletedKeyExchange, SecureRandom, SharedSecret, SupportedKxGroup};
use rustls::ffdhe_groups::FfdheGroup;
use rustls::{Error, NamedGroup, PeerMisbehaved, ProtocolVersion};
use zeroize::Zeroize;

use fibre_crypt::wipe::scrubbed;

/// X25519MLKEM768 for rustls: ring's X25519 beside libcrux's ML-KEM-768, TLS 1.3 only.
///
/// As a client it also offers its X25519 share on its own, so a server without the hybrid needs no HelloRetryRequest.
pub static X25519MLKEM768: &dyn SupportedKxGroup = &X25519MlKem768;

const X25519_LEN: usize = 32;
const ENCAPSULATION_KEY_LEN: usize = 1184;
const CIPHERTEXT_LEN: usize = 1088;
const INVALID_KEY_SHARE: Error = Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);

static RANDOM: LazyLock<&'static dyn SecureRandom> = LazyLock::new(|| rustls::crypto::ring::default_provider().secure_random);

fn random<const N: usize>() -> Result<[u8; N], Error> {
  let mut bytes = [0u8; N];
  RANDOM.fill(&mut bytes).map_err(|_| Error::FailedToGetRandomBytes)?;
  Ok(bytes)
}

#[derive(Debug)]
struct X25519MlKem768;

impl X25519MlKem768 {
  fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
    if client_share.len() != ENCAPSULATION_KEY_LEN + X25519_LEN {
      return Err(INVALID_KEY_SHARE);
    }
    let (encapsulation_key, classical_share) = client_share.split_at(ENCAPSULATION_KEY_LEN);
    let encapsulation_key = MlKem768PublicKey::try_from(encapsulation_key).map_err(|_| INVALID_KEY_SHARE)?;
    if !mlkem768::validate_public_key(&encapsulation_key) {
      return Err(INVALID_KEY_SHARE);
    }

    let classical = X25519.start_and_complete(classical_share)?;
    let (ciphertext, post_quantum) = mlkem768::encapsulate(&encapsulation_key, random()?);
    Ok(CompletedKeyExchange {
      group: NamedGroup::X25519MLKEM768,
      pub_key: [ciphertext.as_ref(), &classical.pub_key[..]].concat(),
      secret: SharedSecret::from([&post_quantum[..], classical.secret.secret_bytes()].concat()),
    })
  }
}

impl SupportedKxGroup for X25519MlKem768 {
  fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
    Ok(Active::start()?)
  }

  fn start_and_complete(&self, client_share: &[u8]) -> Result<CompletedKeyExchange, Error> {
    scrubbed(|| X25519MlKem768::start_and_complete(self, client_share))
  }

  fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
    None
  }

  fn name(&self) -> NamedGroup {
    NamedGroup::X25519MLKEM768
  }

  fn usable_for_version(&self, version: ProtocolVersion) -> bool {
    version == ProtocolVersion::TLSv1_3
  }
}

/// The client's ML-KEM-768 decapsulation key, zeroed on drop.
struct DecapsulationKey(MlKem768PrivateKey);

impl Drop for DecapsulationKey {
  fn drop(&mut self) {
    self.0[0..].zeroize();
  }
}

struct Active {
  classical: Box<dyn ActiveKeyExchange>,
  decapsulation_key: DecapsulationKey,
  share: Vec<u8>,
}

impl Active {
  fn start() -> Result<Box<Self>, Error> {
    scrubbed(|| {
      let classical = X25519.start()?;
      let (decapsulation_key, encapsulation_key) = mlkem768::generate_key_pair(random()?).into_parts();
      let share = [encapsulation_key.as_ref(), classical.pub_key()].concat();
      Ok(Box::new(Self {
        classical,
        decapsulation_key: DecapsulationKey(decapsulation_key),
        share,
      }))
    })
  }

  fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, Error> {
    if server_share.len() != CIPHERTEXT_LEN + X25519_LEN {
      return Err(INVALID_KEY_SHARE);
    }
    let (ciphertext, classical_share) = server_share.split_at(CIPHERTEXT_LEN);
    let ciphertext = MlKem768Ciphertext::try_from(ciphertext).map_err(|_| INVALID_KEY_SHARE)?;

    let classical = self.classical.complete(classical_share)?;
    let post_quantum = mlkem768::decapsulate(&self.decapsulation_key.0, &ciphertext);
    Ok(SharedSecret::from([&post_quantum[..], classical.secret_bytes()].concat()))
  }
}

impl ActiveKeyExchange for Active {
  fn complete(self: Box<Self>, server_share: &[u8]) -> Result<SharedSecret, Error> {
    scrubbed(|| Active::complete(self, server_share))
  }

  fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
    Some((self.classical.group(), self.classical.pub_key()))
  }

  fn complete_hybrid_component(self: Box<Self>, peer_pub_key: &[u8]) -> Result<SharedSecret, Error> {
    self.classical.complete(peer_pub_key)
  }

  fn pub_key(&self) -> &[u8] {
    &self.share
  }

  fn ffdhe_group(&self) -> Option<FfdheGroup<'static>> {
    None
  }

  fn group(&self) -> NamedGroup {
    NamedGroup::X25519MLKEM768
  }
}

#[cfg(test)]
mod tests {
  use core::mem::MaybeUninit;

  use rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768 as REFERENCE;

  use super::*;
  use fibre_crypt::wipe::probe::left_behind;

  #[test]
  fn the_server_side_and_a_reference_client_hold_the_same_secret() {
    let client = REFERENCE.start().unwrap();
    let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
    assert_eq!(server.group, NamedGroup::X25519MLKEM768);
    assert_eq!(server.pub_key.len(), CIPHERTEXT_LEN + X25519_LEN);

    let secret = client.complete(&server.pub_key).unwrap();
    assert_eq!(secret.secret_bytes().len(), 64);
    assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
  }

  #[test]
  fn the_client_side_and_a_reference_server_hold_the_same_secret() {
    let client = X25519MLKEM768.start().unwrap();
    assert_eq!(client.group(), NamedGroup::X25519MLKEM768);
    assert_eq!(client.pub_key().len(), ENCAPSULATION_KEY_LEN + X25519_LEN);

    let server = REFERENCE.start_and_complete(client.pub_key()).unwrap();
    let secret = client.complete(&server.pub_key).unwrap();
    assert_eq!(secret.secret_bytes().len(), 64);
    assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
  }

  #[test]
  fn the_client_side_completes_with_its_x25519_share_alone() {
    let client = X25519MLKEM768.start().unwrap();
    let (group, share) = client.hybrid_component().unwrap();
    assert_eq!(group, NamedGroup::X25519);
    assert_eq!(share, &client.pub_key()[ENCAPSULATION_KEY_LEN..]);

    let server = X25519.start_and_complete(share).unwrap();
    let secret = client.complete_hybrid_component(&server.pub_key).unwrap();
    assert_eq!(secret.secret_bytes(), server.secret.secret_bytes());
  }

  #[test]
  fn a_client_share_of_the_wrong_length_is_refused() {
    let share = REFERENCE.start().unwrap().pub_key().to_vec();
    assert!(X25519MLKEM768.start_and_complete(&share[..share.len() - 1]).is_err());
    assert!(X25519MLKEM768.start_and_complete(&[&share[..], &[0u8][..]].concat()).is_err());
    assert!(X25519MLKEM768.start_and_complete(&[]).is_err());
  }

  #[test]
  fn an_encapsulation_key_with_a_coefficient_above_the_modulus_is_refused() {
    let mut share = REFERENCE.start().unwrap().pub_key().to_vec();
    // The first 12-bit coefficient becomes 0xfff; the modulus is 3329.
    share[0] = 0xff;
    share[1] |= 0x0f;
    assert!(X25519MLKEM768.start_and_complete(&share).is_err());
  }

  #[test]
  fn a_server_share_of_the_wrong_length_is_refused() {
    let server = |client: &dyn ActiveKeyExchange| REFERENCE.start_and_complete(client.pub_key()).unwrap().pub_key;

    let client = X25519MLKEM768.start().unwrap();
    let share = server(client.as_ref());
    assert!(client.complete(&share[..share.len() - 1]).is_err());

    let client = X25519MLKEM768.start().unwrap();
    let share = server(client.as_ref());
    assert!(client.complete(&[&share[..], &[0u8][..]].concat()).is_err());
  }

  #[test]
  fn the_group_is_offered_for_tls_1_3_only() {
    assert!(X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_3));
    assert!(!X25519MLKEM768.usable_for_version(ProtocolVersion::TLSv1_2));
  }

  #[test]
  fn the_decapsulation_key_is_zeroed_on_drop() {
    let pair = mlkem768::generate_key_pair([3u8; 64]);
    assert!(pair.private_key().as_ref().iter().any(|byte| *byte != 0));

    let mut slot = MaybeUninit::new(DecapsulationKey(pair.private_key().clone()));
    unsafe { slot.assume_init_drop() };
    let bytes = unsafe { core::slice::from_raw_parts(slot.as_ptr().cast::<u8>(), size_of::<DecapsulationKey>()) };
    assert!(bytes.iter().all(|byte| *byte == 0));
  }

  #[test]
  fn starting_leaves_no_copy_of_the_decapsulation_key_on_the_stack() {
    let active = Active::start().unwrap();
    let key = active.decapsulation_key.0.as_ref()[..32].to_vec();
    assert_eq!(left_behind(&key), 0);
  }

  #[test]
  fn completing_leaves_no_copy_of_the_key_or_the_ml_kem_secret_on_the_stack() {
    let client = Active::start().unwrap();
    let key = client.decapsulation_key.0.as_ref()[..32].to_vec();
    let server = REFERENCE.start_and_complete(client.pub_key()).unwrap();
    let secret = ActiveKeyExchange::complete(client, &server.pub_key).unwrap();
    let post_quantum = secret.secret_bytes()[..32].to_vec();
    assert_eq!((left_behind(&key), left_behind(&post_quantum)), (0, 0));
  }

  #[test]
  fn the_server_side_leaves_no_copy_of_either_secret_on_the_stack() {
    let client = REFERENCE.start().unwrap();
    let server = X25519MLKEM768.start_and_complete(client.pub_key()).unwrap();
    let (post_quantum, classical) = server.secret.secret_bytes().split_at(32);
    assert_eq!((left_behind(post_quantum), left_behind(classical)), (0, 0));
  }
}
