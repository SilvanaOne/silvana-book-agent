//! A coherent party record and the in-memory keys it names, for tests in any crate.

use anyhow::{Result, anyhow};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use fips204::traits::{KeyGen as _, SerDes as _};
use message_signing::PartyPublicKey;
use message_signing::agent_session::{OperationalKeyCert, RootRotationLink};
use p384::pkcs8::EncodePublicKey as _;
use sha2::{Digest, Sha256};

use super::{LocalKey, LocalKeys};
use crate::ceremony::{close, owner_keys_request, required_signers, signables};
use crate::record::{
    CEREMONY_SCHEMA, CeremonyKeys, CeremonyKind, CeremonyRequest, CeremonyResponse, CeremonySignature, CountCaps,
    Host, Hosting, Instrument, KeySlots, Market, OpCert, OpKeys, PARTY_RECORD_SCHEMA, PartyRecord, PartyState,
    PlatformPins, PolicyMode, QuoteKey, QuoteLimits, RootKeys, RootSlot, document_sha256,
};
use crate::topology::fixtures;

/// Seeds of the sample keys: each key's secret is its seed repeated.
pub const OP_P384_SEED: u8 = 11;
pub const OP_MLDSA65_SEED: u8 = 12;
pub const QUOTE_SEED: u8 = 13;
pub const ROOT_P384_SEED: u8 = 21;
pub const ROOT_MLDSA65_SEED: u8 = 22;
/// When the sample op-certs say they were issued.
pub const OP_CERT_ISSUED_AT: u64 = 1_800_000_000;
/// Seeds of the pair and the roots the sample rotations move to.
pub const NEXT_OP_P384_SEED: u8 = 31;
pub const NEXT_OP_MLDSA65_SEED: u8 = 32;
pub const NEXT_ROOT_P384_SEED: u8 = 41;
pub const NEXT_ROOT_MLDSA65_SEED: u8 = 42;

/// The SPKI in hex of the P-384 key whose scalar is `seed` repeated.
pub fn p384_spki_hex(seed: u8) -> Result<String> {
    let key = p384::ecdsa::SigningKey::from_slice(&[seed; 48]).map_err(|_| anyhow!("not a P-384 scalar"))?;
    let der = key
        .verifying_key()
        .to_public_key_der()
        .map_err(|_| anyhow!("P-384 public key does not encode"))?;
    Ok(hex::encode(der.as_bytes()))
}

/// The SPKI in hex of the ML-DSA-65 key from the seed `seed` repeated.
pub fn mldsa65_spki_hex(seed: u8) -> Result<String> {
    let (pk, _) = fips204::ml_dsa_65::KG::keygen_from_seed(&[seed; 32]);
    match PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes()).map_err(|e| anyhow!("{e}"))? {
        PartyPublicKey::MlDsa65(spki) => Ok(hex::encode(spki)),
        _ => Err(anyhow!("not an ML-DSA-65 key")),
    }
}

/// The SPKI in hex of the secp256k1 quote key whose scalar is `seed` repeated.
pub fn quote_spki_hex(seed: u8) -> Result<String> {
    LocalKey::quote(&[seed; 32])?.spki_hex()
}

/// The keys `record` names: `op-p384`, `op-mldsa65` and `quote`.
pub fn keys() -> Result<LocalKeys> {
    let mut keys = LocalKeys::default();
    keys.insert("op-p384", LocalKey::p384(&[OP_P384_SEED; 48])?);
    keys.insert("op-mldsa65", LocalKey::mldsa65(&[OP_MLDSA65_SEED; 32]));
    keys.insert("quote", LocalKey::quote(&[QUOTE_SEED; 32])?);
    Ok(keys)
}

/// An active devnet LP under the sample roots, with the default linked rules, no market and the
/// op-cert the roots sign for it.
pub fn record() -> Result<PartyRecord> {
    let mut record = unsigned_record()?;
    record.party_id = format!("lp-1::{}", namespace()?);
    record.op_cert = Some(op_cert(&record)?);
    Ok(record)
}

