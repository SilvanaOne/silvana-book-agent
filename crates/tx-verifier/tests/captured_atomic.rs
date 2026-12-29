//! Captured devnet records: atomic DvP settlements and their venue, ticket and split upkeep.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing, clippy::string_slice)]

mod common;

use common::Captured;
use prost::Message;
use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2 as v2;
use tx_verifier::{Coverage, ExpectedFee, OperationExpectation, VerifySetting, WouldRefuse};
use v2::interactive::daml_transaction::node::VersionedNode;
use v2::interactive::daml_transaction::Node;
use v2::interactive::metadata::input_contract::Contract as InputContract;
use v2::interactive::transaction::v1::node::NodeType;
use v2::interactive::transaction::v1::{Create, Exercise};
use v2::interactive::PreparedTransaction;
use v2::value::Sum;
use v2::Value;

const OTHER: &str = "other::1220eeeeeeee";

/// The fee fields of the prepare request, read with its field numbers.
#[derive(Clone, PartialEq, Message)]
struct AtomicRequest {
    #[prost(message, optional, tag = "10")]
    settle: Option<SettleParams>,
}

#[derive(Clone, PartialEq, Message)]
struct SettleParams {
    #[prost(message, repeated, tag = "18")]
    lp_fees: Vec<FeeSpec>,
}

#[derive(Clone, PartialEq, Message)]
struct FeeSpec {
    #[prost(string, tag = "1")]
    receiver: String,
    #[prost(string, tag = "2")]
    instrument_admin: String,
    #[prost(string, tag = "3")]
    instrument_id: String,
    #[prost(string, tag = "4")]
    amount: String,
}

/// The record's expectation with the request's signed fees and, unless `unpinned`, the fee pin.
fn settle_expectation(c: &Captured, unpinned: bool) -> OperationExpectation {
    let request = AtomicRequest::decode(c.request.as_slice()).expect("atomic request");
    let fees = request.settle.expect("settle params").lp_fees;
    assert!(!fees.is_empty(), "{}: no signed fee", c.fixture_id);
    let mut e = c.expectation.clone();
    let OperationExpectation::AtomicDvpSettle { expected_fees, fee_party, .. } = &mut e else {
        panic!("{}: not a settle", c.fixture_id)
    };
    *expected_fees = fees
        .into_iter()
        .map(|f| ExpectedFee {
            receiver: f.receiver,
            instrument_admin: f.instrument_admin,
            instrument_id: f.instrument_id,
            amount: f.amount,
        })
        .collect();
    *fee_party = (!unpinned).then(|| common::pins().party_fee);
    e
}

#[track_caller]
fn assert_flagged(bytes: &[u8], e: &OperationExpectation, needle: &str, what: &str) {
    let (r, observed) = common::inspect_bytes(bytes, e);
    let all = format!("{:?} {observed:?}", r.rejection_reason);
    assert!((!r.accepted || !observed.is_empty()) && all.contains(needle), "{what}: {all}");
}

fn nodes_mut(p: &mut PreparedTransaction) -> &mut Vec<Node> {
    &mut p.transaction.as_mut().expect("transaction").nodes
}

fn node_type_mut(node: &mut Node) -> &mut NodeType {
    let VersionedNode::V1(n) = node.versioned_node.as_mut().expect("versioned node");
    n.node_type.as_mut().expect("node type")
}

fn root_id(p: &PreparedTransaction) -> String {
    p.transaction.as_ref().and_then(|t| t.roots.first()).cloned().expect("a root")
}

fn settle_mut(p: &mut PreparedTransaction) -> &mut Exercise {
    let root = root_id(p);
    let node = nodes_mut(p).iter_mut().find(|n| n.node_id == root).expect("root node");
    match node_type_mut(node) {
        NodeType::Exercise(ex) => ex,
        _ => panic!("the root is not an exercise"),
    }
}

