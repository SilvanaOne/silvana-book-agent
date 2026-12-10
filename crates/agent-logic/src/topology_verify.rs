//! Verification of Canton onboarding topology transactions before multihash signing.
//! Ensures every transaction hashes to the multihash and binds only the agent's key.

use std::collections::BTreeSet;

use anyhow::{Result, bail, ensure};
use message_signing::PartyPublicKey;
use prost::Message;
use sha2::{Digest, Sha256};

/// Maximum topology transactions accepted in one onboarding response.
const MAX_TOPOLOGY_TX_COUNT: usize = 16;
/// Maximum byte length of a single serialized topology transaction.
const MAX_TOPOLOGY_TX_BYTES: usize = 64 * 1024;

/// Canton `HashPurpose.TopologyTransactionSignature` = 11.
const HASH_PURPOSE_TOPOLOGY_TX: u32 = 11;
/// Canton `HashPurpose.MultiTopologyTransaction` = 55.
const HASH_PURPOSE_MULTI_TOPOLOGY_TX: u32 = 55;
/// Multihash prefix for SHA-256 (algorithm code 0x12, length 32 = 0x20).
const MULTIHASH_SHA256_PREFIX: [u8; 2] = [0x12, 0x20];
/// Length of a Canton SHA-256 multihash (`0x12 0x20` + 32-byte digest).
const MULTIHASH_LEN: usize = 34;

/// Canton `UntypedVersionedMessage.version` for `com.digitalasset.canton.protocol.v30`.
const PROTO_VERSION_V30: i32 = 30;
/// Canton `UntypedVersionedMessage.version` for `com.digitalasset.canton.protocol.v31`.
const PROTO_VERSION_V31: i32 = 31;

/// Canton `TopologyChangeOp.TOPOLOGY_CHANGE_OP_ADD_REPLACE` = 1.
const TOPOLOGY_OP_ADD_REPLACE: i32 = 1;
/// Canton `ParticipantPermission.PARTICIPANT_PERMISSION_CONFIRMATION` = 2.
const PARTICIPANT_PERMISSION_CONFIRMATION: i32 = 2;
/// Canton `ParticipantPermission.PARTICIPANT_PERMISSION_OBSERVATION` = 3.
const PARTICIPANT_PERMISSION_OBSERVATION: i32 = 3;
/// Canton `v31.PartyToParticipant.HostingParticipant.HostingState.HOSTING_STATE_NOMINATED` = 1.
const HOSTING_STATE_NOMINATED: i32 = 1;
/// Canton `v31.PartyToParticipant.HostingParticipant.HostingState.HOSTING_STATE_FREEZING` = 2.
const HOSTING_STATE_FREEZING: i32 = 2;
/// Canton `com.digitalasset.canton.crypto.v30.CryptoKeyFormat.CRYPTO_KEY_FORMAT_DER` = 2.
const CRYPTO_KEY_FORMAT_DER: i32 = 2;
/// Canton `com.digitalasset.canton.crypto.v30.CryptoKeyFormat.CRYPTO_KEY_FORMAT_RAW` = 3.
const CRYPTO_KEY_FORMAT_RAW: i32 = 3;
/// Canton `com.digitalasset.canton.crypto.v30.CryptoKeyFormat.CRYPTO_KEY_FORMAT_DER_X509_SUBJECT_PUBLIC_KEY_INFO` = 4.
const CRYPTO_KEY_FORMAT_SPKI: i32 = 4;
/// Canton `com.digitalasset.canton.crypto.v30.SigningKeySpec.SIGNING_KEY_SPEC_EC_CURVE25519` = 1.
const SIGNING_KEY_SPEC_ED25519: i32 = 1;
/// Canton `com.digitalasset.canton.crypto.v30.SigningKeySpec.SIGNING_KEY_SPEC_EC_P384` = 3.
const SIGNING_KEY_SPEC_EC_P384: i32 = 3;
/// Canton `com.digitalasset.canton.crypto.v30.SigningKeySpec.SIGNING_KEY_SPEC_ML_DSA_65` = 5.
const SIGNING_KEY_SPEC_ML_DSA_65: i32 = 5;
/// Deprecated `com.digitalasset.canton.crypto.v30.SigningKeyScheme.SIGNING_KEY_SCHEME_ED25519` = 1.
const SIGNING_KEY_SCHEME_ED25519: i32 = 1;
/// Deprecated `com.digitalasset.canton.crypto.v30.SigningKeyScheme.SIGNING_KEY_SCHEME_EC_DSA_P384` = 3.
const SIGNING_KEY_SCHEME_EC_DSA_P384: i32 = 3;
/// Canton `com.digitalasset.canton.crypto.v30.SigningKeyUsage.SIGNING_KEY_USAGE_NAMESPACE` = 1.
const SIGNING_KEY_USAGE_NAMESPACE: i32 = 1;
/// Canton `com.digitalasset.canton.crypto.v30.SigningKeyUsage.SIGNING_KEY_USAGE_PROTOCOL` = 4.
const SIGNING_KEY_USAGE_PROTOCOL: i32 = 4;

/// 12-byte ASN.1 DER SubjectPublicKeyInfo prefix for Ed25519 (RFC 8410).
const ED25519_SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

#[derive(Clone, PartialEq, Message)]
struct UntypedVersionedMessage {
    #[prost(bytes = "vec", optional, tag = "1")]
    data: Option<Vec<u8>>,
    #[prost(int32, tag = "2")]
    version: i32,
}

#[derive(Clone, PartialEq, Message)]
struct SigningPublicKeyProto {
    #[prost(int32, tag = "2")]
    format: i32,
    #[prost(bytes = "vec", tag = "3")]
    public_key: Vec<u8>,
    #[prost(int32, tag = "4")]
    scheme: i32,
    #[prost(int32, repeated, tag = "5")]
    usage: Vec<i32>,
    #[prost(int32, tag = "6")]
    key_spec: i32,
}

#[derive(Clone, PartialEq, Message)]
struct SigningKeysWithThresholdProto {
    #[prost(message, repeated, tag = "1")]
    keys: Vec<SigningPublicKeyProto>,
    #[prost(uint32, tag = "2")]
    threshold: u32,
}

#[derive(Clone, PartialEq, Message)]
struct NamespaceDelegationProto {
    #[prost(string, tag = "1")]
    namespace: String,
    #[prost(message, optional, tag = "2")]
    target_key: Option<SigningPublicKeyProto>,
}

#[derive(Clone, PartialEq, Message)]
struct PartyToKeyMappingProto {
    #[prost(string, tag = "1")]
    party: String,
    #[prost(uint32, tag = "3")]
    threshold: u32,
    #[prost(message, repeated, tag = "4")]
    signing_keys: Vec<SigningPublicKeyProto>,
}

#[derive(Clone, PartialEq, Message)]
struct OnboardingMarkerProto {}

#[derive(Clone, PartialEq, Message)]
struct HostingParticipantV30Proto {
    #[prost(string, tag = "1")]
    participant_uid: String,
    #[prost(int32, tag = "2")]
    permission: i32,
    #[prost(message, optional, tag = "3")]
    onboarding: Option<OnboardingMarkerProto>,
}

#[derive(Clone, PartialEq, Message)]
struct PartyToParticipantV30Proto {
    #[prost(string, tag = "1")]
    party: String,
    #[prost(uint32, tag = "2")]
    threshold: u32,
    #[prost(message, repeated, tag = "3")]
    participants: Vec<HostingParticipantV30Proto>,
    #[prost(message, optional, tag = "6")]
    party_signing_keys: Option<SigningKeysWithThresholdProto>,
}

#[derive(Clone, PartialEq, Message)]
struct HostingParticipantV31Proto {
    #[prost(string, tag = "1")]
    participant_uid: String,
    #[prost(int32, tag = "2")]
    permission: i32,
    #[prost(int32, tag = "3")]
    state: i32,
}

