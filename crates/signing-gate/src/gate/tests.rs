use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use orderbook_proto::signer::sign_request;
use sha2::{Digest, Sha256};

use super::*;
use crate::local::{FixedClock, LocalKey, LocalKeys, MemoryStore};
use crate::policy::Counter;
use crate::policy::mapper::tests::record_with_market;
use crate::record::PolicyMode;

const NOW: i64 = 1_800_000_000_000_000;
/// The label of the ledger service's seed in these tests.
const SERVICE: &str = "signing_gate.gate.ledger_service";

type TestGate = Gate<LocalKeys, MemoryStore, RecordCaller, NoApprovals, FixedClock>;

/// The sample keys the sample record names.
fn keys(with_quote: bool) -> LocalKeys {
    use crate::local::sample;
    let mut keys = LocalKeys::default();
    keys.insert("op-p384", LocalKey::p384(&[sample::OP_P384_SEED; 48]).unwrap());
    keys.insert("op-mldsa65", LocalKey::mldsa65(&[sample::OP_MLDSA65_SEED; 32]));
    if with_quote {
        keys.insert("quote", LocalKey::quote(&[sample::QUOTE_SEED; 32]).unwrap());
    }
    keys
}

fn gate_with(record: PartyRecord, thresholds: &str, keys: LocalKeys) -> TestGate {
    let store = MemoryStore::default();
    store.put_record(record).unwrap();
    Gate {
        keys,
        store,
        auth: RecordCaller,
        approvals: NoApprovals,
        clock: FixedClock(NOW),
        timeouts: Timeouts::default(),
        thresholds: TicketThresholds::parse(thresholds).unwrap(),
    }
}

fn gate(record: PartyRecord, thresholds: &str) -> TestGate {
    gate_with(record, thresholds, keys(true))
}

fn caller() -> Caller {
    Caller {
        principal: "lp-01-signer".into(),
        instance: None,
    }
}

fn body(record: &PartyRecord, id: u8, intent: sign_request::Intent) -> Vec<u8> {
    proto::SignRequest {
        request_id: vec![id; 16],
        network: "devnet".into(),
        party_id: record.party_id.clone(),
        intent: Some(intent),
        root_signatures: Vec::new(),
    }
    .encode_to_vec()
}

fn quote(record: &PartyRecord, nonce: &str, ticket: &str) -> sign_request::Intent {
    let market = &record.markets[0];
    sign_request::Intent::Quote(proto::QuoteIntent {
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
        quote_nonce: nonce.into(),
        created_at_micros: NOW - 10_000_000,
        valid_until_micros: NOW + 110_000_000,
        ticket_id: ticket.into(),
        lp_fees: Vec::new(),
    })
}

fn code(response: &proto::SignResponse) -> Option<RefusalCode> {
    match &response.outcome {
        Some(sign_response::Outcome::Refused(r)) => RefusalCode::from_u32(r.code),
        _ => None,
    }
}

fn signed(response: &proto::SignResponse) -> &proto::Signed {
    match &response.outcome {
        Some(sign_response::Outcome::Signed(signed)) => signed,
        other => panic!("not signed: {other:?}"),
    }
}

fn with_rules(record: &mut PartyRecord, edit: impl FnOnce(&mut agent_control::Rules)) {
    let mut rules = record.rules().unwrap();
    edit(&mut rules);
    let bytes = rules.encode().unwrap();
    record.rules = String::from_utf8(bytes.clone())
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    record.rules_sha256 = hex::encode(Sha256::digest(&bytes));
}

#[tokio::test]
async fn a_quote_signs_once_and_a_retry_gets_the_same_response() {
    let record = record_with_market();
    let gate = gate(record.clone(), "USDCx=50");
    let request = body(&record, 1, quote(&record, "n-1", ""));
    let (first, trace) = gate.sign(&caller(), &request).await;
    let canonical = {
        let parsed = request::parse_sign_request(&request).unwrap();
        let env = Env {
            record: &record,
            party: &parsed.party,
            network: parsed.network,
            now_micros: NOW,
        };
        recompute::recompute(&env, &parsed).unwrap().quote.unwrap()
    };
    let der = &signed(&first).secp256k1_der;
    bytes::verify_quote(&record.quote_key.current.spki, &canonical, der).unwrap();
    assert!(trace.refusal.is_none() && !trace.replayed);

    let (again, trace) = gate.sign(&caller(), &request).await;
    assert_eq!(again, first);
    assert!(trace.replayed);

    let other = body(&record, 1, quote(&record, "n-2", ""));
    let (reused, _) = gate.sign(&caller(), &other).await;
    assert_eq!(code(&reused), Some(RefusalCode::Replay));
}

#[tokio::test]
async fn another_caller_instance_or_party_is_refused() {
    let mut record = record_with_market();
    record.caller_instances = vec!["i-1".into()];
    let gate = gate(record.clone(), "USDCx=50");
    let request = body(&record, 1, quote(&record, "n-1", ""));
    let stranger = Caller {
        principal: "lp-02-signer".into(),
        instance: Some("i-1".into()),
    };
    assert_eq!(code(&gate.sign(&stranger, &request).await.0), Some(RefusalCode::Caller));
    assert_eq!(code(&gate.sign(&caller(), &request).await.0), Some(RefusalCode::Caller));
    let known = Caller {
        instance: Some("i-1".into()),
        ..caller()
    };
    assert_eq!(code(&gate.sign(&known, &request).await.0), None);

    let mut other = record.clone();
    other.party_id = format!("lp-2::1220{}", "c".repeat(64));
    let request = body(&other, 2, quote(&other, "n-1", ""));
    assert_eq!(code(&gate.sign(&known, &request).await.0), Some(RefusalCode::Caller));
}

#[tokio::test]
async fn ticketless_quotes_follow_the_signer_s_thresholds() {
    let record = record_with_market();
    let strict = gate(record.clone(), "USDCx=10");
    let request = body(&record, 1, quote(&record, "n-1", ""));
    assert_eq!(code(&strict.sign(&caller(), &request).await.0), Some(RefusalCode::Ticket));
    let unset = gate(record.clone(), "");
    assert_eq!(code(&unset.sign(&caller(), &request).await.0), Some(RefusalCode::Ticket));
    let ticketed = body(&record, 2, quote(&record, "n-2", "ticket-7"));
    assert_eq!(code(&unset.sign(&caller(), &ticketed).await.0), None);
}

