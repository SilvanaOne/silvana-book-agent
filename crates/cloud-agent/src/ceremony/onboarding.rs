//! The onboarding ceremony of a party whose roots stay offline and whose operational keys the
//! signer holds: register, have the roots sign the topology, submit it, then the ledger steps.

use std::future::Future;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_logic::config::BaseConfig;
use agent_logic::control_store::RegisterEvidence;
use agent_logic::signer::{AgentSigner, RemoteComposite, RemoteKeys};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use message_signing::PartyPublicKey;
use orderbook_proto::ledger::d_app_provider_service_client::DAppProviderServiceClient;
use orderbook_proto::ledger::{
    MessageSignature, RegisterCompositeAgentRequest, RegisterCompositeAgentResponse, SignedTopologyTx,
    SubmitCompositeOnboardingSignaturesRequest, SubmitCompositeOnboardingSignaturesResponse,
};
use serde::{Deserialize, Serialize};
use signing_gate::ceremony;
use signing_gate::record::{CeremonyKind, CeremonyRequest, CeremonyResponse, Hosting, PartyState, RootKeys, RootSlot};
use signing_gate::topology::{self, ExpectedHost};

use super::flow::{self, CeremonyCommands, Start};
use crate::composite_ops::{RegisterCompositeOutcome, classify_register_composite_outcome, descriptor_for, normalize_participant_uid_arg};

/// How often the signer's record is read while its operator closes the ceremony.
const CLOSE_POLL: Duration = Duration::from_secs(30);
/// How often, and how long, the ledger is asked whether it shows the party.
const ACTIVATION_POLL: Duration = Duration::from_secs(10);
const ACTIVATION_LIMIT: Duration = Duration::from_secs(600);
/// The server's answer to the registration, kept in the ceremony folder.
const REGISTRATION_FILE: &str = "onboarding.json";
/// Kept once the ledger steps have run.
const DONE_FILE: &str = "onboarding.done";

/// The two calls onboarding makes to the ledger service; neither needs a login.
pub(crate) trait Ledger {
    fn register(
        &mut self,
        request: RegisterCompositeAgentRequest,
    ) -> impl Future<Output = Result<RegisterCompositeAgentResponse, tonic::Status>> + Send;
    fn submit(
        &mut self,
        request: SubmitCompositeOnboardingSignaturesRequest,
    ) -> impl Future<Output = Result<SubmitCompositeOnboardingSignaturesResponse, tonic::Status>> + Send;
}

/// The ledger service behind the agent's rpc.
pub(crate) struct Grpc(DAppProviderServiceClient<tonic::transport::Channel>);

impl Ledger for Grpc {
    async fn register(&mut self, request: RegisterCompositeAgentRequest) -> Result<RegisterCompositeAgentResponse, tonic::Status> {
        self.0.register_composite_agent(request).await.map(tonic::Response::into_inner)
    }

    async fn submit(
        &mut self,
        request: SubmitCompositeOnboardingSignaturesRequest,
    ) -> Result<SubmitCompositeOnboardingSignaturesResponse, tonic::Status> {
        self.0.submit_composite_onboarding_signatures(request).await.map(tonic::Response::into_inner)
    }
}

/// What the server answered the registration.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Registration {
    pub party_id: String,
    pub waiting_list_id: u64,
    /// The participant the server hosts the party on.
    pub hosting_participant: String,
    /// The invite code the agent registered with, without its link part.
    pub invite_code: String,
    /// The name and email it registered with, so a run again needs no flags.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
}

/// A registration, with what onboarding keeps of it and the transactions the roots are to sign.
pub(crate) struct Registered {
    pub registration: Registration,
    pub evidence: RegisterEvidence,
    /// The invite as given, when it carries a link part.
    pub invite_with_commitment: Option<String>,
    pub transactions: Vec<Vec<u8>>,
    /// The hosting the server's transactions name.
    pub hosting: Hosting,
}

/// What `run` names for an onboarding.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct OnboardFlags {
    pub invite_code: Option<String>,
    pub agent_name: Option<String>,
    pub email: Option<String>,
}

