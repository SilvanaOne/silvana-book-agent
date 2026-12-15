//! Message-level signing for gRPC request/response integrity
//!
//! Provides canonical payload construction, signing, and verification for the
//! PrepareTransaction/ExecuteTransaction and onboarding RPC messages.
//!
//! ## Canonical Format
//!
//! Each message is serialized as `key=value\n` lines in a fixed order per message type.
//! Optional fields are omitted when absent. Binary fields are base64-encoded.
//!
//! ## Signing Schemes
//!
//! - `ed25519-sha256-v1`: Sign(Ed25519, SHA-256(canonical_payload))
//! - `ecdsa-p384-sha256-v1`: Sign(ECDSA-P384/SHA-384, ASN.1 DER, SHA-256(canonical_payload))
//! - `ml-dsa-65-sha256-v1`: Sign(Pure FIPS 204 ML-DSA-65, ctx = "", SHA-256(canonical_payload))

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

pub mod agent_session;
pub use fips204;

use anyhow::{anyhow, Result};
use base64::engine::general_purpose::{STANDARD as BASE64, URL_SAFE_NO_PAD};
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use fips204::ml_dsa_65;
use fips204::traits::{KeyGen as _, SerDes as _, Signer as _, Verifier as _};
use p384::pkcs8::{DecodePublicKey, EncodePublicKey};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

pub const SIGNING_SCHEME: &str = "ed25519-sha256-v1";
pub const SIGNING_SCHEME_ECDSA_P384: &str = "ecdsa-p384-sha256-v1";
pub const SIGNING_SCHEME_ML_DSA_65: &str = "ml-dsa-65-sha256-v1";
pub const SIGNING_SCHEME_COMPOSITE_P384_MLDSA65: &str = "composite-p384-mldsa65-sha256-v1";

/// Database / wire label for a composite 2-of-2 (`ECDSA P-384 + FIPS 204 ML-DSA-65`) party.
pub const COMPOSITE_KEY_SPEC_DB_LABEL: &str = "composite-p384-mldsa65";

/// Minimum and maximum lengths of a deterministically framed 2-of-2 composite signature:
/// `[u16_be(p384_der_len) || p384_der (8..=104 B) || mldsa65_sig (3309 B)]`.
pub const MIN_COMPOSITE_SIGNATURE_LEN: usize = 2 + MIN_P384_DER_SIGNATURE + ML_DSA_65_SIGNATURE_LEN;
pub const MAX_COMPOSITE_SIGNATURE_LEN: usize = 2 + MAX_P384_DER_SIGNATURE + ML_DSA_65_SIGNATURE_LEN;

/// Canton `HashPurpose.DecentralizedNamespaceNamespace` (37 as 4-byte big-endian).
const CANTON_DECENTRALIZED_NAMESPACE_PURPOSE: [u8; 4] = [0x00, 0x00, 0x00, 0x25];

/// SPKI DER header for an uncompressed P-384 (secp384r1) point, ending with the 0x04 point tag.
pub const P384_SPKI_PREFIX: [u8; 24] = [
    0x30, 0x76, 0x30, 0x10, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x05, 0x2b,
    0x81, 0x04, 0x00, 0x22, 0x03, 0x62, 0x00, 0x04,
];
/// Exact length of a canonical DER X.509 SPKI for an uncompressed P-384 public key: 24 + 48 + 48.
pub const P384_SPKI_LEN: usize = 120;
/// Shortest and longest DER-encoded ECDSA P-384 signature accepted.
pub const MIN_P384_DER_SIGNATURE: usize = 8;
pub const MAX_P384_DER_SIGNATURE: usize = 104;

/// FIPS 204 ML-DSA-65 seed length in bytes.
pub const ML_DSA_65_SEED_LEN: usize = 32;
/// FIPS 204 ML-DSA-65 raw public key length in bytes.
pub const ML_DSA_65_RAW_PK_LEN: usize = ml_dsa_65::PK_LEN;
/// FIPS 204 ML-DSA-65 expanded secret key length in bytes.
pub const ML_DSA_65_RAW_SK_LEN: usize = ml_dsa_65::SK_LEN;
/// FIPS 204 ML-DSA-65 signature length in bytes.
pub const ML_DSA_65_SIGNATURE_LEN: usize = ml_dsa_65::SIG_LEN;
/// RFC 9881 SPKI DER header for ML-DSA-65 (`OID 2.16.840.1.101.3.4.3.18`, absent parameters).
pub const ML_DSA_65_SPKI_PREFIX: [u8; 22] = [
    0x30, 0x82, 0x07, 0xb2, 0x30, 0x0b, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03,
    0x12, 0x03, 0x82, 0x07, 0xa1, 0x00,
];
/// Exact length of a canonical DER X.509 SPKI for ML-DSA-65: 22 + 1952.
pub const ML_DSA_65_SPKI_LEN: usize = 1974;
/// Exact length of a canonical RFC 9881 seed-only PKCS#8 DER for ML-DSA-65: 22 + 32.
pub const ML_DSA_65_PKCS8_SEED_DER_LEN: usize = 54;
/// Canonical RFC 9881 seed-only PKCS#8 DER prefix for ML-DSA-65 (`id-ml-dsa-65`, `[0] IMPLICIT OCTET STRING (32)`).
pub const ML_DSA_65_PKCS8_SEED_PREFIX: [u8; 22] = [
    0x30, 0x34, 0x02, 0x01, 0x00, 0x30, 0x0b, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04,
    0x03, 0x12, 0x04, 0x22, 0x80, 0x20,
];
/// OID value bytes for `2.16.840.1.101.3.4.3.*` (NIST sigAlgs: ML-DSA-44=0x11, ML-DSA-65=0x12, ML-DSA-87=0x13).
const NIST_SIG_ALG_OID_PREFIX: [u8; 8] = [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03];
const ML_DSA_65_OID_BYTES: [u8; 9] = [0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x12];

/// Longest base58 text of a supported public key: an ML-DSA-65 SPKI (1974 bytes) is at most
/// 2696 characters, a P-384 SPKI is 164, and an Ed25519 key at most 44. Longer text is refused
/// before decoding.
pub const MAX_PUBLIC_KEY_BASE58_LEN: usize = 2710;
/// Longest base64url text of a supported public key (an ML-DSA-65 SPKI is 2632 characters).
pub const MAX_PUBLIC_KEY_BASE64URL_LEN: usize = 2636;
/// Longest hex text of a supported public key (an ML-DSA-65 SPKI is 3948 characters).
pub const MAX_PUBLIC_KEY_HEX_LEN: usize = 3948;

/// Canton `HashPurpose.PublicKeyFingerprint` (12 as 4-byte big-endian).
const CANTON_FINGERPRINT_PURPOSE: [u8; 4] = [0x00, 0x00, 0x00, 0x0c];
const MULTIHASH_SHA256_PREFIX: &str = "1220";

/// Supported external party signing key specifications.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PartyKeySpec {
    Ed25519,
    EcP384,
    MlDsa65,
}

impl PartyKeySpec {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ed25519 => "ed25519",
            Self::EcP384 => "p384",
            Self::MlDsa65 => "ml-dsa-65",
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "ed25519" | "ec-curve25519" => Ok(Self::Ed25519),
            "p384" | "p-384" | "384" | "ec-p384" | "ecdsa-p384" | "secp384r1" => Ok(Self::EcP384),
            "ml-dsa-65" | "mldsa65" | "ml_dsa_65" | "mldsa-65" => Ok(Self::MlDsa65),
            other => Err(anyhow!(
                "Unsupported key spec '{other}'; expected ed25519, p384, or ml-dsa-65"
            )),
        }
    }

    pub fn signing_scheme(self) -> &'static str {
        match self {
            Self::Ed25519 => SIGNING_SCHEME,
            Self::EcP384 => SIGNING_SCHEME_ECDSA_P384,
            Self::MlDsa65 => SIGNING_SCHEME_ML_DSA_65,
        }
    }
}

/// High-level party key custody mode selected during `cloud-agent onboard` or keygen.
///
/// Preserves [`PartyKeySpec`] as the 3 individual primitive key specs while adding
/// composite 2-of-2 (`ECDSA P-384 + FIPS 204 ML-DSA-65`) over a Canton
/// `DecentralizedNamespaceDefinition`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AgentKeyMode {
    Single(PartyKeySpec),
    CompositeP384MlDsa65,
}

impl AgentKeyMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Single(spec) => spec.as_str(),
            Self::CompositeP384MlDsa65 => "composite",
        }
    }

    pub fn as_db_str(self) -> &'static str {
        match self {
            Self::Single(spec) => spec.as_str(),
            Self::CompositeP384MlDsa65 => COMPOSITE_KEY_SPEC_DB_LABEL,
        }
    }

    pub fn parse(s: &str) -> Result<Self> {
        let lower = s.trim().to_ascii_lowercase();
        match lower.as_str() {
            "composite"
            | "p384+ml-dsa-65"
            | "p384+mldsa65"
            | "p-384+ml-dsa-65"
            | "composite-p384-mldsa65"
            | "composite_p384_mldsa65" => Ok(Self::CompositeP384MlDsa65),
            _ => PartyKeySpec::parse(s).map(Self::Single).map_err(|_| {
                anyhow!(
                    "Unsupported key spec '{s}'; expected ed25519, p384, ml-dsa-65, or composite (p384+ml-dsa-65)"
                )
            }),
        }
    }
}

/// Compute Canton's exact `DecentralizedNamespaceDefinition.computeNamespace(owners)`
/// (`HashPurpose.DecentralizedNamespaceNamespace = 37`, SHA-256 over lexicographically
/// sorted deduplicated length-prefixed UTF-8 `1220<64-hex>` owner namespaces).
pub fn compute_decentralized_namespace(owners: &[&str]) -> Result<String> {
    if owners.is_empty() {
        return Err(anyhow!(
            "DecentralizedNamespaceDefinition requires at least one owner namespace"
        ));
    }
    let mut sorted = std::collections::BTreeSet::new();
    for &owner in owners {
        let Some(hex_part) = owner.strip_prefix(MULTIHASH_SHA256_PREFIX) else {
            return Err(anyhow!(
                "Invalid owner namespace '{owner}': must start with '{MULTIHASH_SHA256_PREFIX}'"
            ));
        };
        if hex_part.len() != 64
            || !hex_part
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
        {
            return Err(anyhow!(
                "Invalid owner namespace '{owner}': expected 64 lowercase hex chars after '{MULTIHASH_SHA256_PREFIX}'"
            ));
        }
        sorted.insert(owner);
    }

    let mut hasher = Sha256::new();
    hasher.update(CANTON_DECENTRALIZED_NAMESPACE_PURPOSE);
    for owner in sorted {
        let bytes = owner.as_bytes();
        let len = u32::try_from(bytes.len())
            .map_err(|_| anyhow!("Owner namespace exceeds u32 length"))?;
        hasher.update(len.to_be_bytes());
        hasher.update(bytes);
    }
    Ok(format!(
        "{MULTIHASH_SHA256_PREFIX}{}",
        hex::encode(hasher.finalize())
    ))
}

/// Deterministically frame a 2-of-2 composite signature:
/// `[u16_be(p384_der.len()) || p384_der || mldsa65_sig]`.
pub fn encode_composite_p384_mldsa65_signature(
    p384_der: &[u8],
    mldsa65_sig: &[u8],
) -> Result<Vec<u8>> {
    if !(MIN_P384_DER_SIGNATURE..=MAX_P384_DER_SIGNATURE).contains(&p384_der.len()) {
        return Err(anyhow!(
            "Invalid P-384 DER signature length: expected {MIN_P384_DER_SIGNATURE}..={MAX_P384_DER_SIGNATURE}, got {}",
            p384_der.len()
        ));
    }
    if mldsa65_sig.len() != ML_DSA_65_SIGNATURE_LEN {
        return Err(anyhow!(
            "Invalid ML-DSA-65 signature length: expected {ML_DSA_65_SIGNATURE_LEN}, got {}",
            mldsa65_sig.len()
        ));
    }
    let p384_len = u16::try_from(p384_der.len())
        .map_err(|_| anyhow!("P-384 DER signature length exceeds u16"))?;
    let total = 2usize
        .checked_add(p384_der.len())
        .and_then(|n| n.checked_add(mldsa65_sig.len()))
        .ok_or_else(|| anyhow!("Composite signature length overflow"))?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&p384_len.to_be_bytes());
    out.extend_from_slice(p384_der);
    out.extend_from_slice(mldsa65_sig);
    Ok(out)
}

/// Unpack a deterministically framed 2-of-2 composite signature into `(p384_der, mldsa65_sig)`.
pub fn decode_composite_p384_mldsa65_signature(framed: &[u8]) -> Result<(&[u8], &[u8])> {
    if framed.len() < MIN_COMPOSITE_SIGNATURE_LEN || framed.len() > MAX_COMPOSITE_SIGNATURE_LEN {
        return Err(anyhow!(
            "Invalid composite signature length: expected {MIN_COMPOSITE_SIGNATURE_LEN}..={MAX_COMPOSITE_SIGNATURE_LEN}, got {}",
            framed.len()
        ));
    }
    let len_bytes: [u8; 2] = framed
        .get(0..2)
        .ok_or_else(|| anyhow!("Composite signature truncated at header"))?
        .try_into()
        .map_err(|_| anyhow!("Composite signature header error"))?;
    let p384_len = usize::from(u16::from_be_bytes(len_bytes));
    if !(MIN_P384_DER_SIGNATURE..=MAX_P384_DER_SIGNATURE).contains(&p384_len) {
        return Err(anyhow!(
            "Invalid P-384 DER signature length inside composite signature: {p384_len}"
        ));
    }
    let split = 2usize
        .checked_add(p384_len)
        .ok_or_else(|| anyhow!("Composite signature offset overflow"))?;
    let expected_total = split
        .checked_add(ML_DSA_65_SIGNATURE_LEN)
        .ok_or_else(|| anyhow!("Composite signature length overflow"))?;
    if framed.len() != expected_total {
        return Err(anyhow!(
            "Composite signature length mismatch: expected {expected_total}, got {}",
            framed.len()
        ));
    }
    let p384_der = framed
        .get(2..split)
        .ok_or_else(|| anyhow!("Composite signature truncated in P-384 section"))?;
    let mldsa65_sig = framed
        .get(split..)
        .ok_or_else(|| anyhow!("Composite signature truncated in ML-DSA-65 section"))?;
    Ok((p384_der, mldsa65_sig))
}

/// Verify a framed 2-of-2 composite signature (`P-384` AND `ML-DSA-65`) over `SHA-256(canonical)`.
pub fn verify_composite_p384_mldsa65_canonical(
    p384_pk: &PartyPublicKey,
    mldsa65_pk: &PartyPublicKey,
    canonical: &[u8],
    framed_sig: &[u8],
) -> Result<()> {
    if p384_pk.key_spec() != PartyKeySpec::EcP384 {
        return Err(anyhow!("Composite verifier expected EcP384 first public key"));
    }
    if mldsa65_pk.key_spec() != PartyKeySpec::MlDsa65 {
        return Err(anyhow!(
            "Composite verifier expected MlDsa65 second public key"
        ));
    }
    let (p384_der, mldsa65_sig) = decode_composite_p384_mldsa65_signature(framed_sig)?;
    let p384_b64 = BASE64.encode(p384_der);
    let mldsa65_b64 = BASE64.encode(mldsa65_sig);
    verify_canonical_key(p384_pk, canonical, &p384_b64, SIGNING_SCHEME_ECDSA_P384)?;
    verify_canonical_key(
        mldsa65_pk,
        canonical,
        &mldsa65_b64,
        SIGNING_SCHEME_ML_DSA_65,
    )?;
    Ok(())
}

/// Validated external party public key (Ed25519, P-384, or ML-DSA-65).
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum PartyPublicKey {
    /// Raw 32-byte Ed25519 public key.
    Ed25519([u8; 32]),
    /// Canonical 120-byte DER X.509 SPKI for NIST P-384 (named curve secp384r1, uncompressed point).
    EcP384([u8; P384_SPKI_LEN]),
    /// Canonical 1974-byte DER X.509 SPKI for FIPS 204 ML-DSA-65 (OID 2.16.840.1.101.3.4.3.18).
    MlDsa65([u8; ML_DSA_65_SPKI_LEN]),
}

impl PartyPublicKey {
    pub fn key_spec(&self) -> PartyKeySpec {
        match self {
            Self::Ed25519(_) => PartyKeySpec::Ed25519,
            Self::EcP384(_) => PartyKeySpec::EcP384,
            Self::MlDsa65(_) => PartyKeySpec::MlDsa65,
        }
    }

