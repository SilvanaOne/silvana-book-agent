//! Canton party ids `<hint>::1220<64 hex>` and the namespace of an Ed25519, P-384, or ML-DSA-65 key.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use sha2::{Digest, Sha256};

use crate::canon::values::{is_lower_hex, parse_hex_array};
use crate::error::{SignatureError, ValueError, ValueKind};
use crate::sig::ed25519::verify_ed25519_strict;
use crate::sig::mldsa65::{
    ML_DSA_65_SIGNATURE_LEN, ML_DSA_65_SPKI_LEN, parse_ml_dsa_65_spki, verify_ml_dsa_65,
};
use crate::sig::p384::{
    MAX_P384_DER_SIGNATURE, MIN_P384_DER_SIGNATURE, P384_SPKI_LEN, parse_p384_spki, verify_p384_der,
};

/// Longest party hint, in bytes.
pub const MAX_PARTY_HINT_LEN: usize = 185;
/// Byte length of a composite P-384 + ML-DSA-65 agent key:
/// `root_p384_spki (120) || root_mldsa65_spki (1974) || op_p384_spki (120) || op_mldsa65_spki (1974)`.
pub const COMPOSITE_P384_MLDSA65_KEY_LEN: usize = 4188;
const COMPOSITE_ROOT_P384_END: usize = P384_SPKI_LEN;
const COMPOSITE_ROOT_MLDSA_END: usize = COMPOSITE_ROOT_P384_END + ML_DSA_65_SPKI_LEN;
const COMPOSITE_OP_P384_END: usize = COMPOSITE_ROOT_MLDSA_END + P384_SPKI_LEN;
/// Smallest framed 2-of-2 composite signature (`u16_be(p384_len) || p384_der || mldsa65_sig`).
pub const MIN_COMPOSITE_SIGNATURE_BYTES: usize = 2 + MIN_P384_DER_SIGNATURE + ML_DSA_65_SIGNATURE_LEN;
/// Largest framed 2-of-2 composite signature (`u16_be(p384_len) || p384_der || mldsa65_sig`).
pub const MAX_COMPOSITE_SIGNATURE_BYTES: usize = 2 + MAX_P384_DER_SIGNATURE + ML_DSA_65_SIGNATURE_LEN;
/// Smallest dual-quorum `rotate_agent_key` signature (`u16_be(root_sig_len) || root_sig || new_op_sig`).
pub const MIN_COMPOSITE_ROTATION_SIGNATURE_BYTES: usize =
    2 + MIN_COMPOSITE_SIGNATURE_BYTES + MIN_COMPOSITE_SIGNATURE_BYTES;
/// Largest dual-quorum `rotate_agent_key` signature (`u16_be(root_sig_len) || root_sig || new_op_sig`).
pub const MAX_COMPOSITE_ROTATION_SIGNATURE_BYTES: usize =
    2 + MAX_COMPOSITE_SIGNATURE_BYTES + MAX_COMPOSITE_SIGNATURE_BYTES;
/// Longest agent signature `AgentKey::signature_len_ok` accepts for any key type, in bytes.
pub const MAX_AGENT_SIGNATURE_BYTES: usize = MAX_COMPOSITE_ROTATION_SIGNATURE_BYTES;
const ED25519_SIGNATURE_LEN: usize = 64;
const NAMESPACE_PREFIX: &str = "1220";
const FINGERPRINT_PURPOSE: [u8; 4] = [0x00, 0x00, 0x00, 0x0c];
const DECENTRALIZED_NS_PURPOSE: [u8; 4] = [0x00, 0x00, 0x00, 0x25];

/// `[A-Za-z0-9_-]{1,185}::1220[0-9a-f]{64}`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PartyId(String);

