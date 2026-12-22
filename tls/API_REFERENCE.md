# API Reference: fibre_tls

X25519MLKEM768 for rustls on the ring provider, with ring's X25519 beside libcrux's ML-KEM-768.

## Contents

* [1. Providers](#1-providers)
  * [crypto_provider](#crypto_provider)
  * [classical_crypto_provider](#classical_crypto_provider)
* [2. Key Exchange Group](#2-key-exchange-group)
  * [X25519MLKEM768](#x25519mlkem768)
* [3. Error Handling](#3-error-handling)

## 1. Providers

### crypto_provider

rustls's ring provider with X25519MLKEM768 offered first.

* `pub fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider>`: groups in order X25519MLKEM768, secp384r1, X25519, then ring's other groups in ring's order. Built once per process; each call clones the `Arc`.

### classical_crypto_provider

rustls's ring provider with secp384r1 offered first and no hybrid group.

* `pub fn classical_crypto_provider() -> Arc<rustls::crypto::CryptoProvider>`: groups in order secp384r1, X25519, then ring's other groups in ring's order. Built once per process; each call clones the `Arc`.

## 2. Key Exchange Group

### X25519MLKEM768

The hybrid group of RFC 10024, `NamedGroup::X25519MLKEM768` (0x11EC).

* `pub static X25519MLKEM768: &dyn rustls::crypto::SupportedKxGroup`
* TLS 1.3 only: `usable_for_version` is `false` for every other version.
* Client share: the 1,184-byte ML-KEM-768 encapsulation key, then the 32-byte X25519 share.
* Server share: the 1,088-byte ML-KEM-768 ciphertext, then the 32-byte X25519 share.
* Shared secret: the 32-byte ML-KEM secret, then the 32-byte X25519 secret.
* `hybrid_component()` returns the X25519 group and share. rustls sends that share separately only when its `kx_selector` picks X25519 too. By default it picks the first classical group, which is secp384r1 in both providers here.
* The client's decapsulation key is zeroed on drop. Key generation, encapsulation and decapsulation overwrite the stack they used before returning, through fibre_crypt's `wipe::scrubbed`: 192 KiB in an optimized build, 384 KiB with debug assertions.

## 3. Error Handling

Errors are `rustls::Error`.

* `Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare)`: a peer share of the wrong length, an encapsulation key that fails ML-KEM-768 validation or an invalid X25519 share.
* `Error::FailedToGetRandomBytes`: ring's random source failed.
