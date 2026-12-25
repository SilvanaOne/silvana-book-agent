//! Shared agent-key signing utilities for CLI sign subcommands,
//! used by both `orderbook-agent` and `orderbook-cloud-agent`.

use anyhow::{anyhow, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use ed25519_dalek::SigningKey;
use message_signing::PartyKeySpec;
use p384::pkcs8::{EncodePrivateKey, EncodePublicKey};
use rand::TryRng;
use zeroize::Zeroize;

use crate::secret::{IntoSealedPartyKey, Zeroizing};
use crate::signer::{AgentSigner, check_multihash};

/// Most random scalars drawn for one P-384 key before key generation gives up.
const P384_KEYGEN_MAX_DRAWS: usize = 64;

/// The signer for the override key if one is given, else for the configured key.
pub fn resolve_signer<K: IntoSealedPartyKey>(
    config_key: Option<&K>,
    private_key_override: Option<&str>,
) -> Result<AgentSigner> {
    match (private_key_override, config_key) {
        (Some(pk), _) => AgentSigner::from_private_key(pk),
        (None, Some(key)) => crate::signer::resolve(key),
        (None, None) => Err(anyhow!("no signing key configured")),
    }
}

/// Decode a base64 Canton multihash: 34 bytes, starting with 0x12 0x20 (SHA-256).
pub fn decode_multihash(base64_input: &str) -> Result<Vec<u8>> {
    let bytes = BASE64
        .decode(base64_input.trim())
        .context("Invalid base64 encoding")?;
    check_multihash(&bytes)?;
    Ok(bytes)
}

/// Sign a 34-byte Canton SHA-256 multihash (base64-encoded input). Returns base64 signature.
pub fn sign_multihash(signer: &AgentSigner, base64_input: &str) -> Result<String> {
    signer.sign_raw_cli(&decode_multihash(base64_input)?)
}

/// Sign a text message (UTF-8 bytes). Returns base64 signature.
pub fn sign_message(signer: &AgentSigner, message: &str) -> Result<String> {
    signer.sign_raw_cli(message.as_bytes())
}

/// Sign binary data from hex string (with or without 0x prefix). Returns base64 signature.
pub fn sign_binary(signer: &AgentSigner, hex_input: &str) -> Result<String> {
    let hex_str = hex_input
        .strip_prefix("0x")
        .or_else(|| hex_input.strip_prefix("0X"))
        .unwrap_or(hex_input);
    let bytes = hex::decode(hex_str).context("Invalid hex encoding")?;
    signer.sign_raw_cli(&bytes)
}

/// Generate a new Ed25519 keypair. Returns (private_key_base58, public_key_base58).
pub fn generate_keypair() -> Result<(Zeroizing<String>, String)> {
    generate_keypair_with(&mut rand::rngs::SysRng)
}

/// A new NIST P-384 keypair: (Base64 PKCS#8 private key, Base58 SPKI public key).
pub fn generate_p384_keypair() -> Result<(Zeroizing<String>, String)> {
    generate_p384_keypair_with(&mut rand::rngs::SysRng)
}

/// A new FIPS 204 ML-DSA-65 keypair: (Base64 RFC 9881 seed-only PKCS#8 private key, Base58 SPKI public key).
pub fn generate_ml_dsa_65_keypair() -> Result<(Zeroizing<String>, String)> {
    generate_ml_dsa_65_keypair_with(&mut rand::rngs::SysRng)
}

/// A new keypair for `spec`: (private key, Base58 public key).
pub fn generate_keypair_for_spec(spec: PartyKeySpec) -> Result<(Zeroizing<String>, String)> {
    match spec {
        PartyKeySpec::Ed25519 => generate_keypair(),
        PartyKeySpec::EcP384 => generate_p384_keypair(),
        PartyKeySpec::MlDsa65 => generate_ml_dsa_65_keypair(),
    }
}

fn generate_ml_dsa_65_keypair_with<R: TryRng>(rng: &mut R) -> Result<(Zeroizing<String>, String)>
where
    R::Error: std::fmt::Display,
{
    use fips204::traits::{KeyGen as _, SerDes as _};
    let mut seed = Zeroizing::new([0u8; message_signing::ML_DSA_65_SEED_LEN]);
    rng.try_fill_bytes(seed.as_mut_slice())
        .map_err(|e| anyhow!("random source failed: {e}"))?;
    let (pk, _sk) = fips204::ml_dsa_65::KG::keygen_from_seed(&seed);
    let pkcs8_der = message_signing::encode_ml_dsa_65_pkcs8_seed(&seed);
    let private_key_b64 = Zeroizing::new(BASE64.encode(*pkcs8_der));
    let pub_key = message_signing::PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes())?;
    let public_key_b58 = pub_key.to_base58();
    Ok((private_key_b64, public_key_b58))
}