impl OnboardFlags {
    /// The flags given, with a kept registration of `party_id` filling those left out.
    pub(crate) fn or_kept(self, kept: Option<&Registration>, party_id: &str) -> Self {
        let Some(kept) = kept.filter(|kept| kept.party_id == party_id) else {
            return self;
        };
        Self {
            invite_code: self.invite_code.or_else(|| Some(kept.invite_code.clone())),
            agent_name: self.agent_name.or_else(|| kept.agent_name.clone()),
            email: self.email.or_else(|| kept.email.clone()),
        }
    }
}

fn registration_path(folder: &Path) -> PathBuf {
    folder.join(REGISTRATION_FILE)
}

/// The registration kept in `folder`, if any.
pub(crate) fn kept_registration(folder: &Path) -> Result<Option<Registration>> {
    flow::kept_read(&registration_path(folder))?
        .map(|json| serde_json::from_slice(&json).context("the kept registration does not parse"))
        .transpose()
}

/// Whether a ceremony command continues an onboarding: the record orders one, or it is closed and
/// the folder keeps an onboarding of this party whose ledger steps have not run.
pub(crate) fn applies(keys: &RemoteKeys, folder: &Path, party_id: &str, network: &str) -> Result<bool> {
    if keys.party_state == PartyState::Provisioning && keys.ceremony_order == Some(CeremonyKind::Onboarding) {
        return Ok(true);
    }
    if keys.party_state != PartyState::Active || keys.ceremony_order.is_some() || ledger_steps_ran(folder, party_id, network)? {
        return Ok(false);
    }
    Ok(kept_registration(folder)?.is_some_and(|r| r.party_id == party_id))
}

/// Says again that the party is onboarded when its ledger steps ran from this folder and the record,
/// as `keys` show it, orders nothing: whoever runs it may have missed the first time.
pub(crate) fn tell_finished(keys: &RemoteKeys, folder: &Path, party_id: &str, network: &str, out: &mut dyn Write) -> Result<()> {
    if keys.party_state == PartyState::Active && keys.ceremony_order.is_none() && ledger_steps_ran(folder, party_id, network)? {
        writeln!(out, "Onboarded {party_id}.")?;
    }
    Ok(())
}

/// The done marker names the party and network whose ledger steps ran.
fn done_text(party_id: &str, network: &str) -> String {
    format!("{party_id} {network}\n")
}

/// Whether the ledger steps of `party_id` on `network` ran from this folder. A marker written
/// before it named them counts when the folder's registration is of this party.
fn ledger_steps_ran(folder: &Path, party_id: &str, network: &str) -> Result<bool> {
    let Some(kept) = flow::kept_read(&folder.join(DONE_FILE))? else {
        return Ok(false);
    };
    let text = String::from_utf8_lossy(&kept);
    if text.trim() == "done" {
        return Ok(kept_registration(folder)?.is_some_and(|r| r.party_id == party_id));
    }
    Ok(text == done_text(party_id, network))
}

/// The newest onboarding of this party kept here, when none kept here was submitted: the record
/// was closed before this agent submitted its change, so the party never reached the ledger.
fn closed_unsubmitted(folder: &Path, remote: &RemoteComposite) -> Result<Option<PathBuf>> {
    let party = super::recovery::Pinned::of(remote);
    let mut newest: Option<(i64, PathBuf)> = None;
    for (path, _, request) in flow::kept_requests(folder)? {
        if request.kind != CeremonyKind::Onboarding || request.party_id != party.party_id || request.network != party.network {
            continue;
        }
        if flow::kept_exists(&flow::submitted_marker(&path))? {
            return Ok(None);
        }
        if newest.as_ref().is_none_or(|(at, _)| request.created_at_unix > *at) {
            newest = Some((request.created_at_unix, path));
        }
    }
    Ok(newest.map(|(_, path)| path))
}

/// How long after its creation a kept onboarding request is handed to the signer again: the
/// signer takes one dated up to a day behind its clock, less an hour for the roots.
const KEPT_REQUEST_FRESH_SECS: i64 = 23 * 3_600;

