//! Atomic DvP settlement inspection.

use std::collections::BTreeMap;

use super::*;
use crate::decimal::parse_exact;
use crate::facts::{
    extract_facts, Decimal, FeeLeg, FlowKind, QuoteSide, TxFacts, VenueTerms, SERVICE_TEMPLATE,
    SETTLE_CHOICE, VENUE_TEMPLATE,
};
use crate::types::ExpectedFee;

/// AtomicDvpSettle: the one settle of the agent's request, its signed fees and only
/// the outflows the quote explains. Its structure refuses in every mode: readable facts, the
/// user alone in `act_as`, one root settle on the requested venue, and only modelled
/// templates. Every other finding observes first.
pub(super) fn inspect_atomic_settle(
    prepared_transaction_bytes: &[u8],
    expectation: &OperationExpectation,
    observed: &mut Vec<String>,
) -> Result<InspectionResult> {
    let OperationExpectation::AtomicDvpSettle { user_party, quote_id, venue_cid, fee_party, .. } = expectation else {
        return Err(wrong_expectation("AtomicDvpSettle"));
    };
    let op = "AtomicDvpSettle";
    let mut warnings = Vec::new();
    let facts = match extract_facts(prepared_transaction_bytes, user_party) {
        Ok(facts) => facts,
        Err(e) => {
            let reason = format!("{op}: the transaction facts are unreadable: {e}");
            return Ok(refused(format!("{op} REJECTED: {reason}"), reason));
        }
    };
    let root = (VENUE_TEMPLATE, SETTLE_CHOICE, Some(venue_cid.as_str()));
    if let Err(reason) = atomic_structure(op, &facts, user_party, root) {
        return Ok(refused(format!("{op} REJECTED: {reason}"), reason));
    }
    if facts.atomic_settle.is_none() {
        let reason = format!("{op}: the transaction runs no settle");
        return Ok(refused(format!("{op} REJECTED: {reason}"), reason));
    }
    observed.extend(settle_findings(&facts, expectation));
    let fees = facts.atomic_settle.as_ref().map_or(0, |s| s.fees.len());
    if fee_party.is_none() && fees > 0 {
        let (noun, verb) = if fees == 1 { ("fee", "is") } else { ("fees", "are") };
        warnings.push(format!(
            "AtomicDvpSettle: no fee party is pinned (PARTY_FEE); {fees} settle {noun} {verb} checked against the signed request only"
        ));
    }
    let summary = format!(
        "AtomicDvpSettle checked: {} settles quote {}",
        short(user_party, 8),
        short(quote_id, 24)
    );
    debug!("TX INSPECT: {}", summary);
    Ok(InspectionResult {
        accepted: true,
        summary,
        warnings,
        rejection_reason: None,
    })
}

const CREATE_VENUE_CHOICE: &str = "AtomicDVPService_CreateVenue";
const ISSUE_TICKETS_CHOICE: &str = "AtomicDVPService_IssueTickets";
const SPLIT_HOLDINGS_CHOICE: &str = "AtomicDVPService_SplitHoldings";
const UPDATE_KEY_CHOICE: &str = "AtomicDVP_UpdateKey";
const RETIRE_CHOICE: &str = "AtomicDVP_Retire";
const CANCEL_TICKETS_CHOICE: &str = "AtomicDVPService_CancelTickets";

/// The structure of an atomic settle or upkeep transaction, refused in every mode: `party`
/// alone in `act_as`, one root `choice` on `template` (and on contract `cid` when given), no
/// template the facts do not model, no consumed contract outside its inputs, and no recurring
/// payment request or service.
fn atomic_structure(
    op: &str,
    facts: &TxFacts,
    party: &str,
    (template, choice, cid): (&str, &str, Option<&str>),
) -> Result<(), String> {
    if facts.act_as != [party] {
        return Err(format!("{op}: act_as {:?} is not exactly {}", facts.act_as, short(party, 16)));
    }
    let one_root = facts.root_nodes == 1
        && facts.roots.len() == 1
        && facts.roots.first().is_some_and(|r| r.template == template && r.choice == choice && cid.is_none_or(|c| r.contract_id == c));
    if !one_root {
        return Err(match cid {
            Some(cid) => format!("{op}: expected one root {choice} on {}, got {} root nodes", short(cid, 16), facts.root_nodes),
            None => format!("{op}: expected one root {choice}, got {} root nodes", facts.root_nodes),
        });
    }
    if !facts.unmodelled.is_empty() {
        return Err(format!("{op}: unmodelled templates {:?}", facts.unmodelled));
    }
    if let Some(cid) = facts.unlisted_inputs.first() {
        return Err(format!("{op}: the transaction consumes unlisted contract {}", short(cid, 16)));
    }
    if facts.has_recurring_payment() {
        return Err(format!(
            "{op}: a recurring payment request or service exercise"
        ));
    }
    Ok(())
}

