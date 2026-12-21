//! Transaction field inspection
//!
//! Verifies `PreparedTransaction` protobuf fields against `OperationExpectation`: every
//! operation has an inspector. A refused inspection refuses in every mode; a finding it only
//! reports (`observed`) refuses when the operation enforces ([`crate::CheckMode`]).
//!
//! Each inspector reads the transaction's one root; [`crate::structure`] refuses any other
//! number of roots before an inspector runs.

use std::collections::{HashMap, HashSet};

use anyhow::{Context, Result};
use prost::Message;
use tracing::debug;

use crate::decode::canton_proto::com::daml::ledger::api::v2 as proto_v2;
use proto_v2::interactive::metadata::input_contract::Contract as InputContractOneof;
use proto_v2::interactive::{daml_transaction, Metadata, PreparedTransaction};
use proto_v2::interactive::transaction::v1::node::NodeType;
use proto_v2::interactive::transaction::v1::{Create, Exercise};
use proto_v2::{value::Sum, Identifier, Record, Value};

use crate::text::{logical_synchronizer_id, short};
use crate::types::{Coverage, InspectionResult, OperationExpectation};

mod atomic;
mod cc;
mod cip56;
mod dvp;
mod multicall;
mod tree;

/// Verbose mode skips the JSON dump of transactions larger than this.
const VERBOSE_DUMP_MAX_BYTES: usize = 256 * 1024;

// ============================================================================
// Value extraction helpers
// ============================================================================

/// Get a named field from a Record
pub(crate) fn get_record_field<'a>(record: &'a Record, label: &str) -> Option<&'a Value> {
    record
        .fields
        .iter()
        .find(|f| f.label == label)
        .and_then(|f| f.value.as_ref())
}

/// Unwrap a Value as Record
pub(crate) fn as_record(value: &Value) -> Option<&Record> {
    match value.sum.as_ref()? {
        Sum::Record(r) => Some(r),
        _ => None,
    }
}

/// Get Party string from a Value
pub(crate) fn get_party(value: &Value) -> Option<&str> {
    match value.sum.as_ref()? {
        Sum::Party(s) => Some(s.as_str()),
        _ => None,
    }
}

/// Get Numeric string from a Value
pub(crate) fn get_numeric(value: &Value) -> Option<&str> {
    match value.sum.as_ref()? {
        Sum::Numeric(s) => Some(s.as_str()),
        _ => None,
    }
}

/// Get Text string from a Value
pub(crate) fn get_text(value: &Value) -> Option<&str> {
    match value.sum.as_ref()? {
        Sum::Text(s) => Some(s.as_str()),
        _ => None,
    }
}

/// Unwrap a Value as List (slice of elements)
pub(crate) fn as_list(value: &Value) -> Option<&[Value]> {
    match value.sum.as_ref()? {
        Sum::List(l) => Some(&l.elements),
        _ => None,
    }
}

/// Extract (instrument_id, instrument_admin, amount) from an InstrumentQuantity record
fn extract_instrument_quantity(iq: &Record) -> (Option<&str>, Option<&str>, Option<&str>) {
    let instrument = get_record_field(iq, "instrument").and_then(as_record);
    let id = instrument.and_then(|r| get_record_field(r, "id")).and_then(get_text);
    let admin = instrument.and_then(|r| get_record_field(r, "admin")).and_then(get_party);
    let amount = get_record_field(iq, "amount").and_then(get_numeric);
    (id, admin, amount)
}

/// Check if Identifier matches module_name and entity_name (ignoring package_id)
fn template_matches(id: &Identifier, module_name: &str, entity_name: &str) -> bool {
    id.module_name == module_name && id.entity_name == entity_name
}

/// Compare two numeric strings for equality (handles "1" vs "1.0000000000")
fn numeric_eq(a: &str, b: &str) -> bool {
    crate::decimal::eq_exact(a, b)
}

// ============================================================================
// Node traversal helpers
// ============================================================================

type NodesDict<'a> = HashMap<String, &'a daml_transaction::Node>;

/// Build dict of node_id → DamlNode
fn build_nodes_dict(tx: &proto_v2::interactive::DamlTransaction) -> NodesDict<'_> {
    tx.nodes.iter().map(|n| (n.node_id.clone(), n)).collect()
}

/// Extract v1 NodeType from a DamlNode
pub(crate) fn get_node_type(node: &daml_transaction::Node) -> Option<&NodeType> {
    let versioned = node.versioned_node.as_ref()?;
    match versioned {
        daml_transaction::node::VersionedNode::V1(n) => n.node_type.as_ref(),
    }
}

/// Find Exercise node by choice_id among given node IDs
fn find_exercise_by_choice<'a>(
    choice_id: &str,
    node_ids: &[String],
    nodes_dict: &'a NodesDict<'a>,
) -> Option<&'a Exercise> {
    for nid in node_ids {
        if let Some(node) = nodes_dict.get(nid)
            && let Some(NodeType::Exercise(ex)) = get_node_type(node)
            && ex.choice_id == choice_id
        {
            return Some(ex);
        }
    }
    None
}

// ============================================================================
// JSON helpers for verbose mode
// ============================================================================

/// Convert a JSON byte array to hex string.
fn bytes_to_hex(bytes_arr: &[serde_json::Value]) -> String {
    let bytes: Vec<u8> = bytes_arr
        .iter()
        .filter_map(|v| v.as_u64().map(|n| n as u8))
        .collect();
    hex::encode(&bytes)
}

/// Replace input_contracts[*].event_blob byte arrays with base58 strings.
fn compact_event_blobs(json: &mut serde_json::Value) {
    if let Some(meta) = json.pointer_mut("/metadata/input_contracts")
        && let Some(arr) = meta.as_array_mut()
    {
        for contract in arr.iter_mut().filter_map(|c| c.as_object_mut()) {
            let Some(bytes_arr) = contract.get("event_blob").and_then(|b| b.as_array()) else {
                continue;
            };
            let bytes: Vec<u8> = bytes_arr
                .iter()
                .filter_map(|v| v.as_u64().map(|n| n as u8))
                .collect();
            contract.insert(
                "event_blob".to_string(),
                serde_json::Value::String(format!(
                    "base58:{}",
                    bs58::encode(&bytes).into_string()
                )),
            );
        }
    }
}

/// Replace node_seeds[*].seed byte arrays with hex strings.
fn compact_seeds(json: &mut serde_json::Value) {
    if let Some(seeds) = json.pointer_mut("/transaction/node_seeds")
        && let Some(arr) = seeds.as_array_mut()
    {
        for entry in arr.iter_mut().filter_map(|e| e.as_object_mut()) {
            let Some(bytes_arr) = entry.get("seed").and_then(|s| s.as_array()) else {
                continue;
            };
            let hex_seed = bytes_to_hex(bytes_arr);
            entry.insert("seed".to_string(), serde_json::Value::String(hex_seed));
        }
    }
}

/// PreparedTransaction as compacted JSON, or a size note when it is too large to dump.
fn prepared_json_for_log(prepared_transaction_bytes: &[u8]) -> String {
    if prepared_transaction_bytes.len() > VERBOSE_DUMP_MAX_BYTES {
        return format!(
            "({} bytes, above the {} byte verbose limit; not dumped)",
            prepared_transaction_bytes.len(),
            VERBOSE_DUMP_MAX_BYTES
        );
    }
    match PreparedTransaction::decode(prepared_transaction_bytes)
        .context("Failed to decode PreparedTransaction protobuf")
    {
        Ok(prepared) => match serde_json::to_value(&prepared) {
            Ok(mut val) => {
                compact_event_blobs(&mut val);
                compact_seeds(&mut val);
                serde_json::to_string_pretty(&val)
                    .unwrap_or_else(|e| format!("(json error: {})", e))
            }
            Err(e) => format!("(serialize error: {})", e),
        },
        Err(e) => format!("(decode error: {})", e),
    }
}