#[derive(Clone, PartialEq, Message)]
struct PartyToParticipantV31Proto {
    #[prost(string, tag = "1")]
    party: String,
    #[prost(uint32, tag = "2")]
    threshold: u32,
    #[prost(message, repeated, tag = "3")]
    participants: Vec<HostingParticipantV31Proto>,
    #[prost(message, optional, tag = "4")]
    party_signing_keys: Option<SigningKeysWithThresholdProto>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum TopologyMappingKindV30 {
    #[prost(message, tag = "1")]
    NamespaceDelegation(NamespaceDelegationProto),
    #[prost(bytes, tag = "3")]
    DecentralizedNamespace(Vec<u8>),
    #[prost(bytes, tag = "4")]
    OwnerToKeyMapping(Vec<u8>),
    #[prost(bytes, tag = "5")]
    SynchronizerTrustCertificate(Vec<u8>),
    #[prost(bytes, tag = "6")]
    ParticipantPermission(Vec<u8>),
    #[prost(bytes, tag = "7")]
    PartyHostingLimits(Vec<u8>),
    #[prost(bytes, tag = "8")]
    VettedPackages(Vec<u8>),
    #[prost(message, tag = "9")]
    PartyToParticipant(PartyToParticipantV30Proto),
    #[prost(bytes, tag = "11")]
    SynchronizerParametersState(Vec<u8>),
    #[prost(bytes, tag = "12")]
    MediatorSynchronizerState(Vec<u8>),
    #[prost(bytes, tag = "13")]
    SequencerSynchronizerState(Vec<u8>),
    #[prost(bytes, tag = "15")]
    SequencingDynamicParametersState(Vec<u8>),
    #[prost(message, tag = "16")]
    PartyToKeyMapping(PartyToKeyMappingProto),
    #[prost(bytes, tag = "17")]
    LsuAnnouncement(Vec<u8>),
    #[prost(bytes, tag = "18")]
    SequencerConnectionSuccessor(Vec<u8>),
}

#[derive(Clone, PartialEq, Message)]
struct TopologyMappingV30Proto {
    #[prost(oneof = "TopologyMappingKindV30", tags = "1, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 15, 16, 17, 18")]
    mapping: Option<TopologyMappingKindV30>,
}

#[derive(Clone, PartialEq, Message)]
struct TopologyTransactionV30Proto {
    #[prost(int32, tag = "1")]
    operation: i32,
    #[prost(uint32, tag = "2")]
    serial: u32,
    #[prost(message, optional, tag = "3")]
    mapping: Option<TopologyMappingV30Proto>,
}

#[derive(Clone, PartialEq, prost::Oneof)]
enum TopologyMappingKindV31 {
    #[prost(message, tag = "1")]
    NamespaceDelegation(NamespaceDelegationProto),
    #[prost(bytes, tag = "3")]
    DecentralizedNamespace(Vec<u8>),
    #[prost(bytes, tag = "4")]
    OwnerToKeyMapping(Vec<u8>),
    #[prost(bytes, tag = "5")]
    SynchronizerTrustCertificate(Vec<u8>),
    #[prost(bytes, tag = "6")]
    ParticipantPermission(Vec<u8>),
    #[prost(bytes, tag = "7")]
    PartyHostingLimits(Vec<u8>),
    #[prost(bytes, tag = "8")]
    VettedPackages(Vec<u8>),
    #[prost(message, tag = "9")]
    PartyToParticipant(PartyToParticipantV31Proto),
    #[prost(bytes, tag = "11")]
    SynchronizerParametersState(Vec<u8>),
    #[prost(bytes, tag = "12")]
    MediatorSynchronizerState(Vec<u8>),
    #[prost(bytes, tag = "13")]
    SequencerSynchronizerState(Vec<u8>),
    #[prost(bytes, tag = "15")]
    SequencingDynamicParametersState(Vec<u8>),
    #[prost(message, tag = "16")]
    PartyToKeyMapping(PartyToKeyMappingProto),
    #[prost(bytes, tag = "17")]
    LsuAnnouncement(Vec<u8>),
    #[prost(bytes, tag = "18")]
    SequencerConnectionSuccessor(Vec<u8>),
}

#[derive(Clone, PartialEq, Message)]
struct TopologyMappingV31Proto {
    #[prost(oneof = "TopologyMappingKindV31", tags = "1, 3, 4, 5, 6, 7, 8, 9, 11, 12, 13, 15, 16, 17, 18")]
    mapping: Option<TopologyMappingKindV31>,
}

#[derive(Clone, PartialEq, Message)]
struct TopologyTransactionV31Proto {
    #[prost(int32, tag = "1")]
    operation: i32,
    #[prost(uint32, tag = "2")]
    serial: u32,
    #[prost(message, optional, tag = "3")]
    mapping: Option<TopologyMappingV31Proto>,
}

struct DecodedParticipant {
    permission: i32,
    state: Option<i32>,
}

struct DecodedPartyToParticipant {
    party: String,
    threshold: u32,
    participants: Vec<DecodedParticipant>,
    party_signing_keys: Option<SigningKeysWithThresholdProto>,
}

enum DecodedMapping {
    NamespaceDelegation(NamespaceDelegationProto),
    PartyToKeyMapping(PartyToKeyMappingProto),
    PartyToParticipant(DecodedPartyToParticipant),
    Other,
}

struct DecodedTopologyTx {
    operation: i32,
    serial: u32,
    mapping: DecodedMapping,
}

fn read_proto_varint(mut rest: &[u8]) -> Result<(u64, &[u8])> {
    let mut val = 0u64;
    for step in [0u32, 7, 14, 21, 28, 35, 42, 49, 56, 63] {
        let Some((&byte, tail)) = rest.split_first() else {
            bail!("refusing to sign: truncated protobuf varint");
        };
        rest = tail;
        if step == 63 && byte > 1 {
            bail!("refusing to sign: protobuf varint overflow");
        }
        val |= u64::from(byte & 0x7f) << step;
        if byte & 0x80 == 0 {
            return Ok((val, rest));
        }
    }
    bail!("refusing to sign: overlong protobuf varint")
}

fn read_proto_field(rest: &[u8]) -> Result<(u32, u8, &[u8], &[u8])> {
    let (key, after_key) = read_proto_varint(rest)?;
    let wire_type = (key & 0x07) as u8;
    let field_num = u32::try_from(key >> 3)
        .ok()
        .filter(|&n| n > 0)
        .ok_or_else(|| anyhow::anyhow!("refusing to sign: invalid protobuf field number"))?;
    match wire_type {
        0 => {
            let (_, tail) = read_proto_varint(after_key)?;
            Ok((field_num, wire_type, &[], tail))
        }
        1 => {
            let payload = after_key
                .get(..8)
                .ok_or_else(|| anyhow::anyhow!("refusing to sign: truncated 64-bit wire field"))?;
            let tail = after_key.get(8..).unwrap_or(&[]);
            Ok((field_num, wire_type, payload, tail))
        }
        2 => {
            let (len_u64, after_len) = read_proto_varint(after_key)?;
            let len = usize::try_from(len_u64)
                .map_err(|_| anyhow::anyhow!("refusing to sign: oversized wire field"))?;
            let payload = after_len.get(..len).ok_or_else(|| {
                anyhow::anyhow!("refusing to sign: truncated length-delimited wire field")
            })?;
            let tail = after_len.get(len..).unwrap_or(&[]);
            Ok((field_num, wire_type, payload, tail))
        }
        5 => {
            let payload = after_key
                .get(..4)
                .ok_or_else(|| anyhow::anyhow!("refusing to sign: truncated 32-bit wire field"))?;
            let tail = after_key.get(4..).unwrap_or(&[]);
            Ok((field_num, wire_type, payload, tail))
        }
        other => bail!("refusing to sign: unsupported protobuf wire type {other}"),
    }
}

/// Rejects unknown or duplicate wire fields on the outer UntypedVersionedMessage envelope.
fn validate_untyped_versioned_wire(mut rest: &[u8]) -> Result<()> {
    let mut saw_data = false;
    let mut saw_version = false;
    while !rest.is_empty() {
        let (field_num, wire_type, _, tail) = read_proto_field(rest)?;
        rest = tail;
        match (field_num, wire_type) {
            (1, 2) => {
                ensure!(
                    !saw_data,
                    "refusing to sign: duplicate data field in versioned topology wrapper"
                );
                saw_data = true;
            }
            (2, 0) => {
                ensure!(
                    !saw_version,
                    "refusing to sign: duplicate version field in versioned topology wrapper"
                );
                saw_version = true;
            }
            (num, wt) => bail!(
                "refusing to sign: unexpected field {num} (wire type {wt}) in versioned topology wrapper"
            ),
        }
    }
    Ok(())
}

/// Rejects unknown or duplicate wire fields on TopologyTransaction and TopologyMapping.
fn validate_topology_tx_wire(mut rest: &[u8]) -> Result<()> {
    let mut saw_op = false;
    let mut saw_serial = false;
    let mut mapping_payload: Option<&[u8]> = None;
    while !rest.is_empty() {
        let (field_num, wire_type, payload, tail) = read_proto_field(rest)?;
        rest = tail;
        match (field_num, wire_type) {
            (1, 0) => {
                ensure!(
                    !saw_op,
                    "refusing to sign: duplicate operation field in topology transaction"
                );
                saw_op = true;
            }
            (2, 0) => {
                ensure!(
                    !saw_serial,
                    "refusing to sign: duplicate serial field in topology transaction"
                );
                saw_serial = true;
            }
            (3, 2) => {
                ensure!(
                    mapping_payload.is_none(),
                    "refusing to sign: duplicate mapping field in topology transaction"
                );
                mapping_payload = Some(payload);
            }
            (num, wt) => bail!(
                "refusing to sign: unexpected field {num} (wire type {wt}) in topology transaction"
            ),
        }
    }
    if let Some(mut m_rest) = mapping_payload {
        let mut saw_mapping_field = false;
        while !m_rest.is_empty() {
            let (field_num, wire_type, _, tail) = read_proto_field(m_rest)?;
            m_rest = tail;
            ensure!(
                !saw_mapping_field,
                "refusing to sign: topology mapping contains multiple fields"
            );
            saw_mapping_field = true;
            ensure!(
                wire_type == 2,
                "refusing to sign: unexpected wire type {wire_type} in topology mapping"
            );
            ensure!(
                matches!(field_num, 1 | 3..=9 | 11..=13 | 15..=18),
                "refusing to sign: non-onboarding topology mapping tag {field_num}"
            );
        }
    }
    Ok(())
}

fn decode_topology_tx(version: i32, inner: &[u8]) -> Result<DecodedTopologyTx> {
    validate_topology_tx_wire(inner)?;
    match version {
        PROTO_VERSION_V30 => {
            let tx = TopologyTransactionV30Proto::decode(inner).map_err(|e| {
                anyhow::anyhow!("refusing to sign: invalid v30 TopologyTransaction: {e}")
            })?;
            let mapping = tx
                .mapping
                .and_then(|m| m.mapping)
                .ok_or_else(|| {
                    anyhow::anyhow!("refusing to sign: topology transaction has no mapping")
                })?;
            let decoded = match mapping {
                TopologyMappingKindV30::NamespaceDelegation(nsd) => {
                    DecodedMapping::NamespaceDelegation(nsd)
                }
                TopologyMappingKindV30::PartyToKeyMapping(p2k) => {
                    DecodedMapping::PartyToKeyMapping(p2k)
                }
                TopologyMappingKindV30::PartyToParticipant(p2p) => {
                    DecodedMapping::PartyToParticipant(DecodedPartyToParticipant {
                        party: p2p.party,
                        threshold: p2p.threshold,
                        participants: p2p
                            .participants
                            .into_iter()
                            .map(|p| DecodedParticipant {
                                permission: p.permission,
                                state: None,
                            })
                            .collect(),
                        party_signing_keys: p2p.party_signing_keys,
                    })
                }
                _ => DecodedMapping::Other,
            };
            Ok(DecodedTopologyTx {
                operation: tx.operation,
                serial: tx.serial,
                mapping: decoded,
            })
        }
        PROTO_VERSION_V31 => {
            let tx = TopologyTransactionV31Proto::decode(inner).map_err(|e| {
                anyhow::anyhow!("refusing to sign: invalid v31 TopologyTransaction: {e}")
            })?;
            let mapping = tx
                .mapping
                .and_then(|m| m.mapping)
                .ok_or_else(|| {
                    anyhow::anyhow!("refusing to sign: topology transaction has no mapping")
                })?;
            let decoded = match mapping {
                TopologyMappingKindV31::NamespaceDelegation(nsd) => {
                    DecodedMapping::NamespaceDelegation(nsd)
                }
                TopologyMappingKindV31::PartyToKeyMapping(p2k) => {
                    DecodedMapping::PartyToKeyMapping(p2k)
                }
                TopologyMappingKindV31::PartyToParticipant(p2p) => {
                    DecodedMapping::PartyToParticipant(DecodedPartyToParticipant {
                        party: p2p.party,
                        threshold: p2p.threshold,
                        participants: p2p
                            .participants
                            .into_iter()
                            .map(|p| DecodedParticipant {
                                permission: p.permission,
                                state: Some(p.state),
                            })
                            .collect(),
                        party_signing_keys: p2p.party_signing_keys,
                    })
                }
                _ => DecodedMapping::Other,
            };
            Ok(DecodedTopologyTx {
                operation: tx.operation,
                serial: tx.serial,
                mapping: decoded,
            })
        }
        other => bail!(
            "refusing to sign: unsupported Canton topology transaction proto version {other}"
        ),
    }
}

fn sha256_multihash(digest: impl IntoIterator<Item = u8>) -> [u8; MULTIHASH_LEN] {
    let mut out = [0u8; MULTIHASH_LEN];
    for (dst, src) in out
        .iter_mut()
        .zip(MULTIHASH_SHA256_PREFIX.into_iter().chain(digest))
    {
        *dst = src;
    }
    out
}

/// Computes Canton's per-transaction hash (`HashPurpose.TopologyTransactionSignature = 11`).
pub fn topology_transaction_hash(tx_bytes: &[u8]) -> [u8; MULTIHASH_LEN] {
    let mut hasher = Sha256::new();
    hasher.update(HASH_PURPOSE_TOPOLOGY_TX.to_be_bytes());
    hasher.update(tx_bytes);
    sha256_multihash(hasher.finalize())
}

fn check_topology_tx_bounds(topology_transactions: &[Vec<u8>]) -> Result<()> {
    ensure!(
        !topology_transactions.is_empty(),
        "topology_transactions must not be empty"
    );
    ensure!(
        topology_transactions.len() <= MAX_TOPOLOGY_TX_COUNT,
        "refusing to sign: too many topology transactions ({} > {})",
        topology_transactions.len(),
        MAX_TOPOLOGY_TX_COUNT
    );
    for tx in topology_transactions {
        ensure!(!tx.is_empty(), "refusing to sign: empty topology transaction");
        ensure!(
            tx.len() <= MAX_TOPOLOGY_TX_BYTES,
            "refusing to sign: topology transaction exceeds {} bytes (got {})",
            MAX_TOPOLOGY_TX_BYTES,
            tx.len()
        );
    }
    Ok(())
}

/// Computes Canton's combined multi-transaction hash (`HashPurpose.MultiTopologyTransaction = 55`).
pub fn compute_multi_transaction_hash(topology_transactions: &[Vec<u8>]) -> Result<[u8; MULTIHASH_LEN]> {
    check_topology_tx_bounds(topology_transactions)?;
    let unique_hashes: BTreeSet<[u8; MULTIHASH_LEN]> = topology_transactions
        .iter()
        .map(|tx| topology_transaction_hash(tx))
        .collect();
    let count = u32::try_from(unique_hashes.len())
        .map_err(|_| anyhow::anyhow!("too many topology transactions"))?;
    let hash_len = u32::try_from(MULTIHASH_LEN)
        .map_err(|_| anyhow::anyhow!("invalid multihash length"))?;

    let mut hasher = Sha256::new();
    hasher.update(HASH_PURPOSE_MULTI_TOPOLOGY_TX.to_be_bytes());
    hasher.update(count.to_be_bytes());
    for tx_hash in unique_hashes {
        hasher.update(hash_len.to_be_bytes());
        hasher.update(tx_hash);
    }
    Ok(sha256_multihash(hasher.finalize()))
}

fn signing_key_matches(proto_key: &SigningPublicKeyProto, expected: &PartyPublicKey) -> bool {
    match expected {
        PartyPublicKey::Ed25519(raw) => {
            if proto_key.key_spec != 0 {
                if proto_key.key_spec != SIGNING_KEY_SPEC_ED25519 {
                    return false;
                }
            } else if proto_key.scheme != 0 && proto_key.scheme != SIGNING_KEY_SCHEME_ED25519 {
                return false;
            }
            if proto_key.format == CRYPTO_KEY_FORMAT_RAW {
                return proto_key.public_key.as_slice() == raw.as_slice();
            }
            if proto_key.format == CRYPTO_KEY_FORMAT_SPKI {
                return proto_key
                    .public_key
                    .strip_prefix(&ED25519_SPKI_PREFIX)
                    .is_some_and(|rest| rest == raw.as_slice());
            }
            false
        }
        PartyPublicKey::EcP384(spki) => {
            if proto_key.key_spec != 0 {
                if proto_key.key_spec != SIGNING_KEY_SPEC_EC_P384 {
                    return false;
                }
            } else if proto_key.scheme != 0 && proto_key.scheme != SIGNING_KEY_SCHEME_EC_DSA_P384 {
                return false;
            }
            (proto_key.format == CRYPTO_KEY_FORMAT_SPKI
                || proto_key.format == CRYPTO_KEY_FORMAT_DER)
                && proto_key.public_key.as_slice() == spki.as_slice()
        }
        PartyPublicKey::MlDsa65(spki) => {
            if proto_key.key_spec != SIGNING_KEY_SPEC_ML_DSA_65 {
                return false;
            }
            (proto_key.format == CRYPTO_KEY_FORMAT_SPKI
                || proto_key.format == CRYPTO_KEY_FORMAT_DER)
                && proto_key.public_key.as_slice() == spki.as_slice()
        }
    }
}

fn verify_party_matches(
    party: &str,
    expected_key: &PartyPublicKey,
    expected_party_id: Option<&str>,
) -> Result<()> {
    ensure!(
        expected_key.matches_party_id(party).unwrap_or(false),
        "topology transaction party namespace does not match agent public key"
    );
    if let Some(expected) = expected_party_id {
        ensure!(
            party == expected,
            "topology transaction party does not match expected party_id"
        );
    }
    Ok(())
}

fn usage_allows(proto_key: &SigningPublicKeyProto, required_usage: i32) -> bool {
    proto_key.usage.is_empty() || proto_key.usage.contains(&required_usage)
}

/// Verifies `topology_transactions` match `expected_multihash`, use Canton wire v30 or v31,
/// and authorize only `expected_key` for initial onboarding (`serial = 1`, `ADD_REPLACE`).
pub fn verify_onboarding_topology(
    topology_transactions: &[Vec<u8>],
    expected_multihash: &[u8],
    expected_key: &PartyPublicKey,
    expected_party_id: Option<&str>,
) -> Result<()> {
    ensure!(
        !topology_transactions.is_empty(),
        "refusing to sign: server returned no topology transactions"
    );
    check_topology_tx_bounds(topology_transactions)?;
    ensure!(
        expected_multihash.len() == MULTIHASH_LEN,
        "refusing to sign: expected 34-byte multihash, got {}",
        expected_multihash.len()
    );

    let computed = compute_multi_transaction_hash(topology_transactions)?;
    ensure!(
        computed.as_slice() == expected_multihash,
        "refusing to sign: topology transactions do not match the server's multihash"
    );

    let expected_fp = expected_key.canton_fingerprint();
    let mut saw_our_key = false;

    for tx_bytes in topology_transactions {
        validate_untyped_versioned_wire(tx_bytes.as_slice())?;
        let wrapper = UntypedVersionedMessage::decode(tx_bytes.as_slice())
            .map_err(|e| anyhow::anyhow!("refusing to sign: invalid versioned topology tx: {e}"))?;
        let inner = wrapper
            .data
            .filter(|d| !d.is_empty())
            .ok_or_else(|| anyhow::anyhow!("refusing to sign: topology tx wrapper has no data"))?;
        let tx = decode_topology_tx(wrapper.version, inner.as_slice())?;

        ensure!(
            tx.operation == TOPOLOGY_OP_ADD_REPLACE,
            "refusing to sign: unexpected topology operation {}",
            tx.operation
        );
        ensure!(
            tx.serial == 1,
            "refusing to sign: unexpected topology serial {} (expected 1)",
            tx.serial
        );

        match tx.mapping {
            DecodedMapping::NamespaceDelegation(nsd) => {
                ensure!(
                    nsd.namespace == expected_fp,
                    "refusing to sign: NamespaceDelegation targets another namespace"
                );
                let target_key = nsd.target_key.as_ref().ok_or_else(|| {
                    anyhow::anyhow!("refusing to sign: NamespaceDelegation has no target_key")
                })?;
                ensure!(
                    signing_key_matches(target_key, expected_key),
                    "refusing to sign: NamespaceDelegation authorizes a foreign key"
                );
                ensure!(
                    usage_allows(target_key, SIGNING_KEY_USAGE_NAMESPACE),
                    "refusing to sign: NamespaceDelegation key omits NAMESPACE usage"
                );
                saw_our_key = true;
            }
            DecodedMapping::PartyToKeyMapping(p2k) => {
                verify_party_matches(&p2k.party, expected_key, expected_party_id)?;
                ensure!(
                    p2k.threshold == 1,
                    "refusing to sign: PartyToKeyMapping threshold {} != 1",
                    p2k.threshold
                );
                ensure!(
                    p2k.signing_keys.len() == 1,
                    "refusing to sign: PartyToKeyMapping lists {} keys (expected 1)",
                    p2k.signing_keys.len()
                );
                let only_key = p2k.signing_keys.first().ok_or_else(|| {
                    anyhow::anyhow!("refusing to sign: PartyToKeyMapping has no signing key")
                })?;
                ensure!(
                    signing_key_matches(only_key, expected_key),
                    "refusing to sign: PartyToKeyMapping authorizes a foreign key"
                );
                ensure!(
                    usage_allows(only_key, SIGNING_KEY_USAGE_PROTOCOL),
                    "refusing to sign: PartyToKeyMapping key omits PROTOCOL usage"
                );
                saw_our_key = true;
            }
            DecodedMapping::PartyToParticipant(p2p) => {
                verify_party_matches(&p2p.party, expected_key, expected_party_id)?;
                ensure!(
                    p2p.threshold >= 1,
                    "refusing to sign: PartyToParticipant threshold must be >= 1"
                );
                ensure!(
                    !p2p.participants.is_empty(),
                    "refusing to sign: PartyToParticipant has no hosting participants"
                );
                let mut confirming_count: usize = 0;
                for host in &p2p.participants {
                    ensure!(
                        host.permission == PARTICIPANT_PERMISSION_CONFIRMATION
                            || host.permission == PARTICIPANT_PERMISSION_OBSERVATION,
                        "refusing to sign: PartyToParticipant has unexpected participant permission {}",
                        host.permission
                    );
                    if let Some(state) = host.state {
                        ensure!(
                            state != HOSTING_STATE_NOMINATED && state != HOSTING_STATE_FREEZING,
                            "refusing to sign: PartyToParticipant participant is in non-hosting state {state}"
                        );
                    }
                    if host.permission == PARTICIPANT_PERMISSION_CONFIRMATION {
                        confirming_count = confirming_count.saturating_add(1);
                    }
                }
                ensure!(
                    confirming_count >= 1
                        && usize::try_from(p2p.threshold).is_ok_and(|t| t <= confirming_count),
                    "refusing to sign: PartyToParticipant confirmation threshold {} exceeds confirming hosts ({confirming_count})",
                    p2p.threshold
                );
                if let Some(skwt) = p2p.party_signing_keys.as_ref() {
                    ensure!(
                        skwt.threshold == 1,
                        "refusing to sign: PartyToParticipant signing threshold {} != 1",
                        skwt.threshold
                    );
                    ensure!(
                        skwt.keys.len() == 1,
                        "refusing to sign: PartyToParticipant lists {} signing keys (expected 1)",
                        skwt.keys.len()
                    );
                    let only_key = skwt.keys.first().ok_or_else(|| {
                        anyhow::anyhow!("refusing to sign: PartyToParticipant has no signing key")
                    })?;
                    ensure!(
                        signing_key_matches(only_key, expected_key),
                        "refusing to sign: PartyToParticipant authorizes a foreign signing key"
                    );
                    ensure!(
                        usage_allows(only_key, SIGNING_KEY_USAGE_PROTOCOL),
                        "refusing to sign: PartyToParticipant signing key omits PROTOCOL usage"
                    );
                    saw_our_key = true;
                }
            }
            DecodedMapping::Other => {
                bail!("refusing to sign: unexpected non-onboarding topology mapping")
            }
        }
    }

    ensure!(
        saw_our_key,
        "refusing to sign: topology transactions did not bind the agent's public key"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PARTICIPANT_PERMISSION_SUBMISSION: i32 = 1;
    const HOSTING_STATE_ACTIVE: i32 = 4;

    fn wrap_tx_v30(tx: TopologyTransactionV30Proto) -> Vec<u8> {
        UntypedVersionedMessage {
            data: Some(tx.encode_to_vec()),
            version: PROTO_VERSION_V30,
        }
        .encode_to_vec()
    }

    fn wrap_tx_v31(tx: TopologyTransactionV31Proto) -> Vec<u8> {
        UntypedVersionedMessage {
            data: Some(tx.encode_to_vec()),
            version: PROTO_VERSION_V31,
        }
        .encode_to_vec()
    }

    fn spki_for(key: &PartyPublicKey) -> SigningPublicKeyProto {
        let usage = vec![SIGNING_KEY_USAGE_NAMESPACE, 5, SIGNING_KEY_USAGE_PROTOCOL];
        match key {
            PartyPublicKey::Ed25519(raw) => {
                let mut spki = ED25519_SPKI_PREFIX.to_vec();
                spki.extend_from_slice(raw);
                SigningPublicKeyProto {
                    format: CRYPTO_KEY_FORMAT_SPKI,
                    public_key: spki,
                    scheme: 0,
                    usage,
                    key_spec: SIGNING_KEY_SPEC_ED25519,
                }
            }
            PartyPublicKey::EcP384(spki) => SigningPublicKeyProto {
                format: CRYPTO_KEY_FORMAT_SPKI,
                public_key: spki.to_vec(),
                scheme: 0,
                usage,
                key_spec: SIGNING_KEY_SPEC_EC_P384,
            },
            PartyPublicKey::MlDsa65(spki) => SigningPublicKeyProto {
                format: CRYPTO_KEY_FORMAT_SPKI,
                public_key: spki.to_vec(),
                scheme: 0,
                usage,
                key_spec: SIGNING_KEY_SPEC_ML_DSA_65,
            },
        }
    }

    fn push_varint(out: &mut Vec<u8>, mut v: usize) {
        while v >= 0x80 {
            out.push(((v & 0x7f) as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    fn push_ld(out: &mut Vec<u8>, tag_byte: u8, payload: &[u8]) {
        out.push(tag_byte);
        push_varint(out, payload.len());
        out.extend_from_slice(payload);
    }

    // Builds raw Canton wire bytes directly from proto tag numbers without prost::Message::encode.
    fn raw_canton_wire_p2p(version: u8, key: &PartyPublicKey, party_id: &str) -> Vec<u8> {
        let (spki_bytes, spec_val): (Vec<u8>, u8) = match key {
            PartyPublicKey::Ed25519(raw) => {
                let mut s = ED25519_SPKI_PREFIX.to_vec();
                s.extend_from_slice(raw);
                (s, 1)
            }
            PartyPublicKey::EcP384(spki) => (spki.to_vec(), 3),
            PartyPublicKey::MlDsa65(spki) => (spki.to_vec(), 5),
        };
        let mut pub_key = vec![0x10, 0x04];
        push_ld(&mut pub_key, 0x1a, &spki_bytes);
        push_ld(&mut pub_key, 0x2a, &[0x01, 0x05, 0x04]);
        pub_key.extend_from_slice(&[0x30, spec_val]);

        let mut skwt = Vec::new();
        push_ld(&mut skwt, 0x0a, &pub_key);
        skwt.extend_from_slice(&[0x10, 0x01]);

        let mut host = Vec::new();
        push_ld(&mut host, 0x0a, b"PAR::silvana::1220abcd");
        host.extend_from_slice(&[0x10, 0x02]);
        if version == 31 {
            host.extend_from_slice(&[0x18, 0x04]);
        }

        let mut p2p = Vec::new();
        push_ld(&mut p2p, 0x0a, party_id.as_bytes());
        p2p.extend_from_slice(&[0x10, 0x01]);
        push_ld(&mut p2p, 0x1a, &host);
        let keys_tag = if version == 30 { 0x32 } else { 0x22 };
        push_ld(&mut p2p, keys_tag, &skwt);

        let mut mapping = Vec::new();
        push_ld(&mut mapping, 0x4a, &p2p);

        let mut tx = vec![0x08, 0x01, 0x10, 0x01];
        push_ld(&mut tx, 0x1a, &mapping);

        let mut wrapper = Vec::new();
        push_ld(&mut wrapper, 0x0a, &tx);
        wrapper.extend_from_slice(&[0x10, version]);
        wrapper
    }

    fn sample_p384_key() -> PartyPublicKey {
        use p384::pkcs8::EncodePublicKey;
        let sk = p384::SecretKey::from_slice(&[0x22; 48]).unwrap();
        let spki: [u8; message_signing::P384_SPKI_LEN] = sk
            .public_key()
            .to_public_key_der()
            .unwrap()
            .as_bytes()
            .try_into()
            .unwrap();
        PartyPublicKey::EcP384(spki)
    }

    fn valid_v30_self_signed_p2p(key: &PartyPublicKey) -> (String, Vec<Vec<u8>>) {
        let fp = key.canton_fingerprint();
        let party_id = format!("agent::{fp}");
        let p2p = wrap_tx_v30(TopologyTransactionV30Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV30Proto {
                mapping: Some(TopologyMappingKindV30::PartyToParticipant(
                    PartyToParticipantV30Proto {
                        party: party_id.clone(),
                        threshold: 1,
                        participants: vec![HostingParticipantV30Proto {
                            participant_uid: "PAR::silvana::1220abcd".to_string(),
                            permission: PARTICIPANT_PERMISSION_CONFIRMATION,
                            onboarding: None,
                        }],
                        party_signing_keys: Some(SigningKeysWithThresholdProto {
                            keys: vec![spki_for(key)],
                            threshold: 1,
                        }),
                    },
                )),
            }),
        });
        (party_id, vec![p2p])
    }

    fn valid_v31_self_signed_p2p(key: &PartyPublicKey) -> (String, Vec<Vec<u8>>) {
        let fp = key.canton_fingerprint();
        let party_id = format!("agent::{fp}");
        let p2p = wrap_tx_v31(TopologyTransactionV31Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV31Proto {
                mapping: Some(TopologyMappingKindV31::PartyToParticipant(
                    PartyToParticipantV31Proto {
                        party: party_id.clone(),
                        threshold: 1,
                        participants: vec![HostingParticipantV31Proto {
                            participant_uid: "PAR::silvana::1220abcd".to_string(),
                            permission: PARTICIPANT_PERMISSION_CONFIRMATION,
                            state: HOSTING_STATE_ACTIVE,
                        }],
                        party_signing_keys: Some(SigningKeysWithThresholdProto {
                            keys: vec![spki_for(key)],
                            threshold: 1,
                        }),
                    },
                )),
            }),
        });
        (party_id, vec![p2p])
    }

    fn valid_legacy_3tx_v30(key: &PartyPublicKey) -> (String, Vec<Vec<u8>>) {
        let fp = key.canton_fingerprint();
        let party_id = format!("agent::{fp}");
        let pk = spki_for(key);
        let nsd = wrap_tx_v30(TopologyTransactionV30Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV30Proto {
                mapping: Some(TopologyMappingKindV30::NamespaceDelegation(
                    NamespaceDelegationProto {
                        namespace: fp,
                        target_key: Some(pk.clone()),
                    },
                )),
            }),
        });
        let p2k = wrap_tx_v30(TopologyTransactionV30Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV30Proto {
                mapping: Some(TopologyMappingKindV30::PartyToKeyMapping(
                    PartyToKeyMappingProto {
                        party: party_id.clone(),
                        threshold: 1,
                        signing_keys: vec![pk],
                    },
                )),
            }),
        });
        let p2p = wrap_tx_v30(TopologyTransactionV30Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV30Proto {
                mapping: Some(TopologyMappingKindV30::PartyToParticipant(
                    PartyToParticipantV30Proto {
                        party: party_id.clone(),
                        threshold: 1,
                        participants: vec![HostingParticipantV30Proto {
                            participant_uid: "PAR::silvana::1220abcd".to_string(),
                            permission: PARTICIPANT_PERMISSION_CONFIRMATION,
                            onboarding: None,
                        }],
                        party_signing_keys: None,
                    },
                )),
            }),
        });
        (party_id, vec![nsd, p2k, p2p])
    }

    #[test]
    fn valid_ed25519_and_p384_onboarding_topologies_verify_across_v30_and_v31() {
        assert_eq!(SIGNING_KEY_SPEC_ED25519, 1);
        assert_eq!(SIGNING_KEY_SPEC_EC_P384, 3);

        let ed = PartyPublicKey::Ed25519([0x11; 32]);
        let p384_key = sample_p384_key();

        for key in [&ed, &p384_key] {
            for (party, txs) in [
                valid_v30_self_signed_p2p(key),
                valid_v31_self_signed_p2p(key),
                valid_legacy_3tx_v30(key),
            ] {
                let mh = compute_multi_transaction_hash(&txs).unwrap();
                verify_onboarding_topology(&txs, &mh, key, Some(&party)).unwrap();
            }
        }
    }

    #[test]
    fn wrong_key_spec_or_wire_version_mismatch_is_refused() {
        let p384_key = sample_p384_key();
        let fp = p384_key.canton_fingerprint();
        let party_id = format!("agent::{fp}");

        // Canton enum value 4 is SECP256K1, not EC_P384 (3) — must be refused.
        let mut wrong_spec_pk = spki_for(&p384_key);
        wrong_spec_pk.key_spec = 4;
        let bad_spec_tx = wrap_tx_v31(TopologyTransactionV31Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV31Proto {
                mapping: Some(TopologyMappingKindV31::PartyToParticipant(
                    PartyToParticipantV31Proto {
                        party: party_id.clone(),
                        threshold: 1,
                        participants: vec![HostingParticipantV31Proto {
                            participant_uid: "PAR::silvana::1220abcd".to_string(),
                            permission: PARTICIPANT_PERMISSION_CONFIRMATION,
                            state: HOSTING_STATE_ACTIVE,
                        }],
                        party_signing_keys: Some(SigningKeysWithThresholdProto {
                            keys: vec![wrong_spec_pk],
                            threshold: 1,
                        }),
                    },
                )),
            }),
        });
        let bad_spec_txs = vec![bad_spec_tx];
        let bad_spec_mh = compute_multi_transaction_hash(&bad_spec_txs).unwrap();
        let err = verify_onboarding_topology(&bad_spec_txs, &bad_spec_mh, &p384_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("foreign signing key"), "{err}");

        // Version 30 wrapper wrapping a v31 inner message (keys at tag 4 instead of tag 6) must be refused.
        let v31_inner = TopologyTransactionV31Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV31Proto {
                mapping: Some(TopologyMappingKindV31::PartyToParticipant(
                    PartyToParticipantV31Proto {
                        party: party_id.clone(),
                        threshold: 1,
                        participants: vec![HostingParticipantV31Proto {
                            participant_uid: "PAR::silvana::1220abcd".to_string(),
                            permission: PARTICIPANT_PERMISSION_CONFIRMATION,
                            state: HOSTING_STATE_ACTIVE,
                        }],
                        party_signing_keys: Some(SigningKeysWithThresholdProto {
                            keys: vec![spki_for(&p384_key)],
                            threshold: 1,
                        }),
                    },
                )),
            }),
        }
        .encode_to_vec();
        let mismatched = vec![
            UntypedVersionedMessage {
                data: Some(v31_inner.clone()),
                version: PROTO_VERSION_V30,
            }
            .encode_to_vec(),
        ];
        let mismatched_mh = compute_multi_transaction_hash(&mismatched).unwrap();
        assert!(
            verify_onboarding_topology(&mismatched, &mismatched_mh, &p384_key, Some(&party_id))
                .is_err()
        );

        // Unsupported proto version (e.g. 32) must fail closed.
        let v32 = vec![
            UntypedVersionedMessage {
                data: Some(v31_inner),
                version: 32,
            }
            .encode_to_vec(),
        ];
        let v32_mh = compute_multi_transaction_hash(&v32).unwrap();
        let err = verify_onboarding_topology(&v32, &v32_mh, &p384_key, Some(&party_id)).unwrap_err();
        assert!(err.to_string().contains("unsupported Canton topology transaction proto version 32"), "{err}");
    }

    #[test]
    fn known_answer_v30_and_v31_wire_fixtures_and_multihashes_verify() {
        const ED_V30_PARTY: &str =
            "agent::12200205734e0ef4afadcf3873cafbb4b8954912a4eb6c11123340ab170e4302e477";
        const ED_V30_TX_HEX: &str = "0ab201080110011aab014aa8010a4b6167656e743a3a313232303032303537333465306566346166616463663338373363616662623462383935343931326134656236633131313233333430616231373065343330326534373710011a1a0a165041523a3a73696c76616e613a3a31323230616263641002323b0a3710041a2c302a300506032b657003210011111111111111111111111111111111111111111111111111111111111111112a0301050430011001101e";
        const ED_V30_MH_HEX: &str =
            "12209fa9ac18387560e277407b3894855c407af2f3312534ad71756fb1a39907dad6";
        const ED_V31_TX_HEX: &str = "0ab401080110011aad014aaa010a4b6167656e743a3a313232303032303537333465306566346166616463663338373363616662623462383935343931326134656236633131313233333430616231373065343330326534373710011a1c0a165041523a3a73696c76616e613a3a313232306162636410021804223b0a3710041a2c302a300506032b657003210011111111111111111111111111111111111111111111111111111111111111112a0301050430011001101f";
        const ED_V31_MH_HEX: &str =
            "12203e85e34289ba5e2ae1f022e5a1b7bb8a6729edfd9a16e8c2d9c7d1c71ad08790";
        const P384_SPKI_HEX: &str = "3076301006072a8648ce3d020106052b8104002203620004aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab73617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f";
        const P384_PARTY: &str =
            "agent::1220aeca7e02c7f4334e27651162ad72c6f1817608c556d4ea9442d455673d798d8a";
        const P384_V30_TX_HEX: &str = "0a8002080110011af9014af6010a4b6167656e743a3a313232306165636137653032633766343333346532373635313136326164373263366631383137363038633535366434656139343432643435353637336437393864386110011a1a0a165041523a3a73696c76616e613a3a313232306162636410023288010a830110041a783076301006072a8648ce3d020106052b8104002203620004aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab73617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f2a0301050430031001101e";
        const P384_V30_MH_HEX: &str =
            "1220f0ad50b2343a908275f03ae614d72994501b22f338e7bf68cf6f3f2684cc345a";
        const P384_V31_TX_HEX: &str = "0a8202080110011afb014af8010a4b6167656e743a3a313232306165636137653032633766343333346532373635313136326164373263366631383137363038633535366434656139343432643435353637336437393864386110011a1c0a165041523a3a73696c76616e613a3a3132323061626364100218042288010a830110041a783076301006072a8648ce3d020106052b8104002203620004aa87ca22be8b05378eb1c71ef320ad746e1d3b628ba79b9859f741e082542a385502f25dbf55296c3a545e3872760ab73617de4a96262c6f5d9e98bf9292dc29f8f41dbd289a147ce9da3113b5f0b8c00a60b1ce1d7e819d7a431d7c90ea0e5f2a0301050430031001101f";
        const P384_V31_MH_HEX: &str =
            "12200d847f90135f63aacb79cbab0ac8847d45cc8eecf22b5d39728b597fe6e0f20c";

        let ed_key = PartyPublicKey::Ed25519([0x11; 32]);
        let p384_key = PartyPublicKey::from_hex(P384_SPKI_HEX).unwrap();

        for (ver, key, party, tx_hex, mh_hex) in [
            (30u8, &ed_key, ED_V30_PARTY, ED_V30_TX_HEX, ED_V30_MH_HEX),
            (31u8, &ed_key, ED_V30_PARTY, ED_V31_TX_HEX, ED_V31_MH_HEX),
            (30u8, &p384_key, P384_PARTY, P384_V30_TX_HEX, P384_V30_MH_HEX),
            (31u8, &p384_key, P384_PARTY, P384_V31_TX_HEX, P384_V31_MH_HEX),
        ] {
            let built = raw_canton_wire_p2p(ver, key, party);
            assert_eq!(hex::encode(&built), tx_hex);
            let tx_bytes = hex::decode(tx_hex).unwrap();
            let mh_bytes = hex::decode(mh_hex).unwrap();
            assert_eq!(
                hex::encode(compute_multi_transaction_hash(std::slice::from_ref(&tx_bytes)).unwrap()),
                mh_hex
            );
            verify_onboarding_topology(&[tx_bytes], &mh_bytes, key, Some(party)).unwrap();
        }
    }

    #[test]
    fn mismatched_multihash_foreign_key_or_bad_usage_state_is_refused() {
        let our_key = PartyPublicKey::Ed25519([0x11; 32]);
        let other_key = PartyPublicKey::Ed25519([0x99; 32]);
        let (party_id, txs) = valid_legacy_3tx_v30(&our_key);
        let mut bad_mh = compute_multi_transaction_hash(&txs).unwrap();
        bad_mh[5] ^= 0xFF;
        assert!(verify_onboarding_topology(&txs, &bad_mh, &our_key, Some(&party_id)).is_err());

        // Independent raw Canton wire bytes (v30 tag 6 and v31 tag 4) for Ed25519 and P-384.
        let p384_key = sample_p384_key();
        for key in [&our_key, &p384_key] {
            let party = format!("agent::{}", key.canton_fingerprint());
            for version in [30u8, 31u8] {
                let raw_txs = vec![raw_canton_wire_p2p(version, key, &party)];
                let raw_mh = compute_multi_transaction_hash(&raw_txs).unwrap();
                verify_onboarding_topology(&raw_txs, &raw_mh, key, Some(&party)).unwrap();
            }
        }

        // Foreign key listed alongside our key in v31 PartyToParticipant is refused.
        let foreign_v31 = vec![wrap_tx_v31(TopologyTransactionV31Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV31Proto {
                mapping: Some(TopologyMappingKindV31::PartyToParticipant(
                    PartyToParticipantV31Proto {
                        party: party_id.clone(),
                        threshold: 1,
                        participants: vec![HostingParticipantV31Proto {
                            participant_uid: "PAR::silvana::1220abcd".to_string(),
                            permission: PARTICIPANT_PERMISSION_CONFIRMATION,
                            state: HOSTING_STATE_ACTIVE,
                        }],
                        party_signing_keys: Some(SigningKeysWithThresholdProto {
                            keys: vec![spki_for(&our_key), spki_for(&other_key)],
                            threshold: 1,
                        }),
                    },
                )),
            }),
        })];
        let foreign_v31_mh = compute_multi_transaction_hash(&foreign_v31).unwrap();
        let err = verify_onboarding_topology(&foreign_v31, &foreign_v31_mh, &our_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("lists 2 signing keys"), "{err}");

        // Reject Submission permission on hosting participant.
        let submission_v31 = vec![wrap_tx_v31(TopologyTransactionV31Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV31Proto {
                mapping: Some(TopologyMappingKindV31::PartyToParticipant(
                    PartyToParticipantV31Proto {
                        party: party_id.clone(),
                        threshold: 1,
                        participants: vec![HostingParticipantV31Proto {
                            participant_uid: "PAR::silvana::1220abcd".to_string(),
                            permission: PARTICIPANT_PERMISSION_SUBMISSION,
                            state: HOSTING_STATE_ACTIVE,
                        }],
                        party_signing_keys: Some(SigningKeysWithThresholdProto {
                            keys: vec![spki_for(&our_key)],
                            threshold: 1,
                        }),
                    },
                )),
            }),
        })];
        let sub_mh = compute_multi_transaction_hash(&submission_v31).unwrap();
        let err = verify_onboarding_topology(&submission_v31, &sub_mh, &our_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("participant permission 1"), "{err}");

        // Reject Nominated / Freezing hosting state and missing PROTOCOL key usage.
        for bad_state in [HOSTING_STATE_NOMINATED, HOSTING_STATE_FREEZING] {
            let frozen_v31 = vec![wrap_tx_v31(TopologyTransactionV31Proto {
                operation: TOPOLOGY_OP_ADD_REPLACE,
                serial: 1,
                mapping: Some(TopologyMappingV31Proto {
                    mapping: Some(TopologyMappingKindV31::PartyToParticipant(
                        PartyToParticipantV31Proto {
                            party: party_id.clone(),
                            threshold: 1,
                            participants: vec![HostingParticipantV31Proto {
                                participant_uid: "PAR::silvana::1220abcd".to_string(),
                                permission: PARTICIPANT_PERMISSION_CONFIRMATION,
                                state: bad_state,
                            }],
                            party_signing_keys: Some(SigningKeysWithThresholdProto {
                                keys: vec![spki_for(&our_key)],
                                threshold: 1,
                            }),
                        },
                    )),
                }),
            })];
            let mh = compute_multi_transaction_hash(&frozen_v31).unwrap();
            assert!(
                verify_onboarding_topology(&frozen_v31, &mh, &our_key, Some(&party_id)).is_err()
            );
        }

        let mut namespace_only = spki_for(&our_key);
        namespace_only.usage = vec![SIGNING_KEY_USAGE_NAMESPACE];
        let bad_usage = vec![wrap_tx_v31(TopologyTransactionV31Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV31Proto {
                mapping: Some(TopologyMappingKindV31::PartyToParticipant(
                    PartyToParticipantV31Proto {
                        party: party_id.clone(),
                        threshold: 1,
                        participants: vec![HostingParticipantV31Proto {
                            participant_uid: "PAR::silvana::1220abcd".to_string(),
                            permission: PARTICIPANT_PERMISSION_CONFIRMATION,
                            state: HOSTING_STATE_ACTIVE,
                        }],
                        party_signing_keys: Some(SigningKeysWithThresholdProto {
                            keys: vec![namespace_only],
                            threshold: 1,
                        }),
                    },
                )),
            }),
        })];
        let bad_usage_mh = compute_multi_transaction_hash(&bad_usage).unwrap();
        let err = verify_onboarding_topology(&bad_usage, &bad_usage_mh, &our_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("PROTOCOL usage"), "{err}");

        // Reject oversized transaction count or single transaction byte length.
        let too_many = vec![vec![1u8]; MAX_TOPOLOGY_TX_COUNT + 1];
        assert!(compute_multi_transaction_hash(&too_many).is_err());
        let too_big = vec![vec![1u8; MAX_TOPOLOGY_TX_BYTES + 1]];
        assert!(compute_multi_transaction_hash(&too_big).is_err());

        // Foreign key listed alongside our key in PartyToKeyMapping is refused.
        let foreign_p2k = wrap_tx_v30(TopologyTransactionV30Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV30Proto {
                mapping: Some(TopologyMappingKindV30::PartyToKeyMapping(
                    PartyToKeyMappingProto {
                        party: party_id.clone(),
                        threshold: 1,
                        signing_keys: vec![spki_for(&our_key), spki_for(&other_key)],
                    },
                )),
            }),
        });
        let foreign_txs = vec![txs[0].clone(), foreign_p2k, txs[2].clone()];
        let foreign_mh = compute_multi_transaction_hash(&foreign_txs).unwrap();
        let err = verify_onboarding_topology(&foreign_txs, &foreign_mh, &our_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("lists 2 keys"), "{err}");

        // Reject non-onboarding mapping (e.g. VettedPackages).
        let vetted = wrap_tx_v30(TopologyTransactionV30Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV30Proto {
                mapping: Some(TopologyMappingKindV30::VettedPackages(vec![1, 2, 3])),
            }),
        });
        let bad_kind = vec![txs[0].clone(), vetted];
        let bad_kind_mh = compute_multi_transaction_hash(&bad_kind).unwrap();
        let err = verify_onboarding_topology(&bad_kind, &bad_kind_mh, &our_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("non-onboarding"), "{err}");

        // Reject threshold > confirming_count.
        let high_threshold = vec![wrap_tx_v31(TopologyTransactionV31Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV31Proto {
                mapping: Some(TopologyMappingKindV31::PartyToParticipant(
                    PartyToParticipantV31Proto {
                        party: party_id.clone(),
                        threshold: 2,
                        participants: vec![HostingParticipantV31Proto {
                            participant_uid: "PAR::silvana::1220abcd".to_string(),
                            permission: PARTICIPANT_PERMISSION_CONFIRMATION,
                            state: HOSTING_STATE_ACTIVE,
                        }],
                        party_signing_keys: Some(SigningKeysWithThresholdProto {
                            keys: vec![spki_for(&our_key)],
                            threshold: 1,
                        }),
                    },
                )),
            }),
        })];
        let ht_mh = compute_multi_transaction_hash(&high_threshold).unwrap();
        let err = verify_onboarding_topology(&high_threshold, &ht_mh, &our_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("exceeds confirming hosts"), "{err}");

        // Reject NamespaceDelegation missing NAMESPACE usage and PartyToKeyMapping missing PROTOCOL usage.
        let mut proto_only = spki_for(&our_key);
        proto_only.usage = vec![SIGNING_KEY_USAGE_PROTOCOL];
        let bad_nsd = wrap_tx_v30(TopologyTransactionV30Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV30Proto {
                mapping: Some(TopologyMappingKindV30::NamespaceDelegation(
                    NamespaceDelegationProto {
                        namespace: our_key.canton_fingerprint(),
                        target_key: Some(proto_only),
                    },
                )),
            }),
        });
        let bad_nsd_txs = vec![bad_nsd, txs[1].clone(), txs[2].clone()];
        let bad_nsd_mh = compute_multi_transaction_hash(&bad_nsd_txs).unwrap();
        let err = verify_onboarding_topology(&bad_nsd_txs, &bad_nsd_mh, &our_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("NAMESPACE usage"), "{err}");

        let mut ns_only = spki_for(&our_key);
        ns_only.usage = vec![SIGNING_KEY_USAGE_NAMESPACE];
        let bad_p2k = wrap_tx_v30(TopologyTransactionV30Proto {
            operation: TOPOLOGY_OP_ADD_REPLACE,
            serial: 1,
            mapping: Some(TopologyMappingV30Proto {
                mapping: Some(TopologyMappingKindV30::PartyToKeyMapping(
                    PartyToKeyMappingProto {
                        party: party_id.clone(),
                        threshold: 1,
                        signing_keys: vec![ns_only],
                    },
                )),
            }),
        });
        let bad_p2k_txs = vec![txs[0].clone(), bad_p2k, txs[2].clone()];
        let bad_p2k_mh = compute_multi_transaction_hash(&bad_p2k_txs).unwrap();
        let err = verify_onboarding_topology(&bad_p2k_txs, &bad_p2k_mh, &our_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("PROTOCOL usage"), "{err}");

        // Reject unknown trailing oneof tags appended inside TopologyMapping (wire-tag shadowing).
        let base_nsd = TopologyMappingV30Proto {
            mapping: Some(TopologyMappingKindV30::NamespaceDelegation(
                NamespaceDelegationProto {
                    namespace: our_key.canton_fingerprint(),
                    target_key: Some(spki_for(&our_key)),
                },
            )),
        }
        .encode_to_vec();
        for unknown_tag in [2u32, 14u32, 99u32] {
            let mut shadowed_mapping = base_nsd.clone();
            prost::encoding::bytes::encode(unknown_tag, &vec![0x0au8, 0x01, 0x02], &mut shadowed_mapping);
            let mut raw_inner = Vec::new();
            prost::encoding::int32::encode(1, &TOPOLOGY_OP_ADD_REPLACE, &mut raw_inner);
            prost::encoding::uint32::encode(2, &1u32, &mut raw_inner);
            prost::encoding::bytes::encode(3, &shadowed_mapping, &mut raw_inner);
            let wrapped = UntypedVersionedMessage {
                data: Some(raw_inner),
                version: PROTO_VERSION_V30,
            }
            .encode_to_vec();
            let shadowed_txs = vec![wrapped, txs[1].clone(), txs[2].clone()];
            let shadowed_mh = compute_multi_transaction_hash(&shadowed_txs).unwrap();
            let err = verify_onboarding_topology(&shadowed_txs, &shadowed_mh, &our_key, Some(&party_id))
                .unwrap_err();
            assert!(err.to_string().contains("multiple fields"), "tag {unknown_tag}: {err}");
        }

        // Reject a single unknown mapping tag (e.g. tag 14).
        let mut unknown_only_mapping = Vec::new();
        prost::encoding::bytes::encode(14, &vec![0x01u8], &mut unknown_only_mapping);
        let mut unknown_only_inner = Vec::new();
        prost::encoding::int32::encode(1, &TOPOLOGY_OP_ADD_REPLACE, &mut unknown_only_inner);
        prost::encoding::uint32::encode(2, &1u32, &mut unknown_only_inner);
        prost::encoding::bytes::encode(3, &unknown_only_mapping, &mut unknown_only_inner);
        let unknown_only_tx = UntypedVersionedMessage {
            data: Some(unknown_only_inner),
            version: PROTO_VERSION_V30,
        }
        .encode_to_vec();
        let unknown_only_txs = vec![txs[0].clone(), unknown_only_tx];
        let unknown_only_mh = compute_multi_transaction_hash(&unknown_only_txs).unwrap();
        let err = verify_onboarding_topology(
            &unknown_only_txs,
            &unknown_only_mh,
            &our_key,
            Some(&party_id),
        )
        .unwrap_err();
        assert!(err.to_string().contains("non-onboarding"), "{err}");

        // Reject duplicate mapping field on TopologyTransaction and unknown field on outer wrapper.
        let mut dup_mapping_inner = Vec::new();
        prost::encoding::int32::encode(1, &TOPOLOGY_OP_ADD_REPLACE, &mut dup_mapping_inner);
        prost::encoding::uint32::encode(2, &1u32, &mut dup_mapping_inner);
        prost::encoding::bytes::encode(3, &base_nsd, &mut dup_mapping_inner);
        prost::encoding::bytes::encode(3, &base_nsd, &mut dup_mapping_inner);
        let dup_mapping_tx = UntypedVersionedMessage {
            data: Some(dup_mapping_inner),
            version: PROTO_VERSION_V30,
        }
        .encode_to_vec();
        let dup_txs = vec![dup_mapping_tx];
        let dup_mh = compute_multi_transaction_hash(&dup_txs).unwrap();
        let err = verify_onboarding_topology(&dup_txs, &dup_mh, &our_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("duplicate mapping"), "{err}");

        let mut extra_outer = txs[0].clone();
        prost::encoding::uint32::encode(9, &42u32, &mut extra_outer);
        let outer_txs = vec![extra_outer];
        let outer_mh = compute_multi_transaction_hash(&outer_txs).unwrap();
        let err = verify_onboarding_topology(&outer_txs, &outer_mh, &our_key, Some(&party_id))
            .unwrap_err();
        assert!(err.to_string().contains("versioned topology wrapper"), "{err}");
    }

    fn sample_ml_dsa_65_key(seed_byte: u8) -> PartyPublicKey {
        use fips204::ml_dsa_65;
        use fips204::traits::{KeyGen, SerDes};
        let (pk, _sk) = ml_dsa_65::KG::keygen_from_seed(&[seed_byte; 32]);
        PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes()).unwrap()
    }

    #[test]
    fn ml_dsa_65_v30_v31_and_legacy_3tx_topology_verify_and_reject_tamper() {
        let our_key = sample_ml_dsa_65_key(0x55);
        let other_key = sample_ml_dsa_65_key(0x66);

        for (party_id, txs) in [
            valid_v30_self_signed_p2p(&our_key),
            valid_v31_self_signed_p2p(&our_key),
            valid_legacy_3tx_v30(&our_key),
            (
                format!("agent::{}", our_key.canton_fingerprint()),
                vec![raw_canton_wire_p2p(
                    30,
                    &our_key,
                    &format!("agent::{}", our_key.canton_fingerprint()),
                )],
            ),
            (
                format!("agent::{}", our_key.canton_fingerprint()),
                vec![raw_canton_wire_p2p(
                    31,
                    &our_key,
                    &format!("agent::{}", our_key.canton_fingerprint()),
                )],
            ),
        ] {
            let mh = compute_multi_transaction_hash(&txs).unwrap();
            verify_onboarding_topology(&txs, &mh, &our_key, Some(&party_id)).unwrap();
            assert!(verify_onboarding_topology(&txs, &mh, &other_key, Some(&party_id)).is_err());
        }
    }
}