fn generate_p384_keypair_with<R: TryRng>(rng: &mut R) -> Result<(Zeroizing<String>, String)>
where
    R::Error: std::fmt::Display,
{
    let mut scalar = Zeroizing::new([0u8; 48]);
    let mut drawn = None;
    for _ in 0..P384_KEYGEN_MAX_DRAWS {
        rng.try_fill_bytes(scalar.as_mut_slice())
            .map_err(|e| anyhow!("random source failed: {e}"))?;
        if let Ok(sk) = p384::SecretKey::from_slice(scalar.as_slice()) {
            drawn = Some(sk);
            break;
        }
    }
    let secret_key = drawn.ok_or_else(|| {
        anyhow!("the random source gave no valid P-384 key in {P384_KEYGEN_MAX_DRAWS} draws")
    })?;
    let pkcs8_der = secret_key
        .to_pkcs8_der()
        .map_err(|e| anyhow!("failed to encode P-384 private key as PKCS#8: {e}"))?;
    let private_key_b64 = Zeroizing::new(BASE64.encode(pkcs8_der.as_bytes()));
    let spki_der = secret_key
        .public_key()
        .to_public_key_der()
        .map_err(|e| anyhow!("failed to encode P-384 public key as SPKI: {e}"))?;
    let public_key_b58 = bs58::encode(spki_der.as_bytes()).into_string();
    Ok((private_key_b64, public_key_b58))
}

