//! The online side of a ceremony with the remote signer: prepare the change its record orders,
//! hand the request over, and once the roots have answered, sign and submit the change.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use agent_control::AgentKey;
use agent_logic::config::BaseConfig;
use agent_logic::control_store::ControlEnv;
use agent_logic::secret::SealedPartyKey;
use agent_logic::signer::{RemoteComposite, RemoteKeys, SignerRefusal};
use agent_logic::store::{Expect, StateKey, StoreCode, StoreHandle, lease};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Subcommand;
use message_signing::agent_session::{OperationalKeyCert, RootRotationLink};
use message_signing::{ML_DSA_65_SPKI_LEN, P384_SPKI_LEN, PartyKeySpec, PartyPublicKey};
use orderbook_proto::ledger::{
    CantonSignature, GetPartyTopologyStateResponse, HostingParticipantState, HostingPermission, HostingTarget,
    HostingUpdateKind, PartyKeySpec as ProtoKeySpec, PublicKeyDescriptor, RotationTarget, SignedTopologyTx,
};
use orderbook_proto::signer::RootSignature;
use sha2::Digest as _;
use signing_gate::ceremony;
use signing_gate::record::{
    CEREMONY_SCHEMA, CeremonyKeys, CeremonyKind, CeremonyRequest, CeremonyResponse, CeremonySignature,
    CeremonySubject, Host, Hosting, RootKeys, RootSlot, document_sha256, spki,
};
use signing_gate::refusal::RefusalCode;
use signing_gate::request::MAX_CEREMONY_JSON_BYTES;
use signing_gate::topology::{self, ExpectedHost};

use super::daemon::{AHEAD, Agreement, agreement};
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
/// What `run` and `finish` answer to an owner_keys order.
const MADE_OFFLINE: &str = "the signer's record orders an owner_keys ceremony, which is made offline: \
                            there is nothing to run here, and the agent goes on trading";
/// How long keeping a ceremony file waits while another command keeps one.
const KEEP_LEASE_WAIT: Duration = Duration::from_secs(10);

pub(crate) type Pair = ([u8; P384_SPKI_LEN], [u8; ML_DSA_65_SPKI_LEN]);