/// The value at `path` inside a record value.
fn field_mut<'a>(mut v: &'a mut Value, path: &[&str]) -> &'a mut Value {
    for label in path {
        let Some(Sum::Record(r)) = v.sum.as_mut() else { panic!("{label}: not in a record") };
        v = r
            .fields
            .iter_mut()
            .find(|f| f.label == *label)
            .and_then(|f| f.value.as_mut())
            .unwrap_or_else(|| panic!("no field {label}"));
    }
    v
}

/// The settle's `fees` list.
fn fees_mut(p: &mut PreparedTransaction) -> &mut Vec<Value> {
    let chosen = settle_mut(p).chosen_value.as_mut().expect("chosen value");
    let Some(Sum::Optional(o)) = field_mut(chosen, &["fees"]).sum.as_mut() else { panic!("fees is not optional") };
    let Some(Sum::List(l)) = o.value.as_mut().and_then(|v| v.sum.as_mut()) else { panic!("fees is not a list") };
    &mut l.elements
}

fn venue_mut<'a>(p: &'a mut PreparedTransaction, venue_cid: &str) -> &'a mut Create {
    p.metadata
        .as_mut()
        .expect("metadata")
        .input_contracts
        .iter_mut()
        .find_map(|ic| match ic.contract.as_mut() {
            Some(InputContract::V1(c)) if c.contract_id == venue_cid => Some(c),
            _ => None,
        })
        .expect("the venue input")
}

/// A copy of the Amulet created for `owner`, owned by `new_owner`, with a fresh id.
fn amulet_copy(p: &PreparedTransaction, owner: &str, new_owner: &str, n: u8) -> Node {
    let owned_by = |c: &Create| {
        c.template_id.as_ref().is_some_and(|t| t.entity_name == "Amulet" && t.module_name == "Splice.Amulet")
            && c.argument.as_ref().is_some_and(|a| format!("{a:?}").contains(owner))
    };
    let mut node = p
        .transaction
        .as_ref()
        .expect("transaction")
        .nodes
        .iter()
        .find(|n| {
            let Some(VersionedNode::V1(v1)) = n.versioned_node.as_ref() else { return false };
            matches!(v1.node_type.as_ref(), Some(NodeType::Create(c)) if owned_by(c))
        })
        .expect("an Amulet for the owner")
        .clone();
    node.node_id = format!("copy-{n}");
    if let NodeType::Create(c) = node_type_mut(&mut node) {
        c.contract_id = format!("00{}", format!("{n:02x}").repeat(32));
        let arg = c.argument.as_mut().expect("argument");
        field_mut(arg, &["owner"]).sum = Some(Sum::Party(new_owner.into()));
    }
    node
}

/// The created contract `cid`, handed to `new_owner` in place.
fn reown(p: &mut PreparedTransaction, cid: &str, new_owner: &str) {
    let node = nodes_mut(p)
        .iter_mut()
        .find(|n| {
            let Some(VersionedNode::V1(v1)) = n.versioned_node.as_ref() else { return false };
            matches!(v1.node_type.as_ref(), Some(NodeType::Create(c)) if c.contract_id == cid)
        })
        .expect("the created contract");
    if let NodeType::Create(c) = node_type_mut(node) {
        let arg = c.argument.as_mut().expect("argument");
        field_mut(arg, &["owner"]).sum = Some(Sum::Party(new_owner.into()));
    }
}

#[test]
fn atomic_dvp_settle_hash_and_facts() {
    common::assert_hash_and_facts("atomic_dvp_settle");
}

#[test]
fn atomic_dvp_settle_inspects_clean() {
    for c in common::load("atomic_dvp_settle") {
        let (r, observed) = common::inspect_bytes(&c.prepared, &settle_expectation(&c, false));
        assert!(r.accepted, "{} ({}): refused: {:?}", c.fixture_id, c.source, r.rejection_reason);
        assert!(!r.summary.starts_with("[STUB]"), "{}: {}", c.fixture_id, r.summary);
        assert!(r.warnings.is_empty(), "{} ({}): warnings {:?}", c.fixture_id, c.source, r.warnings);
        assert!(observed.is_empty(), "{} ({}): enforce would refuse {:?}", c.fixture_id, c.source, observed);
    }
}