#[tokio::test]
async fn the_quote_rate_holds_across_calls() {
    let mut record = record_with_market();
    record.quote_limits.max_per_minute = 2;
    let gate = gate(record.clone(), "USDCx=50");
    for id in 1..=2u8 {
        let request = body(&record, id, quote(&record, &format!("n-{id}"), ""));
        assert_eq!(code(&gate.sign(&caller(), &request).await.0), None);
    }
    let request = body(&record, 3, quote(&record, "n-3", ""));
    assert_eq!(code(&gate.sign(&caller(), &request).await.0), Some(RefusalCode::Cap));
    let (usage, _) = gate.store.usage(&record.party().unwrap(), NOW).await.unwrap();
    assert_eq!(usage.count(Counter::Quotes), 2);
}

#[tokio::test]
async fn a_failed_key_releases_its_usage_and_its_request_id() {
    let record = record_with_market();
    let gate = gate_with(record.clone(), "USDCx=50", keys(false));
    let request = body(&record, 1, quote(&record, "n-1", ""));
    let (response, trace) = gate.sign(&caller(), &request).await;
    assert_eq!(code(&response), Some(RefusalCode::Unavailable));
    assert!(trace.store_error.is_none());
    let (usage, _) = gate.store.usage(&record.party().unwrap(), NOW).await.unwrap();
    assert_eq!(usage.count(Counter::Quotes), 0);
    let (retry, trace) = gate.sign(&caller(), &request).await;
    assert_eq!(code(&retry), Some(RefusalCode::Unavailable));
    assert!(!trace.replayed, "the same body runs again");
    let other = body(&record, 1, quote(&record, "n-2", ""));
    assert_eq!(code(&gate.sign(&caller(), &other).await.0), Some(RefusalCode::Replay), "the id keeps its body");
    assert_eq!(
        gate.store
            .claim(&record.party().unwrap(), [1u8; 16], [0u8; 48], NOW)
            .await
            .unwrap(),
        Claim::Other
    );
}

/// Keys that answer only after `delay`.
struct SlowKeys {
    keys: LocalKeys,
    delay: Duration,
}

impl KeyBackend for SlowKeys {
    async fn sign_p384(&self, key_ref: &str, message: &[u8]) -> Result<Vec<u8>> {
        tokio::time::sleep(self.delay).await;
        self.keys.sign_p384(key_ref, message).await
    }

    async fn sign_mldsa65(&self, key_ref: &str, public_key: &PartyPublicKey, message: &[u8]) -> Result<Vec<u8>> {
        tokio::time::sleep(self.delay).await;
        self.keys.sign_mldsa65(key_ref, public_key, message).await
    }

    async fn sign_quote(&self, key_ref: &str, canonical: &str) -> Result<Vec<u8>> {
        tokio::time::sleep(self.delay).await;
        self.keys.sign_quote(key_ref, canonical).await
    }
}

#[tokio::test(start_paused = true)]
async fn a_call_past_its_deadline_releases_its_usage_and_frees_its_body() {
    let record = record_with_market();
    let store = MemoryStore::default();
    store.put_record(record.clone()).unwrap();
    let gate = Gate {
        keys: SlowKeys {
            keys: keys(true),
            delay: Duration::from_secs(3),
        },
        store,
        auth: RecordCaller,
        approvals: NoApprovals,
        clock: FixedClock(NOW),
        timeouts: Timeouts {
            key: Duration::from_secs(5),
            call: Duration::from_secs(2),
            ..Timeouts::default()
        },
        thresholds: TicketThresholds::parse("USDCx=50").unwrap(),
    };
    let request = body(&record, 1, quote(&record, "n-1", ""));
    let started = tokio::time::Instant::now();
    let (response, trace) = gate.sign(&caller(), &request).await;
    assert_eq!(code(&response), Some(RefusalCode::Unavailable));
    assert!(trace.refusal.unwrap().reason.contains("timed out"));
    assert!(started.elapsed() < Duration::from_secs(3), "the deadline, not the key's own limit");
    let (usage, _) = gate.store.usage(&record.party().unwrap(), NOW).await.unwrap();
    assert_eq!(usage.count(Counter::Quotes), 0, "released");

    let gate = Gate {
        timeouts: Timeouts {
            call: Duration::from_secs(4),
            ..gate.timeouts
        },
        ..gate
    };
    let (response, trace) = gate.sign(&caller(), &request).await;
    assert_eq!(code(&response), None, "{:?}", trace.refusal);
    assert!(!trace.replayed);
}

#[tokio::test]
async fn a_call_still_running_is_unavailable_and_its_answer_is_not_kept() {
    let record = record_with_market();
    let gate = gate(record.clone(), "USDCx=50");
    let request = body(&record, 1, quote(&record, "n-1", ""));
    let parsed = request::parse_sign_request(&request).unwrap();
    let party = record.party().unwrap();
    assert_eq!(gate.store.claim(&party, parsed.request_id, parsed.body_sha384, NOW).await.unwrap(), Claim::New);
    let (response, _) = gate.sign(&caller(), &request).await;
    assert_eq!(code(&response), Some(RefusalCode::Unavailable));
    assert_eq!(
        gate.store.claim(&party, parsed.request_id, parsed.body_sha384, NOW).await.unwrap(),
        Claim::Same(None),
        "still running, nothing kept"
    );
}

#[tokio::test]
async fn a_refusal_is_kept_and_replayed() {
    let record = record_with_market();
    let gate = gate(record.clone(), "USDCx=10");
    let request = body(&record, 1, quote(&record, "n-1", ""));
    let (first, trace) = gate.sign(&caller(), &request).await;
    assert_eq!(code(&first), Some(RefusalCode::Ticket));
    assert!(!trace.replayed);
    let (again, trace) = gate.sign(&caller(), &request).await;
    assert_eq!(again, first);
    assert!(trace.replayed);
}

