//! The online side of a ceremony with the remote signer: prepare the change its record orders,
//! hand the request over, and once the roots have answered, sign and submit the change.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_control::AgentKey;
use agent_logic::config::BaseConfig;
use agent_logic::control_store::ControlEnv;
use agent_logic::signer::RemoteComposite;
use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Subcommand;
use message_signing::agent_session::{OperationalKeyCert, RootRotationLink};
use message_signing::{ML_DSA_65_SPKI_LEN, P384_SPKI_LEN, PartyKeySpec, PartyPublicKey};
use orderbook_proto::ledger::{
    CantonSignature, GetPartyTopologyStateResponse, HostingParticipantState, HostingPermission, HostingTarget,
    HostingUpdateKind, PartyKeySpec as ProtoKeySpec, RotationTarget, SignedTopologyTx,
};
use orderbook_proto::signer::RootSignature;
use sha2::Digest as _;
use signing_gate::ceremony;
use signing_gate::record::{
    CEREMONY_SCHEMA, CeremonyKeys, CeremonyKind, CeremonyRequest, CeremonyResponse, CeremonySignature,
    CeremonySubject, Host, Hosting, RootKeys, RootSlot, document_sha256, spki,
};
use signing_gate::request::MAX_CEREMONY_JSON_BYTES;
use signing_gate::topology::{self, ExpectedHost};

use super::entry::{Control, Unlinked};
use crate::DAppProviderClient;
use crate::composite_ops::{
    ROTATION_POLL_INTERVAL, ROTATION_TOTAL_WAIT_TIMEOUT, current_ptp, descriptor_for, ensure_next_serial,
    ensure_no_conflicting_hosting_state, hosts_after_remove, normalize_participant_uid_arg,
    refused_before_submission,
};

/// How often the signer is asked whether the roots have answered.
const RESPONSE_POLL: Duration = Duration::from_secs(30);
/// Most hours `ceremony run` waits for the roots.
pub(crate) const MAX_WAIT_HOURS: u64 = 24 * 7;
/// Where requests are kept, under the agent folder.
const CEREMONY_FOLDER: &str = "ceremonies";

pub(crate) type Pair = ([u8; P384_SPKI_LEN], [u8; ML_DSA_65_SPKI_LEN]);

/// Subcommands under `cloud-agent ceremony`; they need the remote signer.
#[derive(Subcommand, Debug, Clone)]
pub enum CeremonyCommands {
    /// Show the signer's record: its state, the ceremony it orders, serials and pending keys
    Status,
    /// Prepare the ceremony the signer's record orders, hand it over, wait for the roots, finish it.
    /// Stop the agent first: until the record is closed, the signer signs with the old keys.
    Run {
        /// For a hosting_remove order: the participant to remove
        #[arg(long, value_name = "UID")]
        remove_host: Option<String>,
        /// For a hosting_threshold order, or with --remove-host: the confirmation threshold after it
        #[arg(long, value_name = "N")]
        threshold: Option<u32>,
        /// For a genesis order: the link code (LNK-…) the owner created for this agent
        #[arg(long, value_name = "LNK-CODE")]
        code: Option<String>,
        /// For a root_rotation order of an agent not linked in agent control: rotate anyway; it can
        /// never be linked afterwards
        #[arg(long)]
        allow_unlinked_root_rotation: bool,
        /// Hours to wait for the roots' response (1-168); a control entry's day ends the wait sooner
        #[arg(long, default_value_t = 24)]
        wait_hours: u64,
    },
    /// Finish a ceremony handed over earlier, from the request `run` kept.
    /// Stop the agent first: until the record is closed, the signer signs with the old keys.
    Finish {
        /// The request file, as `run` kept it in the agent folder's ceremonies/
        #[arg(long, value_name = "FILE")]
        request: PathBuf,
        /// The roots' response; without it the signer must hold the response
        #[arg(long, value_name = "FILE")]
        response: Option<PathBuf>,
    },
}

/// A hosting change the operator names; the record orders its kind.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostingChange {
    Remove {
        participant_uid: String,
        confirmation_threshold: Option<u32>,
    },
    Threshold {
        confirmation_threshold: u32,
    },
}

impl HostingChange {
    /// The change `run`'s flags name, if any.
    pub fn from_flags(remove_host: Option<String>, threshold: Option<u32>) -> Option<Self> {
        match (remove_host, threshold) {
            (Some(participant_uid), confirmation_threshold) => Some(Self::Remove {
                participant_uid,
                confirmation_threshold,
            }),
            (None, Some(confirmation_threshold)) => Some(Self::Threshold { confirmation_threshold }),
            (None, None) => None,
        }
    }
}

/// What `run` names beside the record's order.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunFlags {
    pub change: Option<HostingChange>,
    /// A genesis order's link code.
    pub code: Option<String>,
    pub allow_unlinked_root_rotation: bool,
}

impl RunFlags {
    /// Refuses a flag that another order takes.
    pub fn check(&self, kind: CeremonyKind) -> Result<()> {
        let order = kind.as_str();
        ensure!(
            self.code.is_none() || kind == CeremonyKind::Genesis,
            "--code is for a genesis order; the signer's record orders a {order}"
        );
        ensure!(
            !self.allow_unlinked_root_rotation || kind == CeremonyKind::RootRotation,
            "--allow-unlinked-root-rotation is for a root_rotation order; the signer's record orders a {order}"
        );
        Ok(())
    }
}

/// Where a request starts from: the party, its keys and serials, and its hosting now.
pub struct Start<'a> {
    pub network: &'a str,
    pub party_id: &'a str,
    pub roots: &'a RootKeys,
    pub ops: [PartyPublicKey; 2],
    pub dnd_serial: u32,
    pub ptp_serial: u32,
    pub hosting: Hosting,
    pub now_unix: i64,
}

