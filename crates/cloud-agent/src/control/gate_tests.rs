//! The signer's gate on the agent's own token transfers, in the shapes the SDK prepares.

use agent_control::{Amount, InstrumentId, InstrumentRef, PartyId};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use orderbook_proto::ledger::prepare_transaction_request::Params;
use orderbook_proto::ledger::{PrepareTransactionRequest, TransactionOperation, TransferCip56Params};
use orderbook_proto::signer::{self as proto, sign_request, transaction_intent};
use prost::Message as _;
use signing_gate::gate::{Caller, Gate, NoApprovals, RecordCaller, Timeouts, Trace};
use signing_gate::local::{FixedClock, MemoryStore, sample};
use signing_gate::order::{OrderedAsset, PaymentOrder};
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::policy::{PolicyInput, UsageSnapshot, Verdict, decide, decide_ordered};
use signing_gate::recompute::{Env, Recomputed, Subject, TransactionSubject, recompute};
use signing_gate::record::{PartyRecord, PolicyMode};
use signing_gate::refusal::RefusalCode;
use signing_gate::request::parse_sign_request;
use tx_verifier::OperationExpectation;
use tx_verifier::facts::{FlowKind, ValueFlow};

use super::commands::tests::fixture::{self, Shape};

const NOW: i64 = 1_800_000_000_000_000;
const SCHEME: &str = "HASHING_SCHEME_VERSION_V2";
const TOKEN: &str = "USDCx";
const MODES: [PolicyMode; 2] = [PolicyMode::Observe, PolicyMode::Enforce];

fn ledger_seed() -> [u8; 32] {
    test_keys::seed32("cloud_agent.gate_tests.ledger_service")
}

/// The sample LP with this test's ledger service, in `mode`.
fn record(mode: PolicyMode) -> PartyRecord {
    let mut record = sample::record().unwrap();
    let service = test_keys::ed25519::signing_key("cloud_agent.gate_tests.ledger_service");
    record.ledger_service_key = hex::encode(service.verifying_key().to_bytes());
    record.policy_mode = mode;
    record
}

/// A transfer of 5 out of a holding of `input`, declared to `declared` and paid to `paid`.
fn shape(agent: &str, declared: &str, paid: &str, input: &str, change: &str) -> Shape {
    Shape {
        agent: agent.into(),
        paid: paid.into(),
        declared: declared.into(),
        amount: "5".into(),
        input: input.into(),
        change: change.into(),
        extra: None,
        second_root: false,
        command_id: "cmd-1".into(),
    }
}

/// The agent's signing request for the token transfer of shape `s`, as the merge worker builds it.
fn body(s: &Shape) -> Vec<u8> {
    let prepared = fixture::token_transfer(s, TOKEN);
    let hash = tx_verifier::hasher::try_compute_hash(&prepared, SCHEME).unwrap();
    let server_hash_b64 = STANDARD.encode(hash);
    let attested = message_signing::canonical_prepare_response("tx-1", &server_hash_b64, "cmd-1", &prepared, SCHEME);
    let signature = message_signing::sign_canonical(&ledger_seed(), &attested).signature_b64;
    let request = PrepareTransactionRequest {
        operation: TransactionOperation::TransferCip56 as i32,
        params: Some(Params::TransferCip56(TransferCip56Params {
            instrument_id: TOKEN.into(),
            instrument_admin: fixture::registry(),
            receiver_party: s.declared.clone(),
            amount: s.amount.clone(),
            ..Default::default()
        })),
        ..Default::default()
    };
    let expectation = OperationExpectation::TransferCip56 {
        sender_party: s.agent.clone(),
        receiver_party: s.declared.clone(),
        instrument_id: TOKEN.into(),
        instrument_admin: fixture::registry(),
        amount: s.amount.clone(),
        command_id: None,
        input_holding_cids: Vec::new(),
    };
    proto::SignRequest {
        request_id: vec![1; 16],
        network: "devnet".into(),
        party_id: s.agent.clone(),
        intent: Some(sign_request::Intent::Transaction(proto::TransactionIntent {
            prepared_transaction: prepared,
            hashing_scheme_version: SCHEME.into(),
            server_hash_b64,
            expectation_json: serde_json::to_string(&expectation).unwrap(),
            own_request: Some(transaction_intent::OwnRequest::LedgerRequest(request.encode_to_vec())),
            transaction_id: "tx-1".into(),
            command_id: "cmd-1".into(),
            prepare_signature: STANDARD.decode(signature).unwrap(),
            ..Default::default()
        })),
        root_signatures: Vec::new(),
    }
    .encode_to_vec()
}

/// What the whole gate answers to `body`.
async fn signed(record: &PartyRecord, body: &[u8]) -> Trace {
    let store = MemoryStore::default();
    store.put_record(record.clone()).unwrap();
    let gate = Gate {
        keys: sample::keys().unwrap(),
        store,
        auth: RecordCaller,
        approvals: NoApprovals,
        clock: FixedClock(NOW),
        timeouts: Timeouts::default(),
        thresholds: TicketThresholds::default(),
    };
    let caller = Caller {
        principal: record.caller.clone(),
        instance: None,
    };
    gate.sign(&caller, body).await.1
}