/// Venue, ticket and split upkeep: the LP's one choice on the service or its venue, with
/// no value leaving the LP. Its structure refuses in every mode ([`upkeep_structure`]); the
/// counts, terms, keys and value flows observe first.
pub(super) fn inspect_atomic_upkeep(
    prepared_transaction_bytes: &[u8],
    expectation: &OperationExpectation,
    observed: &mut Vec<String>,
) -> Result<InspectionResult> {
    let (op, lp, detail) = match expectation {
        OperationExpectation::IssueTickets { lp_party, ticket_count } => {
            ("IssueTickets", lp_party, format!("{ticket_count} tickets"))
        }
        OperationExpectation::SplitHoldings { lp_party, instrument_id, input_cids, .. } => {
            ("SplitHoldings", lp_party, format!("{} {instrument_id} holding(s)", input_cids.len()))
        }
        OperationExpectation::CreateAtomicDvpVenue { lp_party, pair_name, .. } => {
            ("CreateAtomicDvpVenue", lp_party, format!("venue {pair_name}"))
        }
        OperationExpectation::UpdateVenueKey { lp_party, venue_cid, .. } => {
            ("UpdateVenueKey", lp_party, format!("venue {}", short(venue_cid, 16)))
        }
        OperationExpectation::RetireVenue { lp_party, venue_cid } => {
            ("RetireVenue", lp_party, format!("venue {}", short(venue_cid, 16)))
        }
        OperationExpectation::CancelTickets { lp_party, ticket_count } => {
            ("CancelTickets", lp_party, format!("{ticket_count} tickets"))
        }
        _ => return Err(wrong_expectation("atomic upkeep")),
    };
    let facts = match extract_facts(prepared_transaction_bytes, lp) {
        Ok(facts) => facts,
        Err(e) => {
            let reason = format!("{op}: the transaction facts are unreadable: {e}");
            return Ok(refused(format!("{op} REJECTED: {reason}"), reason));
        }
    };
    if let Err(reason) = upkeep_structure(op, &facts, expectation) {
        return Ok(refused(format!("{op} REJECTED: {reason}"), reason));
    }
    let found = upkeep_findings(op, &facts, expectation, prepared_transaction_bytes);
    let summary = match found.first() {
        None => format!("{op} checked: {detail} of {}", short(lp, 8)),
        Some(first) => format!("{op} check failed: {first}"),
    };
    observed.extend(found);
    debug!("TX INSPECT: {}", summary);
    Ok(InspectionResult { accepted: true, summary, warnings: Vec::new(), rejection_reason: None })
}

/// The terms of the venue input `cid`, as the transaction's input contracts state them.
fn input_venue(bytes: &[u8], cid: &str) -> Result<Option<VenueTerms>, String> {
    let prepared = decode_prepared(bytes).map_err(|e| format!("{e:#}"))?;
    let metadata = prepared.metadata.as_ref().ok_or("the transaction has no metadata")?;
    crate::facts::venue_terms(metadata, cid).map_err(|e| e.to_string())
}