/// The kept onboarding request the record orders now, while the signer still takes it: handed to
/// the signer again when it holds no answer, since a hand-over cut short leaves it unknown there.
pub(crate) fn fresh_kept_request(
    folder: &Path,
    remote: &RemoteComposite,
    keys: &RemoteKeys,
    out: &mut dyn Write,
) -> Result<Option<(PathBuf, Vec<u8>, CeremonyRequest)>> {
    let now = flow::now_unix()?;
    let fresh = |r: &CeremonyRequest| now.saturating_sub(r.created_at_unix) < KEPT_REQUEST_FRESH_SECS;
    let Some((path, json, request)) = kept_request(folder, remote, keys)?.filter(|(_, _, r)| fresh(r)) else {
        return Ok(None);
    };
    if !flow::kept_exists(&flow::submitted_marker(&path))? && flow::held_response(remote, &json)?.is_none() {
        remote.submit_ceremony(&json)?;
        writeln!(out, "Handed the kept onboarding request to the signer again; kept as {}", flow::kept_place(&path))?;
        writeln!(out, "Request SHA-256: {}", signing_gate::record::document_sha256(&json))?;
    }
    Ok(Some((path, json, request)))
}

fn message_signatures(signer: &AgentSigner, canonical: &[u8]) -> Result<Vec<MessageSignature>> {
    Ok(signer
        .sign_operational_message_signatures(canonical)?
        .into_iter()
        .map(|d| MessageSignature {
            signature: d.signature_b64,
            public_key: d.public_key_b64url,
            signing_scheme: d.signing_scheme,
        })
        .collect())
}

pub(crate) fn same_hosting(a: &Hosting, b: &Hosting) -> bool {
    let mut left = a.expected_hosts();
    let mut right = b.expected_hosts();
    left.sort();
    right.sort();
    left == right && a.confirmation_threshold == b.confirmation_threshold
}

fn hosts_text(hosting: &Hosting) -> String {
    if hosting.hosts.is_empty() {
        return "no hosts".to_owned();
    }
    let hosts: Vec<String> = hosting
        .hosts
        .iter()
        .map(|h| format!("{} ({})", h.participant_uid, if h.permission == 2 { "confirmation" } else { "observation" }))
        .collect();
    format!("{} with threshold {}", hosts.join(", "), hosting.confirmation_threshold)
}

/// The kept onboarding request the record, as `keys` show it, orders now.
pub(crate) fn kept_request(folder: &Path, remote: &RemoteComposite, keys: &RemoteKeys) -> Result<Option<(PathBuf, Vec<u8>, CeremonyRequest)>> {
    let party = super::recovery::Pinned::of(remote);
    let is = |named: &str, key: &[u8]| named.eq_ignore_ascii_case(&hex::encode(key));
    let mut kept: Vec<_> = flow::kept_requests(folder)?
        .into_iter()
        .filter(|(_, _, request)| {
            request.kind == CeremonyKind::Onboarding
                && request.party_id == party.party_id
                && request.network == party.network
                && is(&request.keys.root.p384_spki, &party.roots.0)
                && is(&request.keys.root.mldsa65_spki, &party.roots.1)
                && is(&request.keys.op_p384_spki, &keys.op_p384)
                && is(&request.keys.op_mldsa65_spki, &keys.op_mldsa65)
                && same_hosting(&request.hosting, &keys.hosting)
        })
        .collect();
    kept.sort_by_key(|(_, _, request)| std::cmp::Reverse(request.created_at_unix));
    Ok(kept.into_iter().next())
}

