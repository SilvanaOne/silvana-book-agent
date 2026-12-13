//! Composite 2-of-2 (`ECDSA P-384 + FIPS 204 ML-DSA-65`) onboarding, key rotation,
//! cold-root detachment, and multi-node hosting CLI operations.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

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
use agent_logic::signer::{AgentSigner, OpCertBundle, PersistedRootLink, SessionManager};
use agent_logic::topology_verify::{
    ExpectedHost, verify_composite_onboarding_txs, verify_hosting_update_tx,
    verify_operational_rotation_tx, verify_root_rotation_txs,
};
use message_signing::agent_session::{OperationalKeyCert, RootRotationLink};
use message_signing::{PartyKeySpec, PartyPublicKey};
use orderbook_proto::ledger::{
    HostingParticipantState, HostingPermission, HostingTarget, HostingUpdateKind, MessageSignature,
    PartyKeySpec as ProtoPartyKeySpec, PublicKeyDescriptor, RegisterCompositeAgentRequest,
    RotationTarget, SignedTopologyTx, SubmitCompositeOnboardingSignaturesRequest,
    d_app_provider_service_client::DAppProviderServiceClient,
};

use crate::hosting_script::{
    HostingBundleParams, PinnedHost, update_acs_snapshot_sha256, write_hosting_bundle,
};
use crate::{
    DAppProviderClient, OnboardPolling, OnboardTarget, UsdcxOnboarding, complete_ledger_onboarding,
    complete_pending_after_registration, create_raw_channel, fetch_agent_config, finish_onboarding,
    maybe_write_agent_toml, persist_registration_artifacts, print_pins, split_onboarding_invite,
    upsert_env_value, write_server_config_to_env,
};

/// Subcommands under `cloud-agent key`.
#[derive(Subcommand, Debug, Clone)]
pub enum KeyCommands {
    /// Display root & operational key fingerprints, specs, DND/PTP serials, cold-root status, and session ID
    Status,
    /// Zero-downtime operational 2-of-2 (P-384 + ML-DSA-65) key rotation (serial + 1)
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
        /// Immediately detach the newly generated root private keys into this `0600` file
        #[arg(long)]
        detach_out: Option<PathBuf>,
    },
    /// Move PARTY_AGENT_ROOT_*_PRIVATE_KEY out of `.env` into a `0600` cold backup file
    DetachRoot {
        /// Destination file for detached root private keys (mode `0600`)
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
    SetThreshold {
        /// New confirmation threshold M (1..=confirming hosts)
        #[arg(long)]
        confirmation_threshold: u32,
        /// Path to cold-storage root keys `.env` file when root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
    },
    /// Unilaterally remove a hosting participant (0 signatures required from the removed host)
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
}

fn pending_hosting_offset_path(base_dir: &Path) -> PathBuf {
    base_dir.join("control").join("pending-hosting-offset.json")
}

/// Default location of the public, zero-secret operational delegation bundle (`control/op-cert.json`).
pub fn op_cert_path(base_dir: &Path) -> PathBuf {
    base_dir.join("control").join("op-cert.json")
}

/// If `<base_dir>/control/op-cert.json` exists and `signer.is_composite()`, load and register it
/// into `SessionManager` so 1-hour `silvana.agent-session.v2` minting works automatically.
pub fn try_load_op_cert_into_session_manager(base_dir: &Path, signer: &AgentSigner) -> Result<()> {
    if !signer.is_composite() {
        return Ok(());
    }
    let path = op_cert_path(base_dir);
    if path.is_file() {
        let raw = std::fs::read(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let bundle: OpCertBundle = serde_json::from_slice(&raw)
            .with_context(|| format!("failed to parse {}", path.display()))?;
        SessionManager::set_composite_op_cert(&signer.public_key(), bundle);
    }
    Ok(())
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

fn write_file_mode_0600(path: &Path, content: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, content)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600))?;
    }
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn save_op_cert_bundle_file(path: &Path, bundle: &OpCertBundle) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(bundle)?;
    let tmp = path.with_extension("json.tmp");
    std::fs::write(&tmp, json)?;
    std::fs::rename(&tmp, path)?;
    Ok(())
}

fn backup_env_file(env_file: &Path) -> Result<()> {
    if !env_file.exists() {
        return Ok(());
    }
    let ts = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let backup = PathBuf::from(format!("{}.bak.{ts}", env_file.display()));
    let body = std::fs::read(env_file)?;
    write_file_mode_0600(&backup, &body)?;
    Ok(())
}