#[tokio::test]
async fn a_signature_by_another_key_is_never_returned() {
    let record = record_with_market();
    let server = test_keys::ed25519::signing_key(SERVICE);
    let mut record_fee = record.clone();
    record_fee.ledger_service_key = hex::encode(server.verifying_key().to_bytes());
    let wrong = |slot: &str| {
        let mut keys = keys(true);
        match slot {
            "p384" => keys.insert("op-p384", LocalKey::p384(&test_keys::p384::scalar("signing_gate.gate.wrong_p384")).unwrap()),
            "mldsa65" => keys.insert("op-mldsa65", LocalKey::mldsa65(&test_keys::mldsa65::seed("signing_gate.gate.wrong_mldsa65"))),
            _ => keys.insert("quote", LocalKey::quote(&test_keys::k256::scalar("signing_gate.gate.wrong_quote")).unwrap()),
        }
        keys
    };
    for slot in ["p384", "mldsa65"] {
        let gate = gate_with(record_fee.clone(), "", wrong(slot));
        let (response, trace) = gate.sign(&caller(), &body(&record_fee, 1, pay_fee(&record_fee, test_keys::seed32(SERVICE)))).await;
        assert_eq!(code(&response), Some(RefusalCode::Internal), "{slot}: {:?}", trace.refusal);
    }
    let gate = gate_with(record.clone(), "USDCx=50", wrong("quote"));
    let (response, _) = gate.sign(&caller(), &body(&record, 1, quote(&record, "n-1", ""))).await;
    assert_eq!(code(&response), Some(RefusalCode::Internal));
    let (usage, _) = gate.store.usage(&record.party().unwrap(), NOW).await.unwrap();
    assert_eq!(usage.count(Counter::Quotes), 0, "released");
}

#[tokio::test]
async fn quotes_sign_with_the_pending_key_while_it_rotates_in() {
    let mut record = record_with_market();
    let pending_scalar = test_keys::k256::scalar("signing_gate.gate.pending_quote");
    let pending = crate::record::QuoteKey {
        key_ref: "quote-2".into(),
        spki: LocalKey::quote(&pending_scalar).unwrap().spki_hex().unwrap(),
    };
    record.quote_key.pending = Some(pending.clone());
    record.state = PartyState::RotatingQuote;
    let mut both = keys(true);
    both.insert("quote-2", LocalKey::quote(&pending_scalar).unwrap());
    let gate = gate_with(record.clone(), "USDCx=50", both);
    let request = body(&record, 1, quote(&record, "n-1", ""));
    let (response, trace) = gate.sign(&caller(), &request).await;
    assert!(trace.refusal.is_none(), "{:?}", trace.refusal);
    let parsed = request::parse_sign_request(&request).unwrap();
    let env = Env {
        record: &record,
        party: &parsed.party,
        network: parsed.network,
        now_micros: NOW,
    };
    let canonical = recompute::recompute(&env, &parsed).unwrap().quote.unwrap();
    let der = &signed(&response).secp256k1_der;
    bytes::verify_quote(&pending.spki, &canonical, der).unwrap();
    assert!(bytes::verify_quote(&record.quote_key.current.spki, &canonical, der).is_err());
}

#[tokio::test]
async fn a_record_whose_op_cert_does_not_chain_signs_nothing() {
    let mut record = record_with_market();
    record.op_cert = crate::local::sample::composite_record("lp-2").unwrap().op_cert;
    let gate = gate(record.clone(), "USDCx=50");
    let (response, trace) = gate.sign(&caller(), &body(&record, 1, quote(&record, "n-1", ""))).await;
    assert_eq!(code(&response), Some(RefusalCode::Internal), "{:?}", trace.refusal);
}

#[tokio::test]
async fn observe_mode_signs_past_the_rules_but_never_past_a_pause() {
    let mut record = record_with_market();
    with_rules(&mut record, |rules| rules.trading.enabled = false);
    let request = body(&record, 1, quote(&record, "n-1", ""));
    let enforcing = gate(record.clone(), "USDCx=50");
    let (response, trace) = enforcing.sign(&caller(), &request).await;
    assert_eq!(code(&response), Some(RefusalCode::Policy));
    assert!(trace.refusal.unwrap().reason.contains("ClassDisabled"));

    record.policy_mode = PolicyMode::Observe;
    let observing = gate(record.clone(), "USDCx=50");
    let (response, trace) = observing.sign(&caller(), &request).await;
    assert_eq!(code(&response), None);
    assert!(trace.observed.is_some());

    record.paused = true;
    let paused = gate(record.clone(), "USDCx=50");
    assert_eq!(code(&paused.sign(&caller(), &request).await.0), Some(RefusalCode::Paused));
}

fn pay_fee(record: &PartyRecord, server_seed: [u8; 32]) -> sign_request::Intent {
    let canonical = message_signing::canonical_pay_fee_authorization(
        &record.party_id,
        "session-1",
        "proposal-1",
        "dvp",
        "[]",
    );
    let signed = message_signing::sign_canonical(&server_seed, &canonical);
    sign_request::Intent::FeeConsent(proto::FeeConsentIntent {
        kind: "PayFeeAuthorization".into(),
        transaction_id: String::new(),
        session_id: "session-1".into(),
        proposal_id: "proposal-1".into(),
        fee_type: "dvp".into(),
        fees_json: "[]".into(),
        server_signature: STANDARD.decode(&signed.signature_b64).unwrap(),
    })
}

#[tokio::test]
async fn a_pay_fee_consent_signs_with_both_operational_keys() {
    let mut record = record_with_market();
    let server = test_keys::ed25519::signing_key(SERVICE);
    record.ledger_service_key = hex::encode(server.verifying_key().to_bytes());
    let gate = gate(record.clone(), "");
    let (response, trace) = gate.sign(&caller(), &body(&record, 1, pay_fee(&record, test_keys::seed32(SERVICE)))).await;
    assert!(trace.refusal.is_none(), "{:?}", trace.refusal);
    let signed = signed(&response);
    let message = bytes::canonical_message(&message_signing::canonical_pay_fee_authorization(
        &record.party_id,
        "session-1",
        "proposal-1",
        "dvp",
        "[]",
    ));
    let [p384, mldsa65] = record.op_keys.current.public_keys().unwrap();
    bytes::verify_p384(&p384, &message, &signed.p384_der).unwrap();
    bytes::verify_mldsa65(&mldsa65, &message, &signed.mldsa65).unwrap();
    assert_eq!(signed.ptp_serial, record.ptp_serial);
    assert!(signed.secp256k1_der.is_empty() && signed.fee_p384_der.is_empty());

    let forged = body(&record, 2, pay_fee(&record, test_keys::seed32("signing_gate.gate.another_service")));
    assert_eq!(code(&gate.sign(&caller(), &forged).await.0), Some(RefusalCode::Content));
}

