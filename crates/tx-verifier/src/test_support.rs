//! PreparedTransaction fixture builders for the unit tests.

use prost::Message;

use crate::decode::canton_proto::com::daml::ledger::api::v2 as v2;
use v2::interactive::metadata::input_contract::Contract as InputContractOneof;
use v2::interactive::metadata::{InputContract, SubmitterInfo};
use v2::interactive::transaction::v1::{node::NodeType, Create, Exercise, Fetch, Node as V1Node, QueryByKey, Rollback};
use v2::interactive::{daml_transaction, DamlTransaction, Metadata, PreparedTransaction};
use v2::value::Sum;
use v2::{Identifier, Record, RecordField, Value};

pub(crate) use daml_transaction::{Node, NodeSeed};

/// The synchronizer every fixture of [`prepared`] runs on, as a physical id of it.
pub(crate) const SYNC: &str = "global-domain::1220c0ffee::37-8";

/// The agent's synchronizer for the fixtures of [`prepared`].
pub(crate) fn sync() -> crate::Synchronizer {
    crate::Synchronizer::expected(SYNC)
}

/// An agent on the fixtures' synchronizer: linked (`strict_all`) or not, under `setting`.
pub(crate) fn mode(strict_all: bool, setting: crate::VerifySetting) -> crate::VerifyMode {
    crate::VerifyMode { strict_all, setting, synchronizer: sync(), packages: Default::default() }
}

pub(crate) fn ident(module: &str, entity: &str) -> Identifier {
    Identifier {
        package_id: "pkg".into(),
        module_name: module.into(),
        entity_name: entity.into(),
    }
}

fn val(sum: Sum) -> Value {
    Value { sum: Some(sum) }
}

pub(crate) fn boolean(b: bool) -> Value {
    val(Sum::Bool(b))
}

pub(crate) fn party(s: &str) -> Value {
    val(Sum::Party(s.into()))
}

pub(crate) fn text(s: &str) -> Value {
    val(Sum::Text(s.into()))
}

pub(crate) fn numeric(s: &str) -> Value {
    val(Sum::Numeric(s.into()))
}

pub(crate) fn contract_id(s: &str) -> Value {
    val(Sum::ContractId(s.into()))
}

pub(crate) fn list(elements: Vec<Value>) -> Value {
    val(Sum::List(v2::List { elements }))
}

pub(crate) fn optional(inner: Option<Value>) -> Value {
    val(Sum::Optional(Box::new(v2::Optional {
        value: inner.map(Box::new),
    })))
}

pub(crate) fn text_map(entries: Vec<(&str, Value)>) -> Value {
    val(Sum::TextMap(v2::TextMap {
        entries: entries
            .into_iter()
            .map(|(key, value)| v2::text_map::Entry {
                key: key.into(),
                value: Some(value),
            })
            .collect(),
    }))
}

pub(crate) fn record(fields: Vec<(&str, Value)>) -> Value {
    val(Sum::Record(Record {
        record_id: None,
        fields: fields
            .into_iter()
            .map(|(label, value)| RecordField {
                label: label.into(),
                value: Some(value),
            })
            .collect(),
    }))
}

/// Exercise with every field the hasher requires; `contract_id` "00" is valid hex.
pub(crate) fn exercise(choice: &str, acting: &[&str], children: Vec<String>) -> Exercise {
    Exercise {
        lf_version: "2.1".into(),
        contract_id: "00".into(),
        package_name: "pkg".into(),
        template_id: Some(ident("M", "T")),
        acting_parties: acting.iter().map(|p| p.to_string()).collect(),
        choice_id: choice.into(),
        chosen_value: Some(boolean(true)),
        consuming: true,
        children,
        ..Default::default()
    }
}

/// Create with every field the hasher requires.
pub(crate) fn create(template: Identifier, argument: Value, signatories: &[&str]) -> Create {
    Create {
        lf_version: "2.1".into(),
        contract_id: "00".into(),
        package_name: "pkg".into(),
        template_id: Some(template),
        argument: Some(argument),
        signatories: signatories.iter().map(|p| p.to_string()).collect(),
        ..Default::default()
    }
}

