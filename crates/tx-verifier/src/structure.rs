//! The structural checks every transaction passes before its operation's own inspection.
//!
//! One pass, the same for every operation, refusing:
//! - a node reached twice, a node no root reaches, a missing node or a node id used twice;
//! - a lookup by key, a key mapping, and any node kind the operation's transactions never
//!   contain ([`Shape::kinds`]);
//! - a contract key anywhere: a keyed create, exercise or fetch, one by key, or a keyed input
//!   contract (no operation uses contract keys);
//! - another number of roots than the operation's ([`Shape::roots`]), and a root exercise any
//!   other party than the agent controls;
//! - an input contract listed more than once: the hash covers one copy of it only, so a check
//!   could read a copy the signature does not cover;
//! - `act_as` other than exactly the agent;
//! - a synchronizer other than the agent's ([`Synchronizer`]).
//!
//! It also lists the package ids the transaction names per template and interface
//! ([`TemplatePackages`]) for a package policy to apply; it applies none itself. The package
//! names each operation's transactions use ([`Shape::packages`]) are for the package pass
//! ([`crate::packages`]), which runs right after this one.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use crate::decode::canton_proto::com::daml::ledger::api::v2 as proto_v2;
use crate::inspector::get_node_type;
use crate::synchronizer::Synchronizer;
use crate::text::short;
use crate::types::OperationExpectation;
use proto_v2::Identifier;
use proto_v2::interactive::metadata::input_contract::Contract as InputContract;
use proto_v2::interactive::transaction::v1::node::NodeType;
use proto_v2::interactive::{DamlTransaction, Metadata, PreparedTransaction};

/// Deepest node nesting followed (roots are level 1).
pub(crate) const MAX_NODE_DEPTH: usize = 256;

/// A kind of node.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NodeKind {
    Create,
    Exercise,
    Fetch,
    Rollback,
}

impl NodeKind {
    fn of(node: &NodeType) -> Option<Self> {
        match node {
            NodeType::Create(_) => Some(Self::Create),
            NodeType::Exercise(_) => Some(Self::Exercise),
            NodeType::Fetch(_) => Some(Self::Fetch),
            NodeType::Rollback(_) => Some(Self::Rollback),
            NodeType::QueryByKey(_) => None,
        }
    }

    /// The kind, with its article.
    fn name(self) -> &'static str {
        match self {
            Self::Create => "a Create",
            Self::Exercise => "an Exercise",
            Self::Fetch => "a Fetch",
            Self::Rollback => "a Rollback",
        }
    }
}

/// What every transaction of an operation looks like, as its honest builder makes it: one
/// command, so one root, the node kinds its choices produce, and the packages its nodes come
/// from. No operation's transactions contain a rollback or a lookup by key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Shape {
    pub roots: usize,
    pub kinds: &'static [NodeKind],
    /// The package names of its nodes' templates and interfaces (package pinning, rule R1).
    pub packages: &'static [&'static str],
}

const CREATE: &[NodeKind] = &[NodeKind::Create];
const EXERCISE: &[NodeKind] = &[NodeKind::Exercise];
const EXERCISE_CREATE: &[NodeKind] = &[NodeKind::Exercise, NodeKind::Create];
const EXERCISE_FETCH: &[NodeKind] = &[NodeKind::Exercise, NodeKind::Fetch];
const ACTIONS: &[NodeKind] = &[NodeKind::Exercise, NodeKind::Create, NodeKind::Fetch];

// The package names the operations' transactions use.
const AMULET: &str = "splice-amulet";
const WALLET: &str = "splice-wallet";
const HOLDING_API: &str = "splice-api-token-holding-v1";
const TRANSFER_API: &str = "splice-api-token-transfer-instruction-v1";
const ALLOCATION_API: &str = "splice-api-token-allocation-instruction-v1";
const EVENTS_API: &str = "splice-api-token-transfer-events-v2";
const FEATURED_API: &str = "splice-api-featured-app-v1";
const REGISTRY_APP: &str = "utility-registry-app-v0";
const REGISTRY_HOLDING: &str = "utility-registry-holding-v0";
const REGISTRY_MODEL: &str = "utility-registry-v0";
const CREDENTIAL: &str = "utility-credential-v0";
const SETTLEMENT: &str = "utility-settlement-app-v1";
const MULTICALL: &str = "multicall-v1";
const ATOMIC_DVP: &str = "atomic-dvp-v2";
const RECURRING: &str = "recurring-payment-v2";
const BRIDGE: &str = crate::packages::BRIDGE_PACKAGE_NAME;

/// A CC payment through the token standard's transfer factory.
const CC_PAYMENT: &[&str] = &[AMULET, TRANSFER_API, HOLDING_API, EVENTS_API];
/// A CC split or merge on the amulet rules.
const CC_SPLIT: &[&str] = &[AMULET, EVENTS_API];
/// A token transfer of CC or of a registry token, with the credential read and the activity
/// marker of a registry transfer.
const TOKEN_TRANSFER: &[&str] = &[
    AMULET,
    REGISTRY_APP,
    REGISTRY_HOLDING,
    REGISTRY_MODEL,
    CREDENTIAL,
    TRANSFER_API,
    HOLDING_API,
    EVENTS_API,
    FEATURED_API,
];
/// A preapproval request: CC's (splice-wallet) or a registry's.
const PREAPPROVAL: &[&str] = &[WALLET, REGISTRY_APP];
/// A settlement proposal, its answers and the user service request.
const SETTLEMENT_ONLY: &[&str] = &[SETTLEMENT];
/// An allocation of a DvP leg, of a registry token or of CC.
const ALLOCATION: &[&str] = &[
    AMULET,
    REGISTRY_APP,
    REGISTRY_HOLDING,
    REGISTRY_MODEL,
    CREDENTIAL,
    ALLOCATION_API,
    HOLDING_API,
    EVENTS_API,
];
/// A multicall accepting proposals and allocating their legs.
const MULTICALL_ALLOCATION: &[&str] = &[
    MULTICALL,
    SETTLEMENT,
    AMULET,
    REGISTRY_APP,
    REGISTRY_HOLDING,
    REGISTRY_MODEL,
    CREDENTIAL,
    ALLOCATION_API,
    TRANSFER_API,
    HOLDING_API,
    EVENTS_API,
];
/// A multicall paying several receivers in CC.
const BATCH_PAYMENT: &[&str] = &[MULTICALL, AMULET, TRANSFER_API, HOLDING_API, EVENTS_API];
/// A recurring payment's request, with the funds locked for a prepaid one.
const RECURRING_PREPAID: &[&str] = &[RECURRING, AMULET, EVENTS_API];
const RECURRING_ONLY: &[&str] = &[RECURRING];
/// An atomic settlement: the venue and both legs, each a CC or registry token transfer.
const ATOMIC_SETTLE: &[&str] = &[
    ATOMIC_DVP,
    AMULET,
    REGISTRY_APP,
    REGISTRY_HOLDING,
    REGISTRY_MODEL,
    CREDENTIAL,
    TRANSFER_API,
    HOLDING_API,
    EVENTS_API,
    FEATURED_API,
];
/// The venue's own operations.
const ATOMIC_ONLY: &[&str] = &[ATOMIC_DVP];
/// A split of registry holdings through the venue service.
const SPLIT_HOLDINGS: &[&str] = &[
    ATOMIC_DVP,
    REGISTRY_APP,
    REGISTRY_HOLDING,
    REGISTRY_MODEL,
    CREDENTIAL,
    TRANSFER_API,
    HOLDING_API,
    EVENTS_API,
    FEATURED_API,
];
/// A USDCx onboarding request: one create of the bridge.
const USDCX_REQUEST: &[&str] = &[BRIDGE];
/// The other USDCx operations: the bridge, the registry it mints and burns through, and the
/// token-standard interfaces (no USDCx transaction has been captured yet).
const USDCX: &[&str] = &[
    BRIDGE,
    REGISTRY_APP,
    REGISTRY_HOLDING,
    REGISTRY_MODEL,
    HOLDING_API,
    TRANSFER_API,
    ALLOCATION_API,
    EVENTS_API,
];

