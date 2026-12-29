//! Payments out of a party as its owner orders them: captured transfers through the whole gate.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use agent_control::policy::{Allowlist, LimitItem, PolicyInstrument, Unlisted};
use agent_control::{Amount, InstrumentId, InstrumentRef, Network, PartyId};
use anyhow::Result;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::*;
use orderbook_proto::ledger::prepare_transaction_request::Params;
use orderbook_proto::ledger::{ControllerCommand, PrepareTransactionRequest, TransferCip56Params};
use orderbook_proto::signer::{self as proto, sign_request};
use prost::Message as _;
use signing_gate::gate::{
    Approval, ApprovalSource, Caller, Claim, Gate, GateStore, OrderClaim, RecordCaller, Reserved, Timeouts, Trace,
};
use signing_gate::local::{FixedClock, LocalKeys, MemoryStore, sample};
use signing_gate::order::{OrderedAsset, PaymentOrder};
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::policy::{Usage, UsageSnapshot};
use signing_gate::record::{PartyRecord, PartyState, PolicyMode};
use signing_gate::refusal::{Refusal, RefusalCode};
use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2;
use tx_verifier::facts::{FlowKind, REASON_META_KEY, TxFacts, extract_facts};
use v2::interactive::PreparedTransaction;
use v2::interactive::daml_transaction::node::VersionedNode;
use v2::interactive::transaction::v1::node::NodeType;
use v2::value::Sum;

const MODES: [PolicyMode; 2] = [PolicyMode::Observe, PolicyMode::Enforce];
const SECOND: i64 = 1_000_000;
/// A captured CC transfer and a captured token transfer, both to somebody else.
const TRANSFERS: [(&str, &str); 2] = [("transfer_cc", "transfer_cc-2"), ("transfer_cip56", "transfer_cip56-2")];

/// The text of the captured offers.
const OFFER_TEXT: &str = "e2e";

/// Approves whatever it is asked and counts the questions.
#[derive(Default)]
struct Asked(AtomicU32);

impl ApprovalSource for Asked {
    async fn approval(&self, _: &PartyId, _: [u8; 16], _: [u8; 48], _: &Refusal) -> Result<Approval> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Ok(Approval::Approved)
    }
}

/// A store in memory that notes each use of an order, and fails it while it is told to.
#[derive(Default)]
struct Store {
    memory: MemoryStore,
    claims: AtomicU32,
    down: AtomicBool,
}

impl GateStore for Store {
    async fn party_record(&self, network: Network, party: &PartyId) -> Result<Option<PartyRecord>> {
        self.memory.party_record(network, party).await
    }

    async fn claim(&self, party: &PartyId, id: [u8; 16], body: [u8; 48], now: i64) -> Result<Claim> {
        self.memory.claim(party, id, body, now).await
    }

    async fn unclaim(&self, party: &PartyId, id: [u8; 16]) -> Result<()> {
        self.memory.unclaim(party, id).await
    }

    async fn finish(&self, party: &PartyId, id: [u8; 16], response: &[u8]) -> Result<()> {
        self.memory.finish(party, id, response).await
    }

    async fn usage(&self, party: &PartyId, now: i64) -> Result<(UsageSnapshot, u64)> {
        self.memory.usage(party, now).await
    }

    async fn reserve(&self, party: &PartyId, id: [u8; 16], version: u64, usage: &Usage, now: i64) -> Result<Reserved> {
        self.memory.reserve(party, id, version, usage, now).await
    }

    async fn release(&self, party: &PartyId, id: [u8; 16], usage: &Usage, at: i64) -> Result<()> {
        self.memory.release(party, id, usage, at).await
    }

    async fn claim_order(&self, party: &PartyId, order: [u8; 16], hash: &[u8], now: i64) -> Result<OrderClaim> {
        self.claims.fetch_add(1, Ordering::SeqCst);
        let (usage, _) = self.memory.usage(party, now).await?;
        assert_ne!(usage, UsageSnapshot::default(), "the usage is reserved before the order is used");
        anyhow::ensure!(!self.down.load(Ordering::SeqCst), "the store is down");
        self.memory.claim_order(party, order, hash, now).await
    }

