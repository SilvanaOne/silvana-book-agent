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

type TestGate = Gate<LocalKeys, MemoryStore, RecordCaller, NoApprovals, FixedClock>;

fn keys(with_quote: bool) -> LocalKeys {
    let mut keys = LocalKeys::default();
    keys.insert("op-p384", LocalKey::p384(&[11u8; 48]).unwrap());
    keys.insert("op-mldsa65", LocalKey::mldsa65(&[12u8; 32]));
    if with_quote {
        keys.insert("quote", LocalKey::quote(&[13u8; 32]).unwrap());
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
    let (retry, _) = gate.sign(&caller(), &request).await;
    assert_eq!(code(&retry), Some(RefusalCode::Unavailable));
    assert_eq!(
        gate.store
            .claim(&record.party().unwrap(), [1u8; 16], [0u8; 48], NOW)
            .await
            .unwrap(),
        Claim::New
    );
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
    let server = ed25519_dalek::SigningKey::from_bytes(&[4u8; 32]);
    record.ledger_service_key = hex::encode(server.verifying_key().to_bytes());
    let gate = gate(record.clone(), "");
    let (response, trace) = gate.sign(&caller(), &body(&record, 1, pay_fee(&record, [4u8; 32]))).await;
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

    let forged = body(&record, 2, pay_fee(&record, [5u8; 32]));
    assert_eq!(code(&gate.sign(&caller(), &forged).await.0), Some(RefusalCode::Content));
}

#[tokio::test]
async fn a_standalone_transaction_fee_consent_needs_a_transaction_signed_lately() {
    let record = record_with_market();
    let party = record.party().unwrap();
    let gate = gate(record.clone(), "");
    let consent = |id: u8| {
        body(
            &record,
            id,
            sign_request::Intent::FeeConsent(proto::FeeConsentIntent {
                kind: "TxFeesAuthorization".into(),
                transaction_id: "tx-1".into(),
                fees_json: r#"[{"type":"agent","desc":"Agent fee","amount":"0.1"}]"#.into(),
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

/// A recovery's pending pair, as the keys hold it once the old pair is gone.
fn pending_keys() -> LocalKeys {
    let mut keys = LocalKeys::default();
    keys.insert("p384-31", LocalKey::p384(&[31u8; 48]).unwrap());
    keys.insert("mldsa65-32", LocalKey::mldsa65(&[32u8; 32]));
    keys
}

/// A session certificate of `record`'s pending pair under the op-cert `first` certifies, with the
/// roots' signature from `response`.
fn recovery_session(record: &PartyRecord, first: &CeremonyRequest, response: &crate::record::CeremonyResponse, order: bool) -> Vec<u8> {
    use fips204::traits::{KeyGen as _, SerDes as _};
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
    let (session, _) = fips204::ml_dsa_65::KG::keygen_from_seed(&[77u8; 32]);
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
        root_links: Vec::new(),
        session_public_key: message_signing::PartyPublicKey::from_ml_dsa_65_raw(&session.into_bytes()).unwrap(),
        scopes: SessionScopes::from_flags(true, true, order),
        not_before: now,
        expires_at: now + 3_600,
        nonce: "ab".repeat(16),
    }
    .canonical_bytes()
    .unwrap()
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
async fn a_recovery_signs_nothing_with_the_old_pair() {
    use crate::local::sample;
    let (mut record, first) = sample::op_recovery("lp-1").unwrap();
    record.ceremony_response = Some(sample::ceremony_response(&first).unwrap().1);
    let server = ed25519_dalek::SigningKey::from_bytes(&[5u8; 32]);
    record.ledger_service_key = hex::encode(server.verifying_key().to_bytes());
    let gate = gate_with(record.clone(), "", keys(true));
    let (refused, trace) = gate.sign(&caller(), &body(&record, 1, pay_fee(&record, [5u8; 32]))).await;
    assert_eq!(code(&refused), Some(RefusalCode::PartyState), "{:?}", trace.refusal);

    let mut rotating = record.clone();
    rotating.ceremony_order = Some(crate::record::CeremonyKind::OpRotation);
    let (answer, trace) = gate_with(rotating.clone(), "", keys(true))
        .sign(&caller(), &body(&rotating, 1, pay_fee(&rotating, [5u8; 32])))
        .await;
    assert!(trace.refusal.is_none(), "a plain rotation still signs with the current pair: {:?}", trace.refusal);
    assert_eq!(signed(&answer).ptp_serial, rotating.ptp_serial);
}
