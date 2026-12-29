//! Op recovery with the remote signer: the roots certify the pending pair alone, and the rotation
//! runs under that pair's session without the order scope; the old pair signs nothing.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_logic::config::BaseConfig;
use agent_logic::control_store::ControlEnv;
use agent_logic::secret::SealedPartyKey;
use agent_logic::signer::session::PersistedRootLink;
use agent_logic::signer::{AgentSigner, OpCertBundle, RemoteComposite, RemoteKeys, SessionManager};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use message_signing::agent_session::SessionScopes;
use sha2::Digest as _;
use signing_gate::ceremony::{self, RecoveryStage, recovery_stage};
use signing_gate::record::{
    CeremonyKind, CeremonyRequest, CeremonyResponse, CeremonySubject, Hosting, RootKeys, RootSlot, document_sha256,
};

use super::entry::Control;
use super::flow::{
    CeremonyCommands, HostingChange, MAX_WAIT_HOURS, Online, Pair, RunFlags, Start, ceremony_folder, finished,
    hand_over_and_finish, held_response, hours_text, keep, kept_requests, keys_of, now_unix,
    op_recovery_op_cert_request,
    read_document, request_bytes, wait_for_response,
};
use crate::DAppProviderClient;

/// What a recovery session may do: tokens and signed requests, never orders.
pub const RECOVERY_SCOPES: SessionScopes = SessionScopes::from_flags(true, true, false);

fn decode(field: &str, value: &str) -> Result<Vec<u8>> {
    STANDARD.decode(value).map_err(|_| anyhow!("{field} is not base64"))
}

/// The op-cert bundle the pending pair opens sessions under: the request's op-cert, the current
/// roots' signature over it from `response`, and the record's root links.
pub fn recovery_bundle(
    request: &CeremonyRequest,
    response: &CeremonyResponse,
    root_links: &[PersistedRootLink],
) -> Result<OpCertBundle> {
    ensure!(request.kind == CeremonyKind::OpRecovery, "the request is not an op recovery");
    let canonical_b64 = request
        .op_cert_canonical_b64
        .clone()
        .ok_or_else(|| anyhow!("the recovery request carries no op-cert"))?;
    let covers = hex::encode(sha2::Sha256::digest(decode("op_cert_canonical_b64", &canonical_b64)?));
    let signature = response
        .signatures
        .iter()
        .find(|s| s.subject == CeremonySubject::OpCert && s.signer == RootSlot::Current && s.covers.eq_ignore_ascii_case(&covers))
        .ok_or_else(|| anyhow!("the response lacks the roots' signature over the op-cert"))?;
    let framed = message_signing::encode_composite_p384_mldsa65_signature(
        &decode("p384_der_b64", &signature.p384_der_b64)?,
        &decode("mldsa65_b64", &signature.mldsa65_b64)?,
    )?;
    Ok(OpCertBundle {
        op_cert_canonical_b64: canonical_b64,
        op_cert_sig_b64: STANDARD.encode(framed),
        root_links: root_links.to_vec(),
    })
}

/// The pending pair's signer and config: sessions under `bundle` without orders, and its own guard,
/// since the control log stays the lost pair's until the rotation entry lands.
fn pending_signer(config: &BaseConfig, remote: &RemoteComposite, bundle: OpCertBundle) -> Result<(BaseConfig, AgentSigner)> {
    let (root_p384, root_mldsa65) = remote.root_spkis();
    let view = RemoteComposite::connect_recovery(
        remote.link(),
        remote.network(),
        remote.party_id(),
        *root_p384,
        *root_mldsa65,
        bundle.clone(),
    )?;
    let sealed = SealedPartyKey::RemoteCompositeP384MlDsa65(view);
    let signer = agent_logic::signer::resolve_with(&sealed, &ControlEnv::default())?;
    let key = signer.public_key();
    SessionManager::set_composite_op_cert(&key, bundle);
    SessionManager::set_session_scopes(&key, RECOVERY_SCOPES);
    let mut pending = config.clone();
    pending.private_key = sealed;
    Ok((pending, signer))
}