/// Subcommands under `cloud-agent ceremony`; they need the remote signer.
#[derive(Subcommand, Debug, Clone)]
pub enum CeremonyCommands {
    /// Show the signer's record: its state, the ceremony it orders, serials and pending keys
    Status,
    /// Prepare the ceremony the signer's record orders, hand it over, wait for the roots, finish it.
    /// The agent may run until the finish step, which refuses while it runs (but for a genesis).
    Run {
        /// For a hosting_remove order: the participant to remove
        #[arg(long, value_name = "UID")]
        remove_host: Option<String>,
        /// For a hosting_threshold order, or with --remove-host: the confirmation threshold after it
        #[arg(long, value_name = "N")]
        threshold: Option<u32>,
        /// For a genesis order: the link code (LNK-…) the owner created for this agent, or the invite
        /// code (AGT-…) this agent registered with, whose link part names the owner
        #[arg(long, value_name = "CODE")]
        code: Option<String>,
        /// For a root_rotation order of an agent not linked in agent control: rotate anyway; it can
        /// never be linked afterwards
        #[arg(long)]
        allow_unlinked_root_rotation: bool,
        /// Hours to wait for the roots' response (1-168); a control entry's day ends the wait sooner
        #[arg(long, default_value_t = 24)]
        wait_hours: u64,
        /// For an onboarding order: the invite code (AGT-…) the owner created for this agent
        #[arg(long, value_name = "AGT-CODE")]
        invite_code: Option<String>,
        /// For an onboarding order: the agent's display name
        #[arg(long)]
        agent_name: Option<String>,
        /// For an onboarding order: an email for the registration, if wanted
        #[arg(long)]
        email: Option<String>,
    },
    /// Fetch an rpc's agent config for the signer's operator, into a new folder: server.env and
    /// agent.toml (no agent, keys or login needed)
    ServerConfig {
        #[arg(long, value_parser = ["devnet", "mainnet"])]
        network: String,
        /// The new folder to write into
        #[arg(long, value_name = "DIR")]
        out: PathBuf,
    },
    /// Find the party of a root key on the venue's server, check the answer, and write the file its
    /// recovery starts from (no agent, keys or login needed); exits with 3 when there is none
    FindParty {
        #[arg(long, value_parser = ["devnet", "mainnet"])]
        network: String,
        /// The root key's public file, root-pub.json
        #[arg(long, value_name = "FILE", required_unless_present = "party_start")]
        root_pub: Option<PathBuf>,
        /// The start of the party's id: its name, `::` and the 12 characters in the name of its first
        /// root key's entry, or more
        #[arg(long, value_name = "NAME::START", conflicts_with = "root_pub")]
        party_start: Option<String>,
        /// The file to write; another document there is never replaced
        #[arg(long, value_name = "FILE")]
        out: PathBuf,
    },
    /// Finish a ceremony handed over earlier, from the request `run` kept.
    /// Stop the agent first (but for a genesis): until the record is closed, the signer signs with the old keys.
    Finish {
        /// The request: its SHA-256 as `run` printed it, read where `run` kept it, or a file
        #[arg(long, value_name = "SHA|FILE")]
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
        hosting_before: None,
        owner_keys_canonical_b64: None,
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

/// An onboarding over the server's four transactions, with the op-cert of the pair at serials 1/1;
/// checked as the roots check it.
pub fn onboarding_request(start: &Start<'_>, transactions: &[Vec<u8>]) -> Result<CeremonyRequest> {
    let mut request = base_request(start, CeremonyKind::Onboarding);
    request.dnd_serial = 1;
    request.ptp_serial = 1;
    request.topology_transactions_b64 = encoded(transactions);
    request.op_cert_canonical_b64 = Some(op_cert_b64(start, start.roots.public_keys()?, &start.ops, 1, 1)?);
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

/// A hosting change to `hosting` over the prepared transaction, with the op-cert of the current
/// pair at the next hosting serial; checked as the roots check it.
pub fn hosting_request(start: &Start<'_>, kind: CeremonyKind, hosting: Hosting, transaction: &[u8]) -> Result<CeremonyRequest> {
    let ptp = next(start.ptp_serial)?;
    let mut request = base_request(start, kind);
    request.hosting_before = Some(start.hosting.clone());
    request.hosting = hosting;
    request.new_ptp_serial = Some(ptp);
    request.topology_transactions_b64 = encoded(&[transaction.to_vec()]);
    request.op_cert_canonical_b64 = Some(op_cert_b64(start, start.roots.public_keys()?, &start.ops, start.dnd_serial, ptp)?);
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

pub(crate) fn op_canton_signatures(pair: &Pair, p384_der: &[u8], mldsa65: &[u8]) -> [CantonSignature; 2] {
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

/// The store's key for a file of the ceremony folder, in signer mode.
fn kept_key(path: &Path) -> Result<StateKey> {
    let name = path.file_name().and_then(|n| n.to_str()).ok_or_else(|| anyhow!("{} names no file", path.display()))?;
    StateKey::new(&format!("{CEREMONY_FOLDER}/{name}")).map_err(|e| anyhow!("{CEREMONY_FOLDER}/{name}: {}", e.code()))
}

/// A ceremony file as messages name it: in signer mode by its key in the agent's store.
pub(crate) fn kept_place(path: &Path) -> String {
    kept_place_in(agent_logic::store::installed().is_some(), path)
}

fn kept_place_in(in_store: bool, path: &Path) -> String {
    match kept_key(path) {
        Ok(key) if in_store => format!("{} in the agent's store", key.as_str()),
        _ => path.display().to_string(),
    }
}

fn with_kept_lease<T>(store: &StoreHandle, write: impl FnOnce() -> Result<T>) -> Result<T> {
    let guard = store.lease_blocking(lease::CEREMONIES, KEEP_LEASE_WAIT)?;
    let written = write();
    drop(guard);
    written
}

/// A file of the ceremony folder, if kept: in the agent folder, or in signer mode in the store.
pub(crate) fn kept_read(path: &Path) -> Result<Option<Vec<u8>>> {
    kept_read_in(agent_logic::store::installed().as_ref(), path)
}

pub(crate) fn kept_read_in(store: Option<&StoreHandle>, path: &Path) -> Result<Option<Vec<u8>>> {
    let Some(store) = store else {
        if std::fs::symlink_metadata(path).is_err() {
            return Ok(None);
        }
        return read_document(path).map(Some);
    };
    let key = kept_key(path)?;
    let item = store.get_blocking(&key).map_err(|e| anyhow!("the store's {} ({})", key.as_str(), e.code()))?;
    match item {
        Some(item) => {
            ensure!(item.value.len() <= MAX_CEREMONY_JSON_BYTES, "the store's {} is larger than a ceremony document may be", key.as_str());
            Ok(Some(item.value))
        }
        None => Ok(None),
    }
}

/// Whether a file of the ceremony folder is kept; one that cannot be read counts as not.
/// Whether the ceremony folder keeps `path`; a store that cannot answer is an error.
pub(crate) fn kept_exists(path: &Path) -> Result<bool> {
    Ok(kept_read(path)?.is_some())
}

/// Removes a file of the ceremony folder; one missing, or that cannot go, is left as it is.
pub(crate) fn kept_forget(path: &Path) {
    match agent_logic::store::installed() {
        None => {
            let _ = std::fs::remove_file(path);
        }
        Some(store) => {
            if let Ok(key) = kept_key(path) {
                let _ = with_kept_lease(&store, || store.delete_blocking(&key, &Expect::Any).map_err(|e| anyhow!("{}", e.code())));
            }
        }
    }
}

/// The requests kept in `folder` under their SHA-256, with their bytes; other files are skipped.
pub(crate) fn kept_requests(folder: &Path) -> Result<Vec<(PathBuf, Vec<u8>, CeremonyRequest)>> {
    kept_requests_in(agent_logic::store::installed().as_ref(), folder)
}

/// The requests the ceremony folder keeps; a store that cannot answer is an error, never "none".
pub(crate) fn kept_requests_in(store: Option<&StoreHandle>, folder: &Path) -> Result<Vec<(PathBuf, Vec<u8>, CeremonyRequest)>> {
    let request_name = |name: &str| {
        name.strip_suffix(".json").is_some_and(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
    };
    if let Some(store) = store {
        let keys = store
            .list_blocking(&format!("{CEREMONY_FOLDER}/"))
            .map_err(|e| anyhow!("the store's ceremonies could not be listed ({})", e.code()))?;
        let mut out = Vec::new();
        for key in &keys {
            let Some(name) = key.as_str().strip_prefix(CEREMONY_FOLDER).and_then(|n| n.strip_prefix('/')) else {
                continue;
            };
            if !request_name(name) {
                continue;
            }
            let Some(json) = kept_read_in(Some(store), &folder.join(name))? else {
                continue;
            };
            if let Ok(request) = CeremonyRequest::from_json(&json) {
                out.push((folder.join(name), json, request));
            }
        }
        return Ok(out);
    }
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(e).with_context(|| format!("read {}", folder.display())),
    };
    Ok(entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".json"))
                .is_some_and(|stem| stem.len() == 64 && stem.bytes().all(|b| b.is_ascii_hexdigit()))
        })
        .filter_map(|path| {
            let json = read_document(&path).ok()?;
            let request = CeremonyRequest::from_json(&json).ok()?;
            Some((path, json, request))
        })
        .collect())
}

/// Whether the kept `request` is the one the record, as `keys` show it, orders now: its kind,
/// party, serials and keys, a recovery's op-cert, and for a hosting change the one `flags` name.
pub(crate) fn ordered_now(
    request: &CeremonyRequest,
    party: &super::recovery::Pinned<'_>,
    keys: &RemoteKeys,
    flags: &RunFlags,
    recovery_op_cert: Option<&str>,
) -> bool {
    let is = |named: &str, key: &[u8]| named.eq_ignore_ascii_case(&hex::encode(key));
    let pair_is = |named: Option<(&str, &str)>, pair: Option<&Pair>| match (named, pair) {
        (Some((p384, mldsa65)), Some((a, b))) => is(p384, a) && is(mldsa65, b),
        (None, None) => true,
        _ => false,
    };
    let (root_p384, root_mldsa65) = &party.roots;
    let new_ops = request.keys.new_op_p384_spki.as_deref().zip(request.keys.new_op_mldsa65_spki.as_deref());
    let new_roots = request.keys.new_root.as_ref().map(|r| (r.p384_spki.as_str(), r.mldsa65_spki.as_str()));
    let same = keys.ceremony_order == Some(request.kind)
        && request.party_id == party.party_id
        && request.network == party.network
        && (request.dnd_serial, request.ptp_serial) == (keys.dnd_serial, keys.ptp_serial)
        && is(&request.keys.root.p384_spki, root_p384)
        && is(&request.keys.root.mldsa65_spki, root_mldsa65)
        && is(&request.keys.op_p384_spki, &keys.op_p384)
        && is(&request.keys.op_mldsa65_spki, &keys.op_mldsa65);
    let unchanged_hosts = |before: &Hosting| before.hosts == request.hosting.hosts;
    same && match (request.kind, flags.change.as_ref()) {
        (CeremonyKind::OpRotation, None) => pair_is(new_ops, keys.op_pending.as_ref()) && new_roots.is_none(),
        (CeremonyKind::OpRecovery, None) => {
            ceremony::recovery_stage(request) == Some(ceremony::RecoveryStage::Change)
                && pair_is(new_ops, keys.op_pending.as_ref())
                && recovery_op_cert.is_some_and(|op_cert| request.op_cert_canonical_b64.as_deref() == Some(op_cert))
        }
        (CeremonyKind::RootRotation, None) => pair_is(new_roots, keys.root_pending.as_ref()),
        (CeremonyKind::HostingThreshold, Some(HostingChange::Threshold { confirmation_threshold })) => {
            request.hosting.confirmation_threshold == *confirmation_threshold
                && request.hosting_before.as_ref().is_some_and(unchanged_hosts)
        }
        (
            CeremonyKind::HostingRemove,
            Some(HostingChange::Remove {
                participant_uid,
                confirmation_threshold,
            }),
        ) => request.hosting_before.as_ref().is_some_and(|before| {
            let uid = normalize_participant_uid_arg(participant_uid);
            let removed: Vec<&str> = before
                .hosts
                .iter()
                .map(|host| host.participant_uid.as_str())
                .filter(|named| !request.hosting.hosts.iter().any(|host| host.participant_uid == *named))
                .collect();
            removed == [uid.as_str()]
                && before.hosts.len() == request.hosting.hosts.len().saturating_add(1)
                && confirmation_threshold.is_none_or(|t| t == request.hosting.confirmation_threshold)
        }),
        _ => false,
    }
}

/// Writes `json` to `path`, replacing what it holds: for a file a later step may rewrite.
pub(crate) fn keep_replacing(path: &Path, json: &[u8]) -> Result<()> {
    if let Some(store) = agent_logic::store::installed() {
        let key = kept_key(path)?;
        return with_kept_lease(&store, || {
            store
                .put_blocking(&key, json, &Expect::Any)
                .map(|_| ())
                .map_err(|e| anyhow!("the store refused {} ({})", key.as_str(), e.code()))
        });
    }
    if std::fs::symlink_metadata(path).is_ok() {
        if read_document(path)? == json {
            return Ok(());
        }
        std::fs::remove_file(path).map_err(|e| anyhow!("{}: {e}", path.display()))?;
    }
    crate::control::sync::write_new_private(path, json)
}

/// Writes `json` to `path` unless it already holds exactly that.
pub(crate) fn keep(path: &Path, json: &[u8]) -> Result<()> {
    keep_in(agent_logic::store::installed().as_ref(), path, json)
}

pub(crate) fn keep_in(store: Option<&StoreHandle>, path: &Path, json: &[u8]) -> Result<()> {
    if let Some(store) = store {
        let key = kept_key(path)?;
        return with_kept_lease(store, || match store.put_blocking(&key, json, &Expect::Absent) {
            Ok(_) => Ok(()),
            Err(e) if e.code() == StoreCode::Conflict => {
                let held = store.get_blocking(&key).map_err(|e| anyhow!("the store's {} ({})", key.as_str(), e.code()))?;
                ensure!(held.is_some_and(|item| item.value == json), "the store's {} holds another document", key.as_str());
                Ok(())
            }
            Err(e) => bail!("the store refused {} ({})", key.as_str(), e.code()),
        });
    }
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
    /// The agent folder's run lock, once a step that changes the keys holds it.
    pub step_lock: Option<super::daemon::StepLock>,
    /// The pins a genesis's preparation showed, kept beside its request.
    pub shown_pins: Option<super::entry::ShownPins>,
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

/// Whether a ceremony of this kind changes the party's keys, so also its control log if it has one.
fn rotates_keys(kind: CeremonyKind) -> bool {
    matches!(kind, CeremonyKind::OpRotation | CeremonyKind::OpRecovery | CeremonyKind::RootRotation)
}

impl Online {
    /// Prepares the ceremony the signer's record orders, checked as the roots check it.
    pub async fn prepare(&mut self, flags: &RunFlags, out: &mut dyn Write) -> Result<CeremonyRequest> {
        let keys = self.remote.refresh()?;
        let kind = keys
            .ceremony_order
            .ok_or_else(|| anyhow!("the signer's record orders no ceremony"))?;
        flags.check(kind)?;
        let change = flags.change.as_ref();
        let state = self.client.get_party_topology_state().await?;
        let (root_p384, root_mldsa65) = self.remote.root_spkis();
        let root_pair: Pair = (*root_p384, *root_mldsa65);
        ensure!(!rotates_keys(kind) || agreement(&state, &keys, &root_pair) != Agreement::Ahead, "{AHEAD}");
        ensure_serials(&state, keys.dnd_serial, keys.ptp_serial, "the signer's record is")?;
        let current = current_ptp(&state)?;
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
                let (entry, shown) = self.control.genesis_entry(code, out).await?;
                self.shown_pins = Some(shown);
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
                bail!("the signer's record orders a {}, not a hosting change", kind.as_str())
            }
            (CeremonyKind::OwnerKeys, _) => bail!("{MADE_OFFLINE}"),
            (CeremonyKind::Onboarding | CeremonyKind::HostingAdd, _) => {
                bail!("{} ceremonies do not run from this command yet", kind.as_str())
            }
        }
    }