fn generate_keypair_with<R: TryRng>(rng: &mut R) -> Result<(Zeroizing<String>, String)>
where
    R::Error: std::fmt::Display,
{
    let mut seed = [0u8; 32];
    if let Err(e) = rng.try_fill_bytes(&mut seed) {
        seed.zeroize();
        return Err(anyhow!("random source failed: {e}"));
    }
    let signing_key = SigningKey::from_bytes(&seed);
    seed.zeroize();

    // Full 64-byte keypair (32-byte seed + 32-byte public key) as base58
    let mut keypair_bytes = signing_key.to_keypair_bytes();
    let private_key_b58 = Zeroizing::new(bs58::encode(&keypair_bytes).into_string());
    keypair_bytes.zeroize();

    let public_key_b58 = bs58::encode(signing_key.verifying_key().as_bytes()).into_string();

    Ok((private_key_b58, public_key_b58))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingRng;

    impl TryRng for FailingRng {
        type Error = std::io::Error;

        fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
            Err(std::io::Error::other("no entropy"))
        }
        fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
            Err(std::io::Error::other("no entropy"))
        }
        fn try_fill_bytes(&mut self, _: &mut [u8]) -> Result<(), Self::Error> {
            Err(std::io::Error::other("no entropy"))
        }
    }

    /// A source that always succeeds with zeros, which is never a valid P-384 scalar.
    struct ZeroRng(usize);

    impl TryRng for ZeroRng {
        type Error = std::convert::Infallible;

        fn try_next_u32(&mut self) -> Result<u32, Self::Error> {
            Ok(0)
        }
        fn try_next_u64(&mut self) -> Result<u64, Self::Error> {
            Ok(0)
        }
        fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), Self::Error> {
            self.0 += 1;
            dest.fill(0);
            Ok(())
        }
    }

    #[test]
    fn a_failing_random_source_is_an_error() {
        let err = generate_keypair_with(&mut FailingRng).unwrap_err();
        assert!(err.to_string().contains("random source failed"), "{err}");
        let err = generate_p384_keypair_with(&mut FailingRng).unwrap_err();
        assert!(err.to_string().contains("random source failed"), "{err}");
        let err = generate_ml_dsa_65_keypair_with(&mut FailingRng).unwrap_err();
        assert!(err.to_string().contains("random source failed"), "{err}");
    }

    #[test]
    fn p384_key_generation_stops_after_a_bounded_number_of_draws() {
        let mut rng = ZeroRng(0);
        let err = generate_p384_keypair_with(&mut rng).unwrap_err();
        assert!(
            err.to_string().contains("no valid P-384 key in 64 draws"),
            "{err}"
        );
        assert_eq!(rng.0, P384_KEYGEN_MAX_DRAWS);
    }

    #[test]
    fn generated_keys_have_the_requested_spec() {
        use crate::config::{decode_party_private_key, derive_party_public_key};
        for (spec, public_len) in [
            (PartyKeySpec::Ed25519, 32),
            (PartyKeySpec::EcP384, 120),
            (PartyKeySpec::MlDsa65, message_signing::ML_DSA_65_SPKI_LEN),
        ] {
            let (private_key, public_b58) = generate_keypair_for_spec(spec).unwrap();
            let sealed = decode_party_private_key(&private_key).unwrap();
            assert_eq!(sealed.key_spec(), spec);
            let public = derive_party_public_key(&sealed).unwrap();
            assert_eq!(public.as_bytes().len(), public_len);
            assert_eq!(bs58::encode(public.as_bytes()).into_string(), public_b58);
        }
        let (p384_private, _) = generate_p384_keypair().unwrap();
        assert!(p384_private.starts_with("MIG"), "Base64 PKCS#8");
    }

    #[test]
    fn the_sign_helpers_use_the_override_or_the_configured_key() {
        use ed25519_dalek::Signer;
        let seed = test_keys::seed32("agent_logic.sign.configured");
        let configured = crate::secret::Secret::seal(&mut { seed }).unwrap();
        let expected = |msg: &[u8]| BASE64.encode(SigningKey::from_bytes(&seed).sign(msg).to_bytes());
        let signer = resolve_signer(Some(&configured), None).unwrap();
        assert_eq!(sign_message(&signer, "hi").unwrap(), expected(b"hi"));
        assert_eq!(sign_binary(&signer, "0x0102").unwrap(), expected(&[1, 2]));
        let mut multihash = [0x12u8; 34];
        multihash[1] = 0x20;
        assert_eq!(sign_multihash(&signer, &BASE64.encode(multihash)).unwrap(), expected(&multihash));
        let err = sign_multihash(&signer, &BASE64.encode(&multihash[..33])).unwrap_err().to_string();
        assert!(err.contains("a multihash must be 34 bytes, got 33"), "{err}");
        // 34 bytes that are no SHA-256 multihash are refused before the key is used
        for prefix in [[0x12u8, 0x12], [0x00, 0x00], [0x20, 0x12]] {
            let mut other = multihash;
            other[..2].copy_from_slice(&prefix);
            let err = sign_multihash(&signer, &BASE64.encode(other)).unwrap_err().to_string();
            assert!(err.contains("must start with 0x12 0x20"), "{prefix:?}: {err}");
        }
        let err = sign_multihash(&signer, &BASE64.encode([0x12u8; 32])).unwrap_err().to_string();
        assert!(err.contains("a multihash must be 34 bytes, got 32"), "{err}");

        let other_seed = test_keys::seed32("agent_logic.sign.override");
        let other = bs58::encode(other_seed).into_string();
        let overridden = resolve_signer(Some(&configured), Some(&other)).unwrap();
        assert_eq!(overridden.public_key().as_bytes(), &SigningKey::from_bytes(&other_seed).verifying_key().to_bytes()[..]);
        assert!(resolve_signer::<crate::secret::Secret<32>>(None, None).is_err());
    }

    #[test]
    fn a_generated_keypair_round_trips() {
        use crate::config::decode_private_key;
        let (private_b58, public_b58) = generate_keypair().unwrap();
        let seed = decode_private_key(&private_b58).unwrap();
        let derived = SigningKey::from_bytes(&seed).verifying_key();
        assert_eq!(bs58::encode(derived.as_bytes()).into_string(), public_b58);
        let full = bs58::decode(&private_b58).into_vec().unwrap();
        assert_eq!(full.get(32..), Some(derived.as_bytes().as_slice()));
        assert_ne!(*generate_keypair().unwrap().0, *private_b58);
    }
}
