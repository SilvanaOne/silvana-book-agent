//! CIP-56 inspection: token transfers and transfer preapprovals.

use super::cc::{
    amulet_terms, cc_transfer_structure, check_cc_transfer_node, check_window, child_exercises, chosen_record,
    cids_at, completed, context_keys, create_record, descendants, exercise_name, field, input_contract, is_template,
    list_at, numeric_at, only_acting, only_submitter, optional_of, party_at, record_at, resolve_dso, same_set,
    same_value, single_root_exercise, template_name, text_at, timestamp_at, tx_parts, variant_of, CcLeg,
};
use super::tree::{
    check_below, creates_below, exercises_below, Template, AMULET, AMULET_TRANSFER_INSTRUCTION, CC_SELF_TRANSFER,
    CC_TRANSFER_OFFER, EXTERNAL_AMULET_RULES, HOLDING, LOCKED_AMULET, REGISTRY_SELF_TRANSFER, REGISTRY_TRANSFER,
    REGISTRY_TRANSFER_OFFER, TRANSFER_FACTORY, TRANSFER_OFFER,
};
use super::*;

pub(super) const PREAPPROVAL_MODULE: &str = "Utility.Registry.App.V0.Model.TransferPreapproval";
pub(super) const FACTORY_MODULE: &str = "Utility.Registry.App.V0.Service.AllocationFactory";
pub(super) const TRANSFER_RULE_MODULE: &str = "Utility.Registry.V0.Rule.Transfer";
pub(super) const HOLDING_MODULE: &str = "Utility.Registry.Holding.V0.Holding";
pub(super) const CREDENTIAL_MODULE: &str = "Utility.Credential.V0.Credential";
pub(super) const RECEIPT_MODULE: &str = "Utility.Registry.V0.Holding.Transfer";
pub(super) const FEATURED_APP_RIGHT_MODULE: &str = "Splice.Api.FeaturedAppRightV1";
pub(super) const OFFER_MODULE: &str = "Utility.Registry.App.V0.Model.Transfer";
pub(super) const AMULET_MODULE: &str = "Splice.Amulet";
pub(super) const INSTRUCTION_MODULE: &str = "Splice.AmuletTransferInstruction";

/// The longest `executeBefore` window of an Amulet transfer on the CIP-56 path: the
/// builder's 7 days, and a minute.
const AMULET_WINDOW_MICROS: i64 = (7 * 86_400 + 60) * 1_000_000;

/// RequestPreapproval: the agent asks for a transfer preapproval.
pub(super) fn inspect_request_preapproval(
    prepared_transaction_bytes: &[u8],
    expectation: &OperationExpectation,
    observed: &mut Vec<String>,
) -> Result<InspectionResult> {
    let OperationExpectation::RequestPreapproval { party, operator, instrument_admin } = expectation else {
        return Err(wrong_expectation("RequestPreapproval"));
    };
    let prepared = decode_prepared(prepared_transaction_bytes)?;
    check_request_preapproval(&prepared, party, operator.as_deref(), instrument_admin.as_deref(), observed)
}

/// TransferCip56: a registry token transfer, or a self-transfer that merges holdings.
pub(super) fn inspect_transfer_cip56(
    prepared_transaction_bytes: &[u8],
    expectation: &OperationExpectation,
    observed: &mut Vec<String>,
) -> Result<InspectionResult> {
    let OperationExpectation::TransferCip56 {
        sender_party,
        receiver_party,
        instrument_id,
        instrument_admin,
        amount,
        command_id,
        input_holding_cids,
    } = expectation
    else {
        return Err(wrong_expectation("TransferCip56"));
    };
    let prepared = decode_prepared(prepared_transaction_bytes)?;
    if let Err(reason) = transfer_cip56_structure(&prepared, sender_party, receiver_party, instrument_id) {
        return Ok(refused(format!("TransferCip56 REJECTED: {reason}"), reason));
    }
    let expected = Cip56Transfer {
        sender: sender_party,
        receiver: receiver_party,
        instrument_id,
        instrument_admin,
        amount,
        command_id: command_id.as_deref(),
        inputs: input_holding_cids.iter().map(String::as_str).collect(),
    };
    let checked = if expected.instrument_id == "Amulet" {
        check_amulet_cip56(&prepared, &expected)
    } else {
        check_transfer_cip56(&prepared, &expected)
    };
    let summary = match checked {
        Ok(()) => format!(
            "TransferCip56 VERIFIED: {} {} {} → {}",
            amount,
            instrument_id,
            short(sender_party, 8),
            short(receiver_party, 8)
        ),
        Err(reason) => {
            let summary = format!("TransferCip56 check failed: {reason}");
            observed.push(reason);
            summary
        }
    };
    debug!("TX INSPECT: {}", summary);
    Ok(InspectionResult { accepted: true, summary, warnings: vec![], rejection_reason: None })
}

// ============================================================================
// TransferCip56 inspection
// ============================================================================

struct Cip56Transfer<'a> {
    sender: &'a str,
    receiver: &'a str,
    instrument_id: &'a str,
    instrument_admin: &'a str,
    amount: &'a str,
    command_id: Option<&'a str>,
    /// Empty when the server selects the inputs.
    inputs: Vec<&'a str>,
}