/// Dump full PreparedTransaction and OperationExpectation as JSON (verbose mode only).
pub(crate) fn log_verbose(prepared_transaction_bytes: &[u8], expectation: &OperationExpectation) {
    let tx_json = prepared_json_for_log(prepared_transaction_bytes);
    let expect_json = serde_json::to_string_pretty(expectation)
        .unwrap_or_else(|e| format!("(serialize error: {})", e));
    debug!("PreparedTransaction:\n{}", tx_json);
    debug!("OperationExpectation:\n{}", expect_json);
}

// ============================================================================
// AcceptCip56 inspection (Phase B)
// ============================================================================

fn inspect_accept_cip56(
    prepared: &PreparedTransaction,
    bytes: &[u8],
    receiver_party: &str,
    expected_contract_id: &str,
) -> Result<InspectionResult> {
    let mut warnings = Vec::new();

    let tx = prepared
        .transaction
        .as_ref()
        .context("PreparedTransaction missing transaction")?;
    let metadata = prepared
        .metadata
        .as_ref()
        .context("PreparedTransaction missing metadata")?;
    let submitter = metadata
        .submitter_info
        .as_ref()
        .context("Metadata missing submitter_info")?;

    // --- Metadata checks ---

    // act_as must be exactly receiver_party
    if submitter.act_as != [receiver_party] {
        return Ok(InspectionResult {
            accepted: false,
            summary: "AcceptCip56 metadata check failed".to_string(),
            warnings,
            rejection_reason: Some(format!(
                "act_as {:?} is not exactly receiver_party {}",
                submitter.act_as, receiver_party
            )),
        });
    }

    // --- Build nodes dict ---
    let nodes_dict = build_nodes_dict(tx);

    // --- The one root exercise node ---
    let root_id = match tx.roots.as_slice() {
        [root_id] => root_id,
        [] => {
            return Ok(InspectionResult {
                accepted: false,
                summary: "AcceptCip56: no root nodes".to_string(),
                warnings,
                rejection_reason: Some("Transaction has no root nodes".to_string()),
            });
        }
        roots => {
            return Ok(InspectionResult {
                accepted: false,
                summary: format!("AcceptCip56: expected 1 root, got {}", roots.len()),
                warnings,
                rejection_reason: Some(format!("Expected 1 root node, got {}", roots.len())),
            });
        }
    };

    let root_node = nodes_dict
        .get(root_id)
        .context("Root node not found in nodes dict")?;
    let root_exercise = match get_node_type(root_node) {
        Some(NodeType::Exercise(ex)) => ex,
        _ => {
            return Ok(InspectionResult {
                accepted: false,
                summary: "AcceptCip56: root is not Exercise".to_string(),
                warnings,
                rejection_reason: Some("Root node is not an Exercise node".to_string()),
            });
        }
    };

    // --- Root exercise checks ---

    // choice_id must be TransferInstruction_Accept
    if root_exercise.choice_id != "TransferInstruction_Accept" {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!(
                "AcceptCip56: wrong choice_id: {}",
                root_exercise.choice_id
            ),
            warnings,
            rejection_reason: Some(format!(
                "Expected choice_id=TransferInstruction_Accept, got={}",
                root_exercise.choice_id
            )),
        });
    }

    // contract_id must match the expected TransferOffer contract
    if root_exercise.contract_id != expected_contract_id {
        return Ok(InspectionResult {
            accepted: false,
            summary: "AcceptCip56: wrong contract_id".to_string(),
            warnings,
            rejection_reason: Some(format!(
                "contract_id={}, expected={}",
                root_exercise.contract_id, expected_contract_id
            )),
        });
    }

    // acting_parties should contain receiver_party
    if !root_exercise
        .acting_parties
        .contains(&receiver_party.to_string())
    {
        return Ok(InspectionResult {
            accepted: false,
            summary: "AcceptCip56: receiver not in acting_parties".to_string(),
            warnings,
            rejection_reason: Some(format!(
                "acting_parties {:?} does not contain receiver {}",
                root_exercise.acting_parties, receiver_party
            )),
        });
    }

    // Exercised on the TransferInstruction interface of a transfer instruction the model knows
    let on_interface = root_exercise
        .interface_id
        .as_ref()
        .is_some_and(|i| template_matches(i, "Splice.Api.Token.TransferInstructionV1", "TransferInstruction"));
    if !on_interface {
        return Ok(recurring_refusal(
            "AcceptCip56",
            warnings,
            "the root is not exercised on the TransferInstruction interface",
        ));
    }
    let known_instruction = root_exercise.template_id.as_ref().is_some_and(|t| {
        template_matches(t, "Splice.AmuletTransferInstruction", "AmuletTransferInstruction")
            || template_matches(t, "Utility.Registry.App.V0.Model.Transfer", "TransferOffer")
            || template_matches(t, "Utility.Registry.V0.Holding.Transfer", "TransferOffer")
    });
    if !known_instruction {
        return Ok(recurring_refusal("AcceptCip56", warnings, "the accepted contract is no transfer instruction the model knows"));
    }
    // Accepting gives the receiver a holding; it spends or sends nothing of the receiver's
    match crate::facts::extract_facts(bytes, receiver_party) {
        Ok(facts) if facts.outflows.is_empty() && facts.consumed.is_empty() => {}
        Ok(_) => {
            return Ok(recurring_refusal("AcceptCip56", warnings, "the accept spends or sends holdings of the receiver"));
        }
        Err(e) => return Ok(recurring_refusal("AcceptCip56", warnings, format!("its facts cannot be read: {e}"))),
    }

    // consuming must be true (transfer offer is consumed)
    if !root_exercise.consuming {
        return Ok(InspectionResult {
            accepted: false,
            summary: "AcceptCip56: exercise is not consuming".to_string(),
            warnings,
            rejection_reason: Some("Root exercise must be consuming (TransferOffer is consumed on accept)".to_string()),
        });
    }

    // --- Inner exercise checks ---

    // TransferRule_Transfer should exist in the children tree
    let transfer_rule = find_exercise_by_choice(
        "TransferRule_Transfer",
        &root_exercise.children,
        &nodes_dict,
    );
    if transfer_rule.is_none() {
        // Check one level deeper (via children of children), each child once
        let mut found = false;
        let mut visited: HashSet<&str> = HashSet::new();
        for child_id in &root_exercise.children {
            if !visited.insert(child_id.as_str()) {
                continue;
            }
            if let Some(child_node) = nodes_dict.get(child_id)
                && let Some(NodeType::Exercise(ex)) = get_node_type(child_node)
                && find_exercise_by_choice("TransferRule_Transfer", &ex.children, &nodes_dict)
                    .is_some()
            {
                found = true;
                break;
            }
        }
        if !found {
            warnings.push("TransferRule_Transfer not found in exercise tree".to_string());
        }
    }

    // --- Check that a Holding Create exists with owner=receiver_party ---
    let mut receiver_holding_found = false;
    for node in &tx.nodes {
        if let Some(NodeType::Create(create)) = get_node_type(node)
            && let Some(tid) = &create.template_id
            && tid.entity_name == "Holding"
        {
            // Check owner field
            if let Some(arg) = &create.argument
                && let Some(rec) = as_record(arg)
                && let Some(owner_val) = get_record_field(rec, "owner")
                && let Some(owner) = get_party(owner_val)
                && owner == receiver_party
            {
                receiver_holding_found = true;
            }
        }
    }
    if !receiver_holding_found {
        warnings.push("No Holding Create found with owner=receiver_party".to_string());
    }

    // --- Summary ---
    let node_count = tx.nodes.len();
    let exercise_count = tx
        .nodes
        .iter()
        .filter(|n| matches!(get_node_type(n), Some(NodeType::Exercise(_))))
        .count();
    let fetch_count = tx
        .nodes
        .iter()
        .filter(|n| matches!(get_node_type(n), Some(NodeType::Fetch(_))))
        .count();
    let create_count = tx
        .nodes
        .iter()
        .filter(|n| matches!(get_node_type(n), Some(NodeType::Create(_))))
        .count();

    let summary = format!(
        "AcceptCip56 VERIFIED: receiver {} accepts TransferOffer {} | {} nodes ({} exercise, {} fetch, {} create)",
        receiver_party,
        expected_contract_id,
        node_count,
        exercise_count,
        fetch_count,
        create_count,
    );

    debug!("TX INSPECT: {}", summary);

    Ok(InspectionResult {
        accepted: true,
        summary,
        warnings,
        rejection_reason: None,
    })
}

