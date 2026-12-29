use signing_gate::local::sample;
use signing_gate::record::PartyRecord;
use signing_gate::topology::fixtures;

use super::*;
use crate::ceremony::test_support::first_entry;

const NOW: i64 = 1_800_000_100;
const A: &str = "a::1220aaaa";
const B: &str = "b::1220bbbb";

fn record() -> PartyRecord {
    let mut record = sample::composite_record("lp-1").unwrap();
    record.hosting = sample::one_host();
    record
}

fn start(record: &PartyRecord) -> Start<'_> {
    Start {
        network: "devnet",
        party_id: &record.party_id,
        roots: &record.root_keys.current,
        ops: record.op_keys.current.public_keys().unwrap(),
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial,
        hosting: record.hosting.clone(),
        now_unix: NOW,
    }
}

fn next_ops() -> [PartyPublicKey; 2] {
    sample::op_pair(sample::NEXT_OP_P384_SEED, sample::NEXT_OP_MLDSA65_SEED)
        .unwrap()
        .public_keys()
        .unwrap()
}

fn next_roots() -> RootKeys {
    sample::root_pair(sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED).unwrap()
}

fn op_rotation(record: &PartyRecord) -> (Vec<u8>, CeremonyRequest) {
    let tx = fixtures::party_to_participant(&record.party_id, 2, &next_ops(), &sample::active_host(), 1);
    let request = op_rotation_request(&start(record), &next_ops(), &tx, None).unwrap();
    (tx, request)
}

fn root_rotation_transactions(record: &PartyRecord, serial: u32) -> Vec<Vec<u8>> {
    let [p384, mldsa65] = next_roots().public_keys().unwrap();
    let (_, namespace) = record.party_id.split_once("::").unwrap();
    vec![
        fixtures::root_delegation(&p384),
        fixtures::root_delegation(&mldsa65),
        fixtures::namespace_definition(namespace, serial, &[p384, mldsa65]),
    ]
}

fn host(uid: &str) -> Host {
    Host {
        participant_uid: uid.into(),
        permission: 2,
        onboarding: false,
    }
}

fn listed(uids: &[&str]) -> Vec<(String, i32, i32)> {
    uids.iter().map(|uid| ((*uid).to_string(), 2, 4)).collect()
}

/// Whether `signature` verifies over `hash` under the key among `keys` it names.
fn verifies(signature: &CantonSignature, keys: &[PartyPublicKey], hash: &[u8]) -> bool {
    keys.iter()
        .find(|key| key.canton_fingerprint() == signature.signed_by)
        .is_some_and(|key| message_signing::verify_canton_hash_signature(key, hash, &signature.signature).is_ok())
}

fn state(ptp: u32, ops: &[PartyPublicKey; 2], hosts: &[&str], threshold: u32) -> GetPartyTopologyStateResponse {
    GetPartyTopologyStateResponse {
        dnd_serial: 1,
        ptp_serial: ptp,
        confirmation_threshold: threshold,
        hosts: hosts
            .iter()
            .map(|uid| HostingTarget {
                participant_uid: (*uid).into(),
                permission: HostingPermission::Confirmation as i32,
                state: HostingParticipantState::Active as i32,
            })
            .collect(),
        operational_keys: ops.iter().map(descriptor_for).collect(),
        ..GetPartyTopologyStateResponse::default()
    }
}

#[test]
fn the_run_flags_name_the_hosting_change() {
    assert_eq!(HostingChange::from_flags(None, None), None);
    assert_eq!(
        HostingChange::from_flags(None, Some(2)),
        Some(HostingChange::Threshold { confirmation_threshold: 2 })
    );
    assert_eq!(
        HostingChange::from_flags(Some(A.into()), Some(1)),
        Some(HostingChange::Remove {
            participant_uid: A.into(),
            confirmation_threshold: Some(1),
        })
    );
}

#[test]
fn an_op_rotation_request_closes_the_ordered_rotation() {
    let record = record();
    let (_, request) = op_rotation(&record);
    assert_eq!(request.new_ptp_serial, Some(2));
    assert_eq!(request.created_at_unix, NOW);
    let (rotating, _) = sample::verified_op_rotation("lp-1").unwrap();
    ceremony::check_against_record(&request, &rotating).unwrap();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    let closed = ceremony::close(&rotating, &json, &response).unwrap();
    assert_eq!(closed.ptp_serial, 2);
    assert_eq!(closed.op_keys.current.public_keys().unwrap(), next_ops());

    let start = start(&record);
    let late = fixtures::party_to_participant(&record.party_id, 3, &next_ops(), &sample::active_host(), 1);
    assert!(op_rotation_request(&start, &next_ops(), &late, None).is_err(), "another serial");
    let old = fixtures::party_to_participant(&record.party_id, 2, &start.ops, &sample::active_host(), 1);
    assert!(op_rotation_request(&start, &next_ops(), &old, None).is_err(), "the old pair");
}

