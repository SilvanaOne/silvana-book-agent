//! Captured devnet records: loading, local hashing, inspection and facts.
#![allow(dead_code)]

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use prost::Message;
use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::PreparedTransaction;
use tx_verifier::facts::{self, TxFacts};
use tx_verifier::{
    ExpectedDvpTerms, InspectionResult, OperationExpectation, Synchronizer, VerificationResult, VerifyMode,
    VerifySetting,
};

/// The directory of the captured records.
pub const FIXTURES: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/devnet-20261124");
/// Every directory of captured records; one kind's records may span several.
pub const FIXTURE_DIRS: [&str; 2] = [FIXTURES, concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/devnet-20261217")];

/// Captures kept out of git, in a `local/` folder beside the others, and their record counts.
/// Their tests skip them, with a note, on a machine that does not have them.
pub const LOCAL_CAPTURES: [(&str, usize); 3] =
    [("atomic_dvp_settle", 5), ("create_atomic_dvp_venue", 1), ("update_venue_key", 2)];

/// Every folder of captured records: each fixture directory, then its `local/` folder when present.
pub fn record_dirs() -> Vec<String> {
    let mut dirs = Vec::new();
    for dir in FIXTURE_DIRS {
        dirs.push(dir.to_string());
        let local = format!("{dir}/local");
        if std::path::Path::new(&local).is_dir() {
            dirs.push(local);
        }
    }
    dirs
}

/// The local captures present here, with their record counts.
pub fn local_captures_present() -> Vec<(&'static str, usize)> {
    let dirs = record_dirs();
    let present = |kind: &str| dirs.iter().any(|dir| std::path::Path::new(&format!("{dir}/{kind}.jsonl")).is_file());
    LOCAL_CAPTURES.into_iter().filter(|(kind, _)| present(kind)).collect()
}

/// The logical synchronizer every captured record runs on.
pub const SYNCHRONIZER: &str = "global-domain::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7aac881bb471a";

/// An agent of the captured records' network: linked (`strict_all`) or not, under `setting`.
pub fn mode(strict_all: bool, setting: VerifySetting) -> VerifyMode {
    VerifyMode { strict_all, setting, synchronizer: Synchronizer::expected(SYNCHRONIZER), packages: Default::default() }
}

/// Records name no capture host: each `source` is a neutral label.
#[test]
fn fixture_sources_are_neutral_labels() {
    let neutral = |label: &str| {
        let rest = label.strip_prefix("linked-").or_else(|| {
            label.strip_prefix("fleet-").and_then(|r| r.strip_prefix(|c: char| c.is_ascii_lowercase())).and_then(|r| r.strip_prefix('-'))
        });
        rest.is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    };
    let mut labels = std::collections::HashSet::new();
    let entries = record_dirs().into_iter().flat_map(|dir| std::fs::read_dir(dir).expect("fixtures directory"));
    for entry in entries {
        let path = entry.expect("fixture entry").path();
        // A Finder .DS_Store is not a record, and the local/ folder is walked on its own
        if path.is_dir() || path.file_name().and_then(|n| n.to_str()).is_some_and(|n| n == ".DS_Store") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("fixture text");
        // A network host name appears only as a party id hint.
        let outside_party_ids = text.match_indices("-devnet-").filter(|(at, _)| {
            let token = &text[*at..];
            !token[..token.find(|c: char| c == '"' || c.is_whitespace()).unwrap_or(token.len())].contains("::")
        });
        assert_eq!(outside_party_ids.count(), 0, "{}: names a capture host", path.display());
        if path.extension().is_some_and(|e| e == "jsonl") {
            for (i, line) in text.lines().filter(|l| !l.trim().is_empty()).enumerate() {
                let raw: serde_json::Value = serde_json::from_str(line).expect("fixture line");
                let source = raw["source"].as_str().unwrap_or_default().to_string();
                assert!(neutral(&source), "{}:{}: source {source:?}", path.display(), i + 1);
                assert!(labels.insert(source.clone()), "{}:{}: source {source:?} repeats", path.display(), i + 1);
            }
        }
    }
    assert!(!labels.is_empty());
}

/// One captured record.
#[derive(Debug, Clone)]
pub struct Captured {
    pub fixture_id: String,
    pub source: String,
    pub kind: String,
    pub party: String,
    /// `ledger` or `atomic`.
    pub path: String,
    pub command_id: String,
    pub hashing_scheme_version: String,
    pub server_hash_hex: String,
    pub server_hash_base64: String,
    /// The `PreparedTransaction` bytes.
    pub prepared: Vec<u8>,
    /// The prepare request bytes, without signatures.
    pub request: Vec<u8>,
    pub expectation: OperationExpectation,
    /// Allocate records: the terms the same agent recorded at propose or accept.
    pub recorded_terms: Option<ExpectedDvpTerms>,
    /// The whole line.
    pub raw: serde_json::Value,
}

/// The platform parties pinned for the captured agents.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Pins {
    pub party_fee: String,
    pub party_prepaid_traffic: String,
    pub dso: String,
    pub settlement_operator: String,
}

