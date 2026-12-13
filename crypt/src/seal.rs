//! X25519 beside ML-KEM-768 (FIPS 203), sealing a message to a recipient's public key. Reading it takes both shared secrets, so an attacker has to break both.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use libcrux_ml_kem::mlkem768::{self, MlKem768Ciphertext, MlKem768PrivateKey, MlKem768PublicKey};
use ring::aead::{Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf::{HKDF_SHA256, Salt};
use ring::rand::{SecureRandom, SystemRandom};
use zeroize::{Zeroize, Zeroizing};

/// The algorithm's name, which prefixes every text form.
pub const ALGORITHM: &str = "x25519-mlkem768";
/// The prefix of a sealing key's text form: `x25519-mlkem768:<base64>`.
pub const PUBLIC_PREFIX: &str = "x25519-mlkem768:";
/// The prefix of an opening key's text form: `x25519-mlkem768-secret:<base64>`.
pub const SECRET_PREFIX: &str = "x25519-mlkem768-secret:";
/// The prefix of a fingerprint: `sha256:<64 hex digits>`.
pub const FINGERPRINT_PREFIX: &str = "sha256:";
/// The longest context.
pub const MAX_CONTEXT: usize = 255;
/// What sealing adds to a message: the version byte, the X25519 share, the ML-KEM-768 ciphertext and the tag.
pub const OVERHEAD: usize = 1 + X25519 + KEM_CIPHERTEXT + TAG;

const VERSION: u8 = 1;
const X25519: usize = 32;
const KEM_PUBLIC: usize = 1184;
const KEM_CIPHERTEXT: usize = 1088;
const KEM_SEED: usize = 64;
const TAG: usize = 16;
const SEEDS: usize = X25519 + KEM_SEED;
/// The HKDF salt, so the key a seal derives is never one another protocol derives from the same secrets.
const DOMAIN: &[u8] = b"fibre_crypt x25519-mlkem768\0";

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum Error {
  #[error("the system random source failed")]
  Random,
  #[error("a context is at most {MAX_CONTEXT} bytes, this one is {0}")]
  Context(usize),
  #[error("not a {0}: {1}")]
  Text(&'static str, String),
  #[error("a sealed value is at least {OVERHEAD} bytes, this one is {0}")]
  Length(usize),
  #[error("a sealed value of version {0}; this reads version {VERSION}")]
  Version(u8),
  #[error("the sealed value does not open with this key and context")]
  Mismatch,
}

/// A recipient's secret key: an X25519 scalar and an ML-KEM-768 key, from a 32-byte and a 64-byte seed. Zeroed on drop.
pub struct OpeningKey {
  seeds: Zeroizing<[u8; SEEDS]>,
  kem: Box<MlKem768PrivateKey>,
  sealing: SealingKey,
}

impl Drop for OpeningKey {
  fn drop(&mut self) {
    self.kem[0..].zeroize();
  }
}

impl OpeningKey {
  /// A new key from the system random source.
  pub fn generate() -> Result<Self, Error> {
    let mut seeds = Zeroizing::new([0u8; SEEDS]);
    SystemRandom::new().fill(seeds.as_mut()).map_err(|_| Error::Random)?;
    Ok(Self::from_seeds(seeds))
  }

  fn from_seeds(seeds: Zeroizing<[u8; SEEDS]>) -> Self {
    let (kem, sealing) = crate::wipe::scrubbed(|| {
      let mut scalar = scalar_of(&seeds);
      let mut x = [0u8; X25519];
      libcrux_curve25519::secret_to_public(&mut x, &scalar);
      scalar.zeroize();
      let mut kem_seed = [0u8; KEM_SEED];
      kem_seed.copy_from_slice(&seeds[X25519..]);
      let (private, public) = mlkem768::generate_key_pair(kem_seed).into_parts();
      kem_seed.zeroize();
      (Box::new(private), SealingKey { x, kem: Box::new(public) })
    });
    Self { seeds, kem, sealing }
  }

  /// The key from its 96 seed bytes, the X25519 seed then the ML-KEM-768 seed.
  pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
    if bytes.len() != SEEDS {
      return Err(Error::Text("opening key", format!("{} bytes, not {SEEDS}", bytes.len())));
    }
    let mut seeds = Zeroizing::new([0u8; SEEDS]);
    seeds.copy_from_slice(bytes);
    Ok(Self::from_seeds(seeds))
  }

  /// The key from its text form, `x25519-mlkem768-secret:<base64 of the seeds>`.
  pub fn from_text(text: &str) -> Result<Self, Error> {
    let encoded = text.trim().strip_prefix(SECRET_PREFIX).ok_or_else(|| Error::Text("opening key", format!("it does not start `{SECRET_PREFIX}`")))?;
    let bytes = Zeroizing::new(STANDARD.decode(encoded).map_err(|e| Error::Text("opening key", e.to_string()))?);
    Self::from_bytes(&bytes)
  }

  /// The text form to keep secret.
  pub fn to_text(&self) -> Zeroizing<String> {
    Zeroizing::new(format!("{SECRET_PREFIX}{}", STANDARD.encode(self.seeds.as_ref())))
  }

  pub fn sealing_key(&self) -> &SealingKey {
    &self.sealing
  }

  /// The message `sealed` holds, when it was sealed to this key under `context`.
  pub fn open(&self, context: &[u8], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, Error> {
    check_context(context)?;
    if sealed.len() < OVERHEAD {
      return Err(Error::Length(sealed.len()));
    }
    if sealed[0] != VERSION {
      return Err(Error::Version(sealed[0]));
    }
    let (share, rest) = sealed[1..].split_at(X25519);
    let (ciphertext, body) = rest.split_at(KEM_CIPHERTEXT);
    let mut share_bytes = [0u8; X25519];
    share_bytes.copy_from_slice(share);
    let ciphertext_value = MlKem768Ciphertext::try_from(ciphertext).map_err(|_| Error::Mismatch)?;
    let key = crate::wipe::scrubbed(|| -> Result<LessSafeKey, Error> {
      let mut scalar = scalar_of(&self.seeds);
      let mut classical = Zeroizing::new([0u8; X25519]);
      let agreed = libcrux_curve25519::ecdh(&mut classical, &share_bytes, &scalar);
      scalar.zeroize();
      agreed.map_err(|_| Error::Mismatch)?;
      let post_quantum = Zeroizing::new(mlkem768::decapsulate(&self.kem, &ciphertext_value));
      Ok(derive(post_quantum.as_slice(), classical.as_slice(), context, share, ciphertext, &self.sealing.to_bytes()))
    })?;
    let mut buffer = Zeroizing::new(body.to_vec());
    let opened = key.open_in_place(Nonce::assume_unique_for_key([0u8; 12]), Aad::from([VERSION]), &mut buffer).map_err(|_| Error::Mismatch)?.len();
    buffer.truncate(opened);
    Ok(buffer)
  }
}

/// A recipient's public key: the X25519 public key, then the ML-KEM-768 encapsulation key.
#[derive(Clone)]
pub struct SealingKey {
  x: [u8; X25519],
  kem: Box<MlKem768PublicKey>,
}

impl PartialEq for SealingKey {
  fn eq(&self, other: &Self) -> bool {
    self.x == other.x && self.kem.as_slice() == other.kem.as_slice()
  }
}

impl Eq for SealingKey {}

impl std::fmt::Debug for SealingKey {
  fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
    write!(f, "SealingKey({})", self.fingerprint())
  }
}

impl SealingKey {
  /// The length of the byte form.
  pub const LEN: usize = X25519 + KEM_PUBLIC;

  /// The key from its byte form. Refuses an ML-KEM-768 key that fails FIPS 203's encapsulation key check.
  pub fn from_bytes(bytes: &[u8]) -> Result<Self, Error> {
    if bytes.len() != Self::LEN {
      return Err(Error::Text("sealing key", format!("{} bytes, not {}", bytes.len(), Self::LEN)));
    }
    let mut x = [0u8; X25519];
    x.copy_from_slice(&bytes[..X25519]);
    let kem = MlKem768PublicKey::try_from(&bytes[X25519..]).map_err(|_| Error::Text("sealing key", "the ML-KEM-768 key has the wrong length".to_owned()))?;
    if !mlkem768::validate_public_key(&kem) {
      return Err(Error::Text("sealing key", "the ML-KEM-768 key fails its encapsulation key check".to_owned()));
    }
    Ok(Self { x, kem: Box::new(kem) })
  }

  pub fn to_bytes(&self) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(Self::LEN);
    bytes.extend_from_slice(&self.x);
    bytes.extend_from_slice(self.kem.as_slice());
    bytes
  }

  /// The key from its text form, `x25519-mlkem768:<base64>`.
  pub fn from_text(text: &str) -> Result<Self, Error> {
    let encoded = text.trim().strip_prefix(PUBLIC_PREFIX).ok_or_else(|| Error::Text("sealing key", format!("it does not start `{PUBLIC_PREFIX}`")))?;
    Self::from_bytes(&STANDARD.decode(encoded).map_err(|e| Error::Text("sealing key", e.to_string()))?)
  }

  pub fn to_text(&self) -> String {
    format!("{PUBLIC_PREFIX}{}", STANDARD.encode(self.to_bytes()))
  }

  /// `sha256:` and the SHA-256 of the byte form in hex: a short name for the key.
  pub fn fingerprint(&self) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, &self.to_bytes());
    let hex: String = digest.as_ref().iter().map(|b| format!("{b:02x}")).collect();
    format!("{FINGERPRINT_PREFIX}{hex}")
  }

  /// `message` sealed to this key under `context`, which the opener has to give the same. Each seal draws a new X25519 share and ML-KEM-768 encapsulation, so sealing the same message twice gives two different values.
  pub fn seal(&self, context: &[u8], message: &[u8]) -> Result<Vec<u8>, Error> {
    check_context(context)?;
    let random = SystemRandom::new();
    let mut ephemeral = Zeroizing::new([0u8; X25519]);
    random.fill(ephemeral.as_mut()).map_err(|_| Error::Random)?;
    let mut encapsulation = Zeroizing::new([0u8; 32]);
    random.fill(encapsulation.as_mut()).map_err(|_| Error::Random)?;
    let (share, ciphertext, key) = crate::wipe::scrubbed(|| -> Result<_, Error> {
      libcrux_curve25519::clamp(&mut ephemeral);
      let mut share = [0u8; X25519];
      libcrux_curve25519::secret_to_public(&mut share, &ephemeral);
      let mut classical = Zeroizing::new([0u8; X25519]);
      libcrux_curve25519::ecdh(&mut classical, &self.x, &ephemeral).map_err(|_| Error::Text("sealing key", "the X25519 key is of low order".to_owned()))?;
      let (ciphertext, post_quantum) = mlkem768::encapsulate(&self.kem, *encapsulation);
      let post_quantum = Zeroizing::new(post_quantum);
      let key = derive(post_quantum.as_slice(), classical.as_slice(), context, &share, ciphertext.as_slice(), &self.to_bytes());
      Ok((share, ciphertext, key))
    })?;
    let mut out = Vec::with_capacity(OVERHEAD + message.len());
    out.push(VERSION);
    out.extend_from_slice(&share);
    out.extend_from_slice(ciphertext.as_slice());
    let mut body = message.to_vec();
    key.seal_in_place_append_tag(Nonce::assume_unique_for_key([0u8; 12]), Aad::from([VERSION]), &mut body).map_err(|_| Error::Random)?;
    out.extend_from_slice(&body);
    body.zeroize();
    Ok(out)
  }
}