impl PartyId {
    pub fn parse(s: &str) -> Result<Self, ValueError> {
        let err = ValueError(ValueKind::Party);
        let (hint, namespace) = s.split_once("::").ok_or(err)?;
        let hint_ok = (1..=MAX_PARTY_HINT_LEN).contains(&hint.len())
            && hint
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
        let namespace_ok = namespace
            .strip_prefix(NAMESPACE_PREFIX)
            .is_some_and(|fp| fp.len() == 64 && is_lower_hex(fp));
        if hint_ok && namespace_ok {
            Ok(Self(s.to_owned()))
        } else {
            Err(err)
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn hint(&self) -> &str {
        self.0.split_once("::").map_or("", |(hint, _)| hint)
    }

    /// `1220` followed by the 64-hex key fingerprint.
    pub fn namespace(&self) -> &str {
        self.0
            .split_once("::")
            .map_or("", |(_, namespace)| namespace)
    }
}

impl fmt::Display for PartyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for PartyId {
    type Err = ValueError;

    fn from_str(s: &str) -> Result<Self, ValueError> {
        Self::parse(s)
    }
}

/// An agent's Canton party public key: 32-byte raw Ed25519, 120-byte DER SPKI P-384,
/// 1974-byte DER SPKI ML-DSA-65, or heap-allocated 4188-byte composite P-384+ML-DSA-65
/// (root pair + operational pair).
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentKey {
    Ed25519([u8; 32]),
    EcP384([u8; P384_SPKI_LEN]),
    MlDsa65([u8; ML_DSA_65_SPKI_LEN]),
    CompositeP384MlDsa65(Arc<[u8; COMPOSITE_P384_MLDSA65_KEY_LEN]>),
}

type CompositeSpkiParts<'a> = (&'a [u8], &'a [u8], &'a [u8], &'a [u8]);

fn split_composite_spki(
    raw: &[u8; COMPOSITE_P384_MLDSA65_KEY_LEN],
) -> Result<CompositeSpkiParts<'_>, SignatureError> {
    let root_p384 = raw
        .get(..COMPOSITE_ROOT_P384_END)
        .ok_or(SignatureError::InvalidPublicKey)?;
    let root_mldsa = raw
        .get(COMPOSITE_ROOT_P384_END..COMPOSITE_ROOT_MLDSA_END)
        .ok_or(SignatureError::InvalidPublicKey)?;
    let op_p384 = raw
        .get(COMPOSITE_ROOT_MLDSA_END..COMPOSITE_OP_P384_END)
        .ok_or(SignatureError::InvalidPublicKey)?;
    let op_mldsa = raw
        .get(COMPOSITE_OP_P384_END..)
        .ok_or(SignatureError::InvalidPublicKey)?;
    Ok((root_p384, root_mldsa, op_p384, op_mldsa))
}

fn validate_composite_spki(
    raw: &[u8; COMPOSITE_P384_MLDSA65_KEY_LEN],
) -> Result<(), SignatureError> {
    let (root_p384, root_mldsa, op_p384, op_mldsa) = split_composite_spki(raw)?;
    let _ = parse_p384_spki(root_p384)?;
    let _ = parse_ml_dsa_65_spki(root_mldsa)?;
    let _ = parse_p384_spki(op_p384)?;
    let _ = parse_ml_dsa_65_spki(op_mldsa)?;
    Ok(())
}

/// Encodes a 2-of-2 composite signature as `u16_be(p384_der.len()) || p384_der || mldsa65_sig`.
pub fn encode_composite_signature(
    p384_der: &[u8],
    mldsa65_sig: &[u8],
) -> Result<Vec<u8>, SignatureError> {
    if !(MIN_P384_DER_SIGNATURE..=MAX_P384_DER_SIGNATURE).contains(&p384_der.len())
        || mldsa65_sig.len() != ML_DSA_65_SIGNATURE_LEN
    {
        return Err(SignatureError::InvalidSignatureLength);
    }
    let len_u16 = u16::try_from(p384_der.len()).map_err(|_| SignatureError::InvalidSignatureLength)?;
    let total = 2usize
        .checked_add(p384_der.len())
        .and_then(|n| n.checked_add(mldsa65_sig.len()))
        .ok_or(SignatureError::InvalidSignatureLength)?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&len_u16.to_be_bytes());
    out.extend_from_slice(p384_der);
    out.extend_from_slice(mldsa65_sig);
    Ok(out)
}