impl Start<'_> {
    fn issued_at(&self) -> Result<u64> {
        u64::try_from(self.now_unix).map_err(|_| anyhow!("the clock is before 1970"))
    }
}

fn next(serial: u32) -> Result<u32> {
    serial.checked_add(1).ok_or_else(|| anyhow!("serial overflow"))
}

fn spki_hex(key: &PartyPublicKey) -> String {
    hex::encode(key.as_bytes())
}

fn encoded(transactions: &[Vec<u8>]) -> Vec<String> {
    transactions.iter().map(|tx| STANDARD.encode(tx)).collect()
}

/// The record's order as a ceremony kind.
pub fn kind_of(order: &str) -> Result<CeremonyKind> {
    CeremonyKind::ALL
        .into_iter()
        .find(|kind| kind.as_str() == order)
        .ok_or_else(|| anyhow!("the signer's record orders an unknown ceremony {order:?}"))
}

/// Hosts as a request names them.
pub fn hosting_of(hosts: &[ExpectedHost], confirmation_threshold: u32) -> Hosting {
    Hosting {
        hosts: hosts
            .iter()
            .map(|h| Host {
                participant_uid: h.participant_uid.clone(),
                permission: h.permission,
                onboarding: h.onboarding,
            })
            .collect(),
        confirmation_threshold,
    }
}

fn base_request(start: &Start<'_>, kind: CeremonyKind) -> CeremonyRequest {
    let [p384, mldsa65] = &start.ops;
    CeremonyRequest {
        schema: CEREMONY_SCHEMA.into(),
        network: start.network.into(),
        party_id: start.party_id.into(),
        kind,
        dnd_serial: start.dnd_serial,
        ptp_serial: start.ptp_serial,
        new_dnd_serial: None,
        new_ptp_serial: None,
        topology_transactions_b64: Vec::new(),
        op_cert_canonical_b64: None,
        root_link_canonical_b64: None,
        control_entry_b64: None,
        keys: CeremonyKeys {
            root: start.roots.clone(),
            new_root: None,
            op_p384_spki: spki_hex(p384),
            op_mldsa65_spki: spki_hex(mldsa65),
            new_op_p384_spki: None,
            new_op_mldsa65_spki: None,
        },
        hosting: start.hosting.clone(),
        created_at_unix: start.now_unix,
    }
}

fn op_cert_b64(start: &Start<'_>, roots: [PartyPublicKey; 2], ops: &[PartyPublicKey; 2], dnd: u32, ptp: u32) -> Result<String> {
    let [root_p384, root_mldsa65] = roots;
    let [op_p384, op_mldsa65] = ops;
    let canonical = OperationalKeyCert {
        network: start.network.into(),
        party_id: start.party_id.into(),
        dnd_serial: dnd,
        ptp_serial: ptp,
        root_p384_public_key: root_p384,
        root_mldsa65_public_key: root_mldsa65,
        op_p384_public_key: op_p384.clone(),
        op_mldsa65_public_key: op_mldsa65.clone(),
        issued_at: start.issued_at()?,
    }
    .canonical_bytes()?;
    Ok(STANDARD.encode(canonical))
}

/// An op rotation to `new_ops` over the prepared hosting transaction, with a linked agent's rotation
/// `entry`; checked as the roots check it.
pub fn op_rotation_request(
    start: &Start<'_>,
    new_ops: &[PartyPublicKey; 2],
    transaction: &[u8],
    entry: Option<&[u8]>,
) -> Result<CeremonyRequest> {
    let ptp = next(start.ptp_serial)?;
    let [p384, mldsa65] = new_ops;
    let mut request = base_request(start, CeremonyKind::OpRotation);
    request.new_ptp_serial = Some(ptp);
    request.keys.new_op_p384_spki = Some(spki_hex(p384));
    request.keys.new_op_mldsa65_spki = Some(spki_hex(mldsa65));
    request.topology_transactions_b64 = encoded(&[transaction.to_vec()]);
    request.op_cert_canonical_b64 = Some(op_cert_b64(start, start.roots.public_keys()?, new_ops, start.dnd_serial, ptp)?);
    request.control_entry_b64 = entry.map(|bytes| STANDARD.encode(bytes));
    ceremony::verify_request(&request)?;
    Ok(request)
}

/// The first stage of an op recovery: the op-cert of `new_ops` at the next hosting serial, alone, so
/// that the new pair can open a session; it names no hosts.
pub fn op_recovery_op_cert_request(start: &Start<'_>, new_ops: &[PartyPublicKey; 2]) -> Result<CeremonyRequest> {
    let ptp = next(start.ptp_serial)?;
    let [p384, mldsa65] = new_ops;
    let mut request = base_request(start, CeremonyKind::OpRecovery);
    request.hosting = Hosting {
        hosts: Vec::new(),
        confirmation_threshold: 0,
    };
    request.new_ptp_serial = Some(ptp);
    request.keys.new_op_p384_spki = Some(spki_hex(p384));
    request.keys.new_op_mldsa65_spki = Some(spki_hex(mldsa65));
    request.op_cert_canonical_b64 = Some(op_cert_b64(start, start.roots.public_keys()?, new_ops, start.dnd_serial, ptp)?);
    ceremony::verify_request(&request)?;
    Ok(request)
}

/// The second stage of an op recovery: what an op rotation carries, with the op-cert `op_cert_b64`
/// the first stage certified; checked as the roots check it.
pub fn op_recovery_change_request(
    start: &Start<'_>,
    new_ops: &[PartyPublicKey; 2],
    transaction: &[u8],
    entry: Option<&[u8]>,
    op_cert_b64: &str,
) -> Result<CeremonyRequest> {
    let mut request = op_rotation_request(start, new_ops, transaction, entry)?;
    request.kind = CeremonyKind::OpRecovery;
    request.op_cert_canonical_b64 = Some(op_cert_b64.to_owned());
    ceremony::verify_request(&request)?;
    Ok(request)
}