fn text(line: &serde_json::Value, key: &str) -> String {
    line.get(key).and_then(|v| v.as_str()).unwrap_or_default().to_string()
}

fn bytes(line: &serde_json::Value, key: &str, at: &str) -> Vec<u8> {
    BASE64
        .decode(text(line, key))
        .unwrap_or_else(|e| panic!("{at}: {key} is not base64: {e}"))
}

/// Every record of `kind`, one per line of `<kind>.jsonl` in each folder of records. A local
/// capture that is absent here gives no records, with a note.
pub fn load(kind: &str) -> Vec<Captured> {
    let mut records = Vec::new();
    for dir in record_dirs() {
        let path = format!("{dir}/{kind}.jsonl");
        match std::fs::read_to_string(&path) {
            Ok(body) => records.extend(parse(kind, &body)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => panic!("{path}: {e}"),
        }
    }
    if let Some((_, count)) = LOCAL_CAPTURES.iter().find(|(local, _)| *local == kind) {
        if records.is_empty() {
            eprintln!("skipped: no local capture of {kind} here; local captures are kept out of git");
        } else {
            assert_eq!(records.len(), *count, "the local capture of {kind}");
        }
        return records;
    }
    assert!(!records.is_empty(), "no records of {kind}");
    records
}

fn parse(kind: &str, body: &str) -> Vec<Captured> {
    body
        .lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| {
            let at = format!("{kind}.jsonl:{}", i + 1);
            let raw: serde_json::Value =
                serde_json::from_str(l).unwrap_or_else(|e| panic!("{at}: {e}"));
            let expectation = serde_json::from_value(raw["expectation"].clone())
                .unwrap_or_else(|e| panic!("{at}: expectation: {e}"));
            let recorded_terms = match raw.get("recorded_terms") {
                None | Some(serde_json::Value::Null) => None,
                Some(v) => Some(
                    serde_json::from_value(v.clone())
                        .unwrap_or_else(|e| panic!("{at}: recorded_terms: {e}")),
                ),
            };
            Captured {
                fixture_id: text(&raw, "fixture_id"),
                source: text(&raw, "source"),
                kind: text(&raw, "kind"),
                party: text(&raw, "party"),
                path: text(&raw, "path"),
                command_id: text(&raw, "command_id"),
                hashing_scheme_version: text(&raw, "hashing_scheme_version"),
                server_hash_hex: text(&raw, "server_hash_hex"),
                server_hash_base64: text(&raw, "server_hash_base64"),
                prepared: bytes(&raw, "prepared_transaction", &at),
                request: bytes(&raw, "request", &at),
                expectation,
                recorded_terms,
                raw,
            }
        })
        .collect()
}

/// The pinned platform parties of `pins.json`.
pub fn pins() -> Pins {
    let path = format!("{FIXTURES}/pins.json");
    let body = std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path}: {e}"));
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("{path}: {e}"))
}