/// What an upkeep transaction is, refused in every mode: [`atomic_structure`], and nothing
/// another operation does: no settle, allocation, venue, ticket, holding move or ticket
/// archive the operation does not make, and no contract consumed that is not listed.
fn upkeep_structure(op: &str, facts: &TxFacts, expectation: &OperationExpectation) -> Result<(), String> {
    use OperationExpectation as E;
    let (lp, template, choice, root_cid) = match expectation {
        E::IssueTickets { lp_party, .. } => (lp_party, SERVICE_TEMPLATE, ISSUE_TICKETS_CHOICE, None),
        E::SplitHoldings { lp_party, .. } => (lp_party, SERVICE_TEMPLATE, SPLIT_HOLDINGS_CHOICE, None),
        E::CreateAtomicDvpVenue { lp_party, .. } => (lp_party, SERVICE_TEMPLATE, CREATE_VENUE_CHOICE, None),
        E::UpdateVenueKey { lp_party, venue_cid, .. } => {
            (lp_party, VENUE_TEMPLATE, UPDATE_KEY_CHOICE, Some(venue_cid.as_str()))
        }
        E::RetireVenue { lp_party, venue_cid } => (lp_party, VENUE_TEMPLATE, RETIRE_CHOICE, Some(venue_cid.as_str())),
        E::CancelTickets { lp_party, .. } => (lp_party, SERVICE_TEMPLATE, CANCEL_TICKETS_CHOICE, None),
        _ => return Err(format!("{op}: not an upkeep expectation")),
    };
    atomic_structure(op, facts, lp, (template, choice, root_cid))?;
    if facts.atomic_settle.is_some() || !facts.dvp.is_empty() || !facts.allocations.is_empty() {
        return Err(format!("{op}: the transaction also settles or allocates"));
    }
    if !matches!(expectation, E::IssueTickets { .. }) && !facts.tickets.is_empty() {
        return Err(format!("{op}: the transaction creates {} ticket(s)", facts.tickets.len()));
    }
    if !matches!(expectation, E::CreateAtomicDvpVenue { .. } | E::UpdateVenueKey { .. }) && !facts.venues.is_empty() {
        return Err(format!("{op}: the transaction creates a venue"));
    }
    if !matches!(expectation, E::SplitHoldings { .. }) && (!facts.consumed.is_empty() || !facts.inflows.is_empty()) {
        return Err(format!("{op}: the transaction moves the LP's holdings"));
    }
    if !matches!(expectation, E::CancelTickets { .. }) && !facts.archived_tickets.is_empty() {
        return Err(format!("{op}: the transaction archives {} ticket(s)", facts.archived_tickets.len()));
    }
    Ok(())
}

/// The findings of an upkeep transaction whose structure [`upkeep_structure`] accepted: no
/// value leaves the LP, and the operation's counts, terms and keys are the requested ones.
fn upkeep_findings(op: &str, facts: &TxFacts, expectation: &OperationExpectation, bytes: &[u8]) -> Vec<String> {
    use OperationExpectation as E;
    let lp = expectation.party();
    let mut found = Vec::new();
    if let Some(flow) = facts.outflows.first() {
        found.push(format!(
            "{op}: an outflow of {} {} ({:?}) to {} leaves the LP",
            flow.amount,
            flow.instrument_id,
            flow.kind,
            short(&flow.to, 16)
        ));
    }
    match expectation {
        E::IssueTickets { ticket_count, .. } => found.extend(ticket_findings(facts, lp, *ticket_count)),
        E::CancelTickets { ticket_count, .. } => {
            if facts.archived_tickets.len() != *ticket_count {
                found.push(format!(
                    "CancelTickets: the transaction archives {} tickets, not the requested {ticket_count}",
                    facts.archived_tickets.len()
                ));
            }
        }
        E::SplitHoldings { instrument_id, input_cids, .. } => {
            found.extend(split_findings(facts, instrument_id, input_cids));
        }
        E::CreateAtomicDvpVenue { pair_name, quote_public_key_spki_hex, .. } => match facts.venues.as_slice() {
            [v] => {
                if v.terms.lp != *lp || v.terms.pair_name != *pair_name {
                    found.push(format!(
                        "{op}: the venue's LP {} and pair {} are not the requested LP and pair {pair_name}",
                        short(&v.terms.lp, 16),
                        v.terms.pair_name
                    ));
                }
                if !v.quote_public_key.eq_ignore_ascii_case(quote_public_key_spki_hex) {
                    found.push(format!("{op}: the venue's quote key is not the requested key"));
                }
            }
            other => found.push(format!("{op}: the transaction creates {} venues, not one", other.len())),
        },
        E::UpdateVenueKey { venue_cid, new_key_spki_hex, .. } => match facts.venues.as_slice() {
            [v] => {
                if !v.quote_public_key.eq_ignore_ascii_case(new_key_spki_hex) {
                    found.push(format!("{op}: the new venue's quote key is not the requested key"));
                }
                match input_venue(bytes, venue_cid) {
                    Ok(Some(old)) if old == v.terms && old.lp == *lp => {}
                    Ok(Some(_)) => found.push(format!("{op}: the new venue's terms are not the old venue's")),
                    Ok(None) => found.push(format!("{op}: the venue is not an input contract, so its terms are unchecked")),
                    Err(e) => found.push(format!("{op}: the venue input is unreadable: {e}")),
                }
            }
            other => found.push(format!("{op}: the transaction creates {} venues, not one", other.len())),
        },
        _ => {}
    }
    found
}

