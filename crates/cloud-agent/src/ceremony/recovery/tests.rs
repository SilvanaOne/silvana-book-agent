use message_signing::PartyPublicKey;
use message_signing::agent_session::CompositeSessionCert;
use signing_gate::local::sample;
use signing_gate::record::PartyRecord;

use super::*;

const NOW: i64 = 1_800_000_100;

fn pair(keys: [PartyPublicKey; 2]) -> Pair {
    let [PartyPublicKey::EcP384(p384), PartyPublicKey::MlDsa65(mldsa65)] = keys else {
        panic!("not a composite pair");
    };
    (p384, mldsa65)
}

fn next_ops() -> [PartyPublicKey; 2] {
    sample::op_pair(sample::NEXT_OP_P384_SEED, sample::NEXT_OP_MLDSA65_SEED)
        .unwrap()
        .public_keys()
        .unwrap()
}

/// The sample record ordered to recover from a lost pair, as the signer serves it.
fn recovering() -> (PartyRecord, RemoteKeys) {
    served(sample::lost_pair_recovery("lp-1", false).unwrap().0)
}

fn served(record: PartyRecord) -> (PartyRecord, RemoteKeys) {
    let (op_p384, op_mldsa65) = pair(record.op_keys.current.public_keys().unwrap());
    let keys = RemoteKeys {
        op_p384,
        op_mldsa65,
        op_pending: Some(pair(next_ops())),
        root_pending: None,
        quote_spki_hex: None,
        quote_spki_pending_hex: None,
        op_cert: None,
        root_links: record
            .root_links
            .iter()
            .map(|link| PersistedRootLink {
                link_canonical_b64: link.canonical_b64.clone(),
                old_root_sig_b64: link.old_root_signature_b64.clone(),
                new_root_sig_b64: link.new_root_signature_b64.clone(),
            })
            .collect(),
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial,
        party_state: signing_gate::record::PartyState::RotatingOp,
        ceremony_order: Some(CeremonyKind::OpRecovery),
        thresholds: Default::default(),
        hosting: record.hosting.clone(),
    };
    (record, keys)
}

fn pinned(record: &PartyRecord) -> Pinned<'_> {
    Pinned {
        network: &record.network,
        party_id: &record.party_id,
        roots: pair(record.root_keys.current.public_keys().unwrap()),
    }
}

/// The chain from the party's namespace through `bundle` verifies.
fn chain_verifies(bundle: &OpCertBundle) -> bool {
    let (cert, canonical, signature, root_links) = bundle.to_parsed().unwrap();
    CompositeSessionCert {
        network: cert.network.clone(),
        party_id: cert.party_id.clone(),
        dnd_serial: cert.dnd_serial,
        ptp_serial: cert.ptp_serial,
        op_p384_public_key: cert.op_p384_public_key.clone(),
        op_mldsa65_public_key: cert.op_mldsa65_public_key.clone(),
        op_cert_canonical: canonical,
        op_cert_root_signature: signature,
        root_links,
        session_public_key: cert.op_mldsa65_public_key.clone(),
        scopes: SessionScopes::empty(),
        not_before: 0,
        expires_at: 0,
        nonce: String::new(),
    }
    .verify_delegation_chain()
    .is_ok()
}

#[test]
fn the_first_stage_certifies_the_pending_pair_at_the_next_serial() {
    let (record, keys) = recovering();
    let request = first_stage(&pinned(&record), &keys, NOW).unwrap();
    assert_eq!(recovery_stage(&request), Some(RecoveryStage::OpCert));
    assert_eq!(request.new_ptp_serial, Some(record.ptp_serial + 1));
    assert!(request.topology_transactions_b64.is_empty() && request.control_entry_b64.is_none());
    assert!(request.hosting.hosts.is_empty());
    ceremony::check_against_record(&request, &record).unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    ceremony::check_held(&record, &json, &response).unwrap();
    assert!(ceremony::close(&record, &json, &response).is_err(), "the first stage is held");

    let mut none_pending = keys.clone();
    none_pending.op_pending = None;
    assert!(first_stage(&pinned(&record), &none_pending, NOW).is_err());
}

#[test]
fn a_kept_first_stage_is_taken_only_for_the_record_as_it_stands() {
    let (record, keys) = recovering();
    let party = pinned(&record);
    let request = first_stage(&party, &keys, NOW).unwrap();
    assert!(first_stage_of(&request, &party, &keys));

    let mut moved = keys.clone();
    moved.ptp_serial += 1;
    assert!(!first_stage_of(&request, &party, &moved), "another serial");
    let mut other_pending = keys.clone();
    other_pending.op_pending = Some((keys.op_p384, keys.op_mldsa65));
    assert!(!first_stage_of(&request, &party, &other_pending), "another pending pair");
    let mut no_pending = keys.clone();
    no_pending.op_pending = None;
    assert!(!first_stage_of(&request, &party, &no_pending), "no pending pair");
    let mainnet = Pinned {
        network: "mainnet",
        ..pinned(&record)
    };
    assert!(!first_stage_of(&request, &mainnet, &keys), "another network");
    let next_roots = sample::root_pair(sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED).unwrap();
    let other_roots = Pinned {
        roots: pair(next_roots.public_keys().unwrap()),
        ..pinned(&record)
    };
    assert!(!first_stage_of(&request, &other_roots, &keys), "other roots");

    let (_, change) = sample::verified_op_recovery_change("lp-1").unwrap();
    assert!(!first_stage_of(&change, &party, &keys), "the second stage");
}

#[test]
fn the_pending_pair_opens_sessions_under_the_roots_answer() {
    let (record, keys) = recovering();
    let request = first_stage(&pinned(&record), &keys, NOW).unwrap();
    let (_, response) = sample::ceremony_response(&request).unwrap();
    let bundle = recovery_bundle(&request, &response, &keys.root_links).unwrap();
    assert_eq!(request.op_cert_canonical_b64.as_ref(), Some(&bundle.op_cert_canonical_b64));
    assert!(chain_verifies(&bundle));
    let (rotated, links) = served(sample::lost_pair_recovery("lp-1", true).unwrap().0);
    let after = first_stage(&pinned(&rotated), &links, NOW).unwrap();
    let (_, answer) = sample::ceremony_response(&after).unwrap();
    assert!(chain_verifies(&recovery_bundle(&after, &answer, &links.root_links).unwrap()), "after a root rotation");
    assert!(!chain_verifies(&recovery_bundle(&after, &answer, &[]).unwrap()), "without the way to its roots");
    let (cert, ..) = bundle.to_parsed().unwrap();
    assert_eq!((cert.dnd_serial, cert.ptp_serial), (record.dnd_serial, record.ptp_serial + 1));
    assert_eq!([cert.op_p384_public_key, cert.op_mldsa65_public_key], next_ops());

    let mut other_cover = response.clone();
    for signature in &mut other_cover.signatures {
        signature.covers = "00".repeat(32);
    }
    assert!(recovery_bundle(&request, &other_cover, &[]).is_err(), "a signature over another op-cert");
    let mut by_pending = response.clone();
    for signature in &mut by_pending.signatures {
        signature.signer = RootSlot::Pending;
    }
    assert!(recovery_bundle(&request, &by_pending, &[]).is_err(), "a signature by other roots");
    let mut rotation = request.clone();
    rotation.kind = CeremonyKind::OpRotation;
    assert!(recovery_bundle(&rotation, &response, &[]).is_err(), "not a recovery");
}