/// The package names `expectation`'s transactions use: their nodes' templates and interfaces.
fn package_names(expectation: &OperationExpectation) -> &'static [&'static str] {
    use OperationExpectation as E;
    match expectation {
        // PayFee is refused before any check reads it; its last shape was a CC transfer
        E::PayFee { .. } | E::TransferCc { .. } | E::PrepayTraffic { .. } => CC_PAYMENT,
        E::SplitCc { .. } => CC_SPLIT,
        E::TransferCip56 { .. } | E::AcceptCip56 { .. } => TOKEN_TRANSFER,
        E::RequestPreapproval { .. } => PREAPPROVAL,
        E::RequestUserService { .. }
        | E::ProposeDvp { .. }
        | E::AcceptDvp { .. }
        | E::CancelDvpProposal { .. }
        | E::RejectDvpProposal { .. } => SETTLEMENT_ONLY,
        E::Allocate { .. } => ALLOCATION,
        E::ExecuteMulticall { .. } => MULTICALL_ALLOCATION,
        E::BatchPayCc { .. } => BATCH_PAYMENT,
        E::RequestRecurringPrepaid { .. } => RECURRING_PREPAID,
        E::RequestRecurringPayasyougo { .. } => RECURRING_ONLY,
        E::AtomicDvpSettle { .. } => ATOMIC_SETTLE,
        E::IssueTickets { .. }
        | E::CreateAtomicDvpVenue { .. }
        | E::UpdateVenueKey { .. }
        | E::RetireVenue { .. }
        | E::CancelTickets { .. } => ATOMIC_ONLY,
        E::SplitHoldings { .. } => SPLIT_HOLDINGS,
        E::UsdcxRequestAgreement { .. } => USDCX_REQUEST,
        E::UsdcxMint { .. }
        | E::UsdcxBurn { .. }
        | E::UsdcxReclaimHolding { .. }
        | E::UsdcxUpdatePreApproval { .. }
        | E::UsdcxTerminateAgreement { .. } => USDCX,
    }
}

/// The shape of `expectation`'s transactions.
pub fn shape(expectation: &OperationExpectation) -> Shape {
    use OperationExpectation as E;
    let kinds = match expectation {
        // One Create of the request or proposal
        E::RequestPreapproval { .. }
        | E::RequestRecurringPayasyougo { .. }
        | E::RequestUserService { .. }
        | E::UsdcxRequestAgreement { .. } => CREATE,
        // A consuming choice that creates nothing
        E::CancelDvpProposal { .. } | E::RetireVenue { .. } => EXERCISE,
        // A choice that only creates
        E::ProposeDvp { .. }
        | E::RejectDvpProposal { .. }
        | E::IssueTickets { .. }
        | E::CreateAtomicDvpVenue { .. }
        | E::UpdateVenueKey { .. } => EXERCISE_CREATE,
        // Fetches and archives the tickets
        E::CancelTickets { .. } => EXERCISE_FETCH,
        E::PayFee { .. }
        | E::AcceptDvp { .. }
        | E::Allocate { .. }
        | E::TransferCc { .. }
        | E::PrepayTraffic { .. }
        | E::RequestRecurringPrepaid { .. }
        | E::TransferCip56 { .. }
        | E::AcceptCip56 { .. }
        | E::SplitCc { .. }
        | E::ExecuteMulticall { .. }
        | E::BatchPayCc { .. }
        | E::AtomicDvpSettle { .. }
        | E::SplitHoldings { .. }
        | E::UsdcxMint { .. }
        | E::UsdcxBurn { .. }
        | E::UsdcxReclaimHolding { .. }
        | E::UsdcxUpdatePreApproval { .. }
        | E::UsdcxTerminateAgreement { .. } => ACTIONS,
    };
    Shape {
        roots: 1,
        kinds,
        packages: package_names(expectation),
    }
}

/// The package ids a transaction names, per template or interface as `module:entity`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TemplatePackages {
    /// The templates of its Create, Exercise and Fetch nodes, and the interfaces its Exercise
    /// and Fetch nodes go through.
    pub nodes: BTreeMap<String, BTreeSet<String>>,
    /// The templates its input contracts were created with.
    pub inputs: BTreeMap<String, BTreeSet<String>>,
}

impl TemplatePackages {
    fn add(map: &mut BTreeMap<String, BTreeSet<String>>, id: &Identifier) {
        map.entry(format!("{}:{}", id.module_name, id.entity_name))
            .or_default()
            .insert(id.package_id.clone());
    }
}

/// What the structural pass read from a transaction it accepts.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Structure {
    /// The number of nodes, every one reached once.
    pub nodes: usize,
    pub packages: TemplatePackages,
}

/// A server-chosen text as a refusal quotes it: at most 160 characters, control and invisible
/// characters escaped.
fn quoted(text: &str) -> String {
    short(text, 160).escape_debug().to_string()
}

/// At most three of `items`, quoted, and how many more there are.
fn quoted_list(items: &[String]) -> String {
    let shown: Vec<String> = items.iter().take(3).map(|item| quoted(item)).collect();
    match items.len().saturating_sub(3) {
        0 => format!("[{}]", shown.join(", ")),
        more => format!("[{}, and {more} more]", shown.join(", ")),
    }
}

/// Whether `id` is a node id as Canton reads it: a non-negative `i32` in its one decimal form.
fn canonical_node_id(id: &str) -> bool {
    id.parse::<i32>().is_ok_and(|n| n >= 0 && n.to_string() == id)
}

/// Every node reached from the roots, in pre-order, each with its id; each node exactly once.
/// Node ids are canonical, and each create or exercise has at most one seed, no other node any.
pub(crate) fn walk(tx: &DamlTransaction) -> Result<Vec<(&str, &NodeType)>, String> {
    let mut index: HashMap<&str, &NodeType> = HashMap::with_capacity(tx.nodes.len());
    for node in &tx.nodes {
        let node_type =
            get_node_type(node).ok_or_else(|| format!("node {} has no content", quoted(&node.node_id)))?;
        if !canonical_node_id(&node.node_id) {
            return Err(format!("node id {} is not a canonical decimal", quoted(&node.node_id)));
        }
        if index.insert(node.node_id.as_str(), node_type).is_some() {
            return Err(format!("node id {} is used twice", node.node_id));
        }
    }
    let mut seen: HashSet<&str> = HashSet::with_capacity(index.len());
    let mut visits = Vec::with_capacity(index.len());
    let mut stack: Vec<(&str, usize)> = tx.roots.iter().rev().map(|id| (id.as_str(), 1)).collect();
    while let Some((id, depth)) = stack.pop() {
        if depth > MAX_NODE_DEPTH {
            return Err(format!(
                "the nodes nest deeper than {MAX_NODE_DEPTH} levels"
            ));
        }
        if !seen.insert(id) {
            return Err(format!("node {} is reached twice", quoted(id)));
        }
        let node = *index
            .get(id)
            .ok_or_else(|| format!("node {} is missing", quoted(id)))?;
        visits.push((id, node));
        let children: &[String] = match node {
            NodeType::Exercise(e) => &e.children,
            NodeType::Rollback(r) => &r.children,
            NodeType::Create(_) | NodeType::Fetch(_) | NodeType::QueryByKey(_) => &[],
        };
        let depth = depth.saturating_add(1);
        stack.extend(children.iter().rev().map(|c| (c.as_str(), depth)));
    }
    if let Some(lost) = tx.nodes.iter().find(|n| !seen.contains(n.node_id.as_str())) {
        return Err(format!(
            "node {} is not reached from any root",
            lost.node_id
        ));
    }
    let mut seeded = HashSet::with_capacity(tx.node_seeds.len());
    for seed in &tx.node_seeds {
        let id = seed.node_id.to_string();
        let seedable = matches!(index.get(id.as_str()), Some(NodeType::Create(_) | NodeType::Exercise(_)));
        if !seedable {
            return Err(format!("a seed names node {id}, which is no create or exercise of the transaction"));
        }
        if !seeded.insert(seed.node_id) {
            return Err(format!("node {id} has two seeds"));
        }
    }
    Ok(visits)
}

/// The first input contract id `metadata` lists more than once.
pub(crate) fn repeated_input(metadata: &Metadata) -> Option<&str> {
    let mut listed = HashSet::with_capacity(metadata.input_contracts.len());
    metadata
        .input_contracts
        .iter()
        .filter_map(|input| {
            input
                .contract
                .as_ref()
                .map(|InputContract::V1(c)| c.contract_id.as_str())
        })
        .find(|cid| !listed.insert(*cid))
}

/// How a node uses a contract key, if it does: no operation's transactions use one.
fn key_use(node: &NodeType) -> Option<&'static str> {
    match node {
        NodeType::Create(c) if c.key.is_some() => Some("creates a contract with a key"),
        NodeType::Exercise(e) if e.by_key => Some("is an exercise by key"),
        NodeType::Exercise(e) if e.key.is_some() => Some("exercises a contract with a key"),
        NodeType::Fetch(f) if f.by_key => Some("is a fetch by key"),
        NodeType::Fetch(f) if f.key.is_some() => Some("fetches a contract with a key"),
        _ => None,
    }
}

/// A node's template, and the interface it is exercised or fetched through.
fn identifiers(node: &NodeType) -> (Option<&Identifier>, Option<&Identifier>) {
    match node {
        NodeType::Create(c) => (c.template_id.as_ref(), None),
        NodeType::Exercise(e) => (e.template_id.as_ref(), e.interface_id.as_ref()),
        NodeType::Fetch(f) => (f.template_id.as_ref(), f.interface_id.as_ref()),
        NodeType::QueryByKey(q) => (q.template_id.as_ref(), None),
        NodeType::Rollback(_) => (None, None),
    }
}

