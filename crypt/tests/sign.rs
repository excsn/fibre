use fibre_crypt::sign::{Error, Signature, SigningKey, VerifyingKey};
use ring::signature::{ED25519, UnparsedPublicKey};

#[test]
fn a_signature_verifies_under_its_key_context_and_message() {
  let key = SigningKey::generate().unwrap();
  let signature = key.sign(b"artifact", b"hello").unwrap();
  assert_eq!(signature.as_bytes().len(), Signature::LEN);
  assert_eq!(Signature::LEN, 64 + 3309);
  key.verifying_key().verify(b"artifact", b"hello", &signature).unwrap();
}

#[test]
fn another_message_context_or_key_does_not_verify() {
  let key = SigningKey::generate().unwrap();
  let other = SigningKey::generate().unwrap();
  let signature = key.sign(b"artifact", b"hello").unwrap();
  assert_eq!(key.verifying_key().verify(b"artifact", b"hellO", &signature), Err(Error::Mismatch));
  assert_eq!(key.verifying_key().verify(b"other", b"hello", &signature), Err(Error::Mismatch));
  assert_eq!(other.verifying_key().verify(b"artifact", b"hello", &signature), Err(Error::Mismatch));
}

#[test]
fn either_half_tampered_does_not_verify() {
  let key = SigningKey::generate().unwrap();
  let signature = key.sign(b"c", b"m").unwrap();
  for at in [0, 63, 64, Signature::LEN - 1] {
    let mut bytes = signature.as_bytes().to_vec();
    bytes[at] ^= 1;
    assert_eq!(key.verifying_key().verify(b"c", b"m", &Signature::from_bytes(&bytes).unwrap()), Err(Error::Mismatch), "byte {at}");
  }
}

#[test]
fn halves_from_two_signatures_do_not_combine() {
  let key = SigningKey::generate().unwrap();
  let first = key.sign(b"c", b"one").unwrap();
  let second = key.sign(b"c", b"two").unwrap();
  let mut mixed = first.as_bytes()[..64].to_vec();
  mixed.extend_from_slice(&second.as_bytes()[64..]);
  assert_eq!(key.verifying_key().verify(b"c", b"one", &Signature::from_bytes(&mixed).unwrap()), Err(Error::Mismatch));
}

#[test]
fn the_ed25519_half_is_not_a_plain_ed25519_signature_over_the_message() {
  let key = SigningKey::generate().unwrap();
  let signature = key.sign(b"", b"m").unwrap();
  let public = &key.verifying_key().to_bytes()[..32];
  assert!(UnparsedPublicKey::new(&ED25519, public).verify(b"m", &signature.as_bytes()[..64]).is_err());
}

#[test]
fn signing_is_deterministic() {
  let key = SigningKey::generate().unwrap();
  assert_eq!(key.sign(b"c", b"m").unwrap(), key.sign(b"c", b"m").unwrap());
}

#[test]
fn keys_and_signatures_round_trip_through_text() {
  let key = SigningKey::generate().unwrap();
  let again = SigningKey::from_text(&key.to_text()).unwrap();
  assert_eq!(again.verifying_key(), key.verifying_key());
  let public = VerifyingKey::from_text(&key.verifying_key().to_text()).unwrap();
  assert_eq!(&public, key.verifying_key());
  assert_eq!(VerifyingKey::LEN, 32 + 1952);
  let signature = key.sign(b"c", b"m").unwrap();
  public.verify(b"c", b"m", &Signature::from_text(&signature.to_text()).unwrap()).unwrap();
  assert!(key.to_text().starts_with("ed25519-mldsa65-secret:"));
  assert!(key.verifying_key().to_text().starts_with("ed25519-mldsa65:"));
}

#[test]
fn malformed_text_is_refused() {
  assert!(matches!(SigningKey::from_text("ed25519:abc"), Err(Error::Text(..))));
  assert!(matches!(SigningKey::from_text("ed25519-mldsa65-secret:AAAA"), Err(Error::Text(..))));
  assert!(matches!(VerifyingKey::from_text("ed25519-mldsa65:!!"), Err(Error::Text(..))));
  assert!(matches!(Signature::from_bytes(&[0; 10]), Err(Error::Text(..))));
}

#[test]
fn a_context_over_255_bytes_is_refused() {
  let key = SigningKey::generate().unwrap();
  assert_eq!(key.sign(&[0; 256], b"m"), Err(Error::Context(256)));
  key.sign(&[0; 255], b"m").unwrap();
}

#[test]
fn a_fingerprint_is_the_sha256_of_the_key_and_differs_per_key() {
  let key = SigningKey::generate().unwrap();
  let fingerprint = key.verifying_key().fingerprint();
  assert_eq!(fingerprint.len(), 7 + 64);
  assert!(fingerprint.starts_with("sha256:") && fingerprint[7..].chars().all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
  let digest = ring::digest::digest(&ring::digest::SHA256, &key.verifying_key().to_bytes());
  assert_eq!(&fingerprint[7..9], format!("{:02x}", digest.as_ref()[0]));
  assert_eq!(VerifyingKey::from_text(&key.verifying_key().to_text()).unwrap().fingerprint(), fingerprint);
  assert_ne!(SigningKey::generate().unwrap().verifying_key().fingerprint(), fingerprint);
}