/// [`record`] before its party id and op-cert are set: a placeholder op-cert.
fn unsigned_record() -> Result<PartyRecord> {
    let rules_bytes = agent_control::DEFAULT_LINKED_RULES.encode()?;
    let rules = String::from_utf8(rules_bytes.clone())?
        .lines()
        .map(str::to_owned)
        .collect();
    Ok(PartyRecord {
        schema: PARTY_RECORD_SCHEMA.into(),
        party_id: format!("lp-1::1220{}", "b".repeat(64)),
        network: "devnet".into(),
        state: PartyState::Active,
        ceremony_order: None,
        lp_id: "lp-01".into(),
        caller: "lp-01-signer".into(),
        caller_instances: Vec::new(),
        op_keys: KeySlots {
            current: OpKeys {
                p384_ref: "op-p384".into(),
                mldsa65_ref: "op-mldsa65".into(),
                p384_spki: p384_spki_hex(OP_P384_SEED)?,
                mldsa65_spki: mldsa65_spki_hex(OP_MLDSA65_SEED)?,
            },
            pending: None,
            previous: None,
        },
        quote_key: KeySlots {
            current: QuoteKey {
                key_ref: "quote".into(),
                spki: quote_spki_hex(QUOTE_SEED)?,
            },
            pending: None,
            previous: None,
        },
        root_keys: KeySlots {
            current: RootKeys {
                p384_spki: p384_spki_hex(ROOT_P384_SEED)?,
                mldsa65_spki: mldsa65_spki_hex(ROOT_MLDSA65_SEED)?,
            },
            pending: None,
            previous: None,
        },
        op_cert: Some(OpCert {
            canonical_b64: STANDARD.encode(b"op-cert"),
            root_signature_b64: STANDARD.encode(b"sig"),
        }),
        root_links: Vec::new(),
        dnd_serial: 1,
        ptp_serial: 1,
        rules_sha256: hex::encode(Sha256::digest(&rules_bytes)),
        rules,
        policy_mode: PolicyMode::Enforce,
        paused: false,
        quote_limits: QuoteLimits {
            max_validity_secs: 300,
            max_per_minute: 120,
        },
        count_caps: CountCaps {
            issue_tickets_per_day: 50,
            split_holdings_per_day: 50,
            session_certs_per_hour: 12,
        },
        markets: Vec::new(),
        venue_provider: format!("provider::1220{}", "d".repeat(64)),
        cc: Instrument {
            admin: format!("DSO::1220{}", "c".repeat(64)),
            id: "Amulet".into(),
        },
        platform: PlatformPins::default(),
        ledger_service_key: hex::encode([1u8; 32]),
        hosting: Hosting {
            hosts: Vec::new(),
            confirmation_threshold: 1,
        },
        pcr_manifests: Vec::new(),
        ceremony_response: None,
        owner_keys: None,
    })
}

/// The sample roots, as a key backend holds them: `root-p384` and `root-mldsa65`.
pub fn root_keys() -> Result<LocalKeys> {
    let mut keys = LocalKeys::default();
    keys.insert("root-p384", LocalKey::p384(&[ROOT_P384_SEED; 48])?);
    keys.insert("root-mldsa65", LocalKey::mldsa65(&[ROOT_MLDSA65_SEED; 32]));
    Ok(keys)
}

/// The namespace the sample roots own; any hint may precede it.
pub fn namespace() -> Result<String> {
    let [p384, mldsa65] = RootKeys {
        p384_spki: p384_spki_hex(ROOT_P384_SEED)?,
        mldsa65_spki: mldsa65_spki_hex(ROOT_MLDSA65_SEED)?,
    }
    .public_keys()?;
    message_signing::compute_decentralized_namespace(&[&p384.canton_fingerprint(), &mldsa65.canton_fingerprint()])
}

/// The sample roots' framed signature over the SHA-256 of `canonical`, as an op-cert carries it.
pub fn root_canonical_signature(canonical: &[u8]) -> Result<Vec<u8>> {
    let p384 = p384::ecdsa::SigningKey::from_slice(&[ROOT_P384_SEED; 48]).map_err(|_| anyhow!("not a P-384 scalar"))?;
    let (_, mldsa65) = fips204::ml_dsa_65::KG::keygen_from_seed(&[ROOT_MLDSA65_SEED; 32]);
    let p384 = message_signing::sign_canonical_p384(&p384, canonical)?;
    let mldsa65 = message_signing::sign_canonical_ml_dsa_65(&mldsa65, canonical)?;
    let decode = |b64: &str| STANDARD.decode(b64).map_err(|_| anyhow!("a signature is not base64"));
    message_signing::encode_composite_p384_mldsa65_signature(&decode(&p384.signature_b64)?, &decode(&mldsa65.signature_b64)?)
}

