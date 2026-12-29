//! The agent beside the ceremonies: one agent runs from a folder, a step that changes its keys refuses
//! while it runs, and with the remote signer it starts only once the ledger shows the signer's record.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_logic::config::BaseConfig;
use agent_logic::control_store::ControlEnv;
use agent_logic::secret::SealedPartyKey;
use agent_logic::signer::{RemoteComposite, RemoteKeys};
use anyhow::{Context as _, Result, anyhow, bail};
use message_signing::PartyPublicKey;
use orderbook_proto::ledger::GetPartyTopologyStateResponse;
use signing_gate::record::CeremonyKind;
use tracing::warn;

use super::flow::{Pair, keys_of};
use crate::DAppProviderClient;

/// How often a waiting start reads the signer's keys again.
const WAIT_POLL: Duration = Duration::from_secs(60);
/// Longest wait for one read of the signer's keys while waiting.
const KEYS_READ_LIMIT: Duration = Duration::from_secs(45);

/// The rpc's refusals of a session whose op-cert the ledger no longer, or not yet, shows.
const TOPOLOGY_REFUSALS: [&str; 3] = [
    "retired topology serial",
    "exceeds recorded Canton topology serial",
    "operational keys do not match authoritative",
];

fn agent_folder() -> Result<PathBuf> {
    agent_logic::agent_dir::current().ok_or_else(|| anyhow!("the agent folder is unknown"))
}

/// The run lock the agent holds while it runs; a second agent from the same folder is refused.
pub fn agent_lock() -> Result<File> {
    agent_lock_in(&agent_folder()?)
}

fn agent_lock_in(dir: &Path) -> Result<File> {
    agent_logic::agent_dir::try_agent_lock(dir)?
        .ok_or_else(|| anyhow!("refusing to start: another agent runs from {}", dir.display()))
}

/// The run lock a ceremony's finish step holds: agent.lock, or in signer mode the agent lease.
pub enum StepLock {
    File { _file: File },
    Lease { _guard: agent_logic::store::LeaseGuard },
}

/// Whether a `kind` ceremony changes neither the agent's keys nor its serials.
fn leaves_the_agent_alone(kind: CeremonyKind) -> bool {
    matches!(kind, CeremonyKind::Genesis | CeremonyKind::OwnerKeys)
}

/// The run lock for the finish step of a `kind` ceremony, if it changes the agent's keys or
/// serials; `then` says how to go on once the agent is stopped.
pub(crate) fn step_lock(kind: CeremonyKind, then: &str) -> Result<Option<StepLock>> {
    if leaves_the_agent_alone(kind) {
        return Ok(None);
    }
    if let Some(store) = agent_logic::store::installed() {
        return match store.lease_blocking(agent_logic::store::lease::AGENT, Duration::ZERO) {
            Ok(guard) => Ok(Some(StepLock::Lease { _guard: guard })),
            Err(e) if e.downcast_ref::<agent_logic::store::LeaseBusy>().is_some() => bail!(
                "the agent's lease is held: the agent runs, or one that stopped without releasing it left it, which runs \
                 out within {} s. Stop the agent first, since until the signer's record is closed the signer signs with \
                 the old keys and serials; then {then}",
                agent_logic::store::LEASE_TTL.as_secs()
            ),
            Err(e) => Err(e),
        };
    }
    Ok(step_lock_in(&agent_folder()?, kind, then)?.map(|file| StepLock::File { _file: file }))
}

fn step_lock_in(dir: &Path, kind: CeremonyKind, then: &str) -> Result<Option<File>> {
    if leaves_the_agent_alone(kind) {
        return Ok(None);
    }
    let held = agent_logic::agent_dir::try_agent_lock(dir)?.ok_or_else(|| {
        anyhow!(
            "the agent runs from {}: stop it first, since until the signer's record is closed the signer signs \
             with the old keys and serials; then {then}",
            dir.display()
        )
    })?;
    Ok(Some(held))
}

/// What to do on [`Agreement::Ahead`].
pub(crate) const AHEAD: &str =
    "the ledger shows the change the signer's record orders: close the ceremony in the signer's record";

/// What the ledger shows against the signer's record.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Agreement {
    /// The record's keys at its serials.
    Agrees,
    /// The change the record orders, before the record is closed.
    Ahead,
    /// Anything else, said.
    Differs(String),
}

fn fingerprints(pair: &Pair) -> Vec<String> {
    sorted(keys_of(pair).iter().map(PartyPublicKey::canton_fingerprint).collect())
}

fn sorted(mut items: Vec<String>) -> Vec<String> {
    items.sort();
    items
}

