use message_signing::agent_session::RootRotationLink;

use super::*;
use crate::local::sample;

fn next_pair() -> crate::record::OpKeys {
    sample::op_pair(sample::NEXT_OP_P384_SEED, sample::NEXT_OP_MLDSA65_SEED).unwrap()
}

fn next_roots() -> RootKeys {
    sample::root_pair(sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED).unwrap()
}

/// The P-384 DER and ML-DSA-65 signatures over `message` by roots no record names.
fn other_roots_signature(message: &[u8]) -> (String, String) {
    use fips204::traits::Signer as _;
    use p384::ecdsa::signature::Signer as _;
    let p384_key = test_keys::p384::signing_key("signing_gate.ceremony.other_root_p384");
    let der: p384::ecdsa::Signature = p384_key.try_sign(message).unwrap();
    let (_, mldsa65_key) = test_keys::mldsa65::keypair("signing_gate.ceremony.other_root_mldsa65");
    let signature = mldsa65_key.try_sign(message, &[]).unwrap();
    (STANDARD.encode(der.to_der().as_bytes()), STANDARD.encode(signature))
}

/// The SPKI in hex of a P-384 key no record names.
fn other_op_p384_spki() -> String {
    hex::encode(test_keys::p384::spki_der("signing_gate.ceremony.other_op_p384"))
}

#[test]
fn an_op_rotation_closes_into_the_pending_pair() {
    let (record, request) = sample::verified_op_rotation("lp-1").unwrap();
    record.check().unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    assert_eq!(response.signatures.len(), 2, "the transaction and the op-cert");
    let parsed = check_response(&json, &response).unwrap();
    check_against_record(&parsed, &record).unwrap();

    let closed = close(&record, &json, &response).unwrap();
    assert_eq!(closed.state, PartyState::Active);
    assert_eq!(closed.ceremony_order, None);
    assert_eq!(closed.op_keys.current, next_pair());
    assert_eq!(closed.op_keys.previous.as_ref(), Some(&record.op_keys.current));
    assert_eq!(closed.op_keys.pending, None);
    assert_eq!((closed.dnd_serial, closed.ptp_serial), (1, 2));
    assert_eq!(
        closed.op_cert.as_ref().map(|c| &c.canonical_b64),
        request.op_cert_canonical_b64.as_ref()
    );
    closed.check_chain().unwrap();
}

#[test]
fn a_response_must_answer_its_request_and_cover_all_of_it() {
    let (_, request) = sample::op_rotation("lp-1").unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();

    let mut other = response.clone();
    other.request_sha256 = "0".repeat(64);
    assert!(check_response(&json, &other).is_err(), "another request");

    let mut forged = response.clone();
    let (p384_der_b64, mldsa65_b64) = other_roots_signature(&signables(&request).unwrap()[0].message);
    forged.signatures[0].p384_der_b64 = p384_der_b64;
    forged.signatures[0].mldsa65_b64 = mldsa65_b64;
    assert!(check_response(&json, &forged).is_err(), "other roots");

    let mut short = response.clone();
    short.signatures.retain(|s| s.subject != CeremonySubject::ControlEntry);
    assert!(check_response(&json, &short).is_err(), "a missing signature");

    let mut elsewhere = response.clone();
    elsewhere.signatures[0].covers = "ab".repeat(34);
    assert!(check_response(&json, &elsewhere).is_err(), "covers nothing");

    let mut repeated = response.clone();
    repeated.signatures.push(response.signatures[0].clone());
    assert!(check_response(&json, &repeated).is_err(), "repeated");

    let mut pending = response.clone();
    pending.signatures[0].signer = RootSlot::Pending;
    assert!(check_response(&json, &pending).is_err(), "no pending roots");
}

#[test]
fn a_request_must_be_the_ceremony_the_record_orders() {
    let (record, request) = sample::op_rotation("lp-1").unwrap();
    check_against_record(&request, &record).unwrap();

    let mut unordered = record.clone();
    unordered.ceremony_order = None;
    assert!(check_against_record(&request, &unordered).is_err(), "no order");

    let mut elsewhere = request.clone();
    elsewhere.party_id = sample::composite_record("lp-2").unwrap().party_id;
    assert!(check_against_record(&elsewhere, &record).is_err(), "another party");

    let mut other_pair = request.clone();
    other_pair.keys.new_op_p384_spki = Some(other_op_p384_spki());
    assert!(check_against_record(&other_pair, &record).is_err(), "another pending pair");

    let mut no_pair = request.clone();
    no_pair.keys.new_op_mldsa65_spki = None;
    assert!(check_against_record(&no_pair, &record).is_err(), "half a pair");

    let mut serials = request.clone();
    serials.ptp_serial = 2;
    assert!(check_against_record(&serials, &record).is_err(), "other serials");

    let mut hosts = request.clone();
    hosts.hosting.confirmation_threshold = hosts.hosting.confirmation_threshold.saturating_add(1);
    assert!(check_against_record(&hosts, &record).is_err(), "other hosts");

    let host = |uid: &str| crate::record::Host {
        participant_uid: uid.into(),
        permission: 2,
        onboarding: false,
    };
    let mut two_hosts = record.clone();
    two_hosts.hosting.hosts = vec![host("PAR::a::1220aaaa"), host("PAR::b::1220bbbb")];
    let mut reordered = request;
    reordered.hosting.hosts = vec![host("PAR::b::1220bbbb"), host("PAR::a::1220aaaa")];
    check_against_record(&reordered, &two_hosts).unwrap();
    reordered.hosting.hosts.pop();
    assert!(check_against_record(&reordered, &two_hosts).is_err(), "a host fewer");
}