/// The op-cert the sample roots sign for `record`'s party, network, serials and current pair.
pub fn op_cert(record: &PartyRecord) -> Result<OpCert> {
    let [root_p384, root_mldsa65] = record.root_keys.current.public_keys()?;
    let [op_p384, op_mldsa65] = record.op_keys.current.public_keys()?;
    let canonical = OperationalKeyCert {
        network: record.network.clone(),
        party_id: record.party_id.clone(),
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial,
        root_p384_public_key: root_p384,
        root_mldsa65_public_key: root_mldsa65,
        op_p384_public_key: op_p384,
        op_mldsa65_public_key: op_mldsa65,
        issued_at: OP_CERT_ISSUED_AT,
    }
    .canonical_bytes()?;
    Ok(OpCert {
        canonical_b64: STANDARD.encode(&canonical),
        root_signature_b64: STANDARD.encode(root_canonical_signature(&canonical)?),
    })
}

/// `record` as party `hint::<namespace>`, with the op-cert the sample roots sign for it.
pub fn composite_record(hint: &str) -> Result<PartyRecord> {
    let mut record = unsigned_record()?;
    record.party_id = format!("{hint}::{}", namespace()?);
    record.op_cert = Some(op_cert(&record)?);
    Ok(record)
}

/// `record` with one market, CC against a USDCx.
pub fn record_with_market() -> Result<PartyRecord> {
    let mut record = record()?;
    record.markets.push(Market {
        market_id: "CC-USDCx".into(),
        pair_name: "CC/USDCx".into(),
        base: record.cc.clone(),
        quote: Instrument {
            admin: format!("registry::1220{}", "e".repeat(64)),
            id: "USDCx".into(),
        },
    });
    Ok(record)
}

/// An operational pair from two seeds, with key references named after them.
pub fn op_pair(p384_seed: u8, mldsa65_seed: u8) -> Result<OpKeys> {
    Ok(OpKeys {
        p384_ref: format!("p384-{p384_seed}"),
        mldsa65_ref: format!("mldsa65-{mldsa65_seed}"),
        p384_spki: p384_spki_hex(p384_seed)?,
        mldsa65_spki: mldsa65_spki_hex(mldsa65_seed)?,
    })
}

/// A root pair from two seeds.
pub fn root_pair(p384_seed: u8, mldsa65_seed: u8) -> Result<RootKeys> {
    Ok(RootKeys {
        p384_spki: p384_spki_hex(p384_seed)?,
        mldsa65_spki: mldsa65_spki_hex(mldsa65_seed)?,
    })
}

/// The op-cert canonical for `record`'s party under `roots`, certifying `op` at these serials.
pub fn op_cert_canonical(
    record: &PartyRecord,
    roots: &RootKeys,
    op: &OpKeys,
    dnd_serial: u32,
    ptp_serial: u32,
) -> Result<Vec<u8>> {
    let [root_p384, root_mldsa65] = roots.public_keys()?;
    let [op_p384, op_mldsa65] = op.public_keys()?;
    OperationalKeyCert {
        network: record.network.clone(),
        party_id: record.party_id.clone(),
        dnd_serial,
        ptp_serial,
        root_p384_public_key: root_p384,
        root_mldsa65_public_key: root_mldsa65,
        op_p384_public_key: op_p384,
        op_mldsa65_public_key: op_mldsa65,
        issued_at: OP_CERT_ISSUED_AT,
    }
    .canonical_bytes()
}

/// A ceremony request of `kind` for `record`'s keys and serials, with one topology transaction.
pub fn ceremony_request(record: &PartyRecord, kind: CeremonyKind) -> CeremonyRequest {
    CeremonyRequest {
        schema: CEREMONY_SCHEMA.into(),
        network: record.network.clone(),
        party_id: record.party_id.clone(),
        kind,
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial,
        new_dnd_serial: None,
        new_ptp_serial: None,
        topology_transactions_b64: vec![STANDARD.encode(b"a topology transaction")],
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
        owner_keys_canonical_b64: None,
        created_at_unix: 1_800_000_100,
    }
}

