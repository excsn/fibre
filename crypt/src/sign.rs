//! Ed25519 beside ML-DSA-65. A forger has to break both.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use libcrux_ml_dsa::ml_dsa_65::{self, MLDSA65Signature, MLDSA65SigningKey, MLDSA65VerificationKey};
use ring::signature::{ED25519, Ed25519KeyPair, KeyPair, UnparsedPublicKey};
use zeroize::{Zeroize, Zeroizing};

/// The algorithm's name, which prefixes every text form.
pub const ALGORITHM: &str = "ed25519-mldsa65";
/// The prefix of a verifying key's text form: `ed25519-mldsa65:<base64>`.
pub const PUBLIC_PREFIX: &str = "ed25519-mldsa65:";
/// The prefix of a signing key's text form: `ed25519-mldsa65-secret:<base64>`.
pub const SECRET_PREFIX: &str = "ed25519-mldsa65-secret:";
/// The prefix of a fingerprint: `sha256:<64 hex digits>`.
pub const FINGERPRINT_PREFIX: &str = "sha256:";
/// The longest context: ML-DSA's limit.
pub const MAX_CONTEXT: usize = 255;

const ED25519_PUBLIC: usize = 32;
const ED25519_SIGNATURE: usize = 64;
const SEED: usize = 32;
/// Both halves sign these bytes, then the context's length, the context and the message, so neither half verifies as a plain Ed25519 or ML-DSA signature over the message alone.
const DOMAIN: &[u8] = b"fibre_crypt ed25519-mldsa65\0";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
  #[error("the system random source failed")]
  Random,
  #[error("a context is at most {MAX_CONTEXT} bytes, this one is {0}")]
  Context(usize),
  #[error("not a {0}: {1}")]
  Text(&'static str, String),
  #[error("the signature does not verify")]
  Mismatch,
  #[error("ML-DSA-65 signing failed: {0}")]
  Signing(String),
}

/// A signer's key: an Ed25519 key and an ML-DSA-65 key, each from a 32-byte seed. The seeds and the ML-DSA signing key are zeroed on drop. ring's Ed25519 key pair, which ring never zeroes, is built on the stack for each signature and wiped with it.
pub struct SigningKey {
  seeds: Zeroizing<[u8; 2 * SEED]>,
  ml: Box<MLDSA65SigningKey>,
  verifying: VerifyingKey,
}

impl Drop for SigningKey {
  fn drop(&mut self) {
    self.ml.as_ref_mut().zeroize();
  }
}

impl SigningKey {
  /// A new key from the system random source.
  pub fn generate() -> Result<Self, Error> {
    let mut seeds = Zeroizing::new([0u8; 2 * SEED]);
    ring::rand::SecureRandom::fill(&ring::rand::SystemRandom::new(), seeds.as_mut()).map_err(|_| Error::Random)?;
    Self::from_seeds(seeds)
  }

  fn from_seeds(seeds: Zeroizing<[u8; 2 * SEED]>) -> Result<Self, Error> {
    let (ml, verifying) = crate::wipe::scrubbed(|| -> Result<_, Error> {
      let ed = Ed25519KeyPair::from_seed_unchecked(&seeds[..SEED]).map_err(|e| Error::Text("Ed25519 seed", e.to_string()))?;
      let mut ml_seed = [0u8; SEED];
      ml_seed.copy_from_slice(&seeds[SEED..]);
      let pair = ml_dsa_65::generate_key_pair(ml_seed);
      ml_seed.zeroize();
      let mut ed_public = [0u8; ED25519_PUBLIC];
      ed_public.copy_from_slice(ed.public_key().as_ref());
      Ok((Box::new(pair.signing_key), VerifyingKey { ed: ed_public, ml: Box::new(pair.verification_key) }))
    })?;
    Ok(Self { seeds, ml, verifying })
  }