#[test]
fn a_root_rotation_registers_its_link_and_the_new_roots() {
    let mut record = sample::composite_record("lp-1").unwrap();
    record.root_keys.pending = Some(next_roots());
    record.state = PartyState::RotatingRoot;
    record.ceremony_order = Some(CeremonyKind::RootRotation);
    record.check().unwrap();

    let [old_p384, old_mldsa65] = record.root_keys.current.public_keys().unwrap();
    let [new_p384, new_mldsa65] = next_roots().public_keys().unwrap();
    let link = RootRotationLink {
        network: record.network.clone(),
        party_id: record.party_id.clone(),
        from_dnd_serial: 1,
        to_dnd_serial: 2,
        old_root_p384_public_key: old_p384,
        old_root_mldsa65_public_key: old_mldsa65,
        new_root_p384_public_key: new_p384,
        new_root_mldsa65_public_key: new_mldsa65,
        issued_at: sample::OP_CERT_ISSUED_AT,
    }
    .canonical_bytes()
    .unwrap();
    let (_, request) = sample::verified_root_rotation("lp-1").unwrap();
    assert_eq!(request.root_link_canonical_b64, Some(STANDARD.encode(link)));
    let (json, response) = sample::ceremony_response(&request).unwrap();

    let closed = close(&record, &json, &response).unwrap();
    assert_eq!(closed.root_keys.current, next_roots());
    assert_eq!(closed.root_keys.previous.as_ref(), Some(&record.root_keys.current));
    assert_eq!(closed.root_links.len(), 1);
    assert_eq!((closed.dnd_serial, closed.ptp_serial), (2, 1));
    closed.check_chain().unwrap();

    let message = signables(&request)
        .unwrap()
        .into_iter()
        .find(|s| s.subject == CeremonySubject::OpCert)
        .unwrap()
        .message;
    let (p384_der_b64, mldsa65_b64) =
        sample::root_signature(sample::ROOT_P384_SEED, sample::ROOT_MLDSA65_SEED, &message).unwrap();
    let mut by_old_roots = response.clone();
    for signature in &mut by_old_roots.signatures {
        if signature.subject == CeremonySubject::OpCert {
            signature.signer = RootSlot::Current;
            signature.p384_der_b64 = p384_der_b64.clone();
            signature.mldsa65_b64 = mldsa65_b64.clone();
        }
    }
    assert!(close(&record, &json, &by_old_roots).is_err(), "the new op-cert needs the new roots");
}

#[test]
fn onboarding_certifies_the_first_serials() {
    let (record, request) = sample::verified_onboarding("lp-1").unwrap();
    record.check().unwrap();
    record.check_chain().unwrap();
    verify_request(&request).unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    assert_eq!(response.signatures.len(), 5, "each transaction and the op-cert");

    let closed = close(&record, &json, &response).unwrap();
    assert_eq!(closed.state, PartyState::Active);
    assert_eq!((closed.dnd_serial, closed.ptp_serial), (1, 1));
    closed.check_chain().unwrap();
}

#[test]
fn onboarding_is_at_the_first_serials_and_dated_near_the_signers_clock() {
    let (_, request) = sample::verified_onboarding("lp-1").unwrap();
    let mut early = request.clone();
    early.dnd_serial = 0;
    early.ptp_serial = 0;
    assert!(verify_request(&early).unwrap_err().to_string().contains("serials 1/1"));
    check_fresh(&request, 1_800_000_200).unwrap();
    assert!(check_fresh(&request, 1_800_000_000 + 86_401).is_err(), "an op-cert issued over a day ago");
    assert!(check_fresh(&request, 1_800_000_100 - 301).is_err(), "a request dated ahead of the clock");
    let (_, rotation) = sample::verified_op_rotation("lp-1").unwrap();
    check_fresh(&rotation, 0).unwrap();
}

#[test]
fn a_genesis_from_the_agents_invite_is_checked_as_one_from_a_link_code() {
    let (record, request) = sample::genesis_by_invite("lp-1", 1_800_000_000).unwrap();
    verify_request(&request).unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    let closed = close(&record, &json, &response).unwrap();
    assert_eq!((closed.state, closed.ceremony_order), (PartyState::Active, None));
}

#[test]
fn genesis_closes_its_order_and_keeps_the_op_cert() {
    let (record, request) = sample::genesis("lp-1", 1_800_000_000).unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    assert_eq!(response.signatures.len(), 1);
    let closed = close(&record, &json, &response).unwrap();
    assert_eq!(closed.ceremony_order, None);
    assert_eq!(closed.op_cert, record.op_cert);
    assert_eq!((closed.dnd_serial, closed.ptp_serial), (record.dnd_serial, record.ptp_serial));
}

