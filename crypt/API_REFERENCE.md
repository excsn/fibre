# API Reference: fibre_crypt

Hybrid post-quantum cryptography on ring and libcrux. Module `sign`, feature `sign` (on by default): Ed25519 beside ML-DSA-65.

## Contents

* [1. Keys](#1-keys)
  * [SigningKey](#signingkey)
  * [VerifyingKey](#verifyingkey)
* [2. Signatures](#2-signatures)
  * [Signature](#signature)
  * [Constants](#constants)
* [3. Stack Scrub](#3-stack-scrub)
  * [scrubbed](#scrubbed)
  * [probe](#probe)
* [4. Error Handling](#4-error-handling)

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

## 3. Stack Scrub

Module `wipe`, always built.

### scrubbed

* `pub fn wipe::scrubbed<T>(op: impl FnOnce() -> T) -> T`: runs `op`, then overwrites `REGION` bytes of stack below the caller, where `op` ran.
* `pub const wipe::REGION: usize`: 192 KiB in an optimized build, 384 KiB with debug assertions. It covers ML-DSA-65 signing (333 KiB unoptimized, 121 KiB in release) and ML-KEM-768 decapsulation (302 KB unoptimized, 25 KB in release), measured on aarch64 with rustc 1.98.1.
* `SigningKey::generate`, `from_text` and `sign` run under it. fibre_tls's key exchange does too.

### probe

Feature `probe`, for tests only: reading dead stack is undefined in Rust.

* `pub const wipe::probe::DEEPEST: usize`: 352 KiB with debug assertions, 160 KiB without.
* `pub fn wipe::probe::fill(word: u64)`: writes `word` over `DEEPEST` bytes of stack.
* `pub fn wipe::probe::left_behind(needle: &[u8]) -> usize`: copies of `needle` in the dead stack below the caller.

## 4. Error Handling

`pub enum sign::Error`, `#[non_exhaustive]`, `thiserror`, `PartialEq`.

* `Random`: the system random source failed.
* `Context(usize)`: a context over `MAX_CONTEXT` bytes, with its length.
* `Text(&'static str, String)`: a key or signature that is not well formed: what was being read and why.
* `Mismatch`: the signature does not verify. Which half failed is not said.
* `Signing(String)`: ML-DSA signing failed.
