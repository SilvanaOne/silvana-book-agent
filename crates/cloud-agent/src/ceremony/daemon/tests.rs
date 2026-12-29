use message_signing::PartyPublicKey;
use signing_gate::local::sample;
use signing_gate::record::PartyRecord;

use super::*;
use crate::composite_ops::descriptor_for;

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

fn next_roots() -> [PartyPublicKey; 2] {
    sample::root_pair(sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED)
        .unwrap()
        .public_keys()
        .unwrap()
}

/// The record as the signer serves it, with nothing ordered.
fn served(record: &PartyRecord) -> RemoteKeys {
    let (op_p384, op_mldsa65) = pair(record.op_keys.current.public_keys().unwrap());
    RemoteKeys {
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
        ceremony_order: None,
        thresholds: Default::default(),
        hosting: record.hosting.clone(),
    }
}

fn ledger(dnd: u32, ptp: u32, ops: &[PartyPublicKey; 2], roots: &[PartyPublicKey; 2]) -> GetPartyTopologyStateResponse {
    GetPartyTopologyStateResponse {
        dnd_serial: dnd,
        ptp_serial: ptp,
        operational_keys: ops.iter().map(descriptor_for).collect(),
        root_owner_fingerprints: roots.iter().map(PartyPublicKey::canton_fingerprint).collect(),
        ..GetPartyTopologyStateResponse::default()
    }
}

fn temp_dir(tag: &str) -> PathBuf {
    let mut bytes = [0u8; 8];
    let _ = rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut bytes);
    let dir = std::env::temp_dir().join(format!("daemon-{tag}-{}", hex::encode(bytes)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn a_second_agent_and_a_key_changing_step_are_refused_while_the_agent_runs_but_a_genesis_is_not() {
    let dir = temp_dir("lock");
    let agent = agent_lock_in(&dir).unwrap();
    let err = agent_lock_in(&dir).unwrap_err().to_string();
    assert!(err.contains("refusing to start: another agent runs from"), "{err}");
    use CeremonyKind as K;
    for kind in [K::OpRotation, K::OpRecovery, K::RootRotation, K::HostingRemove, K::HostingThreshold] {
        let err = step_lock_in(&dir, kind, "run the step again").unwrap_err().to_string();
        assert!(err.contains("stop it first") && err.ends_with("then run the step again"), "{err}");
    }
    for kind in [K::Genesis, K::OwnerKeys] {
        assert!(step_lock_in(&dir, kind, "unused").unwrap().is_none(), "{kind:?} leaves the agent alone");
    }
    drop(agent);
    let step = step_lock_in(&dir, K::OpRotation, "unused").unwrap().expect("the step holds the lock");
    assert!(agent_lock_in(&dir).is_err(), "the agent does not start while a step holds the lock");
    drop(step);
    drop(agent_lock_in(&dir).unwrap());
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn the_agent_starts_only_where_the_ledger_shows_the_record_s_keys_at_its_serials() {
    let record = sample::composite_record("lp-1").unwrap();
    let (roots, ops) = (record.root_keys.current.public_keys().unwrap(), record.op_keys.current.public_keys().unwrap());
    let pinned = pair(roots.clone());
    let (dnd, ptp) = (record.dnd_serial, record.ptp_serial);
    let mut keys = served(&record);
    assert_eq!(agreement(&ledger(dnd, ptp, &ops, &roots), &keys, &pinned), Agreement::Agrees);
    // An ordered rotation not yet on the ledger: the agent runs on while the roots answer.
    keys.op_pending = Some(pair(next_ops()));
    keys.ceremony_order = Some(CeremonyKind::OpRotation);
    assert_eq!(agreement(&ledger(dnd, ptp, &ops, &roots), &keys, &pinned), Agreement::Agrees);
    assert_eq!(agreement(&ledger(dnd, ptp + 1, &next_ops(), &roots), &keys, &pinned), Agreement::Ahead);
    let Agreement::Differs(text) = agreement(&ledger(dnd, ptp, &next_ops(), &roots), &keys, &pinned) else {
        panic!("the pending pair at the record's serial is no change the record orders");
    };
    assert!(text.contains("operational keys are not the record's"), "{text}");
    // A hosting change on the ledger before the close: the same keys at the next hosting serial.
    keys.op_pending = None;
    keys.ceremony_order = Some(CeremonyKind::HostingThreshold);
    assert_eq!(agreement(&ledger(dnd, ptp + 1, &ops, &roots), &keys, &pinned), Agreement::Ahead);
    // A root rotation on the ledger before the close.
    keys.root_pending = Some(pair(next_roots()));
    keys.ceremony_order = Some(CeremonyKind::RootRotation);
    assert_eq!(agreement(&ledger(dnd + 1, ptp, &ops, &next_roots()), &keys, &pinned), Agreement::Ahead);
    // Nothing ordered: a ledger ahead of the record, or behind it, differs.
    keys.root_pending = None;
    keys.ceremony_order = None;
    let Agreement::Differs(text) = agreement(&ledger(dnd, ptp + 1, &ops, &roots), &keys, &pinned) else {
        panic!("a ledger ahead with nothing ordered differs");
    };
    assert!(text.contains(&format!("hosting serial {}, the signer's record at {dnd} and {ptp}", ptp + 1)), "{text}");
    keys.ptp_serial = ptp + 1;
    assert!(matches!(agreement(&ledger(dnd, ptp, &ops, &roots), &keys, &pinned), Agreement::Differs(_)));
    keys.ptp_serial = ptp;
    let Agreement::Differs(text) = agreement(&ledger(dnd, ptp, &ops, &next_roots()), &keys, &pinned) else {
        panic!("other roots differ");
    };
    assert!(text.contains("root keys are not the pinned ones"), "{text}");
}

#[test]
fn only_a_move_of_the_keys_serials_order_or_state_ends_the_wait() {
    let record = sample::composite_record("lp-1").unwrap();
    let seen = served(&record);
    let mut same = served(&record);
    same.quote_spki_hex = Some("00".into());
    assert!(!record_moved(&seen, &same));
    let moves: [fn(&mut RemoteKeys); 7] = [
        |k| k.op_p384[0] ^= 1,
        |k| k.op_pending = Some(pair(next_ops())),
        |k| k.root_pending = Some(pair(next_roots())),
        |k| k.dnd_serial += 1,
        |k| k.ptp_serial += 1,
        |k| k.ceremony_order = Some(CeremonyKind::OpRotation),
        |k| k.party_state = signing_gate::record::PartyState::Retiring,
    ];
    for (i, move_record) in moves.iter().enumerate() {
        let mut now = served(&record);
        move_record(&mut now);
        assert!(record_moved(&seen, &now), "move {i}");
    }
}

#[test]
fn the_rpc_s_topology_refusals_are_told_apart_from_other_errors() {
    for refusal in TOPOLOGY_REFUSALS {
        let e = anyhow!("status: PermissionDenied, message: \"session certificate {refusal}\"").context("open session");
        assert_eq!(topology_refusal(&e), Some(refusal));
    }
    assert_eq!(topology_refusal(&anyhow!("connection refused")), None);
}
