# Fibre Crypt

Hybrid post-quantum cryptography on ring and libcrux.

fibre_crypt signs with Ed25519 and ML-DSA-65 together. ML-DSA-65 is the NIST post-quantum signature from FIPS 204, taken from libcrux, whose core arithmetic is formally verified. Ed25519 is ring's. A signature holds one of each over the same bytes and verifies only when both do, so a forger has to break both algorithms.

## Why Fibre Crypt

- **Post-quantum without giving up the classical check.** If ML-DSA turns out weaker than thought, Ed25519 still holds. If Ed25519 falls to a quantum computer, ML-DSA still holds.
- **No C toolchain.** ring and libcrux build with cargo alone, the same pairing fibre_tls uses for its hybrid key exchange.
- **Reproducible.** Signing uses ML-DSA's deterministic variant, so the same key and message give the same bytes. A signed release archive builds byte for byte.
- **Bound to its purpose.** Every signature is made under a context, such as `artifact`. Neither half verifies as a plain Ed25519 or ML-DSA signature over the message.
- **Secrets wiped.** A signing key is two 32-byte seeds. The seeds and the ML-DSA signing key are zeroed on drop. Key generation and signing run under a stack scrub, because libcrux leaves keys in dead stack frames. ring's Ed25519 key pair, which ring never zeroes, lives only on that scrubbed stack.
- **The scrub is shared.** `wipe::scrubbed` is the one fibre_tls's key exchange runs under, sized for the deepest operation of either crate.

## Getting Started

```toml
[dependencies]
fibre_crypt = "0.1"
```

```rust
use fibre_crypt::sign::{SigningKey, VerifyingKey};

let key = SigningKey::generate()?;
let signature = key.sign(b"artifact", b"billing 1.4.2 3a098783bbb3ebc5")?;
let public = VerifyingKey::from_text(&key.verifying_key().to_text())?;
public.verify(b"artifact", b"billing 1.4.2 3a098783bbb3ebc5", &signature)?;
```

## Limits

- A signature is 3,373 bytes and a verifying key 1,984 bytes, against 64 and 32 for Ed25519 alone.
- Signing only. Encryption is not in the crate yet.

## More

- [Usage guide](README.USAGE.md)
- [API reference](API_REFERENCE.md)

## License

MPL-2.0
