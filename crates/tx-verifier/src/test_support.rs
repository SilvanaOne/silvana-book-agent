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
    crate::VerifyMode { strict_all, setting, synchronizer: sync() }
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
/// A registry or lock registry.
pub(crate) const REGISTRY: &str = "registry::1220c3";

pub(crate) fn variant(constructor: &str, value: Value) -> Value {
    val(Sum::Variant(Box::new(v2::Variant {
        variant_id: None,
        constructor: constructor.into(),
        value: Some(Box::new(value)),
    })))
}

pub(crate) fn enumerated(constructor: &str) -> Value {
    val(Sum::Enum(v2::Enum { enum_id: None, constructor: constructor.into() }))
}

/// A Daml `Set Party` value.
pub(crate) fn party_set(parties: &[&str]) -> Value {
    let entries = parties
        .iter()
        .map(|p| v2::gen_map::Entry { key: Some(party(p)), value: Some(record(vec![])) })
        .collect();
    record(vec![("map", val(Sum::GenMap(v2::GenMap { entries })))])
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

/// A transaction of `AGENT` with root "0", `nodes` and a seed for every node.
pub(crate) fn tx_of(nodes: Vec<Node>) -> PreparedTransaction {
    let seeds = nodes
        .iter()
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
    }
}

const HOLDING_T: (&str, &str) = ("Utility.Registry.Holding.V0.Holding", "Holding");
const LOCK_SERVICE_T: (&str, &str) = ("Lock", "LockService");
const LOCK_CONTROLLER_T: (&str, &str) = ("Lock", "LockController");

/// A registry holding of `amount` TOK of the agent, locked by the registry under `context` when given.
pub(crate) fn holding_of(cid: &str, amount: &str, context: Option<&str>) -> Create {
    let lock = context.map(|c| {
        record(vec![("lockers", party_set(&[REGISTRY])), ("context", text(c)), ("observers", optional(None))])
    });
    create_of(
        HOLDING_T,
        cid,
        record(vec![
            ("operator", party(OTHER)),
            ("provider", party(REGISTRY)),
            ("registrar", party(REGISTRY)),
            ("owner", party(AGENT)),
            ("instrument", record(vec![("source", party(REGISTRY)), ("id", text("TOK")), ("scheme", text("RegistrarInternalScheme"))])),
            ("label", text("")),
            ("amount", numeric(amount)),
            ("lock", optional(lock)),
        ]),
        &[REGISTRY, AGENT],
    )
}

fn lock_service() -> Create {
    create_of(LOCK_SERVICE_T, "00f5", record(vec![("registry", party(REGISTRY)), ("operator", party(OTHER))]), &[REGISTRY])
}

fn lock_controller(locked: &str) -> Create {
    create_of(
        LOCK_CONTROLLER_T,
        "00fc",
        record(vec![
            ("registry", party(REGISTRY)),
            ("owner", party(AGENT)),
            ("lockedHoldingCid", contract_id(locked)),
            ("allocations", list(vec![])),
        ]),
        &[REGISTRY, AGENT],
    )
}

/// The agent locks 10 of its 25 TOK of holding `00b1` under context `ctx` through lock service `00f5`.
pub(crate) fn lock_holdings_tx() -> PreparedTransaction {
    let mut root = exercise_on(LOCK_SERVICE_T, "LockHoldings", "00f5", &[AGENT], &["1", "2", "3", "4", "5"]);
    root.consuming = false;
    root.chosen_value = Some(record(vec![
        ("owner", party(AGENT)),
        ("holdingCids", list(vec![contract_id("00b1")])),
        ("amount", numeric("10.0000000000")),
        ("instrumentId", record(vec![("source", party(REGISTRY)), ("id", text("TOK")), ("scheme", text("RegistrarInternalScheme"))])),
        ("context", text("ctx")),
        ("allocations", list(vec![record(vec![("context", text("vote-1")), ("amount", numeric("4.0000000000"))])])),
        ("fees", optional(None)),
    ]));
    let p = tx_of(vec![
        exercise_node("0", root),
        fetch_node("1", fetch(ident(HOLDING_T.0, HOLDING_T.1), "00b1", &[AGENT])),
        exercise_node("2", exercise_on(HOLDING_T, "Archive", "00b1", &[AGENT, REGISTRY], &[])),
        create_node("3", holding_of("00b3", "10.0000000000", Some("ctx"))),
        create_node("4", holding_of("00b4", "15.0000000000", None)),
        create_node("5", lock_controller("00b3")),
    ]);
    with_input_contract(with_input_contract(p, lock_service()), holding_of("00b1", "25.0000000000", None))
}