fn decode_composite_signature(signature: &[u8]) -> Result<(&[u8], &[u8]), SignatureError> {
    if !(MIN_COMPOSITE_SIGNATURE_BYTES..=MAX_COMPOSITE_SIGNATURE_BYTES).contains(&signature.len()) {
        return Err(SignatureError::InvalidSignatureLength);
    }
    let len_bytes = signature
        .get(..2)
        .ok_or(SignatureError::InvalidSignatureLength)?;
    let len_arr: [u8; 2] = len_bytes
        .try_into()
        .map_err(|_| SignatureError::InvalidSignatureLength)?;
    let p384_len = usize::from(u16::from_be_bytes(len_arr));
    if !(MIN_P384_DER_SIGNATURE..=MAX_P384_DER_SIGNATURE).contains(&p384_len) {
        return Err(SignatureError::InvalidSignatureEncoding);
    }
    let p384_end = 2usize
        .checked_add(p384_len)
        .ok_or(SignatureError::InvalidSignatureEncoding)?;
    let expected_total = p384_end
        .checked_add(ML_DSA_65_SIGNATURE_LEN)
        .ok_or(SignatureError::InvalidSignatureEncoding)?;
    if signature.len() != expected_total {
        return Err(SignatureError::InvalidSignatureLength);
    }
    let p384_der = signature
        .get(2..p384_end)
        .ok_or(SignatureError::InvalidSignatureLength)?;
    let mldsa_sig = signature
        .get(p384_end..)
        .ok_or(SignatureError::InvalidSignatureLength)?;
    Ok((p384_der, mldsa_sig))
}

/// Encodes a dual-quorum `rotate_agent_key` signature as `u16_be(root_sig.len()) || root_sig || new_op_sig`.
pub fn encode_composite_rotation_signature(
    root_sig: &[u8],
    new_op_sig: &[u8],
) -> Result<Vec<u8>, SignatureError> {
    if !(MIN_COMPOSITE_SIGNATURE_BYTES..=MAX_COMPOSITE_SIGNATURE_BYTES).contains(&root_sig.len())
        || !(MIN_COMPOSITE_SIGNATURE_BYTES..=MAX_COMPOSITE_SIGNATURE_BYTES)
            .contains(&new_op_sig.len())
    {
        return Err(SignatureError::InvalidSignatureLength);
    }
    let len_u16 = u16::try_from(root_sig.len()).map_err(|_| SignatureError::InvalidSignatureLength)?;
    let total = 2usize
        .checked_add(root_sig.len())
        .and_then(|n| n.checked_add(new_op_sig.len()))
        .ok_or(SignatureError::InvalidSignatureLength)?;
    let mut out = Vec::with_capacity(total);
    out.extend_from_slice(&len_u16.to_be_bytes());
    out.extend_from_slice(root_sig);
    out.extend_from_slice(new_op_sig);
    Ok(out)
}

fn decode_composite_rotation_signature(signature: &[u8]) -> Result<(&[u8], &[u8]), SignatureError> {
    if !(MIN_COMPOSITE_ROTATION_SIGNATURE_BYTES..=MAX_COMPOSITE_ROTATION_SIGNATURE_BYTES)
        .contains(&signature.len())
    {
        return Err(SignatureError::InvalidSignatureLength);
    }
    let len_bytes = signature
        .get(..2)
        .ok_or(SignatureError::InvalidSignatureLength)?;
    let len_arr: [u8; 2] = len_bytes
        .try_into()
        .map_err(|_| SignatureError::InvalidSignatureLength)?;
    let root_len = usize::from(u16::from_be_bytes(len_arr));
    if !(MIN_COMPOSITE_SIGNATURE_BYTES..=MAX_COMPOSITE_SIGNATURE_BYTES).contains(&root_len) {
        return Err(SignatureError::InvalidSignatureEncoding);
    }
    let root_end = 2usize
        .checked_add(root_len)
        .ok_or(SignatureError::InvalidSignatureEncoding)?;
    let root_sig = signature
        .get(2..root_end)
        .ok_or(SignatureError::InvalidSignatureLength)?;
    let new_op_sig = signature
        .get(root_end..)
        .ok_or(SignatureError::InvalidSignatureLength)?;
    if !(MIN_COMPOSITE_SIGNATURE_BYTES..=MAX_COMPOSITE_SIGNATURE_BYTES).contains(&new_op_sig.len())
    {
        return Err(SignatureError::InvalidSignatureLength);
    }
    Ok((root_sig, new_op_sig))
}