#[tokio::test]
async fn a_standalone_transaction_fee_consent_needs_a_transaction_signed_lately() {
    let mut record = record_with_market();
    let server = test_keys::ed25519::signing_key(SERVICE);
    record.ledger_service_key = hex::encode(server.verifying_key().to_bytes());
    let party = record.party().unwrap();
    let gate = gate(record.clone(), "");
    let fees_json = r#"[{"type":"agent","desc":"Agent fee","amount":"0.1"}]"#;
    let canonical = message_signing::canonical_tx_fees_authorization(&record.party_id, "tx-1", fees_json);
    let signed = message_signing::sign_canonical(&test_keys::seed32(SERVICE), &canonical);
    let consent = |id: u8| {
        body(
            &record,
            id,
            sign_request::Intent::FeeConsent(proto::FeeConsentIntent {
                kind: "TxFeesAuthorization".into(),
                transaction_id: "tx-1".into(),
                fees_json: fees_json.into(),
                server_signature: STANDARD.decode(&signed.signature_b64).unwrap(),
                ..proto::FeeConsentIntent::default()
            }),
        )
    };
    assert_eq!(code(&gate.sign(&caller(), &consent(1)).await.0), Some(RefusalCode::Content));
    gate.store
        .signed_transaction(&party, "tx-1", NOW - FEE_CONSENT_WINDOW_MICROS - 1)
        .await
        .unwrap();
    assert_eq!(code(&gate.sign(&caller(), &consent(2)).await.0), Some(RefusalCode::Content));
    gate.store
        .signed_transaction(&party, "tx-1", NOW - 60_000_000)
        .await
        .unwrap();
    assert_eq!(code(&gate.sign(&caller(), &consent(3)).await.0), None);
}

#[tokio::test]
async fn keys_carry_the_record_and_the_signer_s_thresholds() {
    let record = record_with_market();
    let gate = gate(record.clone(), "USDCx=50,Amulet=350");
    let request = proto::GetKeysRequest {
        network: "devnet".into(),
        party_id: record.party_id.clone(),
    };
    let keys = gate.get_keys(&caller(), &request).await.unwrap();
    assert_eq!(hex::encode(&keys.op_p384_spki), record.op_keys.current.p384_spki);
    assert_eq!(hex::encode(&keys.quote_spki), record.quote_key.current.spki.to_lowercase());
    assert_eq!(keys.party_state, "ACTIVE");
    assert_eq!(keys.ticket_threshold_amounts.get("USDCx").map(String::as_str), Some("50"));
    assert!(keys.quote_spki_pending.is_empty() && keys.op_p384_spki_pending.is_empty());
    assert!(keys.root_p384_spki_pending.is_empty() && keys.root_mldsa65_spki_pending.is_empty());
    let stranger = Caller {
        principal: "lp-02-signer".into(),
        instance: None,
    };
    assert_eq!(
        gate.get_keys(&stranger, &request).await.unwrap_err().code,
        RefusalCode::Caller
    );
}

#[tokio::test]
async fn keys_name_the_pending_roots_while_the_roots_rotate() {
    let (record, _) = crate::local::sample::verified_root_rotation("lp-1").unwrap();
    let pending = record.root_keys.pending.clone().unwrap();
    let request = proto::GetKeysRequest {
        network: "devnet".into(),
        party_id: record.party_id.clone(),
    };
    let keys = gate(record, "").get_keys(&caller(), &request).await.unwrap();
    assert_eq!(keys.ceremony_order, "root_rotation");
    assert_eq!(hex::encode(&keys.root_p384_spki_pending), pending.p384_spki);
    assert_eq!(hex::encode(&keys.root_mldsa65_spki_pending), pending.mldsa65_spki);
}

#[tokio::test]
async fn a_ceremony_is_kept_only_while_the_record_orders_it() {
    let (ordered, document) = crate::local::sample::verified_op_rotation("lp-1").unwrap();
    let submit = |document: &CeremonyRequest| proto::CeremonyRequest {
        request_id: vec![9u8; 16],
        network: "devnet".into(),
        party_id: ordered.party_id.clone(),
        request_json: serde_json::to_vec(document).unwrap(),
    };
    let refused = |response: proto::SubmitCeremonyResponse| {
        matches!(
            response.outcome,
            Some(submit_ceremony_response::Outcome::Refused(proto::Refused { code })) if code == RefusalCode::Ceremony.as_u32()
        )
    };
    let request = submit(&document);

    let mut idle = ordered.clone();
    idle.ceremony_order = None;
    idle.state = PartyState::Active;
    idle.op_keys.pending = None;
    let (response, _) = gate(idle, "").submit_ceremony(&caller(), &request).await;
    assert!(refused(response), "nothing ordered");

    let mut other = document.clone();
    other.hosting.confirmation_threshold = 2;
    let (response, _) = gate(ordered.clone(), "").submit_ceremony(&caller(), &submit(&other)).await;
    assert!(refused(response), "a request its transaction does not match");

    let mut elsewhere = ordered.clone();
    elsewhere.hosting.hosts[0].participant_uid = "PAR::other::1220bbbb".into();
    let (response, _) = gate(elsewhere, "").submit_ceremony(&caller(), &request).await;
    assert!(refused(response), "a request that could not close");

    let (owners, statement) = crate::local::sample::owner_keys("lp-1", &["alice"]).unwrap();
    let (response, _) = gate(owners, "").submit_ceremony(&caller(), &submit(&statement)).await;
    assert!(refused(response), "the owner's keys, which no agent names");

    let gate = gate(ordered.clone(), "");
    let (response, _) = gate.submit_ceremony(&caller(), &request).await;
    let Some(submit_ceremony_response::Outcome::RequestSha256(sha)) = response.outcome else {
        panic!("not kept");
    };
    assert_eq!(hex::encode(&sha), document_sha256(&request.request_json));
    let kept = gate
        .store
        .ceremony(&ordered.party().unwrap(), &hex::encode(&sha))
        .unwrap();
    assert_eq!(kept, Some(request.request_json.clone()));
}

