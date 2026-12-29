//! Subscription requests as a participant prepares them from the server's builders: a
//! prepaid request locks the user's CC for the app through the app's service, a
//! pay-as-you-go request is one create. The records were prepared on a local test network,
//! then given synthetic parties; each carries its own recomputed hash.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing, clippy::string_slice)]

mod common;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use rust_decimal::Decimal;
use tx_verifier::facts::{
    FlowKind, LOCK_FUNDS_CHOICE, LockFact, RECURRING_SERVICE_TEMPLATE, RecurringServiceFact,
    RoundRead, ValueFlow, extract_facts,
};
use tx_verifier::{HashCheck, OperationExpectation, VerifySetting};

const PATH: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/tests/fixtures/recurring/recurring_requests.jsonl"
);
const USER: &str =
    "user------------::122004f8996da763b7a969b1028ee3007569eaf3a635486ddab211d512c85b9df8fb";
const APP: &str =
    "app-------------::1220a172cedcae47474b615c54d510a5d84a8dea3032e958587430b413538be3f333";
const DSO: &str = "DSO::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7aac881bb471a";

struct Record {
    id: String,
    scheme: String,
    prepared: Vec<u8>,
    hash: String,
    expectation: OperationExpectation,
}

fn records() -> Vec<Record> {
    let records: Vec<Record> = std::fs::read_to_string(PATH)
        .expect("fixture")
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let raw: serde_json::Value = serde_json::from_str(l).expect("fixture line");
            let text = |key: &str| raw[key].as_str().expect(key).to_string();
            Record {
                id: text("fixture_id"),
                scheme: text("hashing_scheme_version"),
                prepared: BASE64.decode(text("prepared_transaction")).expect("base64"),
                hash: text("prepared_transaction_hash"),
                expectation: serde_json::from_value(raw["expectation"].clone())
                    .expect("expectation"),
            }
        })
        .collect();
    assert_eq!(records.len(), 2);
    records
}

fn record(id: &str) -> Record {
    records()
        .into_iter()
        .find(|r| r.id == id)
        .unwrap_or_else(|| panic!("no record {id}"))
}

fn dec(s: &str) -> Decimal {
    Decimal::from_str_exact(s).unwrap()
}

#[test]
fn both_requests_hash_and_verify_in_every_mode() {
    for r in records() {
        let local = tx_verifier::hasher::try_compute_hash(&r.prepared, &r.scheme).unwrap();
        assert_eq!(BASE64.encode(local), r.hash, "{}", r.id);
        for linked in [false, true] {
            for setting in [
                VerifySetting::Default,
                VerifySetting::Observe,
                VerifySetting::Enforce,
            ] {
                let mode = common::mode(linked, setting);
                let v = tx_verifier::verify_and_hash_with(
                    &r.prepared,
                    &r.hash,
                    &r.scheme,
                    &r.expectation,
                    mode,
                    false,
                )
                .expect("verification");
                assert!(
                    v.accepted,
                    "{} {linked} {setting:?}: {:?}",
                    r.id, v.rejection_reason
                );
                assert_eq!(v.hash_check, HashCheck::Match, "{}", r.id);
                assert_eq!(v.refusal, None, "{}", r.id);
            }
        }
    }
}