/// The structure of a token transfer by `sender`, refused in every mode: one
/// `TransferFactory_Transfer` through the TransferFactory interface by `sender` alone. Its
/// branch comes from the transfer the transaction itself records, which is what the choice
/// branches on, never from the request: a transfer to the agent, its one acting party, is a
/// self-transfer, any other a transfer to another party, and a request of the other kind is
/// refused.
///
/// - Amulet, on ExternalPartyAmuletRules: a self-transfer only merges or splits the sender's
///   coins ([`CC_SELF_TRANSFER`]) and completes naming the coins it creates for the sender.
///   To another party, a CC transfer through the receiver's preapproval, or, with no
///   preapproval send, an offer of one transfer instruction and one locked amulet
///   ([`CC_TRANSFER_OFFER`]).
/// - A registry token: to another party, on the receiver's registry preapproval completed by
///   one direct transfer ([`REGISTRY_TRANSFER`]), or on the registry's allocation factory an
///   offer of one internal transfer and one transfer offer ([`REGISTRY_TRANSFER_OFFER`]); a
///   self-transfer, on the allocation factory with at most one internal transfer
///   ([`REGISTRY_SELF_TRANSFER`]), completes naming the holdings it creates for the sender.
///
/// A self-transfer or an offer consumes no contract it creates: a coin created and archived
/// again in the same transaction is burned, as other branches of the same choice do.
fn transfer_cip56_structure(
    prepared: &PreparedTransaction,
    sender: &str,
    receiver: &str,
    instrument_id: &str,
) -> Result<(), String> {
    let (tx, _, submitter) = tx_parts(prepared)?;
    only_submitter(submitter, sender)?;
    let nodes = build_nodes_dict(tx);
    let root = single_root_exercise(tx, &nodes)?;
    if root.choice_id != "TransferFactory_Transfer" {
        return Err(format!("the transfer is {}", exercise_name(root)));
    }
    if !is_template(root.interface_id.as_ref(), TRANSFER_FACTORY.0, TRANSFER_FACTORY.1) {
        return Err("the transfer is not exercised on the TransferFactory interface".to_string());
    }
    only_acting(root, sender)?;
    let to_self = transfers_to(root, sender)?;
    if to_self != (receiver == sender) {
        return Err(if to_self {
            format!("the transfer is to its own sender, not to the requested receiver {receiver}")
        } else {
            "the transfer is to another party, not to the sender itself as requested".to_string()
        });
    }
    let factory = root.template_id.as_ref();
    if instrument_id == "Amulet" {
        let (module, entity) = EXTERNAL_AMULET_RULES;
        if !is_template(factory, module, entity) {
            return Err(format!("the transfer is {}, not TransferFactory_Transfer on {module}.{entity}", exercise_name(root)));
        }
        if to_self {
            check_below(&root.children, &nodes, &CC_SELF_TRANSFER, "the self-transfer")?;
            return received_by_sender(root, &nodes, sender, AMULET);
        }
        if preapproval_sends(root, &nodes)? == 0 {
            return cc_offer_structure(root, &nodes);
        }
        return cc_transfer_structure(root, &nodes, sender);
    }
    let count = |choice: &str| child_exercises(root, &nodes).filter(|x| x.choice_id == choice).count();
    if is_template(factory, PREAPPROVAL_MODULE, "TransferPreapproval") {
        if to_self {
            return Err("a transfer to its own sender runs on a preapproval, not on the allocation factory".to_string());
        }
        let directs = count("TransferRule_DirectTransfer");
        if directs != 1 {
            return Err(format!("expected 1 TransferRule_DirectTransfer under the transfer, got {directs}"));
        }
        return check_below(&root.children, &nodes, &REGISTRY_TRANSFER, "the transfer");
    }
    if !is_template(factory, FACTORY_MODULE, "AllocationFactory") {
        return Err(format!("the transfer factory is {}", template_name(factory)));
    }
    let internals = count("AllocationFactory_TransferInternal");
    if to_self {
        if internals > 1 {
            return Err(format!("expected at most 1 internal transfer under the transfer, got {internals}"));
        }
        check_below(&root.children, &nodes, &REGISTRY_SELF_TRANSFER, "the self-transfer")?;
        return received_by_sender(root, &nodes, sender, HOLDING);
    }
    if internals != 1 {
        return Err(format!("expected 1 internal transfer under the transfer offer, got {internals}"));
    }
    let offers = creates_below(&root.children, &nodes, TRANSFER_OFFER)?.len();
    if offers != 1 {
        return Err(format!("the transfer offer creates {offers} transfer offers, not 1"));
    }
    check_below(&root.children, &nodes, &REGISTRY_TRANSFER_OFFER, "the transfer offer")
}

/// Whether the transfer `root` records goes to `party`, its acting party: the test the choice
/// itself makes to take its self-transfer branch.
fn transfers_to(root: &Exercise, party: &str) -> Result<bool, String> {
    Ok(party_at(record_at(chosen_record(root)?, "transfer")?, "receiver")? == party)
}

/// The CC preapproval sends anywhere below `root`.
fn preapproval_sends(root: &Exercise, nodes: &NodesDict<'_>) -> Result<usize, String> {
    let v2 = exercises_below(&root.children, nodes, "TransferPreapproval_SendV2")?.len();
    let v1 = exercises_below(&root.children, nodes, "TransferPreapproval_Send")?.len();
    Ok(v2.saturating_add(v1))
}

/// A CC transfer offered to a receiver without a preapproval: one locked amulet and one
/// transfer instruction created, with nothing below the root but [`CC_TRANSFER_OFFER`].
fn cc_offer_structure(root: &Exercise, nodes: &NodesDict<'_>) -> Result<(), String> {
    for (template, what) in [(AMULET_TRANSFER_INSTRUCTION, "transfer instructions"), (LOCKED_AMULET, "locked amulets")] {
        let n = creates_below(&root.children, nodes, template)?.len();
        if n != 1 {
            return Err(format!("the transfer offer creates {n} {what}, not 1"));
        }
    }
    check_below(&root.children, nodes, &CC_TRANSFER_OFFER, "the transfer offer")
}

/// A self-transfer's result is completed and names at least one received holding, each a
/// `template` contract the transaction creates for the sender.
fn received_by_sender(root: &Exercise, nodes: &NodesDict<'_>, sender: &str, template: Template) -> Result<(), String> {
    let received = completed_holdings(root)?;
    if received.is_empty() {
        return Err("the self-transfer's result names no holding received".to_string());
    }
    let created = creates_below(&root.children, nodes, template)?;
    for cid in received {
        let holding = created
            .iter()
            .find(|c| c.contract_id == cid)
            .ok_or_else(|| format!("the self-transfer's result names {}, which it does not create", short(cid, 16)))?;
        let owner = party_at(create_record(holding)?, "owner")?;
        if owner != sender {
            return Err(format!("the self-transfer's result names a holding of {owner}, not the sender's"));
        }
    }
    Ok(())
}

/// The submission's command id is the requested one, when one is requested.
fn command_id_is(actual: &str, requested: Option<&str>) -> Result<(), String> {
    match requested {
        Some(id) if actual != id => Err(format!("command id {actual} is not the requested {id}")),
        _ => Ok(()),
    }
}