fn verify_p384_and_mldsa65(
    p384_spki: &[u8],
    mldsa65_spki: &[u8],
    message: &[u8],
    signature: &[u8],
) -> Result<(), SignatureError> {
    let (p384_der, mldsa_sig) = decode_composite_signature(signature)?;
    let p384_pub = parse_p384_spki(p384_spki)?;
    let mldsa_pub = parse_ml_dsa_65_spki(mldsa65_spki)?;
    verify_p384_der(&p384_pub, message, p384_der)?;
    verify_ml_dsa_65(&mldsa_pub, message, mldsa_sig)?;
    Ok(())
}

impl AgentKey {
    /// Builds a composite 2-of-2 P-384 + ML-DSA-65 agent key from validated root and operational SPKIs.
    pub fn composite_p384_mldsa65(
        root_p384: &[u8; P384_SPKI_LEN],
        root_mldsa65: &[u8; ML_DSA_65_SPKI_LEN],
        op_p384: &[u8; P384_SPKI_LEN],
        op_mldsa65: &[u8; ML_DSA_65_SPKI_LEN],
    ) -> Result<Self, SignatureError> {
        let mut raw = [0u8; COMPOSITE_P384_MLDSA65_KEY_LEN];
        if let Some(dst) = raw.get_mut(..COMPOSITE_ROOT_P384_END) {
            for (d, &s) in dst.iter_mut().zip(root_p384.iter()) {
                *d = s;
            }
        }
        if let Some(dst) = raw.get_mut(COMPOSITE_ROOT_P384_END..COMPOSITE_ROOT_MLDSA_END) {
            for (d, &s) in dst.iter_mut().zip(root_mldsa65.iter()) {
                *d = s;
            }
        }
        if let Some(dst) = raw.get_mut(COMPOSITE_ROOT_MLDSA_END..COMPOSITE_OP_P384_END) {
            for (d, &s) in dst.iter_mut().zip(op_p384.iter()) {
                *d = s;
            }
        }
        if let Some(dst) = raw.get_mut(COMPOSITE_OP_P384_END..) {
            for (d, &s) in dst.iter_mut().zip(op_mldsa65.iter()) {
                *d = s;
            }
        }
        validate_composite_spki(&raw)?;
        Ok(Self::CompositeP384MlDsa65(Arc::new(raw)))
    }

    /// Parses raw Ed25519 (32 bytes), canonical P-384 SPKI (120 bytes), canonical ML-DSA-65 SPKI
    /// (1974 bytes), or composite P-384+ML-DSA-65 root+operational SPKIs (4188 bytes).
    pub fn from_bytes(bytes: &[u8]) -> Result<Self, SignatureError> {
        if let Ok(raw) = <[u8; 32]>::try_from(bytes) {
            return Ok(Self::Ed25519(raw));
        }
        if bytes.len() == P384_SPKI_LEN {
            let parsed = parse_p384_spki(bytes)?;
            return Ok(Self::EcP384(*parsed.spki()));
        }
        if bytes.len() == ML_DSA_65_SPKI_LEN {
            let parsed = parse_ml_dsa_65_spki(bytes)?;
            return Ok(Self::MlDsa65(*parsed.spki()));
        }
        if let Ok(raw) = <[u8; COMPOSITE_P384_MLDSA65_KEY_LEN]>::try_from(bytes) {
            validate_composite_spki(&raw)?;
            return Ok(Self::CompositeP384MlDsa65(Arc::new(raw)));
        }
        Err(SignatureError::InvalidPublicKey)
    }

