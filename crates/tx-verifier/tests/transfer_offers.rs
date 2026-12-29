//! Token transfers that send nothing through a preapproval: to a receiver without one the
//! transfer is offered, and the receiver accepts it later; an Amulet transfer to oneself only
//! merges or splits coins. The records were prepared by a participant from the server's
//! builders, then given synthetic parties; each carries its own recomputed hash.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing, clippy::string_slice)]

mod common;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use prost::Message;
use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2;
use tx_verifier::{OperationExpectation, RefusalKind, VerificationResult, VerifySetting};
use v2::interactive::PreparedTransaction;
use v2::interactive::daml_transaction::{Node, NodeSeed, node::VersionedNode};
use v2::interactive::transaction::v1::node::NodeType;
use v2::interactive::transaction::v1::{Create, Exercise};
use v2::value::Sum;
use v2::{Record, Value};

const OTHER: &str = "intruder::1220ff";
/// A party standing for the account the burn branch of the same choice names as receiver.
const BURN_ACCOUNT: &str =
    "burn-account::1220000000000000000000000000000000000000000000000000000000000000beef";
const SCHEME: &str = "HASHING_SCHEME_VERSION_V2";

/// The shape of a record.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Kind {
    /// CC to a receiver without a preapproval: a transfer instruction and a locked amulet.
    AmuletOffer,
    /// A registry token to a receiver without a preapproval: a transfer offer and a locked holding.
    RegistryOffer,
    /// CC to oneself: the coins merged into the amount and the change.
    AmuletSelf,
}

struct Fixture {
    id: String,
    kind: Kind,
    prepared: Vec<u8>,
    hash: String,
    expectation: OperationExpectation,
}

fn records() -> Vec<Fixture> {
    let path = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/fixtures/offers/transfer_offers.jsonl"
    );
    let records: Vec<Fixture> = std::fs::read_to_string(path)
        .expect("fixture")
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| {
            let raw: serde_json::Value = serde_json::from_str(l).expect("fixture line");
            let id = raw["fixture_id"].as_str().expect("id").to_string();
            let kind = match id.as_str() {
                "transfer_offer-amulet" => Kind::AmuletOffer,
                "transfer_offer-registry" => Kind::RegistryOffer,
                "transfer_self-amulet" => Kind::AmuletSelf,
                other => panic!("unknown record {other}"),
            };
            Fixture {
                id,
                kind,
                prepared: BASE64
                    .decode(raw["prepared_transaction"].as_str().expect("tx"))
                    .expect("base64"),
                hash: raw["prepared_transaction_hash"]
                    .as_str()
                    .expect("hash")
                    .to_string(),
                expectation: serde_json::from_value(raw["expectation"].clone())
                    .expect("expectation"),
            }
        })
        .collect();
    assert_eq!(records.len(), 3);
    records
}

fn every_mode() -> Vec<tx_verifier::VerifyMode> {
    let settings = [
        VerifySetting::Default,
        VerifySetting::Observe,
        VerifySetting::Enforce,
    ];
    [false, true]
        .into_iter()
        .flat_map(|linked| settings.map(|s| common::mode(linked, s)))
        .collect()
}

/// `bytes` verified against their own hash (any hash when theirs cannot be computed).
fn verify(
    bytes: &[u8],
    exp: &OperationExpectation,
    mode: tx_verifier::VerifyMode,
) -> VerificationResult {
    let hash =
        BASE64.encode(tx_verifier::hasher::try_compute_hash(bytes, SCHEME).unwrap_or([7u8; 32]));
    tx_verifier::verify_and_hash_with(bytes, &hash, SCHEME, exp, mode, false).expect("verification")
}

fn with(
    exp: &OperationExpectation,
    receiver: Option<&str>,
    amount: Option<&str>,
) -> OperationExpectation {
    let mut e = exp.clone();
    if let OperationExpectation::TransferCip56 {
        receiver_party,
        amount: a,
        ..
    } = &mut e
    {
        if let Some(r) = receiver {
            *receiver_party = r.into();
        }
        if let Some(x) = amount {
            *a = x.into();
        }
    }
    e
}

