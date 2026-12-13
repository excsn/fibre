//! Hybrid post-quantum cryptography on ring and libcrux.
//!
//! [`sign`] (feature `sign`, on by default): Ed25519 beside ML-DSA-65 (FIPS 204). A signature holds one of each over the same bytes and verifies only when both do.
//!
//! [`wipe`]: the stack scrub every operation on a secret runs under, shared with fibre_tls.

#[cfg(feature = "sign")]
pub mod sign;
pub mod wipe;