/// A root rotation to `new_roots` over the prepared transactions, with the link to the new roots,
/// the op-cert under them and a linked agent's rotation `entry`; checked as the roots check it.
pub fn root_rotation_request(
    start: &Start<'_>,
    new_roots: &RootKeys,
    transactions: &[Vec<u8>],
    entry: Option<&[u8]>,
) -> Result<CeremonyRequest> {
    let dnd = next(start.dnd_serial)?;
    let [old_p384, old_mldsa65] = start.roots.public_keys()?;
    let [new_p384, new_mldsa65] = new_roots.public_keys()?;
    let link = RootRotationLink {
        network: start.network.into(),
        party_id: start.party_id.into(),
        from_dnd_serial: start.dnd_serial,
        to_dnd_serial: dnd,
        old_root_p384_public_key: old_p384,
        old_root_mldsa65_public_key: old_mldsa65,
        new_root_p384_public_key: new_p384.clone(),
        new_root_mldsa65_public_key: new_mldsa65.clone(),
        issued_at: start.issued_at()?,
    }
    .canonical_bytes()?;
    let mut request = base_request(start, CeremonyKind::RootRotation);
    request.new_dnd_serial = Some(dnd);
    request.keys.new_root = Some(new_roots.clone());
    request.topology_transactions_b64 = encoded(transactions);
    request.root_link_canonical_b64 = Some(STANDARD.encode(link));
    request.op_cert_canonical_b64 = Some(op_cert_b64(start, [new_p384, new_mldsa65], &start.ops, dnd, start.ptp_serial)?);
    request.control_entry_b64 = entry.map(|bytes| STANDARD.encode(bytes));
    ceremony::verify_request(&request)?;
    Ok(request)
}

/// The agent's first control entry, for the roots to co-sign; checked as the roots check it.
pub fn genesis_request(start: &Start<'_>, entry: &[u8]) -> Result<CeremonyRequest> {
    let mut request = base_request(start, CeremonyKind::Genesis);
    request.control_entry_b64 = Some(STANDARD.encode(entry));
    ceremony::verify_request(&request)?;
    Ok(request)
}

/// A hosting change to `hosting` over the prepared transaction; checked as the roots check it.
pub fn hosting_request(start: &Start<'_>, kind: CeremonyKind, hosting: Hosting, transaction: &[u8]) -> Result<CeremonyRequest> {
    let mut request = base_request(start, kind);
    request.hosting = hosting;
    request.new_ptp_serial = Some(next(start.ptp_serial)?);
    request.topology_transactions_b64 = encoded(&[transaction.to_vec()]);
    ceremony::verify_request(&request)?;
    Ok(request)
}

fn decode(field: &str, value: &str) -> Result<Vec<u8>> {
    STANDARD.decode(value).map_err(|_| anyhow!("{field} is not base64"))
}

fn topology_signature<'a>(response: &'a CeremonyResponse, slot: RootSlot, covers: &str) -> Result<&'a CeremonySignature> {
    response
        .signatures
        .iter()
        .find(|s| s.subject == CeremonySubject::TopologyHash && s.signer == slot && s.covers.eq_ignore_ascii_case(covers))
        .ok_or_else(|| anyhow!("the response lacks the {slot:?} roots' signature over {covers}"))
}

fn roots_in(request: &CeremonyRequest, slot: RootSlot) -> Result<&RootKeys> {
    match slot {
        RootSlot::Current => Ok(&request.keys.root),
        RootSlot::Pending => request
            .keys
            .new_root
            .as_ref()
            .ok_or_else(|| anyhow!("the request names no new roots")),
    }
}

/// The roots' Canton signatures over one transaction: a namespace delegation takes only its own
/// key's, any other transaction both keys of each pair in `slots`.
pub fn root_canton_signatures(
    request: &CeremonyRequest,
    response: &CeremonyResponse,
    transaction: &[u8],
    slots: &[RootSlot],
) -> Result<Vec<CantonSignature>> {
    let covers = hex::encode(topology::topology_transaction_hash(transaction));
    let delegated = topology::delegated_namespace(transaction)?;
    let mut out = Vec::new();
    for slot in slots {
        let keys = roots_in(request, *slot)?.public_keys()?;
        let signing: Vec<&PartyPublicKey> = keys
            .iter()
            .filter(|key| delegated.as_deref().is_none_or(|namespace| namespace == key.canton_fingerprint()))
            .collect();
        if signing.is_empty() {
            continue;
        }
        let signature = topology_signature(response, *slot, &covers)?;
        for key in signing {
            let (value, spec) = match key.key_spec() {
                PartyKeySpec::EcP384 => (&signature.p384_der_b64, ProtoKeySpec::EcP384),
                PartyKeySpec::MlDsa65 => (&signature.mldsa65_b64, ProtoKeySpec::MlDsa65),
                PartyKeySpec::Ed25519 => bail!("a root of another type"),
            };
            out.push(CantonSignature {
                signature: STANDARD.encode(decode("a root signature", value)?),
                signed_by: key.canton_fingerprint(),
                key_spec: spec as i32,
            });
        }
    }
    ensure!(!out.is_empty(), "no root of the request signs transaction {covers}");
    Ok(out)
}

/// The current roots' signature over `hash`, which the signer checks before the op half.
pub fn gate_root_signature(response: &CeremonyResponse, hash: &[u8]) -> Result<RootSignature> {
    let signature = topology_signature(response, RootSlot::Current, &hex::encode(hash))?;
    Ok(RootSignature {
        hash: hash.to_vec(),
        p384_der: decode("p384_der_b64", &signature.p384_der_b64)?,
        mldsa65: decode("mldsa65_b64", &signature.mldsa65_b64)?,
    })
}

