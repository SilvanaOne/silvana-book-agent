//! Ceremony responses checked against their requests, and the record a closed ceremony leaves.

use std::collections::{BTreeSet, HashSet};

use agent_control::{AgentKey, EntryBody, LogEntry, Network, PartyId, ROOT_SIGNED_ENTRY_MAX_AGE_SECS, UtcTime};
use anyhow::{Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use message_signing::agent_session::{OperationalKeyCert, RootRotationLink};
use message_signing::{PartyKeySpec, PartyPublicKey, encode_composite_p384_mldsa65_signature};
use sha2::{Digest, Sha256};

use crate::bytes;
use crate::control::{self, Scope};
use crate::owner_keys::OwnerKeys;
use crate::record::{
    CEREMONY_SCHEMA, CeremonyKeys, CeremonyKind, CeremonyRequest, CeremonyResponse, CeremonySignature, CeremonySubject,
    Hosting, KeySlots, OpCert, PartyRecord, PartyState, RootKeys, RootLink, RootSlot, SignedOwnerKeys, document_sha256,
    spki,
};
use crate::topology;

/// Most signatures one response may carry.
pub const MAX_RESPONSE_SIGNATURES: usize = 16;

/// Something a request lets the roots sign: its subject, its digest in hex, and the signed bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Signable {
    pub subject: CeremonySubject,
    pub covers: String,
    pub message: Vec<u8>,
}

fn decode(field: &str, value: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(value)
        .map_err(|_| anyhow!("{field} is not base64"))
}

fn digest_signable(subject: CeremonySubject, field: &str, value: &str) -> Result<Signable> {
    let digest = Sha256::digest(decode(field, value)?).to_vec();
    Ok(Signable {
        subject,
        covers: hex::encode(&digest),
        message: digest,
    })
}

/// Everything a request lets the roots sign, with the bytes each signature covers.
pub fn signables(request: &CeremonyRequest) -> Result<Vec<Signable>> {
    let mut out = Vec::new();
    for transaction in &request.topology_transactions()? {
        let hash = topology::topology_transaction_hash(transaction);
        out.push(Signable {
            subject: CeremonySubject::TopologyHash,
            covers: hex::encode(hash),
            message: hash.to_vec(),
        });
    }
    if let Some(cert) = &request.op_cert_canonical_b64 {
        out.push(digest_signable(CeremonySubject::OpCert, "op_cert_canonical_b64", cert)?);
    }
    if let Some(link) = &request.root_link_canonical_b64 {
        out.push(digest_signable(CeremonySubject::RootLink, "root_link_canonical_b64", link)?);
    }
    if let Some(entry) = &request.control_entry_b64 {
        let bytes = decode("control_entry_b64", entry)?;
        out.push(Signable {
            subject: CeremonySubject::ControlEntry,
            covers: hex::encode(Sha256::digest(&bytes)),
            message: bytes,
        });
    }
    if let Some(statement) = &request.owner_keys_canonical_b64 {
        out.push(digest_signable(CeremonySubject::OwnerKeys, "owner_keys_canonical_b64", statement)?);
    }
    Ok(out)
}

/// The request with which the roots confirm `keys` for ordering the payments of the record's
/// party: the statement's number is one more than the record's under this serial, or 1.
pub fn owner_keys_request(record: &PartyRecord, keys: &BTreeSet<[u8; 32]>, now_unix: i64) -> Result<CeremonyRequest> {
    let kind = CeremonyKind::OwnerKeys;
    ensure!(
        record.state == kind.required_state(),
        "an {} ceremony is for a party in {}, not {}",
        kind.as_str(),
        kind.required_state().as_str(),
        record.state.as_str()
    );
    let statement = OwnerKeys {
        network: record.network()?,
        party: record.party()?,
        dnd_serial: record.dnd_serial,
        number: next_statement_number(record)?,
        keys: keys.clone(),
    };
    let request = CeremonyRequest {
        schema: CEREMONY_SCHEMA.into(),
        network: record.network.clone(),
        party_id: record.party_id.clone(),
        kind,
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial,
        new_dnd_serial: None,
        new_ptp_serial: None,
        topology_transactions_b64: Vec::new(),
        op_cert_canonical_b64: None,
        root_link_canonical_b64: None,
        control_entry_b64: None,
        keys: CeremonyKeys {
            root: record.root_keys.current.clone(),
            new_root: None,
            op_p384_spki: record.op_keys.current.p384_spki.clone(),
            op_mldsa65_spki: record.op_keys.current.mldsa65_spki.clone(),
            new_op_p384_spki: None,
            new_op_mldsa65_spki: None,
        },
        hosting: record.hosting.clone(),
        hosting_before: None,
        owner_keys_canonical_b64: Some(STANDARD.encode(statement.encode())),
        created_at_unix: now_unix,
    };
    verify_request(&request)?;
    Ok(request)
}