/// A recovery's pending pair, the sample's next pair, as the keys hold it once the old pair is gone.
fn pending_keys() -> LocalKeys {
    use crate::local::sample;
    let pair = sample::op_pair(sample::NEXT_OP_P384_SEED, sample::NEXT_OP_MLDSA65_SEED).unwrap();
    let mut keys = LocalKeys::default();
    keys.insert(pair.p384_ref, LocalKey::p384(&[sample::NEXT_OP_P384_SEED; 48]).unwrap());
    keys.insert(pair.mldsa65_ref, LocalKey::mldsa65(&[sample::NEXT_OP_MLDSA65_SEED; 32]));
    keys
}

/// A session certificate of `record`'s pending pair under the op-cert `first` certifies, with the
/// roots' signature from `response`.
fn recovery_session(record: &PartyRecord, first: &CeremonyRequest, response: &crate::record::CeremonyResponse, order: bool) -> Vec<u8> {
    let mut cert = recovery_cert(record, first, response);
    cert.scopes = message_signing::agent_session::SessionScopes::from_flags(true, true, order);
    cert.canonical_bytes().unwrap()
}

/// [`recovery_session`] as a certificate, without the order scope, for a test to alter.
fn recovery_cert(
    record: &PartyRecord,
    first: &CeremonyRequest,
    response: &crate::record::CeremonyResponse,
) -> message_signing::agent_session::CompositeSessionCert {
    use fips204::traits::SerDes as _;
    use message_signing::agent_session::{CompositeSessionCert, SessionScopes};
    let op_cert_canonical = STANDARD.decode(first.op_cert_canonical_b64.as_ref().unwrap()).unwrap();
    let signature = response
        .signatures
        .iter()
        .find(|s| s.subject == crate::record::CeremonySubject::OpCert)
        .unwrap();
    let op_cert_root_signature = message_signing::encode_composite_p384_mldsa65_signature(
        &STANDARD.decode(&signature.p384_der_b64).unwrap(),
        &STANDARD.decode(&signature.mldsa65_b64).unwrap(),
    )
    .unwrap();
    let [op_p384, op_mldsa65] = record.op_keys.pending.as_ref().unwrap().public_keys().unwrap();
    let (session, _) = test_keys::mldsa65::keypair("signing_gate.gate.recovery_session");
    let now = u64::try_from(NOW / 1_000_000).unwrap();
    CompositeSessionCert {
        network: record.network.clone(),
        party_id: record.party_id.clone(),
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial + 1,
        op_p384_public_key: op_p384,
        op_mldsa65_public_key: op_mldsa65,
        op_cert_canonical,
        op_cert_root_signature,
        root_links: record.signed_root_links().unwrap(),
        session_public_key: message_signing::PartyPublicKey::from_ml_dsa_65_raw(&session.into_bytes()).unwrap(),
        scopes: SessionScopes::from_flags(true, true, false),
        not_before: now,
        expires_at: now + 3_600,
        nonce: "ab".repeat(16),
    }
}

#[tokio::test]
async fn a_recovery_signs_a_pending_session_once_the_record_holds_the_roots_answer() {
    use crate::local::sample;
    let (mut record, first) = sample::op_recovery("lp-1").unwrap();
    let (_, response) = sample::ceremony_response(&first).unwrap();
    let session = recovery_session(&record, &first, &response, false);
    let intent = |canonical: &[u8]| {
        sign_request::Intent::SessionCert(proto::Canonical {
            bytes: canonical.to_vec(),
        })
    };

    let (refused, _) = gate_with(record.clone(), "", pending_keys())
        .sign(&caller(), &body(&record, 1, intent(&session)))
        .await;
    assert_eq!(code(&refused), Some(RefusalCode::Ceremony), "no answer held yet");

    record.ceremony_response = Some(response.clone());
    let gate = gate_with(record.clone(), "", pending_keys());
    let (answer, trace) = gate.sign(&caller(), &body(&record, 2, intent(&session))).await;
    assert!(trace.refusal.is_none(), "{:?}", trace.refusal);
    let signed = signed(&answer);
    assert_eq!(signed.ptp_serial, record.ptp_serial + 1);
    let [p384, mldsa65] = record.op_keys.pending.as_ref().unwrap().public_keys().unwrap();
    let message = bytes::canonical_message(&session);
    bytes::verify_p384(&p384, &message, &signed.p384_der).unwrap();
    bytes::verify_mldsa65(&mldsa65, &message, &signed.mldsa65).unwrap();

    let ordering = recovery_session(&record, &first, &response, true);
    let (refused, _) = gate.sign(&caller(), &body(&record, 3, intent(&ordering))).await;
    assert_eq!(code(&refused), Some(RefusalCode::Content), "the order scope");

    let mut rotation = record.clone();
    rotation.ceremony_order = Some(crate::record::CeremonyKind::OpRotation);
    let (refused, _) = gate_with(rotation.clone(), "", pending_keys())
        .sign(&caller(), &body(&rotation, 4, intent(&session)))
        .await;
    assert_eq!(code(&refused), Some(RefusalCode::Content), "a plain rotation keeps the current pair's sessions");
}

