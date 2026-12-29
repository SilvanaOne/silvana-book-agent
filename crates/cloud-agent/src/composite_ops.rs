//! Composite 2-of-2 (`ECDSA P-384 + FIPS 204 ML-DSA-65`) onboarding, key rotation,
//! cold-root detachment, and multi-node hosting CLI operations.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clap::Subcommand;
use prost::Message;
use sha2::{Digest, Sha256};

use agent_logic::config::{
    BaseConfig, decode_party_private_key, decode_public_key, derive_party_public_key,
    load_composite_party_key_from_lookup,
};
use agent_logic::secret::{CompositeSealedKey, SealedPartyKey, Zeroizing};
use agent_logic::signer::{
    AgentSigner, OpCertBundle, PersistedRootLink, SessionManager, save_op_cert_bundle,
};
use agent_logic::topology_verify::{
    ExpectedHost, PartyToParticipantSummary, verify_composite_onboarding_txs,
    verify_hosting_update_tx, verify_operational_rotation_tx, verify_root_rotation_txs,
};
use message_signing::agent_session::{OperationalKeyCert, RootRotationLink};
use message_signing::{PartyKeySpec, PartyPublicKey};
use orderbook_proto::ledger::{
    ExecuteKeyRotationResponse, GetPartyTopologyStateResponse, HostingParticipantState,
    HostingPermission, HostingTarget, HostingUpdateKind, MessageSignature,
    OnboardingStatus as ProtoOnboardingStatus, PartyKeySpec as ProtoPartyKeySpec,
    PublicKeyDescriptor, RegisterCompositeAgentRequest, RotationTarget, SignedTopologyTx,
    SubmitCompositeOnboardingSignaturesRequest, SubmitHostingProposalResponse,
    d_app_provider_service_client::DAppProviderServiceClient,
};

use crate::control::prompt::{Prompter, Terminal, Yes, confirm_typed};
use crate::hosting_script::{
    HostingBundleParams, PinnedHost, update_acs_snapshot_sha256, write_hosting_bundle,
};
use crate::{
    DAppProviderClient, OnboardPolling, OnboardTarget, UsdcxOnboarding, complete_ledger_onboarding,
    complete_pending_after_registration, create_onboarding_channel, fetch_agent_config,
    maybe_write_agent_toml, persist_registration_artifacts, print_onboarding_complete, print_pins,
    skip_onboarding_invite_link, split_onboarding_invite, start_usdcx_onboarding,
    wait_usdcx_onboarding_confirmation, write_party_agent, write_server_config_to_env,
};

/// Subcommands under `cloud-agent key`.
#[derive(Subcommand, Debug, Clone)]
pub enum KeyCommands {
    /// Display root & operational key fingerprints, specs, DND/PTP serials, cold-root status, and session ID
    Status {
        /// Path to cold-storage root keys `.env` file when root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
    },
    /// Zero-downtime operational 2-of-2 (P-384 + ML-DSA-65) key rotation (serial + 1)
    #[command(after_help = SIGN_SERIAL_HELP)]
    RotateOperational {
        /// Path to cold-storage root keys `.env` file when root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
    },
    /// Replace lost or exposed operational keys using only the root keys (PTP serial + 1); the old
    /// operational keys take no part. Run it again to resume
    #[command(after_help = SIGN_SERIAL_HELP)]
    RecoverOperational {
        /// Path to cold-storage root keys `.env` file when root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
        /// The ledger's current DND serial, when no op-cert.json names it
        #[arg(long, requires = "ptp_serial")]
        dnd_serial: Option<u32>,
        /// The ledger's current PTP serial, when no op-cert.json names it
        #[arg(long, requires = "dnd_serial")]
        ptp_serial: Option<u32>,
    },
    /// Root 2-of-2 (P-384 + ML-DSA-65) key rotation (DND serial + 1; PartyId stays permanent)
    RotateRoot {
        /// Path to current cold-storage root keys `.env` file when root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
        /// New file (mode `0600`) for the new root private keys instead of `.env`; an existing file is never replaced
        #[arg(long)]
        detach_out: Option<PathBuf>,
        /// When current root keys are detached (cold root), explicitly store the new root private keys online in `.env`
        #[arg(long)]
        keep_root_online: bool,
        /// Allow rotating root keys while unlinked in `agent-control` (prevents linking `agent-control` later)
        #[arg(long)]
        allow_unlinked_root_rotation: bool,
    },
    /// Move PARTY_AGENT_ROOT_*_PRIVATE_KEY out of `.env` into a `0600` cold backup file
    DetachRoot {
        /// New file for the detached root private keys (mode `0600`); an existing file is never replaced
        #[arg(long)]
        out: PathBuf,
    },
    /// Recover and finish an interrupted key rotation by checking live Canton blockchain state against `.env.staged-root.<ts>` or `.env.staged-op.<ts>`
    FinishStaged {
        /// Explicit staged key file path (auto-discovered beside `.env` when omitted)
        #[arg(long)]
        staged_file: Option<PathBuf>,
        /// Path to cold-storage root keys `.env` file when previous root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
        /// For staged root rotation: write the new root private keys into a new `0600` cold file and remove root private keys from `.env`
        #[arg(long)]
        detach_out: Option<PathBuf>,
        /// For staged root rotation when root keys were detached: explicitly store the new root private keys online in `.env`
        #[arg(long)]
        keep_root_online: bool,
        /// Remove the staged file ONLY after live Canton blockchain confirms the previous serial/keys are still active and >= 180s elapsed
        #[arg(long)]
        discard_uncommitted: bool,
    },
}

/// Subcommands under `cloud-agent hosting`.
#[derive(Subcommand, Debug, Clone)]
pub enum HostingCommands {
    /// Show live synchronizer PartyToParticipant hosts, permissions, states, threshold, and pending proposals
    Status,
    /// Propose adding an external confirming or observing participant and emit an auditable `join-hosting.ts` bundle
    #[command(after_help = SIGN_SERIAL_HELP)]
    Add {
        /// External Canton participant UID (`PAR::...`)
        #[arg(long)]
        participant_uid: String,
        /// Permission: `confirm` or `observe`
        #[arg(long, value_parser = ["confirm", "observe"])]
        permission: String,
        /// Output directory for the auditable TypeScript bundle (default: `./hosting-bundle-s<serial>`)
        #[arg(long)]
        out_dir: Option<PathBuf>,
        /// Path to cold-storage root keys `.env` file when root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
        /// Required Daml package ID(s) that the external host must have vetted (repeatable)
        #[arg(long = "require-package-id")]
        required_package_ids: Vec<String>,
    },
    /// Export gzipped ACS snapshot for post-onboarding CONFIRMATION hosting and update `join-hosting.ts`
    ExportAcs {
        /// Target external participant UID (`PAR::...`)
        #[arg(long)]
        participant_uid: String,
        /// Bundle directory containing `join-hosting.ts` (writes `acs-snapshot.gz` here)
        #[arg(long)]
        out_dir: PathBuf,
        /// Optional activation ledger offset (defaults to current ledger end from topology state)
        #[arg(long)]
        begin_offset_exclusive: Option<i64>,
    },
    /// Update PartyToParticipant confirmation threshold unilaterally (0 participant signatures required)
    #[command(after_help = SIGN_SERIAL_HELP)]
    SetThreshold {
        /// New confirmation threshold M (1..=confirming hosts)
        #[arg(long)]
        confirmation_threshold: u32,
        /// Path to cold-storage root keys `.env` file when root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
    },
    /// Unilaterally remove a hosting participant (0 signatures required from the removed host)
    #[command(after_help = SIGN_SERIAL_HELP)]
    Remove {
        /// Participant UID to remove (`PAR::...`)
        #[arg(long)]
        participant_uid: String,
        /// Optional updated confirmation threshold (defaults to current threshold clamped to remaining confirmers)
        #[arg(long)]
        confirmation_threshold: Option<u32>,
        /// Path to cold-storage root keys `.env` file when root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
    },
    /// Regenerate the auditable `join-hosting.ts` bundle for a pending proposal on the synchronizer
    GenerateScript {
        /// Pending PartyToParticipant proposal serial
        #[arg(long)]
        serial: u32,
        /// Target external Canton participant UID (`PAR::...`)
        #[arg(long)]
        participant_uid: String,
        /// Permission: `confirm` or `observe`
        #[arg(long, value_parser = ["confirm", "observe"])]
        permission: String,
        /// Set when the pending proposal enables onboarding=true (post-onboarding CONFIRMATION catch-up)
        #[arg(long)]
        onboarding: bool,
        /// Confirmation threshold pinned in the proposal (defaults to current live threshold)
        #[arg(long)]
        confirmation_threshold: Option<u32>,
        /// Output directory for the auditable TypeScript bundle
        #[arg(long)]
        out_dir: PathBuf,
        /// Required Daml package ID(s) that the external host must have vetted (repeatable)
        #[arg(long = "require-package-id")]
        required_package_ids: Vec<String>,
    },
}

/// Optional multi-host arguments passed to `cloud-agent onboard --key-spec composite`.
#[derive(Clone, Debug, Default)]
pub struct CompositeOnboardOptions {
    pub confirming_hosts: Vec<String>,
    pub observing_hosts: Vec<String>,
    pub confirmation_threshold: Option<u32>,
    pub hosting_bundle_dir: Option<PathBuf>,
    pub required_package_ids: Vec<String>,
    pub no_link: bool,
}

fn pending_hosting_offset_path(base_dir: &Path) -> PathBuf {
    base_dir.join("control").join("pending-hosting-offset.json")
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct PendingHostingOffset {
    participant_uid: String,
    serial: u32,
    begin_offset_exclusive: i64,
}

fn parse_pending_hosting_offsets(raw: &[u8]) -> Result<BTreeMap<String, PendingHostingOffset>> {
    let value: serde_json::Value = serde_json::from_slice(raw)?;
    let obj = value
        .as_object()
        .ok_or_else(|| anyhow!("invalid pending-hosting-offset.json: expected JSON object"))?;
    let mut map = BTreeMap::new();
    // Transparent backward-compatible deserialization of legacy single-object JSON:
    // { "participant_uid": "...", "serial": 2, "begin_offset_exclusive": 123 }
    if let (Some(uid_raw), Some(offset)) = (
        obj.get("participant_uid").and_then(serde_json::Value::as_str),
        obj.get("begin_offset_exclusive")
            .and_then(serde_json::Value::as_i64),
    ) {
        let uid = normalize_participant_uid_arg(uid_raw);
        let serial = obj
            .get("serial")
            .and_then(serde_json::Value::as_u64)
            .and_then(|s| u32::try_from(s).ok())
            .unwrap_or(0);
        if !uid.is_empty() && offset > 0 {
            map.insert(
                uid.clone(),
                PendingHostingOffset {
                    participant_uid: uid,
                    serial,
                    begin_offset_exclusive: offset,
                },
            );
        }
        return Ok(map);
    }
    for (key, entry_val) in obj {
        let entry = entry_val.as_object().ok_or_else(|| {
            anyhow!("invalid pending-hosting-offset.json entry for {key}: expected JSON object")
        })?;
        let uid_raw = entry
            .get("participant_uid")
            .and_then(serde_json::Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(key.as_str());
        let uid = normalize_participant_uid_arg(uid_raw);
        let serial = entry
            .get("serial")
            .and_then(serde_json::Value::as_u64)
            .and_then(|s| u32::try_from(s).ok())
            .unwrap_or(0);
        let offset = entry
            .get("begin_offset_exclusive")
            .and_then(serde_json::Value::as_i64)
            .unwrap_or(0);
        if !uid.is_empty() && offset > 0 {
            map.insert(
                uid.clone(),
                PendingHostingOffset {
                    participant_uid: uid,
                    serial,
                    begin_offset_exclusive: offset,
                },
            );
        }
    }
    Ok(map)
}

fn serialize_pending_hosting_offsets(
    offsets: &BTreeMap<String, PendingHostingOffset>,
) -> Result<Vec<u8>> {
    let mut root = serde_json::Map::new();
    for (key, record) in offsets {
        root.insert(
            key.clone(),
            serde_json::json!({
                "participant_uid": record.participant_uid,
                "serial": record.serial,
                "begin_offset_exclusive": record.begin_offset_exclusive,
            }),
        );
    }
    Ok(serde_json::to_vec_pretty(&serde_json::Value::Object(root))?)
}

fn save_pending_hosting_offset(base_dir: &Path, record: PendingHostingOffset) -> Result<()> {
    let offset_path = pending_hosting_offset_path(base_dir);
    let mut offsets = match std::fs::read(&offset_path) {
        Ok(raw) => parse_pending_hosting_offsets(&raw).unwrap_or_default(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => BTreeMap::new(),
        Err(e) => {
            return Err(e).with_context(|| format!("cannot read {}", offset_path.display()));
        }
    };
    let key = normalize_participant_uid_arg(&record.participant_uid);
    offsets.insert(
        key.clone(),
        PendingHostingOffset {
            participant_uid: key,
            serial: record.serial,
            begin_offset_exclusive: record.begin_offset_exclusive,
        },
    );
    let bytes = serialize_pending_hosting_offsets(&offsets)?;
    write_file_mode_0600(&offset_path, &bytes)
}

fn load_pending_hosting_offset(
    base_dir: &Path,
    participant_uid: &str,
) -> Result<PendingHostingOffset> {
    let offset_path = pending_hosting_offset_path(base_dir);
    let raw = std::fs::read(&offset_path).with_context(|| {
        format!(
            "missing --begin-offset-exclusive and could not read {} (pass the pre-activation offset printed by `cloud-agent hosting add`)",
            offset_path.display()
        )
    })?;
    let offsets = parse_pending_hosting_offsets(&raw)
        .with_context(|| format!("failed parsing {}", offset_path.display()))?;
    let key = normalize_participant_uid_arg(participant_uid);
    let record = offsets.get(&key).cloned().ok_or_else(|| {
        let saved: Vec<&str> = offsets.keys().map(String::as_str).collect();
        anyhow!(
            "no saved pending offset for {key} in {} (saved hosts: {}); pass --begin-offset-exclusive explicitly",
            offset_path.display(),
            if saved.is_empty() {
                "none".to_string()
            } else {
                saved.join(", ")
            }
        )
    })?;
    ensure!(
        record.begin_offset_exclusive > 0,
        "saved pending offset for {key} in {} is invalid ({}); pass --begin-offset-exclusive explicitly",
        offset_path.display(),
        record.begin_offset_exclusive
    );
    Ok(record)
}

/// Ensure no pending `PartyToParticipant` proposals or in-flight `ONBOARDING` hosts exist before
/// proposing a new hosting mutation (`add`, `set-threshold`, or `remove`).
/// When `allow_onboarding_uid` is `Some(uid)` (used by `remove`), that specific host is allowed to
/// be in `ONBOARDING` state so a stalled onboarding can be cancelled via `hosting remove`.
pub(crate) fn ensure_no_conflicting_hosting_state(
    state: &GetPartyTopologyStateResponse,
    allow_onboarding_uid: Option<&str>,
    operation: &str,
) -> Result<()> {
    if !state.pending_proposals.is_empty() {
        let serials: Vec<String> = state
            .pending_proposals
            .iter()
            .map(|p| format!("serial={} ({})", p.serial, hex::encode(&p.tx_hash)))
            .collect();
        bail!(
            "refusing `hosting {operation}`: {} pending PartyToParticipant proposal(s) already exist \
             on the synchronizer ({}); resolve or wait for existing proposal(s) before submitting \
             a new hosting change (`cloud-agent hosting status`)",
            state.pending_proposals.len(),
            serials.join(", ")
        );
    }
    let onboarding_hosts: Vec<&str> = state
        .hosts
        .iter()
        .filter(|h| h.state == HostingParticipantState::Onboarding as i32)
        .filter(|h| {
            allow_onboarding_uid
                .is_none_or(|allowed| normalize_participant_uid_arg(&h.participant_uid) != allowed)
        })
        .map(|h| h.participant_uid.as_str())
        .collect();
    if !onboarding_hosts.is_empty() {
        bail!(
            "refusing `hosting {operation}`: host(s) {} are currently in ONBOARDING state (ACS \
             catch-up incomplete); finish onboarding or remove the stalled host before making \
             another hosting change (`cloud-agent hosting status`)",
            onboarding_hosts.join(", ")
        );
    }
    Ok(())
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpUntypedVersionedMessage {
    #[prost(bytes = "vec", optional, tag = "1")]
    data: Option<Vec<u8>>,
    #[prost(int32, tag = "2")]
    version: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpSigningPublicKeyProto {
    #[prost(bytes = "vec", tag = "3")]
    public_key: Vec<u8>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpSigningKeysWithThresholdProto {
    #[prost(message, repeated, tag = "1")]
    keys: Vec<PtpSigningPublicKeyProto>,
    #[prost(uint32, tag = "2")]
    threshold: u32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpOnboardingMarkerProto {}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpHostingParticipantV30Proto {
    #[prost(string, tag = "1")]
    participant_uid: String,
    #[prost(int32, tag = "2")]
    permission: i32,
    #[prost(message, optional, tag = "3")]
    onboarding: Option<PtpOnboardingMarkerProto>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpPartyToParticipantV30Proto {
    #[prost(string, tag = "1")]
    party: String,
    #[prost(uint32, tag = "2")]
    threshold: u32,
    #[prost(message, repeated, tag = "3")]
    participants: Vec<PtpHostingParticipantV30Proto>,
    #[prost(message, optional, tag = "6")]
    party_signing_keys: Option<PtpSigningKeysWithThresholdProto>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpTopologyMappingV30Proto {
    #[prost(message, optional, tag = "9")]
    party_to_participant: Option<PtpPartyToParticipantV30Proto>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpTopologyTransactionV30Proto {
    #[prost(int32, tag = "1")]
    operation: i32,
    #[prost(uint32, tag = "2")]
    serial: u32,
    #[prost(message, optional, tag = "3")]
    mapping: Option<PtpTopologyMappingV30Proto>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpHostingParticipantV31Proto {
    #[prost(string, tag = "1")]
    participant_uid: String,
    #[prost(int32, tag = "2")]
    permission: i32,
    #[prost(int32, tag = "3")]
    state: i32,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpPartyToParticipantV31Proto {
    #[prost(string, tag = "1")]
    party: String,
    #[prost(uint32, tag = "2")]
    threshold: u32,
    #[prost(message, repeated, tag = "3")]
    participants: Vec<PtpHostingParticipantV31Proto>,
    #[prost(message, optional, tag = "4")]
    party_signing_keys: Option<PtpSigningKeysWithThresholdProto>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpTopologyMappingV31Proto {
    #[prost(message, optional, tag = "9")]
    party_to_participant: Option<PtpPartyToParticipantV31Proto>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct PtpTopologyTransactionV31Proto {
    #[prost(int32, tag = "1")]
    operation: i32,
    #[prost(uint32, tag = "2")]
    serial: u32,
    #[prost(message, optional, tag = "3")]
    mapping: Option<PtpTopologyMappingV31Proto>,
}

struct DecodedPendingPtpProposal {
    tx_hash_hex: String,
    target_permission: String,
    target_onboarding_flag: bool,
    confirmation_threshold: u32,
    other_hosts: Vec<PinnedHost>,
    operational_key_fingerprints: Option<Vec<String>>,
}

fn canton_perm_str_from_wire(permission: i32) -> Result<&'static str> {
    match permission {
        2 => Ok("PARTICIPANT_PERMISSION_CONFIRMATION"),
        3 => Ok("PARTICIPANT_PERMISSION_OBSERVATION"),
        other => bail!(
            "pending PartyToParticipant proposal has unsupported participant permission {other}"
        ),
    }
}

fn canton_fingerprint_for_proto_key(proto_key: &PtpSigningPublicKeyProto) -> Result<String> {
    if let Ok(pk) = PartyPublicKey::from_bytes(&proto_key.public_key) {
        return Ok(pk.canton_fingerprint());
    }
    const ED25519_SPKI_PREFIX: [u8; 12] = [
        0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
    ];
    if let Some(raw) = proto_key.public_key.strip_prefix(&ED25519_SPKI_PREFIX)
        && let Ok(pk) = PartyPublicKey::from_bytes(raw)
    {
        return Ok(pk.canton_fingerprint());
    }
    bail!(
        "unsupported or invalid operational signing key in pending PartyToParticipant proposal ({} bytes)",
        proto_key.public_key.len()
    )
}

fn decode_pending_ptp_proposal(
    serialized_tx: &[u8],
    expected_tx_hash: &[u8],
    expected_serial: u32,
    expected_party_id: &str,
    target_participant_uid: &str,
) -> Result<DecodedPendingPtpProposal> {
    let computed_hash = agent_logic::topology_verify::topology_transaction_hash(serialized_tx);
    if !expected_tx_hash.is_empty() {
        ensure!(
            computed_hash.as_slice() == expected_tx_hash,
            "pending PartyToParticipant proposal hash mismatch (expected {}, computed {})",
            hex::encode(expected_tx_hash),
            hex::encode(computed_hash)
        );
    }
    let outer = PtpUntypedVersionedMessage::decode(serialized_tx)
        .map_err(|e| anyhow!("invalid versioned pending PartyToParticipant proposal: {e}"))?;
    let inner = outer.data.as_deref().ok_or_else(|| {
        anyhow!("pending PartyToParticipant proposal has empty UntypedVersionedMessage data")
    })?;
    let (operation, tx_serial, party, threshold, hosts, signing_keys) = match outer.version {
        30 => {
            let tx = PtpTopologyTransactionV30Proto::decode(inner)
                .map_err(|e| anyhow!("invalid v30 PartyToParticipant proposal: {e}"))?;
            let p2p = tx
                .mapping
                .and_then(|m| m.party_to_participant)
                .ok_or_else(|| anyhow!("pending proposal is not a v30 PartyToParticipant mapping"))?;
            let hosts = p2p
                .participants
                .into_iter()
                .map(|p| {
                    Ok((
                        normalize_participant_uid_arg(&p.participant_uid),
                        canton_perm_str_from_wire(p.permission)?.to_string(),
                        p.onboarding.is_some(),
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            (
                tx.operation,
                tx.serial,
                p2p.party,
                p2p.threshold,
                hosts,
                p2p.party_signing_keys,
            )
        }
        31 => {
            let tx = PtpTopologyTransactionV31Proto::decode(inner)
                .map_err(|e| anyhow!("invalid v31 PartyToParticipant proposal: {e}"))?;
            let p2p = tx
                .mapping
                .and_then(|m| m.party_to_participant)
                .ok_or_else(|| anyhow!("pending proposal is not a v31 PartyToParticipant mapping"))?;
            let hosts = p2p
                .participants
                .into_iter()
                .map(|p| {
                    let onboarding = match p.state {
                        3 => true,  // HOSTING_STATE_ONBOARDING
                        4 => false, // HOSTING_STATE_ACTIVE
                        other => bail!(
                            "pending v31 PartyToParticipant proposal host {} has unsupported hosting state {other}",
                            p.participant_uid
                        ),
                    };
                    Ok((
                        normalize_participant_uid_arg(&p.participant_uid),
                        canton_perm_str_from_wire(p.permission)?.to_string(),
                        onboarding,
                    ))
                })
                .collect::<Result<Vec<_>>>()?;
            (
                tx.operation,
                tx.serial,
                p2p.party,
                p2p.threshold,
                hosts,
                p2p.party_signing_keys,
            )
        }
        other => bail!("unsupported Canton topology transaction version {other} in pending proposal"),
    };
    ensure!(
        operation == 1,
        "pending PartyToParticipant proposal operation {operation} is not ADD_REPLACE (1)"
    );
    ensure!(
        tx_serial == expected_serial,
        "pending PartyToParticipant proposal serial {tx_serial} != requested serial {expected_serial}"
    );
    if !expected_party_id.is_empty() {
        ensure!(
            party == expected_party_id,
            "pending PartyToParticipant proposal party {party} != expected {expected_party_id}"
        );
    }
    let mut target_info: Option<(String, bool)> = None;
    let mut other_hosts = Vec::new();
    for (uid, perm, onboarding) in hosts {
        if uid == target_participant_uid {
            ensure!(
                target_info.is_none(),
                "pending PartyToParticipant proposal lists target host {target_participant_uid} more than once"
            );
            target_info = Some((perm, onboarding));
        } else {
            other_hosts.push(PinnedHost {
                uid,
                permission: perm,
            });
        }
    }
    let (target_permission, target_onboarding_flag) = target_info.ok_or_else(|| {
        anyhow!(
            "pending PartyToParticipant proposal at serial {expected_serial} does not contain target host {target_participant_uid}"
        )
    })?;
    let operational_key_fingerprints = match signing_keys {
        Some(skwt) => {
            ensure!(
                skwt.threshold >= 1 && !skwt.keys.is_empty(),
                "pending PartyToParticipant proposal has empty party_signing_keys"
            );
            Some(
                skwt.keys
                    .iter()
                    .map(canton_fingerprint_for_proto_key)
                    .collect::<Result<Vec<_>>>()?,
            )
        }
        None => None,
    };
    Ok(DecodedPendingPtpProposal {
        tx_hash_hex: hex::encode(computed_hash),
        target_permission,
        target_onboarding_flag,
        confirmation_threshold: threshold,
        other_hosts,
        operational_key_fingerprints,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_generate_script_bundle_params(
    state: &GetPartyTopologyStateResponse,
    serial: u32,
    participant_uid: &str,
    permission: &str,
    onboarding: bool,
    confirmation_threshold: Option<u32>,
    signer_op_keys: &[PartyPublicKey; 2],
    required_package_ids: Vec<String>,
) -> Result<HostingBundleParams> {
    let participant_uid = normalize_participant_uid_arg(participant_uid);
    ensure!(
        state.pending_proposals.len() <= 1,
        "refusing `hosting generate-script`: {} conflicting pending PartyToParticipant proposals \
         exist on the synchronizer; resolve them before regenerating a join bundle",
        state.pending_proposals.len()
    );
    let other_onboarding: Vec<&str> = state
        .hosts
        .iter()
        .filter(|h| h.state == HostingParticipantState::Onboarding as i32)
        .filter(|h| normalize_participant_uid_arg(&h.participant_uid) != participant_uid)
        .map(|h| h.participant_uid.as_str())
        .collect();
    ensure!(
        other_onboarding.is_empty(),
        "refusing `hosting generate-script`: other host(s) {} are currently in ONBOARDING state; \
         finish or remove them before regenerating a join bundle",
        other_onboarding.join(", ")
    );
    let proposal = state
        .pending_proposals
        .iter()
        .find(|p| p.serial == serial)
        .ok_or_else(|| anyhow!("no pending PartyToParticipant proposal with serial {serial}"))?;
    let [op_p384, op_mldsa] = signer_op_keys;
    let fallback_op_fps = vec![op_p384.canton_fingerprint(), op_mldsa.canton_fingerprint()];

    if !proposal.serialized_tx.is_empty() {
        let decoded = decode_pending_ptp_proposal(
            &proposal.serialized_tx,
            &proposal.tx_hash,
            serial,
            &state.party_id,
            &participant_uid,
        )?;
        return Ok(HostingBundleParams {
            party_id: state.party_id.clone(),
            decentralized_ns_owners: state.root_owner_fingerprints.clone(),
            synchronizer_id: state.synchronizer_id.clone(),
            serial,
            proposal_tx_hash_hex: decoded.tx_hash_hex,
            target_participant_uid: participant_uid,
            target_permission: decoded.target_permission,
            target_onboarding_flag: decoded.target_onboarding_flag,
            confirmation_threshold: decoded.confirmation_threshold,
            other_hosts: decoded.other_hosts,
            operational_key_fingerprints: decoded
                .operational_key_fingerprints
                .unwrap_or(fallback_op_fps),
            required_package_ids,
            acs_snapshot_sha256: String::new(),
        });
    }

    ensure!(
        !state.hosts.is_empty(),
        "refusing `hosting generate-script` for serial {serial}: server omitted proposal.serialized_tx \
         and live state.hosts is empty (serial = 1 pending onboarding), so EXPECTED_OTHER_HOSTS \
         cannot be pinned safely"
    );
    let target_perm = if permission == "confirm" {
        "PARTICIPANT_PERMISSION_CONFIRMATION"
    } else {
        "PARTICIPANT_PERMISSION_OBSERVATION"
    };
    let other_hosts: Vec<PinnedHost> = state
        .hosts
        .iter()
        .filter(|h| normalize_participant_uid_arg(&h.participant_uid) != participant_uid)
        .map(|h| PinnedHost {
            uid: normalize_participant_uid_arg(&h.participant_uid),
            permission: proto_perm_str(h.permission).to_string(),
        })
        .collect();
    Ok(HostingBundleParams {
        party_id: state.party_id.clone(),
        decentralized_ns_owners: state.root_owner_fingerprints.clone(),
        synchronizer_id: state.synchronizer_id.clone(),
        serial,
        proposal_tx_hash_hex: hex::encode(&proposal.tx_hash),
        target_participant_uid: participant_uid,
        target_permission: target_perm.to_string(),
        target_onboarding_flag: onboarding,
        confirmation_threshold: confirmation_threshold.unwrap_or(state.confirmation_threshold),
        other_hosts,
        operational_key_fingerprints: fallback_op_fps,
        required_package_ids,
        acs_snapshot_sha256: String::new(),
    })
}

/// The op-cert.json that commands read, copy and rotate for the agent in `agent_dir`, with
/// `control_dir` as `SILVANA_CONTROL_DIR`: see [`agent_logic::control_store::op_cert_file`].
pub fn op_cert_path(control_dir: Option<&OsStr>, agent_dir: &Path) -> Result<PathBuf> {
    agent_logic::control_store::op_cert_file(control_dir, Some(agent_dir))
}

/// [`op_cert_path`] with `SILVANA_CONTROL_DIR` from the process, which holds the env file's values.
pub(crate) fn process_op_cert_path(agent_dir: &Path) -> Result<PathBuf> {
    op_cert_path(
        std::env::var_os(agent_logic::control_store::CONTROL_DIR_ENV).as_deref(),
        agent_dir,
    )
}

/// Where onboarding writes op-cert.json: `control/` in the agent folder of `env_file`.
fn onboarding_op_cert_path(env_file: &Path) -> Result<PathBuf> {
    Ok(agent_logic::agent_dir::of_env_file(Some(env_file))?
        .join(agent_logic::control_store::CONTROL_DIR)
        .join(agent_logic::control_store::OP_CERT_FILE))
}

/// Refuses a new onboarding where op-cert.json already exists: it would replace that file.
fn ensure_no_op_cert(op_cert: &Path) -> Result<()> {
    match std::fs::symlink_metadata(op_cert) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Ok(_) => bail!(
            "{} already exists, from another agent or an earlier onboarding; move it away or give \
             this agent its own folder; nothing was sent",
            op_cert.display()
        ),
        Err(e) => {
            Err(e).with_context(|| format!("cannot check {}; nothing was sent", op_cert.display()))
        }
    }
}

/// Strip an optional `PAR::` prefix from a participant UID CLI argument so Canton protobuf
/// fields and expected-host checks match regardless of whether the operator pasted `PAR::...`.
pub(crate) fn normalize_participant_uid_arg(raw: &str) -> String {
    let trimmed = raw.trim();
    trimmed
        .strip_prefix("PAR::")
        .unwrap_or(trimmed)
        .to_string()
}

/// True if `err` indicates Canton Participant Admin API (`:5002`) is unavailable/unimplemented.
fn is_admin_api_unavailable_err(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if let Some(status) = cause.downcast_ref::<tonic::Status>() {
            return matches!(
                status.code(),
                tonic::Code::Unavailable | tonic::Code::Unimplemented
            );
        }
        let msg = cause.to_string();
        msg.contains("Participant Admin API") || msg.contains(":5002")
    })
}

/// Whether `bundle`'s operational and root public keys (and optional `party_id`) match `signer`.
fn op_cert_bundle_matches_signer(
    bundle: &OpCertBundle,
    signer: &AgentSigner,
    party_id: Option<&str>,
) -> bool {
    let Ok((cert, _, _, _)) = bundle.to_parsed() else {
        return false;
    };
    if let Some(expected_party) = party_id
        && !expected_party.is_empty()
        && cert.party_id != expected_party
    {
        return false;
    }
    let Some((op_p384_pk, op_mldsa_pk)) = signer.operational_public_keys() else {
        return false;
    };
    let Some((r_p384_pk, r_mldsa_pk)) = signer.root_public_keys() else {
        return false;
    };
    cert.op_p384_public_key == op_p384_pk
        && cert.op_mldsa65_public_key == op_mldsa_pk
        && cert.root_p384_public_key == r_p384_pk
        && cert.root_mldsa65_public_key == r_mldsa_pk
}

/// Parse `<base>.bak.<ts>` or `<base>.bak.<ts>.<n>` backup suffix into `(ts, n)`.
fn parse_backup_suffix(base_name: &str, file_name: &str) -> Option<(u64, u64)> {
    let prefix = format!("{base_name}.bak.");
    let rest = file_name.strip_prefix(&prefix)?;
    if let Some((ts_str, n_str)) = rest.split_once('.') {
        let ts = ts_str.parse::<u64>().ok()?;
        let n = n_str.parse::<u64>().ok()?;
        Some((ts, n))
    } else {
        let ts = rest.parse::<u64>().ok()?;
        Some((ts, 0))
    }
}

/// Return `<path>.bak.<stage_ts>` first (when present), followed by sibling `<name>.bak.*` files
/// ordered newest-first.
fn discover_backup_paths(path: &Path, stage_ts: u64) -> Vec<PathBuf> {
    let Some(base_name) = path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut exact: Option<PathBuf> = None;
    let mut others: Vec<((u64, u64), PathBuf)> = Vec::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    for entry in entries.flatten() {
        let candidate = entry.path();
        let Some(fname) = candidate.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some((ts, n)) = parse_backup_suffix(base_name, fname) else {
            continue;
        };
        if !std::fs::metadata(&candidate).is_ok_and(|m| m.is_file()) {
            continue;
        }
        if stage_ts > 0 && ts == stage_ts && n == 0 {
            exact = Some(candidate);
        } else {
            others.push(((ts, n), candidate));
        }
    }
    others.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut out = Vec::with_capacity(others.len().saturating_add(usize::from(exact.is_some())));
    if let Some(first) = exact {
        out.push(first);
    }
    out.extend(others.into_iter().map(|(_, p)| p));
    out
}

/// Load the effective pre-rotation `OpCertBundle` matching `old_signer` and `party_id`, checking
/// `op_cert_file` first, then `<op_cert_file>.bak.<stage_ts>`, then the newest sibling
/// `<op_cert_file>.bak.*` so `root_links` chains survive crashes after `op-cert.json` was
/// overwritten or deleted.
fn load_effective_old_op_cert_bundle(
    op_cert_file: &Path,
    stage_ts: u64,
    old_signer: &AgentSigner,
    party_id: &str,
) -> Option<OpCertBundle> {
    if op_cert_file.is_file()
        && let Ok(bundle) = agent_logic::signer::load_op_cert_bundle(op_cert_file)
        && op_cert_bundle_matches_signer(&bundle, old_signer, Some(party_id))
    {
        return Some(bundle);
    }
    for backup in discover_backup_paths(op_cert_file, stage_ts) {
        if let Ok(bundle) = agent_logic::signer::load_op_cert_bundle(&backup)
            && op_cert_bundle_matches_signer(&bundle, old_signer, Some(party_id))
        {
            return Some(bundle);
        }
    }
    None
}

/// Load any `OpCertBundle` (from `op_cert_file` or its `.bak.*` backups) matching `party_id` and
/// `signer`'s root public keys, used to preserve `root_links` when rebuilding an operational
/// `op-cert.json` during crash recovery.
fn load_op_cert_bundle_for_root_chain(
    op_cert_file: &Path,
    stage_ts: u64,
    signer: &AgentSigner,
    party_id: &str,
) -> Option<OpCertBundle> {
    let (r_p384_pk, r_mldsa_pk) = signer.root_public_keys()?;
    let matches_root = |bundle: &OpCertBundle| {
        bundle.to_parsed().ok().is_some_and(|(cert, _, _, _)| {
            cert.party_id == party_id
                && cert.root_p384_public_key == r_p384_pk
                && cert.root_mldsa65_public_key == r_mldsa_pk
        })
    };
    if op_cert_file.is_file()
        && let Ok(bundle) = agent_logic::signer::load_op_cert_bundle(op_cert_file)
        && matches_root(&bundle)
    {
        return Some(bundle);
    }
    for backup in discover_backup_paths(op_cert_file, stage_ts) {
        if let Ok(bundle) = agent_logic::signer::load_op_cert_bundle(&backup)
            && matches_root(&bundle)
        {
            return Some(bundle);
        }
    }
    None
}

/// If `op_cert` exists and `signer.is_composite()`, load and register it into `SessionManager`
/// only when its embedded operational and root public keys match `signer`, so a post-rotation
/// `op-cert.json` left after a crash never poisons session minting for `old_signer`.
pub fn try_load_op_cert_into_session_manager(op_cert: &Path, signer: &AgentSigner) -> Result<()> {
    if !signer.is_composite() {
        return Ok(());
    }
    if op_cert.is_file() {
        let raw = std::fs::read(op_cert)
            .with_context(|| format!("failed to read {}", op_cert.display()))?;
        let bundle: OpCertBundle = serde_json::from_slice(&raw)
            .with_context(|| format!("failed to parse {}", op_cert.display()))?;
        if op_cert_bundle_matches_signer(&bundle, signer, None) {
            SessionManager::set_composite_op_cert_path(
                &signer.public_key(),
                op_cert.to_path_buf(),
            );
            SessionManager::set_composite_op_cert(&signer.public_key(), bundle);
        }
    } else {
        SessionManager::set_composite_op_cert_path(&signer.public_key(), op_cert.to_path_buf());
    }
    Ok(())
}

/// Extract the Canton `PartyId` from a legacy `AlreadyExists` error returned by
/// `RegisterCompositeAgent` (`"composite agent key already onboarded (party_id=<id>)"`).
fn extract_already_onboarded_party_id(status: &tonic::Status) -> Option<String> {
    if status.code() != tonic::Code::AlreadyExists {
        return None;
    }
    let (_, after_prefix) = status.message().split_once("(party_id=")?;
    let (candidate, _) = after_prefix.split_once(')')?;
    let trimmed = candidate.trim();
    agent_control::PartyId::parse(trimmed)
        .ok()
        .map(|p| p.as_str().to_string())
}

pub(crate) enum RegisterCompositeOutcome {
    AlreadyAllocated(String),
    NeedsSignatures(Box<orderbook_proto::ledger::RegisterCompositeAgentResponse>),
}

/// Inspect a `RegisterCompositeAgent` RPC outcome and return `AlreadyAllocated(party_id)` when the
/// server reports the party is already allocated (`TopologyCreated` / `Onboarded` or legacy
/// `AlreadyExists`), `NeedsSignatures(resp)` when Phase-2 topology signing is still required
/// (`SignatureRequired`), or `Err` on refusal.
pub(crate) fn classify_register_composite_outcome(
    reg_rpc: std::result::Result<
        orderbook_proto::ledger::RegisterCompositeAgentResponse,
        tonic::Status,
    >,
) -> Result<RegisterCompositeOutcome> {
    match reg_rpc {
        Err(status) => {
            if let Some(recovered_party_id) = extract_already_onboarded_party_id(&status) {
                Ok(RegisterCompositeOutcome::AlreadyAllocated(
                    recovered_party_id,
                ))
            } else {
                Err(anyhow::Error::new(status).context("RegisterCompositeAgent RPC failed"))
            }
        }
        Ok(reg_resp) => {
            ensure!(
                reg_resp.success,
                "RegisterCompositeAgent refused: {}",
                reg_resp.message
            );
            let already_allocated = reg_resp.status
                == ProtoOnboardingStatus::TopologyCreated as i32
                || reg_resp.status == ProtoOnboardingStatus::Onboarded as i32;
            if already_allocated {
                ensure!(
                    !reg_resp.party_id.is_empty(),
                    "RegisterCompositeAgent reported already-allocated status without party_id"
                );
                Ok(RegisterCompositeOutcome::AlreadyAllocated(
                    reg_resp.party_id,
                ))
            } else {
                Ok(RegisterCompositeOutcome::NeedsSignatures(Box::new(
                    reg_resp,
                )))
            }
        }
    }
}

/// Load and verify an existing `op-cert.json` for `party_id`, or deterministically sign and save
/// the initial `serial = 1` operational delegation certificate when root private keys are online.
fn ensure_initial_op_cert_bundle(
    op_cert_file: &Path,
    network: &str,
    party_id: &str,
    signer: &AgentSigner,
) -> Result<()> {
    if op_cert_file.is_file() {
        let raw = std::fs::read(op_cert_file)
            .with_context(|| format!("failed to read {}", op_cert_file.display()))?;
        let bundle: OpCertBundle = serde_json::from_slice(&raw)
            .with_context(|| format!("failed to parse {}", op_cert_file.display()))?;
        let (op_cert, _, _, _) = bundle
            .to_parsed()
            .with_context(|| format!("invalid existing {}", op_cert_file.display()))?;
        ensure!(
            op_cert.party_id == party_id,
            "existing {} is for party {}, expected {party_id}",
            op_cert_file.display(),
            op_cert.party_id
        );
        SessionManager::set_composite_op_cert(&signer.public_key(), bundle);
        SessionManager::set_composite_op_cert_path(&signer.public_key(), op_cert_file.to_path_buf());
        return Ok(());
    }

    agent_logic::config::require_party_matches_key(party_id, signer.public_key().as_bytes())
        .with_context(|| {
            format!("refusing to sign initial op-cert.json for mismatched party {party_id}")
        })?;
    let (root_p384_pk, root_mldsa_pk) = signer
        .root_public_keys()
        .ok_or_else(|| anyhow!("composite signer missing root public keys"))?;
    let (op_p384_pk, op_mldsa_pk) = signer
        .operational_public_keys()
        .ok_or_else(|| anyhow!("composite signer missing operational public keys"))?;
    ensure!(
        signer.has_root_private_keys(),
        "missing {} and root private keys are detached; restore op-cert.json or root keys before resuming onboarding",
        op_cert_file.display()
    );

    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let op_cert = OperationalKeyCert {
        network: network.to_string(),
        party_id: party_id.to_string(),
        dnd_serial: 1,
        ptp_serial: 1,
        root_p384_public_key: root_p384_pk,
        root_mldsa65_public_key: root_mldsa_pk,
        op_p384_public_key: op_p384_pk,
        op_mldsa65_public_key: op_mldsa_pk,
        issued_at: now_secs,
    };
    let op_cert_canonical = op_cert.canonical_bytes()?;
    let op_cert_sig = signer.sign_root_delegation_canonical(&op_cert_canonical)?;
    let bundle = OpCertBundle {
        op_cert_canonical_b64: STANDARD.encode(&op_cert_canonical),
        op_cert_sig_b64: STANDARD.encode(&op_cert_sig),
        root_links: Vec::new(),
    };
    save_op_cert_bundle(op_cert_file, &bundle)?;
    SessionManager::set_composite_op_cert(&signer.public_key(), bundle);
    SessionManager::set_composite_op_cert_path(&signer.public_key(), op_cert_file.to_path_buf());
    Ok(())
}

/// Verify that `party_id` is active (`ptp_serial >= 1`) on the synchronizer via authenticated
/// `GetPartyTopologyState`, polling up to `polling.limit`.
async fn wait_for_composite_topology_active(
    op_cert_file: &Path,
    vars: &crate::env::FileVars,
    signer: &AgentSigner,
    party_id: &str,
    polling: OnboardPolling,
    allow_admin_unavailable_fallback: bool,
) -> Result<()> {
    let (_, _, _, mut topo_client) = connect_topology_client(op_cert_file, vars, signer).await?;
    let started = tokio::time::Instant::now();
    loop {
        match topo_client.get_party_topology_state().await {
            Ok(st) if st.ptp_serial >= 1 => return Ok(()),
            Err(e) if allow_admin_unavailable_fallback && is_admin_api_unavailable_err(&e) => {
                println!(
                    "Note: Participant Admin API (:5002) is not exposed; proceeding directly to ledger onboarding for existing party {party_id}..."
                );
                return Ok(());
            }
            Ok(_) | Err(_) if started.elapsed() < polling.limit => {
                println!(
                    "Waiting for composite party topology to become active on synchronizer (retrying in {}s)...",
                    polling.interval.as_secs()
                );
                tokio::time::sleep(polling.interval).await;
            }
            Err(e) => {
                return Err(e.context(
                    "timed out waiting for composite party topology activation on synchronizer; \
                     ensure external hosts ran `join-hosting.ts --authorize`, then re-run onboard",
                ));
            }
            Ok(_) => {
                bail!(
                    "timed out waiting for PartyToParticipant serial >= 1 on synchronizer; \
                     ensure external hosts ran `join-hosting.ts --authorize`, then re-run onboard"
                );
            }
        }
    }
}

/// Print a freshly generated composite 2-of-2 (`P-384 + ML-DSA-65`) root + operational keyset.
pub fn run_generate_composite_key() -> Result<()> {
    let (root_p384_priv, root_p384_pub) =
        agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384)?;
    let (root_mldsa_priv, root_mldsa_pub) =
        agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65)?;
    let (op_p384_priv, op_p384_pub) =
        agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384)?;
    let (op_mldsa_priv, op_mldsa_pub) =
        agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65)?;
    println!("PARTY_AGENT_KEY_SPEC=composite");
    println!("PARTY_AGENT_ROOT_P384_PRIVATE_KEY={}", root_p384_priv.as_str());
    println!("PARTY_AGENT_ROOT_P384_PUBLIC_KEY={root_p384_pub}");
    println!("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY={}", root_mldsa_priv.as_str());
    println!("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY={root_mldsa_pub}");
    println!("PARTY_AGENT_OP_P384_PRIVATE_KEY={}", op_p384_priv.as_str());
    println!("PARTY_AGENT_OP_P384_PUBLIC_KEY={op_p384_pub}");
    println!("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY={}", op_mldsa_priv.as_str());
    println!("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY={op_mldsa_pub}");
    Ok(())
}

pub(crate) fn descriptor_for(pk: &PartyPublicKey) -> PublicKeyDescriptor {
    let key_spec = match pk.key_spec() {
        PartyKeySpec::Ed25519 => ProtoPartyKeySpec::Ed25519 as i32,
        PartyKeySpec::EcP384 => ProtoPartyKeySpec::EcP384 as i32,
        PartyKeySpec::MlDsa65 => ProtoPartyKeySpec::MlDsa65 as i32,
    };
    PublicKeyDescriptor {
        key_spec,
        spki_der: pk.as_bytes().to_vec(),
        fingerprint: pk.canton_fingerprint(),
    }
}

fn proto_perm_str(permission: i32) -> &'static str {
    if permission == HostingPermission::Confirmation as i32 {
        "PARTICIPANT_PERMISSION_CONFIRMATION"
    } else {
        "PARTICIPANT_PERMISSION_OBSERVATION"
    }
}

pub(crate) fn canton_perm_i32(permission: i32) -> i32 {
    if permission == HostingPermission::Confirmation as i32 {
        2
    } else {
        3
    }
}

const ROOT_PRIVATE_KEY_VARS: [&str; 2] = [
    "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
    "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
];

const LEFTOVER_SCAN_MAX_BYTES: u64 = 1 << 20;

const COLD_KEY_FILE_HEADER: &str =
    "# Detached composite root private keys (keep offline in cold storage)\n";

const SIGN_SERIAL_HELP: &str = "Shows the resulting PartyToParticipant mapping and asks you to type \
                                `sign serial <N>` in a terminal before signing.";

fn write_file_mode_0600(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    agent_logic::control_store::write_atomic_private(path, content)
}

/// Creates `dir` and its missing parents; new folders get mode 0700.
fn create_private_dir_all(dir: &Path) -> Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .with_context(|| format!("cannot create {}", dir.display()))
}

/// Syncs the folder that holds `path`, so that a new file's entry survives a crash.
fn sync_parent_dir(path: &Path) -> Result<()> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    #[cfg(unix)]
    {
        match std::fs::File::open(dir).and_then(|d| d.sync_all()) {
            // Some filesystems cannot sync a directory
            Err(e)
                if !matches!(
                    e.kind(),
                    std::io::ErrorKind::InvalidInput | std::io::ErrorKind::Unsupported
                ) =>
            {
                return Err(e).with_context(|| format!("cannot sync {}", dir.display()));
            }
            _ => {}
        }
    }
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

/// The bytes of `path` when it holds at most `max` of them, else `None`.
fn read_bounded(path: &Path, max: u64) -> std::io::Result<Option<Zeroizing<Vec<u8>>>> {
    let file = std::fs::File::open(path)?;
    let limit = max.saturating_add(1);
    let size = file.metadata().map_or(0, |meta| meta.len()).min(limit);
    let mut bytes = Zeroizing::new(Vec::with_capacity(usize::try_from(size).unwrap_or(0)));
    file.take(limit).read_to_end(&mut bytes)?;
    Ok((u64::try_from(bytes.len()).unwrap_or(u64::MAX) <= max).then_some(bytes))
}

/// Creates the file `path` (mode 0600) holding `body`, never replacing a file or following a
/// symlink there, then reads it back and requires each `(key, value)` of `expected`.
fn write_new_key_file(path: &Path, body: &[u8], expected: &[(&str, &str)]) -> Result<()> {
    if let Err(e) = crate::control::sync::write_new_private(path, body) {
        return Err(if is_already_exists(&e) {
            anyhow!("{} already exists; choose a new file for the keys", path.display())
        } else {
            e.context(format!("cannot write {}", path.display()))
        });
    }
    sync_parent_dir(path)?;
    ensure_reads_back(path, expected)
}

/// Verifies an already-existing detached cold-root key file is a regular file (never a symlink),
/// has strict `0600` permissions and `nlink == 1` on Unix, and reads back every `(key, value)` in
/// `expected`.
fn verify_existing_detached_key_file(path: &Path, expected: &[(&str, &str)]) -> Result<()> {
    let meta = std::fs::symlink_metadata(path)
        .with_context(|| format!("cannot inspect existing {}", path.display()))?;
    ensure!(
        meta.file_type().is_file(),
        "{} already exists and is not a regular file (refusing symlink or directory)",
        path.display()
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let mode = meta.permissions().mode() & 0o777;
        ensure!(
            mode == 0o600,
            "{} already exists with mode {:04o} instead of 0600; fix permissions or choose a new file",
            path.display(),
            mode
        );
        ensure!(
            meta.nlink() == 1,
            "{} already exists with {} hard links; choose a new file for the keys",
            path.display(),
            meta.nlink()
        );
    }
    ensure_reads_back(path, expected).with_context(|| {
        format!(
            "{} already exists with different contents; choose a new file for the keys",
            path.display()
        )
    })?;
    Ok(())
}

/// Idempotent variant of [`write_new_key_file`] for `--detach-out` recovery: if `path` already
/// exists, succeeds ONLY when `path` is a regular `0600` single-link file holding the exact
/// `expected` keys, failing closed otherwise.
fn write_or_verify_detached_key_file(
    path: &Path,
    body: &[u8],
    expected: &[(&str, &str)],
) -> Result<()> {
    match crate::control::sync::write_new_private(path, body) {
        Ok(()) => {
            sync_parent_dir(path)?;
            ensure_reads_back(path, expected)
        }
        Err(e) if is_already_exists(&e) => verify_existing_detached_key_file(path, expected),
        Err(e) => Err(e.context(format!("cannot write {}", path.display()))),
    }
}

/// Preflight check for `--detach-out` during recovery (`finish-staged` or retried `rotate-root`):
/// accepts either a brand-new writable file path or an existing `0600` regular single-link file
/// already holding the exact `expected` keys.
fn ensure_detach_target_ready(
    out: &Path,
    env_file: &Path,
    expected: &[(&str, &str)],
    outcome: &str,
) -> Result<()> {
    ensure!(
        !names_a_folder(out),
        "{} names a folder; choose a new file for the root private keys; {outcome}",
        out.display()
    );
    let same_file = match (resolved_path(out), resolved_path(env_file)) {
        (Some(out_r), Some(env_r)) => out_r == env_r,
        _ => std::path::absolute(out)? == std::path::absolute(env_file)?,
    };
    ensure!(
        !same_file,
        "the root private keys cannot be detached into {} itself; {outcome}",
        env_file.display()
    );
    match std::fs::symlink_metadata(out) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            ensure_new_key_file(out, env_file, outcome)
        }
        Ok(_) => verify_existing_detached_key_file(out, expected)
            .map_err(|e| anyhow!("{e:#}; {outcome}")),
        Err(e) => Err(e).with_context(|| format!("cannot check {}; {outcome}", out.display())),
    }
}

/// Atomically applies all `updates` (and optional root-private-key stripping) to `env_file` in a
/// single `0600` write + parent directory fsync, then reads back and verifies all updated keys
/// (and absence of root private keys when stripped).
fn atomic_update_env_file(
    env_file: &Path,
    updates: &[(&str, &str)],
    strip_root_priv_values: Option<&[&str]>,
) -> Result<()> {
    let existed = env_file.exists();
    let bytes = match read_bounded(env_file, LEFTOVER_SCAN_MAX_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => bail!(
            "{} is over {LEFTOVER_SCAN_MAX_BYTES} bytes",
            env_file.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Zeroizing::new(Vec::new()),
        Err(e) => {
            return Err(e).with_context(|| format!("cannot read {}", env_file.display()));
        }
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow!("{} is not UTF-8 text", env_file.display()))?;
    let mut after = env_after_updates(text, updates)
        .with_context(|| format!("cannot update {}", env_file.display()))?;
    if let Some(old_values) = strip_root_priv_values {
        let split = split_env_keys(&after, &ROOT_PRIVATE_KEY_VARS, old_values);
        if !split.moved.is_empty() && existed {
            ensure_single_link(env_file).with_context(|| {
                format!(
                    "cannot take the root private keys out of {}",
                    env_file.display()
                )
            })?;
        }
        ensure_root_keys_removed(&split).with_context(|| {
            format!(
                "cannot take the root private keys out of {}",
                env_file.display()
            )
        })?;
        after = split.kept;
    }
    write_file_mode_0600(env_file, after.as_bytes())?;
    sync_parent_dir(env_file)?;
    ensure_env_reads_back(env_file, updates)?;
    if let Some(old_values) = strip_root_priv_values {
        let written = Zeroizing::new(
            std::fs::read_to_string(env_file)
                .with_context(|| format!("cannot read {} again", env_file.display()))?,
        );
        ensure_no_root_private_key(&written, old_values)
            .with_context(|| format!("{} still holds a root private key", env_file.display()))?;
    }
    Ok(())
}

fn is_already_exists(e: &anyhow::Error) -> bool {
    e.downcast_ref::<std::io::Error>()
        .is_some_and(|io| io.kind() == std::io::ErrorKind::AlreadyExists)
}

/// Requires the env file `path` to read back each `(key, value)` of `expected`.
fn ensure_reads_back(path: &Path, expected: &[(&str, &str)]) -> Result<()> {
    let back = read_bounded(path, LEFTOVER_SCAN_MAX_BYTES)
        .with_context(|| format!("cannot read {} back", path.display()))?
        .ok_or_else(|| anyhow!("{} is over {LEFTOVER_SCAN_MAX_BYTES} bytes", path.display()))?;
    let vars = crate::env::FileVars::from_body(&back)
        .with_context(|| format!("{} does not read back", path.display()))?;
    for (key, value) in expected {
        ensure!(
            vars.get(key) == Some(*value),
            "{} does not read back the value of {key}",
            path.display()
        );
    }
    Ok(())
}

/// The first key of `expected` that env file `body` does not set, or sets to another value on
/// any line: a daemon started with `--env-file` takes the last line, other loads the first.
fn first_unread_key<'a>(body: &[u8], expected: &[(&'a str, &str)]) -> Result<Option<&'a str>> {
    let vars = crate::env::FileVars::from_body(body)?;
    Ok(expected
        .iter()
        .find(|(key, value)| {
            let mut found = vars.all(key).peekable();
            found.peek().is_none() || !found.all(|v| v == *value)
        })
        .map(|(key, _)| *key))
}

/// Requires `env_file` to set each `(key, value)` of `expected`, on every line that sets the key.
fn ensure_env_reads_back(env_file: &Path, expected: &[(&str, &str)]) -> Result<()> {
    let back = read_bounded(env_file, LEFTOVER_SCAN_MAX_BYTES)
        .with_context(|| format!("cannot read {} back", env_file.display()))?
        .ok_or_else(|| anyhow!("{} is over {LEFTOVER_SCAN_MAX_BYTES} bytes", env_file.display()))?;
    let unread = first_unread_key(&back, expected)
        .with_context(|| format!("{} does not read back", env_file.display()))?;
    match unread {
        Some(key) => bail!(
            "{} does not read back the value of {key} on every line that sets it",
            env_file.display()
        ),
        None => Ok(()),
    }
}

/// Env file `text` after `updates`, set in order as [`upsert_env_value`] sets them; refused when
/// one of them cannot be written as a line the loader reads back.
fn env_after_updates(text: &str, updates: &[(&str, &str)]) -> Result<Zeroizing<String>> {
    let mut after = Zeroizing::new(text.to_owned());
    for (key, value) in updates {
        after = crate::upserted_env_text(&after, key, value)?;
    }
    Ok(after)
}

/// Refuses `updates` to `env_file` that would not read back on every line, judged on the text
/// they leave; with `detached` (the old root private key values) the root key lines go too.
fn ensure_env_update_reads_back(
    env_file: &Path,
    updates: &[(&str, &str)],
    detached: Option<&[&str]>,
) -> Result<()> {
    let bytes = match read_bounded(env_file, LEFTOVER_SCAN_MAX_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => bail!(
            "{} is over {LEFTOVER_SCAN_MAX_BYTES} bytes; nothing was signed",
            env_file.display()
        ),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Zeroizing::new(Vec::new()),
        Err(e) => {
            return Err(e)
                .with_context(|| format!("cannot read {}; nothing was signed", env_file.display()));
        }
    };
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow!("{} is not UTF-8 text; nothing was signed", env_file.display()))?;
    let mut after = env_after_updates(text, updates)
        .with_context(|| format!("cannot update {}; nothing was signed", env_file.display()))?;
    if let Some(values) = detached {
        let split = split_env_keys(&after, &ROOT_PRIVATE_KEY_VARS, values);
        ensure_root_keys_removed(&split).with_context(|| {
            format!(
                "cannot take the root private keys out of {}; nothing was signed",
                env_file.display()
            )
        })?;
        after = split.kept;
    }
    ensure!(
        u64::try_from(after.len()).unwrap_or(u64::MAX) <= LEFTOVER_SCAN_MAX_BYTES,
        "{} would be over {LEFTOVER_SCAN_MAX_BYTES} bytes after the update; nothing was signed",
        env_file.display()
    );
    let unread = first_unread_key(after.as_bytes(), updates).with_context(|| {
        format!("{} would not parse after the update; nothing was signed", env_file.display())
    })?;
    if let Some(key) = unread {
        let numbers: Vec<String> =
            unrewritten_lines(text, key).iter().map(usize::to_string).collect();
        if numbers.is_empty() {
            bail!(
                "{} would not read back the new {key}: its line sits inside a quoted value, or is \
                 in a form this command does not rewrite; fix that line, then run the command \
                 again; nothing was signed",
                env_file.display()
            );
        }
        let (noun, verb, which) = if numbers.len() == 1 {
            ("line", "sets", "that line")
        } else {
            ("lines", "set", "those lines")
        };
        bail!(
            "{} would not read back the new {key}: {noun} {} {verb} it in a form this command does \
             not rewrite (for example a byte order mark at the start of the file, or whitespace \
             other than a plain space or tab after export, such as a non-breaking space); fix \
             {which}, then run the command again; nothing was signed",
            env_file.display(),
            numbers.join(", ")
        );
    }
    Ok(())
}

/// The lines of env file `text` (counted from 1), comments aside, that hold `key` in a form
/// that [`crate::upserted_env_text`] does not rewrite; quotes are not tracked.
fn unrewritten_lines(text: &str, key: &str) -> Vec<usize> {
    text.lines()
        .enumerate()
        .filter(|(_, line)| {
            !line
                .trim_start_matches(|c: char| c == '\u{feff}' || c.is_whitespace())
                .starts_with('#')
        })
        .filter(|(_, line)| {
            line_holds_env_key(line, &[key]) && crate::env_line_value(line, key).is_none()
        })
        .map(|(index, _)| index.saturating_add(1))
        .collect()
}

/// The path a message shows for `env_file`: the resolved file (a symlink's target), else the
/// path made absolute, so that a symlink made from the text reaches the same file.
fn shown_env_path(env_file: &Path) -> PathBuf {
    std::fs::canonicalize(env_file)
        .or_else(|_| std::path::absolute(env_file))
        .unwrap_or_else(|_| env_file.to_path_buf())
}

/// Refuses an env file with more than one hard link: a rewrite replaces only this name, so the
/// other links would keep the old text.
fn ensure_single_link(env_file: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let links = std::fs::metadata(env_file)
            .with_context(|| format!("cannot check {}", env_file.display()))?
            .nlink();
        if links > 1 {
            // Through a symlink the count is the target's, so the message names the target.
            let file = shown_env_path(env_file);
            bail!(
                "{} has {links} hard links, and the others would keep the root private keys after \
                 the rewrite; delete the other links or move them to cold storage (a copy keeps \
                 the keys, and a move within the same file system keeps the link); a service that \
                 reads one of them can use a symlink to {} instead",
                file.display(),
                file.display()
            );
        }
    }
    #[cfg(not(unix))]
    let _ = env_file;
    Ok(())
}

/// `KEY=VALUE` lines, built at their exact size inside [`Zeroizing`].
fn env_lines(pairs: &[(&str, &str)]) -> Zeroizing<String> {
    let size = pairs.iter().fold(0usize, |n, (key, value)| {
        n.saturating_add(key.len()).saturating_add(value.len()).saturating_add(2)
    });
    let mut out = Zeroizing::new(String::with_capacity(size));
    for (key, value) in pairs {
        out.push_str(key);
        out.push('=');
        out.push_str(value);
        out.push('\n');
    }
    out
}

/// Whether `line` sets one of `keys`, live or commented out: leading `#`, whitespace and a byte
/// order mark are skipped, and `export` may be followed by any whitespace, as dotenvy reads it.
fn line_holds_env_key(line: &str, keys: &[&str]) -> bool {
    let bare = line.trim_start_matches(|c: char| c == '#' || c == '\u{feff}' || c.is_whitespace());
    let bare = bare
        .strip_prefix("export")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(bare, str::trim_start);
    keys.iter()
        .any(|key| crate::env_line_value(bare, key).is_some())
}

/// An env file's text, split by [`split_env_keys`].
struct SplitEnv {
    /// The lines that set none of the keys.
    kept: Zeroizing<String>,
    /// The lines that set one of them, live or commented out, without a byte order mark.
    moved: Zeroizing<String>,
    /// The kept lines (counted from 1) that still contain one of the values.
    value_lines: Vec<usize>,
}

/// Splits env file `text` into the lines that set none of `keys` and the lines that set one.
fn split_env_keys(text: &str, keys: &[&str], values: &[&str]) -> SplitEnv {
    let capacity = text.len().saturating_add(1);
    let mut split = SplitEnv {
        kept: Zeroizing::new(String::with_capacity(capacity)),
        moved: Zeroizing::new(String::with_capacity(capacity)),
        value_lines: Vec::new(),
    };
    for (index, line) in text.lines().enumerate() {
        if line_holds_env_key(line, keys) {
            split.moved.push_str(line.trim_start_matches('\u{feff}'));
            split.moved.push('\n');
            continue;
        }
        if values
            .iter()
            .any(|value| !value.is_empty() && line.contains(value))
        {
            split.value_lines.push(index.saturating_add(1));
        }
        split.kept.push_str(line);
        split.kept.push('\n');
    }
    split
}

/// `text` without the lines that set any of `keys`.
#[cfg(test)]
fn strip_env_keys(text: &str, keys: &[&str]) -> Zeroizing<String> {
    split_env_keys(text, keys, &[]).kept
}

/// Refuses the kept part of an env file when it would still hold a root private key, as the
/// env loader reads it or as one of the values on a kept line.
fn ensure_root_keys_removed(split: &SplitEnv) -> Result<()> {
    let vars = crate::env::FileVars::from_body(split.kept.as_bytes())
        .context("the file does not parse without its root private key lines")?;
    if !split.value_lines.is_empty() {
        let numbers: Vec<String> = split.value_lines.iter().map(usize::to_string).collect();
        let (noun, verb) = if numbers.len() == 1 { ("line", "holds") } else { ("lines", "hold") };
        bail!(
            "{noun} {} still {verb} a root private key value; remove it by hand",
            numbers.join(", ")
        );
    }
    ensure!(
        !ROOT_PRIVATE_KEY_VARS.iter().any(|key| vars.get(key).is_some()),
        "a line still sets a root private key in a form this command does not rewrite; remove it by hand"
    );
    Ok(())
}

/// Reads `env_file` once and splits off its root private key lines; refuses, ending with
/// `outcome`, when other hard links would keep them or the kept lines would still hold one.
fn split_root_keys(env_file: &Path, values: &[&str], outcome: &str) -> Result<SplitEnv> {
    let context =
        || format!("cannot take the root private keys out of {}; {outcome}", env_file.display());
    let env_text = Zeroizing::new(
        std::fs::read_to_string(env_file)
            .with_context(|| format!("cannot read {}; {outcome}", env_file.display()))?,
    );
    let split = split_env_keys(&env_text, &ROOT_PRIVATE_KEY_VARS, values);
    if !split.moved.is_empty() {
        ensure_single_link(env_file).with_context(context)?;
    }
    ensure_root_keys_removed(&split).with_context(context)?;
    Ok(split)
}

/// Refuses env file text that still holds a root private key, by name or by one of `values`.
fn ensure_no_root_private_key(text: &str, values: &[&str]) -> Result<()> {
    let split = split_env_keys(text, &ROOT_PRIVATE_KEY_VARS, values);
    ensure!(split.moved.is_empty(), "a line still sets a root private key");
    ensure_root_keys_removed(&split)
}

/// `path` with its folder resolved (symlinks and `..`), when that folder exists.
fn resolved_path(path: &Path) -> Option<PathBuf> {
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Some(std::fs::canonicalize(dir).ok()?.join(path.file_name()?))
}

/// Refuses a destination for new key files that names a folder, exists, is the env file itself
/// or cannot be created; every refusal ends with `outcome`. See [`check_new_key_file`].
fn ensure_new_key_file(out: &Path, env_file: &Path, outcome: &str) -> Result<()> {
    check_new_key_file(out, env_file).map_err(|e| anyhow!("{e:#}; {outcome}"))
}

/// Whether `path`, as written, ends in a folder: a separator, `.` or `..`.
fn names_a_folder(path: &Path) -> bool {
    let bytes = path.as_os_str().as_encoded_bytes();
    matches!(bytes.rsplit(|b| *b == b'/').next(), None | Some(b"" | b"." | b".."))
}

/// The checks of [`ensure_new_key_file`]. The folder is created (0700 when new) before the
/// other checks, so a path through `..` resolves; a file is then created there and removed.
fn check_new_key_file(out: &Path, env_file: &Path) -> Result<()> {
    ensure!(
        !names_a_folder(out),
        "{} names a folder; choose a new file for the root private keys",
        out.display()
    );
    if let Some(dir) = out.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dir_all(dir)?;
    }
    let same_file = match (resolved_path(out), resolved_path(env_file)) {
        (Some(out), Some(env)) => out == env,
        _ => std::path::absolute(out)? == std::path::absolute(env_file)?,
    };
    ensure!(
        !same_file,
        "the root private keys cannot be detached into {} itself",
        env_file.display()
    );
    match std::fs::symlink_metadata(out) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Ok(_) => bail!(
            "{} already exists; choose a new file for the root private keys",
            out.display()
        ),
        Err(e) => return Err(e).with_context(|| format!("cannot check {}", out.display())),
    }
    probe_new_file(out)
}

/// Creates `out` (0600), syncs it and removes it again: a folder or disk that cannot take the
/// file fails here, not after the rotation.
fn probe_new_file(out: &Path) -> Result<()> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let file = options.open(out).with_context(|| {
        format!("cannot create {}; choose a new file in a folder you can write", out.display())
    })?;
    let synced = file.sync_all();
    drop(file);
    std::fs::remove_file(out).with_context(|| {
        format!("cannot remove the test file {}; remove it or choose another file", out.display())
    })?;
    synced.with_context(|| format!("cannot sync {}; choose a file on another disk", out.display()))
}

/// A file beside the env file that still holds root private keys, or that could not be checked.
#[derive(Debug, PartialEq, Eq)]
enum Leftover {
    Holds(PathBuf),
    Unchecked(PathBuf),
}

impl Leftover {
    fn path(&self) -> &Path {
        match self {
            Self::Holds(path) | Self::Unchecked(path) => path,
        }
    }
}

/// What the file at `path` holds: `None` when it is not a regular file or sets none of `keys`,
/// and [`Leftover::Unchecked`] when it cannot be read or is over the size cap.
fn scan_leftover(path: PathBuf, keys: &[&str]) -> Option<Leftover> {
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return None,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(_) => return Some(Leftover::Unchecked(path)),
    }
    let Ok(Some(bytes)) = read_bounded(&path, LEFTOVER_SCAN_MAX_BYTES) else {
        return Some(Leftover::Unchecked(path));
    };
    let text = Zeroizing::new(String::from_utf8_lossy(&bytes).into_owned());
    text.lines()
        .any(|line| line_holds_env_key(line, keys))
        .then_some(Leftover::Holds(path))
}

/// Files beside `env_file` named after it (backups, staged and temp files) that still hold a
/// root private key or could not be checked; `env_file` itself and `keep` are left out.
fn root_key_leftovers(env_file: &Path, keep: &[&Path]) -> Vec<Leftover> {
    let Some(name) = env_file.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    let dir = env_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let hidden_temp = format!(".{name}.");
    let old_temp = env_file.with_extension("tmp");
    let skip: Vec<PathBuf> = std::iter::once(env_file)
        .chain(keep.iter().copied())
        .filter_map(|p| std::fs::canonicalize(p).ok())
        .collect();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut found: Vec<Leftover> = entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            let file_name = path.file_name();
            file_name
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with(name) || n.starts_with(&hidden_temp))
                || (file_name.is_some() && file_name == old_temp.file_name())
        })
        .filter(|path| std::fs::canonicalize(path).map_or(true, |c| !skip.contains(&c)))
        .filter_map(|path| scan_leftover(path, &ROOT_PRIVATE_KEY_VARS))
        .collect();
    found.sort_by(|a, b| a.path().cmp(b.path()));
    found
}

fn print_root_key_leftovers(w: &mut dyn Write, leftovers: &[Leftover]) {
    for leftover in leftovers {
        let _ = match leftover {
            Leftover::Holds(path) => writeln!(
                w,
                "{} still holds root private keys; move it to cold storage.",
                path.display()
            ),
            Leftover::Unchecked(path) => writeln!(
                w,
                "{} could not be checked for root private keys; check it by hand.",
                path.display()
            ),
        };
    }
}

/// Moves every line of `env_file` that sets a root private key into the new 0600 file `out`,
/// and returns the files beside `env_file` that still hold root private keys.
fn detach_root_keys(env_file: &Path, out: &Path) -> Result<Vec<Leftover>> {
    let vars = crate::env::FileVars::load_if_exists(env_file)?;
    let [p384_var, mldsa_var] = ROOT_PRIVATE_KEY_VARS;
    let r_p384 = vars
        .get(p384_var)
        .ok_or_else(|| anyhow!("{p384_var} not found in {}", env_file.display()))?;
    let r_mldsa = vars
        .get(mldsa_var)
        .ok_or_else(|| anyhow!("{mldsa_var} not found in {}", env_file.display()))?;
    let split = split_root_keys(env_file, &[r_p384, r_mldsa], "nothing was changed")?;
    ensure_new_key_file(out, env_file, "nothing was changed")?;
    let mut cold = Zeroizing::new(String::with_capacity(
        COLD_KEY_FILE_HEADER.len().saturating_add(split.moved.len()),
    ));
    cold.push_str(COLD_KEY_FILE_HEADER);
    cold.push_str(&split.moved);
    write_new_key_file(out, cold.as_bytes(), &[(p384_var, r_p384), (mldsa_var, r_mldsa)])
        .with_context(|| format!("{} was not changed", env_file.display()))?;
    write_file_mode_0600(env_file, split.kept.as_bytes())?;
    let written = Zeroizing::new(
        std::fs::read_to_string(env_file)
            .with_context(|| format!("cannot read {} again", env_file.display()))?,
    );
    ensure_no_root_private_key(&written, &[r_p384, r_mldsa]).with_context(|| {
        format!(
            "{} still holds a root private key after the rewrite; the keys are also in {}",
            env_file.display(),
            out.display()
        )
    })?;
    Ok(root_key_leftovers(env_file, &[out]))
}

/// `key detach-root`: moves the root private keys, then lists the files beside the env file
/// that still hold any, also when the move fails.
fn run_detach_root(env_file: &Path, out: &Path, w: &mut dyn Write) -> Result<()> {
    match detach_root_keys(env_file, out) {
        Ok(leftovers) => {
            let _ = writeln!(
                w,
                "Root private keys written to {} (mode 0600) and removed from {}. Root public keys stay pinned.",
                out.display(),
                env_file.display()
            );
            print_root_key_leftovers(w, &leftovers);
            Ok(())
        }
        Err(e) => {
            print_root_key_leftovers(w, &root_key_leftovers(env_file, &[out]));
            Err(e)
        }
    }
}

/// The server's hosts as Canton permissions; refused for a state other than ACTIVE or
/// ONBOARDING, or a permission other than CONFIRMATION or OBSERVATION.
fn hosts_from_state(hosts: &[HostingTarget]) -> Result<Vec<ExpectedHost>> {
    hosts
        .iter()
        .map(|h| {
            let permission = match h.permission {
                p if p == HostingPermission::Confirmation as i32 => 2,
                p if p == HostingPermission::Observation as i32 => 3,
                p => bail!(
                    "the server lists host {} with permission {p}, which this command does not handle; \
                     nothing was signed (`cloud-agent hosting status` lists the hosts)",
                    h.participant_uid
                ),
            };
            let onboarding = match h.state {
                s if s == HostingParticipantState::Active as i32 => false,
                s if s == HostingParticipantState::Onboarding as i32 => true,
                s => bail!(
                    "the server lists host {} in state {s}, which this command does not handle; \
                     nothing was signed (`cloud-agent hosting status` lists the hosts)",
                    h.participant_uid
                ),
            };
            Ok(ExpectedHost {
                participant_uid: normalize_participant_uid_arg(&h.participant_uid),
                permission,
                onboarding,
            })
        })
        .collect()
}

/// The server's current PartyToParticipant mapping.
pub(crate) fn current_ptp(state: &GetPartyTopologyStateResponse) -> Result<PartyToParticipantSummary> {
    Ok(PartyToParticipantSummary {
        party: state.party_id.clone(),
        serial: state.ptp_serial,
        confirmation_threshold: state.confirmation_threshold,
        hosts: hosts_from_state(&state.hosts)?,
    })
}

/// Refuses a prepared transaction whose serials are not the live serial and the one after it.
pub(crate) fn ensure_next_serial(what: &str, live: u32, prepared: (u32, u32)) -> Result<()> {
    let (current, next) = prepared;
    ensure!(
        current == live && live.checked_add(1) == Some(next),
        "the server prepared {what} serial {current} -> {next}, but the live serial is {live}; \
         nothing was signed; run the command again"
    );
    Ok(())
}

/// The hosts after adding `added`; refused when it already hosts the party.
pub(crate) fn hosts_after_add(current: &[ExpectedHost], added: ExpectedHost) -> Result<Vec<ExpectedHost>> {
    ensure!(
        !current
            .iter()
            .any(|h| h.participant_uid == added.participant_uid),
        "{} already hosts this party; `cloud-agent hosting status` lists the hosts",
        added.participant_uid
    );
    let mut hosts = current.to_vec();
    hosts.push(added);
    Ok(hosts)
}

/// The hosts after removing `uid`; refused when it does not host the party.
pub(crate) fn hosts_after_remove(current: &[ExpectedHost], uid: &str) -> Result<Vec<ExpectedHost>> {
    ensure!(
        current.iter().any(|h| h.participant_uid == uid),
        "{uid} is not a host of this party; `cloud-agent hosting status` lists the hosts"
    );
    Ok(current
        .iter()
        .filter(|h| h.participant_uid != uid)
        .cloned()
        .collect())
}

fn describe_host(host: &ExpectedHost) -> String {
    let permission = match host.permission {
        2 => "CONFIRMATION".to_string(),
        3 => "OBSERVATION".to_string(),
        other => format!("permission {other}"),
    };
    if host.onboarding {
        format!("{permission}, onboarding")
    } else {
        permission
    }
}

/// The PartyToParticipant mapping `next` puts in place, and how it differs from the server's
/// `current` mapping.
fn format_ptp_change(
    current: &PartyToParticipantSummary,
    next: &PartyToParticipantSummary,
    op_keys: &[PartyPublicKey; 2],
    new_op_keys: bool,
) -> String {
    use std::fmt::Write as _;
    let mut s = String::new();
    let _ = writeln!(s, "PartyToParticipant transaction to sign with the root keys:");
    let _ = writeln!(s, "  Party:       {}", next.party);
    let _ = writeln!(s, "  Serial:      {} -> {}", current.serial, next.serial);
    let _ = writeln!(s, "  Hosts after this change ({}):", next.hosts.len());
    for host in &next.hosts {
        let _ = writeln!(s, "    {}  {}", host.participant_uid, describe_host(host));
    }
    let confirming = next.hosts.iter().filter(|h| h.permission == 2).count();
    let _ = writeln!(
        s,
        "  Confirmation threshold: {} of {confirming} confirming hosts",
        next.confirmation_threshold
    );
    let mut changes: Vec<String> = Vec::new();
    for host in &next.hosts {
        match current
            .hosts
            .iter()
            .find(|c| c.participant_uid == host.participant_uid)
        {
            None => changes.push(format!("+ {} ({})", host.participant_uid, describe_host(host))),
            Some(cur) if cur != host => changes.push(format!(
                "~ {}: {} -> {}",
                host.participant_uid,
                describe_host(cur),
                describe_host(host)
            )),
            Some(_) => {}
        }
    }
    for cur in &current.hosts {
        if !next.hosts.iter().any(|h| h.participant_uid == cur.participant_uid) {
            changes.push(format!("- {} ({})", cur.participant_uid, describe_host(cur)));
        }
    }
    if current.confirmation_threshold != next.confirmation_threshold {
        changes.push(format!(
            "threshold {} -> {}",
            current.confirmation_threshold, next.confirmation_threshold
        ));
    }
    if new_op_keys {
        changes.push("new operational keys".to_string());
    }
    if changes.is_empty() {
        changes.push("none".to_string());
    }
    let _ = writeln!(s, "  Changes from the server's current mapping:");
    for change in &changes {
        let _ = writeln!(s, "    {change}");
    }
    let [op_p384, op_mldsa] = op_keys;
    let _ = writeln!(
        s,
        "  Operational keys ({}): P-384 {}, ML-DSA-65 {}",
        if new_op_keys { "new" } else { "unchanged" },
        op_p384.canton_fingerprint(),
        op_mldsa.canton_fingerprint()
    );
    s
}

/// Shows the mapping a PartyToParticipant transaction puts in place, then requires
/// `sign serial <N>` typed before anything is signed.
async fn confirm_ptp_change(
    prompter: &dyn Prompter,
    out: &mut dyn Write,
    current: &PartyToParticipantSummary,
    next: &PartyToParticipantSummary,
    op_keys: &[PartyPublicKey; 2],
    new_op_keys: bool,
) -> Result<()> {
    let text = format_ptp_change(current, next, op_keys, new_op_keys);
    let _ = out.write_all(text.as_bytes());
    let phrase = format!("sign serial {}", next.serial);
    confirm_typed(prompter, out, &phrase, Yes::Refused).await
}

/// Copies `path` byte for byte into a new 0600 file `<path>.bak.<suffix>`, or `.bak.<suffix>.<n>`
/// for n below `tries` when taken; never replaces a file or follows a symlink. `None`: no `path`.
fn backup_file(path: &Path, suffix: &str, tries: u8) -> Result<Option<PathBuf>> {
    let body = match std::fs::read(path) {
        Ok(body) => Zeroizing::new(body),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("cannot read {}", path.display())),
    };
    let mut base = path.as_os_str().to_owned();
    base.push(".bak.");
    base.push(suffix);
    for n in 0..tries {
        let mut name = base.clone();
        if n > 0 {
            name.push(format!(".{n}"));
        }
        let backup = PathBuf::from(name);
        match crate::control::sync::write_new_private(&backup, &body) {
            Ok(()) => {
                sync_parent_dir(&backup).with_context(|| {
                    format!("{} was written, but its folder could not be synced", backup.display())
                })?;
                return Ok(Some(backup));
            }
            Err(e) if is_already_exists(&e) => {}
            Err(e) => return Err(e.context(format!("cannot write {}", backup.display()))),
        }
    }
    let taken = PathBuf::from(base);
    if tries > 1 {
        bail!("{} and the names numbered after it already exist", taken.display());
    }
    bail!("{} already exists", taken.display())
}

/// Copies `env_file`, every line of it, into a new backup file beside it.
fn backup_env_file(env_file: &Path) -> Result<Option<PathBuf>> {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    backup_file(env_file, &secs.to_string(), 10)
}

/// Copies `op_cert`, the op-cert.json in use, when present, to `<op_cert>.bak.<stage_ts>`.
fn backup_op_cert(op_cert: &Path, stage_ts: u64) -> Result<Option<PathBuf>> {
    backup_file(op_cert, &stage_ts.to_string(), 1)
}

/// "; the previous <name> is in <copy>" when a copy was kept.
fn previous_copy(name: &str, copy: Option<&Path>) -> String {
    copy.map_or_else(String::new, |path| {
        format!("; the previous {name} is in {}", path.display())
    })
}

/// The key set a rotation replaces, and the topology serial that counts its changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RotationKind {
    Root,
    Operational,
}

/// Total wall-clock budget for verifying slow Canton topology transactions (`ExecuteKeyRotation`,
/// `SubmitHostingProposal`, staged recovery) before giving up and leaving recovery to the next run.
pub(crate) const ROTATION_TOTAL_WAIT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(180);
/// Per-signer attempt timeout inside `probe_live_topology_state` so a hanging old signer never
/// starves the fallback candidate signer.
const TOPOLOGY_SIGNER_ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(8);
/// Overall per-attempt budget for a single `probe_live_topology_state` call (old signer +
/// candidate lookahead attempts).
const TOPOLOGY_PROBE_ATTEMPT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(45);
/// Maximum PTP serial lookahead deltas tried by the candidate signer when probing after hosting
/// updates may have advanced `ptp_serial`.
const MAX_CANDIDATE_PTP_SERIAL_LOOKAHEAD: u32 = 8;
/// Delay between consecutive `GetPartyTopologyState` refetches while Canton is still settling.
pub(crate) const ROTATION_POLL_INTERVAL: std::time::Duration = std::time::Duration::from_secs(3);
/// Always refetch live blockchain state at least this many times after an uncertain/failed topology RPC.
const MIN_ROTATION_REFETCH_ATTEMPTS: usize = 3;
const STAGED_DND_SERIAL_PREFIX: &str = "# SILVANA_STAGED_DND_SERIAL=";
const STAGED_PTP_SERIAL_PREFIX: &str = "# SILVANA_STAGED_PTP_SERIAL=";
const STAGED_DETACH_ROOT_MARKER: &str = "# SILVANA_STAGED_DETACH_ROOT=1";
const STAGED_RECOVERY_MARKER: &str = "# SILVANA_STAGED_RECOVERY=1";

/// Copies `op_cert` to `<op_cert>.bak.<stage_ts>` only if that backup does not already exist
/// (used when resuming/recovering a rotation whose initial run already created the backup).
fn backup_op_cert_if_missing(op_cert: &Path, stage_ts: u64) -> Result<Option<PathBuf>> {
    let mut existing = op_cert.as_os_str().to_owned();
    existing.push(".bak.");
    existing.push(stage_ts.to_string());
    let existing_path = PathBuf::from(existing);
    if existing_path.exists() {
        return Ok(Some(existing_path));
    }
    backup_op_cert(op_cert, stage_ts)
}

/// Format a staged rotation file body with optional `# SILVANA_STAGED_*` metadata comments
/// ignored by `FileVars` and `dotenvy` (fully backwards-compatible with legacy staged files).
fn format_staged_env_body(
    dnd_serial: u32,
    ptp_serial: u32,
    detach_root: bool,
    pairs: &[(&str, &str)],
) -> Zeroizing<String> {
    let mut header = format!(
        "{STAGED_DND_SERIAL_PREFIX}{dnd_serial}\n{STAGED_PTP_SERIAL_PREFIX}{ptp_serial}\n"
    );
    if detach_root {
        header.push_str(STAGED_DETACH_ROOT_MARKER);
        header.push('\n');
    }
    let lines = env_lines(pairs);
    let mut out = Zeroizing::new(String::with_capacity(
        header.len().saturating_add(lines.len()),
    ));
    out.push_str(&header);
    out.push_str(&lines);
    out
}

/// A recovery's staged file: the rotation format, marked so that only `recover-operational`
/// finishes it, as the old operational keys take no part.
fn format_recovery_staged_body(dnd_serial: u32, ptp_serial: u32, pairs: &[(&str, &str)]) -> Zeroizing<String> {
    let body = format_staged_env_body(dnd_serial, ptp_serial, false, pairs);
    let mut out = Zeroizing::new(String::with_capacity(
        STAGED_RECOVERY_MARKER.len().saturating_add(1).saturating_add(body.len()),
    ));
    out.push_str(STAGED_RECOVERY_MARKER);
    out.push('\n');
    out.push_str(&body);
    out
}

fn parse_staged_detach_requested(body: &str) -> bool {
    body.lines()
        .any(|line| line.trim() == STAGED_DETACH_ROOT_MARKER)
}

fn parse_staged_recovery(body: &str) -> bool {
    body.lines().any(|line| line.trim() == STAGED_RECOVERY_MARKER)
}

fn parse_staged_serial_hints(body: &str) -> Option<(u32, u32)> {
    let mut dnd: Option<u32> = None;
    let mut ptp: Option<u32> = None;
    for line in body.lines() {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix(STAGED_DND_SERIAL_PREFIX) {
            dnd = rest.trim().parse::<u32>().ok();
        } else if let Some(rest) = trimmed.strip_prefix(STAGED_PTP_SERIAL_PREFIX) {
            ptp = rest.trim().parse::<u32>().ok();
        }
    }
    match (dnd, ptp) {
        (Some(d), Some(p)) if d >= 1 && p >= 1 => Some((d, p)),
        _ => None,
    }
}

fn parse_staged_filename(env_name: &str, file_name: &str) -> Option<(RotationKind, u64)> {
    let rest = file_name.strip_prefix(env_name)?;
    if let Some(ts_str) = rest.strip_prefix(".staged-root.") {
        return ts_str.parse::<u64>().ok().map(|ts| (RotationKind::Root, ts));
    }
    if let Some(ts_str) = rest.strip_prefix(".staged-op.") {
        return ts_str
            .parse::<u64>()
            .ok()
            .map(|ts| (RotationKind::Operational, ts));
    }
    None
}

struct StagedRotation {
    path: PathBuf,
    kind: RotationKind,
    stage_ts: u64,
    hinted_serials: Option<(u32, u32)>,
    detach_requested: bool,
    /// Written by `recover-operational`, which alone finishes it.
    recovery: bool,
    p384_priv: Zeroizing<String>,
    p384_pub: String,
    mldsa_priv: Zeroizing<String>,
    mldsa_pub: String,
    p384_pk: PartyPublicKey,
    mldsa_pk: PartyPublicKey,
}

impl StagedRotation {
    fn fingerprints(&self) -> [String; 2] {
        [
            self.p384_pk.canton_fingerprint(),
            self.mldsa_pk.canton_fingerprint(),
        ]
    }

    fn age_secs(&self) -> u64 {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();
        now.saturating_sub(self.stage_ts)
    }

    fn env_already_matches(&self, vars: &crate::env::FileVars) -> bool {
        match self.kind {
            RotationKind::Root => {
                let pubs_match = vars.get("PARTY_AGENT_ROOT_P384_PUBLIC_KEY")
                    == Some(self.p384_pub.as_str())
                    && vars.get("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY")
                        == Some(self.mldsa_pub.as_str());
                if !pubs_match {
                    return false;
                }
                let priv_p384 = vars.get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY");
                let priv_mldsa = vars.get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY");
                let both_online_match = priv_p384 == Some(self.p384_priv.as_str())
                    && priv_mldsa == Some(self.mldsa_priv.as_str());
                let both_detached = priv_p384.is_none() && priv_mldsa.is_none();
                both_online_match || both_detached
            }
            RotationKind::Operational => {
                vars.get("PARTY_AGENT_OP_P384_PRIVATE_KEY") == Some(self.p384_priv.as_str())
                    && vars.get("PARTY_AGENT_OP_P384_PUBLIC_KEY") == Some(self.p384_pub.as_str())
                    && vars.get("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY")
                        == Some(self.mldsa_priv.as_str())
                    && vars.get("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY")
                        == Some(self.mldsa_pub.as_str())
            }
        }
    }

    fn build_candidate_signer(
        &self,
        vars: &crate::env::FileVars,
        env_file: &Path,
        old_signer: &AgentSigner,
    ) -> Result<(SealedPartyKey, AgentSigner)> {
        let p384_sealed = match decode_party_private_key(self.p384_priv.as_str())? {
            SealedPartyKey::EcP384(s) => s,
            _ => bail!(
                "staged P-384 private key in {} is not P-384",
                self.path.display()
            ),
        };
        let mldsa_sealed = decode_party_private_key(self.mldsa_priv.as_str())?;
        let sealed = match self.kind {
            RotationKind::Operational => {
                let (r_p384_pk, r_mldsa_pk) = old_signer
                    .root_public_keys()
                    .ok_or_else(|| anyhow!("missing root public keys"))?;
                let PartyPublicKey::EcP384(r_p384_spki) = r_p384_pk else {
                    bail!("invalid root P-384 key");
                };
                let PartyPublicKey::MlDsa65(r_mldsa_spki) = r_mldsa_pk else {
                    bail!("invalid root ML-DSA-65 key");
                };
                SealedPartyKey::from_composite(CompositeSealedKey {
                    op_p384: p384_sealed,
                    op_mldsa65: Box::new(mldsa_sealed),
                    root_p384_spki: r_p384_spki,
                    root_mldsa65_spki: r_mldsa_spki,
                    root_p384: None,
                    root_mldsa65: None,
                })
            }
            RotationKind::Root => {
                let PartyPublicKey::EcP384(new_r_p384_spki) = self.p384_pk else {
                    bail!("invalid staged root P-384 SPKI");
                };
                let PartyPublicKey::MlDsa65(new_r_mldsa_spki) = self.mldsa_pk else {
                    bail!("invalid staged root ML-DSA-65 SPKI");
                };
                let op_p384_env = Zeroizing::new(
                    lookup_from_file_vars(vars, "PARTY_AGENT_OP_P384_PRIVATE_KEY").ok_or_else(
                        || {
                            anyhow!(
                                "PARTY_AGENT_OP_P384_PRIVATE_KEY missing from {}",
                                env_file.display()
                            )
                        },
                    )?,
                );
                let op_mldsa_env = Zeroizing::new(
                    lookup_from_file_vars(vars, "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY").ok_or_else(
                        || {
                            anyhow!(
                                "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY missing from {}",
                                env_file.display()
                            )
                        },
                    )?,
                );
                let op_p384_s = match decode_party_private_key(&op_p384_env)? {
                    SealedPartyKey::EcP384(s) => s,
                    _ => bail!("invalid operational P-384 key in {}", env_file.display()),
                };
                let op_mldsa_s = decode_party_private_key(&op_mldsa_env)?;
                SealedPartyKey::from_composite(CompositeSealedKey {
                    op_p384: op_p384_s,
                    op_mldsa65: Box::new(op_mldsa_s),
                    root_p384_spki: new_r_p384_spki,
                    root_mldsa65_spki: new_r_mldsa_spki,
                    root_p384: Some(p384_sealed),
                    root_mldsa65: Some(Box::new(mldsa_sealed)),
                })
            }
        };
        let signer = agent_logic::signer::resolve_with(
            &sealed,
            &agent_logic::control_store::ControlEnv::default(),
        )?;
        Ok((sealed, signer))
    }
}

fn load_staged_rotation(path: &Path, explicit_kind: Option<(RotationKind, u64)>) -> Result<StagedRotation> {
    let bytes = read_bounded(path, LEFTOVER_SCAN_MAX_BYTES)
        .with_context(|| format!("cannot read staged key file {}", path.display()))?
        .ok_or_else(|| {
            anyhow!(
                "staged key file {} exceeds {LEFTOVER_SCAN_MAX_BYTES} bytes",
                path.display()
            )
        })?;
    let body = std::str::from_utf8(&bytes)
        .map_err(|_| anyhow!("staged key file {} is not UTF-8 text", path.display()))?;
    let hinted_serials = parse_staged_serial_hints(body);
    let detach_requested = parse_staged_detach_requested(body);
    let recovery = parse_staged_recovery(body);
    let vars = crate::env::FileVars::from_body(&bytes)
        .with_context(|| format!("cannot parse staged key file {}", path.display()))?;

    let (kind, stage_ts) = if let Some(pair) = explicit_kind {
        pair
    } else {
        let inferred_kind = if vars.get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY").is_some() {
            RotationKind::Root
        } else if vars.get("PARTY_AGENT_OP_P384_PRIVATE_KEY").is_some() {
            RotationKind::Operational
        } else {
            bail!(
                "{} does not contain staged root or operational composite keys",
                path.display()
            );
        };
        let inferred_ts = path
            .file_name()
            .and_then(|n| n.to_str())
            .and_then(|n| n.rsplit('.').next())
            .and_then(|s| s.parse::<u64>().ok())
            .filter(|&ts| ts > 0)
            .or_else(|| {
                std::fs::metadata(path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_secs())
                    .filter(|&ts| ts > 0)
            })
            .unwrap_or_else(|| {
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs()
                    .max(1)
            });
        (inferred_kind, inferred_ts)
    };
    ensure!(
        !recovery || kind == RotationKind::Operational,
        "{} is marked as a recovery of the operational keys but holds root keys",
        path.display()
    );

    let (p384_priv_var, p384_pub_var, mldsa_priv_var, mldsa_pub_var) = match kind {
        RotationKind::Root => (
            "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
            "PARTY_AGENT_ROOT_P384_PUBLIC_KEY",
            "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
            "PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY",
        ),
        RotationKind::Operational => (
            "PARTY_AGENT_OP_P384_PRIVATE_KEY",
            "PARTY_AGENT_OP_P384_PUBLIC_KEY",
            "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
            "PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY",
        ),
    };
    let p384_priv = Zeroizing::new(
        vars.get(p384_priv_var)
            .ok_or_else(|| anyhow!("{} missing {p384_priv_var}", path.display()))?
            .to_string(),
    );
    let p384_pub = vars
        .get(p384_pub_var)
        .ok_or_else(|| anyhow!("{} missing {p384_pub_var}", path.display()))?
        .to_string();
    let mldsa_priv = Zeroizing::new(
        vars.get(mldsa_priv_var)
            .ok_or_else(|| anyhow!("{} missing {mldsa_priv_var}", path.display()))?
            .to_string(),
    );
    let mldsa_pub = vars
        .get(mldsa_pub_var)
        .ok_or_else(|| anyhow!("{} missing {mldsa_pub_var}", path.display()))?
        .to_string();

    let p384_sealed = match decode_party_private_key(p384_priv.as_str())? {
        s @ SealedPartyKey::EcP384(_) => s,
        _ => bail!("{p384_priv_var} in {} is not P-384", path.display()),
    };
    let mldsa_sealed = match decode_party_private_key(mldsa_priv.as_str())? {
        k @ (SealedPartyKey::MlDsa65Seed(_) | SealedPartyKey::MlDsa65Expanded(_)) => k,
        _ => bail!("{mldsa_priv_var} in {} is not ML-DSA-65", path.display()),
    };
    let p384_pk = derive_party_public_key(&p384_sealed)?;
    let mldsa_pk = derive_party_public_key(&mldsa_sealed)?;
    let parsed_p384_pub = agent_logic::config::parse_party_public_key_env(&p384_pub)
        .with_context(|| format!("invalid {p384_pub_var} in {}", path.display()))?;
    let parsed_mldsa_pub = agent_logic::config::parse_party_public_key_env(&mldsa_pub)
        .with_context(|| format!("invalid {mldsa_pub_var} in {}", path.display()))?;
    ensure!(
        p384_pk == parsed_p384_pub && mldsa_pk == parsed_mldsa_pub,
        "staged public keys in {} do not match staged private keys",
        path.display()
    );

    Ok(StagedRotation {
        path: path.to_path_buf(),
        kind,
        stage_ts,
        hinted_serials,
        detach_requested,
        recovery,
        p384_priv,
        p384_pub,
        mldsa_priv,
        mldsa_pub,
        p384_pk,
        mldsa_pk,
    })
}

fn discover_staged_rotations(env_file: &Path) -> Result<Vec<StagedRotation>> {
    let Some(env_name) = env_file.file_name().and_then(|n| n.to_str()) else {
        return Ok(Vec::new());
    };
    let dir = env_file
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(fname) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if let Some((kind, ts)) = parse_staged_filename(env_name, fname)
            && std::fs::metadata(&path).is_ok_and(|m| m.is_file())
        {
            found.push(load_staged_rotation(&path, Some((kind, ts)))?);
        }
    }
    found.sort_by(|a, b| a.stage_ts.cmp(&b.stage_ts).then_with(|| a.path.cmp(&b.path)));
    Ok(found)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OnChainRotationState {
    CommittedStaged {
        dnd_serial: u32,
        ptp_serial: u32,
    },
    StillCurrent {
        dnd_serial: u32,
        ptp_serial: u32,
    },
    DivergedOther {
        dnd_serial: u32,
        ptp_serial: u32,
        live_fps: Vec<String>,
    },
}

fn sorted_unique_fps(fps: &[String]) -> Vec<String> {
    let mut out: Vec<String> = fps.to_vec();
    out.sort();
    out.dedup();
    out
}

fn live_fps_for_kind(kind: RotationKind, live: &GetPartyTopologyStateResponse) -> Vec<String> {
    match kind {
        RotationKind::Root => sorted_unique_fps(&live.root_owner_fingerprints),
        RotationKind::Operational => {
            let fps: Vec<String> = live
                .operational_keys
                .iter()
                .map(|k| k.fingerprint.clone())
                .collect();
            sorted_unique_fps(&fps)
        }
    }
}

fn classify_onchain_rotation_state(
    kind: RotationKind,
    live: &GetPartyTopologyStateResponse,
    current_fps: &[String; 2],
    staged_fps: &[String; 2],
) -> OnChainRotationState {
    let live_fps = live_fps_for_kind(kind, live);
    let cur = sorted_unique_fps(current_fps);
    let staged = sorted_unique_fps(staged_fps);
    if !staged.is_empty() && live_fps == staged {
        OnChainRotationState::CommittedStaged {
            dnd_serial: live.dnd_serial,
            ptp_serial: live.ptp_serial,
        }
    } else if !cur.is_empty() && live_fps == cur {
        OnChainRotationState::StillCurrent {
            dnd_serial: live.dnd_serial,
            ptp_serial: live.ptp_serial,
        }
    } else {
        OnChainRotationState::DivergedOther {
            dnd_serial: live.dnd_serial,
            ptp_serial: live.ptp_serial,
            live_fps,
        }
    }
}

/// Build an `OpCertBundle` (for in-memory session probing or final persistence) at
/// `(target_dnd_serial, target_ptp_serial)`, preserving existing `root_links` and appending
/// a `RootRotationLink` (deduplicated by `to_dnd_serial`) for root rotations.
#[allow(clippy::too_many_arguments)]
fn build_candidate_op_cert_bundle(
    kind: RotationKind,
    network: &str,
    party_id: &str,
    from_dnd_serial: u32,
    target_dnd_serial: u32,
    target_ptp_serial: u32,
    old_bundle: Option<&OpCertBundle>,
    old_signer: &AgentSigner,
    candidate_signer: &AgentSigner,
) -> Result<OpCertBundle> {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let mut root_links = old_bundle.map(|b| b.root_links.clone()).unwrap_or_default();
    match kind {
        RotationKind::Operational => {
            let (r_p384_pk, r_mldsa_pk) = old_signer
                .root_public_keys()
                .ok_or_else(|| anyhow!("missing root public keys"))?;
            let (op_p384_pk, op_mldsa_pk) = candidate_signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing candidate operational public keys"))?;
            let op_cert = OperationalKeyCert {
                network: network.to_string(),
                party_id: party_id.to_string(),
                dnd_serial: target_dnd_serial,
                ptp_serial: target_ptp_serial,
                root_p384_public_key: r_p384_pk,
                root_mldsa65_public_key: r_mldsa_pk,
                op_p384_public_key: op_p384_pk,
                op_mldsa65_public_key: op_mldsa_pk,
                issued_at: now_secs,
            };
            let op_cert_canonical = op_cert.canonical_bytes()?;
            let op_cert_sig = old_signer.sign_root_delegation_canonical(&op_cert_canonical)?;
            Ok(OpCertBundle {
                op_cert_canonical_b64: STANDARD.encode(&op_cert_canonical),
                op_cert_sig_b64: STANDARD.encode(&op_cert_sig),
                root_links,
            })
        }
        RotationKind::Root => {
            let (old_r_p384, old_r_mldsa) = old_signer
                .root_public_keys()
                .ok_or_else(|| anyhow!("missing old root public keys"))?;
            let (new_r_p384, new_r_mldsa) = candidate_signer
                .root_public_keys()
                .ok_or_else(|| anyhow!("missing candidate root public keys"))?;
            let (op_p384_pk, op_mldsa_pk) = old_signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing operational public keys"))?;
            let already_linked = old_bundle
                .and_then(|b| b.to_parsed().ok())
                .is_some_and(|(_, _, _, links)| {
                    links.last().is_some_and(|last_link| {
                        RootRotationLink::parse_canonical(&last_link.link_canonical)
                            .ok()
                            .is_some_and(|parsed| parsed.to_dnd_serial == target_dnd_serial)
                    })
                });
            if !already_linked {
                // Always link from `target_dnd_serial - 1` (clamped at 1) so multi-hop `2 -> 3`
                // root rotations never forge a bogus `from_dnd_serial = 1` link when an old
                // `op-cert.json` was missing or overwritten before recovery.
                let _ = from_dnd_serial;
                let link_from_dnd_serial = target_dnd_serial.saturating_sub(1).max(1);
                let link = RootRotationLink {
                    network: network.to_string(),
                    party_id: party_id.to_string(),
                    from_dnd_serial: link_from_dnd_serial,
                    to_dnd_serial: target_dnd_serial,
                    old_root_p384_public_key: old_r_p384,
                    old_root_mldsa65_public_key: old_r_mldsa,
                    new_root_p384_public_key: new_r_p384.clone(),
                    new_root_mldsa65_public_key: new_r_mldsa.clone(),
                    issued_at: now_secs,
                };
                let link_canonical = link.canonical_bytes()?;
                let old_root_sig = old_signer.sign_root_delegation_canonical(&link_canonical)?;
                let new_root_sig =
                    candidate_signer.sign_root_delegation_canonical(&link_canonical)?;
                root_links.push(PersistedRootLink {
                    link_canonical_b64: STANDARD.encode(&link_canonical),
                    old_root_sig_b64: STANDARD.encode(&old_root_sig),
                    new_root_sig_b64: STANDARD.encode(&new_root_sig),
                });
            }
            let op_cert = OperationalKeyCert {
                network: network.to_string(),
                party_id: party_id.to_string(),
                dnd_serial: target_dnd_serial,
                ptp_serial: target_ptp_serial,
                root_p384_public_key: new_r_p384,
                root_mldsa65_public_key: new_r_mldsa,
                op_p384_public_key: op_p384_pk,
                op_mldsa65_public_key: op_mldsa_pk,
                issued_at: now_secs,
            };
            let op_cert_canonical = op_cert.canonical_bytes()?;
            let op_cert_sig =
                candidate_signer.sign_root_delegation_canonical(&op_cert_canonical)?;
            Ok(OpCertBundle {
                op_cert_canonical_b64: STANDARD.encode(&op_cert_canonical),
                op_cert_sig_b64: STANDARD.encode(&op_cert_sig),
                root_links,
            })
        }
    }
}

fn is_retired_serial_session_err(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("retired topology serial")
}

fn is_exceeds_serial_session_err(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}");
    msg.contains("exceeds recorded Canton topology serial")
}

fn is_auth_or_session_rejection(err: &anyhow::Error) -> bool {
    err.chain().any(|cause| {
        if let Some(status) = cause.downcast_ref::<crate::ledger_client::RpcStatus>() {
            return matches!(
                status.code,
                tonic::Code::Unauthenticated | tonic::Code::PermissionDenied
            );
        }
        if let Some(status) = cause.downcast_ref::<tonic::Status>() {
            return matches!(
                status.code(),
                tonic::Code::Unauthenticated | tonic::Code::PermissionDenied
            );
        }
        false
    })
}

struct CandidateProbe<'a> {
    kind: RotationKind,
    candidate_signer: &'a AgentSigner,
    from_dnd_serial: u32,
    base_dnd_serial: u32,
    base_ptp_serial: u32,
    old_bundle: Option<&'a OpCertBundle>,
}

/// Generic sub-bounded dual-signer probe runner:
/// - Bounds the `old_signer` attempt with `signer_timeout`.
/// - Falls through to `candidate_signer` immediately on timeout or error (the caller skips any
///   second `old_signer` retry when `is_retired_serial_session_err` is already true).
/// - Bounds each candidate serial lookahead delta (`0..=max_lookahead`) with `signer_timeout`,
///   advancing `delta` ONLY on `is_retired_serial_session_err` (stopping immediately on
///   `is_exceeds_serial_session_err` or any other error).
/// - Bounds the overall probe with `probe_timeout`.
async fn probe_dual_signers_with<T, OldFut, CandFn, CandFut>(
    signer_timeout: std::time::Duration,
    probe_timeout: std::time::Duration,
    max_lookahead: u32,
    try_old: OldFut,
    try_candidate: Option<CandFn>,
) -> Result<T>
where
    OldFut: std::future::Future<Output = Result<T>>,
    CandFn: FnMut(u32) -> CandFut,
    CandFut: std::future::Future<Output = Result<T>>,
{
    let probe_fut = async {
        let old_err = match tokio::time::timeout(signer_timeout, try_old).await {
            Ok(Ok(val)) => return Ok(val),
            Ok(Err(e)) => Some(e),
            Err(_) => Some(anyhow!(
                "old-signer topology probe timed out after {}s",
                signer_timeout.as_secs()
            )),
        };

        if let Some(mut cand_fn) = try_candidate {
            let mut cand_err: Option<anyhow::Error> = None;
            for delta in 0u32..=max_lookahead {
                match tokio::time::timeout(signer_timeout, cand_fn(delta)).await {
                    Ok(Ok(val)) => return Ok(val),
                    Ok(Err(e)) => {
                        let retry_next_serial =
                            delta < max_lookahead
                                && is_retired_serial_session_err(&e)
                                && !is_exceeds_serial_session_err(&e);
                        cand_err = Some(e);
                        if !retry_next_serial {
                            break;
                        }
                    }
                    Err(_) => {
                        cand_err = Some(anyhow!(
                            "candidate-signer topology probe (lookahead +{delta}) timed out after {}s",
                            signer_timeout.as_secs()
                        ));
                        break;
                    }
                }
            }
            return Err(cand_err
                .or(old_err)
                .unwrap_or_else(|| anyhow!("failed probing live Canton topology state")));
        }

        Err(old_err.unwrap_or_else(|| anyhow!("failed probing live Canton topology state")))
    };

    tokio::time::timeout(probe_timeout, probe_fut)
        .await
        .map_err(|_| {
            anyhow!(
                "timed out after {}s probing live Canton topology state",
                probe_timeout.as_secs()
            )
        })?
}

/// RAII guard that snapshots and restores `SessionManager`'s cached composite `op-cert` bundle
/// and path on drop (including early `?` returns, errors, or timeout cancellation), unless
/// explicitly committed.
struct OpCertProbeRestoreGuard {
    saved: Vec<(agent_control::AgentKey, Option<OpCertBundle>, Option<PathBuf>)>,
    committed: bool,
}

impl OpCertProbeRestoreGuard {
    fn snapshot(keys: impl IntoIterator<Item = agent_control::AgentKey>) -> Self {
        let mut saved: Vec<(agent_control::AgentKey, Option<OpCertBundle>, Option<PathBuf>)> =
            Vec::new();
        for key in keys {
            if saved.iter().any(|(k, _, _)| k == &key) {
                continue;
            }
            let bundle = SessionManager::composite_op_cert(&key);
            let path = SessionManager::composite_op_cert_path(&key);
            saved.push((key, bundle, path));
        }
        Self {
            saved,
            committed: false,
        }
    }

    #[cfg(test)]
    fn commit(&mut self) {
        self.committed = true;
    }
}

impl Drop for OpCertProbeRestoreGuard {
    fn drop(&mut self) {
        if self.committed {
            return;
        }
        for (key, bundle, path) in self.saved.drain(..) {
            match bundle {
                Some(b) => SessionManager::set_composite_op_cert(&key, b),
                None => SessionManager::clear_composite_op_cert(&key),
            }
            match path {
                Some(p) => SessionManager::set_composite_op_cert_path(&key, p),
                None => SessionManager::clear_composite_op_cert_path(&key),
            }
        }
    }
}

/// Probe live Canton blockchain state (`GetPartyTopologyState`) under
/// `TOPOLOGY_PROBE_ATTEMPT_TIMEOUT`, trying `old_signer` first (bounded by
/// `TOPOLOGY_SIGNER_ATTEMPT_TIMEOUT`) and falling back to `candidate` (each lookahead serial
/// attempt bounded by `TOPOLOGY_SIGNER_ATTEMPT_TIMEOUT`) when TiDB already ratcheted on-chain.
async fn probe_live_topology_state(
    op_cert_file: &Path,
    vars: &crate::env::FileVars,
    old_signer: &AgentSigner,
    old_bundle: Option<&OpCertBundle>,
    candidate: Option<&CandidateProbe<'_>>,
) -> Result<GetPartyTopologyStateResponse> {
    let mut snapshot_keys = vec![old_signer.public_key()];
    if let Some(cand) = candidate {
        let cand_key = cand.candidate_signer.public_key();
        if cand_key != old_signer.public_key() {
            snapshot_keys.push(cand_key);
        }
    }
    let _restore_guard = OpCertProbeRestoreGuard::snapshot(snapshot_keys);

    let party_id_opt = lookup_from_file_vars(vars, "PARTY_AGENT");
    let old_bundle_for_old_signer = old_bundle.or_else(|| candidate.and_then(|c| c.old_bundle));
    let try_old = async {
        let cert_arg = if let Some(old_b) = old_bundle_for_old_signer {
            if !op_cert_bundle_matches_signer(old_b, old_signer, party_id_opt.as_deref()) {
                bail!("skipping old-signer probe: provided op-cert bundle does not match old signer");
            }
            let old_key = old_signer.public_key();
            SessionManager::clear_composite_op_cert_path(&old_key);
            SessionManager::set_composite_op_cert(&old_key, old_b.clone());
            None
        } else {
            Some(op_cert_file)
        };
        let (_, _, _, mut client) = connect_topology_client_with_timeout(
            cert_arg,
            vars,
            old_signer,
            TOPOLOGY_SIGNER_ATTEMPT_TIMEOUT.as_secs(),
        )
        .await?;
        match client.get_party_topology_state().await {
            Ok(state) => Ok(state),
            Err(first_err) => {
                // Only attempt a zero-quota session reopen when the RPC failed with an auth/session
                // rejection that is not a topology serial mismatch.
                if is_auth_or_session_rejection(&first_err)
                    && !is_retired_serial_session_err(&first_err)
                    && !is_exceeds_serial_session_err(&first_err)
                    && SessionManager::reopen_for_signer(old_signer)
                        .await
                        .unwrap_or(false)
                    && let Ok(state) = client.get_party_topology_state().await
                {
                    return Ok(state);
                }
                Err(first_err)
            }
        }
    };

    let cand_ctx = if let Some(cand) = candidate {
        let party_id = lookup_from_file_vars(vars, "PARTY_AGENT")
            .ok_or_else(|| anyhow!("PARTY_AGENT is required in .env"))?;
        let grpc_url = lookup_from_file_vars(vars, "ORDERBOOK_GRPC_URL")
            .ok_or_else(|| anyhow!("ORDERBOOK_GRPC_URL is required in .env"))?;
        let sync_id = lookup_from_file_vars(vars, "SYNCHRONIZER_ID").unwrap_or_default();
        let network = lookup_from_file_vars(vars, "CANTON_CHAIN")
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                agent_logic::config::infer_session_network(None, &sync_id, &grpc_url).to_string()
            });
        let node_name =
            lookup_from_file_vars(vars, "NODE_NAME").filter(|s| !s.trim().is_empty());
        let ledger_pk_raw =
            lookup_from_file_vars(vars, "LEDGER_SERVICE_PUBLIC_KEY").unwrap_or_default();
        let ledger_pk = if ledger_pk_raw.trim().is_empty() {
            [0u8; 32]
        } else {
            decode_public_key(ledger_pk_raw.trim())
                .context("invalid LEDGER_SERVICE_PUBLIC_KEY in .env")?
        };
        Some((cand, party_id, grpc_url, network, node_name, ledger_pk))
    } else {
        None
    };

    let try_candidate = cand_ctx.as_ref().map(|(cand, party_id, grpc_url, network, node_name, ledger_pk)| {
        let cand = *cand;
        move |delta: u32| async move {
            let try_ptp = cand.base_ptp_serial.saturating_add(delta);
            let pk = cand.candidate_signer.public_key();
            let reuse_active = agent_logic::signer::active_session_for(&pk).is_some_and(|active| {
                let vc = active.verified_cert();
                vc.party_id() == party_id
                    && vc.network() == network
                    && vc.dnd_serial() == cand.base_dnd_serial
                    && vc.ptp_serial() == try_ptp
            });
            if !reuse_active {
                let bundle = build_candidate_op_cert_bundle(
                    cand.kind,
                    network,
                    party_id,
                    cand.from_dnd_serial,
                    cand.base_dnd_serial,
                    try_ptp,
                    cand.old_bundle,
                    old_signer,
                    cand.candidate_signer,
                )?;
                let prev_bundle = SessionManager::composite_op_cert(&pk);
                let prev_path = SessionManager::composite_op_cert_path(&pk);
                SessionManager::clear_composite_op_cert_path(&pk);
                SessionManager::set_composite_op_cert(&pk, bundle);
                if let Err(e) = SessionManager::open_and_activate(
                    cand.candidate_signer,
                    grpc_url,
                    network,
                    party_id,
                    None,
                    agent_logic::signer::AuthMode::from_env(),
                )
                .await
                {
                    match prev_bundle {
                        Some(b) => SessionManager::set_composite_op_cert(&pk, b),
                        None => SessionManager::clear_composite_op_cert(&pk),
                    }
                    match prev_path {
                        Some(p) => SessionManager::set_composite_op_cert_path(&pk, p),
                        None => SessionManager::clear_composite_op_cert_path(&pk),
                    }
                    return Err(e);
                }
            }
            let mut client = DAppProviderClient::with_signer(
                grpc_url,
                party_id,
                "agent",
                cand.candidate_signer.clone(),
                3600,
                node_name.as_deref(),
                ledger_pk,
                None,
                Some(TOPOLOGY_SIGNER_ATTEMPT_TIMEOUT.as_secs()),
            )
            .await?;
            client.get_party_topology_state().await
        }
    });

    probe_dual_signers_with(
        TOPOLOGY_SIGNER_ATTEMPT_TIMEOUT,
        TOPOLOGY_PROBE_ATTEMPT_TIMEOUT,
        MAX_CANDIDATE_PTP_SERIAL_LOOKAHEAD,
        try_old,
        try_candidate,
    )
    .await
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum OnChainWaitOutcome {
    Committed {
        dnd_serial: u32,
        ptp_serial: u32,
    },
    Diverged {
        dnd_serial: u32,
        ptp_serial: u32,
        live_fps: Vec<String>,
    },
    StillPending {
        last_state: Option<(u32, u32)>,
        last_error: Option<String>,
        attempts: usize,
    },
}

#[allow(clippy::too_many_arguments)]
async fn await_rotation_on_chain_with<F, Fut>(
    kind: RotationKind,
    current_fps: &[String; 2],
    staged_fps: &[String; 2],
    submit_started: tokio::time::Instant,
    total_wait: std::time::Duration,
    poll_interval: std::time::Duration,
    min_attempts: usize,
    mut probe: F,
) -> OnChainWaitOutcome
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<GetPartyTopologyStateResponse>>,
{
    let mut attempts = 0usize;
    let mut last_state: Option<(u32, u32)> = None;
    let mut last_error: Option<String> = None;

    loop {
        if attempts > 0 {
            let elapsed = submit_started.elapsed();
            if elapsed >= total_wait && attempts >= min_attempts {
                break;
            }
            let sleep_for = if attempts < min_attempts {
                poll_interval
            } else {
                poll_interval.min(total_wait.saturating_sub(elapsed))
            };
            if !sleep_for.is_zero() {
                tokio::time::sleep(sleep_for).await;
            }
        }
        attempts = attempts.saturating_add(1);
        match probe().await {
            Ok(live) => {
                last_error = None;
                match classify_onchain_rotation_state(kind, &live, current_fps, staged_fps) {
                    OnChainRotationState::CommittedStaged {
                        dnd_serial,
                        ptp_serial,
                    } => {
                        return OnChainWaitOutcome::Committed {
                            dnd_serial,
                            ptp_serial,
                        };
                    }
                    OnChainRotationState::DivergedOther {
                        dnd_serial,
                        ptp_serial,
                        live_fps,
                    } => {
                        return OnChainWaitOutcome::Diverged {
                            dnd_serial,
                            ptp_serial,
                            live_fps,
                        };
                    }
                    OnChainRotationState::StillCurrent {
                        dnd_serial,
                        ptp_serial,
                    } => {
                        last_state = Some((dnd_serial, ptp_serial));
                    }
                }
            }
            Err(e) => {
                last_error = Some(format!("{e:#}"));
            }
        }
        if submit_started.elapsed() >= total_wait && attempts >= min_attempts {
            break;
        }
    }

    OnChainWaitOutcome::StillPending {
        last_state,
        last_error,
        attempts,
    }
}

/// Expected on-chain effect of a `SubmitHostingProposal` update, verified during uncertain-RPC
/// recovery so an unrelated concurrent `ptp_serial` bump never falsely confirms our update.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ExpectedHostingEffect {
    AddHost {
        participant_uid: String,
        permission: i32,
        confirmation_threshold: u32,
    },
    RemoveHost {
        participant_uid: String,
        confirmation_threshold: u32,
    },
    SetThreshold {
        confirmation_threshold: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum HostingRecoveryCheck {
    ConfirmedActive,
    ConfirmedPendingProposal,
    NotYetConfirmed,
}

fn classify_hosting_onchain_recovery(
    live: &GetPartyTopologyStateResponse,
    is_proposal: bool,
    expected_serial: u32,
    tx_hash: &[u8],
    expected_effect: &ExpectedHostingEffect,
) -> HostingRecoveryCheck {
    if live.ptp_serial >= expected_serial {
        let effect_matches = match expected_effect {
            ExpectedHostingEffect::AddHost {
                participant_uid,
                permission,
                confirmation_threshold,
            } => {
                live.confirmation_threshold == *confirmation_threshold
                    && live.hosts.iter().any(|h| {
                        normalize_participant_uid_arg(&h.participant_uid) == *participant_uid
                            && h.permission == *permission
                    })
            }
            ExpectedHostingEffect::RemoveHost {
                participant_uid,
                confirmation_threshold,
            } => {
                live.confirmation_threshold == *confirmation_threshold
                    && !live.hosts.iter().any(|h| {
                        normalize_participant_uid_arg(&h.participant_uid) == *participant_uid
                    })
            }
            ExpectedHostingEffect::SetThreshold {
                confirmation_threshold,
            } => live.confirmation_threshold == *confirmation_threshold,
        };
        if effect_matches {
            return HostingRecoveryCheck::ConfirmedActive;
        }
    }
    if is_proposal && !tx_hash.is_empty() {
        let expected_hex = hex::encode(tx_hash);
        let exact_proposal = live.pending_proposals.iter().any(|p| {
            p.serial == expected_serial
                && hex::encode(&p.tx_hash).eq_ignore_ascii_case(&expected_hex)
        });
        if exact_proposal {
            return HostingRecoveryCheck::ConfirmedPendingProposal;
        }
    }
    HostingRecoveryCheck::NotYetConfirmed
}

/// Prefer the pre-activation `fallback_begin_offset` recorded by `PrepareHostingUpdate` (`> 0`)
/// over `live_ledger_end_offset` (which has already advanced past the topology transaction).
fn recovered_begin_offset_exclusive(
    fallback_begin_offset: i64,
    live_ledger_end_offset: i64,
) -> i64 {
    if fallback_begin_offset > 0 {
        fallback_begin_offset
    } else {
        live_ledger_end_offset
    }
}

/// Verify a `SubmitHostingProposal` call that failed/timed out after submission by refetching live
/// Canton blockchain state (`GetPartyTopologyState`) every `3s` for up to `180s`.
#[allow(clippy::too_many_arguments)]
async fn submit_hosting_with_onchain_recovery(
    op_cert_file: &Path,
    vars: &crate::env::FileVars,
    signer: &AgentSigner,
    client: &mut DAppProviderClient,
    is_proposal: bool,
    expected_serial: u32,
    tx_hash: &[u8],
    expected_effect: &ExpectedHostingEffect,
    serialized_tx: Vec<u8>,
    signatures: Vec<orderbook_proto::ledger::CantonSignature>,
    fallback_begin_offset: i64,
) -> Result<SubmitHostingProposalResponse> {
    let submit_started = tokio::time::Instant::now();
    let initial = client
        .submit_hosting_proposal(
            is_proposal,
            expected_serial,
            SignedTopologyTx {
                serialized_tx,
                signatures,
            },
        )
        .await;
    match initial {
        Ok(resp) if resp.success && (is_proposal || resp.effective) => Ok(resp),
        Err(ref e) if refused_before_submission(e) => initial,
        other => {
            let reason = match &other {
                Ok(r) => format!("success={}, effective={}, message={}", r.success, r.effective, r.message),
                Err(e) => format!("{e:#}"),
            };
            println!(
                "SubmitHostingProposal did not confirm immediately ({reason}); polling live Canton \
                 blockchain state every {}s (up to {}s)...",
                ROTATION_POLL_INTERVAL.as_secs(),
                ROTATION_TOTAL_WAIT_TIMEOUT.as_secs()
            );
            let mut attempts = 0usize;
            loop {
                if attempts > 0 {
                    let elapsed = submit_started.elapsed();
                    if elapsed >= ROTATION_TOTAL_WAIT_TIMEOUT
                        && attempts >= MIN_ROTATION_REFETCH_ATTEMPTS
                    {
                        break;
                    }
                    let sleep_for = if attempts < MIN_ROTATION_REFETCH_ATTEMPTS {
                        ROTATION_POLL_INTERVAL
                    } else {
                        ROTATION_POLL_INTERVAL
                            .min(ROTATION_TOTAL_WAIT_TIMEOUT.saturating_sub(elapsed))
                    };
                    if !sleep_for.is_zero() {
                        tokio::time::sleep(sleep_for).await;
                    }
                }
                attempts = attempts.saturating_add(1);
                if let Ok(live) =
                    probe_live_topology_state(op_cert_file, vars, signer, None, None).await
                {
                    match classify_hosting_onchain_recovery(
                        &live,
                        is_proposal,
                        expected_serial,
                        tx_hash,
                        expected_effect,
                    ) {
                        HostingRecoveryCheck::ConfirmedActive => {
                            println!(
                                "Confirmed on Canton blockchain: PartyToParticipant serial {expected_serial} \
                                 is active (live ptp_serial={}).",
                                live.ptp_serial
                            );
                            return Ok(SubmitHostingProposalResponse {
                                success: true,
                                effective: true,
                                serial: expected_serial,
                                tx_hash: tx_hash.to_vec(),
                                begin_offset_exclusive: recovered_begin_offset_exclusive(
                                    fallback_begin_offset,
                                    live.ledger_end_offset,
                                ),
                                message: "Recovered from live Canton topology state".to_string(),
                            });
                        }
                        HostingRecoveryCheck::ConfirmedPendingProposal => {
                            println!(
                                "Confirmed on Canton blockchain: PartyToParticipant serial {expected_serial} \
                                 is pending authorization (live ptp_serial={}).",
                                live.ptp_serial
                            );
                            return Ok(SubmitHostingProposalResponse {
                                success: true,
                                effective: false,
                                serial: expected_serial,
                                tx_hash: tx_hash.to_vec(),
                                begin_offset_exclusive: recovered_begin_offset_exclusive(
                                    fallback_begin_offset,
                                    live.ledger_end_offset,
                                ),
                                message: "Recovered from live Canton topology state".to_string(),
                            });
                        }
                        HostingRecoveryCheck::NotYetConfirmed => {}
                    }
                }
                if submit_started.elapsed() >= ROTATION_TOTAL_WAIT_TIMEOUT
                    && attempts >= MIN_ROTATION_REFETCH_ATTEMPTS
                {
                    break;
                }
            }
            match other {
                Ok(resp) => Ok(resp),
                Err(e) => Err(crate::pending(format!(
                    "SubmitHostingProposal failed and Canton did not show serial {expected_serial} \
                     within {}s: {e:#}; check `cloud-agent hosting status`",
                    ROTATION_TOTAL_WAIT_TIMEOUT.as_secs()
                ))),
            }
        }
    }
}

impl RotationKind {
    /// The serial's label, as `cloud-agent key status` prints it before " Serial:".
    fn serial(self) -> &'static str {
        match self {
            Self::Root => "DND",
            Self::Operational => "PTP",
        }
    }

    fn keys(self) -> &'static str {
        match self {
            Self::Root => "root",
            Self::Operational => "operational",
        }
    }

    /// This kind's serial in an ExecuteKeyRotation response.
    fn reported(self, exec: &ExecuteKeyRotationResponse) -> u32 {
        match self {
            Self::Root => exec.active_dnd_serial,
            Self::Operational => exec.active_ptp_serial,
        }
    }
}

/// The end of every rotation error with an unknown outcome.
fn keep_both_keys(kind: RotationKind, staged: &Path) -> String {
    format!(
        "The new {} keys are only in {}: keep that file, and keep the current keys too until you \
         know which keys are live",
        kind.keys(),
        staged.display()
    )
}

/// A status the server gives before it submits anything: a request, key or session it refuses.
pub(crate) fn refused_before_submission(e: &anyhow::Error) -> bool {
    e.downcast_ref::<crate::ledger_client::RpcStatus>().is_some_and(|status| {
        matches!(
            status.code,
            tonic::Code::InvalidArgument
                | tonic::Code::PermissionDenied
                | tonic::Code::Unauthenticated
        )
    })
}

/// ExecuteKeyRotation's result: the response only for a success at serial `next`. A refusal
/// before submission exits 1, any other outcome is unknown (exit 3); errors name the staged keys.
fn execute_outcome(
    result: Result<ExecuteKeyRotationResponse>,
    kind: RotationKind,
    next: u32,
    staged: &Path,
) -> Result<ExecuteKeyRotationResponse> {
    let serial = kind.serial();
    let failed = match result {
        Ok(exec) if exec.success => {
            let reported = kind.reported(&exec);
            if reported == next {
                return Ok(exec);
            }
            return Err(crate::pending(format!(
                "ExecuteKeyRotation reported success at {serial} serial {reported}, not {next}: \
                 another topology change landed after this rotation or in its place, and \
                 `cloud-agent key status` cannot tell which, as it fails with \"bound to a \
                 retired topology serial\" either way. {}",
                keep_both_keys(kind, staged)
            )));
        }
        Ok(exec) => exec.message,
        Err(e) if refused_before_submission(&e) => {
            return Err(anyhow!(
                "ExecuteKeyRotation was refused before anything was submitted: {e:#}. The rotation \
                 to {serial} serial {next} did not happen, so the new {} keys in {} never became \
                 live; delete that file once `cloud-agent key status` shows a {serial} Serial \
                 below {next}",
                kind.keys(),
                staged.display()
            ));
        }
        Err(e) => format!("{e:#}"),
    };
    Err(crate::pending(format!(
        "ExecuteKeyRotation failed: {failed}; the rotation to {serial} serial {next} took effect \
         if `cloud-agent key status` shows {next} as its {serial} Serial or fails with \"bound to \
         a retired topology serial\" (when no other key or hosting command ran for this party \
         since), and it can still take effect later. {}",
        keep_both_keys(kind, staged)
    )))
}

/// Printed before execute: where the new keys wait until the rotation finishes.
fn staged_note(kind: RotationKind, staged: &Path) -> String {
    format!(
        "New {} keys saved to {}. This command deletes that file once the rotation finishes; if \
         it stops before that, keep the file, as it may hold the only copy of the live keys.",
        kind.keys(),
        staged.display()
    )
}

/// The context of an error after the server reported the rotation as committed.
fn committed_context(
    kind: RotationKind,
    next: u32,
    staged: &Path,
    op_cert: Option<&Path>,
    env: Option<&Path>,
) -> String {
    format!(
        "the server reported {keys} key rotation to {} serial {next} as committed; the new {keys} \
         keys are in {}, which may be their only copy: keep it{}{}",
        kind.serial(),
        staged.display(),
        previous_copy("op-cert.json", op_cert),
        previous_copy(".env", env),
        keys = kind.keys(),
    )
}

/// An error after the commit with `context` in front: pending (exit code 3), with one suffix.
fn committed_error(e: anyhow::Error, context: String) -> anyhow::Error {
    if crate::is_pending(&e) {
        e.context(context)
    } else {
        crate::pending(format!("{context}: {e:#}"))
    }
}

/// The context of an error after the rotate_agent_key entry `seq` went into the local control
/// log in `dir`; `definite` is the code of an upload refusal the rpc repeats.
fn local_entry_context(seq: u64, dir: &Path, definite: Option<u16>) -> String {
    let refused = definite.map_or_else(String::new, |code| {
        format!("; the rpc refused this entry (code {code}) and refuses it again")
    });
    format!(
        "the rotate_agent_key control entry (seq {seq}) is in the local control log {}: keep that \
         folder. Re-run `cloud-agent key finish-staged` or `cloud-agent control sync` to upload it \
         to the rpc (the agent will not start if AGENT_CONTROL_HEAD is set before the rpc accepts \
         it){refused}",
        dir.display()
    )
}

/// The lines printed after a finished rotation: the copies kept, and a staged file left behind.
fn rotation_done_notes(
    op_cert: Option<&Path>,
    env: Option<&Path>,
    staged: &Path,
    removed: std::io::Result<()>,
) -> Vec<String> {
    let mut notes = Vec::new();
    if let Some(copy) = op_cert {
        notes.push(format!("The previous op-cert.json is kept in {}.", copy.display()));
    }
    if let Some(copy) = env {
        notes.push(format!("The previous .env is kept in {}.", copy.display()));
    }
    match removed {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => notes.push(format!(
            "Could not delete {}: {e}; the rotation has finished, so delete that file by hand.",
            staged.display()
        )),
        _ => {}
    }
    notes
}

const COMPOSITE_KEY_ENV_VARS: [&str; 6] = [
    "PARTY_AGENT_OP_P384_PRIVATE_KEY",
    "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
    "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
    "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
    "PARTY_AGENT_ROOT_P384_PUBLIC_KEY",
    "PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY",
];

fn ensure_composite_env_lookup(lookup: &dyn Fn(&str) -> Option<String>) -> Result<bool> {
    if let Some(raw) = lookup("PARTY_AGENT_KEY_SPEC").filter(|s| !s.trim().is_empty()) {
        let mode = message_signing::AgentKeyMode::parse(raw.trim())
            .with_context(|| format!("invalid PARTY_AGENT_KEY_SPEC={raw:?}"))?;
        return Ok(matches!(
            mode,
            message_signing::AgentKeyMode::CompositeP384MlDsa65
        ));
    }
    Ok(COMPOSITE_KEY_ENV_VARS
        .iter()
        .any(|var| lookup(var).is_some_and(|v| !v.trim().is_empty())))
}

/// Returns `Ok(true)` when `vars` configures a composite 2-of-2 agent — either via any
/// [`message_signing::AgentKeyMode::parse`] composite alias in `PARTY_AGENT_KEY_SPEC`, or with
/// `PARTY_AGENT_KEY_SPEC` omitted when composite key variables are present.
fn ensure_composite_env(vars: &crate::env::FileVars) -> Result<bool> {
    ensure_composite_env_lookup(&|name| vars.get(name).map(str::to_string))
}

fn lookup_from_file_vars(vars: &crate::env::FileVars, name: &str) -> Option<String> {
    vars.get(name)
        .map(str::to_string)
        .or_else(|| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
}

fn load_composite_sealed_from_lookup(
    lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<Option<SealedPartyKey>> {
    if !ensure_composite_env_lookup(lookup)? {
        return Ok(None);
    }
    load_composite_party_key_from_lookup(&|name| {
        if name == "PARTY_AGENT_KEY_SPEC" {
            Some("composite".to_string())
        } else {
            lookup(name)
        }
    })
}

fn composite_needs_root_private_keys(sealed: &SealedPartyKey) -> bool {
    matches!(
        sealed,
        SealedPartyKey::CompositeP384MlDsa65(comp)
            if comp.root_p384.is_none() || comp.root_mldsa65.is_none()
    )
}

fn merge_root_keys_into_sealed(
    sealed: &mut SealedPartyKey,
    r_p384_raw: &str,
    r_mldsa_raw: &str,
    source_label: &str,
) -> Result<()> {
    let r_p384 = match decode_party_private_key(r_p384_raw)? {
        SealedPartyKey::EcP384(s) => s,
        _ => bail!("PARTY_AGENT_ROOT_P384_PRIVATE_KEY in {source_label} is not P-384"),
    };
    let r_mldsa = match decode_party_private_key(r_mldsa_raw)? {
        k @ (SealedPartyKey::MlDsa65Seed(_) | SealedPartyKey::MlDsa65Expanded(_)) => k,
        _ => bail!("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY in {source_label} is not ML-DSA-65"),
    };
    if let SealedPartyKey::CompositeP384MlDsa65(comp) = sealed {
        let derived_p384 = derive_party_public_key(&SealedPartyKey::EcP384(r_p384.clone()))?;
        let derived_mldsa = derive_party_public_key(&r_mldsa)?;
        ensure!(
            derived_p384 == PartyPublicKey::EcP384(comp.root_p384_spki)
                && derived_mldsa == PartyPublicKey::MlDsa65(comp.root_mldsa65_spki),
            "root private keys in {source_label} do not match pinned root public keys in .env"
        );
        comp.root_p384 = Some(r_p384);
        comp.root_mldsa65 = Some(Box::new(r_mldsa));
    }
    Ok(())
}

fn merge_root_keys_file_into_sealed(sealed: &mut SealedPartyKey, path: &Path) -> Result<()> {
    let root_vars = crate::env::FileVars::load_if_exists(path)?;
    let r_p384_raw = root_vars
        .get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY")
        .ok_or_else(|| anyhow!("{} missing PARTY_AGENT_ROOT_P384_PRIVATE_KEY", path.display()))?;
    let r_mldsa_raw = root_vars
        .get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY")
        .ok_or_else(|| {
            anyhow!(
                "{} missing PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
                path.display()
            )
        })?;
    merge_root_keys_into_sealed(sealed, r_p384_raw, r_mldsa_raw, &path.display().to_string())
}

fn load_composite_sealed_from_env_file(
    env_file: &Path,
    root_keys_file: Option<&Path>,
) -> Result<(SealedPartyKey, crate::env::FileVars)> {
    let vars = crate::env::FileVars::load_if_exists(env_file)?;
    let mut sealed = load_composite_sealed_from_lookup(&|name| lookup_from_file_vars(&vars, name))?
        .ok_or_else(|| {
            anyhow!("current agent is not configured with composite keys (PARTY_AGENT_KEY_SPEC=composite)")
        })?;
    if let Some(path) = root_keys_file {
        merge_root_keys_file_into_sealed(&mut sealed, path)?;
    }
    Ok((sealed, vars))
}

fn load_composite_signer_from_env_file(
    env_file: &Path,
    root_keys_file: Option<&Path>,
) -> Result<(AgentSigner, crate::env::FileVars)> {
    let (sealed, vars) = load_composite_sealed_from_env_file(env_file, root_keys_file)?;
    let signer = agent_logic::signer::resolve(&sealed)?;
    Ok((signer, vars))
}

/// Unguarded composite signer loader (`ControlEnv::default()`) for key rotation & crash-recovery
/// flows so a pre-rotation `control/log.json` never blocks loading signers.
fn load_composite_signer_unguarded(
    env_file: &Path,
    root_keys_file: Option<&Path>,
) -> Result<(AgentSigner, crate::env::FileVars)> {
    let (sealed, vars) = load_composite_sealed_from_env_file(env_file, root_keys_file)?;
    let signer = agent_logic::signer::resolve_with(
        &sealed,
        &agent_logic::control_store::ControlEnv::default(),
    )?;
    Ok((signer, vars))
}

/// Reconstruct the pre-rotation composite `AgentSigner` from `<env_file>.bak.<stage_ts>` (or the
/// newest sibling `<env_name>.bak.*` backup), optionally merging `root_keys_file` when root
/// private keys were detached. Uses pure `FileVars` without `std::env` fallback so process env
/// never leaks into backup loading.
fn reconstruct_old_signer_from_backups(
    env_file: &Path,
    stage_ts: u64,
    root_keys_file: Option<&Path>,
    expected_agent_key: Option<&agent_control::AgentKey>,
    exclude_agent_key: Option<&agent_control::AgentKey>,
    require_root_priv: bool,
) -> Result<AgentSigner> {
    let backups = discover_backup_paths(env_file, stage_ts);
    let mut saw_matching_detached = false;
    let mut last_err: Option<anyhow::Error> = None;

    for backup in &backups {
        let backup_vars = match crate::env::FileVars::load_if_exists(backup) {
            Ok(v) => v,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        let sealed_opt =
            match load_composite_sealed_from_lookup(&|name| backup_vars.get(name).map(str::to_string)) {
                Ok(s) => s,
                Err(e) => {
                    last_err = Some(e);
                    continue;
                }
            };
        let Some(mut sealed) = sealed_opt else {
            continue;
        };
        let signer = match agent_logic::signer::resolve_with(
            &sealed,
            &agent_logic::control_store::ControlEnv::default(),
        ) {
            Ok(s) => s,
            Err(e) => {
                last_err = Some(e);
                continue;
            }
        };
        if let Some(excluded) = exclude_agent_key
            && signer.public_key() == *excluded
        {
            continue;
        }
        if let Some(expected) = expected_agent_key
            && signer.public_key() != *expected
        {
            continue;
        }
        if require_root_priv && !signer.has_root_private_keys() {
            if let Some(rkf) = root_keys_file {
                if let Err(e) = merge_root_keys_file_into_sealed(&mut sealed, rkf) {
                    last_err = Some(e);
                    break;
                }
                match agent_logic::signer::resolve_with(
                    &sealed,
                    &agent_logic::control_store::ControlEnv::default(),
                ) {
                    Ok(merged) => return Ok(merged),
                    Err(e) => {
                        last_err = Some(e);
                        break;
                    }
                }
            }
            saw_matching_detached = true;
            break;
        }
        return Ok(signer);
    }

    if saw_matching_detached {
        bail!(
            "found a pre-rotation .env backup matching the previous key, but its root private \
             keys were detached; pass --root-keys-file <OLD_ROOT_KEYS_FILE> to complete recovery"
        );
    }
    let detail = last_err
        .map(|e| format!(" (last error: {e:#})"))
        .unwrap_or_default();
    bail!(
        "could not reconstruct the pre-rotation composite signer from {}.bak.* backups{detail}; \
         restore the previous .env backup or pass --root-keys-file <OLD_ROOT_KEYS_FILE>",
        env_file.display()
    )
}

/// The party, gRPC URL and network that `vars` name, as the topology client uses them.
fn topology_target(vars: &crate::env::FileVars) -> Result<(String, String, String)> {
    let party_id = lookup_from_file_vars(vars, "PARTY_AGENT")
        .ok_or_else(|| anyhow!("PARTY_AGENT is required in .env"))?;
    let grpc_url = lookup_from_file_vars(vars, "ORDERBOOK_GRPC_URL")
        .ok_or_else(|| anyhow!("ORDERBOOK_GRPC_URL is required in .env"))?;
    let sync_id = lookup_from_file_vars(vars, "SYNCHRONIZER_ID").unwrap_or_default();
    let network = lookup_from_file_vars(vars, "CANTON_CHAIN")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            agent_logic::config::infer_session_network(None, &sync_id, &grpc_url).to_string()
        });
    Ok((party_id, grpc_url, network))
}

/// Opens the topology client of the party in `vars` with an explicit gRPC request timeout;
/// `op_cert` is loaded into `SessionManager` when provided.
async fn connect_topology_client_with_timeout(
    op_cert: Option<&Path>,
    vars: &crate::env::FileVars,
    signer: &AgentSigner,
    request_timeout_secs: u64,
) -> Result<(String, String, String, DAppProviderClient)> {
    let (party_id, grpc_url, network) = topology_target(vars)?;
    let node_name = lookup_from_file_vars(vars, "NODE_NAME").filter(|s| !s.trim().is_empty());
    if let Some(op_cert_path) = op_cert {
        try_load_op_cert_into_session_manager(op_cert_path, signer)?;
    }
    let ledger_pk_raw = lookup_from_file_vars(vars, "LEDGER_SERVICE_PUBLIC_KEY").unwrap_or_default();
    let ledger_pk = if ledger_pk_raw.trim().is_empty() {
        [0u8; 32]
    } else {
        decode_public_key(ledger_pk_raw.trim()).context("invalid LEDGER_SERVICE_PUBLIC_KEY in .env")?
    };
    SessionManager::ensure_for_signer(signer, &grpc_url, &network, &party_id, None, None).await?;
    let client = DAppProviderClient::with_signer(
        &grpc_url,
        &party_id,
        "agent",
        signer.clone(),
        3600,
        node_name.as_deref(),
        &ledger_pk,
        None,
        Some(request_timeout_secs),
    )
    .await?;
    Ok((party_id, network, grpc_url, client))
}

/// Opens the topology client of the party in `vars` with the 120s topology/onboarding timeout;
/// `op_cert` is the op-cert.json to load.
async fn connect_topology_client(
    op_cert: &Path,
    vars: &crate::env::FileVars,
    signer: &AgentSigner,
) -> Result<(String, String, String, DAppProviderClient)> {
    connect_topology_client_with_timeout(
        Some(op_cert),
        vars,
        signer,
        crate::ONBOARDING_RPC_TIMEOUT.as_secs(),
    )
    .await
}

enum ControlRotationPlan {
    Unlinked,
    AlreadyAppendedLocally {
        store: agent_logic::control_store::ControlStore,
        ctrl_net: agent_control::Network,
        signed_entry: Box<agent_control::SignedEntry>,
    },
    NeedsAppend {
        store: agent_logic::control_store::ControlStore,
        ctrl_net: agent_control::Network,
        pending: Box<agent_control::PendingEntry>,
        expected_old_agent_key: Box<agent_control::AgentKey>,
    },
}

struct LinkedControlState {
    store: agent_logic::control_store::ControlStore,
    ctrl_net: agent_control::Network,
    snapshot: agent_logic::control_store::StoredLog,
    state: agent_control::ControlState,
}

/// Load the local linked `agent-control` store, network, snapshot, and replayed state if linked.
fn load_linked_control_state(
    base_dir: &Path,
    vars: &crate::env::FileVars,
    party_id_str: &str,
    network_str: &str,
) -> Result<Option<LinkedControlState>> {
    use agent_logic::control_store::{ChainNetwork, ControlEnv, ControlStore};

    let cenv = ControlEnv {
        chain: Some(network_str.to_string()),
        marker: lookup_from_file_vars(vars, agent_logic::control_store::MARKER_ENV),
        party: Some(party_id_str.to_string()),
        agent_dir: Some(base_dir.to_path_buf()),
        ..ControlEnv::from_process()
    };
    let ChainNetwork::Mapped(ctrl_net) = cenv.network() else {
        return Ok(None);
    };
    let Ok(party_id) = agent_control::PartyId::parse(party_id_str) else {
        return Ok(None);
    };
    let store = ControlStore::locate(&cenv, ctrl_net, &party_id)?;
    let has_marker = cenv.marker()?.is_some();
    if !store.exists()? && !has_marker {
        return Ok(None);
    }
    let Some(snapshot) = store.snapshot()? else {
        ensure!(
            !has_marker,
            "AGENT_CONTROL_HEAD is set but local control store {} is empty; restore control log before rotating keys",
            store.dir().display()
        );
        return Ok(None);
    };
    let state = agent_control::replay(&snapshot.log, &snapshot.documents)
        .map_err(|e| anyhow!("local control log replay failed: {}", e.code_name()))?;
    Ok(Some(LinkedControlState {
        store,
        ctrl_net,
        snapshot,
        state,
    }))
}

/// Inspect local `agent-control` state for rotating to `new_key` at `serial`:
/// returns `Unlinked` if not linked, `AlreadyAppendedLocally` if the local control log tip
/// already rotated to `new_key` (idempotent upload resume), or `NeedsAppend` otherwise.
fn control_rotation_plan(
    base_dir: &Path,
    vars: &crate::env::FileVars,
    party_id_str: &str,
    network_str: &str,
    new_key: agent_control::AgentKey,
    serial: u32,
) -> Result<ControlRotationPlan> {
    let Some(LinkedControlState {
        store,
        ctrl_net,
        snapshot,
        state,
    }) = load_linked_control_state(base_dir, vars, party_id_str, network_str)?
    else {
        return Ok(ControlRotationPlan::Unlinked);
    };
    if state.agent_key() == &new_key {
        let signed_entry = snapshot
            .log
            .entries()
            .last()
            .cloned()
            .ok_or_else(|| anyhow!("local control log is unexpectedly empty"))?;
        return Ok(ControlRotationPlan::AlreadyAppendedLocally {
            store,
            ctrl_net,
            signed_entry: Box::new(signed_entry),
        });
    }
    let now_secs = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    )
    .unwrap_or(0);
    let now = agent_control::UtcTime::from_unix_secs(now_secs)
        .ok_or_else(|| anyhow!("invalid system clock for control rotation entry"))?;
    let expected_old_agent_key = state.agent_key().clone();
    let pending = agent_control::EntryBuilder::new(&state)
        .rotate_agent_key(new_key, u64::from(serial), now)
        .map_err(|e| anyhow!("failed building rotate_agent_key control entry: {}", e.code_name()))?;
    Ok(ControlRotationPlan::NeedsAppend {
        store,
        ctrl_net,
        pending: Box::new(pending),
        expected_old_agent_key: Box::new(expected_old_agent_key),
    })
}

/// Guard against rotating root keys before `agent-control` `seq = 1` is linked on a control
/// network (`devnet`/`mainnet`). Once root keys rotate away from the genesis namespace,
/// `seq = 1` can no longer be anchored to the genesis root keys.
fn ensure_linked_or_allowed_for_root_rotation(
    base_dir: &Path,
    vars: &crate::env::FileVars,
    party_id_str: &str,
    network_str: &str,
    allow_unlinked_root_rotation: bool,
) -> Result<()> {
    if allow_unlinked_root_rotation {
        return Ok(());
    }
    if !matches!(
        agent_logic::control_store::chain_network(Some(network_str)),
        agent_logic::control_store::ChainNetwork::Mapped(_)
    ) {
        return Ok(());
    }
    if load_linked_control_state(base_dir, vars, party_id_str, network_str)?.is_some() {
        return Ok(());
    }
    bail!(
        "refusing to rotate root keys while this agent is unlinked in agent-control on {network_str}: \
         agent-control seq 1 must be anchored to the genesis root keys before the first root rotation. \
         Link this agent first with `cloud-agent control link --code LNK-<code>` (pass \
         `--root-keys-file <PATH>` if root keys are detached), or pass \
         `--allow-unlinked-root-rotation` if you will never use agent-control for this party"
    );
}

/// Before any signature: the control checks of the rotation to `serial`, so that a control state
/// that refuses the entry fails before the rotation, not after it.
fn control_rotation_preflight(
    base_dir: &Path,
    vars: &crate::env::FileVars,
    party_id: &str,
    network: &str,
    new_signer: &AgentSigner,
    serial: u32,
) -> Result<()> {
    control_rotation_plan(base_dir, vars, party_id, network, new_signer.public_key(), serial)
        .map(|_| ())
        .map_err(|e| anyhow!("{e:#}; nothing was signed"))
}

/// Who signs a `RotateAgentKey` entry beside the new key.
#[derive(Clone, Copy)]
enum EntryCosigner<'a> {
    /// The previous composite keys, if at hand.
    Old(Option<&'a AgentSigner>),
    /// The roots alone, which the new signer holds: a recovery of lost operational keys.
    Roots,
}

/// If this composite agent is linked in `agent-control`, append (idempotently) and upload a
/// `RotateAgentKey` entry signed by `cosigner` + `new_signer`, and advance `AGENT_CONTROL_HEAD`.
#[allow(clippy::too_many_arguments)]
async fn maybe_append_control_rotation(
    base_dir: &Path,
    env_file: &Path,
    vars: &crate::env::FileVars,
    party_id_str: &str,
    network_str: &str,
    grpc_url: &str,
    cosigner: EntryCosigner<'_>,
    new_signer: &AgentSigner,
    new_sealed_key: SealedPartyKey,
    new_bundle: OpCertBundle,
    active_serial: u32,
) -> Result<()> {
    let (store, ctrl_net, signed_entry, already_appended) = match control_rotation_plan(
        base_dir,
        vars,
        party_id_str,
        network_str,
        new_signer.public_key(),
        active_serial,
    )? {
        ControlRotationPlan::Unlinked => return Ok(()),
        ControlRotationPlan::AlreadyAppendedLocally {
            store,
            ctrl_net,
            signed_entry,
        } => (store, ctrl_net, *signed_entry, true),
        ControlRotationPlan::NeedsAppend {
            store,
            ctrl_net,
            pending,
            expected_old_agent_key: _,
        } => {
            let signed_entry = match cosigner {
                EntryCosigner::Old(old) => old
                    .ok_or_else(|| {
                        anyhow!(
                            "previous composite keys are required to sign rotate_agent_key for agent-control; \
                             pass --root-keys-file or keep the previous .env backup"
                        )
                    })?
                    .sign_control_rotation_entry(&pending, new_signer)?,
                EntryCosigner::Roots => new_signer.sign_control_recovery_entry(&pending)?,
            };
            (store, ctrl_net, signed_entry, false)
        }
    };
    let new_head = agent_control::HeadRef {
        seq: signed_entry.entry().seq(),
        hash: *signed_entry.hash(),
    };

    if !already_appended {
        let lock = store.lock().await?;
        store.append(&lock, std::slice::from_ref(&signed_entry), &[])?;
    }
    let mut definite = None;
    let upload = async {
        // Upgrade new_signer's installed ControlGuard from Unlinked -> Linked at new_head
        // now that the on-disk control log tip matches new_signer.public_key().
        new_signer
            .guard()
            .reload_from(&store, None)
            .await
            .context("failed advancing local ControlGuard to rotated composite key")?;

        // Register the new operational cert and open a fresh v2 session under the rotated key so
        // AppendControlEntries authenticates with the newly active key.
        SessionManager::set_composite_op_cert(&new_signer.public_key(), new_bundle);
        SessionManager::open_and_activate(
            new_signer,
            grpc_url,
            network_str,
            party_id_str,
            None,
            agent_logic::signer::AuthMode::from_env(),
        )
        .await
        .context("failed opening v2 session with rotated composite key for control log upload")?;

        let node_name = lookup_from_file_vars(vars, "NODE_NAME").unwrap_or_default();
        let ledger_pk =
            lookup_from_file_vars(vars, "LEDGER_SERVICE_PUBLIC_KEY").unwrap_or_default();
        let ledger_pk_arg = normalize_ledger_service_pk_arg(&ledger_pk);
        let mut ctrl_cfg = BaseConfig::for_sealed_party(
            party_id_str,
            new_sealed_key,
            grpc_url,
            &lookup_from_file_vars(vars, "SYNCHRONIZER_ID").unwrap_or_default(),
            "",
            "",
            &node_name,
            ledger_pk_arg,
        )?;
        ctrl_cfg.canton_chain = Some(network_str.to_string());
        let ctrl_rpc = crate::control::ControlRpc::connect(&ctrl_cfg)
            .await
            .map_err(|e| anyhow!("failed connecting ControlRpc after key rotation: {e}"))?;
        let lock = store.lock().await?;
        ctrl_rpc
            .append_retrying(&store, &lock, std::slice::from_ref(&signed_entry), &[])
            .await
            .map_err(|e| {
                definite = e.definite_code();
                anyhow!("failed uploading rotate_agent_key entry to orderbook-rpc: {e}")
            })?;
        Ok::<_, anyhow::Error>(lock)
    };
    let uploaded = upload.await;
    let lock = uploaded
        .map_err(|e| e.context(local_entry_context(new_head.seq, store.dir(), definite)))?;
    crate::control::record_marker(env_file, ctrl_net, new_head)?;
    drop(lock);
    println!(
        "Control log updated with rotate_agent_key (seq={}, head={}).",
        new_head.seq, new_head.hash
    );
    Ok(())
}

/// Normalize an optional/blank `LEDGER_SERVICE_PUBLIC_KEY` string for `BaseConfig::for_sealed_party`
/// (32 `'1'`s in Base58 decodes to `[0u8; 32]`, matching `connect_topology_client_with_timeout`).
fn normalize_ledger_service_pk_arg(raw: &str) -> &str {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        "11111111111111111111111111111111"
    } else {
        trimmed
    }
}

/// Onboard a new composite 2-of-2 (`ECDSA P-384 + FIPS 204 ML-DSA-65`) agent party, optionally
/// with multi-node confirming/observing hosts (`serial = 1` zero-disconnect multi-hosting).
#[allow(clippy::too_many_arguments)]
pub async fn run_onboard_composite(
    base_dir: &Path,
    env_file: &Path,
    agent_toml: &Path,
    target: &OnboardTarget,
    party_override: Option<&str>,
    agent_name: &str,
    email: Option<&str>,
    invite_code: &str,
    polling: OnboardPolling,
    usdcx: UsdcxOnboarding,
    opts: &CompositeOnboardOptions,
) -> Result<String> {
    println!("=== Cloud Agent Composite (2-of-2 P-384 + ML-DSA-65) Onboarding ===");

    // 0. Check existing .env for CANTON_CHAIN mismatch or safe resume of already-allocated composite party
    let existing_vars = crate::env::FileVars::load_if_exists(env_file)?;
    if let (Some(target_net), Some(existing_chain)) = (
        target.network.as_deref(),
        existing_vars
            .get(agent_logic::control_store::CHAIN_ENV)
            .filter(|s| !s.trim().is_empty()),
    ) {
        ensure!(
            existing_chain.eq_ignore_ascii_case(target_net),
            "CANTON_CHAIN={existing_chain} in {} conflicts with --network {target_net}",
            env_file.display()
        );
    }
    let existing_party = party_override
        .map(str::to_string)
        .or_else(|| existing_vars.get("PARTY_AGENT").map(str::to_string))
        .filter(|s| !s.trim().is_empty());
    let has_existing_composite = ensure_composite_env(&existing_vars)?;
    let (register_code, link_commitment) = split_onboarding_invite(invite_code)?;

    if has_existing_composite && let Some(party_id) = existing_party {
        println!(
            "Found existing composite party {party_id} in {} — resuming onboarding without overwriting keys...",
            env_file.display()
        );
        if lookup_from_file_vars(&existing_vars, "SYNCHRONIZER_ID").is_none()
            || lookup_from_file_vars(&existing_vars, "ORDERBOOK_GRPC_URL").is_none()
        {
            println!("Server config incomplete in {} — fetching from {}...", env_file.display(), target.rpc);
            let channel = create_onboarding_channel(&target.rpc).await?;
            let mut cfg_client = DAppProviderServiceClient::new(channel);
            let cfg = fetch_agent_config(&mut cfg_client, target).await?;
            let pins = write_server_config_to_env(env_file, &target.rpc, &cfg)?;
            println!("Server config written to {}", env_file.display());
            print_pins(&pins);
            maybe_write_agent_toml(agent_toml, &cfg, Some(agent_name));
        }
        let (signer, vars) = load_composite_signer_from_env_file(env_file, None)?;
        let op_cert_file =
            process_op_cert_path(&agent_logic::agent_dir::of_env_file(Some(env_file))?)?;
        let network_str = target
            .network
            .clone()
            .or_else(|| lookup_from_file_vars(&vars, agent_logic::control_store::CHAIN_ENV))
            .unwrap_or_else(|| "devnet".to_string());
        ensure_initial_op_cert_bundle(&op_cert_file, &network_str, &party_id, &signer)?;
        wait_for_composite_topology_active(&op_cert_file, &vars, &signer, &party_id, polling, true)
            .await?;
        complete_ledger_onboarding(env_file, &target.rpc, Some(&party_id), None).await?;
        let pending_usdcx =
            start_usdcx_onboarding(env_file, &target.rpc, Some(&party_id), None, usdcx).await;
        if opts.no_link {
            skip_onboarding_invite_link(env_file, &target.rpc, None, link_commitment.is_some());
        } else {
            match complete_pending_after_registration(env_file, &target.rpc, None, true).await {
                Ok(resumed_link) => {
                    if !resumed_link && link_commitment.is_some() {
                        println!(
                            "The invite's link part applies only when this run registers the agent; to link, ask \
                             the owner for a link code and run `cloud-agent control link --code LNK-<code>`."
                        );
                    }
                }
                Err(e) => {
                    println!(
                        "\nWarning: {e:#}\nTo link this agent later, ask the owner for a link code \
                         and run `cloud-agent control link --code LNK-<code>`."
                    );
                }
            }
        }
        print_onboarding_complete();
        wait_usdcx_onboarding_confirmation(
            env_file,
            &target.rpc,
            Some(&party_id),
            None,
            pending_usdcx,
        )
        .await;
        return Ok(party_id);
    }

    ensure!(
        existing_vars.get("PARTY_AGENT_PRIVATE_KEY").is_none()
            && existing_vars.get("PARTY_AGENT").is_none(),
        "{} already contains single-key PARTY_AGENT_PRIVATE_KEY or PARTY_AGENT without a resumable composite PARTY_AGENT; \
         move or back up {} before onboarding a new composite agent",
        env_file.display(),
        env_file.display()
    );
    let op_cert_file = onboarding_op_cert_path(env_file)?;

    // 1. Reuse existing unallocated composite keys in .env (for crash-resumable retry after
    //    RegisterCompositeAgent or transient network failure), or generate 2 root + 2 operational keys.
    let (signer, root_p384_pk, root_mldsa_pk, op_p384_pk, op_mldsa_pk) = if has_existing_composite {
        println!(
            "Resuming unfinished composite onboarding using existing composite keys in {}...",
            env_file.display()
        );
        ensure!(
            lookup_from_file_vars(&existing_vars, "PARTY_AGENT_ROOT_P384_PRIVATE_KEY").is_some()
                && lookup_from_file_vars(&existing_vars, "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY")
                    .is_some(),
            "{} has composite keys without root private keys; restore root keys or back up {} to start fresh",
            env_file.display(),
            env_file.display()
        );
        let composite_key =
            load_composite_sealed_from_lookup(&|k| lookup_from_file_vars(&existing_vars, k))?
                .ok_or_else(|| {
                    anyhow!(
                        "failed loading existing composite keys from {}",
                        env_file.display()
                    )
                })?;
        let signer = agent_logic::signer::resolve_with(
            &composite_key,
            &agent_logic::control_store::ControlEnv::default(),
        )?;
        let (r_p384_pk, r_mldsa_pk) = signer
            .root_public_keys()
            .ok_or_else(|| anyhow!("existing composite keys missing root public keys"))?;
        let (o_p384_pk, o_mldsa_pk) = signer
            .operational_public_keys()
            .ok_or_else(|| anyhow!("existing composite keys missing operational public keys"))?;
        (signer, r_p384_pk, r_mldsa_pk, o_p384_pk, o_mldsa_pk)
    } else {
        ensure_no_op_cert(&op_cert_file)?;
        let (root_p384_priv, root_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384)?;
        let (root_mldsa_priv, root_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65)?;
        let (op_p384_priv, op_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384)?;
        let (op_mldsa_priv, op_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65)?;

        let root_p384_sealed = match decode_party_private_key(root_p384_priv.as_str())? {
            SealedPartyKey::EcP384(s) => s,
            _ => bail!("generated root P-384 key failed decode"),
        };
        let root_mldsa_sealed = decode_party_private_key(root_mldsa_priv.as_str())?;
        let op_p384_sealed = match decode_party_private_key(op_p384_priv.as_str())? {
            SealedPartyKey::EcP384(s) => s,
            _ => bail!("generated operational P-384 key failed decode"),
        };
        let op_mldsa_sealed = decode_party_private_key(op_mldsa_priv.as_str())?;

        let PartyPublicKey::EcP384(root_p384_spki) =
            derive_party_public_key(&SealedPartyKey::EcP384(root_p384_sealed.clone()))?
        else {
            bail!("failed deriving root P-384 SPKI");
        };
        let PartyPublicKey::MlDsa65(root_mldsa_spki) = derive_party_public_key(&root_mldsa_sealed)?
        else {
            bail!("failed deriving root ML-DSA-65 SPKI");
        };
        let op_p384_pk = derive_party_public_key(&SealedPartyKey::EcP384(op_p384_sealed.clone()))?;
        let op_mldsa_pk = derive_party_public_key(&op_mldsa_sealed)?;
        let root_p384_pk = PartyPublicKey::EcP384(root_p384_spki);
        let root_mldsa_pk = PartyPublicKey::MlDsa65(root_mldsa_spki);

        // Persist keys to .env atomically (mode 0600)
        let init_pairs = [
            ("PARTY_AGENT_KEY_SPEC", "composite"),
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", root_p384_priv.as_str()),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", root_p384_pub.as_str()),
            (
                "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
                root_mldsa_priv.as_str(),
            ),
            (
                "PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY",
                root_mldsa_pub.as_str(),
            ),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", op_p384_priv.as_str()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", op_p384_pub.as_str()),
            (
                "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
                op_mldsa_priv.as_str(),
            ),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", op_mldsa_pub.as_str()),
        ];
        atomic_update_env_file(env_file, &init_pairs, None)?;

        let composite_key = SealedPartyKey::from_composite(CompositeSealedKey {
            op_p384: op_p384_sealed,
            op_mldsa65: Box::new(op_mldsa_sealed),
            root_p384_spki,
            root_mldsa65_spki: root_mldsa_spki,
            root_p384: Some(root_p384_sealed),
            root_mldsa65: Some(Box::new(root_mldsa_sealed)),
        });
        let signer = agent_logic::signer::resolve_with(
            &composite_key,
            &agent_logic::control_store::ControlEnv::default(),
        )?;
        (signer, root_p384_pk, root_mldsa_pk, op_p384_pk, op_mldsa_pk)
    };

    // Build extra_hosts list
    let mut extra_hosts = Vec::new();
    for uid in &opts.confirming_hosts {
        extra_hosts.push(HostingTarget {
            participant_uid: normalize_participant_uid_arg(uid),
            permission: HostingPermission::Confirmation as i32,
            state: HostingParticipantState::Active as i32,
        });
    }
    for uid in &opts.observing_hosts {
        extra_hosts.push(HostingTarget {
            participant_uid: normalize_participant_uid_arg(uid),
            permission: HostingPermission::Observation as i32,
            state: HostingParticipantState::Active as i32,
        });
    }
    let total_confirmers =
        1u32.saturating_add(u32::try_from(opts.confirming_hosts.len()).unwrap_or(0));
    let confirmation_threshold = opts.confirmation_threshold.unwrap_or(1);
    ensure!(
        confirmation_threshold >= 1 && confirmation_threshold <= total_confirmers,
        "confirmation_threshold ({confirmation_threshold}) must be in 1..={total_confirmers}"
    );

    let root_descs = vec![descriptor_for(&root_p384_pk), descriptor_for(&root_mldsa_pk)];
    let op_descs = vec![descriptor_for(&op_p384_pk), descriptor_for(&op_mldsa_pk)];
    let party_hint = agent_name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(32)
        .collect::<String>();
    let party_hint = if party_hint.is_empty() {
        "agent".to_string()
    } else {
        party_hint
    };

    let root_fps: Vec<String> = root_descs.iter().map(|k| k.fingerprint.clone()).collect();
    let op_fps: Vec<String> = op_descs.iter().map(|k| k.fingerprint.clone()).collect();
    let extra_pairs: Vec<(String, String)> = extra_hosts
        .iter()
        .map(|h| {
            let perm = if h.permission == HostingPermission::Confirmation as i32 {
                "confirmation".to_string()
            } else {
                "observation".to_string()
            };
            (h.participant_uid.clone(), perm)
        })
        .collect();
    let reg_canonical = message_signing::canonical_register_composite_agent(
        &party_hint,
        Some(&register_code),
        email,
        Some(agent_name),
        &root_fps,
        2,
        &op_fps,
        2,
        &extra_pairs,
        confirmation_threshold,
    );
    let reg_sigs: Vec<MessageSignature> = signer
        .sign_operational_message_signatures(&reg_canonical)?
        .into_iter()
        .map(|d| MessageSignature {
            signature: d.signature_b64,
            public_key: d.public_key_b64url,
            signing_scheme: d.signing_scheme,
        })
        .collect();
    let evidence_sig = reg_sigs
        .first()
        .map(|s| s.signature.clone())
        .unwrap_or_default();
    let evidence = agent_logic::control_store::RegisterEvidence {
        public_key_hex: signer.public_key().to_hex(),
        invite_code: register_code.clone(),
        canonical_b64: STANDARD.encode(&reg_canonical),
        signature_b64: evidence_sig,
        recorded_at: agent_logic::clock::now_secs_i64(),
    };

    let channel = create_onboarding_channel(&target.rpc).await?;
    let mut client = DAppProviderServiceClient::new(channel);

    // Fetch and persist server config (.env + agent.toml) without swallowing errors
    let cfg = fetch_agent_config(&mut client, target).await?;
    let pins = write_server_config_to_env(env_file, &target.rpc, &cfg)?;
    println!("Server config written to {}", env_file.display());
    print_pins(&pins);
    maybe_write_agent_toml(agent_toml, &cfg, Some(agent_name));

    let reg_rpc = client
        .register_composite_agent(RegisterCompositeAgentRequest {
            invite_code: Some(register_code),
            email: email.map(str::to_string),
            agent_name: Some(agent_name.to_string()),
            party_hint: party_hint.clone(),
            root_keys: root_descs.clone(),
            root_threshold: 2,
            operational_keys: op_descs.clone(),
            operational_threshold: 2,
            extra_hosts: extra_hosts.clone(),
            confirmation_threshold,
            registration_signatures: reg_sigs,
        })
        .await;

    enum AllocationResult {
        Recovered {
            party_id: String,
        },
        Submitted {
            party_id: String,
            awaiting_external_hosts: bool,
            ptp_proposal_tx_hash: Option<Vec<u8>>,
            synchronizer_id: String,
            silvana_participant_uid: String,
        },
    }

    let allocation = match classify_register_composite_outcome(reg_rpc.map(tonic::Response::into_inner))? {
        RegisterCompositeOutcome::AlreadyAllocated(recovered_party_id) => {
            println!(
                "Composite party {recovered_party_id} is already allocated on the server — recovering local onboarding state..."
            );
            AllocationResult::Recovered {
                party_id: recovered_party_id,
            }
        }
        RegisterCompositeOutcome::NeedsSignatures(reg_resp) => {
            let reg_resp = *reg_resp;
            let silvana_participant_uid =
                normalize_participant_uid_arg(&reg_resp.silvana_participant_uid);
                // Locally verify ALL 4 Canton topology transactions before signing a single byte!
                let mut expected_hosts = vec![ExpectedHost {
                    participant_uid: silvana_participant_uid.clone(),
                    permission: 2,
                    onboarding: false,
                }];
                for h in &extra_hosts {
                    expected_hosts.push(ExpectedHost {
                        participant_uid: h.participant_uid.clone(),
                        permission: canton_perm_i32(h.permission),
                        onboarding: false,
                    });
                }
                let tx_pairs: Vec<(Vec<u8>, Vec<u8>)> = reg_resp
                    .topology_transactions
                    .iter()
                    .map(|t| (t.serialized_tx.clone(), t.tx_hash.clone()))
                    .collect();
                let local_multi_hash = verify_composite_onboarding_txs(
                    &tx_pairs,
                    reg_resp.multi_hash.as_deref(),
                    &reg_resp.party_id,
                    &[root_p384_pk.clone(), root_mldsa_pk.clone()],
                    &[op_p384_pk.clone(), op_mldsa_pk.clone()],
                    &expected_hosts,
                    confirmation_threshold,
                )
                .context("local Canton topology verification refused server transactions")?;

                // Sign each topology tx strictly with its required signer keys (Canton isRootCertificate
                // requires each NamespaceDelegation to carry ONLY its own root key's signature).
                let mut signed_txs = Vec::with_capacity(reg_resp.topology_transactions.len());
                for tx in &reg_resp.topology_transactions {
                    let with_op = tx.tx_kind == "party_to_participant";
                    let mut sigs = signer.sign_topology_tx_hash(&tx.tx_hash, true, with_op)?;
                    if !tx.required_signer_fingerprints.is_empty() {
                        sigs.retain(|s| tx.required_signer_fingerprints.contains(&s.signed_by));
                    }
                    signed_txs.push(SignedTopologyTx {
                        serialized_tx: tx.serialized_tx.clone(),
                        signatures: sigs,
                    });
                }
                let multi_hash_signatures = match local_multi_hash {
                    Some(mh) => signer.sign_topology_tx_hash(&mh, true, true)?,
                    None => Vec::new(),
                };

                let submit_canonical = message_signing::canonical_submit_composite_onboarding(
                    reg_resp.waiting_list_id,
                    &reg_resp.party_id,
                    signed_txs.len(),
                );
                let submit_sigs: Vec<MessageSignature> = signer
                    .sign_operational_message_signatures(&submit_canonical)?
                    .into_iter()
                    .map(|d| MessageSignature {
                        signature: d.signature_b64,
                        public_key: d.public_key_b64url,
                        signing_scheme: d.signing_scheme,
                    })
                    .collect();

                match client
                    .submit_composite_onboarding_signatures(
                        SubmitCompositeOnboardingSignaturesRequest {
                            waiting_list_id: reg_resp.waiting_list_id,
                            party_id: reg_resp.party_id.clone(),
                            signed_transactions: signed_txs,
                            multi_hash_signatures,
                            request_signatures: submit_sigs,
                        },
                    )
                    .await
                {
                    Ok(sub) => {
                        let submit_resp = sub.into_inner();
                        ensure!(
                            submit_resp.success,
                            "SubmitCompositeOnboardingSignatures refused: {}",
                            submit_resp.message
                        );
                        AllocationResult::Submitted {
                            party_id: submit_resp.party_id,
                            awaiting_external_hosts: submit_resp.awaiting_external_hosts,
                            ptp_proposal_tx_hash: submit_resp.ptp_proposal_tx_hash,
                            synchronizer_id: reg_resp.synchronizer_id,
                            silvana_participant_uid,
                        }
                    }
                    Err(status) if status.code() == tonic::Code::AlreadyExists => {
                        println!(
                            "Composite party {} was already allocated on the server — recovering local onboarding state...",
                            reg_resp.party_id
                        );
                        AllocationResult::Recovered {
                            party_id: reg_resp.party_id,
                        }
                    }
                    Err(status) => {
                        return Err(anyhow::Error::new(status)
                            .context("SubmitCompositeOnboardingSignatures RPC failed"));
                    }
                }
        }
    };

    let (party_id, recovered, awaiting_external_hosts, submitted_bundle_ctx) = match allocation {
        AllocationResult::Recovered { party_id } => (party_id, true, false, None),
        AllocationResult::Submitted {
            party_id,
            awaiting_external_hosts,
            ptp_proposal_tx_hash,
            synchronizer_id,
            silvana_participant_uid,
        } => (
            party_id,
            false,
            awaiting_external_hosts,
            Some((
                ptp_proposal_tx_hash,
                synchronizer_id,
                silvana_participant_uid,
            )),
        ),
    };

    // Cryptographically prove the server-reported party_id's namespace matches our local root
    // DecentralizedNamespace before persisting op-cert.json or PARTY_AGENT.
    agent_logic::config::require_party_matches_key(&party_id, signer.public_key().as_bytes())
        .context("server returned party_id whose namespace does not match local composite root keys")?;

    let network = target
        .network
        .clone()
        .unwrap_or_else(|| "devnet".to_string());
    ensure_initial_op_cert_bundle(&op_cert_file, &network, &party_id, &signer)?;
    write_party_agent(env_file, &party_id, signer.public_key().as_bytes())?;

    // If multi-host onboarding (`serial = 1`), emit auditable TypeScript bundle(s) for each external host
    if awaiting_external_hosts
        && !extra_hosts.is_empty()
        && let Some((ptp_proposal_tx_hash, synchronizer_id, silvana_participant_uid)) =
            submitted_bundle_ctx
    {
        let ptp_hash_hex = ptp_proposal_tx_hash
            .as_deref()
            .map(hex::encode)
            .unwrap_or_default();
        let base_out = opts
            .hosting_bundle_dir
            .clone()
            .unwrap_or_else(|| base_dir.join("hosting-bundle-s1"));
        for (idx, host) in extra_hosts.iter().enumerate() {
            let out_dir = if extra_hosts.len() == 1 {
                base_out.clone()
            } else {
                base_out.join(format!("host-{}", idx.saturating_add(1)))
            };
            let mut other_hosts = vec![PinnedHost {
                uid: silvana_participant_uid.clone(),
                permission: "PARTICIPANT_PERMISSION_CONFIRMATION".to_string(),
            }];
            for o in &extra_hosts {
                if o.participant_uid != host.participant_uid {
                    other_hosts.push(PinnedHost {
                        uid: o.participant_uid.clone(),
                        permission: proto_perm_str(o.permission).to_string(),
                    });
                }
            }
            write_hosting_bundle(
                &out_dir,
                &HostingBundleParams {
                    party_id: party_id.clone(),
                    decentralized_ns_owners: vec![
                        root_p384_pk.canton_fingerprint(),
                        root_mldsa_pk.canton_fingerprint(),
                    ],
                    synchronizer_id: synchronizer_id.clone(),
                    serial: 1,
                    proposal_tx_hash_hex: ptp_hash_hex.clone(),
                    target_participant_uid: host.participant_uid.clone(),
                    target_permission: proto_perm_str(host.permission).to_string(),
                    target_onboarding_flag: false,
                    confirmation_threshold,
                    other_hosts,
                    operational_key_fingerprints: vec![
                        op_p384_pk.canton_fingerprint(),
                        op_mldsa_pk.canton_fingerprint(),
                    ],
                    required_package_ids: opts.required_package_ids.clone(),
                    acs_snapshot_sha256: String::new(),
                },
            )?;
            println!(
                "Auditable hosting bundle written to {} for {}",
                out_dir.display(),
                host.participant_uid
            );
        }
    }

    // Persist registration evidence & any pending invite-link commitment before ledger onboarding
    persist_registration_artifacts(
        env_file,
        &target.rpc,
        None,
        &evidence,
        (!opts.no_link && link_commitment.is_some()).then_some(invite_code.trim()),
    )?;

    if recovered {
        println!("Composite party recovered: {party_id}");
    } else {
        println!("Composite party created: {party_id}");
    }
    println!(
        "Operational delegation cert saved to {}",
        op_cert_file.display()
    );

    if recovered {
        let fresh_vars = crate::env::FileVars::load_if_exists(env_file)?;
        wait_for_composite_topology_active(
            &op_cert_file,
            &fresh_vars,
            &signer,
            &party_id,
            polling,
            true,
        )
        .await?;
    } else if awaiting_external_hosts {
        // If external hosts must authorize the serial=1 PartyToParticipant proposal, wait until it
        // becomes effective on the synchronizer (or let the user re-run onboard later to resume).
        println!(
            "\nAwaiting external host authorization (`node --experimental-strip-types join-hosting.ts --authorize`)..."
        );
        let fresh_vars = crate::env::FileVars::load_if_exists(env_file)?;
        wait_for_composite_topology_active(
            &op_cert_file,
            &fresh_vars,
            &signer,
            &party_id,
            polling,
            false,
        )
        .await
        .with_context(|| {
            format!(
                "Party {party_id} is registered and hosting bundle(s) were written, but external host \
                 authorization did not complete within {}s. Once external hosts run \
                 `join-hosting.ts --authorize`, re-run `cloud-agent onboard --key-spec composite` \
                 to resume ledger onboarding without overwriting keys.",
                polling.limit.as_secs()
            )
        })?;
        println!("Multi-host serial=1 topology is now active on the synchronizer!");
    }

    // Complete ledger onboarding (Splice CC preapproval, CIP-56 preapprovals, UserService, DevNet
    // faucet, 250 CC prepaid traffic top-up), non-blocking USDCx bridge request submission,
    // optional seq=1 invite Link, closing banner, and informational wait for DA's USDCx confirmation.
    complete_ledger_onboarding(env_file, &target.rpc, Some(&party_id), None).await?;
    let pending_usdcx = start_usdcx_onboarding(
        env_file,
        &target.rpc,
        Some(&party_id),
        None,
        usdcx,
    )
    .await;
    if opts.no_link {
        skip_onboarding_invite_link(env_file, &target.rpc, None, link_commitment.is_some());
    } else {
        let _ = complete_pending_after_registration(env_file, &target.rpc, None, false).await?;
    }
    print_onboarding_complete();
    wait_usdcx_onboarding_confirmation(
        env_file,
        &target.rpc,
        Some(&party_id),
        None,
        pending_usdcx,
    )
    .await;
    Ok(party_id)
}

/// Dispatch `cloud-agent key <subcommand>`.
pub async fn run_key_command(
    base_dir: &Path,
    env_file: Option<&Path>,
    cmd: KeyCommands,
) -> Result<()> {
    let env_file = env_file
        .map(PathBuf::from)
        .unwrap_or_else(|| base_dir.join(".env"));
    // One op-cert.json per command: the session loads, the copy and the rewrite use it.
    let op_cert_file = process_op_cert_path(base_dir)?;
    match cmd {
        KeyCommands::Status { root_keys_file } => {
            let (signer, vars) =
                load_composite_signer_unguarded(&env_file, root_keys_file.as_deref())?;
            let (r_p384, r_mldsa) = signer
                .root_public_keys()
                .ok_or_else(|| anyhow!("missing composite root public keys"))?;
            let (op_p384, op_mldsa) = signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing composite operational public keys"))?;
            let party_id = lookup_from_file_vars(&vars, "PARTY_AGENT")
                .ok_or_else(|| anyhow!("PARTY_AGENT is required in .env"))?;
            let env_has_root_priv = vars.get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY").is_some()
                && vars.get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY").is_some();

            // If a single sibling staged rotation file exists and .env's session was retired on
            // TiDB after an on-chain rotation, fall back read-only to the staged keys so
            // `cloud-agent key status` still reports real blockchain state.
            let staged_list = discover_staged_rotations(&env_file).unwrap_or_default();
            let single_staged = if staged_list.len() == 1 {
                staged_list.first()
            } else {
                None
            };
            let old_bundle = load_effective_old_op_cert_bundle(
                &op_cert_file,
                single_staged.map_or(0, |s| s.stage_ts),
                &signer,
                &party_id,
            );
            let (old_dnd, old_ptp) = old_bundle
                .as_ref()
                .and_then(|b| b.to_parsed().ok())
                .map(|(c, _, _, _)| (c.dnd_serial, c.ptp_serial))
                .unwrap_or((1, 1));
            let staged_candidate = single_staged.and_then(|st| {
                if !signer.has_root_private_keys() || st.env_already_matches(&vars) {
                    return None;
                }
                let (_, cand_signer) = st.build_candidate_signer(&vars, &env_file, &signer).ok()?;
                let (base_dnd, base_ptp) = st.hinted_serials.unwrap_or_else(|| match st.kind {
                    RotationKind::Root => (old_dnd.saturating_add(1), old_ptp),
                    RotationKind::Operational => (old_dnd, old_ptp.saturating_add(1)),
                });
                Some((st.kind, cand_signer, base_dnd, base_ptp))
            });
            let cand_probe = staged_candidate
                .as_ref()
                .map(|(kind, cand_signer, base_dnd, base_ptp)| CandidateProbe {
                    kind: *kind,
                    candidate_signer: cand_signer,
                    from_dnd_serial: base_dnd.saturating_sub(1).max(1),
                    base_dnd_serial: *base_dnd,
                    base_ptp_serial: *base_ptp,
                    old_bundle: old_bundle.as_ref(),
                });

            let state = match probe_live_topology_state(
                &op_cert_file,
                &vars,
                &signer,
                old_bundle.as_ref(),
                cand_probe.as_ref(),
            )
            .await
            {
                Ok(state) => state,
                Err(err) if is_retired_serial_session_err(&err) && !staged_list.is_empty() => {
                    if let Some(st) = single_staged {
                        let cmd_hint = format_finish_staged_hint(
                            st,
                            !env_has_root_priv,
                        );
                        return Err(err.context(format!(
                            "OpenSession rejected the local keys as retired on-chain and an \
                             unfinished staged {} rotation file exists at {}. Recover by running:\n  \
                             {cmd_hint}",
                            st.kind.keys(),
                            st.path.display(),
                        )));
                    }
                    let paths: Vec<String> = staged_list
                        .iter()
                        .map(|s| s.path.display().to_string())
                        .collect();
                    return Err(err.context(format!(
                        "OpenSession rejected the local keys as retired on-chain and multiple \
                         unfinished staged rotation files exist ({}). Recover by running:\n  \
                         cloud-agent key finish-staged --staged-file <PATH>{}",
                        paths.join(", "),
                        if !env_has_root_priv {
                            " --root-keys-file <OLD_ROOT_KEYS_FILE>"
                        } else {
                            ""
                        }
                    )));
                }
                Err(err) => return Err(err),
            };

            let env_root_fps = [r_p384.canton_fingerprint(), r_mldsa.canton_fingerprint()];
            let env_op_fps = [op_p384.canton_fingerprint(), op_mldsa.canton_fingerprint()];
            let live_root_fps = sorted_unique_fps(&state.root_owner_fingerprints);
            let live_op_fps = live_fps_for_kind(RotationKind::Operational, &state);
            let root_drifted =
                !live_root_fps.is_empty() && live_root_fps != sorted_unique_fps(&env_root_fps);
            let op_drifted =
                !live_op_fps.is_empty() && live_op_fps != sorted_unique_fps(&env_op_fps);

            println!("Party ID:             {party_id}");
            println!("Key Mode:             composite-p384-mldsa65 (2-of-2)");
            println!(
                "Root Keys in .env:    {}",
                if env_has_root_priv {
                    "online (run `cloud-agent key detach-root` to move to cold storage)"
                } else {
                    "DETACHED (cold root mode)"
                }
            );
            println!("DND Serial:           {}", state.dnd_serial);
            println!("Root P-384 FP:        {}", r_p384.canton_fingerprint());
            println!("Root ML-DSA-65 FP:    {}", r_mldsa.canton_fingerprint());
            if root_drifted {
                println!(
                    "On-Chain Root FPs:    {} (DIFFERS FROM .env!)",
                    live_root_fps.join(", ")
                );
            }
            println!("PTP Serial:           {}", state.ptp_serial);
            println!("Op P-384 FP:          {}", op_p384.canton_fingerprint());
            println!("Op ML-DSA-65 FP:      {}", op_mldsa.canton_fingerprint());
            if op_drifted {
                println!(
                    "On-Chain Op FPs:      {} (DIFFERS FROM .env!)",
                    live_op_fps.join(", ")
                );
            }
            if let Some(active) = agent_logic::signer::active_session_for(&signer.public_key()) {
                println!(
                    "Active 1h Session:    {} (expires_at={})",
                    active.session_id(),
                    active.expires_at()
                );
            }
            if root_drifted || op_drifted {
                if let Some(st) = single_staged {
                    let cmd_hint = format_finish_staged_hint(st, !env_has_root_priv);
                    println!(
                        "WARNING: On-chain keys rotated ahead of .env and staged keys exist in {}. \
                         Run `{cmd_hint}` to sync .env, op-cert.json, and agent-control.",
                        st.path.display()
                    );
                } else {
                    println!(
                        "WARNING: Live Canton blockchain keys differ from .env! \
                         If a staged rotation file exists, run `cloud-agent key finish-staged`."
                    );
                }
            }
            let leftovers = root_key_leftovers(&env_file, &[]);
            if !leftovers.is_empty() {
                if env_has_root_priv {
                    println!(
                        "Note: root private keys are currently online in {}; backup/staged files beside it also hold root private keys:",
                        env_file.display()
                    );
                } else {
                    println!(
                        "WARNING: root keys are detached (cold root mode), but leftover files beside {} still hold root private keys:",
                        env_file.display()
                    );
                }
                print_root_key_leftovers(&mut std::io::stdout(), &leftovers);
            }
            Ok(())
        }
        KeyCommands::DetachRoot { out } => run_detach_root(&env_file, &out, &mut std::io::stdout()),
        KeyCommands::RecoverOperational {
            root_keys_file,
            dnd_serial,
            ptp_serial,
        } => {
            recover::run(
                base_dir,
                &env_file,
                &op_cert_file,
                root_keys_file.as_deref(),
                dnd_serial.zip(ptp_serial),
            )
            .await
        }
        KeyCommands::FinishStaged {
            staged_file,
            root_keys_file,
            detach_out,
            keep_root_online,
            discard_uncommitted,
        } => {
            finish_staged_rotation(
                base_dir,
                &env_file,
                &op_cert_file,
                staged_file.as_deref(),
                root_keys_file.as_deref(),
                detach_out.as_deref(),
                keep_root_online,
                discard_uncommitted,
            )
            .await
        }
        KeyCommands::RotateOperational { root_keys_file } => {
            let (signer, vars) =
                load_composite_signer_unguarded(&env_file, root_keys_file.as_deref())?;
            ensure!(
                signer.has_root_private_keys(),
                "root private keys are required for key rotation; pass --root-keys-file <PATH>"
            );
            let existing_staged = discover_staged_rotations(&env_file)?;
            let party_id_hint = lookup_from_file_vars(&vars, "PARTY_AGENT").unwrap_or_default();
            let reused_staged = match existing_staged.as_slice() {
                [] => None,
                [st] if st.recovery => bail!("{}", recovery_staged_refusal(st)),
                [st] if st.kind != RotationKind::Operational => {
                    bail!(
                        "found unfinished staged {} rotation file {}; run `cloud-agent key finish-staged` \
                         first so local keys match on-chain state before rotating operational keys",
                        st.kind.keys(),
                        st.path.display()
                    );
                }
                [st] => {
                    if st.env_already_matches(&vars) {
                        println!(
                            "Found staged operational rotation {} already written to .env — finishing cleanup...",
                            st.path.display()
                        );
                        return finish_staged_rotation(
                            base_dir,
                            &env_file,
                            &op_cert_file,
                            Some(&st.path),
                            root_keys_file.as_deref(),
                            None,
                            false,
                            false,
                        )
                        .await;
                    }
                    let (old_op_p384, old_op_mldsa) = signer
                        .operational_public_keys()
                        .ok_or_else(|| anyhow!("missing composite operational public keys"))?;
                    let current_fps = [
                        old_op_p384.canton_fingerprint(),
                        old_op_mldsa.canton_fingerprint(),
                    ];
                    let staged_fps = st.fingerprints();
                    let old_bundle = load_effective_old_op_cert_bundle(
                        &op_cert_file,
                        st.stage_ts,
                        &signer,
                        &party_id_hint,
                    );
                    let (old_dnd, old_ptp) = old_bundle
                        .as_ref()
                        .and_then(|b| b.to_parsed().ok())
                        .map(|(c, _, _, _)| (c.dnd_serial, c.ptp_serial))
                        .unwrap_or((1, 1));
                    let (base_dnd, base_ptp) = st
                        .hinted_serials
                        .unwrap_or((old_dnd, old_ptp.saturating_add(1)));
                    let (_, cand_signer) = st.build_candidate_signer(&vars, &env_file, &signer)?;
                    let cand_probe = CandidateProbe {
                        kind: RotationKind::Operational,
                        candidate_signer: &cand_signer,
                        from_dnd_serial: old_dnd,
                        base_dnd_serial: base_dnd,
                        base_ptp_serial: base_ptp,
                        old_bundle: old_bundle.as_ref(),
                    };
                    let live = probe_live_topology_state(
                        &op_cert_file,
                        &vars,
                        &signer,
                        old_bundle.as_ref(),
                        Some(&cand_probe),
                    )
                    .await?;
                    match classify_onchain_rotation_state(
                        RotationKind::Operational,
                        &live,
                        &current_fps,
                        &staged_fps,
                    ) {
                        OnChainRotationState::CommittedStaged {
                            dnd_serial,
                            ptp_serial,
                        } => {
                            println!(
                                "Detected on Canton blockchain that previously staged operational keys \
                                 in {} are already live (DND serial {dnd_serial}, PTP serial {ptp_serial}) — \
                                 completing local recovery...",
                                st.path.display()
                            );
                            return finish_staged_rotation(
                                base_dir,
                                &env_file,
                                &op_cert_file,
                                Some(&st.path),
                                root_keys_file.as_deref(),
                                None,
                                false,
                                false,
                            )
                            .await;
                        }
                        OnChainRotationState::DivergedOther {
                            dnd_serial,
                            ptp_serial,
                            live_fps,
                        } => {
                            return Err(crate::pending(format!(
                                "Live Canton blockchain operational keys at DND serial {dnd_serial}, \
                                 PTP serial {ptp_serial} ({}) match neither .env nor {}; refusing to overwrite",
                                live_fps.join(", "),
                                st.path.display()
                            )));
                        }
                        OnChainRotationState::StillCurrent { .. } => {
                            println!(
                                "Found uncommitted staged operational keys in {} (on-chain state still \
                                 at previous keys) — reusing staged keys to retry rotation without \
                                 generating a competing keypair...",
                                st.path.display()
                            );
                            existing_staged.into_iter().next()
                        }
                    }
                }
                _ => {
                    bail!(
                        "multiple staged rotation files found beside {}; run \
                         `cloud-agent key finish-staged --staged-file <PATH>` first",
                        env_file.display()
                    );
                }
            };

            let (party_id, network, grpc_url, mut client) =
                connect_topology_client(&op_cert_file, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            if let Some(ref st) = reused_staged {
                let (old_op_p384, old_op_mldsa) = signer
                    .operational_public_keys()
                    .ok_or_else(|| anyhow!("missing composite operational public keys"))?;
                let current_fps = [
                    old_op_p384.canton_fingerprint(),
                    old_op_mldsa.canton_fingerprint(),
                ];
                match classify_onchain_rotation_state(
                    RotationKind::Operational,
                    &state,
                    &current_fps,
                    &st.fingerprints(),
                ) {
                    OnChainRotationState::CommittedStaged {
                        dnd_serial,
                        ptp_serial,
                    } => {
                        println!(
                            "Detected on Canton blockchain that previously staged operational keys \
                             in {} are now live (DND serial {dnd_serial}, PTP serial {ptp_serial}) — \
                             completing local recovery...",
                            st.path.display()
                        );
                        return finish_staged_rotation(
                            base_dir,
                            &env_file,
                            &op_cert_file,
                            Some(&st.path),
                            root_keys_file.as_deref(),
                            None,
                            false,
                            false,
                        )
                        .await;
                    }
                    OnChainRotationState::DivergedOther {
                        dnd_serial,
                        ptp_serial,
                        live_fps,
                    } => {
                        return Err(crate::pending(format!(
                            "Live Canton blockchain operational keys at DND serial {dnd_serial}, \
                             PTP serial {ptp_serial} ({}) match neither .env nor {}; refusing to overwrite",
                            live_fps.join(", "),
                            st.path.display()
                        )));
                    }
                    OnChainRotationState::StillCurrent { .. } => {}
                }
            }
            let current = current_ptp(&state)?;

            let (new_op_p384_priv, new_op_p384_pub, new_op_mldsa_priv, new_op_mldsa_pub) =
                match reused_staged.as_ref() {
                    Some(st) => (
                        st.p384_priv.clone(),
                        st.p384_pub.clone(),
                        st.mldsa_priv.clone(),
                        st.mldsa_pub.clone(),
                    ),
                    None => {
                        let (p_priv, p_pub) =
                            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384)?;
                        let (m_priv, m_pub) =
                            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65)?;
                        (p_priv, p_pub, m_priv, m_pub)
                    }
                };
            let new_op_pairs = [
                ("PARTY_AGENT_OP_P384_PRIVATE_KEY", new_op_p384_priv.as_str()),
                ("PARTY_AGENT_OP_P384_PUBLIC_KEY", new_op_p384_pub.as_str()),
                ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", new_op_mldsa_priv.as_str()),
                ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", new_op_mldsa_pub.as_str()),
            ];
            ensure_env_update_reads_back(&env_file, &new_op_pairs, None)?;
            let new_op_p384_sealed = match decode_party_private_key(new_op_p384_priv.as_str())? {
                SealedPartyKey::EcP384(s) => s,
                _ => bail!("failed decoding new operational P-384 key"),
            };
            let new_op_mldsa_sealed = decode_party_private_key(new_op_mldsa_priv.as_str())?;
            let new_op_p384_pk =
                derive_party_public_key(&SealedPartyKey::EcP384(new_op_p384_sealed.clone()))?;
            let new_op_mldsa_pk = derive_party_public_key(&new_op_mldsa_sealed)?;
            let new_descs = vec![
                descriptor_for(&new_op_p384_pk),
                descriptor_for(&new_op_mldsa_pk),
            ];

            let prep = client
                .prepare_key_rotation(RotationTarget::Operational, new_descs.clone(), 2)
                .await?;
            let tx = prep
                .topology_transactions
                .first()
                .ok_or_else(|| anyhow!("PrepareKeyRotation returned no topology transaction"))?;
            ensure_next_serial(
                "PartyToParticipant",
                state.ptp_serial,
                (prep.current_serial, prep.next_serial),
            )?;
            let new_op_keys = [new_op_p384_pk.clone(), new_op_mldsa_pk.clone()];
            let summary = verify_operational_rotation_tx(
                &tx.serialized_tx,
                &tx.tx_hash,
                &party_id,
                prep.next_serial,
                &new_op_keys,
                &current.hosts,
                current.confirmation_threshold,
            )?;
            confirm_ptp_change(
                &Terminal,
                &mut std::io::stdout(),
                &current,
                &summary,
                &new_op_keys,
                true,
            )
            .await?;

            // Sign with current root 2-of-2 + new operational 2-of-2
            let (r_p384_pk, r_mldsa_pk) = signer
                .root_public_keys()
                .ok_or_else(|| anyhow!("missing root public keys"))?;
            let PartyPublicKey::EcP384(r_p384_spki) = r_p384_pk else {
                bail!("invalid root P-384 key");
            };
            let PartyPublicKey::MlDsa65(r_mldsa_spki) = r_mldsa_pk else {
                bail!("invalid root ML-DSA-65 key");
            };
            let new_comp = SealedPartyKey::from_composite(CompositeSealedKey {
                op_p384: new_op_p384_sealed,
                op_mldsa65: Box::new(new_op_mldsa_sealed),
                root_p384_spki: r_p384_spki,
                root_mldsa65_spki: r_mldsa_spki,
                root_p384: None,
                root_mldsa65: None,
            });
            let new_op_signer = agent_logic::signer::resolve_with(
                &new_comp,
                &agent_logic::control_store::ControlEnv::default(),
            )?;
            control_rotation_preflight(
                base_dir,
                &vars,
                &party_id,
                &network,
                &new_op_signer,
                prep.next_serial,
            )?;
            let mut sigs = signer.sign_topology_tx_hash(&tx.tx_hash, true, false)?;
            sigs.extend(new_op_signer.sign_topology_tx_hash(&tx.tx_hash, false, true)?);

            // The old op-cert.json is copied and the new keys staged (0600) right before the submit
            let kind = RotationKind::Operational;
            let (stage_ts, staged_path, op_cert_backup) = match reused_staged {
                Some(st) => {
                    let backup = backup_op_cert_if_missing(&op_cert_file, st.stage_ts)?;
                    if st.hinted_serials != Some((state.dnd_serial, prep.next_serial)) {
                        let updated_body = format_staged_env_body(
                            state.dnd_serial,
                            prep.next_serial,
                            false,
                            &new_op_pairs,
                        );
                        write_file_mode_0600(&st.path, updated_body.as_bytes())?;
                        sync_parent_dir(&st.path)?;
                        ensure_reads_back(&st.path, &new_op_pairs)?;
                    }
                    println!("{}", staged_note(kind, &st.path));
                    (st.stage_ts, st.path, backup)
                }
                None => {
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let backup = backup_op_cert(&op_cert_file, ts)?;
                    let path = PathBuf::from(format!("{}.staged-op.{ts}", env_file.display()));
                    let staged_body = format_staged_env_body(
                        state.dnd_serial,
                        prep.next_serial,
                        false,
                        &new_op_pairs,
                    );
                    write_new_key_file(&path, staged_body.as_bytes(), &new_op_pairs)?;
                    println!("{}", staged_note(kind, &path));
                    (ts, path, backup)
                }
            };

            let old_bundle = SessionManager::composite_op_cert(&signer.public_key())
                .filter(|b| op_cert_bundle_matches_signer(b, &signer, Some(&party_id)))
                .or_else(|| {
                    load_effective_old_op_cert_bundle(&op_cert_file, stage_ts, &signer, &party_id)
                });
            let (old_op_p384_pk, old_op_mldsa_pk) = signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing old operational public keys"))?;
            let current_op_fps = [
                old_op_p384_pk.canton_fingerprint(),
                old_op_mldsa_pk.canton_fingerprint(),
            ];
            let new_op_fps = [
                new_op_p384_pk.canton_fingerprint(),
                new_op_mldsa_pk.canton_fingerprint(),
            ];

            let submit_started = tokio::time::Instant::now();
            let executed = client
                .execute_key_rotation(
                    RotationTarget::Operational,
                    prep.next_serial,
                    new_descs,
                    2,
                    vec![SignedTopologyTx {
                        serialized_tx: tx.serialized_tx.clone(),
                        signatures: sigs,
                    }],
                )
                .await;
            let exec = match executed {
                Ok(exec) if exec.success && kind.reported(&exec) == prep.next_serial => exec,
                Err(e) if refused_before_submission(&e) => {
                    execute_outcome(Err(e), kind, prep.next_serial, &staged_path)?
                }
                uncertain => {
                    let reason = match &uncertain {
                        Ok(r) => format!(
                            "success={}, ptp_serial={}, message={}",
                            r.success, r.active_ptp_serial, r.message
                        ),
                        Err(e) => format!("{e:#}"),
                    };
                    println!(
                        "ExecuteKeyRotation did not confirm immediately ({reason}); polling live \
                         Canton blockchain state every {}s (up to {}s) because topology \
                         transactions can finish asynchronously...",
                        ROTATION_POLL_INTERVAL.as_secs(),
                        ROTATION_TOTAL_WAIT_TIMEOUT.as_secs()
                    );
                    let cand_probe = CandidateProbe {
                        kind,
                        candidate_signer: &new_op_signer,
                        from_dnd_serial: state.dnd_serial,
                        base_dnd_serial: state.dnd_serial,
                        base_ptp_serial: prep.next_serial,
                        old_bundle: old_bundle.as_ref(),
                    };
                    match await_rotation_on_chain_with(
                        kind,
                        &current_op_fps,
                        &new_op_fps,
                        submit_started,
                        ROTATION_TOTAL_WAIT_TIMEOUT,
                        ROTATION_POLL_INTERVAL,
                        MIN_ROTATION_REFETCH_ATTEMPTS,
                        || {
                            probe_live_topology_state(
                                &op_cert_file,
                                &vars,
                                &signer,
                                old_bundle.as_ref(),
                                Some(&cand_probe),
                            )
                        },
                    )
                    .await
                    {
                        OnChainWaitOutcome::Committed {
                            dnd_serial,
                            ptp_serial,
                        } => {
                            println!(
                                "Confirmed on Canton blockchain: operational keys rotated to \
                                 PTP serial {ptp_serial} (DND serial {dnd_serial})."
                            );
                            ExecuteKeyRotationResponse {
                                success: true,
                                active_dnd_serial: dnd_serial,
                                active_ptp_serial: ptp_serial,
                                message: "Confirmed via live Canton topology query".to_string(),
                            }
                        }
                        OnChainWaitOutcome::Diverged {
                            dnd_serial,
                            ptp_serial,
                            live_fps,
                        } => {
                            return Err(crate::pending(format!(
                                "Live Canton blockchain operational keys at DND serial {dnd_serial}, \
                                 PTP serial {ptp_serial} ({}) match neither .env nor {}. {}",
                                live_fps.join(", "),
                                staged_path.display(),
                                keep_both_keys(kind, &staged_path)
                            )));
                        }
                        OnChainWaitOutcome::StillPending { .. } => {
                            execute_outcome(uncertain, kind, prep.next_serial, &staged_path)?
                        }
                    }
                }
            };

            finalize_operational_rotation(
                base_dir,
                &env_file,
                &op_cert_file,
                &vars,
                &party_id,
                &network,
                &grpc_url,
                &signer,
                &new_op_signer,
                new_comp,
                EntryCosigner::Old(Some(&signer)),
                old_bundle.as_ref(),
                &new_op_pairs,
                &staged_path,
                op_cert_backup.as_deref(),
                exec.active_dnd_serial,
                exec.active_ptp_serial,
            )
            .await
        }
        KeyCommands::RotateRoot {
            root_keys_file,
            detach_out,
            keep_root_online,
            allow_unlinked_root_rotation,
        } => {
            let pre_vars = crate::env::FileVars::load_if_exists(&env_file)?;
            let existing_staged = discover_staged_rotations(&env_file)?;
            if let [st] = existing_staged.as_slice()
                && st.kind == RotationKind::Root
                && st.env_already_matches(&pre_vars)
            {
                println!(
                    "Found staged root rotation {} already written to .env — finishing cleanup...",
                    st.path.display()
                );
                return finish_staged_rotation(
                    base_dir,
                    &env_file,
                    &op_cert_file,
                    Some(&st.path),
                    root_keys_file.as_deref(),
                    detach_out.as_deref(),
                    keep_root_online,
                    false,
                )
                .await;
            }
            let (signer, vars) =
                load_composite_signer_unguarded(&env_file, root_keys_file.as_deref())?;
            ensure!(
                signer.has_root_private_keys(),
                "current root private keys are required; pass --root-keys-file <PATH>"
            );
            let env_has_root_priv = vars.get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY").is_some()
                && vars.get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY").is_some();
            validate_rotate_root_flags(env_has_root_priv, detach_out.as_deref(), keep_root_online)?;
            let party_id_hint = lookup_from_file_vars(&vars, "PARTY_AGENT").unwrap_or_default();
            let reused_staged = match existing_staged.as_slice() {
                [] => None,
                [st] if st.recovery => bail!("{}", recovery_staged_refusal(st)),
                [st] if st.kind != RotationKind::Root => {
                    bail!(
                        "found unfinished staged {} rotation file {}; run `cloud-agent key finish-staged` \
                         first so local keys match on-chain state before rotating root keys",
                        st.kind.keys(),
                        st.path.display()
                    );
                }
                [st] => {
                    let (old_r_p384, old_r_mldsa) = signer
                        .root_public_keys()
                        .ok_or_else(|| anyhow!("missing composite root public keys"))?;
                    let current_fps = [
                        old_r_p384.canton_fingerprint(),
                        old_r_mldsa.canton_fingerprint(),
                    ];
                    let staged_fps = st.fingerprints();
                    let old_bundle = load_effective_old_op_cert_bundle(
                        &op_cert_file,
                        st.stage_ts,
                        &signer,
                        &party_id_hint,
                    );
                    let (old_dnd, old_ptp) = old_bundle
                        .as_ref()
                        .and_then(|b| b.to_parsed().ok())
                        .map(|(c, _, _, _)| (c.dnd_serial, c.ptp_serial))
                        .unwrap_or((1, 1));
                    let (base_dnd, base_ptp) = st
                        .hinted_serials
                        .unwrap_or((old_dnd.saturating_add(1), old_ptp));
                    let (_, cand_signer) = st.build_candidate_signer(&vars, &env_file, &signer)?;
                    let cand_probe = CandidateProbe {
                        kind: RotationKind::Root,
                        candidate_signer: &cand_signer,
                        from_dnd_serial: base_dnd.saturating_sub(1).max(1),
                        base_dnd_serial: base_dnd,
                        base_ptp_serial: base_ptp,
                        old_bundle: old_bundle.as_ref(),
                    };
                    let live = probe_live_topology_state(
                        &op_cert_file,
                        &vars,
                        &signer,
                        old_bundle.as_ref(),
                        Some(&cand_probe),
                    )
                    .await?;
                    match classify_onchain_rotation_state(
                        RotationKind::Root,
                        &live,
                        &current_fps,
                        &staged_fps,
                    ) {
                        OnChainRotationState::CommittedStaged {
                            dnd_serial,
                            ptp_serial,
                        } => {
                            println!(
                                "Detected on Canton blockchain that previously staged root keys \
                                 in {} are already live (DND serial {dnd_serial}, PTP serial {ptp_serial}) — \
                                 completing local recovery...",
                                st.path.display()
                            );
                            return finish_staged_rotation(
                                base_dir,
                                &env_file,
                                &op_cert_file,
                                Some(&st.path),
                                root_keys_file.as_deref(),
                                detach_out.as_deref(),
                                keep_root_online,
                                false,
                            )
                            .await;
                        }
                        OnChainRotationState::DivergedOther {
                            dnd_serial,
                            ptp_serial,
                            live_fps,
                        } => {
                            return Err(crate::pending(format!(
                                "Live Canton blockchain root keys at DND serial {dnd_serial}, \
                                 PTP serial {ptp_serial} ({}) match neither .env nor {}; refusing to overwrite",
                                live_fps.join(", "),
                                st.path.display()
                            )));
                        }
                        OnChainRotationState::StillCurrent { .. } => {
                            println!(
                                "Found uncommitted staged root keys in {} (on-chain state still at \
                                 previous keys) — reusing staged keys to retry rotation without \
                                 generating a competing keypair...",
                                st.path.display()
                            );
                            existing_staged.into_iter().next()
                        }
                    }
                }
                _ => {
                    bail!(
                        "multiple staged rotation files found beside {}; run \
                         `cloud-agent key finish-staged --staged-file <PATH>` first",
                        env_file.display()
                    );
                }
            };

            let [p384_var, mldsa_var] = ROOT_PRIVATE_KEY_VARS;
            let old_root_values: Vec<&str> = ROOT_PRIVATE_KEY_VARS
                .iter()
                .filter_map(|key| vars.get(key))
                .collect();
            if detach_out.is_some() && env_file.exists() {
                split_root_keys(&env_file, &old_root_values, "nothing was signed")?;
            }
            let (party_id, network, grpc_url, mut client) =
                connect_topology_client(&op_cert_file, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            if let Some(ref st) = reused_staged {
                let (old_r_p384, old_r_mldsa) = signer
                    .root_public_keys()
                    .ok_or_else(|| anyhow!("missing composite root public keys"))?;
                let current_fps = [
                    old_r_p384.canton_fingerprint(),
                    old_r_mldsa.canton_fingerprint(),
                ];
                match classify_onchain_rotation_state(
                    RotationKind::Root,
                    &state,
                    &current_fps,
                    &st.fingerprints(),
                ) {
                    OnChainRotationState::CommittedStaged {
                        dnd_serial,
                        ptp_serial,
                    } => {
                        println!(
                            "Detected on Canton blockchain that previously staged root keys \
                             in {} are now live (DND serial {dnd_serial}, PTP serial {ptp_serial}) — \
                             completing local recovery...",
                            st.path.display()
                        );
                        return finish_staged_rotation(
                            base_dir,
                            &env_file,
                            &op_cert_file,
                            Some(&st.path),
                            root_keys_file.as_deref(),
                            detach_out.as_deref(),
                            keep_root_online,
                            false,
                        )
                        .await;
                    }
                    OnChainRotationState::DivergedOther {
                        dnd_serial,
                        ptp_serial,
                        live_fps,
                    } => {
                        return Err(crate::pending(format!(
                            "Live Canton blockchain root keys at DND serial {dnd_serial}, \
                             PTP serial {ptp_serial} ({}) match neither .env nor {}; refusing to overwrite",
                            live_fps.join(", "),
                            st.path.display()
                        )));
                    }
                    OnChainRotationState::StillCurrent { .. } => {}
                }
            }
            ensure!(
                party_id.contains("::"),
                "invalid PARTY_AGENT '{party_id}'"
            );
            ensure_linked_or_allowed_for_root_rotation(
                base_dir,
                &vars,
                &party_id,
                &network,
                allow_unlinked_root_rotation,
            )?;

            let (new_r_p384_priv, new_r_p384_pub, new_r_mldsa_priv, new_r_mldsa_pub) =
                match reused_staged.as_ref() {
                    Some(st) => (
                        st.p384_priv.clone(),
                        st.p384_pub.clone(),
                        st.mldsa_priv.clone(),
                        st.mldsa_pub.clone(),
                    ),
                    None => {
                        let (p_priv, p_pub) =
                            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384)?;
                        let (m_priv, m_pub) =
                            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65)?;
                        (p_priv, p_pub, m_priv, m_pub)
                    }
                };
            let new_r_p384_sealed = match decode_party_private_key(new_r_p384_priv.as_str())? {
                SealedPartyKey::EcP384(s) => s,
                _ => bail!("failed decoding new root P-384 key"),
            };
            let new_r_mldsa_sealed = decode_party_private_key(new_r_mldsa_priv.as_str())?;
            let new_r_p384_pk =
                derive_party_public_key(&SealedPartyKey::EcP384(new_r_p384_sealed.clone()))?;
            let new_r_mldsa_pk = derive_party_public_key(&new_r_mldsa_sealed)?;
            let PartyPublicKey::EcP384(new_r_p384_spki) = new_r_p384_pk else {
                bail!("invalid new root P-384 SPKI");
            };
            let PartyPublicKey::MlDsa65(new_r_mldsa_spki) = new_r_mldsa_pk else {
                bail!("invalid new root ML-DSA-65 SPKI");
            };
            let new_descs = vec![
                descriptor_for(&new_r_p384_pk),
                descriptor_for(&new_r_mldsa_pk),
            ];
            let new_roots = [new_r_p384_pk.clone(), new_r_mldsa_pk.clone()];
            let new_root_private = [
                (p384_var, new_r_p384_priv.as_str()),
                (mldsa_var, new_r_mldsa_priv.as_str()),
            ];
            let new_root_public = [
                ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", new_r_p384_pub.as_str()),
                ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", new_r_mldsa_pub.as_str()),
            ];
            let [p384_private, mldsa_private] = new_root_private;
            let [p384_public, mldsa_public] = new_root_public;
            let new_root_pairs = [p384_private, p384_public, mldsa_private, mldsa_public];
            let rotated = ("PARTY_AGENT_ROOT_ROTATED", "1");
            let env_updates: Vec<(&str, &str)> = if detach_out.is_some() {
                vec![rotated, p384_public, mldsa_public]
            } else {
                vec![rotated, p384_public, mldsa_public, p384_private, mldsa_private]
            };
            ensure_env_update_reads_back(
                &env_file,
                &env_updates,
                detach_out.is_some().then_some(old_root_values.as_slice()),
            )?;
            // This creates the --detach-out folder, so it runs after the .env checks above
            if let Some(detach) = detach_out.as_deref() {
                if reused_staged.is_some() {
                    ensure_detach_target_ready(
                        detach,
                        &env_file,
                        &new_root_private,
                        "nothing was signed",
                    )?;
                } else {
                    ensure_new_key_file(detach, &env_file, "nothing was signed")?;
                }
            }

            let prep = client
                .prepare_key_rotation(RotationTarget::Root, new_descs.clone(), 2)
                .await?;
            ensure_next_serial(
                "DecentralizedNamespaceDefinition",
                state.dnd_serial,
                (prep.current_serial, prep.next_serial),
            )?;
            let tx_pairs: Vec<(Vec<u8>, Vec<u8>)> = prep
                .topology_transactions
                .iter()
                .map(|t| (t.serialized_tx.clone(), t.tx_hash.clone()))
                .collect();
            verify_root_rotation_txs(&tx_pairs, &party_id, prep.next_serial, &new_roots)?;

            // Load existing operational private keys from FileVars (never std::env::var)
            let op_p384_env = Zeroizing::new(
                lookup_from_file_vars(&vars, "PARTY_AGENT_OP_P384_PRIVATE_KEY").ok_or_else(
                    || anyhow!("PARTY_AGENT_OP_P384_PRIVATE_KEY missing from {}", env_file.display()),
                )?,
            );
            let op_mldsa_env = Zeroizing::new(
                lookup_from_file_vars(&vars, "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY").ok_or_else(
                    || {
                        anyhow!(
                            "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY missing from {}",
                            env_file.display()
                        )
                    },
                )?,
            );
            let op_p384_s = match decode_party_private_key(&op_p384_env)? {
                SealedPartyKey::EcP384(s) => s,
                _ => bail!("invalid operational P-384 key in .env"),
            };
            let op_mldsa_s = decode_party_private_key(&op_mldsa_env)?;
            let new_root_sealed = SealedPartyKey::from_composite(CompositeSealedKey {
                op_p384: op_p384_s,
                op_mldsa65: Box::new(op_mldsa_s),
                root_p384_spki: new_r_p384_spki,
                root_mldsa65_spki: new_r_mldsa_spki,
                root_p384: Some(new_r_p384_sealed),
                root_mldsa65: Some(Box::new(new_r_mldsa_sealed)),
            });
            let new_root_signer = agent_logic::signer::resolve_with(
                &new_root_sealed,
                &agent_logic::control_store::ControlEnv::default(),
            )?;
            control_rotation_preflight(
                base_dir,
                &vars,
                &party_id,
                &network,
                &new_root_signer,
                prep.next_serial,
            )?;

            // Sign each topology tx strictly with its required signer keys (each new root NSD
            // carries ONLY its own root key's signature per Canton isRootCertificate).
            let mut signed_txs = Vec::with_capacity(prep.topology_transactions.len());
            for tx in &prep.topology_transactions {
                let mut sigs = new_root_signer.sign_topology_tx_hash(&tx.tx_hash, true, false)?;
                if tx.tx_kind == "decentralized_namespace" {
                    sigs.extend(signer.sign_topology_tx_hash(&tx.tx_hash, true, false)?);
                }
                if !tx.required_signer_fingerprints.is_empty() {
                    sigs.retain(|s| tx.required_signer_fingerprints.contains(&s.signed_by));
                }
                signed_txs.push(SignedTopologyTx {
                    serialized_tx: tx.serialized_tx.clone(),
                    signatures: sigs,
                });
            }

            // The old op-cert.json is copied and the new keys staged (0600) right before the submit
            let kind = RotationKind::Root;
            let (stage_ts, staged_path, op_cert_backup) = match reused_staged {
                Some(st) => {
                    let backup = backup_op_cert_if_missing(&op_cert_file, st.stage_ts)?;
                    if st.hinted_serials != Some((prep.next_serial, state.ptp_serial))
                        || st.detach_requested != detach_out.is_some()
                    {
                        let updated_body = format_staged_env_body(
                            prep.next_serial,
                            state.ptp_serial,
                            detach_out.is_some(),
                            &new_root_pairs,
                        );
                        write_file_mode_0600(&st.path, updated_body.as_bytes())?;
                        sync_parent_dir(&st.path)?;
                        ensure_reads_back(&st.path, &new_root_pairs)?;
                    }
                    println!("{}", staged_note(kind, &st.path));
                    (st.stage_ts, st.path, backup)
                }
                None => {
                    let ts = SystemTime::now()
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs();
                    let backup = backup_op_cert(&op_cert_file, ts)?;
                    let path = PathBuf::from(format!("{}.staged-root.{ts}", env_file.display()));
                    let staged_body = format_staged_env_body(
                        prep.next_serial,
                        state.ptp_serial,
                        detach_out.is_some(),
                        &new_root_pairs,
                    );
                    write_new_key_file(&path, staged_body.as_bytes(), &new_root_pairs)?;
                    println!("{}", staged_note(kind, &path));
                    (ts, path, backup)
                }
            };

            let old_bundle = SessionManager::composite_op_cert(&signer.public_key())
                .filter(|b| op_cert_bundle_matches_signer(b, &signer, Some(&party_id)))
                .or_else(|| {
                    load_effective_old_op_cert_bundle(&op_cert_file, stage_ts, &signer, &party_id)
                });
            let (old_r_p384_pk, old_r_mldsa_pk) = signer
                .root_public_keys()
                .ok_or_else(|| anyhow!("missing old root public keys"))?;
            let current_root_fps = [
                old_r_p384_pk.canton_fingerprint(),
                old_r_mldsa_pk.canton_fingerprint(),
            ];
            let new_root_fps = [
                new_r_p384_pk.canton_fingerprint(),
                new_r_mldsa_pk.canton_fingerprint(),
            ];

            let submit_started = tokio::time::Instant::now();
            let executed = client
                .execute_key_rotation(
                    RotationTarget::Root,
                    prep.next_serial,
                    new_descs,
                    2,
                    signed_txs,
                )
                .await;
            let exec = match executed {
                Ok(exec) if exec.success && kind.reported(&exec) == prep.next_serial => exec,
                Err(e) if refused_before_submission(&e) => {
                    execute_outcome(Err(e), kind, prep.next_serial, &staged_path)?
                }
                uncertain => {
                    let reason = match &uncertain {
                        Ok(r) => format!(
                            "success={}, dnd_serial={}, message={}",
                            r.success, r.active_dnd_serial, r.message
                        ),
                        Err(e) => format!("{e:#}"),
                    };
                    println!(
                        "ExecuteKeyRotation did not confirm immediately ({reason}); polling live \
                         Canton blockchain state every {}s (up to {}s) because topology \
                         transactions can finish asynchronously...",
                        ROTATION_POLL_INTERVAL.as_secs(),
                        ROTATION_TOTAL_WAIT_TIMEOUT.as_secs()
                    );
                    let cand_probe = CandidateProbe {
                        kind,
                        candidate_signer: &new_root_signer,
                        from_dnd_serial: state.dnd_serial,
                        base_dnd_serial: prep.next_serial,
                        base_ptp_serial: state.ptp_serial,
                        old_bundle: old_bundle.as_ref(),
                    };
                    match await_rotation_on_chain_with(
                        kind,
                        &current_root_fps,
                        &new_root_fps,
                        submit_started,
                        ROTATION_TOTAL_WAIT_TIMEOUT,
                        ROTATION_POLL_INTERVAL,
                        MIN_ROTATION_REFETCH_ATTEMPTS,
                        || {
                            probe_live_topology_state(
                                &op_cert_file,
                                &vars,
                                &signer,
                                old_bundle.as_ref(),
                                Some(&cand_probe),
                            )
                        },
                    )
                    .await
                    {
                        OnChainWaitOutcome::Committed {
                            dnd_serial,
                            ptp_serial,
                        } => {
                            println!(
                                "Confirmed on Canton blockchain: root keys rotated to DND serial \
                                 {dnd_serial} (PTP serial {ptp_serial})."
                            );
                            ExecuteKeyRotationResponse {
                                success: true,
                                active_dnd_serial: dnd_serial,
                                active_ptp_serial: ptp_serial,
                                message: "Confirmed via live Canton topology query".to_string(),
                            }
                        }
                        OnChainWaitOutcome::Diverged {
                            dnd_serial,
                            ptp_serial,
                            live_fps,
                        } => {
                            return Err(crate::pending(format!(
                                "Live Canton blockchain root keys at DND serial {dnd_serial}, \
                                 PTP serial {ptp_serial} ({}) match neither .env nor {}. {}",
                                live_fps.join(", "),
                                staged_path.display(),
                                keep_both_keys(kind, &staged_path)
                            )));
                        }
                        OnChainWaitOutcome::StillPending { .. } => {
                            execute_outcome(uncertain, kind, prep.next_serial, &staged_path)?
                        }
                    }
                }
            };

            finalize_root_rotation(
                base_dir,
                &env_file,
                &op_cert_file,
                &vars,
                &party_id,
                &network,
                &grpc_url,
                &signer,
                &new_root_signer,
                new_root_sealed,
                old_bundle.as_ref(),
                state.dnd_serial,
                exec.active_dnd_serial,
                exec.active_ptp_serial,
                &new_root_private,
                &env_updates,
                &old_root_values,
                detach_out.as_deref(),
                &staged_path,
                op_cert_backup.as_deref(),
            )
            .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn finalize_operational_rotation(
    base_dir: &Path,
    env_file: &Path,
    op_cert_file: &Path,
    vars: &crate::env::FileVars,
    party_id: &str,
    network: &str,
    grpc_url: &str,
    old_signer: &AgentSigner,
    new_op_signer: &AgentSigner,
    new_comp: SealedPartyKey,
    cosigner: EntryCosigner<'_>,
    old_bundle: Option<&OpCertBundle>,
    new_op_pairs: &[(&str, &str); 4],
    staged_path: &Path,
    op_cert_backup: Option<&Path>,
    active_dnd_serial: u32,
    active_ptp_serial: u32,
) -> Result<()> {
    let kind = RotationKind::Operational;
    let mut env_backup = None;
    let finish = async {
        let new_bundle = build_candidate_op_cert_bundle(
            kind,
            network,
            party_id,
            active_dnd_serial,
            active_dnd_serial,
            active_ptp_serial,
            old_bundle,
            old_signer,
            new_op_signer,
        )?;
        save_op_cert_bundle(op_cert_file, &new_bundle)?;

        // Rotate the operational keys in .env atomically (mode 0600), after copying the old file
        env_backup = backup_env_file(env_file)?;
        atomic_update_env_file(env_file, new_op_pairs, None)?;

        // If this agent is linked in agent-control, append + upload RotateAgentKey and advance marker
        maybe_append_control_rotation(
            base_dir,
            env_file,
            vars,
            party_id,
            network,
            grpc_url,
            cosigner,
            new_op_signer,
            new_comp,
            new_bundle,
            active_ptp_serial,
        )
        .await?;
        // The staged copy is deleted only once .env holds the new keys
        ensure_env_reads_back(env_file, new_op_pairs)?;
        Ok::<(), anyhow::Error>(())
    };
    let finished = finish.await;
    finished.map_err(|e| {
        committed_error(
            e,
            committed_context(
                kind,
                active_ptp_serial,
                staged_path,
                op_cert_backup,
                env_backup.as_deref(),
            ),
        )
    })?;
    let removed = std::fs::remove_file(staged_path);
    println!(
        "Operational keys rotated to PTP serial {active_ptp_serial} (DND serial {active_dnd_serial}). \
         Restart running agent daemon to load the new .env keys."
    );
    for note in rotation_done_notes(op_cert_backup, env_backup.as_deref(), staged_path, removed) {
        println!("{note}");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn finalize_root_rotation(
    base_dir: &Path,
    env_file: &Path,
    op_cert_file: &Path,
    vars: &crate::env::FileVars,
    party_id: &str,
    network: &str,
    grpc_url: &str,
    old_signer: &AgentSigner,
    new_root_signer: &AgentSigner,
    new_root_sealed: SealedPartyKey,
    old_bundle: Option<&OpCertBundle>,
    from_dnd_serial: u32,
    active_dnd_serial: u32,
    active_ptp_serial: u32,
    new_root_private: &[(&str, &str); 2],
    env_updates: &[(&str, &str)],
    old_root_values: &[&str],
    detach_out: Option<&Path>,
    staged_path: &Path,
    op_cert_backup: Option<&Path>,
) -> Result<()> {
    let kind = RotationKind::Root;
    let mut env_backup = None;
    let finish = async {
        let new_bundle = build_candidate_op_cert_bundle(
            kind,
            network,
            party_id,
            from_dnd_serial,
            active_dnd_serial,
            active_ptp_serial,
            old_bundle,
            old_signer,
            new_root_signer,
        )?;
        save_op_cert_bundle(op_cert_file, &new_bundle)?;

        // The cold copy of the new root keys is written (or idempotently verified) before .env changes
        if let Some(detach) = detach_out {
            let body = format_cold_key_file_body(new_root_private);
            write_or_verify_detached_key_file(detach, body.as_bytes(), new_root_private)?;
        }
        // The backup keeps every line, the old root private keys included
        env_backup = backup_env_file(env_file)?;
        atomic_update_env_file(
            env_file,
            env_updates,
            detach_out.is_some().then_some(old_root_values),
        )?;

        // If this agent is linked in agent-control, append + upload RotateAgentKey (old_root + new_root PoP)
        maybe_append_control_rotation(
            base_dir,
            env_file,
            vars,
            party_id,
            network,
            grpc_url,
            EntryCosigner::Old(Some(old_signer)),
            new_root_signer,
            new_root_sealed,
            new_bundle,
            active_dnd_serial,
        )
        .await?;
        // The staged copy is deleted only once the new keys are where they belong
        if let Some(detach) = detach_out {
            ensure_reads_back(detach, new_root_private)?;
        }
        ensure_env_reads_back(env_file, env_updates)?;
        Ok::<(), anyhow::Error>(())
    };
    let finished = finish.await;
    finished.map_err(|e| {
        committed_error(
            e,
            committed_context(
                kind,
                active_dnd_serial,
                staged_path,
                op_cert_backup,
                env_backup.as_deref(),
            ),
        )
    })?;
    let removed = std::fs::remove_file(staged_path);
    println!(
        "Root keys rotated to DND serial {active_dnd_serial} (permanent PartyId unchanged: {party_id}). \
         Restart running agent daemon to load the new .env keys."
    );
    for note in rotation_done_notes(op_cert_backup, env_backup.as_deref(), staged_path, removed) {
        println!("{note}");
    }
    // The staged file is left out: a note above already names it when it is still there.
    if let Some(detach) = detach_out {
        print_root_key_leftovers(
            &mut std::io::stdout(),
            &root_key_leftovers(env_file, &[detach, staged_path]),
        );
    }
    Ok(())
}

/// Why a recovery's staged file is finished only by `recover-operational`.
fn recovery_staged_refusal(staged: &StagedRotation) -> String {
    format!(
        "{} holds the keys of an unfinished recovery, which the old operational keys take no part \
         in: run `cloud-agent key recover-operational`, which goes on from that file",
        staged.path.display()
    )
}

fn format_finish_staged_hint(staged: &StagedRotation, root_is_detached: bool) -> String {
    if staged.recovery {
        let mut cmd = String::from("cloud-agent key recover-operational");
        if root_is_detached {
            cmd.push_str(" --root-keys-file <ROOT_KEYS_FILE>");
        }
        return cmd;
    }
    let mut cmd = format!(
        "cloud-agent key finish-staged --staged-file {}",
        staged.path.display()
    );
    if root_is_detached {
        cmd.push_str(" --root-keys-file <OLD_ROOT_KEYS_FILE>");
    }
    if staged.kind == RotationKind::Root && (root_is_detached || staged.detach_requested) {
        cmd.push_str(" --detach-out <NEW_COLD_FILE>");
    }
    cmd
}

fn format_cold_key_file_body(pairs: &[(&str, &str)]) -> Zeroizing<String> {
    let lines = env_lines(pairs);
    let mut cold = Zeroizing::new(String::with_capacity(
        COLD_KEY_FILE_HEADER.len().saturating_add(lines.len()),
    ));
    cold.push_str(COLD_KEY_FILE_HEADER);
    cold.push_str(&lines);
    cold
}

fn collect_case1_strip_root_values(
    vars: &crate::env::FileVars,
    new_root_priv_pairs: &[(&str, &str); 2],
) -> Vec<Zeroizing<String>> {
    let mut vals: Vec<Zeroizing<String>> = Vec::new();
    for key in ROOT_PRIVATE_KEY_VARS {
        if let Some(v) = vars.get(key)
            && !v.is_empty()
            && !vals.iter().any(|existing| existing.as_str() == v)
        {
            vals.push(Zeroizing::new(v.to_string()));
        }
    }
    for (_, v) in new_root_priv_pairs {
        if !v.is_empty() && !vals.iter().any(|existing| existing.as_str() == *v) {
            vals.push(Zeroizing::new((*v).to_string()));
        }
    }
    vals
}

/// Persist staged root private keys during Case 1 (`env_already_matches`) recovery before
/// deleting the staged file:
/// - `--detach-out`: writes/verifies the `0600` cold key file with `COLD_KEY_FILE_HEADER`,
///   verifies read-back, and when `env_has_root_priv` (and `env_file` exists) backs up `env_file`
///   and atomically strips root private keys from `env_file`.
/// - `--keep-root-online` (when `.env` has no root private keys): writes both root private keys
///   atomically into `env_file` and verifies read-back.
fn persist_case1_root_keys(
    env_file: &Path,
    env_has_root_priv: bool,
    detach_out: Option<&Path>,
    keep_root_online: bool,
    new_root_priv_pairs: &[(&str, &str); 2],
    strip_root_priv_values: &[&str],
) -> Result<Option<PathBuf>> {
    let mut env_backup = None;
    if let Some(detach) = detach_out {
        ensure_detach_target_ready(detach, env_file, new_root_priv_pairs, "nothing was changed")?;
        if env_has_root_priv && env_file.exists() {
            split_root_keys(env_file, strip_root_priv_values, "nothing was changed")?;
        }
        let cold_body = format_cold_key_file_body(new_root_priv_pairs);
        write_or_verify_detached_key_file(detach, cold_body.as_bytes(), new_root_priv_pairs)?;
        ensure_reads_back(detach, new_root_priv_pairs)?;
        if env_has_root_priv && env_file.exists() {
            env_backup = backup_env_file(env_file)?;
            atomic_update_env_file(
                env_file,
                &[("PARTY_AGENT_ROOT_ROTATED", "1")],
                Some(strip_root_priv_values),
            )?;
            let written = Zeroizing::new(std::fs::read_to_string(env_file).with_context(|| {
                format!(
                    "cannot read {} after detaching root keys",
                    env_file.display()
                )
            })?);
            ensure_no_root_private_key(&written, strip_root_priv_values).with_context(|| {
                format!("{} still holds a root private key", env_file.display())
            })?;
        }
    } else if keep_root_online && !env_has_root_priv {
        ensure_env_update_reads_back(env_file, new_root_priv_pairs, None)?;
        atomic_update_env_file(env_file, new_root_priv_pairs, None)?;
    }
    Ok(env_backup)
}

/// Enforce `rotate-root` CLI flag invariants and the cold-root downgrade guard before preparing
/// a root rotation.
fn validate_rotate_root_flags(
    env_has_root_priv: bool,
    detach_out: Option<&Path>,
    keep_root_online: bool,
) -> Result<()> {
    ensure!(
        !(detach_out.is_some() && keep_root_online),
        "--detach-out and --keep-root-online cannot be used together"
    );
    if !env_has_root_priv && detach_out.is_none() && !keep_root_online {
        bail!(
            "Root keys are detached (cold root); pass --detach-out <NEW_COLD_FILE> to keep the \
             new root keys offline, or pass --keep-root-online to store them in .env"
        );
    }
    Ok(())
}

/// Emit one combined actionable error when finishing a detached-root rotation without both
/// `--root-keys-file` and `--detach-out`/`--keep-root-online`.
fn validate_finish_staged_detached_root_combo(
    kind: RotationKind,
    discard_uncommitted: bool,
    env_has_root_priv: bool,
    root_keys_file: Option<&Path>,
    detach_out: Option<&Path>,
    keep_root_online: bool,
) -> Result<()> {
    if !discard_uncommitted
        && kind == RotationKind::Root
        && !env_has_root_priv
        && root_keys_file.is_none()
        && detach_out.is_none()
        && !keep_root_online
    {
        bail!(
            "Root keys were detached (cold root); pass BOTH --root-keys-file <OLD_COLD_ROOT_KEYS> \
             (to co-sign RootRotationLink for op-cert.json and rotate_agent_key for agent-control) \
             AND --detach-out <NEW_COLD_ROOT_KEYS> (or --keep-root-online to store the new root \
             keys in .env)"
        );
    }
    Ok(())
}

/// Enforce `finish-staged` CLI flag invariants and the cold-root downgrade guard.
fn validate_finish_staged_flags(
    kind: RotationKind,
    discard_uncommitted: bool,
    env_already_matches: bool,
    env_has_root_priv: bool,
    staged_detach_requested: bool,
    detach_out: Option<&Path>,
    keep_root_online: bool,
) -> Result<()> {
    ensure!(
        !(detach_out.is_some() && keep_root_online),
        "--detach-out and --keep-root-online cannot be used together"
    );
    if kind == RotationKind::Operational {
        ensure!(
            detach_out.is_none(),
            "--detach-out is only valid for staged root rotations, not operational rotations"
        );
        ensure!(
            !keep_root_online,
            "--keep-root-online is only valid for staged root rotations, not operational rotations"
        );
        return Ok(());
    }
    if !discard_uncommitted
        && detach_out.is_none()
        && !keep_root_online
        && (!env_has_root_priv || (!env_already_matches && staged_detach_requested))
    {
        bail!(
            "Root keys were detached (cold root); pass --detach-out <NEW_COLD_FILE> to keep the \
             new root keys offline, or pass --keep-root-online to store them in .env"
        );
    }
    Ok(())
}

/// Inspect live Canton blockchain state against a staged rotation file and finish local
/// `op-cert.json`, `.env`, and `agent-control` updates (or confirm/discard an uncommitted file).
#[allow(clippy::too_many_arguments)]
async fn finish_staged_rotation(
    base_dir: &Path,
    env_file: &Path,
    op_cert_file: &Path,
    explicit_staged: Option<&Path>,
    root_keys_file: Option<&Path>,
    detach_out: Option<&Path>,
    keep_root_online: bool,
    discard_uncommitted: bool,
) -> Result<()> {
    let staged = match explicit_staged {
        Some(path) => load_staged_rotation(path, None)?,
        None => {
            let mut found = discover_staged_rotations(env_file)?;
            match found.len() {
                0 => bail!(
                    "no staged rotation file (.staged-root.<ts> or .staged-op.<ts>) found beside {}",
                    env_file.display()
                ),
                1 => found
                    .pop()
                    .ok_or_else(|| anyhow!("missing staged rotation file"))?,
                _ => {
                    let list: Vec<String> = found
                        .iter()
                        .map(|s| s.path.display().to_string())
                        .collect();
                    bail!(
                        "multiple staged rotation files found ({}); pass --staged-file <PATH>",
                        list.join(", ")
                    );
                }
            }
        }
    };
    ensure!(!staged.recovery, "{}", recovery_staged_refusal(&staged));

    let vars = crate::env::FileVars::load_if_exists(env_file)?;
    let env_already_matches = staged.env_already_matches(&vars);
    let env_has_root_priv = vars.get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY").is_some()
        && vars.get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY").is_some();
    validate_finish_staged_detached_root_combo(
        staged.kind,
        discard_uncommitted,
        env_has_root_priv,
        root_keys_file,
        detach_out,
        keep_root_online,
    )?;
    validate_finish_staged_flags(
        staged.kind,
        discard_uncommitted,
        env_already_matches,
        env_has_root_priv,
        staged.detach_requested,
        detach_out,
        keep_root_online,
    )?;

    let party_id = lookup_from_file_vars(&vars, "PARTY_AGENT")
        .ok_or_else(|| anyhow!("PARTY_AGENT is required in .env"))?;
    let grpc_url = lookup_from_file_vars(&vars, "ORDERBOOK_GRPC_URL")
        .ok_or_else(|| anyhow!("ORDERBOOK_GRPC_URL is required in .env"))?;
    let sync_id = lookup_from_file_vars(&vars, "SYNCHRONIZER_ID").unwrap_or_default();
    let network = lookup_from_file_vars(&vars, "CANTON_CHAIN")
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| {
            agent_logic::config::infer_session_network(None, &sync_id, &grpc_url).to_string()
        });

    // Case 1: `.env` already holds the staged keys (e.g. crash occurred while writing
    // `op-cert.json`, appending/uploading `rotate_agent_key` to orderbook-rpc, or right before
    // removing the staged file).
    if env_already_matches {
        ensure!(
            !discard_uncommitted,
            "Refusing --discard-uncommitted: {} already holds the staged {} keys from {}; \
             re-run without --discard-uncommitted to finish cleanup",
            env_file.display(),
            staged.kind.keys(),
            staged.path.display()
        );
        let mut current_sealed =
            load_composite_sealed_from_lookup(&|name| lookup_from_file_vars(&vars, name))?
                .ok_or_else(|| {
                    anyhow!("failed loading composite keys from {}", env_file.display())
                })?;
        let [p384_var, mldsa_var] = ROOT_PRIVATE_KEY_VARS;
        let new_root_priv_pairs = [
            (p384_var, staged.p384_priv.as_str()),
            (mldsa_var, staged.mldsa_priv.as_str()),
        ];
        let strip_root_priv_vals =
            if staged.kind == RotationKind::Root && detach_out.is_some() && env_file.exists() {
                collect_case1_strip_root_values(&vars, &new_root_priv_pairs)
            } else {
                Vec::new()
            };
        let strip_root_priv_refs: Vec<&str> =
            strip_root_priv_vals.iter().map(|v| v.as_str()).collect();
        match staged.kind {
            RotationKind::Root => {
                // When root private keys were detached from `.env`, inject the staged new root
                // private keys in memory so 4-of-4 `sign_control_rotation_entry` and op-cert
                // rebuilding have the new root PoP keys.
                if composite_needs_root_private_keys(&current_sealed) {
                    merge_root_keys_into_sealed(
                        &mut current_sealed,
                        staged.p384_priv.as_str(),
                        staged.mldsa_priv.as_str(),
                        &staged.path.display().to_string(),
                    )?;
                }
                if let Some(detach) = detach_out {
                    ensure_detach_target_ready(
                        detach,
                        env_file,
                        &new_root_priv_pairs,
                        "nothing was changed",
                    )?;
                    if env_has_root_priv && env_file.exists() {
                        split_root_keys(env_file, &strip_root_priv_refs, "nothing was changed")?;
                        ensure_env_update_reads_back(
                            env_file,
                            &[("PARTY_AGENT_ROOT_ROTATED", "1")],
                            Some(&strip_root_priv_refs),
                        )?;
                    }
                } else if keep_root_online && !env_has_root_priv {
                    ensure_env_update_reads_back(env_file, &new_root_priv_pairs, None)?;
                }
            }
            RotationKind::Operational => {
                if let Some(rkf) = root_keys_file
                    && composite_needs_root_private_keys(&current_sealed)
                {
                    merge_root_keys_file_into_sealed(&mut current_sealed, rkf)?;
                }
            }
        }
        let current_signer = agent_logic::signer::resolve_with(
            &current_sealed,
            &agent_logic::control_store::ControlEnv::default(),
        )?;

        let expected_old_from_control =
            load_linked_control_state(base_dir, &vars, &party_id, &network)?.and_then(|linked| {
                (linked.state.agent_key() != &current_signer.public_key())
                    .then(|| linked.state.agent_key().clone())
            });

        // Check existing `op-cert.json`; if missing or mismatched against `current_signer` /
        // hinted serials, always probe live Canton blockchain state and verify keys before
        // rebuilding `op-cert.json` or updating `agent-control`.
        let mut reconstructed_old_signer: Option<AgentSigner> = None;
        let existing_valid_bundle = op_cert_file
            .is_file()
            .then(|| agent_logic::signer::load_op_cert_bundle(op_cert_file).ok())
            .flatten()
            .and_then(|bundle| {
                if !op_cert_bundle_matches_signer(&bundle, &current_signer, Some(&party_id)) {
                    return None;
                }
                let (cert, _, _, _) = bundle.to_parsed().ok()?;
                if let Some((hd, hp)) = staged.hinted_serials
                    && (cert.dnd_serial < hd || cert.ptp_serial < hp)
                {
                    return None;
                }
                Some((bundle, cert.dnd_serial, cert.ptp_serial))
            });

        let (bundle, active_dnd_serial, active_ptp_serial) =
            if let Some(valid) = existing_valid_bundle {
                valid
            } else {
                let (live, old_b) = match staged.kind {
                    RotationKind::Root => {
                        let old_for_probe = reconstruct_old_signer_from_backups(
                            env_file,
                            staged.stage_ts,
                            root_keys_file,
                            expected_old_from_control.as_ref(),
                            Some(&current_signer.public_key()),
                            true,
                        )?;
                        let old_b = load_effective_old_op_cert_bundle(
                            op_cert_file,
                            staged.stage_ts,
                            &old_for_probe,
                            &party_id,
                        );
                        let (old_dnd, old_ptp) = old_b
                            .as_ref()
                            .and_then(|b| b.to_parsed().ok())
                            .map(|(c, _, _, _)| (c.dnd_serial, c.ptp_serial))
                            .unwrap_or((1, 1));
                        let (base_dnd, base_ptp) = staged
                            .hinted_serials
                            .unwrap_or((old_dnd.saturating_add(1), old_ptp));
                        let cand_probe = CandidateProbe {
                            kind: RotationKind::Root,
                            candidate_signer: &current_signer,
                            from_dnd_serial: base_dnd.saturating_sub(1).max(1),
                            base_dnd_serial: base_dnd,
                            base_ptp_serial: base_ptp,
                            old_bundle: old_b.as_ref(),
                        };
                        let live = probe_live_topology_state(
                            op_cert_file,
                            &vars,
                            &old_for_probe,
                            old_b.as_ref(),
                            Some(&cand_probe),
                        )
                        .await?;
                        reconstructed_old_signer = Some(old_for_probe);
                        (live, old_b)
                    }
                    RotationKind::Operational => {
                        ensure!(
                            current_signer.has_root_private_keys(),
                            "{} is missing or mismatched and root private keys are detached; pass \
                             --root-keys-file <PATH> to rebuild op-cert.json",
                            op_cert_file.display()
                        );
                        if let Ok(old_for_probe) = reconstruct_old_signer_from_backups(
                            env_file,
                            staged.stage_ts,
                            root_keys_file,
                            expected_old_from_control.as_ref(),
                            Some(&current_signer.public_key()),
                            true,
                        ) {
                            reconstructed_old_signer = Some(old_for_probe);
                        }
                        let probe_old_signer =
                            reconstructed_old_signer.as_ref().unwrap_or(&current_signer);
                        let old_b = load_effective_old_op_cert_bundle(
                            op_cert_file,
                            staged.stage_ts,
                            probe_old_signer,
                            &party_id,
                        )
                        .or_else(|| {
                            load_op_cert_bundle_for_root_chain(
                                op_cert_file,
                                staged.stage_ts,
                                &current_signer,
                                &party_id,
                            )
                        });
                        let (old_dnd, old_ptp) = old_b
                            .as_ref()
                            .and_then(|b| b.to_parsed().ok())
                            .map(|(c, _, _, _)| (c.dnd_serial, c.ptp_serial))
                            .unwrap_or((1, 1));
                        let (base_dnd, base_ptp) = staged
                            .hinted_serials
                            .unwrap_or((old_dnd, old_ptp.saturating_add(1)));
                        let cand_probe = CandidateProbe {
                            kind: RotationKind::Operational,
                            candidate_signer: &current_signer,
                            from_dnd_serial: base_dnd.saturating_sub(1).max(1),
                            base_dnd_serial: base_dnd,
                            base_ptp_serial: base_ptp,
                            old_bundle: old_b.as_ref(),
                        };
                        let live = probe_live_topology_state(
                            op_cert_file,
                            &vars,
                            probe_old_signer,
                            old_b.as_ref(),
                            Some(&cand_probe),
                        )
                        .await?;
                        (live, old_b)
                    }
                };

                let expected_fps = staged.fingerprints();
                let live_fps = live_fps_for_kind(staged.kind, &live);
                if live_fps != sorted_unique_fps(&expected_fps) {
                    return Err(crate::pending(format!(
                        "Live Canton blockchain {} keys at DND serial {}, PTP serial {} ({}) do \
                         not match the staged keys in {}; refusing to write op-cert.json or \
                         update agent-control",
                        staged.kind.keys(),
                        live.dnd_serial,
                        live.ptp_serial,
                        live_fps.join(", "),
                        staged.path.display()
                    )));
                }
                let (target_dnd, target_ptp) = (live.dnd_serial, live.ptp_serial);

                let _ = backup_op_cert_if_missing(op_cert_file, staged.stage_ts)?;
                let rebuilt = match staged.kind {
                    RotationKind::Root => {
                        let old_s = reconstructed_old_signer
                            .as_ref()
                            .ok_or_else(|| anyhow!("missing reconstructed old signer"))?;
                        build_candidate_op_cert_bundle(
                            RotationKind::Root,
                            &network,
                            &party_id,
                            target_dnd.saturating_sub(1).max(1),
                            target_dnd,
                            target_ptp,
                            old_b.as_ref(),
                            old_s,
                            &current_signer,
                        )?
                    }
                    RotationKind::Operational => {
                        let root_chain_bundle = old_b.or_else(|| {
                            load_op_cert_bundle_for_root_chain(
                                op_cert_file,
                                staged.stage_ts,
                                &current_signer,
                                &party_id,
                            )
                        });
                        build_candidate_op_cert_bundle(
                            RotationKind::Operational,
                            &network,
                            &party_id,
                            target_dnd,
                            target_dnd,
                            target_ptp,
                            root_chain_bundle.as_ref(),
                            &current_signer,
                            &current_signer,
                        )?
                    }
                };
                save_op_cert_bundle(op_cert_file, &rebuilt)?;
                (rebuilt, target_dnd, target_ptp)
            };

        let env_backup = if staged.kind == RotationKind::Root {
            persist_case1_root_keys(
                env_file,
                env_has_root_priv,
                detach_out,
                keep_root_online,
                &new_root_priv_pairs,
                &strip_root_priv_refs,
            )?
        } else {
            None
        };

        let active_serial = match staged.kind {
            RotationKind::Root => active_dnd_serial,
            RotationKind::Operational => active_ptp_serial,
        };
        let old_for_control: Option<AgentSigner> = match control_rotation_plan(
            base_dir,
            &vars,
            &party_id,
            &network,
            current_signer.public_key(),
            active_serial,
        )? {
            ControlRotationPlan::NeedsAppend {
                expected_old_agent_key,
                ..
            } => {
                let candidate_old = match reconstructed_old_signer.take() {
                    Some(s)
                        if s.public_key() == *expected_old_agent_key
                            && s.has_root_private_keys() =>
                    {
                        s
                    }
                    _ => reconstruct_old_signer_from_backups(
                        env_file,
                        staged.stage_ts,
                        root_keys_file,
                        Some(&expected_old_agent_key),
                        None,
                        true,
                    )?,
                };
                ensure!(
                    candidate_old.public_key() == *expected_old_agent_key,
                    "reconstructed previous signer does not match agent-control log key"
                );
                Some(candidate_old)
            }
            ControlRotationPlan::AlreadyAppendedLocally { .. } | ControlRotationPlan::Unlinked => {
                None
            }
        };

        maybe_append_control_rotation(
            base_dir,
            env_file,
            &vars,
            &party_id,
            &network,
            &grpc_url,
            EntryCosigner::Old(old_for_control.as_ref()),
            &current_signer,
            current_sealed,
            bundle,
            active_serial,
        )
        .await?;
        if staged.kind == RotationKind::Root {
            if let Some(detach) = detach_out {
                ensure_reads_back(detach, &new_root_priv_pairs)?;
            } else if keep_root_online && !env_has_root_priv {
                ensure_env_reads_back(env_file, &new_root_priv_pairs)?;
            }
        }
        let removed = std::fs::remove_file(&staged.path);
        println!(
            "Staged {} rotation was already in {}; op-cert.json and control state verified and cleanup completed. \
             Restart running agent daemon to load the new .env keys.",
            staged.kind.keys(),
            env_file.display()
        );
        for note in rotation_done_notes(None, env_backup.as_deref(), &staged.path, removed) {
            println!("{note}");
        }
        let env_now_has_root_priv = (env_has_root_priv && detach_out.is_none())
            || (staged.kind == RotationKind::Root && keep_root_online);
        if !env_now_has_root_priv || detach_out.is_some() {
            let mut keep: Vec<&Path> = vec![staged.path.as_path()];
            if let Some(detach) = detach_out {
                keep.push(detach);
            }
            print_root_key_leftovers(
                &mut std::io::stdout(),
                &root_key_leftovers(env_file, &keep),
            );
        }
        return Ok(());
    }

    // Case 2: `.env` still holds previous (or partially written) keys — query live Canton
    // blockchain state using unguarded signers!
    let (old_signer, vars) = match load_composite_signer_unguarded(env_file, root_keys_file) {
        Ok(pair) => pair,
        Err(load_err) => {
            let expected_old_from_control =
                load_linked_control_state(base_dir, &vars, &party_id, &network)?
                    .map(|linked| linked.state.agent_key().clone());
            let recovered_old = reconstruct_old_signer_from_backups(
                env_file,
                staged.stage_ts,
                root_keys_file,
                expected_old_from_control.as_ref(),
                None,
                !discard_uncommitted,
            )
            .map_err(|_| load_err)?;
            (recovered_old, vars)
        }
    };
    ensure!(
        old_signer.has_root_private_keys() || discard_uncommitted,
        "previous root private keys are required to finalize {}; pass --root-keys-file <PATH>",
        staged.path.display()
    );
    let old_bundle =
        load_effective_old_op_cert_bundle(op_cert_file, staged.stage_ts, &old_signer, &party_id);
    let (old_dnd, old_ptp) = old_bundle
        .as_ref()
        .and_then(|b| b.to_parsed().ok())
        .map(|(c, _, _, _)| (c.dnd_serial, c.ptp_serial))
        .unwrap_or((1, 1));
    let (base_dnd, base_ptp) = staged.hinted_serials.unwrap_or_else(|| match staged.kind {
        RotationKind::Root => (old_dnd.saturating_add(1), old_ptp),
        RotationKind::Operational => (old_dnd, old_ptp.saturating_add(1)),
    });
    let candidate_pair = if old_signer.has_root_private_keys() {
        Some(staged.build_candidate_signer(&vars, env_file, &old_signer)?)
    } else {
        None
    };

    let current_fps = match staged.kind {
        RotationKind::Root => {
            let (r_p384, r_mldsa) = old_signer
                .root_public_keys()
                .ok_or_else(|| anyhow!("missing old root public keys"))?;
            [r_p384.canton_fingerprint(), r_mldsa.canton_fingerprint()]
        }
        RotationKind::Operational => {
            let (o_p384, o_mldsa) = old_signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing old operational public keys"))?;
            [o_p384.canton_fingerprint(), o_mldsa.canton_fingerprint()]
        }
    };
    let staged_fps = staged.fingerprints();

    let cand_probe = candidate_pair
        .as_ref()
        .map(|(_, candidate_signer)| CandidateProbe {
            kind: staged.kind,
            candidate_signer,
            from_dnd_serial: base_dnd.saturating_sub(1).max(1),
            base_dnd_serial: base_dnd,
            base_ptp_serial: base_ptp,
            old_bundle: old_bundle.as_ref(),
        });

    // If the staged file is younger than 180s, wait up to the remaining 180s window for slow
    // Canton topology propagation; if >= 180s old, retry transient RPC errors up to 60s but stop
    // on the first authoritative on-chain read.
    let age = staged.age_secs();
    let total_wait_secs = ROTATION_TOTAL_WAIT_TIMEOUT.as_secs();
    let outcome = if age < total_wait_secs {
        let remaining = std::time::Duration::from_secs(total_wait_secs.saturating_sub(age));
        println!(
            "Checking live Canton blockchain state for {} (staged {}s ago; waiting up to {}s if still propagating)...",
            staged.path.display(),
            age,
            remaining.as_secs()
        );
        await_rotation_on_chain_with(
            staged.kind,
            &current_fps,
            &staged_fps,
            tokio::time::Instant::now(),
            remaining,
            ROTATION_POLL_INTERVAL,
            1,
            || {
                probe_live_topology_state(
                    op_cert_file,
                    &vars,
                    &old_signer,
                    old_bundle.as_ref(),
                    cand_probe.as_ref(),
                )
            },
        )
        .await
    } else {
        println!(
            "Checking live Canton blockchain state for {} (staged {}s ago)...",
            staged.path.display(),
            age
        );
        let probe_started = tokio::time::Instant::now();
        let probe_budget = std::time::Duration::from_secs(60);
        let mut last_err: Option<String> = None;
        let mut attempts = 0usize;
        let mut resolved = None;
        while attempts < MIN_ROTATION_REFETCH_ATTEMPTS || probe_started.elapsed() < probe_budget {
            if attempts > 0 {
                tokio::time::sleep(ROTATION_POLL_INTERVAL).await;
            }
            attempts = attempts.saturating_add(1);
            match probe_live_topology_state(
                op_cert_file,
                &vars,
                &old_signer,
                old_bundle.as_ref(),
                cand_probe.as_ref(),
            )
            .await
            {
                Ok(live) => {
                    resolved = Some(classify_onchain_rotation_state(
                        staged.kind,
                        &live,
                        &current_fps,
                        &staged_fps,
                    ));
                    break;
                }
                Err(e) => {
                    let stop_retired =
                        cand_probe.is_none() && is_retired_serial_session_err(&e);
                    last_err = Some(format!("{e:#}"));
                    if stop_retired {
                        break;
                    }
                }
            }
        }
        match resolved {
            Some(OnChainRotationState::CommittedStaged {
                dnd_serial,
                ptp_serial,
            }) => OnChainWaitOutcome::Committed {
                dnd_serial,
                ptp_serial,
            },
            Some(OnChainRotationState::DivergedOther {
                dnd_serial,
                ptp_serial,
                live_fps,
            }) => OnChainWaitOutcome::Diverged {
                dnd_serial,
                ptp_serial,
                live_fps,
            },
            Some(OnChainRotationState::StillCurrent {
                dnd_serial,
                ptp_serial,
            }) => OnChainWaitOutcome::StillPending {
                last_state: Some((dnd_serial, ptp_serial)),
                last_error: None,
                attempts,
            },
            None => OnChainWaitOutcome::StillPending {
                last_state: None,
                last_error: last_err,
                attempts,
            },
        }
    };
    let had_cand_probe = cand_probe.is_some();

    match outcome {
        OnChainWaitOutcome::Committed {
            dnd_serial,
            ptp_serial,
        } => {
            if discard_uncommitted {
                let hint = format_finish_staged_hint(&staged, !env_has_root_priv);
                bail!(
                    "Live Canton blockchain confirmed staged {} keys in {} are LIVE (DND serial \
                     {dnd_serial}, PTP serial {ptp_serial}); refusing --discard-uncommitted. \
                     Finalize the rotation by running:\n  {hint}",
                    staged.kind.keys(),
                    staged.path.display(),
                );
            }
            let (candidate_sealed, candidate_signer) = candidate_pair.ok_or_else(|| {
                anyhow!(
                    "previous root private keys are required to finalize {}; pass --root-keys-file <PATH>",
                    staged.path.display()
                )
            })?;
            println!(
                "Confirmed on Canton blockchain: staged {} keys in {} are LIVE (DND serial \
                 {dnd_serial}, PTP serial {ptp_serial}) — updating op-cert.json, .env, and agent-control...",
                staged.kind.keys(),
                staged.path.display()
            );
            let op_cert_backup = backup_op_cert_if_missing(op_cert_file, staged.stage_ts)?;
            match staged.kind {
                RotationKind::Operational => {
                    let new_op_pairs = [
                        ("PARTY_AGENT_OP_P384_PRIVATE_KEY", staged.p384_priv.as_str()),
                        ("PARTY_AGENT_OP_P384_PUBLIC_KEY", staged.p384_pub.as_str()),
                        (
                            "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
                            staged.mldsa_priv.as_str(),
                        ),
                        (
                            "PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY",
                            staged.mldsa_pub.as_str(),
                        ),
                    ];
                    ensure_env_update_reads_back(env_file, &new_op_pairs, None)?;
                    finalize_operational_rotation(
                        base_dir,
                        env_file,
                        op_cert_file,
                        &vars,
                        &party_id,
                        &network,
                        &grpc_url,
                        &old_signer,
                        &candidate_signer,
                        candidate_sealed,
                        EntryCosigner::Old(Some(&old_signer)),
                        old_bundle.as_ref(),
                        &new_op_pairs,
                        &staged.path,
                        op_cert_backup.as_deref(),
                        dnd_serial,
                        ptp_serial,
                    )
                    .await
                }
                RotationKind::Root => {
                    let [p384_var, mldsa_var] = ROOT_PRIVATE_KEY_VARS;
                    let old_root_values: Vec<&str> = ROOT_PRIVATE_KEY_VARS
                        .iter()
                        .filter_map(|key| vars.get(key))
                        .collect();
                    if detach_out.is_some() && env_file.exists() {
                        split_root_keys(env_file, &old_root_values, "nothing was changed")?;
                    }
                    let new_root_private = [
                        (p384_var, staged.p384_priv.as_str()),
                        (mldsa_var, staged.mldsa_priv.as_str()),
                    ];
                    let [p384_private, mldsa_private] = new_root_private;
                    let p384_public =
                        ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", staged.p384_pub.as_str());
                    let mldsa_public = (
                        "PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY",
                        staged.mldsa_pub.as_str(),
                    );
                    let rotated = ("PARTY_AGENT_ROOT_ROTATED", "1");
                    let env_updates: Vec<(&str, &str)> = if detach_out.is_some() {
                        vec![rotated, p384_public, mldsa_public]
                    } else {
                        vec![
                            rotated,
                            p384_public,
                            mldsa_public,
                            p384_private,
                            mldsa_private,
                        ]
                    };
                    ensure_env_update_reads_back(
                        env_file,
                        &env_updates,
                        detach_out.is_some().then_some(old_root_values.as_slice()),
                    )?;
                    if let Some(detach) = detach_out {
                        ensure_detach_target_ready(
                            detach,
                            env_file,
                            &new_root_private,
                            "nothing was changed",
                        )?;
                    }
                    finalize_root_rotation(
                        base_dir,
                        env_file,
                        op_cert_file,
                        &vars,
                        &party_id,
                        &network,
                        &grpc_url,
                        &old_signer,
                        &candidate_signer,
                        candidate_sealed,
                        old_bundle.as_ref(),
                        dnd_serial.saturating_sub(1).max(1),
                        dnd_serial,
                        ptp_serial,
                        &new_root_private,
                        &env_updates,
                        &old_root_values,
                        detach_out,
                        &staged.path,
                        op_cert_backup.as_deref(),
                    )
                    .await
                }
            }
        }
        OnChainWaitOutcome::Diverged {
            dnd_serial,
            ptp_serial,
            live_fps,
        } => Err(crate::pending(format!(
            "Live Canton blockchain {} keys at DND serial {dnd_serial}, PTP serial {ptp_serial} \
             ({}) match neither .env nor {}; left all files untouched",
            staged.kind.keys(),
            live_fps.join(", "),
            staged.path.display()
        ))),
        OnChainWaitOutcome::StillPending {
            last_state: Some((dnd_serial, ptp_serial)),
            ..
        } => {
            let current_age = staged.age_secs();
            if discard_uncommitted {
                if current_age < total_wait_secs {
                    return Err(crate::pending(format!(
                        "Refusing --discard-uncommitted while {} is only {current_age}s old \
                         (< {total_wait_secs}s): Canton may still be propagating the transaction",
                        staged.path.display()
                    )));
                }
                std::fs::remove_file(&staged.path).with_context(|| {
                    format!("failed removing uncommitted {}", staged.path.display())
                })?;
                println!(
                    "Live Canton blockchain confirmed {} keys remained at DND serial {dnd_serial}, \
                     PTP serial {ptp_serial} ({current_age}s elapsed); removed uncommitted staged file {}.",
                    staged.kind.keys(),
                    staged.path.display()
                );
                Ok(())
            } else {
                Err(crate::pending(format!(
                    "Live Canton blockchain is still at DND serial {dnd_serial}, PTP serial \
                     {ptp_serial} with the current .env keys; staged {} keys in {} are NOT active \
                     on-chain. Re-run `cloud-agent key rotate-{}` to retry with those staged keys, \
                     or run `cloud-agent key finish-staged --discard-uncommitted` (after 180s) to \
                     delete the unused staged file",
                    staged.kind.keys(),
                    staged.path.display(),
                    if staged.kind == RotationKind::Root {
                        "root"
                    } else {
                        "operational"
                    }
                )))
            }
        }
        OnChainWaitOutcome::StillPending {
            last_state: None,
            last_error,
            attempts,
        } => {
            if discard_uncommitted
                && !had_cand_probe
                && last_error
                    .as_deref()
                    .is_some_and(|m| m.contains("retired topology serial"))
            {
                let hint = format_finish_staged_hint(&staged, !env_has_root_priv);
                return Err(anyhow!(
                    "OpenSession rejected the previous keys as retired on-chain while running \
                     --discard-uncommitted without --root-keys-file ({}); the staged {} rotation \
                     may have committed on Canton. Re-run with --root-keys-file to verify or \
                     finalize:\n  {hint}",
                    last_error.unwrap_or_default(),
                    staged.kind.keys(),
                ));
            }
            Err(crate::pending(format!(
                "Could not reach live Canton blockchain state after {attempts} attempt(s) ({}); \
                 kept {} untouched — retry `cloud-agent key finish-staged` once connectivity recovers",
                last_error.unwrap_or_else(|| "unknown error".to_string()),
                staged.path.display()
            )))
        }
    }
}

/// Dispatch `cloud-agent hosting <subcommand>`.
pub async fn run_hosting_command(
    base_dir: &Path,
    env_file: Option<&Path>,
    cmd: HostingCommands,
) -> Result<()> {
    let env_file = env_file
        .map(PathBuf::from)
        .unwrap_or_else(|| base_dir.join(".env"));
    // One op-cert.json per command: the session loads, the copy and the rewrite use it.
    let op_cert_file = process_op_cert_path(base_dir)?;
    match cmd {
        HostingCommands::Status => {
            let (signer, vars) = load_composite_signer_from_env_file(&env_file, None)?;
            let (_party_id, _net, _grpc_url, mut client) =
                connect_topology_client(&op_cert_file, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            println!("Party ID:               {}", state.party_id);
            println!("Synchronizer ID:        {}", state.synchronizer_id);
            println!("Silvana Participant:    {}", state.silvana_participant_uid);
            println!(
                "DND Serial:             {} (threshold={})",
                state.dnd_serial, state.root_threshold
            );
            println!(
                "PTP Serial:             {} (confirmation_threshold={})",
                state.ptp_serial, state.confirmation_threshold
            );
            println!("Hosts ({}):", state.hosts.len());
            for h in &state.hosts {
                println!(
                    "  - {}  permission={}  state={}",
                    h.participant_uid,
                    proto_perm_str(h.permission),
                    h.state
                );
            }
            if !state.pending_proposals.is_empty() {
                println!("Pending proposals ({}):", state.pending_proposals.len());
                for p in &state.pending_proposals {
                    println!("  - serial={} hash={}", p.serial, hex::encode(&p.tx_hash));
                }
            }
            Ok(())
        }
        HostingCommands::Add {
            participant_uid,
            permission,
            out_dir,
            root_keys_file,
            required_package_ids,
        } => {
            let participant_uid = normalize_participant_uid_arg(&participant_uid);
            let (signer, vars) =
                load_composite_signer_from_env_file(&env_file, root_keys_file.as_deref())?;
            ensure!(
                signer.has_root_private_keys(),
                "root private keys are required for hosting add; pass --root-keys-file <PATH>"
            );
            let (party_id, _net, _grpc_url, mut client) =
                connect_topology_client(&op_cert_file, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            ensure_no_conflicting_hosting_state(&state, None, "add")?;
            let current = current_ptp(&state)?;
            let is_confirm = permission == "confirm";
            let proto_perm = if is_confirm {
                HostingPermission::Confirmation as i32
            } else {
                HostingPermission::Observation as i32
            };
            let expected_hosts = hosts_after_add(
                &current.hosts,
                ExpectedHost {
                    participant_uid: participant_uid.clone(),
                    permission: canton_perm_i32(proto_perm),
                    onboarding: is_confirm,
                },
            )?;
            let target_host = HostingTarget {
                participant_uid: participant_uid.clone(),
                permission: proto_perm,
                state: if is_confirm {
                    HostingParticipantState::Onboarding as i32
                } else {
                    HostingParticipantState::Active as i32
                },
            };
            let prep = client
                .prepare_hosting_update(
                    HostingUpdateKind::AddHost,
                    Some(target_host),
                    state.confirmation_threshold,
                    is_confirm,
                )
                .await?;
            let tx = prep
                .topology_transaction
                .ok_or_else(|| anyhow!("PrepareHostingUpdate returned no topology transaction"))?;
            let (op_p384, op_mldsa) = signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing composite operational keys"))?;
            ensure_next_serial(
                "PartyToParticipant",
                state.ptp_serial,
                (prep.current_serial, prep.next_serial),
            )?;
            let op_keys = [op_p384.clone(), op_mldsa.clone()];
            let summary = verify_hosting_update_tx(
                &tx.serialized_tx,
                &tx.tx_hash,
                &party_id,
                prep.next_serial,
                &op_keys,
                &expected_hosts,
                current.confirmation_threshold,
            )?;
            confirm_ptp_change(
                &Terminal,
                &mut std::io::stdout(),
                &current,
                &summary,
                &op_keys,
                false,
            )
            .await?;

            let sigs = signer.sign_topology_tx_hash(&tx.tx_hash, true, false)?;
            let expected_effect = ExpectedHostingEffect::AddHost {
                participant_uid: participant_uid.clone(),
                permission: proto_perm,
                confirmation_threshold: state.confirmation_threshold,
            };
            let resp = submit_hosting_with_onchain_recovery(
                &op_cert_file,
                &vars,
                &signer,
                &mut client,
                true,
                prep.next_serial,
                &tx.tx_hash,
                &expected_effect,
                tx.serialized_tx,
                sigs,
                prep.begin_offset_exclusive,
            )
            .await?;
            ensure!(resp.success, "SubmitHostingProposal failed: {}", resp.message);

            let bundle_dir = out_dir
                .unwrap_or_else(|| base_dir.join(format!("hosting-bundle-s{}", resp.serial)));
            let other_hosts: Vec<PinnedHost> = state
                .hosts
                .iter()
                .map(|h| PinnedHost {
                    uid: normalize_participant_uid_arg(&h.participant_uid),
                    permission: proto_perm_str(h.permission).to_string(),
                })
                .collect();
            write_hosting_bundle(
                &bundle_dir,
                &HostingBundleParams {
                    party_id,
                    decentralized_ns_owners: state.root_owner_fingerprints,
                    synchronizer_id: state.synchronizer_id,
                    serial: resp.serial,
                    proposal_tx_hash_hex: hex::encode(&resp.tx_hash),
                    target_participant_uid: participant_uid.clone(),
                    target_permission: proto_perm_str(proto_perm).to_string(),
                    target_onboarding_flag: is_confirm,
                    confirmation_threshold: state.confirmation_threshold,
                    other_hosts,
                    operational_key_fingerprints: vec![
                        op_p384.canton_fingerprint(),
                        op_mldsa.canton_fingerprint(),
                    ],
                    required_package_ids,
                    acs_snapshot_sha256: String::new(),
                },
            )?;
            let saved_begin_offset = recovered_begin_offset_exclusive(
                prep.begin_offset_exclusive,
                resp.begin_offset_exclusive,
            );
            if is_confirm && saved_begin_offset > 0 {
                save_pending_hosting_offset(
                    base_dir,
                    PendingHostingOffset {
                        participant_uid: participant_uid.clone(),
                        serial: resp.serial,
                        begin_offset_exclusive: saved_begin_offset,
                    },
                )?;
            }
            println!(
                "Hosting proposal submitted (serial={}, tx_hash={}, pre_activation_begin_offset={}).\nAuditable bundle written to {}",
                resp.serial,
                hex::encode(&resp.tx_hash),
                saved_begin_offset,
                bundle_dir.display()
            );
            Ok(())
        }
        HostingCommands::ExportAcs {
            participant_uid,
            out_dir,
            begin_offset_exclusive,
        } => {
            let participant_uid = normalize_participant_uid_arg(&participant_uid);
            let (signer, vars) = load_composite_signer_from_env_file(&env_file, None)?;
            let (_party_id, _net, _grpc_url, mut client) =
                connect_topology_client(&op_cert_file, &vars, &signer).await?;
            let offset = match begin_offset_exclusive {
                Some(o) => {
                    ensure!(
                        o > 0,
                        "--begin-offset-exclusive must be > 0 (Canton requires the pre-activation ledger offset)"
                    );
                    o
                }
                None => load_pending_hosting_offset(base_dir, &participant_uid)?
                    .begin_offset_exclusive,
            };
            let resp = client.export_hosting_acs(&participant_uid, offset).await?;
            let actual_sha = hex::encode(Sha256::digest(&resp.acs_snapshot_gzip));
            ensure!(
                resp.sha256_hex.is_empty() || resp.sha256_hex == actual_sha,
                "exported ACS SHA-256 mismatch (server={}, computed={actual_sha})",
                resp.sha256_hex
            );
            std::fs::create_dir_all(&out_dir)?;
            let acs_path = out_dir.join("acs-snapshot.gz");
            write_file_mode_0600(&acs_path, &resp.acs_snapshot_gzip)?;
            if out_dir.join("join-hosting.ts").is_file() {
                update_acs_snapshot_sha256(&out_dir, &actual_sha)?;
            }
            println!(
                "Exported ACS snapshot ({} bytes, sha256={actual_sha}) to {}",
                resp.acs_snapshot_gzip.len(),
                acs_path.display()
            );
            Ok(())
        }
        HostingCommands::SetThreshold {
            confirmation_threshold,
            root_keys_file,
        } => {
            let (signer, vars) =
                load_composite_signer_from_env_file(&env_file, root_keys_file.as_deref())?;
            ensure!(
                signer.has_root_private_keys(),
                "root private keys are required; pass --root-keys-file <PATH>"
            );
            let (party_id, _net, _grpc_url, mut client) =
                connect_topology_client(&op_cert_file, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            ensure_no_conflicting_hosting_state(&state, None, "set-threshold")?;
            let current = current_ptp(&state)?;
            let prep = client
                .prepare_hosting_update(
                    HostingUpdateKind::SetThreshold,
                    None,
                    confirmation_threshold,
                    false,
                )
                .await?;
            let tx = prep
                .topology_transaction
                .ok_or_else(|| anyhow!("PrepareHostingUpdate returned no topology transaction"))?;
            let (op_p384, op_mldsa) = signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing composite operational keys"))?;
            ensure_next_serial(
                "PartyToParticipant",
                state.ptp_serial,
                (prep.current_serial, prep.next_serial),
            )?;
            let op_keys = [op_p384, op_mldsa];
            let summary = verify_hosting_update_tx(
                &tx.serialized_tx,
                &tx.tx_hash,
                &party_id,
                prep.next_serial,
                &op_keys,
                &current.hosts,
                confirmation_threshold,
            )?;
            confirm_ptp_change(
                &Terminal,
                &mut std::io::stdout(),
                &current,
                &summary,
                &op_keys,
                false,
            )
            .await?;
            let sigs = signer.sign_topology_tx_hash(&tx.tx_hash, true, false)?;
            let expected_effect = ExpectedHostingEffect::SetThreshold {
                confirmation_threshold,
            };
            let resp = submit_hosting_with_onchain_recovery(
                &op_cert_file,
                &vars,
                &signer,
                &mut client,
                false,
                prep.next_serial,
                &tx.tx_hash,
                &expected_effect,
                tx.serialized_tx,
                sigs,
                prep.begin_offset_exclusive,
            )
            .await?;
            ensure!(resp.success, "SubmitHostingProposal failed: {}", resp.message);
            println!(
                "Confirmation threshold updated to {confirmation_threshold} (serial={}, effective={}).",
                resp.serial, resp.effective
            );
            Ok(())
        }
        HostingCommands::Remove {
            participant_uid,
            confirmation_threshold,
            root_keys_file,
        } => {
            let participant_uid = normalize_participant_uid_arg(&participant_uid);
            let (signer, vars) =
                load_composite_signer_from_env_file(&env_file, root_keys_file.as_deref())?;
            ensure!(
                signer.has_root_private_keys(),
                "root private keys are required; pass --root-keys-file <PATH>"
            );
            let (party_id, _net, _grpc_url, mut client) =
                connect_topology_client(&op_cert_file, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            ensure_no_conflicting_hosting_state(&state, Some(&participant_uid), "remove")?;
            let current = current_ptp(&state)?;
            let remaining = hosts_after_remove(&current.hosts, &participant_uid)?;
            let remaining_confirmers = u32::try_from(
                remaining.iter().filter(|h| h.permission == 2).count(),
            )
            .unwrap_or(1)
            .max(1);
            let new_threshold = confirmation_threshold
                .unwrap_or(state.confirmation_threshold.min(remaining_confirmers));
            let prep = client
                .prepare_hosting_update(
                    HostingUpdateKind::RemoveHost,
                    Some(HostingTarget {
                        participant_uid: participant_uid.clone(),
                        permission: HostingPermission::Unspecified as i32,
                        state: HostingParticipantState::Unspecified as i32,
                    }),
                    new_threshold,
                    false,
                )
                .await?;
            let tx = prep
                .topology_transaction
                .ok_or_else(|| anyhow!("PrepareHostingUpdate returned no topology transaction"))?;
            let (op_p384, op_mldsa) = signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing composite operational keys"))?;
            ensure_next_serial(
                "PartyToParticipant",
                state.ptp_serial,
                (prep.current_serial, prep.next_serial),
            )?;
            let op_keys = [op_p384, op_mldsa];
            let summary = verify_hosting_update_tx(
                &tx.serialized_tx,
                &tx.tx_hash,
                &party_id,
                prep.next_serial,
                &op_keys,
                &remaining,
                new_threshold,
            )?;
            confirm_ptp_change(
                &Terminal,
                &mut std::io::stdout(),
                &current,
                &summary,
                &op_keys,
                false,
            )
            .await?;
            let sigs = signer.sign_topology_tx_hash(&tx.tx_hash, true, false)?;
            let expected_effect = ExpectedHostingEffect::RemoveHost {
                participant_uid: participant_uid.clone(),
                confirmation_threshold: new_threshold,
            };
            let resp = submit_hosting_with_onchain_recovery(
                &op_cert_file,
                &vars,
                &signer,
                &mut client,
                false,
                prep.next_serial,
                &tx.tx_hash,
                &expected_effect,
                tx.serialized_tx,
                sigs,
                prep.begin_offset_exclusive,
            )
            .await?;
            ensure!(resp.success, "SubmitHostingProposal failed: {}", resp.message);
            println!(
                "Removed host {participant_uid} unilaterally (serial={}, threshold={new_threshold}).",
                resp.serial
            );
            Ok(())
        }
        HostingCommands::GenerateScript {
            serial,
            participant_uid,
            permission,
            onboarding,
            confirmation_threshold,
            out_dir,
            required_package_ids,
        } => {
            let (signer, vars) = load_composite_signer_from_env_file(&env_file, None)?;
            let (_party_id, _net, _grpc_url, mut client) =
                connect_topology_client(&op_cert_file, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            let (op_p384, op_mldsa) = signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing composite operational keys"))?;
            let params = build_generate_script_bundle_params(
                &state,
                serial,
                &participant_uid,
                &permission,
                onboarding,
                confirmation_threshold,
                &[op_p384, op_mldsa],
                required_package_ids,
            )?;
            write_hosting_bundle(&out_dir, &params)?;
            println!(
                "Regenerated auditable bundle for serial {serial} at {}",
                out_dir.display()
            );
            Ok(())
        }
    }
}

mod recover;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::control::prompt::Scripted;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            static NEXT: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().subsec_nanos();
            let path = std::env::temp_dir().join(format!(
                "silvana-composite-{tag}-{}-{n}-{nanos}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn names(&self) -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(&self.0)
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    fn host(uid: &str, permission: i32, onboarding: bool) -> ExpectedHost {
        ExpectedHost { participant_uid: uid.to_string(), permission, onboarding }
    }

    fn summary(serial: u32, threshold: u32, hosts: Vec<ExpectedHost>) -> PartyToParticipantSummary {
        PartyToParticipantSummary {
            party: "comp-agent::1220abcd".to_string(),
            serial,
            confirmation_threshold: threshold,
            hosts,
        }
    }

    /// Stand-in operational keys: the change only shows their fingerprints.
    fn op_keys() -> [PartyPublicKey; 2] {
        [PartyPublicKey::Ed25519(test_keys::dummy::<32>("op_p384")), PartyPublicKey::Ed25519(test_keys::dummy::<32>("op_mldsa"))]
    }

    #[test]
    fn strip_env_keys_drops_every_form_of_the_keys_and_keeps_longer_names() {
        let text = "\u{feff}PARTY_AGENT_ROOT_P384_PRIVATE_KEY=live-p384-secret\n\
                    A=1\n\
                    \x20 export PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY = live-mldsa-secret\n\
                    # PARTY_AGENT_ROOT_P384_PRIVATE_KEY=old\n\
                    # # PARTY_AGENT_ROOT_P384_PRIVATE_KEY=older\n\
                    #\tPARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=tabbed\n\
                    export\u{a0}PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=nbsp\n\
                    PARTY_AGENT_ROOT_P384_PRIVATE_KEY_NOTE=keep\n\
                    PARTY_AGENT_ROOT_P384_PUBLIC_KEY=pub\n\
                    exportPARTY_AGENT_ROOT_P384_PRIVATE_KEY=other\n\
                    # a comment\n";
        let out = strip_env_keys(text, &ROOT_PRIVATE_KEY_VARS);
        assert_eq!(
            out.as_str(),
            "A=1\nPARTY_AGENT_ROOT_P384_PRIVATE_KEY_NOTE=keep\nPARTY_AGENT_ROOT_P384_PUBLIC_KEY=pub\n\
             exportPARTY_AGENT_ROOT_P384_PRIVATE_KEY=other\n# a comment\n"
        );
        let values = ["live-p384-secret", "live-mldsa-secret"];
        ensure_no_root_private_key(&out, &values).unwrap();
        let err = ensure_no_root_private_key(text, &values).unwrap_err();
        assert!(err.to_string().contains("a line still sets a root private key"), "{err}");
        let err = ensure_no_root_private_key("A=1\nNOTE=live-p384-secret\n", &values).unwrap_err();
        assert!(
            err.to_string().contains("line 2 still holds a root private key value"),
            "{err}"
        );
        let err = ensure_no_root_private_key("X=live-mldsa-secret\nY=live-p384-secret\n", &values)
            .unwrap_err();
        assert!(err.to_string().contains("lines 1, 2 still hold"), "{err}");
    }

    #[test]
    fn detach_moves_root_keys_to_a_new_private_file_and_lists_old_copies() {
        let dir = TempDir::new("detach");
        let env = dir.0.join(".env");
        std::fs::write(
            &env,
            "PARTY_AGENT_KEY_SPEC=composite\n\
             PARTY_AGENT_ROOT_P384_PRIVATE_KEY=root-p384-secret\n\
             export PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=root-mldsa-secret\n\
             PARTY_AGENT_ROOT_P384_PUBLIC_KEY=pub1\n",
        )
        .unwrap();
        let old_backup = dir.0.join(".env.bak.1");
        let old_body = "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=older\n";
        std::fs::write(&old_backup, old_body).unwrap();
        std::fs::write(dir.0.join(".env.bak.2"), "PARTY_AGENT_ROOT_P384_PUBLIC_KEY=pub0\n").unwrap();
        let old_temp = dir.0.join("..env.77.0.tmp");
        std::fs::write(&old_temp, "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=t\n").unwrap();
        std::fs::write(dir.0.join("other.env"), "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=elsewhere\n").unwrap();
        let out = dir.0.join("cold").join("root.env");

        let leftovers = detach_root_keys(&env, &out).unwrap();

        assert_eq!(
            leftovers,
            vec![Leftover::Holds(old_temp), Leftover::Holds(old_backup.clone())]
        );
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            format!(
                "{COLD_KEY_FILE_HEADER}PARTY_AGENT_ROOT_P384_PRIVATE_KEY=root-p384-secret\n\
                 export PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=root-mldsa-secret\n"
            )
        );
        let left = std::fs::read_to_string(&env).unwrap();
        assert_eq!(left, "PARTY_AGENT_KEY_SPEC=composite\nPARTY_AGENT_ROOT_P384_PUBLIC_KEY=pub1\n");
        assert_eq!(std::fs::read_to_string(&old_backup).unwrap(), old_body);
        assert_eq!(
            dir.names(),
            vec!["..env.77.0.tmp", ".env", ".env.bak.1", ".env.bak.2", "cold", "other.env"]
        );
        assert_eq!(std::fs::read_dir(dir.0.join("cold")).unwrap().count(), 1);
        #[cfg(unix)]
        {
            assert_eq!(mode(&out), 0o600);
            assert_eq!(mode(&env), 0o600);
            assert_eq!(mode(&dir.0.join("cold")), 0o700);
        }

        let err = detach_root_keys(&env, &dir.0.join("cold").join("again.env")).unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
        assert!(!dir.0.join("cold").join("again.env").exists());
        let refill = "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=a\nPARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=b\n";
        std::fs::write(&env, refill).unwrap();
        let err = detach_root_keys(&env, &out).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        let err = detach_root_keys(&env, &env).unwrap_err();
        assert!(err.to_string().contains("itself"), "{err}");
        assert_eq!(std::fs::read_to_string(&env).unwrap(), refill);
    }

    #[cfg(unix)]
    #[test]
    fn detach_refuses_a_hard_linked_env_file() {
        let dir = TempDir::new("detach-hard-link");
        let env = dir.0.join(".env");
        let body = "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=link-p384-secret\n\
                    PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=link-mldsa-secret\n";
        std::fs::write(&env, body).unwrap();
        std::fs::hard_link(&env, dir.0.join("copy.env")).unwrap();
        let out = dir.0.join("cold").join("root.env");
        let err = format!("{:#}", detach_root_keys(&env, &out).unwrap_err());
        assert!(err.contains("has 2 hard links"), "{err}");
        assert!(err.contains("delete the other links or move them to cold storage"), "{err}");
        assert!(err.contains("a copy keeps the keys"), "{err}");
        assert!(err.contains("nothing was changed"), "{err}");
        assert_eq!(std::fs::read_to_string(&env).unwrap(), body);
        assert_eq!(dir.names(), vec![".env", "copy.env"]);
    }

    #[cfg(unix)]
    #[test]
    fn root_key_checks_follow_a_symlinked_env_file() {
        let dir = TempDir::new("detach-symlink");
        let real = dir.0.join("agent.env");
        let env = dir.0.join(".env");
        let body = "A=1\n\
                    PARTY_AGENT_ROOT_P384_PRIVATE_KEY=sym-p384-secret\n\
                    PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=sym-mldsa-secret\n";
        std::fs::write(&real, body).unwrap();
        std::os::unix::fs::symlink(&real, &env).unwrap();
        let values = ["sym-p384-secret", "sym-mldsa-secret"];

        std::fs::hard_link(&real, dir.0.join("copy.env")).unwrap();
        let err = format!(
            "{:#}",
            split_root_keys(&env, &values, "nothing was signed").err().unwrap()
        );
        let shown = std::fs::canonicalize(&real).unwrap();
        assert!(err.contains(&format!("{} has 2 hard links", shown.display())), "{err}");
        assert!(err.contains("nothing was signed"), "{err}");
        assert_eq!(dir.names(), vec![".env", "agent.env", "copy.env"]);

        std::fs::remove_file(dir.0.join("copy.env")).unwrap();
        let split = split_root_keys(&env, &values, "nothing was signed").unwrap();
        assert_eq!(split.kept.as_str(), "A=1\n");
        let out = dir.0.join("cold").join("root.env");
        detach_root_keys(&env, &out).unwrap();
        assert!(std::fs::symlink_metadata(&env).unwrap().file_type().is_symlink());
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "A=1\n");
        assert!(std::fs::read_to_string(&out).unwrap().contains("sym-p384-secret"));
    }

    #[test]
    fn detach_changes_nothing_when_the_env_file_would_not_parse_without_the_keys() {
        let dir = TempDir::new("detach-multiline");
        let env = dir.0.join(".env");
        let body = "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=\"first\nsecond\"\n\
                    PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=multiline-mldsa-secret\n";
        std::fs::write(&env, body).unwrap();
        let out = dir.0.join("cold.env");
        let err = detach_root_keys(&env, &out).unwrap_err();
        assert!(format!("{err:#}").contains("nothing was changed"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&env).unwrap(), body);
        assert!(!out.exists());
    }

    #[test]
    fn detach_refuses_when_a_key_value_stays_behind() {
        let dir = TempDir::new("detach-value");
        let env = dir.0.join(".env");
        let body = "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=stay-p384-secret\n\
                    PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=stay-mldsa-secret\n\
                    OLD_ROOT=stay-p384-secret\n";
        std::fs::write(&env, body).unwrap();
        let out = dir.0.join("new").join("cold").join("cold.env");
        let err = format!("{:#}", detach_root_keys(&env, &out).unwrap_err());
        assert!(
            err.contains("line 3 still holds a root private key value; remove it by hand"),
            "{err}"
        );
        assert!(err.contains("nothing was changed"), "{err}");
        assert_eq!(std::fs::read_to_string(&env).unwrap(), body);
        assert_eq!(dir.names(), vec![".env"]);
    }

    #[test]
    fn detach_moves_every_definition_into_the_cold_file() {
        let dir = TempDir::new("detach-all");
        let env = dir.0.join(".env");
        std::fs::write(
            &env,
            "\u{feff}PARTY_AGENT_ROOT_P384_PRIVATE_KEY=first-p384-secret\n\
             A=1\n\
             # PARTY_AGENT_ROOT_P384_PRIVATE_KEY=older-p384-secret\n\
             export\u{a0}PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=first-mldsa-secret\n\
             PARTY_AGENT_ROOT_P384_PRIVATE_KEY=second-p384-secret\n",
        )
        .unwrap();
        let out = dir.0.join("cold.env");
        assert_eq!(detach_root_keys(&env, &out).unwrap(), Vec::<Leftover>::new());
        assert_eq!(std::fs::read_to_string(&env).unwrap(), "A=1\n");
        assert_eq!(
            std::fs::read_to_string(&out).unwrap(),
            format!(
                "{COLD_KEY_FILE_HEADER}PARTY_AGENT_ROOT_P384_PRIVATE_KEY=first-p384-secret\n\
                 # PARTY_AGENT_ROOT_P384_PRIVATE_KEY=older-p384-secret\n\
                 export\u{a0}PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=first-mldsa-secret\n\
                 PARTY_AGENT_ROOT_P384_PRIVATE_KEY=second-p384-secret\n"
            )
        );
        let vars = crate::env::FileVars::load_if_exists(&out).unwrap();
        assert_eq!(vars.get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY"), Some("first-p384-secret"));
        assert_eq!(vars.get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY"), Some("first-mldsa-secret"));
    }

    #[test]
    fn detach_refuses_a_path_that_leads_back_to_the_env_file() {
        let dir = TempDir::new("detach-back");
        let env = dir.0.join(".env");
        let body = "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=back-p384-secret\n\
                    PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=back-mldsa-secret\n";
        std::fs::write(&env, body).unwrap();
        let back = dir.0.join("cold").join("..").join(".env");
        let err = detach_root_keys(&env, &back).unwrap_err();
        assert!(err.to_string().contains("itself"), "{err}");
        assert_eq!(std::fs::read_to_string(&env).unwrap(), body);
        assert_eq!(dir.names(), vec![".env", "cold"]);

        std::fs::remove_file(&env).unwrap();
        let err = ensure_new_key_file(&back, &env, "nothing was changed").unwrap_err();
        assert!(err.to_string().contains("itself"), "{err}");
    }

    #[test]
    fn detach_lists_old_copies_when_the_keys_are_already_gone() {
        let dir = TempDir::new("detach-gone");
        let env = dir.0.join(".env");
        std::fs::write(&env, "PARTY_AGENT_KEY_SPEC=composite\n").unwrap();
        let backup = dir.0.join(".env.bak.1");
        std::fs::write(&backup, "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=gone-p384-secret\n").unwrap();
        let mut shown = Vec::new();
        let err = run_detach_root(&env, &dir.0.join("cold.env"), &mut shown).unwrap_err();
        assert!(err.to_string().contains("not found"), "{err}");
        assert_eq!(
            String::from_utf8(shown).unwrap(),
            format!(
                "{} still holds root private keys; move it to cold storage.\n",
                backup.display()
            )
        );
    }

    #[test]
    fn scan_lists_files_it_cannot_check() {
        let dir = TempDir::new("scan");
        let env = dir.0.join(".env");
        std::fs::write(&env, "A=1\n").unwrap();
        let big = dir.0.join(".env.bak.big");
        let mut body = vec![b'#'; usize::try_from(LEFTOVER_SCAN_MAX_BYTES).unwrap()];
        body.extend_from_slice(b"\nPARTY_AGENT_ROOT_P384_PRIVATE_KEY=late\n");
        std::fs::write(&big, body).unwrap();
        let held = dir.0.join(".env.bak.held");
        std::fs::write(&held, "# # PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=x\n").unwrap();
        std::fs::write(dir.0.join(".env.bak.clean"), "A=1\n").unwrap();
        std::fs::create_dir(dir.0.join(".env.d")).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.0.join("absent"), dir.0.join(".env.link")).unwrap();

        let leftovers = root_key_leftovers(&env, &[]);
        assert_eq!(
            leftovers,
            vec![Leftover::Unchecked(big.clone()), Leftover::Holds(held.clone())]
        );
        let mut shown = Vec::new();
        print_root_key_leftovers(&mut shown, &leftovers);
        assert_eq!(
            String::from_utf8(shown).unwrap(),
            format!(
                "{} could not be checked for root private keys; check it by hand.\n\
                 {} still holds root private keys; move it to cold storage.\n",
                big.display(),
                held.display()
            )
        );
    }

    #[test]
    fn writer_creates_a_private_file_and_leaves_no_temp_file() {
        let dir = TempDir::new("writer");
        let path = dir.0.join("sub").join("key.env");
        write_file_mode_0600(&path, b"K=V\n").unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "K=V\n");
        let existing = dir.0.join("open.env");
        std::fs::write(&existing, "old\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&existing, std::fs::Permissions::from_mode(0o644)).unwrap();
        }
        write_file_mode_0600(&existing, b"new\n").unwrap();
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "new\n");
        assert_eq!(dir.names(), vec!["open.env", "sub"]);
        assert_eq!(std::fs::read_dir(dir.0.join("sub")).unwrap().count(), 1);
        #[cfg(unix)]
        {
            assert_eq!(mode(&path), 0o600);
            assert_eq!(mode(&existing), 0o600);
        }
    }

    #[cfg(unix)]
    #[test]
    fn writer_ignores_a_leftover_temp_symlink() {
        let dir = TempDir::new("writer-link");
        let victim = dir.0.join("victim.txt");
        std::fs::write(&victim, "victim\n").unwrap();
        std::os::unix::fs::symlink(&victim, dir.0.join("key.tmp")).unwrap();
        let path = dir.0.join("key.env");
        write_file_mode_0600(&path, b"K=V\n").unwrap();
        assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim\n");
        assert!(std::fs::symlink_metadata(&path).unwrap().file_type().is_file());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "K=V\n");
        assert_eq!(mode(&path), 0o600);
        assert_eq!(dir.names(), vec!["key.env", "key.tmp", "victim.txt"]);
    }

    #[test]
    fn new_key_files_never_replace_a_file_or_follow_a_symlink() {
        let dir = TempDir::new("new-key-file");
        let expected = [("K", "new-key-value")];
        let body = b"K=new-key-value\n";
        let existing = dir.0.join("existing.env");
        std::fs::write(&existing, "K=old\n").unwrap();
        let err = write_new_key_file(&existing, body, &expected).unwrap_err();
        assert!(err.to_string().contains("already exists"), "{err}");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "K=old\n");
        #[cfg(unix)]
        {
            let victim = dir.0.join("victim.txt");
            std::fs::write(&victim, "victim\n").unwrap();
            let link = dir.0.join("link.env");
            std::os::unix::fs::symlink(&victim, &link).unwrap();
            let err = write_new_key_file(&link, body, &expected).unwrap_err();
            assert!(err.to_string().contains("already exists"), "{err}");
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim\n");
            let dangling = dir.0.join("dangling.env");
            std::os::unix::fs::symlink(dir.0.join("absent.txt"), &dangling).unwrap();
            let err = write_new_key_file(&dangling, body, &expected).unwrap_err();
            assert!(err.to_string().contains("already exists"), "{err}");
            assert!(!dir.0.join("absent.txt").exists());
        }
        let fresh = dir.0.join("sub").join("fresh.env");
        write_new_key_file(&fresh, body, &expected).unwrap();
        assert_eq!(std::fs::read(&fresh).unwrap(), body);
        #[cfg(unix)]
        {
            assert_eq!(mode(&fresh), 0o600);
            assert_eq!(mode(&dir.0.join("sub")), 0o700);
        }
        let err = write_new_key_file(&dir.0.join("other.env"), b"K=other\n", &expected).unwrap_err();
        assert!(err.to_string().contains("does not read back the value of K"), "{err}");
    }

    #[test]
    fn a_backup_is_a_new_private_copy_of_every_line() {
        let dir = TempDir::new("backup");
        let env = dir.0.join(".env");
        let body = "A=1\nPARTY_AGENT_ROOT_P384_PRIVATE_KEY=r\nPARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=m\n";
        std::fs::write(&env, body).unwrap();
        let backup = backup_env_file(&env).unwrap().unwrap();
        assert!(backup.to_string_lossy().starts_with(&format!("{}.bak.", env.display())));
        assert_eq!(std::fs::read_to_string(&backup).unwrap(), body);
        #[cfg(unix)]
        assert_eq!(mode(&backup), 0o600);
        assert_eq!(root_key_leftovers(&env, &[]), vec![Leftover::Holds(backup)]);
        assert_eq!(backup_env_file(&dir.0.join("absent.env")).unwrap(), None);

        #[cfg(unix)]
        {
            let victim = dir.0.join("victim.txt");
            std::fs::write(&victim, "victim\n").unwrap();
            std::os::unix::fs::symlink(&victim, dir.0.join(".env.bak.7")).unwrap();
            let next = backup_file(&env, "7", 10).unwrap().unwrap();
            assert_eq!(next, dir.0.join(".env.bak.7.1"));
            assert_eq!(std::fs::read_to_string(&next).unwrap(), body);
            assert_eq!(std::fs::read_to_string(&victim).unwrap(), "victim\n");
        }
        for n in 0..3 {
            let name = if n == 0 { ".env.bak.8".to_string() } else { format!(".env.bak.8.{n}") };
            std::fs::write(dir.0.join(name), "taken\n").unwrap();
        }
        let err = backup_file(&env, "8", 3).unwrap_err();
        assert!(err.to_string().contains("numbered after it already exist"), "{err}");
    }

    #[test]
    fn the_op_cert_copy_is_new_or_refused() {
        let dir = TempDir::new("op-cert-copy");
        let cert = op_cert_path(None, &dir.0).unwrap();
        assert_eq!(cert, dir.0.join("control").join("op-cert.json"));
        assert_eq!(backup_op_cert(&cert, 5).unwrap(), None);
        std::fs::create_dir_all(cert.parent().unwrap()).unwrap();
        std::fs::write(&cert, "{\"cert\":1}").unwrap();
        let copy = backup_op_cert(&cert, 5).unwrap().unwrap();
        assert_eq!(copy, dir.0.join("control").join("op-cert.json.bak.5"));
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "{\"cert\":1}");
        std::fs::write(&cert, "{\"cert\":2}").unwrap();
        let err = backup_op_cert(&cert, 5).unwrap_err();
        assert!(err.to_string().contains("op-cert.json.bak.5 already exists"), "{err}");
        assert_eq!(std::fs::read_to_string(&copy).unwrap(), "{\"cert\":1}");
        assert_eq!(
            previous_copy("op-cert.json", Some(&copy)),
            format!("; the previous op-cert.json is in {}", copy.display())
        );
        assert_eq!(previous_copy("op-cert.json", None), "");
    }

    fn response(success: bool, dnd: u32, ptp: u32, message: &str) -> ExecuteKeyRotationResponse {
        ExecuteKeyRotationResponse {
            success,
            active_dnd_serial: dnd,
            active_ptp_serial: ptp,
            message: message.to_string(),
        }
    }

    #[test]
    fn an_unknown_execute_outcome_exits_3_and_names_the_staged_keys() {
        const PENDING: &str = ": the operation may have been submitted and is not finished";
        let root = Path::new("/k/.env.staged-root.9");
        let keep_root = "The new root keys are only in /k/.env.staged-root.9: keep that file, and \
                         keep the current keys too until you know which keys are live";
        let failed = |error: &str| {
            format!(
                "ExecuteKeyRotation failed: {error}; the rotation to DND serial 5 took effect if \
                 `cloud-agent key status` shows 5 as its DND Serial or fails with \"bound to a \
                 retired topology serial\" (when no other key or hosting command ran for this \
                 party since), and it can still take effect later. {keep_root}{PENDING}"
            )
        };

        let err = execute_outcome(Err(anyhow!("timeout")), RotationKind::Root, 5, root).unwrap_err();
        assert!(crate::is_pending(&err));
        assert_eq!(format!("{err:#}"), failed("timeout"));

        let refused = Ok(response(false, 4, 3, "not committed"));
        let err = execute_outcome(refused, RotationKind::Root, 5, root).unwrap_err();
        assert!(crate::is_pending(&err));
        assert_eq!(format!("{err:#}"), failed("not committed"));

        let moved_on = Ok(response(true, 7, 3, ""));
        let err = execute_outcome(moved_on, RotationKind::Root, 5, root).unwrap_err();
        assert!(crate::is_pending(&err));
        assert_eq!(
            format!("{err:#}"),
            format!(
                "ExecuteKeyRotation reported success at DND serial 7, not 5: another topology \
                 change landed after this rotation or in its place, and `cloud-agent key status` \
                 cannot tell which, as it fails with \"bound to a retired topology serial\" \
                 either way. {keep_root}{PENDING}"
            )
        );

        let exec = execute_outcome(Ok(response(true, 5, 3, "")), RotationKind::Root, 5, root).unwrap();
        assert_eq!((exec.active_dnd_serial, exec.active_ptp_serial), (5, 3));

        let op = Path::new("/k/.env.staged-op.9");
        let err = execute_outcome(Ok(response(true, 2, 8, "")), RotationKind::Operational, 6, op)
            .unwrap_err();
        assert!(crate::is_pending(&err));
        let text = format!("{err:#}");
        assert!(
            text.starts_with("ExecuteKeyRotation reported success at PTP serial 8, not 6: "),
            "{text}"
        );
        assert!(text.contains("The new operational keys are only in /k/.env.staged-op.9"), "{text}");
        let err = execute_outcome(Err(anyhow!("reset")), RotationKind::Operational, 6, op).unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("shows 6 as its PTP Serial or fails with"), "{text}");
        assert!(text.ends_with(&format!("which keys are live{PENDING}")), "{text}");
        let exec = execute_outcome(Ok(response(true, 2, 6, "")), RotationKind::Operational, 6, op)
            .unwrap();
        assert_eq!(exec.active_ptp_serial, 6);
    }

    #[test]
    fn rotation_messages_name_every_copy() {
        let staged = Path::new("/k/.env.staged-root.9");
        let cert = Path::new("/k/control/op-cert.json.bak.9");
        let env = Path::new("/k/.env.bak.10");
        assert_eq!(
            staged_note(RotationKind::Root, staged),
            "New root keys saved to /k/.env.staged-root.9. This command deletes that file once \
             the rotation finishes; if it stops before that, keep the file, as it may hold the \
             only copy of the live keys."
        );
        assert_eq!(
            committed_context(RotationKind::Root, 5, staged, Some(cert), Some(env)),
            "the server reported root key rotation to DND serial 5 as committed; the new root keys \
             are in /k/.env.staged-root.9, which may be their only copy: keep it; the previous \
             op-cert.json is in /k/control/op-cert.json.bak.9; the previous .env is in /k/.env.bak.10"
        );
        assert_eq!(
            committed_context(RotationKind::Operational, 6, staged, None, None),
            "the server reported operational key rotation to PTP serial 6 as committed; the new \
             operational keys are in /k/.env.staged-root.9, which may be their only copy: keep it"
        );

        assert_eq!(
            rotation_done_notes(Some(cert), Some(env), staged, Ok(())),
            vec![
                "The previous op-cert.json is kept in /k/control/op-cert.json.bak.9.".to_string(),
                "The previous .env is kept in /k/.env.bak.10.".to_string(),
            ]
        );
        let gone = Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(rotation_done_notes(None, None, staged, gone), Vec::<String>::new());
        let denied = Err(std::io::Error::other("denied"));
        assert_eq!(
            rotation_done_notes(None, Some(env), staged, denied),
            vec![
                "The previous .env is kept in /k/.env.bak.10.".to_string(),
                "Could not delete /k/.env.staged-root.9: denied; the rotation has finished, so \
                 delete that file by hand."
                    .to_string(),
            ]
        );
    }

    #[test]
    fn a_refusal_before_submission_exits_1_and_says_the_staged_keys_never_became_live() {
        let rpc = |status: tonic::Status| -> Result<ExecuteKeyRotationResponse> {
            Err(crate::ledger_client::status_error("ExecuteKeyRotation", &status))
        };
        let root = Path::new("/k/.env.staged-root.9");
        for status in [
            tonic::Status::invalid_argument("rotation transaction 0 does not match"),
            tonic::Status::permission_denied("party_id does not match"),
            tonic::Status::unauthenticated("token refused"),
        ] {
            let (code, message) = (status.code(), status.message().to_string());
            let err = execute_outcome(rpc(status), RotationKind::Root, 5, root).unwrap_err();
            assert!(!crate::is_pending(&err));
            assert_eq!(
                format!("{err:#}"),
                format!(
                    "ExecuteKeyRotation was refused before anything was submitted: \
                     ExecuteKeyRotation RPC failed ({code}): {message}. The rotation to DND serial \
                     5 did not happen, so the new root keys in /k/.env.staged-root.9 never became \
                     live; delete that file once `cloud-agent key status` shows a DND Serial below 5"
                )
            );
        }
        let op = Path::new("/k/.env.staged-op.9");
        let refused = rpc(tonic::Status::invalid_argument("x"));
        let err = execute_outcome(refused, RotationKind::Operational, 6, op).unwrap_err();
        assert!(!crate::is_pending(&err));
        let text = format!("{err:#}");
        assert!(
            text.contains("The rotation to PTP serial 6 did not happen, so the new operational keys"),
            "{text}"
        );
        assert!(text.ends_with("shows a PTP Serial below 6"), "{text}");
        // Canton's own refusal comes after the submission, so it stays unknown.
        for status in [
            tonic::Status::failed_precondition("Canton did not activate root rotation serial 5"),
            tonic::Status::unavailable("no ledger bridge"),
        ] {
            let err = execute_outcome(rpc(status), RotationKind::Root, 5, root).unwrap_err();
            assert!(crate::is_pending(&err));
            let text = format!("{err:#}");
            assert!(text.starts_with("ExecuteKeyRotation failed: ExecuteKeyRotation RPC failed ("), "{text}");
        }
    }

    #[test]
    fn errors_after_the_commit_exit_3_and_name_the_local_control_entry() {
        const PENDING: &str = ": the operation may have been submitted and is not finished";
        let plain = anyhow!("disk full").context("cannot write /k/.env");
        let err = committed_error(plain, "the server reported X".to_string());
        assert!(crate::is_pending(&err));
        assert_eq!(format!("{err:#}"), format!("the server reported X: cannot write /k/.env: disk full{PENDING}"));
        let err = committed_error(crate::pending("upload unclear"), "the server reported X".to_string());
        assert!(crate::is_pending(&err));
        assert_eq!(format!("{err:#}"), format!("the server reported X: upload unclear{PENDING}"));
        assert_eq!(
            local_entry_context(7, Path::new("/k/control"), None),
            "the rotate_agent_key control entry (seq 7) is in the local control log /k/control: keep \
             that folder. Re-run `cloud-agent key finish-staged` or `cloud-agent control sync` to \
             upload it to the rpc (the agent will not start if AGENT_CONTROL_HEAD is set before the \
             rpc accepts it)"
        );
        assert!(
            local_entry_context(7, Path::new("/k/control"), Some(4091))
                .ends_with("accepts it); the rpc refused this entry (code 4091) and refuses it again")
        );
    }

    #[test]
    fn a_new_key_file_must_be_a_file_that_can_be_created() {
        let dir = TempDir::new("new-key-file");
        let env = dir.0.join(".env");
        for folder in ["new/", "gone/.", "sub/.."] {
            let out = PathBuf::from(format!("{}/{folder}", dir.0.display()));
            let err = format!("{:#}", ensure_new_key_file(&out, &env, "nothing was signed").unwrap_err());
            assert!(
                err.ends_with("names a folder; choose a new file for the root private keys; nothing was signed"),
                "{err}"
            );
        }
        assert_eq!(dir.names(), Vec::<String>::new());
        for name in ["...", "keys.", ".keys", "./keys"] {
            let out = PathBuf::from(format!("{}/{name}", dir.0.display()));
            ensure_new_key_file(&out, &env, "nothing was signed").unwrap();
            assert!(std::fs::symlink_metadata(&out).is_err(), "{name}");
        }
        assert_eq!(dir.names(), Vec::<String>::new());
        let taken = dir.0.join("taken.env");
        std::fs::write(&taken, "x").unwrap();
        let err = format!("{:#}", ensure_new_key_file(&taken, &env, "nothing was changed").unwrap_err());
        assert!(
            err.ends_with("already exists; choose a new file for the root private keys; nothing was changed"),
            "{err}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let locked = dir.0.join("locked");
            std::fs::create_dir(&locked).unwrap();
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o500)).unwrap();
            // As root every folder can be written, so the refusal is checked only where it holds.
            if std::fs::File::create(locked.join("probe")).is_err() {
                let out = locked.join("root.env");
                let err = format!("{:#}", ensure_new_key_file(&out, &env, "nothing was signed").unwrap_err());
                assert!(err.starts_with(&format!("cannot create {}", out.display())), "{err}");
                assert!(err.contains("choose a new file in a folder you can write"), "{err}");
                assert!(err.ends_with("; nothing was signed"), "{err}");
            }
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o700)).unwrap();
        }
    }

    #[test]
    fn the_leftover_list_leaves_out_every_kept_file() {
        let dir = TempDir::new("leftover-keep");
        let env = dir.0.join(".env");
        std::fs::write(&env, "A=1\n").unwrap();
        let cold = dir.0.join(".env.cold");
        let staged = dir.0.join(".env.staged-root.9");
        let old = dir.0.join(".env.bak.1");
        for path in [&cold, &staged, &old] {
            std::fs::write(path, "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=kept-secret\n").unwrap();
        }
        assert_eq!(root_key_leftovers(&env, &[&cold, &staged]), vec![Leftover::Holds(old)]);
        assert_eq!(root_key_leftovers(&env, &[]).len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn the_hard_link_advice_names_a_path_that_reaches_the_file() {
        let shown = shown_env_path(Path::new("no-such-agent.env"));
        assert!(shown.is_absolute() && shown.ends_with("no-such-agent.env"), "{}", shown.display());
        let dir = TempDir::new("shown-path");
        let real = dir.0.join("agent.env");
        std::fs::write(&real, "A=1\n").unwrap();
        let link = dir.0.join(".env");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        assert_eq!(shown_env_path(&link), std::fs::canonicalize(&real).unwrap());
    }

    #[test]
    fn rotations_use_the_op_cert_in_use_and_onboarding_its_own_folder() {
        let dir = TempDir::new("op-cert-place");
        let (agent, cdir) = (dir.0.join("agent"), dir.0.join("cdir"));
        let agent_copy = agent.join("control").join("op-cert.json");
        let moved = cdir.join("control").join("op-cert.json");
        for path in [&agent_copy, &moved] {
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "{}").unwrap();
        }
        let cert = op_cert_path(Some(cdir.as_os_str()), &agent).unwrap();
        assert_eq!(cert, moved);
        let copy = backup_op_cert(&cert, 3).unwrap().unwrap();
        assert_eq!(copy, cdir.join("control").join("op-cert.json.bak.3"));
        assert_eq!(op_cert_path(None, &agent).unwrap(), agent_copy);

        let env = agent.join(".env");
        std::fs::write(&env, "A=1\n").unwrap();
        let onboarding = onboarding_op_cert_path(&env).unwrap();
        assert_eq!(onboarding, agent_copy);
        let err = format!("{:#}", ensure_no_op_cert(&onboarding).unwrap_err());
        assert!(err.contains("already exists, from another agent or an earlier onboarding"), "{err}");
        assert!(err.ends_with("; nothing was sent"), "{err}");
        #[cfg(unix)]
        {
            let elsewhere = dir.0.join("elsewhere");
            std::fs::create_dir(&elsewhere).unwrap();
            let link = elsewhere.join(".env");
            std::os::unix::fs::symlink(&env, &link).unwrap();
            let target = std::fs::canonicalize(&agent).unwrap();
            assert_eq!(onboarding_op_cert_path(&link).unwrap(), target.join("control").join("op-cert.json"));
        }
        std::fs::remove_file(&agent_copy).unwrap();
        ensure_no_op_cert(&onboarding).unwrap();
    }

    #[test]
    fn the_op_cert_writer_is_atomic_and_private() {
        let dir = TempDir::new("op-cert-write");
        let cert = op_cert_path(None, &dir.0).unwrap();
        let bundle = OpCertBundle {
            op_cert_canonical_b64: "Y2VydA==".to_string(),
            op_cert_sig_b64: "c2ln".to_string(),
            root_links: Vec::new(),
        };
        save_op_cert_bundle(&cert, &bundle).unwrap();
        #[cfg(unix)]
        {
            std::fs::set_permissions(&cert, std::os::unix::fs::PermissionsExt::from_mode(0o644))
                .unwrap();
            let victim = dir.0.join("victim.txt");
            std::fs::write(&victim, "victim\n").unwrap();
            std::os::unix::fs::symlink(&victim, cert.with_extension("json.tmp")).unwrap();
        }
        save_op_cert_bundle(&cert, &bundle).unwrap();
        let meta = std::fs::symlink_metadata(&cert).unwrap();
        assert!(meta.file_type().is_file());
        #[cfg(unix)]
        {
            assert_eq!(mode(&cert), 0o600);
            assert_eq!(std::fs::read_to_string(dir.0.join("victim.txt")).unwrap(), "victim\n");
        }
        let read = agent_logic::signer::load_op_cert_bundle(&cert).unwrap();
        assert_eq!(read.op_cert_canonical_b64, "Y2VydA==");
        assert_eq!(read.op_cert_sig_b64, "c2ln");
    }

    const OP_UPDATES: [(&str, &str); 4] = [
        ("PARTY_AGENT_OP_P384_PRIVATE_KEY", "new-op-p384"),
        ("PARTY_AGENT_OP_P384_PUBLIC_KEY", "new-op-p384-pub"),
        ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", "new-op-mldsa"),
        ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", "new-op-mldsa-pub"),
    ];

    const ROOT_UPDATES: [(&str, &str); 3] = [
        ("PARTY_AGENT_ROOT_ROTATED", "1"),
        ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", "new-root-p384-pub"),
        ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", "new-root-mldsa-pub"),
    ];

    #[test]
    fn env_updates_that_would_not_read_back_are_refused_before_signing() {
        let dir = TempDir::new("env-update");
        let env = dir.0.join(".env");
        const QUOTED: &str = "its line sits inside a quoted value, or is in a form this command \
                              does not rewrite; fix that line";
        type Updates<'a> = &'a [(&'a str, &'a str)];
        let refused: [(&str, Updates<'_>, &str, &str); 10] = [
            (
                "\u{feff}PARTY_AGENT_OP_P384_PRIVATE_KEY=old\nA=1\n",
                &OP_UPDATES,
                "P384_PRIVATE_KEY",
                "line 1 sets it in a form this command does not rewrite (for example a byte order \
                 mark at the start of the file, or whitespace other than a plain space or tab after \
                 export, such as a non-breaking space); fix that line,",
            ),
            (
                "export\u{a0}PARTY_AGENT_OP_P384_PUBLIC_KEY=old\n",
                &OP_UPDATES,
                "P384_PUBLIC_KEY",
                "line 1 sets it",
            ),
            (
                "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY=old\nexport\u{a0}PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY=old2\n",
                &OP_UPDATES,
                "MLDSA65_PRIVATE_KEY",
                "line 2 sets it",
            ),
            (
                "NOTE=\"a\nPARTY_AGENT_OP_MLDSA65_PUBLIC_KEY=old\n\"\n",
                &OP_UPDATES,
                "MLDSA65_PUBLIC_KEY",
                QUOTED,
            ),
            (
                "export\u{a0}PARTY_AGENT_ROOT_ROTATED=0\n",
                &ROOT_UPDATES,
                "PARTY_AGENT_ROOT_ROTATED",
                "line 1 sets it",
            ),
            (
                "#PARTY_AGENT_OP_P384_PUBLIC_KEY=older\nexport\u{a0}PARTY_AGENT_OP_P384_PUBLIC_KEY=old\n",
                &OP_UPDATES,
                "P384_PUBLIC_KEY",
                "line 2 sets it",
            ),
            (
                "\u{feff}# PARTY_AGENT_ROOT_ROTATED=0\nexport\u{a0}PARTY_AGENT_ROOT_ROTATED=0\n",
                &ROOT_UPDATES,
                "PARTY_AGENT_ROOT_ROTATED",
                "line 2 sets it",
            ),
            (
                "\u{feff}PARTY_AGENT_OP_P384_PRIVATE_KEY=a\nexport\u{a0}PARTY_AGENT_OP_P384_PRIVATE_KEY=b\n",
                &OP_UPDATES,
                "P384_PRIVATE_KEY",
                "lines 1, 2 set it in a form this command does not rewrite",
            ),
            (
                "# PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY=older\nNOTE=\"a\nPARTY_AGENT_OP_MLDSA65_PUBLIC_KEY=old\n\"\n",
                &OP_UPDATES,
                "MLDSA65_PUBLIC_KEY",
                QUOTED,
            ),
            (
                "export\x0cPARTY_AGENT_ROOT_ROTATED=0\n",
                &ROOT_UPDATES,
                "PARTY_AGENT_ROOT_ROTATED",
                "line 1 sets it",
            ),
        ];
        for (body, updates, key, detail) in refused {
            std::fs::write(&env, body).unwrap();
            let err = format!("{:#}", ensure_env_update_reads_back(&env, updates, None).unwrap_err());
            assert!(err.contains("would not read back the new PARTY_AGENT_"), "{body:?}: {err}");
            assert!(err.contains(key) && err.contains("nothing was signed"), "{body:?}: {err}");
            assert!(err.contains(detail), "{body:?}: {err}");
            if detail.starts_with("lines") {
                assert!(err.contains("fix those lines, then run"), "{body:?}: {err}");
            }
            if detail == QUOTED {
                assert!(!err.contains("line 1") && !err.contains("line 2"), "{body:?}: {err}");
            }
            assert_eq!(std::fs::read_to_string(&env).unwrap(), body);
        }

        let body = "A=1\nPARTY_AGENT_ROOT_ROTATED=\"0\n\"\n";
        std::fs::write(&env, body).unwrap();
        let err = format!("{:#}", ensure_env_update_reads_back(&env, &ROOT_UPDATES, None).unwrap_err());
        assert!(err.contains("would not parse after the update"), "{err}");
        assert!(err.contains("nothing was signed"), "{err}");
        assert_eq!(std::fs::read_to_string(&env).unwrap(), body);

        let old = ["old-root-p384-secret", "old-root-mldsa-secret"];
        std::fs::write(
            &env,
            "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=old-root-p384-secret\n\
             PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=old-root-mldsa-secret\n\
             COPY=old-root-p384-secret\n",
        )
        .unwrap();
        let err = format!("{:#}", ensure_env_update_reads_back(&env, &ROOT_UPDATES, Some(&old)).unwrap_err());
        assert!(err.contains("line 3 still holds a root private key value"), "{err}");
        assert!(err.contains("nothing was signed"), "{err}");

        std::fs::write(&env, b"A=\xff\n").unwrap();
        let err = ensure_env_update_reads_back(&env, &OP_UPDATES, None).unwrap_err();
        assert!(err.to_string().contains("is not UTF-8 text; nothing was signed"), "{err}");

        let mut near_cap = vec![b'#'; usize::try_from(LEFTOVER_SCAN_MAX_BYTES).unwrap() - 8];
        near_cap.push(b'\n');
        std::fs::write(&env, &near_cap).unwrap();
        let err = ensure_env_update_reads_back(&env, &OP_UPDATES, None).unwrap_err();
        assert!(err.to_string().contains("would be over"), "{err}");
        near_cap.extend_from_slice(&[b'#'; 16]);
        std::fs::write(&env, &near_cap).unwrap();
        let err = ensure_env_update_reads_back(&env, &OP_UPDATES, None).unwrap_err();
        assert!(err.to_string().contains("is over"), "{err}");

        std::fs::remove_file(&env).unwrap();
        ensure_env_update_reads_back(&env, &OP_UPDATES, None).unwrap();
        ensure_env_update_reads_back(&env, &ROOT_UPDATES, Some(&old)).unwrap();
        std::fs::write(
            &env,
            "PARTY_AGENT_ROOT_ROTATED=0\n\
             PARTY_AGENT_ROOT_P384_PRIVATE_KEY=old-root-p384-secret\n\
             export PARTY_AGENT_ROOT_P384_PUBLIC_KEY=old\n\
             PARTY_AGENT_ROOT_ROTATED=0\n",
        )
        .unwrap();
        ensure_env_update_reads_back(&env, &ROOT_UPDATES, None).unwrap();
        ensure_env_update_reads_back(&env, &ROOT_UPDATES, Some(&old)).unwrap();
    }

    #[test]
    fn the_checked_text_is_what_the_updates_write() {
        let dir = TempDir::new("env-fold");
        let env = dir.0.join(".env");
        let body = "# keep\n\
                    export PARTY_AGENT_OP_P384_PRIVATE_KEY = old\n\
                    A=1\n\
                    \x20 PARTY_AGENT_OP_P384_PRIVATE_KEY=dup\n\
                    PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY=p\n\
                    PARTY_AGENT_OP_P384_PUBLIC_KEY_NOTE=n";
        std::fs::write(&env, body).unwrap();
        for (key, value) in OP_UPDATES {
            crate::upsert_env_value(&env, key, value).unwrap();
        }
        let written = std::fs::read_to_string(&env).unwrap();
        assert_eq!(env_after_updates(body, &OP_UPDATES).unwrap().as_str(), written);
        ensure_env_reads_back(&env, &OP_UPDATES).unwrap();

        std::fs::write(&env, format!("{written}export\u{a0}PARTY_AGENT_OP_P384_PUBLIC_KEY=stale\n")).unwrap();
        let err = ensure_env_reads_back(&env, &OP_UPDATES).unwrap_err();
        assert!(
            err.to_string().contains("does not read back the value of PARTY_AGENT_OP_P384_PUBLIC_KEY"),
            "{err}"
        );
        std::fs::write(&env, "A=1\n").unwrap();
        let err = ensure_env_reads_back(&env, &OP_UPDATES).unwrap_err();
        assert!(err.to_string().contains("PARTY_AGENT_OP_P384_PRIVATE_KEY"), "{err}");
    }

    fn target(uid: &str, permission: HostingPermission, state: HostingParticipantState) -> HostingTarget {
        HostingTarget {
            participant_uid: uid.to_string(),
            permission: permission as i32,
            state: state as i32,
        }
    }

    #[test]
    fn server_hosts_map_to_canton_permissions() {
        let hosts = hosts_from_state(&[
            target("PAR::a::1220aa", HostingPermission::Confirmation, HostingParticipantState::Onboarding),
            target("PAR::b::1220bb", HostingPermission::Observation, HostingParticipantState::Active),
            target("bare::1220cc", HostingPermission::Observation, HostingParticipantState::Active),
        ])
        .unwrap();
        assert_eq!(
            hosts,
            vec![
                host("a::1220aa", 2, true),
                host("b::1220bb", 3, false),
                host("bare::1220cc", 3, false),
            ]
        );

        for state in [
            HostingParticipantState::Nominated,
            HostingParticipantState::Freezing,
            HostingParticipantState::Unspecified,
        ] {
            let err = hosts_from_state(&[target("PAR::c::1220cc", HostingPermission::Confirmation, state)])
                .unwrap_err();
            let msg = err.to_string();
            assert!(msg.contains(&format!("PAR::c::1220cc in state {}", state as i32)), "{msg}");
            assert!(msg.contains("nothing was signed"), "{msg}");
        }
        let err = hosts_from_state(&[target(
            "PAR::d::1220dd",
            HostingPermission::Unspecified,
            HostingParticipantState::Active,
        )])
        .unwrap_err();
        assert!(err.to_string().contains("PAR::d::1220dd with permission 0"), "{err}");
        let mut odd = target("PAR::e::1220ee", HostingPermission::Confirmation, HostingParticipantState::Active);
        odd.permission = 99;
        let err = hosts_from_state(&[odd]).unwrap_err();
        assert!(err.to_string().contains("with permission 99"), "{err}");
    }

    #[test]
    fn prepared_serial_must_follow_the_live_one() {
        ensure_next_serial("PartyToParticipant", 5, (5, 6)).unwrap();
        for prepared in [(4, 5), (5, 7), (6, 7), (5, 5)] {
            let err = ensure_next_serial("PartyToParticipant", 5, prepared).unwrap_err();
            let msg = err.to_string();
            assert!(
                msg.contains(&format!(
                    "prepared PartyToParticipant serial {} -> {}, but the live serial is 5",
                    prepared.0, prepared.1
                )),
                "{msg}"
            );
            assert!(msg.contains("nothing was signed"), "{msg}");
        }
        assert!(ensure_next_serial("DecentralizedNamespaceDefinition", u32::MAX, (u32::MAX, 0)).is_err());
    }

    #[test]
    fn adding_a_host_twice_or_removing_a_stranger_is_refused() {
        let a = host("PAR::a::1220aa", 2, false);
        let b = host("PAR::b::1220bb", 3, true);
        let both = hosts_after_add(std::slice::from_ref(&a), b.clone()).unwrap();
        assert_eq!(both, vec![a.clone(), b.clone()]);
        let err = hosts_after_add(&both, host("PAR::b::1220bb", 2, false)).unwrap_err();
        assert!(err.to_string().contains("PAR::b::1220bb already hosts this party"), "{err}");

        assert_eq!(hosts_after_remove(&both, "PAR::b::1220bb").unwrap(), vec![a.clone()]);
        let err = hosts_after_remove(&[a], "PAR::c::1220cc").unwrap_err();
        assert!(err.to_string().contains("PAR::c::1220cc is not a host of this party"), "{err}");
    }

    #[test]
    fn the_change_lists_every_host_the_threshold_and_the_differences() {
        let current = summary(3, 1, vec![host("PAR::silvana::1220aa", 2, false)]);
        let next = summary(
            4,
            1,
            vec![host("PAR::silvana::1220aa", 2, false), host("PAR::ext::1220bb", 2, true)],
        );
        let text = format_ptp_change(&current, &next, &op_keys(), false);
        for expected in [
            "Party:       comp-agent::1220abcd",
            "Serial:      3 -> 4\n",
            "Hosts after this change (2):",
            "    PAR::silvana::1220aa  CONFIRMATION\n",
            "    PAR::ext::1220bb  CONFIRMATION, onboarding\n",
            "Confirmation threshold: 1 of 2 confirming hosts",
            "    + PAR::ext::1220bb (CONFIRMATION, onboarding)\n",
            "Operational keys (unchanged): P-384 ",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        assert!(!text.contains("threshold 1 ->"), "{text}");

        let current = summary(4, 2, vec![host("PAR::a::1220aa", 2, false), host("PAR::b::1220bb", 2, false)]);
        let next = summary(5, 1, vec![host("PAR::a::1220aa", 2, false)]);
        let text = format_ptp_change(&current, &next, &op_keys(), false);
        assert!(text.contains("    - PAR::b::1220bb (CONFIRMATION)\n"), "{text}");
        assert!(text.contains("    threshold 2 -> 1\n"), "{text}");

        let current = summary(5, 1, vec![host("PAR::x::1220cc", 3, false)]);
        let next = summary(6, 1, vec![host("PAR::x::1220cc", 2, false)]);
        let text = format_ptp_change(&current, &next, &op_keys(), false);
        assert!(text.contains("    ~ PAR::x::1220cc: OBSERVATION -> CONFIRMATION\n"), "{text}");

        let next = summary(6, 1, current.hosts.clone());
        let text = format_ptp_change(&current, &next, &op_keys(), false);
        assert!(text.contains("Changes from the server's current mapping:\n    none\n"), "{text}");
        let text = format_ptp_change(&current, &next, &op_keys(), true);
        assert!(text.contains("    new operational keys\n"), "{text}");
        assert!(text.contains("Operational keys (new): P-384 "), "{text}");
        assert!(!text.contains("    none\n"), "{text}");
    }

    #[tokio::test]
    async fn signing_needs_the_serial_typed_and_a_terminal() {
        let hosts = vec![host("PAR::a::1220aa", 2, false)];
        let current = summary(8, 1, hosts.clone());
        let next = summary(9, 1, hosts);
        let mut out = Vec::new();
        confirm_ptp_change(&Scripted::new(["sign serial 9"]), &mut out, &current, &next, &op_keys(), true)
            .await
            .unwrap();
        let shown = String::from_utf8_lossy(&out);
        assert!(shown.contains("Serial:      8 -> 9"), "{shown}");
        assert!(shown.contains("Type 'sign serial 9' to continue"), "{shown}");

        for typed in ["yes", "sign serial 8", "sign"] {
            let err = confirm_ptp_change(&Scripted::new([typed]), &mut out, &current, &next, &op_keys(), true)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("nothing was signed"), "{err}");
        }
        let err = confirm_ptp_change(&Scripted::none(), &mut out, &current, &next, &op_keys(), true)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("no terminal to confirm on"), "{err}");
        assert!(!err.to_string().contains("--yes"), "{err}");
    }

    fn fresh_composite_signer() -> (AgentSigner, String) {
        let (root_p384_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (root_mldsa_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (op_p384_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (op_mldsa_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();

        let root_p384_sealed = match decode_party_private_key(root_p384_priv.as_str()).unwrap() {
            SealedPartyKey::EcP384(s) => s,
            _ => panic!("expected P-384 root"),
        };
        let root_mldsa_sealed = decode_party_private_key(root_mldsa_priv.as_str()).unwrap();
        let op_p384_sealed = match decode_party_private_key(op_p384_priv.as_str()).unwrap() {
            SealedPartyKey::EcP384(s) => s,
            _ => panic!("expected P-384 op"),
        };
        let op_mldsa_sealed = decode_party_private_key(op_mldsa_priv.as_str()).unwrap();

        let PartyPublicKey::EcP384(root_p384_spki) =
            derive_party_public_key(&SealedPartyKey::EcP384(root_p384_sealed.clone())).unwrap()
        else {
            panic!("expected P-384 root spki");
        };
        let PartyPublicKey::MlDsa65(root_mldsa_spki) =
            derive_party_public_key(&root_mldsa_sealed).unwrap()
        else {
            panic!("expected ML-DSA-65 root spki");
        };

        let composite_key = SealedPartyKey::from_composite(CompositeSealedKey {
            op_p384: op_p384_sealed,
            op_mldsa65: Box::new(op_mldsa_sealed),
            root_p384_spki,
            root_mldsa65_spki: root_mldsa_spki,
            root_p384: Some(root_p384_sealed),
            root_mldsa65: Some(Box::new(root_mldsa_sealed)),
        });
        let signer = agent_logic::signer::resolve_with(
            &composite_key,
            &agent_logic::control_store::ControlEnv::default(),
        )
        .unwrap();
        let party_id = format!("composite-test::{}", signer.public_key().namespace());
        (signer, party_id)
    }

    #[test]
    fn extract_already_onboarded_party_id_validates_status_and_party_syntax() {
        let valid_party =
            "composite-2::12206855e48dd60f77ddff50322a321d68dfd7371dcdc367d001058cf1af63729fe1";
        let status = tonic::Status::already_exists(format!(
            "composite agent key already onboarded (party_id={valid_party})"
        ));
        assert_eq!(
            extract_already_onboarded_party_id(&status).as_deref(),
            Some(valid_party)
        );

        let wrong_code = tonic::Status::invalid_argument(format!(
            "composite agent key already onboarded (party_id={valid_party})"
        ));
        assert_eq!(extract_already_onboarded_party_id(&wrong_code), None);

        let bad_party = tonic::Status::already_exists(
            "composite agent key already onboarded (party_id=not-a-party)",
        );
        assert_eq!(extract_already_onboarded_party_id(&bad_party), None);
    }

    #[test]
    fn classify_register_composite_outcome_recovers_legacy_and_idempotent_responses() {
        let (signer, party_id) = fresh_composite_signer();

        // 1. Legacy AlreadyExists response from pre-upgrade server
        let legacy_err = tonic::Status::already_exists(format!(
            "composite agent key already onboarded (party_id={party_id})"
        ));
        match classify_register_composite_outcome(Err(legacy_err)).unwrap() {
            RegisterCompositeOutcome::AlreadyAllocated(id) => assert_eq!(id, party_id),
            RegisterCompositeOutcome::NeedsSignatures(_) => panic!("expected AlreadyAllocated"),
        }

        // 2. Upgraded server idempotent TopologyCreated and Onboarded responses
        for status in [
            ProtoOnboardingStatus::TopologyCreated,
            ProtoOnboardingStatus::Onboarded,
        ] {
            let resp = orderbook_proto::ledger::RegisterCompositeAgentResponse {
                success: true,
                message: "Composite party already allocated".to_string(),
                waiting_list_id: 300005,
                status: status as i32,
                party_id: party_id.clone(),
                synchronizer_id: "global-domain::1220".to_string(),
                silvana_participant_uid: "PAR::Silvana::1220".to_string(),
                topology_transactions: Vec::new(),
                multi_hash: None,
            };
            match classify_register_composite_outcome(Ok(resp)).unwrap() {
                RegisterCompositeOutcome::AlreadyAllocated(id) => assert_eq!(id, party_id),
                RegisterCompositeOutcome::NeedsSignatures(_) => panic!("expected AlreadyAllocated"),
            }
        }

        // 3. Normal SignatureRequired passes through to Phase-2 signing
        let pending = orderbook_proto::ledger::RegisterCompositeAgentResponse {
            success: true,
            message: "Composite topology transactions generated".to_string(),
            waiting_list_id: 300006,
            status: ProtoOnboardingStatus::SignatureRequired as i32,
            party_id: party_id.clone(),
            synchronizer_id: "global-domain::1220".to_string(),
            silvana_participant_uid: "PAR::Silvana::1220".to_string(),
            topology_transactions: Vec::new(),
            multi_hash: None,
        };
        match classify_register_composite_outcome(Ok(pending)).unwrap() {
            RegisterCompositeOutcome::NeedsSignatures(resp) => {
                assert_eq!(resp.waiting_list_id, 300006);
            }
            RegisterCompositeOutcome::AlreadyAllocated(_) => panic!("expected NeedsSignatures"),
        }

        // 4. Namespace verification fails closed on a foreign party_id
        let (_, foreign_party_id) = fresh_composite_signer();
        assert!(
            agent_logic::config::require_party_matches_key(
                &foreign_party_id,
                signer.public_key().as_bytes()
            )
            .is_err()
        );
    }

    #[test]
    fn ensure_initial_op_cert_bundle_self_heals_missing_cert_and_rejects_mismatch() {
        let dir = TempDir::new("op-cert-self-heal");
        let op_cert_file = dir.0.join("control").join("op-cert.json");
        let (signer, party_id) = fresh_composite_signer();
        let (_, foreign_party_id) = fresh_composite_signer();

        // Fail closed when party_id does not belong to local composite root keys
        let err =
            ensure_initial_op_cert_bundle(&op_cert_file, "devnet", &foreign_party_id, &signer)
                .unwrap_err();
        assert!(
            format!("{err:#}").contains("mismatched party"),
            "unexpected error: {err:#}"
        );
        assert!(!op_cert_file.exists());

        // Self-heals missing op-cert.json when party_id matches local root keys
        ensure_initial_op_cert_bundle(&op_cert_file, "devnet", &party_id, &signer).unwrap();
        assert!(op_cert_file.is_file());
        let cached = SessionManager::composite_op_cert(&signer.public_key()).unwrap();
        let (parsed, _, _, _) = cached.to_parsed().unwrap();
        assert_eq!(parsed.party_id, party_id);
        assert_eq!((parsed.dnd_serial, parsed.ptp_serial), (1, 1));

        // Re-running loads & validates existing op-cert.json idempotently
        ensure_initial_op_cert_bundle(&op_cert_file, "devnet", &party_id, &signer).unwrap();

        // Existing op-cert.json for a different party is refused
        let err =
            ensure_initial_op_cert_bundle(&op_cert_file, "devnet", &foreign_party_id, &signer)
                .unwrap_err();
        assert!(
            format!("{err:#}").contains("is for party"),
            "unexpected error: {err:#}"
        );
    }

    #[test]
    fn staged_rotation_discovery_parses_legacy_and_annotated_files() {
        let dir = TempDir::new("staged-discovery");
        let env = dir.0.join(".env");
        std::fs::write(&env, "PARTY_AGENT_KEY_SPEC=composite\n").unwrap();

        let (r_p384_priv, r_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (r_mldsa_priv, r_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let root_pairs = [
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", r_p384_priv.as_str()),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r_p384_pub.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", r_mldsa_priv.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r_mldsa_pub.as_str()),
        ];

        // Legacy staged file without `# SILVANA_STAGED_*_SERIAL` comments (like agent-devnet-control-6)
        let legacy_path = dir.0.join(".env.staged-root.1797450691");
        std::fs::write(&legacy_path, env_lines(&root_pairs).as_bytes()).unwrap();

        let (o_p384_priv, o_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (o_mldsa_priv, o_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let op_pairs = [
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", o_p384_pub.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", o_mldsa_pub.as_str()),
        ];
        // Annotated staged file with serial hints
        let annotated_path = dir.0.join(".env.staged-op.1797450700");
        let body = format_staged_env_body(2, 3, false, &op_pairs);
        std::fs::write(&annotated_path, body.as_bytes()).unwrap();

        let found = discover_staged_rotations(&env).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found[0].kind, RotationKind::Root);
        assert_eq!(found[0].stage_ts, 1797450691);
        assert_eq!(found[0].hinted_serials, None);
        assert!(!found[0].detach_requested);
        assert_eq!(found[1].kind, RotationKind::Operational);
        assert_eq!(found[1].stage_ts, 1797450700);
        assert_eq!(found[1].hinted_serials, Some((2, 3)));
        assert!(!found[1].detach_requested);
        assert!(!found[0].recovery && !found[1].recovery);
    }

    #[tokio::test]
    async fn a_recovery_s_staged_file_is_marked_and_points_only_at_recover_operational() {
        let dir = TempDir::new("staged-recovery");
        let env = dir.0.join(".env");
        std::fs::write(&env, "PARTY_AGENT_KEY_SPEC=composite\n").unwrap();
        let (p384_priv, p384_pub) = agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (mldsa_priv, mldsa_pub) = agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let op_pairs = [
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", p384_priv.as_str()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", p384_pub.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", mldsa_priv.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", mldsa_pub.as_str()),
        ];
        let path = dir.0.join(".env.staged-op.1797450800");
        std::fs::write(&path, format_recovery_staged_body(2, 4, &op_pairs).as_bytes()).unwrap();

        let found = discover_staged_rotations(&env).unwrap();
        let [st] = found.as_slice() else { panic!("one staged file, not {}", found.len()) };
        assert!(st.recovery);
        assert_eq!(st.kind, RotationKind::Operational);
        assert_eq!(st.hinted_serials, Some((2, 4)));
        assert_eq!(format_finish_staged_hint(st, false), "cloud-agent key recover-operational");
        assert_eq!(
            format_finish_staged_hint(st, true),
            "cloud-agent key recover-operational --root-keys-file <ROOT_KEYS_FILE>"
        );
        for explicit in [None, Some(path.as_path())] {
            let err = finish_staged_rotation(
                &dir.0,
                &env,
                &dir.0.join("op-cert.json"),
                explicit,
                None,
                None,
                false,
                false,
            )
            .await
            .unwrap_err()
            .to_string();
            assert!(err.contains("run `cloud-agent key recover-operational`"), "{err}");
        }
        assert!(path.exists(), "the refusal leaves the staged keys where they are");

        std::fs::write(&path, format_staged_env_body(2, 4, false, &op_pairs).as_bytes()).unwrap();
        assert!(!load_staged_rotation(&path, None).unwrap().recovery);

        let (root_priv, root_pub) = agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (root_mldsa_priv, root_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let root_pairs = [
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", root_priv.as_str()),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", root_pub.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", root_mldsa_priv.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", root_mldsa_pub.as_str()),
        ];
        let root_path = dir.0.join(".env.staged-root.1797450900");
        std::fs::write(&root_path, format_recovery_staged_body(2, 4, &root_pairs).as_bytes()).unwrap();
        let err = load_staged_rotation(&root_path, None).err().unwrap().to_string();
        assert!(err.contains("holds root keys"), "{err}");
    }

    #[test]
    fn classify_onchain_rotation_state_detects_committed_current_and_diverged() {
        let cur = ["1220aaa".to_string(), "1220bbb".to_string()];
        let staged = ["1220ccc".to_string(), "1220ddd".to_string()];
        let other = ["1220eee".to_string(), "1220fff".to_string()];

        let make_state = |dnd: u32, ptp: u32, roots: &[String], ops: &[String]| {
            GetPartyTopologyStateResponse {
                party_id: "p::1220".to_string(),
                synchronizer_id: "sync".to_string(),
                silvana_participant_uid: "PAR::s::1220".to_string(),
                dnd_serial: dnd,
                root_owner_fingerprints: roots.to_vec(),
                root_threshold: 2,
                ptp_serial: ptp,
                confirmation_threshold: 1,
                hosts: Vec::new(),
                operational_keys: ops
                    .iter()
                    .map(|fp| PublicKeyDescriptor {
                        key_spec: ProtoPartyKeySpec::EcP384 as i32,
                        spki_der: Vec::new(),
                        fingerprint: fp.clone(),
                    })
                    .collect(),
                operational_threshold: 2,
                pending_proposals: Vec::new(),
                ledger_end_offset: 10,
            }
        };

        assert_eq!(
            classify_onchain_rotation_state(
                RotationKind::Root,
                &make_state(2, 2, &[staged[1].clone(), staged[0].clone()], &cur),
                &cur,
                &staged,
            ),
            OnChainRotationState::CommittedStaged {
                dnd_serial: 2,
                ptp_serial: 2
            }
        );
        assert_eq!(
            classify_onchain_rotation_state(
                RotationKind::Root,
                &make_state(1, 2, &cur, &cur),
                &cur,
                &staged,
            ),
            OnChainRotationState::StillCurrent {
                dnd_serial: 1,
                ptp_serial: 2
            }
        );
        assert_eq!(
            classify_onchain_rotation_state(
                RotationKind::Operational,
                &make_state(2, 3, &cur, &other),
                &cur,
                &staged,
            ),
            OnChainRotationState::DivergedOther {
                dnd_serial: 2,
                ptp_serial: 3,
                live_fps: other.to_vec(),
            }
        );
    }

    #[test]
    fn build_candidate_op_cert_bundle_produces_verifiable_root_link_chain_and_deduplicates() {
        let (old_signer, party_id) = fresh_composite_signer();
        let (new_root_signer, _) = fresh_composite_signer();

        let bundle1 = build_candidate_op_cert_bundle(
            RotationKind::Root,
            "devnet",
            &party_id,
            1,
            2,
            2,
            None,
            &old_signer,
            &new_root_signer,
        )
        .unwrap();
        let (cert, _, _, links) = bundle1.to_parsed().unwrap();
        assert_eq!((cert.dnd_serial, cert.ptp_serial), (2, 2));
        assert_eq!(links.len(), 1);
        let parsed_link = RootRotationLink::parse_canonical(&links[0].link_canonical).unwrap();
        assert_eq!((parsed_link.from_dnd_serial, parsed_link.to_dnd_serial), (1, 2));

        // Re-building with bundle1 as old_bundle must not duplicate the 1->2 link
        let bundle2 = build_candidate_op_cert_bundle(
            RotationKind::Root,
            "devnet",
            &party_id,
            1,
            2,
            2,
            Some(&bundle1),
            &old_signer,
            &new_root_signer,
        )
        .unwrap();
        let (_, _, _, links2) = bundle2.to_parsed().unwrap();
        assert_eq!(links2.len(), 1);
    }

    #[tokio::test]
    async fn await_rotation_on_chain_retries_after_errors_and_recovers_committed_state() {
        let cur = ["1220aaa".to_string(), "1220bbb".to_string()];
        let staged = ["1220ccc".to_string(), "1220ddd".to_string()];
        let call_count = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let calls = call_count.clone();
        let cur_c = cur.clone();
        let staged_c = staged.clone();

        // Attempt 1: transient timeout error; Attempt 2: Canton still at old DND=1;
        // Attempt 3: Canton commits DND=2 with staged root keys!
        let outcome = await_rotation_on_chain_with(
            RotationKind::Root,
            &cur,
            &staged,
            tokio::time::Instant::now(),
            std::time::Duration::from_secs(2),
            std::time::Duration::from_millis(5),
            3,
            move || {
                let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                let cur_in = cur_c.clone();
                let staged_in = staged_c.clone();
                async move {
                    if n == 1 {
                        bail!("transient probe timeout");
                    }
                    let (dnd, roots) = if n == 2 {
                        (1, cur_in.to_vec())
                    } else {
                        (2, staged_in.to_vec())
                    };
                    Ok(GetPartyTopologyStateResponse {
                        party_id: "p::1220".to_string(),
                        synchronizer_id: "sync".to_string(),
                        silvana_participant_uid: "PAR::s::1220".to_string(),
                        dnd_serial: dnd,
                        root_owner_fingerprints: roots,
                        root_threshold: 2,
                        ptp_serial: 2,
                        confirmation_threshold: 1,
                        hosts: Vec::new(),
                        operational_keys: Vec::new(),
                        operational_threshold: 2,
                        pending_proposals: Vec::new(),
                        ledger_end_offset: 10,
                    })
                }
            },
        )
        .await;
        assert_eq!(
            outcome,
            OnChainWaitOutcome::Committed {
                dnd_serial: 2,
                ptp_serial: 2
            }
        );
        assert_eq!(call_count.load(std::sync::atomic::Ordering::SeqCst), 3);

        // Always runs at least `min_attempts` even when `total_wait` already elapsed
        let min_calls = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let min_calls_c = min_calls.clone();
        let cur_c2 = cur.clone();
        let pending = await_rotation_on_chain_with(
            RotationKind::Root,
            &cur,
            &staged,
            tokio::time::Instant::now(),
            std::time::Duration::from_millis(1),
            std::time::Duration::from_millis(5),
            3,
            move || {
                min_calls_c.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let roots = cur_c2.to_vec();
                async move {
                    Ok(GetPartyTopologyStateResponse {
                        party_id: "p::1220".to_string(),
                        synchronizer_id: "sync".to_string(),
                        silvana_participant_uid: "PAR::s::1220".to_string(),
                        dnd_serial: 1,
                        root_owner_fingerprints: roots,
                        root_threshold: 2,
                        ptp_serial: 2,
                        confirmation_threshold: 1,
                        hosts: Vec::new(),
                        operational_keys: Vec::new(),
                        operational_threshold: 2,
                        pending_proposals: Vec::new(),
                        ledger_end_offset: 10,
                    })
                }
            },
        )
        .await;
        assert!(matches!(
            pending,
            OnChainWaitOutcome::StillPending {
                last_state: Some((1, 2)),
                attempts: 3,
                ..
            }
        ));
    }

    #[test]
    fn ensure_composite_env_accepts_omitted_spec_and_all_aliases() {
        let vars_omitted = crate::env::FileVars::from_body(
            b"PARTY_AGENT_OP_P384_PRIVATE_KEY=abc\nPARTY_AGENT_ROOT_P384_PUBLIC_KEY=def\n",
        )
        .unwrap();
        assert!(ensure_composite_env(&vars_omitted).unwrap());

        for alias in [
            "composite",
            "p384+ml-dsa-65",
            "p384+mldsa65",
            "p-384+ml-dsa-65",
            "composite-p384-mldsa65",
            "composite_p384_mldsa65",
        ] {
            let body = format!("PARTY_AGENT_KEY_SPEC={alias}\n");
            let vars = crate::env::FileVars::from_body(body.as_bytes()).unwrap();
            assert!(ensure_composite_env(&vars).unwrap(), "alias={alias}");
        }

        let single = crate::env::FileVars::from_body(b"PARTY_AGENT_KEY_SPEC=ed25519\n").unwrap();
        assert!(!ensure_composite_env(&single).unwrap());

        let empty = crate::env::FileVars::from_body(b"NODE_NAME=foo\n").unwrap();
        assert!(!ensure_composite_env(&empty).unwrap());

        let invalid = crate::env::FileVars::from_body(b"PARTY_AGENT_KEY_SPEC=bogus-spec\n").unwrap();
        assert!(ensure_composite_env(&invalid).is_err());
    }

    #[tokio::test]
    async fn probe_dual_signers_bounds_hanging_old_signer_and_falls_through_to_candidate() {
        let cand_deltas = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let deltas_c = cand_deltas.clone();

        // Hanging old signer times out at 40ms and falls through to candidate signer, which
        // hits a serial mismatch on delta=0 and succeeds on delta=1 well within 500ms.
        let started = tokio::time::Instant::now();
        let res = probe_dual_signers_with(
            std::time::Duration::from_millis(40),
            std::time::Duration::from_millis(500),
            MAX_CANDIDATE_PTP_SERIAL_LOOKAHEAD,
            async {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                Ok::<u32, anyhow::Error>(100)
            },
            Some(move |delta: u32| {
                let deltas_in = deltas_c.clone();
                async move {
                    deltas_in.lock().unwrap().push(delta);
                    if delta == 0 {
                        bail!("OpenSession failed: bound to a retired topology serial");
                    }
                    Ok(200 + delta)
                }
            }),
        )
        .await
        .unwrap();

        assert_eq!(res, 201);
        assert_eq!(*cand_deltas.lock().unwrap(), vec![0, 1]);
        assert!(
            started.elapsed() < std::time::Duration::from_millis(400),
            "probe took too long: {:?}",
            started.elapsed()
        );
    }

    #[test]
    fn atomic_update_env_file_replaces_in_one_0600_write_and_env_already_matches_checks_priv_keys() {
        let dir = TempDir::new("atomic-env");
        let env = dir.0.join(".env");

        let (r_p384_priv, r_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (r_mldsa_priv, r_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (o_p384_priv, o_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (o_mldsa_priv, o_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();

        std::fs::write(
            &env,
            "PARTY_AGENT_KEY_SPEC=composite\n\
             PARTY_AGENT_ROOT_P384_PRIVATE_KEY=old-r-p384\n\
             PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=old-r-mldsa\n\
             PARTY_AGENT_ROOT_P384_PUBLIC_KEY=old-r-p384-pub\n\
             PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY=old-r-mldsa-pub\n",
        )
        .unwrap();

        // Atomic update with root-private-key stripping (detached root rotation)
        let updates = [
            ("PARTY_AGENT_ROOT_ROTATED", "1"),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r_p384_pub.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r_mldsa_pub.as_str()),
        ];
        atomic_update_env_file(&env, &updates, Some(&["old-r-p384", "old-r-mldsa"])).unwrap();
        #[cfg(unix)]
        assert_eq!(mode(&env), 0o600);
        let vars = crate::env::FileVars::load_if_exists(&env).unwrap();
        assert_eq!(vars.get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY"), None);
        assert_eq!(vars.get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY"), None);
        assert_eq!(
            vars.get("PARTY_AGENT_ROOT_P384_PUBLIC_KEY"),
            Some(r_p384_pub.as_str())
        );

        // Staged root file matches when detached (both root priv absent)
        let staged_root_path = dir.0.join(".env.staged-root.1700000100");
        let root_pairs = [
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", r_p384_priv.as_str()),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r_p384_pub.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", r_mldsa_priv.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r_mldsa_pub.as_str()),
        ];
        std::fs::write(
            &staged_root_path,
            format_staged_env_body(2, 1, true, &root_pairs).as_bytes(),
        )
        .unwrap();
        let staged_root = load_staged_rotation(&staged_root_path, None).unwrap();
        assert!(staged_root.detach_requested);
        assert!(staged_root.env_already_matches(&vars));

        // Partial/stale root private key in .env must NOT count as matching!
        let partial_root_vars = crate::env::FileVars::from_body(
            format!(
                "PARTY_AGENT_ROOT_P384_PUBLIC_KEY={r_p384_pub}\n\
                 PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY={r_mldsa_pub}\n\
                 PARTY_AGENT_ROOT_P384_PRIVATE_KEY=stale-old-priv\n"
            )
            .as_bytes(),
        )
        .unwrap();
        assert!(!staged_root.env_already_matches(&partial_root_vars));

        // Operational staged file must require all 4 operational vars (priv + pub)
        let staged_op_path = dir.0.join(".env.staged-op.1700000200");
        let op_pairs = [
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", o_p384_pub.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", o_mldsa_pub.as_str()),
        ];
        std::fs::write(
            &staged_op_path,
            format_staged_env_body(2, 2, false, &op_pairs).as_bytes(),
        )
        .unwrap();
        let staged_op = load_staged_rotation(&staged_op_path, None).unwrap();
        let pub_only_op = crate::env::FileVars::from_body(
            format!(
                "PARTY_AGENT_OP_P384_PUBLIC_KEY={o_p384_pub}\n\
                 PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY={o_mldsa_pub}\n\
                 PARTY_AGENT_OP_P384_PRIVATE_KEY=stale\n\
                 PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY={}\n",
                o_mldsa_priv.as_str()
            )
            .as_bytes(),
        )
        .unwrap();
        assert!(!staged_op.env_already_matches(&pub_only_op));
        let full_op = crate::env::FileVars::from_body(env_lines(&op_pairs).as_bytes()).unwrap();
        assert!(staged_op.env_already_matches(&full_op));
    }

    #[test]
    fn op_cert_backup_recovery_preserves_root_chain_and_link_from_serial_uses_target_minus_one() {
        let dir = TempDir::new("op-cert-backup-recovery");
        let op_cert = dir.0.join("control").join("op-cert.json");
        let (op_p384_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (op_mldsa_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let make_signer_with_shared_ops = || {
            let (root_p384_priv, _) =
                agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
            let (root_mldsa_priv, _) =
                agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
            let root_p384_sealed =
                match decode_party_private_key(root_p384_priv.as_str()).unwrap() {
                    SealedPartyKey::EcP384(s) => s,
                    _ => panic!("expected P-384 root"),
                };
            let root_mldsa_sealed = decode_party_private_key(root_mldsa_priv.as_str()).unwrap();
            let op_p384_sealed = match decode_party_private_key(op_p384_priv.as_str()).unwrap() {
                SealedPartyKey::EcP384(s) => s,
                _ => panic!("expected P-384 op"),
            };
            let op_mldsa_sealed = decode_party_private_key(op_mldsa_priv.as_str()).unwrap();
            let PartyPublicKey::EcP384(root_p384_spki) =
                derive_party_public_key(&SealedPartyKey::EcP384(root_p384_sealed.clone())).unwrap()
            else {
                panic!("expected P-384 root spki");
            };
            let PartyPublicKey::MlDsa65(root_mldsa_spki) =
                derive_party_public_key(&root_mldsa_sealed).unwrap()
            else {
                panic!("expected ML-DSA-65 root spki");
            };
            let composite_key = SealedPartyKey::from_composite(CompositeSealedKey {
                op_p384: op_p384_sealed,
                op_mldsa65: Box::new(op_mldsa_sealed),
                root_p384_spki,
                root_mldsa65_spki: root_mldsa_spki,
                root_p384: Some(root_p384_sealed),
                root_mldsa65: Some(Box::new(root_mldsa_sealed)),
            });
            agent_logic::signer::resolve_with(
                &composite_key,
                &agent_logic::control_store::ControlEnv::default(),
            )
            .unwrap()
        };
        let signer1 = make_signer_with_shared_ops();
        let party_id = format!("composite-test::{}", signer1.public_key().namespace());
        let signer2 = make_signer_with_shared_ops();
        let signer3 = make_signer_with_shared_ops();

        // Genesis cert (serial 1 -> 2 root link)
        let bundle_s2 = build_candidate_op_cert_bundle(
            RotationKind::Root,
            "devnet",
            &party_id,
            1,
            2,
            2,
            None,
            &signer1,
            &signer2,
        )
        .unwrap();
        save_op_cert_bundle(&op_cert, &bundle_s2).unwrap();
        let _ = backup_op_cert(&op_cert, 1700000500).unwrap();

        // Simulate crash after overwriting op-cert.json with signer3's post-rotation cert
        let bundle_s3 = build_candidate_op_cert_bundle(
            RotationKind::Root,
            "devnet",
            &party_id,
            // Even if caller mistakenly passed from_dnd_serial=1, 2->3 must record from=2!
            1,
            3,
            2,
            Some(&bundle_s2),
            &signer2,
            &signer3,
        )
        .unwrap();
        let (_, _, _, links_s3) = bundle_s3.to_parsed().unwrap();
        assert_eq!(links_s3.len(), 2);
        let second_link = RootRotationLink::parse_canonical(&links_s3[1].link_canonical).unwrap();
        assert_eq!((second_link.from_dnd_serial, second_link.to_dnd_serial), (2, 3));

        save_op_cert_bundle(&op_cert, &bundle_s3).unwrap();

        // try_load_op_cert_into_session_manager must NOT register signer3's cert for signer2
        try_load_op_cert_into_session_manager(&op_cert, &signer2).unwrap();
        assert!(SessionManager::composite_op_cert(&signer2.public_key()).is_none());

        // load_effective_old_op_cert_bundle recovers signer2's pre-rotation bundle from .bak.<ts>
        let recovered =
            load_effective_old_op_cert_bundle(&op_cert, 1700000500, &signer2, &party_id).unwrap();
        let (cert, _, _, links) = recovered.to_parsed().unwrap();
        assert_eq!(cert.dnd_serial, 2);
        assert_eq!(links.len(), 1);
    }

    #[test]
    fn detached_key_file_is_idempotent_and_cold_root_downgrade_guard_enforces_flags() {
        let dir = TempDir::new("detach-idempotent");
        let cold = dir.0.join("cold-root.env");
        let expected = [
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", "p384-secret-value"),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", "mldsa-secret-value"),
        ];
        let body = env_lines(&expected);

        // First write creates 0600 file
        write_or_verify_detached_key_file(&cold, body.as_bytes(), &expected).unwrap();
        // Second write with identical keys succeeds idempotently
        write_or_verify_detached_key_file(&cold, body.as_bytes(), &expected).unwrap();

        // Different expected keys must fail closed
        let other = [
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", "different-p384"),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", "mldsa-secret-value"),
        ];
        assert!(write_or_verify_detached_key_file(&cold, body.as_bytes(), &other).is_err());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // Symlink must fail closed
            let sym = dir.0.join("cold-link.env");
            std::os::unix::fs::symlink(&cold, &sym).unwrap();
            assert!(write_or_verify_detached_key_file(&sym, body.as_bytes(), &expected).is_err());

            // Non-0600 permissions must fail closed
            std::fs::set_permissions(&cold, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(write_or_verify_detached_key_file(&cold, body.as_bytes(), &expected).is_err());
            std::fs::set_permissions(&cold, std::fs::Permissions::from_mode(0o600)).unwrap();

            // Hard link (nlink > 1) must fail closed
            let hard = dir.0.join("cold-hard.env");
            std::fs::hard_link(&cold, &hard).unwrap();
            assert!(write_or_verify_detached_key_file(&cold, body.as_bytes(), &expected).is_err());
            std::fs::remove_file(&hard).unwrap();
        }

        // Cold-root downgrade guard & operational flag rejection (F-05)
        assert!(
            validate_finish_staged_flags(
                RotationKind::Operational,
                false,
                false,
                true,
                false,
                Some(&cold),
                false,
            )
            .is_err()
        );
        assert!(
            validate_finish_staged_flags(
                RotationKind::Operational,
                false,
                false,
                true,
                false,
                None,
                true,
            )
            .is_err()
        );
        let guard_err = validate_finish_staged_flags(
            RotationKind::Root,
            false,
            false,
            false,
            false,
            None,
            false,
        )
        .unwrap_err();
        assert!(
            format!("{guard_err:#}").contains(
                "Root keys were detached (cold root); pass --detach-out <NEW_COLD_FILE>"
            ),
            "{guard_err:#}"
        );
        let marker_err = validate_finish_staged_flags(
            RotationKind::Root,
            false,
            false,
            true,
            true,
            None,
            false,
        )
        .unwrap_err();
        assert!(
            format!("{marker_err:#}").contains("--keep-root-online"),
            "{marker_err:#}"
        );
        validate_finish_staged_flags(
            RotationKind::Root,
            false,
            false,
            false,
            true,
            Some(&cold),
            false,
        )
        .unwrap();
        validate_finish_staged_flags(
            RotationKind::Root,
            false,
            false,
            false,
            true,
            None,
            true,
        )
        .unwrap();

        // F-13: explicit staged file without `.<unix_ts>` gets non-zero stage_ts
        let (r_p384_priv, r_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (r_mldsa_priv, r_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let custom_path = dir.0.join("custom-staged-root.env");
        let root_pairs = [
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", r_p384_priv.as_str()),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r_p384_pub.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", r_mldsa_priv.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r_mldsa_pub.as_str()),
        ];
        std::fs::write(&custom_path, env_lines(&root_pairs).as_bytes()).unwrap();
        let loaded = load_staged_rotation(&custom_path, None).unwrap();
        assert!(loaded.stage_ts > 0);
    }

    #[test]
    fn hosting_onchain_recovery_verifies_exact_tx_hash_and_expected_effect() {
        let base_state = |ptp_serial: u32,
                          threshold: u32,
                          hosts: Vec<HostingTarget>,
                          pending: Vec<orderbook_proto::ledger::PreparedTopologyTx>| {
            GetPartyTopologyStateResponse {
                party_id: "p::1220".to_string(),
                synchronizer_id: "sync".to_string(),
                silvana_participant_uid: "silvana::1220".to_string(),
                dnd_serial: 1,
                root_owner_fingerprints: vec!["1220a".to_string(), "1220b".to_string()],
                root_threshold: 2,
                ptp_serial,
                confirmation_threshold: threshold,
                hosts,
                operational_keys: Vec::new(),
                operational_threshold: 2,
                pending_proposals: pending,
                ledger_end_offset: 100,
            }
        };

        let silvana_host = HostingTarget {
            participant_uid: "silvana::1220".to_string(),
            permission: HostingPermission::Confirmation as i32,
            state: HostingParticipantState::Active as i32,
        };
        let ext_host = HostingTarget {
            participant_uid: "ext::1220".to_string(),
            permission: HostingPermission::Observation as i32,
            state: HostingParticipantState::Active as i32,
        };
        let tx_hash = vec![0xab, 0xcd, 0xef];
        let wrong_hash = vec![0x11, 0x22, 0x33];

        // 1. AddHost: unrelated serial bump without ext_host must NOT confirm
        let add_effect = ExpectedHostingEffect::AddHost {
            participant_uid: "ext::1220".to_string(),
            permission: HostingPermission::Observation as i32,
            confirmation_threshold: 1,
        };
        let unrelated_serial_bump = base_state(2, 1, vec![silvana_host.clone()], Vec::new());
        assert_eq!(
            classify_hosting_onchain_recovery(&unrelated_serial_bump, true, 2, &tx_hash, &add_effect),
            HostingRecoveryCheck::NotYetConfirmed
        );

        // 2. Pending proposal at same serial with DIFFERENT tx_hash must NOT confirm
        let wrong_pending = base_state(
            1,
            1,
            vec![silvana_host.clone()],
            vec![orderbook_proto::ledger::PreparedTopologyTx {
                tx_kind: "party_to_participant".to_string(),
                serial: 2,
                serialized_tx: Vec::new(),
                tx_hash: wrong_hash,
                required_signer_fingerprints: Vec::new(),
            }],
        );
        assert_eq!(
            classify_hosting_onchain_recovery(&wrong_pending, true, 2, &tx_hash, &add_effect),
            HostingRecoveryCheck::NotYetConfirmed
        );

        // 3. Pending proposal with EXACT tx_hash & serial confirms pending
        let exact_pending = base_state(
            1,
            1,
            vec![silvana_host.clone()],
            vec![orderbook_proto::ledger::PreparedTopologyTx {
                tx_kind: "party_to_participant".to_string(),
                serial: 2,
                serialized_tx: Vec::new(),
                tx_hash: tx_hash.clone(),
                required_signer_fingerprints: Vec::new(),
            }],
        );
        assert_eq!(
            classify_hosting_onchain_recovery(&exact_pending, true, 2, &tx_hash, &add_effect),
            HostingRecoveryCheck::ConfirmedPendingProposal
        );

        // 4. Active state with ext_host + matching permission + threshold confirms active
        let active_added = base_state(2, 1, vec![silvana_host.clone(), ext_host.clone()], Vec::new());
        assert_eq!(
            classify_hosting_onchain_recovery(&active_added, true, 2, &tx_hash, &add_effect),
            HostingRecoveryCheck::ConfirmedActive
        );

        // 5. RemoveHost: requires ext_host absent AND expected confirmation_threshold
        let remove_effect = ExpectedHostingEffect::RemoveHost {
            participant_uid: "ext::1220".to_string(),
            confirmation_threshold: 1,
        };
        assert_eq!(
            classify_hosting_onchain_recovery(&active_added, false, 2, &tx_hash, &remove_effect),
            HostingRecoveryCheck::NotYetConfirmed
        );
        assert_eq!(
            classify_hosting_onchain_recovery(
                &unrelated_serial_bump,
                false,
                2,
                &tx_hash,
                &remove_effect,
            ),
            HostingRecoveryCheck::ConfirmedActive
        );

        // 6. SetThreshold: requires exact confirmation_threshold
        let threshold_effect = ExpectedHostingEffect::SetThreshold {
            confirmation_threshold: 2,
        };
        assert_eq!(
            classify_hosting_onchain_recovery(&active_added, false, 2, &tx_hash, &threshold_effect),
            HostingRecoveryCheck::NotYetConfirmed
        );
        let threshold_updated = base_state(2, 2, vec![silvana_host, ext_host], Vec::new());
        assert_eq!(
            classify_hosting_onchain_recovery(
                &threshold_updated,
                false,
                2,
                &tx_hash,
                &threshold_effect,
            ),
            HostingRecoveryCheck::ConfirmedActive
        );
    }

    #[test]
    fn reconstruct_old_signer_from_backups_handles_online_and_detached_root_keys() {
        let dir = TempDir::new("backup-old-signer");
        let env = dir.0.join(".env");

        let (r_p384_priv, r_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (r_mldsa_priv, r_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (o_p384_priv, o_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (o_mldsa_priv, o_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();

        // Detached backup (no root private keys in .env.bak.<ts>)
        let backup = dir.0.join(".env.bak.1700000900");
        let detached_pairs = [
            ("PARTY_AGENT_KEY_SPEC", "composite"),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r_p384_pub.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r_mldsa_pub.as_str()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", o_p384_pub.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", o_mldsa_pub.as_str()),
        ];
        std::fs::write(&backup, env_lines(&detached_pairs).as_bytes()).unwrap();

        let cold_root = dir.0.join("old-root.env");
        let root_priv_pairs = [
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", r_p384_priv.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", r_mldsa_priv.as_str()),
        ];
        std::fs::write(&cold_root, env_lines(&root_priv_pairs).as_bytes()).unwrap();

        // Without --root-keys-file when root private keys are required, returns helpful error
        let err = reconstruct_old_signer_from_backups(&env, 1700000900, None, None, None, true)
            .unwrap_err();
        assert!(format!("{err:#}").contains("--root-keys-file"), "{err:#}");

        // With --root-keys-file, reconstructs full old signer with root private keys
        let signer = reconstruct_old_signer_from_backups(
            &env,
            1700000900,
            Some(&cold_root),
            None,
            None,
            true,
        )
        .unwrap();
        assert!(signer.has_root_private_keys());

        // Matching expected_agent_key succeeds; non-matching fails
        let expected_key = signer.public_key();
        let matched = reconstruct_old_signer_from_backups(
            &env,
            1700000900,
            Some(&cold_root),
            Some(&expected_key),
            None,
            true,
        )
        .unwrap();
        assert_eq!(matched.public_key(), expected_key);

        let (other_signer, _) = fresh_composite_signer();
        assert!(
            reconstruct_old_signer_from_backups(
                &env,
                1700000900,
                Some(&cold_root),
                Some(&other_signer.public_key()),
                None,
                true,
            )
            .is_err()
        );
    }

    #[test]
    fn case1_detached_root_guard_and_key_persistence_f2_1() {
        let dir = TempDir::new("f2-1-case1-root");
        let env = dir.0.join(".env");
        let cold = dir.0.join("new-cold-root.env");
        let pairs = [
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", "new-root-p384-priv"),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", "new-root-mldsa-priv"),
        ];

        // Case 1 (env_already_matches = true) with detached root keys (!env_has_root_priv)
        // MUST reject missing --detach-out / --keep-root-online so the staged file cannot be
        // deleted without saving the new root private keys.
        let err = validate_finish_staged_flags(
            RotationKind::Root,
            false,
            true,
            false,
            false,
            None,
            false,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("--detach-out"), "{err:#}");

        // Case 1 with online root keys already in .env succeeds even if staged_detach_requested=true
        validate_finish_staged_flags(
            RotationKind::Root,
            false,
            true,
            true,
            true,
            None,
            false,
        )
        .unwrap();

        // --detach-out writes COLD_KEY_FILE_HEADER + keys at mode 0600 and is idempotent
        std::fs::write(&env, "PARTY_AGENT_KEY_SPEC=composite\n").unwrap();
        persist_case1_root_keys(&env, false, Some(&cold), false, &pairs, &[]).unwrap();
        let cold_body = std::fs::read_to_string(&cold).unwrap();
        assert!(cold_body.starts_with(COLD_KEY_FILE_HEADER), "{cold_body}");
        assert!(cold_body.contains("PARTY_AGENT_ROOT_P384_PRIVATE_KEY=new-root-p384-priv"));
        assert!(cold_body.contains("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=new-root-mldsa-priv"));
        #[cfg(unix)]
        assert_eq!(mode(&cold), 0o600);
        // Re-running with identical keys succeeds idempotently
        persist_case1_root_keys(&env, false, Some(&cold), false, &pairs, &[]).unwrap();

        // --keep-root-online writes both root private keys into .env when !env_has_root_priv
        persist_case1_root_keys(&env, false, None, true, &pairs, &[]).unwrap();
        let vars = crate::env::FileVars::load_if_exists(&env).unwrap();
        assert_eq!(
            vars.get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY"),
            Some("new-root-p384-priv")
        );
        assert_eq!(
            vars.get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY"),
            Some("new-root-mldsa-priv")
        );
    }

    #[tokio::test]
    async fn probe_dual_signers_stops_lookahead_on_exceeds_serial_and_classifies_auth_rejections_f2_2() {
        let retired = anyhow!("OpenSession failed: bound to a retired topology serial");
        let exceeds = anyhow!("OpenSession failed: exceeds recorded Canton topology serial");
        assert!(is_retired_serial_session_err(&retired));
        assert!(!is_exceeds_serial_session_err(&retired));
        assert!(!is_retired_serial_session_err(&exceeds));
        assert!(is_exceeds_serial_session_err(&exceeds));

        // Auth/session rejection classifier covers both RpcStatus and tonic::Status
        let unauth_rpc = crate::ledger_client::status_error(
            "GetPartyTopologyState",
            &tonic::Status::unauthenticated("expired"),
        );
        let perm_tonic = anyhow::Error::new(tonic::Status::permission_denied("revoked"));
        let unavail_rpc = crate::ledger_client::status_error(
            "GetPartyTopologyState",
            &tonic::Status::unavailable("network"),
        );
        assert!(is_auth_or_session_rejection(&unauth_rpc));
        assert!(is_auth_or_session_rejection(&perm_tonic));
        assert!(!is_auth_or_session_rejection(&unavail_rpc));

        // Candidate lookahead MUST stop immediately on `exceeds recorded Canton topology serial`
        // without burning quota on deltas 1..=8.
        let tried = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let tried_c = tried.clone();
        let err = probe_dual_signers_with(
            std::time::Duration::from_millis(100),
            std::time::Duration::from_millis(500),
            MAX_CANDIDATE_PTP_SERIAL_LOOKAHEAD,
            async { Err::<u32, anyhow::Error>(anyhow!("old failed")) },
            Some(move |delta: u32| {
                let tried_in = tried_c.clone();
                async move {
                    tried_in.lock().unwrap().push(delta);
                    bail!("OpenSession failed: exceeds recorded Canton topology serial")
                }
            }),
        )
        .await
        .unwrap_err();
        assert!(is_exceeds_serial_session_err(&err));
        assert_eq!(*tried.lock().unwrap(), vec![0]);
    }

    #[test]
    fn reconstruct_old_signer_never_falls_through_to_older_retired_generation_f2_4() {
        let dir = TempDir::new("f2-4-single-gen");
        let env = dir.0.join(".env");

        // Generation 1 (older backup): has online root private keys
        let (r1_p384_priv, r1_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (r1_mldsa_priv, r1_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (o_p384_priv, o_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (o_mldsa_priv, o_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let gen1_backup = dir.0.join(".env.bak.1700000100");
        let gen1_pairs = [
            ("PARTY_AGENT_KEY_SPEC", "composite"),
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", r1_p384_priv.as_str()),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r1_p384_pub.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", r1_mldsa_priv.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r1_mldsa_pub.as_str()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", o_p384_pub.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", o_mldsa_pub.as_str()),
        ];
        std::fs::write(&gen1_backup, env_lines(&gen1_pairs).as_bytes()).unwrap();

        // Generation 2 (newer backup): detached root keys (no root private keys in .env.bak)
        let (_, r2_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (_, r2_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let gen2_backup = dir.0.join(".env.bak.1700000200");
        let gen2_pairs = [
            ("PARTY_AGENT_KEY_SPEC", "composite"),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r2_p384_pub.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r2_mldsa_pub.as_str()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", o_p384_pub.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", o_mldsa_pub.as_str()),
        ];
        std::fs::write(&gen2_backup, env_lines(&gen2_pairs).as_bytes()).unwrap();

        // Must stop at gen 2 and ask for --root-keys-file rather than silently returning gen 1!
        let err = reconstruct_old_signer_from_backups(&env, 1700000300, None, None, None, true)
            .unwrap_err();
        assert!(format!("{err:#}").contains("--root-keys-file"), "{err:#}");
    }

    #[test]
    fn rotate_root_cold_root_guard_and_finish_staged_combined_ux_f2_8_f2_9() {
        let cold = Path::new("/tmp/new-cold.env");
        let old_cold = Path::new("/tmp/old-cold.env");

        // F2-8: rotate-root cold-root downgrade guard
        let err = validate_rotate_root_flags(false, None, false).unwrap_err();
        assert!(format!("{err:#}").contains("--detach-out"), "{err:#}");
        assert!(format!("{err:#}").contains("--keep-root-online"), "{err:#}");
        let err = validate_rotate_root_flags(false, Some(cold), true).unwrap_err();
        assert!(format!("{err:#}").contains("cannot be used together"), "{err:#}");
        validate_rotate_root_flags(false, Some(cold), false).unwrap();
        validate_rotate_root_flags(false, None, true).unwrap();
        validate_rotate_root_flags(true, None, false).unwrap();

        // F2-9: combined error when finishing detached root rotation missing both flags
        let combo = validate_finish_staged_detached_root_combo(
            RotationKind::Root,
            false,
            false,
            None,
            None,
            false,
        )
        .unwrap_err();
        let msg = format!("{combo:#}");
        assert!(msg.contains("--root-keys-file"), "{msg}");
        assert!(msg.contains("--detach-out"), "{msg}");
        assert!(msg.contains("--keep-root-online"), "{msg}");

        // Does NOT trigger when --discard-uncommitted is set or when either flag is provided
        validate_finish_staged_detached_root_combo(
            RotationKind::Root,
            true,
            false,
            None,
            None,
            false,
        )
        .unwrap();
        validate_finish_staged_detached_root_combo(
            RotationKind::Root,
            false,
            false,
            Some(old_cold),
            None,
            false,
        )
        .unwrap();
        validate_finish_staged_detached_root_combo(
            RotationKind::Root,
            false,
            false,
            None,
            Some(cold),
            false,
        )
        .unwrap();
    }

    #[test]
    fn cold_root_operational_backup_reconstruction_requires_root_priv_f3_1() {
        let dir = TempDir::new("f3-1-cold-op-reconstruct");
        let env = dir.0.join(".env");

        let (r_p384_priv, r_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (r_mldsa_priv, r_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (old_op_p384_priv, old_op_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (old_op_mldsa_priv, old_op_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();

        // Pre-operational-rotation backup in cold-root mode (root private keys detached)
        let backup = dir.0.join(".env.bak.1700001100");
        let backup_pairs = [
            ("PARTY_AGENT_KEY_SPEC", "composite"),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r_p384_pub.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r_mldsa_pub.as_str()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", old_op_p384_priv.as_str()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", old_op_p384_pub.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", old_op_mldsa_priv.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", old_op_mldsa_pub.as_str()),
        ];
        std::fs::write(&backup, env_lines(&backup_pairs).as_bytes()).unwrap();

        let cold_root = dir.0.join("cold-root.env");
        let root_priv_pairs = [
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", r_p384_priv.as_str()),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", r_mldsa_priv.as_str()),
        ];
        std::fs::write(&cold_root, env_lines(&root_priv_pairs).as_bytes()).unwrap();

        // Determine expected old AgentKey from the backup
        let expected_old_key =
            reconstruct_old_signer_from_backups(&env, 1700001100, None, None, None, false)
                .unwrap()
                .public_key();

        // With require_root_priv = true and no --root-keys-file, fails cleanly asking for --root-keys-file
        let err = reconstruct_old_signer_from_backups(
            &env,
            1700001100,
            None,
            Some(&expected_old_key),
            None,
            true,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("--root-keys-file"), "{err:#}");

        // With require_root_priv = true and --root-keys-file, merges root private keys for 4-of-4 control signing
        let old_signer = reconstruct_old_signer_from_backups(
            &env,
            1700001100,
            Some(&cold_root),
            Some(&expected_old_key),
            None,
            true,
        )
        .unwrap();
        assert_eq!(old_signer.public_key(), expected_old_key);
        assert!(old_signer.has_root_private_keys());
    }

    #[tokio::test]
    async fn op_cert_probe_restore_guard_restores_bundle_and_path_on_drop_and_timeout_f3_2() {
        let (s1, _) = fresh_composite_signer();
        let (s2, _) = fresh_composite_signer();
        let k1 = s1.public_key();
        let k2 = s2.public_key();

        let b_orig = OpCertBundle {
            op_cert_canonical_b64: "b3JpZw==".to_string(),
            op_cert_sig_b64: "c2lnX29yaWc=".to_string(),
            root_links: Vec::new(),
        };
        let b_probe = OpCertBundle {
            op_cert_canonical_b64: "cHJvYmU=".to_string(),
            op_cert_sig_b64: "c2lnX3Byb2Jl".to_string(),
            root_links: Vec::new(),
        };
        let orig_path = PathBuf::from("/tmp/f3-2-orig-op-cert.json");
        let probe_path = PathBuf::from("/tmp/f3-2-probe-op-cert.json");

        // Pre-probe state: k1 has (Some(b_orig), Some(orig_path)); k2 has (None, None)
        SessionManager::set_composite_op_cert(&k1, b_orig.clone());
        SessionManager::set_composite_op_cert_path(&k1, orig_path.clone());
        SessionManager::clear_composite_op_cert(&k2);
        SessionManager::clear_composite_op_cert_path(&k2);

        // 1. Timeout cancellation drops the guard and restores both keys' bundle + path
        let timed_out = tokio::time::timeout(std::time::Duration::from_millis(15), async {
            let _guard = OpCertProbeRestoreGuard::snapshot([k1.clone(), k2.clone()]);
            SessionManager::clear_composite_op_cert_path(&k1);
            SessionManager::set_composite_op_cert(&k1, b_probe.clone());
            SessionManager::set_composite_op_cert(&k2, b_probe.clone());
            SessionManager::set_composite_op_cert_path(&k2, probe_path.clone());
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        })
        .await;
        assert!(timed_out.is_err());

        assert_eq!(
            SessionManager::composite_op_cert(&k1).unwrap().op_cert_canonical_b64,
            b_orig.op_cert_canonical_b64
        );
        assert_eq!(SessionManager::composite_op_cert_path(&k1), Some(orig_path.clone()));
        assert!(SessionManager::composite_op_cert(&k2).is_none());
        assert!(SessionManager::composite_op_cert_path(&k2).is_none());

        // 2. Explicit commit() preserves updated state on drop
        {
            let mut guard = OpCertProbeRestoreGuard::snapshot([k2.clone()]);
            SessionManager::set_composite_op_cert(&k2, b_probe.clone());
            SessionManager::set_composite_op_cert_path(&k2, probe_path.clone());
            guard.commit();
        }
        assert_eq!(
            SessionManager::composite_op_cert(&k2).unwrap().op_cert_canonical_b64,
            b_probe.op_cert_canonical_b64
        );
        assert_eq!(SessionManager::composite_op_cert_path(&k2), Some(probe_path));

        // Cleanup global SessionManager slots
        SessionManager::clear_composite_op_cert(&k1);
        SessionManager::clear_composite_op_cert_path(&k1);
        SessionManager::clear_composite_op_cert(&k2);
        SessionManager::clear_composite_op_cert_path(&k2);
    }

    #[test]
    fn persist_case1_root_keys_strips_online_root_private_keys_on_detach_out_f3_3() {
        let dir = TempDir::new("f3-3-case1-detach-strip");
        let env = dir.0.join(".env");
        let cold = dir.0.join("cold-new-root.env");
        let pairs = [
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", "new-root-p384-secret"),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", "new-root-mldsa-secret"),
        ];

        // Online .env already holds the new root keys (e.g., crash after writing online .env)
        std::fs::write(
            &env,
            "PARTY_AGENT_KEY_SPEC=composite\n\
             PARTY_AGENT_ROOT_P384_PUBLIC_KEY=new-root-p384-pub\n\
             PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY=new-root-mldsa-pub\n\
             PARTY_AGENT_ROOT_P384_PRIVATE_KEY=new-root-p384-secret\n\
             PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=new-root-mldsa-secret\n\
             PARTY_AGENT_OP_P384_PRIVATE_KEY=op-p384-secret\n",
        )
        .unwrap();
        let vars = crate::env::FileVars::load_if_exists(&env).unwrap();
        let strip_vals = collect_case1_strip_root_values(&vars, &pairs);
        let strip_refs: Vec<&str> = strip_vals.iter().map(|v| v.as_str()).collect();
        assert_eq!(strip_refs.len(), 2);

        let backup =
            persist_case1_root_keys(&env, true, Some(&cold), false, &pairs, &strip_refs).unwrap();
        assert!(backup.is_some(), "expected pre-strip .env backup to be created");
        assert!(backup.as_ref().unwrap().is_file());

        // Cold file holds both root private keys with COLD_KEY_FILE_HEADER and 0600 permissions
        let cold_body = std::fs::read_to_string(&cold).unwrap();
        assert!(cold_body.starts_with(COLD_KEY_FILE_HEADER), "{cold_body}");
        assert!(cold_body.contains("PARTY_AGENT_ROOT_P384_PRIVATE_KEY=new-root-p384-secret"));
        assert!(cold_body.contains("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=new-root-mldsa-secret"));
        #[cfg(unix)]
        assert_eq!(mode(&cold), 0o600);

        // .env has root private keys stripped, PARTY_AGENT_ROOT_ROTATED=1 set, and public/op keys intact
        let after_env = std::fs::read_to_string(&env).unwrap();
        ensure_no_root_private_key(&after_env, &strip_refs).unwrap();
        let after_vars = crate::env::FileVars::load_if_exists(&env).unwrap();
        assert_eq!(after_vars.get("PARTY_AGENT_ROOT_ROTATED"), Some("1"));
        assert_eq!(
            after_vars.get("PARTY_AGENT_ROOT_P384_PUBLIC_KEY"),
            Some("new-root-p384-pub")
        );
        assert_eq!(
            after_vars.get("PARTY_AGENT_OP_P384_PRIVATE_KEY"),
            Some("op-p384-secret")
        );
        assert!(after_vars.get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY").is_none());
        assert!(after_vars.get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY").is_none());

        // Preflight refuses before writing cold file if a root secret leaks on another line
        let env_leak = dir.0.join("leak.env");
        let cold_leak = dir.0.join("cold-leak.env");
        std::fs::write(
            &env_leak,
            "PARTY_AGENT_ROOT_P384_PRIVATE_KEY=new-root-p384-secret\n\
             PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=new-root-mldsa-secret\n\
             LEAKED_COPY=new-root-p384-secret\n",
        )
        .unwrap();
        let err = persist_case1_root_keys(
            &env_leak,
            true,
            Some(&cold_leak),
            false,
            &pairs,
            &strip_refs,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("nothing was changed"), "{err:#}");
        assert!(!cold_leak.exists());
    }

    #[test]
    fn normalize_ledger_service_pk_arg_handles_empty_whitespace_and_valid_keys_f3_5() {
        assert_eq!(
            normalize_ledger_service_pk_arg(""),
            "11111111111111111111111111111111"
        );
        assert_eq!(
            normalize_ledger_service_pk_arg("   \t\n "),
            "11111111111111111111111111111111"
        );
        let ledger_key = test_keys::ed25519::signing_key("cloud_agent.composite_ops.ledger_service").verifying_key().to_bytes();
        let valid_b58 = bs58::encode(ledger_key).into_string();
        assert_eq!(
            normalize_ledger_service_pk_arg(&format!("  {valid_b58}  ")),
            valid_b58.as_str()
        );

        let mut seed = test_keys::seed32("cloud_agent.composite_ops.sealed_party");
        let sealed = SealedPartyKey::seal_ed25519(&mut seed).unwrap();
        let cfg_empty = BaseConfig::for_sealed_party(
            "comp-test::1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            sealed.clone(),
            "https://example.invalid",
            "",
            "",
            "",
            "node-1",
            normalize_ledger_service_pk_arg("   "),
        )
        .unwrap();
        assert_eq!(cfg_empty.ledger_service_public_key, [0u8; 32]);

        let cfg_real = BaseConfig::for_sealed_party(
            "comp-test::1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            sealed,
            "https://example.invalid",
            "",
            "",
            "",
            "node-1",
            normalize_ledger_service_pk_arg(&format!(" {valid_b58}\n")),
        )
        .unwrap();
        assert_eq!(cfg_real.ledger_service_public_key, ledger_key);
    }

    #[tokio::test]
    async fn rotate_root_unlinked_guard_blocks_until_linked_or_opted_in_r4_2() {
        let dir = TempDir::new("r4-2-unlinked-rotate-root");
        let (signer, _) = fresh_composite_signer();
        let party = agent_control::PartyId::parse(&format!(
            "comp-rot::{}",
            agent_control::namespace_for_key(signer.public_key().as_bytes())
        ))
        .unwrap();
        let vars = crate::env::FileVars::from_body(b"CANTON_CHAIN=devnet\n").unwrap();

        // Unlinked on devnet/mainnet is refused without --allow-unlinked-root-rotation
        for net in ["devnet", "mainnet"] {
            let err = ensure_linked_or_allowed_for_root_rotation(
                &dir.0,
                &vars,
                party.as_str(),
                net,
                false,
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("cloud-agent control link")
                    && err.contains("--allow-unlinked-root-rotation"),
                "{net}: {err}"
            );
            // Explicitly opting in succeeds
            ensure_linked_or_allowed_for_root_rotation(&dir.0, &vars, party.as_str(), net, true)
                .unwrap();
        }
        // Unmapped non-control network (e.g. localnet) is allowed without the flag
        ensure_linked_or_allowed_for_root_rotation(
            &dir.0,
            &vars,
            party.as_str(),
            "localnet",
            false,
        )
        .unwrap();

        // Once a local linked control store exists, rotation is allowed without the flag
        let now = agent_control::UtcTime::from_unix_secs(1_700_000_000).unwrap();
        let ctrl_pk = test_keys::ed25519::signing_key("cloud_agent.composite_ops.owner_controller")
            .verifying_key()
            .to_bytes();
        let controller = agent_control::ControllerDescriptor::new(
            agent_control::ControllerKey::Ed25519(ctrl_pk),
            agent_control::Label::parse("Owner").unwrap(),
            agent_control::CapabilitySet::of(&[
                agent_control::Capability::Policy,
                agent_control::Capability::Direct,
                agent_control::Capability::Read,
            ]),
        )
        .unwrap();
        let desc = agent_control::LinkDescriptor::new(
            agent_control::Network::Devnet,
            agent_control::LinkPurpose::Link,
            agent_control::OwnerAccount::new(1).unwrap(),
            Some(party.clone()),
            agent_control::Nonce16([0x52; 16]),
            now.checked_add_secs(86_400).unwrap(),
            vec![controller],
        )
        .unwrap();
        let state0 = agent_control::ControlState::empty(
            agent_control::Network::Devnet,
            party.clone(),
            signer.public_key(),
        );
        let pending = agent_control::EntryBuilder::new(&state0)
            .link(
                &desc.encode().unwrap(),
                &desc.commitment().unwrap(),
                &agent_control::RpPolicy::for_network(agent_control::Network::Devnet),
                false,
                now,
            )
            .unwrap();
        let signed = signer.sign_control_entry(&pending).unwrap();
        let store = agent_logic::control_store::ControlStore::open(
            &dir.0,
            agent_control::Network::Devnet,
            &party,
        );
        let lock = store.lock().await.unwrap();
        store.append(&lock, &[signed], &[]).unwrap();
        drop(lock);

        ensure_linked_or_allowed_for_root_rotation(&dir.0, &vars, party.as_str(), "devnet", false)
            .unwrap();
    }

    #[test]
    fn pending_hosting_offset_map_and_legacy_fallback_r4_3() {
        let dir = TempDir::new("r4-3-pending-offset");

        // Legacy single-object JSON is loaded transparently
        let offset_path = pending_hosting_offset_path(&dir.0);
        let legacy = serde_json::json!({
            "participant_uid": "PAR::ext1::1220aaaa",
            "serial": 2,
            "begin_offset_exclusive": 420
        });
        write_file_mode_0600(&offset_path, &serde_json::to_vec_pretty(&legacy).unwrap()).unwrap();
        let loaded = load_pending_hosting_offset(&dir.0, "ext1::1220aaaa").unwrap();
        assert_eq!(loaded.participant_uid, "ext1::1220aaaa");
        assert_eq!(loaded.serial, 2);
        assert_eq!(loaded.begin_offset_exclusive, 420);

        // Saving a second host migrates to map-keyed storage while preserving the first host
        save_pending_hosting_offset(
            &dir.0,
            PendingHostingOffset {
                participant_uid: "PAR::ext2::1220bbbb".to_string(),
                serial: 3,
                begin_offset_exclusive: 999,
            },
        )
        .unwrap();
        assert_eq!(
            load_pending_hosting_offset(&dir.0, "PAR::ext1::1220aaaa")
                .unwrap()
                .begin_offset_exclusive,
            420
        );
        assert_eq!(
            load_pending_hosting_offset(&dir.0, "ext2::1220bbbb")
                .unwrap()
                .begin_offset_exclusive,
            999
        );
        let err = load_pending_hosting_offset(&dir.0, "ext3::1220cccc")
            .unwrap_err()
            .to_string();
        assert!(err.contains("no saved pending offset for ext3::1220cccc"), "{err}");
    }

    #[test]
    fn hosting_state_guards_and_generate_script_decode_serialized_tx_r4_3() {
        let (signer, _) = fresh_composite_signer();
        let (op_p384, op_mldsa) = signer.operational_public_keys().unwrap();
        let op_keys = [op_p384.clone(), op_mldsa.clone()];
        let party_id = "comp-host::1220111111111111111111111111111111111111111111111111111111111111";

        let active_silvana = HostingTarget {
            participant_uid: "silvana::1220aaa".to_string(),
            permission: HostingPermission::Confirmation as i32,
            state: HostingParticipantState::Active as i32,
        };
        let onboarding_ext1 = HostingTarget {
            participant_uid: "ext1::1220bbb".to_string(),
            permission: HostingPermission::Confirmation as i32,
            state: HostingParticipantState::Onboarding as i32,
        };
        let dummy_prop = |serial: u32, serialized_tx: Vec<u8>, tx_hash: Vec<u8>| {
            orderbook_proto::ledger::PreparedTopologyTx {
                tx_kind: "party_to_participant".to_string(),
                serial,
                serialized_tx,
                tx_hash,
                required_signer_fingerprints: Vec::new(),
            }
        };

        // 1. Pending proposal blocks Add, SetThreshold, and Remove
        let state_with_pending = GetPartyTopologyStateResponse {
            party_id: party_id.to_string(),
            synchronizer_id: "sync::1220".to_string(),
            silvana_participant_uid: "silvana::1220aaa".to_string(),
            dnd_serial: 1,
            root_owner_fingerprints: vec!["1220r1".to_string(), "1220r2".to_string()],
            root_threshold: 2,
            ptp_serial: 1,
            confirmation_threshold: 1,
            hosts: vec![active_silvana.clone()],
            operational_keys: Vec::new(),
            operational_threshold: 2,
            pending_proposals: vec![dummy_prop(2, Vec::new(), vec![0xaa; 34])],
            ledger_end_offset: 100,
        };
        assert!(ensure_no_conflicting_hosting_state(&state_with_pending, None, "add").is_err());
        assert!(
            ensure_no_conflicting_hosting_state(&state_with_pending, None, "set-threshold")
                .is_err()
        );
        assert!(
            ensure_no_conflicting_hosting_state(
                &state_with_pending,
                Some("ext1::1220bbb"),
                "remove"
            )
            .is_err()
        );

        // 2. Onboarding host blocks Add, SetThreshold, and Remove of another host,
        //    but Remove of the onboarding host itself is allowed!
        let state_with_onboarding = GetPartyTopologyStateResponse {
            hosts: vec![active_silvana.clone(), onboarding_ext1.clone()],
            pending_proposals: Vec::new(),
            ..state_with_pending.clone()
        };
        assert!(ensure_no_conflicting_hosting_state(&state_with_onboarding, None, "add").is_err());
        assert!(
            ensure_no_conflicting_hosting_state(&state_with_onboarding, None, "set-threshold")
                .is_err()
        );
        assert!(
            ensure_no_conflicting_hosting_state(
                &state_with_onboarding,
                Some("silvana::1220aaa"),
                "remove"
            )
            .is_err()
        );
        ensure_no_conflicting_hosting_state(
            &state_with_onboarding,
            Some("ext1::1220bbb"),
            "remove",
        )
        .unwrap();

        // 3. generate-script at serial=1 decodes Canton v31 serialized_tx even when state.hosts is empty!
        let inner_v31 = PtpTopologyTransactionV31Proto {
            operation: 1,
            serial: 1,
            mapping: Some(PtpTopologyMappingV31Proto {
                party_to_participant: Some(PtpPartyToParticipantV31Proto {
                    party: party_id.to_string(),
                    threshold: 2,
                    participants: vec![
                        PtpHostingParticipantV31Proto {
                            participant_uid: "PAR::silvana::1220aaa".to_string(),
                            permission: 2,
                            state: 4, // ACTIVE
                        },
                        PtpHostingParticipantV31Proto {
                            participant_uid: "PAR::ext1::1220bbb".to_string(),
                            permission: 2,
                            state: 4, // ACTIVE
                        },
                        PtpHostingParticipantV31Proto {
                            participant_uid: "PAR::ext2::1220ccc".to_string(),
                            permission: 3,
                            state: 4, // ACTIVE
                        },
                    ],
                    party_signing_keys: Some(PtpSigningKeysWithThresholdProto {
                        keys: vec![
                            PtpSigningPublicKeyProto {
                                public_key: op_p384.as_bytes().to_vec(),
                            },
                            PtpSigningPublicKeyProto {
                                public_key: op_mldsa.as_bytes().to_vec(),
                            },
                        ],
                        threshold: 2,
                    }),
                }),
            }),
        }
        .encode_to_vec();
        let serialized_v31 = PtpUntypedVersionedMessage {
            data: Some(inner_v31),
            version: 31,
        }
        .encode_to_vec();
        let hash_v31 = agent_logic::topology_verify::topology_transaction_hash(&serialized_v31);

        let state_serial1 = GetPartyTopologyStateResponse {
            ptp_serial: 0,
            confirmation_threshold: 1,
            hosts: Vec::new(),
            pending_proposals: vec![dummy_prop(1, serialized_v31.clone(), hash_v31.to_vec())],
            ..state_with_pending.clone()
        };
        let params = build_generate_script_bundle_params(
            &state_serial1,
            1,
            "PAR::ext1::1220bbb",
            "observe", // decoded tx takes precedence (CONFIRMATION)
            true,      // decoded tx takes precedence (onboarding=false)
            Some(1),   // decoded tx takes precedence (threshold=2)
            &op_keys,
            vec!["pkg-1".to_string()],
        )
        .unwrap();
        assert_eq!(params.serial, 1);
        assert_eq!(params.proposal_tx_hash_hex, hex::encode(hash_v31));
        assert_eq!(params.target_participant_uid, "ext1::1220bbb");
        assert_eq!(params.target_permission, "PARTICIPANT_PERMISSION_CONFIRMATION");
        assert!(!params.target_onboarding_flag);
        assert_eq!(params.confirmation_threshold, 2);
        assert_eq!(
            params.other_hosts,
            vec![
                PinnedHost {
                    uid: "silvana::1220aaa".to_string(),
                    permission: "PARTICIPANT_PERMISSION_CONFIRMATION".to_string(),
                },
                PinnedHost {
                    uid: "ext2::1220ccc".to_string(),
                    permission: "PARTICIPANT_PERMISSION_OBSERVATION".to_string(),
                },
            ]
        );
        assert_eq!(
            params.operational_key_fingerprints,
            vec![op_p384.canton_fingerprint(), op_mldsa.canton_fingerprint()]
        );

        // 4. Hash mismatch on serialized_tx is rejected
        let mut wrong_hash = hash_v31;
        wrong_hash[33] ^= 0xff;
        let state_bad_hash = GetPartyTopologyStateResponse {
            pending_proposals: vec![dummy_prop(1, serialized_v31.clone(), wrong_hash.to_vec())],
            ..state_serial1.clone()
        };
        let err = build_generate_script_bundle_params(
            &state_bad_hash,
            1,
            "ext1::1220bbb",
            "confirm",
            false,
            None,
            &op_keys,
            Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("hash mismatch"), "{err}");

        // 5. Empty serialized_tx with empty state.hosts (serial=1) is refused cleanly
        let state_empty_s1 = GetPartyTopologyStateResponse {
            pending_proposals: vec![dummy_prop(1, Vec::new(), hash_v31.to_vec())],
            ..state_serial1.clone()
        };
        let err = build_generate_script_bundle_params(
            &state_empty_s1,
            1,
            "ext1::1220bbb",
            "confirm",
            false,
            None,
            &op_keys,
            Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("EXPECTED_OTHER_HOSTS"), "{err}");

        // 6. Conflicting pending proposals (>1) and other Onboarding host are refused
        let state_conflicting = GetPartyTopologyStateResponse {
            pending_proposals: vec![
                dummy_prop(1, serialized_v31.clone(), hash_v31.to_vec()),
                dummy_prop(2, Vec::new(), vec![0xbb; 34]),
            ],
            ..state_serial1.clone()
        };
        let err = build_generate_script_bundle_params(
            &state_conflicting,
            1,
            "ext1::1220bbb",
            "confirm",
            false,
            None,
            &op_keys,
            Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("conflicting pending"), "{err}");

        let state_other_onboarding = GetPartyTopologyStateResponse {
            hosts: vec![active_silvana, onboarding_ext1],
            pending_proposals: vec![dummy_prop(1, serialized_v31, hash_v31.to_vec())],
            ..state_serial1
        };
        let err = build_generate_script_bundle_params(
            &state_other_onboarding,
            1,
            "ext2::1220ccc",
            "observe",
            false,
            None,
            &op_keys,
            Vec::new(),
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("ONBOARDING"), "{err}");
    }

    #[test]
    fn recovered_begin_offset_prefers_pre_activation_fallback_r4_7() {
        // Pre-activation fallback (> 0) MUST win even when live ledger_end_offset advanced past it
        assert_eq!(recovered_begin_offset_exclusive(150, 220), 150);
        assert_eq!(recovered_begin_offset_exclusive(150, 150), 150);
        assert_eq!(recovered_begin_offset_exclusive(150, 100), 150);
        // When fallback is 0 or negative, fall back to live ledger_end_offset
        assert_eq!(recovered_begin_offset_exclusive(0, 220), 220);
        assert_eq!(recovered_begin_offset_exclusive(-1, 220), 220);
    }
}