/// The expectation of [`lock_holdings_tx`].
pub(crate) fn lock_holdings_expectation() -> crate::OperationExpectation {
    crate::OperationExpectation::LockHoldings {
        party: AGENT.into(),
        amount: "10".into(),
        instrument_id: "TOK".into(),
        context: "ctx".into(),
        lock_service_cid: "00f5".into(),
        allocations: vec![crate::LockAllocation { context: "vote-1".into(), amount: "4".into() }],
        fees: vec![],
        fee_amulet_cids: vec![],
    }
}

/// The lock requests the built lock transactions apply: lock 2 more for `vote-1`.
pub(crate) fn lock_requests() -> Vec<crate::LockRequest> {
    vec![crate::LockRequest { context: "vote-1".into(), amount: "2".into(), direction: "VoteLock".into() }]
}

fn requests_value() -> Value {
    list(vec![record(vec![("context", text("vote-1")), ("amount", numeric("2.0000000000")), ("direction", enumerated("VoteLock"))])])
}

/// The agent applies [`lock_requests`] to lock controller `00fc` of holding `00b3`.
pub(crate) fn process_requests_tx() -> PreparedTransaction {
    let mut root = exercise_on(LOCK_CONTROLLER_T, "ProcessLockUnlockRequests", "00fc", &[AGENT], &["1", "2"]);
    root.chosen_value = Some(record(vec![("requests", requests_value()), ("fees", optional(None))]));
    let p = tx_of(vec![
        exercise_node("0", root),
        fetch_node("1", fetch(ident(HOLDING_T.0, HOLDING_T.1), "00b3", &[AGENT])),
        create_node("2", Create { contract_id: "00fd".into(), ..lock_controller("00b3") }),
    ]);
    with_input_contract(p, lock_controller("00b3"))
}

/// The agent resizes the lock of controller `00fc` to 12, applying [`lock_requests`].
pub(crate) fn resize_lock_tx() -> PreparedTransaction {
    let mut root = exercise_on(LOCK_CONTROLLER_T, "ResizeLock", "00fc", &[AGENT], &["1", "2", "4", "5", "6", "7"]);
    root.chosen_value = Some(record(vec![
        ("newAmount", numeric("12.0000000000")),
        ("additionalHoldingCids", list(vec![contract_id("00b4")])),
        ("requests", requests_value()),
        ("fees", optional(None)),
    ]));
    let p = tx_of(vec![
        exercise_node("0", root),
        fetch_node("1", fetch(ident(HOLDING_T.0, HOLDING_T.1), "00b3", &[AGENT])),
        exercise_node("2", exercise_on(HOLDING_T, "Holding_Unlock", "00b3", &[REGISTRY], &["3"])),
        create_node("3", holding_of("00c3", "10.0000000000", None)),
        exercise_node("4", exercise_on(HOLDING_T, "Archive", "00c3", &[AGENT, REGISTRY], &[])),
        exercise_node("5", exercise_on(HOLDING_T, "Archive", "00b4", &[AGENT, REGISTRY], &[])),
        create_node("6", holding_of("00c6", "12.0000000000", Some("ctx"))),
        create_node("7", Create { contract_id: "00fd".into(), ..lock_controller("00c6") }),
    ]);
    let p = with_input_contract(p, lock_controller("00b3"));
    let p = with_input_contract(p, holding_of("00b3", "10.0000000000", Some("ctx")));
    with_input_contract(p, holding_of("00b4", "15.0000000000", None))
}

/// The agent ends the lock of controller `00fc`, unlocking holding `00b3`.
pub(crate) fn terminate_lock_tx() -> PreparedTransaction {
    let mut root = exercise_on(LOCK_CONTROLLER_T, "Terminate", "00fc", &[AGENT], &["1"]);
    root.chosen_value = Some(record(vec![("fees", optional(None))]));
    let p = tx_of(vec![
        exercise_node("0", root),
        exercise_node("1", exercise_on(HOLDING_T, "Holding_Unlock", "00b3", &[REGISTRY], &["2"])),
        create_node("2", holding_of("00c3", "10.0000000000", None)),
    ]);
    let p = with_input_contract(p, lock_controller("00b3"));
    with_input_contract(p, holding_of("00b3", "10.0000000000", Some("ctx")))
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