    /// Keeps the request in the folder by its SHA-256, then hands it to the signer; returns the file.
    pub fn submit(&self, json: &[u8]) -> Result<PathBuf> {
        let path = self.folder.join(format!("{}.json", document_sha256(json)));
        keep(&path, json)?;
        if let Some(shown) = &self.shown_pins {
            let mut pins = serde_json::to_vec_pretty(shown)?;
            pins.push(b'\n');
            keep(&pins_file(&path), &pins)?;
        }
        self.remote.submit_ceremony(json)?;
        Ok(path)
    }

    /// The roots' response to the request `json`, once the signer holds it.
    pub fn response(&self, json: &[u8]) -> Result<Option<CeremonyResponse>> {
        held_response(&self.remote, json)
    }

    /// The newest kept request the record orders now with `flags` that the roots answered and whose
    /// entry, if any, still has time left: `run` finishes it instead of preparing another.
    pub fn answered_kept(&self, keys: &RemoteKeys, flags: &RunFlags) -> Result<Option<(PathBuf, Vec<u8>, CeremonyResponse)>> {
        let now = u64::try_from(now_unix()?).map_err(|_| anyhow!("the clock is before 1970"))?;
        let party = super::recovery::Pinned::of(&self.remote);
        let mut kept: Vec<_> = kept_requests(&self.folder)?
            .into_iter()
            .filter(|(_, _, request)| {
                ordered_now(request, &party, keys, flags, self.recovery_op_cert.as_deref())
                    && wait_secs(request, 1, now).is_ok()
            })
            .collect();
        kept.sort_by_key(|(_, _, request)| std::cmp::Reverse(request.created_at_unix));
        for (path, json, _) in kept {
            if let Some(response) = self.response(&json)? {
                ceremony::check_response(&json, &response)?;
                return Ok(Some((path, json, response)));
            }
        }
        Ok(None)
    }