/// An Amulet transfer on the CIP-56 path: the CC transfer check, with the instrument
/// admin as the DSO.
fn check_amulet_cip56(prepared: &PreparedTransaction, e: &Cip56Transfer<'_>) -> Result<(), String> {
    let (tx, metadata, submitter) = tx_parts(prepared)?;
    only_submitter(submitter, e.sender)?;
    command_id_is(&submitter.command_id, e.command_id)?;
    let nodes = build_nodes_dict(tx);
    let root = single_root_exercise(tx, &nodes)?;
    let chosen = chosen_record(root)?;
    let transfer = record_at(chosen, "transfer")?;
    let coins = cids_at(transfer, "inputHoldingCids")?;
    if !e.inputs.is_empty() && !same_set(&coins, &e.inputs) {
        return Err("the transfer spends other coins than requested".to_string());
    }
    let admins = [
        ("expectedAdmin", party_at(chosen, "expectedAdmin")?),
        ("the instrument admin", party_at(record_at(transfer, "instrumentId")?, "admin")?),
    ];
    let dso = resolve_dso(Some(e.instrument_admin), &admins, metadata, &coins, e.sender)?;
    if preapproval_sends(root, &nodes)? == 0 {
        let transfer = unsent_transfer_terms(chosen, e, &coins, &dso)?;
        return if e.receiver == e.sender {
            check_amulet_self(root, &nodes, e, &coins, &dso)
        } else {
            check_amulet_offer(root, &nodes, e, transfer, &coins, &dso)
        };
    }
    let leg = CcLeg {
        sender: e.sender,
        receiver: Some(e.receiver),
        amount: e.amount,
        window_micros: AMULET_WINDOW_MICROS,
    };
    check_cc_transfer_node(root, &nodes, metadata, &leg, &dso).map(|_| ())
}

/// The context entries of a CC transfer that sends nothing through a preapproval (an offer,
/// or a transfer to oneself): no preapproval and no featured app, as such a transfer is never
/// featured.
const UNSENT_CONTEXT_KEYS: [&str; 3] = ["amulet-rules", "open-round", "external-party-config-state"];

/// The transfer record of a CC transfer that sends nothing through a preapproval: the
/// requested parties, amount and Amulet of the DSO, some input coins, the window, and only
/// [`UNSENT_CONTEXT_KEYS`] in the context.
fn unsent_transfer_terms<'a>(
    chosen: &'a Record,
    e: &Cip56Transfer<'_>,
    coins: &[&str],
    dso: &str,
) -> Result<&'a Record, String> {
    let transfer = record_at(chosen, "transfer")?;
    for (role, want) in [("sender", e.sender), ("receiver", e.receiver)] {
        let p = party_at(transfer, role)?;
        if p != want {
            return Err(format!("the transfer {role} {p} is not {want}"));
        }
    }
    let amount = numeric_at(transfer, "amount")?;
    if !numeric_eq(amount, e.amount) {
        return Err(format!("the transfer amount {amount} is not {}", e.amount));
    }
    let instrument = record_at(transfer, "instrumentId")?;
    if party_at(instrument, "admin")? != dso || text_at(instrument, "id")? != "Amulet" {
        return Err("the transfer's instrument is not Amulet of the DSO".to_string());
    }
    if coins.is_empty() {
        return Err("the transfer names no input coins".to_string());
    }
    check_window(transfer, AMULET_WINDOW_MICROS)?;
    if let Some(key) = context_keys(chosen)?.into_iter().find(|k| !UNSENT_CONTEXT_KEYS.contains(k)) {
        return Err(format!("the transfer's context names {key}"));
    }
    Ok(transfer)
}

/// An Amulet transfer to oneself: completed, naming as received the one new Amulet of the
/// sender that holds exactly the amount; the inputs archived and at most one more Amulet of
/// the sender (the change), nothing else.
fn check_amulet_self(root: &Exercise, nodes: &NodesDict<'_>, e: &Cip56Transfer<'_>, coins: &[&str], dso: &str) -> Result<(), String> {
    let received = completed_holdings(root)?;
    let (mut paid, mut change) = (false, false);
    for (_, node) in descendants(&root.children, nodes)? {
        match node {
            NodeType::Exercise(x) => {
                let allowed = match x.choice_id.as_str() {
                    "Archive" => {
                        x.consuming
                            && is_template(x.template_id.as_ref(), AMULET_MODULE, "Amulet")
                            && coins.contains(&x.contract_id.as_str())
                    }
                    "EventLog_HoldingsChange" => !x.consuming,
                    _ => false,
                };
                if !allowed {
                    return Err(format!("unexpected {} in the self-transfer", exercise_name(x)));
                }
            }
            NodeType::Create(c) if is_template(c.template_id.as_ref(), AMULET_MODULE, "Amulet") => {
                let (owner, initial) = amulet_terms(c, dso)?;
                if owner != e.sender {
                    return Err(format!("unexpected Amulet of {initial} for {owner}"));
                }
                if received == [c.contract_id.as_str()] && !paid && numeric_eq(initial, e.amount) {
                    paid = true;
                } else if !change && !received.contains(&c.contract_id.as_str()) {
                    change = true;
                } else {
                    return Err(format!("unexpected Amulet of {initial} in the self-transfer"));
                }
            }
            NodeType::Create(c) => {
                return Err(format!("unexpected Create of {} in the self-transfer", template_name(c.template_id.as_ref())));
            }
            NodeType::QueryByKey(_) => return Err("unexpected lookup by key in the self-transfer".to_string()),
            NodeType::Fetch(_) | NodeType::Rollback(_) => {}
        }
    }
    if !paid {
        return Err(format!("the self-transfer creates no Amulet of {} as received", e.amount));
    }
    Ok(())
}

/// The holdings a completed transfer result names as received.
fn completed_holdings(ex: &Exercise) -> Result<Vec<&str>, String> {
    completed(ex)?;
    let result = ex
        .exercise_result
        .as_ref()
        .and_then(as_record)
        .ok_or("the transfer has no result record")?;
    match variant_of(field(result, "output")?) {
        Some((_, Some(v))) => cids_at(as_record(v).ok_or("the completed result is not a record")?, "receiverHoldingCids"),
        _ => Err("the completed result names no holdings".to_string()),
    }
}