#[test]
fn a_recovery_carries_its_first_stage_s_op_cert_into_the_change() {
    let record = record();
    let start = start(&record);
    let first = op_recovery_op_cert_request(&start, &next_ops()).unwrap();
    assert_eq!(ceremony::recovery_stage(&first), Some(ceremony::RecoveryStage::OpCert));
    assert_eq!(first.new_ptp_serial, Some(2));
    assert!(first.topology_transactions_b64.is_empty() && first.hosting.hosts.is_empty());
    let op_cert = first.op_cert_canonical_b64.clone().unwrap();

    let tx = fixtures::party_to_participant(&record.party_id, 2, &next_ops(), &sample::active_host(), 1);
    let change = op_recovery_change_request(&start, &next_ops(), &tx, None, &op_cert).unwrap();
    assert_eq!(ceremony::recovery_stage(&change), Some(ceremony::RecoveryStage::Change));
    assert_eq!(change.op_cert_canonical_b64.as_deref(), Some(op_cert.as_str()));
    let (mut recovering, _) = sample::verified_op_recovery_change("lp-1").unwrap();
    ceremony::check_against_record(&first, &recovering).unwrap();
    assert!(ceremony::check_against_record(&change, &recovering).is_err(), "another first stage's answer");
    recovering.ceremony_response = Some(sample::ceremony_response(&first).unwrap().1);
    ceremony::check_against_record(&change, &recovering).unwrap();
    let (json, response) = sample::ceremony_response(&change).unwrap();
    let closed = ceremony::close(&recovering, &json, &response).unwrap();
    assert_eq!(closed.ptp_serial, 2);
    assert_eq!(closed.op_keys.current.public_keys().unwrap(), next_ops());
    assert_eq!(closed.op_cert.unwrap().canonical_b64, op_cert);

    let roots = record.root_keys.current.public_keys().unwrap();
    let later = op_cert_b64(&start, roots.clone(), &next_ops(), start.dnd_serial, 3).unwrap();
    assert!(op_recovery_change_request(&start, &next_ops(), &tx, None, &later).is_err(), "another serial");
    let old = op_cert_b64(&start, roots, &start.ops, start.dnd_serial, 2).unwrap();
    assert!(op_recovery_change_request(&start, &next_ops(), &tx, None, &old).is_err(), "the old pair");
}

#[test]
fn a_root_rotation_request_closes_with_its_link_and_op_cert() {
    let record = record();
    let request = root_rotation_request(&start(&record), &next_roots(), &root_rotation_transactions(&record, 2), None).unwrap();
    assert_eq!(request.new_dnd_serial, Some(2));
    let (mut rotating, _) = sample::verified_root_rotation("lp-1").unwrap();
    rotating.hosting = sample::one_host();
    let (json, response) = sample::ceremony_response(&request).unwrap();
    let closed = ceremony::close(&rotating, &json, &response).unwrap();
    assert_eq!(closed.root_keys.current, next_roots());
    assert_eq!(closed.root_links.len(), 1);
    assert_eq!(closed.dnd_serial, 2);

    let late = root_rotation_transactions(&record, 3);
    assert!(root_rotation_request(&start(&record), &next_roots(), &late, None).is_err(), "another serial");
}