    /// Finishes the kept request the roots answered already, if `run` finds one.
    pub async fn finish_answered(&mut self, flags: &RunFlags, out: &mut dyn Write) -> Result<bool> {
        let keys = self.remote.refresh()?;
        let Some((path, json, response)) = self.answered_kept(&keys, flags)? else {
            return Ok(false);
        };
        if self.lacks_entry(&CeremonyRequest::from_json(&json)?, out).await? {
            writeln!(
                out,
                "The roots answered the request kept as {}, but it carries no rotation entry and this agent is \
                 linked in agent control: preparing another.",
                kept_place(&path)
            )?;
            return Ok(false);
        }
        writeln!(out, "The roots answered the request kept as {}; finishing it.", kept_place(&path))?;
        let finished_request = self.finish(&json, &response, &path, out).await?;
        finished(&finished_request, out)?;
        Ok(true)
    }

    /// Whether `request` rotates the keys of a linked agent without the entry its control log needs.
    async fn lacks_entry(&self, request: &CeremonyRequest, out: &mut dyn Write) -> Result<bool> {
        if request.control_entry_b64.is_some() || !rotates_keys(request.kind) {
            return Ok(false);
        }
        let party = agent_control::PartyId::parse(&request.party_id)
            .map_err(|_| anyhow!("the request's party is malformed"))?;
        self.control.is_linked(self.remote.network(), &party, out).await
    }

