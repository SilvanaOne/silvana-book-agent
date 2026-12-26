//! Rebuilds what a request describes from its full bytes: only what is rebuilt gets signed.

use std::collections::BTreeSet;

use agent_control::{
    AgentKey, EntryBody, LogEntry, Network, PackageId, PartyId, ROOT_SIGNED_ENTRY_MAX_AGE_SECS,
    is_traffic_purchase_memo,
};
use atomic_quote::{CanonicalQuoteFields, LpFeeSpec, QuoteSide};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use message_signing::agent_session::CompositeSessionCert;
use message_signing::{PartyPublicKey, SIGNING_SCHEME};
use orderbook_proto::signer::{self as proto, transaction_intent};
use prost::Message as _;
use rust_decimal::Decimal;
use sha2::{Digest, Sha256};
use tx_verifier::facts::TxFacts;
use tx_verifier::{HashCheck, OperationExpectation, Synchronizer, VerificationResult, VerifyMode};

use crate::bytes;
use crate::content::{ContentEnv, OwnRequest, check_before_signing};
use crate::control::{self, Scope};
use crate::kind::{FeeConsentKind, RequestKind};
use crate::record::{CeremonyKind, CeremonySubject, Instrument, PartyRecord, RootKeys, RootSlot};
use crate::refusal::{Refusal, RefusalCode};
use crate::request::{Intent, ParsedRequest};
use crate::topology;

/// The threshold of the root pair and of the operational pair.
const PAIR_THRESHOLD: &str = "2";

/// Which operational pair signs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OpSlot {
    Current,
    Pending,
}

/// What the operational pair signs: the message the agent's own key would sign.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpSign {
    pub message: Vec<u8>,
    pub slot: OpSlot,
}

/// A transaction rebuilt and checked.
#[derive(Debug)]
pub struct TransactionSubject {
    pub expectation: OperationExpectation,
    pub verification: VerificationResult,
    pub facts: TxFacts,
    pub transaction_id: String,
    pub fees_json: Option<String>,
    /// The template and interface packages the transaction uses, read only when the party's
    /// rules list packages.
    pub packages: Option<BTreeSet<PackageId>>,
}

/// A quote rebuilt from its fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuoteSubject {
    pub canonical: String,
    pub market_id: String,
    pub base: Instrument,
    pub quote: Instrument,
    pub side: QuoteSide,
    pub base_amount: Decimal,
    pub quote_amount: Decimal,
    pub user: String,
    pub ticket_id: String,
    pub created_at_micros: i64,
    pub valid_until_micros: i64,
    pub lp_fees: Vec<(String, Instrument, Decimal)>,
}

/// What policy judges a request by.
#[derive(Debug)]
pub enum Subject {
    Transaction(Box<TransactionSubject>),
    FeeConsent {
        kind: FeeConsentKind,
        transaction_id: String,
        fees_json: String,
    },
    SessionCert {
        /// The session may place orders.
        order: bool,
    },
    Control,
    Onboarding(RequestKind),
    Ceremony(CeremonyKind),
    Quote(Box<QuoteSubject>),
}

/// A request rebuilt: what each key signs and what policy judges.
#[derive(Debug)]
pub struct Recomputed {
    pub op: Option<OpSign>,
    /// The fee consent signed together with a transaction, as its message.
    pub fee: Option<Vec<u8>>,
    /// The canonical message the quote key signs.
    pub quote: Option<String>,
    pub subject: Subject,
}

/// What recomputing takes besides the request.
pub struct Env<'a> {
    pub record: &'a PartyRecord,
    pub party: &'a PartyId,
    pub network: Network,
    pub now_micros: i64,
}

impl Env<'_> {
    fn scope(&self) -> Scope<'_> {
        Scope {
            party: self.party,
            network: self.network,
        }
    }

    fn now_secs(&self) -> u64 {
        u64::try_from(self.now_micros.div_euclid(1_000_000)).unwrap_or(0)
    }
}

fn content(reason: impl Into<String>) -> Refusal {
    Refusal::new(RefusalCode::Content, reason)
}

fn ceremony(reason: impl Into<String>) -> Refusal {
    Refusal::new(RefusalCode::Ceremony, reason)
}

fn internal(e: anyhow::Error) -> Refusal {
    Refusal::new(RefusalCode::Internal, format!("{e:#}"))
}

fn checked(code: RefusalCode) -> impl Fn(anyhow::Error) -> Refusal {
    move |e| Refusal::new(code, format!("{e:#}"))
}

/// Most a root-signed entry's time may lead this clock, as the control service allows.
const ENTRY_LEAD_SECS: u64 = 120;

/// A root-signed entry the control service still takes: at most a day old, barely ahead.
fn within_entry_window(env: &Env<'_>, entry: &LogEntry) -> Result<(), Refusal> {
    let now = env.now_secs();
    let fits = u64::try_from(entry.created_at().unix_secs()).is_ok_and(|created| {
        created <= now.saturating_add(ENTRY_LEAD_SECS)
            && created >= now.saturating_sub(ROOT_SIGNED_ENTRY_MAX_AGE_SECS)
    });
    if fits {
        Ok(())
    } else {
        Err(ceremony("the entry is more than a day old or dated ahead of the clock"))
    }
}

/// Rebuilds `request` against the party's record.
pub fn recompute(env: &Env<'_>, request: &ParsedRequest) -> Result<Recomputed, Refusal> {
    match &request.intent {
        Intent::Transaction(tx) => transaction(env, tx),
        Intent::FeeConsent(kind, consent) => fee_consent(env, *kind, consent),
        Intent::SessionCert(canonical) => session_cert(env, canonical),
        Intent::ControlEntry(bytes) => control_entry(env, bytes),
        Intent::Receipt(bytes) => {
            let key = env.record.current_agent_key().map_err(internal)?;
            control::check_receipt_scope(bytes, &key, env.scope()).map_err(checked(RefusalCode::Content))?;
            Ok(op_only(bytes.clone(), Subject::Control))
        }
        Intent::HeadClaim(bytes) => {
            let key = env.record.current_agent_key().map_err(internal)?;
            control::check_head_claim_scope(bytes, &key, env.scope())
                .map_err(checked(RefusalCode::Content))?;
            Ok(op_only(bytes.clone(), Subject::Control))
        }
        Intent::OnboardingRequest(canonical) => onboarding_request(env, canonical),
        Intent::Topology(topology) => topology_intent(env, topology, &request.root_signatures),
        Intent::ControlGenesis(bytes) => genesis(env, bytes, &request.root_signatures),
        Intent::RotationEntry(bytes) => rotation_entry(env, bytes, &request.root_signatures),
        Intent::Quote(quote) => quote_intent(env, quote),
    }
}

