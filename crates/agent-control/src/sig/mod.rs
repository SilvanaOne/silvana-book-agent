//! Signature schemes: strict Ed25519, P-256 ECDSA, P-384 ECDSA, ML-DSA-65 and WebAuthn ES256 assertions.

pub mod ed25519;
pub mod mldsa65;
pub mod p256;
pub mod p384;
pub mod webauthn;