#[tokio::test]
async fn a_recovery_session_needs_the_next_serial_and_the_pending_pair_under_the_current_roots() {
    use crate::local::sample;
    use crate::record::CeremonyKind;
    let (mut record, first) = sample::op_recovery("lp-1").unwrap();
    let (_, response) = sample::ceremony_response(&first).unwrap();
    record.ceremony_response = Some(response.clone());
    let gate = gate_with(record.clone(), "", pending_keys());
    let sign = |id: u8, cert: message_signing::agent_session::CompositeSessionCert| {
        let request = body(
            &record,
            id,
            sign_request::Intent::SessionCert(proto::Canonical {
                bytes: cert.canonical_bytes().unwrap(),
            }),
        );
        let gate = &gate;
        async move {
            let (response, trace) = gate.sign(&caller(), &request).await;
            (code(&response), trace.refusal.map(|r| r.reason).unwrap_or_default())
        }
    };
    let good = recovery_cert(&record, &first, &response);
    assert_eq!(sign(1, good.clone()).await.0, None);

    let mut current_serial = good.clone();
    current_serial.ptp_serial = record.ptp_serial;
    let mut other_dnd = good.clone();
    other_dnd.dnd_serial += 1;
    for (id, (what, cert)) in [("the current hosting serial", current_serial), ("another dnd serial", other_dnd)]
        .into_iter()
        .enumerate()
    {
        let (code, reason) = sign(u8::try_from(id).unwrap() + 2, cert).await;
        assert_eq!(code, Some(RefusalCode::Content), "{what}: {reason}");
        assert!(reason.contains("next hosting serial"), "{what}: {reason}");
    }

    let pending = record.op_keys.pending.clone().unwrap();
    let serial = record.ptp_serial + 1;
    let next_roots = sample::root_pair(sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED).unwrap();
    let mut other_roots = first.clone();
    other_roots.kind = CeremonyKind::RootRotation;
    let canonical = sample::op_cert_canonical(&record, &next_roots, &pending, record.dnd_serial, serial).unwrap();
    other_roots.op_cert_canonical_b64 = Some(STANDARD.encode(canonical));
    let mut current_pair = first.clone();
    let canonical =
        sample::op_cert_canonical(&record, &record.root_keys.current, &record.op_keys.current, record.dnd_serial, serial)
            .unwrap();
    current_pair.op_cert_canonical_b64 = Some(STANDARD.encode(canonical));
    for (id, (what, request)) in [("an op-cert under other roots", other_roots), ("an op-cert of the old pair", current_pair)]
        .into_iter()
        .enumerate()
    {
        let (_, signed) = sample::ceremony_response(&request).unwrap();
        let (code, reason) = sign(u8::try_from(id).unwrap() + 4, recovery_cert(&record, &request, &signed)).await;
        assert_eq!(code, Some(RefusalCode::Content), "{what}: {reason}");
    }
}

#[tokio::test]
async fn a_recovery_signs_nothing_with_the_old_pair() {
    use crate::local::sample;
    let (mut record, first) = sample::op_recovery("lp-1").unwrap();
    record.ceremony_response = Some(sample::ceremony_response(&first).unwrap().1);
    let server = test_keys::ed25519::signing_key(SERVICE);
    record.ledger_service_key = hex::encode(server.verifying_key().to_bytes());
    let gate = gate_with(record.clone(), "", keys(true));
    let (refused, trace) = gate.sign(&caller(), &body(&record, 1, pay_fee(&record, test_keys::seed32(SERVICE)))).await;
    assert_eq!(code(&refused), Some(RefusalCode::PartyState), "{:?}", trace.refusal);

    let mut rotating = record.clone();
    rotating.ceremony_order = Some(crate::record::CeremonyKind::OpRotation);
    let (answer, trace) = gate_with(rotating.clone(), "", keys(true))
        .sign(&caller(), &body(&rotating, 1, pay_fee(&rotating, test_keys::seed32(SERVICE))))
        .await;
    assert!(trace.refusal.is_none(), "a plain rotation still signs with the current pair: {:?}", trace.refusal);
    assert_eq!(signed(&answer).ptp_serial, rotating.ptp_serial);
}

#[tokio::test]
async fn a_lost_pair_is_served_by_its_public_keys_and_recovered_by_the_pending_pair() {
    use crate::local::sample;
    for rotated in [false, true] {
        let (record, first, second) = sample::lost_pair_recovery("lp-1", rotated).unwrap();
        let gate = gate_with(record.clone(), "", pending_keys());
        let request = proto::GetKeysRequest {
            network: "devnet".into(),
            party_id: record.party_id.clone(),
        };
        let served = gate.get_keys(&caller(), &request).await.unwrap();
        assert_eq!((served.party_state.as_str(), served.ceremony_order.as_str()), ("ROTATING_OP", "op_recovery"));
        assert_eq!(hex::encode(&served.op_p384_spki), record.op_keys.current.p384_spki);
        assert_eq!(hex::encode(&served.op_p384_spki_pending), record.op_keys.pending.as_ref().unwrap().p384_spki);
        assert!(served.op_cert_canonical.is_empty() && served.op_cert_root_signature.is_empty());
        assert_eq!(served.root_links.len(), usize::from(rotated), "the links stand without the op-cert");

        let (_, rotation) = sample::verified_op_rotation("lp-1").unwrap();
        for (document, taken) in [(&first, true), (&second, true), (&rotation, false)] {
            let request = proto::CeremonyRequest {
                request_id: vec![9u8; 16],
                network: "devnet".into(),
                party_id: record.party_id.clone(),
                request_json: serde_json::to_vec(document).unwrap(),
            };
            let (_, trace) = gate.submit_ceremony(&caller(), &request).await;
            assert_eq!(trace.refusal.is_none(), taken, "{:?}", trace.refusal);
        }

        let (_, response) = sample::ceremony_response(&first).unwrap();
        let session = recovery_session(&record, &first, &response, false);
        let intent = sign_request::Intent::SessionCert(proto::Canonical { bytes: session.clone() });
        let (answer, trace) = gate.sign(&caller(), &body(&record, 1, intent)).await;
        assert!(trace.refusal.is_none(), "{:?}", trace.refusal);
        let [p384, mldsa65] = record.op_keys.pending.as_ref().unwrap().public_keys().unwrap();
        let message = bytes::canonical_message(&session);
        bytes::verify_p384(&p384, &message, &signed(&answer).p384_der).unwrap();
        bytes::verify_mldsa65(&mldsa65, &message, &signed(&answer).mldsa65).unwrap();

        let transactions = second.topology_transactions().unwrap();
        let hash = crate::topology::topology_transaction_hash(&transactions[0]);
        let (_, response) = sample::ceremony_response(&second).unwrap();
        let by_roots = response.signatures.iter().find(|s| s.covers == hex::encode(hash)).unwrap();
        let change = |id: u8, root_signatures: Vec<proto::RootSignature>| {
            proto::SignRequest {
                request_id: vec![id; 16],
                network: "devnet".into(),
                party_id: record.party_id.clone(),
                intent: Some(sign_request::Intent::Topology(proto::TopologyIntent {
                    transactions: transactions.clone(),
                    ..Default::default()
                })),
                root_signatures,
            }
            .encode_to_vec()
        };
        assert_eq!(code(&gate.sign(&caller(), &change(2, Vec::new())).await.0), Some(RefusalCode::Ceremony));
        let by_roots = proto::RootSignature {
            hash: hash.to_vec(),
            p384_der: STANDARD.decode(&by_roots.p384_der_b64).unwrap(),
            mldsa65: STANDARD.decode(&by_roots.mldsa65_b64).unwrap(),
        };
        let (answer, trace) = gate.sign(&caller(), &change(3, vec![by_roots])).await;
        assert!(trace.refusal.is_none(), "{:?}", trace.refusal);
        assert_eq!(signed(&answer).ptp_serial, record.ptp_serial + 1);
        bytes::verify_p384(&p384, &hash, &signed(&answer).p384_der).unwrap();
        bytes::verify_mldsa65(&mldsa65, &hash, &signed(&answer).mldsa65).unwrap();
    }
}