/// One more than the number of the statement the record holds under its serial, or 1.
fn next_statement_number(record: &PartyRecord) -> Result<u32> {
    record.confirmed_owner_keys()?.map_or(Ok(1), |held| next_serial(held.number))
}

/// The statement of the keys that may order payments a request carries, if any.
pub fn owner_keys_of(request: &CeremonyRequest) -> Result<Option<OwnerKeys>> {
    request
        .owner_keys_canonical_b64
        .as_deref()
        .map(|statement| OwnerKeys::parse(&decode("owner_keys_canonical_b64", statement)?))
        .transpose()
}

fn check_owner_keys(request: &CeremonyRequest) -> Result<()> {
    let statement = owner_keys_of(request)?.ok_or_else(|| anyhow!("an owner_keys ceremony carries its statement"))?;
    ensure!(
        statement.network.as_str() == request.network && statement.party.as_str() == request.party_id,
        "the statement names another party or network"
    );
    ensure!(
        statement.dnd_serial == request.dnd_serial,
        "the statement is of namespace serial {}, not {}",
        statement.dnd_serial,
        request.dnd_serial
    );
    Ok(())
}

/// The root slots a kind needs over a subject; a root rotation's topology and entry also carry
/// the new roots, and its op-cert only them.
pub fn required_signers(kind: CeremonyKind, subject: CeremonySubject) -> &'static [RootSlot] {
    match (kind, subject) {
        (CeremonyKind::RootRotation, CeremonySubject::OpCert) => &[RootSlot::Pending],
        (CeremonyKind::RootRotation, _) | (_, CeremonySubject::RootLink) => &[RootSlot::Current, RootSlot::Pending],
        _ => &[RootSlot::Current],
    }
}

fn pair(p384: &str, mldsa65: &str) -> Result<[PartyPublicKey; 2]> {
    Ok([spki(p384, PartyKeySpec::EcP384)?, spki(mldsa65, PartyKeySpec::MlDsa65)?])
}

fn composite_key(roots: &[PartyPublicKey; 2], ops: &[PartyPublicKey; 2]) -> Result<AgentKey> {
    let (
        [PartyPublicKey::EcP384(root_p384), PartyPublicKey::MlDsa65(root_mldsa65)],
        [PartyPublicKey::EcP384(op_p384), PartyPublicKey::MlDsa65(op_mldsa65)],
    ) = (roots, ops)
    else {
        bail!("composite key parts of another type");
    };
    AgentKey::composite_p384_mldsa65(root_p384, root_mldsa65, op_p384, op_mldsa65)
        .map_err(|e| anyhow!("invalid composite key: {}", e.code_name()))
}

fn check_serials(request: &CeremonyRequest, dnd: Option<u32>, ptp: Option<u32>) -> Result<()> {
    ensure!(
        request.new_dnd_serial == dnd && request.new_ptp_serial == ptp,
        "the request moves other serials than a {} does",
        request.kind.as_str()
    );
    Ok(())
}

fn check_op_cert(request: &CeremonyRequest, roots: &[PartyPublicKey; 2], ops: &[PartyPublicKey; 2], dnd: u32, ptp: u32) -> Result<()> {
    let canonical = request
        .op_cert_canonical_b64
        .as_deref()
        .ok_or_else(|| anyhow!("a {} carries an op-cert", request.kind.as_str()))?;
    let cert = OperationalKeyCert::parse_canonical(&decode("op_cert_canonical_b64", canonical)?)?;
    ensure!(
        cert.network == request.network && cert.party_id == request.party_id,
        "the op-cert names another party or network"
    );
    ensure!(
        (cert.dnd_serial, cert.ptp_serial) == (dnd, ptp),
        "the op-cert certifies serials {}/{}, not {dnd}/{ptp}",
        cert.dnd_serial,
        cert.ptp_serial
    );
    ensure!(
        [cert.root_p384_public_key, cert.root_mldsa65_public_key] == *roots,
        "the op-cert names other roots"
    );
    ensure!(
        [cert.op_p384_public_key, cert.op_mldsa65_public_key] == *ops,
        "the op-cert names another operational pair"
    );
    Ok(())
}