/// The first control entry of `record`'s party, linking one controller, made at `made`.
pub fn genesis_entry(record: &PartyRecord, made: i64) -> Result<Vec<u8>> {
    genesis_entry_for(record, made, false)
}

/// [`genesis_entry`], from an invite's descriptor, which names no agent, when `invited`.
pub fn genesis_entry_for(record: &PartyRecord, made: i64, invited: bool) -> Result<Vec<u8>> {
    use agent_control::{
        Capability, CapabilitySet, ControlState, ControllerDescriptor, ControllerKey, EntryBuilder, Label,
        LinkDescriptor, LinkPurpose, Network, Nonce16, OwnerAccount, PartyId, RpPolicy, UtcTime,
    };
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    let failed = |what: &str| anyhow!("the sample genesis entry: {what}");
    let at = |secs: i64| UtcTime::from_unix_secs(secs).ok_or_else(|| failed("a time out of range"));
    let network = Network::parse(&record.network).map_err(|_| failed("the network"))?;
    let party = PartyId::parse(&record.party_id).map_err(|_| failed("the party"))?;
    let key: [u8; 32] = URL_SAFE_NO_PAD
        .decode(message_signing::sign_canonical(&[0x31; 32], b"").public_key_b64url)
        .map_err(|_| failed("the controller key"))?
        .try_into()
        .map_err(|_| failed("the controller key"))?;
    let controller = ControllerDescriptor::new(
        ControllerKey::Ed25519(key),
        Label::parse("Controller").map_err(|_| failed("the label"))?,
        CapabilitySet::of(&[Capability::Policy, Capability::Direct, Capability::Read]),
    )
    .map_err(|_| failed("the controller"))?;
    let expires = made.checked_add(86_400).ok_or_else(|| failed("a time out of range"))?;
    let descriptor = LinkDescriptor::new(
        network,
        LinkPurpose::Link,
        OwnerAccount::new(42).map_err(|_| failed("the owner"))?,
        (!invited).then(|| party.clone()),
        Nonce16([0x31; 16]),
        at(expires)?,
        vec![controller],
    )
    .map_err(|_| failed("the descriptor"))?;
    let state = ControlState::empty(network, party, record.current_agent_key()?);
    let entry = EntryBuilder::new(&state)
        .link(
            &descriptor.encode().map_err(|_| failed("the descriptor"))?,
            &descriptor.commitment().map_err(|_| failed("the commitment"))?,
            &RpPolicy::for_network(network),
            invited,
            at(made)?,
        )
        .map_err(|e| failed(e.code_name()))?;
    Ok(entry.signable().bytes().to_vec())
}

/// A composite record ordering a genesis, and the request carrying its first entry made at `made`.
pub fn genesis(hint: &str, made: i64) -> Result<(PartyRecord, CeremonyRequest)> {
    let mut record = composite_record(hint)?;
    record.ceremony_order = Some(CeremonyKind::Genesis);
    let mut request = ceremony_request(&record, CeremonyKind::Genesis);
    request.topology_transactions_b64.clear();
    request.control_entry_b64 = Some(STANDARD.encode(genesis_entry(&record, made)?));
    Ok((record, request))
}

/// [`genesis`] from the invite the agent registered with: its descriptor names no agent.
pub fn genesis_by_invite(hint: &str, made: i64) -> Result<(PartyRecord, CeremonyRequest)> {
    let mut record = composite_record(hint)?;
    record.ceremony_order = Some(CeremonyKind::Genesis);
    let mut request = ceremony_request(&record, CeremonyKind::Genesis);
    request.topology_transactions_b64.clear();
    request.control_entry_b64 = Some(STANDARD.encode(genesis_entry_for(&record, made, true)?));
    Ok((record, request))
}

/// The SHA-256 that stands for the ordering key of the person `name`.
pub fn owner_key(name: &str) -> [u8; 32] {
    Sha256::digest(name.as_bytes()).into()
}