    /// Parses lowercase hex: 64 chars for Ed25519, 240 chars for P-384 SPKI, 3948 chars for
    /// ML-DSA-65 SPKI, or 8376 chars for composite P-384+ML-DSA-65.
    pub fn parse_hex(s: &str) -> Result<Self, ValueError> {
        if s.len() == 64 {
            return parse_hex_array::<32>(s)
                .map(Self::Ed25519)
                .ok_or(ValueError(ValueKind::Hex32));
        }
        if s.len() == P384_SPKI_LEN.saturating_mul(2) {
            let raw = parse_hex_array::<P384_SPKI_LEN>(s).ok_or(ValueError(ValueKind::Spki))?;
            let parsed = parse_p384_spki(&raw).map_err(|_| ValueError(ValueKind::Spki))?;
            return Ok(Self::EcP384(*parsed.spki()));
        }
        if s.len() == ML_DSA_65_SPKI_LEN.saturating_mul(2) {
            let raw =
                parse_hex_array::<ML_DSA_65_SPKI_LEN>(s).ok_or(ValueError(ValueKind::Spki))?;
            let parsed = parse_ml_dsa_65_spki(&raw).map_err(|_| ValueError(ValueKind::Spki))?;
            return Ok(Self::MlDsa65(*parsed.spki()));
        }
        if s.len() == COMPOSITE_P384_MLDSA65_KEY_LEN.saturating_mul(2) {
            let raw = parse_hex_array::<COMPOSITE_P384_MLDSA65_KEY_LEN>(s)
                .ok_or(ValueError(ValueKind::Spki))?;
            validate_composite_spki(&raw).map_err(|_| ValueError(ValueKind::Spki))?;
            return Ok(Self::CompositeP384MlDsa65(Arc::new(raw)));
        }
        Err(ValueError(ValueKind::Hex32))
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Ed25519(raw) => raw.as_slice(),
            Self::EcP384(spki) => spki.as_slice(),
            Self::MlDsa65(spki) => spki.as_slice(),
            Self::CompositeP384MlDsa65(raw) => raw.as_slice(),
        }
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.as_bytes())
    }

    /// Longest `to_hex` of any key type.
    pub const fn max_hex_len() -> usize {
        const ED25519_HEX: usize = 64;
        const P384_HEX: usize = P384_SPKI_LEN * 2;
        const ML_DSA_65_HEX: usize = ML_DSA_65_SPKI_LEN * 2;
        const COMPOSITE_HEX: usize = COMPOSITE_P384_MLDSA65_KEY_LEN * 2;
        let max_ec = if ED25519_HEX > P384_HEX {
            ED25519_HEX
        } else {
            P384_HEX
        };
        let max_single = if max_ec > ML_DSA_65_HEX {
            max_ec
        } else {
            ML_DSA_65_HEX
        };
        if max_single > COMPOSITE_HEX {
            max_single
        } else {
            COMPOSITE_HEX
        }
    }

    /// True when `signature` has a length this key type signs with: 64 bytes for Ed25519,
    /// 8 to 104 bytes of DER for P-384, 3309 bytes for ML-DSA-65, or framed 2-of-2 / rotation
    /// signatures for composite P-384+ML-DSA-65.
    pub fn signature_len_ok(&self, signature: &[u8]) -> bool {
        match self {
            Self::Ed25519(_) => signature.len() == ED25519_SIGNATURE_LEN,
            Self::EcP384(_) => {
                (MIN_P384_DER_SIGNATURE..=MAX_P384_DER_SIGNATURE).contains(&signature.len())
            }
            Self::MlDsa65(_) => signature.len() == ML_DSA_65_SIGNATURE_LEN,
            Self::CompositeP384MlDsa65(_) => {
                (MIN_COMPOSITE_SIGNATURE_BYTES..=MAX_COMPOSITE_SIGNATURE_BYTES)
                    .contains(&signature.len())
                    || (MIN_COMPOSITE_ROTATION_SIGNATURE_BYTES
                        ..=MAX_COMPOSITE_ROTATION_SIGNATURE_BYTES)
                        .contains(&signature.len())
            }
        }
    }

    pub fn is_ed25519(&self) -> bool {
        matches!(self, Self::Ed25519(_))
    }

    pub fn is_p384(&self) -> bool {
        matches!(self, Self::EcP384(_))
    }

    pub fn is_ml_dsa_65(&self) -> bool {
        matches!(self, Self::MlDsa65(_))
    }

    pub fn is_composite(&self) -> bool {
        matches!(self, Self::CompositeP384MlDsa65(_))
    }

    /// Returns `(root_p384_spki, root_mldsa65_spki, op_p384_spki, op_mldsa65_spki)` for composite keys.
    pub fn composite_parts(&self) -> Option<CompositeSpkiParts<'_>> {
        match self {
            Self::CompositeP384MlDsa65(raw) => split_composite_spki(raw).ok(),
            Self::Ed25519(_) | Self::EcP384(_) | Self::MlDsa65(_) => None,
        }
    }

    /// Returns `(root_p384_spki, root_mldsa65_spki)` for composite keys.
    pub fn root_spki_bytes(&self) -> Option<(&[u8], &[u8])> {
        self.composite_parts().map(|(rp, rm, _, _)| (rp, rm))
    }

    /// Returns `(op_p384_spki, op_mldsa65_spki)` for composite keys.
    pub fn operational_spki_bytes(&self) -> Option<(&[u8], &[u8])> {
        self.composite_parts().map(|(_, _, op, om)| (op, om))
    }

    pub fn as_ed25519(&self) -> Option<&[u8; 32]> {
        match self {
            Self::Ed25519(raw) => Some(raw),
            Self::EcP384(_) | Self::MlDsa65(_) | Self::CompositeP384MlDsa65(_) => None,
        }
    }

    pub fn namespace(&self) -> String {
        namespace_for_key(self.as_bytes())
    }

    /// Verifies an agent signature over `message` under this key (for composite keys, verifies
    /// strictly BOTH operational keys: 2-of-2 P-384 + ML-DSA-65).
    pub fn verify(&self, message: &[u8], signature: &[u8]) -> Result<(), SignatureError> {
        match self {
            Self::Ed25519(raw) => verify_ed25519_strict(raw, message, signature),
            Self::EcP384(spki) => {
                let public = parse_p384_spki(spki)?;
                verify_p384_der(&public, message, signature)
            }
            Self::MlDsa65(spki) => {
                let public = parse_ml_dsa_65_spki(spki)?;
                verify_ml_dsa_65(&public, message, signature)
            }
            Self::CompositeP384MlDsa65(raw) => {
                let (_, _, op_p384, op_mldsa) = split_composite_spki(raw)?;
                verify_p384_and_mldsa65(op_p384, op_mldsa, message, signature)
            }
        }
    }

    /// Verifies a 2-of-2 root quorum signature over `message` (composite keys only).
    pub fn verify_root(&self, message: &[u8], signature: &[u8]) -> Result<(), SignatureError> {
        match self {
            Self::CompositeP384MlDsa65(raw) => {
                let (root_p384, root_mldsa, _, _) = split_composite_spki(raw)?;
                verify_p384_and_mldsa65(root_p384, root_mldsa, message, signature)
            }
            Self::Ed25519(_) | Self::EcP384(_) | Self::MlDsa65(_) => {
                Err(SignatureError::InvalidPublicKey)
            }
        }
    }

    /// Verifies a dual-quorum `rotate_agent_key` (or genesis `link`) signature:
    /// - When root SPKIs are unchanged (genesis `link` or operational rotation): current root 2-of-2 + new operational 2-of-2.
    /// - When root SPKIs change (root rotation): current root 2-of-2 + new root 2-of-2 (Proof-of-Possession of the new root keys).
    pub fn verify_rotation(
        &self,
        new_key: &AgentKey,
        message: &[u8],
        signature: &[u8],
    ) -> Result<(), SignatureError> {
        let Some(old_root) = self.root_spki_bytes() else {
            return Err(SignatureError::InvalidPublicKey);
        };
        let Some(new_root) = new_key.root_spki_bytes() else {
            return Err(SignatureError::InvalidPublicKey);
        };
        let (sig1, sig2) = decode_composite_rotation_signature(signature)?;
        self.verify_root(message, sig1)?;
        if old_root == new_root {
            new_key.verify(message, sig2)?;
        } else {
            new_key.verify_root(message, sig2)?;
        }
        Ok(())
    }
}

