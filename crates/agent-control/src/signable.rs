//! Documents the agent key may sign. Only this crate builds them.

use ed25519_dalek::{Signer, SigningKey};

/// What an agent signature covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum SignablePurpose {
    LogEntry,
    Receipt,
    HeadClaim,
}

impl SignablePurpose {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::LogEntry => "log_entry",
            Self::Receipt => "receipt",
            Self::HeadClaim => "head_claim",
        }
    }
}

/// Canonical bytes built by this crate, handed to the agent's signer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AgentSignable {
    purpose: SignablePurpose,
    bytes: Vec<u8>,
}

impl AgentSignable {
    pub(crate) fn log_entry(bytes: Vec<u8>) -> Self {
        Self {
            purpose: SignablePurpose::LogEntry,
            bytes,
        }
    }

    pub(crate) fn receipt(bytes: Vec<u8>) -> Self {
        Self {
            purpose: SignablePurpose::Receipt,
            bytes,
        }
    }

    pub(crate) fn head_claim(bytes: Vec<u8>) -> Self {
        Self {
            purpose: SignablePurpose::HeadClaim,
            bytes,
        }
    }

    pub fn purpose(&self) -> SignablePurpose {
        self.purpose
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}

/// Ed25519 over the full bytes (RFC 8032 PureEdDSA), never pre-hashed.
pub fn sign_agent(key: &SigningKey, signable: &AgentSignable) -> [u8; 64] {
    key.sign(&signable.bytes).to_bytes()
}

/// ECDSA P-384/SHA-384 over the full bytes, ASN.1 DER-encoded.
pub fn sign_agent_p384(key: &::p384::ecdsa::SigningKey, signable: &AgentSignable) -> Vec<u8> {
    use ::p384::ecdsa::signature::Signer as _;
    let signature: ::p384::ecdsa::Signature = key.sign(&signable.bytes);
    signature.to_der().as_bytes().to_vec()
}

/// Pure FIPS 204 ML-DSA-65 (`ctx = ""`) over the full bytes (hedged OS RNG).
pub fn sign_agent_ml_dsa_65(
    key: &fips204::ml_dsa_65::PrivateKey,
    signable: &AgentSignable,
) -> Result<Vec<u8>, &'static str> {
    use fips204::traits::Signer as _;
    key.try_sign(&signable.bytes, &[]).map(|s| s.to_vec())
}

/// Composite 2-of-2 (ECDSA P-384 DER + FIPS 204 ML-DSA-65) signature over the full bytes.
pub fn sign_agent_composite_p384_mldsa65(
    p384_key: &::p384::ecdsa::SigningKey,
    ml_dsa_65_key: &fips204::ml_dsa_65::PrivateKey,
    signable: &AgentSignable,
) -> Result<Vec<u8>, &'static str> {
    let p384_der = sign_agent_p384(p384_key, signable);
    let mldsa_sig = sign_agent_ml_dsa_65(ml_dsa_65_key, signable)?;
    crate::party::encode_composite_signature(&p384_der, &mldsa_sig)
        .map_err(|_| "composite signature encoding failed")
}

/// Dual-quorum signature for `rotate_agent_key`: current root 2-of-2 + new operational 2-of-2.
pub fn sign_agent_composite_rotation(
    current_root_p384: &::p384::ecdsa::SigningKey,
    current_root_ml_dsa_65: &fips204::ml_dsa_65::PrivateKey,
    new_op_p384: &::p384::ecdsa::SigningKey,
    new_op_ml_dsa_65: &fips204::ml_dsa_65::PrivateKey,
    signable: &AgentSignable,
) -> Result<Vec<u8>, &'static str> {
    let root_sig = sign_agent_composite_p384_mldsa65(current_root_p384, current_root_ml_dsa_65, signable)?;
    let new_op_sig = sign_agent_composite_p384_mldsa65(new_op_p384, new_op_ml_dsa_65, signable)?;
    crate::party::encode_composite_rotation_signature(&root_sig, &new_op_sig)
        .map_err(|_| "composite rotation signature encoding failed")
}

/// Deterministic FIPS 204 ML-DSA-65 (`ctx = ""`, `rnd = [0; 32]`) over the full bytes (for golden vectors).
#[cfg(test)]
pub(crate) fn sign_agent_ml_dsa_65_deterministic(
    key: &fips204::ml_dsa_65::PrivateKey,
    signable: &AgentSignable,
) -> Vec<u8> {
    use fips204::traits::Signer as _;
    key.try_sign_with_seed(&[0u8; 32], &signable.bytes, &[])
        .expect("deterministic ML-DSA-65 signing")
        .to_vec()
}

/// Deterministic composite 2-of-2 signature (for golden vectors).
#[cfg(test)]
pub(crate) fn sign_agent_composite_p384_mldsa65_deterministic(
    p384_key: &::p384::ecdsa::SigningKey,
    ml_dsa_65_key: &fips204::ml_dsa_65::PrivateKey,
    signable: &AgentSignable,
) -> Vec<u8> {
    let p384_der = sign_agent_p384(p384_key, signable);
    let mldsa_sig = sign_agent_ml_dsa_65_deterministic(ml_dsa_65_key, signable);
    crate::party::encode_composite_signature(&p384_der, &mldsa_sig)
        .expect("composite signature encoding")
}

/// Deterministic dual-quorum rotation signature (for golden vectors).
#[cfg(test)]
pub(crate) fn sign_agent_composite_rotation_deterministic(
    current_root_p384: &::p384::ecdsa::SigningKey,
    current_root_ml_dsa_65: &fips204::ml_dsa_65::PrivateKey,
    new_op_p384: &::p384::ecdsa::SigningKey,
    new_op_ml_dsa_65: &fips204::ml_dsa_65::PrivateKey,
    signable: &AgentSignable,
) -> Vec<u8> {
    let root_sig = sign_agent_composite_p384_mldsa65_deterministic(
        current_root_p384,
        current_root_ml_dsa_65,
        signable,
    );
    let new_op_sig =
        sign_agent_composite_p384_mldsa65_deterministic(new_op_p384, new_op_ml_dsa_65, signable);
    crate::party::encode_composite_rotation_signature(&root_sig, &new_op_sig)
        .expect("composite rotation signature encoding")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sig::ed25519::verify_ed25519_strict;
    use crate::testkit;

    #[test]
    fn signs_the_full_bytes() {
        let signable = AgentSignable::log_entry(b"scheme=silvana.agent.control.v1\n".to_vec());
        assert_eq!(signable.purpose(), SignablePurpose::LogEntry);
        assert_eq!(signable.purpose().as_str(), "log_entry");
        let key = testkit::agent_key();
        let signature = sign_agent(&key, &signable);
        let public = key.verifying_key().to_bytes();
        assert_eq!(
            verify_ed25519_strict(&public, signable.bytes(), &signature),
            Ok(())
        );
    }
}