#[test]
fn an_unpinned_fee_party_is_a_warning_never_a_refusal() {
    for c in common::load("atomic_dvp_settle") {
        let e = settle_expectation(&c, true);
        let (r, observed) = common::inspect_bytes(&c.prepared, &e);
        assert!(r.accepted && observed.is_empty(), "{}: {:?} {observed:?}", c.fixture_id, r.rejection_reason);
        assert!(r.warnings.iter().any(|w| w.contains("PARTY_FEE")), "{}: {:?}", c.fixture_id, r.warnings);
        // Observed or enforced, the missing pin alone is no inspector refusal.
        for strict_all in [false, true] {
            let mode = common::mode(strict_all, VerifySetting::Default);
            let v = tx_verifier::verify_and_hash_with(&c.prepared, &c.server_hash_base64, &c.hashing_scheme_version, &e, mode, false)
                .expect("verification");
            assert!(v.accepted, "{} strict_all={strict_all}: {:?}", c.fixture_id, v.rejection_reason);
            assert!(!v.would_refuse.iter().any(|w| matches!(w, WouldRefuse::Inspector(_))), "{}: {:?}", c.fixture_id, v.would_refuse);
            assert!(v.warnings.iter().any(|w| w.contains("PARTY_FEE")), "{}: {:?}", c.fixture_id, v.warnings);
        }
        let v = common::verify_default(&c);
        assert!(v.accepted, "{}: {:?}", c.fixture_id, v.rejection_reason);
    }
}

#[test]
fn atomic_settle_mutations_are_flagged() {
    let pins = common::pins();
    for c in common::load("atomic_dvp_settle") {
        let e = settle_expectation(&c, false);
        let OperationExpectation::AtomicDvpSettle { venue_cid, .. } = &e else { panic!("not a settle") };
        let mutated = |f: &dyn Fn(&mut PreparedTransaction)| {
            let mut p = common::prepared_transaction(&c);
            f(&mut p);
            common::encode(&p)
        };
        let fee_field = |path: &'static [&'static str], sum: Sum| {
            move |p: &mut PreparedTransaction| {
                let fee = fees_mut(p).first_mut().expect("a fee");
                field_mut(fee, path).sum = Some(sum.clone());
            }
        };
        let cases: [(&str, &str, Vec<u8>); 7] = [
            ("LP", "LP", mutated(&|p| {
                let arg = venue_mut(p, venue_cid).argument.as_mut().expect("venue argument");
                field_mut(arg, &["lp"]).sum = Some(Sum::Party(OTHER.into()));
            })),
            ("amounts", "amount", mutated(&|p| {
                let chosen = settle_mut(p).chosen_value.as_mut().expect("chosen value");
                field_mut(chosen, &["quote", "baseAmount"]).sum = Some(Sum::Numeric("1.0000000000".into()));
            })),
            ("fee receiver", "fee", mutated(&fee_field(&["receiver"], Sum::Party(OTHER.into())))),
            ("extra fee", "fee", mutated(&|p| {
                let fees = fees_mut(p);
                let first = fees.first().cloned().expect("a fee");
                fees.push(first);
            })),
            ("non-CC fee", "fee", mutated(&fee_field(&["instrumentId", "id"], Sum::Text("USDC".into())))),
            ("extra outflow", "outflow", mutated(&|p| {
                let copy = amulet_copy(p, &pins.party_fee, OTHER, 1);
                settle_mut(p).children.push(copy.node_id.clone());
                nodes_mut(p).push(copy);
            })),
            ("second root", "root", mutated(&|p| {
                let copy = amulet_copy(p, &pins.party_fee, &c.party, 2);
                if let Some(tx) = p.transaction.as_mut() {
                    tx.roots.push(copy.node_id.clone());
                }
                nodes_mut(p).push(copy);
            })),
        ];
        for (what, needle, bytes) in cases {
            assert_flagged(&bytes, &e, needle, &format!("{} {what}", c.fixture_id));
        }
    }
}