/// Fetch with every field the hasher requires; `contract_id` must be hex to hash.
pub(crate) fn fetch(template: Identifier, contract_id: &str, acting: &[&str]) -> Fetch {
    Fetch {
        lf_version: "2.1".into(),
        contract_id: contract_id.into(),
        package_name: "pkg".into(),
        template_id: Some(template),
        acting_parties: acting.iter().map(|p| p.to_string()).collect(),
        ..Default::default()
    }
}

fn node(id: &str, node_type: NodeType) -> Node {
    Node {
        node_id: id.into(),
        versioned_node: Some(daml_transaction::node::VersionedNode::V1(V1Node {
            node_type: Some(node_type),
        })),
    }
}

pub(crate) fn exercise_node(id: &str, ex: Exercise) -> Node {
    node(id, NodeType::Exercise(ex))
}

pub(crate) fn create_node(id: &str, c: Create) -> Node {
    node(id, NodeType::Create(c))
}

pub(crate) fn fetch_node(id: &str, f: Fetch) -> Node {
    node(id, NodeType::Fetch(f))
}

pub(crate) fn rollback_node(id: &str, children: Vec<String>) -> Node {
    node(id, NodeType::Rollback(Rollback { children }))
}

/// A lookup-by-key node of `template`.
pub(crate) fn query_by_key_node(id: &str, template: Identifier) -> Node {
    node(
        id,
        NodeType::QueryByKey(QueryByKey {
            lf_version: "2".into(),
            package_name: "pkg".into(),
            template_id: Some(template),
            ..Default::default()
        }),
    )
}

/// Adds lookup-by-key node `id` as the last child of the first root, an exercise.
pub(crate) fn with_lookup_by_key(mut p: PreparedTransaction, id: &str) -> PreparedTransaction {
    if let Some(tx) = p.transaction.as_mut() {
        let root = tx.roots.first().cloned().unwrap_or_default();
        for n in &mut tx.nodes {
            if n.node_id == root
                && let Some(daml_transaction::node::VersionedNode::V1(v1)) = n.versioned_node.as_mut()
                && let Some(NodeType::Exercise(e)) = v1.node_type.as_mut()
            {
                e.children.push(id.into());
            }
        }
        tx.nodes.push(query_by_key_node(id, ident("M", "T")));
    }
    p
}

pub(crate) fn seed(node_id: i32, byte: u8) -> NodeSeed {
    NodeSeed {
        node_id,
        seed: vec![byte; 32],
    }
}

pub(crate) fn ids(ids: &[&str]) -> Vec<String> {
    ids.iter().map(|s| s.to_string()).collect()
}

pub(crate) fn prepared(
    roots: &[&str],
    nodes: Vec<Node>,
    node_seeds: Vec<NodeSeed>,
    act_as: &[&str],
) -> PreparedTransaction {
    PreparedTransaction {
        transaction: Some(DamlTransaction {
            version: "2.1".into(),
            roots: ids(roots),
            nodes,
            node_seeds,
        }),
        metadata: Some(Metadata {
            submitter_info: Some(SubmitterInfo {
                act_as: ids(act_as),
                command_id: "cmd".into(),
            }),
            synchronizer_id: SYNC.into(),
            ..Default::default()
        }),
    }
}

/// Adds a disclosed contract to the metadata.
pub(crate) fn with_input_contract(mut p: PreparedTransaction, c: Create) -> PreparedTransaction {
    if let Some(m) = p.metadata.as_mut() {
        m.input_contracts.push(InputContract {
            created_at: 1,
            event_blob: vec![1, 2, 3],
            contract: Some(InputContractOneof::V1(c)),
        });
    }
    p
}

pub(crate) fn encode(p: &PreparedTransaction) -> Vec<u8> {
    p.encode_to_vec()
}

// ---------------------------------------------------------------------------
// Transactions as the honest builders make them, for the structural checks
// ---------------------------------------------------------------------------

/// The agent of the built transactions.
pub(crate) const AGENT: &str = "agent::1220a1";
/// Another party: a counterparty, a fee receiver, an operator.
pub(crate) const OTHER: &str = "other::1220b2";
/// A registry.
pub(crate) const REGISTRY: &str = "registry::1220c3";

pub(crate) fn variant(constructor: &str, value: Value) -> Value {
    val(Sum::Variant(Box::new(v2::Variant {
        variant_id: None,
        constructor: constructor.into(),
        value: Some(Box::new(value)),
    })))
}