fn op_only(message: Vec<u8>, subject: Subject) -> Recomputed {
    Recomputed {
        op: Some(OpSign {
            message,
            slot: OpSlot::Current,
        }),
        fee: None,
        quote: None,
        subject,
    }
}

enum Owned {
    Ledger(Box<orderbook_proto::ledger::PrepareTransactionRequest>),
    Atomic(Box<orderbook_proto::rfqv2::PrepareAtomicTransactionRequest>),
}

impl Owned {
    fn decode(raw: &transaction_intent::OwnRequest) -> Result<Self, Refusal> {
        match raw {
            transaction_intent::OwnRequest::LedgerRequest(bytes) => {
                orderbook_proto::ledger::PrepareTransactionRequest::decode(bytes.as_slice())
                    .map(|r| Self::Ledger(Box::new(r)))
                    .map_err(|_| content("the own request is not a prepare request"))
            }
            transaction_intent::OwnRequest::AtomicRequest(bytes) => {
                orderbook_proto::rfqv2::PrepareAtomicTransactionRequest::decode(bytes.as_slice())
                    .map(|r| Self::Atomic(Box::new(r)))
                    .map_err(|_| content("the own request is not an atomic prepare request"))
            }
        }
    }

    fn directed(&self) -> bool {
        match self {
            Self::Ledger(r) => r.controller_command.is_some(),
            Self::Atomic(r) => r.controller_command.is_some(),
        }
    }

    fn view(&self) -> OwnRequest<'_> {
        match self {
            Self::Ledger(r) => OwnRequest::Ledger(r.params.as_ref()),
            Self::Atomic(r) => OwnRequest::Atomic(r.params.as_ref()),
        }
    }
}

/// The synchronizer a transaction of a party on `network` runs on: MainNet's pinned one. A
/// party record names no synchronizer, and DevNet's changes at each reset, so on DevNet the
/// gate checks none: the agent asking for the signature refused any other synchronizer than its
/// configured one before it asked.
fn synchronizer_of(network: Network) -> Synchronizer {
    match Synchronizer::pinned(network.as_str()) {
        Some(pin) => Synchronizer::expected(pin),
        None => Synchronizer::CheckedByAgent,
    }
}

fn transaction(env: &Env<'_>, tx: &proto::TransactionIntent) -> Result<Recomputed, Refusal> {
    let expectation: OperationExpectation = serde_json::from_str(&tx.expectation_json)
        .map_err(|e| content(format!("the expectation does not parse: {e}")))?;
    let own = tx
        .own_request
        .as_ref()
        .ok_or_else(|| content("the own request is missing"))
        .and_then(Owned::decode)?;
    if own.directed() {
        return Err(content("a directed command is not signed here"));
    }
    let verification = tx_verifier::verify_and_hash_with(
        &tx.prepared_transaction,
        &tx.server_hash_b64,
        &tx.hashing_scheme_version,
        &expectation,
        VerifyMode {
            strict_all: true,
            synchronizer: synchronizer_of(env.network),
            ..VerifyMode::default()
        },
        false,
    )
    .map_err(|e| content(format!("verification: {e:#}")))?;
    if !verification.accepted {
        return Err(content(format!(
            "verification refused: {}",
            verification.rejection_reason.as_deref().unwrap_or("no reason")
        )));
    }
    if verification.hash_check != HashCheck::Match || verification.computed_hash == [0u8; 32] {
        return Err(content("the hash was not computed and matched"));
    }
    let facts = tx_verifier::facts::extract_facts(&tx.prepared_transaction, env.party.as_str())
        .map_err(|e| e.to_string());
    let platform = env.record.platform.parties();
    let quote_keys = env.record.venue_quote_keys();
    let open_purchase = |reference: &str| is_traffic_purchase_memo(reference);
    let content_env = ContentEnv {
        now_micros: env.now_micros,
        open_purchase: &open_purchase,
        pinned_quote_keys: Some(&quote_keys),
        pinned_cc_admin: Some(env.record.cc.admin.as_str()),
    };
    check_before_signing(
        &content_env,
        env.party.as_str(),
        &platform,
        &expectation,
        own.view(),
        &verification,
        &facts,
    )
    .map_err(|refusal| content(refusal.to_string()))?;
    let facts = facts.map_err(content)?;
    let packages = packages_of(env, &tx.prepared_transaction)?;
    let server = env.record.ledger_service_key().map_err(internal)?;
    let prepared = message_signing::canonical_prepare_response(
        &tx.transaction_id,
        &tx.server_hash_b64,
        &tx.command_id,
        &tx.prepared_transaction,
        &tx.hashing_scheme_version,
    );
    if !by_ledger_service(&server, &prepared, &tx.prepare_signature) {
        return Err(content("the transaction id does not carry the ledger service's signature"));
    }
    let fee = match &tx.fees_json {
        None => None,
        Some(fees) => {
            let canonical = message_signing::canonical_tx_fees_authorization(
                env.party.as_str(),
                &tx.transaction_id,
                fees,
            );
            if !by_ledger_service(&server, &canonical, &tx.fees_signature) {
                return Err(content("the fees do not carry the ledger service's signature"));
            }
            Some(bytes::canonical_message(&canonical))
        }
    };
    Ok(Recomputed {
        op: Some(OpSign {
            message: verification.computed_hash.to_vec(),
            slot: OpSlot::Current,
        }),
        fee,
        quote: None,
        subject: Subject::Transaction(Box::new(TransactionSubject {
            expectation,
            verification,
            facts,
            transaction_id: tx.transaction_id.clone(),
            fees_json: tx.fees_json.clone(),
            packages,
        })),
    })
}