/// Registers the party with the record's keys, the hosting participant alone, and checks the four
/// transactions the server answers with; nothing is written.
pub(crate) async fn register(
    party_id: &str,
    signer: &AgentSigner,
    remote: &RemoteComposite,
    keys: &RemoteKeys,
    flags: &OnboardFlags,
    ledger: &mut impl Ledger,
) -> Result<Registered> {
    let invite = flags.invite_code.as_deref().ok_or_else(|| anyhow!("--invite-code is needed to register a new agent"))?;
    let agent_name = flags.agent_name.as_deref().ok_or_else(|| anyhow!("--agent-name is needed to register a new agent"))?;
    let (register_code, link_commitment) = crate::split_onboarding_invite(invite)?;
    let party = super::recovery::Pinned::of(remote);
    let roots = flow::keys_of(&party.roots);
    let ops = flow::keys_of(&(keys.op_p384, keys.op_mldsa65));
    let hint = party_id.split_once("::").map_or(party_id, |(hint, _)| hint).to_owned();
    let fingerprints = |keys: &[PartyPublicKey; 2]| keys.iter().map(PartyPublicKey::canton_fingerprint).collect::<Vec<_>>();
    let canonical = message_signing::canonical_register_composite_agent(
        &hint,
        Some(&register_code),
        flags.email.as_deref(),
        Some(agent_name),
        &fingerprints(&roots),
        2,
        &fingerprints(&ops),
        2,
        &[],
        1,
    );
    let registration_signatures = message_signatures(signer, &canonical)?;
    let evidence = RegisterEvidence {
        public_key_hex: signer.public_key().to_hex(),
        invite_code: register_code.clone(),
        canonical_b64: STANDARD.encode(&canonical),
        signature_b64: registration_signatures.first().map(|s| s.signature.clone()).unwrap_or_default(),
        recorded_at: agent_logic::clock::now_secs_i64(),
    };
    let outcome = ledger
        .register(RegisterCompositeAgentRequest {
            invite_code: Some(register_code.clone()),
            email: flags.email.clone(),
            agent_name: Some(agent_name.to_owned()),
            party_hint: hint,
            root_keys: roots.iter().map(descriptor_for).collect(),
            root_threshold: 2,
            operational_keys: ops.iter().map(descriptor_for).collect(),
            operational_threshold: 2,
            extra_hosts: Vec::new(),
            confirmation_threshold: 1,
            registration_signatures,
        })
        .await;
    let response = match classify_register_composite_outcome(outcome)? {
        RegisterCompositeOutcome::AlreadyAllocated(allocated) => bail!(
            "the server already allocated {allocated}, but this agent keeps no request its roots answered: \
             check the signer's record and the ceremony folder"
        ),
        RegisterCompositeOutcome::NeedsSignatures(response) => *response,
    };
    ensure!(response.party_id == party_id, "the server registered {}, not this agent's party {party_id}", response.party_id);
    let host = normalize_participant_uid_arg(&response.silvana_participant_uid);
    let expected = vec![ExpectedHost { participant_uid: host.clone(), permission: 2, onboarding: false }];
    let pairs: Vec<(Vec<u8>, Vec<u8>)> = response
        .topology_transactions
        .iter()
        .map(|t| (t.serialized_tx.clone(), t.tx_hash.clone()))
        .collect();
    topology::verify_composite_onboarding_txs(&pairs, response.multi_hash.as_deref(), party_id, &roots, &ops, &expected, 1)
        .context("the server's onboarding transactions do not check")?;
    Ok(Registered {
        registration: Registration {
            party_id: party_id.to_owned(),
            waiting_list_id: response.waiting_list_id,
            hosting_participant: host,
            invite_code: register_code,
            agent_name: Some(agent_name.to_owned()),
            email: flags.email.clone(),
        },
        evidence,
        invite_with_commitment: link_commitment.is_some().then(|| invite.trim().to_owned()),
        transactions: pairs.into_iter().map(|(tx, _)| tx).collect(),
        hosting: flow::hosting_of(&expected, 1),
    })
}

/// The request for the roots, once the record names the hosting the server's transactions name;
/// otherwise what the signer's operator is to run.
pub(crate) fn request_for(remote: &RemoteComposite, keys: &RemoteKeys, registered: &Registered) -> Result<CeremonyRequest> {
    if !same_hosting(&registered.hosting, &keys.hosting) {
        let host = &registered.registration.hosting_participant;
        bail!(
            "the server hosts the party on {host} (confirmation) with threshold 1, but the signer's record names {}. \
             On the signer: `local-operational-signer record hosting --record <the party's record> --host {host}=confirmation \
             --threshold 1`, then run `cloud-agent ceremony run` again",
            hosts_text(&keys.hosting)
        );
    }
    let party = super::recovery::Pinned::of(remote);
    let roots = RootKeys { p384_spki: hex::encode(party.roots.0), mldsa65_spki: hex::encode(party.roots.1) };
    let start = Start {
        network: party.network,
        party_id: party.party_id,
        roots: &roots,
        ops: flow::keys_of(&(keys.op_p384, keys.op_mldsa65)),
        dnd_serial: 1,
        ptp_serial: 1,
        hosting: registered.hosting.clone(),
        now_unix: flow::now_unix()?,
    };
    flow::onboarding_request(&start, &registered.transactions)
}