/// The batch creates exactly the requested tickets, each for the LP and under its own id.
fn ticket_findings(facts: &TxFacts, lp: &str, ticket_count: usize) -> Vec<String> {
    let mut found = Vec::new();
    if facts.tickets.len() != ticket_count {
        found.push(format!(
            "IssueTickets: the transaction creates {} tickets, not the requested {ticket_count}",
            facts.tickets.len()
        ));
    }
    if let Some(t) = facts.tickets.iter().find(|t| t.lp != lp) {
        found.push(format!("IssueTickets: ticket {} is for {}, not the LP", short(&t.ticket_id, 24), short(&t.lp, 16)));
    }
    let mut ids: Vec<&str> = facts.tickets.iter().map(|t| t.ticket_id.as_str()).collect();
    ids.sort_unstable();
    let distinct = ids.len();
    ids.dedup();
    if ids.len() != distinct || ids.iter().any(|id| id.is_empty()) {
        found.push("IssueTickets: the ticket ids are empty or repeat".to_string());
    }
    found
}

/// The split consumes exactly the named holdings of one instrument and returns their whole
/// amount to the LP, unlocked and in the same instrument.
fn split_findings(facts: &TxFacts, instrument_id: &str, input_cids: &[String]) -> Vec<String> {
    let mut found = Vec::new();
    let consumed: Vec<String> = facts.consumed.iter().map(|h| h.contract_id.clone()).collect();
    if sorted(&consumed) != sorted(input_cids) {
        found.push("SplitHoldings: the consumed holdings are not the named inputs".to_string());
    }
    let Some(first) = facts.consumed.first() else {
        return found;
    };
    let instrument = (first.instrument_admin.as_str(), first.instrument_id.as_str());
    let same = |admin: &str, id: &str| (admin, id) == instrument;
    if instrument.1 != instrument_id
        || facts.consumed.iter().any(|h| h.locked || !same(&h.instrument_admin, &h.instrument_id))
    {
        found.push(format!("SplitHoldings: the inputs are not unlocked holdings of {instrument_id} alone"));
    }
    if facts.inflows.iter().any(|h| h.locked || !same(&h.instrument_admin, &h.instrument_id)) {
        found.push(format!("SplitHoldings: an output is locked or not in {instrument_id}"));
    }
    let total = |hs: &[crate::facts::HoldingFact]| {
        hs.iter().try_fold(Decimal::ZERO, |sum, h| sum.checked_add(h.amount))
    };
    match (total(&facts.consumed), total(&facts.inflows)) {
        (Some(input), Some(output)) if input == output => {}
        (Some(input), Some(output)) => found.push(format!(
            "SplitHoldings: the outputs total {output}, not the inputs' {input}"
        )),
        _ => found.push("SplitHoldings: the holdings overflow a decimal".to_string()),
    }
    found
}

fn sorted(cids: &[String]) -> Vec<&str> {
    let mut cids: Vec<&str> = cids.iter().map(String::as_str).collect();
    cids.sort_unstable();
    cids
}