/// The packages the rules judge, when the party's rules list packages; bytes whose hash
/// matched, so they are the bytes signed.
fn packages_of(env: &Env<'_>, prepared_transaction: &[u8]) -> Result<Option<BTreeSet<PackageId>>, Refusal> {
    let rules = env.record.rules().map_err(internal)?;
    if rules.packages.any {
        return Ok(None);
    }
    let ids = tx_verifier::facts::package_ids(prepared_transaction)
        .map_err(|e| content(format!("the transaction's packages are unreadable: {e}")))?;
    ids.enforced
        .iter()
        .map(|id| PackageId::parse(id).map_err(|_| content(format!("package id {id:?} is malformed"))))
        .collect::<Result<BTreeSet<_>, _>>()
        .map(Some)
}

/// Whether `signature` is the pinned ledger service's over `canonical`.
fn by_ledger_service(key: &[u8; 32], canonical: &[u8], signature: &[u8]) -> bool {
    message_signing::verify_canonical(key, canonical, &STANDARD.encode(signature), SIGNING_SCHEME).is_ok()
}

fn fee_consent(
    env: &Env<'_>,
    kind: FeeConsentKind,
    consent: &proto::FeeConsentIntent,
) -> Result<Recomputed, Refusal> {
    let party = env.party.as_str();
    let canonical = match kind {
        FeeConsentKind::Transaction => message_signing::canonical_tx_fees_authorization(
            party,
            &consent.transaction_id,
            &consent.fees_json,
        ),
        FeeConsentKind::PayFee => message_signing::canonical_pay_fee_authorization(
            party,
            &consent.session_id,
            &consent.proposal_id,
            &consent.fee_type,
            &consent.fees_json,
        ),
    };
    let server = env.record.ledger_service_key().map_err(internal)?;
    if !by_ledger_service(&server, &canonical, &consent.server_signature) {
        return Err(content("the fee schedule does not carry the ledger service's signature"));
    }
    Ok(op_only(
        bytes::canonical_message(&canonical),
        Subject::FeeConsent {
            kind,
            transaction_id: match kind {
                FeeConsentKind::Transaction => consent.transaction_id.clone(),
                FeeConsentKind::PayFee => consent.session_id.clone(),
            },
            fees_json: consent.fees_json.clone(),
        },
    ))
}

fn session_cert(env: &Env<'_>, canonical: &[u8]) -> Result<Recomputed, Refusal> {
    if env.record.ceremony_order == Some(CeremonyKind::OpRecovery) {
        return recovery_session_cert(env, canonical);
    }
    let key = env.record.current_agent_key().map_err(internal)?;
    control::check_session_cert(canonical, &key, Some(env.scope()), env.now_secs())
        .map_err(checked(RefusalCode::Content))?;
    let cert = CompositeSessionCert::parse_canonical(canonical)
        .map_err(|_| content("not a composite session certificate"))?;
    let (op_cert, _) = env.record.op_cert_bytes().map_err(internal)?;
    if cert.dnd_serial != env.record.dnd_serial
        || cert.ptp_serial != env.record.ptp_serial
        || cert.op_cert_canonical != op_cert
    {
        return Err(content("the session certificate is not under the current op-cert"));
    }
    let order = cert.scopes.has_order();
    Ok(op_only(bytes::canonical_message(canonical), Subject::SessionCert { order }))
}

/// A session of the pending pair while it is recovered: under the op-cert the roots certified for
/// it at the next hosting serial, which the record's held answer covers, and without `order`.
fn recovery_session_cert(env: &Env<'_>, canonical: &[u8]) -> Result<Recomputed, Refusal> {
    ordered(env, &[CeremonyKind::OpRecovery])?;
    let record = env.record;
    let pending = record
        .op_keys
        .pending
        .as_ref()
        .ok_or_else(|| ceremony("no pending operational pair"))?;
    let key = PartyRecord::agent_key(&record.root_keys.current, pending).map_err(internal)?;
    control::check_session_cert(canonical, &key, Some(env.scope()), env.now_secs())
        .map_err(checked(RefusalCode::Content))?;
    let cert = CompositeSessionCert::parse_canonical(canonical)
        .map_err(|_| content("not a composite session certificate"))?;
    let serial = record.ptp_serial.checked_add(1);
    if cert.dnd_serial != record.dnd_serial || Some(cert.ptp_serial) != serial {
        return Err(content("a recovery session is at the next hosting serial"));
    }
    if cert.scopes.has_order() {
        return Err(content("a recovery session places no orders"));
    }
    let op_cert = PartyRecord::verify_op_cert_chain(
        cert.op_cert_canonical.clone(),
        cert.op_cert_root_signature.clone(),
        cert.root_links.clone(),
    )
    .map_err(checked(RefusalCode::Content))?;
    let roots = record.root_keys.current.public_keys().map_err(internal)?;
    let ops = pending.public_keys().map_err(internal)?;
    let certified = op_cert.network == record.network
        && op_cert.party_id == record.party_id
        && (op_cert.dnd_serial, op_cert.ptp_serial) == (cert.dnd_serial, cert.ptp_serial)
        && [op_cert.root_p384_public_key, op_cert.root_mldsa65_public_key] == roots
        && [op_cert.op_p384_public_key, op_cert.op_mldsa65_public_key] == ops;
    if !certified {
        return Err(content("the op-cert does not certify the pending pair under the current roots"));
    }
    let covers = hex::encode(Sha256::digest(&cert.op_cert_canonical));
    let answered = record.ceremony_response.as_ref().is_some_and(|response| {
        response.signatures.iter().any(|s| {
            s.subject == CeremonySubject::OpCert && s.signer == RootSlot::Current && s.covers.eq_ignore_ascii_case(&covers)
        })
    });
    if !answered {
        return Err(ceremony("the record holds no answer of the roots for this op-cert"));
    }
    Ok(Recomputed {
        op: Some(OpSign {
            message: bytes::canonical_message(canonical),
            slot: OpSlot::Pending,
        }),
        fee: None,
        quote: None,
        subject: Subject::SessionCert { order: false },
    })
}

