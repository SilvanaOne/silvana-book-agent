//! The agent's remote signer against the reference signer over a real socket: every intent
//! the agent sends signs, and what a compromised agent could send instead is refused.

mod common;

use std::sync::Arc;

use agent_control::Amount;
use agent_logic::config::AtomicQuoteKey;
use agent_logic::control_store::ControlEnv;
use agent_logic::secret::SealedPartyKey;
use agent_logic::signer::{FeeConsent, OpCertBundle, QuoteIntent, QuoteSigner, RemoteComposite, TxHash};
use atomic_quote::{CanonicalQuoteFields, QuoteSide};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use common::*;
use message_signing::PartyPublicKey;
use message_signing::agent_session::{CompositeSessionCert, SessionScopes};
use sha2::{Digest as _, Sha256};
use orderbook_proto::signer::{self as proto, sign_request};
use rust_decimal::Decimal;
use signing_gate::local::sample;
use signing_gate::record::{
    CeremonyKind, CeremonyRequest, CeremonyResponse, CeremonySubject, Instrument, Market, OpKeys, PartyRecord, PartyState,
};

const DVP_HINT: &str = "cdeb978c2afbb64e";
const VENUE_HINT: &str = "signer-devnet-1";

const MALFORMED: u32 = 1;
const CALLER_CODE: u32 = 2;
const REPLAY: u32 = 3;
const PARTY_STATE: u32 = 4;
const PAUSED: u32 = 5;
const CONTENT: u32 = 6;
const CAP: u32 = 8;
const CEREMONY: u32 = 9;
const QUOTE: u32 = 10;
const TICKET: u32 = 11;

/// Captures moved onto two sample parties: one trades DvPs, one keeps its venue.
struct Moved {
    dvp: PartyRecord,
    venue: PartyRecord,
    propose: Tx,
    accept: Tx,
    create: Tx,
    issue: Tx,
    split: Tx,
    update: Tx,
    /// The venue upkeep with the captured key left in place.
    foreign_create: Tx,
    foreign_update: Tx,
}

fn moved() -> Moved {
    let ns = sample::namespace().unwrap();
    let dvp_party = format!("{DVP_HINT}::{ns}");
    let venue_party = format!("{VENUE_HINT}::{ns}");
    let quote_key = sample::quote_spki_hex(sample::QUOTE_SEED).unwrap();
    let captured_create = Tx::captured("create_atomic_dvp_venue", "create_atomic_dvp_venue-1");
    let captured_update = Tx::captured("update_venue_key", "update_venue_key-1");
    let propose = Tx::captured("propose_dvp", "propose_dvp-1").moved(&dvp_party, &[]);
    let accept = Tx::captured("accept_dvp", "accept_dvp-1").moved(&dvp_party, &[]);
    let create = captured_create.moved(&venue_party, &[(&captured_create.venue_key(), &quote_key)]);
    let update = captured_update.moved(&venue_party, &[(&captured_update.venue_key(), &quote_key)]);
    Moved {
        dvp: trading_party(DVP_HINT, &[&propose, &accept]),
        venue: trading_party(VENUE_HINT, &[&create, &update]),
        issue: Tx::captured("issue_tickets", "issue_tickets-1").moved(&venue_party, &[]),
        split: Tx::captured("split_holdings", "split_holdings-1").moved(&venue_party, &[]),
        foreign_create: captured_create.moved(&venue_party, &[]),
        foreign_update: captured_update.moved(&venue_party, &[]),
        propose,
        accept,
        create,
        update,
    }
}

/// Signs `tx` as the agent does: the transaction and its own fee consent in one call.
fn sign_tx(
    agent: &Agent,
    record: &PartyRecord,
    tx: &Tx,
    transaction_id: &str,
    hash: TxHash,
) -> anyhow::Result<agent_logic::signer::SignedTransaction> {
    let expectation = tx.expectation_json();
    let context = tx.context(&expectation, transaction_id);
    let consent = FeeConsent::Transaction {
        party_id: &record.party_id,
        transaction_id,
        fees_json: &tx.fees_json,
    };
    let auth = agent.authorization();
    agent
        .signer
        .sign_transaction_with_fees(&auth, &hash, &context, Some(&consent))
}

fn own_hash(tx: &Tx) -> TxHash {
    TxHash::self_computed(tx.hash).unwrap()
}

