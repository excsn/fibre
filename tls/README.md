# Fibre TLS

Hybrid post-quantum key exchange for rustls on the ring provider.

fibre_tls adds X25519MLKEM768 to rustls's ring provider. It is the hybrid key exchange from RFC 10024 that browsers and the major CDNs already agree. ring has no ML-KEM, so the post-quantum half comes from libcrux's ML-KEM-768, whose core arithmetic is formally verified. The classical half is ring's own X25519.

## Why Fibre TLS

- **Post-quantum on ring.** rustls ships X25519MLKEM768 only on aws-lc-rs. fibre_tls gives a ring build the same group without pulling in a C toolchain.
- **No extra round trip.** A client sends an X25519 share beside the hybrid share. A server without the hybrid agrees X25519 straight away instead of answering with a HelloRetryRequest.
- **X25519 first on every rustls version.** rustls 0.23.48 moved secp384r1 ahead of X25519 in ring's list. Both providers here put X25519 back in front, so a server without P-384 still needs no HelloRetryRequest.
- **Secrets wiped.** The ML-KEM decapsulation key is zeroed on drop. Key generation, encapsulation and decapsulation run under a stack scrub, because libcrux leaves keys and shared secrets in dead stack frames.
- **Client and server.** The same group works on both sides of a TLS 1.3 handshake.

## Getting Started

```toml
[dependencies]
fibre_tls = "0.1"
rustls = { version = "0.23.46", default-features = false, features = ["ring", "std"] }
```

```rust
let config = rustls::ClientConfig::builder_with_provider(fibre_tls::crypto_provider())
  .with_safe_default_protocol_versions()?
  .with_root_certificates(roots)
  .with_no_client_auth();
```

`classical_crypto_provider()` is the same provider without the hybrid, for when post-quantum is turned off.

## Limits

- TLS 1.3 only. Under TLS 1.2 the group is skipped and the provider's classical groups are used.
- The hybrid share makes a ClientHello about 1,450 bytes, against about 230 with X25519 alone.
- Only the ring provider. An aws-lc-rs build already has the group from rustls.

## More

- [Usage guide](README.USAGE.md)
- [API reference](API_REFERENCE.md)
- [fibre_http](https://crates.io/crates/fibre_http) uses fibre_tls for its rustls connections.

## License

MPL-2.0