    /// Waits up to `limit` for the roots' response to the request `json`; `late` says what to do then.
    pub async fn wait_for_response(&self, json: &[u8], limit: Duration, late: &str) -> Result<CeremonyResponse> {
        wait_for_response(&self.remote, json, limit, late).await
    }

    /// Checks and signs the change a response answers, uploads the entry it completes, then submits the
    /// change and waits for the ledger, so nothing lands before the entry; `kept` is the request's file.
    pub async fn finish(
        &mut self,
        json: &[u8],
        response: &CeremonyResponse,
        kept: &Path,
        out: &mut dyn Write,
    ) -> Result<CeremonyRequest> {
        let request = ceremony::check_response(json, response)?;
        ensure!(
            request.party_id == self.remote.party_id() && request.network == self.remote.network().as_str(),
            "the request is for another party or network"
        );
        let carries_entry = request.control_entry_b64.is_some();
        ensure!(
            !self.lacks_entry(&request, out).await?,
            "this agent is linked in agent control and the request carries no rotation entry: run \
             `cloud-agent ceremony run` again"
        );
        if request.kind == CeremonyKind::Genesis {
            let shown = shown_pins(kept)?;
            self.control.finish_entry(&self.remote, &request, response, shown.as_ref(), out).await?;
            return Ok(request);
        }
        let _lock = match self.step_lock.take() {
            Some(held) => Some(held),
            None => super::daemon::step_lock(
                request.kind,
                &format!("run `{}`; the request is kept as {}", finish_hint(kept), kept_place(kept)),
            )?,
        };
        let state = self.client.get_party_topology_state().await?;
        if shows(&state, &request)? {
            if carries_entry {
                self.control.finish_entry(&self.remote, &request, response, None, out).await?;
            }
            return Ok(request);
        }
        ensure_serials(&state, request.dnd_serial, request.ptp_serial, "the request starts")?;
        let change = self.signed_change(&request, response)?;
        let again = format!("run `{}` again", finish_hint(kept));
        if carries_entry {
            self.control
                .finish_entry(&self.remote, &request, response, None, out)
                .await
                .map_err(|e| e.context(format!("nothing reached the ledger; {again}")))?;
        }
        let marker = submitted_marker(kept);
        mark_submitted(&marker)?;
        let outcome = self.submit_change(change).await;
        if matches!(&outcome, Err(e) if refused_before_submission(e)) {
            kept_forget(&marker);
        }
        self.settle(&request, outcome, carries_entry, &again).await?;
        Ok(request)
    }

