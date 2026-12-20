//! Lock inspection: holdings locked through a LockService, and a lock's voting allocations
//! changed, resized or ended through its LockController.
//!
//! The structure refuses in every mode: the root choice on the contract the agent named, by
//! the agent alone, nothing below it but what the lock model does ([`LOCK`]), the one lock
//! controller it recreates, the one holding it unlocks, and exactly the fee payments the
//! agent asked for. Amounts, contexts, allocations, requests and the fees' receivers and
//! amounts are findings that observe first.

use super::cc::{
    chosen_record, cids_at, create_record, field, input_contract, is_template, list_at, numeric_at,
    optional_of, party_at, record_at, same_set, text_at, variant_of,
};
use super::tree::{
    CC_PREAPPROVAL, HOLDING, LOCK, LOCK_CONTROLLER, LOCK_SERVICE, Template, check_below,
    creates_below, exercises_below, single_root,
};
use super::*;
use crate::decimal::parse_exact;
use crate::facts::{FlowKind, extract_facts};
use crate::types::{LockAllocation, LockFee, LockRequest};

/// What a lock operation's root must be.
struct Root {
    op: &'static str,
    template: Template,
    choice: &'static str,
    /// The contract the agent names; empty when it names none.
    cid: String,
    consuming: bool,
    /// The lock controllers the operation creates.
    controllers: usize,
    /// The locked holdings it unlocks.
    unlocks: usize,
}

/// The fees an expectation names, and the coins it pays them from.
fn fees_of(expectation: &OperationExpectation) -> (&[LockFee], &[String]) {
    match expectation {
        OperationExpectation::LockHoldings {
            fees,
            fee_amulet_cids,
            ..
        }
        | OperationExpectation::ProcessLockUnlockRequests {
            fees,
            fee_amulet_cids,
            ..
        }
        | OperationExpectation::ResizeLock {
            fees,
            fee_amulet_cids,
            ..
        }
        | OperationExpectation::TerminateLock {
            fees,
            fee_amulet_cids,
            ..
        } => (fees, fee_amulet_cids),
        _ => (&[], &[]),
    }
}

fn root_of(expectation: &OperationExpectation) -> Option<Root> {
    use OperationExpectation as E;
    let root = |op, template, choice, cid: &String, consuming, controllers, unlocks| Root {
        op,
        template,
        choice,
        cid: cid.clone(),
        consuming,
        controllers,
        unlocks,
    };
    Some(match expectation {
        E::LockHoldings {
            lock_service_cid, ..
        } => root(
            "LockHoldings",
            LOCK_SERVICE,
            "LockHoldings",
            lock_service_cid,
            false,
            1,
            0,
        ),
        E::ProcessLockUnlockRequests {
            lock_controller_cid,
            ..
        } => root(
            "ProcessLockUnlockRequests",
            LOCK_CONTROLLER,
            "ProcessLockUnlockRequests",
            lock_controller_cid,
            true,
            1,
            0,
        ),
        E::ResizeLock {
            lock_controller_cid,
            ..
        } => root(
            "ResizeLock",
            LOCK_CONTROLLER,
            "ResizeLock",
            lock_controller_cid,
            true,
            1,
            1,
        ),
        E::TerminateLock {
            lock_controller_cid,
            ..
        } => root(
            "TerminateLock",
            LOCK_CONTROLLER,
            "Terminate",
            lock_controller_cid,
            true,
            0,
            1,
        ),
        _ => return None,
    })
}

/// LockHoldings, ProcessLockUnlockRequests, ResizeLock and TerminateLock.
pub(super) fn inspect_lock(
    prepared_transaction_bytes: &[u8],
    expectation: &OperationExpectation,
    observed: &mut Vec<String>,
) -> Result<InspectionResult> {
    let root = root_of(expectation).ok_or_else(|| wrong_expectation("lock"))?;
    let prepared = decode_prepared(prepared_transaction_bytes)?;
    let party = expectation.party();
    let ex = match lock_structure(&prepared, expectation, &root) {
        Ok(ex) => ex,
        Err(reason) => return Ok(refused(format!("{} REJECTED: {reason}", root.op), reason)),
    };
    let chosen = chosen_record(ex).map_err(anyhow::Error::msg)?;
    let mut found = Vec::new();
    match expectation {
        OperationExpectation::LockHoldings {
            amount,
            instrument_id,
            context,
            allocations,
            ..
        } => {
            found.extend(lock_holdings_findings(
                chosen,
                amount,
                instrument_id,
                context,
                allocations,
            ));
            found.extend(locked_holding_findings(
                &prepared,
                ex,
                party,
                amount,
                Some(context),
            ));
        }
        OperationExpectation::ProcessLockUnlockRequests { requests, .. } => {
            found.extend(requests_findings(chosen, requests));
        }
        OperationExpectation::ResizeLock {
            new_amount,
            requests,
            ..
        } => {
            match numeric_at(chosen, "newAmount") {
                Ok(n) if numeric_eq(n, new_amount) => {}
                Ok(n) => found.push(format!(
                    "the new lock amount {n} is not the requested {new_amount}"
                )),
                Err(e) => found.push(e),
            }
            found.extend(requests_findings(chosen, requests));
            found.extend(locked_holding_findings(
                &prepared, ex, party, new_amount, None,
            ));
        }
        _ => {}
    }
    found.extend(fee_findings(
        prepared_transaction_bytes,
        &prepared,
        chosen,
        party,
        expectation,
    ));
    observed.extend(found.into_iter().map(|f| format!("{}: {f}", root.op)));
    let summary = format!(
        "{} VERIFIED: {} on {} | {}",
        op_name(expectation),
        short(party, 8),
        short(&root.cid, 16),
        prepared
            .transaction
            .as_ref()
            .map(node_summary)
            .unwrap_or_default()
    );
    debug!("TX INSPECT: {}", summary);
    Ok(InspectionResult {
        accepted: true,
        summary,
        warnings: Vec::new(),
        rejection_reason: None,
    })
}