/// A composite record ordering the confirmation of the keys of `names`, and its request.
pub fn owner_keys(hint: &str, names: &[&str]) -> Result<(PartyRecord, CeremonyRequest)> {
    let mut record = composite_record(hint)?;
    record.ceremony_order = Some(CeremonyKind::OwnerKeys);
    let keys = names.iter().map(|name| owner_key(name)).collect();
    let request = owner_keys_request(&record, &keys, 1_800_000_100)?;
    Ok((record, request))
}

/// `record` with a statement by the sample roots that the keys of `names` may order payments.
pub fn with_owner_keys(record: &PartyRecord, names: &[&str]) -> Result<PartyRecord> {
    let mut ordered = record.clone();
    ordered.ceremony_order = Some(CeremonyKind::OwnerKeys);
    let keys = names.iter().map(|name| owner_key(name)).collect();
    let (json, response) = ceremony_response(&owner_keys_request(&ordered, &keys, 1_800_000_100)?)?;
    close(&ordered, &json, &response)
}

/// A composite record rotating to the next operational pair, and the request for that ceremony.
pub fn op_rotation(hint: &str) -> Result<(PartyRecord, CeremonyRequest)> {
    op_rotation_of(composite_record(hint)?)
}

fn op_rotation_of(mut record: PartyRecord) -> Result<(PartyRecord, CeremonyRequest)> {
    let pending = op_pair(NEXT_OP_P384_SEED, NEXT_OP_MLDSA65_SEED)?;
    record.op_keys.pending = Some(pending.clone());
    record.state = PartyState::RotatingOp;
    record.ceremony_order = Some(CeremonyKind::OpRotation);
    let ptp_serial = record
        .ptp_serial
        .checked_add(1)
        .ok_or_else(|| anyhow!("serial overflow"))?;
    let mut request = ceremony_request(&record, CeremonyKind::OpRotation);
    request.new_ptp_serial = Some(ptp_serial);
    request.keys.new_op_p384_spki = Some(pending.p384_spki.clone());
    request.keys.new_op_mldsa65_spki = Some(pending.mldsa65_spki.clone());
    let canonical = op_cert_canonical(&record, &record.root_keys.current, &pending, record.dnd_serial, ptp_serial)?;
    request.op_cert_canonical_b64 = Some(STANDARD.encode(canonical));
    request.control_entry_b64 = Some(STANDARD.encode(b"a rotation entry"));
    Ok((record, request))
}

/// One confirming participant, as the verified sample requests host the party.
pub fn one_host() -> Hosting {
    Hosting {
        hosts: vec![Host {
            participant_uid: "PAR::silvana::1220aaaa".into(),
            permission: 2,
            onboarding: false,
        }],
        confirmation_threshold: 1,
    }
}

/// The host of [`one_host`], active, as a hosting transaction lists it.
pub fn active_host() -> Vec<(String, i32, i32)> {
    vec![("PAR::silvana::1220aaaa".into(), 2, 4)]
}

fn encoded(transactions: &[Vec<u8>]) -> Vec<String> {
    transactions.iter().map(|tx| STANDARD.encode(tx)).collect()
}

/// [`op_rotation`] hosted by [`one_host`], with its hosting transaction and no control entry,
/// so that `verify_request` accepts it.
pub fn verified_op_rotation(hint: &str) -> Result<(PartyRecord, CeremonyRequest)> {
    verified_op_rotation_of(composite_record(hint)?)
}

fn verified_op_rotation_of(record: PartyRecord) -> Result<(PartyRecord, CeremonyRequest)> {
    let (mut record, mut request) = op_rotation_of(record)?;
    record.hosting = one_host();
    request.hosting = one_host();
    request.control_entry_b64 = None;
    let serial = request.new_ptp_serial.ok_or_else(|| anyhow!("no new hosting serial"))?;
    let ops = op_pair(NEXT_OP_P384_SEED, NEXT_OP_MLDSA65_SEED)?.public_keys()?;
    let tx = fixtures::party_to_participant(&request.party_id, serial, &ops, &active_host(), 1);
    request.topology_transactions_b64 = encoded(&[tx]);
    Ok((record, request))
}