    async fn signed_transaction(&self, party: &PartyId, transaction_id: &str, now: i64) -> Result<()> {
        self.memory.signed_transaction(party, transaction_id, now).await
    }

    async fn transaction_signed_at(&self, party: &PartyId, transaction_id: &str) -> Result<Option<i64>> {
        self.memory.transaction_signed_at(party, transaction_id).await
    }

    async fn put_ceremony(&self, party: &PartyId, sha256: &str, json: &[u8], now: i64) -> Result<()> {
        self.memory.put_ceremony(party, sha256, json, now).await
    }
}

/// A captured transfer moved onto a sample party, and the order that is exactly it.
struct Payment {
    tx: Tx,
    order: PaymentOrder,
    /// Five seconds after the transaction was prepared.
    now: i64,
}

fn moved(kind: &str, id: &str) -> Tx {
    onto_sample(Tx::captured(kind, id))
}

fn onto_sample(tx: Tx) -> Tx {
    let (hint, _) = tx.party.split_once("::").unwrap();
    let party = format!("{hint}::{}", sample::namespace().unwrap());
    tx.moved(&party, &[])
}

fn facts(tx: &Tx) -> TxFacts {
    extract_facts(&tx.prepared, &tx.party).unwrap()
}

/// The prepare request of `tx`, directed by `command` or by nobody.
fn direct(tx: &Tx, command: Option<ControllerCommand>) -> Vec<u8> {
    let mut own = PrepareTransactionRequest::decode(tx.request.as_slice()).unwrap();
    own.controller_command = command;
    own.encode_to_vec()
}

fn payment(kind: &str, id: &str) -> Payment {
    paying(kind, moved(kind, id))
}

/// `tx`, a transfer of this kind, and the order that is exactly it.
fn paying(kind: &str, tx: Tx) -> Payment {
    let facts = facts(&tx);
    let [flow] = facts.outflows.as_slice() else {
        panic!("{}: {:?}", tx.id, facts.outflows)
    };
    let asset = match kind {
        "transfer_cc" => OrderedAsset::Cc,
        _ => OrderedAsset::Token(InstrumentRef {
            admin: PartyId::parse(&flow.instrument_admin).unwrap(),
            id: InstrumentId::parse(&flow.instrument_id).unwrap(),
        }),
    };
    let now = facts.prepared_at_micros.unwrap() + 5 * SECOND;
    let order = PaymentOrder {
        id: [1; 16],
        signer_sha256: sample::owner_key("alice"),
        receiver: PartyId::parse(&flow.to).unwrap(),
        asset,
        amount: Amount::from_decimal(flow.amount).unwrap(),
        text: None,
        until_unix: now.div_euclid(SECOND) + 600,
    };
    Payment { tx, order, now }
}

/// `tx`, a token transfer, with a request of its own that names these values.
fn requested(mut tx: Tx, edit: impl FnOnce(&mut TransferCip56Params)) -> Tx {
    let mut own = PrepareTransactionRequest::decode(tx.request.as_slice()).unwrap();
    let Some(Params::TransferCip56(params)) = &mut own.params else {
        panic!("{}: {own:?}", tx.id)
    };
    edit(params);
    tx.request = own.encode_to_vec();
    tx
}

/// The token transfer `fixture_id` to a receiver without a preapproval, moved onto a sample party. Its record holds
/// no request: that of another transfer stands in, with the values of this one.
fn offered(fixture_id: &str) -> Tx {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../tx-verifier/tests/fixtures/offers/transfer_offers.jsonl");
    let lines = std::fs::read_to_string(path).unwrap();
    let mut lines = lines.lines().map(|line| serde_json::from_str::<serde_json::Value>(line).unwrap());
    let line = lines.find(|line| line["fixture_id"] == fixture_id).unwrap();
    let text = |value: &serde_json::Value| value.as_str().unwrap().to_owned();
    let terms = &line["expectation"]["TransferCip56"];
    let server_hash_b64 = text(&line["prepared_transaction_hash"]);
    let tx = Tx {
        id: fixture_id.to_owned(),
        party: text(&terms["sender_party"]),
        scheme: text(&line["hashing_scheme_version"]),
        prepared: STANDARD.decode(text(&line["prepared_transaction"])).unwrap(),
        expectation: line["expectation"].clone(),
        hash: STANDARD.decode(&server_hash_b64).unwrap().try_into().unwrap(),
        server_hash_b64,
        ..Tx::captured("transfer_cip56", "transfer_cip56-2")
    };
    onto_sample(requested(tx, |params| {
        params.instrument_id = text(&terms["instrument_id"]);
        params.instrument_admin = text(&terms["instrument_admin"]);
        params.receiver_party = text(&terms["receiver_party"]);
        params.amount = text(&terms["amount"]);
        params.reference = Some(OFFER_TEXT.to_owned());
    }))
}