/// The structure of a lock transaction, refused in every mode; its root.
fn lock_structure<'a>(
    prepared: &'a PreparedTransaction,
    expectation: &OperationExpectation,
    root: &Root,
) -> Result<&'a Exercise, String> {
    let party = expectation.party();
    if root.cid.is_empty() {
        return Err(format!(
            "the expectation names no {} contract to exercise",
            root.template.1
        ));
    }
    let (ex, nodes) = single_root(prepared, party, root.template, root.choice)?;
    if ex.contract_id != root.cid {
        return Err(format!(
            "the root exercises {} {}, not the requested {}",
            root.template.1,
            short(&ex.contract_id, 16),
            short(&root.cid, 16)
        ));
    }
    if ex.consuming != root.consuming {
        return Err(format!(
            "{} is {}consuming",
            root.choice,
            if ex.consuming { "" } else { "not " }
        ));
    }
    if matches!(expectation, OperationExpectation::LockHoldings { .. }) {
        let owner = party_at(chosen_record(ex)?, "owner")?;
        if owner != party {
            return Err(format!("the lock owner {owner} is not {party}"));
        }
    }
    check_below(&ex.children, &nodes, &LOCK, "the lock")?;
    let controllers = creates_below(&ex.children, &nodes, LOCK_CONTROLLER)?.len();
    if controllers != root.controllers {
        return Err(format!(
            "the lock creates {controllers} lock controller(s), not {}",
            root.controllers
        ));
    }
    let unlocks = exercises_below(&ex.children, &nodes, "Holding_Unlock")?.len();
    if unlocks != root.unlocks {
        return Err(format!(
            "the lock unlocks {unlocks} holding(s), not {}",
            root.unlocks
        ));
    }
    // Exactly the fee payments the agent asked for: one preapproval send per fee, and no other
    let (fees, _) = fees_of(expectation);
    let mut sends = exercises_below(&ex.children, &nodes, "TransferPreapproval_SendV2")?;
    sends.extend(exercises_below(
        &ex.children,
        &nodes,
        "TransferPreapproval_Send",
    )?);
    if sends.len() != fees.len() {
        return Err(format!(
            "the lock makes {} fee payment(s); the agent asked for {}",
            sends.len(),
            fees.len()
        ));
    }
    for send in sends {
        if !is_template(
            send.template_id.as_ref(),
            CC_PREAPPROVAL.0,
            CC_PREAPPROVAL.1,
        ) {
            return Err("a fee payment is not a CC preapproval send".to_string());
        }
    }
    let ops = fee_operations(chosen_record(ex)?)?;
    if ops.iter().any(|op| op.0 != "FeePay_CC") {
        return Err("the lock pays fees other than CC through preapprovals".to_string());
    }
    let targets: usize = ops.iter().fold(0usize, |n, op| n.saturating_add(op.1));
    if targets != fees.len() {
        return Err(format!(
            "the lock's fee payment names {targets} target(s); the agent asked for {}",
            fees.len()
        ));
    }
    // The contracts the findings read: none of them listed twice among the input contracts
    if let Some(metadata) = prepared.metadata.as_ref() {
        input_contract(metadata, &ex.contract_id)?;
        for target in fee_targets(chosen_record(ex)?) {
            input_contract(metadata, target)?;
        }
    }
    Ok(ex)
}

/// The fee operations of a lock choice's `fees` argument: each one's constructor and number of
/// targets; none when it pays no fees.
fn fee_operations(chosen: &Record) -> Result<Vec<(&str, usize)>, String> {
    let Some(payment) = fee_payment(chosen)? else {
        return Ok(Vec::new());
    };
    list_at(payment, "operations")?
        .iter()
        .map(|op| {
            let (constructor, inner) = variant_of(op).ok_or("a fee operation is not a variant")?;
            let targets = match inner.and_then(as_record) {
                Some(r) if constructor == "FeePay_CC" => list_at(r, "targets")?.len(),
                Some(r) => list_at(r, "transferTargets")
                    .map(<[Value]>::len)
                    .unwrap_or(0),
                None => 0,
            };
            Ok((constructor, targets))
        })
        .collect()
}