/// The ceremony's online side with the pending pair's session: its ledger client, and control calls
/// over the log that still ends under the lost pair.
async fn pending_online(
    config: &BaseConfig,
    env_file: Option<PathBuf>,
    remote: Arc<RemoteComposite>,
    bundle: OpCertBundle,
) -> Result<Online> {
    let op_cert = bundle.op_cert_canonical_b64.clone();
    let (pending, signer) = pending_signer(config, &remote, bundle)?;
    let client = DAppProviderClient::with_signer(
        &config.orderbook_grpc_url,
        &config.party_id,
        &config.role,
        signer,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
        Some(config.connection_timeout_secs),
        Some(crate::ONBOARDING_RPC_TIMEOUT.as_secs()),
    )
    .await
    .context("the new pair could not open its recovery session")?;
    let control = Control {
        config: pending,
        env: ControlEnv::from_process(),
        env_file,
        recovers: Some(remote.agent_key()?),
    };
    Ok(Online {
        remote,
        client,
        folder: ceremony_folder(),
        control,
        recovery_op_cert: Some(op_cert),
        step_lock: None,
        shown_pins: None,
    })
}

fn pair_hex(pair: &Pair) -> (String, String) {
    (hex::encode(pair.0), hex::encode(pair.1))
}

fn same(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

/// The party as the remote signer pins it.
pub(crate) struct Pinned<'a> {
    pub network: &'a str,
    pub party_id: &'a str,
    pub roots: Pair,
}

impl<'a> Pinned<'a> {
    pub(crate) fn of(remote: &'a RemoteComposite) -> Self {
        let (p384, mldsa65) = remote.root_spkis();
        Self {
            network: remote.network().as_str(),
            party_id: remote.party_id(),
            roots: (*p384, *mldsa65),
        }
    }
}

/// Whether `request` is the first stage of the recovery the record, as `keys` show it, orders now.
pub(crate) fn first_stage_of(request: &CeremonyRequest, party: &Pinned<'_>, keys: &RemoteKeys) -> bool {
    let (root_p384, root_mldsa65) = pair_hex(&party.roots);
    let (op_p384, op_mldsa65) = pair_hex(&(keys.op_p384, keys.op_mldsa65));
    let pending = keys.op_pending.as_ref().map(pair_hex);
    recovery_stage(request) == Some(RecoveryStage::OpCert)
        && request.party_id == party.party_id
        && request.network == party.network
        && (request.dnd_serial, request.ptp_serial) == (keys.dnd_serial, keys.ptp_serial)
        && same(&request.keys.root.p384_spki, &root_p384)
        && same(&request.keys.root.mldsa65_spki, &root_mldsa65)
        && same(&request.keys.op_p384_spki, &op_p384)
        && same(&request.keys.op_mldsa65_spki, &op_mldsa65)
        && pending.is_some_and(|(p384, mldsa65)| {
            request.keys.new_op_p384_spki.as_deref().is_some_and(|named| same(named, &p384))
                && request.keys.new_op_mldsa65_spki.as_deref().is_some_and(|named| same(named, &mldsa65))
        })
}

/// The first stage for the record as `keys` show it: the pending pair's op-cert at the next serial.
pub(crate) fn first_stage(party: &Pinned<'_>, keys: &RemoteKeys, now_unix: i64) -> Result<CeremonyRequest> {
    let pending = keys
        .op_pending
        .ok_or_else(|| anyhow!("the signer's record names no pending operational pair"))?;
    let (p384_spki, mldsa65_spki) = pair_hex(&party.roots);
    let roots = RootKeys { p384_spki, mldsa65_spki };
    let start = Start {
        network: party.network,
        party_id: party.party_id,
        roots: &roots,
        ops: keys_of(&(keys.op_p384, keys.op_mldsa65)),
        dnd_serial: keys.dnd_serial,
        ptp_serial: keys.ptp_serial,
        hosting: Hosting {
            hosts: Vec::new(),
            confirmation_threshold: 0,
        },
        now_unix,
    };
    op_recovery_op_cert_request(&start, &keys_of(&pending))
}