#[tokio::test]
async fn a_lost_pair_signs_nothing() {
    use crate::local::sample;
    let (mut record, first, second) = sample::lost_pair_recovery("lp-1", false).unwrap();
    record.markets = record_with_market().markets;
    let server = test_keys::ed25519::signing_key(SERVICE);
    record.ledger_service_key = hex::encode(server.verifying_key().to_bytes());
    let head = agent_control::HeadClaim {
        network: Network::Devnet,
        agent_party: record.party().unwrap(),
        agent_key: record.current_agent_key().unwrap(),
        head: None,
        issued_at: agent_control::UtcTime::from_unix_secs(NOW / 1_000_000).unwrap(),
    };
    let head = sign_request::Intent::HeadClaim(proto::Canonical { bytes: head.encode().unwrap() });
    let fee = pay_fee(&record, test_keys::seed32(SERVICE));
    let intents = [("a fee consent", fee), ("a head claim", head), ("a quote", quote(&record, "n-1", ""))];
    let gate = gate_with(record.clone(), "USDCx=50", keys(true));
    for (id, (what, intent)) in (1u8..).zip(intents) {
        let (answer, trace) = gate.sign(&caller(), &body(&record, id, intent)).await;
        assert_eq!(code(&answer), Some(RefusalCode::PartyState), "{what}: {:?}", trace.refusal);
    }

    let (json, response) = sample::ceremony_response(&second).unwrap();
    let mut swapped = record.clone();
    swapped.op_keys.pending = Some(record.op_keys.current.clone());
    let session = recovery_session(&swapped, &first, &sample::ceremony_response(&first).unwrap().1, false);
    let session = sign_request::Intent::SessionCert(proto::Canonical { bytes: session });
    let (answer, trace) = gate.sign(&caller(), &body(&record, 9, session)).await;
    assert_eq!(code(&answer), Some(RefusalCode::Content));
    let reason = trace.refusal.unwrap().reason;
    assert!(reason.contains("operational keys do not match"), "a session of the lost pair: {reason}");

    let closed = crate::ceremony::close(&record, &json, &response).unwrap();
    let request = body(&closed, 1, pay_fee(&closed, test_keys::seed32(SERVICE)));
    let (answer, trace) = gate_with(closed.clone(), "", pending_keys()).sign(&caller(), &request).await;
    assert!(trace.refusal.is_none(), "the new pair signs once the recovery is closed: {:?}", trace.refusal);
    assert_eq!(signed(&answer).ptp_serial, closed.ptp_serial);
}

/// Keys that fail on `on`, or sign another message in its place; `None` is every message.
struct Faulty {
    keys: LocalKeys,
    on: Option<Vec<u8>>,
    fails: bool,
}

impl Faulty {
    fn message(&self, message: &[u8]) -> Result<Vec<u8>> {
        if self.on.as_ref().is_some_and(|on| on != message) {
            return Ok(message.to_vec());
        }
        anyhow::ensure!(!self.fails, "the key is gone");
        Ok([message, b"!"].concat())
    }
}

impl KeyBackend for Faulty {
    async fn sign_p384(&self, key_ref: &str, message: &[u8]) -> Result<Vec<u8>> {
        self.keys.sign_p384(key_ref, &self.message(message)?).await
    }

    async fn sign_mldsa65(&self, key_ref: &str, public_key: &PartyPublicKey, message: &[u8]) -> Result<Vec<u8>> {
        self.keys.sign_mldsa65(key_ref, public_key, &self.message(message)?).await
    }

    async fn sign_quote(&self, key_ref: &str, canonical: &str) -> Result<Vec<u8>> {
        let canonical = String::from_utf8(self.message(canonical.as_bytes())?)?;
        self.keys.sign_quote(key_ref, &canonical).await
    }
}

fn faulty_gate(record: &PartyRecord, on: Option<&[u8]>, fails: bool) -> Gate<Faulty, MemoryStore, RecordCaller, NoApprovals, FixedClock> {
    let store = MemoryStore::default();
    store.put_record(record.clone()).unwrap();
    Gate {
        keys: Faulty {
            keys: keys(true),
            on: on.map(<[u8]>::to_vec),
            fails,
        },
        store,
        auth: RecordCaller,
        approvals: NoApprovals,
        clock: FixedClock(NOW),
        timeouts: Timeouts::default(),
        thresholds: TicketThresholds::parse("USDCx=50").unwrap(),
    }
}

#[tokio::test]
async fn the_operational_and_fee_pairs_are_returned_together_or_not_at_all() {
    let record = record_with_market();
    let both = || Recomputed {
        op: Some(recompute::OpSign {
            message: b"op message".to_vec(),
            slot: OpSlot::Current,
        }),
        fee: Some(b"fee message".to_vec()),
        quote: None,
        subject: Subject::Control,
    };
    let deadline = || Deadline::after(Duration::from_secs(5));
    let signed = gate(record.clone(), "").signatures(&record, &both(), deadline()).await.unwrap();
    for part in [&signed.p384_der, &signed.mldsa65, &signed.fee_p384_der, &signed.fee_mldsa65] {
        assert!(!part.is_empty());
    }
    for (on, fails, expected) in [
        (b"fee message".as_slice(), true, RefusalCode::Unavailable),
        (b"op message", true, RefusalCode::Unavailable),
        (b"fee message", false, RefusalCode::Internal),
        (b"op message", false, RefusalCode::Internal),
    ] {
        let gate = faulty_gate(&record, Some(on), fails);
        let refusal = gate.signatures(&record, &both(), deadline()).await.unwrap_err();
        assert_eq!(refusal.code, expected, "{}: {}", String::from_utf8_lossy(on), refusal.reason);
    }
}