/// The structural checks of `prepared` as a transaction of `expectation`, on `synchronizer`.
pub fn check(
    prepared: &PreparedTransaction,
    expectation: &OperationExpectation,
    synchronizer: &Synchronizer,
) -> Result<Structure, String> {
    let tx = prepared
        .transaction
        .as_ref()
        .ok_or("the prepared transaction has no transaction")?;
    let metadata = prepared
        .metadata
        .as_ref()
        .ok_or("the prepared transaction has no metadata")?;
    let submitter = metadata
        .submitter_info
        .as_ref()
        .ok_or("the metadata has no submitter")?;
    let party = expectation.party();
    let operation = expectation.name();

    if !matches!(submitter.act_as.as_slice(), [only] if only == party) {
        return Err(format!("act_as is {}, not only {party}", quoted_list(&submitter.act_as)));
    }
    synchronizer.check(&metadata.synchronizer_id)?;
    // Deprecated in the Ledger API protos, and refused when set.
    #[allow(deprecated)]
    let key_mapping = metadata.global_key_mapping.len();
    if key_mapping > 0 {
        return Err("the transaction carries a global key mapping".to_string());
    }

    let shape = shape(expectation);
    if tx.roots.len() != shape.roots {
        return Err(format!(
            "the transaction has {} root node(s); {operation} transactions have {}",
            tx.roots.len(),
            shape.roots
        ));
    }
    let visits = walk(tx)?;
    let mut packages = TemplatePackages::default();
    for (id, node) in &visits {
        let Some(kind) = NodeKind::of(node) else {
            return Err(format!("node {id} is a lookup by key"));
        };
        if !shape.kinds.contains(&kind) {
            return Err(format!(
                "node {id} is {}, which {operation} transactions do not contain",
                kind.name()
            ));
        }
        if let Some(how) = key_use(node) {
            return Err(format!("node {id} {how}"));
        }
        let (template, interface) = identifiers(node);
        if kind != NodeKind::Rollback {
            let template = template.ok_or_else(|| format!("node {id} has no template id"))?;
            TemplatePackages::add(&mut packages.nodes, template);
        }
        if let Some(interface) = interface {
            TemplatePackages::add(&mut packages.nodes, interface);
        }
    }
    for root in &tx.roots {
        let controllers = visits.iter().find_map(|(id, node)| match node {
            NodeType::Exercise(e) if *id == root.as_str() => Some(&e.acting_parties),
            _ => None,
        });
        if let Some(acting) = controllers
            && !matches!(acting.as_slice(), [only] if only == party)
        {
            return Err(format!("root {root} is exercised by {}, not only {party}", quoted_list(acting)));
        }
    }
    // Canton hashes the input contracts as a map keyed by contract id: of a contract listed
    // twice, only one copy is signed, so no copy may be read.
    if let Some(cid) = repeated_input(metadata) {
        return Err(format!("input contract {} is listed more than once", quoted(cid)));
    }
    for input in &metadata.input_contracts {
        let Some(InputContract::V1(c)) = &input.contract else {
            return Err("an input contract is not a v1 create".to_string());
        };
        if c.key.is_some() {
            return Err(format!("input contract {} has a contract key", quoted(&c.contract_id)));
        }
        let template = c
            .template_id
            .as_ref()
            .ok_or_else(|| format!("input contract {} has no template id", quoted(&c.contract_id)))?;
        TemplatePackages::add(&mut packages.inputs, template);
    }
    Ok(Structure {
        nodes: visits.len(),
        packages,
    })
}