    /// Canonical wire bytes: 32 raw bytes for Ed25519, 120-byte DER SPKI for P-384,
    /// 1974-byte DER SPKI for ML-DSA-65.
    /// These are also the exact bytes Canton hashes after `0x0000000C` to form the party fingerprint.
    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Ed25519(b) => b.as_slice(),
            Self::EcP384(b) => b.as_slice(),
            Self::MlDsa65(b) => b.as_slice(),
        }
    }

    pub fn ed25519_bytes(&self) -> Option<&[u8; 32]> {
        match self {
            Self::Ed25519(b) => Some(b),
            _ => None,
        }
    }

    pub fn p384_spki_bytes(&self) -> Option<&[u8; P384_SPKI_LEN]> {
        match self {
            Self::EcP384(b) => Some(b),
            _ => None,
        }
    }

    pub fn ml_dsa_65_spki_bytes(&self) -> Option<&[u8; ML_DSA_65_SPKI_LEN]> {
        match self {
            Self::MlDsa65(b) => Some(b),
            _ => None,
        }
    }

    /// Extract the 1952-byte raw FIPS 204 ML-DSA-65 public key from an ML-DSA-65 SPKI key.
    pub fn ml_dsa_65_raw_bytes(&self) -> Option<&[u8; ML_DSA_65_RAW_PK_LEN]> {
        let Self::MlDsa65(spki) = self else {
            return None;
        };
        spki.get(ML_DSA_65_SPKI_PREFIX.len()..)?.try_into().ok()
    }

    /// Build a validated 1974-byte ML-DSA-65 SPKI from a raw 1952-byte FIPS 204 public key.
    pub fn from_ml_dsa_65_raw(raw: &[u8; ML_DSA_65_RAW_PK_LEN]) -> Result<Self> {
        let _ = ml_dsa_65::PublicKey::try_from_bytes(*raw)
            .map_err(|e| anyhow!("Invalid ML-DSA-65 public key: {e}"))?;
        let mut spki = [0u8; ML_DSA_65_SPKI_LEN];
        let (head, body) = spki.split_at_mut(ML_DSA_65_SPKI_PREFIX.len());
        for (dst, &src) in head.iter_mut().zip(&ML_DSA_65_SPKI_PREFIX) {
            *dst = src;
        }
        for (dst, &src) in body.iter_mut().zip(raw) {
            *dst = src;
        }
        Ok(Self::MlDsa65(spki))
    }

    /// Parse and cryptographically validate a 1974-byte ML-DSA-65 DER SPKI.
    pub fn from_ml_dsa_65_spki(bytes: &[u8]) -> Result<Self> {
        let arr: [u8; ML_DSA_65_SPKI_LEN] = bytes.try_into().map_err(|_| {
            anyhow!(
                "Invalid ML-DSA-65 SPKI length: expected {ML_DSA_65_SPKI_LEN} bytes, got {}",
                bytes.len()
            )
        })?;
        if !arr.starts_with(&ML_DSA_65_SPKI_PREFIX) {
            return Err(anyhow!(
                "Invalid ML-DSA-65 SPKI header (must use OID 2.16.840.1.101.3.4.3.18 with absent parameters)"
            ));
        }
        let raw_slice = arr
            .get(ML_DSA_65_SPKI_PREFIX.len()..)
            .ok_or_else(|| anyhow!("Invalid ML-DSA-65 SPKI payload"))?;
        let raw: [u8; ML_DSA_65_RAW_PK_LEN] = raw_slice
            .try_into()
            .map_err(|_| anyhow!("Invalid ML-DSA-65 raw key length"))?;
        let _ = ml_dsa_65::PublicKey::try_from_bytes(raw)
            .map_err(|e| anyhow!("Invalid ML-DSA-65 public key: {e}"))?;
        Ok(Self::MlDsa65(arr))
    }

    /// Parse and cryptographically validate a raw 32-byte Ed25519 key, a 120-byte P-384 DER SPKI,
    /// or a 1974-byte ML-DSA-65 DER SPKI.
    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        match bytes.len() {
            32 => {
                let arr: [u8; 32] = bytes
                    .try_into()
                    .map_err(|_| anyhow!("Invalid Ed25519 public key length"))?;
                let _ = VerifyingKey::from_bytes(&arr)
                    .map_err(|e| anyhow!("Invalid Ed25519 public key: {e}"))?;
                Ok(Self::Ed25519(arr))
            }
            P384_SPKI_LEN => {
                let arr: [u8; P384_SPKI_LEN] = bytes
                    .try_into()
                    .map_err(|_| anyhow!("Invalid P-384 SPKI length"))?;
                if !arr.starts_with(&P384_SPKI_PREFIX) {
                    return Err(anyhow!(
                        "Invalid P-384 SPKI header (must use named curve secp384r1 and uncompressed point)"
                    ));
                }
                let _ = p384::PublicKey::from_public_key_der(&arr)
                    .map_err(|e| anyhow!("Invalid P-384 public key: {e}"))?;
                Ok(Self::EcP384(arr))
            }
            ML_DSA_65_SPKI_LEN => Self::from_ml_dsa_65_spki(bytes),
            len => Err(anyhow!(
                "Invalid public key length: expected 32 bytes (Ed25519), {P384_SPKI_LEN} bytes (P-384 SPKI), or {ML_DSA_65_SPKI_LEN} bytes (ML-DSA-65 SPKI), got {len}"
            )),
        }
    }

    /// Build a validated 120-byte P-384 SPKI from 48-byte big-endian affine coordinates `(x, y)`.
    pub fn from_p384_xy(x: &[u8; 48], y: &[u8; 48]) -> Result<Self> {
        let mut spki = [0u8; P384_SPKI_LEN];
        let (head, coords) = spki.split_at_mut(P384_SPKI_PREFIX.len());
        for (dst, src) in head.iter_mut().zip(P384_SPKI_PREFIX) {
            *dst = src;
        }
        let (x_dst, y_dst) = coords.split_at_mut(48);
        for (dst, src) in x_dst.iter_mut().zip(x.iter().copied()) {
            *dst = src;
        }
        for (dst, src) in y_dst.iter_mut().zip(y.iter().copied()) {
            *dst = src;
        }
        Self::from_bytes(&spki)
    }

    /// Extract the 48-byte big-endian `(x, y)` coordinates from a P-384 SPKI key.
    pub fn p384_xy(&self) -> Option<([u8; 48], [u8; 48])> {
        let Self::EcP384(spki) = self else {
            return None;
        };
        let x: [u8; 48] = spki.get(24..72)?.try_into().ok()?;
        let y: [u8; 48] = spki.get(72..120)?.try_into().ok()?;
        Some((x, y))
    }

    /// Decode unpadded base64url key text, taken as is (no trimming).
    pub fn from_base64url(s: &str) -> Result<Self> {
        if s.len() > MAX_PUBLIC_KEY_BASE64URL_LEN {
            return Err(anyhow!(
                "Invalid public key base64url: longer than {MAX_PUBLIC_KEY_BASE64URL_LEN} characters"
            ));
        }
        let bytes = URL_SAFE_NO_PAD
            .decode(s)
            .map_err(|e| anyhow!("Invalid public key base64url: {e}"))?;
        Self::from_bytes(&bytes)
    }

    pub fn to_base64url(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.as_bytes())
    }

    /// Decode base58 key text, taken as is (no trimming).
    pub fn from_base58(s: &str) -> Result<Self> {
        if s.len() > MAX_PUBLIC_KEY_BASE58_LEN {
            return Err(anyhow!(
                "Invalid public key base58: longer than {MAX_PUBLIC_KEY_BASE58_LEN} characters"
            ));
        }
        let bytes = bs58::decode(s)
            .into_vec()
            .map_err(|e| anyhow!("Invalid public key base58: {e}"))?;
        Self::from_bytes(&bytes)
    }

    pub fn to_base58(&self) -> String {
        bs58::encode(self.as_bytes()).into_string()
    }

    /// Decode lowercase hex key text, taken as is (no trimming).
    pub fn from_hex(s: &str) -> Result<Self> {
        if s.len() > MAX_PUBLIC_KEY_HEX_LEN {
            return Err(anyhow!(
                "Invalid public key hex: longer than {MAX_PUBLIC_KEY_HEX_LEN} characters"
            ));
        }
        if !s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
            return Err(anyhow!(
                "Invalid public key hex: expected lowercase hex digits"
            ));
        }
        let bytes = hex::decode(s).map_err(|e| anyhow!("Invalid public key hex: {e}"))?;
        Self::from_bytes(&bytes)
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.as_bytes())
    }

    /// Canton party namespace / key fingerprint: `1220` + hex SHA-256(`0000000C` || key bytes),
    /// over the raw 32 bytes for Ed25519 and the full 120-byte DER SPKI for P-384.
    pub fn canton_fingerprint(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(CANTON_FINGERPRINT_PURPOSE);
        hasher.update(self.as_bytes());
        format!("{MULTIHASH_SHA256_PREFIX}{}", hex::encode(hasher.finalize()))
    }

    /// True if `party_id`'s namespace (`<hint>::<namespace>`) equals this key's Canton fingerprint.
    pub fn matches_party_id(&self, party_id: &str) -> Result<bool> {
        let Some((_, namespace)) = party_id.split_once("::") else {
            return Err(anyhow!(
                "Invalid party ID format: expected 'identifier::namespace', got '{party_id}'"
            ));
        };
        if namespace.contains("::") {
            return Err(anyhow!(
                "Invalid party ID format: expected 'identifier::namespace', got '{party_id}'"
            ));
        }
        Ok(namespace == self.canton_fingerprint())
    }
}

/// Result of signing a canonical payload
pub struct MessageSignatureData {
    /// Base64-encoded signature (64B Ed25519 or ASN.1 DER P-384)
    pub signature_b64: String,
    /// Base64url-encoded public key (32B Ed25519 or 120B P-384 DER SPKI)
    pub public_key_b64url: String,
    /// Signing scheme identifier (`ed25519-sha256-v1` or `ecdsa-p384-sha256-v1`)
    pub signing_scheme: String,
}

// ============================================================================
// Core sign/verify
// ============================================================================

/// Sign a canonical payload: SHA-256 hash then Ed25519 sign
pub fn sign_canonical(private_key: &[u8; 32], canonical: &[u8]) -> MessageSignatureData {
    let hash = Sha256::digest(canonical);
    let signing_key = SigningKey::from_bytes(private_key);
    let signature = signing_key.sign(&hash);
    let public_key = signing_key.verifying_key();

    MessageSignatureData {
        signature_b64: BASE64.encode(signature.to_bytes()),
        public_key_b64url: URL_SAFE_NO_PAD.encode(public_key.as_bytes()),
        signing_scheme: SIGNING_SCHEME.to_string(),
    }
}

/// Sign a canonical payload with ECDSA P-384: SHA-256 hash, then ECDSA-P384/SHA-384 (ASN.1 DER).
/// Same as AWS KMS `Sign(MessageType=RAW, SigningAlgorithm=ECDSA_SHA_384)` over the 32-byte digest.
pub fn sign_canonical_p384(
    signing_key: &p384::ecdsa::SigningKey,
    canonical: &[u8],
) -> Result<MessageSignatureData> {
    let hash = Sha256::digest(canonical);
    let signature: p384::ecdsa::DerSignature = signing_key.sign(&hash);
    let spki = signing_key
        .verifying_key()
        .to_public_key_der()
        .map_err(|e| anyhow!("Failed to encode P-384 SPKI: {e}"))?;
    let pub_key = PartyPublicKey::from_bytes(spki.as_bytes())?;

    Ok(MessageSignatureData {
        signature_b64: BASE64.encode(signature.as_bytes()),
        public_key_b64url: pub_key.to_base64url(),
        signing_scheme: SIGNING_SCHEME_ECDSA_P384.to_string(),
    })
}

/// Sign a canonical payload with Pure FIPS 204 ML-DSA-65: SHA-256 hash, then ML-DSA-65 sign (`ctx = ""`).
pub fn sign_canonical_ml_dsa_65(
    signing_key: &ml_dsa_65::PrivateKey,
    canonical: &[u8],
) -> Result<MessageSignatureData> {
    let hash = Sha256::digest(canonical);
    let signature = signing_key
        .try_sign(&hash, &[])
        .map_err(|e| anyhow!("ML-DSA-65 signing failed: {e}"))?;
    let pk_raw = signing_key.get_public_key().into_bytes();
    let pub_key = PartyPublicKey::from_ml_dsa_65_raw(&pk_raw)?;

    Ok(MessageSignatureData {
        signature_b64: BASE64.encode(signature),
        public_key_b64url: pub_key.to_base64url(),
        signing_scheme: SIGNING_SCHEME_ML_DSA_65.to_string(),
    })
}

/// Decoded ML-DSA-65 secret key material parsed from RFC 9881 PKCS#8 DER/PEM.
#[allow(clippy::large_enum_variant)]
pub enum MlDsa65SecretMaterial {
    /// 32-byte FIPS 204 seed (`seed` or verified `both` RFC 9881 PKCS#8 form).
    Seed(Zeroizing<[u8; ML_DSA_65_SEED_LEN]>),
    /// 4032-byte expanded FIPS 204 secret key (`expandedKey`-only RFC 9881 PKCS#8 form).
    Expanded(Box<Zeroizing<[u8; ML_DSA_65_RAW_SK_LEN]>>),
}

impl MlDsa65SecretMaterial {
    /// Derive the `fips204::ml_dsa_65::PrivateKey` and canonical 1974-byte SPKI [`PartyPublicKey`].
    pub fn expand(&self) -> Result<(PartyPublicKey, ml_dsa_65::PrivateKey)> {
        match self {
            Self::Seed(seed) => {
                let (pk, sk) = ml_dsa_65::KG::keygen_from_seed(seed);
                let pub_key = PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes())?;
                Ok((pub_key, sk))
            }
            Self::Expanded(raw) => {
                let sk = ml_dsa_65::PrivateKey::try_from_bytes(***raw)
                    .map_err(|e| anyhow!("Invalid ML-DSA-65 expanded secret key: {e}"))?;
                let pub_key = PartyPublicKey::from_ml_dsa_65_raw(&sk.get_public_key().into_bytes())?;
                Ok((pub_key, sk))
            }
        }
    }
}

/// Encode a 32-byte FIPS 204 ML-DSA-65 seed as canonical 54-byte RFC 9881 PKCS#8 `PrivateKeyInfo` DER.
pub fn encode_ml_dsa_65_pkcs8_seed(
    seed: &[u8; ML_DSA_65_SEED_LEN],
) -> Zeroizing<[u8; ML_DSA_65_PKCS8_SEED_DER_LEN]> {
    let mut out = Zeroizing::new([0u8; ML_DSA_65_PKCS8_SEED_DER_LEN]);
    let (head, body) = out.split_at_mut(ML_DSA_65_PKCS8_SEED_PREFIX.len());
    for (dst, &src) in head.iter_mut().zip(&ML_DSA_65_PKCS8_SEED_PREFIX) {
        *dst = src;
    }
    for (dst, &src) in body.iter_mut().zip(seed) {
        *dst = src;
    }
    out
}

/// Read one strict definite-length DER TLV from `input`, returning `(value, remaining)`.
fn read_der_tlv(input: &[u8], expected_tag: u8) -> Result<(&[u8], &[u8])> {
    let (&tag, rest) = input
        .split_first()
        .ok_or_else(|| anyhow!("Truncated DER TLV"))?;
    if tag != expected_tag {
        return Err(anyhow!(
            "Unexpected DER tag 0x{tag:02x} (expected 0x{expected_tag:02x})"
        ));
    }
    let (&first_len, rest) = rest
        .split_first()
        .ok_or_else(|| anyhow!("Truncated DER length"))?;
    let (len, after_len) = if first_len < 0x80 {
        (usize::from(first_len), rest)
    } else {
        let num_octets = usize::from(first_len & 0x7f);
        if num_octets == 0 || num_octets > 4 {
            return Err(anyhow!("Unsupported or indefinite DER length"));
        }
        let (len_bytes, tail) = rest
            .split_at_checked(num_octets)
            .ok_or_else(|| anyhow!("Truncated long-form DER length"))?;
        if len_bytes.first().copied() == Some(0) {
            return Err(anyhow!("Non-minimal DER length encoding"));
        }
        let mut len: usize = 0;
        for &b in len_bytes {
            len = len
                .checked_shl(8)
                .and_then(|v| v.checked_add(usize::from(b)))
                .ok_or_else(|| anyhow!("DER length overflow"))?;
        }
        if len < 0x80 {
            return Err(anyhow!("Non-minimal long-form DER length"));
        }
        (len, tail)
    };
    let (value, trailing) = after_len
        .split_at_checked(len)
        .ok_or_else(|| anyhow!("DER value length exceeds remaining bytes"))?;
    Ok((value, trailing))
}

/// Extract the `AlgorithmIdentifier` OID bytes from a PKCS#8 `PrivateKeyInfo` DER document.
fn extract_pkcs8_oid(der: &[u8]) -> Option<&[u8]> {
    let (pki_body, trailing) = read_der_tlv(der, 0x30).ok()?;
    if !trailing.is_empty() {
        return None;
    }
    let (version, after_ver) = read_der_tlv(pki_body, 0x02).ok()?;
    if version != [0x00] && version != [0x01] {
        return None;
    }
    let (alg_id, _after_alg) = read_der_tlv(after_ver, 0x30).ok()?;
    let (oid, _params) = read_der_tlv(alg_id, 0x06).ok()?;
    Some(oid)
}

/// Returns true if `oid` is an unsupported NIST ML-DSA / HashML-DSA parameter set OID
/// (ML-DSA-44 `...03 11`, ML-DSA-87 `...03 13`, or HashML-DSA-44/65/87 `...03 20..=22`).
fn is_unsupported_ml_dsa_oid(oid: &[u8]) -> bool {
    matches!(
        oid.strip_prefix(&NIST_SIG_ALG_OID_PREFIX),
        Some([0x11 | 0x13 | 0x20..=0x22])
    )
}

/// Read the body of an outer ASN.1 DER `SEQUENCE` (`0x30`), allowing trailing bytes or
/// length truncation so malformed PKCS#8 / SEC1 DER keys are still recognized as DER.
fn read_der_sequence_body_relaxed(input: &[u8]) -> Option<&[u8]> {
    let (&0x30, rest) = input.split_first()? else {
        return None;
    };
    let (&first_len, rest) = rest.split_first()?;
    let (len, after_len) = if first_len < 0x80 {
        (usize::from(first_len), rest)
    } else {
        let num_octets = usize::from(first_len & 0x7f);
        if num_octets == 0 || num_octets > 4 {
            return None;
        }
        let (len_bytes, tail) = rest.split_at_checked(num_octets)?;
        if len_bytes.first().copied() == Some(0) {
            return None;
        }
        let mut len: usize = 0;
        for &b in len_bytes {
            len = len.checked_shl(8)?.checked_add(usize::from(b))?;
        }
        if len < 0x80 {
            return None;
        }
        (len, tail)
    };
    Some(after_len.get(..len).unwrap_or(after_len))
}

/// Returns true if `der` looks like an ASN.1 DER private key container (PKCS#8 v0/v1
/// `PrivateKeyInfo`, RFC 5915 SEC1 `ECPrivateKey`, or RFC 5958 `EncryptedPrivateKeyInfo`),
/// even when trailing bytes or inner fields are malformed. Used to refuse silent fallback to
/// raw 32-byte Ed25519 seed slicing.
pub fn looks_like_der_private_key(der: &[u8]) -> bool {
    if p384::pkcs8::PrivateKeyInfoRef::try_from(der).is_ok() {
        return true;
    }
    let Some(body) = read_der_sequence_body_relaxed(der) else {
        return false;
    };
    // PKCS#8 v0/v1: SEQUENCE { INTEGER(0|1), SEQUENCE { OID, ... }, ... }
    // RFC 5915 SEC1: SEQUENCE { INTEGER(1), OCTET STRING, ... }
    if let Ok((version, after_ver)) = read_der_tlv(body, 0x02)
        && (version == [0x00] || version == [0x01])
    {
        if let Ok((alg_id, _)) = read_der_tlv(after_ver, 0x30)
            && read_der_tlv(alg_id, 0x06).is_ok()
        {
            return true;
        }
        if version == [0x01] && read_der_tlv(after_ver, 0x04).is_ok() {
            return true;
        }
    }
    // RFC 5958 EncryptedPrivateKeyInfo: SEQUENCE { SEQUENCE { OID, ... }, OCTET STRING }
    if let Ok((alg_id, after_alg)) = read_der_tlv(body, 0x30)
        && read_der_tlv(alg_id, 0x06).is_ok()
        && read_der_tlv(after_alg, 0x04).is_ok()
    {
        return true;
    }
    false
}

