//! P-384 keys as 120-byte SPKI and ECDSA/SHA-384 DER verification; high-S is accepted.

use ::p384::ecdsa::signature::Verifier;
use ::p384::ecdsa::{Signature, VerifyingKey};
use ::p384::pkcs8::DecodePublicKey;

use crate::error::SignatureError;

/// SPKI DER header for an uncompressed P-384 (secp384r1) point, ending with the 0x04 point tag.
pub const P384_SPKI_PREFIX: [u8; 24] = [
    0x30, 0x76, 0x30, 0x10, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x05, 0x2b,
    0x81, 0x04, 0x00, 0x22, 0x03, 0x62, 0x00, 0x04,
];
/// Length of the SPKI: the 24-byte header plus 48-byte X and 48-byte Y.
pub const P384_SPKI_LEN: usize = 120;
/// Shortest and longest DER ECDSA P-384 signature accepted.
pub const MIN_P384_DER_SIGNATURE: usize = 8;
pub const MAX_P384_DER_SIGNATURE: usize = 104;

/// A validated P-384 public key with its canonical 120-byte SPKI bytes.
#[derive(Clone, Debug)]
pub struct P384PublicKey {
    spki: [u8; P384_SPKI_LEN],
    key: VerifyingKey,
}

impl P384PublicKey {
    pub fn spki(&self) -> &[u8; P384_SPKI_LEN] {
        &self.spki
    }
}

impl PartialEq for P384PublicKey {
    fn eq(&self, other: &Self) -> bool {
        self.spki == other.spki
    }
}

impl Eq for P384PublicKey {}

/// Exactly the 120-byte uncompressed SPKI with the fixed header and an on-curve point.
pub fn parse_p384_spki(bytes: &[u8]) -> Result<P384PublicKey, SignatureError> {
    let spki: [u8; P384_SPKI_LEN] = bytes
        .try_into()
        .map_err(|_| SignatureError::InvalidPublicKey)?;
    if !spki.starts_with(&P384_SPKI_PREFIX) {
        return Err(SignatureError::InvalidPublicKey);
    }
    let public = ::p384::PublicKey::from_public_key_der(&spki)
        .map_err(|_| SignatureError::InvalidPublicKey)?;
    Ok(P384PublicKey {
        spki,
        key: VerifyingKey::from(public),
    })
}