#[test]
fn a_hosting_change_names_the_hosts_after_it() {
    let record = record();
    let mut start = start(&record);
    start.hosting = Hosting {
        hosts: vec![host(A), host(B)],
        confirmation_threshold: 2,
    };
    let ops = start.ops.clone();
    let removed = Hosting {
        hosts: vec![host(A)],
        confirmation_threshold: 1,
    };
    let tx = fixtures::party_to_participant(&record.party_id, 2, &ops, &listed(&[A]), 1);
    let request = hosting_request(&start, CeremonyKind::HostingRemove, removed.clone(), &tx).unwrap();
    assert_eq!(request.hosting, removed);
    assert_eq!(request.hosting_before.as_ref(), Some(&start.hosting));
    assert_eq!(request.new_ptp_serial, Some(2));
    let canonical = STANDARD.decode(request.op_cert_canonical_b64.as_deref().unwrap()).unwrap();
    let cert = OperationalKeyCert::parse_canonical(&canonical).unwrap();
    assert_eq!((cert.dnd_serial, cert.ptp_serial), (record.dnd_serial, 2));
    assert_eq!([cert.op_p384_public_key, cert.op_mldsa65_public_key], ops);

    let mut ordered = record.clone();
    ordered.hosting = start.hosting.clone();
    ordered.ceremony_order = Some(CeremonyKind::HostingRemove);
    let (json, response) = sample::ceremony_response(&request).unwrap();
    let closed = ceremony::close(&ordered, &json, &response).unwrap();
    assert_eq!((closed.hosting.clone(), closed.ptp_serial), (removed.clone(), 2));
    closed.check_chain().unwrap();

    let both = fixtures::party_to_participant(&record.party_id, 2, &ops, &listed(&[A, B]), 1);
    assert!(
        hosting_request(&start, CeremonyKind::HostingRemove, removed, &both).is_err(),
        "the removed host is still listed"
    );
    let lowered = Hosting {
        hosts: vec![host(A), host(B)],
        confirmation_threshold: 1,
    };
    hosting_request(&start, CeremonyKind::HostingThreshold, lowered, &both).unwrap();
}

#[test]
fn the_roots_sign_each_transaction_as_the_ledger_needs() {
    let record = record();
    let txs = root_rotation_transactions(&record, 2);
    let request = root_rotation_request(&start(&record), &next_roots(), &txs, None).unwrap();
    let (_, response) = sample::ceremony_response(&request).unwrap();
    let old = record.root_keys.current.public_keys().unwrap();
    let new = next_roots().public_keys().unwrap();
    let all: Vec<PartyPublicKey> = old.iter().chain(new.iter()).cloned().collect();
    let slots = [RootSlot::Current, RootSlot::Pending];

    for (tx, key) in txs.iter().zip(&new) {
        let signatures = root_canton_signatures(&request, &response, tx, &slots).unwrap();
        let [signature] = signatures.as_slice() else {
            panic!("a delegation takes its own key's signature only");
        };
        assert_eq!(signature.signed_by, key.canton_fingerprint());
        assert!(verifies(signature, &all, &topology::topology_transaction_hash(tx)));
    }
    let namespace_tx = &txs[2];
    let namespace = root_canton_signatures(&request, &response, namespace_tx, &slots).unwrap();
    let signers = sorted(namespace.iter().map(|s| s.signed_by.clone()).collect());
    assert_eq!(signers, sorted(all.iter().map(PartyPublicKey::canton_fingerprint).collect()));
    let hash = topology::topology_transaction_hash(namespace_tx);
    assert!(namespace.iter().all(|s| verifies(s, &all, &hash)));

    let (op_tx, op_request) = op_rotation(&record);
    let (_, op_response) = sample::ceremony_response(&op_request).unwrap();
    let op_signatures = root_canton_signatures(&op_request, &op_response, &op_tx, &[RootSlot::Current]).unwrap();
    assert_eq!(op_signatures.len(), 2, "a hosting transaction takes both current roots");
    let op_hash = topology::topology_transaction_hash(&op_tx);
    assert!(op_signatures.iter().all(|s| verifies(s, &old, &op_hash)));
    assert!(
        root_canton_signatures(&request, &response, &op_tx, &slots).is_err(),
        "a transaction the response does not cover"
    );
}

#[test]
fn the_signer_gets_the_current_roots_signature_over_its_hash() {
    let record = record();
    let (tx, request) = op_rotation(&record);
    let (_, response) = sample::ceremony_response(&request).unwrap();
    let hash = topology::topology_transaction_hash(&tx);
    let signature = gate_root_signature(&response, &hash).unwrap();
    assert_eq!(signature.hash, hash.to_vec());
    let [p384, mldsa65] = record.root_keys.current.public_keys().unwrap();
    message_signing::verify_canton_hash_signature(&p384, &hash, &STANDARD.encode(&signature.p384_der)).unwrap();
    message_signing::verify_canton_hash_signature(&mldsa65, &hash, &STANDARD.encode(&signature.mldsa65)).unwrap();
    assert!(gate_root_signature(&response, &[0u8; 34]).is_err());
}