/// [`op_rotation`] ordered as a recovery, and its first stage: the op-cert alone, naming no hosts.
pub fn op_recovery(hint: &str) -> Result<(PartyRecord, CeremonyRequest)> {
    op_recovery_of(composite_record(hint)?)
}

fn op_recovery_of(record: PartyRecord) -> Result<(PartyRecord, CeremonyRequest)> {
    let (mut record, mut request) = op_rotation_of(record)?;
    record.ceremony_order = Some(CeremonyKind::OpRecovery);
    request.kind = CeremonyKind::OpRecovery;
    request.topology_transactions_b64.clear();
    request.control_entry_b64 = None;
    request.hosting = Hosting {
        hosts: Vec::new(),
        confirmation_threshold: 0,
    };
    Ok((record, request))
}

/// [`verified_op_rotation`] ordered as a recovery: its second stage, which `verify_request` accepts,
/// with the record holding the roots' answer to the first stage.
pub fn verified_op_recovery_change(hint: &str) -> Result<(PartyRecord, CeremonyRequest)> {
    let (record, _, second) = op_recovery_stages(composite_record(hint)?)?;
    Ok((record, second))
}

/// A recovery of `record`'s party and the requests of both its stages, with the record holding the
/// roots' answer to the first.
fn op_recovery_stages(record: PartyRecord) -> Result<(PartyRecord, CeremonyRequest, CeremonyRequest)> {
    let (_, first) = op_recovery_of(record.clone())?;
    let (mut record, mut second) = verified_op_rotation_of(record)?;
    record.ceremony_order = Some(CeremonyKind::OpRecovery);
    second.kind = CeremonyKind::OpRecovery;
    record.ceremony_response = Some(ceremony_response(&first)?.1);
    Ok((record, first, second))
}

/// The recovery of [`composite_record`], or of [`rotated_record`] when `rotated`, whose current pair is
/// lost, and the requests of both its stages; the record holds the roots' answer to the first.
pub fn lost_pair_recovery(hint: &str, rotated: bool) -> Result<(PartyRecord, CeremonyRequest, CeremonyRequest)> {
    let record = if rotated { rotated_record(hint)? } else { composite_record(hint)? };
    let (mut record, first, second) = op_recovery_stages(record)?;
    record.op_cert = None;
    record.op_keys.current.p384_ref.clear();
    record.op_keys.current.mldsa65_ref.clear();
    Ok((record, first, second))
}

/// [`composite_record`] after its rotation to the next roots: namespace serial 2, with one root link.
pub fn rotated_record(hint: &str) -> Result<PartyRecord> {
    let (record, request) = verified_root_rotation(hint)?;
    let (json, response) = ceremony_response(&request)?;
    close(&record, &json, &response)
}

/// A composite record ordering a hosting change of `kind` from [`one_host`], and a request
/// `verify_request` accepts: the hosting transaction and the op-cert at the next serial.
pub fn verified_hosting(hint: &str, kind: CeremonyKind) -> Result<(PartyRecord, CeremonyRequest)> {
    let mut record = composite_record(hint)?;
    record.hosting = Hosting {
        hosts: vec![silvana_host(), other_host()],
        confirmation_threshold: 1,
    };
    record.ceremony_order = Some(kind);
    let mut hosting = record.hosting.clone();
    match kind {
        CeremonyKind::HostingAdd => hosting.hosts.push(third_host()),
        CeremonyKind::HostingRemove => hosting.hosts.truncate(1),
        _ => hosting.confirmation_threshold = 2,
    }
    let serial = record
        .ptp_serial
        .checked_add(1)
        .ok_or_else(|| anyhow!("serial overflow"))?;
    let ops = record.op_keys.current.public_keys()?;
    let listed: Vec<(String, i32, i32)> = hosting
        .hosts
        .iter()
        .map(|h| (h.participant_uid.clone(), h.permission, 4))
        .collect();
    let tx = fixtures::party_to_participant(&record.party_id, serial, &ops, &listed, hosting.confirmation_threshold);
    let cert = op_cert_canonical(&record, &record.root_keys.current, &record.op_keys.current, record.dnd_serial, serial)?;
    let mut request = ceremony_request(&record, kind);
    request.new_ptp_serial = Some(serial);
    request.hosting_before = Some(record.hosting.clone());
    request.hosting = hosting;
    request.topology_transactions_b64 = encoded(&[tx]);
    request.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
    Ok((record, request))
}