// ============================================================================
// RequestUserService inspection
// ============================================================================

/// Verify a RequestUserService transaction.
///
/// Expected structure: one Create node, a UserServiceRequest with user = party.
fn inspect_request_user_service(
    prepared: &PreparedTransaction,
    party: &str,
) -> Result<InspectionResult> {
    let warnings = Vec::new();

    let tx = prepared
        .transaction
        .as_ref()
        .context("PreparedTransaction missing transaction")?;
    let metadata = prepared
        .metadata
        .as_ref()
        .context("PreparedTransaction missing metadata")?;
    let submitter = metadata
        .submitter_info
        .as_ref()
        .context("Metadata missing submitter_info")?;

    // --- Metadata: act_as must be exactly party ---
    if submitter.act_as != [party] {
        return Ok(InspectionResult {
            accepted: false,
            summary: "RequestUserService: party not alone in act_as".to_string(),
            warnings,
            rejection_reason: Some(format!(
                "act_as {:?} is not exactly party {}",
                submitter.act_as, party
            )),
        });
    }

    // --- Must have exactly 1 root and 1 node (a Create) ---
    let [root_id] = tx.roots.as_slice() else {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("RequestUserService: expected 1 root, got {}", tx.roots.len()),
            warnings,
            rejection_reason: Some(format!("Expected 1 root node, got {}", tx.roots.len())),
        });
    };

    if tx.nodes.len() != 1 {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("RequestUserService: expected 1 node, got {}", tx.nodes.len()),
            warnings,
            rejection_reason: Some(format!("Expected 1 node, got {}", tx.nodes.len())),
        });
    }

    let root_node = tx
        .nodes
        .iter()
        .find(|n| n.node_id == *root_id)
        .context("Root node not found")?;

    let create = match get_node_type(root_node) {
        Some(NodeType::Create(c)) => c,
        _ => {
            return Ok(InspectionResult {
                accepted: false,
                summary: "RequestUserService: root is not a Create node".to_string(),
                warnings,
                rejection_reason: Some("Root node must be a Create node".to_string()),
            });
        }
    };

    // --- Template must be UserServiceRequest ---
    let tid = create
        .template_id
        .as_ref()
        .context("Create node missing template_id")?;
    if !template_matches(tid, "Utility.Settlement.App.V1.Service.User", "UserServiceRequest") {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!(
                "RequestUserService: wrong template {}.{}",
                tid.module_name, tid.entity_name
            ),
            warnings,
            rejection_reason: Some(format!(
                "Expected UserServiceRequest template, got {}.{}",
                tid.module_name, tid.entity_name
            )),
        });
    }

    // --- Check create arguments: user must match party ---
    let arg = create
        .argument
        .as_ref()
        .context("Create node missing argument")?;
    let record = as_record(arg).context("Create argument is not a Record")?;

    let user_val = get_record_field(record, "user");
    let user_party = user_val.and_then(get_party);

    if user_party != Some(party) {
        return Ok(InspectionResult {
            accepted: false,
            summary: "RequestUserService: user field does not match party".to_string(),
            warnings,
            rejection_reason: Some(format!(
                "user={}, expected={}",
                user_party.unwrap_or("<missing>"),
                party
            )),
        });
    }

    // --- Check signatories contain party ---
    if !create.signatories.contains(&party.to_string()) {
        return Ok(InspectionResult {
            accepted: false,
            summary: "RequestUserService: party not in signatories".to_string(),
            warnings,
            rejection_reason: Some(format!(
                "signatories {:?} does not contain party {}",
                create.signatories, party
            )),
        });
    }

    // --- Extract operator for summary ---
    let operator = get_record_field(record, "operator")
        .and_then(get_party)
        .unwrap_or("<unknown>");

    let summary = format!(
        "RequestUserService VERIFIED: user {} requests service from operator {} | 1 Create node",
        party, operator,
    );

    Ok(InspectionResult {
        accepted: true,
        summary,
        warnings,
        rejection_reason: None,
    })
}

// ============================================================================
// Recurring payment inspection (Phase B)
// ============================================================================

/// A refused recurring request: `reason` is both its summary and its rejection.
fn recurring_refusal(op_name: &str, warnings: Vec<String>, reason: impl Into<String>) -> InspectionResult {
    let reason = reason.into();
    InspectionResult {
        accepted: false,
        summary: format!("{op_name}: {reason}"),
        warnings,
        rejection_reason: Some(reason),
    }
}

/// The summary of a verified recurring request.
fn recurring_summary(op_name: &str, party: &str, app_party: &str, amount: &str, nodes: &str) -> String {
    format!(
        "{} VERIFIED: user {} requests from app {}, amount={}/day | {}",
        op_name,
        short(party, 16),
        short(app_party, 16),
        amount,
        nodes,
    )
}

/// The facts of a recurring request's transaction, as `party` sees them.
fn recurring_facts(bytes: &[u8], party: &str) -> std::result::Result<crate::facts::TxFacts, String> {
    crate::facts::extract_facts(bytes, party).map_err(|e| format!("its facts cannot be read: {e}"))
}