#[test]
fn the_ledger_shows_a_change_by_its_serial_keys_and_hosts() {
    let record = record();
    let old = record.op_keys.current.public_keys().unwrap();
    let (_, rotation) = op_rotation(&record);
    assert!(shows(&state(2, &next_ops(), &[A], 1), &rotation).unwrap());
    assert!(!shows(&state(2, &old, &[A], 1), &rotation).unwrap(), "the old pair");
    assert!(!shows(&state(1, &next_ops(), &[A], 1), &rotation).unwrap(), "the old serial");

    let mut start = start(&record);
    start.hosting = Hosting {
        hosts: vec![host(A), host(B)],
        confirmation_threshold: 2,
    };
    let removed = Hosting {
        hosts: vec![host(A)],
        confirmation_threshold: 1,
    };
    let tx = fixtures::party_to_participant(&record.party_id, 2, &old, &listed(&[A]), 1);
    let removal = hosting_request(&start, CeremonyKind::HostingRemove, removed, &tx).unwrap();
    assert!(shows(&state(2, &old, &[A], 1), &removal).unwrap());
    assert!(!shows(&state(2, &old, &[A, B], 1), &removal).unwrap(), "still hosted by B");
    assert!(!shows(&state(2, &old, &[A], 2), &removal).unwrap(), "another threshold");
    assert!(
        shows(&state(2, &old, &[&format!("PAR::{A}")], 1), &removal).unwrap(),
        "a host the server prefixes"
    );
}

