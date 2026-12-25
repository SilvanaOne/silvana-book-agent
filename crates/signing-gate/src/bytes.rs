//! What each operational and quote key signs, in the forms a key backend takes, and the
//! checks every signature passes before it leaves the signer.

use anyhow::{Result, anyhow, ensure};
use fips204::traits::{SerDes as _, Verifier as _};
use message_signing::{
    MAX_P384_DER_SIGNATURE, MIN_P384_DER_SIGNATURE, ML_DSA_65_RAW_PK_LEN, ML_DSA_65_SIGNATURE_LEN,
    PartyPublicKey,
};
use p384::ecdsa::signature::Verifier as _;
use p384::pkcs8::DecodePublicKey as _;
use sha2::{Digest, Sha256, Sha384};
use sha3::Shake256;
use sha3::digest::{ExtendableOutput, Update, XofReader};

/// Length of an ML-DSA message representative.
pub const MU_LEN: usize = 64;

/// SHA-256 of a canonical: what requests, fee consents and session certificates sign.
pub fn canonical_message(canonical: &[u8]) -> Vec<u8> {
    Sha256::digest(canonical).to_vec()
}

/// SHA-384 of `message`: a P-384 signature over this digest verifies over `message`.
pub fn p384_digest(message: &[u8]) -> [u8; 48] {
    Sha384::digest(message).into()
}

/// μ of pure ML-DSA with an empty context (FIPS 204), from the raw public key.
pub fn mldsa65_mu_raw(public_key: &[u8; ML_DSA_65_RAW_PK_LEN], message: &[u8]) -> [u8; MU_LEN] {
    let mut tr = [0u8; 64];
    let mut hasher = Shake256::default();
    hasher.update(public_key);
    hasher.finalize_xof().read(&mut tr);
    let mut mu = [0u8; MU_LEN];
    let mut hasher = Shake256::default();
    hasher.update(&tr);
    hasher.update(&[0u8, 0u8]);
    hasher.update(message);
    hasher.finalize_xof().read(&mut mu);
    mu
}

/// [`mldsa65_mu_raw`] for an ML-DSA-65 SPKI.
pub fn mldsa65_mu(public_key: &PartyPublicKey, message: &[u8]) -> Result<[u8; MU_LEN]> {
    let raw = public_key
        .ml_dsa_65_raw_bytes()
        .ok_or_else(|| anyhow!("not an ML-DSA-65 key"))?;
    Ok(mldsa65_mu_raw(raw, message))
}

/// SHA-256 of a quote's canonical message: what the quote key signs.
pub fn quote_digest(canonical: &str) -> [u8; 32] {
    Sha256::digest(canonical.as_bytes()).into()
}

/// A secp256k1 DER signature with s in the lower half of the group order.
pub fn quote_low_s(der: &[u8]) -> Result<Vec<u8>> {
    let sig = k256::ecdsa::Signature::from_der(der)
        .map_err(|_| anyhow!("not a secp256k1 DER signature"))?;
    Ok(sig.normalize_s().to_der().as_bytes().to_vec())
}

/// A P-384 DER signature by `key` over `message`, with SHA-384.
pub fn verify_p384(key: &PartyPublicKey, message: &[u8], der: &[u8]) -> Result<()> {
    let PartyPublicKey::EcP384(spki) = key else {
        return Err(anyhow!("not a P-384 key"));
    };
    ensure!(
        (MIN_P384_DER_SIGNATURE..=MAX_P384_DER_SIGNATURE).contains(&der.len()),
        "P-384 signature length {}",
        der.len()
    );
    let verifying_key = p384::ecdsa::VerifyingKey::from_public_key_der(spki)
        .map_err(|_| anyhow!("invalid P-384 key"))?;
    let signature =
        p384::ecdsa::Signature::from_der(der).map_err(|_| anyhow!("not a P-384 DER signature"))?;
    verifying_key
        .verify(message, &signature)
        .map_err(|_| anyhow!("P-384 signature does not verify"))
}

/// A pure ML-DSA-65 signature by `key` over `message`, with an empty context.
pub fn verify_mldsa65(key: &PartyPublicKey, message: &[u8], signature: &[u8]) -> Result<()> {
    let raw = key
        .ml_dsa_65_raw_bytes()
        .ok_or_else(|| anyhow!("not an ML-DSA-65 key"))?;
    let public_key = fips204::ml_dsa_65::PublicKey::try_from_bytes(*raw)
        .map_err(|_| anyhow!("invalid ML-DSA-65 key"))?;
    let signature: [u8; ML_DSA_65_SIGNATURE_LEN] = signature
        .try_into()
        .map_err(|_| anyhow!("ML-DSA-65 signature length {}", signature.len()))?;
    ensure!(
        public_key.verify(message, &signature, &[]),
        "ML-DSA-65 signature does not verify"
    );
    Ok(())
}