/// The hash the agent computes for the record's scheme version, in hex.
pub fn local_hash_hex(c: &Captured) -> String {
    let hash = tx_verifier::hasher::try_compute_hash(&c.prepared, &c.hashing_scheme_version)
        .unwrap_or_else(|e| panic!("{}: no local hash: {e}", c.fixture_id));
    hex::encode(hash)
}

/// The inspector's result for `bytes` against `expectation`.
pub fn inspect_bytes(bytes: &[u8], expectation: &OperationExpectation) -> (InspectionResult, Vec<String>) {
    tx_verifier::inspector::inspect_observing(bytes, expectation, false)
        .unwrap_or_else(|e| panic!("inspection error: {e:#}"))
}

/// The inspector's result for the record, with the checks only enforce would refuse.
pub fn inspect_observing(c: &Captured) -> (InspectionResult, Vec<String>) {
    inspect_bytes(&c.prepared, &c.expectation)
}

/// The inspector's result for the record.
pub fn inspect(c: &Captured) -> InspectionResult {
    inspect_observing(c).0
}

/// The whole verification of the record under `mode`, against its server hash.
pub fn verify(c: &Captured, mode: VerifyMode) -> VerificationResult {
    tx_verifier::verify_and_hash_with(
        &c.prepared,
        &c.server_hash_base64,
        &c.hashing_scheme_version,
        &c.expectation,
        mode,
        false,
    )
    .unwrap_or_else(|e| panic!("{}: verification error: {e:#}", c.fixture_id))
}

/// The verification an agent that is not linked runs under `[verify] mode = "default"`.
pub fn verify_default(c: &Captured) -> VerificationResult {
    verify(c, mode(false, VerifySetting::Default))
}

/// The record's facts, as the agent's content check reads them.
pub fn facts(c: &Captured) -> TxFacts {
    facts::extract_facts(&c.prepared, &c.party)
        .unwrap_or_else(|e| panic!("{}: facts: {e}", c.fixture_id))
}

/// The record's transaction, decoded for a mutation.
pub fn prepared_transaction(c: &Captured) -> PreparedTransaction {
    PreparedTransaction::decode(c.prepared.as_slice())
        .unwrap_or_else(|e| panic!("{}: undecodable transaction: {e}", c.fixture_id))
}

/// The bytes of a (mutated) transaction.
pub fn encode(p: &PreparedTransaction) -> Vec<u8> {
    p.encode_to_vec()
}

/// Assertions 1 and 3 for every record of `kind`: the local hash is the server's, and
/// the facts model every template.
pub fn assert_hash_and_facts(kind: &str) {
    for c in load(kind) {
        assert_eq!(c.kind, kind, "{}", c.fixture_id);
        assert_eq!(local_hash_hex(&c), c.server_hash_hex, "{} ({})", c.fixture_id, c.source);
        let f = facts(&c);
        assert!(f.unmodelled.is_empty(), "{} ({}): unmodelled {:?}", c.fixture_id, c.source, f.unmodelled);
    }
}

/// Assertion 2 for every record of `kind`: the inspector accepts with no warning and
/// nothing that enforce would refuse.
pub fn assert_inspects_clean(kind: &str) {
    for c in load(kind) {
        let (r, observed) = inspect_observing(&c);
        assert!(r.accepted, "{} ({}): refused: {:?}", c.fixture_id, c.source, r.rejection_reason);
        assert!(r.warnings.is_empty(), "{} ({}): warnings {:?}", c.fixture_id, c.source, r.warnings);
        assert!(observed.is_empty(), "{} ({}): enforce would refuse {:?}", c.fixture_id, c.source, observed);
    }
}