#[test]
fn every_transaction_kind_signs_with_its_fee_consent() {
    let m = moved();
    let signer = Signer::start("tx", &[&m.dvp, &m.venue], "");
    for (record, txs) in [
        (&m.dvp, vec![&m.propose, &m.accept]),
        (&m.venue, vec![&m.create, &m.issue, &m.split, &m.update]),
    ] {
        let agent = signer.agent(record);
        let keys = op_keys(record);
        for tx in txs {
            let transaction_id = format!("tx-{}", tx.id);
            let signed = sign_tx(&agent, record, tx, &transaction_id, own_hash(tx))
                .unwrap_or_else(|e| panic!("{}: {e:#}", tx.id));
            assert_eq!(signed.party_signatures.len(), 2, "{}", tx.id);
            for (signature, key) in signed.party_signatures.iter().zip(&keys) {
                message_signing::verify_canton_hash_signature(key, &tx.hash, &signature.signature).unwrap();
            }
            assert_eq!(signed.fee_signatures.map(|s| s.len()), Some(2), "{}", tx.id);

            let consent = FeeConsent::Transaction {
                party_id: &record.party_id,
                transaction_id: &transaction_id,
                fees_json: &tx.fees_json,
            };
            let again = agent
                .signer
                .sign_fee_consent_multi(&agent.authorization(), &consent)
                .unwrap_or_else(|e| panic!("{}: standalone consent: {e:#}", tx.id));
            assert_eq!(again.len(), 2);
        }
    }
}

#[test]
fn a_transaction_signs_only_as_the_signer_rebuilds_it() {
    let m = moved();
    let signer = Signer::start("rebuild", &[&m.dvp, &m.venue], "");
    let agent = signer.agent(&m.dvp);

    let proposal = m.propose.expectation["ProposeDvp"]["proposal_id"].as_str().unwrap().to_owned();
    let other = format!("{}{}", &proposal[..proposal.len() - 1], if proposal.ends_with('0') { '1' } else { '0' });
    let altered = m.propose.swapped(&[(&proposal, &other)]);
    let err = sign_tx(&agent, &m.dvp, &altered, "tx-altered", own_hash(&altered)).err().unwrap();
    assert_eq!(code(&err), Some(CONTENT), "altered after hashing: {err:#}");

    let err = sign_tx(&agent, &m.dvp, &m.issue, "tx-other-party", own_hash(&m.issue)).err().unwrap();
    assert_eq!(code(&err), Some(CONTENT), "another party's transaction: {err:#}");

    let auth = agent.authorization();
    let err = agent.signer.sign_transaction(&auth, &own_hash(&m.propose)).err().unwrap();
    assert!(code(&err).is_none() && err.to_string().contains("needs the transaction"), "{err:#}");
    let fallback = TxHash::server_fallback(&m.propose.hash).unwrap();
    let err = sign_tx(&agent, &m.dvp, &m.propose, "tx-fallback", fallback).err().unwrap();
    assert!(code(&err).is_none() && err.to_string().contains("not computed locally"), "{err:#}");

    let raw = signer.raw();
    let mut bare = m.propose.intent("tx-bare", false);
    if let sign_request::Intent::Transaction(t) = &mut bare {
        t.prepared_transaction.clear();
    }
    assert_eq!(refused(&raw.sign(request(&m.dvp, 1, bare))), Some(MALFORMED), "a hash alone");

    let first = raw.sign(request(&m.dvp, 2, m.propose.intent("tx-2", true)));
    let first_signed = signed(&first);
    assert!(!first_signed.fee_p384_der.is_empty() && !first_signed.fee_mldsa65.is_empty());
    assert_eq!(raw.sign(request(&m.dvp, 2, m.propose.intent("tx-2", true))), first, "a retry");
    let reused = raw.sign(request(&m.dvp, 2, m.propose.intent("tx-3", true)));
    assert_eq!(refused(&reused), Some(REPLAY), "another body under a used id");

    let mut mainnet = request(&m.dvp, 3, m.propose.intent("tx-4", false));
    mainnet.network = "mainnet".into();
    assert_eq!(refused(&raw.sign(mainnet)), Some(CALLER_CODE), "another network");
    let mut stranger = request(&m.dvp, 4, m.propose.intent("tx-5", false));
    stranger.party_id = format!("{DVP_HINT}::1220{}", "a".repeat(64));
    assert_eq!(refused(&raw.sign(stranger)), Some(CALLER_CODE), "another party");
}

#[test]
fn lock_and_multicall_kinds_and_foreign_venue_keys_are_refused() {
    let m = moved();
    let signer = Signer::start("kinds", &[&m.dvp, &m.venue], "");
    let raw = signer.raw();
    let party = m.dvp.party_id.clone();
    let as_kind = |id: u8, expectation: serde_json::Value| {
        let mut tx = m.propose.clone();
        tx.expectation = expectation;
        raw.sign(request(&m.dvp, id, tx.intent("tx-kind", false)))
    };
    let lock = serde_json::json!({ "LockHoldings": {
        "party": party, "amount": "10", "instrument_id": "Amulet", "context": "lock"
    }});
    let multicall = serde_json::json!({ "ExecuteMulticall": { "party": party, "op_count": 2 } });
    for (id, (what, expectation)) in [("lock", lock), ("multicall", multicall)].into_iter().enumerate() {
        let response = as_kind(u8::try_from(id).unwrap() + 1, expectation);
        assert!(matches!(refused(&response), Some(CONTENT | 7)), "{what}: {response:?}");
    }

    let agent = signer.agent(&m.venue);
    for tx in [&m.foreign_create, &m.foreign_update] {
        let err = sign_tx(&agent, &m.venue, tx, "tx-foreign", own_hash(tx)).err().unwrap();
        assert_eq!(code(&err), Some(CONTENT), "{}: a venue under another key: {err:#}", tx.id);
    }
}