/// The ledger's topology against the signer's record and the pinned `roots`.
pub(crate) fn agreement(state: &GetPartyTopologyStateResponse, keys: &RemoteKeys, roots: &Pair) -> Agreement {
    let ops = sorted(state.operational_keys.iter().map(|k| k.fingerprint.clone()).collect());
    let owners = sorted(state.root_owner_fingerprints.clone());
    let (current_ops, current_roots) = (fingerprints(&(keys.op_p384, keys.op_mldsa65)), fingerprints(roots));
    let same_serials = state.dnd_serial == keys.dnd_serial && state.ptp_serial == keys.ptp_serial;
    if same_serials && ops == current_ops && owners == current_roots {
        return Agreement::Agrees;
    }
    let ops_known = ops == current_ops || keys.op_pending.is_some_and(|pair| fingerprints(&pair) == ops);
    let roots_known = owners == current_roots || keys.root_pending.is_some_and(|pair| fingerprints(&pair) == owners);
    let ahead = state.dnd_serial >= keys.dnd_serial && state.ptp_serial >= keys.ptp_serial && !same_serials;
    if keys.ceremony_order.is_some() && ahead && ops_known && roots_known {
        return Agreement::Ahead;
    }
    let mut text = format!(
        "the ledger is at namespace serial {} and hosting serial {}, the signer's record at {} and {}",
        state.dnd_serial, state.ptp_serial, keys.dnd_serial, keys.ptp_serial
    );
    if ops != current_ops {
        text.push_str("; the ledger's operational keys are not the record's");
    }
    if owners != current_roots {
        text.push_str("; the ledger's root keys are not the pinned ones");
    }
    Agreement::Differs(text)
}

/// The rpc's refusal of the record's op-cert, if `e` is one.
fn topology_refusal(e: &anyhow::Error) -> Option<&'static str> {
    let text = format!("{e:#}");
    TOPOLOGY_REFUSALS.into_iter().find(|refusal| text.contains(refusal))
}

/// Whether the signer's record moved from `seen` to `now` in what the start check compares.
pub(crate) fn record_moved(seen: &RemoteKeys, now: &RemoteKeys) -> bool {
    (seen.op_p384, seen.op_mldsa65, seen.op_pending, seen.root_pending)
        != (now.op_p384, now.op_mldsa65, now.op_pending, now.root_pending)
        || (seen.dnd_serial, seen.ptp_serial) != (now.dnd_serial, now.ptp_serial)
        || seen.ceremony_order != now.ceremony_order
        || seen.party_state != now.party_state
}

/// With the remote signer, the agent starts once the ledger shows the signer's record; until then the
/// start waits, reading the record each minute without a session, and fails once the record moves.
pub async fn check_before_start(config: &BaseConfig) -> Result<()> {
    let SealedPartyKey::RemoteCompositeP384MlDsa65(remote) = &config.private_key else {
        return Ok(());
    };
    let remote = Arc::clone(remote);
    let env = crate::control::control_env(config, ControlEnv::from_process());
    let signer = agent_logic::signer::resolve_with(&config.private_key, &env).context("refusing to start")?;
    let seen = remote.keys();
    let roots = {
        let (p384, mldsa65) = remote.root_spkis();
        (*p384, *mldsa65)
    };
    let client = DAppProviderClient::with_signer(
        &config.orderbook_grpc_url,
        &config.party_id,
        &config.role,
        signer,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
        Some(config.connection_timeout_secs),
        Some(config.request_timeout_secs),
    )
    .await;
    let why = match client {
        Ok(mut client) => match agreement(&client.get_party_topology_state().await?, &seen, &roots) {
            Agreement::Agrees => return Ok(()),
            Agreement::Ahead => AHEAD.to_owned(),
            Agreement::Differs(text) => text,
        },
        Err(e) => match topology_refusal(&e) {
            Some(refusal) => format!(
                "the rpc refuses the op-cert of the signer's record ({refusal}): the ledger and the record \
                 disagree; close the ceremony the record orders, or check the record"
            ),
            None => return Err(e),
        },
    };
    warn!(
        "not starting yet: {why}; the signer's keys are read again every {} s",
        WAIT_POLL.as_secs()
    );
    wait_until_moved(&remote, &seen).await;
    bail!("refusing to start: the signer's record changed while the start waited ({why}); start the agent again to check it")
}

/// Returns once the signer's record moves from `seen`; a failed read waits for the next one.
async fn wait_until_moved(remote: &Arc<RemoteComposite>, seen: &RemoteKeys) {
    loop {
        tokio::time::sleep(WAIT_POLL).await;
        let reader = Arc::clone(remote);
        let read = tokio::time::timeout(KEYS_READ_LIMIT, tokio::task::spawn_blocking(move || reader.refresh())).await;
        match read {
            Ok(Ok(Ok(now))) if record_moved(seen, &now) => return,
            Ok(Ok(Ok(_))) => {}
            Ok(Ok(Err(e))) => warn!("the signer's keys could not be read: {e:#}"),
            Ok(Err(e)) => warn!("the signer's keys could not be read: {e}"),
            Err(_) => warn!("the signer's keys could not be read within {} s", KEYS_READ_LIMIT.as_secs()),
        }
    }
}

#[cfg(test)]
mod tests;