/// Verify a pay-as-you-go RecurringPaymentRequest Create transaction: the one create of the
/// request as asked, with nothing of the agent locked, spent or moved.
fn inspect_recurring_payasyougo(
    prepared: &PreparedTransaction,
    bytes: &[u8],
    party: &str,
    app_party: &str,
    amount: &str,
) -> Result<InspectionResult> {
    let op_name = "RequestRecurringPayasyougo";
    let warnings = Vec::new();

    let tx = prepared
        .transaction
        .as_ref()
        .context("PreparedTransaction missing transaction")?;
    let metadata = prepared
        .metadata
        .as_ref()
        .context("PreparedTransaction missing metadata")?;
    let submitter = metadata
        .submitter_info
        .as_ref()
        .context("Metadata missing submitter_info")?;

    // --- Metadata: act_as must be exactly party ---
    if submitter.act_as != [party] {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("{}: party not alone in act_as", op_name),
            warnings,
            rejection_reason: Some(format!(
                "act_as {:?} is not exactly party {}",
                submitter.act_as, party
            )),
        });
    }

    // --- Must have exactly 1 root and 1 node (a Create) ---
    let [root_id] = tx.roots.as_slice() else {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("{}: expected 1 root, got {}", op_name, tx.roots.len()),
            warnings,
            rejection_reason: Some(format!("Expected 1 root node, got {}", tx.roots.len())),
        });
    };
    if tx.nodes.len() != 1 {
        return Ok(recurring_refusal(op_name, warnings, format!("Expected 1 node, got {}", tx.nodes.len())));
    }

    let root_node = tx
        .nodes
        .iter()
        .find(|n| n.node_id == *root_id)
        .context("Root node not found")?;

    let create = match get_node_type(root_node) {
        Some(NodeType::Create(c)) => c,
        _ => {
            return Ok(InspectionResult {
                accepted: false,
                summary: format!("{}: root is not a Create node", op_name),
                warnings,
                rejection_reason: Some("Root node must be a Create node".to_string()),
            });
        }
    };

    // --- Template must be RecurringPaymentRequest ---
    let tid = create
        .template_id
        .as_ref()
        .context("Create node missing template_id")?;
    if !template_matches(tid, "RecurringPaymentRequest", "RecurringPaymentRequest") {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!(
                "{}: wrong template {}.{}",
                op_name, tid.module_name, tid.entity_name
            ),
            warnings,
            rejection_reason: Some(format!(
                "Expected RecurringPaymentRequest template, got {}.{}",
                tid.module_name, tid.entity_name
            )),
        });
    }

    // --- Check create arguments ---
    let arg = create
        .argument
        .as_ref()
        .context("Create node missing argument")?;
    let record = as_record(arg).context("Create argument is not a Record")?;

    // user must match party
    let user_val = get_record_field(record, "user");
    let user_party = user_val.and_then(get_party);
    if user_party != Some(party) {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("{}: user field does not match party", op_name),
            warnings,
            rejection_reason: Some(format!(
                "user={}, expected={}",
                user_party.unwrap_or("<missing>"),
                party
            )),
        });
    }

    // app must match app_party
    let app_val = get_record_field(record, "app");
    let actual_app = app_val.and_then(get_party);
    if actual_app != Some(app_party) {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("{}: app field does not match app_party", op_name),
            warnings,
            rejection_reason: Some(format!(
                "app={}, expected={}",
                actual_app.unwrap_or("<missing>"),
                app_party
            )),
        });
    }

    // amountPerDayUsd must be the amount asked
    match get_record_field(record, "amountPerDayUsd").and_then(get_numeric) {
        Some(actual) if numeric_eq(actual, amount) => {}
        Some(actual) => {
            return Ok(recurring_refusal(
                op_name,
                warnings,
                format!("amountPerDayUsd is {}, not the {} asked", short(actual, 40), short(amount, 40)),
            ));
        }
        None => return Ok(recurring_refusal(op_name, warnings, "amountPerDayUsd is missing or not numeric")),
    }

    // --- Check signatories contain party ---
    if !create.signatories.contains(&party.to_string()) {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("{}: party not in signatories", op_name),
            warnings,
            rejection_reason: Some(format!(
                "signatories {:?} does not contain party {}",
                create.signatories, party
            )),
        });
    }

    // --- The request as its facts state it, and nothing moved ---
    let Some(per_day) = crate::decimal::parse_exact(amount) else {
        return Ok(recurring_refusal(op_name, warnings, "the amount asked is not an exact decimal"));
    };
    let checked = recurring_facts(bytes, party)
        .and_then(|facts| crate::recurring::check_payasyougo(&facts, party, app_party, per_day));
    if let Err(reason) = checked {
        return Ok(recurring_refusal(op_name, warnings, reason));
    }

    let summary = recurring_summary(op_name, party, app_party, amount, "1 Create node");
    debug!("TX INSPECT: {}", summary);
    Ok(InspectionResult {
        accepted: true,
        summary,
        warnings,
        rejection_reason: None,
    })
}

/// The terms a prepaid expectation carries beyond its amount per day.
#[derive(Clone, Copy)]
struct PrepaidTerms<'a> {
    limit: Option<&'a str>,
    locked_amount: Option<&'a str>,
    lock_days: Option<u32>,
}

/// Verify a prepaid recurring payment Exercise transaction.
///
/// Prepaid uses ExerciseCommand on RecurringPaymentAppService with choice
/// RecurringPaymentAppService_LockFundsForRequest; its facts must lock what was asked.
fn inspect_recurring_prepaid(
    prepared: &PreparedTransaction,
    bytes: &[u8],
    party: &str,
    app_party: &str,
    amount: &str,
    terms: PrepaidTerms<'_>,
) -> Result<InspectionResult> {
    let op_name = "RequestRecurringPrepaid";
    let warnings = Vec::new();

    let parts = match extract_root_exercise(prepared, op_name) {
        Ok(p) => p,
        Err(rejection) => return Ok(rejection),
    };

    // --- Metadata: act_as must be exactly party ---
    if parts.submitter.act_as != [party] {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("{}: party not alone in act_as", op_name),
            warnings,
            rejection_reason: Some(format!(
                "act_as {:?} is not exactly party {}",
                parts.submitter.act_as, party
            )),
        });
    }

    // --- Root exercise: choice_id ---
    if parts.root_exercise.choice_id != "RecurringPaymentAppService_LockFundsForRequest" {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("{}: wrong choice_id: {}", op_name, parts.root_exercise.choice_id),
            warnings,
            rejection_reason: Some(format!(
                "Expected choice_id=RecurringPaymentAppService_LockFundsForRequest, got={}",
                parts.root_exercise.choice_id
            )),
        });
    }

    // --- Template: RecurringPaymentAppService ---
    let template_ok = parts
        .root_exercise
        .template_id
        .as_ref()
        .is_some_and(|tid| template_matches(tid, "RecurringPaymentAppService", "RecurringPaymentAppService"));
    if !template_ok {
        return Ok(recurring_refusal(op_name, warnings, "the root is not an exercise of RecurringPaymentAppService"));
    }

    // --- acting_parties must contain party (user) ---
    if !parts.root_exercise.acting_parties.contains(&party.to_string()) {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("{}: party not in acting_parties", op_name),
            warnings,
            rejection_reason: Some(format!(
                "acting_parties {:?} does not contain party {}",
                parts.root_exercise.acting_parties, party
            )),
        });
    }

    // --- Check chosen_value fields ---
    let Some(cr) = parts.root_exercise.chosen_value.as_ref().and_then(as_record) else {
        return Ok(recurring_refusal(op_name, warnings, "the choice's argument is not a Record"));
    };
    let user_party = get_record_field(cr, "user").and_then(get_party);
    if user_party != Some(party) {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("{}: user field does not match party", op_name),
            warnings,
            rejection_reason: Some(format!(
                "user={}, expected={}",
                user_party.unwrap_or("<missing>"),
                party
            )),
        });
    }
    match get_record_field(cr, "amountPerDayUsd").and_then(get_numeric) {
        Some(actual) if numeric_eq(actual, amount) => {}
        Some(actual) => {
            return Ok(recurring_refusal(
                op_name,
                warnings,
                format!("amountPerDayUsd is {}, not the {} asked", short(actual, 40), short(amount, 40)),
            ));
        }
        None => return Ok(recurring_refusal(op_name, warnings, "amountPerDayUsd is missing or not numeric")),
    }

    // --- signatories must contain app_party (service owner) ---
    if !parts.root_exercise.signatories.contains(&app_party.to_string()) {
        return Ok(recurring_refusal(op_name, warnings, "the app does not sign the service it exercises"));
    }

    // --- What its facts lock and create, against the terms asked ---
    let (Some(limit), Some(locked), Some(lock_days)) = (terms.limit, terms.locked_amount, terms.lock_days) else {
        return Ok(recurring_refusal(op_name, warnings, "the expectation states no limit, locked amount or lock days"));
    };
    let exact = crate::decimal::parse_exact;
    let (Some(per_day), Some(limit), Some(locked_usd)) = (exact(amount), exact(limit), exact(locked)) else {
        return Ok(recurring_refusal(op_name, warnings, "an amount asked is not an exact decimal"));
    };
    let want = crate::recurring::Prepaid { agent: party, app: app_party, per_day, limit, locked_usd, lock_days };
    let checked = recurring_facts(bytes, party).and_then(|facts| {
        crate::recurring::check_prepaid(&facts, &want, crate::recurring::LOCK_END_SKEW_MICROS).map(|_| ())
    });
    if let Err(reason) = checked {
        return Ok(recurring_refusal(op_name, warnings, reason));
    }

    let summary = recurring_summary(op_name, party, app_party, amount, &node_summary(parts.tx));
    debug!("TX INSPECT: {}", summary);
    Ok(InspectionResult {
        accepted: true,
        summary,
        warnings,
        rejection_reason: None,
    })
}