fn control_entry(env: &Env<'_>, bytes: &[u8]) -> Result<Recomputed, Refusal> {
    let key = env.record.current_agent_key().map_err(internal)?;
    let entry = control::decode_control_entry(bytes, &key, env.scope())
        .map_err(checked(RefusalCode::Content))?;
    if entry.seq() == 1 {
        return Err(ceremony("the first entry needs the root"));
    }
    if matches!(entry.body(), EntryBody::RotateAgentKey(_)) {
        return Err(ceremony("a key rotation entry is a ceremony"));
    }
    Ok(op_only(bytes.to_vec(), Subject::Control))
}

/// The value of `key=` in a canonical's lines.
fn line_value<'a>(canonical: &'a str, key: &str) -> Option<&'a str> {
    canonical
        .lines()
        .find_map(|line| line.strip_prefix(key).and_then(|rest| rest.strip_prefix('=')))
}

fn fingerprints(keys: &[PartyPublicKey; 2]) -> String {
    let mut fps = [keys[0].canton_fingerprint(), keys[1].canton_fingerprint()];
    fps.sort_unstable();
    fps.join(",")
}

/// The registration asks only for hosts the record names, as it names them, for all but at most
/// one of them (the hosting participant's), and the record's threshold, or 1 while it names none.
fn registration_hosting(text: &str, hosting: &crate::record::Hosting) -> Result<(), Refusal> {
    let threshold = if hosting.hosts.is_empty() { 1 } else { hosting.confirmation_threshold };
    if line_value(text, "confirmation_threshold") != Some(threshold.to_string().as_str()) {
        return Err(content("the registration's confirmation_threshold is not the record's"));
    }
    let extras: Vec<&str> = line_value(text, "extra_hosts").map(|v| v.split(',').collect()).unwrap_or_default();
    let offered: Vec<String> = hosting
        .hosts
        .iter()
        .filter_map(|host| match host.permission {
            2 => Some(format!("{}:confirmation", host.participant_uid)),
            3 => Some(format!("{}:observation", host.participant_uid)),
            _ => None,
        })
        .collect();
    let mut seen = std::collections::HashSet::new();
    for extra in &extras {
        if !seen.insert(*extra) {
            return Err(content("the registration names a host twice"));
        }
        if !offered.iter().any(|o| o == extra) {
            return Err(content("the registration asks for a host the record does not name so"));
        }
    }
    if hosting.hosts.len().saturating_sub(extras.len()) > 1 {
        return Err(content("the registration leaves out hosts the record names"));
    }
    Ok(())
}

fn onboarding_request(env: &Env<'_>, canonical: &[u8]) -> Result<Recomputed, Refusal> {
    let kind = RequestKind::of(canonical)
        .filter(|kind| kind.is_onboarding())
        .ok_or_else(|| content("not an onboarding request"))?;
    let text = std::str::from_utf8(canonical).map_err(|_| content("not UTF-8"))?;
    match kind {
        RequestKind::RegisterCompositeAgent => {
            let roots = env.record.root_keys.current.public_keys().map_err(internal)?;
            let ops = env.record.op_keys.current.public_keys().map_err(internal)?;
            let expected = [
                ("root_threshold", PAIR_THRESHOLD.to_owned()),
                ("root_keys", fingerprints(&roots)),
                ("op_threshold", PAIR_THRESHOLD.to_owned()),
                ("op_keys", fingerprints(&ops)),
            ];
            for (key, value) in expected {
                if line_value(text, key) != Some(value.as_str()) {
                    return Err(content(format!("the registration's {key} are not the record's")));
                }
            }
            let hint = env.record.party_id.split_once("::").map_or(env.record.party_id.as_str(), |(hint, _)| hint);
            if line_value(text, "party_hint") != Some(hint) {
                return Err(content("the registration's party_hint is not the record's"));
            }
            registration_hosting(text, &env.record.hosting)?;
        }
        RequestKind::SubmitCompositeOnboardingSignatures => {
            if line_value(text, "party_id") != Some(env.party.as_str()) {
                return Err(content("the submission is for another party"));
            }
        }
        _ => return Err(content("only composite onboarding is signed here")),
    }
    Ok(op_only(
        bytes::canonical_message(canonical),
        Subject::Onboarding(kind),
    ))
}

/// Root signatures over `covered` that verify under `roots` over `message`.
fn root_signed(
    roots: &RootKeys,
    signatures: &[proto::RootSignature],
    covered: &[u8],
    message: &[u8],
) -> Result<(), Refusal> {
    let [p384, mldsa65] = roots.public_keys().map_err(internal)?;
    let signature = signatures
        .iter()
        .find(|s| s.hash == covered)
        .ok_or_else(|| ceremony("no root signature for this hash"))?;
    bytes::verify_p384(&p384, message, &signature.p384_der)
        .and_then(|()| bytes::verify_mldsa65(&mldsa65, message, &signature.mldsa65))
        .map_err(|e| ceremony(format!("root signature: {e:#}")))
}

fn ordered(env: &Env<'_>, kinds: &[CeremonyKind]) -> Result<CeremonyKind, Refusal> {
    let order = env
        .record
        .ceremony_order
        .ok_or_else(|| ceremony("no ceremony is ordered"))?;
    if !kinds.contains(&order) || env.record.state != order.required_state() {
        return Err(ceremony(format!("{} does not take this intent", order.as_str())));
    }
    Ok(order)
}

