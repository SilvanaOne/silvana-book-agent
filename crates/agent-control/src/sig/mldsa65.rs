//! ML-DSA-65 (FIPS 204) keys as 1974-byte RFC 9881 SPKI and pure ML-DSA-65 verification (`ctx = ""`).

use fips204::ml_dsa_65;
use fips204::traits::{SerDes as _, Verifier as _};

use crate::error::SignatureError;

/// RFC 9881 SPKI DER header for ML-DSA-65 (`OID 2.16.840.1.101.3.4.3.18`, absent parameters).
pub const ML_DSA_65_SPKI_PREFIX: [u8; 22] = [
    0x30, 0x82, 0x07, 0xb2, 0x30, 0x0b, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03,
    0x12, 0x03, 0x82, 0x07, 0xa1, 0x00,
];
/// Length of raw FIPS 204 ML-DSA-65 public key in bytes.
pub const ML_DSA_65_RAW_PK_LEN: usize = ml_dsa_65::PK_LEN;
/// Length of the canonical SPKI: 22-byte header plus 1952-byte FIPS 204 public key.
pub const ML_DSA_65_SPKI_LEN: usize = 1974;
/// Exact length of a FIPS 204 ML-DSA-65 signature in bytes.
pub const ML_DSA_65_SIGNATURE_LEN: usize = ml_dsa_65::SIG_LEN;

/// A validated ML-DSA-65 public key with its canonical 1974-byte SPKI bytes.
#[derive(Clone)]
pub struct MlDsa65PublicKey {
    spki: [u8; ML_DSA_65_SPKI_LEN],
    key: Box<ml_dsa_65::PublicKey>,
}

impl MlDsa65PublicKey {
    pub fn spki(&self) -> &[u8; ML_DSA_65_SPKI_LEN] {
        &self.spki
    }
}

impl std::fmt::Debug for MlDsa65PublicKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MlDsa65PublicKey")
            .field("spki_len", &self.spki.len())
            .finish()
    }
}

impl PartialEq for MlDsa65PublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.spki == other.spki
    }
}

impl Eq for MlDsa65PublicKey {}

/// Exactly the 1974-byte SPKI with the fixed RFC 9881 header and a valid FIPS 204 public key.
pub fn parse_ml_dsa_65_spki(bytes: &[u8]) -> Result<MlDsa65PublicKey, SignatureError> {
    let spki: [u8; ML_DSA_65_SPKI_LEN] = bytes
        .try_into()
        .map_err(|_| SignatureError::InvalidPublicKey)?;
    if !spki.starts_with(&ML_DSA_65_SPKI_PREFIX) {
        return Err(SignatureError::InvalidPublicKey);
    }
    let raw_slice = spki
        .get(ML_DSA_65_SPKI_PREFIX.len()..)
        .ok_or(SignatureError::InvalidPublicKey)?;
    let raw: [u8; ML_DSA_65_RAW_PK_LEN] = raw_slice
        .try_into()
        .map_err(|_| SignatureError::InvalidPublicKey)?;
    let key = ml_dsa_65::PublicKey::try_from_bytes(raw)
        .map_err(|_| SignatureError::InvalidPublicKey)?;
    Ok(MlDsa65PublicKey {
        spki,
        key: Box::new(key),
    })
}

/// Pure FIPS 204 ML-DSA-65 verification over `message` (`ctx = ""`), exact 3309-byte signature.
pub fn verify_ml_dsa_65(
    key: &MlDsa65PublicKey,
    message: &[u8],
    signature: &[u8],
) -> Result<(), SignatureError> {
    let sig: [u8; ML_DSA_65_SIGNATURE_LEN] = signature
        .try_into()
        .map_err(|_| SignatureError::InvalidSignatureEncoding)?;
    if key.key.verify(message, &sig, &[]) {
        Ok(())
    } else {
        Err(SignatureError::BadSignature)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit;

    #[test]
    fn parses_the_canonical_spki_only() {
        let (_pk, _sk, spki) = testkit::ml_dsa_65_keypair();
        assert_eq!(spki.len(), ML_DSA_65_SPKI_LEN);
        assert_eq!(
            parse_ml_dsa_65_spki(&spki).unwrap().spki().as_slice(),
            spki.as_slice()
        );

        let mut wrong_oid = spki;
        wrong_oid[16] = 0x13;
        for (name, bytes) in [
            ("empty", Vec::new()),
            ("short", spki[..1973].to_vec()),
            ("long", [spki.as_slice(), &[0]].concat()),
            ("wrong oid", wrong_oid.to_vec()),
        ] {
            assert_eq!(
                parse_ml_dsa_65_spki(&bytes).err(),
                Some(SignatureError::InvalidPublicKey),
                "{name}"
            );
        }
    }

    #[test]
    fn pure_ml_dsa_65_signatures_verify() {
        let (_pk, sk, spki) = testkit::ml_dsa_65_keypair();
        let public = parse_ml_dsa_65_spki(&spki).unwrap();
        let message = b"scheme=silvana.agent.control.v1\n";
        let sig = fips204::traits::Signer::try_sign_with_seed(&sk, &[0u8; 32], message, &[])
            .unwrap();
        assert_eq!(verify_ml_dsa_65(&public, message, &sig), Ok(()));
        assert_eq!(
            verify_ml_dsa_65(&public, b"other", &sig),
            Err(SignatureError::BadSignature)
        );
        assert_eq!(
            verify_ml_dsa_65(&public, message, &sig[..3308]),
            Err(SignatureError::InvalidSignatureEncoding)
        );
    }
}