fn host(uid: &str) -> Host {
    Host {
        participant_uid: uid.into(),
        permission: 2,
        onboarding: false,
    }
}

fn silvana_host() -> Host {
    host("PAR::silvana::1220aaaa")
}

fn other_host() -> Host {
    host("PAR::other::1220bbbb")
}

fn third_host() -> Host {
    host("PAR::third::1220cccc")
}

/// A composite record in provisioning that orders its onboarding, and a request `verify_request`
/// accepts: the four onboarding transactions and the op-cert at serials 1 and 1.
pub fn verified_onboarding(hint: &str) -> Result<(PartyRecord, CeremonyRequest)> {
    let mut record = composite_record(hint)?;
    record.state = PartyState::Provisioning;
    record.ceremony_order = Some(CeremonyKind::Onboarding);
    record.op_cert = None;
    record.dnd_serial = 0;
    record.ptp_serial = 0;
    record.hosting = one_host();
    let roots = record.root_keys.current.public_keys()?;
    let ops = record.op_keys.current.public_keys()?;
    let transactions = fixtures::onboarding(&record.party_id, &roots, &ops, &active_host(), 1);
    let cert = op_cert_canonical(&record, &record.root_keys.current, &record.op_keys.current, 1, 1)?;
    let mut request = ceremony_request(&record, CeremonyKind::Onboarding);
    request.dnd_serial = 1;
    request.ptp_serial = 1;
    request.topology_transactions_b64 = encoded(&transactions);
    request.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
    Ok((record, request))
}

/// A composite record rotating to the next roots, with a request `verify_request` accepts: the
/// new roots' delegations and namespace, the link to them and the op-cert under them.
pub fn verified_root_rotation(hint: &str) -> Result<(PartyRecord, CeremonyRequest)> {
    let mut record = composite_record(hint)?;
    let next = root_pair(NEXT_ROOT_P384_SEED, NEXT_ROOT_MLDSA65_SEED)?;
    record.root_keys.pending = Some(next.clone());
    record.state = PartyState::RotatingRoot;
    record.ceremony_order = Some(CeremonyKind::RootRotation);
    let dnd_serial = record
        .dnd_serial
        .checked_add(1)
        .ok_or_else(|| anyhow!("serial overflow"))?;
    let [old_p384, old_mldsa65] = record.root_keys.current.public_keys()?;
    let [new_p384, new_mldsa65] = next.public_keys()?;
    let link = RootRotationLink {
        network: record.network.clone(),
        party_id: record.party_id.clone(),
        from_dnd_serial: record.dnd_serial,
        to_dnd_serial: dnd_serial,
        old_root_p384_public_key: old_p384,
        old_root_mldsa65_public_key: old_mldsa65,
        new_root_p384_public_key: new_p384.clone(),
        new_root_mldsa65_public_key: new_mldsa65.clone(),
        issued_at: OP_CERT_ISSUED_AT,
    }
    .canonical_bytes()?;
    let (_, namespace) = record
        .party_id
        .split_once("::")
        .ok_or_else(|| anyhow!("a party id without a namespace"))?;
    let transactions = [
        fixtures::root_delegation(&new_p384),
        fixtures::root_delegation(&new_mldsa65),
        fixtures::namespace_definition(namespace, dnd_serial, &[new_p384, new_mldsa65]),
    ];
    let cert = op_cert_canonical(&record, &next, &record.op_keys.current, dnd_serial, record.ptp_serial)?;
    let mut request = ceremony_request(&record, CeremonyKind::RootRotation);
    request.new_dnd_serial = Some(dnd_serial);
    request.keys.new_root = Some(next);
    request.topology_transactions_b64 = encoded(&transactions);
    request.root_link_canonical_b64 = Some(STANDARD.encode(link));
    request.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
    Ok((record, request))
}