/// ECDSA P-384/SHA-384 over `message`, signature as strict ASN.1 DER (high-S accepted).
pub fn verify_p384_der(
    key: &P384PublicKey,
    message: &[u8],
    der: &[u8],
) -> Result<(), SignatureError> {
    if !(MIN_P384_DER_SIGNATURE..=MAX_P384_DER_SIGNATURE).contains(&der.len()) {
        return Err(SignatureError::InvalidSignatureEncoding);
    }
    let signature =
        Signature::from_der(der).map_err(|_| SignatureError::InvalidSignatureEncoding)?;
    key.key
        .verify(message, &signature)
        .map_err(|_| SignatureError::BadSignature)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit;
    use ::p384::ecdsa::signature::Signer;

    #[test]
    fn parses_the_canonical_spki_only() {
        let key = testkit::p384_key();
        let spki = testkit::p384_spki(&key);
        assert_eq!(spki.len(), P384_SPKI_LEN);
        assert_eq!(
            parse_p384_spki(&spki).unwrap().spki().as_slice(),
            spki.as_slice()
        );

        let compressed_point = key.verifying_key().to_sec1_point(true);
        let mut compressed =
            hex::decode("3046301006072a8648ce3d020106052b81040022033200").unwrap();
        compressed.extend_from_slice(compressed_point.as_bytes());
        let mut off_curve = spki.clone();
        off_curve[119] ^= 0x01;
        let mut zero_point = spki[..24].to_vec();
        zero_point.extend_from_slice(&[0u8; 96]);
        let mut wrong_tag = spki.clone();
        wrong_tag[23] = 0x05;
        for (name, bytes) in [
            ("empty", Vec::new()),
            ("short", spki[..119].to_vec()),
            ("long", [spki.as_slice(), &[0]].concat()),
            ("compressed", compressed),
            ("off curve", off_curve.to_vec()),
            ("zero point", zero_point),
            ("wrong tag", wrong_tag.to_vec()),
        ] {
            assert_eq!(
                parse_p384_spki(&bytes).err(),
                Some(SignatureError::InvalidPublicKey),
                "{name}"
            );
        }
    }

    #[test]
    fn der_signatures_verify_including_high_s() {
        let key = testkit::p384_key();
        let public = parse_p384_spki(&testkit::p384_spki(&key)).unwrap();
        let message = b"scheme=silvana.agent.control.v1\n";
        let signature: Signature = key.sign(message);
        let der = signature.to_der();
        assert_eq!(verify_p384_der(&public, message, der.as_bytes()), Ok(()));
        let high = testkit::high_s_p384(&signature);
        assert!(high.normalize_s() != high, "the vector is high-S");
        assert_eq!(
            verify_p384_der(&public, message, high.to_der().as_bytes()),
            Ok(())
        );
        assert_eq!(
            verify_p384_der(&public, b"other", der.as_bytes()),
            Err(SignatureError::BadSignature)
        );
        assert_eq!(
            verify_p384_der(&public, message, &[0x30, 0x00]),
            Err(SignatureError::InvalidSignatureEncoding)
        );
        assert_eq!(
            verify_p384_der(&public, message, &signature.to_bytes()),
            Err(SignatureError::InvalidSignatureEncoding)
        );
    }

    #[test]
    fn non_canonical_der_encodings_are_rejected() {
        let key = testkit::p384_key();
        let public = parse_p384_spki(&testkit::p384_spki(&key)).unwrap();
        // A signature below the length bound, so that every altered form reaches the parser.
        let (message, der) = (0u8..64)
            .map(|n| {
                let message = format!("scheme=silvana.agent.control.v1\nn={n}\n").into_bytes();
                let signature: Signature = key.sign(&message);
                (message, signature.to_der())
            })
            .find(|(_, der)| der.as_bytes().len() < MAX_P384_DER_SIGNATURE)
            .expect("a signature below the length bound");
        let message = message.as_slice();
        let valid = der.as_bytes();
        assert_eq!(verify_p384_der(&public, message, valid), Ok(()));

        // Trailing byte after valid SEQUENCE.
        let mut trailing = valid.to_vec();
        trailing.push(0x00);
        assert_eq!(
            verify_p384_der(&public, message, &trailing),
            Err(SignatureError::InvalidSignatureEncoding),
            "trailing byte"
        );

        // Long-form SEQUENCE length (0x81 <len>) for a <128 byte payload.
        let mut long_seq_len = vec![0x30, 0x81, valid[1]];
        long_seq_len.extend_from_slice(&valid[2..]);
        assert_eq!(
            verify_p384_der(&public, message, &long_seq_len),
            Err(SignatureError::InvalidSignatureEncoding),
            "long-form sequence length"
        );

        // Extra leading 0x00 on r (not minimal DER integer).
        let r_len = usize::from(valid[3]);
        let mut padded_r = Vec::new();
        padded_r.push(0x30);
        padded_r.push(valid[1] + 1);
        padded_r.push(0x02);
        padded_r.push(valid[3] + 1);
        padded_r.push(0x00);
        padded_r.extend_from_slice(&valid[4..4 + r_len]);
        padded_r.extend_from_slice(&valid[4 + r_len..]);
        assert_eq!(
            verify_p384_der(&public, message, &padded_r),
            Err(SignatureError::InvalidSignatureEncoding),
            "non-minimal leading zero"
        );

        // Negative integer (high bit set without leading 0x00).
        let negative_r = [0x30, 0x06, 0x02, 0x01, 0x80, 0x02, 0x01, 0x01];
        assert_eq!(
            verify_p384_der(&public, message, &negative_r),
            Err(SignatureError::InvalidSignatureEncoding),
            "negative integer"
        );
    }
}