// ============================================================================
// Value extraction: ContractId
// ============================================================================

/// Get ContractId string from a Value
pub(crate) fn get_contract_id(value: &Value) -> Option<&str> {
    match value.sum.as_ref()? {
        Sum::ContractId(s) => Some(s.as_str()),
        _ => None,
    }
}

// ============================================================================
// Node summary helper
// ============================================================================

pub(crate) fn node_summary(tx: &proto_v2::interactive::DamlTransaction) -> String {
    let node_count = tx.nodes.len();
    let exercise_count = tx
        .nodes
        .iter()
        .filter(|n| matches!(get_node_type(n), Some(NodeType::Exercise(_))))
        .count();
    let fetch_count = tx
        .nodes
        .iter()
        .filter(|n| matches!(get_node_type(n), Some(NodeType::Fetch(_))))
        .count();
    let create_count = tx
        .nodes
        .iter()
        .filter(|n| matches!(get_node_type(n), Some(NodeType::Create(_))))
        .count();
    format!(
        "{} nodes ({} exercise, {} fetch, {} create)",
        node_count, exercise_count, fetch_count, create_count
    )
}

// ============================================================================
// Common: extract root exercise from prepared transaction
// ============================================================================

struct TxParts<'a> {
    tx: &'a proto_v2::interactive::DamlTransaction,
    submitter: &'a proto_v2::interactive::metadata::SubmitterInfo,
    metadata: &'a proto_v2::interactive::Metadata,
    nodes_dict: NodesDict<'a>,
    root_exercise: &'a Exercise,
}

fn extract_root_exercise<'a>(
    prepared: &'a PreparedTransaction,
    op_name: &str,
) -> Result<TxParts<'a>, InspectionResult> {
    let tx = prepared.transaction.as_ref().ok_or_else(|| InspectionResult {
        accepted: false,
        summary: format!("{}: missing transaction", op_name),
        warnings: vec![],
        rejection_reason: Some("PreparedTransaction missing transaction".to_string()),
    })?;
    let metadata = prepared.metadata.as_ref().ok_or_else(|| InspectionResult {
        accepted: false,
        summary: format!("{}: missing metadata", op_name),
        warnings: vec![],
        rejection_reason: Some("PreparedTransaction missing metadata".to_string()),
    })?;
    let submitter = metadata.submitter_info.as_ref().ok_or_else(|| InspectionResult {
        accepted: false,
        summary: format!("{}: missing submitter_info", op_name),
        warnings: vec![],
        rejection_reason: Some("Metadata missing submitter_info".to_string()),
    })?;

    let nodes_dict = build_nodes_dict(tx);

    let root_id = match tx.roots.as_slice() {
        [root_id] => root_id,
        [] => {
            return Err(InspectionResult {
                accepted: false,
                summary: format!("{}: no root nodes", op_name),
                warnings: vec![],
                rejection_reason: Some("Transaction has no root nodes".to_string()),
            });
        }
        roots => {
            return Err(InspectionResult {
                accepted: false,
                summary: format!("{}: expected 1 root, got {}", op_name, roots.len()),
                warnings: vec![],
                rejection_reason: Some(format!("Expected 1 root node, got {}", roots.len())),
            });
        }
    };

    let root_node = nodes_dict.get(root_id).ok_or_else(|| InspectionResult {
        accepted: false,
        summary: format!("{}: root node not found", op_name),
        warnings: vec![],
        rejection_reason: Some("Root node not found in nodes dict".to_string()),
    })?;

    let root_exercise = match get_node_type(root_node) {
        Some(NodeType::Exercise(ex)) => ex,
        _ => {
            return Err(InspectionResult {
                accepted: false,
                summary: format!("{}: root is not Exercise", op_name),
                warnings: vec![],
                rejection_reason: Some("Root node is not an Exercise node".to_string()),
            });
        }
    };

    Ok(TxParts {
        tx,
        submitter,
        metadata,
        nodes_dict,
        root_exercise,
    })
}

// ============================================================================
// Shared refusal helpers
// ============================================================================

fn refused(summary: String, reason: String) -> InspectionResult {
    InspectionResult {
        accepted: false,
        summary,
        warnings: vec![],
        rejection_reason: Some(reason),
    }
}

/// A node's kind and template, for refusal reasons.
fn describe_node(node: &daml_transaction::Node) -> String {
    let name = |t: Option<&Identifier>| {
        t.map_or_else(
            || "unknown".to_string(),
            |t| format!("{}.{}", t.module_name, t.entity_name),
        )
    };
    match get_node_type(node) {
        Some(NodeType::Exercise(ex)) => format!(
            "Exercise {} on {}",
            ex.choice_id,
            name(ex.template_id.as_ref())
        ),
        Some(NodeType::Create(c)) => format!("Create of {}", name(c.template_id.as_ref())),
        Some(NodeType::Fetch(f)) => format!("Fetch of {}", name(f.template_id.as_ref())),
        Some(NodeType::Rollback(_)) => "Rollback".to_string(),
        Some(NodeType::QueryByKey(q)) => format!("Lookup by key of {}", name(q.template_id.as_ref())),
        None => "no node type".to_string(),
    }
}

// ============================================================================
// Main inspection entry point
// ============================================================================

/// Inspect the `PreparedTransaction` fields against expected operation.
pub fn inspect(
    prepared_transaction_bytes: &[u8],
    expectation: &OperationExpectation,
    verbose: bool,
) -> Result<InspectionResult> {
    inspect_observing(prepared_transaction_bytes, expectation, verbose).map(|(result, _)| result)
}