    /// The change `request` makes, signed by the roots' response and, for an op rotation, by the
    /// signer's new pair; nothing is submitted.
    fn signed_change(&self, request: &CeremonyRequest, response: &CeremonyResponse) -> Result<Change> {
        let transactions = request.topology_transactions()?;
        match request.kind {
            CeremonyKind::OpRotation | CeremonyKind::OpRecovery => {
                let [tx] = transactions.as_slice() else {
                    bail!("an op rotation has one transaction");
                };
                let pair = new_op_pair(request)?;
                let hash = topology::topology_transaction_hash(tx);
                let root = gate_root_signature(response, &hash)?;
                let (p384_der, mldsa65) = self.remote.sign_topology(vec![tx.clone()], vec![root], &hash, &pair)?;
                let mut signatures = root_canton_signatures(request, response, tx, &[RootSlot::Current])?;
                signatures.extend(op_canton_signatures(&pair, &p384_der, &mldsa65));
                Ok(Change::Rotation {
                    target: RotationTarget::Operational,
                    serial: new_serial(request.new_ptp_serial)?,
                    descriptors: keys_of(&pair).iter().map(descriptor_for).collect(),
                    signed: vec![SignedTopologyTx {
                        serialized_tx: tx.clone(),
                        signatures,
                    }],
                })
            }
            CeremonyKind::RootRotation => {
                let new_roots = roots_in(request, RootSlot::Pending)?.public_keys()?;
                let signed = transactions
                    .iter()
                    .map(|tx| {
                        Ok(SignedTopologyTx {
                            serialized_tx: tx.clone(),
                            signatures: root_canton_signatures(
                                request,
                                response,
                                tx,
                                &[RootSlot::Current, RootSlot::Pending],
                            )?,
                        })
                    })
                    .collect::<Result<Vec<_>>>()?;
                Ok(Change::Rotation {
                    target: RotationTarget::Root,
                    serial: new_serial(request.new_dnd_serial)?,
                    descriptors: new_roots.iter().map(descriptor_for).collect(),
                    signed,
                })
            }
            CeremonyKind::HostingRemove | CeremonyKind::HostingThreshold => {
                let [tx] = transactions.as_slice() else {
                    bail!("a hosting change has one transaction");
                };
                Ok(Change::Hosting {
                    serial: new_serial(request.new_ptp_serial)?,
                    signed: SignedTopologyTx {
                        serialized_tx: tx.clone(),
                        signatures: root_canton_signatures(request, response, tx, &[RootSlot::Current])?,
                    },
                })
            }
            other => bail!("{} ceremonies do not run from this command yet", other.as_str()),
        }
    }

    async fn submit_change(&mut self, change: Change) -> Result<(bool, String)> {
        match change {
            Change::Rotation {
                target,
                serial,
                descriptors,
                signed,
            } => self
                .client
                .execute_key_rotation(target, serial, descriptors, 2, signed)
                .await
                .map(|r| (r.success, r.message)),
            Change::Hosting { serial, signed } => self
                .client
                .submit_hosting_proposal(false, serial, signed)
                .await
                .map(|r| (r.success && r.effective, r.message)),
        }
    }