fn settle_findings(facts: &TxFacts, expectation: &OperationExpectation) -> Vec<String> {
    let OperationExpectation::AtomicDvpSettle {
        user_party,
        venue_cid,
        quote_id,
        ticket_id,
        side,
        base_amount,
        quote_amount,
        lp_party,
        base_instrument_id,
        base_instrument_admin,
        quote_instrument_id,
        quote_instrument_admin,
        valid_until_micros,
        lp_input_holding_cids,
        user_input_holding_cids,
        expected_fees,
        fee_party,
        ..
    } = expectation
    else {
        return Vec::new();
    };
    let mut found = Vec::new();
    if facts.act_as != [user_party.as_str()] {
        found.push(format!("AtomicDvpSettle: act_as {:?} is not exactly the user", facts.act_as));
    }
    let one_root = facts.root_nodes == 1
        && facts.roots.len() == 1
        && facts.roots.first().is_some_and(|r| {
            r.template == VENUE_TEMPLATE && r.choice == SETTLE_CHOICE && r.contract_id == *venue_cid
        });
    if !one_root {
        found.push(format!(
            "AtomicDvpSettle: expected one root {SETTLE_CHOICE} on venue {}, got {} root nodes",
            short(venue_cid, 16),
            facts.root_nodes
        ));
    }
    let Some(s) = facts.atomic_settle.as_ref() else {
        found.push("AtomicDvpSettle: the transaction runs no settle".to_string());
        return found;
    };
    let buy = match side.as_str() {
        "Buy" => Some(true),
        "Sell" => Some(false),
        _ => None,
    };
    let expected_side = buy.map(|b| if b { QuoteSide::Buy } else { QuoteSide::Sell });
    if s.quote_id != *quote_id || s.ticket_id != *ticket_id || Some(s.side) != expected_side || s.user != *user_party {
        found.push(format!(
            "AtomicDvpSettle: the settled quote {} ({:?}, user {}) is not the requested quote {} ({side})",
            short(&s.quote_id, 24),
            s.side,
            short(&s.user, 16),
            short(quote_id, 24)
        ));
    }
    let base = parse_exact(base_amount);
    let quote = parse_exact(quote_amount);
    if base != Some(s.base_amount) || quote != Some(s.quote_amount) {
        found.push(format!(
            "AtomicDvpSettle: the settled amounts {} and {} are not the requested {base_amount} and {quote_amount}",
            s.base_amount, s.quote_amount
        ));
    }
    if *valid_until_micros <= 0 || s.valid_until_micros != *valid_until_micros {
        found.push(format!(
            "AtomicDvpSettle: the quote's validUntil {} is not the end {valid_until_micros} of the accepted quote window",
            s.valid_until_micros
        ));
    }
    if sorted(&s.user_input_holding_cids) != sorted(user_input_holding_cids) {
        found.push("AtomicDvpSettle: the user inputs are not the selected holdings".to_string());
    }
    if sorted(&s.lp_input_holding_cids) != sorted(lp_input_holding_cids) {
        found.push("AtomicDvpSettle: the LP inputs are not the quoted holdings".to_string());
    }
    match &s.venue {
        None => found.push("AtomicDvpSettle: the venue is not an input contract, so its LP is unchecked".to_string()),
        Some(v) => {
            let pair = v.base.admin == *base_instrument_admin
                && v.base.id == *base_instrument_id
                && v.quote.admin == *quote_instrument_admin
                && v.quote.id == *quote_instrument_id;
            if v.lp != *lp_party || !pair {
                found.push(format!(
                    "AtomicDvpSettle: the venue's LP {} and pair {}/{} are not the requested LP {} and pair {base_instrument_id}/{quote_instrument_id}",
                    short(&v.lp, 16),
                    v.base.id,
                    v.quote.id,
                    short(lp_party, 16)
                ));
            }
        }
    }
    found.extend(fee_findings(&s.fees, expected_fees, fee_party.as_deref()));

    // Outflows: the agent's own leg to the LP, the fees and the LP's change in its own instrument.
    let (Some(buy), Some(base), Some(quote)) = (buy, base, quote) else {
        return found;
    };
    let (own, proceeds) = if buy {
        ((quote_instrument_admin, quote_instrument_id, quote), (base_instrument_admin, base_instrument_id, base))
    } else {
        ((base_instrument_admin, base_instrument_id, base), (quote_instrument_admin, quote_instrument_id, quote))
    };
    let lp_change = (proceeds.0, proceeds.1);
    let mut legs: Vec<(&str, &str, &str, Decimal)> = vec![(lp_party.as_str(), own.0.as_str(), own.1.as_str(), own.2)];
    legs.extend(s.fees.iter().map(|f| (f.receiver.as_str(), f.admin.as_str(), f.id.as_str(), f.amount)));
    let mut used = vec![false; legs.len()];
    for flow in facts.outflows.iter().filter(|f| f.to != *user_party) {
        let transfer = matches!(flow.kind, FlowKind::Holding | FlowKind::PendingTransfer);
        let exact = legs.iter().zip(used.iter_mut()).find(|((to, admin, id, amount), used)| {
            !**used
                && transfer
                && flow.to == *to
                && flow.instrument_admin == *admin
                && flow.instrument_id == *id
                && flow.amount == *amount
        });
        if let Some((_, used)) = exact {
            *used = true;
            continue;
        }
        let change = transfer
            && flow.to == *lp_party
            && flow.instrument_admin == *lp_change.0
            && flow.instrument_id == *lp_change.1;
        if !change {
            found.push(format!(
                "AtomicDvpSettle: an outflow of {} {} ({:?}) to {} is not the agent's leg, a fee or the LP's change",
                flow.amount,
                flow.instrument_id,
                flow.kind,
                short(&flow.to, 16)
            ));
        }
    }
    if used.first() != Some(&true) {
        found.push("AtomicDvpSettle: the agent's leg to the LP is not among the outflows".to_string());
    }
    // The LP's change is unbounded, so the user's own holdings must balance exactly.
    found.extend(conservation_findings(
        facts,
        (own.0.as_str(), own.1.as_str(), own.2),
        (proceeds.0.as_str(), proceeds.1.as_str(), proceeds.2),
        &s.fees,
    ));
    found
}