/// The `fees` argument's payment, if any.
fn fee_payment(chosen: &Record) -> Result<Option<&Record>, String> {
    match get_record_field(chosen, "fees") {
        None => Ok(None),
        Some(v) => match optional_of(v) {
            Some(None) => Ok(None),
            Some(Some(inner)) => as_record(inner)
                .map(Some)
                .ok_or_else(|| "the fee payment is not a record".to_string()),
            None => Err("fees is not an optional".to_string()),
        },
    }
}

/// The lock's amount, instrument, context and starting allocations.
fn lock_holdings_findings(
    chosen: &Record,
    amount: &str,
    instrument_id: &str,
    context: &str,
    allocations: &[LockAllocation],
) -> Vec<String> {
    let mut found = Vec::new();
    match numeric_at(chosen, "amount") {
        Ok(a) if numeric_eq(a, amount) => {}
        Ok(a) => found.push(format!("the lock amount {a} is not the requested {amount}")),
        Err(e) => found.push(e),
    }
    match record_at(chosen, "instrumentId").and_then(|i| text_at(i, "id")) {
        Ok(id) if id == instrument_id => {}
        Ok(id) => found.push(format!(
            "the locked instrument {id} is not the requested {instrument_id}"
        )),
        Err(e) => found.push(e),
    }
    match text_at(chosen, "context") {
        Ok(c) if c == context => {}
        Ok(c) => found.push(format!(
            "the lock context {c:?} is not the requested {context:?}"
        )),
        Err(e) => found.push(e),
    }
    match allocations_of(chosen) {
        Ok(got) if same_allocations(&got, allocations) => {}
        Ok(_) => found.push("the lock's voting allocations are not the requested ones".to_string()),
        Err(e) => found.push(e),
    }
    match cids_at(chosen, "holdingCids") {
        Ok(cids) if !cids.is_empty() => {}
        Ok(_) => found.push("the lock names no holdings".to_string()),
        Err(e) => found.push(e),
    }
    found
}

fn allocations_of(chosen: &Record) -> Result<Vec<(&str, &str)>, String> {
    list_at(chosen, "allocations")?
        .iter()
        .map(|a| {
            let a = as_record(a).ok_or("an allocation is not a record")?;
            Ok((text_at(a, "context")?, numeric_at(a, "amount")?))
        })
        .collect()
}

fn same_allocations(got: &[(&str, &str)], want: &[LockAllocation]) -> bool {
    got.len() == want.len()
        && got
            .iter()
            .zip(want)
            .all(|((context, amount), w)| *context == w.context && numeric_eq(amount, &w.amount))
}

/// The requests of a ProcessLockUnlockRequests or ResizeLock, in order.
fn requests_findings(chosen: &Record, requests: &[LockRequest]) -> Vec<String> {
    let got: Result<Vec<(&str, &str, &str)>, String> =
        list_at(chosen, "requests").and_then(|list| {
            list.iter()
                .map(|r| {
                    let r = as_record(r).ok_or("a request is not a record")?;
                    let direction = match field(r, "direction")?.sum.as_ref() {
                        Some(Sum::Enum(e)) => e.constructor.as_str(),
                        _ => return Err("a request direction is not an enum".to_string()),
                    };
                    Ok((text_at(r, "context")?, numeric_at(r, "amount")?, direction))
                })
                .collect()
        });
    match got {
        Ok(got)
            if got.len() == requests.len()
                && got.iter().zip(requests).all(|((c, a, d), w)| {
                    *c == w.context && numeric_eq(a, &w.amount) && *d == w.direction
                }) =>
        {
            Vec::new()
        }
        Ok(_) => vec!["the lock's requests are not the requested ones".to_string()],
        Err(e) => vec![e],
    }
}