// ---------------------------------------------------------------------------
// Mutation helpers
// ---------------------------------------------------------------------------

fn decode(bytes: &[u8]) -> PreparedTransaction {
    PreparedTransaction::decode(bytes).expect("prepared transaction")
}
fn node_type_mut(n: &mut Node) -> &mut NodeType {
    match n.versioned_node.as_mut() {
        Some(VersionedNode::V1(v)) => v.node_type.as_mut().expect("node type"),
        None => panic!("unversioned node"),
    }
}
fn nodes_mut(p: &mut PreparedTransaction) -> &mut Vec<Node> {
    &mut p.transaction.as_mut().expect("transaction").nodes
}
fn root_mut(p: &mut PreparedTransaction) -> &mut Exercise {
    nodes_mut(p)
        .iter_mut()
        .find_map(|n| match node_type_mut(n) {
            NodeType::Exercise(e) if e.choice_id == "TransferFactory_Transfer" => Some(e),
            _ => None,
        })
        .expect("root")
}
fn create_mut<'a>(p: &'a mut PreparedTransaction, entity: &str, nth: usize) -> &'a mut Create {
    nodes_mut(p)
        .iter_mut()
        .filter_map(|n| match node_type_mut(n) {
            NodeType::Create(c)
                if c.template_id
                    .as_ref()
                    .is_some_and(|t| t.entity_name == entity) =>
            {
                Some(c)
            }
            _ => None,
        })
        .nth(nth)
        .unwrap_or_else(|| panic!("no {entity} #{nth}"))
}
fn rec_mut(v: &mut Value) -> &mut Record {
    match v.sum.as_mut() {
        Some(Sum::Record(r)) => r,
        _ => panic!("not a record"),
    }
}
fn path_mut<'a>(mut r: &'a mut Record, path: &[&str]) -> &'a mut Value {
    let (last, init) = path.split_last().expect("path");
    for label in init {
        r = rec_mut(field_mut(r, label));
    }
    field_mut(r, last)
}
fn field_mut<'a>(r: &'a mut Record, label: &str) -> &'a mut Value {
    r.fields
        .iter_mut()
        .find(|f| f.label == label)
        .and_then(|f| f.value.as_mut())
        .unwrap_or_else(|| panic!("no field {label}"))
}
fn args_mut(c: &mut Create) -> &mut Record {
    rec_mut(c.argument.as_mut().expect("argument"))
}
fn party(s: &str) -> Value {
    Value {
        sum: Some(Sum::Party(s.into())),
    }
}
fn numeric(s: &str) -> Value {
    Value {
        sum: Some(Sum::Numeric(s.into())),
    }
}
/// Duplicate the node `entity` creates under a new id, below the root.
fn duplicate_create(p: &mut PreparedTransaction, entity: &str) {
    let copy = nodes_mut(p)
        .iter()
        .find(|n| {
            matches!(&n.versioned_node, Some(VersionedNode::V1(v))
                if matches!(&v.node_type, Some(NodeType::Create(c)) if c.template_id.as_ref().is_some_and(|t| t.entity_name == entity)))
        })
        .expect("create")
        .clone();
    let id = "990".to_string();
    nodes_mut(p).push(Node {
        node_id: id.clone(),
        ..copy
    });
    root_mut(p).children.push(id);
}
/// Give the first create of `entity` another template entity.
fn rename_create(p: &mut PreparedTransaction, entity: &str, to: &str) {
    if let Some(t) = create_mut(p, entity, 0).template_id.as_mut() {
        t.entity_name = to.into();
    }
}
fn set_result(p: &mut PreparedTransaction, constructor: &str) {
    let result = rec_mut(root_mut(p).exercise_result.as_mut().expect("result"));
    if let Some(Sum::Variant(v)) = field_mut(result, "output").sum.as_mut() {
        v.constructor = constructor.into();
    }
}
/// The holdings a completed result names as received.
fn received_mut(p: &mut PreparedTransaction) -> &mut Vec<Value> {
    let result = rec_mut(root_mut(p).exercise_result.as_mut().expect("result"));
    let Some(Sum::Variant(v)) = field_mut(result, "output").sum.as_mut() else {
        panic!("output")
    };
    match field_mut(
        rec_mut(v.value.as_mut().expect("completed")),
        "receiverHoldingCids",
    )
    .sum
    .as_mut()
    {
        Some(Sum::List(l)) => &mut l.elements,
        _ => panic!("receiverHoldingCids"),
    }
}
/// The party at `path` in the root's chosen value.
fn path_party(p: &mut PreparedTransaction, path: &[&str]) -> String {
    let chosen = rec_mut(root_mut(p).chosen_value.as_mut().expect("chosen value"));
    match path_mut(chosen, path).sum.as_ref() {
        Some(Sum::Party(s)) => s.clone(),
        _ => panic!("not a party"),
    }
}
fn received_cid(p: &mut PreparedTransaction) -> String {
    match received_mut(p).first().and_then(|v| v.sum.as_ref()) {
        Some(Sum::ContractId(cid)) => cid.clone(),
        _ => panic!("no holding received"),
    }
}
/// The create of `cid`.
fn create_of_cid<'a>(p: &'a mut PreparedTransaction, cid: &str) -> &'a mut Create {
    nodes_mut(p)
        .iter_mut()
        .find_map(|n| match node_type_mut(n) {
            NodeType::Create(c) if c.contract_id == cid => Some(c),
            _ => None,
        })
        .expect("create")
}
/// A copy of the first node that `pick` takes, under a new id below the root, with a node
/// seed when it is an exercise.
fn add_below_root(
    p: &mut PreparedTransaction,
    pick: impl Fn(&NodeType) -> bool,
    edit: impl FnOnce(&mut NodeType),
) {
    let mut copy = nodes_mut(p)
        .iter()
        .find(|n| {
            matches!(&n.versioned_node, Some(VersionedNode::V1(v)) if v.node_type.as_ref().is_some_and(&pick))
        })
        .expect("node to copy")
        .clone();
    let next = nodes_mut(p)
        .iter()
        .filter_map(|n| n.node_id.parse::<i32>().ok())
        .max()
        .expect("node ids")
        + 1;
    copy.node_id = next.to_string();
    edit(node_type_mut(&mut copy));
    let exercise = matches!(node_type_mut(&mut copy), NodeType::Exercise(_));
    nodes_mut(p).push(copy);
    if exercise {
        let tx = p.transaction.as_mut().expect("transaction");
        tx.node_seeds.push(NodeSeed {
            node_id: next,
            seed: vec![u8::try_from(next).unwrap_or(0x5e); 32],
        });
    }
    root_mut(p).children.push(next.to_string());
}
fn is_choice(n: &NodeType, choice: &str) -> bool {
    matches!(n, NodeType::Exercise(e) if e.choice_id == choice)
}
fn is_fetch_of(n: &NodeType, entity: &str) -> bool {
    matches!(n, NodeType::Fetch(f) if f.template_id.as_ref().is_some_and(|t| t.entity_name == entity))
}
fn is_archive_of(n: &NodeType, entity: &str) -> bool {
    matches!(n, NodeType::Exercise(e)
        if e.choice_id == "Archive" && e.consuming && e.template_id.as_ref().is_some_and(|t| t.entity_name == entity))
}
/// The contract `cid` (of `entity`) fetched and archived again below the root, and the
/// holdings change logged once more: what a burn of a coin the transaction creates adds.
fn archive_again(p: &mut PreparedTransaction, entity: &str, cid: &str) {
    let fetched = |n: &NodeType| is_fetch_of(n, entity) || is_fetch_of(n, "Amulet");
    add_below_root(p, fetched, |n| {
        if let NodeType::Fetch(f) = n {
            f.contract_id = cid.into();
            if let Some(t) = f.template_id.as_mut() {
                t.entity_name = entity.into();
            }
        }
    });
    let archive = |n: &NodeType| is_archive_of(n, entity) || is_archive_of(n, "Amulet");
    add_below_root(p, archive, |n| {
        if let NodeType::Exercise(e) = n {
            e.contract_id = cid.into();
            if let Some(t) = e.template_id.as_mut() {
                t.entity_name = entity.into();
            }
        }
    });
    add_below_root(p, |n| is_choice(n, "EventLog_HoldingsChange"), |_| {});
}
/// What the burn branch of the same `TransferFactory_Transfer` makes from a self-transfer's
/// inputs: the split coin of the amount created, fetched and archived again, the burn logged,
/// and a completed result that names no holding received. `receiver` is the transfer's.
fn burned(p: &mut PreparedTransaction, receiver: &str) {
    let split = received_cid(p);
    archive_again(p, "Amulet", &split);
    received_mut(p).clear();
    let chosen = rec_mut(root_mut(p).chosen_value.as_mut().expect("chosen value"));
    *path_mut(chosen, &["transfer", "receiver"]) = party(receiver);
}
fn mutated(bytes: &[u8], f: impl FnOnce(&mut PreparedTransaction)) -> Vec<u8> {
    let mut p = decode(bytes);
    f(&mut p);
    p.encode_to_vec()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn a_transfer_that_sends_nothing_through_a_preapproval_is_signed_with_its_own_hash() {
    for r in records() {
        let own = tx_verifier::hasher::try_compute_hash(&r.prepared, SCHEME).expect("hash");
        assert_eq!(BASE64.encode(own), r.hash, "{}", r.id);
        for mode in every_mode() {
            let v = tx_verifier::verify_and_hash_with(
                &r.prepared,
                &r.hash,
                SCHEME,
                &r.expectation,
                mode.clone(),
                false,
            )
            .expect("verification");
            assert!(v.accepted, "{} {mode:?}: {:?}", r.id, v.rejection_reason);
            assert_eq!(v.computed_hash, own, "{}", r.id);
            assert!(v.would_refuse.is_empty(), "{}: {:?}", r.id, v.would_refuse);
            let mut flipped = own;
            flipped[0] ^= 1;
            let v = tx_verifier::verify_and_hash_with(
                &r.prepared,
                &BASE64.encode(flipped),
                SCHEME,
                &r.expectation,
                mode,
                false,
            )
            .expect("verification");
            assert!(
                !v.accepted && v.refusal == Some(RefusalKind::Hash),
                "{}",
                r.id
            );
        }
    }
}

#[test]
fn another_receiver_or_amount_is_refused_under_enforce() {
    for r in records() {
        for (what, exp) in [
            ("receiver", with(&r.expectation, Some(OTHER), None)),
            ("amount", with(&r.expectation, None, Some("999"))),
        ] {
            let v = verify(
                &r.prepared,
                &exp,
                common::mode(false, VerifySetting::Enforce),
            );
            assert!(!v.accepted, "{} with another {what}", r.id);
            let v = verify(
                &r.prepared,
                &exp,
                common::mode(true, VerifySetting::Default),
            );
            assert!(!v.accepted, "{} with another {what}: linked", r.id);
            if r.kind == Kind::AmuletSelf && what == "receiver" {
                // A transfer to oneself is no offer to another party: its shape is refused
                let v = verify(
                    &r.prepared,
                    &exp,
                    common::mode(false, VerifySetting::Default),
                );
                assert_eq!(v.refusal, Some(RefusalKind::Structure), "{}", r.id);
                continue;
            }
            let v = verify(
                &r.prepared,
                &exp,
                common::mode(false, VerifySetting::Enforce),
            );
            assert_eq!(
                v.refusal,
                Some(RefusalKind::Field),
                "{} with another {what}: {:?}",
                r.id,
                v.rejection_reason
            );
            // Observed only by an agent that is not linked, under the default setting
            let v = verify(
                &r.prepared,
                &exp,
                common::mode(false, VerifySetting::Default),
            );
            assert!(v.accepted && !v.would_refuse.is_empty(), "{}", r.id);
        }
    }
}

#[test]
fn another_shape_is_refused_in_every_mode() {
    for r in records() {
        let shapes: Vec<(&str, Vec<u8>)> = match r.kind {
            Kind::AmuletOffer => vec![
                (
                    "a second transfer instruction",
                    mutated(&r.prepared, |p| {
                        duplicate_create(p, "AmuletTransferInstruction")
                    }),
                ),
                (
                    "a second locked amulet",
                    mutated(&r.prepared, |p| duplicate_create(p, "LockedAmulet")),
                ),
                (
                    "no transfer instruction",
                    mutated(&r.prepared, |p| {
                        rename_create(p, "AmuletTransferInstruction", "Unknown")
                    }),
                ),
                (
                    "its change archived again",
                    mutated(&r.prepared, |p| {
                        let change = create_mut(p, "Amulet", 0).contract_id.clone();
                        archive_again(p, "Amulet", &change);
                    }),
                ),
            ],
            Kind::RegistryOffer => vec![
                (
                    "a second transfer offer",
                    mutated(&r.prepared, |p| duplicate_create(p, "TransferOffer")),
                ),
                (
                    "no transfer offer",
                    mutated(&r.prepared, |p| {
                        rename_create(p, "TransferOffer", "Unknown")
                    }),
                ),
                (
                    "a created holding archived again",
                    mutated(&r.prepared, |p| {
                        let created = create_mut(p, "Holding", 1).contract_id.clone();
                        archive_again(p, "Holding", &created);
                    }),
                ),
            ],
            Kind::AmuletSelf => vec![
                (
                    "a locked amulet",
                    mutated(&r.prepared, |p| rename_create(p, "Amulet", "LockedAmulet")),
                ),
                (
                    "a transfer instruction",
                    mutated(&r.prepared, |p| {
                        rename_create(p, "Amulet", "AmuletTransferInstruction")
                    }),
                ),
                (
                    "a pending result",
                    mutated(&r.prepared, |p| {
                        set_result(p, "TransferInstructionResult_Pending")
                    }),
                ),
                (
                    "a result that names no holding received",
                    mutated(&r.prepared, |p| received_mut(p).clear()),
                ),
                (
                    "a result that names a holding it does not create",
                    mutated(&r.prepared, |p| {
                        received_mut(p)[0] = Value {
                            sum: Some(Sum::ContractId("00ab".into())),
                        }
                    }),
                ),
                (
                    "the coin received created for another party",
                    mutated(&r.prepared, |p| {
                        let cid = received_cid(p);
                        *field_mut(args_mut(create_of_cid(p, &cid)), "owner") = party(OTHER)
                    }),
                ),
                (
                    "the coin received archived again",
                    mutated(&r.prepared, |p| {
                        let cid = received_cid(p);
                        archive_again(p, "Amulet", &cid);
                    }),
                ),
                (
                    "a self-transfer that burns its amount",
                    mutated(&r.prepared, |p| {
                        let sender = path_party(p, &["transfer", "sender"]);
                        burned(p, &sender)
                    }),
                ),
            ],
        };
        for (what, bytes) in shapes {
            for mode in
                every_mode()
                    .into_iter()
                    .chain([common::mode(false, VerifySetting::Default).forced()])
            {
                let v = verify(&bytes, &r.expectation, mode);
                assert!(!v.accepted, "{} with {what}: accepted", r.id);
                assert_eq!(
                    v.refusal,
                    Some(RefusalKind::Structure),
                    "{} with {what}: {:?}",
                    r.id,
                    v.rejection_reason
                );
            }
        }
    }
}

#[test]
fn records_that_differ_from_the_transfer_are_refused_under_enforce() {
    for r in records() {
        let receiver = match &r.expectation {
            OperationExpectation::TransferCip56 { receiver_party, .. } => receiver_party.clone(),
            other => panic!("not a token transfer: {other:?}"),
        };
        let changes: Vec<(&str, Vec<u8>)> = match r.kind {
            Kind::AmuletOffer => vec![
                (
                    "a completed result",
                    mutated(&r.prepared, |p| {
                        set_result(p, "TransferInstructionResult_Completed")
                    }),
                ),
                (
                    "the instruction's receiver",
                    mutated(&r.prepared, |p| {
                        *path_mut(
                            args_mut(create_mut(p, "AmuletTransferInstruction", 0)),
                            &["transfer", "receiver"],
                        ) = party(OTHER)
                    }),
                ),
                (
                    "the locked amount",
                    mutated(&r.prepared, |p| {
                        *path_mut(
                            args_mut(create_mut(p, "LockedAmulet", 0)),
                            &["amulet", "amount", "initialAmount"],
                        ) = numeric("999.0000000000")
                    }),
                ),
                (
                    "the lock holders",
                    mutated(&r.prepared, |p| {
                        let holders = path_mut(
                            args_mut(create_mut(p, "LockedAmulet", 0)),
                            &["lock", "holders"],
                        );
                        if let Some(Sum::List(l)) = holders.sum.as_mut() {
                            l.elements.push(party(OTHER));
                        }
                    }),
                ),
                (
                    "the change's owner",
                    mutated(&r.prepared, |p| {
                        *field_mut(args_mut(create_mut(p, "Amulet", 0)), "owner") = party(OTHER)
                    }),
                ),
            ],
            Kind::RegistryOffer => vec![
                (
                    "a completed result",
                    mutated(&r.prepared, |p| {
                        set_result(p, "TransferInstructionResult_Completed")
                    }),
                ),
                (
                    "the offer's amount",
                    mutated(&r.prepared, |p| {
                        *path_mut(
                            args_mut(create_mut(p, "TransferOffer", 0)),
                            &["transfer", "amount"],
                        ) = numeric("999.0000000000")
                    }),
                ),
                (
                    "the lockers",
                    mutated(&r.prepared, |p| {
                        let lock = path_mut(args_mut(create_mut(p, "Holding", 0)), &["lock"]);
                        let Some(Sum::Optional(opt)) = lock.sum.as_mut() else {
                            panic!("lock")
                        };
                        let lock = rec_mut(opt.value.as_mut().expect("lock"));
                        if let Some(Sum::Record(set)) = field_mut(lock, "lockers").sum.as_mut()
                            && let Some(Sum::GenMap(m)) =
                                set.fields[0].value.as_mut().and_then(|v| v.sum.as_mut())
                        {
                            let unit = m.entries[0].value.clone();
                            m.entries.push(v2::gen_map::Entry {
                                key: Some(party(OTHER)),
                                value: unit,
                            });
                        }
                    }),
                ),
                (
                    "a second locked holding",
                    mutated(&r.prepared, |p| duplicate_create(p, "Holding")),
                ),
                (
                    "a holding for the receiver",
                    mutated(&r.prepared, |p| {
                        *field_mut(args_mut(create_mut(p, "Holding", 1)), "owner") =
                            party(&receiver)
                    }),
                ),
            ],
            Kind::AmuletSelf => vec![
                (
                    "a coin for another party",
                    mutated(&r.prepared, |p| {
                        *field_mut(args_mut(create_mut(p, "Amulet", 0)), "owner") = party(OTHER)
                    }),
                ),
                (
                    "another amount received",
                    mutated(&r.prepared, |p| {
                        for nth in 0..2 {
                            *path_mut(
                                args_mut(create_mut(p, "Amulet", nth)),
                                &["amount", "initialAmount"],
                            ) = numeric("999.0000000000");
                        }
                    }),
                ),
            ],
        };
        for (what, bytes) in changes {
            let v = verify(
                &bytes,
                &r.expectation,
                common::mode(false, VerifySetting::Enforce),
            );
            assert!(!v.accepted, "{} with {what}: accepted", r.id);
            assert_eq!(
                v.refusal,
                Some(RefusalKind::Field),
                "{} with {what}: {:?}",
                r.id,
                v.rejection_reason
            );
            let v = verify(
                &bytes,
                &r.expectation,
                common::mode(true, VerifySetting::Default),
            );
            assert!(!v.accepted, "{} with {what}: a linked agent accepted", r.id);
        }
    }
}

/// The modes an agent verifies in, and a forced verification.
fn every_mode_and_forced() -> Vec<tx_verifier::VerifyMode> {
    every_mode()
        .into_iter()
        .chain([common::mode(false, VerifySetting::Default).forced()])
        .collect()
}

/// `bytes` refused for their structure in every mode, with their own hash, and the reason
/// names `needle`.
fn refused_for_structure(bytes: &[u8], exp: &OperationExpectation, what: &str, needle: &str) {
    let own = tx_verifier::hasher::try_compute_hash(bytes, SCHEME).expect("hash");
    for mode in every_mode_and_forced() {
        let v = tx_verifier::verify_and_hash_with(
            bytes,
            &BASE64.encode(own),
            SCHEME,
            exp,
            mode.clone(),
            false,
        )
        .expect("verification");
        assert!(!v.accepted, "{what} {mode:?}: accepted");
        assert_eq!(
            v.refusal,
            Some(RefusalKind::Structure),
            "{what} {mode:?}: {:?}",
            v.rejection_reason
        );
        let reason = v.rejection_reason.unwrap_or_default();
        assert!(reason.contains(needle), "{what}: {reason}");
    }
}

// The same TransferFactory_Transfer choice on ExternalPartyAmuletRules has a burn branch
// (receiver: the burn account): the inputs archived, the amount split off for the sender,
// that coin fetched and archived again, the burn logged, and a completed result naming no
// holding received. Every node is one a self-transfer may contain, so the branch must come
// from the transaction's own transfer, and the coins it creates must stay.
#[test]
fn the_burn_branch_of_the_transfer_choice_is_never_signed_as_a_self_transfer() {
    let record = records()
        .into_iter()
        .find(|r| r.kind == Kind::AmuletSelf)
        .expect("self-transfer record");
    let exp = &record.expectation;
    // The honest self-transfer is signed in every mode
    for mode in every_mode_and_forced() {
        let v = verify(&record.prepared, exp, mode.clone());
        assert!(v.accepted, "{mode:?}: {:?}", v.rejection_reason);
    }
    let burn = mutated(&record.prepared, |p| burned(p, BURN_ACCOUNT));
    refused_for_structure(
        &burn,
        exp,
        "the burn branch",
        "the transfer is to another party, not to the sender itself as requested",
    );
    // The same nodes under a transfer that names the sender as receiver
    let burn_to_self = mutated(&record.prepared, |p| {
        let sender = path_party(p, &["transfer", "sender"]);
        burned(p, &sender)
    });
    refused_for_structure(
        &burn_to_self,
        exp,
        "a self-transfer that burns",
        "consumes a contract created in the self-transfer",
    );
    // Each part alone
    let none_received = mutated(&record.prepared, |p| received_mut(p).clear());
    refused_for_structure(
        &none_received,
        exp,
        "no holding received",
        "names no holding received",
    );
    let archived = mutated(&record.prepared, |p| {
        let cid = received_cid(p);
        archive_again(p, "Amulet", &cid);
    });
    refused_for_structure(
        &archived,
        exp,
        "the received coin archived",
        "consumes a contract created in the self-transfer",
    );
    // Requested as a transfer to the burn account, the burn has the shape of no offer
    let to_burn = with(exp, Some(BURN_ACCOUNT), None);
    refused_for_structure(
        &burn,
        &to_burn,
        "the burn as a transfer",
        "transfer instructions",
    );
}

// Whether a transfer goes to its own sender is read from the transaction, and a request of
// the other kind is refused for its structure: never only observed.
#[test]
fn a_request_of_the_other_kind_is_refused_for_its_structure() {
    for r in records() {
        let (sender, receiver) = match &r.expectation {
            OperationExpectation::TransferCip56 {
                sender_party,
                receiver_party,
                ..
            } => (sender_party.clone(), receiver_party.clone()),
            other => panic!("not a token transfer: {other:?}"),
        };
        let (exp, needle) = if r.kind == Kind::AmuletSelf {
            (
                with(&r.expectation, Some(OTHER), None),
                "the transfer is to its own sender, not to the requested receiver",
            )
        } else {
            assert_ne!(sender, receiver, "{}", r.id);
            (
                with(&r.expectation, Some(sender.as_str()), None),
                "the transfer is to another party, not to the sender itself as requested",
            )
        };
        refused_for_structure(&r.prepared, &exp, &r.id, needle);
    }
}