/// A quote signature by the SPKI `spki_hex` over `canonical`, low-S.
pub fn verify_quote(spki_hex: &str, canonical: &str, der: &[u8]) -> Result<()> {
    let sig = k256::ecdsa::Signature::from_der(der)
        .map_err(|_| anyhow!("not a secp256k1 DER signature"))?;
    ensure!(
        sig.normalize_s() == sig,
        "quote signature is not low-S"
    );
    ensure!(
        atomic_quote::verify_quote(&hex::encode(der), canonical, spki_hex),
        "quote signature does not verify"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use fips204::traits::Signer as _;

    /// Not a key: μ only hashes these bytes.
    fn synthetic_public_key() -> [u8; ML_DSA_65_RAW_PK_LEN] {
        test_keys::dummy("signing_gate.bytes.mu_public_key")
    }

    #[test]
    fn mu_matches_known_answers() {
        let pk = synthetic_public_key();
        let cases: [(&[u8], &str); 3] = [
            (
                b"",
                "21db4fea1e098ec8ea0071895153759c89da13711e52af267ba4b91510373653233393b1f8b626ad32195dcb1244cc9de026c0648d48726fb8bc2497f65b6d6a",
            ),
            (
                b"abc",
                "dc083cc4a6879ac33075051936b3c9c0b57dcdb643382e77ed75e16e81b91c62b9d742ef16e1297102c8602fdba1d3a34b2a5a713527cb217c1158de754368ed",
            ),
            (
                &[
                    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21, 22,
                    23, 24, 25, 26, 27, 28, 29, 30, 31,
                ],
                "9e4bedfb7996edbe6f5bf44cca52c7ca0e55cda55ec12f54280cd9fbf35b7c997bb4746e93762dad1a6a6e80e071a8db0d938eb2924cd1e29c63204af9c90dab",
            ),
        ];
        for (message, expected) in cases {
            assert_eq!(hex::encode(mldsa65_mu_raw(&pk, message)), expected);
        }
    }

    #[test]
    fn mu_from_spki_uses_the_raw_key() {
        let (pk, _) = test_keys::mldsa65::keypair("signing_gate.bytes.mu_from_spki");
        let raw = pk.into_bytes();
        let spki = PartyPublicKey::from_ml_dsa_65_raw(&raw).unwrap();
        assert_eq!(mldsa65_mu(&spki, b"m").unwrap(), mldsa65_mu_raw(&raw, b"m"));
        let not_mldsa65 = PartyPublicKey::Ed25519(test_keys::dummy("bytes.not_mldsa65"));
        assert!(mldsa65_mu(&not_mldsa65, b"m").is_err());
    }

    #[test]
    fn sha384_digest_matches_known_answer() {
        assert_eq!(
            hex::encode(p384_digest(b"abc")),
            "cb00753f45a35e8bb5a03d699ac65007272c32ab0eded1631a8b605a43ff5bed8086072ba1e7cc2358baeca134c825a7"
        );
    }

    #[test]
    fn a_p384_digest_signature_verifies_over_the_message() {
        use p384::ecdsa::signature::hazmat::PrehashSigner as _;
        use p384::pkcs8::EncodePublicKey as _;
        let key = test_keys::p384::signing_key("signing_gate.bytes.p384_digest");
        let spki: [u8; 120] = key
            .verifying_key()
            .to_public_key_der()
            .unwrap()
            .as_bytes()
            .try_into()
            .unwrap();
        let public = PartyPublicKey::EcP384(spki);
        let message = b"scheme=silvana.agent.control.v1\nseq=2\n";
        let sig: p384::ecdsa::Signature = key.sign_prehash(&p384_digest(message)).unwrap();
        verify_p384(&public, message, sig.to_der().as_bytes()).unwrap();
        assert!(verify_p384(&public, b"other", sig.to_der().as_bytes()).is_err());
    }

    #[test]
    fn mldsa65_signatures_verify_only_over_their_message() {
        let (pk, sk) = test_keys::mldsa65::keypair("signing_gate.bytes.mldsa65_verify");
        let public = PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes()).unwrap();
        let sig = sk.try_sign(b"hash", &[]).unwrap();
        verify_mldsa65(&public, b"hash", &sig).unwrap();
        assert!(verify_mldsa65(&public, b"other", &sig).is_err());
        assert!(verify_mldsa65(&public, b"hash", &sig[1..]).is_err());
    }

    #[test]
    fn quote_signatures_are_normalised_to_low_s() {
        use k256::ecdsa::signature::hazmat::PrehashSigner as _;
        let scalar = test_keys::k256::scalar("signing_gate.bytes.quote_low_s");
        let key = k256::ecdsa::SigningKey::from_slice(&scalar).unwrap();
        let spki = atomic_quote::keyfile_from_scalar(&hex::encode(scalar))
            .unwrap()
            .pub_spki_hex;
        let canonical = "msg_type=silvana.atomic-dvp.quote.v3\n";
        let low: k256::ecdsa::Signature = key.sign_prehash(&quote_digest(canonical)).unwrap();
        let high = k256::ecdsa::Signature::from_scalars(low.r().to_bytes(), (-*low.s()).to_bytes())
            .unwrap();
        assert_ne!(high, low);
        assert!(verify_quote(&spki, canonical, high.to_der().as_bytes()).is_err());
        let fixed = quote_low_s(high.to_der().as_bytes()).unwrap();
        assert_eq!(fixed, low.to_der().as_bytes());
        verify_quote(&spki, canonical, &fixed).unwrap();
        assert!(verify_quote(&spki, "other", &fixed).is_err());
    }
}
