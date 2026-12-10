//! Canton party ids `<hint>::1220<64 hex>` and the namespace of an Ed25519, P-384, or ML-DSA-65 key.

use std::fmt;
use std::str::FromStr;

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
/// Longest agent signature `AgentKey::signature_len_ok` accepts for any key type, in bytes.
pub const MAX_AGENT_SIGNATURE_BYTES: usize = ML_DSA_65_SIGNATURE_LEN;
const ED25519_SIGNATURE_LEN: usize = 64;
const NAMESPACE_PREFIX: &str = "1220";
const FINGERPRINT_PURPOSE: [u8; 4] = [0x00, 0x00, 0x00, 0x0c];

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

/// An agent's Canton party public key: 32-byte raw Ed25519, 120-byte DER SPKI P-384, or 1974-byte DER SPKI ML-DSA-65.
#[allow(clippy::large_enum_variant)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AgentKey {
    Ed25519([u8; 32]),
    EcP384([u8; P384_SPKI_LEN]),
    MlDsa65([u8; ML_DSA_65_SPKI_LEN]),
}

impl AgentKey {
    /// Parses raw Ed25519 (32 bytes), canonical P-384 SPKI (120 bytes), or canonical ML-DSA-65 SPKI (1974 bytes).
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
        Err(SignatureError::InvalidPublicKey)
    }

    /// Parses lowercase hex: 64 chars for Ed25519, 240 chars for P-384 SPKI, or 3948 chars for ML-DSA-65 SPKI.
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
        Err(ValueError(ValueKind::Hex32))
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Ed25519(raw) => raw.as_slice(),
            Self::EcP384(spki) => spki.as_slice(),
            Self::MlDsa65(spki) => spki.as_slice(),
        }
    }

    pub fn to_hex(&self) -> String {
        hex::encode(self.as_bytes())
    }

    /// Longest `to_hex` of any key type; every type states its length, with no wildcard arm.
    pub const fn max_hex_len() -> usize {
        const fn hex_len(key: &AgentKey) -> usize {
            match key {
                AgentKey::Ed25519(_) => 64,
                AgentKey::EcP384(_) => 240,
                AgentKey::MlDsa65(_) => 3948,
            }
        }
        let ed25519 = hex_len(&Self::Ed25519([0; 32]));
        let p384 = hex_len(&Self::EcP384([0; P384_SPKI_LEN]));
        let ml_dsa_65 = hex_len(&Self::MlDsa65([0; ML_DSA_65_SPKI_LEN]));
        let max_ec = if ed25519 > p384 { ed25519 } else { p384 };
        if max_ec > ml_dsa_65 {
            max_ec
        } else {
            ml_dsa_65
        }
    }

    /// True when `signature` has a length this key type signs with: 64 bytes for Ed25519,
    /// 8 to 104 bytes of DER for P-384, or 3309 bytes for ML-DSA-65.
    pub fn signature_len_ok(&self, signature: &[u8]) -> bool {
        match self {
            Self::Ed25519(_) => signature.len() == ED25519_SIGNATURE_LEN,
            Self::EcP384(_) => {
                (MIN_P384_DER_SIGNATURE..=MAX_P384_DER_SIGNATURE).contains(&signature.len())
            }
            Self::MlDsa65(_) => signature.len() == ML_DSA_65_SIGNATURE_LEN,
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

    pub fn as_ed25519(&self) -> Option<&[u8; 32]> {
        match self {
            Self::Ed25519(raw) => Some(raw),
            Self::EcP384(_) | Self::MlDsa65(_) => None,
        }
    }

    pub fn namespace(&self) -> String {
        namespace_for_key(self.as_bytes())
    }

    /// Verifies an agent signature over `message` under this key.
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
        }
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

/// `1220` + lowercase hex of SHA-256(00 00 00 0C || key), where `key` is the
/// raw 32-byte Ed25519 key or the 120-byte P-384 DER SPKI.
pub fn namespace_for_key(key: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(FINGERPRINT_PURPOSE);
    hasher.update(key);
    format!("{NAMESPACE_PREFIX}{}", hex::encode(hasher.finalize()))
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
            (ed25519, 64, true),
            (ed25519, 0, false),
            (ed25519, 63, false),
            (ed25519, 65, false),
            (ed25519, 104, false),
            (p384, 8, true),
            (p384, 64, true),
            (p384, 104, true),
            (p384, 0, false),
            (p384, 7, false),
            (p384, 105, false),
            (mldsa, 3309, true),
            (mldsa, 0, false),
            (mldsa, 3308, false),
            (mldsa, 3310, false),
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
        assert_eq!(MAX_AGENT_SIGNATURE_BYTES, 3309);
        for key in [ed25519, p384, mldsa] {
            assert!(!key.signature_len_ok(&[7; MAX_AGENT_SIGNATURE_BYTES + 1]));
        }
    }

    #[test]
    fn max_hex_len_is_the_longest_key_hex() {
        let ed25519 = AgentKey::Ed25519(testkit::agent_key().verifying_key().to_bytes());
        let p384 = AgentKey::EcP384(testkit::p384_spki(&testkit::p384_key()));
        let (_, _, mldsa_spki) = testkit::ml_dsa_65_keypair();
        let mldsa = AgentKey::MlDsa65(mldsa_spki);
        assert_eq!(ed25519.to_hex().len(), 64);
        assert_eq!(p384.to_hex().len(), 240);
        assert_eq!(mldsa.to_hex().len(), 3948);
        assert_eq!(AgentKey::max_hex_len(), 3948);
    }
}