/// An Amulet transfer offered to a receiver without a preapproval: the requested transfer,
/// a pending result naming the one transfer instruction, which records the same transfer
/// and the one locked amulet holding exactly the amount for the receiver; the inputs
/// archived and the change returned to the sender, nothing else.
fn check_amulet_offer(
    root: &Exercise,
    nodes: &NodesDict<'_>,
    e: &Cip56Transfer<'_>,
    transfer: &Record,
    coins: &[&str],
    dso: &str,
) -> Result<(), String> {
    let instruction_cid = pending(root)?;
    let execute_before = timestamp_at(transfer, "executeBefore")?;

    let (mut locked, mut change, mut instruction) = (None, false, None);
    for (_, node) in descendants(&root.children, nodes)? {
        match node {
            NodeType::Exercise(x) => {
                let allowed = match x.choice_id.as_str() {
                    "Archive" => {
                        x.consuming
                            && is_template(x.template_id.as_ref(), AMULET_MODULE, "Amulet")
                            && coins.contains(&x.contract_id.as_str())
                    }
                    "EventLog_HoldingsChange" => !x.consuming,
                    _ => false,
                };
                if !allowed {
                    return Err(format!("unexpected {} in the transfer offer", exercise_name(x)));
                }
            }
            NodeType::Create(c) if locked.is_none() && is_template(c.template_id.as_ref(), AMULET_MODULE, "LockedAmulet") => {
                check_locked_amulet(c, e, dso, execute_before)?;
                locked = Some(c.contract_id.as_str());
            }
            NodeType::Create(c) if !change && is_template(c.template_id.as_ref(), AMULET_MODULE, "Amulet") => {
                let (owner, initial) = amulet_terms(c, dso)?;
                if owner != e.sender {
                    return Err(format!("unexpected Amulet of {initial} for {owner}"));
                }
                change = true;
            }
            NodeType::Create(c)
                if instruction.is_none() && is_template(c.template_id.as_ref(), INSTRUCTION_MODULE, "AmuletTransferInstruction") =>
            {
                instruction = Some(c);
            }
            NodeType::Create(c) => {
                return Err(format!("unexpected Create of {} in the transfer offer", template_name(c.template_id.as_ref())));
            }
            NodeType::QueryByKey(_) => return Err("unexpected lookup by key in the transfer offer".to_string()),
            NodeType::Fetch(_) | NodeType::Rollback(_) => {}
        }
    }
    let locked = locked.ok_or("the transfer offer locks no amulet")?;
    let instruction = instruction.ok_or("the transfer offer creates no transfer instruction")?;
    if instruction.contract_id != instruction_cid {
        return Err("the transfer's result names another transfer instruction".to_string());
    }
    let terms = create_record(instruction)?;
    let held = get_contract_id(field(terms, "lockedAmulet")?).ok_or("the transfer instruction names no locked amulet")?;
    if held != locked {
        return Err("the transfer instruction holds another amulet than the one locked".to_string());
    }
    same_offered_transfer(record_at(terms, "transfer")?, transfer, locked)
}

/// The locked amulet of a CC transfer offer: the sender's, exactly the amount, locked to the
/// DSO alone until the transfer's deadline.
fn check_locked_amulet(c: &Create, e: &Cip56Transfer<'_>, dso: &str, execute_before: i64) -> Result<(), String> {
    let terms = create_record(c)?;
    let amulet = record_at(terms, "amulet")?;
    let amulet_dso = party_at(amulet, "dso")?;
    if amulet_dso != dso {
        return Err(format!("the locked amulet's dso {amulet_dso} is not the DSO {dso}"));
    }
    let owner = party_at(amulet, "owner")?;
    if owner != e.sender {
        return Err(format!("the locked amulet is {owner}'s, not the sender's"));
    }
    let held = numeric_at(record_at(amulet, "amount")?, "initialAmount")?;
    if !numeric_eq(held, e.amount) {
        return Err(format!("the transfer offer locks {held}, not {}", e.amount));
    }
    let lock = record_at(terms, "lock")?;
    let holders = list_at(lock, "holders")?;
    if !matches!(holders, [only] if get_party(only) == Some(dso)) {
        return Err("the offered amount is locked to others than the DSO".to_string());
    }
    if timestamp_at(lock, "expiresAt")? != execute_before {
        return Err("the offered amount's lock ends at another time than the transfer".to_string());
    }
    Ok(())
}

/// The instruction a pending transfer result names.
fn pending(ex: &Exercise) -> Result<&str, String> {
    let result = ex
        .exercise_result
        .as_ref()
        .and_then(as_record)
        .ok_or("the transfer has no result record")?;
    match variant_of(field(result, "output")?) {
        Some(("TransferInstructionResult_Pending", Some(v))) => {
            let pending = as_record(v).ok_or("the pending result is not a record")?;
            get_contract_id(field(pending, "transferInstructionCid")?)
                .ok_or_else(|| "the pending result names no transfer instruction".to_string())
        }
        Some((other, _)) => Err(format!("the transfer result is {other}, not Pending")),
        None => Err("the transfer result output is not a variant".to_string()),
    }
}

/// The transfer an offer records is the requested one, its input the locked holding.
fn same_offered_transfer(offered: &Record, transfer: &Record, locked: &str) -> Result<(), String> {
    for label in ["sender", "receiver", "amount", "instrumentId", "requestedAt", "executeBefore", "meta"] {
        if !same_value(field(offered, label)?, field(transfer, label)?) {
            return Err(format!("the offered transfer's {label} differs from the transfer"));
        }
    }
    if cids_at(offered, "inputHoldingCids")? != [locked] {
        return Err("the offered transfer's input is not the locked holding".to_string());
    }
    Ok(())
}