fn op_canton_signatures(pair: &Pair, p384_der: &[u8], mldsa65: &[u8]) -> [CantonSignature; 2] {
    let [p384_key, mldsa65_key] = keys_of(pair);
    [
        CantonSignature {
            signature: STANDARD.encode(p384_der),
            signed_by: p384_key.canton_fingerprint(),
            key_spec: ProtoKeySpec::EcP384 as i32,
        },
        CantonSignature {
            signature: STANDARD.encode(mldsa65),
            signed_by: mldsa65_key.canton_fingerprint(),
            key_spec: ProtoKeySpec::MlDsa65 as i32,
        },
    ]
}

pub(crate) fn keys_of(pair: &Pair) -> [PartyPublicKey; 2] {
    let (p384, mldsa65) = pair;
    [PartyPublicKey::EcP384(*p384), PartyPublicKey::MlDsa65(*mldsa65)]
}

fn pair_of(p384: &str, mldsa65: &str) -> Result<Pair> {
    match (spki(p384, PartyKeySpec::EcP384)?, spki(mldsa65, PartyKeySpec::MlDsa65)?) {
        (PartyPublicKey::EcP384(p384), PartyPublicKey::MlDsa65(mldsa65)) => Ok((p384, mldsa65)),
        _ => bail!("an operational pair of another type"),
    }
}

pub(crate) fn new_op_pair(request: &CeremonyRequest) -> Result<Pair> {
    let (Some(p384), Some(mldsa65)) = (&request.keys.new_op_p384_spki, &request.keys.new_op_mldsa65_spki) else {
        bail!("the request names no new operational pair");
    };
    pair_of(p384, mldsa65)
}

pub(crate) fn current_op_pair(request: &CeremonyRequest) -> Result<Pair> {
    pair_of(&request.keys.op_p384_spki, &request.keys.op_mldsa65_spki)
}

fn composite_key(roots: &Pair, ops: &Pair) -> Result<AgentKey> {
    AgentKey::composite_p384_mldsa65(&roots.0, &roots.1, &ops.0, &ops.1)
        .map_err(|e| anyhow!("invalid composite agent key: {}", e.code_name()))
}

fn new_serial(serial: Option<u32>) -> Result<u32> {
    serial.ok_or_else(|| anyhow!("the request names no new serial"))
}

fn sorted<T: Ord>(mut items: Vec<T>) -> Vec<T> {
    items.sort();
    items
}

/// Whether the ledger shows the change `request` makes.
pub fn shows(state: &GetPartyTopologyStateResponse, request: &CeremonyRequest) -> Result<bool> {
    match request.kind {
        CeremonyKind::OpRotation | CeremonyKind::OpRecovery => {
            let ptp = new_serial(request.new_ptp_serial)?;
            let want = sorted(keys_of(&new_op_pair(request)?).iter().map(PartyPublicKey::canton_fingerprint).collect());
            let have = sorted(state.operational_keys.iter().map(|k| k.fingerprint.clone()).collect());
            Ok(state.ptp_serial >= ptp && have == want)
        }
        CeremonyKind::RootRotation => {
            let dnd = new_serial(request.new_dnd_serial)?;
            let roots = roots_in(request, RootSlot::Pending)?.public_keys()?;
            let want = sorted(roots.iter().map(PartyPublicKey::canton_fingerprint).collect());
            Ok(state.dnd_serial >= dnd && sorted(state.root_owner_fingerprints.clone()) == want)
        }
        CeremonyKind::HostingRemove | CeremonyKind::HostingThreshold => {
            let ptp = new_serial(request.new_ptp_serial)?;
            let live = current_ptp(state)?;
            Ok(state.ptp_serial >= ptp
                && live.confirmation_threshold == request.hosting.confirmation_threshold
                && sorted(live.hosts) == sorted(request.hosting.expected_hosts()))
        }
        CeremonyKind::Genesis => bail!("a genesis changes no topology"),
        other => bail!("{} ceremonies do not run from this command yet", other.as_str()),
    }
}

pub(crate) fn ensure_serials(state: &GetPartyTopologyStateResponse, dnd: u32, ptp: u32, what: &str) -> Result<()> {
    ensure!(
        state.dnd_serial == dnd && state.ptp_serial == ptp,
        "the ledger is at namespace serial {} and hosting serial {}, but {what} at {dnd} and {ptp}; nothing was submitted",
        state.dnd_serial,
        state.ptp_serial
    );
    Ok(())
}

pub(crate) fn now_unix() -> Result<i64> {
    let now = agent_logic::clock::unix_now().ok_or_else(|| anyhow!("the clock is before 1970"))?;
    i64::try_from(now.as_secs()).map_err(|_| anyhow!("clock overflow"))
}

/// The request's bytes as kept and handed over.
pub fn request_bytes(request: &CeremonyRequest) -> Result<Vec<u8>> {
    let mut json = serde_json::to_vec_pretty(request)?;
    json.push(b'\n');
    ensure!(json.len() <= MAX_CEREMONY_JSON_BYTES, "the request is larger than a ceremony document may be");
    Ok(json)
}