fn pay_fee(agent: &Agent, record: &PartyRecord, session: &str, amount: &str) -> anyhow::Result<()> {
    let fees = fees(amount);
    let consent = FeeConsent::PayFee {
        party_id: &record.party_id,
        session_id: session,
        proposal_id: "proposal-1",
        fee_type: "dvp",
        fees_json: &fees,
    };
    let server = ledger_signature(&consent.canonical());
    agent
        .signer
        .sign_pay_fee_consent_multi(&agent.authorization(), &consent, &server)
        .map(|signatures| assert_eq!(signatures.len(), 2))
}

#[test]
fn fee_consents_need_the_server_s_signature_or_a_transaction_signed_here() {
    let record = composite("fees");
    let signer = Signer::start("fees", &[&record], "");
    let agent = signer.agent(&record);
    pay_fee(&agent, &record, "session-1", "0.5").unwrap();

    let fees = fees("0.5");
    let consent = FeeConsent::PayFee {
        party_id: &record.party_id,
        session_id: "session-2",
        proposal_id: "proposal-1",
        fee_type: "dvp",
        fees_json: &fees,
    };
    let forged = ledger_signature(b"another schedule");
    let err = agent
        .signer
        .sign_pay_fee_consent_multi(&agent.authorization(), &consent, &forged)
        .err().unwrap();
    assert_eq!(code(&err), Some(CONTENT), "a schedule the server did not sign: {err:#}");
    let unsigned = proto::FeeConsentIntent {
        kind: "PayFeeAuthorization".into(),
        session_id: "session-3".into(),
        proposal_id: "proposal-1".into(),
        fee_type: "dvp".into(),
        fees_json: fees.clone(),
        ..proto::FeeConsentIntent::default()
    };
    let response = signer.raw().sign(request(&record, 1, sign_request::Intent::FeeConsent(unsigned)));
    assert_eq!(refused(&response), Some(MALFORMED), "no server signature");

    let standalone = FeeConsent::Transaction {
        party_id: &record.party_id,
        transaction_id: "never-signed-here",
        fees_json: &fees,
    };
    let err = agent
        .signer
        .sign_fee_consent_multi(&agent.authorization(), &standalone)
        .err().unwrap();
    assert_eq!(code(&err), Some(CONTENT), "a transaction the signer did not sign: {err:#}");
}

#[test]
fn caps_hold_per_operation_per_day_and_under_concurrency() {
    let mut capped = composite("capped");
    with_rules(&mut capped, |rules| {
        rules.fees.cc_per_consent = Some(Amount::parse("2").unwrap());
        rules.fees.cc_per_day = Some(Amount::parse("3").unwrap());
    });
    let mut burst = composite("burst");
    with_rules(&mut burst, |rules| rules.fees.cc_per_day = Some(Amount::parse("3").unwrap()));
    let m = moved();
    let mut venue = m.venue.clone();
    venue.count_caps.issue_tickets_per_day = 1;
    let signer = Signer::start("caps", &[&capped, &burst, &venue], "");

    let agent = signer.agent(&capped);
    let err = pay_fee(&agent, &capped, "over", "2.5").err().unwrap();
    assert_eq!(code(&err), Some(CAP), "over the per-consent cap: {err:#}");
    for n in 1..=3 {
        pay_fee(&agent, &capped, &format!("day-{n}"), "1").unwrap();
    }
    let err = pay_fee(&agent, &capped, "day-4", "1").err().unwrap();
    assert_eq!(code(&err), Some(CAP), "over the daily cap: {err:#}");

    let agent = Arc::new(signer.agent(&burst));
    let threads: Vec<_> = (0..8)
        .map(|n| {
            let agent = Arc::clone(&agent);
            let burst = burst.clone();
            std::thread::Builder::new()
                .spawn(move || pay_fee(&agent, &burst, &format!("burst-{n}"), "1").map_err(|e| code(&e)))
                .unwrap()
        })
        .collect();
    let results: Vec<_> = threads.into_iter().map(|t| t.join().unwrap()).collect();
    let signed_now = results.iter().filter(|r| r.is_ok()).count();
    assert!(signed_now <= 3, "more consents than the daily cap allows: {results:?}");
    assert!(results.iter().all(|r| matches!(r, Ok(()) | Err(Some(CAP | 12)))), "{results:?}");
    let mut total = signed_now;
    for n in 0..8 {
        match pay_fee(&agent, &burst, &format!("after-{n}"), "1") {
            Ok(()) => total += 1,
            Err(e) => {
                assert_eq!(code(&e), Some(CAP), "{e:#}");
                break;
            }
        }
    }
    assert_eq!(total, 3, "the daily cap is reached exactly");

    let agent = signer.agent(&venue);
    sign_tx(&agent, &venue, &m.issue, "tx-issue-1", own_hash(&m.issue)).unwrap();
    let err = sign_tx(&agent, &venue, &m.issue, "tx-issue-2", own_hash(&m.issue)).err().unwrap();
    assert_eq!(code(&err), Some(CAP), "a second ticket batch in a day: {err:#}");
}