#[tokio::test]
async fn a_quote_signed_over_another_message_is_never_returned() {
    let record = record_with_market();
    let gate = faulty_gate(&record, None, false);
    let (response, trace) = gate.sign(&caller(), &body(&record, 1, quote(&record, "n-1", ""))).await;
    assert_eq!(code(&response), Some(RefusalCode::Internal), "{:?}", trace.refusal);
    let (usage, _) = gate.store.usage(&record.party().unwrap(), NOW).await.unwrap();
    assert_eq!(usage.count(Counter::Quotes), 0, "released");
}

/// A store whose usage has always changed by the time it is reserved.
#[derive(Default)]
struct StaleStore {
    memory: MemoryStore,
    reserves: std::sync::atomic::AtomicUsize,
}

impl GateStore for StaleStore {
    async fn party_record(&self, network: Network, party: &PartyId) -> Result<Option<PartyRecord>> {
        self.memory.party_record(network, party).await
    }

    async fn claim(&self, party: &PartyId, request_id: [u8; 16], body_sha384: [u8; 48], now_micros: i64) -> Result<Claim> {
        self.memory.claim(party, request_id, body_sha384, now_micros).await
    }

    async fn unclaim(&self, party: &PartyId, request_id: [u8; 16]) -> Result<()> {
        self.memory.unclaim(party, request_id).await
    }

    async fn finish(&self, party: &PartyId, request_id: [u8; 16], response: &[u8]) -> Result<()> {
        self.memory.finish(party, request_id, response).await
    }

    async fn usage(&self, party: &PartyId, now_micros: i64) -> Result<(UsageSnapshot, u64)> {
        self.memory.usage(party, now_micros).await
    }

    async fn reserve(&self, _: &PartyId, _: [u8; 16], _: u64, _: &Usage, _: i64) -> Result<Reserved> {
        self.reserves.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Ok(Reserved::Stale)
    }

    async fn release(&self, party: &PartyId, request_id: [u8; 16], usage: &Usage, reserved_at_micros: i64) -> Result<()> {
        self.memory.release(party, request_id, usage, reserved_at_micros).await
    }

    async fn claim_order(&self, party: &PartyId, order_id: [u8; 16], transaction_hash: &[u8], now_micros: i64) -> Result<OrderClaim> {
        self.memory.claim_order(party, order_id, transaction_hash, now_micros).await
    }

    async fn signed_transaction(&self, party: &PartyId, transaction_id: &str, now_micros: i64) -> Result<()> {
        self.memory.signed_transaction(party, transaction_id, now_micros).await
    }

    async fn transaction_signed_at(&self, party: &PartyId, transaction_id: &str) -> Result<Option<i64>> {
        self.memory.transaction_signed_at(party, transaction_id).await
    }

    async fn put_ceremony(&self, party: &PartyId, request_sha256: &str, request_json: &[u8], now_micros: i64) -> Result<()> {
        self.memory.put_ceremony(party, request_sha256, request_json, now_micros).await
    }
}

#[tokio::test]
async fn usage_that_keeps_changing_is_unavailable_and_keeps_the_id_for_its_body() {
    let record = record_with_market();
    let store = StaleStore::default();
    store.memory.put_record(record.clone()).unwrap();
    let gate = Gate {
        keys: keys(true),
        store,
        auth: RecordCaller,
        approvals: NoApprovals,
        clock: FixedClock(NOW),
        timeouts: Timeouts::default(),
        thresholds: TicketThresholds::parse("USDCx=50").unwrap(),
    };
    let request = body(&record, 1, quote(&record, "n-1", ""));
    let (response, trace) = gate.sign(&caller(), &request).await;
    assert_eq!(code(&response), Some(RefusalCode::Unavailable));
    assert!(trace.refusal.unwrap().reason.contains("kept changing"));
    assert_eq!(gate.store.reserves.load(std::sync::atomic::Ordering::SeqCst), RESERVE_ATTEMPTS);
    let (usage, _) = gate.store.usage(&record.party().unwrap(), NOW).await.unwrap();
    assert_eq!(usage.count(Counter::Quotes), 0, "nothing reserved");
    let (retry, trace) = gate.sign(&caller(), &request).await;
    assert_eq!(code(&retry), Some(RefusalCode::Unavailable));
    assert!(!trace.replayed, "the same body runs again");
    let other = body(&record, 1, quote(&record, "n-2", ""));
    assert_eq!(code(&gate.sign(&caller(), &other).await.0), Some(RefusalCode::Replay), "the id keeps its body");
}

#[test]
fn the_trace_shows_what_the_package_pass_found() {
    use tx_verifier::packages::{FindingKind, Location, PackageFinding, PackageReport, Rule};
    let mut trace = Trace::default();
    assert_eq!(
        (
            trace.packages_text().as_str(),
            trace.packages_need_warning()
        ),
        ("-", false)
    );
    trace.packages = Some(PackageReport {
        checked: true,
        findings: Vec::new(),
    });
    assert_eq!(
        (
            trace.packages_text().as_str(),
            trace.packages_need_warning()
        ),
        ("0", false)
    );
    let id = "ab".repeat(32);
    let anchored = PackageFinding {
        rule: Rule::DsoAnchor,
        at: Location::Node("2".into()),
        kind: FindingKind::Anchored,
        template: "Splice.Amulet:Amulet".into(),
        package_id: id.clone(),
        package_name: Some("splice-amulet".into()),
        known_as: None,
    };
    trace.packages = Some(PackageReport {
        checked: true,
        findings: vec![anchored.clone()],
    });
    assert!(
        !trace.packages_need_warning(),
        "an anchored package alone is information"
    );
    assert_eq!(
        trace.packages_text(),
        format!("1 [R2 node 2 anchored Splice.Amulet:Amulet {id} splice-amulet]")
    );
    let unknown = PackageFinding {
        rule: Rule::Unknown,
        kind: FindingKind::Unknown,
        ..anchored.clone()
    };
    trace.packages = Some(PackageReport {
        checked: true,
        findings: vec![anchored, unknown],
    });
    assert!(trace.packages_need_warning());
    assert!(
        trace.packages_text().starts_with("2 [R2 node 2 anchored "),
        "{}",
        trace.packages_text()
    );
}