    /// Waits for the ledger to show a submitted change; a refusal before submission ends at once.
    async fn settle(
        &mut self,
        request: &CeremonyRequest,
        outcome: Result<(bool, String)>,
        uploaded: bool,
        again: &str,
    ) -> Result<()> {
        let kind = request.kind.as_str();
        let failure = match outcome {
            Ok((true, _)) => None,
            Ok((false, message)) => Some(message),
            Err(e) if refused_before_submission(&e) => {
                let then = if uploaded { format!("; the control entry is uploaded: once fixed, {again}") } else { String::new() };
                return Err(e.context(format!("the ledger service refused the {kind}; nothing was submitted{then}")));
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
            Some(reason) => bail!("the ledger does not show the {kind} ({reason}); {again} to check"),
            None => bail!("the ledger does not show the {kind} yet; {again} to check"),
        }
    }
}

/// A change signed and ready for the ledger.
enum Change {
    Rotation {
        target: RotationTarget,
        serial: u32,
        descriptors: Vec<PublicKeyDescriptor>,
        signed: Vec<SignedTopologyTx>,
    },
    Hosting {
        serial: u32,
        signed: SignedTopologyTx,
    },
}

/// Beside a kept request: written before its change goes to the ledger.
pub(crate) fn submitted_marker(kept: &Path) -> PathBuf {
    kept.with_extension("submitted")
}

/// Beside a kept genesis request: the pins its preparation showed.
pub(crate) fn pins_file(kept: &Path) -> PathBuf {
    kept.with_extension("pins")
}

/// The pins kept beside a genesis request; `None` when no file holds them.
pub(crate) fn shown_pins(kept: &Path) -> Result<Option<super::entry::ShownPins>> {
    let path = pins_file(kept);
    let Some(json) = kept_read(&path)? else {
        return Ok(None);
    };
    serde_json::from_slice(&json)
        .map(Some)
        .map_err(|_| anyhow!("{} does not hold the pins of a genesis", path.display()))
}

fn mark_submitted(marker: &Path) -> Result<()> {
    if let Some(store) = agent_logic::store::installed() {
        let now = u64::try_from(now_unix()?).map_err(|_| anyhow!("the clock is before 1970"))?;
        let key = kept_key(marker)?;
        let text = format!("{}\n", ceremony::utc_text(now));
        return with_kept_lease(&store, || match store.put_blocking(&key, text.as_bytes(), &Expect::Absent) {
            Ok(_) => Ok(()),
            Err(e) if e.code() == StoreCode::Conflict => Ok(()),
            Err(e) => bail!("the store refused {} ({})", key.as_str(), e.code()),
        });
    }
    if std::fs::symlink_metadata(marker).is_ok() {
        return Ok(());
    }
    let now = u64::try_from(now_unix()?).map_err(|_| anyhow!("the clock is before 1970"))?;
    crate::control::sync::write_new_private(marker, format!("{}\n", ceremony::utc_text(now)).as_bytes())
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
/// Only an unreachable or busy signer is asked again.
pub(crate) async fn wait_for_response(
    remote: &RemoteComposite,
    json: &[u8],
    limit: Duration,
    late: &str,
) -> Result<CeremonyResponse> {
    let sha256: [u8; 32] = sha2::Sha256::digest(json).into();
    let kind = CeremonyRequest::from_json(json)?.kind;
    let deadline = tokio::time::Instant::now()
        .checked_add(limit)
        .ok_or_else(|| anyhow!("wait overflow"))?;
    loop {
        match remote.ceremony_response(&sha256) {
            Ok(Some(response)) => {
                return CeremonyResponse::from_json(&response)
                    .map_err(|e| e.context("the signer holds a response to this request that does not parse"));
            }
            Ok(None) => {}
            Err(e) if refused(&e) => return Err(e.context("the signer refused to show the ceremony's response")),
            Err(e) => tracing::warn!("asking the signer for the ceremony response failed: {e:#}"),
        }
        // A closed or replaced ceremony answers no more: waiting on would only run out the clock
        if let Ok(keys) = remote.refresh()
            && keys.ceremony_order != Some(kind)
        {
            bail!(
                "the signer's record no longer orders this {} ceremony: it was closed or another was ordered",
                kind.as_str()
            );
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
    writeln!(out, "Handed the {} request to the signer; kept as {}", request.kind.as_str(), kept_place(&path))?;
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
    let finished_request = online.finish(&json, &response, &path, out).await?;
    finished(&finished_request, out)
}

/// A refusal other than a busy signer's: asking again gets the same answer.
fn refused(e: &anyhow::Error) -> bool {
    e.downcast_ref::<SignerRefusal>()
        .is_some_and(|refusal| refusal.kind() != Some(RefusalCode::Unavailable))
}

fn status(remote: &RemoteComposite, out: &mut dyn Write) -> Result<()> {
    let keys = remote.refresh()?;
    writeln!(out, "Party:    {}", remote.party_id())?;
    writeln!(out, "Network:  {}", remote.network())?;
    writeln!(out, "State:    {}", keys.party_state.as_str())?;
    writeln!(out, "Ordered:  {}", keys.ceremony_order.map_or("nothing", CeremonyKind::as_str))?;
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
        kind @ (CeremonyKind::OpRotation | CeremonyKind::OpRecovery) => {
            writeln!(out, "The ledger shows the {}: the new keys are active.", kind.as_str())?;
        }
        kind => writeln!(out, "The ledger shows the {}.", kind.as_str())?,
    }
    match request.kind {
        CeremonyKind::Genesis => writeln!(out, "Next: close the ceremony in the signer's record.")?,
        _ => writeln!(
            out,
            "Next: close the ceremony in the signer's record, then start the agent; it then signs with the new keys \
             and serials."
        )?,
    }
    Ok(())
}

/// A session the rpc refuses because the ledger moved past the record's serials, said as what to do;
/// any other error as it is.
pub(crate) fn moved_past(e: anyhow::Error, kept: Option<&Path>) -> anyhow::Error {
    if !format!("{e:#}").contains("retired topology serial") {
        return e;
    }
    match kept.map(submitted_marker).filter(|marker| matches!(kept_exists(marker), Ok(true))) {
        Some(marker) => anyhow!(
            "the change of this request was submitted ({}), and the rpc no longer opens sessions at its starting \
             serials: the ledger has moved past them. Close the ceremony in the signer's record, then start the agent",
            marker.display()
        ),
        None => anyhow!(
            "the rpc no longer opens sessions at the serials of the signer's record: the ledger has moved past them. \
             Check the change the record orders, then close the ceremony in the signer's record"
        ),
    }
}

/// Where requests and the responses a recovery keeps are, under the agent folder.
pub(crate) fn ceremony_folder() -> PathBuf {
    agent_logic::agent_dir::current()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(CEREMONY_FOLDER)
}

/// The SHA-256 a kept request is named by, when `path` names it so.
fn sha_named(path: &Path) -> Option<&str> {
    let text = path.to_str()?;
    let sha = text.strip_suffix(".json").unwrap_or(text);
    (sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit())).then_some(sha)
}

/// The request `finish` names and where it is kept: by its SHA-256, read from the ceremony folder
/// (the agent's store in signer mode), or a file.
pub(crate) fn finish_request(named: &Path) -> Result<(PathBuf, Vec<u8>)> {
    if let Some(sha) = sha_named(named) {
        let path = ceremony_folder().join(format!("{}.json", sha.to_ascii_lowercase()));
        let json = kept_read(&path)?
            .ok_or_else(|| anyhow!("no request {sha} is kept here: give the SHA-256 `cloud-agent ceremony run` printed"))?;
        return Ok((path, json));
    }
    Ok((named.to_path_buf(), read_document(named)?))
}

/// The command that finishes the request kept at `kept`.
pub(crate) fn finish_hint(kept: &Path) -> String {
    match kept.file_name().and_then(|name| sha_named(Path::new(name))) {
        Some(sha) => format!("cloud-agent ceremony finish --request {sha}"),
        None => format!("cloud-agent ceremony finish --request {}", kept.display()),
    }
}

/// Refuses to run or finish the one ceremony in which the agent has no part.
fn made_here(order: Option<CeremonyKind>) -> Result<()> {
    ensure!(order != Some(CeremonyKind::OwnerKeys), "{MADE_OFFLINE}");
    Ok(())
}

/// Runs a ceremony command with the configured remote signer; `env_file` is the agent's, where the
/// control marker is written.
pub async fn run_command(config: BaseConfig, env_file: Option<PathBuf>, command: CeremonyCommands) -> Result<()> {
    let SealedPartyKey::RemoteCompositeP384MlDsa65(remote) = &config.private_key else {
        bail!("ceremony commands need the remote signer (SIGNER_MODE=remote)");
    };
    let remote = Arc::clone(remote);
    ensure!(remote.party_id() == config.party_id, "the signer serves another party");
    let mut out = std::io::stdout();
    if matches!(command, CeremonyCommands::Status) {
        return status(&remote, &mut out);
    }
    let keys = remote.refresh()?;
    made_here(keys.ceremony_order)?;
    if keys.ceremony_order == Some(CeremonyKind::OpRecovery) {
        return super::recovery::run_command(config, env_file, remote, command, &mut out).await;
    }
    // Not before a recovery: the lost pair's log may end under the new pair already.
    let signer = agent_logic::signer::resolve(&config.private_key)?;
    if super::onboarding::applies(&keys, &ceremony_folder(), &config.party_id, remote.network().as_str())? {
        return super::onboarding::run_command(&config, &signer, &remote, command, &mut out).await;
    }
    if matches!(command, CeremonyCommands::Run { .. }) {
        super::onboarding::tell_finished(&keys, &ceremony_folder(), &config.party_id, remote.network().as_str(), &mut out)?;
    }
    let control = Control {
        config: config.clone(),
        env: ControlEnv::from_process(),
        env_file,
        recovers: None,
    };
    let named = match &command {
        CeremonyCommands::Finish { request, .. } => Some(finish_request(request)?),
        _ => None,
    };
    let kept = named.as_ref().map(|(path, _)| path.as_path());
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
    .map_err(|e| moved_past(e, kept))?;
    let folder = ceremony_folder();
    let mut online = Online {
        remote,
        client,
        folder,
        control,
        recovery_op_cert: None,
        step_lock: None,
        shown_pins: None,
    };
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
            if online.finish_answered(&flags, &mut out).await? {
                return Ok(());
            }
            let request = online.prepare(&flags, &mut out).await?;
            hand_over_and_finish(&mut online, &request, wait_hours, &mut out).await
        }
        CeremonyCommands::Finish { response, .. } => {
            let (request, json) = named.ok_or_else(|| anyhow!("internal: finish without its request"))?;
            let response = match response {
                Some(path) => CeremonyResponse::from_json(&read_document(&path)?)?,
                None => online
                    .response(&json)?
                    .ok_or_else(|| anyhow!("the signer holds no response to this request yet"))?,
            };
            let finished_request = online.finish(&json, &response, &request, &mut out).await?;
            finished(&finished_request, &mut out)
        }
    }
}

#[cfg(test)]
mod tests;