/// A signature over `message` by the roots from these seeds, P-384 DER and ML-DSA-65, in base64.
pub fn root_signature(p384_seed: u8, mldsa65_seed: u8, message: &[u8]) -> Result<(String, String)> {
    use fips204::traits::Signer as _;
    use p384::ecdsa::signature::Signer as _;
    let p384 = p384::ecdsa::SigningKey::from_slice(&[p384_seed; 48]).map_err(|_| anyhow!("not a P-384 scalar"))?;
    let der: p384::ecdsa::Signature = p384.try_sign(message).map_err(|_| anyhow!("P-384 signing failed"))?;
    let (_, mldsa65) = fips204::ml_dsa_65::KG::keygen_from_seed(&[mldsa65_seed; 32]);
    let signature = mldsa65
        .try_sign(message, &[])
        .map_err(|e| anyhow!("ML-DSA-65 signing failed: {e}"))?;
    Ok((STANDARD.encode(der.to_der().as_bytes()), STANDARD.encode(signature)))
}

/// The request's bytes and every signature its kind needs: the sample roots sign as current, or the
/// next roots once the request names them so, and the next roots as pending.
pub fn ceremony_response(request: &CeremonyRequest) -> Result<(Vec<u8>, CeremonyResponse)> {
    let json = serde_json::to_vec(request)?;
    let rotated = request.keys.root == root_pair(NEXT_ROOT_P384_SEED, NEXT_ROOT_MLDSA65_SEED)?;
    let mut signatures = Vec::new();
    for signable in signables(request)? {
        for slot in required_signers(request.kind, signable.subject) {
            let (p384_seed, mldsa65_seed) = match slot {
                RootSlot::Current if !rotated => (ROOT_P384_SEED, ROOT_MLDSA65_SEED),
                RootSlot::Current | RootSlot::Pending => (NEXT_ROOT_P384_SEED, NEXT_ROOT_MLDSA65_SEED),
            };
            let (p384_der_b64, mldsa65_b64) = root_signature(p384_seed, mldsa65_seed, &signable.message)?;
            signatures.push(CeremonySignature {
                subject: signable.subject,
                signer: *slot,
                covers: signable.covers.clone(),
                p384_der_b64,
                mldsa65_b64,
            });
        }
    }
    let response = CeremonyResponse {
        schema: CEREMONY_SCHEMA.into(),
        request_sha256: document_sha256(&json),
        signatures,
    };
    Ok((json, response))
}

#[cfg(test)]
mod tests {
    use super::*;
    use message_signing::agent_session::{CompositeSessionCert, SessionScopes};

    fn chain(record: &PartyRecord) -> CompositeSessionCert {
        let (op_cert_canonical, op_cert_root_signature) = record.op_cert_bytes().unwrap();
        let [op_p384, op_mldsa65] = record.op_keys.current.public_keys().unwrap();
        CompositeSessionCert {
            network: record.network.clone(),
            party_id: record.party_id.clone(),
            dnd_serial: record.dnd_serial,
            ptp_serial: record.ptp_serial,
            op_p384_public_key: op_p384,
            op_mldsa65_public_key: op_mldsa65.clone(),
            op_cert_canonical,
            op_cert_root_signature,
            root_links: Vec::new(),
            session_public_key: op_mldsa65,
            scopes: SessionScopes::empty(),
            not_before: 0,
            expires_at: 0,
            nonce: String::new(),
        }
    }

    #[test]
    fn a_composite_record_chains_up_to_its_namespace() {
        let record = composite_record("lp-1").unwrap();
        record.check().unwrap();
        assert!(record.party_id.ends_with(&namespace().unwrap()));
        chain(&record).verify_delegation_chain().unwrap();

        let mut elsewhere = record.clone();
        elsewhere.party_id = format!("lp-1::1220{}", "b".repeat(64));
        elsewhere.op_cert = Some(op_cert(&elsewhere).unwrap());
        assert!(chain(&elsewhere).verify_delegation_chain().is_err(), "another namespace");
        let mut forged = record.clone();
        forged.op_cert = sample_forged(&record);
        assert!(chain(&forged).verify_delegation_chain().is_err(), "another signature");
    }

    fn sample_forged(record: &PartyRecord) -> Option<OpCert> {
        let other = composite_record("lp-2").unwrap();
        Some(OpCert {
            canonical_b64: record.op_cert.as_ref().unwrap().canonical_b64.clone(),
            root_signature_b64: other.op_cert.unwrap().root_signature_b64,
        })
    }
}