/// The field `name` of a record.
fn field<'a>(value: &'a mut v2::Value, name: &str) -> Option<&'a mut v2::Value> {
    let Some(Sum::Record(record)) = &mut value.sum else { return None };
    record.fields.iter_mut().find(|field| field.label == name)?.value.as_mut()
}

/// `tx`, a direct token transfer without a text, with `memo` as the text of its request and of its transfer, which
/// the transaction holds twice.
fn with_memo(tx: Tx, memo: &str) -> Tx {
    let mut tx = requested(tx, |params| params.reference = Some(memo.to_owned()));
    let mut prepared = PreparedTransaction::decode(tx.prepared.as_slice()).unwrap();
    let mut written = 0;
    for node in &mut prepared.transaction.as_mut().unwrap().nodes {
        let Some(VersionedNode::V1(node)) = &mut node.versioned_node else { continue };
        let Some(NodeType::Exercise(exercise)) = &mut node.node_type else { continue };
        let transfer = exercise.chosen_value.as_mut().and_then(|chosen| field(chosen, "transfer"));
        let Some(values) = transfer.and_then(|transfer| field(field(transfer, "meta")?, "values")) else { continue };
        let Some(Sum::TextMap(values)) = &mut values.sum else { panic!("{values:?}") };
        let reason = values.entries.iter_mut().find(|entry| entry.key == REASON_META_KEY).unwrap();
        reason.value = Some(v2::Value { sum: Some(Sum::Text(memo.to_owned())) });
        written += 1;
    }
    assert_eq!(written, 2, "{}", tx.id);
    tx.prepared = prepared.encode_to_vec();
    let tx = tx.rehashed();
    assert_eq!(facts(&tx).memos, [memo]);
    tx
}

/// The LP of `tx` in `mode`, whose roots confirmed the key of alice.
fn owned(tx: &Tx, mode: PolicyMode) -> PartyRecord {
    let (hint, _) = tx.party.split_once("::").unwrap();
    let mut record = sample::with_owner_keys(&trading_party(hint, &[]), &["alice"]).unwrap();
    record.policy_mode = mode;
    record
}

struct Bench {
    rt: tokio::runtime::Runtime,
    gate: Gate<LocalKeys, Store, RecordCaller, Asked, FixedClock>,
    record: PartyRecord,
    now: i64,
}

impl Bench {
    fn new(record: &PartyRecord, now: i64) -> Self {
        let store = Store::default();
        store.memory.put_record(record.clone()).unwrap();
        Self {
            rt: runtime(),
            gate: Gate {
                keys: sample::keys().unwrap(),
                store,
                auth: RecordCaller,
                approvals: Asked::default(),
                clock: FixedClock(now),
                timeouts: Timeouts::default(),
                thresholds: TicketThresholds::default(),
            },
            record: record.clone(),
            now,
        }
    }

    fn call(&self, id: u8, intent: sign_request::Intent, order: Option<&PaymentOrder>) -> (proto::SignResponse, Trace) {
        let caller = Caller { principal: CALLER.into(), instance: None };
        let body = request(&self.record, id, intent).encode_to_vec();
        self.rt.block_on(self.gate.sign_ordered(&caller, &body, order))
    }

    /// `tx` with its fee consent; the refusal, or nothing once both signatures hold.
    fn sign(&self, id: u8, tx: &Tx, order: Option<&PaymentOrder>) -> (Option<RefusalCode>, Trace) {
        let (response, trace) = self.call(id, tx.intent(&format!("tx-{id}"), true), order);
        let code = refused(&response).map(|code| RefusalCode::from_u32(code).unwrap());
        if code.is_none() {
            let signed = signed(&response);
            assert_signed_by(&op_keys(&self.record), &tx.hash, &signed.p384_der, &signed.mldsa65);
        }
        (code, trace)
    }