/// [`inspect`], and the failed checks that refuse only when the operation enforces
/// ([`crate::CheckMode`]).
pub fn inspect_observing(
    prepared_transaction_bytes: &[u8],
    expectation: &OperationExpectation,
    verbose: bool,
) -> Result<(InspectionResult, Vec<String>)> {
    let mut would_refuse = Vec::new();

    // Verbose: dump full JSON
    if verbose {
        log_verbose(prepared_transaction_bytes, expectation);
    }

    // An operation no inspector checks is refused
    if expectation.coverage() == Coverage::Unverified {
        return Ok((unverified(prepared_transaction_bytes, expectation), would_refuse));
    }
    // An input contract listed twice is read in no copy: the hash covers only one of them
    if let Ok(prepared) = PreparedTransaction::decode(prepared_transaction_bytes)
        && let Some(cid) = prepared.metadata.as_ref().and_then(crate::structure::repeated_input)
    {
        let reason = format!("input contract {cid} is listed more than once");
        return Ok((refused(format!("{} REJECTED: {reason}", op_name(expectation)), reason), would_refuse));
    }

    // Dispatch based on expectation type
    let bytes = prepared_transaction_bytes;
    let result = match expectation {
        OperationExpectation::TransferCc { .. } => cc::inspect_transfer_cc(bytes, expectation, &mut would_refuse),
        OperationExpectation::PrepayTraffic { .. } => cc::inspect_prepay_traffic(bytes, expectation, &mut would_refuse),
        OperationExpectation::SplitCc { .. } => cc::inspect_split_cc(bytes, expectation, &mut would_refuse),
        OperationExpectation::AcceptCip56 {
            receiver_party,
            contract_id,
        } => {
            let prepared = PreparedTransaction::decode(prepared_transaction_bytes)
                .context("Failed to decode PreparedTransaction protobuf")?;
            inspect_accept_cip56(&prepared, prepared_transaction_bytes, receiver_party, contract_id)
        }
        OperationExpectation::RequestUserService { party } => {
            let prepared = PreparedTransaction::decode(prepared_transaction_bytes)
                .context("Failed to decode PreparedTransaction protobuf")?;
            inspect_request_user_service(&prepared, party)
        }
        // Its fees are paid off-chain and no server builds its transaction: refused above
        OperationExpectation::PayFee { .. } => Ok(unverified(bytes, expectation)),
        OperationExpectation::ProposeDvp { .. } => dvp::inspect_propose_dvp(bytes, expectation, &mut would_refuse),
        OperationExpectation::AcceptDvp { .. } => dvp::inspect_accept_dvp(bytes, expectation, &mut would_refuse),
        OperationExpectation::Allocate { .. } => dvp::inspect_allocate(bytes, expectation, &mut would_refuse),
        OperationExpectation::CancelDvpProposal { .. } | OperationExpectation::RejectDvpProposal { .. } => {
            dvp::inspect_dvp_proposal_gc(bytes, expectation, &mut would_refuse)
        }
        OperationExpectation::RequestPreapproval { .. } => {
            cip56::inspect_request_preapproval(bytes, expectation, &mut would_refuse)
        }
        OperationExpectation::TransferCip56 { .. } => cip56::inspect_transfer_cip56(bytes, expectation, &mut would_refuse),
        OperationExpectation::AtomicDvpSettle { .. } => atomic::inspect_atomic_settle(bytes, expectation, &mut would_refuse),
        OperationExpectation::IssueTickets { .. }
        | OperationExpectation::SplitHoldings { .. }
        | OperationExpectation::CreateAtomicDvpVenue { .. }
        | OperationExpectation::UpdateVenueKey { .. }
        | OperationExpectation::RetireVenue { .. }
        | OperationExpectation::CancelTickets { .. } => {
            atomic::inspect_atomic_upkeep(bytes, expectation, &mut would_refuse)
        }
        OperationExpectation::BatchPayCc { .. } => multicall::inspect_batch_pay(bytes, expectation, &mut would_refuse),
        OperationExpectation::ExecuteMulticall { .. } => {
            dvp::inspect_execute_multicall(bytes, expectation, &mut would_refuse)
        }
        OperationExpectation::RequestRecurringPayasyougo {
            party,
            app_party,
            amount,
        } => {
            let prepared = PreparedTransaction::decode(prepared_transaction_bytes)
                .context("Failed to decode PreparedTransaction protobuf")?;
            inspect_recurring_payasyougo(&prepared, prepared_transaction_bytes, party, app_party, amount)
        }
        OperationExpectation::RequestRecurringPrepaid {
            party,
            app_party,
            amount,
            limit,
            locked_amount,
            lock_days,
        } => {
            let prepared = PreparedTransaction::decode(prepared_transaction_bytes)
                .context("Failed to decode PreparedTransaction protobuf")?;
            let terms = PrepaidTerms { limit: limit.as_deref(), locked_amount: locked_amount.as_deref(), lock_days: *lock_days };
            inspect_recurring_prepaid(&prepared, prepared_transaction_bytes, party, app_party, amount, terms)
        }
        // USDCx bridge operations: strict, fail-closed inspection.
        OperationExpectation::UsdcxRequestAgreement { .. }
        | OperationExpectation::UsdcxMint { .. }
        | OperationExpectation::UsdcxBurn { .. }
        | OperationExpectation::UsdcxReclaimHolding { .. }
        | OperationExpectation::UsdcxUpdatePreApproval { .. }
        | OperationExpectation::UsdcxTerminateAgreement { .. } => {
            crate::usdcx_inspect::inspect(prepared_transaction_bytes, expectation)?
                .map(|i| i.result)
                .context("USDCx expectation without a USDCx inspector")
        }
    }?;
    Ok((result, would_refuse))
}

/// The operation's name in summaries and logs.
fn op_name(expectation: &OperationExpectation) -> String {
    match expectation {
    OperationExpectation::PayFee { fee_type, .. } => format!("PayFee({})", fee_type),
    OperationExpectation::ProposeDvp { .. } => "ProposeDvp".to_string(),
    OperationExpectation::AcceptDvp { .. } => "AcceptDvp".to_string(),
    OperationExpectation::Allocate { .. } => "Allocate".to_string(),
    OperationExpectation::CancelDvpProposal { .. } => "CancelDvpProposal".to_string(),
    OperationExpectation::RejectDvpProposal { .. } => "RejectDvpProposal".to_string(),
    OperationExpectation::TransferCc { amount, .. } => format!("TransferCc({})", amount),
    OperationExpectation::PrepayTraffic { amount, .. } => format!("PrepayTraffic({})", amount),
    OperationExpectation::RequestPreapproval { .. } => "RequestPreapproval".to_string(),
    OperationExpectation::RequestRecurringPrepaid { .. } => {
        "RequestRecurringPrepaid".to_string()
    }
    OperationExpectation::RequestRecurringPayasyougo { .. } => {
        "RequestRecurringPayasyougo".to_string()
    }
    OperationExpectation::RequestUserService { .. } => "RequestUserService".to_string(),
    OperationExpectation::TransferCip56 {
        amount,
        instrument_id,
        ..
    } => format!("TransferCip56({} {})", amount, instrument_id),
    OperationExpectation::AcceptCip56 { contract_id, .. } => {
        format!("AcceptCip56({})", short(contract_id, 16))
    }
    OperationExpectation::SplitCc { output_amounts, .. } => {
        format!("SplitCc({} outputs)", output_amounts.len())
    }
    OperationExpectation::ExecuteMulticall { op_count, .. } => {
        format!("ExecuteMulticall({} ops)", op_count)
    }
    OperationExpectation::AtomicDvpSettle { quote_id, ticket_id, .. } => {
        let mode = if ticket_id.is_empty() { "ticketless" } else { "ticketed" };
        format!("AtomicDvpSettle({}, {})", quote_id, mode)
    }
    OperationExpectation::IssueTickets { ticket_count, .. } => {
        format!("IssueTickets({} tickets)", ticket_count)
    }
    OperationExpectation::SplitHoldings { instrument_id, split_count, .. } => {
        format!("SplitHoldings({} {} splits)", split_count, instrument_id)
    }
    OperationExpectation::CreateAtomicDvpVenue { pair_name, .. } => {
        format!("CreateAtomicDvpVenue({})", pair_name)
    }
    OperationExpectation::UpdateVenueKey { .. } => "UpdateVenueKey".to_string(),
    OperationExpectation::RetireVenue { .. } => "RetireVenue".to_string(),
    OperationExpectation::CancelTickets { ticket_count, .. } => {
        format!("CancelTickets({} tickets)", ticket_count)
    }
    OperationExpectation::UsdcxRequestAgreement { pre_approval, .. } => {
        format!("UsdcxRequestAgreement(preApproval {})", pre_approval)
    }
    OperationExpectation::UsdcxMint { deposit_attestation_cid, .. } => {
        format!("UsdcxMint({})", short(deposit_attestation_cid, 16))
    }
    OperationExpectation::UsdcxBurn { amount, .. } => format!("UsdcxBurn({})", amount),
    OperationExpectation::UsdcxReclaimHolding { revoked_withdraw_attestation_cid, .. } => {
        format!("UsdcxReclaimHolding({})", short(revoked_withdraw_attestation_cid, 16))
    }
    OperationExpectation::UsdcxUpdatePreApproval { pre_approval, .. } => {
        format!("UsdcxUpdatePreApproval({})", pre_approval)
    }
    OperationExpectation::UsdcxTerminateAgreement { .. } => "UsdcxTerminateAgreement".to_string(),
    OperationExpectation::BatchPayCc { targets, .. } => format!("BatchPayCc({} targets)", targets.len()),
    }
}