/// Adds `amount` to the total of one instrument, or subtracts it; `false` on overflow.
fn tally<'a>(
    totals: &mut BTreeMap<(&'a str, &'a str), Decimal>,
    instrument: (&'a str, &'a str),
    amount: Decimal,
    add: bool,
) -> bool {
    let total = totals.entry(instrument).or_insert(Decimal::ZERO);
    let next = if add { total.checked_add(amount) } else { total.checked_sub(amount) };
    next.map(|n| *total = n).is_some()
}

/// Per instrument, the user's consumed holdings less the unlocked holdings it gets are
/// exactly its leg and the fees less its proceeds.
fn conservation_findings(
    facts: &TxFacts,
    own: (&str, &str, Decimal),
    proceeds: (&str, &str, Decimal),
    fees: &[FeeLeg],
) -> Vec<String> {
    let mut lost = BTreeMap::new();
    let mut owed = BTreeMap::new();
    let mut fits = true;
    for h in &facts.consumed {
        fits &= tally(&mut lost, (&h.instrument_admin, &h.instrument_id), h.amount, true);
    }
    for h in facts.inflows.iter().filter(|h| !h.locked) {
        fits &= tally(&mut lost, (&h.instrument_admin, &h.instrument_id), h.amount, false);
    }
    fits &= tally(&mut owed, (own.0, own.1), own.2, true);
    fits &= tally(&mut owed, (proceeds.0, proceeds.1), proceeds.2, false);
    for f in fees {
        fits &= tally(&mut owed, (&f.admin, &f.id), f.amount, true);
    }
    if !fits {
        return vec!["AtomicDvpSettle: the user's holdings overflow a decimal".to_string()];
    }
    for instrument in owed.keys() {
        lost.entry(*instrument).or_insert(Decimal::ZERO);
    }
    lost.iter()
        .filter_map(|(instrument, have)| {
            let want = owed.get(instrument).copied().unwrap_or(Decimal::ZERO);
            (*have != want).then(|| {
                format!(
                    "AtomicDvpSettle: the user's net outflow of {have} {} is not its leg and fees less its proceeds, {want}",
                    instrument.1
                )
            })
        })
        .collect()
}