/// One `TransferFactory_Transfer` on the receiver's registry preapproval completed by a
/// direct transfer, or on the registry's allocation factory: for a self-transfer, completed;
/// for a receiver without a preapproval, pending on the one transfer offer it creates, which
/// records the same transfer and the one holding locked for the receiver.
fn check_transfer_cip56(prepared: &PreparedTransaction, e: &Cip56Transfer<'_>) -> Result<(), String> {
    let (tx, metadata, submitter) = tx_parts(prepared)?;
    only_submitter(submitter, e.sender)?;
    command_id_is(&submitter.command_id, e.command_id)?;
    let nodes = build_nodes_dict(tx);
    let root = single_root_exercise(tx, &nodes)?;
    if root.choice_id != "TransferFactory_Transfer" {
        return Err(format!("the transfer is {}", exercise_name(root)));
    }
    if !is_template(root.interface_id.as_ref(), "Splice.Api.Token.TransferInstructionV1", "TransferFactory") {
        return Err("the transfer is not exercised on the TransferFactory interface".to_string());
    }
    let to_self = e.receiver == e.sender;
    let factory = root.template_id.as_ref();
    // The allocation factory's provider, for a self-transfer or a transfer offer on that factory.
    let factory_provider = if is_template(factory, PREAPPROVAL_MODULE, "TransferPreapproval") {
        let preapproval = input_contract(metadata, &root.contract_id)?
            .ok_or("the receiver's preapproval is not among the input contracts")?;
        let terms = create_record(preapproval)?;
        let owner = party_at(terms, "receiver")?;
        if owner != e.receiver {
            return Err(format!("the preapproval is {owner}'s, not {}'s", e.receiver));
        }
        let admin = party_at(terms, "instrumentAdmin")?;
        if admin != e.instrument_admin {
            return Err(format!("the preapproval's admin {admin} is not {}", e.instrument_admin));
        }
        None
    } else if is_template(factory, FACTORY_MODULE, "AllocationFactory") {
        let contract = input_contract(metadata, &root.contract_id)?
            .filter(|c| is_template(c.template_id.as_ref(), FACTORY_MODULE, "AllocationFactory"))
            .ok_or("the allocation factory is not among the input contracts")?;
        let terms = create_record(contract)?;
        let registrar = party_at(terms, "registrar")?;
        if registrar != e.instrument_admin {
            return Err(format!("the factory's registrar {registrar} is not {}", e.instrument_admin));
        }
        Some(party_at(terms, "provider")?)
    } else {
        return Err(format!("the transfer factory is {}", template_name(factory)));
    };
    only_acting(root, e.sender)?;
    let chosen = chosen_record(root)?;
    let expected_admin = party_at(chosen, "expectedAdmin")?;
    if expected_admin != e.instrument_admin {
        return Err(format!("expectedAdmin {expected_admin} is not {}", e.instrument_admin));
    }
    let transfer_value = field(chosen, "transfer")?;
    let transfer = record_at(chosen, "transfer")?;
    for (role, want) in [("sender", e.sender), ("receiver", e.receiver)] {
        let p = party_at(transfer, role)?;
        if p != want {
            return Err(format!("the transfer {role} {p} is not {want}"));
        }
    }
    let amount = numeric_at(transfer, "amount")?;
    if !numeric_eq(amount, e.amount) {
        return Err(format!("the transfer amount {amount} is not {}", e.amount));
    }
    let instrument = record_at(transfer, "instrumentId")?;
    let admin = party_at(instrument, "admin")?;
    let id = text_at(instrument, "id")?;
    if admin != e.instrument_admin || id != e.instrument_id {
        return Err(format!("the instrument {admin}:{id} is not {}:{}", e.instrument_admin, e.instrument_id));
    }
    let inputs = cids_at(transfer, "inputHoldingCids")?;
    if inputs.is_empty() {
        return Err("the transfer names no input holdings".to_string());
    }
    if !e.inputs.is_empty() && !same_set(&inputs, &e.inputs) {
        return Err("the transfer spends other holdings than requested".to_string());
    }
    // A transfer on the allocation factory to another party is offered: it stays pending.
    let offer = factory_provider.is_some() && !to_self;
    let offered_cid = if offer { Some(pending(root)?) } else { completed(root).map(|()| None)? };

    let (direct, internal) = match factory_provider {
        None => (Some(direct_transfer(root, &nodes, e, transfer_value)?), None),
        Some(provider) => (None, internal_transfer(root, &nodes, e, provider)?),
    };
    if offer && internal.is_none() {
        return Err("the transfer offer makes no internal transfer".to_string());
    }

    let (mut paid, mut change, mut receipt) = (None, None, false);
    // A transfer offer's locked holding (contract id and amount) and its offer.
    let (mut locked, mut offered) = (None, None);
    // The children of the activity marker exercise, once seen.
    let mut marked: Option<&[String]> = None;
    for (id, node) in descendants(&root.children, &nodes)? {
        match node {
            NodeType::Exercise(x) => {
                let allowed = match x.choice_id.as_str() {
                    "TransferRule_DirectTransfer" => direct.is_some_and(|d| std::ptr::eq(x, d)),
                    "AllocationFactory_TransferInternal" => internal.is_some_and(|i| std::ptr::eq(x, i)),
                    "Archive" => {
                        x.consuming
                            && is_template(x.template_id.as_ref(), HOLDING_MODULE, "Holding")
                            && inputs.contains(&x.contract_id.as_str())
                    }
                    "EventLog_HoldingsChange" => !x.consuming,
                    "Credential_Get" => {
                        !x.consuming
                            && x.children.is_empty()
                            && is_template(x.template_id.as_ref(), CREDENTIAL_MODULE, "Credential")
                    }
                    "FeaturedAppRight_CreateActivityMarker" => {
                        let creates_only = x.children.iter().all(|c| {
                            matches!(nodes.get(c).copied().and_then(get_node_type), Some(NodeType::Create(_)))
                        });
                        let ok = marked.is_none()
                            && !x.consuming
                            && creates_only
                            && is_template(x.interface_id.as_ref(), FEATURED_APP_RIGHT_MODULE, "FeaturedAppRight");
                        if ok {
                            marked = Some(x.children.as_slice());
                        }
                        ok
                    }
                    _ => false,
                };
                if !allowed {
                    return Err(format!("unexpected {} in the transfer", exercise_name(x)));
                }
            }
            NodeType::Create(c) if marked.is_some_and(|m| m.iter().any(|m| m == id)) => {
                if !is_template(c.template_id.as_ref(), "Splice.Amulet", "FeaturedAppActivityMarker") {
                    return Err(format!(
                        "unexpected Create of {} under the activity marker",
                        template_name(c.template_id.as_ref())
                    ));
                }
            }
            NodeType::Create(c) if offer && locked.is_none() && is_locked_holding(c) => {
                locked = Some((c.contract_id.as_str(), check_locked_holding(c, e)?));
            }
            NodeType::Create(c) if offer && offered.is_none() && is_template(c.template_id.as_ref(), OFFER_MODULE, "TransferOffer") => {
                offered = Some(c);
            }
            NodeType::Create(c) if is_template(c.template_id.as_ref(), HOLDING_MODULE, "Holding") => {
                let (owner, held) = holding_terms(c, e)?;
                if owner == e.receiver && paid.is_none() && numeric_eq(held, e.amount) {
                    paid = Some(held);
                } else if owner == e.sender && change.is_none() {
                    change = Some(held);
                } else {
                    return Err(format!("unexpected holding of {held} for {owner}"));
                }
            }
            NodeType::Create(c) if !receipt && is_template(c.template_id.as_ref(), RECEIPT_MODULE, "ExecutedTransfer") => {
                check_receipt(c, e)?;
                receipt = true;
            }
            NodeType::Create(c) => {
                return Err(format!("unexpected Create of {} in the transfer", template_name(c.template_id.as_ref())));
            }
            NodeType::QueryByKey(_) => return Err("unexpected lookup by key in the transfer".to_string()),
            NodeType::Fetch(_) | NodeType::Rollback(_) => {}
        }
    }
    if offer {
        if paid.is_some() {
            return Err("the transfer offer also creates a holding for the receiver".to_string());
        }
        let (locked_cid, held) = locked.ok_or("the transfer offer locks no holding")?;
        let offered = offered.ok_or("the transfer offer creates no offer")?;
        if offered_cid != Some(offered.contract_id.as_str()) {
            return Err("the transfer's result names another transfer offer".to_string());
        }
        let terms = create_record(offered)?;
        if Some(party_at(terms, "provider")?) != factory_provider {
            return Err("the transfer offer names another provider than the factory's".to_string());
        }
        same_offered_transfer(record_at(terms, "transfer")?, transfer, locked_cid)?;
        // The locked amount is the one the receiver gets on acceptance.
        paid = Some(held);
    }
    let Some(paid) = paid else {
        return Err(format!("the transfer creates no holding of {} for {}", e.amount, e.receiver));
    };
    let total = inputs_total(metadata, &inputs)?;
    if change.is_some() && total.is_some_and(|total| numeric_eq(&total.to_string(), e.amount)) {
        return Err("the transfer spends its whole input yet creates change".to_string());
    }
    let of_instrument = inputs_of_instrument(metadata, &inputs, e)?;
    if let Some(total) = total.filter(|_| of_instrument) {
        let created = [Some(paid), change]
            .into_iter()
            .flatten()
            .try_fold(rust_decimal::Decimal::ZERO, |sum, a| sum.checked_add(crate::decimal::parse_exact(a)?));
        if created != Some(total) {
            return Err(format!(
                "the inputs total {total}, but the transfer creates {paid} and change {}",
                change.unwrap_or("0")
            ));
        }
    }
    Ok(())
}