fn quote_fields<'a>(
    record: &'a PartyRecord,
    market: &'a Market,
    nonce: &'a str,
    quote_amount: &str,
    ticket: &'a str,
    valid_secs: i64,
) -> CanonicalQuoteFields<'a> {
    let now = now_micros();
    CanonicalQuoteFields {
        lp: &record.party_id,
        provider: &record.venue_provider,
        pair: &market.pair_name,
        base_admin: &market.base.admin,
        base_id: &market.base.id,
        quote_admin: &market.quote.admin,
        quote_instr_id: &market.quote.id,
        user: USER,
        side: QuoteSide::Buy,
        base_amount: Decimal::from_str_exact("100").unwrap(),
        quote_amount: Decimal::from_str_exact(quote_amount).unwrap(),
        quote_nonce: nonce,
        created_at_micros: now - 1_000_000,
        valid_until_micros: now + valid_secs * 1_000_000,
        ticket_id: ticket,
        lp_fees: None,
    }
}

const USER: &str = "user::12207777777777777777777777777777777777777777777777777777777777777777";

struct Quotes<'a> {
    agent: &'a Agent,
    signer: QuoteSigner,
}

impl<'a> Quotes<'a> {
    fn new(agent: &'a Agent) -> Self {
        let key = AtomicQuoteKey::remote(Arc::clone(&agent.remote)).unwrap();
        let signer = QuoteSigner::new(key, Arc::clone(agent.signer.guard()));
        Self { agent, signer }
    }

    fn ask(
        &self,
        record: &PartyRecord,
        market: &Market,
        nonce: &str,
        amount: &str,
        ticket: &str,
        valid_secs: i64,
    ) -> anyhow::Result<String> {
        let fields = quote_fields(record, market, nonce, amount, ticket, valid_secs);
        let intent = QuoteIntent {
            quote_id: nonce,
            market_id: &market.market_id,
            side: "BUY",
            base_amount: "100",
            quote_amount: amount,
            user_party: USER,
            lp_fee: None,
        };
        self.agent.block_on(self.signer.authorize_and_sign(&intent, &fields))
    }
}

fn quoting_party(hint: &str) -> PartyRecord {
    let mut record = composite(hint);
    let usdcx = Instrument {
        admin: format!("registry::1220{}", "e".repeat(64)),
        id: "USDCx".into(),
    };
    let usdt = Instrument {
        id: "USDT".into(),
        ..usdcx.clone()
    };
    for quote in [usdcx, usdt] {
        record.markets.push(Market {
            market_id: format!("CC-{}", quote.id),
            pair_name: format!("CC/{}", quote.id),
            base: record.cc.clone(),
            quote,
        });
    }
    record.quote_limits.max_validity_secs = 300;
    record.quote_limits.max_per_minute = 3;
    record
}

#[test]
fn quotes_sign_within_their_limits_and_thresholds() {
    let record = quoting_party("quoter");
    let signer = Signer::start("quotes", &[&record], "USDCx=50");
    let agent = signer.agent(&record);
    let quotes = Quotes::new(&agent);
    assert_eq!(quotes.signer.pub_spki_hex(), sample::quote_spki_hex(sample::QUOTE_SEED).unwrap());
    let (usdcx, usdt) = (&record.markets[0], &record.markets[1]);

    let der = quotes.ask(&record, usdcx, "q-1", "15.5", "", 60).unwrap();
    let canonical = atomic_quote::build_canonical_message(&quote_fields(&record, usdcx, "q-1", "15.5", "", 60)).unwrap();
    assert!(!der.is_empty() && canonical.contains("\nquote_nonce=q-1\n"));
    let refusal = |result: anyhow::Result<String>| code(&result.err().unwrap());
    assert_eq!(refusal(quotes.ask(&record, usdcx, "q-2", "60", "", 60)), Some(TICKET), "over the threshold");
    quotes.ask(&record, usdcx, "q-3", "60", "ticket-1", 60).unwrap();
    assert_eq!(refusal(quotes.ask(&record, usdt, "q-4", "1", "", 60)), Some(TICKET), "an unlisted instrument");
    assert_eq!(refusal(quotes.ask(&record, usdcx, "q-5", "15.5", "", 400)), Some(QUOTE), "valid too long");
    quotes.ask(&record, usdcx, "q-6", "15.5", "", 60).unwrap();
    assert_eq!(refusal(quotes.ask(&record, usdcx, "q-7", "15.5", "", 60)), Some(CAP), "over the rate");
}