/// The settle pays exactly the request's signed fees, to the pinned fee party.
fn fee_findings(fees: &[FeeLeg], expected: &[ExpectedFee], fee_party: Option<&str>) -> Vec<String> {
    let mut found = Vec::new();
    let mut used = vec![false; expected.len()];
    for fee in fees {
        if let Some(party) = fee_party.filter(|p| fee.receiver != *p) {
            found.push(format!(
                "AtomicDvpSettle: a settle fee goes to {}, not to the pinned fee party {}",
                short(&fee.receiver, 16),
                short(party, 16)
            ));
        }
        let signed = expected.iter().zip(used.iter_mut()).find(|(e, used)| {
            !**used
                && e.receiver == fee.receiver
                && e.instrument_admin == fee.admin
                && e.instrument_id == fee.id
                && parse_exact(&e.amount) == Some(fee.amount)
        });
        match signed {
            Some((_, used)) => *used = true,
            None => found.push(format!(
                "AtomicDvpSettle: the settle fee of {} {} to {} is not a signed fee of the request",
                fee.amount,
                fee.id,
                short(&fee.receiver, 16)
            )),
        }
    }
    let missing = used.iter().filter(|u| !**u).count();
    if missing > 0 {
        let (noun, verb) = if missing == 1 { ("fee", "is") } else { ("fees", "are") };
        found.push(format!("AtomicDvpSettle: {missing} signed {noun} of the request {verb} not in the settle"));
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::facts::{ExerciseFact, HoldingFact, Instrument, SettleFacts, ValueFlow, VenueTerms};

    const USER: &str = "user::1220aa";
    const LP: &str = "lp::1220bb";
    const FEE: &str = "fee::1220ff";
    const DSO: &str = "dso::1220dd";
    const REG: &str = "reg::1220ee";

    fn dec(s: &str) -> Decimal {
        parse_exact(s).unwrap()
    }

    fn held(cid: &str, admin: &str, id: &str, amount: &str) -> HoldingFact {
        HoldingFact { contract_id: cid.into(), instrument_admin: admin.into(), instrument_id: id.into(), amount: dec(amount), locked: false }
    }

    fn to(party: &str, admin: &str, id: &str, amount: &str) -> ValueFlow {
        ValueFlow { to: party.into(), instrument_admin: admin.into(), instrument_id: id.into(), amount: dec(amount), kind: FlowKind::Holding }
    }

    /// A buy of 100 CC for 10 USDCx with one signed fee, from the user's `consumed` inputs.
    fn buy_cc(
        fee: (&str, &str, &str),
        consumed: Vec<HoldingFact>,
        inflows: Vec<HoldingFact>,
        outflows: Vec<ValueFlow>,
    ) -> (TxFacts, OperationExpectation) {
        let (admin, id, amount) = fee;
        let inputs: Vec<String> = consumed.iter().map(|h| h.contract_id.clone()).collect();
        let facts = TxFacts {
            act_as: vec![USER.into()],
            roots: vec![ExerciseFact { template: VENUE_TEMPLATE.into(), choice: SETTLE_CHOICE.into(), contract_id: "v1".into() }],
            root_nodes: 1,
            outflows,
            inflows,
            consumed,
            atomic_settle: Some(SettleFacts {
                venue_cid: "v1".into(),
                quote_id: "q1".into(),
                ticket_id: String::new(),
                user: USER.into(),
                side: QuoteSide::Buy,
                base_amount: dec("100"),
                quote_amount: dec("10"),
                valid_until_micros: 7,
                lp_input_holding_cids: vec!["lp1".into()],
                user_input_holding_cids: inputs.clone(),
                fees: vec![FeeLeg { receiver: FEE.into(), admin: admin.into(), id: id.into(), amount: dec(amount) }],
                venue: Some(VenueTerms {
                    lp: LP.into(),
                    provider: LP.into(),
                    pair_name: "CC/USDCx".into(),
                    base: Instrument { admin: DSO.into(), id: "Amulet".into() },
                    quote: Instrument { admin: REG.into(), id: "USDCx".into() },
                }),
            }),
            ..TxFacts::default()
        };
        let expectation = OperationExpectation::AtomicDvpSettle {
            user_party: USER.into(),
            venue_cid: "v1".into(),
            template_id: "#atomic-dvp-v2:AtomicDVP:AtomicDVP".into(),
            quote_id: "q1".into(),
            ticket_id: String::new(),
            ticket_cid: None,
            side: "Buy".into(),
            base_amount: "100".into(),
            quote_amount: "10".into(),
            lp_party: LP.into(),
            base_instrument_id: "Amulet".into(),
            base_instrument_admin: DSO.into(),
            quote_instrument_id: "USDCx".into(),
            quote_instrument_admin: REG.into(),
            valid_until_micros: 7,
            lp_input_holding_cids: vec!["lp1".into()],
            user_input_holding_cids: inputs,
            expected_fees: vec![ExpectedFee {
                receiver: FEE.into(),
                instrument_admin: admin.into(),
                instrument_id: id.into(),
                amount: amount.into(),
            }],
            fee_party: Some(FEE.into()),
        };
        (facts, expectation)
    }

    #[test]
    fn a_settle_fee_in_another_instrument_is_judged_by_the_signed_fees() {
        let usdcx_fee = || {
            buy_cc(
                (REG, "USDCx", "0.15"),
                vec![held("u1", REG, "USDCx", "20")],
                vec![held("c1", DSO, "Amulet", "100"), held("c2", REG, "USDCx", "9.85")],
                vec![to(LP, REG, "USDCx", "10"), to(FEE, REG, "USDCx", "0.15"), to(LP, DSO, "Amulet", "900")],
            )
        };
        let (facts, e) = usdcx_fee();
        assert_eq!(settle_findings(&facts, &e), Vec::<String>::new());
        // The fee stays bound to the signed one.
        let (facts, mut e) = usdcx_fee();
        if let OperationExpectation::AtomicDvpSettle { expected_fees, .. } = &mut e {
            expected_fees[0].amount = "0.16".into();
        }
        let found = settle_findings(&facts, &e);
        assert!(found.iter().any(|f| f.contains("not a signed fee")), "{found:?}");
        assert!(found.iter().any(|f| f.ends_with(": 1 signed fee of the request is not in the settle")), "{found:?}");
    }

    #[test]
    fn lp_change_never_absorbs_the_users_own_inputs() {
        // A 1 CC fee funded by the user's 5000 CC input: the change of 4999 CC is the user's.
        let consumed = || vec![held("u1", REG, "USDCx", "10"), held("u2", DSO, "Amulet", "5000")];
        let pays = || vec![to(LP, REG, "USDCx", "10"), to(FEE, DSO, "Amulet", "1"), to(LP, DSO, "Amulet", "900")];
        let fee = (DSO, "Amulet", "1");
        let honest = || vec![held("c1", DSO, "Amulet", "100"), held("c2", DSO, "Amulet", "4999")];
        let (facts, e) = buy_cc(fee, consumed(), honest(), pays());
        assert_eq!(settle_findings(&facts, &e), Vec::<String>::new());
        // The same 4999 CC sent to the LP passes for its change unless the user side balances.
        let mut outflows = pays();
        outflows.push(to(LP, DSO, "Amulet", "4999"));
        let (facts, e) = buy_cc(fee, consumed(), vec![held("c1", DSO, "Amulet", "100")], outflows);
        let found = settle_findings(&facts, &e);
        assert!(found.iter().any(|f| f.contains("net outflow of 4900 Amulet")), "{found:?}");
        // Short proceeds, and change locked to others, do not balance either.
        let short = vec![held("c1", DSO, "Amulet", "99"), held("c2", DSO, "Amulet", "4999")];
        let (facts, e) = buy_cc(fee, consumed(), short, pays());
        assert!(!settle_findings(&facts, &e).is_empty());
        let mut locked = honest();
        locked[1].locked = true;
        let (facts, e) = buy_cc(fee, consumed(), locked, pays());
        assert!(!settle_findings(&facts, &e).is_empty());
    }

    #[test]
    fn a_recurring_payment_request_is_no_part_of_an_atomic_transaction() {
        use crate::facts::{LOCK_FUNDS_CHOICE, RecurringRequestFact, RecurringServiceFact};
        let root = (VENUE_TEMPLATE, SETTLE_CHOICE, Some("v1"));
        let (mut facts, _) = buy_cc((REG, "USDCx", "0.15"), vec![], vec![], vec![]);
        assert_eq!(
            atomic_structure("AtomicDvpSettle", &facts, USER, root),
            Ok(())
        );
        facts.recurring_requests.push(RecurringRequestFact {
            contract_id: "r1".into(),
            user: USER.into(),
            app: LP.into(),
            amount_per_day_usd: dec("1"),
            limit_usd: dec("1"),
            required_locked_amount_usd: None,
            locked_amulet_cid: None,
            locked_amount: None,
            lock_expires_at_micros: None,
        });
        let refused = atomic_structure("AtomicDvpSettle", &facts, USER, root).unwrap_err();
        assert!(refused.contains("recurring payment"), "{refused}");
        facts.recurring_requests.clear();
        facts.recurring_services.push(RecurringServiceFact {
            contract_id: "s1".into(),
            choice: LOCK_FUNDS_CHOICE.into(),
            app: Some(LP.into()),
        });
        assert!(atomic_structure("AtomicDvpSettle", &facts, USER, root).is_err());
    }

    // A consumed holding outside the inputs could come back to the LP as its change
    #[test]
    fn an_atomic_settle_consuming_an_unlisted_contract_is_refused() {
        let root = (VENUE_TEMPLATE, SETTLE_CHOICE, Some("v1"));
        let (mut facts, _) = buy_cc((REG, "USDCx", "0.15"), vec![], vec![], vec![]);
        facts.unlisted_inputs.push("00dead".into());
        let refused = atomic_structure("AtomicDvpSettle", &facts, USER, root).unwrap_err();
        assert!(refused.contains("unlisted contract"), "{refused}");
    }
}
