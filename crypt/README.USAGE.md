# Usage Guide: fibre_crypt

How to sign and verify with the hybrid Ed25519 and ML-DSA-65 signature and how to seal a secret with the hybrid X25519 and ML-KEM-768 key.

## Table of Contents

* [Core Concepts](#core-concepts)
* [Quick Start](#quick-start)
* [Keeping Keys](#keeping-keys)
* [Choosing a Context](#choosing-a-context)
* [Sealing a Secret](#sealing-a-secret)
* [Error Handling](#error-handling)

## Core Concepts

* **Hybrid signature**: an Ed25519 signature and an ML-DSA-65 signature over the same bytes. It verifies only when both do.
* **ML-DSA-65**: the NIST post-quantum signature from FIPS 204, at the security level of AES-192. fibre_crypt takes it from libcrux.
* **Signing key**: what signs. Its text form holds two 32-byte seeds and is secret.
* **Verifying key**: what checks a signature. Its text form, `ed25519-mldsa65:<base64>`, is what a receiving side lists as trusted.
* **Sealed value**: a message only the holder of an opening key can read. It is sealed with X25519 and ML-KEM-768 (FIPS 203) together and opens only with both.
* **Opening key**: the recipient's secret key, `x25519-mlkem768-secret:<base64>`.
* **Sealing key**: the opening key's public half, `x25519-mlkem768:<base64>`. Anyone sealing to the recipient holds it.
* **Context**: a label of up to 255 bytes the signer and the verifier give alike, such as `artifact`. A signature made under one context does not verify under another.

## Quick Start

```rust
use fibre_crypt::sign::{SigningKey, VerifyingKey, Signature};

fn main() -> Result<(), fibre_crypt::sign::Error> {
  let key = SigningKey::generate()?;
  let signature = key.sign(b"artifact", b"the bytes to vouch for")?;

  let trusted = VerifyingKey::from_text(&key.verifying_key().to_text())?;
  trusted.verify(b"artifact", b"the bytes to vouch for", &signature)?;
  Ok(())
}
```

## Keeping Keys

Write the signing key's text form somewhere only the signer reads, such as a CI secret. Publish the verifying key's.

```rust
use fibre_crypt::sign::SigningKey;

let key = SigningKey::generate()?;
std::fs::write("publisher.key", key.to_text().as_bytes())?;
println!("{}", key.verifying_key().to_text());

let again = SigningKey::from_text(&std::fs::read_to_string("publisher.key")?)?;
```

`to_text` answers a `Zeroizing<String>`, so the copy is wiped when it drops. Give the file mode `0600`.

A verifying key is 1,984 bytes. Where a receiver lists the keys it trusts and the signer sends its key along with the signature, list fingerprints instead and compare:

```rust
let trusted = ["sha256:6f1c…"];
let sender = VerifyingKey::from_text(&sent_key)?;
sender.verify(b"artifact", message, &signature)?;
assert!(trusted.contains(&sender.fingerprint().as_str()));
```

## Choosing a Context

Use one context per purpose, so a signature made for one thing cannot be presented as another.

```rust
let release = key.sign(b"release", manifest_bytes)?;
let token = key.sign(b"session-token", token_bytes)?;
```

Put everything the signature has to vouch for in the message: the name, the version and the content hash of an artifact, not the hash alone.

## Sealing a Secret

The recipient makes the key pair once and hands out the sealing key. Anyone holding it seals. Only the opening key opens.

```rust
use fibre_crypt::seal::{OpeningKey, SealingKey};

let key = OpeningKey::generate()?;
std::fs::write("group.key", key.to_text().as_bytes())?;
std::fs::write("group.pub", key.sealing_key().to_text())?;

let recipient = SealingKey::from_text(&std::fs::read_to_string("group.pub")?)?;
let sealed = recipient.seal(b"config-secret", b"the database password")?;

let opener = OpeningKey::from_text(&std::fs::read_to_string("group.key")?)?;
let password = opener.open(b"config-secret", &sealed)?;
```

`open` answers a `Zeroizing<Vec<u8>>`, wiped when it drops. A value sealed under one context does not open under another, so a secret sealed for one purpose cannot be handed to another. Sealing the same message twice gives two different values.

## Error Handling

```rust
use fibre_crypt::sign::Error;

match trusted.verify(b"artifact", message, &signature) {
  Ok(()) => {}
  Err(Error::Mismatch) => eprintln!("not signed by this key"),
  Err(other) => eprintln!("{other}"),
}
```

`Mismatch` never says which half failed. `Text` names what was being read when a key or a signature is malformed.

`seal::Error` reads the same way: `Mismatch` for a wrong key, a wrong context or a changed byte, `Version` and `Length` for a value that is not a sealed value this crate wrote.
