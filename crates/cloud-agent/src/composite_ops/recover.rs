//! `cloud-agent key recover-operational`: new operational keys the roots alone install, under an
//! op-cert for the next hosting serial; a staged file holds the keys, and a second run resumes.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use agent_logic::control_store::ControlEnv;
use agent_logic::secret::{SealedPartyKey, Zeroizing};
use agent_logic::signer::{AgentSigner, OpCertBundle, SessionManager};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use message_signing::agent_session::RootRotationLink;
use message_signing::{PartyKeySpec, PartyPublicKey};
use orderbook_proto::ledger::{RotationTarget, SignedTopologyTx};

use super::{
    EntryCosigner, MIN_ROTATION_REFETCH_ATTEMPTS, OnChainWaitOutcome, ROTATION_POLL_INTERVAL, ROTATION_TOTAL_WAIT_TIMEOUT,
    RotationKind, StagedRotation, await_rotation_on_chain_with, backup_op_cert, backup_op_cert_if_missing,
    build_candidate_op_cert_bundle, confirm_ptp_change, connect_topology_client_with_timeout,
    control_rotation_preflight, current_ptp, descriptor_for, discover_staged_rotations, ensure_composite_env,
    ensure_env_update_reads_back, ensure_next_serial, ensure_reads_back, execute_outcome,
    finalize_operational_rotation, format_recovery_staged_body, keep_both_keys, live_fps_for_kind,
    load_composite_sealed_from_lookup, load_op_cert_bundle_for_root_chain, lookup_from_file_vars,
    merge_root_keys_file_into_sealed, refused_before_submission, sorted_unique_fps, staged_note, sync_parent_dir,
    topology_target, verify_operational_rotation_tx, write_file_mode_0600, write_new_key_file,
};
use crate::ceremony::recovery::RECOVERY_SCOPES;
use crate::control::prompt::{Terminal, Yes, confirm_typed};

/// The new operational pair, as `.env` and the staged file hold it.
struct NewPair {
    p384_priv: Zeroizing<String>,
    p384_pub: String,
    mldsa_priv: Zeroizing<String>,
    mldsa_pub: String,
}

impl NewPair {
    fn generate() -> Result<Self> {
        let (p384_priv, p384_pub) = agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384)?;
        let (mldsa_priv, mldsa_pub) = agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65)?;
        Ok(Self {
            p384_priv,
            p384_pub,
            mldsa_priv,
            mldsa_pub,
        })
    }

    fn of(staged: &StagedRotation) -> Self {
        Self {
            p384_priv: staged.p384_priv.clone(),
            p384_pub: staged.p384_pub.clone(),
            mldsa_priv: staged.mldsa_priv.clone(),
            mldsa_pub: staged.mldsa_pub.clone(),
        }
    }

    fn env_pairs(&self) -> [(&'static str, &str); 4] {
        [
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", self.p384_priv.as_str()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", self.p384_pub.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", self.mldsa_priv.as_str()),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", self.mldsa_pub.as_str()),
        ]
    }
}

/// The new pair under the pinned roots, with the root keys from `.env` or `root_keys_file`, and the
/// same key without them; operational keys left in `.env` are never read.
fn recovery_signer(
    vars: &crate::env::FileVars,
    new_op_pairs: &[(&str, &str); 4],
    root_keys_file: Option<&Path>,
) -> Result<(AgentSigner, SealedPartyKey)> {
    let lookup = |name: &str| {
        new_op_pairs
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| (*value).to_string())
            .or_else(|| lookup_from_file_vars(vars, name))
    };
    let mut sealed = load_composite_sealed_from_lookup(&lookup)?.ok_or_else(|| {
        anyhow!("this agent is not configured with composite keys (PARTY_AGENT_KEY_SPEC=composite)")
    })?;
    if let Some(path) = root_keys_file {
        merge_root_keys_file_into_sealed(&mut sealed, path)?;
    }
    let signer = agent_logic::signer::resolve_with(&sealed, &ControlEnv::default())?;
    ensure!(
        signer.has_root_private_keys(),
        "the root private keys install the new operational keys; pass --root-keys-file <PATH>"
    );
    let mut op_only = sealed;
    if let SealedPartyKey::CompositeP384MlDsa65(comp) = &mut op_only {
        comp.root_p384 = None;
        comp.root_mldsa65 = None;
    }
    Ok((signer, op_only))
}