    fn usage(&self) -> UsageSnapshot {
        self.rt.block_on(self.gate.store.usage(&self.record.party().unwrap(), self.now)).unwrap().0
    }

    fn claims(&self) -> u32 {
        self.gate.store.claims.load(Ordering::SeqCst)
    }

    fn asked(&self) -> u32 {
        self.gate.approvals.0.load(Ordering::SeqCst)
    }
}

/// What a fresh gate answers to one call.
fn judged(record: &PartyRecord, now: i64, tx: &Tx, order: Option<&PaymentOrder>) -> (Option<RefusalCode>, Trace) {
    let bench = Bench::new(record, now);
    let (code, trace) = bench.sign(1, tx, order);
    if code.is_some() {
        assert_eq!(bench.usage(), UsageSnapshot::default(), "a refusal leaves no usage");
        assert_eq!((bench.claims(), bench.asked()), (0, 0), "nor a used order, and nobody is asked");
    }
    (code, trace)
}

#[test]
fn a_payment_is_signed_with_its_order_alone() {
    type Edit = fn(&mut agent_control::Rules);
    let edits: [(&str, Edit); 3] = [
        ("the sample rules", |_| {}),
        ("rules that take undirected transfers", |rules| rules.transfers.directed_only = false),
        ("rules without any limit", |rules| {
            rules.transfers.directed_only = false;
            rules.fees.cc_per_consent = None;
            rules.fees.cc_per_day = None;
        }),
    ];
    for (kind, id) in TRANSFERS {
        let payment = payment(kind, id);
        for mode in MODES {
            for (what, edit) in edits {
                let mut record = owned(&payment.tx, mode);
                with_rules(&mut record, edit);
                let (code, trace) = judged(&record, payment.now, &payment.tx, None);
                assert_eq!(code, Some(RefusalCode::Policy), "{id}, {mode:?}, {what}: {trace:?}");
                assert!(trace.refusal.unwrap().reason.contains("without an order"));

                let bench = Bench::new(&record, payment.now);
                let (code, trace) = bench.sign(1, &payment.tx, Some(&payment.order));
                assert_eq!((code, &trace.observed), (None, &None), "{id}, {mode:?}, {what}: {trace:?}");
                assert!(trace.ordered && !trace.approved);
                assert_eq!((bench.claims(), bench.asked()), (1, 0));
            }
        }
    }
}

/// A receiver without a preapproval for the token gets an offer, which is a payment like any other.
#[test]
fn an_ordered_token_transfer_may_be_an_offer() {
    let mut payment = paying("transfer_cip56", offered("transfer_offer-registry"));
    payment.order.text = Some(OFFER_TEXT.to_owned());
    let flows = facts(&payment.tx).outflows;
    assert!(matches!(flows.as_slice(), [flow] if flow.kind == FlowKind::PendingTransfer), "{flows:?}");
    let mut more = payment.order.clone();
    more.amount = Amount::from_decimal(more.amount.as_decimal() + Amount::parse("0.0000000001").unwrap().as_decimal()).unwrap();
    let refused = Some(RefusalCode::Policy);
    for mode in MODES {
        let record = owned(&payment.tx, mode);
        for (what, order, code) in [
            ("its order", Some(&payment.order), None),
            ("no order", None, refused),
            ("an order of another amount", Some(&more), refused),
        ] {
            let (answer, trace) = judged(&record, payment.now, &payment.tx, order);
            assert_eq!((answer, trace.ordered), (code, code.is_none()), "{mode:?}, {what}: {trace:?}");
        }
    }
}

#[test]
fn a_fee_above_its_cap_makes_no_payment_a_fee() {
    let payment = payment("transfer_cc", "transfer_cc-2");
    for mode in MODES {
        let mut record = owned(&payment.tx, mode);
        with_rules(&mut record, |rules| {
            rules.transfers.directed_only = false;
            rules.fees.cc_per_consent = Some(Amount::parse("0.0000000001").unwrap());
        });
        let (code, _) = judged(&record, payment.now, &payment.tx, None);
        assert_eq!(code, Some(RefusalCode::Policy), "{mode:?}: a payment without an order");
        let (code, trace) = judged(&record, payment.now, &payment.tx, Some(&payment.order));
        assert_eq!(code, Some(RefusalCode::Cap), "{mode:?}: {trace:?}");
    }
}