#[test]
fn lp_change_never_absorbs_the_users_own_holdings() {
    let settles = common::load("atomic_dvp_settle");
    if settles.is_empty() {
        return;
    }
    let mut judged = 0;
    for c in settles {
        let e = settle_expectation(&c, false);
        let OperationExpectation::AtomicDvpSettle { lp_party, side, base_instrument_id, quote_instrument_id, .. } = &e else {
            panic!("not a settle")
        };
        // The LP's change is in CC where the user receives CC: hand the user's CC to the LP.
        let proceeds = if side == "Buy" { base_instrument_id } else { quote_instrument_id };
        if proceeds != "Amulet" {
            continue;
        }
        let facts = common::facts(&c);
        let cc = facts.inflows.iter().find(|h| h.instrument_id == "Amulet").expect("the user's CC");
        let mut p = common::prepared_transaction(&c);
        reown(&mut p, &cc.contract_id, lp_party);
        assert_flagged(&common::encode(&p), &e, "net outflow", &format!("{} user CC to the LP", c.fixture_id));
        judged += 1;
    }
    assert!(judged > 0, "no settle pays the user in CC");
}

// Venue, ticket and split upkeep.

const UPKEEP: [&str; 4] = ["create_atomic_dvp_venue", "issue_tickets", "split_holdings", "update_venue_key"];

fn root_mut(p: &mut PreparedTransaction) -> &mut Exercise {
    settle_mut(p)
}

/// The node id of the created contract `cid`.
fn created_node_id(p: &PreparedTransaction, cid: &str) -> String {
    p.transaction
        .as_ref()
        .expect("transaction")
        .nodes
        .iter()
        .find(|n| {
            let Some(VersionedNode::V1(v1)) = n.versioned_node.as_ref() else { return false };
            matches!(v1.node_type.as_ref(), Some(NodeType::Create(c)) if c.contract_id == cid)
        })
        .map(|n| n.node_id.clone())
        .expect("the created contract")
}

/// Sets `label` of the created contract `cid`.
fn set_created(p: &mut PreparedTransaction, cid: &str, label: &str, sum: Sum) {
    let id = created_node_id(p, cid);
    let node = nodes_mut(p).iter_mut().find(|n| n.node_id == id).expect("the node");
    if let NodeType::Create(c) = node_type_mut(node) {
        field_mut(c.argument.as_mut().expect("argument"), &[label]).sum = Some(sum);
    }
}

/// Drops the created contract `cid`, a child of the root.
fn drop_created(p: &mut PreparedTransaction, cid: &str) {
    let id = created_node_id(p, cid);
    let children = &mut root_mut(p).children;
    let before = children.len();
    children.retain(|c| *c != id);
    assert_eq!(children.len() + 1, before, "the contract is not a child of the root");
    nodes_mut(p).retain(|n| n.node_id != id);
}

fn mutated(c: &common::Captured, f: impl FnOnce(&mut PreparedTransaction)) -> Vec<u8> {
    let mut p = common::prepared_transaction(c);
    f(&mut p);
    common::encode(&p)
}

fn expecting(c: &common::Captured, f: impl FnOnce(&mut OperationExpectation)) -> OperationExpectation {
    let mut e = c.expectation.clone();
    f(&mut e);
    e
}

#[test]
fn upkeep_hash_and_facts() {
    for kind in UPKEEP {
        common::assert_hash_and_facts(kind);
    }
}

#[test]
fn upkeep_inspects_clean_in_every_mode() {
    for kind in UPKEEP {
        common::assert_inspects_clean(kind);
        for c in common::load(kind) {
            assert_eq!(c.expectation.coverage(), Coverage::Fields, "{}", c.fixture_id);
            let r = common::inspect(&c);
            assert!(r.summary.contains(" checked: "), "{}: {}", c.fixture_id, r.summary);
            for strict_all in [false, true] {
                let v = common::verify(&c, common::mode(strict_all, VerifySetting::Default));
                assert!(v.accepted && v.would_refuse.is_empty(), "{} {strict_all}: {:?} {:?}", c.fixture_id, v.rejection_reason, v.would_refuse);
            }
        }
    }
}