fn check_root_link(request: &CeremonyRequest, old: &[PartyPublicKey; 2], new: &[PartyPublicKey; 2], to: u32) -> Result<()> {
    let canonical = request
        .root_link_canonical_b64
        .as_deref()
        .ok_or_else(|| anyhow!("a root rotation carries its root link"))?;
    let link = RootRotationLink::parse_canonical(&decode("root_link_canonical_b64", canonical)?)?;
    ensure!(
        link.network == request.network && link.party_id == request.party_id,
        "the root link names another party or network"
    );
    ensure!(
        (link.from_dnd_serial, link.to_dnd_serial) == (request.dnd_serial, to),
        "the root link moves other serials"
    );
    ensure!(
        [link.old_root_p384_public_key, link.old_root_mldsa65_public_key] == *old
            && [link.new_root_p384_public_key, link.new_root_mldsa65_public_key] == *new,
        "the root link names other roots"
    );
    Ok(())
}

/// The control entry a request carries, if any.
pub fn entry_bytes(request: &CeremonyRequest) -> Result<Option<Vec<u8>>> {
    request
        .control_entry_b64
        .as_deref()
        .map(|entry| decode("control_entry_b64", entry))
        .transpose()
}

/// Seconds of a carried entry's day a ceremony keeps for uploading it.
pub const ENTRY_UPLOAD_MARGIN_SECS: u64 = 600;

/// When the control entry a request carries must reach the control service: a day after it was made.
pub fn entry_deadline(request: &CeremonyRequest) -> Result<Option<u64>> {
    let Some(bytes) = entry_bytes(request)? else {
        return Ok(None);
    };
    let entry = LogEntry::decode(&bytes)
        .map_err(|e| anyhow!("the request's control entry does not decode: {}", e.code_name()))?;
    let made = u64::try_from(entry.created_at().unix_secs()).map_err(|_| anyhow!("the control entry is dated before 1970"))?;
    made.checked_add(ROOT_SIGNED_ENTRY_MAX_AGE_SECS)
        .map(Some)
        .ok_or_else(|| anyhow!("time overflow"))
}

/// Refuses a request whose entry has less than [`ENTRY_UPLOAD_MARGIN_SECS`] left at `now_unix`.
pub fn ensure_entry_time_left(request: &CeremonyRequest, now_unix: u64) -> Result<()> {
    if let Some(deadline) = entry_deadline(request)? {
        ensure!(
            now_unix.saturating_add(ENTRY_UPLOAD_MARGIN_SECS) <= deadline,
            "the request's control entry must reach the control service by {}; less than {} minutes are left",
            utc_text(deadline),
            ENTRY_UPLOAD_MARGIN_SECS.checked_div(60).unwrap_or_default()
        );
    }
    Ok(())
}

/// Unix seconds as a UTC time.
pub fn utc_text(secs: u64) -> String {
    i64::try_from(secs)
        .ok()
        .and_then(UtcTime::from_unix_secs)
        .map_or_else(|| format!("{secs} (unix seconds)"), |time| time.to_string())
}

fn check_rotation_entry(bytes: &[u8], current: &AgentKey, scope: Scope<'_>, next: &AgentKey, serial: u32) -> Result<()> {
    let entry = control::decode_control_entry(bytes, current, scope)?;
    let EntryBody::RotateAgentKey(body) = entry.body() else {
        bail!("the entry is not a key rotation");
    };
    ensure!(
        body.new_agent_key == *next && body.topology_serial == u64::from(serial),
        "the rotation entry is not to the request's keys and serial"
    );
    Ok(())
}

/// The two halves of an op recovery: the roots certify the new pair, then sign the change under it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryStage {
    /// The op-cert alone, so that the new pair can open a session.
    OpCert,
    /// The hosting transaction and the rotation entry, as an op rotation carries them.
    Change,
}

/// Which half of an op recovery `request` is; `None` for another kind.
pub fn recovery_stage(request: &CeremonyRequest) -> Option<RecoveryStage> {
    let stage = if request.topology_transactions_b64.is_empty() {
        RecoveryStage::OpCert
    } else {
        RecoveryStage::Change
    };
    (request.kind == CeremonyKind::OpRecovery).then_some(stage)
}

/// How far behind the signer's clock an onboarding request and its op-cert may be dated: a day,
/// as root-signed entries; and how far ahead.
const FRESH_BEHIND_SECS: i64 = 86_400;
const FRESH_AHEAD_SECS: i64 = 300;