/// Where the roots' answer to the kept request `path` is kept.
fn response_path(path: &Path) -> PathBuf {
    path.with_extension("response.json")
}

fn keep_response(path: &Path, response: &CeremonyResponse) -> Result<()> {
    let mut json = serde_json::to_vec_pretty(response)?;
    json.push(b'\n');
    keep(&response_path(path), &json)
}

/// A kept first stage of the recovery the record orders now.
struct Kept {
    path: PathBuf,
    json: Vec<u8>,
    request: CeremonyRequest,
    response: Option<CeremonyResponse>,
}

/// The kept first stages of the recovery the record orders now, each with the roots' answer if
/// kept beside it or held by the signer, which is then kept too.
fn kept_first_stages(remote: &RemoteComposite, folder: &Path, keys: &RemoteKeys) -> Result<Vec<Kept>> {
    let party = Pinned::of(remote);
    let mut out = Vec::new();
    for (path, json, request) in kept_requests(folder)? {
        if !first_stage_of(&request, &party, keys) {
            continue;
        }
        let kept = super::flow::kept_read(&response_path(&path))
            .ok()
            .flatten()
            .and_then(|bytes| CeremonyResponse::from_json(&bytes).ok())
            .filter(|response| ceremony::check_response(&json, response).is_ok());
        let response = match kept {
            Some(response) => Some(response),
            None => match held_response(remote, &json)? {
                Some(response) => {
                    ceremony::check_response(&json, &response)?;
                    keep_response(&path, &response)?;
                    Some(response)
                }
                None => None,
            },
        };
        out.push(Kept {
            path,
            json,
            request,
            response,
        });
    }
    out.sort_by_key(|kept| (kept.response.is_some(), kept.request.created_at_unix));
    Ok(out)
}

/// The first stage, answered: kept and answered already, else handed over (again, if kept
/// unanswered) and waited for up to `wait_hours`.
async fn answered_first_stage(
    remote: &RemoteComposite,
    folder: &Path,
    keys: &RemoteKeys,
    wait_hours: u64,
    out: &mut dyn Write,
) -> Result<(CeremonyRequest, CeremonyResponse)> {
    let kept = kept_first_stages(remote, folder, keys)?.pop();
    let (path, json, request) = match kept {
        Some(Kept {
            request,
            response: Some(response),
            ..
        }) => {
            writeln!(out, "The roots answered the recovery's first stage: the new pair's op-cert.")?;
            return Ok((request, response));
        }
        Some(Kept { path, json, request, .. }) => {
            remote.submit_ceremony(&json)?;
            writeln!(out, "Handed the recovery's first stage to the signer again; kept as {}", super::flow::kept_place(&path))?;
            (path, json, request)
        }
        None => {
            let request = first_stage(&Pinned::of(remote), keys, now_unix()?)?;
            let json = request_bytes(&request)?;
            let path = folder.join(format!("{}.json", document_sha256(&json)));
            keep(&path, &json)?;
            remote.submit_ceremony(&json)?;
            writeln!(
                out,
                "Handed the recovery's first stage to the signer: the op-cert of the new pair at hosting serial {}, \
                 which the roots sign alone; kept as {}",
                request.new_ptp_serial.unwrap_or_default(),
                super::flow::kept_place(&path)
            )?;
            (path, json, request)
        }
    };
    writeln!(out, "Request SHA-256: {}", document_sha256(&json))?;
    let limit = wait_hours.saturating_mul(3_600);
    writeln!(out, "Waiting up to {} for the roots' response...", hours_text(limit))?;
    let late = "the roots have not answered the recovery's first stage; once they have, run \
                `cloud-agent ceremony run` again";
    let response = wait_for_response(remote, &json, Duration::from_secs(limit), late).await?;
    ceremony::check_response(&json, &response)?;
    keep_response(&path, &response)?;
    Ok((request, response))
}