/// An exercise of `choice` on `template` and contract `cid` by `acting`.
pub(crate) fn exercise_on(
    (module, entity): (&str, &str),
    choice: &str,
    cid: &str,
    acting: &[&str],
    children: &[&str],
) -> Exercise {
    Exercise { template_id: Some(ident(module, entity)), contract_id: cid.into(), ..exercise(choice, acting, ids(children)) }
}

/// A create of `template` with contract id `cid`.
pub(crate) fn create_of((module, entity): (&str, &str), cid: &str, argument: Value, signatories: &[&str]) -> Create {
    Create { contract_id: cid.into(), ..create(ident(module, entity), argument, signatories) }
}

/// A transaction of `AGENT` with root "0", `nodes` and a seed for every create and exercise.
pub(crate) fn tx_of(nodes: Vec<Node>) -> PreparedTransaction {
    let seeds = nodes
        .iter()
        .filter(|n| matches!(crate::inspector::get_node_type(n), Some(NodeType::Create(_) | NodeType::Exercise(_))))
        .filter_map(|n| n.node_id.parse::<u8>().ok())
        .map(|id| seed(i32::from(id), id.wrapping_add(1)))
        .collect();
    prepared(&["0"], nodes, seeds, &[AGENT])
}

/// The agent's multicall that accepts proposal `00dd` and allocates its leg from holding `00a1`.
pub(crate) fn multicall_tx() -> PreparedTransaction {
    let operation = variant(
        "Op_AcceptDvpAndAllocate",
        record(vec![
            ("userServiceCid", contract_id("00ee")),
            ("dvpProposalCid", contract_id("00dd")),
            ("allocationFactoryCid", contract_id("00af")),
            ("expectedAdmin", party(REGISTRY)),
            ("allocations", list(vec![record(vec![])])),
            ("allocateExtraArgs", list(vec![record(vec![])])),
            ("instrumentIds", list(vec![record(vec![("admin", party(REGISTRY)), ("id", text("TOK"))])])),
        ]),
    );
    let mut root = exercise_on(("MultiCall", "MultiCall"), "Execute_MultiCall", "00ac", &[AGENT], &["1", "5", "6"]);
    root.consuming = false;
    root.chosen_value = Some(record(vec![
        ("sender", party(AGENT)),
        ("inputHoldings", list(vec![contract_id("00a1")])),
        ("operations", list(vec![operation])),
    ]));
    let mut accept =
        exercise_on(("Utility.Settlement.App.V1.Service.User", "UserService"), "UserService_AcceptDvpProposal", "00ee", &[AGENT], &["2", "3"]);
    accept.consuming = false;
    accept.chosen_value = Some(record(vec![("cid", contract_id("00dd")), ("payload", record(vec![]))]));
    let dvp_proposal = ("Utility.Settlement.App.V1.Model.Dvp", "DvpProposal");
    let mut allocate =
        exercise_on(("Utility.Registry.App.V0.Service.AllocationFactory", "AllocationFactory"), "AllocationFactory_Allocate", "00af", &[AGENT], &["7"]);
    allocate.interface_id = Some(ident("Splice.Api.Token.AllocationInstructionV1", "AllocationFactory"));
    allocate.consuming = false;
    let mut internal = exercise_on(
        ("Utility.Registry.App.V0.Service.AllocationFactory", "AllocationFactory"),
        "AllocationFactory_AllocateInternal",
        "00af",
        &[AGENT, REGISTRY],
        &["8", "9"],
    );
    internal.consuming = false;
    tx_of(vec![
        exercise_node("0", root),
        exercise_node("1", accept),
        fetch_node("2", fetch(ident(dvp_proposal.0, dvp_proposal.1), "00dd", &[AGENT])),
        exercise_node("3", exercise_on(dvp_proposal, "DvpProposal_Accept", "00dd", &[AGENT], &["4"])),
        create_node("4", create_of(("Utility.Settlement.App.V1.Model.Dvp", "Dvp"), "00d4", record(vec![]), &[AGENT])),
        fetch_node("5", fetch(ident("Utility.Registry.Holding.V0.Holding", "Holding"), "00a1", &[AGENT])),
        exercise_node("6", allocate),
        exercise_node("7", internal),
        exercise_node("8", exercise_on(("Utility.Registry.Holding.V0.Holding", "Holding"), "Archive", "00a1", &[AGENT, REGISTRY], &[])),
        create_node(
            "9",
            create_of(("Utility.Registry.V0.Holding.Allocation", "DvpLegAllocation"), "00a9", record(vec![]), &[AGENT, REGISTRY]),
        ),
    ])
}