#[test]
fn a_paused_party_signs_unwinds_and_upkeep_but_never_trades() {
    let m = moved();
    let (mut dvp, mut venue) = (m.dvp.clone(), m.venue.clone());
    dvp.paused = true;
    venue.paused = true;
    let signer = Signer::start("paused", &[&dvp, &venue], "USDC=1000");
    let agent = signer.agent(&venue);
    sign_tx(&agent, &venue, &m.update, "tx-update", own_hash(&m.update)).unwrap();
    sign_tx(&agent, &venue, &m.issue, "tx-issue", own_hash(&m.issue)).unwrap();
    let err = sign_tx(&agent, &venue, &m.create, "tx-create", own_hash(&m.create)).err().unwrap();
    assert_eq!(code(&err), Some(PAUSED), "a new venue: {err:#}");
    let quotes = Quotes::new(&agent);
    let err = quotes.ask(&venue, &venue.markets[0], "q-1", "15.5", "ticket-1", 60).err().unwrap();
    assert_eq!(code(&err), Some(PAUSED), "a quote: {err:#}");
    agent.signer.sign_session_cert(&session_cert(&venue, now_secs(), 3600)).unwrap();

    let agent = signer.agent(&dvp);
    let err = sign_tx(&agent, &dvp, &m.propose, "tx-propose", own_hash(&m.propose)).err().unwrap();
    assert_eq!(code(&err), Some(PAUSED), "a trade: {err:#}");
}

#[test]
fn session_certificates_follow_the_op_cert() {
    let mut record = composite("session");
    let signer = Signer::start("session", &[&record], "");
    let agent = signer.agent(&record);
    let now = now_secs();
    let cert = session_cert(&record, now, 3600);
    let signature = agent.signer.sign_session_cert(&cert).unwrap();
    assert!(!signature.signature_b64.is_empty());

    let raw = signer.raw();
    let session = |id: u8, bytes: Vec<u8>| raw.sign(request(&record, id, sign_request::Intent::SessionCert(proto::Canonical { bytes })));
    let text = String::from_utf8(cert.clone()).unwrap();
    let longer = text.replace(&format!("\nexpires_at={}\n", now + 3600), &format!("\nexpires_at={}\n", now + 3601));
    assert_ne!(longer, text);
    assert_eq!(refused(&session(1, longer.into_bytes())), Some(CONTENT), "a TTL over 3600 s");
    let mut ahead = record.clone();
    ahead.ptp_serial = 2;
    assert_eq!(refused(&session(2, session_cert(&ahead, now, 3600))), Some(CONTENT), "another serial");

    record.ptp_serial = 2;
    record.op_cert = Some(sample::op_cert(&record).unwrap());
    signer.put(&record);
    let keys = agent.remote.refresh().unwrap();
    assert_eq!(keys.ptp_serial, 2);
    let err = agent.signer.sign_session_cert(&cert).err().unwrap();
    assert_eq!(code(&err), Some(CONTENT), "a stale op-cert serial: {err:#}");
    agent.signer.sign_session_cert(&session_cert(&record, now, 3600)).unwrap();
}

#[test]
fn control_objects_sign_only_for_the_party_s_own_log() {
    let record = composite("control");
    let other = composite("stranger");
    let signer = Signer::start("control", &[&record, &other], "");
    let agent = signer.agent(&record);
    let key = record.current_agent_key().unwrap();
    let claim = agent_control::HeadClaim {
        network: agent_control::Network::Devnet,
        agent_party: party(&record),
        agent_key: key.clone(),
        head: None,
        issued_at: at(*LOG_START),
    };
    agent.signer.sign_head_claim(&claim).unwrap();

    let raw = signer.raw();
    let (genesis, state) = genesis(&record);
    let entry = second_entry(&state);
    let response = raw.sign(request(&record, 1, sign_request::Intent::ControlEntry(proto::Canonical { bytes: entry.clone() })));
    let s = signed(&response);
    assert_signed_by(&op_keys(&record), &entry, &s.p384_der, &s.mldsa65);
    let oversized = vec![b'x'; agent_control::MAX_ENTRY_BYTES + 1];
    let response = raw.sign(request(&record, 2, sign_request::Intent::ControlEntry(proto::Canonical { bytes: oversized })));
    assert_eq!(refused(&response), Some(MALFORMED), "an oversized entry");
    let response = raw.sign(request(&record, 3, sign_request::Intent::ControlEntry(proto::Canonical { bytes: genesis })));
    assert_eq!(refused(&response), Some(CEREMONY), "the first entry");
    let next = PartyRecord::agent_key(&record.root_keys.current, &next_op_keys()).unwrap();
    let rotation = rotation_entry(&state, next, 2);
    let response = raw.sign(request(&record, 4, sign_request::Intent::ControlEntry(proto::Canonical { bytes: rotation })));
    assert_eq!(refused(&response), Some(CEREMONY), "a key rotation");
    let response = raw.sign(request(&other, 5, sign_request::Intent::ControlEntry(proto::Canonical { bytes: entry })));
    assert_eq!(refused(&response), Some(CONTENT), "another party's entry");

    let receipt = agent_control::Receipt {
        network: agent_control::Network::Devnet,
        agent_party: party(&record),
        agent_key: key,
        subject: agent_control::ReceiptSubject::Policy(agent_control::Hash32([7; 32])),
        subject_hash: agent_control::Hash32([7; 32]),
        outcome: agent_control::ReceiptOutcome::Refused,
        update_id: None,
        reason_code: Some(4117),
        code_source: Some(agent_control::CodeSource::Agent),
        log_seq: 1,
        issued_at: at(*LOG_START),
    }
    .encode()
    .unwrap();
    let response = raw.sign(request(&record, 6, sign_request::Intent::Receipt(proto::Canonical { bytes: receipt.clone() })));
    signed(&response);
    let response = raw.sign(request(&other, 7, sign_request::Intent::Receipt(proto::Canonical { bytes: receipt })));
    assert_eq!(refused(&response), Some(CONTENT), "another party's receipt");
}