/// Runs `command` for the op recovery the signer's record orders.
pub async fn run_command(
    config: BaseConfig,
    env_file: Option<PathBuf>,
    remote: Arc<RemoteComposite>,
    command: CeremonyCommands,
    out: &mut dyn Write,
) -> Result<()> {
    match command {
        CeremonyCommands::Status => Ok(()),
        CeremonyCommands::ServerConfig { .. } | CeremonyCommands::FindParty { .. } => {
            bail!("internal: this command runs before an agent's config is read")
        }
        CeremonyCommands::Run {
            remove_host,
            threshold,
            code,
            allow_unlinked_root_rotation,
            wait_hours,
            invite_code,
            agent_name,
            email,
        } => {
            ensure!(
                invite_code.is_none() && agent_name.is_none() && email.is_none(),
                "--invite-code, --agent-name and --email are for an onboarding order"
            );
            ensure!((1..=MAX_WAIT_HOURS).contains(&wait_hours), "--wait-hours is 1 to {MAX_WAIT_HOURS}");
            let flags = RunFlags {
                change: HostingChange::from_flags(remove_host, threshold),
                code,
                allow_unlinked_root_rotation,
            };
            flags.check(CeremonyKind::OpRecovery)?;
            ensure!(flags.change.is_none(), "the signer's record orders an op_recovery, not a hosting change");
            let keys = remote.refresh()?;
            let (first, response) = answered_first_stage(&remote, &ceremony_folder(), &keys, wait_hours, out).await?;
            let bundle = recovery_bundle(&first, &response, &keys.root_links)?;
            let lock = super::daemon::step_lock(
                CeremonyKind::OpRecovery,
                "run `cloud-agent ceremony run` again, which goes on from the answered first stage",
            )?;
            let mut online = pending_online(&config, env_file, Arc::clone(&remote), bundle).await?;
            online.step_lock = lock;
            if online.finish_answered(&RunFlags::default(), out).await? {
                return Ok(());
            }
            writeln!(out, "The new pair opened its recovery session; preparing the second stage.")?;
            let request = online.prepare(&RunFlags::default(), out).await?;
            hand_over_and_finish(&mut online, &request, wait_hours, out).await
        }
        CeremonyCommands::Finish { request, response } => {
            let (request, json) = super::flow::finish_request(&request)?;
            let parsed = CeremonyRequest::from_json(&json)?;
            match recovery_stage(&parsed) {
                Some(RecoveryStage::Change) => {}
                Some(RecoveryStage::OpCert) => bail!(
                    "{} is the recovery's first stage, the new pair's op-cert: run `cloud-agent ceremony run`, \
                     which goes on with the second",
                    request.display()
                ),
                None => bail!(
                    "the signer's record orders an op_recovery, and {} is a {}",
                    request.display(),
                    parsed.kind.as_str()
                ),
            }
            let response = match response {
                Some(path) => CeremonyResponse::from_json(&read_document(&path)?)?,
                None => held_response(&remote, &json)?
                    .ok_or_else(|| anyhow!("the signer holds no response to this request yet"))?,
            };
            ceremony::check_response(&json, &response)?;
            let lock = super::daemon::step_lock(
                CeremonyKind::OpRecovery,
                &format!("run `{}` again", super::flow::finish_hint(&request)),
            )?;
            let keys = remote.refresh()?;
            let bundle = recovery_bundle(&parsed, &response, &keys.root_links)?;
            let mut online = pending_online(&config, env_file, remote, bundle).await?;
            online.step_lock = lock;
            let finished_request = online.finish(&json, &response, &request, out).await?;
            finished(&finished_request, out)
        }
    }
}

#[cfg(test)]
mod tests;