/// An onboarding request and its op-cert dated near the signer's clock; other kinds pass.
pub fn check_fresh(request: &CeremonyRequest, now_secs: i64) -> Result<()> {
    if request.kind != CeremonyKind::Onboarding {
        return Ok(());
    }
    let canonical = request
        .op_cert_canonical_b64
        .as_deref()
        .ok_or_else(|| anyhow!("an onboarding carries an op-cert"))?;
    let issued = OperationalKeyCert::parse_canonical(&decode("op_cert_canonical_b64", canonical)?)?.issued_at;
    let issued = i64::try_from(issued).map_err(|_| anyhow!("the op-cert's issued_at is out of range"))?;
    for (what, at) in [("the request", request.created_at_unix), ("its op-cert", issued)] {
        ensure!(
            at <= now_secs.saturating_add(FRESH_AHEAD_SECS) && now_secs.saturating_sub(at) <= FRESH_BEHIND_SECS,
            "{what} is dated {at}, too far from the signer's clock ({now_secs})"
        );
    }
    Ok(())
}

/// Checks what a request asks the roots to sign: the transactions, certificates and entry must be
/// the ones its kind produces for the request's party, keys, hosts and serials.
pub fn verify_request(request: &CeremonyRequest) -> Result<()> {
    use CeremonyKind as K;
    let network = Network::parse(&request.network).map_err(|_| anyhow!("the request's network is unknown"))?;
    let party = PartyId::parse(&request.party_id).map_err(|_| anyhow!("the request's party is malformed"))?;
    let scope = Scope { party: &party, network };
    let roots = request.keys.root.public_keys()?;
    let ops = pair(&request.keys.op_p384_spki, &request.keys.op_mldsa65_spki)?;
    let new_ops = match (&request.keys.new_op_p384_spki, &request.keys.new_op_mldsa65_spki) {
        (Some(p384), Some(mldsa65)) => Some(pair(p384, mldsa65)?),
        (None, None) => None,
        _ => bail!("the request names half of a new operational pair"),
    };
    let new_roots = request.keys.new_root.as_ref().map(RootKeys::public_keys).transpose()?;
    ensure!(
        new_ops.is_some() == matches!(request.kind, K::OpRotation | K::OpRecovery),
        "only an op rotation or recovery names new op keys"
    );
    ensure!(new_roots.is_some() == (request.kind == K::RootRotation), "only a root rotation names new roots");
    let transactions = request.topology_transactions()?;
    let hashed: Vec<(Vec<u8>, Vec<u8>)> = transactions
        .iter()
        .map(|tx| (tx.clone(), topology::topology_transaction_hash(tx).to_vec()))
        .collect();
    let hosts = request.hosting.expected_hosts();
    let threshold = request.hosting.confirmation_threshold;
    let next_ptp = request.ptp_serial.checked_add(1).ok_or_else(|| anyhow!("serial overflow"))?;
    let next_dnd = request.dnd_serial.checked_add(1).ok_or_else(|| anyhow!("serial overflow"))?;
    let carries_link = request.root_link_canonical_b64.is_some();
    let carries_cert = request.op_cert_canonical_b64.is_some();
    let entry = entry_bytes(request)?;
    ensure!(
        request.hosting_before.is_some() == is_hosting(request.kind),
        "only a hosting change names the hosts before it"
    );
    ensure!(
        request.owner_keys_canonical_b64.is_some() == (request.kind == K::OwnerKeys),
        "an owner_keys ceremony alone carries a statement of the owner's keys"
    );
    match (request.kind, new_ops, new_roots) {
        (K::Onboarding, _, _) => {
            topology::verify_composite_onboarding_txs(&hashed, None, &request.party_id, &roots, &ops, &hosts, threshold)?;
            ensure!(
                (request.dnd_serial, request.ptp_serial) == (1, 1),
                "an onboarding is at serials 1/1, not {}/{}",
                request.dnd_serial,
                request.ptp_serial
            );
            check_serials(request, None, None)?;
            check_op_cert(request, &roots, &ops, 1, 1)?;
            ensure!(!carries_link && entry.is_none(), "onboarding carries no root link or entry");
        }
        (K::OpRecovery, Some(new_ops), _) if hashed.is_empty() => {
            check_serials(request, None, Some(next_ptp))?;
            check_op_cert(request, &roots, &new_ops, request.dnd_serial, next_ptp)?;
            ensure!(!carries_link && entry.is_none(), "a recovery's first stage carries only its op-cert");
            ensure!(
                request.hosting.hosts.is_empty() && request.hosting.confirmation_threshold == 0,
                "a recovery's first stage names no hosts"
            );
        }
        (K::OpRotation | K::OpRecovery, Some(new_ops), _) => {
            let [(tx, hash)] = hashed.as_slice() else {
                bail!("an op rotation has one transaction");
            };
            topology::verify_operational_rotation_tx(tx, hash, &request.party_id, next_ptp, &new_ops, &hosts, threshold)?;
            check_serials(request, None, Some(next_ptp))?;
            check_op_cert(request, &roots, &new_ops, request.dnd_serial, next_ptp)?;
            ensure!(!carries_link, "an op rotation carries no root link");
            if let Some(bytes) = &entry {
                check_rotation_entry(bytes, &composite_key(&roots, &ops)?, scope, &composite_key(&roots, &new_ops)?, next_ptp)?;
            }
        }
        (K::RootRotation, _, Some(new_roots)) => {
            topology::verify_root_rotation_txs(&hashed, &request.party_id, next_dnd, &new_roots)?;
            check_serials(request, Some(next_dnd), None)?;
            check_op_cert(request, &new_roots, &ops, next_dnd, request.ptp_serial)?;
            check_root_link(request, &roots, &new_roots, next_dnd)?;
            if let Some(bytes) = &entry {
                check_rotation_entry(bytes, &composite_key(&roots, &ops)?, scope, &composite_key(&new_roots, &ops)?, next_dnd)?;
            }
        }
        (K::Genesis, _, _) => {
            ensure!(hashed.is_empty() && !carries_cert && !carries_link, "genesis carries only its entry");
            check_serials(request, None, None)?;
            let bytes = entry.ok_or_else(|| anyhow!("genesis carries its entry"))?;
            let decoded = control::decode_control_entry(&bytes, &composite_key(&roots, &ops)?, scope)?;
            ensure!(decoded.seq() == 1, "genesis is the first entry");
        }
        (K::OwnerKeys, _, _) => {
            ensure!(
                hashed.is_empty() && !carries_cert && !carries_link && entry.is_none(),
                "an owner_keys ceremony carries only its statement"
            );
            check_serials(request, None, None)?;
            check_owner_keys(request)?;
        }
        (K::HostingAdd | K::HostingRemove | K::HostingThreshold, _, _) => {
            let [(tx, hash)] = hashed.as_slice() else {
                bail!("a hosting change has one transaction");
            };
            let before = request
                .hosting_before
                .as_ref()
                .ok_or_else(|| anyhow!("a hosting change names the hosts before it"))?;
            check_hosting_change(request.kind, before, &request.hosting)?;
            topology::verify_hosting_update_tx(tx, hash, &request.party_id, next_ptp, &ops, &hosts, threshold)?;
            check_serials(request, None, Some(next_ptp))?;
            check_op_cert(request, &roots, &ops, request.dnd_serial, next_ptp)?;
            ensure!(!carries_link && entry.is_none(), "a hosting change carries only its transaction and op-cert");
        }
        _ => bail!("the request's keys do not fit a {}", request.kind.as_str()),
    }
    Ok(())
}