/// Returns true if `der` is a PKCS#8 `PrivateKeyInfo` whose OID is another NIST ML-DSA parameter set
/// (e.g. ML-DSA-44 `...03 11`, ML-DSA-87 `...03 13`, or HashML-DSA) rather than ML-DSA-65 (`...03 12`).
pub fn is_non_65_ml_dsa_pkcs8_der(der: &[u8]) -> bool {
    let Some(oid) = extract_pkcs8_oid(der) else {
        return false;
    };
    is_unsupported_ml_dsa_oid(oid)
}

/// Parse an RFC 9881 PKCS#8 `PrivateKeyInfo` DER for ML-DSA-65 (OID `2.16.840.1.101.3.4.3.18`).
///
/// Accepts all three RFC 9881 `ML-DSA-65-PrivateKey` encodings (`seed`, `both`, and `expandedKey`),
/// plus OpenSSL/draft raw 32-byte seed inside `privateKey`. For `both`, expands the seed and
/// verifies it matches the embedded 4032-byte expanded secret key.
pub fn parse_ml_dsa_65_pkcs8_der(der: &[u8]) -> Result<MlDsa65SecretMaterial> {
    let (pki_body, trailing) = read_der_tlv(der, 0x30)?;
    if !trailing.is_empty() {
        return Err(anyhow!("Trailing bytes after PKCS#8 PrivateKeyInfo"));
    }
    let (version, after_ver) = read_der_tlv(pki_body, 0x02)?;
    if version != [0x00] && version != [0x01] {
        return Err(anyhow!("Unsupported PKCS#8 version"));
    }
    let (alg_id, after_alg) = read_der_tlv(after_ver, 0x30)?;
    let (oid, alg_params) = read_der_tlv(alg_id, 0x06)?;
    if oid != ML_DSA_65_OID_BYTES {
        if is_unsupported_ml_dsa_oid(oid) {
            return Err(anyhow!(
                "Unsupported ML-DSA parameter set in PKCS#8 (only ML-DSA-65 is supported)"
            ));
        }
        return Err(anyhow!("PKCS#8 OID is not ML-DSA-65"));
    }
    if !alg_params.is_empty() {
        return Err(anyhow!(
            "ML-DSA-65 AlgorithmIdentifier must have absent parameters"
        ));
    }
    let (inner, mut optional_tail) = read_der_tlv(after_alg, 0x04)?;
    let mut opt_public_key_raw: Option<&[u8]> = None;
    if !optional_tail.is_empty() {
        if optional_tail.first() == Some(&0xA0) {
            let (_, rest) = read_der_tlv(optional_tail, 0xA0)?;
            optional_tail = rest;
        }
        if !optional_tail.is_empty() {
            if version == [0x01] && optional_tail.first() == Some(&0x81) {
                let (bits, rest) = read_der_tlv(optional_tail, 0x81)?;
                let Some((&0x00, pk_bytes)) = bits.split_first() else {
                    return Err(anyhow!(
                        "Invalid PKCS#8 publicKey BIT STRING unused-bits byte"
                    ));
                };
                if pk_bytes.len() != ML_DSA_65_RAW_PK_LEN {
                    return Err(anyhow!(
                        "Invalid ML-DSA-65 PKCS#8 publicKey length: expected {ML_DSA_65_RAW_PK_LEN} bytes, got {}",
                        pk_bytes.len()
                    ));
                }
                opt_public_key_raw = Some(pk_bytes);
                optional_tail = rest;
            }
            if !optional_tail.is_empty() {
                return Err(anyhow!(
                    "Unexpected trailing fields in PKCS#8 PrivateKeyInfo"
                ));
            }
        }
    }

    let mat = if inner.len() == ML_DSA_65_SEED_LEN {
        // 1. Raw 32-byte seed directly in privateKey OCTET STRING
        let seed: [u8; ML_DSA_65_SEED_LEN] = inner
            .try_into()
            .map_err(|_| anyhow!("Invalid ML-DSA-65 seed length"))?;
        MlDsa65SecretMaterial::Seed(Zeroizing::new(seed))
    } else if inner.len() == ML_DSA_65_RAW_SK_LEN {
        // 2. Raw 4032-byte expanded secret key directly in privateKey OCTET STRING
        let expanded: [u8; ML_DSA_65_RAW_SK_LEN] = inner
            .try_into()
            .map_err(|_| anyhow!("Invalid ML-DSA-65 expanded key length"))?;
        let _ = ml_dsa_65::PrivateKey::try_from_bytes(expanded)
            .map_err(|e| anyhow!("Invalid ML-DSA-65 expanded key: {e}"))?;
        MlDsa65SecretMaterial::Expanded(Box::new(Zeroizing::new(expanded)))
    } else {
        // 3. RFC 9881 CHOICE inside privateKey OCTET STRING
        match inner.first().copied() {
            // [0] IMPLICIT OCTET STRING (SIZE (32)) — canonical RFC 9881 seed
            Some(0x80) => {
                let (seed_bytes, rem) = read_der_tlv(inner, 0x80)?;
                if !rem.is_empty() || seed_bytes.len() != ML_DSA_65_SEED_LEN {
                    return Err(anyhow!("Invalid RFC 9881 ML-DSA-65 seed encoding"));
                }
                let seed: [u8; ML_DSA_65_SEED_LEN] = seed_bytes
                    .try_into()
                    .map_err(|_| anyhow!("Invalid ML-DSA-65 seed length"))?;
                MlDsa65SecretMaterial::Seed(Zeroizing::new(seed))
            }
            // OCTET STRING (SIZE (32)) or OCTET STRING (SIZE (4032))
            Some(0x04) => {
                let (val, rem) = read_der_tlv(inner, 0x04)?;
                if !rem.is_empty() {
                    return Err(anyhow!("Trailing bytes inside ML-DSA-65 privateKey"));
                }
                if val.len() == ML_DSA_65_SEED_LEN {
                    let seed: [u8; ML_DSA_65_SEED_LEN] = val
                        .try_into()
                        .map_err(|_| anyhow!("Invalid ML-DSA-65 seed length"))?;
                    MlDsa65SecretMaterial::Seed(Zeroizing::new(seed))
                } else if val.len() == ML_DSA_65_RAW_SK_LEN {
                    let expanded: [u8; ML_DSA_65_RAW_SK_LEN] = val
                        .try_into()
                        .map_err(|_| anyhow!("Invalid ML-DSA-65 expanded key length"))?;
                    let _ = ml_dsa_65::PrivateKey::try_from_bytes(expanded)
                        .map_err(|e| anyhow!("Invalid ML-DSA-65 expanded key: {e}"))?;
                    MlDsa65SecretMaterial::Expanded(Box::new(Zeroizing::new(expanded)))
                } else {
                    return Err(anyhow!(
                        "Invalid ML-DSA-65 privateKey OCTET STRING length: {}",
                        val.len()
                    ));
                }
            }
            // SEQUENCE { seed OCTET STRING (32), expandedKey OCTET STRING (4032) } — RFC 9881 `both`
            Some(0x30) => {
                let (seq_body, rem) = read_der_tlv(inner, 0x30)?;
                if !rem.is_empty() {
                    return Err(anyhow!(
                        "Trailing bytes after RFC 9881 ML-DSA-65 both SEQUENCE"
                    ));
                }
                let (seed_bytes, after_seed) = read_der_tlv(seq_body, 0x04)?;
                let (expanded_bytes, seq_rem) = read_der_tlv(after_seed, 0x04)?;
                if !seq_rem.is_empty()
                    || seed_bytes.len() != ML_DSA_65_SEED_LEN
                    || expanded_bytes.len() != ML_DSA_65_RAW_SK_LEN
                {
                    return Err(anyhow!("Invalid RFC 9881 ML-DSA-65 both encoding"));
                }
                let seed: [u8; ML_DSA_65_SEED_LEN] = seed_bytes
                    .try_into()
                    .map_err(|_| anyhow!("Invalid ML-DSA-65 seed length"))?;
                let (_pk, sk) = ml_dsa_65::KG::keygen_from_seed(&seed);
                let derived = Zeroizing::new(sk.into_bytes());
                if derived.as_slice() != expanded_bytes {
                    return Err(anyhow!(
                        "RFC 9881 ML-DSA-65 PKCS#8 seed does not match embedded expandedKey"
                    ));
                }
                MlDsa65SecretMaterial::Seed(Zeroizing::new(seed))
            }
            _ => return Err(anyhow!("Unrecognized ML-DSA-65 PKCS#8 privateKey encoding")),
        }
    };

    if let Some(expected_pk) = opt_public_key_raw {
        let (derived_pub, _) = mat.expand()?;
        if derived_pub.ml_dsa_65_raw_bytes().map(|b| b.as_slice()) != Some(expected_pk) {
            return Err(anyhow!(
                "ML-DSA-65 PKCS#8 publicKey does not match secret key"
            ));
        }
    }

    Ok(mat)
}

/// Parse a `-----BEGIN PRIVATE KEY-----` PEM containing an RFC 9881 ML-DSA-65 PKCS#8 key.
pub fn parse_ml_dsa_65_pkcs8_pem(pem_text: &str) -> Result<MlDsa65SecretMaterial> {
    const BEGIN: &str = "-----BEGIN PRIVATE KEY-----";
    const END: &str = "-----END PRIVATE KEY-----";
    let trimmed = pem_text.trim();
    let after_begin = trimmed
        .strip_prefix(BEGIN)
        .ok_or_else(|| anyhow!("Not a PKCS#8 PRIVATE KEY PEM"))?;
    let body = after_begin
        .strip_suffix(END)
        .ok_or_else(|| anyhow!("Missing PKCS#8 PRIVATE KEY PEM footer"))?;
    let mut b64 = Zeroizing::new(String::with_capacity(body.len()));
    for ch in body.chars() {
        if !ch.is_ascii_whitespace() {
            b64.push(ch);
        }
    }
    let der = Zeroizing::new(
        BASE64
            .decode(b64.as_bytes())
            .map_err(|e| anyhow!("Invalid base64 in PKCS#8 PEM: {e}"))?,
    );
    parse_ml_dsa_65_pkcs8_der(&der)
}

/// Verify a message signature against a canonical payload (Ed25519 convenience wrapper)
pub fn verify_canonical(
    public_key_bytes: &[u8; 32],
    canonical: &[u8],
    signature_b64: &str,
    signing_scheme: &str,
) -> Result<()> {
    let key = PartyPublicKey::Ed25519(*public_key_bytes);
    verify_canonical_key(&key, canonical, signature_b64, signing_scheme)
}

/// Verify a message signature against a canonical payload for any supported [`PartyPublicKey`].
pub fn verify_canonical_key(
    public_key: &PartyPublicKey,
    canonical: &[u8],
    signature_b64: &str,
    signing_scheme: &str,
) -> Result<()> {
    match (public_key, signing_scheme) {
        (PartyPublicKey::Ed25519(pk_bytes), SIGNING_SCHEME) => {
            let hash = Sha256::digest(canonical);
            let verifying_key = VerifyingKey::from_bytes(pk_bytes)
                .map_err(|e| anyhow!("Invalid public key: {e}"))?;
            let sig_bytes = BASE64
                .decode(signature_b64)
                .map_err(|e| anyhow!("Invalid signature base64: {e}"))?;
            if sig_bytes.len() != 64 {
                return Err(anyhow!(
                    "Invalid signature length: expected 64 bytes, got {}",
                    sig_bytes.len()
                ));
            }
            let sig_array: [u8; 64] = sig_bytes
                .try_into()
                .map_err(|_| anyhow!("Failed to convert signature to array"))?;
            let signature = Signature::from_bytes(&sig_array);
            verifying_key
                .verify(&hash, &signature)
                .map_err(|_| anyhow!("Message signature verification failed"))
        }
        (PartyPublicKey::EcP384(spki), SIGNING_SCHEME_ECDSA_P384) => {
            let hash = Sha256::digest(canonical);
            verify_p384_der_over_bytes(spki, &hash, signature_b64)
                .map_err(|e| anyhow!("Message signature verification failed: {e}"))
        }
        (PartyPublicKey::MlDsa65(spki), SIGNING_SCHEME_ML_DSA_65) => {
            let hash = Sha256::digest(canonical);
            verify_ml_dsa_65_over_bytes(spki, &hash, signature_b64)
                .map_err(|e| anyhow!("Message signature verification failed: {e}"))
        }
        (key, scheme) => Err(anyhow!(
            "Unsupported signing scheme '{scheme}' for key spec '{}' (expected '{}')",
            key.key_spec().as_str(),
            key.key_spec().signing_scheme()
        )),
    }
}

/// Verify a Canton hash signature (prepared transaction hash or onboarding multihash) over `hash_bytes`:
/// 64-byte PureEdDSA for Ed25519, ASN.1 DER `SHA384withECDSA` for P-384, or 3309-byte Pure FIPS 204
/// ML-DSA-65 (`ctx = ""`) for ML-DSA-65.
pub fn verify_canton_hash_signature(
    public_key: &PartyPublicKey,
    hash_bytes: &[u8],
    signature_b64: &str,
) -> Result<()> {
    match public_key {
        PartyPublicKey::Ed25519(pk_bytes) => {
            let verifying_key = VerifyingKey::from_bytes(pk_bytes)
                .map_err(|e| anyhow!("Invalid Ed25519 public key: {e}"))?;
            let sig_bytes = BASE64
                .decode(signature_b64)
                .map_err(|e| anyhow!("Invalid signature base64: {e}"))?;
            let sig_array: [u8; 64] = sig_bytes.try_into().map_err(|v: Vec<u8>| {
                anyhow!(
                    "Invalid Ed25519 signature length: expected 64 bytes, got {}",
                    v.len()
                )
            })?;
            let signature = Signature::from_bytes(&sig_array);
            verifying_key
                .verify(hash_bytes, &signature)
                .map_err(|_| anyhow!("Ed25519 hash signature verification failed"))
        }
        PartyPublicKey::EcP384(spki) => verify_p384_der_over_bytes(spki, hash_bytes, signature_b64),
        PartyPublicKey::MlDsa65(spki) => {
            verify_ml_dsa_65_over_bytes(spki, hash_bytes, signature_b64)
        }
    }
}

fn verify_ml_dsa_65_over_bytes(
    spki: &[u8; ML_DSA_65_SPKI_LEN],
    message: &[u8],
    signature_b64: &str,
) -> Result<()> {
    let raw_slice = spki
        .get(ML_DSA_65_SPKI_PREFIX.len()..)
        .ok_or_else(|| anyhow!("Invalid ML-DSA-65 SPKI"))?;
    let raw_pk: [u8; ML_DSA_65_RAW_PK_LEN] = raw_slice
        .try_into()
        .map_err(|_| anyhow!("Invalid ML-DSA-65 raw public key length"))?;
    let pk = ml_dsa_65::PublicKey::try_from_bytes(raw_pk)
        .map_err(|e| anyhow!("Invalid ML-DSA-65 public key: {e}"))?;
    let sig_bytes = BASE64
        .decode(signature_b64)
        .map_err(|e| anyhow!("Invalid ML-DSA-65 signature base64: {e}"))?;
    let sig_array: [u8; ML_DSA_65_SIGNATURE_LEN] = sig_bytes.try_into().map_err(|v: Vec<u8>| {
        anyhow!(
            "Invalid ML-DSA-65 signature length: expected {ML_DSA_65_SIGNATURE_LEN} bytes, got {}",
            v.len()
        )
    })?;
    if !pk.verify(message, &sig_array, &[]) {
        return Err(anyhow!("ML-DSA-65 signature verification failed"));
    }
    Ok(())
}

fn verify_p384_der_over_bytes(
    spki: &[u8; P384_SPKI_LEN],
    message: &[u8],
    signature_b64: &str,
) -> Result<()> {
    let public = p384::PublicKey::from_public_key_der(spki)
        .map_err(|e| anyhow!("Invalid P-384 public key: {e}"))?;
    let verifying_key = p384::ecdsa::VerifyingKey::from(public);
    let sig_bytes = BASE64
        .decode(signature_b64)
        .map_err(|e| anyhow!("Invalid P-384 signature base64: {e}"))?;
    if !(MIN_P384_DER_SIGNATURE..=MAX_P384_DER_SIGNATURE).contains(&sig_bytes.len()) {
        return Err(anyhow!(
            "Invalid P-384 DER signature length: got {} bytes",
            sig_bytes.len()
        ));
    }
    let signature = p384::ecdsa::Signature::from_der(&sig_bytes)
        .map_err(|e| anyhow!("Invalid P-384 DER signature: {e}"))?;
    verifying_key
        .verify(message, &signature)
        .map_err(|_| anyhow!("ECDSA P-384 signature verification failed"))
}

/// Parse a base64url-encoded Ed25519 public key to 32 bytes (legacy Ed25519 callers)
pub fn parse_public_key(public_key_b64url: &str) -> Result<[u8; 32]> {
    let bytes = URL_SAFE_NO_PAD
        .decode(public_key_b64url)
        .map_err(|e| anyhow!("Invalid public key base64url: {}", e))?;

    bytes.try_into().map_err(|b: Vec<u8>| {
        anyhow!(
            "Invalid public key length: expected 32 bytes, got {}",
            b.len()
        )
    })
}

/// Parse a base64url-encoded public key (32-byte Ed25519 or 120-byte P-384 DER SPKI).
pub fn parse_party_public_key(public_key_b64url: &str) -> Result<PartyPublicKey> {
    PartyPublicKey::from_base64url(public_key_b64url)
}

// ============================================================================
// Canonical payload builders — PrepareTransactionRequest
// ============================================================================

/// Canonical payload for PrepareTransactionRequest.
///
/// The `params_canonical` is built by the caller using one of the
/// `canonical_params_*` functions below.
pub fn canonical_prepare_request(operation: i32, params_canonical: &str) -> Vec<u8> {
    format!(
        "msg_type=PrepareTransactionRequest\noperation={}\n{}",
        operation, params_canonical
    )
    .into_bytes()
}

pub fn canonical_params_pay_fee(proposal_id: &str, fee_type: &str) -> String {
    format!(
        "param_type=PayFee\nproposal_id={}\nfee_type={}\n",
        proposal_id, fee_type
    )
}

pub fn canonical_params_propose_dvp(proposal_id: &str) -> String {
    format!("param_type=ProposeDvp\nproposal_id={}\n", proposal_id)
}

pub fn canonical_params_accept_dvp(proposal_id: &str, dvp_proposal_cid: &str) -> String {
    format!(
        "param_type=AcceptDvp\nproposal_id={}\ndvp_proposal_cid={}\n",
        proposal_id, dvp_proposal_cid
    )
}

pub fn canonical_params_allocate(proposal_id: &str, dvp_cid: &str) -> String {
    format!(
        "param_type=Allocate\nproposal_id={}\ndvp_cid={}\n",
        proposal_id, dvp_cid
    )
}

pub fn canonical_params_cancel_dvp_proposal(dvp_proposal_cid: &str) -> String {
    format!(
        "param_type=CancelDvpProposal\ndvp_proposal_cid={}\n",
        dvp_proposal_cid
    )
}