fn topology_intent(
    env: &Env<'_>,
    intent: &proto::TopologyIntent,
    signatures: &[proto::RootSignature],
) -> Result<Recomputed, Refusal> {
    let order = ordered(
        env,
        &[CeremonyKind::Onboarding, CeremonyKind::OpRotation, CeremonyKind::OpRecovery],
    )?;
    let record = env.record;
    let hosts = record.hosting.expected_hosts();
    let threshold = record.hosting.confirmation_threshold;
    let (hash, slot) = match order {
        CeremonyKind::Onboarding => {
            let txs: Vec<(Vec<u8>, Vec<u8>)> = intent
                .transactions
                .iter()
                .map(|tx| (tx.clone(), topology::topology_transaction_hash(tx).to_vec()))
                .collect();
            let roots = record.root_keys.current.public_keys().map_err(internal)?;
            let ops = record.op_keys.current.public_keys().map_err(internal)?;
            topology::verify_composite_onboarding_txs(&txs, None, env.party.as_str(), &roots, &ops, &hosts, threshold)
                .map_err(checked(RefusalCode::Ceremony))?;
            let index = topology::onboarding_party_to_participant(&txs).map_err(checked(RefusalCode::Ceremony))?;
            let (_, hash) = txs.get(index).ok_or_else(|| ceremony("no hosting transaction"))?;
            (hash.clone(), OpSlot::Current)
        }
        _ => {
            let [tx] = intent.transactions.as_slice() else {
                return Err(ceremony("an operational rotation has one transaction"));
            };
            let hash = topology::topology_transaction_hash(tx);
            let pending = record
                .op_keys
                .pending
                .as_ref()
                .ok_or_else(|| ceremony("no pending operational pair"))?
                .public_keys()
                .map_err(internal)?;
            let serial = record
                .ptp_serial
                .checked_add(1)
                .ok_or_else(|| ceremony("serial overflow"))?;
            topology::verify_operational_rotation_tx(
                tx,
                &hash,
                env.party.as_str(),
                serial,
                &pending,
                &hosts,
                threshold,
            )
            .map_err(checked(RefusalCode::Ceremony))?;
            (hash.to_vec(), OpSlot::Pending)
        }
    };
    root_signed(&record.root_keys.current, signatures, &hash, &hash)?;
    Ok(Recomputed {
        op: Some(OpSign {
            message: hash,
            slot,
        }),
        fee: None,
        quote: None,
        subject: Subject::Ceremony(order),
    })
}

fn genesis(
    env: &Env<'_>,
    bytes: &[u8],
    signatures: &[proto::RootSignature],
) -> Result<Recomputed, Refusal> {
    let order = ordered(env, &[CeremonyKind::Genesis])?;
    let key = env.record.current_agent_key().map_err(internal)?;
    let entry = control::decode_control_entry(bytes, &key, env.scope())
        .map_err(checked(RefusalCode::Ceremony))?;
    if entry.seq() != 1 {
        return Err(ceremony("genesis is the first entry"));
    }
    within_entry_window(env, &entry)?;
    let covered = Sha256::digest(bytes);
    root_signed(&env.record.root_keys.current, signatures, &covered, bytes)?;
    Ok(Recomputed {
        op: Some(OpSign {
            message: bytes.to_vec(),
            slot: OpSlot::Current,
        }),
        fee: None,
        quote: None,
        subject: Subject::Ceremony(order),
    })
}

fn rotation_entry(
    env: &Env<'_>,
    bytes: &[u8],
    signatures: &[proto::RootSignature],
) -> Result<Recomputed, Refusal> {
    let order = ordered(env, &[CeremonyKind::OpRotation, CeremonyKind::OpRecovery])?;
    let record = env.record;
    let key = record.current_agent_key().map_err(internal)?;
    let entry = control::decode_control_entry(bytes, &key, env.scope())
        .map_err(checked(RefusalCode::Ceremony))?;
    let EntryBody::RotateAgentKey(body) = entry.body() else {
        return Err(ceremony("not a key rotation entry"));
    };
    within_entry_window(env, &entry)?;
    let pending = record
        .op_keys
        .pending
        .as_ref()
        .ok_or_else(|| ceremony("no pending operational pair"))?;
    let expected: AgentKey =
        PartyRecord::agent_key(&record.root_keys.current, pending).map_err(internal)?;
    let serial = u64::from(record.ptp_serial).checked_add(1);
    if body.new_agent_key != expected || Some(body.topology_serial) != serial {
        return Err(ceremony("the rotation is not to the pending pair"));
    }
    let covered = Sha256::digest(bytes);
    root_signed(&record.root_keys.current, signatures, &covered, bytes)?;
    Ok(Recomputed {
        op: Some(OpSign {
            message: bytes.to_vec(),
            slot: OpSlot::Pending,
        }),
        fee: None,
        quote: None,
        subject: Subject::Ceremony(order),
    })
}

fn decimal(name: &str, value: &str) -> Result<Decimal, Refusal> {
    Decimal::from_str_exact(value)
        .ok()
        .filter(|d| d.is_sign_positive() && !d.is_zero())
        .ok_or_else(|| Refusal::new(RefusalCode::Quote, format!("{name} is not a positive amount")))
}