/// A multicall that accepts the proposal of the captured `accept` and allocates its leg as the
/// captured `allocate` of the same party and proposal does: the honest builder's one
/// `Execute_MultiCall` with one `Op_AcceptDvpAndAllocate`, below it the two captured trees and
/// a read of the pool's holding. Its expectation names the call and the pool.
pub fn multicall_of(accept: &Captured, allocate: &Captured) -> (PreparedTransaction, OperationExpectation) {
    use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2 as v2;
    use v2::interactive::daml_transaction::node::VersionedNode;
    use v2::interactive::daml_transaction::{Node, NodeSeed};
    use v2::interactive::transaction::v1::node::NodeType;
    use v2::interactive::transaction::v1::{Exercise, Fetch, Node as V1Node};
    use v2::value::Sum;
    use v2::{Identifier, Record, RecordField, Value, Variant};

    fn node(id: &str, node_type: NodeType) -> Node {
        Node { node_id: id.into(), versioned_node: Some(VersionedNode::V1(V1Node { node_type: Some(node_type) })) }
    }
    fn exercise_of(n: &Node) -> &Exercise {
        let Some(VersionedNode::V1(v1)) = &n.versioned_node else { panic!("not a v1 node") };
        let Some(NodeType::Exercise(e)) = &v1.node_type else { panic!("not an exercise") };
        e
    }
    fn field<'a>(r: &'a Record, label: &str) -> &'a Value {
        r.fields.iter().find(|f| f.label == label).and_then(|f| f.value.as_ref()).unwrap_or_else(|| panic!("no {label}"))
    }
    fn record(v: &Value) -> &Record {
        let Some(Sum::Record(r)) = &v.sum else { panic!("not a record") };
        r
    }
    fn val(sum: Sum) -> Value {
        Value { sum: Some(sum) }
    }
    fn list(elements: Vec<Value>) -> Value {
        val(Sum::List(v2::List { elements }))
    }
    fn fields(fields: Vec<(&str, Value)>) -> Value {
        let fields = fields.into_iter().map(|(label, value)| RecordField { label: label.into(), value: Some(value) });
        val(Sum::Record(Record { record_id: None, fields: fields.collect() }))
    }
    /// Node id `id` moved by `by`.
    fn moved(id: &str, by: i32) -> String {
        (id.parse::<i32>().expect("numeric node id") + by).to_string()
    }

    let accept_tx = prepared_transaction(accept);
    let allocate_tx = prepared_transaction(allocate);
    let party = accept.party.clone();
    assert_eq!(allocate.party, party, "one party accepts and allocates");
    let (Some(a), Some(b)) = (accept_tx.transaction.clone(), allocate_tx.transaction.clone()) else { panic!("no transaction") };
    let accept_root = a.nodes.iter().find(|n| n.node_id == a.roots[0]).map(exercise_of).expect("accept root").clone();
    let allocate_root = b.nodes.iter().find(|n| n.node_id == b.roots[0]).map(exercise_of).expect("allocate root").clone();
    let accepted = record(accept_root.chosen_value.as_ref().expect("accept argument"));
    let allocation = record(allocate_root.chosen_value.as_ref().expect("allocate argument"));
    let pool = field(allocation, "inputHoldingCids").clone();
    let Some(Sum::List(pool_cids)) = &pool.sum else { panic!("no pool") };
    let Some(Sum::ContractId(holding)) = &pool_cids.elements[0].sum else { panic!("no holding") };
    let spec = record(field(allocation, "allocation"));
    let leg = record(field(spec, "transferLeg"));

    // The allocation's nodes, moved past the accept's
    const BY: i32 = 100;
    let mut nodes = a.nodes.clone();
    for n in &b.nodes {
        let mut n = n.clone();
        n.node_id = moved(&n.node_id, BY);
        if let Some(VersionedNode::V1(v1)) = n.versioned_node.as_mut()
            && let Some(NodeType::Exercise(e)) = v1.node_type.as_mut()
        {
            e.children = e.children.iter().map(|c| moved(c, BY)).collect();
        }
        nodes.push(n);
    }
    let mut node_seeds = a.node_seeds.clone();
    node_seeds.extend(b.node_seeds.iter().map(|s| NodeSeed { node_id: s.node_id + BY, seed: s.seed.clone() }));

    let operation = val(Sum::Variant(Box::new(Variant {
        variant_id: None,
        constructor: "Op_AcceptDvpAndAllocate".into(),
        value: Some(Box::new(fields(vec![
            ("userServiceCid", val(Sum::ContractId(accept_root.contract_id.clone()))),
            ("dvpProposalCid", field(accepted, "cid").clone()),
            ("allocationFactoryCid", val(Sum::ContractId(allocate_root.contract_id.clone()))),
            ("expectedAdmin", field(allocation, "expectedAdmin").clone()),
            ("requestedAt", field(allocation, "requestedAt").clone()),
            ("allocations", list(vec![field(allocation, "allocation").clone()])),
            ("allocateExtraArgs", list(vec![field(allocation, "extraArgs").clone()])),
            ("instrumentIds", list(vec![field(leg, "instrumentId").clone()])),
        ]))),
    })));
    let multicall = Identifier { package_id: "ab".repeat(32), module_name: "MultiCall".into(), entity_name: "MultiCall".into() };
    let root = Exercise {
        lf_version: "2.1".into(),
        contract_id: format!("00{}", "cd".repeat(33)),
        package_name: "multicall-v1".into(),
        template_id: Some(multicall),
        signatories: vec![pins().settlement_operator],
        stakeholders: vec![pins().settlement_operator],
        acting_parties: vec![party.clone()],
        choice_id: "Execute_MultiCall".into(),
        chosen_value: Some(fields(vec![
            ("sender", val(Sum::Party(party.clone()))),
            ("inputHoldings", pool.clone()),
            ("operations", list(vec![operation])),
        ])),
        consuming: false,
        children: vec![a.roots[0].clone(), "1001".into(), moved(&b.roots[0], BY)],
        ..Default::default()
    };
    let read = Fetch {
        lf_version: "2.1".into(),
        contract_id: holding.clone(),
        package_name: "utility-registry-holding-v0".into(),
        template_id: Some(Identifier {
            package_id: "74".repeat(32),
            module_name: "Utility.Registry.Holding.V0.Holding".into(),
            entity_name: "Holding".into(),
        }),
        acting_parties: vec![party.clone()],
        ..Default::default()
    };
    nodes.push(node("1000", NodeType::Exercise(root)));
    nodes.push(node("1001", NodeType::Fetch(read)));
    node_seeds.push(NodeSeed { node_id: 1000, seed: vec![9; 32] });

    let mut metadata = accept_tx.metadata.clone().expect("metadata");
    if let Some(s) = metadata.submitter_info.as_mut() {
        s.command_id = "multicall-composed".into();
    }
    for input in allocate_tx.metadata.iter().flat_map(|m| &m.input_contracts) {
        metadata.input_contracts.push(input.clone());
    }
    let tx = v2::interactive::DamlTransaction { version: a.version.clone(), roots: vec!["1000".into()], nodes, node_seeds };
    let OperationExpectation::AcceptDvp { proposal_id, dvp_proposal_cid, .. } = &accept.expectation else {
        panic!("{}: not an accept", accept.fixture_id)
    };
    let expectation = OperationExpectation::ExecuteMulticall {
        party,
        op_count: 1,
        terms: None,
        calls: vec![tx_verifier::MulticallCall::AcceptDvpAndAllocate {
            proposal_id: proposal_id.clone(),
            dvp_proposal_cid: dvp_proposal_cid.clone(),
        }],
        holding_cids: pool_cids
            .elements
            .iter()
            .map(|v| match &v.sum {
                Some(Sum::ContractId(c)) => c.clone(),
                _ => panic!("not a contract id"),
            })
            .collect(),
            settlement_operator: None,
    };
    (PreparedTransaction { transaction: Some(tx), metadata: Some(metadata) }, expectation)
}