pub fn canonical_params_reject_dvp_proposal(dvp_proposal_cid: &str, reason: &str) -> String {
    format!(
        "param_type=RejectDvpProposal\ndvp_proposal_cid={}\nreason={}\n",
        dvp_proposal_cid, reason
    )
}

pub fn canonical_params_transfer_cc(
    receiver_party: &str,
    amount: &str,
    description: Option<&str>,
    command_id: &str,
    settlement_proposal_id: Option<&str>,
) -> String {
    let mut s = format!(
        "param_type=TransferCc\nreceiver_party={}\namount={}\n",
        receiver_party, amount
    );
    if let Some(d) = description {
        s.push_str(&format!("description={}\n", d));
    }
    s.push_str(&format!("command_id={}\n", command_id));
    if let Some(sid) = settlement_proposal_id {
        s.push_str(&format!("settlement_proposal_id={}\n", sid));
    }
    s
}

pub fn canonical_params_prepay_traffic(
    amount: &str,
    description: Option<&str>,
    command_id: &str,
) -> String {
    let mut s = format!("param_type=PrepayTraffic\namount={}\n", amount);
    if let Some(d) = description {
        s.push_str(&format!("description={}\n", d));
    }
    s.push_str(&format!("command_id={}\n", command_id));
    s
}

pub fn canonical_params_request_preapproval(instrument_admin: &str) -> String {
    format!("param_type=RequestPreapproval\ninstrument_admin={}\n", instrument_admin)
}

pub fn canonical_params_request_recurring_prepaid(
    app_party: &str,
    amount: &str,
    locked_amount: &str,
    lock_days: u32,
    description: Option<&str>,
    reference: Option<&str>,
) -> String {
    let mut s = format!(
        "param_type=RequestRecurringPrepaid\napp_party={}\namount={}\nlocked_amount={}\nlock_days={}\n",
        app_party, amount, locked_amount, lock_days
    );
    if let Some(d) = description {
        s.push_str(&format!("description={}\n", d));
    }
    if let Some(r) = reference {
        s.push_str(&format!("reference={}\n", r));
    }
    s
}

pub fn canonical_params_request_recurring_payasyougo(
    app_party: &str,
    amount: &str,
    description: Option<&str>,
    reference: Option<&str>,
) -> String {
    let mut s = format!(
        "param_type=RequestRecurringPayasyougo\napp_party={}\namount={}\n",
        app_party, amount
    );
    if let Some(d) = description {
        s.push_str(&format!("description={}\n", d));
    }
    if let Some(r) = reference {
        s.push_str(&format!("reference={}\n", r));
    }
    s
}

pub fn canonical_params_request_user_service(
    reference_id: Option<&str>,
    party_name: Option<&str>,
) -> String {
    let mut s = "param_type=RequestUserService\n".to_string();
    if let Some(r) = reference_id {
        s.push_str(&format!("reference_id={}\n", r));
    }
    if let Some(p) = party_name {
        s.push_str(&format!("party_name={}\n", p));
    }
    s
}

pub fn canonical_params_transfer_cip56(
    instrument_id: &str,
    instrument_admin: &str,
    receiver_party: &str,
    amount: &str,
    reference: Option<&str>,
    input_holding_cids: &[String],
    max_input_holdings: Option<u32>,
) -> String {
    canonical_params_transfer_cip56_with_direct_only(
        instrument_id,
        instrument_admin,
        receiver_party,
        amount,
        reference,
        input_holding_cids,
        max_input_holdings,
        false,
    )
}

/// As `canonical_params_transfer_cip56`, plus a `direct_only=true` line only when set,
/// so requests without the flag keep a byte-identical canonical.
#[allow(clippy::too_many_arguments)]
pub fn canonical_params_transfer_cip56_with_direct_only(
    instrument_id: &str,
    instrument_admin: &str,
    receiver_party: &str,
    amount: &str,
    reference: Option<&str>,
    input_holding_cids: &[String],
    max_input_holdings: Option<u32>,
    direct_only: bool,
) -> String {
    let mut s = format!(
        "param_type=TransferCip56\ninstrument_id={}\ninstrument_admin={}\nreceiver_party={}\namount={}\n",
        instrument_id, instrument_admin, receiver_party, amount
    );
    if let Some(r) = reference {
        s.push_str(&format!("reference={}\n", r));
    }
    // Appended only when explicit input cids are supplied, so legacy auto-select
    // transfers (empty) keep a byte-identical canonical string across a rolling
    // agent/ledger-service deploy. When present, the server re-derivation must
    // append it identically (see ledger-service server canonical path).
    if !input_holding_cids.is_empty() {
        s.push_str(&format!("input_holding_cids={}\n", input_holding_cids.join(",")));
    }
    // Same append-only rule: absent unless the caller set a cap.
    if let Some(n) = max_input_holdings {
        s.push_str(&format!("max_input_holdings={}\n", n));
    }
    if direct_only {
        s.push_str("direct_only=true\n");
    }
    s
}

pub fn canonical_params_accept_cip56(contract_id: &str) -> String {
    format!("param_type=AcceptCip56\ncontract_id={}\n", contract_id)
}

pub fn canonical_params_split_cc(output_amounts: &[String]) -> String {
    format!(
        "param_type=SplitCc\noutput_amounts={}\n",
        output_amounts.join(",")
    )
}

pub fn canonical_params_execute_multicall(op_count: usize) -> String {
    format!(
        "param_type=ExecuteMultiCall\nop_count={}\n",
        op_count
    )
}

pub fn canonical_params_lock_holdings(lock_service_cid: &str, amount: &str, context: &str) -> String {
    format!(
        "param_type=LockHoldings\nlock_service_cid={}\namount={}\ncontext={}\n",
        lock_service_cid, amount, context
    )
}

pub fn canonical_params_process_lock_unlock_requests(lock_controller_cid: &str, request_count: usize) -> String {
    format!(
        "param_type=ProcessLockUnlockRequests\nlock_controller_cid={}\nrequest_count={}\n",
        lock_controller_cid, request_count
    )
}

pub fn canonical_params_resize_lock(lock_controller_cid: &str, new_amount: &str) -> String {
    format!(
        "param_type=ResizeLock\nlock_controller_cid={}\nnew_amount={}\n",
        lock_controller_cid, new_amount
    )
}

pub fn canonical_params_terminate_lock(lock_controller_cid: &str) -> String {
    format!(
        "param_type=TerminateLock\nlock_controller_cid={}\n",
        lock_controller_cid
    )
}

pub fn canonical_params_faucet(token_name: &str, token_admin: &str, ticket: &str, dry_run: bool) -> String {
    format!(
        "param_type=Faucet\ntoken_name={}\ntoken_admin={}\nticket={}\ndry_run={}\n",
        token_name, token_admin, ticket, dry_run
    )
}

// ============================================================================
// Canonical payload builders — USDCx bridge (BridgeUserAgreement operations)
//
// Every field is covered. Values are interpolated without escaping, so each
// one is refused when it holds a line break (it could forge extra lines), and
// list elements also when they hold the list separator.
// ============================================================================

/// `value`, unless it holds a line break.
fn usdcx_value<'a>(key: &str, value: &'a str) -> Result<&'a str> {
    if value.contains(['\n', '\r']) {
        return Err(anyhow!("{key} must not contain a line break"));
    }
    Ok(value)
}

pub fn canonical_params_usdcx_request_agreement(
    pre_approval: bool,
    request_id: &str,
) -> Result<String> {
    Ok(format!(
        "param_type=UsdcxRequestAgreement\npre_approval={}\nrequest_id={}\n",
        pre_approval,
        usdcx_value("request_id", request_id)?
    ))
}

pub fn canonical_params_usdcx_mint(deposit_attestation_cid: &str) -> Result<String> {
    Ok(format!(
        "param_type=UsdcxMint\ndeposit_attestation_cid={}\n",
        usdcx_value("deposit_attestation_cid", deposit_attestation_cid)?
    ))
}

pub fn canonical_params_usdcx_burn(
    amount: &str,
    destination_recipient: &str,
    request_id: &str,
    input_holding_cids: &[String],
    max_input_holdings: Option<u32>,
) -> Result<String> {
    let mut s = format!(
        "param_type=UsdcxBurn\namount={}\ndestination_recipient={}\nrequest_id={}\n",
        usdcx_value("amount", amount)?,
        usdcx_value("destination_recipient", destination_recipient)?,
        usdcx_value("request_id", request_id)?
    );
    // Appended only when set, like the CIP-56 transfer's.
    if !input_holding_cids.is_empty() {
        for cid in input_holding_cids {
            usdcx_value("input_holding_cids", cid)?;
            if cid.is_empty() || cid.contains(',') {
                return Err(anyhow!(
                    "input_holding_cids must be non-empty and must not contain ','"
                ));
            }
        }
        s.push_str(&format!("input_holding_cids={}\n", input_holding_cids.join(",")));
    }
    if let Some(n) = max_input_holdings {
        s.push_str(&format!("max_input_holdings={}\n", n));
    }
    Ok(s)
}

pub fn canonical_params_usdcx_reclaim_holding(
    revoked_withdraw_attestation_cid: &str,
) -> Result<String> {
    Ok(format!(
        "param_type=UsdcxReclaimHolding\nrevoked_withdraw_attestation_cid={}\n",
        usdcx_value("revoked_withdraw_attestation_cid", revoked_withdraw_attestation_cid)?
    ))
}

pub fn canonical_params_usdcx_update_pre_approval(pre_approval: bool) -> Result<String> {
    Ok(format!(
        "param_type=UsdcxUpdatePreApproval\npre_approval={}\n",
        pre_approval
    ))
}

pub fn canonical_params_usdcx_terminate_agreement(reason: &str) -> Result<String> {
    Ok(format!(
        "param_type=UsdcxTerminateAgreement\nreason={}\n",
        usdcx_value("reason", reason)?
    ))
}

// ============================================================================
// Canonical payload builders — RFQ V2 (AtomicDVP), PrepareAtomicTransactionRequest
//
// V2 operation identity is the params oneof ARM (the v1 TransactionOperation
// enum is not used), so the wrapper carries the param_type-bearing params
// canonical directly. Disclosure blobs are deliberately EXCLUDED from the
// canonicals: blob <-> contract-id integrity is enforced by Canton at exercise
// time; only the cids are covered.
// ============================================================================

/// Canonical payload for PrepareAtomicTransactionRequest.
pub fn canonical_prepare_atomic_request(params_canonical: &str) -> Vec<u8> {
    format!(
        "msg_type=PrepareAtomicTransactionRequest\n{}",
        params_canonical
    )
    .into_bytes()
}

/// One SIGNED LP-required fee as it rides the settle request canonical
/// (mirrors the rfqv2 `AtomicFeeSpec` / the v4 canonical fee block —
/// design §14 D18/D21).
pub struct AtomicLpFee<'a> {
    pub receiver: &'a str,
    pub instrument_admin: &'a str,
    pub instrument_id: &'a str,
    /// canonical DAML-show decimal string
    pub amount: &'a str,
}

#[allow(clippy::too_many_arguments)]
pub fn canonical_params_atomic_dvp_settle(
    venue_cid: &str,
    quote_id: &str,
    ticket_id: &str,
    user: &str,
    side: &str,
    base_amount: &str,
    quote_amount: &str,
    created_at_micros: i64,
    valid_until_micros: i64,
    quote_signature_der_hex: &str,
    ticket_cid: Option<&str>,
    lp_input_holding_cids: &[String],
    user_input_holding_cids: &[String],
    lp_fees: &[AtomicLpFee<'_>],
) -> String {
    let mut s = format!(
        "param_type=AtomicDvpSettle\nvenue_cid={}\nquote_id={}\nticket_id={}\nuser={}\nside={}\nbase_amount={}\nquote_amount={}\ncreated_at_micros={}\nvalid_until_micros={}\nquote_signature={}\n",
        venue_cid,
        quote_id,
        ticket_id,
        user,
        side,
        base_amount,
        quote_amount,
        created_at_micros,
        valid_until_micros,
        quote_signature_der_hex
    );
    if let Some(t) = ticket_cid {
        s.push_str(&format!("ticket_cid={}\n", t));
    }
    s.push_str(&format!("lp_input_holding_cids={}\n", lp_input_holding_cids.join(",")));
    s.push_str(&format!("user_input_holding_cids={}\n", user_input_holding_cids.join(",")));
    // Fee block, mirroring the v4 canonical-message layout; omitted entirely
    // when there are no fees (byte-compat with fee-less settles — design §14 D21).
    if !lp_fees.is_empty() {
        s.push_str(&format!("fee_count={}\n", lp_fees.len()));
        for (i, f) in lp_fees.iter().enumerate() {
            s.push_str(&format!("fee_{}_receiver={}\n", i, f.receiver));
            s.push_str(&format!("fee_{}_admin={}\n", i, f.instrument_admin));
            s.push_str(&format!("fee_{}_id={}\n", i, f.instrument_id));
            s.push_str(&format!("fee_{}_amount={}\n", i, f.amount));
        }
    }
    s
}

pub fn canonical_params_issue_tickets(ticket_ids: &[String]) -> String {
    format!(
        "param_type=IssueTickets\nticket_ids={}\n",
        ticket_ids.join(",")
    )
}

pub fn canonical_params_split_holdings(
    instrument_id: &str,
    instrument_admin: &str,
    splits: &[(String, u32)],
    input_holding_cids: &[String],
) -> String {
    let splits_joined = splits
        .iter()
        .map(|(amount, count)| format!("{}x{}", amount, count))
        .collect::<Vec<_>>()
        .join(",");
    format!(
        "param_type=SplitHoldings\ninstrument_id={}\ninstrument_admin={}\nsplits={}\ninput_holding_cids={}\n",
        instrument_id,
        instrument_admin,
        splits_joined,
        input_holding_cids.join(",")
    )
}

pub fn canonical_params_create_atomic_dvp_venue(
    pair_name: &str,
    base_instrument_id: &str,
    base_instrument_admin: &str,
    quote_instrument_id: &str,
    quote_instrument_admin: &str,
    quote_public_key_spki_hex: &str,
) -> String {
    // atomic-dvp-v2: the venue's provider is fixed by the AtomicDVPService
    // singleton — no operator_party line (design §13 D11).
    format!(
        "param_type=CreateAtomicDvpVenue\npair_name={}\nbase_instrument_id={}\nbase_instrument_admin={}\nquote_instrument_id={}\nquote_instrument_admin={}\nquote_public_key={}\n",
        pair_name,
        base_instrument_id,
        base_instrument_admin,
        quote_instrument_id,
        quote_instrument_admin,
        quote_public_key_spki_hex
    )
}

pub fn canonical_params_update_venue_key(venue_cid: &str, new_quote_public_key_spki_hex: &str) -> String {
    format!(
        "param_type=UpdateVenueKey\nvenue_cid={}\nnew_quote_public_key={}\n",
        venue_cid, new_quote_public_key_spki_hex
    )
}

pub fn canonical_params_retire_venue(venue_cid: &str) -> String {
    format!("param_type=RetireVenue\nvenue_cid={}\n", venue_cid)
}

pub fn canonical_params_cancel_tickets(ticket_cids: &[String]) -> String {
    format!(
        "param_type=CancelTickets\nticket_cids={}\n",
        ticket_cids.join(",")
    )
}

// ============================================================================
// Canonical payload builders — Onboarding RPCs
//
// Used by RegisterAgent, GetOnboardingStatus, and SubmitOnboardingSignature.
// These are standalone messages (not PrepareTransactionRequest), so they use
// their own msg_type and include public_key as the caller identity.
// ============================================================================

/// Canonical payload for RegisterAgent request.
pub fn canonical_register_agent(public_key: &str, invite_code: Option<&str>) -> Vec<u8> {
    let mut s = format!(
        "msg_type=RegisterAgent\npublic_key={}\n",
        public_key
    );
    if let Some(code) = invite_code {
        s.push_str(&format!("invite_code={}\n", code));
    }
    s.into_bytes()
}

/// Canonical payload for GetOnboardingStatus request.
pub fn canonical_get_onboarding_status(public_key: &str) -> Vec<u8> {
    format!(
        "msg_type=GetOnboardingStatus\npublic_key={}\n",
        public_key
    )
    .into_bytes()
}

/// Canonical payload for SubmitOnboardingSignature request.
pub fn canonical_submit_onboarding_signature(
    public_key: &str,
    multihash_signature: &str,
) -> Vec<u8> {
    format!(
        "msg_type=SubmitOnboardingSignature\npublic_key={}\nmultihash_signature={}\n",
        public_key, multihash_signature
    )
    .into_bytes()
}

// ============================================================================
// Canonical payload builders — PreparePayFee / ExecutePayFee
//
// Off-chain processing-fee payment flow. The two-signature model mirrors
// PrepareTransactionResponse / ExecuteTransactionRequest:
//   - request_signature / response_signature covers the FULL canonical
//     (proposal_id, fee_type, fees_json).
//   - fees_signature / fees_authorization covers ONLY the fees_json (via
//     `canonical_fees_authorization`), kept independent so future Canton
//     payloads can ride alongside without entanglement.
// ============================================================================

pub fn canonical_prepare_pay_fee_request(proposal_id: &str, fee_type: &str) -> Vec<u8> {
    format!(
        "msg_type=PreparePayFeeRequest\nproposal_id={}\nfee_type={}\n",
        proposal_id, fee_type
    )
    .into_bytes()
}

pub fn canonical_prepare_pay_fee_response(
    proposal_id: &str,
    fee_type: &str,
    fees_json: &str,
    session_id: &str,
) -> Vec<u8> {
    format!(
        "msg_type=PreparePayFeeResponse\nproposal_id={}\nfee_type={}\nfees_json={}\nsession_id={}\n",
        proposal_id, fee_type, fees_json, session_id
    )
    .into_bytes()
}

pub fn canonical_execute_pay_fee_request(
    proposal_id: &str,
    fee_type: &str,
    fees_json: &str,
    session_id: &str,
) -> Vec<u8> {
    format!(
        "msg_type=ExecutePayFeeRequest\nproposal_id={}\nfee_type={}\nfees_json={}\nsession_id={}\n",
        proposal_id, fee_type, fees_json, session_id
    )
    .into_bytes()
}

pub fn canonical_execute_pay_fee_response(success: bool, error_message: Option<&str>) -> Vec<u8> {
    let mut s = format!(
        "msg_type=ExecutePayFeeResponse\nsuccess={}\n",
        success
    );
    if let Some(e) = error_message {
        s.push_str(&format!("error_message={}\n", e));
    }
    s.into_bytes()
}

// ============================================================================
// Canonical payload builders — Fees Authorization (context-bound)
//
// Independent from the Canton-prepared payload signature so they can be
// added without disturbing the multihash Canton verifies. Each
// authorization is bound to:
//   - the `party_id` it applies to (prevents cross-party signature reuse),
//   - a server-issued single-use session id (prevents replay; the server
//     consumes the session atomically at execute time, so a replayed
//     signature lands on a missing session and is rejected),
//   - the `fees_json` schedule (prevents schedule substitution),
//   - the operation context (transaction_id for tx fees; proposal_id +
//     fee_type for pay-fee).
//
// `canonical_tx_fees_authorization` covers `PrepareTransactionResponse.
// fees_signature` and `ExecuteTransactionRequest.fees_authorization`.
// `canonical_pay_fee_authorization` covers `PreparePayFeeResponse.
// fees_signature` and `ExecutePayFeeRequest.fees_authorization`.
// ============================================================================

/// Bind a tx-time fees signature to the party + the existing
/// `transaction_id` session. The session is server-issued, party-scoped,
/// and single-use — `SessionStore::take` consumes it on execute, so any
/// replayed signature lands on a missing session and is rejected.
pub fn canonical_tx_fees_authorization(
    party_id: &str,
    transaction_id: &str,
    fees_json: &str,
) -> Vec<u8> {
    format!(
        "msg_type=TxFeesAuthorization\nparty_id={}\ntransaction_id={}\nfees_json={}\n",
        party_id, transaction_id, fees_json,
    )
    .into_bytes()
}

/// Bind a pay-fee authorization to the party + a server-issued
/// `session_id` + the operation's contextual identifiers. Domain-separated
/// from `canonical_tx_fees_authorization` by `msg_type`.
pub fn canonical_pay_fee_authorization(
    party_id: &str,
    session_id: &str,
    proposal_id: &str,
    fee_type: &str,
    fees_json: &str,
) -> Vec<u8> {
    format!(
        "msg_type=PayFeeAuthorization\nparty_id={}\nsession_id={}\nproposal_id={}\nfee_type={}\nfees_json={}\n",
        party_id, session_id, proposal_id, fee_type, fees_json,
    )
    .into_bytes()
}

/// Bind an off-chain debit authorization to (party, nonce, source_kind,
/// external_id, fees_json). Domain-separated from the canton-tx and
/// pay-fee canonicals by `msg_type`. Replay across sources is prevented
/// by including `source_kind` + `external_id` in the canonical bytes
/// (a signature for `subscription:sub-1` will not verify against
/// `ai_agent:sub-1`).
pub fn canonical_off_chain_authorization(
    party_id: &str,
    nonce: &str,
    source_kind: &str,
    external_id: &str,
    fees_json: &str,
) -> Vec<u8> {
    format!(
        "msg_type=OffChainAuthorization\nparty_id={}\nnonce={}\nsource_kind={}\nexternal_id={}\nfees_json={}\n",
        party_id, nonce, source_kind, external_id, fees_json,
    )
    .into_bytes()
}

/// Persisted-row view used by [`verify_persisted_fee_authorization`] to
/// reconstruct the canonical and re-verify a stored signature offline.
/// Fields are owned `String`s so this can be built directly from a SeaORM
/// model or a JSON dump without lifetime gymnastics.
///
/// Maps 1:1 onto the columns of `prepaid_traffic_authorization`. Pre-046
/// rows have `nonce = ""` and are intentionally rejected by
/// `verify_persisted_fee_authorization` — they predate the binding-evidence
/// being persisted, so they cannot be reconstructed.
#[derive(Debug, Clone)]
pub struct PersistedFeeAuthorization {
    /// UUIDv7 from `SessionStore` — the value the canonical was bound to.
    pub nonce: String,
    /// Canonical discriminator: "TxFeesAuthorization" | "PayFeeAuthorization".
    pub msg_type: String,
    /// Pay-fee canonical inputs (proposal_id + fee_type). None for tx-time.
    pub context_json: Option<serde_json::Value>,
    pub party_id: String,
    pub fees_json: String,
    pub signature_b64: String,
    pub public_key_b64url: String,
    pub signing_scheme: String,
}

/// Reconstruct the canonical bytes from a persisted auth row and verify
/// the stored signature offline. Branches on `msg_type` to pick the right
/// `canonical_*` builder.
///
/// Returns `Err` if:
/// - `nonce` is empty (pre-046 historical row — refuses to certify what
///   it cannot reconstruct).
/// - `msg_type` is unknown.
/// - `msg_type == "PayFeeAuthorization"` but `context_json` is missing
///   the `proposal_id`/`fee_type` fields.
/// - The signature does not verify against the rebuilt canonical.
pub fn verify_persisted_fee_authorization(row: &PersistedFeeAuthorization) -> Result<()> {
    if row.nonce.is_empty() {
        return Err(anyhow!(
            "Cannot verify pre-046 auth row: `nonce` is empty (the binding evidence was not persisted)"
        ));
    }

    let canonical = match row.msg_type.as_str() {
        "TxFeesAuthorization" => {
            canonical_tx_fees_authorization(&row.party_id, &row.nonce, &row.fees_json)
        }
        "PayFeeAuthorization" => {
            let ctx = row.context_json.as_ref().ok_or_else(|| {
                anyhow!("PayFeeAuthorization row missing context_json (need proposal_id + fee_type)")
            })?;
            let proposal_id = ctx
                .get("proposal_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("context_json.proposal_id missing or not a string"))?;
            let fee_type = ctx
                .get("fee_type")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("context_json.fee_type missing or not a string"))?;
            canonical_pay_fee_authorization(
                &row.party_id,
                &row.nonce,
                proposal_id,
                fee_type,
                &row.fees_json,
            )
        }
        "OffChainAuthorization" => {
            let ctx = row.context_json.as_ref().ok_or_else(|| {
                anyhow!("OffChainAuthorization row missing context_json (need source_kind + external_id)")
            })?;
            let source_kind = ctx
                .get("source_kind")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("context_json.source_kind missing or not a string"))?;
            let external_id = ctx
                .get("external_id")
                .and_then(|v| v.as_str())
                .ok_or_else(|| anyhow!("context_json.external_id missing or not a string"))?;
            canonical_off_chain_authorization(
                &row.party_id,
                &row.nonce,
                source_kind,
                external_id,
                &row.fees_json,
            )
        }
        other => return Err(anyhow!("Unknown msg_type '{}'", other)),
    };

    if row.signing_scheme == SIGNING_SCHEME_COMPOSITE_P384_MLDSA65 {
        let Some((p384_str, mldsa_str)) = row.public_key_b64url.split_once(',') else {
            return Err(anyhow!(
                "Invalid composite public_key: expected '<p384>,<ml_dsa_65>'"
            ));
        };
        let p384_pk = parse_party_public_key(p384_str)
            .map_err(|e| anyhow!("Invalid composite P-384 public_key: {}", e))?;
        let mldsa_pk = parse_party_public_key(mldsa_str)
            .map_err(|e| anyhow!("Invalid composite ML-DSA-65 public_key: {}", e))?;
        let framed = BASE64
            .decode(&row.signature_b64)
            .map_err(|e| anyhow!("Invalid base64 composite signature: {}", e))?;
        return verify_composite_p384_mldsa65_canonical(&p384_pk, &mldsa_pk, &canonical, &framed);
    }

    let public_key = parse_party_public_key(&row.public_key_b64url)
        .map_err(|e| anyhow!("Invalid public_key: {}", e))?;

    verify_canonical_key(
        &public_key,
        &canonical,
        &row.signature_b64,
        &row.signing_scheme,
    )
}