fn roots_of(request: &CeremonyRequest, slot: RootSlot) -> Result<&RootKeys> {
    match slot {
        RootSlot::Current => Ok(&request.keys.root),
        RootSlot::Pending => request
            .keys
            .new_root
            .as_ref()
            .ok_or_else(|| anyhow!("a pending-root signature in a request without pending roots")),
    }
}

fn verify(roots: &RootKeys, message: &[u8], signature: &CeremonySignature) -> Result<()> {
    let [p384, mldsa65] = roots.public_keys()?;
    bytes::verify_p384(&p384, message, &decode("p384_der_b64", &signature.p384_der_b64)?)?;
    bytes::verify_mldsa65(&mldsa65, message, &decode("mldsa65_b64", &signature.mldsa65_b64)?)
}

/// Checks a response against the request document it answers; returns the parsed request.
pub fn check_response(request_json: &[u8], response: &CeremonyResponse) -> Result<CeremonyRequest> {
    let request = CeremonyRequest::from_json(request_json)?;
    ensure!(response.schema == CEREMONY_SCHEMA, "unknown ceremony schema");
    ensure!(
        response
            .request_sha256
            .eq_ignore_ascii_case(&document_sha256(request_json)),
        "the response answers another request"
    );
    ensure!(
        !response.signatures.is_empty() && response.signatures.len() <= MAX_RESPONSE_SIGNATURES,
        "a response carries 1 to {MAX_RESPONSE_SIGNATURES} signatures"
    );
    let signables = signables(&request)?;
    let mut seen = HashSet::new();
    for signature in &response.signatures {
        let covers = signature.covers.to_ascii_lowercase();
        ensure!(
            seen.insert((signature.subject, signature.signer, covers.clone())),
            "a signature is repeated"
        );
        let signable = signables
            .iter()
            .find(|s| s.subject == signature.subject && s.covers == covers)
            .ok_or_else(|| anyhow!("a signature covers nothing the request holds"))?;
        verify(roots_of(&request, signature.signer)?, &signable.message, signature)?;
    }
    for signable in &signables {
        for slot in required_signers(request.kind, signable.subject) {
            ensure!(
                seen.contains(&(signable.subject, *slot, signable.covers.clone())),
                "the response lacks a signature the request needs"
            );
        }
    }
    Ok(request)
}

