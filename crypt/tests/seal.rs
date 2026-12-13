use fibre_crypt::seal::{Error, OpeningKey, SealingKey, OVERHEAD};

#[test]
fn a_sealed_message_opens_under_its_key_and_context() {
  let key = OpeningKey::generate().unwrap();
  let sealed = key.sealing_key().seal(b"secret", b"hello").unwrap();
  assert_eq!(sealed.len(), OVERHEAD + 5);
  assert_eq!(OVERHEAD, 1 + 32 + 1088 + 16);
  assert_eq!(key.open(b"secret", &sealed).unwrap().as_slice(), b"hello");
}

#[test]
fn sealing_twice_gives_two_different_values() {
  let key = OpeningKey::generate().unwrap();
  let one = key.sealing_key().seal(b"c", b"same").unwrap();
  let two = key.sealing_key().seal(b"c", b"same").unwrap();
  assert_ne!(one, two);
}

#[test]
fn another_key_or_context_does_not_open() {
  let key = OpeningKey::generate().unwrap();
  let other = OpeningKey::generate().unwrap();
  let sealed = key.sealing_key().seal(b"c", b"m").unwrap();
  assert_eq!(other.open(b"c", &sealed), Err(Error::Mismatch));
  assert_eq!(key.open(b"d", &sealed), Err(Error::Mismatch));
}

#[test]
fn a_byte_changed_in_either_share_or_the_body_does_not_open() {
  let key = OpeningKey::generate().unwrap();
  let sealed = key.sealing_key().seal(b"c", b"message").unwrap();
  for at in [1, 32, 33, 33 + 1087, OVERHEAD - 16, sealed.len() - 1] {
    let mut bytes = sealed.clone();
    bytes[at] ^= 1;
    assert_eq!(key.open(b"c", &bytes), Err(Error::Mismatch), "byte {at}");
  }
}

#[test]
fn a_value_of_another_version_or_too_short_is_refused_by_name() {
  let key = OpeningKey::generate().unwrap();
  let mut sealed = key.sealing_key().seal(b"c", b"m").unwrap();
  sealed[0] = 9;
  assert!(matches!(key.open(b"c", &sealed), Err(Error::Version(9))));
  assert!(matches!(key.open(b"c", &[1u8; 40]), Err(Error::Length(40))));
}

#[test]
fn keys_round_trip_through_their_text_forms() {
  let key = OpeningKey::generate().unwrap();
  let again = OpeningKey::from_text(&key.to_text()).unwrap();
  assert_eq!(again.sealing_key(), key.sealing_key());
  let public = SealingKey::from_text(&key.sealing_key().to_text()).unwrap();
  assert_eq!(&public, key.sealing_key());
  assert!(key.to_text().starts_with("x25519-mlkem768-secret:"));
  assert!(public.to_text().starts_with("x25519-mlkem768:"));
  let sealed = public.seal(b"c", b"through text").unwrap();
  assert_eq!(again.open(b"c", &sealed).unwrap().as_slice(), b"through text");
}

#[test]
fn a_key_is_read_from_its_seed_bytes() {
  let key = OpeningKey::generate().unwrap();
  let text = key.to_text();
  let seeds = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, text.strip_prefix("x25519-mlkem768-secret:").unwrap()).unwrap();
  assert_eq!(seeds.len(), 96);
  assert_eq!(OpeningKey::from_bytes(&seeds).unwrap().sealing_key(), key.sealing_key());
  assert!(matches!(OpeningKey::from_bytes(&seeds[..95]), Err(Error::Text(_, _))));
}

#[test]
fn a_fingerprint_names_the_public_key() {
  let key = OpeningKey::generate().unwrap();
  let fingerprint = key.sealing_key().fingerprint();
  assert!(fingerprint.starts_with("sha256:") && fingerprint.len() == 7 + 64, "{fingerprint}");
  assert_ne!(fingerprint, OpeningKey::generate().unwrap().sealing_key().fingerprint());
}

#[test]
fn a_public_key_of_the_wrong_length_or_prefix_is_refused() {
  assert!(matches!(SealingKey::from_text("x25519-mlkem768:AAAA"), Err(Error::Text(_, _))));
  assert!(matches!(SealingKey::from_text("ed25519-mldsa65:AAAA"), Err(Error::Text(_, _))));
}