/// Deterministic JSON serialization of a fee schedule so server and client
/// agree byte-for-byte on what gets signed. Sorted by `entry_type` (stable
/// for ties), no whitespace, decimal strings preserved verbatim.
///
/// Each entry is `{"type":"<entry_type>","desc":"<description>","amount":"<amount_cc>"}`.
/// Field names are deliberately short to keep the payload small; both sides
/// must use this exact serializer.
pub fn serialize_fees_canonical<I, F>(fees: I) -> String
where
    I: IntoIterator<Item = F>,
    F: AsCanonicalFee,
{
    let mut entries: Vec<(String, String, String)> = fees
        .into_iter()
        .map(|f| (f.entry_type().to_string(), f.description().to_string(), f.amount_cc().to_string()))
        .collect();
    // Stable sort by (entry_type, description, amount_cc) — preserves order
    // among same-type fees while being deterministic across implementations.
    entries.sort();

    let mut out = String::from("[");
    for (i, (et, desc, amt)) in entries.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(r#"{"type":""#);
        json_escape_into(et, &mut out);
        out.push_str(r#"","desc":""#);
        json_escape_into(desc, &mut out);
        out.push_str(r#"","amount":""#);
        json_escape_into(amt, &mut out);
        out.push_str(r#""}"#);
    }
    out.push(']');
    out
}

/// Trait so `serialize_fees_canonical` can take any concrete `Fee` type
/// (the proto-generated one, or a domain struct) without taking a hard
/// dependency on the proto module here.
pub trait AsCanonicalFee {
    fn entry_type(&self) -> &str;
    fn description(&self) -> &str;
    fn amount_cc(&self) -> &str;
}

#[cfg(test)]
mod fees_canonical_tests {
    use super::*;

    struct TestFee {
        et: &'static str,
        d: &'static str,
        a: &'static str,
    }
    impl AsCanonicalFee for TestFee {
        fn entry_type(&self) -> &str { self.et }
        fn description(&self) -> &str { self.d }
        fn amount_cc(&self) -> &str { self.a }
    }

    #[test]
    fn serialize_fees_is_deterministic_and_sorted() {
        let a = vec![
            TestFee { et: "traffic", d: "Traffic fee", a: "0.001" },
            TestFee { et: "agent", d: "Agent fee (accept)", a: "0.035" },
        ];
        let b = vec![
            TestFee { et: "agent", d: "Agent fee (accept)", a: "0.035" },
            TestFee { et: "traffic", d: "Traffic fee", a: "0.001" },
        ];
        let s_a = serialize_fees_canonical(a);
        let s_b = serialize_fees_canonical(b);
        assert_eq!(s_a, s_b, "different input order must produce same canonical bytes");
        // Sorted: agent first
        assert!(s_a.starts_with(r#"[{"type":"agent""#));
    }

    #[test]
    fn serialize_fees_escapes_quotes_and_backslashes() {
        let f = vec![TestFee {
            et: "agent",
            d: r#"weird "desc" with \backslash"#,
            a: "1.0",
        }];
        let s = serialize_fees_canonical(f);
        assert!(s.contains(r#"\"desc\""#), "{}", s);
        assert!(s.contains(r"\\backslash"), "{}", s);
    }

    #[test]
    fn canonical_tx_fees_authorization_binds_party_and_transaction_id() {
        let bytes = canonical_tx_fees_authorization(
            "alice::1",
            "txn_abc",
            r#"[{"type":"agent","desc":"x","amount":"1"}]"#,
        );
        let s = std::str::from_utf8(&bytes).unwrap();
        assert!(s.starts_with("msg_type=TxFeesAuthorization\n"));
        assert!(s.contains("party_id=alice::1\n"));
        assert!(s.contains("transaction_id=txn_abc\n"));
        assert!(s.contains("fees_json="));
    }

    #[test]
    fn canonical_pay_fee_authorization_binds_full_context() {
        let bytes = canonical_pay_fee_authorization(
            "alice::1",
            "sess_uuid",
            "prop_xyz",
            "dvp",
            r#"[{"type":"dvp_processing","desc":"x","amount":"0.25"}]"#,
        );
        let s = std::str::from_utf8(&bytes).unwrap();
        assert!(s.starts_with("msg_type=PayFeeAuthorization\n"));
        assert!(s.contains("party_id=alice::1\n"));
        assert!(s.contains("session_id=sess_uuid\n"));
        assert!(s.contains("proposal_id=prop_xyz\n"));
        assert!(s.contains("fee_type=dvp\n"));
        assert!(s.contains("fees_json="));
    }

    #[test]
    fn canonical_pay_fee_and_tx_are_domain_separated() {
        let json = r#"[]"#;
        let tx = canonical_tx_fees_authorization("p", "id", json);
        let pf = canonical_pay_fee_authorization("p", "id", "id", "id", json);
        assert_ne!(tx, pf, "different msg_types must produce different bytes");
    }

    #[test]
    fn empty_fees_serializes_to_empty_array() {
        let empty: Vec<TestFee> = Vec::new();
        assert_eq!(serialize_fees_canonical(empty), "[]");
    }
}

fn json_escape_into(s: &str, out: &mut String) {
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
}

// ============================================================================
// Canonical payload builders — PrepareTransactionResponse
// ============================================================================

pub fn canonical_prepare_response(
    transaction_id: &str,
    prepared_transaction_hash: &str,
    command_id: &str,
    prepared_transaction: &[u8],
    hashing_scheme_version: &str,
) -> Vec<u8> {
    format!(
        "msg_type=PrepareTransactionResponse\ntransaction_id={}\nprepared_transaction_hash={}\ncommand_id={}\nprepared_transaction={}\nhashing_scheme_version={}\n",
        transaction_id,
        prepared_transaction_hash,
        BASE64.encode(prepared_transaction),
        command_id,
        hashing_scheme_version,
    )
    .into_bytes()
}

// ============================================================================
// Canonical payload builders — ExecuteTransactionRequest
// ============================================================================

pub fn canonical_execute_request(transaction_id: &str, signature: &str) -> Vec<u8> {
    format!(
        "msg_type=ExecuteTransactionRequest\ntransaction_id={}\nsignature={}\n",
        transaction_id, signature
    )
    .into_bytes()
}

/// Canonical payload for multi-signature / composite `ExecuteTransactionRequest` and
/// `ExecuteAtomicTransactionRequest`. Signatures are sorted by `signed_by` fingerprint.
pub fn canonical_execute_request_v2(
    transaction_id: &str,
    party_signatures: &[(String, String)],
) -> Vec<u8> {
    let mut sorted: Vec<(&str, &str)> = party_signatures
        .iter()
        .map(|(fp, sig)| (fp.as_str(), sig.as_str()))
        .collect();
    sorted.sort_unstable();
    let mut s = format!(
        "msg_type=ExecuteTransactionRequestV2\ntransaction_id={}\nsignature_count={}\n",
        transaction_id,
        sorted.len()
    );
    for (idx, (fp, sig)) in sorted.iter().enumerate() {
        s.push_str(&format!("sig_{idx}_signed_by={fp}\nsig_{idx}_signature={sig}\n"));
    }
    s.into_bytes()
}

fn sanitize_canonical_line_value(s: &str) -> std::borrow::Cow<'_, str> {
    if s.contains('\n') || s.contains('\r') {
        std::borrow::Cow::Owned(s.replace(['\r', '\n'], " "))
    } else {
        std::borrow::Cow::Borrowed(s)
    }
}

/// Canonical payload for `RegisterCompositeAgentRequest`.
#[allow(clippy::too_many_arguments)]
pub fn canonical_register_composite_agent(
    party_hint: &str,
    invite_code: Option<&str>,
    email: Option<&str>,
    agent_name: Option<&str>,
    root_fingerprints: &[String],
    root_threshold: u32,
    op_fingerprints: &[String],
    op_threshold: u32,
    extra_hosts: &[(String, String)],
    confirmation_threshold: u32,
) -> Vec<u8> {
    let party_hint = sanitize_canonical_line_value(party_hint);
    let mut roots: Vec<&str> = root_fingerprints.iter().map(String::as_str).collect();
    roots.sort_unstable();
    let mut ops: Vec<&str> = op_fingerprints.iter().map(String::as_str).collect();
    ops.sort_unstable();
    let mut hosts: Vec<(&str, &str)> = extra_hosts
        .iter()
        .map(|(uid, perm)| (uid.as_str(), perm.as_str()))
        .collect();
    hosts.sort_unstable();
    let mut s = format!(
        "msg_type=RegisterCompositeAgentRequest\nparty_hint={party_hint}\nroot_threshold={root_threshold}\nroot_keys={}\nop_threshold={op_threshold}\nop_keys={}\nconfirmation_threshold={confirmation_threshold}\n",
        roots.join(","),
        ops.join(","),
    );
    if let Some(code) = invite_code {
        let code = sanitize_canonical_line_value(code);
        s.push_str(&format!("invite_code={code}\n"));
    }
    if let Some(mail) = email {
        let mail = sanitize_canonical_line_value(mail);
        s.push_str(&format!("email={mail}\n"));
    }
    if let Some(name) = agent_name {
        let name = sanitize_canonical_line_value(name);
        s.push_str(&format!("agent_name={name}\n"));
    }
    if !hosts.is_empty() {
        let joined: Vec<String> = hosts
            .iter()
            .map(|(u, p)| format!("{}:{}", sanitize_canonical_line_value(u), sanitize_canonical_line_value(p)))
            .collect();
        s.push_str(&format!("extra_hosts={}\n", joined.join(",")));
    }
    s.into_bytes()
}

/// Canonical payload for `SubmitCompositeOnboardingSignaturesRequest`.
pub fn canonical_submit_composite_onboarding(
    waiting_list_id: u64,
    party_id: &str,
    tx_count: usize,
) -> Vec<u8> {
    format!(
        "msg_type=SubmitCompositeOnboardingSignaturesRequest\nwaiting_list_id={waiting_list_id}\nparty_id={party_id}\ntx_count={tx_count}\n"
    )
    .into_bytes()
}

/// Canonical payload for `GetPartyTopologyStateRequest`.
pub fn canonical_get_party_topology_state(party_id: &str) -> Vec<u8> {
    format!("msg_type=GetPartyTopologyStateRequest\nparty_id={party_id}\n").into_bytes()
}

/// Canonical payload for `PrepareKeyRotationRequest`.
pub fn canonical_prepare_key_rotation(
    party_id: &str,
    target: &str,
    new_fingerprints: &[String],
    new_threshold: u32,
) -> Vec<u8> {
    let mut fps: Vec<&str> = new_fingerprints.iter().map(String::as_str).collect();
    fps.sort_unstable();
    format!(
        "msg_type=PrepareKeyRotationRequest\nparty_id={party_id}\ntarget={target}\nnew_threshold={new_threshold}\nnew_keys={}\n",
        fps.join(",")
    )
    .into_bytes()
}

/// Canonical payload for `ExecuteKeyRotationRequest`.
pub fn canonical_execute_key_rotation(
    party_id: &str,
    target: &str,
    expected_serial: u32,
    new_fingerprints: &[String],
    new_threshold: u32,
) -> Vec<u8> {
    let mut fps: Vec<&str> = new_fingerprints.iter().map(String::as_str).collect();
    fps.sort_unstable();
    format!(
        "msg_type=ExecuteKeyRotationRequest\nparty_id={party_id}\ntarget={target}\nexpected_serial={expected_serial}\nnew_threshold={new_threshold}\nnew_keys={}\n",
        fps.join(",")
    )
    .into_bytes()
}

/// Canonical payload for `PrepareHostingUpdateRequest`.
pub fn canonical_prepare_hosting_update(
    party_id: &str,
    kind: &str,
    target_participant_uid: Option<&str>,
    target_permission: Option<&str>,
    confirmation_threshold: u32,
    onboarding_flag: bool,
) -> Vec<u8> {
    let mut s = format!(
        "msg_type=PrepareHostingUpdateRequest\nparty_id={party_id}\nkind={kind}\nconfirmation_threshold={confirmation_threshold}\nonboarding_flag={onboarding_flag}\n"
    );
    if let Some(uid) = target_participant_uid {
        s.push_str(&format!("target_participant_uid={uid}\n"));
    }
    if let Some(perm) = target_permission {
        s.push_str(&format!("target_permission={perm}\n"));
    }
    s.into_bytes()
}

/// Canonical payload for `SubmitHostingProposalRequest`.
pub fn canonical_submit_hosting_proposal(
    party_id: &str,
    is_proposal: bool,
    expected_serial: u32,
    tx_sha256_hex: &str,
) -> Vec<u8> {
    format!(
        "msg_type=SubmitHostingProposalRequest\nparty_id={party_id}\nis_proposal={is_proposal}\nexpected_serial={expected_serial}\ntx_sha256={tx_sha256_hex}\n"
    )
    .into_bytes()
}

/// Canonical payload for `ExportHostingAcsRequest`.
pub fn canonical_export_hosting_acs(
    party_id: &str,
    target_participant_uid: &str,
    begin_offset_exclusive: i64,
) -> Vec<u8> {
    format!(
        "msg_type=ExportHostingAcsRequest\nparty_id={party_id}\ntarget_participant_uid={target_participant_uid}\nbegin_offset_exclusive={begin_offset_exclusive}\n"
    )
    .into_bytes()
}

// ============================================================================
// Canonical payload builders — ExecuteTransactionResponse
// ============================================================================

pub fn canonical_execute_response(
    success: bool,
    update_id: &str,
    contract_id: Option<&str>,
    error_message: Option<&str>,
    rewards_amount: Option<&str>,
    rewards_round: Option<u64>,
) -> Vec<u8> {
    let mut s = format!(
        "msg_type=ExecuteTransactionResponse\nsuccess={}\nupdate_id={}\n",
        success, update_id
    );
    if let Some(cid) = contract_id {
        s.push_str(&format!("contract_id={}\n", cid));
    }
    if let Some(err) = error_message {
        s.push_str(&format!("error_message={}\n", err));
    }
    if let Some(ra) = rewards_amount {
        s.push_str(&format!("rewards_amount={}\n", ra));
    }
    if let Some(rr) = rewards_round {
        s.push_str(&format!("rewards_round={}\n", rr));
    }
    s.into_bytes()
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use p384::elliptic_curve::Generate as _;

    #[test]
    fn atomic_settle_canonical_fee_block() {
        let base = |fees: &[AtomicLpFee<'_>]| {
            canonical_params_atomic_dvp_settle(
                "00venue", "q-1", "t-1", "user::1", "Buy", "10.0", "25.5",
                1_000, 2_000, "30deadbeef", Some("00tkt"),
                &["00lp1".into()], &["00u1".into()], fees,
            )
        };
        // fee-less: byte-identical to the pre-fee layout (no fee_count line)
        let no_fees = base(&[]);
        assert!(!no_fees.contains("fee_count="));
        assert!(no_fees.ends_with("user_input_holding_cids=00u1\n"));
        // one fee: v4-shaped block appended after the cid lines
        let one = base(&[AtomicLpFee {
            receiver: "fee::1",
            instrument_admin: "dso::1",
            instrument_id: "Amulet",
            amount: "1.2",
        }]);
        assert!(one.starts_with(&no_fees));
        assert!(one.ends_with(
            "fee_count=1\nfee_0_receiver=fee::1\nfee_0_admin=dso::1\nfee_0_id=Amulet\nfee_0_amount=1.2\n"
        ));
    }

    #[test]
    fn verify_persisted_tx_fees_authorization_roundtrip() {
        let signing_key = SigningKey::from_bytes(&rand::random());
        let private_key = signing_key.to_bytes();
        let public_key_b64url =
            URL_SAFE_NO_PAD.encode(signing_key.verifying_key().to_bytes());

        let party_id = "party::abc";
        let nonce = "01958d4f-0000-7000-8000-000000000001"; // shape of UUIDv7
        let fees_json = r#"[{"type":"traffic","desc":"6105 bytes","amount":"0.349330902099609375"}]"#;

        let canonical = canonical_tx_fees_authorization(party_id, nonce, fees_json);
        let sig = sign_canonical(&private_key, &canonical);

        let row = PersistedFeeAuthorization {
            nonce: nonce.to_string(),
            msg_type: "TxFeesAuthorization".to_string(),
            context_json: None,
            party_id: party_id.to_string(),
            fees_json: fees_json.to_string(),
            signature_b64: sig.signature_b64.clone(),
            public_key_b64url: public_key_b64url.clone(),
            signing_scheme: SIGNING_SCHEME.to_string(),
        };
        verify_persisted_fee_authorization(&row).expect("Verification should succeed");

        // Tamper fees_json — must fail.
        let mut tampered = row.clone();
        tampered.fees_json = r#"[{"type":"traffic","desc":"6105 bytes","amount":"99999"}]"#.to_string();
        verify_persisted_fee_authorization(&tampered)
            .expect_err("Tampered fees_json must fail verification");

        // Tamper nonce — must fail.
        let mut tampered = row.clone();
        tampered.nonce = "01958d4f-0000-7000-8000-000000000002".to_string();
        verify_persisted_fee_authorization(&tampered)
            .expect_err("Tampered nonce must fail verification");
    }

    #[test]
    fn verify_persisted_pay_fee_authorization_roundtrip() {
        let signing_key = SigningKey::from_bytes(&rand::random());
        let private_key = signing_key.to_bytes();
        let public_key_b64url =
            URL_SAFE_NO_PAD.encode(signing_key.verifying_key().to_bytes());

        let party_id = "party::xyz";
        let nonce = "01958d50-0000-7000-8000-000000000001";
        let proposal_id = "prop-42";
        let fee_type = "dvp";
        let fees_json = r#"[{"type":"dvp_processing","desc":"DVP fee","amount":"0.5"}]"#;

        let canonical =
            canonical_pay_fee_authorization(party_id, nonce, proposal_id, fee_type, fees_json);
        let sig = sign_canonical(&private_key, &canonical);

        let row = PersistedFeeAuthorization {
            nonce: nonce.to_string(),
            msg_type: "PayFeeAuthorization".to_string(),
            context_json: Some(serde_json::json!({
                "proposal_id": proposal_id,
                "fee_type": fee_type,
            })),
            party_id: party_id.to_string(),
            fees_json: fees_json.to_string(),
            signature_b64: sig.signature_b64.clone(),
            public_key_b64url,
            signing_scheme: SIGNING_SCHEME.to_string(),
        };
        verify_persisted_fee_authorization(&row).expect("Verification should succeed");

        // Tamper proposal_id in context — must fail.
        let mut tampered = row.clone();
        tampered.context_json = Some(serde_json::json!({
            "proposal_id": "different-prop",
            "fee_type": fee_type,
        }));
        verify_persisted_fee_authorization(&tampered)
            .expect_err("Tampered proposal_id must fail verification");
    }

    #[test]
    fn verify_persisted_off_chain_authorization_roundtrip() {
        let signing_key = SigningKey::from_bytes(&rand::random());
        let private_key = signing_key.to_bytes();
        let public_key_b64url =
            URL_SAFE_NO_PAD.encode(signing_key.verifying_key().to_bytes());

        let party_id = "party::sub";
        let nonce = "01958d51-0000-7000-8000-000000000001";
        let source_kind = "subscription";
        let external_id = "sub-12345";
        let fees_json = r#"[{"type":"subscription","desc":"Monthly fee","amount":"10.0"}]"#;

        let canonical = canonical_off_chain_authorization(
            party_id,
            nonce,
            source_kind,
            external_id,
            fees_json,
        );
        let sig = sign_canonical(&private_key, &canonical);

        let row = PersistedFeeAuthorization {
            nonce: nonce.to_string(),
            msg_type: "OffChainAuthorization".to_string(),
            context_json: Some(serde_json::json!({
                "source_kind": source_kind,
                "external_id": external_id,
            })),
            party_id: party_id.to_string(),
            fees_json: fees_json.to_string(),
            signature_b64: sig.signature_b64.clone(),
            public_key_b64url,
            signing_scheme: SIGNING_SCHEME.to_string(),
        };
        verify_persisted_fee_authorization(&row).expect("Verification should succeed");

        // Cross-source replay: same nonce + signature, different source_kind → must fail.
        let mut tampered = row.clone();
        tampered.context_json = Some(serde_json::json!({
            "source_kind": "ai_agent",
            "external_id": external_id,
        }));
        verify_persisted_fee_authorization(&tampered)
            .expect_err("Tampered source_kind must fail verification");

        // Tamper external_id — must fail.
        let mut tampered = row.clone();
        tampered.context_json = Some(serde_json::json!({
            "source_kind": source_kind,
            "external_id": "sub-99999",
        }));
        verify_persisted_fee_authorization(&tampered)
            .expect_err("Tampered external_id must fail verification");
    }

    #[test]
    fn verify_persisted_p384_fee_authorizations_roundtrip() {
        use p384::pkcs8::EncodePublicKey;

        let sk = p384::SecretKey::generate();
        let signing_key = p384::ecdsa::SigningKey::from(&sk);
        let spki = sk
            .public_key()
            .to_public_key_der()
            .expect("P-384 SPKI encode");
        let public_key_b64url = URL_SAFE_NO_PAD.encode(spki.as_bytes());

        // 1. TxFeesAuthorization
        let party_id = "party::p384";
        let nonce = "01958d53-0000-7000-8000-000000000001";
        let fees_json = r#"[{"type":"traffic","desc":"6105 bytes","amount":"0.34"}]"#;
        let canonical = canonical_tx_fees_authorization(party_id, nonce, fees_json);
        let sig = sign_canonical_p384(&signing_key, &canonical).expect("P-384 sign");
        assert_eq!(sig.signing_scheme, SIGNING_SCHEME_ECDSA_P384);
        assert_eq!(sig.public_key_b64url, public_key_b64url);

        let tx_row = PersistedFeeAuthorization {
            nonce: nonce.to_string(),
            msg_type: "TxFeesAuthorization".to_string(),
            context_json: None,
            party_id: party_id.to_string(),
            fees_json: fees_json.to_string(),
            signature_b64: sig.signature_b64.clone(),
            public_key_b64url: sig.public_key_b64url.clone(),
            signing_scheme: sig.signing_scheme.clone(),
        };
        verify_persisted_fee_authorization(&tx_row).expect("P-384 TxFeesAuthorization should verify");

        // Wrong signing_scheme must fail.
        let mut wrong_scheme = tx_row.clone();
        wrong_scheme.signing_scheme = SIGNING_SCHEME.to_string();
        verify_persisted_fee_authorization(&wrong_scheme)
            .expect_err("Ed25519 scheme with P-384 key must fail");

        // Tampered fees_json must fail.
        let mut tampered = tx_row;
        tampered.fees_json = r#"[{"type":"traffic","desc":"6105 bytes","amount":"9999"}]"#.to_string();
        verify_persisted_fee_authorization(&tampered)
            .expect_err("Tampered P-384 fees_json must fail");

        // 2. PayFeeAuthorization
        let pay_nonce = "01958d53-0000-7000-8000-000000000002";
        let pay_canonical =
            canonical_pay_fee_authorization(party_id, pay_nonce, "prop-99", "dvp", fees_json);
        let pay_sig = sign_canonical_p384(&signing_key, &pay_canonical).expect("P-384 sign");
        let pay_row = PersistedFeeAuthorization {
            nonce: pay_nonce.to_string(),
            msg_type: "PayFeeAuthorization".to_string(),
            context_json: Some(serde_json::json!({
                "proposal_id": "prop-99",
                "fee_type": "dvp",
            })),
            party_id: party_id.to_string(),
            fees_json: fees_json.to_string(),
            signature_b64: pay_sig.signature_b64,
            public_key_b64url: pay_sig.public_key_b64url,
            signing_scheme: pay_sig.signing_scheme,
        };
        verify_persisted_fee_authorization(&pay_row).expect("P-384 PayFeeAuthorization should verify");

        // 3. OffChainAuthorization
        let off_nonce = "01958d53-0000-7000-8000-000000000003";
        let off_canonical = canonical_off_chain_authorization(
            party_id,
            off_nonce,
            "subscription",
            "sub-p384",
            fees_json,
        );
        let off_sig = sign_canonical_p384(&signing_key, &off_canonical).expect("P-384 sign");
        let off_row = PersistedFeeAuthorization {
            nonce: off_nonce.to_string(),
            msg_type: "OffChainAuthorization".to_string(),
            context_json: Some(serde_json::json!({
                "source_kind": "subscription",
                "external_id": "sub-p384",
            })),
            party_id: party_id.to_string(),
            fees_json: fees_json.to_string(),
            signature_b64: off_sig.signature_b64,
            public_key_b64url: off_sig.public_key_b64url,
            signing_scheme: off_sig.signing_scheme,
        };
        verify_persisted_fee_authorization(&off_row).expect("P-384 OffChainAuthorization should verify");
    }

    #[test]
    fn canonical_off_chain_is_domain_separated_from_tx_and_pay_fee() {
        let off = canonical_off_chain_authorization(
            "p", "01958d52-0000-7000-8000-000000000001", "subscription", "sub-1",
            r#"[{"type":"x","desc":"y","amount":"1"}]"#,
        );
        let tx = canonical_tx_fees_authorization(
            "p", "01958d52-0000-7000-8000-000000000001",
            r#"[{"type":"x","desc":"y","amount":"1"}]"#,
        );
        let pay = canonical_pay_fee_authorization(
            "p", "01958d52-0000-7000-8000-000000000001", "sub-1", "subscription",
            r#"[{"type":"x","desc":"y","amount":"1"}]"#,
        );
        assert_ne!(off, tx);
        assert_ne!(off, pay);
        assert!(String::from_utf8_lossy(&off).starts_with("msg_type=OffChainAuthorization\n"));
    }

    #[test]
    fn verify_persisted_rejects_empty_nonce() {
        let row = PersistedFeeAuthorization {
            nonce: String::new(),
            msg_type: "TxFeesAuthorization".to_string(),
            context_json: None,
            party_id: "p".to_string(),
            fees_json: "[]".to_string(),
            signature_b64: String::new(),
            public_key_b64url: String::new(),
            signing_scheme: SIGNING_SCHEME.to_string(),
        };
        let err = verify_persisted_fee_authorization(&row).unwrap_err();
        assert!(err.to_string().contains("pre-046"), "{}", err);
    }

    #[test]
    fn test_sign_verify_roundtrip() {
        let signing_key = SigningKey::from_bytes(&rand::random());
        let private_key = signing_key.to_bytes();
        let public_key = signing_key.verifying_key().to_bytes();

        let canonical = canonical_prepare_request(
            6,
            &canonical_params_transfer_cc("receiver123", "100.0", Some("test"), "cmd-1", None),
        );

        let sig = sign_canonical(&private_key, &canonical);
        assert_eq!(sig.signing_scheme, SIGNING_SCHEME);

        // Verify succeeds
        verify_canonical(&public_key, &canonical, &sig.signature_b64, &sig.signing_scheme)
            .expect("Verification should succeed");
    }

    #[test]
    fn test_tampered_payload_fails() {
        let signing_key = SigningKey::from_bytes(&rand::random());
        let private_key = signing_key.to_bytes();
        let public_key = signing_key.verifying_key().to_bytes();

        let canonical = canonical_prepare_request(
            6,
            &canonical_params_transfer_cc("receiver123", "100.0", None, "cmd-1", None),
        );

        let sig = sign_canonical(&private_key, &canonical);

        // Tamper with payload
        let tampered = canonical_prepare_request(
            6,
            &canonical_params_transfer_cc("attacker", "100.0", None, "cmd-1", None),
        );

        let result =
            verify_canonical(&public_key, &tampered, &sig.signature_b64, &sig.signing_scheme);
        assert!(result.is_err(), "Tampered payload should fail verification");
    }

    #[test]
    fn test_wrong_key_fails() {
        let signing_key = SigningKey::from_bytes(&rand::random());
        let private_key = signing_key.to_bytes();

        let other_key = SigningKey::from_bytes(&rand::random());
        let other_public = other_key.verifying_key().to_bytes();

        let canonical = canonical_execute_request("tx-123", "sig-abc");
        let sig = sign_canonical(&private_key, &canonical);

        let result =
            verify_canonical(&other_public, &canonical, &sig.signature_b64, &sig.signing_scheme);
        assert!(result.is_err(), "Wrong key should fail verification");
    }

    #[test]
    fn test_canonical_determinism() {
        let c1 = canonical_params_transfer_cc("recv", "50", Some("desc"), "cmd", Some("prop-1"));
        let c2 = canonical_params_transfer_cc("recv", "50", Some("desc"), "cmd", Some("prop-1"));
        assert_eq!(c1, c2);
    }

    #[test]
    fn test_canonical_optional_fields() {
        let with = canonical_params_transfer_cc("recv", "50", Some("desc"), "cmd", None);
        let without = canonical_params_transfer_cc("recv", "50", None, "cmd", None);
        assert!(with.contains("description=desc"));
        assert!(!without.contains("description="));
    }

    #[test]
    fn test_parse_public_key_roundtrip() {
        let signing_key = SigningKey::from_bytes(&rand::random());
        let public_key = signing_key.verifying_key().to_bytes();
        let encoded = URL_SAFE_NO_PAD.encode(public_key);
        let decoded = parse_public_key(&encoded).expect("Should decode");
        assert_eq!(decoded, public_key);
    }

    #[test]
    fn test_parse_public_key_rejects_wrong_length() {
        for len in [0usize, 31, 33, 64] {
            let encoded = URL_SAFE_NO_PAD.encode(vec![7u8; len]);
            let err = parse_public_key(&encoded).expect_err("wrong length must be rejected");
            assert_eq!(
                err.to_string(),
                format!("Invalid public key length: expected 32 bytes, got {len}")
            );
        }
    }

    #[test]
    fn test_all_param_types_produce_output() {
        assert!(!canonical_params_pay_fee("p1", "dvp").is_empty());
        assert!(!canonical_params_propose_dvp("p1").is_empty());
        assert!(!canonical_params_accept_dvp("p1", "cid").is_empty());
        assert!(!canonical_params_allocate("p1", "cid").is_empty());
        assert!(!canonical_params_request_preapproval("DSO::1220abc").is_empty());
        assert!(!canonical_params_request_recurring_prepaid("app", "10", "5", 30, None, None).is_empty());
        assert!(!canonical_params_request_recurring_payasyougo("app", "10", None, None).is_empty());
        assert!(!canonical_params_request_user_service(None, None).is_empty());
        assert!(!canonical_params_transfer_cip56("USDC", "admin", "recv", "100", None, &[], None).is_empty());
        // Empty cids ⇒ legacy byte-identical canonical (no input_holding_cids line);
        // non-empty ⇒ the extra line is appended (self-transfer merge path).
        let legacy = canonical_params_transfer_cip56("USDC", "a", "r", "100", None, &[], None);
        assert!(!legacy.contains("input_holding_cids"));
        let merge = canonical_params_transfer_cip56(
            "USDC", "a", "r", "100", None, &["c1".to_string(), "c2".to_string()], None,
        );
        // A cap appends one more line and leaves the legacy prefix intact.
        let capped = canonical_params_transfer_cip56("USDC", "a", "r", "100", None, &[], Some(7));
        assert!(capped.starts_with(&legacy));
        assert!(capped.contains("max_input_holdings=7\n"));
        assert!(merge.contains("input_holding_cids=c1,c2\n"));
        assert!(merge.starts_with(&legacy));
        assert!(!canonical_params_accept_cip56("cid").is_empty());
        assert!(!canonical_params_usdcx_request_agreement(true, "r-1").unwrap().is_empty());
        assert!(!canonical_params_usdcx_mint("cid").unwrap().is_empty());
        assert!(!canonical_params_usdcx_burn("10", "0xab", "r-1", &[], None).unwrap().is_empty());
        assert!(!canonical_params_usdcx_reclaim_holding("cid").unwrap().is_empty());
        assert!(!canonical_params_usdcx_update_pre_approval(false).unwrap().is_empty());
        assert!(!canonical_params_usdcx_terminate_agreement("").unwrap().is_empty());
    }

    #[test]
    fn cip56_direct_only_line_is_appended_only_when_set() {
        let cids = vec!["c1".to_string(), "c2".to_string()];
        let today = "param_type=TransferCip56\ninstrument_id=USDC\ninstrument_admin=a\n\
                     receiver_party=r\namount=100\nreference=ref-1\n\
                     input_holding_cids=c1,c2\nmax_input_holdings=3\n";
        let legacy =
            canonical_params_transfer_cip56("USDC", "a", "r", "100", Some("ref-1"), &cids, Some(3));
        assert_eq!(legacy, today);
        let off = canonical_params_transfer_cip56_with_direct_only(
            "USDC", "a", "r", "100", Some("ref-1"), &cids, Some(3), false,
        );
        assert_eq!(off, today);
        let on = canonical_params_transfer_cip56_with_direct_only(
            "USDC", "a", "r", "100", Some("ref-1"), &cids, Some(3), true,
        );
        assert_eq!(on, format!("{today}direct_only=true\n"));
        let bare_off =
            canonical_params_transfer_cip56_with_direct_only("CC", "a", "r", "1", None, &[], None, false);
        assert_eq!(bare_off, canonical_params_transfer_cip56("CC", "a", "r", "1", None, &[], None));
        assert!(!bare_off.contains("direct_only"));
        let bare_on =
            canonical_params_transfer_cip56_with_direct_only("CC", "a", "r", "1", None, &[], None, true);
        assert_eq!(bare_on, format!("{bare_off}direct_only=true\n"));
    }

    #[test]
    fn a_flipped_direct_only_flag_fails_verification() {
        let private_key = [0x5au8; 32];
        let public_key = SigningKey::from_bytes(&private_key).verifying_key().to_bytes();
        let canonical_for = |direct_only: bool| {
            canonical_prepare_request(
                13,
                &canonical_params_transfer_cip56_with_direct_only(
                    "TUSDT", "admin", "fee", "13.25", Some("ref-1"), &[], None, direct_only,
                ),
            )
        };
        for signed_flag in [true, false] {
            let sig = sign_canonical(&private_key, &canonical_for(signed_flag));
            verify_canonical(&public_key, &canonical_for(signed_flag), &sig.signature_b64, &sig.signing_scheme)
                .expect("the signed flag verifies");
            assert!(
                verify_canonical(&public_key, &canonical_for(!signed_flag), &sig.signature_b64, &sig.signing_scheme)
                    .is_err(),
                "a flipped direct_only must fail verification"
            );
        }
    }

    #[test]
    fn usdcx_canonicals_cover_every_field_in_order() {
        assert_eq!(
            canonical_params_usdcx_request_agreement(true, "r-1").unwrap(),
            "param_type=UsdcxRequestAgreement\npre_approval=true\nrequest_id=r-1\n"
        );
        assert_eq!(
            canonical_params_usdcx_mint("00ab").unwrap(),
            "param_type=UsdcxMint\ndeposit_attestation_cid=00ab\n"
        );
        let plain = canonical_params_usdcx_burn("10.5", "0xab", "r-1", &[], None).unwrap();
        assert_eq!(
            plain,
            "param_type=UsdcxBurn\namount=10.5\ndestination_recipient=0xab\nrequest_id=r-1\n"
        );
        let full = canonical_params_usdcx_burn(
            "10.5", "0xab", "r-1", &["c1".to_string(), "c2".to_string()], Some(3),
        )
        .unwrap();
        assert_eq!(full, format!("{plain}input_holding_cids=c1,c2\nmax_input_holdings=3\n"));
        assert_eq!(
            canonical_params_usdcx_reclaim_holding("00cd").unwrap(),
            "param_type=UsdcxReclaimHolding\nrevoked_withdraw_attestation_cid=00cd\n"
        );
        assert_eq!(
            canonical_params_usdcx_update_pre_approval(false).unwrap(),
            "param_type=UsdcxUpdatePreApproval\npre_approval=false\n"
        );
        assert_eq!(
            canonical_params_usdcx_terminate_agreement("done").unwrap(),
            "param_type=UsdcxTerminateAgreement\nreason=done\n"
        );
    }

    #[test]
    fn usdcx_canonicals_refuse_values_that_could_forge_lines() {
        for bad in ["a\nb", "a\rb", "\n", "x\r\n"] {
            assert!(canonical_params_usdcx_request_agreement(true, bad).is_err(), "{bad:?}");
            assert!(canonical_params_usdcx_mint(bad).is_err(), "{bad:?}");
            assert!(canonical_params_usdcx_burn(bad, "0xab", "r", &[], None).is_err(), "{bad:?}");
            assert!(canonical_params_usdcx_burn("1", bad, "r", &[], None).is_err(), "{bad:?}");
            assert!(canonical_params_usdcx_burn("1", "0xab", bad, &[], None).is_err(), "{bad:?}");
            assert!(
                canonical_params_usdcx_burn("1", "0xab", "r", &[bad.to_string()], None).is_err(),
                "{bad:?}"
            );
            assert!(canonical_params_usdcx_reclaim_holding(bad).is_err(), "{bad:?}");
            assert!(canonical_params_usdcx_terminate_agreement(bad).is_err(), "{bad:?}");
        }
        // A list element can't smuggle in the separator or be empty.
        for bad in ["c1,c2", ""] {
            assert!(
                canonical_params_usdcx_burn("1", "0xab", "r", &[bad.to_string()], None).is_err(),
                "{bad:?}"
            );
        }
    }

    /// The USDCx golden vectors: for a fixed seed and fixed inputs, each
    /// canonical, its SHA-256 and its signature. Ed25519 is deterministic, so
    /// they regenerate byte-identically; another implementation (such as a
    /// TypeScript port) must reproduce them.
    fn usdcx_vectors() -> serde_json::Value {
        let seed: [u8; 32] = core::array::from_fn(|i| i as u8 + 1);
        let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        let party = format!("vector-party::1220{}", "ab".repeat(32));
        let request_id = "6f1c2c7e-4b8a-4c41-9a3e-2d5b7f0c9e11";
        let recipient = "0x1234567890abcdef1234567890abcdef12345678";
        let attestation_cid = format!("00{}", "11".repeat(34));
        let revoked_cid = format!("00{}", "22".repeat(34));
        let holdings = [format!("00{}", "33".repeat(34)), format!("00{}", "44".repeat(34))];
        let prepare = |operation: i32, params: String| canonical_prepare_request(operation, &params);
        let cases: Vec<(&str, Vec<u8>)> = vec![
            (
                "prepare.usdcx_request_agreement",
                prepare(22, canonical_params_usdcx_request_agreement(false, request_id).unwrap()),
            ),
            (
                "prepare.usdcx_mint",
                prepare(23, canonical_params_usdcx_mint(&attestation_cid).unwrap()),
            ),
            (
                "prepare.usdcx_burn",
                prepare(24, canonical_params_usdcx_burn("10.5", recipient, request_id, &[], None).unwrap()),
            ),
            (
                "prepare.usdcx_burn.inputs_and_cap",
                prepare(
                    24,
                    canonical_params_usdcx_burn("10.5", recipient, request_id, &holdings, Some(2)).unwrap(),
                ),
            ),
            (
                "prepare.usdcx_reclaim_holding",
                prepare(25, canonical_params_usdcx_reclaim_holding(&revoked_cid).unwrap()),
            ),
            (
                "prepare.usdcx_update_pre_approval",
                prepare(26, canonical_params_usdcx_update_pre_approval(true).unwrap()),
            ),
            (
                "prepare.usdcx_terminate_agreement",
                prepare(27, canonical_params_usdcx_terminate_agreement("no longer needed").unwrap()),
            ),
            (
                "execute_request",
                canonical_execute_request("tx-0001", "c2lnbmF0dXJl"),
            ),
            (
                "tx_fees_authorization",
                canonical_tx_fees_authorization(
                    &party,
                    "tx-0001",
                    r#"[{"amount":"0.0123","currency":"CC","kind":"traffic"}]"#,
                ),
            ),
        ];
        let vectors: Vec<serde_json::Value> = cases
            .into_iter()
            .map(|(name, canonical)| {
                let digest: String = Sha256::digest(&canonical)
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                let signature = sign_canonical(&seed, &canonical);
                serde_json::json!({
                    "name": name,
                    "canonical": String::from_utf8(canonical).unwrap(),
                    "sha256Hex": digest,
                    "signatureB64": signature.signature_b64,
                })
            })
            .collect();
        serde_json::json!({
            "schema": "silvana.message-signing.usdcx-vectors.v1",
            "signingScheme": SIGNING_SCHEME,
            "regenerate": "cargo test -p message-signing usdcx_vectors_print -- --ignored --nocapture",
            "seedHex": seed.iter().map(|b| format!("{b:02x}")).collect::<String>(),
            "publicKeyB64url": URL_SAFE_NO_PAD.encode(public),
            "vectors": vectors,
        })
    }

    #[test]
    fn usdcx_vectors_match_the_fixture() {
        const FIXTURE: &str = include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/vectors/usdcx-vectors.json"
        ));
        let fixture: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
        assert_eq!(
            fixture,
            usdcx_vectors(),
            "a USDCx canonical changed: that breaks every other signer; regenerate the fixture \
             only with a coordinated change (see its `regenerate`)"
        );
        // Each signature verifies against the published key.
        let public = parse_public_key(fixture["publicKeyB64url"].as_str().unwrap()).unwrap();
        for v in fixture["vectors"].as_array().unwrap() {
            verify_canonical(
                &public,
                v["canonical"].as_str().unwrap().as_bytes(),
                v["signatureB64"].as_str().unwrap(),
                SIGNING_SCHEME,
            )
            .unwrap();
        }
    }

    /// Prints the USDCx golden vectors (see `usdcx_vectors`).
    #[test]
    #[ignore]
    fn usdcx_vectors_print() {
        println!("{}", serde_json::to_string_pretty(&usdcx_vectors()).unwrap());
    }

    #[test]
    fn test_execute_response_canonical() {
        let c = canonical_execute_response(true, "update-1", Some("cid-1"), None, Some("1.5"), Some(42));
        let s = String::from_utf8(c).unwrap();
        assert!(s.contains("success=true"));
        assert!(s.contains("update_id=update-1"));
        assert!(s.contains("contract_id=cid-1"));
        assert!(!s.contains("error_message="));
        assert!(s.contains("rewards_amount=1.5"));
        assert!(s.contains("rewards_round=42"));
    }

    #[test]
    fn test_unsupported_scheme_rejected() {
        let signing_key = SigningKey::from_bytes(&rand::random());
        let private_key = signing_key.to_bytes();
        let public_key = signing_key.verifying_key().to_bytes();
        let canonical = b"test";
        let sig = sign_canonical(&private_key, canonical);

        let result = verify_canonical(&public_key, canonical, &sig.signature_b64, "rsa-sha256-v1");
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("Unsupported signing scheme"));
    }

    #[test]
    fn test_p384_sign_verify_and_fingerprint() {
        let mut scalar = [0u8; 48];
        scalar[47] = 7;
        let sk = p384::ecdsa::SigningKey::from_slice(&scalar).unwrap();
        let canonical = b"msg_type=RegisterAgent\npublic_key=test\n";

        let sig_data = sign_canonical_p384(&sk, canonical).unwrap();
        assert_eq!(sig_data.signing_scheme, SIGNING_SCHEME_ECDSA_P384);

        let pub_key = parse_party_public_key(&sig_data.public_key_b64url).unwrap();
        assert_eq!(pub_key.key_spec(), PartyKeySpec::EcP384);
        assert_eq!(pub_key.as_bytes().len(), P384_SPKI_LEN);
        assert!(pub_key.as_bytes().starts_with(&P384_SPKI_PREFIX));

        // Round-trip x/y coordinates and encodings
        let (x, y) = pub_key.p384_xy().unwrap();
        assert_eq!(PartyPublicKey::from_p384_xy(&x, &y).unwrap(), pub_key);
        assert_eq!(PartyPublicKey::from_base58(&pub_key.to_base58()).unwrap(), pub_key);
        assert_eq!(PartyPublicKey::from_hex(&pub_key.to_hex()).unwrap(), pub_key);

        // Canton fingerprint hashes full 120-byte DER SPKI with purpose 0x0000000C
        let fp = pub_key.canton_fingerprint();
        assert!(fp.starts_with("1220"));
        assert_eq!(fp.len(), 68);
        let party_id = format!("p384agent::{fp}");
        assert!(pub_key.matches_party_id(&party_id).unwrap());

        // Verify canonical message signature
        verify_canonical_key(
            &pub_key,
            canonical,
            &sig_data.signature_b64,
            &sig_data.signing_scheme,
        )
        .unwrap();

        // Wrong payload or wrong scheme must fail
        assert!(verify_canonical_key(&pub_key, b"tampered", &sig_data.signature_b64, SIGNING_SCHEME_ECDSA_P384).is_err());
        assert!(verify_canonical_key(&pub_key, canonical, &sig_data.signature_b64, SIGNING_SCHEME).is_err());
        for scheme in ["ecdsa-p384-sha384-v1", "ml-dsa-65-sha256-v1"] {
            let err = verify_canonical_key(&pub_key, canonical, &sig_data.signature_b64, scheme)
                .unwrap_err();
            assert!(
                err.to_string().contains("Unsupported signing scheme"),
                "{scheme}: {err}"
            );
        }

        // Verify raw Canton multihash signature (SHA384withECDSA DER over 34-byte multihash)
        let multihash = [0x12u8; 34];
        let der: p384::ecdsa::DerSignature = sk.sign(&multihash);
        verify_canton_hash_signature(&pub_key, &multihash, &BASE64.encode(der.as_bytes())).unwrap();
    }

    // Fixed vector: the P-384 generator point (private scalar 1).
    const P384_VECTOR_SPKI_HEX: &str = "3076301006072a8648ce3d020106052b8104002203620004aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab73617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f";
    const P384_VECTOR_SPKI_BASE58: &str = "7ibpTYx1z9ot4nrMLaM9CPRobmDP8MmFqfnTeHzwJgc9iwu2yDofCK5bVyVPyvC5pgY5Msk1mfoVdenHSZNKrpgcWyjiFHMVuLcUjNQwLnFNayo3bVXKp6m1oHYknvPg5UDvwc32LKioxD16ShHauYy5nPQDcFz5gmAn";
    const P384_VECTOR_SPKI_BASE64URL: &str = "MHYwEAYHKoZIzj0CAQYFK4EEACIDYgAEqofKIr6LBTeOscce8yCtdG4dO2KLp5uYWfdB4IJUKjhVAvJdv1UpbDpUXjhydgq3NhfeSpYmLG9dnpi_kpLcKfj0Hb0omhR86doxE7XwuMAKYLHOHX6BnXpDHXyQ6g5f";
    const P384_VECTOR_FINGERPRINT: &str =
        "1220aeca7e02c7f4334e27651162ad72c6f1817608c556d4ea9442d455673d798d8a";

    #[test]
    fn p384_fingerprint_vector_matches_every_encoding() {
        let from_hex = PartyPublicKey::from_hex(P384_VECTOR_SPKI_HEX).unwrap();
        let from_base58 = PartyPublicKey::from_base58(P384_VECTOR_SPKI_BASE58).unwrap();
        let from_base64url = PartyPublicKey::from_base64url(P384_VECTOR_SPKI_BASE64URL).unwrap();
        for key in [&from_hex, &from_base58, &from_base64url] {
            assert_eq!(key.key_spec(), PartyKeySpec::EcP384);
            assert_eq!(key.canton_fingerprint(), P384_VECTOR_FINGERPRINT);
        }
        assert_eq!(from_hex.to_base58(), P384_VECTOR_SPKI_BASE58);
        assert_eq!(from_hex.to_base64url(), P384_VECTOR_SPKI_BASE64URL);
        assert_eq!(from_base58.to_hex(), P384_VECTOR_SPKI_HEX);
        assert!(
            from_hex
                .matches_party_id(&format!("agent::{P384_VECTOR_FINGERPRINT}"))
                .unwrap()
        );

        let mut one = [0u8; 48];
        one[47] = 1;
        let generator = p384::ecdsa::SigningKey::from_slice(&one).unwrap();
        let spki = generator.verifying_key().to_public_key_der().unwrap();
        assert_eq!(hex::encode(spki.as_bytes()), P384_VECTOR_SPKI_HEX);
    }

    #[test]
    fn public_key_decoders_refuse_overlong_text() {
        let long = "z".repeat(1 << 20);
        let long_hex = "a".repeat(1 << 20);
        let started = std::time::Instant::now();
        let base58 = PartyPublicKey::from_base58(&long).unwrap_err().to_string();
        let base64url = PartyPublicKey::from_base64url(&long)
            .unwrap_err()
            .to_string();
        let hex_err = PartyPublicKey::from_hex(&long_hex).unwrap_err().to_string();
        assert!(started.elapsed() < std::time::Duration::from_secs(2));
        assert!(base58.contains("longer than 2710"), "{base58}");
        assert!(base64url.contains("longer than 2636"), "{base64url}");
        assert!(hex_err.contains("longer than 3948"), "{hex_err}");

        let base58 = "z".repeat(MAX_PUBLIC_KEY_BASE58_LEN + 1);
        assert!(
            PartyPublicKey::from_base58(&base58)
                .unwrap_err()
                .to_string()
                .contains("longer than")
        );
        let base64url = "z".repeat(MAX_PUBLIC_KEY_BASE64URL_LEN + 1);
        assert!(
            PartyPublicKey::from_base64url(&base64url)
                .unwrap_err()
                .to_string()
                .contains("longer than")
        );
        let hex_text = "a".repeat(MAX_PUBLIC_KEY_HEX_LEN + 2);
        assert!(
            PartyPublicKey::from_hex(&hex_text)
                .unwrap_err()
                .to_string()
                .contains("longer than")
        );
    }

    #[test]
    fn public_key_text_lengths_fit_the_bounds() {
        for _ in 0..16 {
            let spki = p384::SecretKey::generate()
                .public_key()
                .to_public_key_der()
                .unwrap();
            let key = PartyPublicKey::from_bytes(spki.as_bytes()).unwrap();
            assert_eq!(key.to_base58().len(), 164);
            assert_eq!(key.to_base64url().len(), 160);
            assert_eq!(key.to_hex().len(), 240);
            assert_eq!(PartyPublicKey::from_base58(&key.to_base58()).unwrap(), key);
        }
        for i in 0u8..4 {
            let (pk, _sk) = ml_dsa_65::KG::keygen_from_seed(&[i.wrapping_add(1); 32]);
            let key = PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes()).unwrap();
            assert!(key.to_base58().len() <= MAX_PUBLIC_KEY_BASE58_LEN);
            assert!(key.to_base58().len() <= 2696, "got {}", key.to_base58().len());
            assert_eq!(key.to_base64url().len(), 2632);
            assert_eq!(key.to_hex().len(), MAX_PUBLIC_KEY_HEX_LEN);
            assert_eq!(PartyPublicKey::from_base58(&key.to_base58()).unwrap(), key);
            assert_eq!(
                PartyPublicKey::from_base64url(&key.to_base64url()).unwrap(),
                key
            );
            assert_eq!(PartyPublicKey::from_hex(&key.to_hex()).unwrap(), key);
        }
        for i in 0u32..256 {
            let seed: [u8; 32] = Sha256::digest(i.to_be_bytes()).into();
            let key =
                PartyPublicKey::Ed25519(SigningKey::from_bytes(&seed).verifying_key().to_bytes());
            assert!(key.to_base58().len() <= 44, "{}", key.to_base58());
            assert_eq!(PartyPublicKey::from_base58(&key.to_base58()).unwrap(), key);
        }
        assert_eq!(PartyPublicKey::Ed25519([0xff; 32]).to_base58().len(), 44);
        assert_eq!(
            PartyPublicKey::EcP384([0xff; P384_SPKI_LEN])
                .to_base58()
                .len(),
            164
        );
    }

    #[test]
    fn public_key_decoders_take_one_spelling() {
        let ed = PartyPublicKey::Ed25519(
            SigningKey::from_bytes(&[7u8; 32])
                .verifying_key()
                .to_bytes(),
        );
        let p384_key = PartyPublicKey::from_hex(P384_VECTOR_SPKI_HEX).unwrap();
        for key in [&ed, &p384_key] {
            assert_eq!(&PartyPublicKey::from_base58(&key.to_base58()).unwrap(), key);
            assert_eq!(
                &PartyPublicKey::from_base64url(&key.to_base64url()).unwrap(),
                key
            );
            assert_eq!(&PartyPublicKey::from_hex(&key.to_hex()).unwrap(), key);
            for pad in [" ", "\n", "\t"] {
                assert!(PartyPublicKey::from_base58(&format!("{pad}{}", key.to_base58())).is_err());
                assert!(PartyPublicKey::from_base58(&format!("{}{pad}", key.to_base58())).is_err());
                assert!(
                    PartyPublicKey::from_base64url(&format!("{pad}{}", key.to_base64url()))
                        .is_err()
                );
                assert!(
                    PartyPublicKey::from_base64url(&format!("{}{pad}", key.to_base64url()))
                        .is_err()
                );
                assert!(PartyPublicKey::from_hex(&format!("{pad}{}", key.to_hex())).is_err());
                assert!(PartyPublicKey::from_hex(&format!("{}{pad}", key.to_hex())).is_err());
            }
            let upper = key.to_hex().to_ascii_uppercase();
            let err = PartyPublicKey::from_hex(&upper).unwrap_err().to_string();
            assert!(err.contains("lowercase"), "{err}");

            let fingerprint = key.canton_fingerprint();
            assert!(
                key.matches_party_id(&format!("agent::{fingerprint}"))
                    .unwrap()
            );
            let upper_party = format!("agent::{}", fingerprint.to_ascii_uppercase());
            assert!(!key.matches_party_id(&upper_party).unwrap());
            assert!(
                !key.matches_party_id(&format!("agent::{fingerprint} "))
                    .unwrap()
            );
        }
    }

    #[test]
    fn key_specs_and_scheme_names() {
        assert_eq!(PartyKeySpec::Ed25519.signing_scheme(), "ed25519-sha256-v1");
        assert_eq!(
            PartyKeySpec::EcP384.signing_scheme(),
            "ecdsa-p384-sha256-v1"
        );
        assert_eq!(
            PartyKeySpec::MlDsa65.signing_scheme(),
            "ml-dsa-65-sha256-v1"
        );
        for spec in [
            PartyKeySpec::Ed25519,
            PartyKeySpec::EcP384,
            PartyKeySpec::MlDsa65,
        ] {
            assert_eq!(PartyKeySpec::parse(spec.as_str()).unwrap(), spec);
        }
        for alias in ["ML-DSA-65", "ml-dsa-65", "mldsa65", "ml_dsa_65", "mldsa-65"] {
            assert_eq!(PartyKeySpec::parse(alias).unwrap(), PartyKeySpec::MlDsa65);
        }
        for unknown in ["ml-dsa-44", "ml-dsa-87", "rsa", ""] {
            assert!(PartyKeySpec::parse(unknown).is_err(), "{unknown}");
        }
    }

    #[test]
    fn test_ml_dsa_65_sign_verify_pkcs8_and_fingerprint() {
        let seed = [0x42u8; 32];
        let (pk, sk) = ml_dsa_65::KG::keygen_from_seed(&seed);
        let pub_key = PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes()).unwrap();
        assert_eq!(pub_key.key_spec(), PartyKeySpec::MlDsa65);
        assert_eq!(pub_key.as_bytes().len(), ML_DSA_65_SPKI_LEN);
        assert!(pub_key.as_bytes().starts_with(&ML_DSA_65_SPKI_PREFIX));

        // Canton fingerprint hashes full 1974-byte SPKI with 0x0000000C
        let fp = pub_key.canton_fingerprint();
        assert!(fp.starts_with("1220"));
        assert_eq!(fp.len(), 68);
        assert!(pub_key.matches_party_id(&format!("pq::{fp}")).unwrap());

        // Canonical message sign + verify
        let canonical = b"msg_type=RegisterAgent\npublic_key=test\n";
        let sig_data = sign_canonical_ml_dsa_65(&sk, canonical).unwrap();
        assert_eq!(sig_data.signing_scheme, SIGNING_SCHEME_ML_DSA_65);
        verify_canonical_key(
            &pub_key,
            canonical,
            &sig_data.signature_b64,
            &sig_data.signing_scheme,
        )
        .unwrap();
        assert!(
            verify_canonical_key(
                &pub_key,
                b"tampered",
                &sig_data.signature_b64,
                SIGNING_SCHEME_ML_DSA_65
            )
            .is_err()
        );
        assert!(
            verify_canonical_key(
                &pub_key,
                canonical,
                &sig_data.signature_b64,
                SIGNING_SCHEME_ECDSA_P384
            )
            .is_err()
        );

        // Canton multihash sign + verify (Pure FIPS 204 ctx = "")
        let multihash = [0x12u8; 34];
        let canton_sig = sk.try_sign_with_seed(&[0u8; 32], &multihash, &[]).unwrap();
        verify_canton_hash_signature(&pub_key, &multihash, &BASE64.encode(canton_sig)).unwrap();

        // RFC 9881 PKCS#8 seed DER round-trip (54 bytes -> 72 Base64 chars)
        let seed_der = encode_ml_dsa_65_pkcs8_seed(&seed);
        assert_eq!(seed_der.len(), ML_DSA_65_PKCS8_SEED_DER_LEN);
        assert_eq!(BASE64.encode(&*seed_der).len(), 72);
        let parsed_seed = parse_ml_dsa_65_pkcs8_der(&*seed_der).unwrap();
        let (derived_pk, _) = parsed_seed.expand().unwrap();
        assert_eq!(derived_pk, pub_key);

        // RFC 9881 PEM round-trip
        let pem = format!(
            "-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            BASE64.encode(&*seed_der)
        );
        let (pem_pk, _) = parse_ml_dsa_65_pkcs8_pem(&pem).unwrap().expand().unwrap();
        assert_eq!(pem_pk, pub_key);

        // RFC 9881 `both` SEQUENCE { OCTET STRING(32), OCTET STRING(4032) }
        let expanded = sk.into_bytes();
        let mut both_seq = Vec::new();
        both_seq.extend_from_slice(&[0x30, 0x82, 0x0f, 0xe6]); // 34 + 4036 = 4070 = 0x0fe6
        both_seq.extend_from_slice(&[0x04, 0x20]);
        both_seq.extend_from_slice(&seed);
        both_seq.extend_from_slice(&[0x04, 0x82, 0x0f, 0xc0]); // 4032 = 0x0fc0
        both_seq.extend_from_slice(&expanded);
        let mut pki_both = Vec::new();
        // outer SEQUENCE len = 3 (ver) + 13 (alg) + 4 (04 82 xx yy) + 4074 = 4094 = 0x0ffe
        pki_both.extend_from_slice(&[0x30, 0x82, 0x0f, 0xfe]);
        pki_both.extend_from_slice(&[0x02, 0x01, 0x00]);
        pki_both.extend_from_slice(&[
            0x30, 0x0b, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x12,
        ]);
        pki_both.extend_from_slice(&[0x04, 0x82, 0x0f, 0xea]); // 4074 = 0x0fea
        pki_both.extend_from_slice(&both_seq);
        let (both_pk, _) = parse_ml_dsa_65_pkcs8_der(&pki_both).unwrap().expand().unwrap();
        assert_eq!(both_pk, pub_key);

        // Tampered `both` expanded key must be rejected
        let mut bad_both = pki_both.clone();
        let last = bad_both.len() - 1;
        bad_both[last] ^= 0x01;
        assert!(parse_ml_dsa_65_pkcs8_der(&bad_both).is_err());

        // RFC 9881 `expandedKey` OCTET STRING(4032)
        let mut pki_exp = Vec::new();
        // outer len = 3 + 13 + 4 + 4036 = 4056 = 0x0fd8
        pki_exp.extend_from_slice(&[0x30, 0x82, 0x0f, 0xd8]);
        pki_exp.extend_from_slice(&[0x02, 0x01, 0x00]);
        pki_exp.extend_from_slice(&[
            0x30, 0x0b, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x12,
        ]);
        pki_exp.extend_from_slice(&[0x04, 0x82, 0x0f, 0xc4]); // 4036 = 0x0fc4
        pki_exp.extend_from_slice(&[0x04, 0x82, 0x0f, 0xc0]);
        pki_exp.extend_from_slice(&expanded);
        let (exp_pk, _) = parse_ml_dsa_65_pkcs8_der(&pki_exp).unwrap().expand().unwrap();
        assert_eq!(exp_pk, pub_key);

        // Non-65 ML-DSA OID (ML-DSA-87 = 0x13) is detected & refused
        let mut wrong_oid = *seed_der;
        wrong_oid[17] = 0x13;
        assert!(is_non_65_ml_dsa_pkcs8_der(&wrong_oid));
        assert!(parse_ml_dsa_65_pkcs8_der(&wrong_oid).is_err());

        // RFC 5958 v1 [1] publicKey BIT STRING validation (M2)
        let raw_pk = *pub_key.ml_dsa_65_raw_bytes().unwrap();
        let build_v1 = |unused_bits: u8, pk_payload: &[u8]| {
            let mut body = Vec::new();
            body.extend_from_slice(&[0x02, 0x01, 0x01]); // version = 1
            body.extend_from_slice(&[
                0x30, 0x0b, 0x06, 0x09, 0x60, 0x86, 0x48, 0x01, 0x65, 0x03, 0x04, 0x03, 0x12,
            ]);
            body.extend_from_slice(&[0x04, 0x22, 0x80, 0x20]);
            body.extend_from_slice(&seed);
            let bits_len = 1 + pk_payload.len();
            body.push(0x81);
            if bits_len < 0x80 {
                body.push(bits_len as u8);
            } else if bits_len <= 0xff {
                body.push(0x81);
                body.push(bits_len as u8);
            } else {
                body.push(0x82);
                body.push((bits_len >> 8) as u8);
                body.push((bits_len & 0xff) as u8);
            }
            body.push(unused_bits);
            body.extend_from_slice(pk_payload);

            let mut out = vec![0x30];
            let body_len = body.len();
            if body_len < 0x80 {
                out.push(body_len as u8);
            } else if body_len <= 0xff {
                out.push(0x81);
                out.push(body_len as u8);
            } else {
                out.push(0x82);
                out.push((body_len >> 8) as u8);
                out.push((body_len & 0xff) as u8);
            }
            out.extend_from_slice(&body);
            out
        };
        let v1_valid = build_v1(0x00, &raw_pk);
        let (v1_pk, _) = parse_ml_dsa_65_pkcs8_der(&v1_valid).unwrap().expand().unwrap();
        assert_eq!(v1_pk, pub_key);

        // Wrong unused-bits byte rejected
        assert!(parse_ml_dsa_65_pkcs8_der(&build_v1(0x01, &raw_pk)).is_err());
        // Wrong publicKey length rejected
        assert!(parse_ml_dsa_65_pkcs8_der(&build_v1(0x00, &raw_pk[..100])).is_err());
        // Mismatched publicKey rejected
        let mut wrong_pk = raw_pk;
        wrong_pk[0] ^= 0xff;
        assert!(parse_ml_dsa_65_pkcs8_der(&build_v1(0x00, &wrong_pk)).is_err());
    }

    #[test]
    fn looks_like_der_private_key_detects_pkcs8_sec1_and_malformed_der() {
        let seed = [0x55u8; ML_DSA_65_SEED_LEN];
        let seed_der = encode_ml_dsa_65_pkcs8_seed(&seed);
        assert!(looks_like_der_private_key(&*seed_der));

        // Malformed ML-DSA-65 PKCS#8 with trailing byte must still be detected as DER
        let mut trailing = seed_der.to_vec();
        trailing.push(0x00);
        assert!(looks_like_der_private_key(&trailing));

        // Ed25519 PKCS#8 DER
        let ed_pkcs8 = [
            0x30, 0x2e, 0x02, 0x01, 0x00, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x04, 0x22,
            0x04, 0x20, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21,
            22, 23, 24, 25, 26, 27, 28, 29, 30, 31, 32,
        ];
        assert!(looks_like_der_private_key(&ed_pkcs8));

        // SEC1 ECPrivateKey DER (P-256)
        let mut sec1 = vec![0x30, 0x2e, 0x02, 0x01, 0x01, 0x04, 0x20];
        sec1.extend_from_slice(&[0x11u8; 32]);
        sec1.extend_from_slice(&[0xa0, 0x07, 0x06, 0x05, 0x2b, 0x81, 0x04, 0x00, 0x0a]);
        assert!(looks_like_der_private_key(&sec1));

        // EncryptedPrivateKeyInfo DER
        let enc_pkcs8 = [
            0x30, 0x0f, 0x30, 0x07, 0x06, 0x05, 0x2a, 0x86, 0x48, 0x86, 0xf7, 0x04, 0x04, 0xde,
            0xad, 0xbe, 0xef,
        ];
        assert!(looks_like_der_private_key(&enc_pkcs8));

        // Raw 32-byte and 64-byte Ed25519 keys (even starting with 0x30) must NOT match
        let mut raw32 = [0x30u8; 32];
        raw32[1] = 0x1e;
        assert!(!looks_like_der_private_key(&raw32));
        let mut raw64 = [0x77u8; 64];
        raw64[0] = 0x30;
        assert!(!looks_like_der_private_key(&raw64));
    }

    #[test]
    fn verify_persisted_fee_authorization_accepts_composite_2of2_and_rejects_tamper() {
        let p384_sk = p384::ecdsa::SigningKey::from_bytes((&[0x31u8; 48]).into()).unwrap();
        let p384_pk = PartyPublicKey::EcP384(
            p384_sk
                .verifying_key()
                .to_public_key_der()
                .unwrap()
                .as_bytes()
                .try_into()
                .unwrap(),
        );
        let (ml_pk_raw, ml_sk) = ml_dsa_65::KG::keygen_from_seed(&[0x42u8; 32]);
        let ml_pk = PartyPublicKey::from_ml_dsa_65_raw(&ml_pk_raw.into_bytes()).unwrap();

        let party_id = "comp-agent::1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let tx_id = "01999999-aaaa-7bbb-8ccc-dddddddddddd";
        let fees_json = r#"[{"type":"traffic","desc":"Canton traffic","amount":"0.25"}]"#;
        let canonical = canonical_tx_fees_authorization(party_id, tx_id, fees_json);

        let p384_sig = sign_canonical_p384(&p384_sk, &canonical).unwrap();
        let p384_der = BASE64.decode(&p384_sig.signature_b64).unwrap();
        let ml_sig = sign_canonical_ml_dsa_65(&ml_sk, &canonical).unwrap();
        let ml_bytes = BASE64.decode(&ml_sig.signature_b64).unwrap();
        let framed = encode_composite_p384_mldsa65_signature(&p384_der, &ml_bytes).unwrap();

        let row = PersistedFeeAuthorization {
            party_id: party_id.to_string(),
            nonce: tx_id.to_string(),
            msg_type: "TxFeesAuthorization".to_string(),
            context_json: None,
            fees_json: fees_json.to_string(),
            signature_b64: BASE64.encode(&framed),
            signing_scheme: SIGNING_SCHEME_COMPOSITE_P384_MLDSA65.to_string(),
            public_key_b64url: format!("{},{}", p384_pk.to_base64url(), ml_pk.to_base64url()),
        };
        verify_persisted_fee_authorization(&row).unwrap();

        let mut tampered = row.clone();
        tampered.fees_json = r#"[{"type":"traffic","desc":"Canton traffic","amount":"9.99"}]"#.to_string();
        assert!(verify_persisted_fee_authorization(&tampered).is_err());
    }
}