fn same_spki(a: &str, b: &str) -> bool {
    a.eq_ignore_ascii_case(b)
}

fn same_roots(a: &RootKeys, b: &RootKeys) -> bool {
    same_spki(&a.p384_spki, &b.p384_spki) && same_spki(&a.mldsa65_spki, &b.mldsa65_spki)
}

fn is_hosting(kind: CeremonyKind) -> bool {
    matches!(
        kind,
        CeremonyKind::HostingAdd | CeremonyKind::HostingRemove | CeremonyKind::HostingThreshold
    )
}

/// Checks that a request is the ceremony the record orders, for the record's party, keys and serials.
pub fn check_against_record(request: &CeremonyRequest, record: &PartyRecord) -> Result<()> {
    ensure!(
        request.party_id == record.party_id && request.network == record.network,
        "the request is for another party"
    );
    ensure!(
        record.ceremony_order == Some(request.kind) && record.state == request.kind.required_state(),
        "the record orders no {} ceremony",
        request.kind.as_str()
    );
    ensure!(
        request.kind != CeremonyKind::Onboarding
            || (record.op_cert.is_none() && (record.dnd_serial, record.ptp_serial) == (0, 0)),
        "an onboarding is ordered on a record that was onboarded before"
    );
    let keys = &request.keys;
    ensure!(same_roots(&keys.root, &record.root_keys.current), "the request names other roots");
    let pending_roots = match request.kind {
        CeremonyKind::RootRotation => record.root_keys.pending.as_ref(),
        _ => None,
    };
    let roots_match = match (&keys.new_root, pending_roots) {
        (None, None) => true,
        (Some(named), Some(pending)) => same_roots(named, pending),
        _ => false,
    };
    ensure!(roots_match, "the request names other pending roots");
    let op = &record.op_keys.current;
    ensure!(
        same_spki(&keys.op_p384_spki, &op.p384_spki) && same_spki(&keys.op_mldsa65_spki, &op.mldsa65_spki),
        "the request names another operational pair"
    );
    let pending_op = match request.kind {
        CeremonyKind::OpRotation | CeremonyKind::OpRecovery => record.op_keys.pending.as_ref(),
        _ => None,
    };
    let op_match = match (&keys.new_op_p384_spki, &keys.new_op_mldsa65_spki, pending_op) {
        (None, None, None) => true,
        (Some(p384), Some(mldsa65), Some(pending)) => {
            same_spki(p384, &pending.p384_spki) && same_spki(mldsa65, &pending.mldsa65_spki)
        }
        _ => false,
    };
    ensure!(op_match, "the request names another pending pair");
    if record.state != PartyState::Provisioning {
        ensure!(
            request.dnd_serial == record.dnd_serial && request.ptp_serial == record.ptp_serial,
            "the request starts from other serials"
        );
    }
    if is_hosting(request.kind) {
        let before = request
            .hosting_before
            .as_ref()
            .ok_or_else(|| anyhow!("a hosting change names the hosts before it"))?;
        ensure!(same_hosting(before, &record.hosting), "the request names other hosts before the change");
        check_hosting_change(request.kind, &record.hosting, &request.hosting)?;
    } else if recovery_stage(request) != Some(RecoveryStage::OpCert) {
        ensure!(same_hosting(&request.hosting, &record.hosting), "the request names other hosts");
    }
    if recovery_stage(request) == Some(RecoveryStage::Change) {
        check_first_stage_answer(request, record)?;
    }
    if let Some(statement) = owner_keys_of(request)? {
        let next = next_statement_number(record)?;
        ensure!(statement.number == next, "the statement has number {}, not the record's next, {next}", statement.number);
    }
    Ok(())
}

/// A recovery's second stage carries the op-cert the roots certified in its first stage, whose
/// answer the record holds.
fn check_first_stage_answer(request: &CeremonyRequest, record: &PartyRecord) -> Result<()> {
    let held = record
        .ceremony_response
        .as_ref()
        .ok_or_else(|| anyhow!("the record holds no answer of the roots to the recovery's first stage"))?;
    let canonical = request
        .op_cert_canonical_b64
        .as_deref()
        .ok_or_else(|| anyhow!("a recovery carries an op-cert"))?;
    let covers = hex::encode(Sha256::digest(decode("op_cert_canonical_b64", canonical)?));
    let certified = held.signatures.iter().any(|s| {
        s.subject == CeremonySubject::OpCert && s.signer == RootSlot::Current && s.covers.eq_ignore_ascii_case(&covers)
    });
    ensure!(certified, "the second stage carries another op-cert than the roots certified in the first");
    Ok(())
}

