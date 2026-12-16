//! Composite 2-of-2 (`ECDSA P-384 + FIPS 204 ML-DSA-65`) onboarding, key rotation,
//! cold-root detachment, and multi-node hosting CLI operations.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::ffi::OsStr;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use clap::Subcommand;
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
    SubmitCompositeOnboardingSignaturesRequest,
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
    skip_onboarding_invite_link, split_onboarding_invite, start_usdcx_onboarding, upsert_env_value,
    wait_usdcx_onboarding_confirmation, write_party_agent, write_server_config_to_env,
};

/// Subcommands under `cloud-agent key`.
#[derive(Subcommand, Debug, Clone)]
pub enum KeyCommands {
    /// Display root & operational key fingerprints, specs, DND/PTP serials, cold-root status, and session ID
    Status,
    /// Zero-downtime operational 2-of-2 (P-384 + ML-DSA-65) key rotation (serial + 1)
    #[command(after_help = SIGN_SERIAL_HELP)]
    RotateOperational {
        /// Path to cold-storage root keys `.env` file when root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
    },
    /// Root 2-of-2 (P-384 + ML-DSA-65) key rotation (DND serial + 1; PartyId stays permanent)
    RotateRoot {
        /// Path to current cold-storage root keys `.env` file when root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
        /// New file (mode `0600`) for the new root private keys instead of `.env`; an existing file is never replaced
        #[arg(long)]
        detach_out: Option<PathBuf>,
    },
    /// Move PARTY_AGENT_ROOT_*_PRIVATE_KEY out of `.env` into a `0600` cold backup file
    DetachRoot {
        /// New file for the detached root private keys (mode `0600`); an existing file is never replaced
        #[arg(long)]
        out: PathBuf,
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
fn normalize_participant_uid_arg(raw: &str) -> String {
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

/// If `op_cert` exists and `signer.is_composite()`, load and register it into `SessionManager`
/// so 1-hour `silvana.agent-session.v2` minting works automatically, and record its path for
/// hot-reload after root rotation.
pub fn try_load_op_cert_into_session_manager(op_cert: &Path, signer: &AgentSigner) -> Result<()> {
    if !signer.is_composite() {
        return Ok(());
    }
    SessionManager::set_composite_op_cert_path(&signer.public_key(), op_cert.to_path_buf());
    if op_cert.is_file() {
        let raw = std::fs::read(op_cert)
            .with_context(|| format!("failed to read {}", op_cert.display()))?;
        let bundle: OpCertBundle = serde_json::from_slice(&raw)
            .with_context(|| format!("failed to parse {}", op_cert.display()))?;
        SessionManager::set_composite_op_cert(&signer.public_key(), bundle);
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

enum RegisterCompositeOutcome {
    AlreadyAllocated(String),
    NeedsSignatures(Box<orderbook_proto::ledger::RegisterCompositeAgentResponse>),
}

/// Inspect a `RegisterCompositeAgent` RPC outcome and return `AlreadyAllocated(party_id)` when the
/// server reports the party is already allocated (`TopologyCreated` / `Onboarded` or legacy
/// `AlreadyExists`), `NeedsSignatures(resp)` when Phase-2 topology signing is still required
/// (`SignatureRequired`), or `Err` on refusal.
fn classify_register_composite_outcome(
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

fn descriptor_for(pk: &PartyPublicKey) -> PublicKeyDescriptor {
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

fn canton_perm_i32(permission: i32) -> i32 {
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

/// Env file `text` after `updates`, set in order as [`upsert_env_value`] sets them.
fn env_after_updates(text: &str, updates: &[(&str, &str)]) -> Zeroizing<String> {
    let mut after = Zeroizing::new(text.to_owned());
    for (key, value) in updates {
        after = crate::upserted_env_text(&after, key, value);
    }
    after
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
    let mut after = env_after_updates(text, updates);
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
                participant_uid: h.participant_uid.clone(),
                permission,
                onboarding,
            })
        })
        .collect()
}

/// The server's current PartyToParticipant mapping.
fn current_ptp(state: &GetPartyTopologyStateResponse) -> Result<PartyToParticipantSummary> {
    Ok(PartyToParticipantSummary {
        party: state.party_id.clone(),
        serial: state.ptp_serial,
        confirmation_threshold: state.confirmation_threshold,
        hosts: hosts_from_state(&state.hosts)?,
    })
}

/// Refuses a prepared transaction whose serials are not the live serial and the one after it.
fn ensure_next_serial(what: &str, live: u32, prepared: (u32, u32)) -> Result<()> {
    let (current, next) = prepared;
    ensure!(
        current == live && live.checked_add(1) == Some(next),
        "the server prepared {what} serial {current} -> {next}, but the live serial is {live}; \
         nothing was signed; run the command again"
    );
    Ok(())
}

/// The hosts after adding `added`; refused when it already hosts the party.
fn hosts_after_add(current: &[ExpectedHost], added: ExpectedHost) -> Result<Vec<ExpectedHost>> {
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
fn hosts_after_remove(current: &[ExpectedHost], uid: &str) -> Result<Vec<ExpectedHost>> {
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
#[derive(Clone, Copy, Debug)]
enum RotationKind {
    Root,
    Operational,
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
fn refused_before_submission(e: &anyhow::Error) -> bool {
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
         folder. While the rpc lacks it, no command uploads it (`cloud-agent control sync` and \
         `control restore` refuse, as the rpc's log ends under the previous key), and the agent \
         does not start if AGENT_CONTROL_HEAD is set{refused}",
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

/// Removes the root private key lines from `env_file`, then reads it again and requires no
/// root private key there, by name or by one of `values`.
fn remove_root_private_keys(env_file: &Path, values: &[&str]) -> Result<()> {
    if !env_file.exists() {
        return Ok(());
    }
    let env_text = Zeroizing::new(std::fs::read_to_string(env_file)?);
    write_file_mode_0600(
        env_file,
        strip_env_keys(&env_text, &ROOT_PRIVATE_KEY_VARS).as_bytes(),
    )?;
    let written = Zeroizing::new(std::fs::read_to_string(env_file)?);
    ensure_no_root_private_key(&written, values)
        .with_context(|| format!("{} still holds a root private key", env_file.display()))
}

fn lookup_from_file_vars(vars: &crate::env::FileVars, name: &str) -> Option<String> {
    vars.get(name)
        .map(str::to_string)
        .or_else(|| std::env::var(name).ok().filter(|v| !v.trim().is_empty()))
}

fn load_composite_signer_from_env_file(
    env_file: &Path,
    root_keys_file: Option<&Path>,
) -> Result<(AgentSigner, crate::env::FileVars)> {
    let vars = crate::env::FileVars::load_if_exists(env_file)?;
    let mut sealed = load_composite_party_key_from_lookup(&|name| lookup_from_file_vars(&vars, name))?
        .ok_or_else(|| {
            anyhow!("current agent is not configured with PARTY_AGENT_KEY_SPEC=composite")
        })?;
    if let Some(path) = root_keys_file {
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
        let r_p384 = match decode_party_private_key(r_p384_raw)? {
            SealedPartyKey::EcP384(s) => s,
            _ => bail!(
                "PARTY_AGENT_ROOT_P384_PRIVATE_KEY in {} is not P-384",
                path.display()
            ),
        };
        let r_mldsa = match decode_party_private_key(r_mldsa_raw)? {
            k @ (SealedPartyKey::MlDsa65Seed(_) | SealedPartyKey::MlDsa65Expanded(_)) => k,
            _ => bail!(
                "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY in {} is not ML-DSA-65",
                path.display()
            ),
        };
        if let SealedPartyKey::CompositeP384MlDsa65(ref mut comp) = sealed {
            let derived_p384 = derive_party_public_key(&SealedPartyKey::EcP384(r_p384.clone()))?;
            let derived_mldsa = derive_party_public_key(&r_mldsa)?;
            ensure!(
                derived_p384 == PartyPublicKey::EcP384(comp.root_p384_spki)
                    && derived_mldsa == PartyPublicKey::MlDsa65(comp.root_mldsa65_spki),
                "root private keys in {} do not match pinned root public keys in .env",
                path.display()
            );
            comp.root_p384 = Some(r_p384);
            comp.root_mldsa65 = Some(Box::new(r_mldsa));
        }
    }
    let signer = agent_logic::signer::resolve(&sealed)?;
    Ok((signer, vars))
}

/// Opens the topology client of the party in `vars`; `op_cert` is the op-cert.json to load.
async fn connect_topology_client(
    op_cert: &Path,
    vars: &crate::env::FileVars,
    signer: &AgentSigner,
) -> Result<(String, String, String, DAppProviderClient)> {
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
    let node_name = lookup_from_file_vars(vars, "NODE_NAME").filter(|s| !s.trim().is_empty());
    try_load_op_cert_into_session_manager(op_cert, signer)?;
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
        None,
    )
    .await?;
    Ok((party_id, network, grpc_url, client))
}

/// A rotate_agent_key entry for `new_key` at `serial`, with its store and network, when this
/// composite agent is linked in `agent-control`; `None` when it is not.
fn control_rotation_entry(
    base_dir: &Path,
    vars: &crate::env::FileVars,
    party_id_str: &str,
    network_str: &str,
    new_key: agent_control::AgentKey,
    serial: u32,
) -> Result<
    Option<(
        agent_logic::control_store::ControlStore,
        agent_control::Network,
        agent_control::PendingEntry,
    )>,
> {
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
    if !store.exists() && !has_marker {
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
    let now_secs = i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs(),
    )
    .unwrap_or(0);
    let now = agent_control::UtcTime::from_unix_secs(now_secs)
        .ok_or_else(|| anyhow!("invalid system clock for control rotation entry"))?;
    let pending = agent_control::EntryBuilder::new(&state)
        .rotate_agent_key(new_key, u64::from(serial), now)
        .map_err(|e| anyhow!("failed building rotate_agent_key control entry: {}", e.code_name()))?;
    Ok(Some((store, ctrl_net, pending)))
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
    control_rotation_entry(base_dir, vars, party_id, network, new_signer.public_key(), serial)
        .map(|_| ())
        .map_err(|e| anyhow!("{e:#}; nothing was signed"))
}

/// If this composite agent is linked in `agent-control`, append and upload a `RotateAgentKey`
/// entry signed by `old_signer` + `new_signer`, and advance `AGENT_CONTROL_HEAD`.
#[allow(clippy::too_many_arguments)]
async fn maybe_append_control_rotation(
    base_dir: &Path,
    env_file: &Path,
    vars: &crate::env::FileVars,
    party_id_str: &str,
    network_str: &str,
    grpc_url: &str,
    old_signer: &AgentSigner,
    new_signer: &AgentSigner,
    new_sealed_key: SealedPartyKey,
    new_bundle: OpCertBundle,
    active_serial: u32,
) -> Result<()> {
    let Some((store, ctrl_net, pending)) = control_rotation_entry(
        base_dir,
        vars,
        party_id_str,
        network_str,
        new_signer.public_key(),
        active_serial,
    )?
    else {
        return Ok(());
    };
    let signed_entry = old_signer.sign_control_rotation_entry(&pending, new_signer)?;
    let new_head = agent_control::HeadRef {
        seq: signed_entry.entry().seq(),
        hash: *signed_entry.hash(),
    };

    {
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
        let mut ctrl_cfg = BaseConfig::for_sealed_party(
            party_id_str,
            new_sealed_key,
            grpc_url,
            &lookup_from_file_vars(vars, "SYNCHRONIZER_ID").unwrap_or_default(),
            "",
            "",
            &node_name,
            &ledger_pk,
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
    let has_existing_composite = existing_vars
        .get("PARTY_AGENT_KEY_SPEC")
        .is_some_and(|s| s.eq_ignore_ascii_case("composite"));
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
        let composite_key = agent_logic::config::load_composite_party_key_from_lookup(&|k| {
            lookup_from_file_vars(&existing_vars, k)
        })?
        .ok_or_else(|| anyhow!("failed loading existing composite keys from {}", env_file.display()))?;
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

        // Persist keys to .env (mode 0600)
        upsert_env_value(env_file, "PARTY_AGENT_KEY_SPEC", "composite")?;
        upsert_env_value(env_file, "PARTY_AGENT_ROOT_P384_PRIVATE_KEY", root_p384_priv.as_str())?;
        upsert_env_value(env_file, "PARTY_AGENT_ROOT_P384_PUBLIC_KEY", &root_p384_pub)?;
        upsert_env_value(
            env_file,
            "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
            root_mldsa_priv.as_str(),
        )?;
        upsert_env_value(env_file, "PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", &root_mldsa_pub)?;
        upsert_env_value(env_file, "PARTY_AGENT_OP_P384_PRIVATE_KEY", op_p384_priv.as_str())?;
        upsert_env_value(env_file, "PARTY_AGENT_OP_P384_PUBLIC_KEY", &op_p384_pub)?;
        upsert_env_value(
            env_file,
            "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
            op_mldsa_priv.as_str(),
        )?;
        upsert_env_value(env_file, "PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", &op_mldsa_pub)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(env_file, std::fs::Permissions::from_mode(0o600));
        }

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
                // Locally verify ALL 4 Canton topology transactions before signing a single byte!
                let mut expected_hosts = vec![ExpectedHost {
                    participant_uid: reg_resp.silvana_participant_uid.clone(),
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
                            silvana_participant_uid: reg_resp.silvana_participant_uid,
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
        KeyCommands::Status => {
            let (signer, vars) = load_composite_signer_from_env_file(&env_file, None)?;
            let (r_p384, r_mldsa) = signer
                .root_public_keys()
                .ok_or_else(|| anyhow!("missing composite root public keys"))?;
            let (op_p384, op_mldsa) = signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing composite operational public keys"))?;
            let (party_id, _net, _grpc_url, mut client) =
                connect_topology_client(&op_cert_file, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            println!("Party ID:             {party_id}");
            println!("Key Mode:             composite-p384-mldsa65 (2-of-2)");
            println!(
                "Root Keys in .env:    {}",
                if signer.has_root_private_keys() {
                    "online (run `cloud-agent key detach-root` to move to cold storage)"
                } else {
                    "DETACHED (cold root mode)"
                }
            );
            println!("DND Serial:           {}", state.dnd_serial);
            println!("Root P-384 FP:        {}", r_p384.canton_fingerprint());
            println!("Root ML-DSA-65 FP:    {}", r_mldsa.canton_fingerprint());
            println!("PTP Serial:           {}", state.ptp_serial);
            println!("Op P-384 FP:          {}", op_p384.canton_fingerprint());
            println!("Op ML-DSA-65 FP:      {}", op_mldsa.canton_fingerprint());
            if let Some(active) = agent_logic::signer::active_session_for(&signer.public_key()) {
                println!(
                    "Active 1h Session:    {} (expires_at={})",
                    active.session_id(),
                    active.expires_at()
                );
            }
            print_root_key_leftovers(&mut std::io::stdout(), &root_key_leftovers(&env_file, &[]));
            Ok(())
        }
        KeyCommands::DetachRoot { out } => run_detach_root(&env_file, &out, &mut std::io::stdout()),
        KeyCommands::RotateOperational { root_keys_file } => {
            let (signer, vars) =
                load_composite_signer_from_env_file(&env_file, root_keys_file.as_deref())?;
            ensure!(
                signer.has_root_private_keys(),
                "root private keys are required for key rotation; pass --root-keys-file <PATH>"
            );
            let (party_id, network, grpc_url, mut client) =
                connect_topology_client(&op_cert_file, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            let current = current_ptp(&state)?;

            let (new_op_p384_priv, new_op_p384_pub) =
                agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384)?;
            let (new_op_mldsa_priv, new_op_mldsa_pub) =
                agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65)?;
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
            let stage_ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let op_cert_backup = backup_op_cert(&op_cert_file, stage_ts)?;
            let staged_path =
                PathBuf::from(format!("{}.staged-op.{stage_ts}", env_file.display()));
            let staged_body = env_lines(&new_op_pairs);
            write_new_key_file(&staged_path, staged_body.as_bytes(), &new_op_pairs)?;
            let kind = RotationKind::Operational;
            println!("{}", staged_note(kind, &staged_path));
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
            let exec = execute_outcome(executed, kind, prep.next_serial, &staged_path)?;

            let mut env_backup = None;
            let finish = async {
                // Update the op-cert.json in use (preserving existing root_links)
                let prev_links = SessionManager::composite_op_cert(&signer.public_key())
                    .map(|b| b.root_links)
                    .unwrap_or_default();
                let now_secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let op_cert = OperationalKeyCert {
                    network: network.clone(),
                    party_id: party_id.clone(),
                    dnd_serial: exec.active_dnd_serial,
                    ptp_serial: exec.active_ptp_serial,
                    root_p384_public_key: r_p384_pk,
                    root_mldsa65_public_key: r_mldsa_pk,
                    op_p384_public_key: new_op_p384_pk,
                    op_mldsa65_public_key: new_op_mldsa_pk,
                    issued_at: now_secs,
                };
                let op_cert_canonical = op_cert.canonical_bytes()?;
                let op_cert_sig = signer.sign_root_delegation_canonical(&op_cert_canonical)?;
                let new_bundle = OpCertBundle {
                    op_cert_canonical_b64: STANDARD.encode(&op_cert_canonical),
                    op_cert_sig_b64: STANDARD.encode(&op_cert_sig),
                    root_links: prev_links,
                };
                save_op_cert_bundle(&op_cert_file, &new_bundle)?;

                // Rotate the operational keys in .env, after copying the old file
                env_backup = backup_env_file(&env_file)?;
                for (key, value) in &new_op_pairs {
                    upsert_env_value(&env_file, key, value)?;
                }

                // If this agent is linked in agent-control, append + upload RotateAgentKey and advance marker
                maybe_append_control_rotation(
                    base_dir,
                    &env_file,
                    &vars,
                    &party_id,
                    &network,
                    &grpc_url,
                    &signer,
                    &new_op_signer,
                    new_comp,
                    new_bundle,
                    exec.active_ptp_serial,
                )
                .await?;
                // The staged copy is deleted only once .env holds the new keys
                ensure_env_reads_back(&env_file, &new_op_pairs)?;
                Ok::<(), anyhow::Error>(())
            };
            let finished = finish.await;
            finished.map_err(|e| {
                committed_error(
                    e,
                    committed_context(
                        kind,
                        prep.next_serial,
                        &staged_path,
                        op_cert_backup.as_deref(),
                        env_backup.as_deref(),
                    ),
                )
            })?;
            let removed = std::fs::remove_file(&staged_path);
            println!(
                "Operational keys rotated to PTP serial {} (DND serial {}). Restart running agent daemon to load the new .env keys.",
                exec.active_ptp_serial, exec.active_dnd_serial
            );
            for note in rotation_done_notes(
                op_cert_backup.as_deref(),
                env_backup.as_deref(),
                &staged_path,
                removed,
            ) {
                println!("{note}");
            }
            Ok(())
        }
        KeyCommands::RotateRoot {
            root_keys_file,
            detach_out,
        } => {
            let (signer, vars) =
                load_composite_signer_from_env_file(&env_file, root_keys_file.as_deref())?;
            ensure!(
                signer.has_root_private_keys(),
                "current root private keys are required; pass --root-keys-file <PATH>"
            );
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
            ensure!(
                party_id.contains("::"),
                "invalid PARTY_AGENT '{party_id}'"
            );

            let (new_r_p384_priv, new_r_p384_pub) =
                agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384)?;
            let (new_r_mldsa_priv, new_r_mldsa_pub) =
                agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65)?;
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
                ensure_new_key_file(detach, &env_file, "nothing was signed")?;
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
            let stage_ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let op_cert_backup = backup_op_cert(&op_cert_file, stage_ts)?;
            let staged_path =
                PathBuf::from(format!("{}.staged-root.{stage_ts}", env_file.display()));
            let staged_body = env_lines(&new_root_pairs);
            write_new_key_file(&staged_path, staged_body.as_bytes(), &new_root_pairs)?;
            let kind = RotationKind::Root;
            println!("{}", staged_note(kind, &staged_path));
            let executed = client
                .execute_key_rotation(
                    RotationTarget::Root,
                    prep.next_serial,
                    new_descs,
                    2,
                    signed_txs,
                )
                .await;
            let exec = execute_outcome(executed, kind, prep.next_serial, &staged_path)?;

            let mut env_backup = None;
            let finish = async {
                // Append RootRotationLink and re-sign op-cert.json under new root quorum
                let (old_r_p384, old_r_mldsa) = signer
                    .root_public_keys()
                    .ok_or_else(|| anyhow!("missing old root keys"))?;
                let (op_p384_pk, op_mldsa_pk) = signer
                    .operational_public_keys()
                    .ok_or_else(|| anyhow!("missing operational keys"))?;
                let now_secs = SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .unwrap_or_default()
                    .as_secs();
                let link = RootRotationLink {
                    network: network.clone(),
                    party_id: party_id.clone(),
                    from_dnd_serial: state.dnd_serial,
                    to_dnd_serial: exec.active_dnd_serial,
                    old_root_p384_public_key: old_r_p384,
                    old_root_mldsa65_public_key: old_r_mldsa,
                    new_root_p384_public_key: new_r_p384_pk.clone(),
                    new_root_mldsa65_public_key: new_r_mldsa_pk.clone(),
                    issued_at: now_secs,
                };
                let link_canonical = link.canonical_bytes()?;
                let old_root_sig = signer.sign_root_delegation_canonical(&link_canonical)?;
                let new_root_sig = new_root_signer.sign_root_delegation_canonical(&link_canonical)?;
                let mut root_links = SessionManager::composite_op_cert(&signer.public_key())
                    .map(|b| b.root_links)
                    .unwrap_or_default();
                root_links.push(PersistedRootLink {
                    link_canonical_b64: STANDARD.encode(&link_canonical),
                    old_root_sig_b64: STANDARD.encode(&old_root_sig),
                    new_root_sig_b64: STANDARD.encode(&new_root_sig),
                });
                let op_cert = OperationalKeyCert {
                    network: network.clone(),
                    party_id: party_id.clone(),
                    dnd_serial: exec.active_dnd_serial,
                    ptp_serial: exec.active_ptp_serial,
                    root_p384_public_key: new_r_p384_pk,
                    root_mldsa65_public_key: new_r_mldsa_pk,
                    op_p384_public_key: op_p384_pk,
                    op_mldsa65_public_key: op_mldsa_pk,
                    issued_at: now_secs,
                };
                let op_cert_canonical = op_cert.canonical_bytes()?;
                let op_cert_sig =
                    new_root_signer.sign_root_delegation_canonical(&op_cert_canonical)?;
                let new_bundle = OpCertBundle {
                    op_cert_canonical_b64: STANDARD.encode(&op_cert_canonical),
                    op_cert_sig_b64: STANDARD.encode(&op_cert_sig),
                    root_links,
                };
                save_op_cert_bundle(&op_cert_file, &new_bundle)?;

                // The cold copy of the new root keys is written before .env changes
                if let Some(detach) = detach_out.as_deref() {
                    let body = env_lines(&new_root_private);
                    write_new_key_file(detach, body.as_bytes(), &new_root_private)?;
                }
                // The backup keeps every line, the old root private keys included
                env_backup = backup_env_file(&env_file)?;
                for (key, value) in &env_updates {
                    upsert_env_value(&env_file, key, value)?;
                }
                if detach_out.is_some() {
                    // Remove any prior root private keys from .env so startup never hits pub/priv mismatch
                    remove_root_private_keys(&env_file, &old_root_values)?;
                }

                // If this agent is linked in agent-control, append + upload RotateAgentKey (old_root + new_root PoP)
                maybe_append_control_rotation(
                    base_dir,
                    &env_file,
                    &vars,
                    &party_id,
                    &network,
                    &grpc_url,
                    &signer,
                    &new_root_signer,
                    new_root_sealed,
                    new_bundle,
                    exec.active_dnd_serial,
                )
                .await?;
                // The staged copy is deleted only once the new keys are where they belong
                if let Some(detach) = detach_out.as_deref() {
                    ensure_reads_back(detach, &new_root_private)?;
                }
                ensure_env_reads_back(&env_file, &env_updates)?;
                Ok::<(), anyhow::Error>(())
            };
            let finished = finish.await;
            finished.map_err(|e| {
                committed_error(
                    e,
                    committed_context(
                        kind,
                        prep.next_serial,
                        &staged_path,
                        op_cert_backup.as_deref(),
                        env_backup.as_deref(),
                    ),
                )
            })?;
            let removed = std::fs::remove_file(&staged_path);
            println!(
                "Root keys rotated to DND serial {} (permanent PartyId unchanged: {}).",
                exec.active_dnd_serial, party_id
            );
            for note in rotation_done_notes(
                op_cert_backup.as_deref(),
                env_backup.as_deref(),
                &staged_path,
                removed,
            ) {
                println!("{note}");
            }
            // The staged file is left out: a note above already names it when it is still there.
            if let Some(detach) = detach_out.as_deref() {
                print_root_key_leftovers(
                    &mut std::io::stdout(),
                    &root_key_leftovers(&env_file, &[detach, &staged_path]),
                );
            }
            Ok(())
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
            let resp = client
                .submit_hosting_proposal(
                    true,
                    prep.next_serial,
                    SignedTopologyTx {
                        serialized_tx: tx.serialized_tx,
                        signatures: sigs,
                    },
                )
                .await?;
            ensure!(resp.success, "SubmitHostingProposal failed: {}", resp.message);

            let bundle_dir = out_dir
                .unwrap_or_else(|| base_dir.join(format!("hosting-bundle-s{}", resp.serial)));
            let other_hosts: Vec<PinnedHost> = state
                .hosts
                .iter()
                .map(|h| PinnedHost {
                    uid: h.participant_uid.clone(),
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
            if is_confirm && prep.begin_offset_exclusive > 0 {
                let offset_record = serde_json::json!({
                    "participant_uid": participant_uid,
                    "serial": resp.serial,
                    "begin_offset_exclusive": prep.begin_offset_exclusive,
                });
                let offset_path = pending_hosting_offset_path(base_dir);
                if let Some(parent) = offset_path.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::write(&offset_path, serde_json::to_vec_pretty(&offset_record)?)?;
            }
            println!(
                "Hosting proposal submitted (serial={}, tx_hash={}, pre_activation_begin_offset={}).\nAuditable bundle written to {}",
                resp.serial,
                hex::encode(&resp.tx_hash),
                prep.begin_offset_exclusive,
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
                None => {
                    let offset_path = pending_hosting_offset_path(base_dir);
                    let raw = std::fs::read(&offset_path).with_context(|| {
                        format!(
                            "missing --begin-offset-exclusive and could not read {} (pass the pre-activation offset printed by `cloud-agent hosting add`)",
                            offset_path.display()
                        )
                    })?;
                    let saved: serde_json::Value = serde_json::from_slice(&raw)?;
                    let saved_uid = saved
                        .get("participant_uid")
                        .and_then(|v| v.as_str())
                        .unwrap_or_default();
                    let saved_offset = saved
                        .get("begin_offset_exclusive")
                        .and_then(|v| v.as_i64())
                        .unwrap_or(0);
                    ensure!(
                        normalize_participant_uid_arg(saved_uid) == participant_uid
                            && saved_offset > 0,
                        "saved pending offset in {} is for {} (offset={}), not {}; pass --begin-offset-exclusive explicitly",
                        offset_path.display(),
                        saved_uid,
                        saved_offset,
                        participant_uid
                    );
                    saved_offset
                }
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
            std::fs::write(&acs_path, &resp.acs_snapshot_gzip)?;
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
            let resp = client
                .submit_hosting_proposal(
                    false,
                    prep.next_serial,
                    SignedTopologyTx {
                        serialized_tx: tx.serialized_tx,
                        signatures: sigs,
                    },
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
            let resp = client
                .submit_hosting_proposal(
                    false,
                    prep.next_serial,
                    SignedTopologyTx {
                        serialized_tx: tx.serialized_tx,
                        signatures: sigs,
                    },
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
            let proposal = state
                .pending_proposals
                .iter()
                .find(|p| p.serial == serial)
                .ok_or_else(|| {
                    anyhow!("no pending PartyToParticipant proposal with serial {serial}")
                })?;
            let (op_p384, op_mldsa) = signer
                .operational_public_keys()
                .ok_or_else(|| anyhow!("missing composite operational keys"))?;
            let target_perm = if permission == "confirm" {
                "PARTICIPANT_PERMISSION_CONFIRMATION"
            } else {
                "PARTICIPANT_PERMISSION_OBSERVATION"
            };
            let other_hosts: Vec<PinnedHost> = state
                .hosts
                .iter()
                .filter(|h| h.participant_uid != participant_uid)
                .map(|h| PinnedHost {
                    uid: h.participant_uid.clone(),
                    permission: proto_perm_str(h.permission).to_string(),
                })
                .collect();
            write_hosting_bundle(
                &out_dir,
                &HostingBundleParams {
                    party_id: state.party_id,
                    decentralized_ns_owners: state.root_owner_fingerprints,
                    synchronizer_id: state.synchronizer_id,
                    serial,
                    proposal_tx_hash_hex: hex::encode(&proposal.tx_hash),
                    target_participant_uid: participant_uid,
                    target_permission: target_perm.to_string(),
                    target_onboarding_flag: onboarding,
                    confirmation_threshold: confirmation_threshold
                        .unwrap_or(state.confirmation_threshold),
                    other_hosts,
                    operational_key_fingerprints: vec![
                        op_p384.canton_fingerprint(),
                        op_mldsa.canton_fingerprint(),
                    ],
                    required_package_ids,
                    acs_snapshot_sha256: String::new(),
                },
            )?;
            println!(
                "Regenerated auditable bundle for serial {serial} at {}",
                out_dir.display()
            );
            Ok(())
        }
    }
}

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

    fn op_keys() -> [PartyPublicKey; 2] {
        [PartyPublicKey::Ed25519([1; 32]), PartyPublicKey::Ed25519([2; 32])]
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
             that folder. While the rpc lacks it, no command uploads it (`cloud-agent control sync` \
             and `control restore` refuse, as the rpc's log ends under the previous key), and the \
             agent does not start if AGENT_CONTROL_HEAD is set"
        );
        assert!(
            local_entry_context(7, Path::new("/k/control"), Some(4091))
                .ends_with("is set; the rpc refused this entry (code 4091) and refuses it again")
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
        let refused: [(&str, &[(&str, &str)], &str, &str); 10] = [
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
        assert_eq!(env_after_updates(body, &OP_UPDATES).as_str(), written);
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
        ])
        .unwrap();
        assert_eq!(hosts, vec![host("PAR::a::1220aa", 2, true), host("PAR::b::1220bb", 3, false)]);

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
        let both = hosts_after_add(&[a.clone()], b.clone()).unwrap();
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
}