/// The accept and allocate records of one party and proposal, in pairs.
pub fn accept_allocate_pairs() -> Vec<(Captured, Captured)> {
    let allocations = load("allocate");
    load("accept_dvp")
        .into_iter()
        .filter_map(|accept| {
            let OperationExpectation::AcceptDvp { proposal_id, .. } = &accept.expectation else { return None };
            let allocate = allocations
                .iter()
                .find(|c| c.party == accept.party && c.command_id.ends_with(proposal_id.as_str()))?
                .clone();
            Some((accept, allocate))
        })
        .collect()
}

/// The verification of `bytes` against `expectation` under `mode`, with the bytes' own hash as
/// the server's, so that only a check of the transaction can refuse it.
pub fn verify_own_hash(bytes: &[u8], expectation: &OperationExpectation, mode: VerifyMode) -> VerificationResult {
    let hash = tx_verifier::hasher::try_compute_hash(bytes, "V2").map(|h| BASE64.encode(h)).unwrap_or_default();
    tx_verifier::verify_and_hash_with(bytes, &hash, "V2", expectation, mode, false)
        .unwrap_or_else(|e| panic!("verification error: {e:#}"))
}

/// Asserts that `bytes` are refused for their structure, `needle` in the reason, in every mode.
#[track_caller]
pub fn assert_structure_refused(bytes: &[u8], expectation: &OperationExpectation, needle: &str, what: &str) {
    for setting in [VerifySetting::Default, VerifySetting::Observe, VerifySetting::Enforce] {
        for strict_all in [false, true] {
            let v = verify_own_hash(bytes, expectation, mode(strict_all, setting));
            assert!(!v.accepted, "{what}: accepted in {setting:?}");
            assert_eq!(v.refusal, Some(tx_verifier::RefusalKind::Structure), "{what}: {:?}", v.rejection_reason);
            let reason = v.rejection_reason.unwrap_or_default();
            assert!(reason.contains(needle), "{what}: {reason:?} does not contain {needle:?}");
        }
    }
}