#[test]
fn an_order_signs_exactly_its_payment() {
    type Edit = Box<dyn Fn(&mut PaymentOrder)>;
    let step = Amount::parse("0.0000000001").unwrap().as_decimal();
    let edits = |other_asset: OrderedAsset| -> Vec<(&'static str, Edit)> {
        vec![
            ("another receiver", Box::new(|o| o.receiver = PartyId::parse(&format!("eve::1220{}", "e".repeat(64))).unwrap())),
            ("one step more", Box::new(move |o| o.amount = Amount::from_decimal(o.amount.as_decimal() + step).unwrap())),
            ("one step less", Box::new(move |o| o.amount = Amount::from_decimal(o.amount.as_decimal() - step).unwrap())),
            ("nothing", Box::new(|o| o.amount = Amount::ZERO)),
            ("another instrument", Box::new(move |o| o.asset = other_asset.clone())),
            ("another text", Box::new(|o| o.text = Some("invoice 7".into()))),
            ("an empty text", Box::new(|o| o.text = Some(String::new()))),
        ]
    };
    for (kind, id) in TRANSFERS {
        let payment = payment(kind, id);
        let token = |admin: &PartyId, name: &str| {
            OrderedAsset::Token(InstrumentRef { admin: admin.clone(), id: InstrumentId::parse(name).unwrap() })
        };
        let mut others = Vec::new();
        match &payment.order.asset {
            OrderedAsset::Cc => {
                let dso = PartyId::parse(&owned(&payment.tx, PolicyMode::Enforce).cc.admin).unwrap();
                others.push(token(&dso, "Amulet"));
            }
            OrderedAsset::Token(ordered) => {
                others.push(OrderedAsset::Cc);
                others.push(token(&ordered.admin, "OTHER"));
                others.push(token(&payment.order.receiver, ordered.id.as_str()));
            }
        }
        for mode in MODES {
            let record = owned(&payment.tx, mode);
            assert_eq!(judged(&record, payment.now, &payment.tx, Some(&payment.order)).0, None, "{id}");
            for (what, edit) in others.iter().flat_map(|asset| edits(asset.clone())) {
                let mut other = payment.order.clone();
                edit(&mut other);
                let (code, trace) = judged(&record, payment.now, &payment.tx, Some(&other));
                assert_eq!(code, Some(RefusalCode::Policy), "{id}, {mode:?}, {what}: {trace:?}");
            }
        }
    }
}

#[test]
fn the_text_of_an_order_is_the_transfer_s() {
    // Captured as a controller's command: here the owner's own transfer, with a command id of the cli.
    let mut named = payment("transfer_cc", "transfer_cc-1");
    named.tx.request = direct(&named.tx, None);
    let command = facts(&named.tx).command_id;
    named.tx = named.tx.swapped(&[(&command, &command.replacen("ctl-", "cli-", 1))]).rehashed();
    let unnamed = payment("transfer_cc", "transfer_cc-2");
    let token = payment("transfer_cip56", "transfer_cip56-2");
    let written = facts(&named.tx).memos;
    let [text] = written.as_slice() else { panic!("{written:?}") };
    assert_eq!(facts(&unnamed.tx).memos, ["cc-transfer"], "the ledger service's own word");
    assert!(facts(&token.tx).memos.is_empty());
    let refused = Some(RefusalCode::Policy);
    for (payment, ordered, code) in [
        (&named, Some(text.as_str()), None),
        (&named, None, refused),
        (&named, Some("cc-transfer"), refused),
        (&unnamed, None, None),
        (&unnamed, Some("cc-transfer"), None),
        (&unnamed, Some(text.as_str()), refused),
        (&token, None, None),
        (&token, Some("cc-transfer"), refused),
    ] {
        let mut order = payment.order.clone();
        order.text = ordered.map(str::to_owned);
        for mode in MODES {
            let (answer, trace) = judged(&owned(&payment.tx, mode), payment.now, &payment.tx, Some(&order));
            assert_eq!(answer, code, "{}, {ordered:?}: {trace:?}", payment.tx.id);
        }
    }
}