/// The one direct transfer under a preapproval transfer, of the same transfer record.
fn direct_transfer<'a>(
    root: &'a Exercise,
    nodes: &'a NodesDict<'a>,
    e: &Cip56Transfer<'_>,
    transfer: &Value,
) -> Result<&'a Exercise, String> {
    let directs: Vec<&Exercise> = child_exercises(root, nodes)
        .filter(|x| x.choice_id == "TransferRule_DirectTransfer")
        .collect();
    let [direct] = directs.as_slice() else {
        return Err(format!(
            "expected 1 TransferRule_DirectTransfer under the transfer, got {}",
            directs.len()
        ));
    };
    if !is_template(direct.template_id.as_ref(), TRANSFER_RULE_MODULE, "TransferRule") {
        return Err(format!("the direct transfer is {}", exercise_name(direct)));
    }
    let acting = &direct.acting_parties;
    if !acting.iter().any(|p| p == e.sender) || acting.iter().any(|p| p != e.sender && p != e.receiver) {
        return Err(format!("the direct transfer is exercised by {acting:?}"));
    }
    if !same_value(transfer, field(chosen_record(direct)?, "transfer")?) {
        return Err("the direct transfer's record differs from the transfer".to_string());
    }
    Ok(direct)
}

/// The allocation factory's internal transfer under the root, if any: the same contract
/// and payload, exercised by the sender with the factory's provider and registrar.
fn internal_transfer<'a>(
    root: &'a Exercise,
    nodes: &'a NodesDict<'a>,
    e: &Cip56Transfer<'_>,
    provider: &str,
) -> Result<Option<&'a Exercise>, String> {
    let internals: Vec<&Exercise> = child_exercises(root, nodes)
        .filter(|x| x.choice_id == "AllocationFactory_TransferInternal")
        .collect();
    let internal = match internals.as_slice() {
        [] => return Ok(None),
        [one] => *one,
        more => return Err(format!("expected at most 1 internal transfer under the transfer, got {}", more.len())),
    };
    if internal.consuming
        || internal.contract_id != root.contract_id
        || !is_template(internal.template_id.as_ref(), FACTORY_MODULE, "AllocationFactory")
    {
        return Err(format!("the internal transfer is {}", exercise_name(internal)));
    }
    let acting = &internal.acting_parties;
    if !acting.iter().any(|p| p == e.sender)
        || acting.iter().any(|p| p != e.sender && p != e.instrument_admin && p != provider)
    {
        return Err(format!("the internal transfer is exercised by {acting:?}"));
    }
    let payload = root.chosen_value.as_ref().ok_or("the transfer has no argument")?;
    if !same_value(payload, field(chosen_record(internal)?, "payload")?) {
        return Err("the internal transfer's payload differs from the transfer".to_string());
    }
    Ok(Some(internal))
}

/// A holding's registrar and instrument are the transfer's.
fn instrument_of(terms: &Record, e: &Cip56Transfer<'_>) -> Result<(), String> {
    let registrar = party_at(terms, "registrar")?;
    let instrument = record_at(terms, "instrument")?;
    let source = party_at(instrument, "source")?;
    let id = text_at(instrument, "id")?;
    if registrar != e.instrument_admin || source != e.instrument_admin || id != e.instrument_id {
        return Err(format!("a created holding is {source}:{id} of registrar {registrar}"));
    }
    Ok(())
}