#[test]
fn the_owner_s_keys_close_into_the_record_and_count_from_one() {
    let (record, request) = sample::owner_keys("lp-1", &["alice"]).unwrap();
    verify_request(&request).unwrap();
    assert_eq!(owner_keys_of(&request).unwrap().unwrap().number, 1);
    let (json, response) = sample::ceremony_response(&request).unwrap();
    assert_eq!(response.signatures.len(), 1, "the current roots sign the statement alone");
    let first = close(&record, &json, &response).unwrap();
    assert_eq!((first.state, first.ceremony_order), (PartyState::Active, None));
    assert_eq!((first.dnd_serial, first.ptp_serial), (record.dnd_serial, record.ptp_serial));
    assert_eq!((&first.op_cert, &first.op_keys), (&record.op_cert, &record.op_keys));
    let held = first.confirmed_owner_keys().unwrap().unwrap();
    assert_eq!((held.number, held.keys), (1, BTreeSet::from([sample::owner_key("alice")])));

    let second = sample::with_owner_keys(&first, &["bob", "carol"]).unwrap();
    let held = second.confirmed_owner_keys().unwrap().unwrap();
    assert_eq!((held.number, held.keys.len()), (2, 2));
    assert!(!held.keys.contains(&sample::owner_key("alice")), "a new statement takes the place of the old one");

    // The first statement, and another one of the number held, close no more.
    for mut reopened in [first, second] {
        reopened.ceremony_order = Some(CeremonyKind::OwnerKeys);
        let refused = close(&reopened, &json, &response).unwrap_err().to_string();
        assert!(refused.contains("has number 1, not the record's next"), "{refused}");
    }
}