impl From<[u8; 32]> for AgentKey {
    fn from(raw: [u8; 32]) -> Self {
        Self::Ed25519(raw)
    }
}

impl AsRef<[u8]> for AgentKey {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

fn single_key_namespace(key: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(FINGERPRINT_PURPOSE);
    hasher.update(key);
    format!("{NAMESPACE_PREFIX}{}", hex::encode(hasher.finalize()))
}

/// Canton `DecentralizedNamespaceDefinition.computeNamespace` (`HashPurpose = 37`):
/// `1220` + SHA-256(`0x00000025_be32` || for each sorted distinct owner: `u32_be(len) || utf8`).
pub fn decentralized_namespace(owners: &[&str]) -> String {
    let mut sorted: Vec<&str> = owners.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    let mut hasher = Sha256::new();
    hasher.update(DECENTRALIZED_NS_PURPOSE);
    for owner in sorted {
        let len_u32 = u32::try_from(owner.len()).unwrap_or(u32::MAX);
        hasher.update(len_u32.to_be_bytes());
        hasher.update(owner.as_bytes());
    }
    format!("{NAMESPACE_PREFIX}{}", hex::encode(hasher.finalize()))
}

/// `1220` + lowercase hex of Canton's namespace for `key`:
/// - For single keys (32-byte Ed25519, 120-byte P-384 SPKI, 1974-byte ML-DSA-65 SPKI):
///   SHA-256(`00 00 00 0C || key`).
/// - For 4188-byte composite keys (`root_p384 || root_mldsa65 || op_p384 || op_mldsa65`):
///   Canton `DecentralizedNamespace` (`HashPurpose = 37`) over `[ns(root_p384), ns(root_mldsa65)]`.
pub fn namespace_for_key(key: &[u8]) -> String {
    if key.len() == COMPOSITE_P384_MLDSA65_KEY_LEN
        && let (Some(root_p384), Some(root_mldsa)) = (
            key.get(..COMPOSITE_ROOT_P384_END),
            key.get(COMPOSITE_ROOT_P384_END..COMPOSITE_ROOT_MLDSA_END),
        )
    {
        let ns1 = single_key_namespace(root_p384);
        let ns2 = single_key_namespace(root_mldsa);
        return decentralized_namespace(&[ns1.as_str(), ns2.as_str()]);
    }
    single_key_namespace(key)
}

/// True when the party's namespace is exactly the namespace of `key`.
pub fn verify_party_key(party: &PartyId, key: &[u8]) -> bool {
    party.namespace() == namespace_for_key(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit;

    const NS: &str = "12200123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

    #[test]
    fn party_grammar() {
        let hint185 = "h".repeat(185);
        let hint186 = "h".repeat(186);
        let accept = [
            format!("alice::{NS}"),
            format!("agent_1-x::{NS}"),
            format!("{hint185}::{NS}"),
        ];
        for s in &accept {
            let party = PartyId::parse(s).unwrap();
            assert_eq!(party.to_string(), *s);
            assert_eq!(party.namespace(), NS);
        }
        let refuse = [
            String::new(),
            NS.to_owned(),
            format!("::{NS}"),
            format!("alice:{NS}"),
            format!("alice::{}", NS.to_uppercase()),
            format!("alice::1221{}", &NS[4..]),
            format!("alice::{}", &NS[..67]),
            format!("alice::{NS}0"),
            format!("al ice::{NS}"),
            format!("alice::{NS} "),
            format!("al.ice::{NS}"),
            format!("a::b::{NS}"),
            format!("{hint186}::{NS}"),
            format!("caf\u{e9}::{NS}"),
        ];
        for s in &refuse {
            assert_eq!(
                PartyId::parse(s),
                Err(ValueError(ValueKind::Party)),
                "{s:?}"
            );
        }
        assert_eq!(PartyId::parse(&accept[0]).unwrap().hint(), "alice");
    }

    #[test]
    fn namespace_is_the_canton_fingerprint_of_the_key() {
        let key = testkit::agent_key().verifying_key().to_bytes();
        let mut preimage = vec![0u8, 0, 0, 12];
        preimage.extend_from_slice(&key);
        let expected = format!("1220{}", hex::encode(Sha256::digest(&preimage)));
        assert_eq!(namespace_for_key(&key), expected);
        let party = testkit::agent_party();
        assert!(verify_party_key(&party, &key));
        let other = testkit::ed_key(0x21).verifying_key().to_bytes();
        assert!(!verify_party_key(&party, &other));
    }

    #[test]
    fn p384_namespace_matches_the_fixed_vector() {
        // SPKI of the P-384 generator (scalar 1); the namespace was computed independently.
        let spki = hex::decode(concat!(
            "3076301006072a8648ce3d020106052b8104002203620004",
            "aa87ca22be8b05378eb1c71ef320ad746e1d3b62",
            "8ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab7",
            "3617de4a96262c6f5d9e98bf9292dc29f8f41dbd",
            "289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f",
        ))
        .unwrap();
        let expected = "1220aeca7e02c7f4334e27651162ad72c6f1817608c556d4ea9442d455673d798d8a";
        assert_eq!(namespace_for_key(&spki), expected);
        let key = AgentKey::from_bytes(&spki).unwrap();
        assert!(key.is_p384());
        assert_eq!(key.namespace(), expected);
    }

    #[test]
    fn signature_lengths_follow_the_key_type() {
        let ed25519 = AgentKey::Ed25519(testkit::agent_key().verifying_key().to_bytes());
        let p384 = AgentKey::EcP384(testkit::p384_spki(&testkit::p384_key()));
        let (_, _, mldsa_spki) = testkit::ml_dsa_65_keypair();
        let mldsa = AgentKey::MlDsa65(mldsa_spki);
        for (key, len, ok) in [
            (&ed25519, 64, true),
            (&ed25519, 0, false),
            (&ed25519, 63, false),
            (&ed25519, 65, false),
            (&ed25519, 104, false),
            (&p384, 8, true),
            (&p384, 64, true),
            (&p384, 104, true),
            (&p384, 0, false),
            (&p384, 7, false),
            (&p384, 105, false),
            (&mldsa, 3309, true),
            (&mldsa, 0, false),
            (&mldsa, 3308, false),
            (&mldsa, 3310, false),
        ] {
            let name = if key.is_ml_dsa_65() {
                "ml-dsa-65"
            } else if key.is_p384() {
                "p384"
            } else {
                "ed25519"
            };
            assert_eq!(key.signature_len_ok(&vec![7; len]), ok, "{name} {len}");
        }
        assert_eq!(MAX_AGENT_SIGNATURE_BYTES, 6832);
        for key in [&ed25519, &p384, &mldsa] {
            assert!(!key.signature_len_ok(&[7; MAX_AGENT_SIGNATURE_BYTES + 1]));
        }
    }

    #[test]
    fn max_hex_len_is_the_longest_key_hex() {
        let ed25519 = AgentKey::Ed25519(testkit::agent_key().verifying_key().to_bytes());
        let p384 = AgentKey::EcP384(testkit::p384_spki(&testkit::p384_key()));
        let (_, _, mldsa_spki) = testkit::ml_dsa_65_keypair();
        let mldsa = AgentKey::MlDsa65(mldsa_spki);
        let composite = AgentKey::composite_p384_mldsa65(
            &testkit::p384_spki(&testkit::p384_key()),
            &mldsa_spki,
            &testkit::p384_spki(&testkit::p384_key_from(0x62)),
            &mldsa_spki,
        )
        .unwrap();
        assert_eq!(ed25519.to_hex().len(), 64);
        assert_eq!(p384.to_hex().len(), 240);
        assert_eq!(mldsa.to_hex().len(), 3948);
        assert_eq!(composite.to_hex().len(), 8376);
        assert_eq!(AgentKey::max_hex_len(), 8376);
        // Exact Canton 3.7.7 HashPurpose = 37 vector from phase-3-composite-1pair.md
        let ns = decentralized_namespace(&[
            "122048423c224c3e2ce833d22dc0505fcb6f7a3582a316690a3ea15b4122d7faa979",
            "122019a05eb53ccc9a287fb58ef8f40825923934741551478a9473abd09b7a5e6e57",
        ]);
        assert_eq!(
            ns,
            "1220925ab7dcf0c2706348eb1e5750663443d1c1c29a0f4e2972b3588bbbae2007a4"
        );
    }
}