fn rebuilt(record: &PartyRecord, body: &[u8]) -> Recomputed {
    let parsed = parse_sign_request(body).unwrap();
    let env = Env {
        record,
        party: &parsed.party,
        network: parsed.network,
        now_micros: NOW,
    };
    recompute(&env, &parsed).unwrap()
}

/// What policy decides on the transaction of `body` once `edit` changed what was read from it.
fn judged(record: &PartyRecord, body: &[u8], edit: impl FnOnce(&mut TransactionSubject)) -> Verdict {
    let mut recomputed = rebuilt(record, body);
    let Subject::Transaction(tx) = &mut recomputed.subject else {
        panic!("not a transaction")
    };
    edit(tx);
    let (rules, party) = (record.rules().unwrap(), record.party().unwrap());
    let (usage, thresholds) = (UsageSnapshot::default(), TicketThresholds::default());
    let input = PolicyInput {
        record,
        rules: &rules,
        party: &party,
        now_micros: NOW,
        usage: &usage,
        thresholds: &thresholds,
    };
    decide(&input, &recomputed)
}

#[tokio::test]
async fn a_token_merge_is_signed_in_both_modes() {
    for mode in MODES {
        let record = record(mode);
        let me = record.party_id.clone();
        for (input, change) in [("5", "0"), ("7", "2")] {
            let merge = body(&shape(&me, &me, &me, input, change));
            let trace = signed(&record, &merge).await;
            assert_eq!((trace.refusal, trace.observed), (None, None), "{mode:?}, change {change}");
            let verdict = judged(&record, &merge, |_| {});
            let Verdict::Sign { usage, observed: None } = verdict else {
                panic!("{mode:?}, change {change}: {verdict:?}")
            };
            assert!(usage.amounts.is_empty(), "a merge pays nothing: {usage:?}");
        }
    }
}

#[test]
fn a_merge_is_no_ordered_payment() {
    let record = record(PolicyMode::Observe);
    let agent = record.party_id.clone();
    let mut recomputed = rebuilt(&record, &body(&shape(&agent, &agent, &agent, "5", "0")));
    let Subject::Transaction(tx) = &mut recomputed.subject else { panic!("not a transaction") };
    tx.facts.prepared_at_micros = Some(NOW);
    let order = PaymentOrder {
        id: [1; 16],
        signer_sha256: sample::owner_key("alice"),
        receiver: record.party().unwrap(),
        asset: OrderedAsset::Token(InstrumentRef {
            admin: PartyId::parse(&fixture::registry()).unwrap(),
            id: InstrumentId::parse(TOKEN).unwrap(),
        }),
        amount: Amount::parse("5").unwrap(),
        text: None,
        until_unix: NOW.div_euclid(1_000_000) + 600,
    };
    let (rules, party) = (record.rules().unwrap(), record.party().unwrap());
    let decided = |order: Option<&PaymentOrder>| {
        let input = PolicyInput {
            record: &record,
            rules: &rules,
            party: &party,
            now_micros: NOW,
            usage: &UsageSnapshot::default(),
            thresholds: &TicketThresholds::default(),
        };
        decide_ordered(&input, &recomputed, order)
    };
    assert!(matches!(decided(None), Verdict::Sign { observed: None, .. }));
    let verdict = decided(Some(&order));
    let refusal = verdict.refusal().unwrap();
    assert_eq!(refusal.code, RefusalCode::Policy);
    assert!(refusal.reason.contains("another amount"), "{refusal:?}");
}

#[tokio::test]
async fn a_merge_that_pays_somebody_else_or_was_not_checked_is_no_merge() {
    let record = record(PolicyMode::Enforce);
    let me = record.party_id.clone();
    let paid_elsewhere = body(&shape(&me, &me, &fixture::eve(), "5", "0"));
    let trace = signed(&record, &paid_elsewhere).await;
    assert_eq!(trace.refusal.map(|r| r.code), Some(RefusalCode::Content));

    let merge = body(&shape(&me, &me, &me, "7", "2"));
    let to_eve = ValueFlow {
        to: fixture::eve(),
        instrument_admin: fixture::registry(),
        instrument_id: TOKEN.into(),
        amount: "2".parse().unwrap(),
        kind: FlowKind::Holding,
    };
    type Edit = Box<dyn FnOnce(&mut TransactionSubject)>;
    let edits: [(&str, Edit); 4] = [
        ("one holding for somebody else", Box::new(|tx| tx.facts.outflows.push(to_eve))),
        ("unchecked fields", Box::new(|tx| tx.verification.coverage = tx_verifier::Coverage::Unverified)),
        ("holdings of two tokens", Box::new(|tx| tx.facts.inflows[1].instrument_id = "OTHER".into())),
        ("no holding at all", Box::new(|tx| tx.facts.inflows.clear())),
    ];
    for (what, edit) in edits {
        let verdict = judged(&record, &merge, edit);
        assert_eq!(verdict.refusal().map(|r| r.code), Some(RefusalCode::Policy), "{what}: {verdict:?}");
    }
}