#[test]
fn an_order_is_signed_only_in_its_time() {
    for (kind, id) in TRANSFERS {
        let payment = payment(kind, id);
        let record = owned(&payment.tx, PolicyMode::Enforce);
        let prepared = facts(&payment.tx).prepared_at_micros.unwrap();
        let answer = |now: i64, left: i64| {
            let now = now.div_euclid(SECOND) * SECOND;
            let mut order = payment.order.clone();
            order.until_unix = now.div_euclid(SECOND) + left;
            judged(&record, now, &payment.tx, Some(&order)).0
        };
        for (left, signs) in [(600, true), (1, true), (900, true), (0, false), (-1, false), (901, false), (960, false)] {
            assert_eq!(answer(payment.now, left).is_none(), signs, "{id}: {left} s left");
        }
        for (after, signs) in [(599, true), (602, false), (-119, true), (-122, false)] {
            assert_eq!(answer(prepared + after * SECOND, 300).is_none(), signs, "{id}: {after} s after its preparation");
        }
    }
}

#[test]
fn only_a_key_the_roots_confirmed_orders() {
    let payment = payment("transfer_cc", "transfer_cc-2");
    let confirmed = owned(&payment.tx, PolicyMode::Observe);
    let mut elsewhere = confirmed.clone();
    elsewhere.owner_keys = sample::with_owner_keys(&composite("lp-other"), &["alice"]).unwrap().owner_keys;
    let mut never = confirmed.clone();
    never.owner_keys = None;
    let mut by_mallory = payment.order.clone();
    by_mallory.signer_sha256 = sample::owner_key("mallory");
    let start = u64::try_from(payment.now.div_euclid(SECOND)).unwrap() - 5;
    let session = || sign_request::Intent::SessionCert(proto::Canonical {
        bytes: session_cert(&confirmed, start, 3600),
    });
    for (what, record, order, signs) in [
        ("a confirmed key", &confirmed, &payment.order, true),
        ("a key the statement does not list", &confirmed, &by_mallory, false),
        ("the statement of another LP", &elsewhere, &payment.order, false),
        ("no statement", &never, &payment.order, false),
    ] {
        let expected = (!signs).then_some(RefusalCode::Policy);
        assert_eq!(judged(record, payment.now, &payment.tx, Some(order)).0, expected, "{what}");
        let bench = Bench::new(record, payment.now);
        let (response, trace) = bench.call(2, session(), Some(order));
        assert_eq!(refused(&response), expected.map(RefusalCode::as_u32), "{what}, a session certificate: {trace:?}");
        assert!(!trace.ordered && bench.claims() == 0, "a session certificate uses no order");
        assert!(refused(&bench.call(3, session(), None).0).is_none(), "{what}: without an order as ever");
    }
}

#[test]
fn an_order_signs_one_transaction() {
    for (kind, id) in TRANSFERS {
        let payment = payment(kind, id);
        // The same payment prepared a second time: another command id, so another hash.
        let command = facts(&payment.tx).command_id;
        let mut second_id = command.clone();
        let last = second_id.pop().unwrap();
        second_id.push(if last == '0' { '1' } else { '0' });
        let second = payment.tx.swapped(&[(&command, &second_id)]).rehashed();
        assert_ne!(second.hash, payment.tx.hash);
        assert_eq!(facts(&second).outflows, facts(&payment.tx).outflows);
        for mode in MODES {
            let bench = Bench::new(&owned(&payment.tx, mode), payment.now);
            assert_eq!(bench.sign(1, &payment.tx, Some(&payment.order)).0, None);
            let used = bench.usage();
            let (code, trace) = bench.sign(2, &second, Some(&payment.order));
            assert_eq!(code, Some(RefusalCode::Replay), "{id}: {trace:?}");
            assert_eq!(bench.usage(), used, "the usage reserved for the second one is back");
            let mut next = payment.order.clone();
            next.id = [2; 16];
            assert_eq!(bench.sign(3, &second, Some(&next)).0, None, "{id}: with an order of its own");
            assert_eq!(bench.sign(4, &payment.tx, Some(&payment.order)).0, None, "{id}: the same transaction again");
        }
    }
}