/// Whether `c` creates a registry holding under a lock.
fn is_locked_holding(c: &Create) -> bool {
    is_template(c.template_id.as_ref(), HOLDING_MODULE, "Holding")
        && create_record(c)
            .ok()
            .and_then(|terms| get_record_field(terms, "lock"))
            .and_then(optional_of)
            .flatten()
            .is_some()
}

/// The holding a transfer offer locks: the sender's, of the instrument, exactly the amount,
/// locked by the registrar alone. Its amount.
fn check_locked_holding<'a>(c: &'a Create, e: &Cip56Transfer<'_>) -> Result<&'a str, String> {
    let terms = create_record(c)?;
    instrument_of(terms, e)?;
    let owner = party_at(terms, "owner")?;
    if owner != e.sender {
        return Err(format!("the transfer offer locks a holding of {owner}, not the sender's"));
    }
    let held = numeric_at(terms, "amount")?;
    if !numeric_eq(held, e.amount) {
        return Err(format!("the transfer offer locks {held}, not {}", e.amount));
    }
    let lock = get_record_field(terms, "lock")
        .and_then(optional_of)
        .flatten()
        .and_then(as_record)
        .ok_or("the locked holding has no lock record")?;
    if set_members(field(lock, "lockers")?) != Some(vec![e.instrument_admin]) {
        return Err("the offered holding is locked by others than the registrar".to_string());
    }
    Ok(held)
}

/// The members of a `DA.Set` of parties.
fn set_members(v: &Value) -> Option<Vec<&str>> {
    match as_record(v)?.fields.first()?.value.as_ref()?.sum.as_ref()? {
        Sum::GenMap(m) => m.entries.iter().map(|entry| entry.key.as_ref().and_then(get_party)).collect(),
        _ => None,
    }
}

/// A registry holding create's owner and amount, refused when it is another
/// instrument's or locked.
fn holding_terms<'a>(c: &'a Create, e: &Cip56Transfer<'_>) -> Result<(&'a str, &'a str), String> {
    let terms = create_record(c)?;
    instrument_of(terms, e)?;
    if get_record_field(terms, "lock").and_then(optional_of).flatten().is_some() {
        return Err("a created holding is locked".to_string());
    }
    Ok((party_at(terms, "owner")?, numeric_at(terms, "amount")?))
}

/// A transfer receipt (older registry versions) records the checked transfer.
fn check_receipt(c: &Create, e: &Cip56Transfer<'_>) -> Result<(), String> {
    let transfer = record_at(create_record(c)?, "transfer")?;
    let instrument = record_at(transfer, "instrumentIdentifier")?;
    let same = party_at(transfer, "registrar")? == e.instrument_admin
        && party_at(transfer, "sender")? == e.sender
        && party_at(transfer, "receiver")? == e.receiver
        && party_at(instrument, "source")? == e.instrument_admin
        && text_at(instrument, "id")? == e.instrument_id
        && numeric_eq(numeric_at(transfer, "amount")?, e.amount);
    if !same {
        return Err("the transfer receipt records another transfer".to_string());
    }
    Ok(())
}

/// The summed amount of the input holdings, when every one is listed; an input listed more
/// than once is refused.
fn inputs_total(metadata: &Metadata, inputs: &[&str]) -> Result<Option<rust_decimal::Decimal>, String> {
    let mut sum = rust_decimal::Decimal::ZERO;
    for cid in inputs {
        let amount = input_contract(metadata, cid)?
            .and_then(|c| create_record(c).ok())
            .and_then(|terms| get_record_field(terms, "amount"))
            .and_then(get_numeric)
            .and_then(crate::decimal::parse_exact);
        let Some(next) = amount.and_then(|a| sum.checked_add(a)) else {
            return Ok(None);
        };
        sum = next;
    }
    Ok(Some(sum))
}

/// Every input is a listed holding of the instrument; an input listed more than once is refused.
fn inputs_of_instrument(metadata: &Metadata, inputs: &[&str], e: &Cip56Transfer<'_>) -> Result<bool, String> {
    for cid in inputs {
        let of_instrument = input_contract(metadata, cid)?
            .filter(|c| is_template(c.template_id.as_ref(), HOLDING_MODULE, "Holding"))
            .and_then(|c| create_record(c).ok())
            .is_some_and(|terms| instrument_of(terms, e).is_ok());
        if !of_instrument {
            return Ok(false);
        }
    }
    Ok(true)
}

// ============================================================================
// RequestPreapproval inspection (Phase B)
// ============================================================================