/// Keeps the registration evidence, and the invite's link part if it has one, in the control store.
async fn keep_evidence(config: &BaseConfig, registered: &Registered) -> Result<()> {
    use agent_logic::control_store::{ChainNetwork, ControlEnv, ControlStore};
    let ChainNetwork::Mapped(network) = agent_logic::control_store::chain_network(config.canton_chain.as_deref()) else {
        bail!("CANTON_CHAIN is not devnet or mainnet");
    };
    let party = agent_control::PartyId::parse(&config.party_id).map_err(|_| anyhow!("PARTY_AGENT is not a party id"))?;
    let env = ControlEnv {
        chain: config.canton_chain.clone(),
        party: Some(config.party_id.clone()),
        ..ControlEnv::from_process()
    };
    let store = ControlStore::locate(&env, network, &party)?;
    keep_evidence_in(&store, &registered.evidence, registered.invite_with_commitment.as_deref()).await
}

/// The evidence and the invite under the control store's lock, in the agent's store its lease.
async fn keep_evidence_in(
    store: &agent_logic::control_store::ControlStore,
    evidence: &RegisterEvidence,
    invite_with_commitment: Option<&str>,
) -> Result<()> {
    use agent_logic::control_store::PendingInviteLink;
    let _lock = store.lock().await?;
    store.write_evidence(evidence)?;
    if let Some(invite) = invite_with_commitment {
        store.write_pending_invite_link(&PendingInviteLink { invite_with_commitment: invite.to_owned() })?;
    }
    Ok(())
}

/// The four transactions signed: the roots' signatures from the response, and on PartyToParticipant
/// also the operational pair's, which the signer gives once it checks the roots' signature.
pub(crate) fn signed_transactions(
    remote: &RemoteComposite,
    request: &CeremonyRequest,
    response: &CeremonyResponse,
) -> Result<Vec<SignedTopologyTx>> {
    let transactions = request.topology_transactions()?;
    let [.., hosting_tx] = transactions.as_slice() else {
        bail!("an onboarding carries its transactions");
    };
    let pair = flow::current_op_pair(request)?;
    let hash = topology::topology_transaction_hash(hosting_tx);
    let root = flow::gate_root_signature(response, &hash)?;
    let (p384_der, mldsa65) = remote.sign_topology(transactions.clone(), vec![root], &hash, &pair)?;
    let mut signed = Vec::with_capacity(transactions.len());
    for tx in &transactions {
        let mut signatures = flow::root_canton_signatures(request, response, tx, &[RootSlot::Current])?;
        if tx == hosting_tx {
            signatures.extend(flow::op_canton_signatures(&pair, &p384_der, &mldsa65));
        }
        signed.push(SignedTopologyTx { serialized_tx: tx.clone(), signatures });
    }
    Ok(signed)
}

/// A kept request, its bytes as handed over, and the roots' answer to them.
pub(crate) struct Answered<'a> {
    pub request: &'a CeremonyRequest,
    pub json: &'a [u8],
    pub response: &'a CeremonyResponse,
}

/// Signs the topology the roots answered and submits it with the registration's waiting-list id.
pub(crate) async fn submit(
    signer: &AgentSigner,
    remote: &RemoteComposite,
    answered: Answered<'_>,
    registration: &Registration,
    ledger: &mut impl Ledger,
    out: &mut dyn Write,
) -> Result<()> {
    let Answered { request, json, response } = answered;
    ceremony::check_response(json, response)?;
    ensure!(registration.party_id == request.party_id, "the kept registration is of another party");
    let signed = signed_transactions(remote, request, response)?;
    let canonical = message_signing::canonical_submit_composite_onboarding(registration.waiting_list_id, &request.party_id, signed.len());
    let request_signatures = message_signatures(signer, &canonical)?;
    let submitted = ledger
        .submit(SubmitCompositeOnboardingSignaturesRequest {
            waiting_list_id: registration.waiting_list_id,
            party_id: request.party_id.clone(),
            signed_transactions: signed,
            multi_hash_signatures: Vec::new(),
            request_signatures,
        })
        .await;
    match submitted {
        Ok(reply) => {
            ensure!(reply.success, "the server refused the signed topology: {}", reply.message);
            writeln!(out, "Submitted the topology of {}.", request.party_id)?;
        }
        Err(status) if status.code() == tonic::Code::AlreadyExists => {
            writeln!(out, "The server already holds the topology of {}.", request.party_id)?;
        }
        Err(status) => return Err(anyhow::Error::new(status).context("SubmitCompositeOnboardingSignatures failed")),
    }
    Ok(())
}