#[test]
fn an_owner_keys_request_carries_only_its_statement() {
    let (record, request) = sample::owner_keys("lp-1", &["alice", "bob"]).unwrap();
    check_against_record(&request, &record).unwrap();
    let genesis = sample::genesis("lp-1", 1_800_000_000).unwrap().1;
    let elsewhere = sample::owner_keys("lp-2", &["alice"]).unwrap().1;
    let statement = |edit: &dyn Fn(&mut OwnerKeys)| {
        let mut statement = owner_keys_of(&request).unwrap().unwrap();
        edit(&mut statement);
        Some(STANDARD.encode(statement.encode()))
    };
    type Edit<'a> = Box<dyn Fn(&mut CeremonyRequest) + 'a>;
    let edits: [(&str, Edit<'_>); 10] = [
        ("no statement", Box::new(|r| r.owner_keys_canonical_b64 = None)),
        ("a transaction", Box::new(|r| r.topology_transactions_b64 = vec![STANDARD.encode(b"tx")])),
        ("an entry", Box::new(|r| r.control_entry_b64 = genesis.control_entry_b64.clone())),
        ("an op-cert", Box::new(|r| r.op_cert_canonical_b64 = record.op_cert.as_ref().map(|c| c.canonical_b64.clone()))),
        ("another serial", Box::new(|r| r.new_ptp_serial = Some(2))),
        ("another party's statement", Box::new(|r| r.owner_keys_canonical_b64 = elsewhere.owner_keys_canonical_b64.clone())),
        ("another network's statement", Box::new(|r| r.owner_keys_canonical_b64 = statement(&|s| s.network = Network::Mainnet))),
        ("another namespace serial's statement", Box::new(|r| r.owner_keys_canonical_b64 = statement(&|s| s.dnd_serial = 2))),
        ("a statement without keys", Box::new(|r| r.owner_keys_canonical_b64 = statement(&|s| s.keys.clear()))),
        ("another kind", Box::new(|r| r.kind = CeremonyKind::Genesis)),
    ];
    for (what, edit) in edits {
        let mut other = request.clone();
        edit(&mut other);
        assert!(verify_request(&other).is_err(), "{what}");
    }
    let mut rotation = sample::verified_op_rotation("lp-1").unwrap().1;
    verify_request(&rotation).unwrap();
    rotation.owner_keys_canonical_b64 = request.owner_keys_canonical_b64.clone();
    assert!(verify_request(&rotation).is_err(), "a rotation with a statement");

    let mut unordered = record.clone();
    unordered.ceremony_order = None;
    assert!(check_against_record(&request, &unordered).is_err(), "no order");
    let mut rotating = record;
    rotating.state = PartyState::RotatingOp;
    assert!(owner_keys_request(&rotating, &BTreeSet::from([[1; 32]]), 0).is_err(), "while it rotates");
}

#[test]
fn a_statement_needs_both_halves_of_the_current_roots() {
    let (record, request) = sample::owner_keys("lp-1", &["alice"]).unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    let message = &signables(&request).unwrap()[0].message;
    let (p384_der_b64, mldsa65_b64) = other_roots_signature(message);
    type Edit<'a> = Box<dyn Fn(&mut CeremonySignature) + 'a>;
    let edits: [(&str, Edit<'_>); 4] = [
        ("another P-384 root", Box::new(|s| s.p384_der_b64 = p384_der_b64.clone())),
        ("another ML-DSA-65 root", Box::new(|s| s.mldsa65_b64 = mldsa65_b64.clone())),
        ("no P-384 half", Box::new(|s| s.p384_der_b64.clear())),
        ("no ML-DSA-65 half", Box::new(|s| s.mldsa65_b64.clear())),
    ];
    for (what, edit) in edits {
        let mut other = response.clone();
        edit(&mut other.signatures[0]);
        assert!(close(&record, &json, &other).is_err(), "{what}");
    }
    close(&record, &json, &response).unwrap();
}

#[test]
fn a_root_rotation_leaves_the_old_statement_without_effect() {
    let (record, request) = sample::verified_root_rotation("lp-1").unwrap();
    let held = sample::with_owner_keys(&sample::composite_record("lp-1").unwrap(), &["alice"]).unwrap();
    let mut rotating = record;
    rotating.owner_keys = held.owner_keys.clone();
    assert_eq!(rotating.confirmed_owner_keys().unwrap().unwrap().number, 1, "until the rotation closes");
    let (json, response) = sample::ceremony_response(&request).unwrap();
    let closed = close(&rotating, &json, &response).unwrap();
    assert_eq!(closed.owner_keys, held.owner_keys);
    assert_eq!(closed.confirmed_owner_keys().unwrap(), None);
    let next = owner_keys_request(&closed, &BTreeSet::from([sample::owner_key("alice")]), 0).unwrap();
    let next = owner_keys_of(&next).unwrap().unwrap();
    assert_eq!((next.dnd_serial, next.number), (2, 1), "the number starts again under the new serial");
}

#[test]
fn a_hosting_change_closes_into_its_hosts_and_the_next_op_cert() {
    for kind in [CeremonyKind::HostingAdd, CeremonyKind::HostingRemove, CeremonyKind::HostingThreshold] {
        let (record, request) = sample::verified_hosting("lp-1", kind).unwrap();
        record.check().unwrap();
        verify_request(&request).unwrap();
        check_against_record(&request, &record).unwrap();
        let (json, response) = sample::ceremony_response(&request).unwrap();
        assert_eq!(response.signatures.len(), 2, "{kind:?}: the transaction and the op-cert");
        let closed = close(&record, &json, &response).unwrap();
        assert_eq!(closed.hosting, request.hosting, "{kind:?}");
        assert_eq!((closed.dnd_serial, closed.ptp_serial), (1, 2), "{kind:?}");
        assert_eq!(closed.op_cert.as_ref().map(|c| &c.canonical_b64), request.op_cert_canonical_b64.as_ref());
        assert_eq!(closed.op_keys, record.op_keys, "{kind:?}: the pair stays");
        closed.check_chain().unwrap();

        // The next ceremony starts from the serials the hosting change left.
        let mut rotating = closed.clone();
        rotating.op_keys.pending = Some(next_pair());
        rotating.state = PartyState::RotatingOp;
        rotating.ceremony_order = Some(CeremonyKind::OpRotation);
        let mut rotation = sample::ceremony_request(&rotating, CeremonyKind::OpRotation);
        rotation.keys.new_op_p384_spki = Some(next_pair().p384_spki);
        rotation.keys.new_op_mldsa65_spki = Some(next_pair().mldsa65_spki);
        assert_eq!((rotation.dnd_serial, rotation.ptp_serial), (1, 2));
        check_against_record(&rotation, &rotating).unwrap();
    }
}

#[test]
fn a_hosting_change_carries_its_transaction_and_the_next_op_cert() {
    let (record, request) = sample::verified_hosting("lp-1", CeremonyKind::HostingThreshold).unwrap();
    verify_request(&request).unwrap();

    let mut other = request.clone();
    other.op_cert_canonical_b64 = None;
    assert!(verify_request(&other).is_err(), "no op-cert");
    let mut other = request.clone();
    other.op_cert_canonical_b64 = record.op_cert.as_ref().map(|c| c.canonical_b64.clone());
    assert!(verify_request(&other).is_err(), "the op-cert at the current serial");
    let mut other = request.clone();
    let cert = sample::op_cert_canonical(&record, &record.root_keys.current, &next_pair(), 1, 2).unwrap();
    other.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
    assert!(verify_request(&other).is_err(), "an op-cert for another pair");
    let mut other = request.clone();
    other.hosting.confirmation_threshold = 1;
    assert!(verify_request(&other).is_err(), "other hosts than the transaction's");
    let mut other = request.clone();
    other.control_entry_b64 = Some(STANDARD.encode(b"an entry"));
    assert!(verify_request(&other).is_err(), "an entry");
    let mut other = request.clone();
    other.party_id = format!("lp-2::{}", record.party_id.split_once("::").unwrap().1);
    assert!(verify_request(&other).is_err(), "another party");
}

#[test]
fn close_verifies_the_request_the_roots_answered() {
    // A request whose fields the roots never signed: the signed transaction is the real one,
    // the hosts beside it are not.
    let (record, request) = sample::verified_hosting("lp-1", CeremonyKind::HostingAdd).unwrap();
    let mut forged = request.clone();
    forged.hosting.hosts.truncate(1);
    forged.hosting.hosts.push(crate::record::Host {
        participant_uid: "PAR::taken::1220dddd".into(),
        permission: 2,
        onboarding: false,
    });
    let (json, response) = sample::ceremony_response(&forged).unwrap();
    check_response(&json, &response).unwrap();
    assert!(check_held(&record, &json, &response).is_err());
    assert!(close(&record, &json, &response).is_err());
}

#[test]
fn a_hosting_request_has_the_shape_of_its_kind() {
    use crate::record::Host;
    let host = |uid: &str, permission: i32| Host {
        participant_uid: uid.into(),
        permission,
        onboarding: false,
    };
    let shaped = |kind: CeremonyKind, edit: &dyn Fn(&mut crate::record::Hosting)| {
        let (record, mut request) = sample::verified_hosting("lp-1", kind).unwrap();
        edit(&mut request.hosting);
        check_against_record(&request, &record)
    };
    shaped(CeremonyKind::HostingAdd, &|_| {}).unwrap();
    assert!(shaped(CeremonyKind::HostingAdd, &|h| h.hosts.push(host("PAR::fourth::1220eeee", 2))).is_err(), "two more");
    assert!(shaped(CeremonyKind::HostingAdd, &|h| { h.hosts.remove(0); }).is_err(), "one swapped");
    assert!(shaped(CeremonyKind::HostingAdd, &|h| h.confirmation_threshold = 4).is_err(), "a threshold above the hosts");
    shaped(CeremonyKind::HostingRemove, &|_| {}).unwrap();
    assert!(shaped(CeremonyKind::HostingRemove, &|h| h.hosts = vec![host("PAR::taken::1220dddd", 2)]).is_err(), "swapped");
    assert!(shaped(CeremonyKind::HostingRemove, &|h| h.hosts[0].permission = 3).is_err(), "no confirming host");
    shaped(CeremonyKind::HostingThreshold, &|_| {}).unwrap();
    assert!(shaped(CeremonyKind::HostingThreshold, &|h| h.confirmation_threshold = 1).is_err(), "the same threshold");
    assert!(shaped(CeremonyKind::HostingThreshold, &|h| h.confirmation_threshold = 0).is_err(), "a zero threshold");
    assert!(shaped(CeremonyKind::HostingThreshold, &|h| h.confirmation_threshold = 3).is_err(), "above the hosts");
    assert!(
        shaped(CeremonyKind::HostingThreshold, &|h| h.hosts[1] = host("PAR::taken::1220dddd", 2)).is_err(),
        "a host swapped under a threshold change"
    );
    assert!(
        shaped(CeremonyKind::HostingThreshold, &|h| h.hosts.push(h.hosts[0].clone())).is_err(),
        "a host listed twice"
    );
}

#[test]
fn a_hosting_request_names_the_record_s_hosts_before_it() {
    let (record, request) = sample::verified_hosting("lp-1", CeremonyKind::HostingRemove).unwrap();
    verify_request(&request).unwrap();
    check_against_record(&request, &record).unwrap();

    let mut unnamed = request.clone();
    unnamed.hosting_before = None;
    assert!(verify_request(&unnamed).is_err(), "no hosts before");
    let mut dressed = request.clone();
    if let Some(before) = dressed.hosting_before.as_mut() {
        before.hosts[1].participant_uid = "PAR::taken::1220dddd".into();
    }
    verify_request(&dressed).unwrap();
    assert!(check_against_record(&dressed, &record).is_err(), "hosts before that the record does not name");

    let (_, mut rotation) = sample::verified_op_rotation("lp-1").unwrap();
    rotation.hosting_before = Some(rotation.hosting.clone());
    assert!(verify_request(&rotation).is_err(), "an op rotation names no hosts before it");
}

#[test]
fn the_chain_anchors_the_roots_to_the_namespace() {
    let record = sample::composite_record("lp-1").unwrap();
    record.check_chain().unwrap();

    let mut swapped = record.clone();
    swapped.root_keys.current = next_roots();
    assert!(swapped.check_chain().is_err(), "roots the op-cert does not name");

    let mut new_pair = record.clone();
    new_pair.op_keys.current = next_pair();
    assert!(new_pair.check_chain().is_err(), "a pair the op-cert does not certify");

    let mut provisioning = record.clone();
    provisioning.state = PartyState::Provisioning;
    provisioning.op_cert = None;
    provisioning.check_chain().unwrap();
    provisioning.party_id = format!("lp-1::1220{}", "b".repeat(64));
    assert!(provisioning.check_chain().is_err(), "another namespace");

    sample::record().unwrap().check_chain().unwrap();
    let mut placeholder = record.clone();
    placeholder.op_cert = Some(crate::record::OpCert {
        canonical_b64: STANDARD.encode(b"op-cert"),
        root_signature_b64: STANDARD.encode(b"sig"),
    });
    assert!(placeholder.check_chain().is_err(), "a placeholder op-cert");
}

fn encoded(txs: &[Vec<u8>]) -> Vec<String> {
    txs.iter().map(|tx| STANDARD.encode(tx)).collect()
}

#[test]
fn a_root_rotation_needs_both_roots_on_its_topology_and_entry() {
    use CeremonySubject as S;
    for subject in [S::TopologyHash, S::ControlEntry, S::RootLink] {
        assert_eq!(required_signers(CeremonyKind::RootRotation, subject), [RootSlot::Current, RootSlot::Pending]);
    }
    assert_eq!(required_signers(CeremonyKind::RootRotation, S::OpCert), [RootSlot::Pending]);
    assert_eq!(required_signers(CeremonyKind::OpRotation, S::ControlEntry), [RootSlot::Current]);
}

#[test]
fn an_op_rotation_request_is_verified_before_it_is_signed() {
    let (record, request) = sample::verified_op_rotation("lp-1").unwrap();
    verify_request(&request).unwrap();
    let new_ops = next_pair().public_keys().unwrap();
    let ptp = |serial: u32, ops: &[PartyPublicKey; 2]| {
        topology::fixtures::make_composite_p2p(&request.party_id, serial, ops, &sample::active_host(), 1).0
    };

    let mut other = request.clone();
    other.topology_transactions_b64 = encoded(&[ptp(3, &new_ops)]);
    assert!(verify_request(&other).is_err(), "another serial");
    let current = record.op_keys.current.public_keys().unwrap();
    other.topology_transactions_b64 = encoded(&[ptp(2, &current)]);
    assert!(verify_request(&other).is_err(), "not the new pair");

    let mut other = request.clone();
    let cert = sample::op_cert_canonical(&record, &record.root_keys.current, &next_pair(), 1, 3).unwrap();
    other.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
    assert!(verify_request(&other).is_err(), "an op-cert for other serials");
    let cert = sample::op_cert_canonical(&record, &record.root_keys.current, &record.op_keys.current, 1, 2).unwrap();
    other.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
    assert!(verify_request(&other).is_err(), "an op-cert for the old pair");

    let mut other = request.clone();
    other.keys.new_op_mldsa65_spki = None;
    assert!(verify_request(&other).is_err(), "half a pair");
    let mut other = request.clone();
    other.control_entry_b64 = Some(STANDARD.encode(b"not an entry"));
    assert!(verify_request(&other).is_err(), "an entry that does not decode");
    let mut other = request.clone();
    other.new_ptp_serial = Some(3);
    assert!(verify_request(&other).is_err(), "a skipped serial");
    let mut other = request.clone();
    other.kind = CeremonyKind::HostingAdd;
    assert!(verify_request(&other).is_err(), "keys of another kind");
}

#[test]
fn a_root_rotation_request_carries_the_new_roots_link_and_op_cert() {
    let (record, request) = sample::verified_root_rotation("lp-1").unwrap();
    verify_request(&request).unwrap();
    let [old_p384, old_mldsa65] = record.root_keys.current.public_keys().unwrap();
    let new_roots = next_roots().public_keys().unwrap();
    let link = |from: u32| {
        RootRotationLink {
            network: record.network.clone(),
            party_id: record.party_id.clone(),
            from_dnd_serial: from,
            to_dnd_serial: from + 1,
            old_root_p384_public_key: old_p384.clone(),
            old_root_mldsa65_public_key: old_mldsa65.clone(),
            new_root_p384_public_key: new_roots[0].clone(),
            new_root_mldsa65_public_key: new_roots[1].clone(),
            issued_at: sample::OP_CERT_ISSUED_AT,
        }
        .canonical_bytes()
        .unwrap()
    };
    assert_eq!(request.root_link_canonical_b64, Some(STANDARD.encode(link(1))));

    let mut other = request.clone();
    other.root_link_canonical_b64 = Some(STANDARD.encode(link(2)));
    assert!(verify_request(&other).is_err(), "a link from another serial");
    let mut other = request.clone();
    other.root_link_canonical_b64 = None;
    assert!(verify_request(&other).is_err(), "no link");
    let mut other = request.clone();
    let cert = sample::op_cert_canonical(&record, &record.root_keys.current, &record.op_keys.current, 2, 1).unwrap();
    other.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
    assert!(verify_request(&other).is_err(), "an op-cert under the old roots");
    let mut other = request.clone();
    other.topology_transactions_b64.pop();
    assert!(verify_request(&other).is_err(), "no namespace transaction");
}

#[test]
fn the_verified_samples_close() {
    for (record, request) in [
        sample::verified_op_rotation("lp-1").unwrap(),
        sample::verified_root_rotation("lp-1").unwrap(),
    ] {
        record.check().unwrap();
        verify_request(&request).unwrap();
        let (json, response) = sample::ceremony_response(&request).unwrap();
        let parsed = check_response(&json, &response).unwrap();
        check_against_record(&parsed, &record).unwrap();
        close(&record, &json, &response).unwrap().check_chain().unwrap();
    }
}

#[test]
fn a_carried_entry_must_reach_the_control_service_within_its_day() {
    let made: u64 = 1_800_000_000;
    let (record, mut request) = sample::genesis("lp-1", made as i64).unwrap();
    verify_request(&request).unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    close(&record, &json, &response).unwrap();
    let mut without = request.clone();
    without.control_entry_b64 = None;
    assert_eq!(entry_deadline(&without).unwrap(), None);
    ensure_entry_time_left(&without, u64::MAX).unwrap();

    let deadline = made + 86_400;
    assert_eq!(entry_deadline(&request).unwrap(), Some(deadline));
    assert_eq!(utc_text(deadline), "2027-01-16T08:00:00Z");
    ensure_entry_time_left(&request, made).unwrap();
    ensure_entry_time_left(&request, deadline - ENTRY_UPLOAD_MARGIN_SECS).unwrap();
    let late = ensure_entry_time_left(&request, deadline - ENTRY_UPLOAD_MARGIN_SECS + 1).unwrap_err();
    assert!(late.to_string().contains("2027-01-16T08:00:00Z"), "{late:#}");

    request.control_entry_b64 = Some(STANDARD.encode(b"not an entry"));
    assert!(entry_deadline(&request).is_err());
}

#[test]
fn a_recovery_holds_its_op_cert_stage_and_closes_on_the_change() {
    let (record, first) = sample::op_recovery("lp-1").unwrap();
    record.check().unwrap();
    verify_request(&first).unwrap();
    assert_eq!(recovery_stage(&first), Some(RecoveryStage::OpCert));
    let (json, response) = sample::ceremony_response(&first).unwrap();
    assert_eq!(response.signatures.len(), 1, "the op-cert alone");
    let held = check_held(&record, &json, &response).unwrap();
    assert_eq!(held, first);
    let refused = close(&record, &json, &response).unwrap_err();
    assert!(refused.to_string().contains("second stage"), "{refused:#}");

    let (record, second) = sample::verified_op_recovery_change("lp-1").unwrap();
    verify_request(&second).unwrap();
    assert_eq!(recovery_stage(&second), Some(RecoveryStage::Change));
    let (json, response) = sample::ceremony_response(&second).unwrap();
    let mut unanswered = record.clone();
    unanswered.ceremony_response = None;
    assert!(close(&unanswered, &json, &response).is_err(), "no answer to the first stage");
    let closed = close(&record, &json, &response).unwrap();
    assert_eq!(closed.state, PartyState::Active);
    assert_eq!(closed.ceremony_order, None);
    assert_eq!(closed.op_keys.current, next_pair());
    assert_eq!(closed.op_keys.previous.as_ref(), Some(&record.op_keys.current));
    assert_eq!((closed.dnd_serial, closed.ptp_serial), (1, 2));
    closed.check_chain().unwrap();
    assert_eq!(recovery_stage(&sample::verified_op_rotation("lp-1").unwrap().1), None);
}

#[test]
fn a_recovery_of_a_lost_pair_closes_without_a_previous_pair() {
    for rotated in [false, true] {
        let (record, first, second) = sample::lost_pair_recovery("lp-1", rotated).unwrap();
        record.check().unwrap();
        record.check_chain().unwrap();
        verify_request(&first).unwrap();
        let (json, response) = sample::ceremony_response(&first).unwrap();
        check_held(&record, &json, &response).unwrap();
        assert!(close(&record, &json, &response).is_err(), "the first stage is held");

        verify_request(&second).unwrap();
        let (json, response) = sample::ceremony_response(&second).unwrap();
        let mut unanswered = record.clone();
        unanswered.ceremony_response = None;
        assert!(close(&unanswered, &json, &response).is_err(), "no answer to the first stage");
        let mut unlinked = record.clone();
        unlinked.dnd_serial += 1;
        assert!(close(&unlinked, &json, &response).is_err(), "another namespace serial");

        let closed = close(&record, &json, &response).unwrap();
        assert_eq!((closed.state, closed.ceremony_order), (PartyState::Active, None));
        assert_eq!(closed.op_keys, KeySlots { current: next_pair(), pending: None, previous: None });
        assert_eq!((closed.dnd_serial, closed.ptp_serial), (if rotated { 2 } else { 1 }, 2));
        assert_eq!(closed.op_cert.as_ref().map(|c| &c.canonical_b64), second.op_cert_canonical_b64.as_ref());
        assert_eq!(closed.root_links, record.root_links);
        closed.check().unwrap();
        closed.check_chain().unwrap();
    }
}

#[test]
fn a_statement_made_for_the_record_after_a_ceremony_is_taken_once_it_is_closed() {
    let (onboarding, first) = sample::verified_onboarding("lp-1").unwrap();
    let mut cases = vec![(onboarding, first, (1, 1))];
    for rotated in [false, true] {
        let (record, _, second) = sample::lost_pair_recovery("lp-1", rotated).unwrap();
        let serials = (record.dnd_serial, record.ptp_serial + 1);
        cases.push((record, second, serials));
    }
    for (record, last, serials) in cases {
        let mut after = record.clone();
        (after.state, after.ceremony_order, after.ceremony_response) = (PartyState::Active, None, None);
        (after.dnd_serial, after.ptp_serial) = serials;
        if let Some(pending) = after.op_keys.pending.take() {
            after.op_keys.current = pending;
        }
        let keys = BTreeSet::from([sample::owner_key("alice")]);
        let request = owner_keys_request(&after, &keys, 1_800_000_100).unwrap();
        let (statement, signed) = sample::ceremony_response(&request).unwrap();
        assert!(close(&record, &statement, &signed).is_err(), "while the other ceremony is open");

        let (json, response) = sample::ceremony_response(&last).unwrap();
        let mut closed = close(&record, &json, &response).unwrap();
        assert!(close(&closed, &statement, &signed).is_err(), "without its order");
        closed.ceremony_order = Some(CeremonyKind::OwnerKeys);
        let held = close(&closed, &statement, &signed).unwrap().confirmed_owner_keys().unwrap().unwrap();
        assert_eq!((held.dnd_serial, held.number, held.keys), (serials.0, 1, keys));
    }
}

#[test]
fn a_recovery_s_first_stage_carries_only_the_new_pair_s_op_cert() {
    let (record, request) = sample::op_recovery("lp-1").unwrap();
    verify_request(&request).unwrap();
    check_against_record(&request, &record).unwrap();

    let mut other = request.clone();
    other.control_entry_b64 = Some(STANDARD.encode(b"a rotation entry"));
    assert!(verify_request(&other).is_err(), "an entry");
    let mut other = request.clone();
    other.hosting = sample::one_host();
    assert!(verify_request(&other).is_err(), "hosts");
    let mut other = request.clone();
    other.op_cert_canonical_b64 = None;
    assert!(verify_request(&other).is_err(), "no op-cert");
    let mut other = request.clone();
    let cert = sample::op_cert_canonical(&record, &record.root_keys.current, &record.op_keys.current, 1, 2).unwrap();
    other.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
    assert!(verify_request(&other).is_err(), "an op-cert for the old pair");
    let mut other = request.clone();
    let cert = sample::op_cert_canonical(&record, &record.root_keys.current, &next_pair(), 1, 3).unwrap();
    other.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
    assert!(verify_request(&other).is_err(), "an op-cert two serials ahead");
    let mut other = request.clone();
    other.new_ptp_serial = None;
    assert!(verify_request(&other).is_err(), "no new hosting serial");
    let mut other = request.clone();
    other.keys.new_op_p384_spki = None;
    other.keys.new_op_mldsa65_spki = None;
    assert!(verify_request(&other).is_err(), "no new pair");

    let mut rotation = record.clone();
    rotation.ceremony_order = Some(CeremonyKind::OpRotation);
    assert!(check_against_record(&request, &rotation).is_err(), "an op rotation is ordered");
    let mut other = request.clone();
    other.keys.new_op_p384_spki = Some(other_op_p384_spki());
    assert!(check_against_record(&other, &record).is_err(), "another pending pair");
}

#[test]
fn a_recovery_s_second_stage_carries_the_op_cert_of_its_first() {
    let (record, second) = sample::verified_op_recovery_change("lp-1").unwrap();
    check_against_record(&second, &record).unwrap();
    let mut other = record.clone();
    let (_, mut first) = sample::op_recovery("lp-1").unwrap();
    let cert = sample::op_cert_canonical(&record, &record.root_keys.current, &next_pair(), 1, 2).unwrap();
    let mut reissued = OperationalKeyCert::parse_canonical(&cert).unwrap();
    reissued.issued_at = reissued.issued_at.saturating_add(60);
    first.op_cert_canonical_b64 = Some(STANDARD.encode(reissued.canonical_bytes().unwrap()));
    other.ceremony_response = Some(sample::ceremony_response(&first).unwrap().1);
    let refused = check_against_record(&second, &other).unwrap_err();
    assert!(refused.to_string().contains("another op-cert"), "{refused:#}");
}

#[test]
fn records_bound_their_root_links_and_refuse_a_pending_key_equal_to_the_current() {
    let (record, request) = sample::verified_root_rotation("lp-1").unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    let closed = close(&record, &json, &response).unwrap();
    let mut long = closed.clone();
    long.root_links = vec![closed.root_links[0].clone(); message_signing::agent_session::MAX_ROOT_ROTATION_LINKS + 1];
    assert!(long.check().is_err(), "too many root links");

    let mut same = sample::composite_record("lp-1").unwrap();
    same.op_keys.pending = Some(same.op_keys.current.clone());
    assert!(same.check().is_err(), "the pending pair is the current one");
    let mut half = sample::composite_record("lp-1").unwrap();
    let mut pending = next_pair();
    pending.mldsa65_spki = half.op_keys.current.mldsa65_spki.clone();
    half.op_keys.pending = Some(pending);
    assert!(half.check().is_err(), "a pending pair repeating one key");
    let mut roots = sample::composite_record("lp-1").unwrap();
    roots.root_keys.pending = Some(roots.root_keys.current.clone());
    assert!(roots.check().is_err(), "the pending roots are the current ones");
    let mut quote = sample::composite_record("lp-1").unwrap();
    quote.quote_key.pending = Some(quote.quote_key.current.clone());
    assert!(quote.check().is_err(), "the pending quote key is the current one");
}