fn op_pair(p384_seed: u8, mldsa65_seed: u8, suffix: &str) -> OpKeys {
    OpKeys {
        p384_ref: format!("op-p384{suffix}"),
        mldsa65_ref: format!("op-mldsa65{suffix}"),
        p384_spki: sample::p384_spki_hex(p384_seed).unwrap(),
        mldsa65_spki: sample::mldsa65_spki_hex(mldsa65_seed).unwrap(),
    }
}

fn next_op_keys() -> OpKeys {
    op_pair(NEXT_OP_P384_SEED, NEXT_OP_MLDSA65_SEED, "-next")
}

#[test]
fn ceremony_intents_need_their_order_and_the_roots() {
    let mut record = composite("ceremony");
    let signer = Signer::start("ceremony", &[&record], "");
    let raw = signer.raw();
    let (genesis, state) = genesis(&record);
    let party_id = record.party_id.clone();
    let with_roots = |id: u8, intent: sign_request::Intent, roots: Vec<proto::RootSignature>| proto::SignRequest {
        request_id: vec![id; 16],
        network: "devnet".into(),
        party_id: party_id.clone(),
        intent: Some(intent),
        root_signatures: roots,
    };
    let genesis_intent = || sign_request::Intent::ControlGenesis(proto::Canonical { bytes: genesis.clone() });
    let topology = sign_request::Intent::Topology(proto::TopologyIntent {
        transactions: vec![vec![1; 64]],
        ..proto::TopologyIntent::default()
    });

    for (id, intent) in [(1, genesis_intent()), (2, topology)] {
        let response = raw.sign(with_roots(id, intent, vec![root_signed_entry(&genesis)]));
        assert_eq!(refused(&response), Some(CEREMONY), "no order: {id}");
    }

    record.ceremony_order = Some(CeremonyKind::Genesis);
    signer.put(&record);
    let response = raw.sign(with_roots(3, genesis_intent(), Vec::new()));
    assert_eq!(refused(&response), Some(CEREMONY), "no root signatures");
    let response = raw.sign(with_roots(4, genesis_intent(), vec![root_signed_entry(b"another entry")]));
    assert_eq!(refused(&response), Some(CEREMONY), "the roots signed something else");
    let (stale, _) = genesis_at(&record, *LOG_START - 86_400);
    let stale_intent = sign_request::Intent::ControlGenesis(proto::Canonical { bytes: stale.clone() });
    let response = raw.sign(with_roots(10, stale_intent, vec![root_signed_entry(&stale)]));
    assert_eq!(refused(&response), Some(CEREMONY), "a genesis entry more than a day old");
    let response = raw.sign(with_roots(5, genesis_intent(), vec![root_signed_entry(&genesis)]));
    let s = signed(&response);
    assert_signed_by(&op_keys(&record), &genesis, &s.p384_der, &s.mldsa65);

    record.ceremony_order = Some(CeremonyKind::OpRotation);
    record.state = PartyState::RotatingOp;
    record.op_keys.pending = Some(next_op_keys());
    signer.put(&record);
    let pending_key = PartyRecord::agent_key(&record.root_keys.current, &next_op_keys()).unwrap();
    let rotate = |id: u8, bytes: &[u8], roots: Vec<proto::RootSignature>| {
        raw.sign(with_roots(id, sign_request::Intent::RotationEntry(proto::Canonical { bytes: bytes.to_vec() }), roots))
    };
    let unknown = PartyRecord::agent_key(&record.root_keys.current, &op_pair(41, 42, "-unknown")).unwrap();
    let elsewhere = rotation_entry(&state, unknown, 2);
    assert_eq!(refused(&rotate(6, &elsewhere, vec![root_signed_entry(&elsewhere)])), Some(CEREMONY), "not the pending pair");
    let skipped = rotation_entry(&state, pending_key.clone(), 3);
    assert_eq!(refused(&rotate(7, &skipped, vec![root_signed_entry(&skipped)])), Some(CEREMONY), "another serial");
    let ahead = rotation_entry_at(&state, pending_key.clone(), 2, *LOG_START + 3600 + 600);
    assert_eq!(refused(&rotate(11, &ahead, vec![root_signed_entry(&ahead)])), Some(CEREMONY), "dated ahead");
    let rotation = rotation_entry(&state, pending_key, 2);
    assert_eq!(refused(&rotate(8, &rotation, Vec::new())), Some(CEREMONY), "no root signatures");
    let response = rotate(9, &rotation, vec![root_signed_entry(&rotation)]);
    let s = signed(&response);
    let next = next_op_keys().public_keys().unwrap();
    assert_signed_by(&next, &rotation, &s.p384_der, &s.mldsa65);
    assert_eq!(s.ptp_serial, record.ptp_serial + 1);
}