#[test]
fn a_prepaid_request_locks_the_users_cc_for_the_app_alone() {
    let r = record("recurring_prepaid");
    let f = extract_facts(&r.prepared, USER).unwrap();
    assert!(f.unmodelled.is_empty(), "{:?}", f.unmodelled);
    assert!(f.unlisted_inputs.is_empty(), "{:?}", f.unlisted_inputs);
    assert_eq!((f.root_nodes, f.roots.len()), (1, 1));
    assert_eq!(
        (f.roots[0].template.as_str(), f.roots[0].choice.as_str()),
        (RECURRING_SERVICE_TEMPLATE, LOCK_FUNDS_CHOICE)
    );
    let [service] = f.recurring_services.as_slice() else {
        panic!("{:?}", f.recurring_services)
    };
    assert_eq!(
        service,
        &RecurringServiceFact {
            contract_id: f.roots[0].contract_id.clone(),
            choice: LOCK_FUNDS_CHOICE.into(),
            app: Some(APP.into()),
        }
    );
    let [round] = f.round_reads.as_slice() else {
        panic!("{:?}", f.round_reads)
    };
    assert_eq!(
        round,
        &RoundRead {
            contract_id: round.contract_id.clone(),
            amulet_price: Some(dec("0.005")),
            dso: Some(DSO.into()),
            signatories: vec![DSO.into()],
        }
    );
    // 10 USD at 0.005 USD per CC, held by the app alone until 30 days after the
    // preparation, less the moment between the server's builder and the participant
    let prepared = f.prepared_at_micros.unwrap();
    let [lock] = f.locks.as_slice() else {
        panic!("{:?}", f.locks)
    };
    let expires = lock.expires_at_micros.unwrap();
    assert_eq!(
        lock,
        &LockFact {
            contract_id: lock.contract_id.clone(),
            instrument_admin: DSO.into(),
            amount: dec("2000"),
            holders: vec![APP.into()],
            expires_at_micros: Some(expires),
        }
    );
    let thirty_days: i64 = 30 * 86_400_000_000;
    assert!(
        expires <= prepared + thirty_days && expires > prepared + thirty_days - 60_000_000,
        "{expires} {prepared}"
    );
    let [request] = f.recurring_requests.as_slice() else {
        panic!("{:?}", f.recurring_requests)
    };
    assert_eq!((request.user.as_str(), request.app.as_str()), (USER, APP));
    assert_eq!(
        (request.amount_per_day_usd, request.limit_usd),
        (dec("1.5"), dec("30"))
    );
    assert_eq!(request.required_locked_amount_usd, Some(dec("10")));
    assert_eq!(
        request.locked_amulet_cid.as_deref(),
        Some(lock.contract_id.as_str())
    );
    assert_eq!(request.locked_amount, Some(dec("2000")));
    assert_eq!(request.lock_expires_at_micros, Some(expires));
    // the lock is the one value that leaves the user; the change comes back, the fee is burnt
    assert_eq!(
        f.outflows,
        vec![ValueFlow {
            to: APP.into(),
            instrument_admin: DSO.into(),
            instrument_id: "Amulet".into(),
            amount: dec("2000"),
            kind: FlowKind::Lock,
        }]
    );
    assert!(
        f.consumed
            .iter()
            .chain(&f.inflows)
            .all(|h| !h.locked && h.instrument_id == "Amulet" && h.instrument_admin == DSO)
    );
    let total = |holdings: &[tx_verifier::facts::HoldingFact]| {
        holdings.iter().fold(Decimal::ZERO, |sum, h| sum + h.amount)
    };
    assert_eq!(total(&f.consumed), dec("217999"));
    assert_eq!(total(&f.inflows), dec("215999"));
}

#[test]
fn a_payasyougo_request_is_one_create_that_moves_nothing() {
    let r = record("recurring_payasyougo");
    let f = extract_facts(&r.prepared, USER).unwrap();
    assert!(f.unmodelled.is_empty(), "{:?}", f.unmodelled);
    assert_eq!((f.root_nodes, f.roots.len()), (1, 0));
    assert!(
        f.outflows.is_empty()
            && f.inflows.is_empty()
            && f.consumed.is_empty()
            && f.locks.is_empty(),
        "{f:?}"
    );
    assert!(
        f.recurring_services.is_empty() && f.round_reads.is_empty(),
        "{f:?}"
    );
    let [request] = f.recurring_requests.as_slice() else {
        panic!("{:?}", f.recurring_requests)
    };
    assert_eq!((request.user.as_str(), request.app.as_str()), (USER, APP));
    // the server's builder sets the limit to the amount per day
    assert_eq!(
        (request.amount_per_day_usd, request.limit_usd),
        (dec("2"), dec("2"))
    );
    assert_eq!(request.required_locked_amount_usd, None);
    assert_eq!(
        (
            request.locked_amulet_cid.as_ref(),
            request.locked_amount,
            request.lock_expires_at_micros
        ),
        (None, None, None)
    );
}

// A wrong app, amount or lock passed with a warning before; it is refused in every mode now
#[test]
fn a_request_other_than_the_one_asked_for_is_refused_in_every_mode() {
    let prepaid = record("recurring_prepaid");
    let payg = record("recurring_payasyougo");
    let asked = |limit: &str, locked: &str, days: u32, app: &str| OperationExpectation::RequestRecurringPrepaid {
        party: USER.into(),
        app_party: app.into(),
        amount: "1.5".into(),
        limit: Some(limit.into()),
        locked_amount: Some(locked.into()),
        lock_days: Some(days),
    };
    let no_terms = OperationExpectation::RequestRecurringPrepaid {
        party: USER.into(),
        app_party: APP.into(),
        amount: "1.5".into(),
        limit: None,
        locked_amount: None,
        lock_days: None,
    };
    let other_amount = OperationExpectation::RequestRecurringPayasyougo {
        party: USER.into(),
        app_party: APP.into(),
        amount: "3".into(),
    };
    let cases = [
        (&prepaid, asked("31", "10", 30, APP), "the limit"),
        (&prepaid, asked("30", "11", 30, APP), "the locked amount"),
        (&prepaid, asked("30", "10", 29, APP), "fewer lock days"),
        (&prepaid, asked("30", "10", 30, DSO), "another app"),
        (&prepaid, no_terms, "no terms"),
        (&payg, other_amount, "the amount per day"),
    ];
    for (r, expectation, what) in &cases {
        for linked in [false, true] {
            for setting in [VerifySetting::Default, VerifySetting::Observe, VerifySetting::Enforce] {
                let v = tx_verifier::verify_and_hash_with(
                    &r.prepared,
                    &r.hash,
                    &r.scheme,
                    expectation,
                    common::mode(linked, setting),
                    false,
                )
                .expect("verification");
                assert!(!v.accepted, "{what} {linked} {setting:?}: {}", v.summary);
            }
        }
    }
}
