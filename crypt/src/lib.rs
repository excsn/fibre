//! Hybrid post-quantum cryptography on ring and libcrux.
//!
//! [`sign`] (feature `sign`, on by default): Ed25519 beside ML-DSA-65 (FIPS 204). A signature holds one of each over the same bytes and verifies only when both do.
//!
//! [`seal`] (feature `seal`, on by default): X25519 beside ML-KEM-768 (FIPS 203). A message sealed to a public key opens only with both halves of the matching secret key.
//!
//! [`wipe`]: the stack scrub every operation on a secret runs under, shared with fibre_tls.

#[cfg(feature = "seal")]
pub mod seal;
#[cfg(feature = "sign")]
pub mod sign;
pub mod wipe;
