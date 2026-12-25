//! Remote hardware or KMS signer seam for NIST P-384 party keys.
//! `AgentSigner` enforces `ControlGuard`, a wall-clock timeout, and local signature verification.

use std::time::Duration;

use anyhow::{Result, anyhow};

/// Default wall-clock timeout for one remote P-384 signing call.
pub const DEFAULT_REMOTE_SIGN_TIMEOUT: Duration = Duration::from_secs(10);
/// Minimum and maximum clamped remote signing timeout bounds.
const MIN_REMOTE_SIGN_TIMEOUT: Duration = Duration::from_millis(50);
const MAX_REMOTE_SIGN_TIMEOUT: Duration = Duration::from_secs(30);

/// Clamps a remote signer timeout into `[50 ms, 30 s]`.
pub fn clamp_remote_sign_timeout(raw: Duration) -> Duration {
    raw.clamp(MIN_REMOTE_SIGN_TIMEOUT, MAX_REMOTE_SIGN_TIMEOUT)
}

/// Async remote signer for a NIST P-384 party key (KMS / HSM seam).
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait RemoteP384Signer: Send + Sync {
    /// Canonical 120-byte ASN.1 DER SubjectPublicKeyInfo for the remote P-384 key.
    fn spki_der(&self) -> [u8; message_signing::P384_SPKI_LEN];

    /// Wall-clock timeout enforced around each [`Self::sign_der`] call (clamped to 50 ms..=30 s).
    fn sign_timeout(&self) -> Duration {
        DEFAULT_REMOTE_SIGN_TIMEOUT
    }

    /// Sign `message` with ECDSA P-384 / SHA-384, returning an ASN.1 DER signature.
    /// Implementations must be non-blocking async (wrap blocking FFI/PKCS#11/I/O in `spawn_blocking`).
    async fn sign_der(&self, message: &[u8]) -> Result<Vec<u8>>;
}

/// Convert an ASN.1 DER ECDSA P-384 signature (as returned by KMS/HSM APIs) to
/// the fixed 96-byte `R || S` representation required by RFC 7518 `ES384` JWS.
pub fn der_p384_to_p1363(der: &[u8]) -> Result<[u8; 96]> {
    let sig = p384::ecdsa::Signature::from_der(der)
        .map_err(|e| anyhow!("invalid ASN.1 DER P-384 signature: {e}"))?;
    let bytes = sig.to_bytes();
    let fixed: [u8; 96] = bytes
        .as_slice()
        .try_into()
        .map_err(|_| anyhow!("unexpected P-384 signature length"))?;
    Ok(fixed)
}

/// Convert a fixed 96-byte `R || S` ECDSA P-384 signature to ASN.1 DER.
pub fn p1363_to_der_p384(fixed: &[u8; 96]) -> Result<Vec<u8>> {
    let sig = p384::ecdsa::Signature::from_slice(fixed)
        .map_err(|e| anyhow!("invalid fixed P-384 signature: {e}"))?;
    Ok(sig.to_der().as_bytes().to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;
    use p384::ecdsa::signature::{Signer, Verifier};

    #[test]
    fn der_and_p1363_round_trip_and_reject_malformed_input() {
        let sk = test_keys::p384::signing_key("agent_logic.remote.p384_round_trip");
        let sig: p384::ecdsa::Signature = sk.sign(b"kms-seam-round-trip");
        let der = sig.to_der();
        let fixed = der_p384_to_p1363(der.as_bytes()).unwrap();
        assert_eq!(fixed.as_slice(), sig.to_bytes().as_slice());

        let back = p1363_to_der_p384(&fixed).unwrap();
        assert_eq!(back.as_slice(), der.as_bytes());
        let parsed = p384::ecdsa::Signature::from_der(&back).unwrap();
        sk.verifying_key()
            .verify(b"kms-seam-round-trip", &parsed)
            .unwrap();

        assert!(der_p384_to_p1363(b"not-der").is_err());
        assert!(der_p384_to_p1363(&[]).is_err());
    }
}