/// The one holding the operation locks: the party's, of `amount`, locked by the lock's
/// registry alone, under `context` when given.
fn locked_holding_findings(
    prepared: &PreparedTransaction,
    root: &Exercise,
    party: &str,
    amount: &str,
    context: Option<&str>,
) -> Vec<String> {
    let Some(tx) = prepared.transaction.as_ref() else {
        return vec!["the transaction is missing".to_string()];
    };
    let nodes = build_nodes_dict(tx);
    let holdings = match creates_below(&root.children, &nodes, HOLDING) {
        Ok(h) => h,
        Err(e) => return vec![e],
    };
    let locked: Vec<&Record> = holdings
        .iter()
        .filter_map(|c| create_record(c).ok())
        .filter(|r| {
            get_record_field(r, "lock")
                .and_then(optional_of)
                .flatten()
                .is_some()
        })
        .collect();
    let [holding] = locked.as_slice() else {
        return vec![format!(
            "the lock creates {} locked holding(s), not one",
            locked.len()
        )];
    };
    let mut found = Vec::new();
    match party_at(holding, "owner") {
        Ok(owner) if owner == party => {}
        Ok(owner) => found.push(format!("the locked holding is {owner}'s")),
        Err(e) => found.push(e),
    }
    match numeric_at(holding, "amount") {
        Ok(a) if numeric_eq(a, amount) => {}
        Ok(a) => found.push(format!(
            "the locked holding of {a} is not the requested {amount}"
        )),
        Err(e) => found.push(e),
    }
    let lock = get_record_field(holding, "lock")
        .and_then(optional_of)
        .flatten()
        .and_then(as_record);
    if let (Some(lock), Some(context)) = (lock, context) {
        match text_at(lock, "context") {
            Ok(c) if c == context => {}
            Ok(c) => found.push(format!(
                "the holding is locked under {c:?}, not {context:?}"
            )),
            Err(e) => found.push(e),
        }
    }
    // A root contract listed twice was refused with the structure
    let registry = prepared
        .metadata
        .as_ref()
        .and_then(|m| input_contract(m, &root.contract_id).ok().flatten())
        .and_then(|c| create_record(c).ok())
        .and_then(|r| party_at(r, "registry").ok());
    match (
        lock.and_then(|l| get_record_field(l, "lockers"))
            .and_then(party_set),
        registry,
    ) {
        (Some(lockers), Some(registry)) if lockers == [registry] => {}
        (Some(lockers), Some(registry)) => found.push(format!(
            "the holding is locked by {lockers:?}, not the registry {registry} alone"
        )),
        (_, None) => found.push("the lock's registry is not among the input contracts".to_string()),
        (None, _) => found.push("the holding's lockers are unreadable".to_string()),
    }
    found
}

/// The parties of a Daml `Set Party` value.
fn party_set(v: &Value) -> Option<Vec<&str>> {
    let map = as_record(v)
        .and_then(|r| get_record_field(r, "map"))
        .unwrap_or(v);
    match map.sum.as_ref()? {
        Sum::GenMap(m) => m
            .entries
            .iter()
            .map(|e| e.key.as_ref().and_then(get_party))
            .collect(),
        Sum::TextMap(m) => Some(m.entries.iter().map(|e| e.key.as_str()).collect()),
        Sum::List(l) => l.elements.iter().map(get_party).collect(),
        _ => None,
    }
}

/// The fees: paid from the coins the agent named, to exactly the receivers and amounts it
/// asked for, and nothing else leaving the party.
fn fee_findings(
    bytes: &[u8],
    prepared: &PreparedTransaction,
    chosen: &Record,
    party: &str,
    expectation: &OperationExpectation,
) -> Vec<String> {
    let (fees, coins) = fees_of(expectation);
    let mut found = Vec::new();
    if !coins.is_empty() {
        let named: Vec<&str> = coins.iter().map(String::as_str).collect();
        match fee_payment(chosen).and_then(|p| p.map(|p| cids_at(p, "inputAmulets")).transpose()) {
            Ok(Some(paid)) if same_set(&paid, &named) => {}
            Ok(_) => {
                found.push("the fees are paid from other coins than the agent named".to_string())
            }
            Err(e) => found.push(e),
        }
    }
    let facts = match extract_facts(bytes, party) {
        Ok(facts) => facts,
        Err(e) => return vec![format!("the transaction facts are unreadable: {e}")],
    };
    let mut wanted: Vec<(&str, Option<rust_decimal::Decimal>)> = fees
        .iter()
        .map(|f| (f.receiver.as_str(), parse_exact(&f.amount)))
        .collect();
    for flow in facts.outflows.iter().filter(|f| f.to != party) {
        let at = wanted.iter().position(|(to, amount)| {
            flow.kind == FlowKind::Holding && flow.to == *to && *amount == Some(flow.amount)
        });
        match at {
            Some(i) => {
                wanted.swap_remove(i);
            }
            None => found.push(format!(
                "an outflow of {} {} ({:?}) to {} is not a requested fee",
                flow.amount,
                flow.instrument_id,
                flow.kind,
                short(&flow.to, 16)
            )),
        }
    }
    for (to, amount) in wanted {
        let amount = amount.map_or_else(|| "an unreadable amount".to_string(), |a| a.to_string());
        found.push(format!(
            "the requested fee of {amount} to {} is not paid",
            short(to, 16)
        ));
    }
    if let Some(cid) = facts.unlisted_inputs.first() {
        found.push(format!(
            "the transaction consumes unlisted contract {}",
            short(cid, 16)
        ));
    }
    // A preapproval the fees go through is the receiver's (one listed twice was refused with
    // the structure)
    if let Some(m) = prepared.metadata.as_ref() {
        for target in fee_targets(chosen) {
            if let Some(p) = input_contract(m, target)
                .ok()
                .flatten()
                .and_then(|c| create_record(c).ok())
            {
                match party_at(p, "receiver") {
                    Ok(r) if fees.iter().any(|f| f.receiver == r) => {}
                    Ok(r) => found.push(format!(
                        "a fee goes through the preapproval of {}",
                        short(r, 16)
                    )),
                    Err(e) => found.push(e),
                }
            }
        }
    }
    found
}