fn quote_intent(env: &Env<'_>, quote: &proto::QuoteIntent) -> Result<Recomputed, Refusal> {
    let refuse = |reason: &str| Refusal::new(RefusalCode::Quote, reason.to_owned());
    let record = env.record;
    if quote.lp != env.party.as_str() {
        return Err(refuse("the quote is for another LP"));
    }
    if quote.provider != record.venue_provider {
        return Err(refuse("the quote names another provider"));
    }
    let base = Instrument {
        admin: quote.base_admin.clone(),
        id: quote.base_id.clone(),
    };
    let quote_instrument = Instrument {
        admin: quote.quote_admin.clone(),
        id: quote.quote_instr_id.clone(),
    };
    let market = record
        .market_of(&base, &quote_instrument)
        .ok_or_else(|| refuse("the instruments are not a listed market"))?;
    if quote.pair != market.pair_name {
        return Err(refuse("the pair name is not the market's"));
    }
    PartyId::parse(&quote.user).map_err(|_| refuse("the user is not a party id"))?;
    let side = QuoteSide::parse(&quote.side).map_err(|_| refuse("unknown side"))?;
    let base_amount = decimal("base_amount", &quote.base_amount)?;
    let quote_amount = decimal("quote_amount", &quote.quote_amount)?;
    let fees = quote
        .lp_fees
        .iter()
        .map(|fee| {
            Ok((
                fee.receiver.clone(),
                Instrument {
                    admin: fee.admin.clone(),
                    id: fee.id.clone(),
                },
                decimal("fee amount", &fee.amount)?,
            ))
        })
        .collect::<Result<Vec<_>, Refusal>>()?;
    let fields = CanonicalQuoteFields {
        lp: &quote.lp,
        provider: &quote.provider,
        pair: &quote.pair,
        base_admin: &quote.base_admin,
        base_id: &quote.base_id,
        quote_admin: &quote.quote_admin,
        quote_instr_id: &quote.quote_instr_id,
        user: &quote.user,
        side,
        base_amount,
        quote_amount,
        quote_nonce: &quote.quote_nonce,
        created_at_micros: quote.created_at_micros,
        valid_until_micros: quote.valid_until_micros,
        ticket_id: &quote.ticket_id,
        lp_fees: if fees.is_empty() {
            None
        } else {
            Some(
                fees.iter()
                    .map(|(receiver, instrument, amount)| LpFeeSpec {
                        receiver,
                        admin: &instrument.admin,
                        id: &instrument.id,
                        amount: *amount,
                    })
                    .collect(),
            )
        },
    };
    let canonical = atomic_quote::build_canonical_message(&fields)
        .map_err(|e| Refusal::new(RefusalCode::Quote, format!("{e:#}")))?;
    let subject = QuoteSubject {
        canonical: canonical.clone(),
        market_id: market.market_id.clone(),
        base,
        quote: quote_instrument,
        side,
        base_amount,
        quote_amount,
        user: quote.user.clone(),
        ticket_id: quote.ticket_id.clone(),
        created_at_micros: quote.created_at_micros,
        valid_until_micros: quote.valid_until_micros,
        lp_fees: fees,
    };
    Ok(Recomputed {
        op: None,
        fee: None,
        quote: Some(canonical),
        subject: Subject::Quote(Box::new(subject)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::{Market, tests::sample_record};
    use crate::request::REQUEST_ID_LEN;
    use ed25519_dalek::Signer as _;

    /// The label of the ledger service's seed in these tests.
    const SERVICE: &str = "signing_gate.recompute.ledger_service";

    fn parsed(record: &PartyRecord, intent: Intent) -> ParsedRequest {
        ParsedRequest {
            request_id: [1u8; REQUEST_ID_LEN],
            network: record.network().unwrap(),
            party: record.party().unwrap(),
            intent,
            root_signatures: Vec::new(),
            body_sha384: [0u8; 48],
        }
    }

    fn env_for<'a>(record: &'a PartyRecord, party: &'a PartyId) -> Env<'a> {
        Env {
            record,
            party,
            network: record.network().unwrap(),
            now_micros: 1_800_000_000_000_000,
        }
    }

    fn quote_record() -> PartyRecord {
        let mut record = sample_record();
        record.markets = vec![Market {
            market_id: "CC-USDC".into(),
            pair_name: "CC/USDCx".into(),
            base: record.cc.clone(),
            quote: Instrument {
                admin: format!("usdc::1220{}", "e".repeat(64)),
                id: "USDCx".into(),
            },
        }];
        record
    }

    fn quote(record: &PartyRecord) -> proto::QuoteIntent {
        let market = &record.markets[0];
        proto::QuoteIntent {
            lp: record.party_id.clone(),
            provider: record.venue_provider.clone(),
            pair: market.pair_name.clone(),
            base_admin: market.base.admin.clone(),
            base_id: market.base.id.clone(),
            quote_admin: market.quote.admin.clone(),
            quote_instr_id: market.quote.id.clone(),
            user: format!("user::1220{}", "f".repeat(64)),
            side: "BUY".into(),
            base_amount: "100".into(),
            quote_amount: "15.5".into(),
            quote_nonce: "n-1".into(),
            created_at_micros: 1_800_000_000_000_000,
            valid_until_micros: 1_800_000_120_000_000,
            ticket_id: String::new(),
            lp_fees: Vec::new(),
        }
    }

    #[test]
    fn the_gate_pins_the_mainnet_synchronizer_and_leaves_devnets_to_the_agent() {
        let mainnet = synchronizer_of(Network::Mainnet);
        assert_eq!(mainnet, Synchronizer::expected(tx_verifier::synchronizer::MAINNET_SYNCHRONIZER));
        assert_eq!(synchronizer_of(Network::Devnet), Synchronizer::CheckedByAgent);
    }

    #[test]
    fn a_quote_is_rebuilt_from_its_fields() {
        let record = quote_record();
        let party = record.party().unwrap();
        let rebuilt = recompute(&env_for(&record, &party), &parsed(&record, Intent::Quote(quote(&record)))).unwrap();
        let canonical = rebuilt.quote.unwrap();
        assert!(canonical.starts_with("msg_type=silvana.atomic-dvp.quote.v3\n"));
        assert!(canonical.contains("\nbase_amount=100.0\n"));
        assert!(rebuilt.op.is_none());
        let Subject::Quote(subject) = rebuilt.subject else { panic!("not a quote") };
        assert_eq!(subject.market_id, "CC-USDC");
    }

    #[test]
    fn quotes_for_another_lp_market_provider_or_pair_are_refused() {
        let record = quote_record();
        let party = record.party().unwrap();
        let env = env_for(&record, &party);
        let base = quote(&record);
        let cases = [
            proto::QuoteIntent { lp: format!("other::1220{}", "a".repeat(64)), ..base.clone() },
            proto::QuoteIntent { provider: format!("other::1220{}", "a".repeat(64)), ..base.clone() },
            proto::QuoteIntent { pair: "CC/USDC".into(), ..base.clone() },
            proto::QuoteIntent { quote_instr_id: "USDT".into(), ..base.clone() },
            proto::QuoteIntent { base_amount: "1e3".into(), ..base.clone() },
            proto::QuoteIntent { quote_amount: "-1".into(), ..base.clone() },
            proto::QuoteIntent { side: "HOLD".into(), ..base.clone() },
        ];
        for case in cases {
            let refusal = recompute(&env, &parsed(&record, Intent::Quote(case))).unwrap_err();
            assert_eq!(refusal.code, RefusalCode::Quote, "{}", refusal.reason);
        }
    }

    #[test]
    fn a_pay_fee_consent_needs_the_ledger_service_signature() {
        let mut record = quote_record();
        let server = test_keys::ed25519::signing_key(SERVICE);
        record.ledger_service_key = hex::encode(server.verifying_key().to_bytes());
        let party = record.party().unwrap();
        let env = env_for(&record, &party);
        let canonical = message_signing::canonical_pay_fee_authorization(
            party.as_str(),
            "session-1",
            "proposal-1",
            "processing",
            "[]",
        );
        let signed = message_signing::sign_canonical(&test_keys::seed32(SERVICE), &canonical);
        assert_eq!(signed.signing_scheme, SIGNING_SCHEME);
        let consent = proto::FeeConsentIntent {
            kind: "PayFeeAuthorization".into(),
            transaction_id: String::new(),
            session_id: "session-1".into(),
            proposal_id: "proposal-1".into(),
            fee_type: "processing".into(),
            fees_json: "[]".into(),
            server_signature: STANDARD.decode(&signed.signature_b64).unwrap(),
        };
        let rebuilt = recompute(
            &env,
            &parsed(&record, Intent::FeeConsent(FeeConsentKind::PayFee, consent.clone())),
        )
        .unwrap();
        assert_eq!(rebuilt.op.unwrap().message, bytes::canonical_message(&canonical));

        let forged = proto::FeeConsentIntent {
            server_signature: server.sign(b"other").to_bytes().to_vec(),
            ..consent.clone()
        };
        let refusal = recompute(&env, &parsed(&record, Intent::FeeConsent(FeeConsentKind::PayFee, forged))).unwrap_err();
        assert_eq!(refusal.code, RefusalCode::Content);
        let altered = proto::FeeConsentIntent {
            fees_json: "[{\"amount\":\"1\"}]".into(),
            ..consent
        };
        assert!(recompute(&env, &parsed(&record, Intent::FeeConsent(FeeConsentKind::PayFee, altered))).is_err());
    }

    #[test]
    fn a_root_signed_entry_is_taken_a_day_old_or_two_minutes_ahead_and_no_further() {
        let record = crate::local::sample::composite_record("window").unwrap();
        let party = record.party().unwrap();
        let env = env_for(&record, &party);
        let now = i64::try_from(env.now_secs()).unwrap();
        let key = record.current_agent_key().unwrap();
        let made = |at: i64| {
            let bytes = crate::local::sample::genesis_entry(&record, at).unwrap();
            control::decode_control_entry(&bytes, &key, env.scope()).unwrap()
        };
        let day = i64::try_from(ROOT_SIGNED_ENTRY_MAX_AGE_SECS).unwrap();
        let lead = i64::try_from(ENTRY_LEAD_SECS).unwrap();
        assert_eq!((day, lead), (86_400, 120));
        assert!(within_entry_window(&env, &made(now - day)).is_ok());
        assert!(within_entry_window(&env, &made(now - day - 1)).is_err());
        assert!(within_entry_window(&env, &made(now + lead)).is_ok());
        assert!(within_entry_window(&env, &made(now + lead + 1)).is_err());
    }

    #[test]
    fn a_transaction_s_fee_consent_needs_the_ledger_service_signature() {
        let mut record = quote_record();
        let server = test_keys::ed25519::signing_key(SERVICE);
        record.ledger_service_key = hex::encode(server.verifying_key().to_bytes());
        let party = record.party().unwrap();
        let env = env_for(&record, &party);
        let canonical = message_signing::canonical_tx_fees_authorization(party.as_str(), "tx-1", "[]");
        let signed = message_signing::sign_canonical(&test_keys::seed32(SERVICE), &canonical);
        let consent = proto::FeeConsentIntent {
            kind: "TxFeesAuthorization".into(),
            transaction_id: "tx-1".into(),
            fees_json: "[]".into(),
            server_signature: STANDARD.decode(&signed.signature_b64).unwrap(),
            ..Default::default()
        };
        let kind = FeeConsentKind::Transaction;
        let rebuilt = recompute(&env, &parsed(&record, Intent::FeeConsent(kind, consent.clone()))).unwrap();
        assert_eq!(rebuilt.op.unwrap().message, bytes::canonical_message(&canonical));

        let other_id = proto::FeeConsentIntent {
            transaction_id: "tx-2".into(),
            ..consent.clone()
        };
        let refusal = recompute(&env, &parsed(&record, Intent::FeeConsent(kind, other_id))).unwrap_err();
        assert_eq!(refusal.code, RefusalCode::Content);
        let unsigned = proto::FeeConsentIntent {
            server_signature: server.sign(b"other").to_bytes().to_vec(),
            ..consent
        };
        assert!(recompute(&env, &parsed(&record, Intent::FeeConsent(kind, unsigned))).is_err());
    }

    #[test]
    fn only_composite_onboarding_for_the_record_s_keys_is_signed() {
        let mut record = quote_record();
        record.state = crate::record::PartyState::Provisioning;
        let party = record.party().unwrap();
        let env = env_for(&record, &party);
        let roots = record.root_keys.current.public_keys().unwrap();
        let ops = record.op_keys.current.public_keys().unwrap();
        let fp = |keys: &[PartyPublicKey; 2]| keys.iter().map(PartyPublicKey::canton_fingerprint).collect::<Vec<_>>();
        let register = message_signing::canonical_register_composite_agent(
            "lp-1", Some("INVITE1"), None, Some("lp"), &fp(&roots), 2, &fp(&ops), 2, &[], 1,
        );
        assert!(recompute(&env, &parsed(&record, Intent::OnboardingRequest(register))).is_ok());
        let foreign = message_signing::canonical_register_composite_agent(
            "lp-1", Some("INVITE1"), None, Some("lp"), &fp(&roots), 2, &fp(&roots), 2, &[], 1,
        );
        assert!(recompute(&env, &parsed(&record, Intent::OnboardingRequest(foreign))).is_err());
        let submit = message_signing::canonical_submit_composite_onboarding(7, party.as_str(), 4);
        assert!(recompute(&env, &parsed(&record, Intent::OnboardingRequest(submit))).is_ok());
        let other = message_signing::canonical_submit_composite_onboarding(7, &format!("x::1220{}", "a".repeat(64)), 4);
        assert!(recompute(&env, &parsed(&record, Intent::OnboardingRequest(other))).is_err());
        let single = message_signing::canonical_register_agent("key", Some("INVITE1"));
        assert!(recompute(&env, &parsed(&record, Intent::OnboardingRequest(single))).is_err());
        let not_onboarding = message_signing::canonical_get_party_topology_state(party.as_str());
        assert!(recompute(&env, &parsed(&record, Intent::OnboardingRequest(not_onboarding))).is_err());
    }

    #[test]
    fn a_registration_names_the_records_hint_hosts_and_threshold() {
        use crate::record::{Host, Hosting};
        let mut record = quote_record();
        record.state = crate::record::PartyState::Provisioning;
        let party = record.party().unwrap();
        let hint = record.party_id.split_once("::").unwrap().0.to_owned();
        let roots = record.root_keys.current.public_keys().unwrap();
        let ops = record.op_keys.current.public_keys().unwrap();
        let fp = |keys: &[PartyPublicKey; 2]| keys.iter().map(PartyPublicKey::canton_fingerprint).collect::<Vec<_>>();
        let register = |record: &PartyRecord, hint: &str, extras: &[(String, String)], threshold: u32| {
            let canonical = message_signing::canonical_register_composite_agent(
                hint, Some("INVITE1"), None, Some("lp"), &fp(&roots), 2, &fp(&ops), 2, extras, threshold,
            );
            recompute(&env_for(record, &party), &parsed(record, Intent::OnboardingRequest(canonical)))
        };
        assert!(register(&record, &hint, &[], 1).is_ok(), "no hosts named yet: the hosting participant alone");
        assert!(register(&record, "other", &[], 1).is_err(), "another hint");
        assert!(register(&record, &hint, &[], 2).is_err(), "another threshold");
        let extra = ("PAR::extra::1220bbbb".to_string(), "confirmation".to_string());
        assert!(register(&record, &hint, std::slice::from_ref(&extra), 1).is_err(), "a host the record does not name");
        record.hosting = Hosting {
            hosts: vec![
                Host { participant_uid: "PAR::silvana::1220aaaa".into(), permission: 2, onboarding: false },
                Host { participant_uid: extra.0.clone(), permission: 2, onboarding: false },
            ],
            confirmation_threshold: 2,
        };
        assert!(register(&record, &hint, std::slice::from_ref(&extra), 2).is_ok());
        assert!(register(&record, &hint, &[], 2).is_err(), "leaves out a host the record names");
        let observing = (extra.0.clone(), "observation".to_string());
        assert!(register(&record, &hint, &[observing], 2).is_err(), "names the host with another permission");
        // A host named twice used to count twice, so an unlisted one could slip in beside it
        let unlisted = ("PAR::stranger::1220cccc".to_string(), "confirmation".to_string());
        assert!(register(&record, &hint, &[extra.clone(), extra.clone()], 2).is_err(), "a host named twice");
        assert!(register(&record, &hint, &[extra.clone(), unlisted], 2).is_err(), "an unlisted host beside a listed one");
        let mut twice = record.clone();
        twice.hosting.hosts.push(twice.hosting.hosts[1].clone());
        assert!(twice.check().is_err(), "a record naming a host twice");
    }

    #[test]
    fn onboarding_signs_its_hosting_transaction_under_the_roots() {
        use crate::local::sample;
        use crate::record::PartyState;
        use base64::Engine as _;
        let decode = |b64: String| base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        let mut record = sample::composite_record("lp-1").unwrap();
        record.hosting = sample::one_host();
        record.state = PartyState::Provisioning;
        record.ceremony_order = Some(CeremonyKind::Onboarding);
        let party = record.party().unwrap();
        let env = env_for(&record, &party);
        let roots = record.root_keys.current.public_keys().unwrap();
        let ops = record.op_keys.current.public_keys().unwrap();
        let txs = topology::fixtures::onboarding(&record.party_id, &roots, &ops, &sample::active_host(), 1);
        let hashes: Vec<Vec<u8>> = txs.iter().map(|tx| topology::topology_transaction_hash(tx).to_vec()).collect();
        let request = |transactions: Vec<Vec<u8>>, signed: &[u8]| {
            let (p384, mldsa65) = sample::root_signature(sample::ROOT_P384_SEED, sample::ROOT_MLDSA65_SEED, signed).unwrap();
            let mut request = parsed(
                &record,
                Intent::Topology(proto::TopologyIntent { transactions, ..Default::default() }),
            );
            request.root_signatures = vec![proto::RootSignature {
                hash: signed.to_vec(),
                p384_der: decode(p384),
                mldsa65: decode(mldsa65),
            }];
            request
        };
        let hosting = hashes.last().unwrap();
        let op = recompute(&env, &request(txs.clone(), hosting)).unwrap().op.unwrap();
        assert_eq!(&op.message, hosting);
        assert_eq!(op.slot, OpSlot::Current);

        let namespace = hashes.get(2).unwrap();
        let refusal = recompute(&env, &request(txs.clone(), namespace)).unwrap_err();
        assert_eq!(refusal.code, RefusalCode::Ceremony, "the roots signed another transaction");
        let three = txs.get(..3).unwrap().to_vec();
        assert_eq!(recompute(&env, &request(three, hosting)).unwrap_err().code, RefusalCode::Ceremony);
    }

    #[test]
    fn ceremony_intents_need_an_order_and_root_signatures() {
        let record = quote_record();
        let party = record.party().unwrap();
        let env = env_for(&record, &party);
        let bytes = b"scheme=silvana.agent.control.v1\nseq=1\n".to_vec();
        let refusal = recompute(&env, &parsed(&record, Intent::ControlGenesis(bytes.clone()))).unwrap_err();
        assert_eq!(refusal.code, RefusalCode::Ceremony);
        let mut ordered = record.clone();
        ordered.ceremony_order = Some(CeremonyKind::OpRotation);
        let env = env_for(&ordered, &party);
        let refusal = recompute(&env, &parsed(&ordered, Intent::ControlGenesis(bytes))).unwrap_err();
        assert_eq!(refusal.code, RefusalCode::Ceremony);
    }

    #[test]
    fn an_owner_keys_ceremony_takes_no_signature_of_the_operational_pair() {
        let (record, _) = crate::local::sample::owner_keys("lp-1", &["alice"]).unwrap();
        let party = record.party().unwrap();
        let env = env_for(&record, &party);
        let topology = proto::TopologyIntent { transactions: vec![vec![1]], ..Default::default() };
        for intent in [
            Intent::ControlGenesis(vec![1]),
            Intent::RotationEntry(vec![1]),
            Intent::Topology(topology),
        ] {
            let refusal = recompute(&env, &parsed(&record, intent)).unwrap_err();
            assert_eq!(refusal.code, RefusalCode::Ceremony, "{refusal:?}");
            assert!(refusal.reason.contains("owner_keys does not take this intent"), "{refusal:?}");
        }
    }
}