/// The confirming hosts of a hosting, by participant.
fn confirming(hosting: &Hosting) -> usize {
    hosting
        .hosts
        .iter()
        .filter(|h| h.permission == topology::PARTICIPANT_PERMISSION_CONFIRMATION)
        .count()
}

/// A hosting change of `kind` from `before`: one host more, one fewer, or the same hosts under
/// another threshold; at least one host confirms, and the threshold fits them.
fn check_hosting_change(kind: CeremonyKind, before: &Hosting, after: &Hosting) -> Result<()> {
    let hosts = |hosting: &Hosting| {
        hosting
            .expected_hosts()
            .into_iter()
            .map(|h| (h.participant_uid, h.permission, h.onboarding))
            .collect::<std::collections::BTreeSet<_>>()
    };
    let (old, new) = (hosts(before), hosts(after));
    ensure!(new.len() == after.hosts.len(), "the request lists a host twice");
    let uids = new.iter().map(|(uid, _, _)| uid).collect::<HashSet<_>>();
    ensure!(uids.len() == new.len(), "the request lists a participant twice");
    let shaped = match kind {
        CeremonyKind::HostingAdd => old.is_subset(&new) && new.len() == old.len().saturating_add(1),
        CeremonyKind::HostingRemove => new.is_subset(&old) && old.len() == new.len().saturating_add(1),
        CeremonyKind::HostingThreshold => {
            old == new && before.confirmation_threshold != after.confirmation_threshold
        }
        _ => false,
    };
    ensure!(shaped, "the request is not a {} of the hosts before it", kind.as_str());
    let confirming = u32::try_from(confirming(after)).unwrap_or(u32::MAX);
    ensure!(confirming >= 1, "no host would confirm for the party");
    ensure!(
        (1..=confirming).contains(&after.confirmation_threshold),
        "the threshold {} does not fit {confirming} confirming hosts",
        after.confirmation_threshold
    );
    Ok(())
}

/// Checks a response the record may hold while its ceremony stays open: one that answers a request
/// of the ordered ceremony, which the request itself must be. Only a recovery's first stage is
/// held without closing.
pub fn check_held(record: &PartyRecord, request_json: &[u8], response: &CeremonyResponse) -> Result<CeremonyRequest> {
    let request = check_response(request_json, response)?;
    verify_request(&request)?;
    check_against_record(&request, record)?;
    Ok(request)
}

/// The same hosts, in any order, and the same threshold.
fn same_hosting(a: &Hosting, b: &Hosting) -> bool {
    let sorted = |hosting: &Hosting| {
        let mut hosts = hosting.expected_hosts();
        hosts.sort();
        hosts
    };
    a.confirmation_threshold == b.confirmation_threshold && sorted(a) == sorted(b)
}

fn signature_by(
    response: &CeremonyResponse,
    subject: CeremonySubject,
    signer: RootSlot,
) -> Result<&CeremonySignature> {
    response
        .signatures
        .iter()
        .find(|s| s.subject == subject && s.signer == signer)
        .ok_or_else(|| anyhow!("the response lacks a {subject:?} signature by the {signer:?} roots"))
}

/// A response signature in the framed 2-of-2 form records keep.
fn framed(signature: &CeremonySignature) -> Result<Vec<u8>> {
    encode_composite_p384_mldsa65_signature(
        &decode("p384_der_b64", &signature.p384_der_b64)?,
        &decode("mldsa65_b64", &signature.mldsa65_b64)?,
    )
}

fn new_op_cert(request: &CeremonyRequest, response: &CeremonyResponse, signer: RootSlot) -> Result<(OpCert, OperationalKeyCert)> {
    let canonical_b64 = request
        .op_cert_canonical_b64
        .clone()
        .ok_or_else(|| anyhow!("the request carries no op-cert"))?;
    let parsed = OperationalKeyCert::parse_canonical(&decode("op_cert_canonical_b64", &canonical_b64)?)?;
    let signature = framed(signature_by(response, CeremonySubject::OpCert, signer)?)?;
    Ok((
        OpCert {
            canonical_b64,
            root_signature_b64: STANDARD.encode(signature),
        },
        parsed,
    ))
}