fn remove_env_keys(env_file: &Path, keys: &[&str]) -> Result<()> {
    if !env_file.exists() {
        return Ok(());
    }
    let env_text = std::fs::read_to_string(env_file)?;
    let filtered: Vec<&str> = env_text
        .lines()
        .filter(|l| {
            let trimmed = l.trim_start();
            !keys.iter().any(|k| {
                trimmed
                    .strip_prefix(k)
                    .is_some_and(|rest| rest.starts_with('='))
            })
        })
        .collect();
    write_file_mode_0600(env_file, format!("{}\n", filtered.join("\n")).as_bytes())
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

async fn connect_topology_client(
    base_dir: &Path,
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
    try_load_op_cert_into_session_manager(base_dir, signer)?;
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
    use agent_logic::control_store::{ChainNetwork, ControlEnv, ControlStore};

    let cenv = ControlEnv {
        chain: Some(network_str.to_string()),
        marker: lookup_from_file_vars(vars, agent_logic::control_store::MARKER_ENV),
        party: Some(party_id_str.to_string()),
        agent_dir: Some(base_dir.to_path_buf()),
        ..ControlEnv::from_process()
    };
    let ChainNetwork::Mapped(ctrl_net) = cenv.network() else {
        return Ok(());
    };
    let Ok(party_id) = agent_control::PartyId::parse(party_id_str) else {
        return Ok(());
    };
    let store = ControlStore::locate(&cenv, ctrl_net, &party_id)?;
    let has_marker = cenv.marker()?.is_some();
    if !store.exists() && !has_marker {
        return Ok(());
    }
    let Some(snapshot) = store.snapshot()? else {
        ensure!(
            !has_marker,
            "AGENT_CONTROL_HEAD is set but local control store {} is empty; restore control log before rotating keys",
            store.dir().display()
        );
        return Ok(());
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
        .rotate_agent_key(new_signer.public_key(), u64::from(active_serial), now)
        .map_err(|e| anyhow!("failed building rotate_agent_key control entry: {}", e.code_name()))?;
    let signed_entry = old_signer.sign_control_rotation_entry(&pending, new_signer)?;
    let new_head = agent_control::HeadRef {
        seq: signed_entry.entry().seq(),
        hash: *signed_entry.hash(),
    };

    {
        let lock = store.lock().await?;
        store.append(&lock, std::slice::from_ref(&signed_entry), &[])?;
    }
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
    let ledger_pk = lookup_from_file_vars(vars, "LEDGER_SERVICE_PUBLIC_KEY").unwrap_or_default();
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
        .map_err(|e| anyhow!("failed uploading rotate_agent_key entry to orderbook-rpc: {e}"))?;
    crate::control::record_marker(env_file, ctrl_net, new_head)?;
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
        let (signer, vars) = load_composite_signer_from_env_file(env_file, None)?;
        try_load_op_cert_into_session_manager(base_dir, &signer)?;
        let (_, _, _, mut topo_client) = connect_topology_client(base_dir, &vars, &signer).await?;
        let started = tokio::time::Instant::now();
        loop {
            match topo_client.get_party_topology_state().await {
                Ok(st) if st.ptp_serial >= 1 => break,
                Ok(_) | Err(_) if started.elapsed() < polling.limit => {
                    println!(
                        "Waiting for multi-host topology to become active on synchronizer (retrying in {}s)...",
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
        complete_ledger_onboarding(env_file, &target.rpc, Some(&party_id), None).await?;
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
        finish_onboarding(env_file, &target.rpc, Some(&party_id), None, usdcx).await?;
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
            participant_uid: uid.clone(),
            permission: HostingPermission::Confirmation as i32,
            state: HostingParticipantState::Active as i32,
        });
    }
    for uid in &opts.observing_hosts {
        extra_hosts.push(HostingTarget {
            participant_uid: uid.clone(),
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

    let channel = create_raw_channel(&target.rpc).await?;
    let mut client = DAppProviderServiceClient::new(channel);

    // Fetch and persist server config (.env + agent.toml) without swallowing errors
    let cfg = fetch_agent_config(&mut client, target).await?;
    let pins = write_server_config_to_env(env_file, &target.rpc, &cfg)?;
    println!("Server config written to {}", env_file.display());
    print_pins(&pins);
    maybe_write_agent_toml(agent_toml, &cfg, Some(agent_name));

    let reg_resp = client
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
        .await
        .context("RegisterCompositeAgent RPC failed")?
        .into_inner();
    ensure!(
        reg_resp.success,
        "RegisterCompositeAgent refused: {}",
        reg_resp.message
    );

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
    verify_composite_onboarding_txs(
        &tx_pairs,
        &reg_resp.party_id,
        &[root_p384_pk.clone(), root_mldsa_pk.clone()],
        &[op_p384_pk.clone(), op_mldsa_pk.clone()],
        &expected_hosts,
        confirmation_threshold,
    )
    .context("local Canton topology verification refused server transactions")?;

    // Sign each topology tx strictly with its required signer keys (Canton isRootCertificate requires
    // each NamespaceDelegation to carry ONLY its own root key's signature).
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
    let multi_hash_signatures = if let Some(ref mh) = reg_resp.multi_hash {
        signer.sign_topology_tx_hash(mh, true, true)?
    } else {
        Vec::new()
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

    let submit_resp = client
        .submit_composite_onboarding_signatures(SubmitCompositeOnboardingSignaturesRequest {
            waiting_list_id: reg_resp.waiting_list_id,
            party_id: reg_resp.party_id.clone(),
            signed_transactions: signed_txs,
            multi_hash_signatures,
            request_signatures: submit_sigs,
        })
        .await
        .context("SubmitCompositeOnboardingSignatures RPC failed")?
        .into_inner();
    ensure!(
        submit_resp.success,
        "SubmitCompositeOnboardingSignatures refused: {}",
        submit_resp.message
    );

    // Record PARTY_AGENT & sign initial public zero-secret control/op-cert.json
    upsert_env_value(env_file, "PARTY_AGENT", &submit_resp.party_id)?;
    let network = target
        .network
        .clone()
        .unwrap_or_else(|| "devnet".to_string());
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let op_cert = OperationalKeyCert {
        network,
        party_id: submit_resp.party_id.clone(),
        dnd_serial: 1,
        ptp_serial: 1,
        root_p384_public_key: root_p384_pk.clone(),
        root_mldsa65_public_key: root_mldsa_pk.clone(),
        op_p384_public_key: op_p384_pk.clone(),
        op_mldsa65_public_key: op_mldsa_pk.clone(),
        issued_at: now_secs,
    };
    let op_cert_canonical = op_cert.canonical_bytes()?;
    let op_cert_sig = signer.sign_root_delegation_canonical(&op_cert_canonical)?;
    let bundle = OpCertBundle {
        op_cert_canonical_b64: STANDARD.encode(&op_cert_canonical),
        op_cert_sig_b64: STANDARD.encode(&op_cert_sig),
        root_links: Vec::new(),
    };
    save_op_cert_bundle_file(&op_cert_path(base_dir), &bundle)?;
    SessionManager::set_composite_op_cert(&signer.public_key(), bundle);

    // If multi-host onboarding (`serial = 1`), emit auditable TypeScript bundle(s) for each external host
    if submit_resp.awaiting_external_hosts && !extra_hosts.is_empty() {
        let ptp_hash_hex = submit_resp
            .ptp_proposal_tx_hash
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
                uid: reg_resp.silvana_participant_uid.clone(),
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
                    party_id: submit_resp.party_id.clone(),
                    decentralized_ns_owners: vec![
                        root_p384_pk.canton_fingerprint(),
                        root_mldsa_pk.canton_fingerprint(),
                    ],
                    synchronizer_id: reg_resp.synchronizer_id.clone(),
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
        link_commitment.is_some().then_some(invite_code.trim()),
    )?;

    println!("Composite party created: {}", submit_resp.party_id);
    println!(
        "Operational delegation cert saved to {}",
        op_cert_path(base_dir).display()
    );

    // If external hosts must authorize the serial=1 PartyToParticipant proposal, wait until it
    // becomes effective on the synchronizer (or let the user re-run onboard later to resume).
    if submit_resp.awaiting_external_hosts {
        println!(
            "\nAwaiting external host authorization (`node --experimental-strip-types join-hosting.ts --authorize`)..."
        );
        let fresh_vars = crate::env::FileVars::load_if_exists(env_file)?;
        let (_, _, _, mut topo_client) =
            connect_topology_client(base_dir, &fresh_vars, &signer).await?;
        let started = tokio::time::Instant::now();
        loop {
            match topo_client.get_party_topology_state().await {
                Ok(st) if st.ptp_serial >= 1 => {
                    println!("Multi-host serial=1 topology is now active on the synchronizer!");
                    break;
                }
                Ok(_) | Err(_) if started.elapsed() < polling.limit => {
                    tokio::time::sleep(polling.interval).await;
                }
                _ => {
                    bail!(
                        "Party {} is registered and hosting bundle(s) were written, but external host \
                         authorization did not complete within {}s. Once external hosts run \
                         `join-hosting.ts --authorize`, re-run `cloud-agent onboard --key-spec composite` \
                         to resume ledger onboarding without overwriting keys.",
                        submit_resp.party_id,
                        polling.limit.as_secs()
                    );
                }
            }
        }
    }

    // Complete ledger onboarding (Splice CC preapproval, CIP-56 preapprovals, UserService, DevNet
    // faucet, 250 CC prepaid traffic top-up), interactive seq=1 dual-quorum invite Link, and USDCx.
    complete_ledger_onboarding(env_file, &target.rpc, Some(&submit_resp.party_id), None).await?;
    let _ = complete_pending_after_registration(env_file, &target.rpc, None, false).await?;
    finish_onboarding(
        env_file,
        &target.rpc,
        Some(&submit_resp.party_id),
        None,
        usdcx,
    )
    .await?;
    Ok(submit_resp.party_id)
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
                connect_topology_client(base_dir, &vars, &signer).await?;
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
            Ok(())
        }
        KeyCommands::DetachRoot { out } => {
            let vars = crate::env::FileVars::load_if_exists(&env_file)?;
            let r_p384 = vars
                .get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY")
                .ok_or_else(|| anyhow!("PARTY_AGENT_ROOT_P384_PRIVATE_KEY not found in .env"))?;
            let r_mldsa = vars
                .get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY")
                .ok_or_else(|| anyhow!("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY not found in .env"))?;
            let backup_body = format!(
                "# Detached composite root private keys (keep offline in cold storage)\n\
                 PARTY_AGENT_ROOT_P384_PRIVATE_KEY={r_p384}\n\
                 PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY={r_mldsa}\n"
            );
            write_file_mode_0600(&out, backup_body.as_bytes())?;
            backup_env_file(&env_file)?;
            let env_text = std::fs::read_to_string(&env_file)?;
            let filtered: Vec<&str> = env_text
                .lines()
                .filter(|l| {
                    let t = l.trim_start();
                    !t.starts_with("PARTY_AGENT_ROOT_P384_PRIVATE_KEY=")
                        && !t.starts_with("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY=")
                })
                .collect();
            write_file_mode_0600(&env_file, format!("{}\n", filtered.join("\n")).as_bytes())?;
            println!(
                "Root private keys detached to {} (mode 0600) and removed from {}. Root public keys remain pinned.",
                out.display(),
                env_file.display()
            );
            Ok(())
        }
        KeyCommands::RotateOperational { root_keys_file } => {
            let (signer, vars) =
                load_composite_signer_from_env_file(&env_file, root_keys_file.as_deref())?;
            ensure!(
                signer.has_root_private_keys(),
                "root private keys are required for key rotation; pass --root-keys-file <PATH>"
            );
            let (party_id, network, grpc_url, mut client) =
                connect_topology_client(base_dir, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;

            let (new_op_p384_priv, new_op_p384_pub) =
                agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384)?;
            let (new_op_mldsa_priv, new_op_mldsa_pub) =
                agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65)?;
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
            let expected_hosts: Vec<ExpectedHost> = state
                .hosts
                .iter()
                .map(|h| ExpectedHost {
                    participant_uid: h.participant_uid.clone(),
                    permission: canton_perm_i32(h.permission),
                    onboarding: h.state == HostingParticipantState::Onboarding as i32,
                })
                .collect();
            verify_operational_rotation_tx(
                &tx.serialized_tx,
                &tx.tx_hash,
                &party_id,
                prep.next_serial,
                &[new_op_p384_pk.clone(), new_op_mldsa_pk.clone()],
                &expected_hosts,
                state.confirmation_threshold,
            )?;

            // Stage newly generated operational keys to a 0600 backup BEFORE Canton commit
            let stage_ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let staged_path =
                PathBuf::from(format!("{}.staged-op.{stage_ts}", env_file.display()));
            let staged_body = format!(
                "PARTY_AGENT_OP_P384_PRIVATE_KEY={}\nPARTY_AGENT_OP_P384_PUBLIC_KEY={new_op_p384_pub}\n\
                 PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY={}\nPARTY_AGENT_OP_MLDSA65_PUBLIC_KEY={new_op_mldsa_pub}\n",
                new_op_p384_priv.as_str(),
                new_op_mldsa_priv.as_str(),
            );
            write_file_mode_0600(&staged_path, staged_body.as_bytes())?;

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
            let mut sigs = signer.sign_topology_tx_hash(&tx.tx_hash, true, false)?;
            sigs.extend(new_op_signer.sign_topology_tx_hash(&tx.tx_hash, false, true)?);
            let exec = client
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
                .await?;
            ensure!(exec.success, "ExecuteKeyRotation failed: {}", exec.message);

            // Update control/op-cert.json (preserving existing root_links)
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
            save_op_cert_bundle_file(&op_cert_path(base_dir), &new_bundle)?;

            // Atomically rotate operational keys in .env (with timestamped backup)
            backup_env_file(&env_file)?;
            upsert_env_value(
                &env_file,
                "PARTY_AGENT_OP_P384_PRIVATE_KEY",
                new_op_p384_priv.as_str(),
            )?;
            upsert_env_value(&env_file, "PARTY_AGENT_OP_P384_PUBLIC_KEY", &new_op_p384_pub)?;
            upsert_env_value(
                &env_file,
                "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
                new_op_mldsa_priv.as_str(),
            )?;
            upsert_env_value(
                &env_file,
                "PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY",
                &new_op_mldsa_pub,
            )?;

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
            let _ = std::fs::remove_file(&staged_path);
            println!(
                "Operational keys rotated to PTP serial {} (DND serial {}). Restart running agent daemon to load the new .env keys.",
                exec.active_ptp_serial, exec.active_dnd_serial
            );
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
            let (party_id, network, grpc_url, mut client) =
                connect_topology_client(base_dir, &vars, &signer).await?;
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

            let prep = client
                .prepare_key_rotation(RotationTarget::Root, new_descs.clone(), 2)
                .await?;
            let tx_pairs: Vec<(Vec<u8>, Vec<u8>)> = prep
                .topology_transactions
                .iter()
                .map(|t| (t.serialized_tx.clone(), t.tx_hash.clone()))
                .collect();
            verify_root_rotation_txs(
                &tx_pairs,
                &party_id,
                prep.next_serial,
                &[new_r_p384_pk.clone(), new_r_mldsa_pk.clone()],
            )?;

            // Stage newly generated root keys to a 0600 backup BEFORE Canton commit
            let stage_ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let staged_path =
                PathBuf::from(format!("{}.staged-root.{stage_ts}", env_file.display()));
            let staged_body = format!(
                "PARTY_AGENT_ROOT_P384_PRIVATE_KEY={}\nPARTY_AGENT_ROOT_P384_PUBLIC_KEY={new_r_p384_pub}\n\
                 PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY={}\nPARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY={new_r_mldsa_pub}\n",
                new_r_p384_priv.as_str(),
                new_r_mldsa_priv.as_str(),
            );
            write_file_mode_0600(&staged_path, staged_body.as_bytes())?;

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

            let exec = client
                .execute_key_rotation(
                    RotationTarget::Root,
                    prep.next_serial,
                    new_descs,
                    2,
                    signed_txs,
                )
                .await?;
            ensure!(
                exec.success,
                "ExecuteKeyRotation (root) failed: {}",
                exec.message
            );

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
            save_op_cert_bundle_file(&op_cert_path(base_dir), &new_bundle)?;

            backup_env_file(&env_file)?;
            upsert_env_value(&env_file, "PARTY_AGENT_ROOT_ROTATED", "1")?;
            upsert_env_value(&env_file, "PARTY_AGENT_ROOT_P384_PUBLIC_KEY", &new_r_p384_pub)?;
            upsert_env_value(
                &env_file,
                "PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY",
                &new_r_mldsa_pub,
            )?;
            if let Some(detach) = detach_out {
                let body = format!(
                    "PARTY_AGENT_ROOT_P384_PRIVATE_KEY={}\nPARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY={}\n",
                    new_r_p384_priv.as_str(),
                    new_r_mldsa_priv.as_str()
                );
                write_file_mode_0600(&detach, body.as_bytes())?;
                // Remove any prior root private keys from .env so startup never hits pub/priv mismatch
                remove_env_keys(
                    &env_file,
                    &[
                        "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
                        "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
                    ],
                )?;
            } else {
                upsert_env_value(
                    &env_file,
                    "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
                    new_r_p384_priv.as_str(),
                )?;
                upsert_env_value(
                    &env_file,
                    "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
                    new_r_mldsa_priv.as_str(),
                )?;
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
            let _ = std::fs::remove_file(&staged_path);
            println!(
                "Root keys rotated to DND serial {} (permanent PartyId unchanged: {}).",
                exec.active_dnd_serial, party_id
            );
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
    match cmd {
        HostingCommands::Status => {
            let (signer, vars) = load_composite_signer_from_env_file(&env_file, None)?;
            let (_party_id, _net, _grpc_url, mut client) =
                connect_topology_client(base_dir, &vars, &signer).await?;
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
            let (signer, vars) =
                load_composite_signer_from_env_file(&env_file, root_keys_file.as_deref())?;
            ensure!(
                signer.has_root_private_keys(),
                "root private keys are required for hosting add; pass --root-keys-file <PATH>"
            );
            let (party_id, _net, _grpc_url, mut client) =
                connect_topology_client(base_dir, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            let is_confirm = permission == "confirm";
            let proto_perm = if is_confirm {
                HostingPermission::Confirmation as i32
            } else {
                HostingPermission::Observation as i32
            };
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
            let mut expected_hosts: Vec<ExpectedHost> = state
                .hosts
                .iter()
                .map(|h| ExpectedHost {
                    participant_uid: h.participant_uid.clone(),
                    permission: canton_perm_i32(h.permission),
                    onboarding: h.state == HostingParticipantState::Onboarding as i32,
                })
                .collect();
            expected_hosts.push(ExpectedHost {
                participant_uid: participant_uid.clone(),
                permission: canton_perm_i32(proto_perm),
                onboarding: is_confirm,
            });
            verify_hosting_update_tx(
                &tx.serialized_tx,
                &tx.tx_hash,
                &party_id,
                prep.next_serial,
                &[op_p384.clone(), op_mldsa.clone()],
                &expected_hosts,
                state.confirmation_threshold,
            )?;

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
            let (signer, vars) = load_composite_signer_from_env_file(&env_file, None)?;
            let (_party_id, _net, _grpc_url, mut client) =
                connect_topology_client(base_dir, &vars, &signer).await?;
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
                        saved_uid == participant_uid && saved_offset > 0,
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
                connect_topology_client(base_dir, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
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
            let expected_hosts: Vec<ExpectedHost> = state
                .hosts
                .iter()
                .map(|h| ExpectedHost {
                    participant_uid: h.participant_uid.clone(),
                    permission: canton_perm_i32(h.permission),
                    onboarding: h.state == HostingParticipantState::Onboarding as i32,
                })
                .collect();
            verify_hosting_update_tx(
                &tx.serialized_tx,
                &tx.tx_hash,
                &party_id,
                prep.next_serial,
                &[op_p384, op_mldsa],
                &expected_hosts,
                confirmation_threshold,
            )?;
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
            let (signer, vars) =
                load_composite_signer_from_env_file(&env_file, root_keys_file.as_deref())?;
            ensure!(
                signer.has_root_private_keys(),
                "root private keys are required; pass --root-keys-file <PATH>"
            );
            let (party_id, _net, _grpc_url, mut client) =
                connect_topology_client(base_dir, &vars, &signer).await?;
            let state = client.get_party_topology_state().await?;
            let remaining: Vec<ExpectedHost> = state
                .hosts
                .iter()
                .filter(|h| h.participant_uid != participant_uid)
                .map(|h| ExpectedHost {
                    participant_uid: h.participant_uid.clone(),
                    permission: canton_perm_i32(h.permission),
                    onboarding: h.state == HostingParticipantState::Onboarding as i32,
                })
                .collect();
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
            verify_hosting_update_tx(
                &tx.serialized_tx,
                &tx.tx_hash,
                &party_id,
                prep.next_serial,
                &[op_p384, op_mldsa],
                &remaining,
                new_threshold,
            )?;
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
                connect_topology_client(base_dir, &vars, &signer).await?;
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
