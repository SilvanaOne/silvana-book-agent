use message_signing::agent_session::RootRotationLink;

use super::*;
use crate::local::sample;

fn next_pair() -> crate::record::OpKeys {
    sample::op_pair(sample::NEXT_OP_P384_SEED, sample::NEXT_OP_MLDSA65_SEED).unwrap()
}

fn next_roots() -> RootKeys {
    sample::root_pair(sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED).unwrap()
}

#[test]
fn an_op_rotation_closes_into_the_pending_pair() {
    let (record, request) = sample::op_rotation("lp-1").unwrap();
    record.check().unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    assert_eq!(response.signatures.len(), 3);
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
    let (p384_der_b64, mldsa65_b64) =
        sample::root_signature(51, 52, &signables(&request).unwrap()[0].message).unwrap();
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
    other_pair.keys.new_op_p384_spki = Some(sample::p384_spki_hex(61).unwrap());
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
    let cert = sample::op_cert_canonical(&record, &next_roots(), &record.op_keys.current, 2, 1).unwrap();
    let mut request = sample::ceremony_request(&record, CeremonyKind::RootRotation);
    request.new_dnd_serial = Some(2);
    request.keys.new_root = Some(next_roots());
    request.root_link_canonical_b64 = Some(STANDARD.encode(link));
    request.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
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
    let mut record = sample::composite_record("lp-1").unwrap();
    record.state = PartyState::Provisioning;
    record.ceremony_order = Some(CeremonyKind::Onboarding);
    record.op_cert = None;
    record.dnd_serial = 0;
    record.ptp_serial = 0;
    record.check().unwrap();
    record.check_chain().unwrap();

    let cert = sample::op_cert_canonical(&record, &record.root_keys.current, &record.op_keys.current, 1, 1).unwrap();
    let mut request = sample::ceremony_request(&record, CeremonyKind::Onboarding);
    request.dnd_serial = 1;
    request.ptp_serial = 1;
    request.topology_transactions_b64 = vec![STANDARD.encode(b"namespace"), STANDARD.encode(b"party to participant")];
    request.op_cert_canonical_b64 = Some(STANDARD.encode(cert));
    let (json, response) = sample::ceremony_response(&request).unwrap();
    assert_eq!(response.signatures.len(), 3, "each transaction and the op-cert");

    let closed = close(&record, &json, &response).unwrap();
    assert_eq!(closed.state, PartyState::Active);
    assert_eq!((closed.dnd_serial, closed.ptp_serial), (1, 1));
    closed.check_chain().unwrap();
}

#[test]
fn genesis_and_hosting_close_their_order() {
    let mut record = sample::composite_record("lp-1").unwrap();
    record.ceremony_order = Some(CeremonyKind::Genesis);
    let mut request = sample::ceremony_request(&record, CeremonyKind::Genesis);
    request.topology_transactions_b64.clear();
    request.control_entry_b64 = Some(STANDARD.encode(b"the first entry"));
    let (json, response) = sample::ceremony_response(&request).unwrap();
    assert_eq!(response.signatures.len(), 1);
    let closed = close(&record, &json, &response).unwrap();
    assert_eq!(closed.ceremony_order, None);
    assert_eq!(closed.op_cert, record.op_cert);

    record.ceremony_order = Some(CeremonyKind::HostingThreshold);
    let mut request = sample::ceremony_request(&record, CeremonyKind::HostingThreshold);
    request.hosting.confirmation_threshold = request.hosting.confirmation_threshold.saturating_add(1);
    let (json, response) = sample::ceremony_response(&request).unwrap();
    let closed = close(&record, &json, &response).unwrap();
    assert_eq!(closed.hosting, request.hosting);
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

    assert!(sample::record().unwrap().check_chain().is_err(), "a placeholder op-cert");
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
fn a_hosting_change_carries_only_its_transaction() {
    let record = sample::composite_record("lp-1").unwrap();
    let ops = record.op_keys.current.public_keys().unwrap();
    let mut request = sample::ceremony_request(&record, CeremonyKind::HostingAdd);
    request.hosting = sample::one_host();
    request.new_ptp_serial = Some(2);
    let tx = topology::fixtures::make_composite_p2p(&request.party_id, 2, &ops, &sample::active_host(), 1).0;
    request.topology_transactions_b64 = encoded(&[tx]);
    verify_request(&request).unwrap();

    let mut other = request.clone();
    other.hosting.confirmation_threshold = 2;
    assert!(verify_request(&other).is_err(), "other hosts than the transaction's");
    let mut other = request.clone();
    other.op_cert_canonical_b64 = record.op_cert.as_ref().map(|c| c.canonical_b64.clone());
    assert!(verify_request(&other).is_err(), "an op-cert");
    let mut other = request.clone();
    other.party_id = format!("lp-2::{}", record.party_id.split_once("::").unwrap().1);
    assert!(verify_request(&other).is_err(), "another party");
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
    other.keys.new_op_p384_spki = Some(sample::p384_spki_hex(61).unwrap());
    assert!(check_against_record(&other, &record).is_err(), "another pending pair");
}