pub(crate) fn read_document(path: &Path) -> Result<Vec<u8>> {
    let meta = std::fs::symlink_metadata(path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    ensure!(meta.is_file(), "{} is not a plain file", path.display());
    ensure!(
        usize::try_from(meta.len()).is_ok_and(|len| len <= MAX_CEREMONY_JSON_BYTES),
        "{} is larger than a ceremony document may be",
        path.display()
    );
    std::fs::read(path).map_err(|e| anyhow!("{}: {e}", path.display()))
}

/// Writes `json` to `path` unless it already holds exactly that.
pub(crate) fn keep(path: &Path, json: &[u8]) -> Result<()> {
    if std::fs::symlink_metadata(path).is_ok() {
        ensure!(read_document(path)? == json, "{} holds another document", path.display());
        return Ok(());
    }
    crate::control::sync::write_new_private(path, json)
}

/// The remote signer, the ledger service and the control log, as a ceremony uses them.
pub struct Online {
    pub remote: Arc<RemoteComposite>,
    pub client: DAppProviderClient,
    /// Where each request is kept, by its SHA-256, before the signer is handed it.
    pub folder: PathBuf,
    pub control: Control,
    /// The op-cert a recovery's first stage certified, which its second stage carries.
    pub recovery_op_cert: Option<String>,
}

/// How long `run` waits for the roots, in seconds: `wait_hours`, ended sooner so that a carried
/// entry keeps its upload margin; and whether the entry ends it.
pub fn wait_secs(request: &CeremonyRequest, wait_hours: u64, now_unix: u64) -> Result<(u64, bool)> {
    let asked = wait_hours.saturating_mul(3_600);
    let Some(deadline) = ceremony::entry_deadline(request)? else {
        return Ok((asked, false));
    };
    let last = deadline.saturating_sub(ceremony::ENTRY_UPLOAD_MARGIN_SECS);
    ensure!(now_unix < last, "the request's control entry has no time left: prepare the ceremony again");
    let left = last.saturating_sub(now_unix);
    Ok((asked.min(left), left <= asked))
}

pub(crate) fn hours_text(secs: u64) -> String {
    let hours = secs.checked_div(3_600).unwrap_or_default();
    let minutes = secs.checked_rem(3_600).and_then(|rest| rest.checked_div(60)).unwrap_or_default();
    format!("{hours} h {minutes:02} min")
}

impl Online {
    /// Prepares the ceremony the signer's record orders, checked as the roots check it.
    pub async fn prepare(&mut self, flags: &RunFlags, out: &mut dyn Write) -> Result<CeremonyRequest> {
        let keys = self.remote.refresh()?;
        let order = keys
            .ceremony_order
            .as_deref()
            .ok_or_else(|| anyhow!("the signer's record orders no ceremony"))?;
        let kind = kind_of(order)?;
        flags.check(kind)?;
        let change = flags.change.as_ref();
        let state = self.client.get_party_topology_state().await?;
        ensure_serials(&state, keys.dnd_serial, keys.ptp_serial, "the signer's record is")?;
        let current = current_ptp(&state)?;
        let (root_p384, root_mldsa65) = self.remote.root_spkis();
        let root_pair: Pair = (*root_p384, *root_mldsa65);
        let roots = RootKeys {
            p384_spki: hex::encode(root_p384),
            mldsa65_spki: hex::encode(root_mldsa65),
        };
        let start = Start {
            network: self.remote.network().as_str(),
            party_id: self.remote.party_id(),
            roots: &roots,
            ops: keys_of(&(keys.op_p384, keys.op_mldsa65)),
            dnd_serial: state.dnd_serial,
            ptp_serial: state.ptp_serial,
            hosting: hosting_of(&current.hosts, current.confirmation_threshold),
            now_unix: now_unix()?,
        };
        match (kind, change) {
            (CeremonyKind::OpRotation, None) => {
                let pending = keys
                    .op_pending
                    .ok_or_else(|| anyhow!("the signer's record names no pending operational pair"))?;
                let new_ops = keys_of(&pending);
                let prep = self
                    .client
                    .prepare_key_rotation(RotationTarget::Operational, new_ops.iter().map(descriptor_for).collect(), 2)
                    .await?;
                ensure_next_serial("PartyToParticipant", state.ptp_serial, (prep.current_serial, prep.next_serial))?;
                let [tx] = prep.topology_transactions.as_slice() else {
                    bail!("PrepareKeyRotation returned {} transactions, not one", prep.topology_transactions.len());
                };
                let new_key = composite_key(&root_pair, &pending)?;
                let entry = self
                    .control
                    .rotation_entry(new_key, next(state.ptp_serial)?, Unlinked::Skip, out)
                    .await?;
                op_rotation_request(&start, &new_ops, &tx.serialized_tx, entry.as_deref())
            }
            (CeremonyKind::OpRecovery, None) => {
                let op_cert = self.recovery_op_cert.as_deref().ok_or_else(|| {
                    anyhow!("the second stage of an op recovery carries the op-cert its first stage certified")
                })?;
                let pending = keys
                    .op_pending
                    .ok_or_else(|| anyhow!("the signer's record names no pending operational pair"))?;
                let new_ops = keys_of(&pending);
                let prep = self
                    .client
                    .prepare_key_rotation(RotationTarget::Operational, new_ops.iter().map(descriptor_for).collect(), 2)
                    .await?;
                ensure_next_serial("PartyToParticipant", state.ptp_serial, (prep.current_serial, prep.next_serial))?;
                let [tx] = prep.topology_transactions.as_slice() else {
                    bail!("PrepareKeyRotation returned {} transactions, not one", prep.topology_transactions.len());
                };
                let new_key = composite_key(&root_pair, &pending)?;
                let entry = self
                    .control
                    .rotation_entry(new_key, next(state.ptp_serial)?, Unlinked::Skip, out)
                    .await?;
                op_recovery_change_request(&start, &new_ops, &tx.serialized_tx, entry.as_deref(), op_cert)
            }
            (CeremonyKind::RootRotation, None) => {
                let new_root_pair = keys
                    .root_pending
                    .ok_or_else(|| anyhow!("the signer's record names no pending roots"))?;
                let (p384, mldsa65) = new_root_pair;
                let new_roots = RootKeys {
                    p384_spki: hex::encode(p384),
                    mldsa65_spki: hex::encode(mldsa65),
                };
                let descriptors = new_roots.public_keys()?.iter().map(descriptor_for).collect();
                let prep = self.client.prepare_key_rotation(RotationTarget::Root, descriptors, 2).await?;
                ensure_next_serial(
                    "DecentralizedNamespaceDefinition",
                    state.dnd_serial,
                    (prep.current_serial, prep.next_serial),
                )?;
                let transactions: Vec<Vec<u8>> =
                    prep.topology_transactions.into_iter().map(|tx| tx.serialized_tx).collect();
                let new_key = composite_key(&new_root_pair, &(keys.op_p384, keys.op_mldsa65))?;
                let unlinked = if flags.allow_unlinked_root_rotation { Unlinked::Skip } else { Unlinked::Refuse };
                let entry = self
                    .control
                    .rotation_entry(new_key, next(state.dnd_serial)?, unlinked, out)
                    .await?;
                root_rotation_request(&start, &new_roots, &transactions, entry.as_deref())
            }
            (CeremonyKind::Genesis, None) => {
                let code = flags.code.as_deref().ok_or_else(|| {
                    anyhow!("the signer's record orders a genesis: pass --code with the link code (LNK-…) the owner created for this agent")
                })?;
                let entry = self.control.genesis_entry(code, out).await?;
                genesis_request(&start, &entry)
            }
            (
                CeremonyKind::HostingRemove,
                Some(HostingChange::Remove {
                    participant_uid,
                    confirmation_threshold,
                }),
            ) => {
                let uid = normalize_participant_uid_arg(participant_uid);
                ensure_no_conflicting_hosting_state(&state, Some(&uid), "remove")?;
                let remaining = hosts_after_remove(&current.hosts, &uid)?;
                let confirmers = u32::try_from(remaining.iter().filter(|h| h.permission == 2).count())
                    .unwrap_or(1)
                    .max(1);
                let threshold = confirmation_threshold.unwrap_or(state.confirmation_threshold.min(confirmers));
                let target = HostingTarget {
                    participant_uid: uid,
                    permission: HostingPermission::Unspecified as i32,
                    state: HostingParticipantState::Unspecified as i32,
                };
                let prep = self
                    .client
                    .prepare_hosting_update(HostingUpdateKind::RemoveHost, Some(target), threshold, false)
                    .await?;
                ensure_next_serial("PartyToParticipant", state.ptp_serial, (prep.current_serial, prep.next_serial))?;
                let tx = prep
                    .topology_transaction
                    .ok_or_else(|| anyhow!("PrepareHostingUpdate returned no topology transaction"))?;
                hosting_request(&start, kind, hosting_of(&remaining, threshold), &tx.serialized_tx)
            }
            (CeremonyKind::HostingThreshold, Some(HostingChange::Threshold { confirmation_threshold })) => {
                ensure_no_conflicting_hosting_state(&state, None, "set-threshold")?;
                let prep = self
                    .client
                    .prepare_hosting_update(HostingUpdateKind::SetThreshold, None, *confirmation_threshold, false)
                    .await?;
                ensure_next_serial("PartyToParticipant", state.ptp_serial, (prep.current_serial, prep.next_serial))?;
                let tx = prep
                    .topology_transaction
                    .ok_or_else(|| anyhow!("PrepareHostingUpdate returned no topology transaction"))?;
                let hosting = hosting_of(&current.hosts, *confirmation_threshold);
                hosting_request(&start, kind, hosting, &tx.serialized_tx)
            }
            (CeremonyKind::HostingRemove, _) => bail!("the signer's record orders a host removal: pass --remove-host"),
            (CeremonyKind::HostingThreshold, _) => {
                bail!("the signer's record orders a threshold change: pass --threshold alone")
            }
            (
                CeremonyKind::OpRotation | CeremonyKind::OpRecovery | CeremonyKind::RootRotation | CeremonyKind::Genesis,
                Some(_),
            ) => {
                bail!("the signer's record orders a {order}, not a hosting change")
            }
            (CeremonyKind::Onboarding | CeremonyKind::HostingAdd, _) => {
                bail!("{order} ceremonies do not run from this command yet")
            }
        }
    }

    /// Keeps the request in the folder by its SHA-256, then hands it to the signer; returns the file.
    pub fn submit(&self, json: &[u8]) -> Result<PathBuf> {
        let path = self.folder.join(format!("{}.json", document_sha256(json)));
        keep(&path, json)?;
        self.remote.submit_ceremony(json)?;
        Ok(path)
    }

    /// The roots' response to the request `json`, once the signer holds it.
    pub fn response(&self, json: &[u8]) -> Result<Option<CeremonyResponse>> {
        held_response(&self.remote, json)
    }

    /// Waits up to `limit` for the roots' response to the request `json`; `late` says what to do then.
    pub async fn wait_for_response(&self, json: &[u8], limit: Duration, late: &str) -> Result<CeremonyResponse> {
        wait_for_response(&self.remote, json, limit, late).await
    }

    /// Uploads the control entry a checked response completes, then signs and submits the change it
    /// answers and waits for the ledger to show it; nothing reaches the ledger before the entry.
    pub async fn finish(&mut self, json: &[u8], response: &CeremonyResponse, out: &mut dyn Write) -> Result<CeremonyRequest> {
        let request = ceremony::check_response(json, response)?;
        ensure!(
            request.party_id == self.remote.party_id() && request.network == self.remote.network().as_str(),
            "the request is for another party or network"
        );
        if request.control_entry_b64.is_some() {
            self.control.finish_entry(&self.remote, &request, response, out).await?;
        } else if matches!(
            request.kind,
            CeremonyKind::OpRotation | CeremonyKind::OpRecovery | CeremonyKind::RootRotation
        ) {
            let party = agent_control::PartyId::parse(&request.party_id)
                .map_err(|_| anyhow!("the request's party is malformed"))?;
            ensure!(
                !self.control.is_linked(self.remote.network(), &party)?,
                "this agent is linked in agent control and the request carries no rotation entry: run \
                 `cloud-agent ceremony run` again"
            );
        }
        if request.kind == CeremonyKind::Genesis {
            return Ok(request);
        }
        let state = self.client.get_party_topology_state().await?;
        if shows(&state, &request)? {
            return Ok(request);
        }
        ensure_serials(&state, request.dnd_serial, request.ptp_serial, "the request starts")?;
        let transactions = request.topology_transactions()?;
        let outcome = match request.kind {
            CeremonyKind::OpRotation | CeremonyKind::OpRecovery => {
                let [tx] = transactions.as_slice() else {
                    bail!("an op rotation has one transaction");
                };
                let ptp = new_serial(request.new_ptp_serial)?;
                let pair = new_op_pair(&request)?;
                let hash = topology::topology_transaction_hash(tx);
                let root = gate_root_signature(response, &hash)?;
                let (p384_der, mldsa65) = self.remote.sign_topology(vec![tx.clone()], vec![root], &hash, &pair)?;
                let mut signatures = root_canton_signatures(&request, response, tx, &[RootSlot::Current])?;
                signatures.extend(op_canton_signatures(&pair, &p384_der, &mldsa65));
                let signed = vec![SignedTopologyTx {
                    serialized_tx: tx.clone(),
                    signatures,
                }];
                let descriptors = keys_of(&pair).iter().map(descriptor_for).collect();
                self.client
                    .execute_key_rotation(RotationTarget::Operational, ptp, descriptors, 2, signed)
                    .await
                    .map(|r| (r.success, r.message))
            }
            CeremonyKind::RootRotation => {
                let dnd = new_serial(request.new_dnd_serial)?;
                let new_roots = roots_in(&request, RootSlot::Pending)?.public_keys()?;
                let signed = transactions
                    .iter()
                    .map(|tx| {
                        Ok(SignedTopologyTx {
                            serialized_tx: tx.clone(),
                            signatures: root_canton_signatures(
                                &request,
                                response,
                                tx,
                                &[RootSlot::Current, RootSlot::Pending],
                            )?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                let descriptors = new_roots.iter().map(descriptor_for).collect();
                self.client
                    .execute_key_rotation(RotationTarget::Root, dnd, descriptors, 2, signed)
                    .await
                    .map(|r| (r.success, r.message))
            }
            CeremonyKind::HostingRemove | CeremonyKind::HostingThreshold => {
                let [tx] = transactions.as_slice() else {
                    bail!("a hosting change has one transaction");
                };
                let ptp = new_serial(request.new_ptp_serial)?;
                let signed = SignedTopologyTx {
                    serialized_tx: tx.clone(),
                    signatures: root_canton_signatures(&request, response, tx, &[RootSlot::Current])?,
                };
                self.client
                    .submit_hosting_proposal(false, ptp, signed)
                    .await
                    .map(|r| (r.success && r.effective, r.message))
            }
            other => bail!("{} ceremonies do not run from this command yet", other.as_str()),
        };
        self.settle(&request, outcome).await?;
        Ok(request)
    }

    /// Waits for the ledger to show a submitted change; a refusal before submission ends at once.
    async fn settle(&mut self, request: &CeremonyRequest, outcome: Result<(bool, String)>) -> Result<()> {
        let kind = request.kind.as_str();
        let failure = match outcome {
            Ok((true, _)) => None,
            Ok((false, message)) => Some(message),
            Err(e) if refused_before_submission(&e) => {
                return Err(e.context(format!("the ledger service refused the {kind}; nothing was submitted")));
            }
            Err(e) => Some(format!("{e:#}")),
        };
        let deadline = tokio::time::Instant::now()
            .checked_add(ROTATION_TOTAL_WAIT_TIMEOUT)
            .ok_or_else(|| anyhow!("wait overflow"))?;
        loop {
            match self.client.get_party_topology_state().await.and_then(|state| shows(&state, request)) {
                Ok(true) => return Ok(()),
                Ok(false) => {}
                Err(e) => tracing::warn!("reading the party's topology failed: {e:#}"),
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                break;
            }
            tokio::time::sleep(ROTATION_POLL_INTERVAL.min(deadline.saturating_duration_since(now))).await;
        }
        match failure {
            Some(reason) => bail!("the ledger does not show the {kind} ({reason}); run `cloud-agent ceremony finish` again to check"),
            None => bail!("the ledger does not show the {kind} yet; run `cloud-agent ceremony finish` again to check"),
        }
    }
}

/// The roots' response to the request `json`, once the signer holds it.
pub(crate) fn held_response(remote: &RemoteComposite, json: &[u8]) -> Result<Option<CeremonyResponse>> {
    let sha256: [u8; 32] = sha2::Sha256::digest(json).into();
    remote
        .ceremony_response(&sha256)?
        .map(|response| CeremonyResponse::from_json(&response))
        .transpose()
}

/// Waits up to `limit` for the roots' response to the request `json`; `late` says what to do then.
pub(crate) async fn wait_for_response(
    remote: &RemoteComposite,
    json: &[u8],
    limit: Duration,
    late: &str,
) -> Result<CeremonyResponse> {
    let deadline = tokio::time::Instant::now()
        .checked_add(limit)
        .ok_or_else(|| anyhow!("wait overflow"))?;
    loop {
        match held_response(remote, json) {
            Ok(Some(response)) => return Ok(response),
            Ok(None) => {}
            Err(e) => tracing::warn!("asking the signer for the ceremony response failed: {e:#}"),
        }
        let now = tokio::time::Instant::now();
        if now >= deadline {
            bail!("{late}");
        }
        tokio::time::sleep(RESPONSE_POLL.min(deadline.saturating_duration_since(now))).await;
    }
}

/// Hands `request` to the signer, waits up to `wait_hours` for the roots (less when its entry's day
/// ends sooner), then finishes it.
pub(crate) async fn hand_over_and_finish(
    online: &mut Online,
    request: &CeremonyRequest,
    wait_hours: u64,
    out: &mut dyn Write,
) -> Result<()> {
    let json = request_bytes(request)?;
    let path = online.submit(&json)?;
    writeln!(out, "Handed the {} request to the signer; kept as {}", request.kind.as_str(), path.display())?;
    writeln!(out, "Request SHA-256: {}", document_sha256(&json))?;
    let now = u64::try_from(now_unix()?).map_err(|_| anyhow!("the clock is before 1970"))?;
    let (secs, entry_ends_wait) = wait_secs(request, wait_hours, now)?;
    if let Some(deadline) = ceremony::entry_deadline(request)? {
        writeln!(
            out,
            "The control entry must reach the rpc by {}: the roots sign and `finish` runs before then, \
             with {} minutes to spare.",
            ceremony::utc_text(deadline),
            ceremony::ENTRY_UPLOAD_MARGIN_SECS.checked_div(60).unwrap_or_default()
        )?;
    }
    writeln!(out, "Waiting up to {} for the roots' response...", hours_text(secs))?;
    let late = if entry_ends_wait {
        "the control entry's time ran out before the roots answered: run `cloud-agent ceremony run` again \
         to prepare a new request"
    } else {
        "the roots have not answered; once they have, run `cloud-agent ceremony finish`"
    };
    let response = online.wait_for_response(&json, Duration::from_secs(secs), late).await?;
    let finished_request = online.finish(&json, &response, out).await?;
    finished(&finished_request, out)
}

fn status(remote: &RemoteComposite, out: &mut dyn Write) -> Result<()> {
    let keys = remote.refresh()?;
    writeln!(out, "Party:    {}", remote.party_id())?;
    writeln!(out, "Network:  {}", remote.network())?;
    writeln!(out, "State:    {}", keys.party_state)?;
    writeln!(out, "Ordered:  {}", keys.ceremony_order.as_deref().unwrap_or("nothing"))?;
    writeln!(out, "Serials:  namespace {}, hosting {}", keys.dnd_serial, keys.ptp_serial)?;
    for (label, pending) in [("New op keys", keys.op_pending), ("New roots", keys.root_pending)] {
        if let Some(pair) = pending {
            let [p384, mldsa65] = keys_of(&pair);
            writeln!(
                out,
                "{label}: P-384 {}, ML-DSA-65 {}",
                p384.canton_fingerprint(),
                mldsa65.canton_fingerprint()
            )?;
        }
    }
    Ok(())
}

pub(crate) fn finished(request: &CeremonyRequest, out: &mut dyn Write) -> Result<()> {
    match request.kind {
        CeremonyKind::Genesis => writeln!(out, "The rpc holds the agent's first control entry.")?,
        kind => writeln!(out, "The ledger shows the {}.", kind.as_str())?,
    }
    match request.kind {
        CeremonyKind::OpRotation | CeremonyKind::OpRecovery | CeremonyKind::RootRotation => writeln!(
            out,
            "Next: close the ceremony in the signer's record, then start the agent; it then signs with the new keys."
        )?,
        _ => writeln!(out, "Next: close the ceremony in the signer's record.")?,
    }
    Ok(())
}

/// Where requests and the responses a recovery keeps are, under the agent folder.
pub(crate) fn ceremony_folder() -> PathBuf {
    agent_logic::agent_dir::current()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(CEREMONY_FOLDER)
}

/// Runs a ceremony command with the configured remote signer; `env_file` is the agent's, where the
/// control marker is written.
pub async fn run_command(config: BaseConfig, env_file: Option<PathBuf>, command: CeremonyCommands) -> Result<()> {
    let signer = agent_logic::signer::resolve(&config.private_key)?;
    let remote = signer
        .remote()
        .cloned()
        .ok_or_else(|| anyhow!("ceremony commands need the remote signer (SIGNER_MODE=remote)"))?;
    ensure!(remote.party_id() == config.party_id, "the signer serves another party");
    let mut out = std::io::stdout();
    if matches!(command, CeremonyCommands::Status) {
        return status(&remote, &mut out);
    }
    let recovering = remote.refresh()?.ceremony_order.as_deref() == Some(CeremonyKind::OpRecovery.as_str());
    if recovering {
        return super::recovery::run_command(config, env_file, remote, command, &mut out).await;
    }
    let control = Control {
        config: config.clone(),
        env: ControlEnv::from_process(),
        env_file,
        rpc_config: None,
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
        Some(crate::ONBOARDING_RPC_TIMEOUT.as_secs()),
    )
    .await?;
    let folder = ceremony_folder();
    let mut online = Online {
        remote,
        client,
        folder,
        control,
        recovery_op_cert: None,
    };
    match command {
        CeremonyCommands::Status => Ok(()),
        CeremonyCommands::Run {
            remove_host,
            threshold,
            code,
            allow_unlinked_root_rotation,
            wait_hours,
        } => {
            ensure!((1..=MAX_WAIT_HOURS).contains(&wait_hours), "--wait-hours is 1 to {MAX_WAIT_HOURS}");
            let flags = RunFlags {
                change: HostingChange::from_flags(remove_host, threshold),
                code,
                allow_unlinked_root_rotation,
            };
            let request = online.prepare(&flags, &mut out).await?;
            hand_over_and_finish(&mut online, &request, wait_hours, &mut out).await
        }
        CeremonyCommands::Finish { request, response } => {
            let json = read_document(&request)?;
            let response = match response {
                Some(path) => CeremonyResponse::from_json(&read_document(&path)?)?,
                None => online
                    .response(&json)?
                    .ok_or_else(|| anyhow!("the signer holds no response to this request yet"))?,
            };
            let finished_request = online.finish(&json, &response, &mut out).await?;
            finished(&finished_request, &mut out)
        }
    }
}

#[cfg(test)]
mod tests;