/// The serials the new pair is certified at: the ledger's from `flags`, else a staged file's, else
/// op-cert.json's; flags and op-cert.json give the current hosting serial, raised here by one.
fn target_serials(
    flags: Option<(u32, u32)>,
    staged: Option<(u32, u32)>,
    op_cert: Option<(u32, u32)>,
) -> Result<(u32, u32)> {
    let next = |(dnd, ptp): (u32, u32)| {
        ptp.checked_add(1)
            .map(|ptp| (dnd, ptp))
            .ok_or_else(|| anyhow!("serial overflow"))
    };
    match (flags, staged, op_cert) {
        (Some(live), _, _) => next(live),
        (None, Some(target), _) => Ok(target),
        (None, None, Some(current)) => next(current),
        (None, None, None) => bail!(
            "no op-cert.json beside .env names this party's serials: pass --dnd-serial and \
             --ptp-serial, the ledger's current ones"
        ),
    }
}

/// The root links the new op-cert carries from `chain` must reach namespace serial `dnd`.
fn ensure_links_reach(chain: Option<&OpCertBundle>, dnd: u32) -> Result<()> {
    if dnd <= 1 {
        return Ok(());
    }
    let reached = chain
        .and_then(|bundle| bundle.to_parsed().ok())
        .and_then(|(_, _, _, links)| {
            links
                .last()
                .and_then(|link| RootRotationLink::parse_canonical(&link.link_canonical).ok())
        })
        .map(|link| link.to_dnd_serial);
    ensure!(
        reached == Some(dnd),
        "the namespace is at serial {dnd}, so the new op-cert needs the root links up to it, which \
         op-cert.json and its backups hold: put one back beside .env"
    );
    Ok(())
}