fn next_serial(serial: u32) -> Result<u32> {
    serial.checked_add(1).ok_or_else(|| anyhow!("serial overflow"))
}

/// The record once its ordered ceremony is done: promoted keys and certificates, and no open order.
pub fn close(record: &PartyRecord, request_json: &[u8], response: &CeremonyResponse) -> Result<PartyRecord> {
    let request = check_held(record, request_json, response)?;
    ensure!(
        recovery_stage(&request) != Some(RecoveryStage::OpCert),
        "the first stage of a recovery is held, not closed: the second stage closes it"
    );
    let mut next = record.clone();
    match request.kind {
        CeremonyKind::Onboarding => {
            let (cert, parsed) = new_op_cert(&request, response, RootSlot::Current)?;
            ensure!(parsed.dnd_serial == 1 && parsed.ptp_serial == 1, "onboarding certifies serials 1 and 1");
            next.op_cert = Some(cert);
            next.dnd_serial = 1;
            next.ptp_serial = 1;
        }
        CeremonyKind::OpRotation | CeremonyKind::OpRecovery => {
            let pending = record
                .op_keys
                .pending
                .clone()
                .ok_or_else(|| anyhow!("no pending operational pair"))?;
            let (cert, parsed) = new_op_cert(&request, response, RootSlot::Current)?;
            let ptp_serial = next_serial(record.ptp_serial)?;
            ensure!(
                parsed.dnd_serial == record.dnd_serial && parsed.ptp_serial == ptp_serial,
                "the op-cert certifies other serials"
            );
            next.op_keys = KeySlots {
                current: pending,
                pending: None,
                previous: (!record.op_pair_lost()).then(|| record.op_keys.current.clone()),
            };
            next.op_cert = Some(cert);
            next.ptp_serial = ptp_serial;
        }
        CeremonyKind::RootRotation => {
            let pending = record
                .root_keys
                .pending
                .clone()
                .ok_or_else(|| anyhow!("no pending roots"))?;
            let canonical_b64 = request
                .root_link_canonical_b64
                .clone()
                .ok_or_else(|| anyhow!("the request carries no root link"))?;
            let old = framed(signature_by(response, CeremonySubject::RootLink, RootSlot::Current)?)?;
            let new = framed(signature_by(response, CeremonySubject::RootLink, RootSlot::Pending)?)?;
            let (cert, parsed) = new_op_cert(&request, response, RootSlot::Pending)?;
            let dnd_serial = next_serial(record.dnd_serial)?;
            ensure!(
                parsed.dnd_serial == dnd_serial && parsed.ptp_serial == record.ptp_serial,
                "the op-cert certifies other serials"
            );
            next.root_links.push(RootLink {
                canonical_b64,
                old_root_signature_b64: STANDARD.encode(old),
                new_root_signature_b64: STANDARD.encode(new),
            });
            next.root_keys = KeySlots {
                current: pending,
                pending: None,
                previous: Some(record.root_keys.current.clone()),
            };
            next.op_cert = Some(cert);
            next.dnd_serial = dnd_serial;
        }
        CeremonyKind::Genesis => {}
        CeremonyKind::OwnerKeys => {
            let canonical_b64 = request
                .owner_keys_canonical_b64
                .clone()
                .ok_or_else(|| anyhow!("the request carries no statement of the owner's keys"))?;
            let signature = framed(signature_by(response, CeremonySubject::OwnerKeys, RootSlot::Current)?)?;
            next.owner_keys = Some(SignedOwnerKeys {
                canonical_b64,
                root_signature_b64: STANDARD.encode(signature),
            });
        }
        CeremonyKind::HostingAdd | CeremonyKind::HostingRemove | CeremonyKind::HostingThreshold => {
            let (cert, parsed) = new_op_cert(&request, response, RootSlot::Current)?;
            let ptp_serial = next_serial(record.ptp_serial)?;
            ensure!(
                parsed.dnd_serial == record.dnd_serial && parsed.ptp_serial == ptp_serial,
                "the op-cert certifies other serials"
            );
            next.hosting = request.hosting.clone();
            next.op_cert = Some(cert);
            next.ptp_serial = ptp_serial;
        }
    }
    next.state = PartyState::Active;
    next.ceremony_order = None;
    next.ceremony_response = None;
    next.check()?;
    next.check_chain()?;
    let confirmed = next.confirmed_owner_keys()?;
    ensure!(
        request.kind != CeremonyKind::OwnerKeys || confirmed.is_some(),
        "the statement does not count in the record it closes into"
    );
    Ok(next)
}

#[cfg(test)]
mod tests;