/// The expectation of [`multicall_tx`].
pub(crate) fn multicall_expectation() -> crate::OperationExpectation {
    crate::OperationExpectation::ExecuteMulticall {
        party: AGENT.into(),
        op_count: 1,
        terms: None,
        calls: vec![crate::MulticallCall::AcceptDvpAndAllocate { proposal_id: "p".into(), dvp_proposal_cid: "00dd".into() }],
        holding_cids: vec!["00a1".into()],
        settlement_operator: None,
    }
}

/// The agent's batch payment of 1 CC to [`OTHER`] from coin `00a2`: one `Execute_MultiCall`
/// running one `Op_BatchTransfer`, paid by one CC transfer completed by a preapproval send.
pub(crate) fn batch_pay_tx() -> PreparedTransaction {
    let mut batch = exercise_on(("MultiCall", "MultiCall"), "Execute_MultiCall", "00ac", &[AGENT], &["1"]);
    batch.consuming = false;
    batch.chosen_value = Some(record(vec![
        ("sender", party(AGENT)),
        ("inputHoldings", list(vec![contract_id("00a2")])),
        (
            "operations",
            list(vec![variant(
                "Op_BatchTransfer",
                record(vec![("transferTargets", list(vec![record(vec![("receiver", party(OTHER)), ("amount", numeric("1.0"))])]))]),
            )]),
        ),
    ]));
    let mut transfer =
        exercise_on(("Splice.ExternalPartyAmuletRules", "ExternalPartyAmuletRules"), "TransferFactory_Transfer", "00e2", &[AGENT], &["2"]);
    transfer.interface_id = Some(ident("Splice.Api.Token.TransferInstructionV1", "TransferFactory"));
    transfer.consuming = false;
    let send = exercise_on(("Splice.AmuletRules", "TransferPreapproval"), "TransferPreapproval_SendV2", "00e3", &[AGENT], &[]);
    tx_of(vec![exercise_node("0", batch), exercise_node("1", transfer), exercise_node("2", send)])
}

/// The expectation of [`batch_pay_tx`].
pub(crate) fn batch_pay_expectation() -> crate::OperationExpectation {
    crate::OperationExpectation::BatchPayCc {
        party: AGENT.into(),
        targets: vec![crate::BatchPayTarget { receiver: OTHER.into(), amount: "1".into() }],
        holding_cids: vec!["00a2".into()],
        dso_party: None,
    }
}

/// Captured records kept out of git, in a `local/` folder beside the others: kind, folder and
/// record count. Their tests skip them, with a note, on a machine that does not have them.
pub(crate) const LOCAL_CAPTURES: [(&str, &str, usize); 3] = [
    ("atomic_dvp_settle", "devnet-20261124", 5),
    ("create_atomic_dvp_venue", "devnet-20261217", 1),
    ("update_venue_key", "devnet-20261217", 2),
];

/// The local capture of `kind` with its record count, or None, with a note, when it is absent.
pub(crate) fn local_capture(kind: &str) -> Option<(String, usize)> {
    let Some((_, dir, records)) = LOCAL_CAPTURES.iter().find(|(k, _, _)| *k == kind) else {
        panic!("{kind} is not a local capture");
    };
    let path = format!(
        "{}/tests/fixtures/{dir}/local/{kind}.jsonl",
        env!("CARGO_MANIFEST_DIR")
    );
    match std::fs::read_to_string(&path) {
        Ok(body) => Some((body, *records)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("skipped: {path} is absent; local captures are kept out of git");
            None
        }
        Err(e) => panic!("{path}: {e}"),
    }
}

/// Every local capture present on this machine, read once: kind, text and record count.
pub(crate) fn local_captures() -> &'static [(&'static str, String, usize)] {
    static LOADED: std::sync::OnceLock<Vec<(&'static str, String, usize)>> =
        std::sync::OnceLock::new();
    LOADED.get_or_init(|| {
        LOCAL_CAPTURES
            .iter()
            .filter_map(|(kind, _, _)| {
                local_capture(kind).map(|(body, records)| (*kind, body, records))
            })
            .collect()
    })
}
