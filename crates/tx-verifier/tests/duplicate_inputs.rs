//! An input contract listed twice. Canton hashes the input contracts as a map keyed by contract
//! id, so the hash keeps one copy only: a check that read another copy would sign bytes it never
//! checked. Here the captured registry transfer lists a copy of the receiver's preapproval
//! first, while the copy the hash keeps names another receiver.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use prost::Message;
use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2;
use tx_verifier::{
    HashCheck, OperationExpectation, RefusalKind, Synchronizer, VerificationResult, VerifyMode,
    VerifySetting,
};
use v2::interactive::PreparedTransaction;
use v2::interactive::daml_transaction::node::VersionedNode;
use v2::interactive::metadata::input_contract::Contract;
use v2::interactive::transaction::v1::node::NodeType;
use v2::value::Sum;

const RECORD: &str = include_str!("fixtures/devnet-20261124/transfer_cip56.jsonl");
const ELSEWHERE: &str = "elsewhere::1220e1";

/// The first captured registry transfer, its expectation and its hashing scheme.
fn captured() -> (PreparedTransaction, OperationExpectation, String) {
    let line = RECORD.lines().next().expect("a record");
    let raw: serde_json::Value = serde_json::from_str(line).expect("json");
    let bytes = BASE64
        .decode(raw["prepared_transaction"].as_str().expect("bytes"))
        .expect("base64");
    let expectation = serde_json::from_value(raw["expectation"].clone()).expect("expectation");
    let scheme = raw["hashing_scheme_version"].as_str().expect("scheme");
    (
        PreparedTransaction::decode(bytes.as_slice()).expect("prepared transaction"),
        expectation,
        scheme.to_string(),
    )
}

/// The contract the root exercises: the receiver's preapproval.
fn root_contract(p: &PreparedTransaction) -> String {
    let tx = p.transaction.as_ref().expect("transaction");
    let root = tx
        .nodes
        .iter()
        .find(|n| n.node_id == tx.roots[0])
        .expect("root");
    match root.versioned_node.as_ref() {
        Some(VersionedNode::V1(v1)) => match v1.node_type.as_ref() {
            Some(NodeType::Exercise(e)) => e.contract_id.clone(),
            other => panic!("the root is {other:?}"),
        },
        None => panic!("the root has no node"),
    }
}

/// `p` with the receiver of input contract `cid` replaced by `to`.
fn with_receiver(mut p: PreparedTransaction, cid: &str, to: &str) -> PreparedTransaction {
    let inputs = &mut p.metadata.as_mut().expect("metadata").input_contracts;
    for input in inputs.iter_mut() {
        let Some(Contract::V1(c)) = input.contract.as_mut() else {
            continue;
        };
        if c.contract_id != cid {
            continue;
        }
        let Some(Sum::Record(r)) = c.argument.as_mut().and_then(|v| v.sum.as_mut()) else {
            panic!("the preapproval is not a record");
        };
        let receiver = r.fields.iter_mut().find(|f| f.label == "receiver");
        receiver.expect("a receiver").value = Some(v2::Value {
            sum: Some(Sum::Party(to.into())),
        });
    }
    p
}

fn hash(p: &PreparedTransaction, scheme: &str) -> [u8; 32] {
    tx_verifier::hasher::try_compute_hash(&p.encode_to_vec(), scheme).expect("a hash")
}

fn verify(
    p: &PreparedTransaction,
    server: [u8; 32],
    e: &OperationExpectation,
    scheme: &str,
    mode: VerifyMode,
) -> VerificationResult {
    let bytes = p.encode_to_vec();
    tx_verifier::verify_and_hash_with(&bytes, &BASE64.encode(server), scheme, e, mode, false)
        .expect("verification")
}

#[test]
fn a_copy_listed_first_never_stands_in_for_the_preapproval_the_hash_covers() {
    let (original, expectation, scheme) = captured();
    let synchronizer = Synchronizer::expected(
        &original
            .metadata
            .as_ref()
            .expect("metadata")
            .synchronizer_id,
    );
    let mode = |strict_all, setting| VerifyMode {
        strict_all,
        setting,
        synchronizer: synchronizer.clone(),
        packages: Default::default(),
    };
    let preapproval = root_contract(&original);
    // What the hash covers: the preapproval of another receiver, refused on its own
    let signed = with_receiver(original.clone(), &preapproval, ELSEWHERE);
    let signed_hash = hash(&signed, &scheme);
    let alone = verify(
        &signed,
        signed_hash,
        &expectation,
        &scheme,
        mode(false, VerifySetting::Enforce),
    );
    assert!(!alone.accepted, "{alone:?}");
    // What a check would read first: a copy of the original preapproval
    let mut shown = signed.clone();
    let pristine = original
        .metadata
        .as_ref()
        .expect("metadata")
        .input_contracts
        .iter()
        .find(|ic| matches!(&ic.contract, Some(Contract::V1(c)) if c.contract_id == preapproval))
        .expect("the preapproval is an input contract")
        .clone();
    shown
        .metadata
        .as_mut()
        .expect("metadata")
        .input_contracts
        .insert(0, pristine);
    assert_eq!(
        hash(&shown, &scheme),
        signed_hash,
        "the hash keeps the copy listed last"
    );
    assert_ne!(signed_hash, hash(&original, &scheme));
    // Refused for its structure, unhashed, in every mode and forced
    let settings = [
        VerifySetting::Default,
        VerifySetting::Observe,
        VerifySetting::Enforce,
    ];
    for strict_all in [false, true] {
        for setting in settings {
            let m = mode(strict_all, setting);
            for m in [m.clone(), m.forced()] {
                let r = verify(&shown, signed_hash, &expectation, &scheme, m.clone());
                assert_eq!(
                    (r.accepted, r.refusal, r.computed_hash),
                    (false, Some(RefusalKind::Structure), [0u8; 32]),
                    "{m:?}: {r:?}"
                );
                assert!(matches!(r.hash_check, HashCheck::Uncomputed { .. }));
                assert_eq!(
                    r.rejection_reason.as_deref(),
                    Some(format!("input contract {preapproval} is listed more than once").as_str())
                );
            }
        }
    }
    assert!(!RefusalKind::Structure.forceable(&expectation));
    let checked = tx_verifier::structure::check(&shown, &expectation, &synchronizer);
    assert_eq!(
        checked.unwrap_err(),
        format!("input contract {preapproval} is listed more than once")
    );
    // The original, alone and with its own hash, is still signed
    let r = verify(
        &original,
        hash(&original, &scheme),
        &expectation,
        &scheme,
        mode(false, VerifySetting::Default),
    );
    assert!(r.accepted && r.hash_check == HashCheck::Match, "{r:?}");
}