#[test]
fn ticket_mutations_are_flagged() {
    for c in common::load("issue_tickets") {
        let f = common::facts(&c);
        let [first, second, ..] = f.tickets.as_slice() else { panic!("{}: fewer than two tickets", c.fixture_id) };
        let cases = [
            ("a ticket fewer", "tickets", mutated(&c, |p| drop_created(p, &first.contract_id)), c.expectation.clone()),
            ("another LP", "not the LP", mutated(&c, |p| set_created(p, &first.contract_id, "lp", Sum::Party(OTHER.into()))), c.expectation.clone()),
            ("a repeated id", "repeat", mutated(&c, |p| set_created(p, &second.contract_id, "ticketId", Sum::Text(first.ticket_id.clone()))), c.expectation.clone()),
            ("a larger count", "tickets", c.prepared.clone(), expecting(&c, |e| {
                if let OperationExpectation::IssueTickets { ticket_count, .. } = e {
                    *ticket_count += 1;
                }
            })),
        ];
        for (what, needle, bytes, e) in cases {
            assert_flagged(&bytes, &e, needle, &format!("{} {what}", c.fixture_id));
        }
    }
}

#[test]
fn split_mutations_are_flagged() {
    for c in common::load("split_holdings") {
        let f = common::facts(&c);
        let small = f.inflows.iter().min_by_key(|h| h.amount).expect("an output");
        let change = f.inflows.iter().max_by_key(|h| h.amount).expect("an output");
        let more = (change.amount + tx_verifier::facts::Decimal::ONE).to_string();
        let cases = [
            ("an output to another party", "outflow", mutated(&c, |p| set_created(p, &small.contract_id, "owner", Sum::Party(OTHER.into()))), c.expectation.clone()),
            ("a larger change", "outputs total", mutated(&c, |p| set_created(p, &change.contract_id, "amount", Sum::Numeric(more))), c.expectation.clone()),
            ("other inputs", "named inputs", c.prepared.clone(), expecting(&c, |e| {
                if let OperationExpectation::SplitHoldings { input_cids, .. } = e {
                    *input_cids = vec!["00ff".into()];
                }
            })),
            ("another instrument", "inputs are not", c.prepared.clone(), expecting(&c, |e| {
                if let OperationExpectation::SplitHoldings { instrument_id, .. } = e {
                    *instrument_id = "Amulet".into();
                }
            })),
        ];
        for (what, needle, bytes, e) in cases {
            assert_flagged(&bytes, &e, needle, &format!("{} {what}", c.fixture_id));
        }
        // The count of denominations only describes the split; its outputs are checked whole.
        let any_count = expecting(&c, |e| {
            if let OperationExpectation::SplitHoldings { split_count, .. } = e {
                *split_count += 6;
            }
        });
        let (r, observed) = common::inspect_bytes(&c.prepared, &any_count);
        assert!(r.accepted && observed.is_empty(), "{}: {:?} {observed:?}", c.fixture_id, r.rejection_reason);
    }
}

#[test]
fn venue_terms_the_gate_checks_reach_the_facts_as_the_transaction_states_them() {
    for c in common::load("create_atomic_dvp_venue") {
        let f = common::facts(&c);
        let venue = f.venues.first().expect("a venue");
        let (cid, terms) = (venue.contract_id.clone(), venue.terms.clone());
        let changed = |path: &[&str], sum: Sum| {
            mutated(&c, |p| {
                let id = created_node_id(p, &cid);
                let node = nodes_mut(p).iter_mut().find(|n| n.node_id == id).expect("the node");
                if let NodeType::Create(created) = node_type_mut(node) {
                    field_mut(created.argument.as_mut().expect("argument"), path).sum = Some(sum);
                }
            })
        };
        let cases = [
            ("provider", changed(&["provider"], Sum::Party(OTHER.into()))),
            ("base admin", changed(&["baseInstrumentId", "admin"], Sum::Party(OTHER.into()))),
            ("base id", changed(&["baseInstrumentId", "id"], Sum::Text("OTHER".into()))),
            ("quote admin", changed(&["quoteInstrumentId", "admin"], Sum::Party(OTHER.into()))),
            ("quote id", changed(&["quoteInstrumentId", "id"], Sum::Text("OTHER".into()))),
        ];
        for (what, bytes) in cases {
            let read = tx_verifier::facts::extract_facts(&bytes, &c.party).expect("facts");
            let [v] = read.venues.as_slice() else { panic!("{what}: not one venue") };
            assert_ne!(v.terms, terms, "{}: another {what} reaches the facts", c.fixture_id);
            // The inspector leaves the provider and the market to the signer's record.
            let (r, observed) = common::inspect_bytes(&bytes, &c.expectation);
            assert!(r.accepted && observed.is_empty(), "{}: {what}: {:?} {observed:?}", c.fixture_id, r.rejection_reason);
        }
    }
}