/// The refusal of an operation whose fields no inspector checks ([`Coverage::Unverified`]).
fn unverified(prepared_transaction_bytes: &[u8], expectation: &OperationExpectation) -> InspectionResult {
    let op_name = op_name(expectation);
    debug!(
        "TX INSPECT [{}]: {} bytes, not verified: refused",
        op_name,
        prepared_transaction_bytes.len(),
    );
    refused(
        format!("{op_name} REJECTED: not verified"),
        format!("{} is not verified: no inspector checks its fields", expectation.name()),
    )
}

/// The prepared transaction an inspection reads.
pub(crate) fn decode_prepared(prepared_transaction_bytes: &[u8]) -> Result<PreparedTransaction> {
    PreparedTransaction::decode(prepared_transaction_bytes)
        .context("Failed to decode PreparedTransaction protobuf")
}

/// The error of an inspection given another operation's expectation.
fn wrong_expectation(operation: &str) -> anyhow::Error {
    anyhow::anyhow!("not a {operation} expectation")
}

/// Every module the inspectors name a template or interface by, for the package pass's check
/// that each belongs to a package the table knows.
#[cfg(test)]
pub(crate) fn named_modules() -> Vec<&'static str> {
    let mut modules: Vec<&'static str> = tree::named_templates()
        .into_iter()
        .map(|(module, _)| module)
        .collect();
    modules.extend([
        cc::AMULET_MODULE,
        cc::AMULET_RULES_MODULE,
        cc::TRANSFER_INSTRUCTION_MODULE,
        cip56::PREAPPROVAL_MODULE,
        cip56::FACTORY_MODULE,
        cip56::TRANSFER_RULE_MODULE,
        cip56::HOLDING_MODULE,
        cip56::CREDENTIAL_MODULE,
        cip56::RECEIPT_MODULE,
        cip56::FEATURED_APP_RIGHT_MODULE,
        cip56::OFFER_MODULE,
        cip56::AMULET_MODULE,
        cip56::INSTRUCTION_MODULE,
        dvp::ALLOCATION_FACTORY_MODULE,
        dvp::DVP_MODULE,
    ]);
    // The modules the inspectors name in place
    modules.extend([
        "Splice.Api.Token.TransferInstructionV1",
        "Utility.Settlement.App.V1.Service.User",
        "Utility.Settlement.App.V1.Model.Dvp",
        "RecurringPaymentRequest",
        "RecurringPaymentAppService",
        "Splice.ExternalPartyAmuletRules",
        "Splice.Amulet",
        "Splice.Wallet.TransferPreapproval",
        "Utility.Registry.App.V0.Model.TransferPreapproval",
        "Utility.Registry.App.V0.Service.AllocationFactory",
        "MultiCall",
    ]);
    modules
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use std::time::{Duration, Instant};

    // 3-byte chars: byte cuts at 8, 16 and 20 all land inside a character
    pub(super) const P: &str = "€€€€€€€€::1220aa";
    pub(super) const Q: &str = "₿₿₿₿₿₿₿₿::1220bb";
    pub(super) const CID: &str = "€€€€€€€€€€€€€€€€€€";
    // longer than the 16/20-character summary cuts
    pub(super) const P_LONG: &str = "€€€€€€€€::1220aa-extra-suffix";
    pub(super) const Q_LONG: &str = "₿₿₿₿₿₿₿₿::1220bb-extra-suffix";

    pub(super) fn run(p: &PreparedTransaction, exp: OperationExpectation) -> InspectionResult {
        inspect(&encode(p), &exp, false).expect("inspection must not error")
    }

    pub(super) fn root_exercise(choice: &str, acting: &[&str]) -> Exercise {
        exercise(choice, acting, vec![])
    }

    pub(super) fn single_exercise(ex: Exercise, act_as: &[&str]) -> PreparedTransaction {
        prepared(&["0"], vec![exercise_node("0", ex)], vec![], act_as)
    }

    #[test]
    fn recurring_summary_with_multibyte_parties() {
        let summary = recurring_summary("RequestRecurringPrepaid", P_LONG, Q_LONG, "5", "1 Create node");
        assert!(summary.contains("user €€€€€€€€::1220aa requests from app ₿₿₿₿₿₿₿₿::1220bb,"), "{summary}");
    }

    // These requests used to pass on their root alone; their facts decide now
    #[test]
    fn a_recurring_request_without_the_facts_asked_for_is_refused() {
        let c = create(
            ident("RecurringPaymentRequest", "RecurringPaymentRequest"),
            record(vec![("user", party(P_LONG)), ("app", party(Q_LONG)), ("amountPerDayUsd", numeric("5.0"))]),
            &[P_LONG],
        );
        let p = prepared(&["0"], vec![create_node("0", c)], vec![], &[P_LONG]);
        let payg = |amount: &str| OperationExpectation::RequestRecurringPayasyougo {
            party: P_LONG.into(),
            app_party: Q_LONG.into(),
            amount: amount.into(),
        };
        let r = run(&p, payg("5"));
        assert!(!r.accepted && r.summary.contains("its facts cannot be read"), "{r:?}");
        let r = run(&p, payg("6"));
        assert!(!r.accepted && r.summary.contains("not the 6 asked"), "{r:?}");

        let ex = root_exercise("RecurringPaymentAppService_LockFundsForRequest", &[P_LONG]);
        let prepaid = OperationExpectation::RequestRecurringPrepaid {
            party: P_LONG.into(),
            app_party: Q_LONG.into(),
            amount: "5".into(),
            limit: Some("30".into()),
            locked_amount: Some("10".into()),
            lock_days: Some(30),
        };
        let r = run(&single_exercise(ex, &[P_LONG]), prepaid);
        assert!(!r.accepted, "a root on another template is refused: {r:?}");
    }

    #[test]
    fn pay_fee_is_not_verified_and_refused() {
        let ex = root_exercise("TransferFactory_Transfer", &[P]);
        let r = run(
            &single_exercise(ex, &[P]),
            OperationExpectation::PayFee {
                sender_party: P.into(),
                fee_party: Q.into(),
                proposal_id: "prop".into(),
                fee_type: "dvp".into(),
            },
        );
        assert!(!r.accepted, "{r:?}");
        assert_eq!(r.summary, "PayFee(dvp) REJECTED: not verified");
        assert_eq!(r.rejection_reason.as_deref(), Some("PayFee is not verified: no inspector checks its fields"));
    }

    /// What each of these inspectors accepts is signed only with its own hash: a server hash
    /// that differs, or bytes no hash can be computed for, refuse it in every mode.
    #[test]
    fn what_these_inspectors_accept_is_signed_only_with_its_own_hash() {
        use crate::{RefusalKind, VerifySetting};
        use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
        let single = |node: Node| prepared(&["0"], vec![node], vec![seed(0, 1)], &[P]);
        let user_service = create(
            ident("Utility.Settlement.App.V1.Service.User", "UserServiceRequest"),
            record(vec![("user", party(P)), ("operator", party(Q))]),
            &[P],
        );
        let mut accept = exercise("TransferInstruction_Accept", &[P], ids(&["1"]));
        accept.contract_id = "00ab".into();
        as_transfer_instruction(&mut accept);
        let accept_cip56 = prepared(
            &["0"],
            vec![exercise_node("0", accept), exercise_node("1", root_exercise("TransferRule_Transfer", &[P]))],
            vec![seed(0, 1), seed(1, 2)],
            &[P],
        );
        let cases = [
            (single(create_node("0", user_service)), OperationExpectation::RequestUserService { party: P.into() }),
            (accept_cip56, OperationExpectation::AcceptCip56 { receiver_party: P.into(), contract_id: "00ab".into() }),
        ];
        let settings = [VerifySetting::Default, VerifySetting::Observe, VerifySetting::Enforce];
        let modes = [false, true].into_iter().flat_map(|strict_all| settings.map(|setting| mode(strict_all, setting)));
        for mode in modes {
            for (p, exp) in &cases {
                assert!(run(p, exp.clone()).accepted, "{exp:?}");
                let bytes = encode(p);
                let h = crate::hasher::try_compute_hash(&bytes, "V2").unwrap();
                let verify = |bytes: &[u8], server: [u8; 32]| {
                    crate::verify_and_hash_with(bytes, &BASE64.encode(server), "V2", exp, mode.clone(), false).unwrap()
                };
                let r = verify(&bytes, h);
                assert!(r.accepted && r.computed_hash == h, "{mode:?} {exp:?}: {r:?}");
                let mut unseeded = p.clone();
                unseeded.transaction.as_mut().unwrap().node_seeds.clear();
                for r in [verify(&bytes, [7u8; 32]), verify(&encode(&unseeded), h)] {
                    assert!(!r.accepted && r.computed_hash == [0u8; 32], "{mode:?} {exp:?}: {r:?}");
                    assert_eq!(r.refusal, Some(RefusalKind::Hash), "{mode:?} {exp:?}");
                }
            }
        }
    }

    #[test]
    fn a_user_service_request_with_a_node_beyond_its_create_is_refused() {
        let request = create(
            ident("Utility.Settlement.App.V1.Service.User", "UserServiceRequest"),
            record(vec![("user", party(P)), ("operator", party(Q))]),
            &[P],
        );
        let other = create(ident("M", "T"), record(vec![]), &[P]);
        let p = prepared(&["0"], vec![create_node("0", request), create_node("1", other)], vec![], &[P]);
        let r = run(&p, OperationExpectation::RequestUserService { party: P.into() });
        assert!(!r.accepted);
        assert_eq!(r.rejection_reason.as_deref(), Some("Expected 1 node, got 2"));
    }

    #[test]
    fn accept_cip56_with_multibyte_contract_id_does_not_panic() {
        let p = prepared(&[], vec![], vec![], &[P]);
        let r = run(
            &p,
            OperationExpectation::AcceptCip56 {
                receiver_party: P.into(),
                contract_id: CID.into(),
            },
        );
        assert!(!r.accepted);
        assert_eq!(r.rejection_reason.as_deref(), Some("Transaction has no root nodes"));
    }

    #[test]
    fn root_count_rejections() {
        let c = || create(ident("M", "T"), record(vec![]), &[P]);
        for roots in [vec![], vec!["0", "1"]] {
            let p = prepared(&roots, vec![create_node("0", c()), create_node("1", c())], vec![], &[P]);
            for exp in [
                OperationExpectation::RequestUserService { party: P.into() },
                OperationExpectation::RequestRecurringPayasyougo {
                    party: P.into(),
                    app_party: Q.into(),
                    amount: "1".into(),
                },
            ] {
                let r = run(&p, exp);
                assert!(!r.accepted);
                assert_eq!(
                    r.rejection_reason,
                    Some(format!("Expected 1 root node, got {}", roots.len()))
                );
            }
        }
    }

    /// `e` as an accept of a CC transfer instruction, through its interface.
    fn as_transfer_instruction(e: &mut Exercise) {
        e.template_id = Some(ident("Splice.AmuletTransferInstruction", "AmuletTransferInstruction"));
        e.interface_id = Some(ident("Splice.Api.Token.TransferInstructionV1", "TransferInstruction"));
    }

    #[test]
    fn accept_cip56_duplicate_children_are_scanned_once() {
        // root lists child "1" 10k times and "1" lists a missing "2" 10k times
        const C: usize = 10_000;
        let mut root = root_exercise("TransferInstruction_Accept", &["r"]);
        root.contract_id = "cid".into();
        as_transfer_instruction(&mut root);
        root.children = vec!["1".to_string(); C];
        let mut mid = root_exercise("Other", &["r"]);
        mid.children = vec!["2".to_string(); C];
        let p = prepared(&["0"], vec![exercise_node("0", root), exercise_node("1", mid)], vec![], &["r"]);
        let start = Instant::now();
        let r = run(
            &p,
            OperationExpectation::AcceptCip56 {
                receiver_party: "r".into(),
                contract_id: "cid".into(),
            },
        );
        assert!(start.elapsed() < Duration::from_secs(5), "took {:?}", start.elapsed());
        assert!(!r.accepted && r.summary.contains("its facts cannot be read"), "a malformed tree is refused: {r:?}");
    }

    #[test]
    fn accept_cip56_finds_transfer_rule_one_level_down() {
        let mut root = root_exercise("TransferInstruction_Accept", &["r"]);
        root.contract_id = "cid".into();
        as_transfer_instruction(&mut root);
        root.children = ids(&["1", "2"]);
        let p = prepared(
            &["0"],
            vec![
                exercise_node("0", root),
                exercise_node("1", root_exercise("Other", &["r"])),
                exercise_node("2", exercise("Other", &["r"], ids(&["3"]))),
                exercise_node("3", root_exercise("TransferRule_Transfer", &["r"])),
            ],
            vec![],
            &["r"],
        );
        let r = run(
            &p,
            OperationExpectation::AcceptCip56 {
                receiver_party: "r".into(),
                contract_id: "cid".into(),
            },
        );
        assert!(r.accepted, "{r:?}");
        assert!(!r.warnings.iter().any(|w| w.contains("TransferRule_Transfer")), "{:?}", r.warnings);
    }

    #[test]
    fn an_operation_no_inspector_checks_would_be_refused() {
        let exp = OperationExpectation::RetireVenue { lp_party: P.into(), venue_cid: "00".into() };
        let r = unverified(&[1, 2, 3], &exp);
        assert!(!r.accepted, "{r:?}");
        assert_eq!(r.rejection_reason.as_deref(), Some("RetireVenue is not verified: no inspector checks its fields"));
        assert!(r.summary.ends_with("REJECTED: not verified"), "{}", r.summary);
    }

    #[test]
    fn verbose_dump_skips_large_transactions() {
        let big = vec![0u8; VERBOSE_DUMP_MAX_BYTES + 1];
        assert_eq!(
            prepared_json_for_log(&big),
            format!("({} bytes, above the {} byte verbose limit; not dumped)", big.len(), VERBOSE_DUMP_MAX_BYTES)
        );
        let small = encode(&prepared(&["0"], vec![exercise_node("0", root_exercise("C", &[P]))], vec![seed(0, 7)], &[P]));
        let json = prepared_json_for_log(&small);
        assert!(json.contains("\"seed\": \"0707"), "{json}");
    }

    #[test]
    fn compaction_rewrites_byte_arrays_and_skips_other_shapes() {
        let mut v = serde_json::json!({
            "metadata": {"input_contracts": [{"event_blob": [1, 2, 3]}, [1, 2], 5, {"event_blob": "x"}]},
            "transaction": {"node_seeds": [{"seed": [255, 1]}, "y", {"seed": 3}]}
        });
        compact_event_blobs(&mut v);
        compact_seeds(&mut v);
        assert_eq!(
            v,
            serde_json::json!({
                "metadata": {"input_contracts": [{"event_blob": "base58:Ldp"}, [1, 2], 5, {"event_blob": "x"}]},
                "transaction": {"node_seeds": [{"seed": "ff01"}, "y", {"seed": 3}]}
            })
        );
    }
}
