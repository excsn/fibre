# API Reference: fibre_crypt

Hybrid post-quantum cryptography on ring and libcrux. Module `sign`, feature `sign` (on by default): Ed25519 beside ML-DSA-65. Module `seal`, feature `seal` (on by default): X25519 beside ML-KEM-768.

## Contents

* [1. Keys](#1-keys)
  * [SigningKey](#signingkey)
  * [VerifyingKey](#verifyingkey)
* [2. Signatures](#2-signatures)
  * [Signature](#signature)
  * [Constants](#constants)
* [3. Sealing](#3-sealing)
  * [OpeningKey](#openingkey)
  * [SealingKey](#sealingkey)
  * [Sealing Constants](#sealing-constants)
* [4. Stack Scrub](#4-stack-scrub)
  * [scrubbed](#scrubbed)
  * [probe](#probe)
* [5. Error Handling](#5-error-handling)

## 1. Keys

### SigningKey

An Ed25519 key and an ML-DSA-65 key, each from its own 32-byte seed.

* `pub struct SigningKey`. Neither `Clone` nor `Debug`. The seeds and the ML-DSA signing key are zeroed on drop. ring's Ed25519 key pair is built on the scrubbed stack for each signature, never kept.
* `SigningKey::generate() -> Result<SigningKey, Error>`: seeds from ring's system random source.
* `SigningKey::from_text(text: &str) -> Result<SigningKey, Error>`: `ed25519-mldsa65-secret:` then the base64 of the Ed25519 seed and the ML-DSA seed, 64 bytes. Surrounding whitespace is ignored.
* `to_text(&self) -> Zeroizing<String>`: the same form.
* `verifying_key(&self) -> &VerifyingKey`
* `sign(&self, context: &[u8], message: &[u8]) -> Result<Signature, Error>`: both halves sign `fibre_crypt ed25519-mldsa65\0`, the context's length as one byte, the context and the message. ML-DSA also takes `context` as its FIPS 204 context. Deterministic: ML-DSA's signing randomness is all zero, the deterministic variant FIPS 204 allows.

### VerifyingKey

* `pub struct VerifyingKey`. `Clone`, `PartialEq`, `Eq`, `Debug` (prints the text form).
* `VerifyingKey::LEN: usize = 1984`: the 32-byte Ed25519 public key, then the 1,952-byte ML-DSA-65 verification key.
* `from_bytes(bytes: &[u8]) -> Result<VerifyingKey, Error>` and `to_bytes(&self) -> Vec<u8>`.
* `from_text(text: &str) -> Result<VerifyingKey, Error>` and `to_text(&self) -> String`: `ed25519-mldsa65:` then the base64 of the bytes.
* `verify(&self, context: &[u8], message: &[u8], signature: &Signature) -> Result<(), Error>`: `Ok` only when both halves verify.
* `fingerprint(&self) -> String`: `sha256:` and the SHA-256 of `to_bytes()` in lowercase hex, 71 characters. A list of trusted keys holds this rather than the key.

## 2. Signatures

### Signature

* `pub struct Signature`. `Clone`, `PartialEq`, `Eq`, `Debug`.
* `Signature::LEN: usize = 3373`: the 64-byte Ed25519 signature, then the 3,309-byte ML-DSA-65 signature.
* `from_bytes(bytes: &[u8]) -> Result<Signature, Error>` and `as_bytes(&self) -> &[u8]`.
* `from_text(text: &str) -> Result<Signature, Error>` and `to_text(&self) -> String`: base64 of the bytes.

### Constants

* `ALGORITHM: &str = "ed25519-mldsa65"`
* `PUBLIC_PREFIX: &str = "ed25519-mldsa65:"`
* `SECRET_PREFIX: &str = "ed25519-mldsa65-secret:"`
* `FINGERPRINT_PREFIX: &str = "sha256:"`
* `MAX_CONTEXT: usize = 255`: ML-DSA's limit on a context.

## 3. Sealing

Module `seal`. A sealed value is a version byte (1), the 32-byte X25519 share, the 1,088-byte ML-KEM-768 ciphertext, then the message under ChaCha20-Poly1305 with its 16-byte tag. The key is HKDF-SHA256 over the ML-KEM-768 secret then the X25519 secret, salted with `fibre_crypt x25519-mlkem768\0` and bound to the context, both shares and the recipient's key. The version byte is the associated data.

### OpeningKey

The recipient's secret key: an X25519 scalar from a 32-byte seed and an ML-KEM-768 key from a 64-byte seed.

* `pub struct OpeningKey`. Neither `Clone` nor `Debug`. The seeds and the ML-KEM-768 decapsulation key are zeroed on drop.
* `OpeningKey::generate() -> Result<OpeningKey, Error>`: seeds from ring's system random source.
* `OpeningKey::from_bytes(bytes: &[u8]) -> Result<OpeningKey, Error>`: the 96 seed bytes, the X25519 seed then the ML-KEM-768 seed.
* `OpeningKey::from_text(text: &str) -> Result<OpeningKey, Error>`: `x25519-mlkem768-secret:` then the base64 of the seeds. Surrounding whitespace is ignored.
* `to_text(&self) -> Zeroizing<String>`: the same form.
* `sealing_key(&self) -> &SealingKey`
* `open(&self, context: &[u8], sealed: &[u8]) -> Result<Zeroizing<Vec<u8>>, Error>`: the message, when `sealed` was sealed to this key under `context`. Runs under `wipe::scrubbed`.

### SealingKey

* `pub struct SealingKey`. `Clone`, `PartialEq`, `Eq`, `Debug` (prints the fingerprint).
* `SealingKey::LEN: usize = 1216`: the 32-byte X25519 public key, then the 1,184-byte ML-KEM-768 encapsulation key.
* `from_bytes(bytes: &[u8]) -> Result<SealingKey, Error>` and `to_bytes(&self) -> Vec<u8>`. `from_bytes` refuses an ML-KEM-768 key that fails FIPS 203's encapsulation key check.
* `from_text(text: &str) -> Result<SealingKey, Error>` and `to_text(&self) -> String`: `x25519-mlkem768:` then the base64 of the bytes.
* `fingerprint(&self) -> String`: `sha256:` and the SHA-256 of `to_bytes()` in lowercase hex.
* `seal(&self, context: &[u8], message: &[u8]) -> Result<Vec<u8>, Error>`: a new X25519 share and ML-KEM-768 encapsulation each call, so the same message seals to different bytes. Runs under `wipe::scrubbed`.

### Sealing Constants

* `seal::ALGORITHM: &str = "x25519-mlkem768"`
* `seal::PUBLIC_PREFIX: &str = "x25519-mlkem768:"`
* `seal::SECRET_PREFIX: &str = "x25519-mlkem768-secret:"`
* `seal::FINGERPRINT_PREFIX: &str = "sha256:"`
* `seal::MAX_CONTEXT: usize = 255`
* `seal::OVERHEAD: usize = 1137`: the version byte, the share, the ciphertext and the tag.

## 4. Stack Scrub

Module `wipe`, always built.

### scrubbed

* `pub fn wipe::scrubbed<T>(op: impl FnOnce() -> T) -> T`: runs `op`, then overwrites `REGION` bytes of stack below the caller, where `op` ran.
* `pub const wipe::REGION: usize`: 192 KiB in an optimized build, 384 KiB with debug assertions. It covers ML-DSA-65 signing (333 KiB unoptimized, 121 KiB in release) and ML-KEM-768 decapsulation (302 KB unoptimized, 25 KB in release), measured on aarch64 with rustc 1.98.1.
* `SigningKey::generate`, `from_text` and `sign` run under it, as do `OpeningKey::generate`, `from_bytes`, `from_text` and `open` and `SealingKey::seal`. fibre_tls's key exchange does too.

### probe

Feature `probe`, for tests only: reading dead stack is undefined in Rust.

* `pub const wipe::probe::DEEPEST: usize`: 352 KiB with debug assertions, 160 KiB without.
* `pub fn wipe::probe::fill(word: u64)`: writes `word` over `DEEPEST` bytes of stack.
* `pub fn wipe::probe::left_behind(needle: &[u8]) -> usize`: copies of `needle` in the dead stack below the caller.

## 5. Error Handling

`pub enum sign::Error`, `#[non_exhaustive]`, `thiserror`, `PartialEq`.

* `Random`: the system random source failed.
* `Context(usize)`: a context over `MAX_CONTEXT` bytes, with its length.
* `Text(&'static str, String)`: a key or signature that is not well formed: what was being read and why.
* `Mismatch`: the signature does not verify. Which half failed is not said.
* `Signing(String)`: ML-DSA signing failed.

`pub enum seal::Error`, `#[non_exhaustive]`, `thiserror`, `PartialEq`.

* `Random`: the system random source failed.
* `Context(usize)`: a context over `MAX_CONTEXT` bytes, with its length.
* `Text(&'static str, String)`: a key that is not well formed: what was being read and why.
* `Length(usize)`: a sealed value shorter than `OVERHEAD`, with its length.
* `Version(u8)`: a sealed value of a version this crate does not read.
* `Mismatch`: the value does not open. The key or the context is wrong or a byte was changed. Which one is not said.