/// The package ids `prepared_transaction_bytes` names, per template and interface; nodes no
/// root reaches are not read.
pub fn template_packages(prepared_transaction_bytes: &[u8]) -> Result<TemplatePackages, String> {
    use prost::Message;
    let prepared =
        PreparedTransaction::decode(prepared_transaction_bytes).map_err(|e| e.to_string())?;
    let tx = prepared
        .transaction
        .as_ref()
        .ok_or("the prepared transaction has no transaction")?;
    let mut packages = TemplatePackages::default();
    for (_, node) in walk(tx)? {
        let (template, interface) = identifiers(node);
        for id in template.into_iter().chain(interface) {
            TemplatePackages::add(&mut packages.nodes, id);
        }
    }
    for input in prepared.metadata.iter().flat_map(|m| &m.input_contracts) {
        if let Some(InputContract::V1(c)) = &input.contract
            && let Some(id) = &c.template_id
        {
            TemplatePackages::add(&mut packages.inputs, id);
        }
    }
    Ok(packages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use crate::{HashCheck, RefusalKind, VerifyMode, VerifySetting};
    use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
    use proto_v2::interactive::daml_transaction::node::VersionedNode;
    use proto_v2::interactive::transaction::v1::{Create, Exercise};
    use std::collections::BTreeSet;

    /// The logical synchronizer of the captured records.
    const DEVNET: &str =
        "global-domain::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7aac881bb471a";

    /// One transaction of an operation that its honest builder makes, and its synchronizer.
    struct Honest {
        expectation: OperationExpectation,
        tx: PreparedTransaction,
        synchronizer: Synchronizer,
    }

    /// The first record of each captured kind, local ones when present; a settle expects the fees
    /// its request signs.
    fn captured() -> Vec<Honest> {
        let records = [
            include_str!("../tests/fixtures/devnet-20261124/accept_dvp.jsonl"),
            include_str!("../tests/fixtures/devnet-20261124/allocate.jsonl"),
            include_str!("../tests/fixtures/devnet-20261124/prepay_traffic.jsonl"),
            include_str!("../tests/fixtures/devnet-20261124/propose_dvp.jsonl"),
            include_str!("../tests/fixtures/devnet-20261124/request_preapproval.jsonl"),
            include_str!("../tests/fixtures/devnet-20261124/split_cc.jsonl"),
            include_str!("../tests/fixtures/devnet-20261124/transfer_cc.jsonl"),
            include_str!("../tests/fixtures/devnet-20261124/transfer_cip56.jsonl"),
            include_str!("../tests/fixtures/devnet-20261217/issue_tickets.jsonl"),
            include_str!("../tests/fixtures/devnet-20261217/split_holdings.jsonl"),
        ];
        let local = local_captures();
        records
            .iter()
            .copied()
            .chain(local.iter().map(|(_, body, _)| body.as_str()))
            .map(|body| {
                let raw = &fixture_lines(body)[0];
                Honest {
                    expectation: with_recorded_terms(
                        with_signed_fees(serde_json::from_value(raw["expectation"].clone()).unwrap(), raw),
                        raw,
                    ),
                    tx: fixture_transaction(raw),
                    synchronizer: Synchronizer::expected(DEVNET),
                }
            })
            .collect()
    }

    /// How many local captures are absent here: each is the only record of its operation.
    fn absent_local_kinds() -> usize {
        LOCAL_CAPTURES.len().saturating_sub(local_captures().len())
    }

    /// The two subscription requests as captured: their inspectors read facts that the built
    /// shapes do not carry.
    fn captured_recurring() -> Vec<Honest> {
        fixture_lines(include_str!("../tests/fixtures/recurring/recurring_requests.jsonl"))
            .iter()
            .map(|raw| Honest {
                expectation: serde_json::from_value(raw["expectation"].clone()).unwrap(),
                tx: fixture_transaction(raw),
                synchronizer: Synchronizer::expected(DEVNET),
            })
            .collect()
    }

    fn is_recurring(expectation: &OperationExpectation) -> bool {
        matches!(
            expectation,
            OperationExpectation::RequestRecurringPrepaid { .. } | OperationExpectation::RequestRecurringPayasyougo { .. }
        )
    }

    /// The records of a fixture file.
    fn fixture_lines(body: &str) -> Vec<serde_json::Value> {
        body.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn fixture_transaction(raw: &serde_json::Value) -> PreparedTransaction {
        use prost::Message;
        let bytes = BASE64
            .decode(raw["prepared_transaction"].as_str().unwrap())
            .unwrap();
        PreparedTransaction::decode(bytes.as_slice()).unwrap()
    }

    /// The fee fields of an atomic prepare request, read with their field numbers.
    #[derive(Clone, PartialEq, prost::Message)]
    struct AtomicRequest {
        #[prost(message, optional, tag = "10")]
        settle: Option<SettleParams>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
    struct SettleParams {
        #[prost(message, repeated, tag = "18")]
        lp_fees: Vec<FeeSpec>,
    }

    #[derive(Clone, PartialEq, prost::Message)]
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

    /// A settle's expectation with the fees its captured request signs, as the agent builds it.
    /// An allocation with the terms the agent recorded for it, which its record carries.
    fn with_recorded_terms(mut expectation: OperationExpectation, raw: &serde_json::Value) -> OperationExpectation {
        if let OperationExpectation::Allocate { terms, .. } = &mut expectation
            && terms.is_none()
        {
            *terms = Some(serde_json::from_value(raw["recorded_terms"].clone()).unwrap());
        }
        expectation
    }

    fn with_signed_fees(
        mut expectation: OperationExpectation,
        raw: &serde_json::Value,
    ) -> OperationExpectation {
        use prost::Message;
        if let OperationExpectation::AtomicDvpSettle { expected_fees, .. } = &mut expectation {
            let request = BASE64.decode(raw["request"].as_str().unwrap()).unwrap();
            let request = AtomicRequest::decode(request.as_slice()).unwrap();
            *expected_fees = request
                .settle
                .unwrap()
                .lp_fees
                .into_iter()
                .map(|f| crate::ExpectedFee {
                    receiver: f.receiver,
                    instrument_admin: f.instrument_admin,
                    instrument_id: f.instrument_id,
                    amount: f.amount,
                })
                .collect();
            assert!(!expected_fees.is_empty());
        }
        expectation
    }

    /// The exercise node `id` of `tx`.
    fn exercise_at<'a>(tx: &'a DamlTransaction, id: &str) -> &'a Exercise {
        tx.nodes
            .iter()
            .find(|n| n.node_id == id)
            .and_then(|n| match n.versioned_node.as_ref() {
                Some(VersionedNode::V1(v1)) => match v1.node_type.as_ref() {
                    Some(NodeType::Exercise(e)) => Some(e),
                    _ => None,
                },
                None => None,
            })
            .unwrap()
    }

    /// The field `label` of record value `v`.
    fn field_of<'a>(v: &'a proto_v2::Value, label: &str) -> &'a proto_v2::Value {
        let Some(proto_v2::value::Sum::Record(r)) = v.sum.as_ref() else {
            panic!("not a record")
        };
        r.fields
            .iter()
            .find(|f| f.label == label)
            .and_then(|f| f.value.as_ref())
            .unwrap_or_else(|| panic!("no {label}"))
    }

    fn party_of(v: &proto_v2::Value) -> String {
        match v.sum.as_ref() {
            Some(proto_v2::value::Sum::Party(p)) => p.clone(),
            _ => panic!("not a party"),
        }
    }

    fn cids_of(v: &proto_v2::Value) -> Vec<String> {
        let Some(proto_v2::value::Sum::List(l)) = v.sum.as_ref() else {
            panic!("not a list")
        };
        l.elements
            .iter()
            .map(|c| match c.sum.as_ref() {
                Some(proto_v2::value::Sum::ContractId(c)) => c.clone(),
                _ => panic!("not a contract id"),
            })
            .collect()
    }

    /// `tx`'s nodes and seeds moved `by` node ids up.
    fn moved_up(tx: &mut DamlTransaction, by: i32) {
        let moved = |id: &str| (id.parse::<i32>().unwrap() + by).to_string();
        for n in &mut tx.nodes {
            n.node_id = moved(&n.node_id);
            if let Some(VersionedNode::V1(v1)) = n.versioned_node.as_mut()
                && let Some(NodeType::Exercise(e)) = v1.node_type.as_mut()
            {
                e.children = e.children.iter().map(|c| moved(c)).collect();
            }
        }
        for s in &mut tx.node_seeds {
            s.node_id += by;
        }
        tx.roots = tx.roots.iter().map(|r| moved(r)).collect();
    }

    /// A batch payment as its builder makes it, around the captured CC transfer of the
    /// command-line `transfer`: one `Execute_MultiCall` running one `Op_BatchTransfer`, paid
    /// by that transfer. Every field check passes on it.
    fn composed_batch_pay() -> Honest {
        let raw = &fixture_lines(include_str!(
            "../tests/fixtures/devnet-20261124/transfer_cc.jsonl"
        ))[1];
        let OperationExpectation::TransferCc { amount, .. } =
            serde_json::from_value(raw["expectation"].clone()).unwrap()
        else {
            panic!("not a CC transfer")
        };
        let mut p = fixture_transaction(raw);
        let tx = p.transaction.as_mut().unwrap();
        moved_up(tx, 1);
        let transfer_root = tx.roots[0].clone();
        let tf = exercise_at(tx, &transfer_root).clone();
        let chosen = tf.chosen_value.as_ref().unwrap();
        let transfer = field_of(chosen, "transfer");
        let (sender, receiver) = (
            party_of(field_of(transfer, "sender")),
            party_of(field_of(transfer, "receiver")),
        );
        let coins = field_of(transfer, "inputHoldingCids");
        let operation = variant(
            "Op_BatchTransfer",
            record(vec![
                ("transferFactoryCid", contract_id(&tf.contract_id)),
                ("expectedAdmin", field_of(chosen, "expectedAdmin").clone()),
                ("instrumentId", field_of(transfer, "instrumentId").clone()),
                ("requestedAt", field_of(transfer, "requestedAt").clone()),
                ("executeBefore", field_of(transfer, "executeBefore").clone()),
                ("extraArgs", field_of(chosen, "extraArgs").clone()),
                (
                    "transferTargets",
                    list(vec![record(vec![
                        ("receiver", party(&receiver)),
                        ("amount", field_of(transfer, "amount").clone()),
                        ("description", optional(None)),
                    ])]),
                ),
            ]),
        );
        let mut root = exercise_on(
            ("MultiCall", "MultiCall"),
            "Execute_MultiCall",
            "00aa",
            &[sender.as_str()],
            &[transfer_root.as_str()],
        );
        root.consuming = false;
        root.package_name = "multicall-v1".into();
        root.chosen_value = Some(record(vec![
            ("sender", party(&sender)),
            ("inputHoldings", coins.clone()),
            ("operations", list(vec![operation])),
        ]));
        let holding_cids = cids_of(coins);
        tx.nodes.push(exercise_node("0", root));
        tx.node_seeds.push(seed(0, 0x0a));
        tx.roots = vec!["0".into()];
        Honest {
            expectation: OperationExpectation::BatchPayCc {
                party: sender,
                targets: vec![crate::BatchPayTarget { receiver, amount }],
                holding_cids,
                dso_party: None,
            },
            tx: p,
            synchronizer: Synchronizer::expected(DEVNET),
        }
    }

    /// A multicall as its builder makes it, from the captured accept of a proposal and the
    /// captured allocation of the same party's leg: one `Execute_MultiCall` with one
    /// `Op_AcceptDvpAndAllocate`, below it the two captured trees and a read of the pool's
    /// holding. Every field check passes on it.
    fn composed_multicall() -> Honest {
        let accept = &fixture_lines(include_str!(
            "../tests/fixtures/devnet-20261124/accept_dvp.jsonl"
        ))[0];
        let OperationExpectation::AcceptDvp {
            proposal_id,
            dvp_proposal_cid,
            ..
        } = serde_json::from_value(accept["expectation"].clone()).unwrap()
        else {
            panic!("not an accept")
        };
        let agent = accept["party"].as_str().unwrap().to_string();
        let allocate = fixture_lines(include_str!(
            "../tests/fixtures/devnet-20261124/allocate.jsonl"
        ))
        .into_iter()
        .find(|c| {
            c["party"].as_str() == Some(agent.as_str())
                && c["command_id"]
                    .as_str()
                    .is_some_and(|id| id.ends_with(proposal_id.as_str()))
        })
        .unwrap();
        let pins: serde_json::Value =
            serde_json::from_str(include_str!("../tests/fixtures/devnet-20261124/pins.json"))
                .unwrap();
        let mut p = fixture_transaction(accept);
        let mut b = fixture_transaction(&allocate);
        let tb = b.transaction.as_mut().unwrap();
        moved_up(tb, 100);
        let allocate_root = exercise_at(tb, &tb.roots[0]).clone();
        let ta = p.transaction.as_mut().unwrap();
        let accept_root = exercise_at(ta, &ta.roots[0]).clone();
        let accepted = accept_root.chosen_value.as_ref().unwrap();
        let allocation = allocate_root.chosen_value.as_ref().unwrap();
        let pool = field_of(allocation, "inputHoldingCids");
        let holding_cids = cids_of(pool);
        let leg = field_of(field_of(allocation, "allocation"), "transferLeg");
        let operation = variant(
            "Op_AcceptDvpAndAllocate",
            record(vec![
                ("userServiceCid", contract_id(&accept_root.contract_id)),
                ("dvpProposalCid", field_of(accepted, "cid").clone()),
                (
                    "allocationFactoryCid",
                    contract_id(&allocate_root.contract_id),
                ),
                (
                    "expectedAdmin",
                    field_of(allocation, "expectedAdmin").clone(),
                ),
                ("requestedAt", field_of(allocation, "requestedAt").clone()),
                (
                    "allocations",
                    list(vec![field_of(allocation, "allocation").clone()]),
                ),
                (
                    "allocateExtraArgs",
                    list(vec![field_of(allocation, "extraArgs").clone()]),
                ),
                (
                    "instrumentIds",
                    list(vec![field_of(leg, "instrumentId").clone()]),
                ),
            ]),
        );
        let operator = pins["settlement_operator"].as_str().unwrap().to_string();
        let mut root = exercise_on(
            ("MultiCall", "MultiCall"),
            "Execute_MultiCall",
            &format!("00{}", "cd".repeat(33)),
            &[agent.as_str()],
            &[ta.roots[0].as_str(), "1001", tb.roots[0].as_str()],
        );
        root.consuming = false;
        root.package_name = "multicall-v1".into();
        root.signatories = vec![operator.clone()];
        root.stakeholders = vec![operator];
        root.chosen_value = Some(record(vec![
            ("sender", party(&agent)),
            ("inputHoldings", pool.clone()),
            ("operations", list(vec![operation])),
        ]));
        let read = fetch(
            ident("Utility.Registry.Holding.V0.Holding", "Holding"),
            &holding_cids[0],
            &[agent.as_str()],
        );
        ta.nodes.extend(tb.nodes.drain(..));
        ta.node_seeds.extend(tb.node_seeds.drain(..));
        ta.nodes.push(exercise_node("1000", root));
        ta.nodes.push(fetch_node("1001", read));
        ta.node_seeds.push(seed(1000, 9));
        ta.roots = vec!["1000".into()];
        let metadata = p.metadata.as_mut().unwrap();
        if let Some(s) = metadata.submitter_info.as_mut() {
            s.command_id = "multicall-composed".into();
        }
        metadata
            .input_contracts
            .extend(b.metadata.unwrap().input_contracts);
        Honest {
            expectation: OperationExpectation::ExecuteMulticall {
                party: agent,
                op_count: 1,
                terms: None,
                calls: vec![crate::MulticallCall::AcceptDvpAndAllocate {
                    proposal_id,
                    dvp_proposal_cid,
                }],
                holding_cids,
                settlement_operator: None,
            },
            tx: p,
            synchronizer: Synchronizer::expected(DEVNET),
        }
    }

    fn built(expectation: OperationExpectation, tx: PreparedTransaction) -> Honest {
        Honest {
            expectation,
            tx,
            synchronizer: sync(),
        }
    }

    /// One transaction of each operation, as its honest builder makes it; PayFee has no
    /// builder any more ([`pay_fee`]).
    fn honest() -> Vec<Honest> {
        use OperationExpectation as E;
        let proposal = ("Utility.Settlement.App.V1.Model.Dvp", "DvpProposal");
        let mut retire = exercise_on(
            ("AtomicDVP", "AtomicDVP"),
            "AtomicDVP_Retire",
            "0071",
            &[AGENT],
            &[],
        );
        retire.consuming = true;
        let venue = create_of(
            ("AtomicDVP", "AtomicDVP"),
            "0071",
            record(vec![("lp", party(AGENT))]),
            &[AGENT, OTHER],
        );
        let mut cancel = exercise_on(
            ("AtomicDVP", "AtomicDVPService"),
            "AtomicDVPService_CancelTickets",
            "0072",
            &[AGENT],
            &["1", "2"],
        );
        cancel.consuming = false;
        let ticket = ("AtomicDVP", "SettlementTicket");
        let cancel_tx = tx_of(vec![
            exercise_node("0", cancel),
            fetch_node("1", fetch(ident(ticket.0, ticket.1), "0073", &[AGENT])),
            exercise_node("2", exercise_on(ticket, "Archive", "0073", &[AGENT], &[])),
        ]);
        let ticket_contract = create_of(
            ticket,
            "0073",
            record(vec![("lp", party(AGENT)), ("ticketId", text("t1"))]),
            &[AGENT],
        );
        let mut accept = exercise_on(
            ("Splice.AmuletTransferInstruction", "AmuletTransferInstruction"),
            "TransferInstruction_Accept",
            "00ab",
            &[AGENT],
            &["1"],
        );
        accept.interface_id = Some(ident("Splice.Api.Token.TransferInstructionV1", "TransferInstruction"));
        accept.chosen_value = Some(record(vec![]));
        let rule = exercise_on(("M", "T"), "TransferRule_Transfer", "00", &[AGENT], &[]);
        let lone = |e: Exercise| tx_of(vec![exercise_node("0", e)]);
        let created = |c: Create| tx_of(vec![create_node("0", c)]);
        let mut all = captured();
        all.extend([
            built(
                E::CancelDvpProposal {
                    party: AGENT.into(),
                    dvp_proposal_cid: "00cd".into(),
                },
                lone(exercise_on(
                    proposal,
                    "DvpProposal_Cancel",
                    "00cd",
                    &[AGENT],
                    &[],
                )),
            ),
            built(
                E::RejectDvpProposal {
                    party: AGENT.into(),
                    dvp_proposal_cid: "00cd".into(),
                },
                lone(exercise_on(
                    proposal,
                    "DvpProposal_Reject",
                    "00cd",
                    &[AGENT],
                    &[],
                )),
            ),
            built(
                E::RequestRecurringPrepaid {
                    party: AGENT.into(),
                    app_party: OTHER.into(),
                    amount: "5".into(),
                    limit: None,
                    locked_amount: None,
                    lock_days: None,
                },
                lone(exercise_on(
                    ("RecurringPaymentAppService", "RecurringPaymentAppService"),
                    "RecurringPaymentAppService_LockFundsForRequest",
                    "00e5",
                    &[AGENT],
                    &[],
                )),
            ),
            built(
                E::RequestRecurringPayasyougo {
                    party: AGENT.into(),
                    app_party: OTHER.into(),
                    amount: "5".into(),
                },
                created(create(
                    ident("RecurringPaymentRequest", "RecurringPaymentRequest"),
                    record(vec![
                        ("user", party(AGENT)),
                        ("app", party(OTHER)),
                        ("amountPerDayUsd", numeric("5.0")),
                    ]),
                    &[AGENT],
                )),
            ),
            built(
                E::RequestUserService {
                    party: AGENT.into(),
                },
                created(create(
                    ident(
                        "Utility.Settlement.App.V1.Service.User",
                        "UserServiceRequest",
                    ),
                    record(vec![("user", party(AGENT)), ("operator", party(OTHER))]),
                    &[AGENT],
                )),
            ),
            built(
                E::AcceptCip56 {
                    receiver_party: AGENT.into(),
                    contract_id: "00ab".into(),
                },
                tx_of(vec![exercise_node("0", accept), exercise_node("1", rule)]),
            ),
            built(
                E::RetireVenue {
                    lp_party: AGENT.into(),
                    venue_cid: "0071".into(),
                },
                with_input_contract(lone(retire), venue),
            ),
            built(
                E::CancelTickets {
                    lp_party: AGENT.into(),
                    ticket_count: 1,
                },
                with_input_contract(cancel_tx, ticket_contract),
            ),
            built(batch_pay_expectation(), batch_pay_tx()),
            built(multicall_expectation(), multicall_tx()),
        ]);
        let mainnet = Synchronizer::expected(crate::synchronizer::MAINNET_SYNCHRONIZER);
        all.extend(
            crate::usdcx_inspect::tests::honest()
                .into_iter()
                .map(|(expectation, tx)| Honest {
                    expectation,
                    tx,
                    synchronizer: mainnet.clone(),
                }),
        );
        all
    }

    /// The shape a PayFee transaction had, before its fees moved off-chain.
    fn pay_fee() -> Honest {
        built(
            OperationExpectation::PayFee {
                sender_party: AGENT.into(),
                fee_party: OTHER.into(),
                proposal_id: "p".into(),
                fee_type: "dvp".into(),
            },
            tx_of(vec![exercise_node(
                "0",
                exercise_on(
                    (
                        "Splice.ExternalPartyAmuletRules",
                        "ExternalPartyAmuletRules",
                    ),
                    "TransferFactory_Transfer",
                    "00e4",
                    &[AGENT],
                    &[],
                ),
            )]),
        )
    }

    fn unlinked(h: &Honest) -> VerifyMode {
        VerifyMode {
            strict_all: false,
            setting: VerifySetting::Default,
            synchronizer: h.synchronizer.clone(),
            packages: Default::default(),
        }
    }

    fn verify(
        tx: &PreparedTransaction,
        server: [u8; 32],
        exp: &OperationExpectation,
        mode: VerifyMode,
    ) -> crate::VerificationResult {
        crate::verify_and_hash_with(&encode(tx), &BASE64.encode(server), "V2", exp, mode, false)
            .unwrap()
    }

    // A refusal quoted the server's text whole: a 2 MB id or a newline went into logs and reports
    #[test]
    fn refusals_quote_server_text_escaped_and_bounded() {
        assert_eq!(quoted("0071be9a"), "0071be9a");
        assert_eq!(quoted("a\nforged line"), "a\\nforged line");
        assert_eq!(quoted(&"x".repeat(5_000)).len(), 160);
        let many: Vec<String> = (0..10).map(|i| format!("p{i}")).collect();
        assert_eq!(quoted_list(&many), "[p0, p1, p2, and 7 more]");
    }

    #[test]
    fn every_operation_signs_its_honest_shape_only_with_its_own_hash() {
        let all: Vec<Honest> =
            honest().into_iter().filter(|h| !is_recurring(&h.expectation)).chain(captured_recurring()).collect();
        let names: BTreeSet<&str> = all.iter().map(|h| h.expectation.name()).collect();
        let n = 29 - absent_local_kinds();
        assert_eq!((all.len(), names.len()), (n, n), "{names:?}");
        // PayFee is not verified, so even its own hash of its old shape is never signed
        let retired = pay_fee();
        assert!(check(&retired.tx, &retired.expectation, &retired.synchronizer).is_ok());
        let hash = crate::hasher::try_compute_hash(&encode(&retired.tx), "V2").unwrap();
        for strict_all in [false, true] {
            let mode = VerifyMode {
                strict_all,
                ..unlinked(&retired)
            };
            for mode in [mode.clone(), mode.forced()] {
                let r = verify(&retired.tx, hash, &retired.expectation, mode);
                assert_eq!(
                    (r.accepted, r.refusal, r.computed_hash),
                    (false, Some(RefusalKind::Unverified), [0u8; 32])
                );
            }
        }
        assert!(!RefusalKind::Unverified.forceable(&retired.expectation));
        for h in &all {
            let name = h.expectation.name();
            let checked = check(&h.tx, &h.expectation, &h.synchronizer)
                .unwrap_or_else(|e| panic!("{name}: {e}"));
            assert!(
                checked.nodes > 0 && !checked.packages.nodes.is_empty(),
                "{name}: {checked:?}"
            );
            let hash = crate::hasher::try_compute_hash(&encode(&h.tx), "V2")
                .unwrap_or_else(|e| panic!("{name}: {e:#}"));
            let r = verify(&h.tx, hash, &h.expectation, unlinked(h));
            assert!(
                r.accepted && r.hash_check == HashCheck::Match,
                "{name}: {:?} {:?}",
                r.rejection_reason,
                r.would_refuse
            );
            assert_eq!(r.computed_hash, hash, "{name}");
            let r = verify(&h.tx, [7u8; 32], &h.expectation, unlinked(h));
            assert_eq!(
                (r.accepted, r.refusal),
                (false, Some(RefusalKind::Hash)),
                "{name}"
            );
            // A linked agent signs it too, or refuses it only for a field check
            let linked = VerifyMode {
                strict_all: true,
                ..unlinked(h)
            };
            let r = verify(&h.tx, hash, &h.expectation, linked);
            assert!(
                r.accepted || r.refusal == Some(RefusalKind::Field),
                "{name}: {:?}",
                r.rejection_reason
            );
        }
    }

    /// The modes an agent verifies in: unlinked under the default setting and under enforce,
    /// linked, and forced past a field check.
    fn every_mode(h: &Honest) -> [(&'static str, VerifyMode); 4] {
        let default = unlinked(h);
        [
            ("unlinked default", default.clone()),
            (
                "unlinked enforce",
                VerifyMode {
                    setting: VerifySetting::Enforce,
                    ..default.clone()
                },
            ),
            (
                "linked",
                VerifyMode {
                    strict_all: true,
                    ..default.clone()
                },
            ),
            ("forced", default.forced()),
        ]
    }

    #[test]
    fn every_operation_signs_only_its_own_hash_in_every_mode() {
        use crate::Coverage;
        const V2: &str = "HASHING_SCHEME_VERSION_V2";
        // The honest shapes; the built batch payment and multicall carry no admins, terms or
        // allocations for their field checks, so the ones composed from captured records
        // stand in for them
        let mut all: Vec<Honest> = honest()
            .into_iter()
            .filter(|h| {
                !matches!(
                    h.expectation,
                    OperationExpectation::BatchPayCc { .. }
                        | OperationExpectation::ExecuteMulticall { .. }
                ) && !is_recurring(&h.expectation)
            })
            .collect();
        all.extend([composed_batch_pay(), composed_multicall(), pay_fee()]);
        all.extend(captured_recurring());
        let names: BTreeSet<&str> = all.iter().map(|h| h.expectation.name()).collect();
        let n = 30 - absent_local_kinds();
        assert_eq!((all.len(), names.len()), (n, n), "{names:?}");
        let mut checked = 0;
        for h in &all {
            let name = h.expectation.name();
            let bytes = encode(&h.tx);
            let own = crate::hasher::try_compute_hash(&bytes, V2).unwrap();
            let mut flipped = own;
            flipped[31] ^= 1;
            // A transaction version the scheme does not cover: it decodes, but has no hash
            let mut newer = h.tx.clone();
            newer.transaction.as_mut().unwrap().version = "2.dev".into();
            let newer = encode(&newer);
            assert!(
                crate::hasher::try_compute_hash(&newer, V2).is_err(),
                "{name}"
            );
            // PayFee is refused before anything else, for every hash
            let unverified = h.expectation.coverage() == Coverage::Unverified;
            let refusal = if unverified {
                RefusalKind::Unverified
            } else {
                RefusalKind::Hash
            };
            for (label, mode) in every_mode(h) {
                let run = |bytes: &[u8], server: &str, scheme: &str| {
                    crate::verify_and_hash_with(
                        bytes,
                        server,
                        scheme,
                        &h.expectation,
                        mode.clone(),
                        false,
                    )
                };
                let r = run(&bytes, &BASE64.encode(own), V2).unwrap();
                if unverified {
                    assert_eq!(r.refusal, Some(RefusalKind::Unverified), "{name} {label}");
                } else {
                    assert!(
                        r.accepted && r.hash_check == HashCheck::Match && r.computed_hash == own,
                        "{name} {label}: its own hash is not signed: {:?}",
                        r.rejection_reason
                    );
                }
                for (what, bytes, server, scheme) in [
                    ("another server hash", &bytes, BASE64.encode(flipped), V2),
                    (
                        "a server hash that is not base64",
                        &bytes,
                        hex::encode(own),
                        V2,
                    ),
                    (
                        "the V4 scheme",
                        &bytes,
                        BASE64.encode(own),
                        "HASHING_SCHEME_VERSION_V4",
                    ),
                    (
                        "an unknown scheme",
                        &bytes,
                        BASE64.encode(own),
                        "HASHING_SCHEME_VERSION_V9",
                    ),
                    (
                        "a transaction version the scheme does not cover",
                        &newer,
                        BASE64.encode(own),
                        V2,
                    ),
                ] {
                    let r = run(bytes, &server, scheme).unwrap();
                    assert_eq!(
                        (r.accepted, r.refusal, r.computed_hash),
                        (false, Some(refusal), [0u8; 32]),
                        "{name} {label} {what}: {:?}",
                        r.rejection_reason
                    );
                    assert!(!refusal.forceable(&h.expectation), "{name}");
                }
                // Bytes that do not decode: an error before any check, so nothing to sign
                let garbage = run(
                    b"\x0a\xff\xff\xff not a prepared transaction",
                    &BASE64.encode(own),
                    V2,
                );
                match garbage {
                    Ok(r) if unverified => {
                        assert_eq!(r.refusal, Some(RefusalKind::Unverified), "{name} {label}")
                    }
                    Ok(r) => panic!("{name} {label}: undecodable bytes verified: {r:?}"),
                    Err(_) => assert!(!unverified, "{name} {label}"),
                }
                checked += 1;
            }
        }
        assert_eq!(checked, n * 4);
    }

    /// The root exercise of `p`, when its root is one.
    fn root_exercise(p: &mut PreparedTransaction) -> Option<&mut Exercise> {
        let tx = p.transaction.as_mut().unwrap();
        let root = tx.roots[0].clone();
        tx.nodes
            .iter_mut()
            .find(|n| n.node_id == root)
            .and_then(|n| match n.versioned_node.as_mut() {
                Some(VersionedNode::V1(v1)) => match v1.node_type.as_mut() {
                    Some(NodeType::Exercise(e)) => Some(e),
                    _ => None,
                },
                None => None,
            })
    }

    /// `p` changed by `f`.
    fn mutated(
        p: &PreparedTransaction,
        f: impl FnOnce(&mut PreparedTransaction),
    ) -> PreparedTransaction {
        let mut p = p.clone();
        f(&mut p);
        p
    }

    /// `p` with `node` added below its root exercise.
    fn below_root(
        p: &PreparedTransaction,
        node: proto_v2::interactive::daml_transaction::Node,
    ) -> Option<PreparedTransaction> {
        let mut p = p.clone();
        root_exercise(&mut p)?.children.push(node.node_id.clone());
        p.transaction.as_mut().unwrap().nodes.push(node);
        Some(p)
    }

    /// Transactions of another shape than `h`'s, and what refuses each.
    fn other_shapes(h: &Honest) -> Vec<(&'static str, PreparedTransaction, &'static str)> {
        let tx = &h.tx;
        let mut cases = vec![
            (
                "an unreachable node",
                mutated(tx, |p| {
                    p.transaction
                        .as_mut()
                        .unwrap()
                        .nodes
                        .push(fetch_node("9001", fetch(ident("M", "T"), "00", &[AGENT])))
                }),
                "is not reached from any root",
            ),
            (
                "an extra root",
                mutated(tx, |p| {
                    let t = p.transaction.as_mut().unwrap();
                    t.nodes.push(create_node(
                        "9002",
                        create(ident("M", "T"), record(vec![]), &[AGENT]),
                    ));
                    t.roots.push("9002".into());
                }),
                "root node(s)",
            ),
            (
                "no root",
                mutated(tx, |p| p.transaction.as_mut().unwrap().roots.clear()),
                "has 0 root node(s)",
            ),
            (
                "another party in act_as too",
                mutated(tx, |p| {
                    p.metadata
                        .as_mut()
                        .unwrap()
                        .submitter_info
                        .as_mut()
                        .unwrap()
                        .act_as
                        .push(OTHER.into())
                }),
                "act_as is",
            ),
            (
                "another synchronizer",
                mutated(tx, |p| {
                    p.metadata.as_mut().unwrap().synchronizer_id =
                        "global-domain::1220dead::37-8".into()
                }),
                "not the agent's",
            ),
            (
                "a node id used twice",
                mutated(tx, |p| {
                    let t = p.transaction.as_mut().unwrap();
                    let twin = t.nodes[0].clone();
                    t.nodes.push(twin);
                }),
                "is used twice",
            ),
            (
                "a key mapping",
                mutated(tx, |p| {
                    #[allow(deprecated)]
                    p.metadata
                        .as_mut()
                        .unwrap()
                        .global_key_mapping
                        .push(Default::default());
                }),
                "global key mapping",
            ),
            (
                "an input contract listed twice",
                twice_listed(tx, None, |_| {}),
                "is listed more than once",
            ),
            (
                "a keyed input contract",
                with_input_contract(
                    tx.clone(),
                    keyed(create_of(("M", "T"), "0099", record(vec![]), &[AGENT])),
                ),
                "has a contract key",
            ),
        ];
        let child = {
            let mut p = tx.clone();
            root_exercise(&mut p).and_then(|e| e.children.first().cloned())
        };
        if let Some(child) = child {
            cases.push((
                "a node reached twice",
                mutated(tx, |p| root_exercise(p).unwrap().children.push(child)),
                "is reached twice",
            ));
        }
        let mut exercise_root = tx.clone();
        if root_exercise(&mut exercise_root).is_some() {
            cases.extend(
                [
                    (
                        "a lookup by key",
                        below_root(tx, query_by_key_node("9003", ident("M", "T"))),
                        "is a lookup by key",
                    ),
                    (
                        "a rollback",
                        below_root(tx, rollback_node("9004", vec![])),
                        "is a Rollback, which",
                    ),
                    (
                        "a missing node",
                        Some(mutated(tx, |p| {
                            root_exercise(p).unwrap().children.push("9005".into())
                        })),
                        "is missing",
                    ),
                    (
                        "the root exercised by another party too",
                        Some(mutated(tx, |p| {
                            root_exercise(p).unwrap().acting_parties.push(OTHER.into())
                        })),
                        "exercised by",
                    ),
                ]
                .into_iter()
                .filter_map(|(what, p, needle)| p.map(|p| (what, p, needle))),
            );
        }
        cases
    }

    #[test]
    fn every_operation_refuses_a_transaction_of_another_shape() {
        let all = honest();
        let mut refused: BTreeSet<&str> = BTreeSet::new();
        for h in &all {
            let name = h.expectation.name();
            let hash = crate::hasher::try_compute_hash(&encode(&h.tx), "V2").unwrap();
            for (what, tx, needle) in other_shapes(h) {
                for strict_all in [false, true] {
                    let mode = VerifyMode {
                        strict_all,
                        ..unlinked(h)
                    };
                    let r = verify(&tx, hash, &h.expectation, mode);
                    assert_eq!(
                        (r.accepted, r.refusal),
                        (false, Some(RefusalKind::Structure)),
                        "{name} {what}: {r:?}"
                    );
                    let reason = r.rejection_reason.unwrap_or_default();
                    assert!(reason.contains(needle), "{name} {what}: {reason}");
                    assert_eq!(r.computed_hash, [0u8; 32]);
                    assert!(!RefusalKind::Structure.forceable(&h.expectation));
                }
            }
            // An agent that knows no synchronizer signs nothing
            let unknown = VerifyMode {
                synchronizer: Synchronizer::Unknown,
                ..unlinked(h)
            };
            let r = verify(&h.tx, hash, &h.expectation, unknown);
            assert_eq!(r.refusal, Some(RefusalKind::Structure), "{name}: {r:?}");
            assert!(
                r.rejection_reason
                    .unwrap()
                    .contains("the agent's synchronizer is not known"),
                "{name}"
            );
            refused.insert(name);
        }
        assert_eq!(refused.len(), 29 - absent_local_kinds());
    }

    #[test]
    fn each_operation_contains_only_its_node_kinds() {
        // A create-only operation refuses an exercise, a cancel refuses a create
        let user_service = OperationExpectation::RequestUserService {
            party: AGENT.into(),
        };
        let p = tx_of(vec![exercise_node(
            "0",
            exercise("Anything", &[AGENT], vec![]),
        )]);
        let refused = check(&p, &user_service, &sync()).unwrap_err();
        assert_eq!(
            refused,
            "node 0 is an Exercise, which RequestUserService transactions do not contain"
        );
        let cancel = OperationExpectation::CancelDvpProposal {
            party: AGENT.into(),
            dvp_proposal_cid: "00cd".into(),
        };
        let p = tx_of(vec![
            exercise_node("0", exercise("DvpProposal_Cancel", &[AGENT], ids(&["1"]))),
            create_node("1", create(ident("M", "T"), record(vec![]), &[AGENT])),
        ]);
        assert!(
            check(&p, &cancel, &sync())
                .unwrap_err()
                .contains("node 1 is a Create")
        );
        let tickets = OperationExpectation::CancelTickets {
            lp_party: AGENT.into(),
            ticket_count: 1,
        };
        let p = tx_of(vec![
            exercise_node(
                "0",
                exercise("AtomicDVPService_CancelTickets", &[AGENT], ids(&["1"])),
            ),
            create_node("1", create(ident("M", "T"), record(vec![]), &[AGENT])),
        ]);
        assert!(
            check(&p, &tickets, &sync())
                .unwrap_err()
                .contains("node 1 is a Create")
        );
        for exp in [user_service, cancel, tickets] {
            assert_eq!(shape(&exp).roots, 1);
            assert!(!shape(&exp).kinds.contains(&NodeKind::Rollback));
        }
    }

    #[test]
    fn the_nodes_may_nest_only_so_deep() {
        let exp = OperationExpectation::PayFee {
            sender_party: AGENT.into(),
            fee_party: OTHER.into(),
            proposal_id: "p".into(),
            fee_type: "dvp".into(),
        };
        let nodes = (0..=MAX_NODE_DEPTH)
            .map(|i| {
                let children = if i < MAX_NODE_DEPTH {
                    vec![(i + 1).to_string()]
                } else {
                    vec![]
                };
                exercise_node(&i.to_string(), exercise("C", &[AGENT], children))
            })
            .collect();
        let p = prepared(&["0"], nodes, vec![], &[AGENT]);
        assert_eq!(
            check(&p, &exp, &sync()).unwrap_err(),
            format!("the nodes nest deeper than {MAX_NODE_DEPTH} levels")
        );
    }

    /// `p` with input contract `cid` (its first one when `None`, a new one when it lists none)
    /// listed twice: an unchanged copy first, and the original, changed by `f`, last. The hash
    /// keeps the copy listed last.
    fn twice_listed(
        p: &PreparedTransaction,
        cid: Option<&str>,
        f: impl FnOnce(&mut Create),
    ) -> PreparedTransaction {
        let mut p = p.clone();
        if p.metadata.as_ref().unwrap().input_contracts.is_empty() {
            let c = create_of(("M", "T"), "0098", record(vec![]), &[AGENT]);
            p = with_input_contract(p, c);
        }
        let inputs = &mut p.metadata.as_mut().unwrap().input_contracts;
        let at = inputs
            .iter()
            .position(|ic| match &ic.contract {
                Some(InputContract::V1(c)) => cid.is_none_or(|cid| c.contract_id == cid),
                None => false,
            })
            .expect("the input contract");
        let copy = inputs[at].clone();
        let mut changed = inputs.remove(at);
        if let Some(InputContract::V1(c)) = changed.contract.as_mut() {
            f(c);
        }
        inputs.insert(0, copy);
        inputs.push(changed);
        p
    }

    /// `c` with a contract key.
    fn keyed(mut c: Create) -> Create {
        c.key = Some(Default::default());
        c
    }

    /// Sets party field `label` of a create's argument.
    fn set_party(c: &mut Create, label: &str, to: &str) {
        use proto_v2::value::Sum;
        let Some(Sum::Record(r)) = c.argument.as_mut().and_then(|v| v.sum.as_mut()) else {
            panic!("not a record");
        };
        let field = r.fields.iter_mut().find(|f| f.label == label).unwrap();
        field.value = Some(party(to));
    }

    /// The honest transaction of operation `name`.
    fn honest_of(name: &str) -> Honest {
        honest()
            .into_iter()
            .find(|h| h.expectation.name() == name)
            .unwrap()
    }

    #[test]
    fn a_copy_of_an_input_contract_never_stands_in_for_the_signed_one() {
        let transfer = honest_of("TransferCip56");
        let receiver_preapproval = root_exercise(&mut transfer.tx.clone())
            .unwrap()
            .contract_id
            .clone();
        let mint = honest_of("UsdcxMint");
        let attestation = match &mint.expectation {
            OperationExpectation::UsdcxMint {
                deposit_attestation_cid,
                ..
            } => deposit_attestation_cid.clone(),
            other => panic!("{other:?}"),
        };
        let enforce = |h: &Honest, strict_all| VerifyMode {
            strict_all,
            setting: VerifySetting::Enforce,
            ..unlinked(h)
        };
        // The copy the hash keeps names another receiver or recipient than the copy listed
        // first; alone, each is refused
        let cases = [
            (transfer, receiver_preapproval, "receiver"),
            (mint, attestation, "recipient"),
        ];
        for (h, cid, label) in cases {
            let name = h.expectation.name();
            let real = {
                let mut p = h.tx.clone();
                let inputs = &mut p.metadata.as_mut().unwrap().input_contracts;
                for ic in inputs.iter_mut() {
                    if let Some(InputContract::V1(c)) = ic.contract.as_mut()
                        && c.contract_id == cid
                    {
                        set_party(c, label, OTHER);
                    }
                }
                p
            };
            let signed = crate::hasher::try_compute_hash(&encode(&real), "V2").unwrap();
            let r = verify(&real, signed, &h.expectation, enforce(&h, false));
            assert!(!r.accepted, "{name}: the changed contract alone is refused");
            // Listed first, a copy of the original is what a check would read; the hash of
            // the transaction with both is the hash of the changed one
            let shown = twice_listed(&h.tx, Some(&cid), |c| set_party(c, label, OTHER));
            let both = crate::hasher::try_compute_hash(&encode(&shown), "V2").unwrap();
            assert_eq!(both, signed, "{name}: the hash keeps the copy listed last");
            for strict_all in [false, true] {
                for setting in [VerifySetting::Default, VerifySetting::Enforce] {
                    let mode = VerifyMode {
                        setting,
                        ..enforce(&h, strict_all)
                    };
                    let r = verify(&shown, signed, &h.expectation, mode.clone());
                    assert_eq!(
                        (r.accepted, r.refusal, r.computed_hash),
                        (false, Some(RefusalKind::Structure), [0u8; 32]),
                        "{name} {mode:?}: {r:?}"
                    );
                    let reason = r.rejection_reason.unwrap();
                    assert_eq!(
                        reason,
                        format!("input contract {cid} is listed more than once"),
                        "{name}"
                    );
                    let forced = verify(&shown, signed, &h.expectation, mode.forced());
                    assert_eq!(forced.refusal, Some(RefusalKind::Structure), "{name}");
                }
            }
            // The inspectors read no copy either
            let inspected =
                match crate::usdcx_inspect::inspect(&encode(&shown), &h.expectation).unwrap() {
                    Some(usdcx) => usdcx.result,
                    None => {
                        crate::inspector::inspect_observing(&encode(&shown), &h.expectation, false)
                            .unwrap()
                            .0
                    }
                };
            assert!(!inspected.accepted, "{name}: {inspected:?}");
            let reason = inspected.rejection_reason.unwrap_or_default();
            assert!(
                reason.contains("is listed more than once"),
                "{name}: {reason}"
            );
            // And the facts reader refuses it
            let facts = crate::facts::extract_facts(&encode(&shown), h.expectation.party());
            assert!(
                matches!(&facts, Err(crate::facts::FactsError::Malformed(r)) if r.contains("is listed more than once")),
                "{name}: {facts:?}"
            );
        }
    }

    #[test]
    fn no_operation_signs_a_transaction_that_uses_a_contract_key() {
        let all = honest();
        let mut checked = 0;
        for h in &all {
            let name = h.expectation.name();
            let hash = crate::hasher::try_compute_hash(&encode(&h.tx), "V2").unwrap();
            let kinds = shape(&h.expectation).kinds;
            let mut cases: Vec<(&str, PreparedTransaction, &str)> = vec![(
                "a keyed input contract",
                with_input_contract(
                    h.tx.clone(),
                    keyed(create_of(("M", "T"), "0097", record(vec![]), &[AGENT])),
                ),
                "input contract 0097 has a contract key",
            )];
            let mut root = h.tx.clone();
            if root_exercise(&mut root).is_some() {
                cases.push((
                    "the root exercised by key",
                    mutated(&h.tx, |p| root_exercise(p).unwrap().by_key = true),
                    "is an exercise by key",
                ));
                cases.push((
                    "the root on a keyed contract",
                    mutated(&h.tx, |p| {
                        root_exercise(p).unwrap().key = Some(Default::default())
                    }),
                    "exercises a contract with a key",
                ));
                if kinds.contains(&NodeKind::Fetch) {
                    let mut by_key = fetch(ident("M", "T"), "0096", &[AGENT]);
                    by_key.by_key = true;
                    let mut on_keyed = fetch(ident("M", "T"), "0096", &[AGENT]);
                    on_keyed.key = Some(Default::default());
                    cases.extend([
                        (
                            "a fetch by key",
                            below_root(&h.tx, fetch_node("9006", by_key)).unwrap(),
                            "node 9006 is a fetch by key",
                        ),
                        (
                            "a fetch of a keyed contract",
                            below_root(&h.tx, fetch_node("9007", on_keyed)).unwrap(),
                            "node 9007 fetches a contract with a key",
                        ),
                    ]);
                }
                if kinds.contains(&NodeKind::Create) {
                    let c = keyed(create(ident("M", "T"), record(vec![]), &[AGENT]));
                    cases.push((
                        "a keyed create",
                        below_root(&h.tx, create_node("9008", c)).unwrap(),
                        "node 9008 creates a contract with a key",
                    ));
                }
            } else {
                cases.push((
                    "a keyed root create",
                    mutated(&h.tx, |p| {
                        let t = p.transaction.as_mut().unwrap();
                        let root = t.roots[0].clone();
                        let node = t.nodes.iter_mut().find(|n| n.node_id == root).unwrap();
                        if let Some(VersionedNode::V1(v1)) = node.versioned_node.as_mut()
                            && let Some(NodeType::Create(c)) = v1.node_type.as_mut()
                        {
                            c.key = Some(Default::default());
                        }
                    }),
                    "creates a contract with a key",
                ));
            }
            for (what, tx, needle) in cases {
                for strict_all in [false, true] {
                    let mode = VerifyMode {
                        strict_all,
                        ..unlinked(h)
                    };
                    let r = verify(&tx, hash, &h.expectation, mode.clone());
                    assert_eq!(
                        (r.accepted, r.refusal, r.computed_hash),
                        (false, Some(RefusalKind::Structure), [0u8; 32]),
                        "{name} {what}: {r:?}"
                    );
                    let reason = r.rejection_reason.unwrap_or_default();
                    assert!(reason.contains(needle), "{name} {what}: {reason}");
                    let forced = verify(&tx, hash, &h.expectation, mode.forced());
                    assert_eq!(
                        forced.refusal,
                        Some(RefusalKind::Structure),
                        "{name} {what}"
                    );
                }
                checked += 1;
            }
        }
        assert!(checked > 3 * all.len(), "{checked}");
    }

    #[test]
    fn the_package_ids_are_listed_per_template_and_interface() {
        const HOLDING: &str = "Utility.Registry.Holding.V0.Holding:Holding";
        const DVP: &str = "Utility.Settlement.App.V1.Model.Dvp:Dvp";
        let holding = create_of(
            ("Utility.Registry.Holding.V0.Holding", "Holding"),
            "00a1",
            record(vec![("owner", party(AGENT))]),
            &[REGISTRY, AGENT],
        );
        let p = with_input_contract(multicall_tx(), holding);
        let checked = check(&p, &multicall_expectation(), &sync()).unwrap();
        let pkg = BTreeSet::from(["pkg".to_string()]);
        for name in [
            "MultiCall:MultiCall",
            DVP,
            HOLDING,
            "Splice.Api.Token.AllocationInstructionV1:AllocationFactory",
        ] {
            assert_eq!(checked.packages.nodes.get(name), Some(&pkg), "{name}");
        }
        assert_eq!(checked.packages.inputs.get(HOLDING), Some(&pkg));
        assert_eq!(template_packages(&encode(&p)).unwrap(), checked.packages);
        let mut other = p.clone();
        if let Some(VersionedNode::V1(v1)) = other.transaction.as_mut().unwrap().nodes[4]
            .versioned_node
            .as_mut()
            && let Some(NodeType::Create(c)) = v1.node_type.as_mut()
        {
            c.template_id.as_mut().unwrap().package_id = "other".into();
        }
        let packages = template_packages(&encode(&other)).unwrap();
        assert_eq!(packages.nodes[DVP], BTreeSet::from(["other".to_string()]));
    }
}