/// Node `id` of `p`.
pub fn node_type_of<'a>(
    p: &'a mut PreparedTransaction,
    id: &str,
) -> &'a mut tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::transaction::v1::node::NodeType {
    use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::daml_transaction::node::VersionedNode;
    let node = p.transaction.as_mut().expect("transaction").nodes.iter_mut().find(|n| n.node_id == id).expect("node");
    let Some(VersionedNode::V1(v1)) = node.versioned_node.as_mut() else { panic!("no node") };
    v1.node_type.as_mut().expect("node type")
}

/// The exercise of node `id` of `p`.
pub fn exercise_of<'a>(
    p: &'a mut PreparedTransaction,
    id: &str,
) -> &'a mut tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::transaction::v1::Exercise {
    use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::transaction::v1::node::NodeType;
    match node_type_of(p, id) {
        NodeType::Exercise(e) => e,
        _ => panic!("node {id} is not an exercise"),
    }
}

/// `p` with exercise `node` (id `id`, seeded) added below exercise `parent`.
pub fn with_exercise_below(
    p: &PreparedTransaction,
    parent: &str,
    id: &str,
    node: tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::transaction::v1::node::NodeType,
) -> PreparedTransaction {
    use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::daml_transaction::node::VersionedNode;
    use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::daml_transaction::{Node, NodeSeed};
    use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::transaction::v1::Node as V1Node;
    let mut p = p.clone();
    exercise_of(&mut p, parent).children.push(id.into());
    let tx = p.transaction.as_mut().expect("transaction");
    tx.nodes.push(Node { node_id: id.into(), versioned_node: Some(VersionedNode::V1(V1Node { node_type: Some(node) })) });
    tx.node_seeds.push(NodeSeed { node_id: id.parse().expect("numeric id"), seed: vec![5; 32] });
    p
}

/// An exercise of `choice` on `module:entity`, by `party`, with no children.
pub fn bare_exercise(
    (module, entity): (&str, &str),
    choice: &str,
    party: &str,
) -> tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::transaction::v1::node::NodeType {
    use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2 as v2;
    v2::interactive::transaction::v1::node::NodeType::Exercise(v2::interactive::transaction::v1::Exercise {
        lf_version: "2.1".into(),
        contract_id: "00".into(),
        package_name: "pkg".into(),
        template_id: Some(v2::Identifier { package_id: "ab".repeat(32), module_name: module.into(), entity_name: entity.into() }),
        acting_parties: vec![party.into()],
        choice_id: choice.into(),
        chosen_value: Some(v2::Value { sum: Some(v2::value::Sum::Unit(())) }),
        consuming: false,
        ..Default::default()
    })
}