/// Verify a RequestPreapproval transaction.
///
/// Expected structure: single Create node for TransferPreapprovalProposal
/// with receiver = party (the requesting external party).
fn check_request_preapproval(
    prepared: &PreparedTransaction,
    party: &str,
    operator: Option<&str>,
    instrument_admin: Option<&str>,
    observed: &mut Vec<String>,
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

    // --- Metadata: act_as must contain party ---
    if !submitter.act_as.contains(&party.to_string()) {
        return Ok(InspectionResult {
            accepted: false,
            summary: "RequestPreapproval: party not in act_as".to_string(),
            warnings,
            rejection_reason: Some(format!(
                "act_as {:?} does not contain party {}",
                submitter.act_as, party
            )),
        });
    }

    // --- Must have exactly 1 root and 1 node (a Create) ---
    let [root_id] = tx.roots.as_slice() else {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!("RequestPreapproval: expected 1 root, got {}", tx.roots.len()),
            warnings,
            rejection_reason: Some(format!("Expected 1 root node, got {}", tx.roots.len())),
        });
    };

    if tx.nodes.len() != 1 {
        observed.push(format!("Expected 1 node, got {}", tx.nodes.len()));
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
                summary: "RequestPreapproval: root is not a Create node".to_string(),
                warnings,
                rejection_reason: Some("Root node must be a Create node".to_string()),
            });
        }
    };

    // --- Template must be TransferPreapproval (CIP-56 or Splice) ---
    let tid = create
        .template_id
        .as_ref()
        .context("Create node missing template_id")?;
    let is_cip56 = template_matches(tid, "Utility.Registry.App.V0.Model.TransferPreapproval", "TransferPreapproval");
    let is_splice = template_matches(tid, "Splice.Wallet.TransferPreapproval", "TransferPreapprovalProposal");
    if !is_cip56 && !is_splice {
        return Ok(InspectionResult {
            accepted: false,
            summary: format!(
                "RequestPreapproval: wrong template {}.{}",
                tid.module_name, tid.entity_name
            ),
            warnings,
            rejection_reason: Some(format!(
                "Expected TransferPreapproval template, got {}.{}",
                tid.module_name, tid.entity_name
            )),
        });
    }

    // --- Check create arguments: receiver must match party ---
    let arg = create
        .argument
        .as_ref()
        .context("Create node missing argument")?;
    let record = as_record(arg).context("Create argument is not a Record")?;

    let receiver_val = get_record_field(record, "receiver");
    let receiver_party = receiver_val.and_then(get_party);

    if receiver_party != Some(party) {
        return Ok(InspectionResult {
            accepted: false,
            summary: "RequestPreapproval: receiver field does not match party".to_string(),
            warnings,
            rejection_reason: Some(format!(
                "receiver={}, expected={}",
                receiver_party.unwrap_or("<missing>"),
                party
            )),
        });
    }

    // --- Check signatories contain party ---
    if !create.signatories.contains(&party.to_string()) {
        return Ok(InspectionResult {
            accepted: false,
            summary: "RequestPreapproval: party not in signatories".to_string(),
            warnings,
            rejection_reason: Some(format!(
                "signatories {:?} does not contain party {}",
                create.signatories, party
            )),
        });
    }

    // --- The requested terms, exactly ---
    if let Err(reason) = only_submitter(submitter, party) {
        observed.push(reason);
    }
    if !matches!(create.signatories.as_slice(), [only] if only == party) {
        observed.push(format!("the preapproval is signed by {:?}, not only {party}", create.signatories));
    }
    // The CIP-56 preapproval names its operator and admin; the Splice proposal its
    // provider and expected DSO.
    let (operator_field, admin_field) = if is_cip56 { ("operator", "instrumentAdmin") } else { ("provider", "expectedDso") };
    if let Some(want) = operator {
        let named = get_record_field(record, operator_field).and_then(get_party);
        if named != Some(want) {
            observed.push(format!("the preapproval {operator_field} {} is not {want}", named.unwrap_or("<missing>")));
        }
    }
    if let Some(want) = instrument_admin {
        let named = get_record_field(record, admin_field).and_then(|v| match optional_of(v) {
            Some(inner) => inner.and_then(get_party),
            None => get_party(v),
        });
        if named != Some(want) {
            observed.push(format!("the preapproval {admin_field} {} is not {want}", named.unwrap_or("<missing>")));
        }
    }
    if is_cip56 {
        match get_record_field(record, "instrumentAllowances").and_then(as_list) {
            Some([]) => {}
            Some(allowances) => observed.push(format!(
                "the preapproval has {} instrument allowance(s); none were requested",
                allowances.len()
            )),
            None => observed.push("the preapproval has no instrument allowance list".to_string()),
        }
    }

    // --- Extract provider/operator for summary ---
    let provider = get_record_field(record, "provider")
        .or_else(|| get_record_field(record, "operator"))
        .and_then(get_party)
        .unwrap_or("<unknown>");

    let template_type = if is_cip56 { "CIP-56" } else { "Splice" };
    let summary = format!(
        "RequestPreapproval VERIFIED ({}): receiver {} preapproval with {} | 1 Create node",
        template_type, party, provider,
    );

    debug!("TX INSPECT: {}", summary);

    Ok(InspectionResult {
        accepted: true,
        summary,
        warnings,
        rejection_reason: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::inspector::tests::{run, P, Q};
    use crate::test_support::*;

    #[test]
    fn request_preapproval_root_count_rejections() {
        let c = || create(ident("M", "T"), record(vec![]), &[P]);
        for roots in [vec![], vec!["0", "1"]] {
            let p = prepared(&roots, vec![create_node("0", c()), create_node("1", c())], vec![], &[P]);
            let r = run(&p, OperationExpectation::RequestPreapproval { party: P.into(), operator: None, instrument_admin: None });
            assert!(!r.accepted);
            assert_eq!(
                r.rejection_reason,
                Some(format!("Expected 1 root node, got {}", roots.len()))
            );
        }
    }

    fn preapproval(signatories: &[&str]) -> PreparedTransaction {
        let c = create(
            ident(PREAPPROVAL_MODULE, "TransferPreapproval"),
            record(vec![
                ("operator", party(Q)),
                ("receiver", party(P)),
                ("instrumentAdmin", party(Q)),
                ("instrumentAllowances", list(vec![])),
            ]),
            signatories,
        );
        prepared(&["0"], vec![create_node("0", c)], vec![], &[P])
    }

    fn observed_of(p: &PreparedTransaction, operator: Option<&str>) -> (InspectionResult, Vec<String>) {
        let exp = OperationExpectation::RequestPreapproval {
            party: P.into(),
            operator: operator.map(str::to_string),
            instrument_admin: Some(Q.into()),
        };
        crate::inspector::inspect_observing(&encode(p), &exp, false).expect("inspection")
    }

    #[test]
    fn request_preapproval_checks_the_requested_terms() {
        let (r, observed) = observed_of(&preapproval(&[P]), Some(Q));
        assert!(r.accepted && observed.is_empty(), "{r:?} {observed:?}");
        let (r, observed) = observed_of(&preapproval(&[P]), Some(P));
        assert!(r.accepted, "observe first: {r:?}");
        assert_eq!(observed.len(), 1, "{observed:?}");
        let (_, observed) = observed_of(&preapproval(&[P, Q]), Some(Q));
        assert_eq!(observed.len(), 1, "an extra signatory: {observed:?}");
    }

    #[test]
    fn transfer_cip56_with_no_root_is_refused() {
        let p = prepared(&[], vec![], vec![], &[P]);
        let exp = OperationExpectation::TransferCip56 {
            sender_party: P.into(),
            receiver_party: Q.into(),
            instrument_id: "X".into(),
            instrument_admin: Q.into(),
            amount: "1".into(),
            command_id: None,
            input_holding_cids: vec![],
        };
        let (r, observed) = crate::inspector::inspect_observing(&encode(&p), &exp, false).expect("inspection");
        assert!(!r.accepted && observed.is_empty(), "{r:?}");
        assert_eq!(r.rejection_reason.as_deref(), Some("expected 1 root node, got 0"));
    }
}