/// The op-cert bundle a recovery's pending pair opens sessions under: the request's op-cert and
/// the roots' signature over it from `response`.
fn recovery_bundle(request: &CeremonyRequest, response: &CeremonyResponse) -> OpCertBundle {
    let canonical = request.op_cert_canonical_b64.clone().unwrap();
    let covers = hex::encode(Sha256::digest(STANDARD.decode(&canonical).unwrap()));
    let signature = response
        .signatures
        .iter()
        .find(|s| s.subject == CeremonySubject::OpCert && s.covers.eq_ignore_ascii_case(&covers))
        .unwrap();
    let framed = message_signing::encode_composite_p384_mldsa65_signature(
        &STANDARD.decode(&signature.p384_der_b64).unwrap(),
        &STANDARD.decode(&signature.mldsa65_b64).unwrap(),
    )
    .unwrap();
    OpCertBundle {
        op_cert_canonical_b64: canonical,
        op_cert_sig_b64: STANDARD.encode(framed),
        root_links: Vec::new(),
    }
}

/// A session certificate of the pending pair under `bundle`, at the next hosting serial.
fn pending_session_cert(record: &PartyRecord, bundle: &OpCertBundle, scopes: SessionScopes) -> Vec<u8> {
    let [op_p384, op_mldsa65] = next_op_keys().public_keys().unwrap();
    let session = hex::decode(sample::mldsa65_spki_hex(0x5e).unwrap()).unwrap();
    let not_before = now_secs();
    CompositeSessionCert {
        network: record.network.clone(),
        party_id: record.party_id.clone(),
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial + 1,
        op_p384_public_key: op_p384,
        op_mldsa65_public_key: op_mldsa65,
        op_cert_canonical: STANDARD.decode(&bundle.op_cert_canonical_b64).unwrap(),
        op_cert_root_signature: STANDARD.decode(&bundle.op_cert_sig_b64).unwrap(),
        root_links: Vec::new(),
        session_public_key: PartyPublicKey::from_bytes(&session).unwrap(),
        scopes,
        not_before,
        expires_at: not_before + 3600,
        nonce: "0123456789abcdef0123456789abcdef".into(),
    }
    .canonical_bytes()
    .unwrap()
}