  /// The key from its text form, `ed25519-mldsa65-secret:<base64 of the two seeds>`.
  pub fn from_text(text: &str) -> Result<Self, Error> {
    let encoded = text.trim().strip_prefix(SECRET_PREFIX).ok_or_else(|| Error::Text("signing key", format!("it does not start `{SECRET_PREFIX}`")))?;
    let bytes = Zeroizing::new(STANDARD.decode(encoded).map_err(|e| Error::Text("signing key", e.to_string()))?);
    if bytes.len() != 2 * SEED {
      return Err(Error::Text("signing key", format!("{} bytes, not {}", bytes.len(), 2 * SEED)));
    }
    let mut seeds = Zeroizing::new([0u8; 2 * SEED]);
    seeds.copy_from_slice(&bytes);
    Self::from_seeds(seeds)
  }

  /// The text form to keep secret.
  pub fn to_text(&self) -> Zeroizing<String> {
    Zeroizing::new(format!("{SECRET_PREFIX}{}", STANDARD.encode(self.seeds.as_ref())))
  }

  pub fn verifying_key(&self) -> &VerifyingKey {
    &self.verifying
  }

  /// Signs `message` under `context`, which a verifier has to give the same. Deterministic: the same key, context and message give the same signature, ML-DSA's deterministic variant of FIPS 204.
  pub fn sign(&self, context: &[u8], message: &[u8]) -> Result<Signature, Error> {
    let bound = bound(context, message)?;
    crate::wipe::scrubbed(|| {
      let ed = Ed25519KeyPair::from_seed_unchecked(&self.seeds[..SEED]).map_err(|e| Error::Text("Ed25519 seed", e.to_string()))?;
      let ml = ml_dsa_65::sign(&self.ml, &bound, context, [0u8; SEED]).map_err(|e| Error::Signing(format!("{e:?}")))?;
      let mut bytes = Vec::with_capacity(Signature::LEN);
      bytes.extend_from_slice(ed.sign(&bound).as_ref());
      bytes.extend_from_slice(ml.as_slice());
      Ok(Signature(bytes))
    })
  }
}

/// A verifier's key: the Ed25519 public key, then the ML-DSA-65 verification key.
#[derive(Clone)]
pub struct VerifyingKey {
  ed: [u8; ED25519_PUBLIC],
  ml: Box<MLDSA65VerificationKey>,
}

impl PartialEq for VerifyingKey {
  fn eq(&self, other: &Self) -> bool {
    self.ed == other.ed && self.ml.as_slice() == other.ml.as_slice()
  }
}

impl Eq for VerifyingKey {}

impl std::fmt::Debug for VerifyingKey {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "VerifyingKey({})", self.to_text())
  }
}

impl VerifyingKey {
  /// Its length in bytes: 32, then 1,952.
  pub const LEN: usize = ED25519_PUBLIC + MLDSA65VerificationKey::len();

  pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
    if bytes.len() != Self::LEN {
      return Err(Error::Text("verifying key", format!("{} bytes, not {}", bytes.len(), Self::LEN)));
    }
    let mut ed = [0u8; ED25519_PUBLIC];
    ed.copy_from_slice(&bytes[..ED25519_PUBLIC]);
    let mut ml = [0u8; MLDSA65VerificationKey::len()];
    ml.copy_from_slice(&bytes[ED25519_PUBLIC..]);
    Ok(Self { ed, ml: Box::new(MLDSA65VerificationKey::new(ml)) })
  }

  pub fn to_bytes(&self) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(Self::LEN);
    bytes.extend_from_slice(&self.ed);
    bytes.extend_from_slice(self.ml.as_slice());
    bytes
  }

  /// `ed25519-mldsa65:<base64>`.
  pub fn from_text(text: &str) -> Result<Self, Error> {
    let encoded = text.trim().strip_prefix(PUBLIC_PREFIX).ok_or_else(|| Error::Text("verifying key", format!("it does not start `{PUBLIC_PREFIX}`")))?;
    Self::from_bytes(&STANDARD.decode(encoded).map_err(|e| Error::Text("verifying key", e.to_string()))?)
  }

  pub fn to_text(&self) -> String {
    format!("{PUBLIC_PREFIX}{}", STANDARD.encode(self.to_bytes()))
  }

  /// `sha256:` and the SHA-256 of the key's bytes in hex, 71 characters: what a list of trusted keys holds in place of the 1,984-byte key.
  pub fn fingerprint(&self) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, &self.to_bytes());
    let hex: String = digest.as_ref().iter().map(|byte| format!("{byte:02x}")).collect();
    format!("{FINGERPRINT_PREFIX}{hex}")
  }

  /// Whether `signature` is this key's over `message` under `context`. Both halves have to verify.
  pub fn verify(&self, context: &[u8], message: &[u8], signature: &Signature) -> Result<(), Error> {
    let bound = bound(context, message)?;
    let (ed, ml) = signature.0.split_at(ED25519_SIGNATURE);
    UnparsedPublicKey::new(&ED25519, &self.ed).verify(&bound, ed).map_err(|_| Error::Mismatch)?;
    let mut ml_bytes = [0u8; MLDSA65Signature::len()];
    ml_bytes.copy_from_slice(ml);
    ml_dsa_65::verify(&self.ml, &bound, context, &MLDSA65Signature::new(ml_bytes)).map_err(|_| Error::Mismatch)
  }
}

/// A hybrid signature: the 64-byte Ed25519 signature, then the 3,309-byte ML-DSA-65 signature.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct Signature(Vec<u8>);

impl Signature {
  pub const LEN: usize = ED25519_SIGNATURE + MLDSA65Signature::len();

  pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
    match bytes.len() == Self::LEN {
      true => Ok(Self(bytes.to_vec())),
      false => Err(Error::Text("signature", format!("{} bytes, not {}", bytes.len(), Self::LEN))),
    }
  }

  pub fn as_bytes(&self) -> &[u8] {
    &self.0
  }

  /// Base64 of the bytes.
  pub fn from_text(text: &str) -> Result<Self, Error> {
    Self::from_bytes(&STANDARD.decode(text.trim()).map_err(|e| Error::Text("signature", e.to_string()))?)
  }

  pub fn to_text(&self) -> String {
    STANDARD.encode(&self.0)
  }
}

fn bound(context: &[u8], message: &[u8]) -> Result<Vec<u8>, Error> {
  if context.len() > MAX_CONTEXT {
    return Err(Error::Context(context.len()));
  }
  let mut bytes = Vec::with_capacity(DOMAIN.len() + 1 + context.len() + message.len());
  bytes.extend_from_slice(DOMAIN);
  bytes.push(context.len() as u8);
  bytes.extend_from_slice(context);
  bytes.extend_from_slice(message);
  Ok(bytes)
}

#[cfg(test)]
mod tests {
  use super::*;
  use crate::wipe::probe::{fill, left_behind};

  /// The ML-DSA signing key's K, bytes 32 to 64, which FIPS 204 keeps secret, and the Ed25519 seed.
  fn secrets(key: &SigningKey) -> (Vec<u8>, Vec<u8>) {
    (key.ml.as_slice()[32..64].to_vec(), key.seeds[..SEED].to_vec())
  }

  #[test]
  fn signing_leaves_no_secret_in_dead_stack() {
    let key = SigningKey::generate().unwrap();
    let (k, seed) = secrets(&key);
    fill(0);
    key.sign(b"c", b"m").unwrap();
    assert_eq!((left_behind(&k), left_behind(&seed)), (0, 0));
  }

  #[test]
  fn making_a_key_leaves_no_secret_in_dead_stack() {
    fill(0);
    let key = SigningKey::from_text(&SigningKey::generate().unwrap().to_text()).unwrap();
    let (k, seed) = secrets(&key);
    assert_eq!((left_behind(&k), left_behind(&seed)), (0, 0));
  }
}