/// Waits for the signer's operator to close the onboarding: the record ACTIVE, with its op-cert.
pub(crate) async fn wait_for_close(remote: &RemoteComposite, limit: Duration, out: &mut dyn Write) -> Result<()> {
    let deadline = tokio::time::Instant::now().checked_add(limit).ok_or_else(|| anyhow!("wait overflow"))?;
    let mut told = false;
    loop {
        match remote.refresh() {
            Ok(keys) if keys.party_state == PartyState::Active && keys.op_cert.is_some() => return Ok(()),
            Ok(_) if !told => {
                writeln!(
                    out,
                    "Waiting for the onboarding to be closed in the signer's record \
                     (`local-operational-signer ceremony close --record <the party's record>`)..."
                )?;
                told = true;
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("reading the signer's record failed: {e:#}"),
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            bail!("the onboarding is not closed in the signer's record yet; once it is, run `cloud-agent ceremony run` again");
        }
        tokio::time::sleep(CLOSE_POLL.min(deadline.saturating_duration_since(now))).await;
    }
}

/// Waits until the ledger shows the party at hosting serial 1 or later, through a session.
async fn wait_for_activation(config: &BaseConfig, out: &mut dyn Write) -> Result<()> {
    let signer = agent_logic::signer::resolve(&config.private_key)?;
    let mut client = crate::DAppProviderClient::with_signer(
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
    .context("opening the party's first session")?;
    let deadline = tokio::time::Instant::now()
        .checked_add(ACTIVATION_LIMIT)
        .ok_or_else(|| anyhow!("wait overflow"))?;
    loop {
        match client.get_party_topology_state().await {
            Ok(state) if state.ptp_serial >= 1 => {
                writeln!(
                    out,
                    "The ledger shows {} at namespace serial {} and hosting serial {}.",
                    config.party_id, state.dnd_serial, state.ptp_serial
                )?;
                return Ok(());
            }
            Ok(_) => {}
            Err(e) => tracing::warn!("reading the party's topology failed: {e:#}"),
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            bail!("the ledger does not show the party's topology yet; run `cloud-agent ceremony run` again later");
        }
        tokio::time::sleep(ACTIVATION_POLL.min(deadline.saturating_duration_since(now))).await;
    }
}

/// The ledger steps through the signer, once: preapprovals, user service, faucet on devnet, the
/// first top-up and USDCx where its bridge runs.
async fn ledger_steps(config: &BaseConfig, folder: &Path, network: &str, out: &mut dyn Write) -> Result<()> {
    if ledger_steps_ran(folder, &config.party_id, network)? {
        writeln!(out, "The onboarding's ledger steps have run already.")?;
        return Ok(());
    }
    wait_for_activation(config, out).await?;
    Box::pin(crate::complete_ledger_onboarding_remote(config)).await?;
    flow::keep_replacing(&folder.join(DONE_FILE), done_text(&config.party_id, network).as_bytes())?;
    writeln!(out, "Onboarded {}.", config.party_id)?;
    writeln!(
        out,
        "Next: to link it to its owner, order a genesis in the signer's record \
         (`local-operational-signer record order --record <the party's record> --order genesis`), then run \
         `cloud-agent ceremony run --code <the invite code>`. Then start the agent."
    )?;
    Ok(())
}

async fn grpc(config: &BaseConfig) -> Result<Grpc> {
    Ok(Grpc(DAppProviderServiceClient::new(crate::create_onboarding_channel(&config.orderbook_grpc_url).await?)))
}

/// Runs `run` or `finish` for an onboarding; `--wait-hours` bounds each wait for the roots and the close.
pub(crate) async fn run_command(
    config: &BaseConfig,
    signer: &AgentSigner,
    remote: &Arc<RemoteComposite>,
    command: CeremonyCommands,
    out: &mut dyn Write,
) -> Result<()> {
    let folder = flow::ceremony_folder();
    let (flags, wait_hours, named) = match command {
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
                remove_host.is_none() && threshold.is_none() && code.is_none() && !allow_unlinked_root_rotation,
                "an onboarding takes --invite-code, --agent-name and --email only"
            );
            (OnboardFlags { invite_code, agent_name, email }, wait_hours, None)
        }
        CeremonyCommands::Finish { request, response } => (OnboardFlags::default(), 24, Some((request, response))),
        CeremonyCommands::Status | CeremonyCommands::ServerConfig { .. } | CeremonyCommands::FindParty { .. } => {
            bail!("not an onboarding step")
        }
    };
    ensure!((1..=flow::MAX_WAIT_HOURS).contains(&wait_hours), "--wait-hours is 1 to {}", flow::MAX_WAIT_HOURS);
    let limit = Duration::from_secs(wait_hours.saturating_mul(3_600));
    let keys = remote.refresh()?;
    if keys.party_state == PartyState::Provisioning {
        let (path, json, request) = match named.as_ref() {
            Some((file, _)) => {
                let (path, json) = flow::finish_request(file)?;
                let request = CeremonyRequest::from_json(&json)?;
                (path, json, request)
            }
            None => match fresh_kept_request(&folder, remote, &keys, out)? {
                Some(kept) => kept,
                None => {
                    let flags = flags.or_kept(kept_registration(&folder)?.as_ref(), &config.party_id);
                    let registered = register(&config.party_id, signer, remote, &keys, &flags, &mut grpc(config).await?).await?;
                    let mut kept = serde_json::to_vec_pretty(&registered.registration)?;
                    kept.push(b'\n');
                    flow::keep_replacing(&registration_path(&folder), &kept)?;
                    keep_evidence(config, &registered).await?;
                    writeln!(
                        out,
                        "Registered {} (waiting list {}); the server hosts it on {}.",
                        config.party_id, registered.registration.waiting_list_id, registered.registration.hosting_participant
                    )?;
                    let request = request_for(remote, &keys, &registered)?;
                    let json = flow::request_bytes(&request)?;
                    let path = folder.join(format!("{}.json", signing_gate::record::document_sha256(&json)));
                    flow::keep(&path, &json)?;
                    remote.submit_ceremony(&json)?;
                    writeln!(out, "Handed the onboarding request to the signer; kept as {}", flow::kept_place(&path))?;
                    writeln!(out, "Request SHA-256: {}", signing_gate::record::document_sha256(&json))?;
                    (path, json, request)
                }
            },
        };
        ensure!(request.kind == CeremonyKind::Onboarding, "{} is not an onboarding request", path.display());
        let marker = flow::submitted_marker(&path);
        if !flow::kept_exists(&marker)? {
            let response = match named.as_ref().and_then(|(_, response)| response.as_ref()) {
                Some(file) => CeremonyResponse::from_json(&flow::read_document(file)?)?,
                None => match flow::held_response(remote, &json)? {
                    Some(response) => response,
                    None => {
                        writeln!(out, "Waiting up to {} for the roots' response...", flow::hours_text(limit.as_secs()))?;
                        flow::wait_for_response(
                            remote,
                            &json,
                            limit,
                            "the roots have not answered; once the signer holds their response, run `cloud-agent ceremony run` again",
                        )
                        .await?
                    }
                },
            };
            let registration = kept_registration(&folder)?
                .filter(|r| r.party_id == request.party_id)
                .ok_or_else(|| anyhow!("the ceremony folder keeps no registration of {}: run `cloud-agent ceremony run` again", request.party_id))?;
            let answered = Answered { request: &request, json: &json, response: &response };
            submit(signer, remote, answered, &registration, &mut grpc(config).await?, out).await?;
            flow::keep(&marker, b"submitted\n")?;
        }
        wait_for_close(remote, limit, out).await?;
    } else if let Some(kept) = closed_unsubmitted(&folder, remote)? {
        bail!(
            "the onboarding of {} was closed in the signer's record before this agent submitted its topology ({} \
             was never marked submitted), so the party is not on the ledger and the closed record no longer signs \
             its part. Ask the signer's operator to move the party's record out of the records folder and make it \
             again with `local-operational-signer record new` (the same roots give the same party) and `record \
             hosting`, then run `cloud-agent ceremony run` again, and close that onboarding only after the run says \
             \"Submitted the topology\"",
            config.party_id,
            flow::kept_place(&kept)
        );
    }
    ledger_steps(config, &folder, remote.network().as_str(), out).await
}

#[cfg(test)]
mod tests;