#[test]
fn a_recovery_completes_with_the_roots_and_the_new_pair_alone() {
    let mut record = composite("recover");
    record.hosting = sample::one_host();
    record.state = PartyState::RotatingOp;
    record.ceremony_order = Some(CeremonyKind::OpRecovery);
    record.op_keys.pending = Some(next_op_keys());
    let signer = Signer::start_without_current_op_keys("recover", &[&record]);
    let agent = signer.agent(&record);
    let err = agent.signer.sign_session_cert(&session_cert(&record, now_secs(), 3600)).err().unwrap();
    assert_eq!(code(&err), Some(CONTENT), "the old pair opens no session: {err:#}");

    let (_, first) = sample::op_recovery("recover").unwrap();
    let (first_json, first_response) = sample::ceremony_response(&first).unwrap();
    agent.remote.submit_ceremony(&first_json).unwrap();
    let bundle = recovery_bundle(&first, &first_response);
    let [root_p384, root_mldsa65] = record.root_keys.current.public_keys().unwrap();
    let (PartyPublicKey::EcP384(root_p384), PartyPublicKey::MlDsa65(root_mldsa65)) = (root_p384, root_mldsa65) else {
        panic!("not a composite root pair");
    };
    let connect = || {
        RemoteComposite::connect_recovery(
            &signer.socket(),
            agent_control::Network::Devnet,
            &record.party_id,
            root_p384,
            root_mldsa65,
            bundle.clone(),
        )
    };
    let view = connect().unwrap();
    assert_eq!(view.keys().ptp_serial, record.ptp_serial + 1);
    let pending = agent_logic::signer::resolve_with(
        SealedPartyKey::RemoteCompositeP384MlDsa65(Arc::clone(&view)),
        &ControlEnv::default(),
    )
    .unwrap();
    let recovery_scopes = SessionScopes::from_flags(true, true, false);
    let err = pending
        .sign_session_cert(&pending_session_cert(&record, &bundle, recovery_scopes))
        .err()
        .unwrap();
    assert_eq!(code(&err), Some(CEREMONY), "before the roots answer: {err:#}");

    record.ceremony_response = Some(first_response);
    signer.put(&record);
    pending
        .sign_session_cert(&pending_session_cert(&record, &bundle, recovery_scopes))
        .unwrap();
    let err = pending
        .sign_session_cert(&pending_session_cert(&record, &bundle, SessionScopes::all()))
        .err()
        .unwrap();
    assert_eq!(code(&err), Some(CONTENT), "a recovery session never orders: {err:#}");

    let (_, second) = sample::verified_op_recovery_change("recover").unwrap();
    assert_eq!(second.op_cert_canonical_b64, first.op_cert_canonical_b64);
    let (second_json, second_response) = sample::ceremony_response(&second).unwrap();
    agent.remote.submit_ceremony(&second_json).unwrap();
    record.ceremony_response = Some(second_response.clone());
    signer.put(&record);
    pending
        .sign_session_cert(&pending_session_cert(&record, &bundle, recovery_scopes))
        .unwrap();

    let next = next_op_keys().public_keys().unwrap();
    let pair = {
        let [PartyPublicKey::EcP384(p384), PartyPublicKey::MlDsa65(mldsa65)] = next.clone() else {
            panic!("not a composite pair");
        };
        (p384, mldsa65)
    };
    let (_, state) = genesis(&record);
    let pending_key = PartyRecord::agent_key(&record.root_keys.current, &next_op_keys()).unwrap();
    let rotation = rotation_entry(&state, pending_key, 2);
    let (p384_der, mldsa65) = agent
        .remote
        .sign_rotation_entry(&rotation, root_signed_entry(&rotation), &pair)
        .unwrap();
    assert_signed_by(&next, &rotation, &p384_der, &mldsa65);
    let [tx]: [Vec<u8>; 1] = second.topology_transactions().unwrap().try_into().unwrap();
    let hash = signing_gate::topology::topology_transaction_hash(&tx);
    let (p384_der, mldsa65) = agent
        .remote
        .sign_topology(vec![tx], vec![root_signature(&hash, &hash)], &hash, &pair)
        .unwrap();
    assert_signed_by(&next, &hash, &p384_der, &mldsa65);

    let closed = signing_gate::ceremony::close(&record, &second_json, &second_response).unwrap();
    signer.put(&closed);
    assert!(connect().is_err(), "no recovery is ordered once closed");
    let after = signer.agent(&closed);
    assert_eq!(after.remote.keys().ptp_serial, record.ptp_serial + 1);
    after.signer.sign_session_cert(&session_cert(&closed, now_secs(), 3600)).unwrap();
}

#[test]
fn an_onboarding_request_signs_only_while_provisioning() {
    let mut record = composite("onboarding");
    record.state = PartyState::Provisioning;
    record.op_cert = None;
    let signer = Signer::start("onboard", &[&record], "");
    let agent = signer.agent(&record);
    let fingerprints = |keys: [message_signing::PartyPublicKey; 2]| {
        let mut fps = keys.map(|k| k.canton_fingerprint());
        fps.sort();
        fps.join(",")
    };
    let roots = fingerprints(record.root_keys.current.public_keys().unwrap());
    let ops = fingerprints(op_keys(&record));
    let registration = |op_keys: &str| {
        format!(
            "msg_type=RegisterCompositeAgentRequest\nparty_hint=onboarding\nroot_threshold=2\nroot_keys={roots}\nop_threshold=2\nop_keys={op_keys}\n"
        )
        .into_bytes()
    };
    agent.signer.sign_request(&registration(&ops)).unwrap();
    let err = agent.signer.sign_request(&registration(&roots)).err().unwrap();
    assert_eq!(code(&err), Some(CONTENT), "another op pair: {err:#}");

    record.state = PartyState::Active;
    record.op_cert = Some(sample::op_cert(&record).unwrap());
    signer.put(&record);
    let err = agent.signer.sign_request(&registration(&ops)).err().unwrap();
    assert_eq!(code(&err), Some(PARTY_STATE), "an onboarded party: {err:#}");
}

#[test]
fn another_caller_gets_no_other_party_s_keys() {
    let own = composite("own");
    let mut theirs = composite("theirs");
    theirs.caller = "lp-02-signer".into();
    let signer = Signer::start("callers", &[&own, &theirs], "");
    let raw = signer.raw();
    let keys = raw.get_keys("devnet", &own.party_id).unwrap();
    assert_eq!(hex::encode(&keys.op_p384_spki), own.op_keys.current.p384_spki);
    let status = raw.get_keys("devnet", &theirs.party_id).err().unwrap();
    assert_eq!(status.code(), tonic::Code::PermissionDenied);
    assert_eq!(status.message(), "request refused (code 2)");
    assert!(Agent::connect(&signer.socket(), &theirs).is_err());
    let cert = session_cert(&theirs, now_secs(), 3600);
    let response = raw.sign(request(&theirs, 1, sign_request::Intent::SessionCert(proto::Canonical { bytes: cert })));
    assert_eq!(refused(&response), Some(CALLER_CODE));
}