#[test]
fn an_order_that_cannot_be_marked_signs_nothing() {
    let payment = payment("transfer_cc", "transfer_cc-2");
    let bench = Bench::new(&owned(&payment.tx, PolicyMode::Enforce), payment.now);
    bench.gate.store.down.store(true, Ordering::SeqCst);
    let (code, trace) = bench.sign(1, &payment.tx, Some(&payment.order));
    assert_eq!((code, bench.claims()), (Some(RefusalCode::Unavailable), 1), "{trace:?}");
    assert_eq!(bench.usage(), UsageSnapshot::default(), "the usage reserved is back");
    bench.gate.store.down.store(false, Ordering::SeqCst);
    assert_eq!(bench.sign(1, &payment.tx, Some(&payment.order)).0, None, "the same call once the store answers");
}

#[test]
fn an_ordered_payment_keeps_the_record_s_limits_in_every_mode() {
    let payment = payment("transfer_cc", "transfer_cc-2");
    let amount = payment.order.amount;
    let below = Amount::from_decimal(amount.as_decimal() - Amount::parse("0.0000000001").unwrap().as_decimal()).unwrap();
    let receiver = payment.order.receiver.clone();
    let package = agent_control::PackageId::parse(&"02".repeat(32)).unwrap();
    let list = |party: PartyId| Allowlist { any: false, items: vec![party] };
    let cap = |amount: Amount| vec![LimitItem { instrument: PolicyInstrument::Cc, amount }];
    type Edit<'a> = Box<dyn Fn(&mut agent_control::Rules) + 'a>;
    let edits: Vec<(&str, Edit<'_>, Option<RefusalCode>)> = vec![
        ("a transfer at its cap", Box::new(|r| r.transfers.per_transfer.items = cap(amount)), None),
        ("a transfer above its cap", Box::new(|r| r.transfers.per_transfer.items = cap(below)), Some(RefusalCode::Cap)),
        ("a day at its cap", Box::new(|r| r.transfers.per_day.items = cap(amount)), None),
        ("a day above its cap", Box::new(|r| r.transfers.per_day.items = cap(below)), Some(RefusalCode::Cap)),
        ("no cap for CC", Box::new(|r| r.transfers.per_transfer.unlisted = Unlisted::Deny), Some(RefusalCode::Policy)),
        ("a listed receiver", Box::new(|r| r.transfers.recipients = list(receiver.clone())), None),
        (
            "a receiver not listed",
            Box::new(|r| r.transfers.recipients = list(PartyId::parse(&format!("eve::1220{}", "e".repeat(64))).unwrap())),
            Some(RefusalCode::Policy),
        ),
        ("transfers switched off", Box::new(|r| r.transfers.enabled = false), Some(RefusalCode::Policy)),
        ("a package not listed", Box::new(|r| r.packages = Allowlist { any: false, items: vec![package] }), Some(RefusalCode::Policy)),
        ("a pause", Box::new(|r| r.paused = true), Some(RefusalCode::Paused)),
    ];
    for mode in MODES {
        for (what, edit, expected) in &edits {
            let mut record = owned(&payment.tx, mode);
            with_rules(&mut record, edit);
            let (code, trace) = judged(&record, payment.now, &payment.tx, Some(&payment.order));
            assert_eq!(code, *expected, "{mode:?}, {what}: {trace:?}");
        }
        let mut record = owned(&payment.tx, mode);
        record.paused = true;
        assert_eq!(judged(&record, payment.now, &payment.tx, Some(&payment.order)).0, Some(RefusalCode::Paused));
    }
}

#[test]
fn an_ordered_payment_is_signed_while_its_party_operates_or_retires() {
    let refused = Some(RefusalCode::PartyState);
    for (kind, id) in TRANSFERS {
        let payment = payment(kind, id);
        for (mode, (state, code)) in MODES.into_iter().flat_map(|mode| {
            [
                (PartyState::Provisioning, refused),
                (PartyState::Active, None),
                (PartyState::Retiring, None),
                (PartyState::Retired, refused),
            ]
            .map(|case| (mode, case))
        }) {
            let mut record = owned(&payment.tx, mode);
            record.state = state;
            let (answer, trace) = judged(&record, payment.now, &payment.tx, Some(&payment.order));
            assert_eq!(answer, code, "{id}, {mode:?}, {state:?}: {trace:?}");
        }
    }
}