#[test]
fn a_request_is_kept_once_as_handed_over() {
    let record = record();
    let (_, request) = op_rotation(&record);
    let json = request_bytes(&request).unwrap();
    assert_eq!(json.last(), Some(&b'\n'));
    assert_eq!(CeremonyRequest::from_json(&json).unwrap(), request);

    let dir = std::env::temp_dir().join(format!("flow-keep-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let path = dir.join(format!("{}.json", document_sha256(&json)));
    keep(&path, &json).unwrap();
    keep(&path, &json).unwrap();
    assert_eq!(read_document(&path).unwrap(), json);
    assert!(keep(&path, b"{}").is_err(), "another document under the same name");
    let _ = std::fs::remove_dir_all(&dir);
}

// In signer mode the same files are kept once each in the store, under the ceremonies lease
#[test]
fn a_request_is_kept_once_in_the_store() {
    use agent_logic::store::{MemoryStore, Scope, StoreHandle};
    let record = record();
    let (_, request) = op_rotation(&record);
    let json = request_bytes(&request).unwrap();
    let handle = StoreHandle::in_memory(Scope::new("devnet", "party::1").unwrap(), &MemoryStore::new()).unwrap();
    let store = Some(&handle);
    let folder = std::env::temp_dir().join(format!("flow-keep-store-{}", std::process::id()));
    let path = folder.join(format!("{}.json", document_sha256(&json)));
    keep_in(store, &path, &json).unwrap();
    keep_in(store, &path, &json).unwrap();
    assert!(keep_in(store, &path, b"{}").is_err(), "another document under the same name");
    assert_eq!(kept_read_in(store, &path).unwrap(), Some(json.clone()));
    keep_in(store, &path.with_extension("response.json"), b"{}\n").unwrap();
    let kept = kept_requests_in(store, &folder).unwrap();
    assert_eq!(kept.len(), 1, "a response is not a request");
    assert_eq!(kept[0].0, path);
    assert_eq!(kept[0].1, json);
    assert_eq!(kept[0].2, request);
    assert!(!folder.exists(), "no folder is made");
    handle.shutdown(std::time::Duration::from_secs(10)).unwrap();
}

/// The linked `state` rotated to `key` at `serial`, made at `made`.
fn rotation_entry(state: &agent_control::ControlState, key: AgentKey, serial: u64, made: i64) -> Vec<u8> {
    agent_control::EntryBuilder::new(state)
        .rotate_agent_key(key, serial, agent_control::UtcTime::from_unix_secs(made).unwrap())
        .unwrap()
        .signable()
        .bytes()
        .to_vec()
}

/// An operational pair's half over `bytes`: P-384 DER and ML-DSA-65.
fn op_half(p384_seed: u8, mldsa65_seed: u8, bytes: &[u8]) -> (Vec<u8>, Vec<u8>) {
    let (p384, mldsa65) = sample::root_signature(p384_seed, mldsa65_seed, bytes).unwrap();
    (STANDARD.decode(p384).unwrap(), STANDARD.decode(mldsa65).unwrap())
}

fn next_pair() -> signing_gate::record::OpKeys {
    sample::op_pair(sample::NEXT_OP_P384_SEED, sample::NEXT_OP_MLDSA65_SEED).unwrap()
}

#[test]
fn a_genesis_request_carries_the_first_entry_for_the_roots() {
    use crate::ceremony::entry::assemble;
    let record = record();
    let (entry, state) = first_entry(&record, NOW);
    let request = genesis_request(&start(&record), &entry).unwrap();
    assert_eq!(request.kind, CeremonyKind::Genesis);
    let mut ordered = record.clone();
    ordered.ceremony_order = Some(CeremonyKind::Genesis);
    ceremony::check_against_record(&request, &ordered).unwrap();

    let (_, response) = sample::ceremony_response(&request).unwrap();
    let current = op_half(sample::OP_P384_SEED, sample::OP_MLDSA65_SEED, &entry);
    assert_eq!(assemble(&response, &entry, Some(current)).unwrap().seq(), 1);
    let other = op_half(sample::NEXT_OP_P384_SEED, sample::NEXT_OP_MLDSA65_SEED, &entry);
    assert!(assemble(&response, &entry, Some(other)).is_err(), "another pair");

    let key = PartyRecord::agent_key(&record.root_keys.current, &next_pair()).unwrap();
    let second = rotation_entry(&state, key, 2, NOW + 60);
    assert!(genesis_request(&start(&record), &second).is_err(), "not the first entry");
}

#[test]
fn a_linked_rotation_carries_its_entry_and_both_halves_complete_it() {
    use crate::ceremony::entry::assemble;
    let record = record();
    let (_, state) = first_entry(&record, NOW);
    let next_key = PartyRecord::agent_key(&record.root_keys.current, &next_pair()).unwrap();
    let entry = rotation_entry(&state, next_key.clone(), 2, NOW + 60);
    let tx = fixtures::party_to_participant(&record.party_id, 2, &next_ops(), &sample::active_host(), 1);
    let request = op_rotation_request(&start(&record), &next_ops(), &tx, Some(&entry)).unwrap();
    let (_, response) = sample::ceremony_response(&request).unwrap();
    let new_pair = op_half(sample::NEXT_OP_P384_SEED, sample::NEXT_OP_MLDSA65_SEED, &entry);
    assert_eq!(assemble(&response, &entry, Some(new_pair)).unwrap().seq(), 2);
    let old_pair = op_half(sample::OP_P384_SEED, sample::OP_MLDSA65_SEED, &entry);
    assert!(assemble(&response, &entry, Some(old_pair)).is_err(), "the old pair");
    assert!(assemble(&response, &entry, None).is_err(), "no second half");
    let skipped = rotation_entry(&state, next_key, 3, NOW + 60);
    assert!(op_rotation_request(&start(&record), &next_ops(), &tx, Some(&skipped)).is_err(), "another serial");

    let new_roots_key = PartyRecord::agent_key(&next_roots(), &record.op_keys.current).unwrap();
    let entry = rotation_entry(&state, new_roots_key, 2, NOW + 60);
    let txs = root_rotation_transactions(&record, 2);
    let request = root_rotation_request(&start(&record), &next_roots(), &txs, Some(&entry)).unwrap();
    let (_, response) = sample::ceremony_response(&request).unwrap();
    assert_eq!(assemble(&response, &entry, None).unwrap().seq(), 2);
    let mut current_only = response.clone();
    current_only.signatures.retain(|s| s.signer == RootSlot::Current);
    assert!(assemble(&current_only, &entry, None).is_err(), "no new roots' half");
}

#[test]
fn finish_uploads_only_an_entry_that_follows_the_log_and_keeps_its_margin() {
    use crate::ceremony::entry::ensure_follows;
    use crate::control::sync::ensure_root_signed_time_left;
    use agent_control::{Hash32, HeadRef, LogEntry};
    let record = record();
    let (first, state) = first_entry(&record, NOW);
    let genesis = LogEntry::decode(&first).unwrap();
    ensure_follows(&genesis, None).unwrap();
    let head = HeadRef { seq: 1, hash: Hash32(sha2::Sha256::digest(&first).into()) };
    assert!(ensure_follows(&genesis, Some(head)).is_err(), "the log holds an entry");

    let key = PartyRecord::agent_key(&record.root_keys.current, &next_pair()).unwrap();
    let made = NOW + 60;
    let rotation = LogEntry::decode(&rotation_entry(&state, key, 2, made)).unwrap();
    ensure_follows(&rotation, Some(head)).unwrap();
    assert!(ensure_follows(&rotation, None).is_err(), "an empty log");
    assert!(ensure_follows(&rotation, Some(HeadRef { seq: 1, hash: Hash32([7; 32]) })).is_err(), "another head");
    assert!(ensure_follows(&rotation, Some(HeadRef { seq: 2, hash: head.hash })).is_err(), "a later head");

    let last = made + 86_400 - 600;
    ensure_root_signed_time_left(&rotation, made - 60).unwrap();
    assert!(ensure_root_signed_time_left(&rotation, made - 61).is_err(), "dated ahead");
    ensure_root_signed_time_left(&rotation, last).unwrap();
    assert!(ensure_root_signed_time_left(&rotation, last + 1).is_err(), "inside the margin");
}

#[test]
fn the_run_waits_no_longer_than_the_entry_allows() {
    let record = record();
    let (_, plain) = op_rotation(&record);
    assert_eq!(wait_secs(&plain, 24, 0).unwrap(), (86_400, false));
    let (entry, _) = first_entry(&record, NOW);
    let request = genesis_request(&start(&record), &entry).unwrap();
    let made = NOW as u64;
    let last = made + 86_400 - 600;
    assert_eq!(wait_secs(&request, 24, made).unwrap(), (86_400 - 600, true));
    assert_eq!(wait_secs(&request, 2, made).unwrap(), (7_200, false));
    assert_eq!(wait_secs(&request, 24, last - 60).unwrap(), (60, true));
    assert!(wait_secs(&request, 24, last).is_err());
    assert_eq!(hours_text(86_400 - 600), "23 h 50 min");
}

#[test]
fn the_run_flags_fit_the_order() {
    let code = RunFlags { code: Some("LNK-X".into()), ..RunFlags::default() };
    code.check(CeremonyKind::Genesis).unwrap();
    assert!(code.check(CeremonyKind::OpRotation).is_err());
    let unlinked = RunFlags { allow_unlinked_root_rotation: true, ..RunFlags::default() };
    unlinked.check(CeremonyKind::RootRotation).unwrap();
    assert!(unlinked.check(CeremonyKind::Genesis).is_err());
    RunFlags::default().check(CeremonyKind::HostingRemove).unwrap();
}

#[test]
fn the_owner_s_keys_are_confirmed_offline_and_nothing_runs_here() {
    let refused = made_here(Some(CeremonyKind::OwnerKeys)).unwrap_err().to_string();
    assert!(refused.contains("made offline") && refused.contains("nothing to run here"), "{refused}");
    for order in CeremonyKind::ALL.into_iter().filter(|kind| *kind != CeremonyKind::OwnerKeys) {
        made_here(Some(order)).unwrap();
    }
    made_here(None).unwrap();
}

#[test]
fn a_retired_serial_says_whether_the_kept_request_was_submitted() {
    let dir = std::env::temp_dir().join(format!("flow-moved-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let kept = dir.join("request.json");
    let retired = || anyhow!("open session: status PermissionDenied: session certificate is bound to a retired topology serial");

    let unsure = moved_past(retired(), Some(&kept)).to_string();
    assert!(unsure.contains("Check the change"), "{unsure}");
    let marker = submitted_marker(&kept);
    assert_eq!(marker, dir.join("request.submitted"));
    mark_submitted(&marker).unwrap();
    let first = std::fs::read(&marker).unwrap();
    mark_submitted(&marker).unwrap();
    assert_eq!(std::fs::read(&marker).unwrap(), first, "a marker is written once");
    let landed = moved_past(retired(), Some(&kept)).to_string();
    assert!(landed.contains("was submitted") && landed.contains("Close the ceremony"), "{landed}");
    assert!(moved_past(retired(), None).to_string().contains("Check the change"));
    assert_eq!(moved_past(anyhow!("connection refused"), Some(&kept)).to_string(), "connection refused");
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn only_a_busy_or_unreachable_signer_is_asked_again() {
    let refusal = |code: RefusalCode| anyhow::Error::from(SignerRefusal { code: code.as_u32() });
    assert!(refused(&refusal(RefusalCode::Caller)));
    assert!(refused(&refusal(RefusalCode::Ceremony)));
    assert!(!refused(&refusal(RefusalCode::Unavailable)));
    assert!(!refused(&anyhow!("the operational signer failed (Unavailable)")));
}

#[test]
fn a_genesis_finishes_only_with_the_pins_its_preparation_showed() {
    use super::super::entry::{ShownPins, ensure_pins_shown};

    let dir = std::env::temp_dir().join(format!("ceremony-pins-{}-{}", std::process::id(), NOW));
    std::fs::create_dir_all(&dir).unwrap();
    let kept = dir.join("abc.json");
    assert!(shown_pins(&kept).unwrap().is_none());
    let shown: ShownPins = [
        ("PARTY_FEE".to_string(), Some(A.to_string())),
        ("PARTY_PREPAID_TRAFFIC".to_string(), None),
    ]
    .into_iter()
    .collect();
    keep(&pins_file(&kept), &serde_json::to_vec_pretty(&shown).unwrap()).unwrap();
    let read = shown_pins(&kept).unwrap().unwrap();
    assert_eq!(read, shown);

    ensure_pins_shown(&[("PARTY_FEE", Some(A.to_string()))], Some(&read)).unwrap();
    ensure_pins_shown(&[], Some(&read)).unwrap();
    ensure_pins_shown(&[("PARTY_PREPAID_TRAFFIC", None)], Some(&read)).unwrap();
    let other = ensure_pins_shown(&[("PARTY_FEE", Some(B.to_string()))], Some(&read)).unwrap_err();
    assert!(other.to_string().contains("names PARTY_FEE otherwise"), "{other}");
    let unseen = ensure_pins_shown(&[("PARTY_TRAFFIC_FEE", Some(A.to_string()))], Some(&read)).unwrap_err();
    assert!(unseen.to_string().contains("PARTY_TRAFFIC_FEE"), "{unseen}");
    ensure_pins_shown(&[], None).unwrap();
    let lost = ensure_pins_shown(&[("PARTY_FEE", Some(A.to_string()))], None).unwrap_err();
    assert!(lost.to_string().contains("not kept beside its request"), "{lost}");

    std::fs::write(pins_file(&kept), b"[1]").unwrap();
    assert!(shown_pins(&kept).unwrap_err().to_string().contains("does not hold the pins"));
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn a_kept_request_is_finished_again_only_for_the_order_keys_and_change_of_now() {
    use super::super::recovery::Pinned;

    fn pair(keys: [PartyPublicKey; 2]) -> Pair {
        let [PartyPublicKey::EcP384(p384), PartyPublicKey::MlDsa65(mldsa65)] = keys else {
            panic!("not a composite pair");
        };
        (p384, mldsa65)
    }
    let record = record();
    let party = Pinned {
        network: &record.network,
        party_id: &record.party_id,
        roots: pair(record.root_keys.current.public_keys().unwrap()),
    };
    let (op_p384, op_mldsa65) = pair(record.op_keys.current.public_keys().unwrap());
    let ordered = |order: CeremonyKind| RemoteKeys {
        op_p384,
        op_mldsa65,
        op_pending: None,
        root_pending: None,
        quote_spki_hex: None,
        quote_spki_pending_hex: None,
        op_cert: None,
        root_links: Vec::new(),
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial,
        party_state: signing_gate::record::PartyState::Active,
        ceremony_order: Some(order),
        thresholds: Default::default(),
        hosting: record.hosting.clone(),
    };
    let none = RunFlags::default();
    let threshold = |t: u32| RunFlags {
        change: Some(HostingChange::Threshold { confirmation_threshold: t }),
        ..RunFlags::default()
    };

    let (_, rotation) = op_rotation(&record);
    let mut keys = ordered(CeremonyKind::OpRotation);
    assert!(!ordered_now(&rotation, &party, &keys, &none, None), "no pending pair");
    keys.op_pending = Some(pair(next_ops()));
    assert!(ordered_now(&rotation, &party, &keys, &none, None));
    assert!(!ordered_now(&rotation, &party, &keys, &threshold(1), None), "a hosting flag");
    let mut moved = ordered(CeremonyKind::OpRotation);
    moved.op_pending = keys.op_pending;
    moved.ptp_serial = record.ptp_serial.saturating_add(1);
    assert!(!ordered_now(&rotation, &party, &moved, &none, None), "the record moved on");
    let mut other = rotation.clone();
    other.party_id = B.into();
    assert!(!ordered_now(&other, &party, &keys, &none, None), "another party");
    keys.ceremony_order = Some(CeremonyKind::RootRotation);
    assert!(!ordered_now(&rotation, &party, &keys, &none, None), "another order");

    let roots = root_rotation_request(&start(&record), &next_roots(), &root_rotation_transactions(&record, 2), None).unwrap();
    let mut keys = ordered(CeremonyKind::RootRotation);
    keys.root_pending = Some(pair(next_roots().public_keys().unwrap()));
    assert!(ordered_now(&roots, &party, &keys, &none, None));
    keys.root_pending = Some(pair(record.root_keys.current.public_keys().unwrap()));
    assert!(!ordered_now(&roots, &party, &keys, &none, None), "other pending roots");

    let first = op_recovery_op_cert_request(&start(&record), &next_ops()).unwrap();
    let op_cert = first.op_cert_canonical_b64.clone().unwrap();
    let tx = fixtures::party_to_participant(&record.party_id, 2, &next_ops(), &sample::active_host(), 1);
    let change = op_recovery_change_request(&start(&record), &next_ops(), &tx, None, &op_cert).unwrap();
    let mut keys = ordered(CeremonyKind::OpRecovery);
    keys.op_pending = Some(pair(next_ops()));
    assert!(ordered_now(&change, &party, &keys, &none, Some(&op_cert)));
    assert!(!ordered_now(&change, &party, &keys, &none, Some("another")), "another first stage");
    assert!(!ordered_now(&first, &party, &keys, &none, Some(&op_cert)), "the first stage itself");

    let mut both = start(&record);
    both.hosting = Hosting { hosts: vec![host(A), host(B)], confirmation_threshold: 2 };
    let ops = both.ops.clone();
    let listed_both = fixtures::party_to_participant(&record.party_id, 2, &ops, &listed(&[A, B]), 1);
    let lowered = Hosting { hosts: vec![host(A), host(B)], confirmation_threshold: 1 };
    let lowering = hosting_request(&both, CeremonyKind::HostingThreshold, lowered, &listed_both).unwrap();
    let keys = ordered(CeremonyKind::HostingThreshold);
    assert!(ordered_now(&lowering, &party, &keys, &threshold(1), None));
    assert!(!ordered_now(&lowering, &party, &keys, &threshold(2), None), "another threshold");
    assert!(!ordered_now(&lowering, &party, &keys, &none, None), "no flag");

    let only_a = fixtures::party_to_participant(&record.party_id, 2, &ops, &listed(&[A]), 1);
    let removed = Hosting { hosts: vec![host(A)], confirmation_threshold: 1 };
    let removal = hosting_request(&both, CeremonyKind::HostingRemove, removed, &only_a).unwrap();
    let keys = ordered(CeremonyKind::HostingRemove);
    let remove = |uid: &str, t: Option<u32>| RunFlags {
        change: Some(HostingChange::Remove { participant_uid: uid.into(), confirmation_threshold: t }),
        ..RunFlags::default()
    };
    assert!(ordered_now(&removal, &party, &keys, &remove(B, None), None));
    assert!(ordered_now(&removal, &party, &keys, &remove(&format!(" PAR::{B}"), Some(1)), None));
    assert!(!ordered_now(&removal, &party, &keys, &remove(A, None), None), "another host");
    assert!(!ordered_now(&removal, &party, &keys, &remove(B, Some(2)), None), "another threshold");
}

#[test]
fn a_kept_file_is_named_by_its_key_in_the_agents_store() {
    let path = Path::new("/agent/ceremonies/ab.json");
    assert_eq!(kept_place_in(true, path), "ceremonies/ab.json in the agent's store");
    assert_eq!(kept_place_in(false, path), "/agent/ceremonies/ab.json");
}

// In signer mode the request is no file of the host: finish takes the SHA-256 run printed
#[test]
fn finish_names_a_kept_request_by_its_sha() {
    let sha = "ab".repeat(32);
    assert_eq!(sha_named(Path::new(&sha)), Some(sha.as_str()));
    assert_eq!(sha_named(Path::new(&format!("{sha}.json"))), Some(sha.as_str()));
    for other in ["ab", "request.json", "/tmp/x.json", &format!("{}.json", "zz".repeat(32))] {
        assert_eq!(sha_named(Path::new(other)), None, "{other}");
    }
    let kept = Path::new("ceremonies").join(format!("{sha}.json"));
    assert_eq!(finish_hint(&kept), format!("cloud-agent ceremony finish --request {sha}"));
    assert_eq!(finish_hint(Path::new("/tmp/r.json")), "cloud-agent ceremony finish --request /tmp/r.json");
    let missing = finish_request(Path::new(&"cd".repeat(32))).unwrap_err();
    assert!(format!("{missing:#}").contains("is kept here"), "{missing:#}");
}