#[test]
fn venue_mutations_are_flagged() {
    for c in common::load("create_atomic_dvp_venue") {
        let f = common::facts(&c);
        let venue = f.venues.first().expect("a venue").contract_id.clone();
        let second_root = |p: &mut PreparedTransaction| {
            let id = created_node_id(p, &venue);
            let mut copy = nodes_mut(p).iter().find(|n| n.node_id == id).cloned().expect("the venue node");
            copy.node_id = "copy-1".into();
            if let NodeType::Create(created) = node_type_mut(&mut copy) {
                created.contract_id = format!("00{}", "01".repeat(32));
            }
            if let Some(tx) = p.transaction.as_mut() {
                tx.roots.push(copy.node_id.clone());
            }
            nodes_mut(p).push(copy);
        };
        let cases = [
            ("another LP", "LP", mutated(&c, |p| set_created(p, &venue, "lp", Sum::Party(OTHER.into()))), c.expectation.clone()),
            ("another pair", "pair", mutated(&c, |p| set_created(p, &venue, "pairName", Sum::Text("CBTC-USDC".into()))), c.expectation.clone()),
            ("another key", "quote key", mutated(&c, |p| set_created(p, &venue, "quotePublicKey", Sum::Text("30aa".into()))), c.expectation.clone()),
            ("a second root", "root", mutated(&c, second_root), c.expectation.clone()),
            ("another requested key", "quote key", c.prepared.clone(), expecting(&c, |e| {
                if let OperationExpectation::CreateAtomicDvpVenue { quote_public_key_spki_hex, .. } = e {
                    *quote_public_key_spki_hex = "30aa".into();
                }
            })),
        ];
        for (what, needle, bytes, e) in cases {
            assert_flagged(&bytes, &e, needle, &format!("{} {what}", c.fixture_id));
        }
    }
}

#[test]
fn venue_key_mutations_are_flagged() {
    for c in common::load("update_venue_key") {
        let f = common::facts(&c);
        let venue = f.venues.first().expect("a venue").contract_id.clone();
        let OperationExpectation::UpdateVenueKey { venue_cid, .. } = &c.expectation else { panic!("not a key update") };
        let old = venue_cid.clone();
        let cases = [
            ("another pair", "terms", mutated(&c, |p| set_created(p, &venue, "pairName", Sum::Text("CBTC-USDC".into()))), c.expectation.clone()),
            ("another key", "quote key", mutated(&c, |p| set_created(p, &venue, "quotePublicKey", Sum::Text("30aa".into()))), c.expectation.clone()),
            // The consumed venue unlisted: a structural refusal, before its terms are read
            ("no input venue", "consumes unlisted contract", mutated(&c, |p| {
                let inputs = &mut p.metadata.as_mut().expect("metadata").input_contracts;
                inputs.retain(|ic| !matches!(ic.contract.as_ref(), Some(InputContract::V1(v)) if v.contract_id == old));
            }), c.expectation.clone()),
            ("another venue", "root", c.prepared.clone(), expecting(&c, |e| {
                if let OperationExpectation::UpdateVenueKey { venue_cid, .. } = e {
                    *venue_cid = format!("00{}", "02".repeat(32));
                }
            })),
            ("another LP", "act_as", c.prepared.clone(), expecting(&c, |e| {
                if let OperationExpectation::UpdateVenueKey { lp_party, .. } = e {
                    *lp_party = OTHER.into();
                }
            })),
        ];
        for (what, needle, bytes, e) in cases {
            assert_flagged(&bytes, &e, needle, &format!("{} {what}", c.fixture_id));
        }
    }
}