#[test]
fn everything_else_is_signed_without_an_order_and_never_with_one() {
    for (kind, id) in [
        ("prepay_traffic", "prepay_traffic-1"),
        ("request_preapproval", "request_preapproval-1"),
        ("split_cc", "split_cc-1"),
        ("propose_dvp", "propose_dvp-1"),
        ("accept_dvp", "accept_dvp-1"),
    ] {
        let tx = moved(kind, id);
        let now = facts(&tx).prepared_at_micros.unwrap() + 5 * SECOND;
        let (hint, _) = tx.party.split_once("::").unwrap();
        let mut record = sample::with_owner_keys(&trading_party(hint, &[&tx]), &["alice"]).unwrap();
        let mut order = payment("transfer_cc", "transfer_cc-2").order;
        order.until_unix = now.div_euclid(SECOND) + 600;
        for mode in MODES {
            record.policy_mode = mode;
            let (code, trace) = judged(&record, now, &tx, None);
            assert_eq!((code, &trace.observed), (None, &None), "{id}, {mode:?}: {trace:?}");
            assert!(!trace.ordered);
            assert_eq!(judged(&record, now, &tx, Some(&order)).0, Some(RefusalCode::Policy), "{id}, {mode:?}");
        }
    }
}

/// A token transfer that buys traffic goes to the pinned party, which the agent pays by itself.
#[test]
fn a_token_traffic_purchase_is_signed_without_an_order() {
    let tx = with_memo(moved("transfer_cip56", "transfer_cip56-2"), "agent-traffic:p-1");
    let payment = paying("transfer_cip56", tx);
    let receiver = payment.order.receiver.as_str().to_owned();
    let other = format!("eve::1220{}", "e".repeat(64));
    for mode in MODES {
        for (pin, code) in [
            (Some(receiver.clone()), None),
            (Some(other.clone()), Some(RefusalCode::Content)),
            (None, Some(RefusalCode::Content)),
        ] {
            let mut record = owned(&payment.tx, mode);
            record.platform.traffic_fee = pin.clone();
            let (answer, trace) = judged(&record, payment.now, &payment.tx, None);
            assert_eq!((answer, &trace.observed), (code, &None), "{mode:?}, {pin:?}: {trace:?}");
            assert!(!trace.ordered);
        }
    }
}

#[test]
fn a_payment_to_the_platform_is_a_fee_without_an_order() {
    let payment = payment("transfer_cc", "transfer_cc-2");
    for mode in MODES {
        let mut record = owned(&payment.tx, mode);
        record.platform.fee = Some(payment.order.receiver.as_str().to_owned());
        let (code, trace) = judged(&record, payment.now, &payment.tx, None);
        assert_eq!((code, &trace.observed), (None, &None), "{mode:?}: {trace:?}");
        let (code, trace) = judged(&record, payment.now, &payment.tx, Some(&payment.order));
        assert_eq!((code, trace.ordered), (None, true), "{mode:?}: the owner may order one too");
    }
}

#[test]
fn a_directed_transfer_is_never_signed_here() {
    let captured = payment("transfer_cc", "transfer_cc-1");
    let own = PrepareTransactionRequest::decode(captured.tx.request.as_slice()).unwrap();
    assert!(own.controller_command.is_some(), "a controller directed this one");
    let mut directed = vec![captured];
    directed.extend(TRANSFERS.map(|(kind, id)| payment(kind, id)));
    for payment in &mut directed {
        payment.tx.request = direct(&payment.tx, own.controller_command.clone());
        for (mode, order) in MODES.into_iter().flat_map(|mode| [(mode, None), (mode, Some(&payment.order))]) {
            let (code, trace) = judged(&owned(&payment.tx, mode), payment.now, &payment.tx, order);
            assert_eq!(code, Some(RefusalCode::Content), "{}: {trace:?}", payment.tx.id);
            assert!(trace.refusal.unwrap().reason.contains("directed command"));
        }
    }
}