/// Installs new operational keys with the roots alone; see the module documentation.
pub(super) async fn run(
    base_dir: &Path,
    env_file: &Path,
    op_cert_file: &Path,
    root_keys_file: Option<&Path>,
    serials: Option<(u32, u32)>,
) -> Result<()> {
    let kind = RotationKind::Operational;
    let vars = crate::env::FileVars::load_if_exists(env_file)?;
    ensure!(
        ensure_composite_env(&vars)?,
        "this agent is not configured with composite keys (PARTY_AGENT_KEY_SPEC=composite)"
    );
    let mut staged_files = discover_staged_rotations(env_file)?;
    ensure!(
        staged_files.len() <= 1,
        "multiple staged rotation files are beside {}: keep only the one this recovery wrote",
        env_file.display()
    );
    let staged = staged_files.pop();
    if let Some(st) = &staged {
        ensure!(
            st.kind == kind,
            "found the unfinished staged {} rotation file {}; finish it first with `cloud-agent key finish-staged`",
            st.kind.keys(),
            st.path.display()
        );
        println!("Resuming with the operational keys staged in {}...", st.path.display());
    }
    let pair = match &staged {
        Some(st) => NewPair::of(st),
        None => NewPair::generate()?,
    };
    let new_op_pairs = pair.env_pairs();
    ensure_env_update_reads_back(env_file, &new_op_pairs, None)?;
    let (signer, op_only) = recovery_signer(&vars, &new_op_pairs, root_keys_file)?;
    let (party_id, _, network) = topology_target(&vars)?;

    let stage_ts = staged.as_ref().map_or(0, |st| st.stage_ts);
    let chain = load_op_cert_bundle_for_root_chain(op_cert_file, stage_ts, &signer, &party_id);
    let chain_serials = chain
        .as_ref()
        .and_then(|bundle| bundle.to_parsed().ok())
        .map(|(cert, ..)| (cert.dnd_serial, cert.ptp_serial));
    let (dnd, target_ptp) = target_serials(serials, staged.as_ref().and_then(|st| st.hinted_serials), chain_serials)?;
    ensure_links_reach(chain.as_ref(), dnd)?;
    let bundle = build_candidate_op_cert_bundle(
        kind,
        &network,
        &party_id,
        dnd,
        dnd,
        target_ptp,
        chain.as_ref(),
        &signer,
        &signer,
    )?;
    println!(
        "The new operational keys open a recovery session for {party_id} at DND serial {dnd} and PTP serial \
         {target_ptp}. It ends the party's other sessions: a running agent stops signing until the recovery finishes."
    );
    confirm_typed(&Terminal, &mut std::io::stdout(), "open recovery session", Yes::Refused).await?;
    let key = signer.public_key();
    SessionManager::set_composite_op_cert(&key, bundle);
    SessionManager::set_session_scopes(&key, RECOVERY_SCOPES);
    let (_, _, grpc_url, mut client) =
        connect_topology_client_with_timeout(None, &vars, &signer, crate::ONBOARDING_RPC_TIMEOUT.as_secs())
            .await
            .with_context(|| {
                format!(
                    "the new operational keys could not open a session at DND serial {dnd} and PTP serial \
                     {target_ptp}; if the ledger is not at DND serial {dnd} and PTP serial {}, pass \
                     --dnd-serial and --ptp-serial",
                    target_ptp.saturating_sub(1)
                )
            })?;
    let state = client.get_party_topology_state().await?;

    let (new_p384, new_mldsa) = signer
        .operational_public_keys()
        .ok_or_else(|| anyhow!("missing the new operational public keys"))?;
    let (root_p384, root_mldsa) = signer
        .root_public_keys()
        .ok_or_else(|| anyhow!("missing the root public keys"))?;
    let new_fps = [new_p384.canton_fingerprint(), new_mldsa.canton_fingerprint()];
    let new_keys: [PartyPublicKey; 2] = [new_p384, new_mldsa];
    let live_roots = sorted_unique_fps(&state.root_owner_fingerprints);
    ensure!(
        live_roots.is_empty()
            || live_roots == sorted_unique_fps(&[root_p384.canton_fingerprint(), root_mldsa.canton_fingerprint()]),
        "the ledger names other root keys for {party_id}; these root keys cannot recover it"
    );
    let live_ops = live_fps_for_kind(kind, &state);
    if live_ops == sorted_unique_fps(&new_fps) {
        let st = staged
            .as_ref()
            .ok_or_else(|| anyhow!("the ledger shows operational keys that no staged file holds"))?;
        println!(
            "The ledger already shows the new operational keys (PTP serial {}); finishing the local files...",
            state.ptp_serial
        );
        let op_cert_backup = backup_op_cert_if_missing(op_cert_file, st.stage_ts)?;
        return finalize_operational_rotation(
            base_dir,
            env_file,
            op_cert_file,
            &vars,
            &party_id,
            &network,
            &grpc_url,
            &signer,
            &signer,
            op_only,
            EntryCosigner::Roots,
            chain.as_ref(),
            &new_op_pairs,
            &st.path,
            op_cert_backup.as_deref(),
            state.dnd_serial,
            state.ptp_serial,
        )
        .await;
    }
    ensure!(
        state.dnd_serial == dnd && state.ptp_serial.checked_add(1) == Some(target_ptp),
        "the ledger is at DND serial {} and PTP serial {}, and the new op-cert names {dnd} and {target_ptp}: \
         run again with --dnd-serial {} --ptp-serial {}",
        state.dnd_serial,
        state.ptp_serial,
        state.dnd_serial,
        state.ptp_serial
    );
    let old_fps: [String; 2] = live_ops
        .try_into()
        .map_err(|live: Vec<String>| anyhow!("the ledger names {} operational keys, not two", live.len()))?;

    let current = current_ptp(&state)?;
    let descriptors: Vec<_> = new_keys.iter().map(descriptor_for).collect();
    let prep = client
        .prepare_key_rotation(RotationTarget::Operational, descriptors.clone(), 2)
        .await?;
    let tx = prep
        .topology_transactions
        .first()
        .ok_or_else(|| anyhow!("PrepareKeyRotation returned no topology transaction"))?;
    ensure_next_serial("PartyToParticipant", state.ptp_serial, (prep.current_serial, prep.next_serial))?;
    let summary = verify_operational_rotation_tx(
        &tx.serialized_tx,
        &tx.tx_hash,
        &party_id,
        prep.next_serial,
        &new_keys,
        &current.hosts,
        current.confirmation_threshold,
    )?;
    println!("Recovery: the root keys alone install the new operational keys; the old ones take no part.");
    confirm_ptp_change(&Terminal, &mut std::io::stdout(), &current, &summary, &new_keys, true).await?;
    control_rotation_preflight(base_dir, &vars, &party_id, &network, &signer, prep.next_serial)?;
    let signatures = signer.sign_topology_tx_hash(&tx.tx_hash, true, true)?;

    let (staged_path, op_cert_backup) = match &staged {
        Some(st) => {
            let backup = backup_op_cert_if_missing(op_cert_file, st.stage_ts)?;
            if !st.recovery || st.hinted_serials != Some((state.dnd_serial, prep.next_serial)) {
                let body = format_recovery_staged_body(state.dnd_serial, prep.next_serial, &new_op_pairs);
                write_file_mode_0600(&st.path, body.as_bytes())?;
                sync_parent_dir(&st.path)?;
                ensure_reads_back(&st.path, &new_op_pairs)?;
            }
            println!("{}", staged_note(kind, &st.path));
            (st.path.clone(), backup)
        }
        None => {
            let ts = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            let backup = backup_op_cert(op_cert_file, ts)?;
            let path = PathBuf::from(format!("{}.staged-op.{ts}", env_file.display()));
            let body = format_recovery_staged_body(state.dnd_serial, prep.next_serial, &new_op_pairs);
            write_new_key_file(&path, body.as_bytes(), &new_op_pairs)?;
            println!("{}", staged_note(kind, &path));
            (path, backup)
        }
    };

    let submit_started = tokio::time::Instant::now();
    let executed = client
        .execute_key_rotation(
            RotationTarget::Operational,
            prep.next_serial,
            descriptors,
            2,
            vec![SignedTopologyTx {
                serialized_tx: tx.serialized_tx.clone(),
                signatures,
            }],
        )
        .await;
    let (active_dnd, active_ptp) = match executed {
        Ok(exec) if exec.success && kind.reported(&exec) == prep.next_serial => {
            (exec.active_dnd_serial, exec.active_ptp_serial)
        }
        Err(e) if refused_before_submission(&e) => {
            let exec = execute_outcome(Err(e), kind, prep.next_serial, &staged_path)?;
            (exec.active_dnd_serial, exec.active_ptp_serial)
        }
        uncertain => {
            println!(
                "ExecuteKeyRotation did not confirm at once; reading the ledger every {}s for up to {}s...",
                ROTATION_POLL_INTERVAL.as_secs(),
                ROTATION_TOTAL_WAIT_TIMEOUT.as_secs()
            );
            let probe = client.clone();
            let outcome = await_rotation_on_chain_with(
                kind,
                &old_fps,
                &new_fps,
                submit_started,
                ROTATION_TOTAL_WAIT_TIMEOUT,
                ROTATION_POLL_INTERVAL,
                MIN_ROTATION_REFETCH_ATTEMPTS,
                || {
                    let mut probe = probe.clone();
                    async move { probe.get_party_topology_state().await }
                },
            )
            .await;
            match outcome {
                OnChainWaitOutcome::Committed { dnd_serial, ptp_serial } => (dnd_serial, ptp_serial),
                OnChainWaitOutcome::Diverged {
                    dnd_serial,
                    ptp_serial,
                    live_fps,
                } => {
                    return Err(crate::pending(format!(
                        "the ledger's operational keys at DND serial {dnd_serial}, PTP serial {ptp_serial} ({}) \
                         are neither the old ones nor those in {}. {}",
                        live_fps.join(", "),
                        staged_path.display(),
                        keep_both_keys(kind, &staged_path)
                    )));
                }
                OnChainWaitOutcome::StillPending { .. } => {
                    let exec = execute_outcome(uncertain, kind, prep.next_serial, &staged_path)
                        .map_err(|e| e.context("run `cloud-agent key recover-operational` again to check and finish"))?;
                    (exec.active_dnd_serial, exec.active_ptp_serial)
                }
            }
        }
    };
    finalize_operational_rotation(
        base_dir,
        env_file,
        op_cert_file,
        &vars,
        &party_id,
        &network,
        &grpc_url,
        &signer,
        &signer,
        op_only,
        EntryCosigner::Roots,
        chain.as_ref(),
        &new_op_pairs,
        &staged_path,
        op_cert_backup.as_deref(),
        active_dnd,
        active_ptp,
    )
    .await
}

#[cfg(test)]
mod tests;