/// The X25519 scalar from the seeds, clamped.
fn scalar_of(seeds: &[u8; SEEDS]) -> [u8; X25519] {
  let mut scalar = [0u8; X25519];
  scalar.copy_from_slice(&seeds[..X25519]);
  libcrux_curve25519::clamp(&mut scalar);
  scalar
}

fn check_context(context: &[u8]) -> Result<(), Error> {
  match context.len() > MAX_CONTEXT {
    true => Err(Error::Context(context.len())),
    false => Ok(()),
  }
}

/// The AEAD key: HKDF-SHA256 over the ML-KEM-768 secret then the X25519 secret, the order X25519MLKEM768 joins them in TLS, salted with `DOMAIN` and bound to the context, both shares and the recipient's key. Each key seals one message, so the nonce is zero.
fn derive(post_quantum: &[u8], classical: &[u8], context: &[u8], share: &[u8], ciphertext: &[u8], recipient: &[u8]) -> LessSafeKey {
  let secret = Zeroizing::new([post_quantum, classical].concat());
  let prk = Salt::new(HKDF_SHA256, DOMAIN).extract(&secret);
  let length = [context.len() as u8];
  let info: [&[u8]; 5] = [&length, context, share, ciphertext, recipient];
  let okm = prk.expand(&info, &CHACHA20_POLY1305).expect("CHACHA20_POLY1305's key length is within HKDF-SHA256's limit");
  LessSafeKey::new(UnboundKey::from(okm))
}

#[cfg(test)]
mod tests {
  use super::*;
  use std::mem::MaybeUninit;

  #[test]
  fn an_opening_key_s_seeds_are_zeroed_on_drop() {
    let mut slot = MaybeUninit::new(OpeningKey::from_bytes(&[7u8; SEEDS]).unwrap());
    let seeds = unsafe { slot.assume_init_ref() }.seeds.as_ptr();
    unsafe { slot.assume_init_drop() };
    let seeds = unsafe { core::slice::from_raw_parts(seeds, SEEDS) };
    assert!(seeds.iter().all(|byte| *byte == 0));
  }
}