/// The preapprovals a lock choice's CC fees go through.
fn fee_targets(chosen: &Record) -> Vec<&str> {
    let Ok(Some(payment)) = fee_payment(chosen) else {
        return Vec::new();
    };
    let Ok(ops) = list_at(payment, "operations") else {
        return Vec::new();
    };
    ops.iter()
        .filter_map(|op| {
            variant_of(op)
                .and_then(|(_, inner)| inner)
                .and_then(as_record)
        })
        .filter_map(|r| list_at(r, "targets").ok())
        .flatten()
        .filter_map(|t| {
            as_record(t)
                .and_then(|t| get_record_field(t, "preapprovalCid"))
                .and_then(get_contract_id)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::*;
    use crate::{HashCheck, RefusalKind, VerifySetting};
    use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
    use proto_v2::interactive::daml_transaction::node::VersionedNode;

    fn observe(
        p: &PreparedTransaction,
        e: &OperationExpectation,
    ) -> (InspectionResult, Vec<String>) {
        crate::inspector::inspect_observing(&encode(p), e, false).expect("inspection")
    }

    fn process_expectation() -> OperationExpectation {
        OperationExpectation::ProcessLockUnlockRequests {
            party: AGENT.into(),
            request_count: 1,
            lock_controller_cid: "00fc".into(),
            requests: lock_requests(),
            fees: vec![],
            fee_amulet_cids: vec![],
        }
    }

    fn resize_expectation() -> OperationExpectation {
        OperationExpectation::ResizeLock {
            party: AGENT.into(),
            new_amount: "12".into(),
            lock_controller_cid: "00fc".into(),
            requests: lock_requests(),
            fees: vec![],
            fee_amulet_cids: vec![],
        }
    }

    fn terminate_expectation() -> OperationExpectation {
        OperationExpectation::TerminateLock {
            party: AGENT.into(),
            lock_controller_cid: "00fc".into(),
            fees: vec![],
            fee_amulet_cids: vec![],
        }
    }

    fn all() -> Vec<(PreparedTransaction, OperationExpectation)> {
        vec![
            (lock_holdings_tx(), lock_holdings_expectation()),
            (process_requests_tx(), process_expectation()),
            (resize_lock_tx(), resize_expectation()),
            (terminate_lock_tx(), terminate_expectation()),
        ]
    }

    #[track_caller]
    fn assert_refused(p: &PreparedTransaction, e: &OperationExpectation, needle: &str) {
        let (r, _) = observe(p, e);
        assert!(
            !r.accepted,
            "accepted, expected a refusal containing {needle:?}"
        );
        let reason = r.rejection_reason.unwrap_or_default();
        assert!(
            reason.contains(needle),
            "{reason:?} does not contain {needle:?}"
        );
    }

    #[track_caller]
    fn assert_observed(p: &PreparedTransaction, e: &OperationExpectation, needle: &str) {
        let (r, observed) = observe(p, e);
        assert!(r.accepted, "{:?}", r.rejection_reason);
        assert!(
            observed.iter().any(|o| o.contains(needle)),
            "{observed:?} does not name {needle:?}"
        );
        // An observed finding refuses under enforce, as a field check
        let bytes = encode(p);
        let h = crate::hasher::try_compute_hash(&bytes, "V2").unwrap();
        let r = crate::verify_and_hash_with(
            &bytes,
            &BASE64.encode(h),
            "V2",
            e,
            mode(false, VerifySetting::Enforce),
            false,
        )
        .unwrap();
        assert_eq!(
            (r.accepted, r.refusal),
            (false, Some(RefusalKind::Field)),
            "{r:?}"
        );
    }

    fn node_mut<'a>(p: &'a mut PreparedTransaction, id: &str) -> &'a mut NodeType {
        let node = p
            .transaction
            .as_mut()
            .unwrap()
            .nodes
            .iter_mut()
            .find(|n| n.node_id == id)
            .unwrap();
        let Some(VersionedNode::V1(v1)) = node.versioned_node.as_mut() else {
            panic!("no node")
        };
        v1.node_type.as_mut().unwrap()
    }

    fn root_mut(p: &mut PreparedTransaction) -> &mut Exercise {
        match node_mut(p, "0") {
            NodeType::Exercise(e) => e,
            _ => panic!("the root is no exercise"),
        }
    }

    fn chosen_mut(p: &mut PreparedTransaction) -> &mut Record {
        match root_mut(p)
            .chosen_value
            .as_mut()
            .and_then(|v| v.sum.as_mut())
        {
            Some(Sum::Record(r)) => r,
            _ => panic!("no argument"),
        }
    }

    fn set(r: &mut Record, label: &str, value: Value) {
        r.fields
            .iter_mut()
            .find(|f| f.label == label)
            .unwrap()
            .value = Some(value);
    }

    fn mutated(
        p: &PreparedTransaction,
        f: impl FnOnce(&mut PreparedTransaction),
    ) -> PreparedTransaction {
        let mut p = p.clone();
        f(&mut p);
        p
    }

    /// `p` with `node` added below its root.
    fn with_below_root(p: &PreparedTransaction, node: Node) -> PreparedTransaction {
        mutated(p, |p| {
            root_mut(p).children.push(node.node_id.clone());
            p.transaction.as_mut().unwrap().nodes.push(node);
        })
    }

    #[test]
    fn the_lock_operations_the_lock_model_runs_inspect_clean_and_sign_their_own_hash() {
        for (p, e) in all() {
            let (r, observed) = observe(&p, &e);
            assert!(
                r.accepted && r.warnings.is_empty(),
                "{}: {:?} {:?}",
                e.name(),
                r.rejection_reason,
                r.warnings
            );
            assert!(observed.is_empty(), "{}: {observed:?}", e.name());
            assert!(r.summary.contains(" VERIFIED: "), "{}", r.summary);
            let bytes = encode(&p);
            let h = crate::hasher::try_compute_hash(&bytes, "V2").unwrap();
            for strict_all in [false, true] {
                let v = crate::verify_and_hash_with(
                    &bytes,
                    &BASE64.encode(h),
                    "V2",
                    &e,
                    mode(strict_all, VerifySetting::Enforce),
                    false,
                )
                .unwrap();
                assert!(
                    v.accepted && v.hash_check == HashCheck::Match,
                    "{}: {:?}",
                    e.name(),
                    v.rejection_reason
                );
            }
        }
    }

    #[test]
    fn a_lock_refuses_another_root() {
        for (p, e) in all() {
            let name = e.name();
            let mut other_cid = e.clone();
            let mut no_cid = e.clone();
            match (&mut other_cid, &mut no_cid) {
                (
                    OperationExpectation::LockHoldings {
                        lock_service_cid: a,
                        ..
                    },
                    OperationExpectation::LockHoldings {
                        lock_service_cid: b,
                        ..
                    },
                ) => {
                    *a = "00ff".into();
                    b.clear();
                }
                (
                    OperationExpectation::ProcessLockUnlockRequests {
                        lock_controller_cid: a,
                        ..
                    }
                    | OperationExpectation::ResizeLock {
                        lock_controller_cid: a,
                        ..
                    }
                    | OperationExpectation::TerminateLock {
                        lock_controller_cid: a,
                        ..
                    },
                    OperationExpectation::ProcessLockUnlockRequests {
                        lock_controller_cid: b,
                        ..
                    }
                    | OperationExpectation::ResizeLock {
                        lock_controller_cid: b,
                        ..
                    }
                    | OperationExpectation::TerminateLock {
                        lock_controller_cid: b,
                        ..
                    },
                ) => {
                    *a = "00ff".into();
                    b.clear();
                }
                _ => unreachable!(),
            }
            assert_refused(&p, &other_cid, "not the requested 00ff");
            assert_refused(&p, &no_cid, "names no");
            assert_refused(
                &mutated(&p, |p| root_mut(p).choice_id = "Archive".into()),
                &e,
                "the root is Archive",
            );
            assert_refused(
                &mutated(&p, |p| {
                    root_mut(p).template_id = Some(ident("Lock", "Lookalike"))
                }),
                &e,
                "the root is",
            );
            assert_refused(
                &mutated(&p, |p| root_mut(p).consuming ^= true),
                &e,
                "consuming",
            );
            assert_refused(
                &mutated(&p, |p| root_mut(p).acting_parties = vec![OTHER.into()]),
                &e,
                "is exercised by",
            );
            assert_refused(
                &mutated(&p, |p| {
                    p.metadata
                        .as_mut()
                        .unwrap()
                        .submitter_info
                        .as_mut()
                        .unwrap()
                        .act_as
                        .push(OTHER.into())
                }),
                &e,
                "act_as",
            );
            // Another operation's lock transaction
            for (q, f) in all() {
                if f.name() != name {
                    let (r, _) = observe(&q, &e);
                    assert!(!r.accepted, "{name} accepts {}", f.name());
                }
            }
        }
        let p = mutated(&lock_holdings_tx(), |p| {
            set(chosen_mut(p), "owner", party(OTHER))
        });
        assert_refused(&p, &lock_holdings_expectation(), "the lock owner");
    }

    #[test]
    fn a_lock_refuses_nodes_the_lock_model_does_not_make() {
        let holding = ("Utility.Registry.Holding.V0.Holding", "Holding");
        for (p, e) in all() {
            let transfer = exercise_node(
                "90",
                exercise_on(holding, "Holding_Transfer", "00b9", &[AGENT], &[]),
            );
            assert_refused(
                &with_below_root(&p, transfer),
                &e,
                "unexpected Holding_Transfer",
            );
            let lookalike = create_node(
                "91",
                create_of(("Foo", "Bar"), "0091", record(vec![]), &[AGENT]),
            );
            assert_refused(
                &with_below_root(&p, lookalike),
                &e,
                "unexpected Create of Foo.Bar",
            );
            let archive = exercise_node(
                "92",
                exercise_on(
                    ("Splice.Amulet", "FeaturedAppRight"),
                    "Archive",
                    "0092",
                    &[AGENT],
                    &[],
                ),
            );
            assert_refused(&with_below_root(&p, archive), &e, "unexpected Archive");
            let controller = create_node(
                "93",
                create_of(("Lock", "LockController"), "0093", record(vec![]), &[AGENT]),
            );
            assert_refused(
                &with_below_root(&p, controller),
                &e,
                "lock controller(s), not",
            );
            let unlock = exercise_node(
                "94",
                exercise_on(holding, "Holding_Unlock", "0094", &[REGISTRY], &[]),
            );
            assert_refused(&with_below_root(&p, unlock), &e, "unlocks");
        }
        // Without the lock controller it recreates, or the holding it unlocks
        let p = mutated(&lock_holdings_tx(), |p| {
            root_mut(p).children.retain(|c| c != "5")
        });
        let p = mutated(&p, |p| {
            p.transaction
                .as_mut()
                .unwrap()
                .nodes
                .retain(|n| n.node_id != "5")
        });
        assert_refused(
            &p,
            &lock_holdings_expectation(),
            "creates 0 lock controller(s), not 1",
        );
        let p = mutated(&terminate_lock_tx(), |p| {
            root_mut(p).children.clear();
            p.transaction
                .as_mut()
                .unwrap()
                .nodes
                .retain(|n| n.node_id == "0");
        });
        assert_refused(&p, &terminate_expectation(), "unlocks 0 holding(s), not 1");
    }

    /// [`lock_holdings_tx`] paying a fee of `amount` to `receiver` through preapproval `0085`
    /// from coin `0081`, and its expectation of one fee of 1 to [`OTHER`].
    fn with_fee(receiver: &str, amount: &str) -> (PreparedTransaction, OperationExpectation) {
        let dso = "dso::1220d4";
        let amulet = |cid: &str, owner: &str, amount: &str| {
            create_of(
                ("Splice.Amulet", "Amulet"),
                cid,
                record(vec![
                    ("dso", party(dso)),
                    ("owner", party(owner)),
                    ("amount", record(vec![("initialAmount", numeric(amount))])),
                ]),
                &[dso, owner],
            )
        };
        let fees = optional(Some(record(vec![
            ("inputAmulets", list(vec![contract_id("0081")])),
            ("inputHoldings", list(vec![])),
            (
                "operations",
                list(vec![variant(
                    "FeePay_CC",
                    record(vec![(
                        "targets",
                        list(vec![record(vec![
                            ("preapprovalCid", contract_id("0085")),
                            ("amount", numeric(amount)),
                        ])]),
                    )]),
                )]),
            ),
        ])));
        let mut p = mutated(&lock_holdings_tx(), |p| {
            set(chosen_mut(p), "fees", fees);
            root_mut(p).children.push("6".into());
        });
        let tx = p.transaction.as_mut().unwrap();
        let send = exercise_on(
            ("Splice.AmuletRules", "TransferPreapproval"),
            "TransferPreapproval_Send",
            "0085",
            &[AGENT],
            &["7", "8", "9"],
        );
        tx.nodes.extend([
            exercise_node("6", send),
            exercise_node(
                "7",
                exercise_on(
                    ("Splice.Amulet", "Amulet"),
                    "Archive",
                    "0081",
                    &[AGENT, dso],
                    &[],
                ),
            ),
            create_node("8", amulet("0088", receiver, amount)),
            create_node("9", amulet("0089", AGENT, "4.0000000000")),
        ]);
        tx.node_seeds
            .extend([seed(6, 7), seed(7, 8), seed(8, 9), seed(9, 10)]);
        let preapproval = create_of(
            ("Splice.AmuletRules", "TransferPreapproval"),
            "0085",
            record(vec![("receiver", party(receiver)), ("dso", party(dso))]),
            &[receiver, dso],
        );
        let p = with_input_contract(
            with_input_contract(p, preapproval),
            amulet("0081", AGENT, "5.0000000000"),
        );
        let mut e = lock_holdings_expectation();
        if let OperationExpectation::LockHoldings {
            fees,
            fee_amulet_cids,
            ..
        } = &mut e
        {
            *fees = vec![LockFee {
                receiver: OTHER.into(),
                amount: "1".into(),
            }];
            *fee_amulet_cids = vec!["0081".into()];
        }
        (p, e)
    }

    #[test]
    fn a_lock_pays_exactly_the_requested_fees() {
        let (p, e) = with_fee(OTHER, "1.0000000000");
        let (r, observed) = observe(&p, &e);
        assert!(
            r.accepted && observed.is_empty(),
            "{:?} {observed:?}",
            r.rejection_reason
        );
        // A fee the agent did not ask for, or no fee it asked for
        assert_refused(
            &p,
            &lock_holdings_expectation(),
            "makes 1 fee payment(s); the agent asked for 0",
        );
        assert_refused(
            &lock_holdings_tx(),
            &e,
            "makes 0 fee payment(s); the agent asked for 1",
        );
        // Fees of another kind
        let cip56 = mutated(&p, |p| {
            let fees = chosen_mut(p)
                .fields
                .iter_mut()
                .find(|f| f.label == "fees")
                .unwrap();
            let text = format!("{:?}", fees.value);
            assert!(text.contains("FeePay_CC"));
            let Some(Sum::Optional(o)) = fees.value.as_mut().and_then(|v| v.sum.as_mut()) else {
                panic!("no fees")
            };
            let Some(Sum::Record(r)) = o.value.as_mut().and_then(|v| v.sum.as_mut()) else {
                panic!("no payment")
            };
            let ops = r
                .fields
                .iter_mut()
                .find(|f| f.label == "operations")
                .unwrap();
            let Some(Sum::List(l)) = ops.value.as_mut().and_then(|v| v.sum.as_mut()) else {
                panic!("no operations")
            };
            let Some(Sum::Variant(v)) = l.elements[0].sum.as_mut() else {
                panic!("no variant")
            };
            v.constructor = "FeePay_CIP56".into();
        });
        assert_refused(&cip56, &e, "fees other than CC");
        // The fee's receiver and amount observe first
        let (p, _) = with_fee(REGISTRY, "1.0000000000");
        assert_observed(&p, &e, "is not a requested fee");
        let (p, _) = with_fee(OTHER, "1.5000000000");
        assert_observed(&p, &e, "is not a requested fee");
        let mut other_coins = e.clone();
        if let OperationExpectation::LockHoldings {
            fee_amulet_cids, ..
        } = &mut other_coins
        {
            *fee_amulet_cids = vec!["0082".into()];
        }
        let (p, _) = with_fee(OTHER, "1.0000000000");
        assert_observed(&p, &other_coins, "other coins");
    }

    #[test]
    fn a_lock_observes_another_amount_context_allocation_or_request_first() {
        let p = lock_holdings_tx();
        let e = lock_holdings_expectation();
        let with = |f: &dyn Fn(&mut OperationExpectation)| {
            let mut e = e.clone();
            f(&mut e);
            e
        };
        let lock = |f: fn(&mut String, &mut String, &mut String, &mut Vec<LockAllocation>)| {
            with(&move |e| {
                if let OperationExpectation::LockHoldings {
                    amount,
                    instrument_id,
                    context,
                    allocations,
                    ..
                } = e
                {
                    f(amount, instrument_id, context, allocations);
                }
            })
        };
        assert_observed(&p, &lock(|a, _, _, _| *a = "11".into()), "the lock amount");
        assert_observed(
            &p,
            &lock(|_, i, _, _| *i = "OTHER".into()),
            "the locked instrument",
        );
        assert_observed(
            &p,
            &lock(|_, _, c, _| *c = "ctx-2".into()),
            "the lock context",
        );
        assert_observed(
            &p,
            &lock(|_, _, _, al| al[0].amount = "5".into()),
            "voting allocations",
        );
        let lockers = mutated(&p, |p| {
            let NodeType::Create(c) = node_mut(p, "3") else {
                panic!("no holding")
            };
            *c = holding_of("00b3", "10.0000000000", Some("ctx"));
            let Some(Sum::Record(r)) = c.argument.as_mut().and_then(|v| v.sum.as_mut()) else {
                panic!("no record")
            };
            let lock = r.fields.iter_mut().find(|f| f.label == "lock").unwrap();
            let Some(Sum::Optional(o)) = lock.value.as_mut().and_then(|v| v.sum.as_mut()) else {
                panic!("no lock")
            };
            let Some(Sum::Record(l)) = o.value.as_mut().and_then(|v| v.sum.as_mut()) else {
                panic!("no lock record")
            };
            l.fields[0].value = Some(crate::test_support::party_set(&[REGISTRY, OTHER]));
        });
        assert_observed(&lockers, &e, "not the registry");
        let process = process_expectation();
        let mut other_request = process.clone();
        if let OperationExpectation::ProcessLockUnlockRequests { requests, .. } = &mut other_request
        {
            requests[0].direction = "VoteUnlock".into();
        }
        assert_observed(&process_requests_tx(), &other_request, "requests are not");
        let mut other_size = resize_expectation();
        if let OperationExpectation::ResizeLock { new_amount, .. } = &mut other_size {
            *new_amount = "13".into();
        }
        assert_observed(
            &resize_lock_tx(),
            &other_size,
            "new lock amount 12.0000000000 is not the requested 13",
        );
    }
}