#[test]
fn a_settle_or_upkeep_of_another_shape_is_refused_in_every_mode() {
    use v2::interactive::transaction::v1::Create;
    use v2::{Identifier, Record, RecordField, Value};
    let record = |fields: Vec<(&str, Value)>| Value {
        sum: Some(Sum::Record(Record {
            record_id: None,
            fields: fields.into_iter().map(|(l, v)| RecordField { label: l.into(), value: Some(v) }).collect(),
        })),
    };
    let create = |module: &str, entity: &str, cid: &str, argument: Value, party: &str| {
        NodeType::Create(Create {
            lf_version: "2.1".into(),
            contract_id: cid.into(),
            package_name: "pkg".into(),
            template_id: Some(Identifier { package_id: "ab".repeat(32), module_name: module.into(), entity_name: entity.into() }),
            argument: Some(argument),
            signatories: vec![party.into()],
            ..Default::default()
        })
    };
    for c in common::load("atomic_dvp_settle") {
        let e = settle_expectation(&c, false);
        let p = common::prepared_transaction(&c);
        let root = root_id(&p);
        let what = |w: &str| format!("{} {w}", c.fixture_id);
        // A template outside the model, a create whose record the facts cannot read, a settle of another venue
        let foreign = create("Foo", "Bar", "00f0", record(vec![]), &c.party);
        let bytes = common::encode(&common::with_exercise_below(&p, &root, "990", foreign));
        common::assert_structure_refused(&bytes, &e, "unmodelled templates [\"Foo:Bar\"]", &what("foreign"));
        let unreadable = create("Splice.Amulet", "Amulet", "00f1", record(vec![("owner", Value { sum: Some(Sum::Party(c.party.clone())) })]), &c.party);
        let bytes = common::encode(&common::with_exercise_below(&p, &root, "991", unreadable));
        common::assert_structure_refused(&bytes, &e, "the transaction facts are unreadable", &what("unreadable"));
        let mut other_venue = settle_expectation(&c, false);
        if let OperationExpectation::AtomicDvpSettle { venue_cid, .. } = &mut other_venue {
            *venue_cid = format!("00{}", "03".repeat(32));
        }
        common::assert_structure_refused(&c.prepared, &other_venue, "expected one root AtomicDVP_Settle", &what("venue"));
    }
    // An upkeep that makes what another operation makes
    for c in common::load("create_atomic_dvp_venue") {
        let p = common::prepared_transaction(&c);
        let ticket = record(vec![
            ("lp", Value { sum: Some(Sum::Party(c.party.clone())) }),
            ("ticketId", Value { sum: Some(Sum::Text("t-1".into())) }),
        ]);
        let ticket = create("AtomicDVP", "SettlementTicket", "00f2", ticket, &c.party);
        let bytes = common::encode(&common::with_exercise_below(&p, "0", "90", ticket));
        common::assert_structure_refused(&bytes, &c.expectation, "the transaction creates 1 ticket(s)", &c.fixture_id);
        let lp = expecting(&c, |e| {
            if let OperationExpectation::CreateAtomicDvpVenue { lp_party, .. } = e {
                *lp_party = OTHER.into();
            }
        });
        common::assert_structure_refused(&c.prepared, &lp, "act_as", &c.fixture_id);
    }
    for c in common::load("issue_tickets") {
        let as_split = OperationExpectation::SplitHoldings {
            lp_party: c.party.clone(),
            instrument_id: "USDC".into(),
            split_count: 1,
            input_cids: vec![],
        };
        common::assert_structure_refused(&c.prepared, &as_split, "expected one root AtomicDVPService_SplitHoldings", &c.fixture_id);
    }
}
