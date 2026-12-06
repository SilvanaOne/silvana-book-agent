//! The content check of a linked agent before every transaction signature: a local
//! hash, the agent alone submitting, modelled templates, and only its own legs.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::collections::BTreeSet;
use std::fmt;

use agent_control::binding::{CC_INSTRUMENT_ID as AMULET, SETTLE_CHOICE, VENUE_TEMPLATE};
use agent_control::{
    BindingRefusal, Command, CommandError, ControlState, Coverage, DirectedAuthorization, DirectedTx, EvalContext,
    InstrumentRef, PackageId, PartyId, ProofEnvelope, ReasonCode, UtcTime, authorize_directed_swap,
    authorize_directed_transfer, authorize_directed_usdcx_burn, check_command_id, check_packages,
};
use orderbook_proto::ledger::multi_call_op::Op as McOp;
use orderbook_proto::ledger::prepare_transaction_request::Params;
use orderbook_proto::rfqv2::prepare_atomic_transaction_request::Params as AtomicParams;
use rust_decimal::Decimal;
use tx_verifier::facts::{DvpTerms, ExerciseFact, FlowKind, QuoteSide, SERVICE_TEMPLATE, TxFacts, ValueFlow};
use tx_verifier::{ExpectedDvpTerms, HashCheck, OperationExpectation, VerificationResult};

/// Platform parties pinned in the agent's own env, never taken from server data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlatformParties {
    pub fee: Option<String>,
    pub prepaid_traffic: Option<String>,
    /// Receives top-ups paid in a token other than CC.
    pub traffic_fee: Option<String>,
}

impl PlatformParties {
    pub fn from_config(config: &agent_logic::config::BaseConfig) -> Self {
        Self {
            fee: config.party_fee.clone(),
            prepaid_traffic: config.party_prepaid_traffic.clone(),
            traffic_fee: config.party_traffic_fee.clone(),
        }
    }

    /// The pins as the evaluator takes them; a pin that is not a party id is refused.
    pub fn pinned(&self) -> Result<agent_control::PlatformParties, String> {
        let parse = |pin: &Option<String>, name: &str| {
            pin.as_deref()
                .map(|p| PartyId::parse(p).map_err(|_| format!("{name}={p} is not a party id control accepts")))
                .transpose()
        };
        Ok(agent_control::PlatformParties {
            fee: parse(&self.fee, "PARTY_FEE")?,
            prepaid_traffic: parse(&self.prepaid_traffic, "PARTY_PREPAID_TRAFFIC")?,
            traffic_fee: parse(&self.traffic_fee, TRAFFIC_FEE_PIN)?,
        })
    }
}

/// References of the traffic purchases this process is paying: only these may be paid to
/// the traffic-fee party.
static OPEN_TRAFFIC_PURCHASES: std::sync::RwLock<BTreeSet<String>> = std::sync::RwLock::new(BTreeSet::new());
/// Bound on the open purchases one process tracks.
const MAX_OPEN_TRAFFIC_PURCHASES: usize = 32;
/// Bound on the length of a purchase reference.
const MAX_PURCHASE_REFERENCE_CHARS: usize = 256;

/// Adds `reference` to `open`; false when it is blank, padded, too long, carries an unsafe
/// character, or `open` is full. A reference already open stays open.
fn open_purchase_in(open: &mut BTreeSet<String>, reference: &str) -> bool {
    let admissible = !reference.trim().is_empty()
        && reference.trim() == reference
        && reference.chars().count() <= MAX_PURCHASE_REFERENCE_CHARS
        && !reference.chars().any(crate::log_text::is_log_unsafe);
    if !admissible {
        return false;
    }
    if open.contains(reference) {
        return true;
    }
    open.len() < MAX_OPEN_TRAFFIC_PURCHASES && open.insert(reference.to_string())
}

/// Records `reference` as an open traffic purchase of this process, before its payment is
/// signed; false when it is refused (see [`open_purchase_in`]).
pub fn insert_open_traffic_purchase(reference: &str) -> bool {
    open_purchase_in(&mut agent_logic::sync::write(&OPEN_TRAFFIC_PURCHASES), reference)
}

/// Forgets `reference` once its purchase is credited, rejected or given up; true when it was open.
pub fn remove_open_traffic_purchase(reference: &str) -> bool {
    agent_logic::sync::write(&OPEN_TRAFFIC_PURCHASES).remove(reference)
}

/// Whether `reference` is an open traffic purchase of this process.
pub fn is_open_traffic_purchase(reference: &str) -> bool {
    agent_logic::sync::read(&OPEN_TRAFFIC_PURCHASES).contains(reference)
}

/// The typed request the agent itself built.
#[derive(Clone, Copy, Debug)]
pub enum OwnRequest<'a> {
    Ledger(Option<&'a Params>),
    Atomic(Option<&'a AtomicParams>),
}

/// Why a transaction was refused before signing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ContentRefusal {
    HashNotMatched,
    Unreadable(String),
    ActAs(Vec<String>),
    Unmodelled(Vec<String>),
    BadRequest(String),
    UnexpectedOutflow { operation: &'static str, flow: ValueFlow },
    /// Nothing else is wrong, but a leg goes to a platform party whose pin is not set.
    PinMissing { operation: &'static str, pin: &'static str },
    /// The transaction is not the one root exercise the operation runs; names its first roots.
    RootMismatch { operation: &'static str, root_nodes: usize, roots: Vec<ExerciseFact> },
    /// The venues the transaction creates are not the one venue the request asks for, or
    /// the request asks for none; names the first term that differs.
    VenueMismatch { operation: &'static str, venues: usize, term: &'static str },
}

/// The pins a request may need, by their env names.
const FEE_PIN: &str = "PARTY_FEE";
const PREPAID_TRAFFIC_PIN: &str = "PARTY_PREPAID_TRAFFIC";
const TRAFFIC_FEE_PIN: &str = "PARTY_TRAFFIC_FEE";

/// `text` with control, line separator and bidi characters replaced by spaces.
pub(crate) fn clean(text: &str) -> String {
    text.chars().map(|c| if crate::log_text::is_log_unsafe(c) { ' ' } else { c }).collect()
}

/// How every [`ContentRefusal`] text starts, followed by `": "` and the reason.
pub const CONTENT_REFUSED: &str = "content check refused before signing";

impl fmt::Display for ContentRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{CONTENT_REFUSED}: ")?;
        match self {
            Self::HashNotMatched => f.write_str("the transaction hash was not computed locally"),
            Self::Unreadable(reason) => write!(f, "the transaction content is unreadable: {}", clean(reason)),
            Self::ActAs(parties) => write!(f, "act_as is {parties:?}, not exactly this agent"),
            Self::Unmodelled(templates) => {
                write!(f, "templates outside the model: {}", templates.join(", "))
            }
            Self::BadRequest(reason) => write!(f, "{reason}"),
            Self::UnexpectedOutflow { operation, flow } => write!(
                f,
                "{} {}@{} ({:?}) to {} is not a leg of this {operation} request",
                flow.amount, flow.instrument_id, flow.instrument_admin, flow.kind, flow.to
            ),
            Self::PinMissing { operation, pin } => {
                write!(f, "{pin} is not set, so the platform leg of this {operation} request is unchecked")
            }
            Self::RootMismatch { operation, root_nodes, roots } => {
                let named: Vec<String> =
                    roots.iter().map(|r| clean(&format!("{} {} on {}", r.template, r.choice, r.contract_id))).collect();
                write!(
                    f,
                    "the transaction's roots ({root_nodes} nodes: {}) are not the one exercise of this {operation} request",
                    named.join(", ")
                )
            }
            Self::VenueMismatch { operation, venues, term } => write!(
                f,
                "the transaction creates {venues} venue(s) and the {term} does not fit this {operation} request"
            ),
        }
    }
}

impl std::error::Error for ContentRefusal {}

/// Who may receive a leg.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Recipient {
    Party(String),
    /// The holders of a lock the agent asked for; not known locally.
    LockHolders,
    /// A platform party whose pin is not set: any receiver, and the check then refuses.
    Unpinned,
}

/// One value movement the agent's request explains.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Leg {
    to: Recipient,
    instrument_admin: Option<String>,
    instrument_id: Option<String>,
    /// `None` only for counterparty change and platform fees, which absorb any number of flows.
    amount: Option<Decimal>,
    kinds: &'static [FlowKind],
}

const TRANSFER_KINDS: &[FlowKind] = &[FlowKind::Holding, FlowKind::PendingTransfer];
const HOLDING_KINDS: &[FlowKind] = &[FlowKind::Holding];
const ALLOCATION_KINDS: &[FlowKind] = &[FlowKind::Allocation];
const LOCK_KINDS: &[FlowKind] = &[FlowKind::Lock];
const BURN_KINDS: &[FlowKind] = &[FlowKind::Burn];
const ANY_KIND: &[FlowKind] = &[
    FlowKind::Holding,
    FlowKind::PendingTransfer,
    FlowKind::Allocation,
    FlowKind::Lock,
    FlowKind::Burn,
];

impl Leg {
    fn exact(to: &str, admin: Option<&str>, id: Option<&str>, amount: Decimal, kinds: &'static [FlowKind]) -> Self {
        Self {
            to: Recipient::Party(to.to_string()),
            instrument_admin: admin.filter(|a| !a.is_empty()).map(str::to_string),
            instrument_id: id.filter(|i| !i.is_empty()).map(str::to_string),
            amount: Some(amount),
            kinds,
        }
    }

    fn matches(&self, flow: &ValueFlow) -> bool {
        let to = match &self.to {
            Recipient::Party(party) => flow.to == *party,
            Recipient::LockHolders => flow.kind == FlowKind::Lock,
            Recipient::Unpinned => true,
        };
        to && self.kinds.contains(&flow.kind)
            && self.instrument_admin.as_ref().is_none_or(|a| *a == flow.instrument_admin)
            && self.instrument_id.as_ref().is_none_or(|i| *i == flow.instrument_id)
            && self.amount.is_none_or(|a| a == flow.amount)
    }
}

/// An exact, non-negative decimal from the agent's own request.
fn amount(text: &str, what: &str) -> Result<Decimal, ContentRefusal> {
    let bad = || ContentRefusal::BadRequest(format!("{what} {text:?} is not an exact decimal"));
    let (whole, fraction) = match text.split_once('.') {
        Some((w, f)) => (w, Some(f)),
        None => (text, None),
    };
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    if !digits(whole) || fraction.is_some_and(|f| !digits(f)) {
        return Err(bad());
    }
    Decimal::from_str_exact(text).map_err(|_| bad())
}

/// The agent's own side of a DvP: the seller delivers, the buyer pays.
fn dvp_leg(agent: &str, terms: &DvpTerms) -> Option<Leg> {
    let (to, quantity) = if terms.seller == agent {
        (&terms.buyer, &terms.delivery)
    } else if terms.buyer == agent {
        (&terms.seller, &terms.payment)
    } else {
        return None;
    };
    Some(Leg::exact(
        to,
        Some(&quantity.instrument_admin),
        Some(&quantity.instrument_id),
        quantity.amount,
        ALLOCATION_KINDS,
    ))
}

/// One CC payment leg per receiver, its targets summed in first-seen order, as the
/// batch payment pays them.
fn cc_payment_legs<'t>(targets: impl IntoIterator<Item = (&'t str, &'t str)>) -> Result<Vec<Leg>, ContentRefusal> {
    let mut sums: Vec<(&str, Decimal)> = Vec::new();
    for (receiver, text) in targets {
        let paid = amount(text, "a payment amount")?;
        match sums.iter_mut().find(|(r, _)| *r == receiver) {
            Some((_, sum)) => {
                *sum = sum
                    .checked_add(paid)
                    .ok_or_else(|| ContentRefusal::BadRequest(format!("the payments to {receiver} overflow")))?;
            }
            None => sums.push((receiver, paid)),
        }
    }
    Ok(sums.into_iter().map(|(to, sum)| Leg::exact(to, None, Some(AMULET), sum, HOLDING_KINDS)).collect())
}

/// The longest a settlement the agent allocates to may stay open from now: 72 h.
const MAX_SETTLE_WINDOW_MICROS: i64 = 259_200_000_000;

/// Why an allocation's deadlines are refused at `now_micros`, if they are.
fn deadline_refusal(allocation: &tx_verifier::facts::AllocationFact, now_micros: i64) -> Option<String> {
    let settle_before = allocation.settle_before_micros;
    if allocation.allocate_before_micros > settle_before {
        return Some("its allocation deadline is after its settlement deadline".to_string());
    }
    let window = settle_before.checked_sub(now_micros);
    window
        .is_none_or(|w| w > MAX_SETTLE_WINDOW_MICROS)
        .then(|| "its settlement deadline is more than 72 h away".to_string())
}

/// The leg of an Allocate: the agent's side of the terms it recorded, explained only by
/// the transaction's allocation for that proposal.
fn allocate_legs(
    agent: &str,
    facts: &TxFacts,
    proposal_id: &str,
    terms: Option<&ExpectedDvpTerms>,
) -> Result<Vec<Leg>, ContentRefusal> {
    let Some(terms) = terms else {
        return Err(ContentRefusal::BadRequest(format!(
            "the allocation for proposal {proposal_id} carries no recorded DvP terms"
        )));
    };
    if terms.proposal_id != proposal_id {
        return Err(ContentRefusal::BadRequest(format!(
            "the recorded terms are of proposal {}, not {proposal_id}",
            terms.proposal_id
        )));
    }
    let (to, quantity) = if terms.seller == agent {
        (&terms.buyer, &terms.delivery)
    } else if terms.buyer == agent {
        (&terms.seller, &terms.payment)
    } else {
        return Err(ContentRefusal::BadRequest(format!(
            "the agent is neither buyer nor seller of proposal {proposal_id}"
        )));
    };
    let leg = Leg::exact(
        to,
        Some(&quantity.instrument_admin),
        Some(&quantity.instrument_id),
        amount(&quantity.amount, "the allocation amount")?,
        ALLOCATION_KINDS,
    );
    let now = agent_logic::clock::now_utc().timestamp_micros();
    let own = facts.allocations.iter().filter(|a| a.settlement_ref_id == proposal_id && a.sender == agent);
    if let Some(why) = own.filter_map(|a| deadline_refusal(a, now)).next() {
        return Err(ContentRefusal::BadRequest(format!("the allocation for proposal {proposal_id} is refused: {why}")));
    }
    let bound = facts.allocations.iter().any(|a| {
        a.settlement_ref_id == proposal_id
            && a.sender == agent
            && leg.matches(&ValueFlow {
                to: a.receiver.clone(),
                instrument_admin: a.instrument_admin.clone(),
                instrument_id: a.instrument_id.clone(),
                amount: a.amount,
                kind: FlowKind::Allocation,
            })
    });
    Ok(if bound { vec![leg] } else { Vec::new() })
}

/// The legs of an AcceptDvp: the agent's side, to the counterparty of matching terms.
fn accept_dvp_legs(agent: &str, facts: &TxFacts, e: &OperationExpectation) -> Result<Vec<Leg>, ContentRefusal> {
    let OperationExpectation::AcceptDvp {
        acceptor,
        proposal_id,
        expected_delivery_amount,
        expected_payment_amount,
        expected_delivery_instrument_id,
        expected_delivery_instrument_admin,
        expected_payment_instrument_id,
        expected_payment_instrument_admin,
        terms,
        ..
    } = e
    else {
        return Ok(Vec::new());
    };
    let delivery = amount(expected_delivery_amount, "the delivery amount")?;
    let payment = amount(expected_payment_amount, "the payment amount")?;
    let agreed = |t: &&DvpTerms| {
        t.proposal_id.as_deref() == Some(proposal_id.as_str())
            && (t.buyer == *acceptor || t.seller == *acceptor)
            && terms.as_ref().is_none_or(|r| t.buyer == r.buyer && t.seller == r.seller)
            && t.delivery.amount == delivery
            && t.delivery.instrument_id == *expected_delivery_instrument_id
            && t.delivery.instrument_admin == *expected_delivery_instrument_admin
            && t.payment.amount == payment
            && t.payment.instrument_id == *expected_payment_instrument_id
            && t.payment.instrument_admin == *expected_payment_instrument_admin
    };
    let mut legs: Vec<Leg> = facts.dvp.iter().filter(agreed).filter_map(|t| dvp_leg(agent, t)).collect();
    legs.dedup();
    Ok(legs)
}

/// The legs of an atomic settle the agent takes; LP change in the LP's own instrument
/// is allowed only when the settle is the one root and its terms are the request's.
fn settle_legs(
    agent: &str,
    facts: &TxFacts,
    e: &OperationExpectation,
    request: OwnRequest<'_>,
    platform: &PlatformParties,
) -> Result<(Vec<Leg>, Option<&'static str>), ContentRefusal> {
    let OperationExpectation::AtomicDvpSettle {
        user_party,
        venue_cid,
        quote_id,
        side,
        base_amount,
        quote_amount,
        lp_party,
        base_instrument_id,
        base_instrument_admin,
        quote_instrument_id,
        quote_instrument_admin,
        user_input_holding_cids,
        ..
    } = e
    else {
        return Ok((Vec::new(), None));
    };
    if user_party != agent {
        return Ok((Vec::new(), None));
    }
    let base = amount(base_amount, "the base amount")?;
    let quote = amount(quote_amount, "the quote amount")?;
    let buy = match side.as_str() {
        "Buy" => true,
        "Sell" => false,
        other => return Err(ContentRefusal::BadRequest(format!("unknown quote side {other:?}"))),
    };
    let base_leg = |amount| Leg::exact(lp_party, Some(base_instrument_admin), Some(base_instrument_id), amount, TRANSFER_KINDS);
    let quote_leg = |amount| Leg::exact(lp_party, Some(quote_instrument_admin), Some(quote_instrument_id), amount, TRANSFER_KINDS);
    let (own, lp_change) = if buy {
        (quote_leg(quote), base_leg(Decimal::ZERO))
    } else {
        (base_leg(base), quote_leg(Decimal::ZERO))
    };
    let (pays, gets) = if buy {
        ((quote_instrument_admin, quote_instrument_id, quote), (base_instrument_admin, base_instrument_id, base))
    } else {
        ((base_instrument_admin, base_instrument_id, base), (quote_instrument_admin, quote_instrument_id, quote))
    };
    // Every fee a settle makes the agent pay goes to the pinned fee party, or it is refused;
    // without the pin it is refused for that alone.
    let unpinned = |receiver: &str| platform.fee.as_deref() != Some(receiver);
    let own_fees = facts.atomic_settle.as_ref().filter(|s| s.user == agent).map(|s| s.fees.as_slice()).unwrap_or_default();
    let mut missing = (platform.fee.is_none() && !own_fees.is_empty()).then_some(FEE_PIN);
    if let Some(fee) = own_fees.iter().filter(|_| platform.fee.is_some()).find(|f| unpinned(&f.receiver)) {
        return Err(ContentRefusal::BadRequest(format!(
            "a settle fee of {} {}@{} goes to {}, not to the pinned PARTY_FEE",
            fee.amount, fee.id, fee.admin, fee.receiver
        )));
    }
    let mut legs = vec![own];
    let mut fees = Vec::new();
    if let OwnRequest::Atomic(Some(AtomicParams::AtomicDvpSettle(params))) = request {
        for fee in &params.lp_fees {
            if platform.fee.is_none() {
                missing = Some(FEE_PIN);
            } else if unpinned(&fee.receiver) {
                return Err(ContentRefusal::BadRequest(format!(
                    "the request pays a settle fee to {}, not to the pinned PARTY_FEE",
                    fee.receiver
                )));
            }
            let fee_amount = amount(&fee.amount, "an LP fee amount")?;
            fees.push((&fee.instrument_admin, &fee.instrument_id, fee_amount));
            legs.push(Leg::exact(
                &fee.receiver,
                Some(&fee.instrument_admin),
                Some(&fee.instrument_id),
                fee_amount,
                TRANSFER_KINDS,
            ));
        }
    }
    // Per instrument, the agent's consumed holdings less the unlocked ones it gets are exactly
    // its leg and the signed fees less its proceeds, so LP change never absorbs its own inputs.
    use std::collections::BTreeMap;
    fn tally<'a>(
        totals: &mut BTreeMap<(&'a str, &'a str), Decimal>,
        instrument: (&'a str, &'a str),
        amount: Decimal,
        add: bool,
    ) -> Result<(), ContentRefusal> {
        let total = totals.entry(instrument).or_insert(Decimal::ZERO);
        let next = if add { total.checked_add(amount) } else { total.checked_sub(amount) };
        *total = next.ok_or_else(|| ContentRefusal::BadRequest("the agent's holdings overflow a decimal".to_string()))?;
        Ok(())
    }
    let mut lost = BTreeMap::new();
    let mut owed = BTreeMap::new();
    for h in &facts.consumed {
        tally(&mut lost, (&h.instrument_admin, &h.instrument_id), h.amount, true)?;
    }
    for h in facts.inflows.iter().filter(|h| !h.locked) {
        tally(&mut lost, (&h.instrument_admin, &h.instrument_id), h.amount, false)?;
    }
    tally(&mut owed, (pays.0, pays.1), pays.2, true)?;
    tally(&mut owed, (gets.0, gets.1), gets.2, false)?;
    for &(admin, id, fee) in &fees {
        tally(&mut owed, (admin, id), fee, true)?;
    }
    for instrument in owed.keys() {
        lost.entry(*instrument).or_insert(Decimal::ZERO);
    }
    let unbalanced = lost.iter().find(|(instrument, have)| owed.get(*instrument).copied().unwrap_or(Decimal::ZERO) != **have);
    if let Some(((admin, id), have)) = unbalanced {
        let want = owed.get(&(*admin, *id)).copied().unwrap_or(Decimal::ZERO);
        return Err(ContentRefusal::BadRequest(format!(
            "the agent's {}@{} holdings drop by {have}, not by its leg and fees less its proceeds, {want}",
            clean(id),
            clean(admin)
        )));
    }
    let settle_is_the_request = facts.roots.len() == 1
        && facts.roots.first().is_some_and(|r| {
            r.choice == SETTLE_CHOICE && r.template == VENUE_TEMPLATE && r.contract_id == *venue_cid
        })
        && facts.atomic_settle.as_ref().is_some_and(|s| {
            let mut have = s.user_input_holding_cids.clone();
            let mut want = user_input_holding_cids.clone();
            have.sort();
            want.sort();
            s.quote_id == *quote_id
                && s.user == agent
                && s.base_amount == base
                && s.quote_amount == quote
                && s.side == if buy { QuoteSide::Buy } else { QuoteSide::Sell }
                && have == want
        });
    if settle_is_the_request {
        legs.push(Leg { amount: None, ..lp_change });
    }
    Ok((legs, missing))
}

/// The legs of the agent's own multicall operations; an accept or allocation pays only
/// the leg of the DvP terms the agent recorded.
fn multicall_legs(
    agent: &str,
    facts: &TxFacts,
    params: &Params,
    terms: Option<&ExpectedDvpTerms>,
) -> Result<Vec<Leg>, ContentRefusal> {
    let Params::ExecuteMulticall(params) = params else {
        return Ok(Vec::new());
    };
    let mut legs = Vec::new();
    for op in params.operations.iter().filter_map(|o| o.op.as_ref()) {
        match op {
            McOp::BatchTransfer(batch) => {
                for t in &batch.targets {
                    legs.push(Leg::exact(
                        &t.receiver,
                        Some(&batch.instrument_admin),
                        Some(&batch.instrument_id),
                        amount(&t.amount, "a batch transfer amount")?,
                        TRANSFER_KINDS,
                    ));
                }
            }
            McOp::Transfer(t) => {
                if let Some(d) = t.transfer.as_ref().filter(|d| d.sender == agent) {
                    legs.push(Leg::exact(
                        &d.receiver,
                        Some(&d.instrument_admin),
                        Some(&d.instrument_id),
                        amount(&d.amount, "a transfer amount")?,
                        TRANSFER_KINDS,
                    ));
                }
            }
            McOp::BatchPay(pay) => {
                legs.extend(cc_payment_legs(pay.targets.iter().map(|t| (t.receiver.as_str(), t.amount.as_str())))?);
            }
            McOp::Allocate(a) => legs.extend(allocate_legs(agent, facts, &a.proposal_id, terms)?),
            McOp::AcceptDvp(a) => legs.extend(allocate_legs(agent, facts, &a.proposal_id, terms)?),
            McOp::AcceptDvpAndAllocate(a) => legs.extend(allocate_legs(agent, facts, &a.proposal_id, terms)?),
            McOp::AcceptTransferInstruction(_)
            | McOp::WithdrawAllocation(_)
            | McOp::ProposeDvp(_)
            | McOp::CreateTransferPreapproval(_)
            | McOp::CreateUserServiceRequest(_) => {}
        }
    }
    Ok(legs)
}

/// How a CIP-56 transfer to another party stands toward the traffic-fee pin.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TrafficFeeLeg {
    /// Not a traffic purchase: an ordinary transfer.
    Ordinary,
    /// Pays an open purchase of this process to the pinned party: a Holding only.
    Purchase,
    /// Pays an open purchase while the pin is unset: a Holding only, then refused for the pin.
    Unpinned,
}

/// A leg to the traffic-fee pin pays one of this process's open purchases, whose reference
/// the transaction carries as a memo; an open purchase is paid to the pin alone.
fn traffic_fee_leg(
    platform: &PlatformParties,
    receiver: &str,
    reference: Option<&str>,
    facts: &TxFacts,
) -> Result<TrafficFeeLeg, ContentRefusal> {
    let open = reference.filter(|r| is_open_traffic_purchase(r));
    let named = |reference: &str| {
        if facts.memos.iter().any(|memo| memo == reference) {
            Ok(())
        } else {
            Err(ContentRefusal::BadRequest(
                "the transfer to the traffic-fee party does not carry its purchase reference as its memo".to_string(),
            ))
        }
    };
    match (platform.traffic_fee.as_deref(), open) {
        (Some(pin), Some(reference)) if pin == receiver => named(reference).map(|()| TrafficFeeLeg::Purchase),
        (Some(pin), None) if pin == receiver => Err(ContentRefusal::BadRequest(format!(
            "a transfer to the traffic-fee party ({TRAFFIC_FEE_PIN}) must pay an open traffic purchase of this agent"
        ))),
        (Some(_), Some(_)) => Err(ContentRefusal::BadRequest(format!(
            "an open traffic purchase is paid only to the traffic-fee party ({TRAFFIC_FEE_PIN})"
        ))),
        (None, Some(reference)) => named(reference).map(|()| TrafficFeeLeg::Unpinned),
        (Some(_), None) | (None, None) => Ok(TrafficFeeLeg::Ordinary),
    }
}

/// Everything the request explains, by operation; anything else is refused.
fn expected_legs(
    agent: &str,
    platform: &PlatformParties,
    expectation: &OperationExpectation,
    request: OwnRequest<'_>,
    facts: &TxFacts,
) -> Result<(Vec<Leg>, Option<&'static str>), ContentRefusal> {
    use OperationExpectation as E;
    let ledger_params = match request {
        OwnRequest::Ledger(params) => params,
        OwnRequest::Atomic(_) => None,
    };
    let mut missing = None;
    let legs = match expectation {
        E::TransferCc { receiver_party, amount: a, .. } => {
            vec![Leg::exact(receiver_party, None, Some(AMULET), amount(a, "the transfer amount")?, TRANSFER_KINDS)]
        }
        E::TransferCip56 { sender_party, receiver_party, instrument_id, instrument_admin, amount: a, .. } => {
            if receiver_party == sender_party {
                Vec::new()
            } else {
                let leg = Leg::exact(
                    receiver_party,
                    Some(instrument_admin),
                    Some(instrument_id),
                    amount(a, "the transfer amount")?,
                    TRANSFER_KINDS,
                );
                let reference = match ledger_params {
                    Some(Params::TransferCip56(p)) => p.reference.as_deref(),
                    _ => None,
                };
                match traffic_fee_leg(platform, receiver_party, reference, facts)? {
                    TrafficFeeLeg::Ordinary => vec![leg],
                    TrafficFeeLeg::Purchase => vec![Leg { kinds: HOLDING_KINDS, ..leg }],
                    TrafficFeeLeg::Unpinned => {
                        missing = Some(TRAFFIC_FEE_PIN);
                        vec![Leg { to: Recipient::Unpinned, kinds: HOLDING_KINDS, ..leg }]
                    }
                }
            }
        }
        E::PrepayTraffic { amount: a, .. } => {
            let leg = Leg::exact("", None, Some(AMULET), amount(a, "the traffic amount")?, TRANSFER_KINDS);
            let to = match &platform.prepaid_traffic {
                Some(party) => Recipient::Party(party.clone()),
                None => {
                    missing = Some(PREPAID_TRAFFIC_PIN);
                    Recipient::Unpinned
                }
            };
            vec![Leg { to, ..leg }]
        }
        E::PayFee { .. } => {
            let to = match &platform.fee {
                Some(party) => Recipient::Party(party.clone()),
                None => {
                    missing = Some(FEE_PIN);
                    Recipient::Unpinned
                }
            };
            vec![Leg { to, instrument_admin: None, instrument_id: None, amount: None, kinds: ANY_KIND }]
        }
        E::AcceptDvp { .. } => accept_dvp_legs(agent, facts, expectation)?,
        E::Allocate { proposal_id, terms, .. } => allocate_legs(agent, facts, proposal_id, terms.as_ref())?,
        E::ExecuteMulticall { terms, .. } => match ledger_params {
            Some(params) => multicall_legs(agent, facts, params, terms.as_ref())?,
            None => Vec::new(),
        },
        E::BatchPayCc { targets, .. } => {
            cc_payment_legs(targets.iter().map(|t| (t.receiver.as_str(), t.amount.as_str())))?
        }
        E::AtomicDvpSettle { .. } => {
            let (legs, pin) = settle_legs(agent, facts, expectation, request, platform)?;
            missing = pin;
            legs
        }
        E::RequestRecurringPrepaid { app_party, amount: a, .. } => {
            let mut legs = vec![Leg::exact(app_party, None, None, amount(a, "the payment amount")?, TRANSFER_KINDS)];
            if let Some(Params::RequestRecurringPrepaid(p)) = ledger_params {
                legs.push(Leg {
                    to: Recipient::LockHolders,
                    ..Leg::exact(app_party, None, None, amount(&p.locked_amount, "the locked amount")?, LOCK_KINDS)
                });
            }
            legs
        }
        E::RequestRecurringPayasyougo { app_party, amount: a, .. } => {
            vec![Leg::exact(app_party, None, None, amount(a, "the payment amount")?, TRANSFER_KINDS)]
        }
        E::LockHoldings { amount: a, instrument_id, .. } => vec![Leg {
            to: Recipient::LockHolders,
            ..Leg::exact("", None, Some(instrument_id), amount(a, "the lock amount")?, LOCK_KINDS)
        }],
        E::ResizeLock { new_amount, .. } => vec![Leg {
            to: Recipient::LockHolders,
            ..Leg::exact("", None, None, amount(new_amount, "the lock amount")?, LOCK_KINDS)
        }],
        E::UsdcxBurn { amount: a, destination_recipient, .. } => {
            vec![Leg::exact(destination_recipient, None, None, amount(a, "the burn amount")?, BURN_KINDS)]
        }
        // Moves nothing to others: merges, splits, venue and ticket upkeep, requests, acceptances.
        E::ProposeDvp { .. }
        | E::CancelDvpProposal { .. }
        | E::RejectDvpProposal { .. }
        | E::RequestPreapproval { .. }
        | E::RequestUserService { .. }
        | E::AcceptCip56 { .. }
        | E::SplitCc { .. }
        | E::ProcessLockUnlockRequests { .. }
        | E::TerminateLock { .. }
        | E::IssueTickets { .. }
        | E::SplitHoldings { .. }
        | E::CreateAtomicDvpVenue { .. }
        | E::UpdateVenueKey { .. }
        | E::RetireVenue { .. }
        | E::CancelTickets { .. }
        | E::UsdcxRequestAgreement { .. }
        | E::UsdcxMint { .. }
        | E::UsdcxReclaimHolding { .. }
        | E::UsdcxUpdatePreApproval { .. }
        | E::UsdcxTerminateAgreement { .. } => Vec::new(),
    };
    Ok((legs, missing))
}

/// The multicall and lock templates, as `module:entity`.
const MULTICALL_TEMPLATE: &str = "MultiCall:MultiCall";
const LOCK_SERVICE_TEMPLATE: &str = "Lock:LockService";
const LOCK_CONTROLLER_TEMPLATE: &str = "Lock:LockController";
/// The most roots a root refusal names.
const MAX_NAMED_ROOTS: usize = 3;

/// The one root exercise the SDK command builder submits for the operation: its template,
/// choice, and contract when the expectation names it; `None` for the other operations.
fn expected_root(expectation: &OperationExpectation) -> Option<(&'static str, &'static str, Option<&str>)> {
    use OperationExpectation as E;
    let root = match expectation {
        E::SplitHoldings { .. } => (SERVICE_TEMPLATE, "AtomicDVPService_SplitHoldings", None),
        E::IssueTickets { .. } => (SERVICE_TEMPLATE, "AtomicDVPService_IssueTickets", None),
        E::CancelTickets { .. } => (SERVICE_TEMPLATE, "AtomicDVPService_CancelTickets", None),
        E::CreateAtomicDvpVenue { .. } => (SERVICE_TEMPLATE, "AtomicDVPService_CreateVenue", None),
        E::UpdateVenueKey { venue_cid, .. } => (VENUE_TEMPLATE, "AtomicDVP_UpdateKey", Some(venue_cid.as_str())),
        E::RetireVenue { venue_cid, .. } => (VENUE_TEMPLATE, "AtomicDVP_Retire", Some(venue_cid.as_str())),
        E::ExecuteMulticall { .. } => (MULTICALL_TEMPLATE, "Execute_MultiCall", None),
        E::LockHoldings { .. } => (LOCK_SERVICE_TEMPLATE, "LockHoldings", None),
        E::ProcessLockUnlockRequests { .. } => (LOCK_CONTROLLER_TEMPLATE, "ProcessLockUnlockRequests", None),
        E::ResizeLock { .. } => (LOCK_CONTROLLER_TEMPLATE, "ResizeLock", None),
        E::TerminateLock { .. } => (LOCK_CONTROLLER_TEMPLATE, "Terminate", None),
        E::PayFee { .. }
        | E::ProposeDvp { .. }
        | E::AcceptDvp { .. }
        | E::Allocate { .. }
        | E::CancelDvpProposal { .. }
        | E::RejectDvpProposal { .. }
        | E::TransferCc { .. }
        | E::PrepayTraffic { .. }
        | E::RequestPreapproval { .. }
        | E::RequestRecurringPrepaid { .. }
        | E::RequestRecurringPayasyougo { .. }
        | E::RequestUserService { .. }
        | E::TransferCip56 { .. }
        | E::AcceptCip56 { .. }
        | E::SplitCc { .. }
        | E::BatchPayCc { .. }
        | E::AtomicDvpSettle { .. }
        | E::UsdcxRequestAgreement { .. }
        | E::UsdcxMint { .. }
        | E::UsdcxBurn { .. }
        | E::UsdcxReclaimHolding { .. }
        | E::UsdcxUpdatePreApproval { .. }
        | E::UsdcxTerminateAgreement { .. } => return None,
    };
    Some(root)
}

/// Refuses a transaction that is not exactly one root node, an exercise that fits `expected`.
fn check_root(
    operation: &'static str,
    (template, choice, contract): (&str, &str, Option<&str>),
    facts: &TxFacts,
) -> Result<(), ContentRefusal> {
    let fits = |r: &ExerciseFact| {
        r.template == template && r.choice == choice && contract.is_none_or(|c| r.contract_id == c)
    };
    if facts.root_nodes == 1 && facts.roots.len() == 1 && facts.roots.iter().all(fits) {
        return Ok(());
    }
    Err(ContentRefusal::RootMismatch {
        operation,
        root_nodes: facts.root_nodes,
        roots: facts.roots.iter().take(MAX_NAMED_ROOTS).cloned().collect(),
    })
}

/// Refuses any venue the request does not ask for: only a venue creation or key update
/// creates one, for this agent, under the requested key and terms.
fn check_venues(
    agent: &str,
    operation: &'static str,
    expectation: &OperationExpectation,
    request: OwnRequest<'_>,
    facts: &TxFacts,
) -> Result<(), ContentRefusal> {
    use OperationExpectation as E;
    let refuse = |term| Err(ContentRefusal::VenueMismatch { operation, venues: facts.venues.len(), term });
    let (key, pair_name) = match expectation {
        E::CreateAtomicDvpVenue { quote_public_key_spki_hex, pair_name, .. } => {
            (quote_public_key_spki_hex, Some(pair_name))
        }
        E::UpdateVenueKey { new_key_spki_hex, .. } => (new_key_spki_hex, None),
        _ if facts.venues.is_empty() => return Ok(()),
        _ => return refuse("count"),
    };
    let [venue] = facts.venues.as_slice() else {
        return refuse("count");
    };
    let terms = &venue.terms;
    if terms.lp != agent {
        return refuse("lp");
    }
    // The venue compares quote keys lowercased.
    if !venue.quote_public_key.eq_ignore_ascii_case(key) {
        return refuse("quote key");
    }
    if pair_name.is_some_and(|p| *p != terms.pair_name) {
        return refuse("pair name");
    }
    if let OwnRequest::Atomic(Some(AtomicParams::CreateAtomicDvpVenue(p))) = request {
        if terms.base.admin != p.base_instrument_admin || terms.base.id != p.base_instrument_id {
            return refuse("base instrument");
        }
        if terms.quote.admin != p.quote_instrument_admin || terms.quote.id != p.quote_instrument_id {
            return refuse("quote instrument");
        }
    }
    Ok(())
}

/// The whole-transaction check of a linked agent, before any signature that no command
/// directs: such a transaction never carries a directed (`ctl-`) command id.
pub fn check_before_signing(
    agent: &str,
    platform: &PlatformParties,
    expectation: &OperationExpectation,
    request: OwnRequest<'_>,
    verification: &VerificationResult,
    facts: &Result<TxFacts, String>,
) -> Result<(), ContentRefusal> {
    check_content(agent, platform, expectation, request, verification, facts, None)
}

/// [`check_before_signing`] for a transaction `command` directs: it carries exactly the
/// command's Canton command id.
pub fn check_before_signing_directed(
    agent: &str,
    platform: &PlatformParties,
    expectation: &OperationExpectation,
    request: OwnRequest<'_>,
    verification: &VerificationResult,
    facts: &Result<TxFacts, String>,
    command: &Command,
) -> Result<(), ContentRefusal> {
    check_content(agent, platform, expectation, request, verification, facts, Some(command))
}

fn check_content(
    agent: &str,
    platform: &PlatformParties,
    expectation: &OperationExpectation,
    request: OwnRequest<'_>,
    verification: &VerificationResult,
    facts: &Result<TxFacts, String>,
    directed: Option<&Command>,
) -> Result<(), ContentRefusal> {
    if verification.hash_check != HashCheck::Match || verification.computed_hash == [0u8; 32] {
        return Err(ContentRefusal::HashNotMatched);
    }
    let facts = facts.as_ref().map_err(|e| ContentRefusal::Unreadable(e.clone()))?;
    if facts.act_as.len() != 1 || facts.act_as.first().map(String::as_str) != Some(agent) {
        return Err(ContentRefusal::ActAs(facts.act_as.clone()));
    }
    if !facts.unmodelled.is_empty() {
        return Err(ContentRefusal::Unmodelled(facts.unmodelled.clone()));
    }
    let operation = crate::control_survey::operation_kind(expectation);
    if let Some(root) = expected_root(expectation) {
        check_root(operation, root, facts)?;
    }
    check_venues(agent, operation, expectation, request, facts)?;
    check_command_id(directed, &facts.command_id).map_err(|e| {
        ContentRefusal::BadRequest(format!("the transaction's command id {:?} is refused: {}", facts.command_id, e.code_name()))
    })?;
    let (legs, missing_pin) = expected_legs(agent, platform, expectation, request, facts)?;
    let mut used = vec![false; legs.len()];
    for flow in facts.outflows.iter().filter(|f| f.to != agent) {
        let slot = legs
            .iter()
            .zip(used.iter_mut())
            .find(|(leg, used)| leg.matches(flow) && (leg.amount.is_none() || !**used));
        match slot {
            Some((_, used)) => *used = true,
            None => {
                return Err(ContentRefusal::UnexpectedOutflow { operation, flow: flow.clone() });
            }
        }
    }
    match missing_pin {
        Some(pin) => Err(ContentRefusal::PinMissing { operation, pin }),
        None => Ok(()),
    }
}

/// What one directed signature is bound to: the state read under the control lock, the
/// command as its controller signed it, and the agent's own evaluation context.
pub struct DirectedSignature<'a> {
    pub state: &'a ControlState,
    pub now: UtcTime,
    /// The signed command bytes.
    pub command: &'a [u8],
    pub envelope: &'a ProofEnvelope,
    pub ctx: &'a EvalContext<'a>,
}

/// Why a directed signature was refused before it was made.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignatureRefusal {
    /// The content check every linked signature passes.
    Content(ContentRefusal),
    /// The crate's binding of the command to the transaction, or the command and the rules.
    Binding(BindingRefusal),
    /// A package outside the rules in force.
    Package(PackageId),
    /// The package ids of the transaction could not be read.
    Packages(String),
}

impl SignatureRefusal {
    /// The receipt's answer: (refused rather than failed, code, name).
    pub fn receipt_code(&self) -> (bool, u16, &'static str) {
        let content = agent_control::CommandFailure::ContentRefused;
        match self {
            Self::Content(_) | Self::Packages(_) => (false, content.code(), content.code_name()),
            Self::Binding(BindingRefusal::Binding(e)) => (false, e.failure().code(), e.failure().code_name()),
            Self::Binding(BindingRefusal::Directed(d)) => (true, d.code(), d.code_name()),
            Self::Package(_) => {
                let reason = ReasonCode::PackageNotAllowed;
                (true, reason.as_u16(), reason.code_name())
            }
        }
    }
}

impl fmt::Display for SignatureRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Content(refusal) => write!(f, "{refusal}"),
            Self::Binding(BindingRefusal::Binding(e)) => {
                write!(f, "the transaction is not the one the command directs: {}", e.code_name())
            }
            Self::Binding(BindingRefusal::Directed(d)) => write!(f, "the command is refused: {}", d.code_name()),
            Self::Package(id) => write!(f, "package {id} is outside the rules in force"),
            Self::Packages(reason) => write!(f, "the transaction's packages are unreadable: {}", clean(reason)),
        }
    }
}

impl std::error::Error for SignatureRefusal {}

/// The packages the rule judges: every node's template and interface package.
fn enforced_packages(prepared_transaction: &[u8]) -> Result<BTreeSet<PackageId>, SignatureRefusal> {
    let ids = tx_verifier::facts::package_ids(prepared_transaction)
        .map_err(|e| SignatureRefusal::Packages(e.to_string()))?;
    ids.enforced
        .iter()
        .map(|id| PackageId::parse(id).map_err(|_| SignatureRefusal::Packages(format!("package id {id:?}"))))
        .collect()
}

/// Why the packages of a signature were refused (`package_not_allowed`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PackageRefusal {
    /// A package outside `[vetted_packages]`.
    Local(PackageId),
    /// A package outside the packages rule of the policy in force.
    Policy(PackageId),
    /// The package ids could not be read, so a selection cannot be checked.
    Unreadable(String),
    /// No local hash matched the server's, so the checked bytes need not be the signed ones.
    HashUnmatched(UnmatchedHash),
}

/// What the hash check saw instead of a match.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnmatchedHash {
    /// The local hash differs from the server's.
    Mismatch,
    /// No local hash was computed, for this reason.
    Uncomputed(String),
}

impl PackageRefusal {
    /// The refused package, when the ids were read.
    pub fn package(&self) -> Option<&PackageId> {
        match self {
            Self::Local(id) | Self::Policy(id) => Some(id),
            Self::Unreadable(_) | Self::HashUnmatched(_) => None,
        }
    }

    /// The same refusal as a directed signature's binding gives it, for its receipt.
    pub fn signature_refusal(&self) -> SignatureRefusal {
        match self {
            Self::Local(id) | Self::Policy(id) => SignatureRefusal::Package(*id),
            Self::Unreadable(reason) => SignatureRefusal::Packages(reason.clone()),
            Self::HashUnmatched(UnmatchedHash::Mismatch) => {
                SignatureRefusal::Packages("the transaction hash did not match".to_string())
            }
            Self::HashUnmatched(UnmatchedHash::Uncomputed(_)) => {
                SignatureRefusal::Packages("the transaction hash was not computed".to_string())
            }
        }
    }
}

impl fmt::Display for PackageRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = ReasonCode::PackageNotAllowed.code_name();
        match self {
            Self::Local(id) => write!(f, "{code}: package {id} is outside [vetted_packages]"),
            Self::Policy(id) => write!(f, "{code}: package {id} is outside the packages rule of the policy in force"),
            Self::Unreadable(reason) => write!(f, "{code}: the transaction's packages are unreadable: {}", clean(reason)),
            Self::HashUnmatched(UnmatchedHash::Mismatch) => write!(
                f,
                "{code}: the local transaction hash does not match the server's, so its packages are unverified"
            ),
            Self::HashUnmatched(UnmatchedHash::Uncomputed(reason)) => {
                let reason: String = reason.chars().take(MAX_REFUSAL_REASON_CHARS).collect();
                let reason = clean(&reason);
                write!(f, "{code}: the local transaction hash was not computed ({reason}), so its packages are unverified")
            }
        }
    }
}

/// Characters of an uncomputed hash's reason shown in its refusal.
const MAX_REFUSAL_REASON_CHARS: usize = 160;

impl std::error::Error for PackageRefusal {}

/// Every template and interface package must be in `[vetted_packages]` and in `policy`'s packages
/// rule, each when it selects, on bytes whose hash matched; neither selecting reads nothing.
pub fn check_signature_packages(
    prepared_transaction: &[u8],
    hash_check: &HashCheck,
    local: &agent_logic::config::VettedPackages,
    policy: Option<&agent_control::Rules>,
) -> Result<(), PackageRefusal> {
    let local = match local {
        agent_logic::config::VettedPackages::All => None,
        agent_logic::config::VettedPackages::Selected(ids) => Some(ids),
    };
    let policy = policy.filter(|rules| !rules.packages.any);
    if local.is_none() && policy.is_none() {
        return Ok(());
    }
    // Otherwise the server hash is signed, which need not be of the bytes read here
    match hash_check {
        HashCheck::Match => {}
        HashCheck::Mismatch { .. } => return Err(PackageRefusal::HashUnmatched(UnmatchedHash::Mismatch)),
        HashCheck::Uncomputed { reason } => {
            return Err(PackageRefusal::HashUnmatched(UnmatchedHash::Uncomputed(reason.clone())));
        }
    }
    let used = enforced_packages(prepared_transaction).map_err(|e| match e {
        SignatureRefusal::Packages(reason) => PackageRefusal::Unreadable(reason),
        other => PackageRefusal::Unreadable(other.to_string()),
    })?;
    if let Some(id) = local.and_then(|ids| used.iter().find(|id| !ids.contains(*id))) {
        return Err(PackageRefusal::Local(*id));
    }
    match policy {
        Some(rules) => check_packages(rules, &used).map_err(PackageRefusal::Policy),
        None => Ok(()),
    }
}

/// The crate's end-to-end binding of one directed operation.
type Authorize<'a> = &'a dyn Fn(
    &ControlState,
    UtcTime,
    &[u8],
    &ProofEnvelope,
    &DirectedTx<'_>,
    &EvalContext<'_>,
) -> Result<DirectedAuthorization, BindingRefusal>;

/// What a directed signature is checked on: the agent's own request and the locally
/// hashed bytes about to be signed, with what was read from them.
#[derive(Clone, Copy)]
pub struct Prepared<'a> {
    pub expectation: &'a OperationExpectation,
    pub request: OwnRequest<'a>,
    pub verification: &'a VerificationResult,
    pub facts: &'a Result<TxFacts, String>,
    pub prepared_transaction: &'a [u8],
}

/// The content check, the crate's binding, then the packages rule in force.
fn check_directed(
    agent: &str,
    platform: &PlatformParties,
    prepared: &Prepared<'_>,
    directed: &DirectedSignature<'_>,
    venue_cid: Option<&str>,
    authorize: Authorize<'_>,
) -> Result<DirectedAuthorization, SignatureRefusal> {
    let command = Command::decode(directed.command).map_err(|e| {
        SignatureRefusal::Binding(BindingRefusal::Directed(agent_control::DirectedRefusal::Command(
            CommandError::Canon(e),
        )))
    })?;
    let Prepared { expectation, request, verification, facts, prepared_transaction } = *prepared;
    check_before_signing_directed(agent, platform, expectation, request, verification, facts, &command)
        .map_err(SignatureRefusal::Content)?;
    let facts = facts
        .as_ref()
        .map_err(|e| SignatureRefusal::Content(ContentRefusal::Unreadable(e.clone())))?;
    let coverage = if verification.hash_check == HashCheck::Match { Coverage::Fields } else { Coverage::Unverified };
    let tx = DirectedTx { facts, coverage, venue_cid };
    let authorization = authorize(directed.state, directed.now, directed.command, directed.envelope, &tx, directed.ctx)
        .map_err(SignatureRefusal::Binding)?;
    let used = enforced_packages(prepared_transaction)?;
    check_packages(directed.state.rules_at(directed.now).rules(), &used).map_err(SignatureRefusal::Package)?;
    Ok(authorization)
}

/// The directed transfer binding, on the locally hashed bytes about to be signed: the
/// content check, the crate's end-to-end binding, then the packages rule in force.
#[allow(clippy::too_many_arguments)]
pub fn check_directed_transfer(
    agent: &str,
    platform: &PlatformParties,
    expectation: &OperationExpectation,
    request: OwnRequest<'_>,
    verification: &VerificationResult,
    facts: &Result<TxFacts, String>,
    prepared_transaction: &[u8],
    directed: &DirectedSignature<'_>,
) -> Result<DirectedAuthorization, SignatureRefusal> {
    let prepared = Prepared { expectation, request, verification, facts, prepared_transaction };
    check_directed(agent, platform, &prepared, directed, None, &authorize_directed_transfer)
}

/// The directed swap binding on the locally hashed bytes: the content check, the crate's
/// end-to-end swap binding on the venue the agent requested, then the packages rule.
pub fn check_directed_swap(
    agent: &str,
    platform: &PlatformParties,
    prepared: &Prepared<'_>,
    directed: &DirectedSignature<'_>,
    venue_cid: &str,
) -> Result<DirectedAuthorization, SignatureRefusal> {
    check_directed(agent, platform, prepared, directed, Some(venue_cid), &authorize_directed_swap)
}

/// The directed burn binding on the locally hashed bytes: the content check, the crate's
/// end-to-end burn binding with the bridge's USDCx pinned, then the packages rule.
pub fn check_directed_usdcx_burn(
    agent: &str,
    platform: &PlatformParties,
    prepared: &Prepared<'_>,
    directed: &DirectedSignature<'_>,
    usdcx: &InstrumentRef,
) -> Result<DirectedAuthorization, SignatureRefusal> {
    let authorize = |state: &ControlState,
                     now: UtcTime,
                     bytes: &[u8],
                     envelope: &ProofEnvelope,
                     tx: &DirectedTx<'_>,
                     ctx: &EvalContext<'_>| {
        authorize_directed_usdcx_burn(state, now, bytes, envelope, tx, ctx, Some(usdcx))
    };
    check_directed(agent, platform, prepared, directed, None, &authorize)
}

#[cfg(test)] #[path = "intent_captured_tests.rs"] mod captured_tests;
#[cfg(test)]
mod tests {
    use super::*;
    use orderbook_proto::ledger::{
        ExecuteMultiCallParams, McAcceptDvpAndAllocate, McBatchPay, McBatchTransfer, McPaymentTarget,
        McTransferTarget, MultiCallOp,
    };
    use tx_verifier::facts::AllocationFact;
    use tx_verifier::{BatchPayTarget, ExpectedQuantity};
    use orderbook_proto::rfqv2::{AtomicDvpSettleParams, AtomicFeeSpec};
    use tx_verifier::Coverage;
    use tx_verifier::facts::{CreatedVenue, ExerciseFact, Instrument, Quantity, SettleFacts, VenueTerms};

    const ME: &str = "agent::1220aa";
    const BOB: &str = "bob::1220bb";
    const EVE: &str = "eve::1220ee";
    const DSO: &str = "dso::1220dd";
    const FEE: &str = "fee::1220ff";
    const TRAFFIC: &str = "traffic::1220cc";

    fn dec(s: &str) -> Decimal {
        Decimal::from_str_exact(s).unwrap()
    }

    fn flow(to: &str, admin: &str, id: &str, amount: &str, kind: FlowKind) -> ValueFlow {
        ValueFlow { to: to.into(), instrument_admin: admin.into(), instrument_id: id.into(), amount: dec(amount), kind }
    }

    fn cc(to: &str, amount: &str) -> ValueFlow {
        flow(to, DSO, AMULET, amount, FlowKind::Holding)
    }

    fn facts(outflows: Vec<ValueFlow>) -> TxFacts {
        TxFacts { act_as: vec![ME.into()], outflows, ..TxFacts::default() }
    }

    /// `f` run as the one root exercise `choice` of `template` on `cid`.
    fn rooted(f: TxFacts, template: &str, choice: &str, cid: &str) -> TxFacts {
        let root = ExerciseFact { template: template.into(), choice: choice.into(), contract_id: cid.into() };
        TxFacts { roots: vec![root], root_nodes: 1, ..f }
    }

    /// `f` run as one multicall, the root every ledger-service multicall has.
    fn in_multicall(f: TxFacts) -> TxFacts {
        rooted(f, "MultiCall:MultiCall", "Execute_MultiCall", "mc1")
    }

    /// Each operation that runs one root exercise, with the template, choice and contract of
    /// the root its SDK command builder submits.
    fn one_root_operations() -> Vec<(OperationExpectation, &'static str, &'static str, &'static str)> {
        const SERVICE: &str = "AtomicDVP:AtomicDVPService";
        const CONTROLLER: &str = "Lock:LockController";
        let me = || ME.to_string();
        vec![
            (
                OperationExpectation::SplitHoldings { lp_party: me(), instrument_id: "TOK".into(), split_count: 2, input_cids: vec!["h1".into()] },
                SERVICE,
                "AtomicDVPService_SplitHoldings",
                "svc",
            ),
            (OperationExpectation::IssueTickets { lp_party: me(), ticket_count: 2 }, SERVICE, "AtomicDVPService_IssueTickets", "svc"),
            (OperationExpectation::CancelTickets { lp_party: me(), ticket_count: 2 }, SERVICE, "AtomicDVPService_CancelTickets", "svc"),
            (
                OperationExpectation::CreateAtomicDvpVenue { lp_party: me(), pair_name: "TOK-USD".into(), quote_public_key_spki_hex: "00".into() },
                SERVICE,
                "AtomicDVPService_CreateVenue",
                "svc",
            ),
            (
                OperationExpectation::UpdateVenueKey { lp_party: me(), venue_cid: "v1".into(), new_key_spki_hex: "00".into() },
                VENUE_TEMPLATE,
                "AtomicDVP_UpdateKey",
                "v1",
            ),
            (OperationExpectation::RetireVenue { lp_party: me(), venue_cid: "v1".into() }, VENUE_TEMPLATE, "AtomicDVP_Retire", "v1"),
            (OperationExpectation::ExecuteMulticall { party: me(), op_count: 1, terms: None }, "MultiCall:MultiCall", "Execute_MultiCall", "mc1"),
            (
                OperationExpectation::LockHoldings { party: me(), amount: "5".into(), instrument_id: "TOK".into(), context: "c".into() },
                "Lock:LockService",
                "LockHoldings",
                "ls1",
            ),
            (OperationExpectation::ProcessLockUnlockRequests { party: me(), request_count: 1 }, CONTROLLER, "ProcessLockUnlockRequests", "lc1"),
            (OperationExpectation::ResizeLock { party: me(), new_amount: "5".into() }, CONTROLLER, "ResizeLock", "lc1"),
            (OperationExpectation::TerminateLock { party: me() }, CONTROLLER, "Terminate", "lc1"),
        ]
    }

    fn is_root_mismatch(result: &Result<(), ContentRefusal>) -> bool {
        matches!(result, Err(ContentRefusal::RootMismatch { .. }))
    }

    fn is_venue_mismatch(result: &Result<(), ContentRefusal>, expected: &str) -> bool {
        matches!(result, Err(ContentRefusal::VenueMismatch { term, .. }) if *term == expected)
    }

    /// A venue of `lp` for TOK-USD under the quote key `key`.
    fn venue(lp: &str, key: &str) -> CreatedVenue {
        CreatedVenue {
            contract_id: "v2".into(),
            terms: VenueTerms {
                lp: lp.into(),
                provider: DSO.into(),
                pair_name: "TOK-USD".into(),
                base: Instrument { admin: DSO.into(), id: "TOK".into() },
                quote: Instrument { admin: DSO.into(), id: "USD".into() },
            },
            quote_public_key: key.into(),
        }
    }

    /// `f` with the venue `e` asks for, when it asks for one.
    fn with_requested_venue(e: &OperationExpectation, f: TxFacts) -> TxFacts {
        let venues = match e {
            OperationExpectation::CreateAtomicDvpVenue { quote_public_key_spki_hex: key, .. }
            | OperationExpectation::UpdateVenueKey { new_key_spki_hex: key, .. } => vec![venue(ME, key)],
            _ => Vec::new(),
        };
        TxFacts { venues, ..f }
    }

    /// `venues` created under the root the builder of `e`, a venue creation or key update, submits.
    fn venue_tx(e: &OperationExpectation, venues: Vec<CreatedVenue>) -> TxFacts {
        let (template, choice, cid) = match e {
            OperationExpectation::UpdateVenueKey { .. } => (VENUE_TEMPLATE, "AtomicDVP_UpdateKey", "v1"),
            _ => (SERVICE_TEMPLATE, "AtomicDVPService_CreateVenue", "svc"),
        };
        TxFacts { venues, ..rooted(facts(vec![]), template, choice, cid) }
    }

    #[test]
    fn a_venue_is_created_only_as_its_request_asks() {
        let create = OperationExpectation::CreateAtomicDvpVenue {
            lp_party: ME.into(),
            pair_name: "TOK-USD".into(),
            quote_public_key_spki_hex: "30AA".into(),
        };
        let update = OperationExpectation::UpdateVenueKey { lp_party: ME.into(), venue_cid: "v1".into(), new_key_spki_hex: "30bb".into() };
        // The key is compared without regard to case, as the venue compares it.
        for (e, key, other_key) in [(&create, "30aa", "30bb"), (&update, "30BB", "30aa")] {
            assert_eq!(check(e, venue_tx(e, vec![venue(ME, key)])), Ok(()), "{e:?}");
            let refused = |venues: Vec<CreatedVenue>, term: &str| {
                let result = check(e, venue_tx(e, venues));
                assert!(is_venue_mismatch(&result, term), "{e:?}, {term}: {result:?}");
            };
            refused(vec![venue(ME, other_key)], "quote key");
            refused(vec![venue(BOB, key)], "lp");
            refused(vec![], "count");
            refused(vec![venue(ME, key), venue(ME, key)], "count");
        }
        // The requested pair name, and the requested instruments when the request is at hand.
        let mut other_pair = venue(ME, "30aa");
        other_pair.terms.pair_name = "TOK-CC".into();
        assert!(is_venue_mismatch(&check(&create, venue_tx(&create, vec![other_pair])), "pair name"));
        let params = AtomicParams::CreateAtomicDvpVenue(orderbook_proto::rfqv2::CreateAtomicDvpVenueParams {
            pair_name: "TOK-USD".into(),
            base_instrument_id: "TOK".into(),
            base_instrument_admin: DSO.into(),
            quote_instrument_id: "USD".into(),
            quote_instrument_admin: DSO.into(),
            quote_public_key_spki_hex: "30AA".into(),
        });
        let requested = |f: TxFacts| check_with(&create, OwnRequest::Atomic(Some(&params)), f, &pins());
        assert_eq!(requested(venue_tx(&create, vec![venue(ME, "30aa")])), Ok(()));
        let mut other_base = venue(ME, "30aa");
        other_base.terms.base.admin = BOB.into();
        assert!(is_venue_mismatch(&requested(venue_tx(&create, vec![other_base])), "base instrument"));
        let mut other_quote = venue(ME, "30aa");
        other_quote.terms.quote.id = "CC".into();
        assert!(is_venue_mismatch(&requested(venue_tx(&create, vec![other_quote])), "quote instrument"));
        // No other operation creates a venue.
        let tickets = OperationExpectation::IssueTickets { lp_party: ME.into(), ticket_count: 1 };
        let issue = rooted(facts(vec![]), SERVICE_TEMPLATE, "AtomicDVPService_IssueTickets", "svc");
        assert!(is_venue_mismatch(&check(&tickets, TxFacts { venues: vec![venue(ME, "30aa")], ..issue }), "count"));
        let retire = OperationExpectation::RetireVenue { lp_party: ME.into(), venue_cid: "v1".into() };
        let retired = rooted(facts(vec![]), VENUE_TEMPLATE, "AtomicDVP_Retire", "v1");
        assert!(is_venue_mismatch(&check(&retire, TxFacts { venues: vec![venue(ME, "30aa")], ..retired }), "count"));
        let transfer = TxFacts { venues: vec![venue(ME, "30aa")], ..facts(vec![cc(BOB, "1")]) };
        assert!(is_venue_mismatch(&check(&transfer_cc("1"), transfer), "count"));
        // The refusal names the operation, the count and the term.
        let text = check(&create, venue_tx(&create, vec![venue(ME, "30bb")])).unwrap_err().to_string();
        assert!(text.contains("create_atomic_dvp_venue") && text.contains("1 venue(s)") && text.contains("quote key"), "{text}");
    }

    fn matched() -> VerificationResult {
        VerificationResult {
            accepted: true,
            computed_hash: [7u8; 32],
            summary: String::new(),
            warnings: Vec::new(),
            rejection_reason: None,
            burn_holding_cids: Vec::new(),
            hash_check: HashCheck::Match,
            coverage: Coverage::Fields,
            would_refuse: Vec::new(),
        }
    }

    fn pins() -> PlatformParties {
        PlatformParties { fee: Some(FEE.into()), prepaid_traffic: Some(TRAFFIC.into()), traffic_fee: None }
    }

    fn check_with(
        expectation: &OperationExpectation,
        request: OwnRequest<'_>,
        facts: TxFacts,
        platform: &PlatformParties,
    ) -> Result<(), ContentRefusal> {
        check_before_signing(ME, platform, expectation, request, &matched(), &Ok(facts))
    }

    fn check(expectation: &OperationExpectation, facts: TxFacts) -> Result<(), ContentRefusal> {
        check_with(expectation, OwnRequest::Ledger(None), facts, &pins())
    }

    fn transfer_cc(amount: &str) -> OperationExpectation {
        OperationExpectation::TransferCc {
            sender_party: ME.into(),
            receiver_party: BOB.into(),
            amount: amount.into(),
            command_id: "c".into(),
            dso_party: None,
        }
    }

    fn refused_outflow(result: Result<(), ContentRefusal>) -> ValueFlow {
        match result {
            Err(ContentRefusal::UnexpectedOutflow { flow, .. }) => flow,
            other => panic!("expected an unexpected outflow, got {other:?}"),
        }
    }

    #[test]
    fn a_transfer_moves_exactly_its_own_leg() {
        let e = transfer_cc("1.5");
        assert_eq!(check(&e, facts(vec![cc(BOB, "1.5000000000"), cc(ME, "98.5")])), Ok(()));
        // A second root sending more, a wrong amount and a duplicate leg are refused.
        assert_eq!(refused_outflow(check(&e, facts(vec![cc(BOB, "1.5"), cc(EVE, "3.25")]))).to, EVE);
        refused_outflow(check(&e, facts(vec![cc(BOB, "1.6")])));
        refused_outflow(check(&e, facts(vec![cc(BOB, "1.5"), cc(BOB, "1.5")])));
        // Another instrument with the same amount is not the leg.
        refused_outflow(check(&e, facts(vec![flow(BOB, DSO, "USDCx", "1.5", FlowKind::Holding)])));
        let err = check(&e, facts(vec![cc(EVE, "1")])).unwrap_err().to_string();
        assert!(err.contains("content check refused before signing") && err.contains(EVE), "{err}");
    }

    #[test]
    fn hash_act_as_templates_and_readability_are_required() {
        let e = transfer_cc("1");
        let ok = facts(vec![cc(BOB, "1")]);
        let mut mismatch = matched();
        mismatch.hash_check = HashCheck::Mismatch { server_hex: "aa".into(), computed_hex: "bb".into() };
        mismatch.computed_hash = [0u8; 32];
        let r = check_before_signing(ME, &pins(), &e, OwnRequest::Ledger(None), &mismatch, &Ok(ok.clone()));
        assert_eq!(r, Err(ContentRefusal::HashNotMatched));
        let r = check_before_signing(ME, &pins(), &e, OwnRequest::Ledger(None), &matched(), &Err("bad bytes".into()));
        assert_eq!(r, Err(ContentRefusal::Unreadable("bad bytes".into())));
        for act_as in [vec![], vec![ME.to_string(), BOB.to_string()], vec![BOB.to_string()]] {
            let f = TxFacts { act_as: act_as.clone(), ..ok.clone() };
            assert_eq!(check(&e, f), Err(ContentRefusal::ActAs(act_as)));
        }
        let f = TxFacts { unmodelled: vec!["Foo.Bar:Baz".into()], ..ok };
        assert!(matches!(check(&e, f), Err(ContentRefusal::Unmodelled(_))));
    }

    #[test]
    fn each_one_root_operation_passes_only_with_its_own_root() {
        let all = one_root_operations();
        for (e, template, choice, cid) in &all {
            assert_eq!(check(e, with_requested_venue(e, rooted(facts(vec![]), template, choice, cid))), Ok(()), "{e:?}");
            // No root, a second root, or a root node that is not an exercise.
            assert!(is_root_mismatch(&check(e, facts(vec![]))), "{e:?}");
            let mut two = rooted(facts(vec![]), template, choice, cid);
            two.roots.extend(two.roots.clone());
            two.root_nodes = 2;
            assert!(is_root_mismatch(&check(e, two)), "{e:?}");
            let with_create = TxFacts { root_nodes: 2, ..rooted(facts(vec![]), template, choice, cid) };
            assert!(is_root_mismatch(&check(e, with_create)), "{e:?}");
            // The root of every other operation, of a settle, or of another template or choice.
            for (_, other_template, other_choice, other_cid) in all.iter().filter(|o| (o.1, o.2) != (*template, *choice)) {
                let result = check(e, rooted(facts(vec![]), other_template, other_choice, other_cid));
                assert!(is_root_mismatch(&result), "{e:?} with {other_choice}: {result:?}");
            }
            for (t, c) in [(VENUE_TEMPLATE, SETTLE_CHOICE), ("AtomicDVPx:AtomicDVPService", *choice), (*template, "Archive")] {
                let result = check(e, rooted(facts(vec![]), t, c, cid));
                assert!(is_root_mismatch(&result), "{e:?} with {t} {c}: {result:?}");
            }
        }
    }

    #[test]
    fn a_venue_key_update_and_retirement_run_on_the_requested_venue() {
        for (e, template, choice, _) in one_root_operations().into_iter().filter(|o| o.1 == VENUE_TEMPLATE) {
            assert_eq!(check(&e, with_requested_venue(&e, rooted(facts(vec![]), template, choice, "v1"))), Ok(()), "{e:?}");
            assert!(is_root_mismatch(&check(&e, rooted(facts(vec![]), template, choice, "v2"))), "{e:?}");
        }
    }

    #[test]
    fn a_root_mismatch_names_the_operation_and_the_roots() {
        let retire = OperationExpectation::RetireVenue { lp_party: ME.into(), venue_cid: "v1".into() };
        let update_key = rooted(facts(vec![]), VENUE_TEMPLATE, "AtomicDVP_UpdateKey", "v1");
        let refusal = check(&retire, update_key.clone()).unwrap_err();
        let ContentRefusal::RootMismatch { operation, root_nodes, roots } = &refusal else {
            panic!("expected a root mismatch, got {refusal:?}");
        };
        assert_eq!((*operation, *root_nodes), ("retire_venue", 1));
        assert_eq!(roots, &update_key.roots);
        let text = refusal.to_string();
        assert!(text.contains("AtomicDVP:AtomicDVP AtomicDVP_UpdateKey on v1") && text.contains("retire_venue"), "{text}");
        // A key update and a venue creation are not ticket issuance either.
        let tickets = OperationExpectation::IssueTickets { lp_party: ME.into(), ticket_count: 1 };
        assert!(is_root_mismatch(&check(&tickets, update_key)));
        let create_venue = rooted(facts(vec![]), SERVICE_TEMPLATE, "AtomicDVPService_CreateVenue", "svc");
        assert!(is_root_mismatch(&check(&tickets, create_venue)));
        // At most three roots are named.
        let mut many = rooted(facts(vec![]), VENUE_TEMPLATE, "AtomicDVP_Retire", "v1");
        many.roots = vec![many.roots[0].clone(); 5];
        many.root_nodes = 5;
        match check(&retire, many) {
            Err(ContentRefusal::RootMismatch { root_nodes: 5, roots, .. }) => assert_eq!(roots.len(), 3),
            other => panic!("expected a root mismatch, got {other:?}"),
        }
    }

    #[test]
    fn merges_and_splits_move_nothing_to_others() {
        let split = OperationExpectation::SplitCc { party: ME.into(), output_amounts: vec!["1".into()], amulet_cids: vec![], dso_party: None };
        assert_eq!(check(&split, facts(vec![cc(ME, "1")])), Ok(()));
        refused_outflow(check(&split, facts(vec![cc(EVE, "1")])));
        let merge = OperationExpectation::TransferCip56 {
            sender_party: ME.into(),
            receiver_party: ME.into(),
            instrument_id: "TOK".into(),
            instrument_admin: "reg::1220ab".into(),
            amount: "5".into(),
            command_id: None,
            input_holding_cids: vec![],
        };
        assert_eq!(check(&merge, facts(vec![flow(ME, "reg::1220ab", "TOK", "5", FlowKind::PendingTransfer)])), Ok(()));
        refused_outflow(check(&merge, facts(vec![flow(EVE, "reg::1220ab", "TOK", "5", FlowKind::Holding)])));
    }

    #[test]
    fn platform_parties_count_only_for_fee_and_traffic_operations() {
        let traffic = OperationExpectation::PrepayTraffic { sender_party: ME.into(), amount: "20".into(), command_id: "c".into(), receiver_party: None, dso_party: None };
        assert_eq!(check(&traffic, facts(vec![cc(TRAFFIC, "20")])), Ok(()));
        refused_outflow(check(&traffic, facts(vec![cc(EVE, "20")])));
        refused_outflow(check(&traffic, facts(vec![cc(TRAFFIC, "21")])));
        // Without the pin the top-up is refused for that alone; anything else wrong still refuses as such.
        let none = PlatformParties::default();
        let unpinned = check_with(&traffic, OwnRequest::Ledger(None), facts(vec![cc(TRAFFIC, "20")]), &none);
        assert_eq!(unpinned, Err(ContentRefusal::PinMissing { operation: "prepay_traffic", pin: PREPAID_TRAFFIC_PIN }));
        let text = unpinned.unwrap_err().to_string();
        assert!(text.contains("PARTY_PREPAID_TRAFFIC is not set"), "{text}");
        refused_outflow(check_with(&traffic, OwnRequest::Ledger(None), facts(vec![cc(TRAFFIC, "20"), cc(EVE, "1")]), &none));
        refused_outflow(check_with(&traffic, OwnRequest::Ledger(None), facts(vec![cc(TRAFFIC, "21")]), &none));
        let fee = OperationExpectation::PayFee {
            sender_party: ME.into(),
            fee_party: EVE.into(),
            proposal_id: "p".into(),
            fee_type: "dvp".into(),
        };
        assert_eq!(check(&fee, facts(vec![cc(FEE, "0.3"), cc(FEE, "0.1")])), Ok(()));
        refused_outflow(check(&fee, facts(vec![cc(EVE, "0.3")])));
        // A pinned party is no leg of another operation.
        refused_outflow(check(&transfer_cc("1"), facts(vec![cc(BOB, "1"), cc(FEE, "0.3")])));
        let split = OperationExpectation::SplitCc { party: ME.into(), output_amounts: vec![], amulet_cids: vec![], dso_party: None };
        refused_outflow(check(&split, facts(vec![cc(TRAFFIC, "1")])));
    }

    const TRAFFIC_FEE: &str = "traffic-fee::1220ef";
    const REG: &str = "reg::1220ab";

    fn token_transfer(to: &str, amount: &str) -> OperationExpectation {
        OperationExpectation::TransferCip56 {
            sender_party: ME.into(),
            receiver_party: to.into(),
            instrument_id: "TUSDT".into(),
            instrument_admin: REG.into(),
            amount: amount.into(),
            command_id: None,
            input_holding_cids: vec![],
        }
    }

    fn token_request(to: &str, amount: &str, reference: Option<&str>) -> Params {
        Params::TransferCip56(orderbook_proto::ledger::TransferCip56Params {
            instrument_id: "TUSDT".into(),
            instrument_admin: REG.into(),
            receiver_party: to.into(),
            amount: amount.into(),
            reference: reference.map(str::to_string),
            input_holding_cids: Vec::new(),
            max_input_holdings: None,
            direct_only: true,
        })
    }

    fn with_traffic_fee() -> PlatformParties {
        PlatformParties { traffic_fee: Some(TRAFFIC_FEE.into()), ..pins() }
    }

    fn token(to: &str, amount: &str, kind: FlowKind) -> ValueFlow {
        flow(to, REG, "TUSDT", amount, kind)
    }

    fn with_memos(outflows: Vec<ValueFlow>, memos: &[&str]) -> TxFacts {
        TxFacts { memos: memos.iter().map(|m| m.to_string()).collect(), ..facts(outflows) }
    }

    fn bad_request(result: Result<(), ContentRefusal>) -> String {
        match result {
            Err(ContentRefusal::BadRequest(reason)) => reason,
            other => panic!("expected a bad request, got {other:?}"),
        }
    }

    #[test]
    fn a_traffic_fee_leg_is_a_holding_paying_an_open_purchase_named_in_its_memo() {
        let reference = "traffic-purchase-c17-holding";
        assert!(insert_open_traffic_purchase(reference));
        let e = token_transfer(TRAFFIC_FEE, "13.25");
        let req = token_request(TRAFFIC_FEE, "13.25", Some(reference));
        let run = |facts: TxFacts, req: &Params, platform: &PlatformParties| {
            check_with(&e, OwnRequest::Ledger(Some(req)), facts, platform)
        };
        let paid = with_memos(vec![token(TRAFFIC_FEE, "13.25", FlowKind::Holding), token(ME, "1", FlowKind::Holding)], &[reference]);
        assert_eq!(run(paid.clone(), &req, &with_traffic_fee()), Ok(()));
        // A pending transfer to the traffic-fee party is never a top-up.
        let pending = with_memos(vec![token(TRAFFIC_FEE, "13.25", FlowKind::PendingTransfer)], &[reference]);
        assert_eq!(refused_outflow(run(pending, &req, &with_traffic_fee())).kind, FlowKind::PendingTransfer);
        // A second payment or another amount is not the leg.
        let twice = with_memos(vec![token(TRAFFIC_FEE, "13.25", FlowKind::Holding), token(TRAFFIC_FEE, "13.25", FlowKind::Holding)], &[reference]);
        refused_outflow(run(twice, &req, &with_traffic_fee()));
        refused_outflow(run(with_memos(vec![token(TRAFFIC_FEE, "13.26", FlowKind::Holding)], &[reference]), &req, &with_traffic_fee()));
        // The memo must carry the purchase reference.
        for memos in [&[][..], &["traffic-purchase-other"][..], &["traffic-purchase-c17-holding "][..]] {
            let reason = bad_request(run(with_memos(vec![token(TRAFFIC_FEE, "13.25", FlowKind::Holding)], memos), &req, &with_traffic_fee()));
            assert!(reason.contains("memo"), "{reason}");
        }
        // A reference that is not an open purchase of this process, or none, is refused.
        for foreign in [Some("traffic-purchase-c17-foreign"), None] {
            let req = token_request(TRAFFIC_FEE, "13.25", foreign);
            let memos: Vec<&str> = foreign.into_iter().collect();
            let reason = bad_request(run(with_memos(vec![token(TRAFFIC_FEE, "13.25", FlowKind::Holding)], &memos), &req, &with_traffic_fee()));
            assert!(reason.contains("open traffic purchase"), "{reason}");
        }
        // An open purchase pays only the pinned party.
        let elsewhere = token_request(BOB, "13.25", Some(reference));
        let reason = bad_request(check_with(
            &token_transfer(BOB, "13.25"),
            OwnRequest::Ledger(Some(&elsewhere)),
            with_memos(vec![token(BOB, "13.25", FlowKind::Holding)], &[reference]),
            &with_traffic_fee(),
        ));
        assert!(reason.contains("PARTY_TRAFFIC_FEE"), "{reason}");
        // Once closed, the same payment is refused.
        assert!(remove_open_traffic_purchase(reference));
        bad_request(run(paid, &req, &with_traffic_fee()));
        // An ordinary transfer to another party keeps both transfer shapes.
        let ordinary = token_request(BOB, "2", Some("invoice-7"));
        for kind in [FlowKind::Holding, FlowKind::PendingTransfer] {
            let r = check_with(&token_transfer(BOB, "2"), OwnRequest::Ledger(Some(&ordinary)), facts(vec![token(BOB, "2", kind)]), &with_traffic_fee());
            assert_eq!(r, Ok(()), "{kind:?}");
        }
    }

    #[test]
    fn a_traffic_purchase_without_the_pin_is_refused_for_that_alone() {
        let reference = "traffic-purchase-c17-unpinned";
        assert!(insert_open_traffic_purchase(reference));
        let e = token_transfer(TRAFFIC_FEE, "13.25");
        let req = token_request(TRAFFIC_FEE, "13.25", Some(reference));
        let paid = with_memos(vec![token(TRAFFIC_FEE, "13.25", FlowKind::Holding)], &[reference]);
        let unpinned = check_with(&e, OwnRequest::Ledger(Some(&req)), paid, &pins());
        assert_eq!(unpinned, Err(ContentRefusal::PinMissing { operation: "transfer_cip56", pin: TRAFFIC_FEE_PIN }));
        assert!(unpinned.unwrap_err().to_string().contains("PARTY_TRAFFIC_FEE is not set"));
        // Anything else wrong still refuses as such.
        let pending = with_memos(vec![token(TRAFFIC_FEE, "13.25", FlowKind::PendingTransfer)], &[reference]);
        refused_outflow(check_with(&e, OwnRequest::Ledger(Some(&req)), pending, &pins()));
        let unnamed = facts(vec![token(TRAFFIC_FEE, "13.25", FlowKind::Holding)]);
        bad_request(check_with(&e, OwnRequest::Ledger(Some(&req)), unnamed, &pins()));
        assert!(remove_open_traffic_purchase(reference));
        // Without an open purchase it is an ordinary transfer, judged as before.
        let paid = with_memos(vec![token(TRAFFIC_FEE, "13.25", FlowKind::PendingTransfer)], &[reference]);
        assert_eq!(check_with(&e, OwnRequest::Ledger(Some(&req)), paid, &pins()), Ok(()));
    }

    #[test]
    fn open_traffic_purchases_are_bounded_and_forgotten() {
        let mut open = BTreeSet::new();
        for bad in ["", "  ", " padded", "line\nbreak", "bidi\u{202e}"] {
            assert!(!open_purchase_in(&mut open, bad), "{bad:?}");
        }
        assert!(!open_purchase_in(&mut open, &"r".repeat(257)));
        for n in 0..MAX_OPEN_TRAFFIC_PURCHASES {
            assert!(open_purchase_in(&mut open, &format!("purchase-{n}")));
        }
        assert!(open_purchase_in(&mut open, "purchase-0"), "an open one stays open");
        assert!(!open_purchase_in(&mut open, "purchase-new"), "the set is full");
        let reference = "traffic-purchase-c17-lifecycle";
        assert!(!is_open_traffic_purchase(reference));
        assert!(insert_open_traffic_purchase(reference));
        assert!(is_open_traffic_purchase(reference));
        assert!(remove_open_traffic_purchase(reference));
        assert!(!is_open_traffic_purchase(reference));
        assert!(!remove_open_traffic_purchase(reference));
    }

    #[test]
    fn the_traffic_fee_pin_reaches_the_evaluator() {
        let full = |hint: &str, digit: &str| format!("{hint}::1220{}", digit.repeat(64));
        let traffic_fee = full("traffic-fee", "d");
        let parties = PlatformParties {
            fee: Some(full("fee", "a")),
            prepaid_traffic: Some(full("traffic", "b")),
            traffic_fee: Some(traffic_fee.clone()),
        };
        let pinned = parties.pinned().unwrap();
        assert_eq!(pinned.traffic_fee.as_ref().map(|p| p.as_str()), Some(traffic_fee.as_str()));
        let unpinned = PlatformParties { traffic_fee: None, ..parties.clone() };
        assert_eq!(unpinned.pinned().unwrap().traffic_fee, None);
        let bad = PlatformParties { traffic_fee: Some("traffic fee".into()), ..parties };
        assert!(bad.pinned().unwrap_err().contains("PARTY_TRAFFIC_FEE"));
        let mut config = agent_logic::config::BaseConfig::test_minimal().unwrap();
        config.party_traffic_fee = Some(TRAFFIC_FEE.into());
        assert_eq!(PlatformParties::from_config(&config).traffic_fee.as_deref(), Some(TRAFFIC_FEE));
    }

    fn terms(proposal: &str, buyer: &str, seller: &str) -> DvpTerms {
        DvpTerms {
            proposal_id: Some(proposal.into()),
            buyer: buyer.into(),
            seller: seller.into(),
            delivery: Quantity { instrument_admin: "reg::1220ab".into(), instrument_id: "TOK".into(), amount: dec("4") },
            payment: Quantity { instrument_admin: DSO.into(), instrument_id: AMULET.into(), amount: dec("8") },
        }
    }

    fn recorded(buyer: &str, seller: &str) -> ExpectedDvpTerms {
        let quantity = |admin: &str, id: &str, amount: &str| ExpectedQuantity {
            instrument_admin: admin.into(),
            instrument_id: id.into(),
            amount: amount.into(),
        };
        ExpectedDvpTerms {
            proposal_id: "p1".into(),
            buyer: buyer.into(),
            seller: seller.into(),
            delivery: quantity("reg::1220ab", "TOK", "4.0000000000"),
            payment: quantity(DSO, AMULET, "8"),
        }
    }

    fn allocated(reference: &str, leg: &ValueFlow) -> AllocationFact {
        AllocationFact {
            contract_id: "a1".into(),
            settlement_ref_id: reference.into(),
            transfer_leg_id: "1".into(),
            sender: ME.into(),
            receiver: leg.to.clone(),
            instrument_admin: leg.instrument_admin.clone(),
            instrument_id: leg.instrument_id.clone(),
            amount: leg.amount,
            executor: "op::1220dd".into(),
            allocate_before_micros: 1,
            settle_before_micros: 2,
        }
    }

    #[test]
    fn an_allocation_pays_the_recorded_leg_of_its_own_proposal() {
        let allocate = |terms: Option<ExpectedDvpTerms>| OperationExpectation::Allocate {
            party: ME.into(),
            proposal_id: "p1".into(),
            dvp_cid: "d".into(),
            terms,
            settlement_operator: None,
        };
        let with = |reference: &str, leg: &ValueFlow| TxFacts { allocations: vec![allocated(reference, leg)], ..facts(vec![leg.clone()]) };
        let seller_leg = flow(BOB, "reg::1220ab", "TOK", "4", FlowKind::Allocation);
        let buyer_leg = flow(BOB, DSO, AMULET, "8", FlowKind::Allocation);
        // The seller delivers and the buyer pays, as the agent recorded it, with no DvP in the transaction.
        assert_eq!(check(&allocate(Some(recorded(BOB, ME))), with("p1", &seller_leg)), Ok(()));
        assert_eq!(check(&allocate(Some(recorded(ME, BOB))), with("p1", &buyer_leg)), Ok(()));
        // Without recorded terms, or with another proposal's, nothing is explained.
        assert!(matches!(check(&allocate(None), with("p1", &seller_leg)), Err(ContentRefusal::BadRequest(_))));
        let mut other = recorded(BOB, ME);
        other.proposal_id = "p2".into();
        assert!(matches!(check(&allocate(Some(other)), with("p1", &seller_leg)), Err(ContentRefusal::BadRequest(_))));
        assert!(matches!(check(&allocate(Some(recorded(BOB, EVE))), with("p1", &seller_leg)), Err(ContentRefusal::BadRequest(_))));
        // Only the allocation of this proposal explains the leg; DvP terms alone no longer do.
        refused_outflow(check(&allocate(Some(recorded(BOB, ME))), with("p2", &seller_leg)));
        let mut dvp_only = facts(vec![seller_leg.clone()]);
        dvp_only.dvp = vec![terms("p1", BOB, ME)];
        refused_outflow(check(&allocate(Some(recorded(BOB, ME))), dvp_only));
        // Another amount, the other side's leg, or the leg twice is refused.
        let five = flow(BOB, "reg::1220ab", "TOK", "5", FlowKind::Allocation);
        refused_outflow(check(&allocate(Some(recorded(BOB, ME))), with("p1", &five)));
        refused_outflow(check(&allocate(Some(recorded(BOB, ME))), with("p1", &buyer_leg)));
        let mut twice = with("p1", &seller_leg);
        twice.outflows.push(seller_leg.clone());
        twice.allocations.push(allocated("p1", &seller_leg));
        refused_outflow(check(&allocate(Some(recorded(BOB, ME))), twice));
        // A leg another party sends explains nothing of the agent's.
        let mut theirs = with("p1", &seller_leg);
        if let Some(a) = theirs.allocations.first_mut() {
            a.sender = BOB.into();
        }
        refused_outflow(check(&allocate(Some(recorded(BOB, ME))), theirs));
    }

    #[test]
    fn dvp_legs_follow_the_agents_side_of_its_own_proposal() {
        let seller_leg = flow(BOB, "reg::1220ab", "TOK", "4", FlowKind::Allocation);

        let accept = OperationExpectation::AcceptDvp {
            acceptor: ME.into(),
            proposal_id: "p1".into(),
            dvp_proposal_cid: "c".into(),
            expected_delivery_amount: "4".into(),
            expected_payment_amount: "8".into(),
            expected_delivery_instrument_id: "TOK".into(),
            expected_delivery_instrument_admin: "reg::1220ab".into(),
            expected_payment_instrument_id: AMULET.into(),
            expected_payment_instrument_admin: DSO.into(),
            terms: None,
        };
        let mut f = facts(vec![seller_leg.clone()]);
        f.dvp = vec![terms("p1", BOB, ME)];
        assert_eq!(check(&accept, f.clone()), Ok(()));
        // Terms that differ from the agent's own expectation explain nothing.
        let mut bigger = terms("p1", BOB, ME);
        bigger.delivery.amount = dec("40");
        f.dvp = vec![bigger];
        f.outflows = vec![flow(BOB, "reg::1220ab", "TOK", "40", FlowKind::Allocation)];
        refused_outflow(check(&accept, f));
        // A buyer's accept agrees by its role too, and recorded terms must name both parties.
        let mut buyer = facts(vec![flow(BOB, DSO, AMULET, "8", FlowKind::Allocation)]);
        buyer.dvp = vec![terms("p1", ME, BOB)];
        assert_eq!(check(&accept, buyer.clone()), Ok(()));
        let with_terms = |t: ExpectedDvpTerms| {
            let mut e = accept.clone();
            if let OperationExpectation::AcceptDvp { terms, .. } = &mut e {
                *terms = Some(t);
            }
            e
        };
        assert_eq!(check(&with_terms(recorded(ME, BOB)), buyer.clone()), Ok(()));
        refused_outflow(check(&with_terms(recorded(ME, EVE)), buyer));
    }

    #[test]
    fn batch_payments_accept_only_direct_holdings() {
        let pending = flow(BOB, DSO, AMULET, "2", FlowKind::PendingTransfer);
        let e = OperationExpectation::BatchPayCc {
            party: ME.into(),
            targets: vec![BatchPayTarget { receiver: BOB.into(), amount: "2".into() }],
            holding_cids: vec![],
            dso_party: None,
        };
        assert_eq!(check(&e, facts(vec![cc(BOB, "2")])), Ok(()));
        refused_outflow(check(&e, facts(vec![pending.clone()])));
        let params = Params::ExecuteMulticall(ExecuteMultiCallParams {
            operations: vec![MultiCallOp {
                op: Some(McOp::BatchPay(McBatchPay {
                    targets: vec![McPaymentTarget { receiver: BOB.into(), amount: "2".into(), ..Default::default() }],
                })),
            }],
            holding_cids: vec![],
        });
        let multicall = OperationExpectation::ExecuteMulticall { party: ME.into(), op_count: 1, terms: None };
        let request = OwnRequest::Ledger(Some(&params));
        assert_eq!(check_with(&multicall, request, in_multicall(facts(vec![cc(BOB, "2")])), &pins()), Ok(()));
        refused_outflow(check_with(&multicall, request, in_multicall(facts(vec![pending])), &pins()));
    }

    #[test]
    fn a_batch_payment_pays_each_receiver_its_summed_targets() {
        let target = |receiver: &str, amount: &str| BatchPayTarget { receiver: receiver.into(), amount: amount.into() };
        let e = OperationExpectation::BatchPayCc {
            party: ME.into(),
            targets: vec![target(BOB, "1.5"), target(EVE, "2"), target(BOB, "2.5")],
            holding_cids: vec![],
            dso_party: None,
        };
        assert_eq!(check(&e, facts(vec![cc(BOB, "4"), cc(EVE, "2")])), Ok(()));
        refused_outflow(check(&e, facts(vec![cc(BOB, "1.5"), cc(BOB, "2.5"), cc(EVE, "2")])));
        refused_outflow(check(&e, facts(vec![cc(BOB, "4.1"), cc(EVE, "2")])));
        let huge = OperationExpectation::BatchPayCc {
            party: ME.into(),
            targets: vec![target(BOB, "79228162514264337593543950335"), target(BOB, "1")],
            holding_cids: vec![],
            dso_party: None,
        };
        assert!(matches!(check(&huge, facts(vec![])), Err(ContentRefusal::BadRequest(_))));
        // The batch-pay operations of a multicall are paid the same way.
        let pay = |receiver: &str, amount: &str| McPaymentTarget { receiver: receiver.into(), amount: amount.into(), ..Default::default() };
        let params = Params::ExecuteMulticall(ExecuteMultiCallParams {
            operations: vec![MultiCallOp {
                op: Some(McOp::BatchPay(McBatchPay { targets: vec![pay(BOB, "1.5"), pay(EVE, "2"), pay(BOB, "2.5")] })),
            }],
            holding_cids: vec![],
        });
        let multicall = OperationExpectation::ExecuteMulticall { party: ME.into(), op_count: 1, terms: None };
        let request = OwnRequest::Ledger(Some(&params));
        assert_eq!(check_with(&multicall, request, in_multicall(facts(vec![cc(BOB, "4"), cc(EVE, "2")])), &pins()), Ok(()));
        let split_up = in_multicall(facts(vec![cc(BOB, "1.5"), cc(BOB, "2.5"), cc(EVE, "2")]));
        refused_outflow(check_with(&multicall, request, split_up, &pins()));
    }

    #[test]
    fn a_taker_multicall_allocates_only_the_recorded_leg() {
        let quantity = |admin: &str, id: &str, amount: &str| Quantity {
            instrument_admin: admin.into(),
            instrument_id: id.into(),
            amount: dec(amount),
        };
        let recorded_quantity = |admin: &str, id: &str, amount: &str| ExpectedQuantity {
            instrument_admin: admin.into(),
            instrument_id: id.into(),
            amount: amount.into(),
        };
        // The accepted quote: the agent buys 10 TOK for 20 USD.
        let quote = ExpectedDvpTerms {
            proposal_id: "p1".into(),
            buyer: ME.into(),
            seller: BOB.into(),
            delivery: recorded_quantity("reg::1220ab", "TOK", "10"),
            payment: recorded_quantity("usd::1220ab", "USD", "20"),
        };
        let paid = |reference: &str, amount: &str| {
            let leg = flow(BOB, "usd::1220ab", "USD", amount, FlowKind::Allocation);
            let dvp = DvpTerms {
                delivery: quantity("reg::1220ab", "TOK", "10"),
                payment: quantity("usd::1220ab", "USD", amount),
                ..terms("p1", ME, BOB)
            };
            in_multicall(TxFacts { dvp: vec![dvp], allocations: vec![allocated(reference, &leg)], ..facts(vec![leg]) })
        };
        let params = Params::ExecuteMulticall(ExecuteMultiCallParams {
            operations: vec![MultiCallOp {
                op: Some(McOp::AcceptDvpAndAllocate(McAcceptDvpAndAllocate { proposal_id: "p1".into(), dvp_proposal_cid: "c".into() })),
            }],
            holding_cids: vec![],
        });
        let request = OwnRequest::Ledger(Some(&params));
        let multicall = |terms: Option<ExpectedDvpTerms>| OperationExpectation::ExecuteMulticall { party: ME.into(), op_count: 1, terms };
        assert_eq!(check_with(&multicall(Some(quote.clone())), request, paid("p1", "20"), &pins()), Ok(()));
        // A proposal of the same id that makes the agent pay 200 USD is not the accepted quote.
        refused_outflow(check_with(&multicall(Some(quote.clone())), request, paid("p1", "200"), &pins()));
        // Without recorded terms nothing is explained, and another proposal's allocation is refused.
        let unrecorded = check_with(&multicall(None), request, paid("p1", "200"), &pins());
        assert!(matches!(unrecorded, Err(ContentRefusal::BadRequest(_))), "{unrecorded:?}");
        refused_outflow(check_with(&multicall(Some(quote.clone())), request, paid("p2", "20"), &pins()));
        let mut other = quote;
        other.proposal_id = "p2".into();
        let mismatched = check_with(&multicall(Some(other)), request, paid("p1", "20"), &pins());
        assert!(matches!(mismatched, Err(ContentRefusal::BadRequest(_))), "{mismatched:?}");
    }

    #[test]
    fn an_allocation_settles_within_the_deadline_bound() {
        let allocate = OperationExpectation::Allocate {
            party: ME.into(),
            proposal_id: "p1".into(),
            dvp_cid: "d".into(),
            terms: Some(recorded(BOB, ME)),
            settlement_operator: None,
        };
        let leg = flow(BOB, "reg::1220ab", "TOK", "4", FlowKind::Allocation);
        let now = agent_logic::clock::now_utc().timestamp_micros();
        let hour = 3_600_000_000_i64;
        let with = |allocate_before: i64, settle_before: i64| {
            let mut a = allocated("p1", &leg);
            a.allocate_before_micros = now + allocate_before * hour;
            a.settle_before_micros = now + settle_before * hour;
            TxFacts { allocations: vec![a], ..facts(vec![leg.clone()]) }
        };
        assert_eq!(check(&allocate, with(24, 48)), Ok(()));
        for (allocate_before, settle_before) in [(24, 365 * 24), (2, 1)] {
            let result = check(&allocate, with(allocate_before, settle_before));
            assert!(matches!(result, Err(ContentRefusal::BadRequest(_))), "{allocate_before} {settle_before}: {result:?}");
        }
    }

    #[test]
    fn refusal_texts_carry_no_control_characters() {
        let text = ContentRefusal::Unreadable("a\u{1b}[31mb\nc\u{2028}d\u{202e}e\u{7f}f\u{200f}g\u{2066}h".into()).to_string();
        for c in ['\u{1b}', '\n', '\u{2028}', '\u{202e}', '\u{7f}', '\u{200f}', '\u{2066}'] {
            assert!(!text.contains(c), "{text:?}");
        }
        assert!(text.ends_with("unreadable: a [31mb c d e f g h"), "{text:?}");
        let uncomputed = PackageRefusal::HashUnmatched(UnmatchedHash::Uncomputed("x\u{2029}y".into()));
        assert_eq!(uncomputed.signature_refusal(), SignatureRefusal::Packages("the transaction hash was not computed".into()));
        assert!(uncomputed.to_string().contains("(x y)"), "{uncomputed}");
        let mismatch = PackageRefusal::HashUnmatched(UnmatchedHash::Mismatch).signature_refusal();
        assert_eq!(mismatch, SignatureRefusal::Packages("the transaction hash did not match".into()));
    }

    #[test]
    fn multicall_legs_come_from_its_own_operations() {
        let op = |op| MultiCallOp { op: Some(op) };
        let params = Params::ExecuteMulticall(ExecuteMultiCallParams {
            operations: vec![
                op(McOp::BatchTransfer(McBatchTransfer {
                    instrument_admin: DSO.into(),
                    instrument_id: AMULET.into(),
                    targets: vec![McTransferTarget { receiver: BOB.into(), amount: "2".into(), description: None }],
                    ..Default::default()
                })),
                op(McOp::AcceptDvpAndAllocate(McAcceptDvpAndAllocate { proposal_id: "p1".into(), dvp_proposal_cid: "c".into() })),
            ],
            holding_cids: vec![],
        });
        let e = OperationExpectation::ExecuteMulticall { party: ME.into(), op_count: 2, terms: Some(recorded(BOB, ME)) };
        let leg = flow(BOB, "reg::1220ab", "TOK", "4", FlowKind::Allocation);
        let mut f = in_multicall(facts(vec![cc(BOB, "2"), leg.clone()]));
        f.dvp = vec![terms("p1", BOB, ME)];
        f.allocations = vec![allocated("p1", &leg)];
        assert_eq!(check_with(&e, OwnRequest::Ledger(Some(&params)), f.clone(), &pins()), Ok(()));
        // A sub-operation the agent did not ask for is refused.
        f.outflows.push(cc(EVE, "2"));
        refused_outflow(check_with(&e, OwnRequest::Ledger(Some(&params)), f, &pins()));
    }

    fn settle(side: &str) -> OperationExpectation {
        OperationExpectation::AtomicDvpSettle {
            user_party: ME.into(),
            venue_cid: "v1".into(),
            template_id: "#atomic-dvp-v2:AtomicDVP:AtomicDVP".into(),
            quote_id: "q1".into(),
            ticket_id: String::new(),
            ticket_cid: None,
            side: side.into(),
            base_amount: "4".into(),
            quote_amount: "8".into(),
            lp_party: BOB.into(),
            base_instrument_id: "TOK".into(),
            base_instrument_admin: "reg::1220ab".into(),
            quote_instrument_id: AMULET.into(),
            quote_instrument_admin: DSO.into(),
            valid_until_micros: 0,
            lp_input_holding_cids: vec!["h-lp".into()],
            user_input_holding_cids: vec!["h1".into(), "h2".into()],
            expected_fees: vec![],
            fee_party: None,
        }
    }

    fn held(cid: &str, admin: &str, id: &str, amount: &str) -> tx_verifier::facts::HoldingFact {
        tx_verifier::facts::HoldingFact { contract_id: cid.into(), instrument_admin: admin.into(), instrument_id: id.into(), amount: dec(amount), locked: false }
    }

    /// A buy of 4 TOK for 8 CC, whose 0.5 CC fee and payment come from a 10 CC input.
    fn settle_facts(outflows: Vec<ValueFlow>) -> TxFacts {
        TxFacts {
            consumed: vec![held("h1", DSO, AMULET, "10")],
            inflows: vec![held("c1", "reg::1220ab", "TOK", "4"), held("c2", DSO, AMULET, "1.5")],
            roots: vec![ExerciseFact { template: VENUE_TEMPLATE.into(), choice: SETTLE_CHOICE.into(), contract_id: "v1".into() }],
            atomic_settle: Some(SettleFacts {
                venue_cid: "v1".into(),
                quote_id: "q1".into(),
                ticket_id: String::new(),
                user: ME.into(),
                side: QuoteSide::Buy,
                base_amount: dec("4"),
                quote_amount: dec("8"),
                valid_until_micros: 0,
                lp_input_holding_cids: vec!["h-lp".into()],
                user_input_holding_cids: vec!["h2".into(), "h1".into()],
                fees: Vec::new(),
                venue: None,
            }),
            ..facts(outflows)
        }
    }

    #[test]
    fn an_atomic_settle_pays_its_leg_and_signed_fees_and_lets_lp_change_through() {
        let e = settle("Buy");
        let params = AtomicParams::AtomicDvpSettle(AtomicDvpSettleParams {
            lp_fees: vec![AtomicFeeSpec { receiver: FEE.into(), instrument_admin: DSO.into(), instrument_id: AMULET.into(), amount: "0.5".into() }],
            ..Default::default()
        });
        let req = OwnRequest::Atomic(Some(&params));
        let lp_change = flow(BOB, "reg::1220ab", "TOK", "96", FlowKind::Holding);
        let f = settle_facts(vec![cc(BOB, "8"), cc(FEE, "0.5"), lp_change.clone()]);
        assert_eq!(check_with(&e, req, f.clone(), &pins()), Ok(()));
        // The fee only to the pinned fee party: without the pin it is refused for that alone.
        assert_eq!(
            check_with(&e, req, f.clone(), &PlatformParties::default()),
            Err(ContentRefusal::PinMissing { operation: "atomic_dvp_settle", pin: FEE_PIN })
        );
        // A second root voids the LP change allowance.
        let mut two = f.clone();
        two.roots.push(ExerciseFact { template: "Splice.AmuletRules:AmuletRules".into(), choice: "AmuletRules_Transfer".into(), contract_id: "x".into() });
        assert_eq!(refused_outflow(check_with(&e, req, two, &pins())), lp_change);
        // So do other user inputs than the agent selected.
        let mut inputs = f.clone();
        if let Some(s) = inputs.atomic_settle.as_mut() {
            s.user_input_holding_cids.push("h3".into());
        }
        refused_outflow(check_with(&e, req, inputs, &pins()));
        // The agent's own payment is exact.
        refused_outflow(check_with(&e, req, settle_facts(vec![cc(BOB, "9")]), &pins()));
        // A sell delivers base instead.
        let mut sell = settle_facts(vec![flow(BOB, "reg::1220ab", "TOK", "4", FlowKind::Holding)]);
        if let Some(s) = sell.atomic_settle.as_mut() {
            s.side = QuoteSide::Sell;
        }
        sell.consumed = vec![held("h1", "reg::1220ab", "TOK", "4")];
        sell.inflows = vec![held("c1", DSO, AMULET, "8")];
        assert_eq!(check_with(&settle("Sell"), OwnRequest::Atomic(None), sell, &pins()), Ok(()));
    }

    #[test]
    fn every_settle_fee_goes_to_the_pinned_fee_party() {
        use tx_verifier::facts::FeeLeg;
        let e = settle("Buy");
        let lp_change = flow(BOB, "reg::1220ab", "TOK", "96", FlowKind::Holding);
        let with_fee = |receiver: &str, id: &str| {
            let mut f = settle_facts(vec![cc(BOB, "8"), lp_change.clone()]);
            if let Some(s) = f.atomic_settle.as_mut() {
                s.fees = vec![FeeLeg { receiver: receiver.into(), admin: DSO.into(), id: id.into(), amount: dec("0.5") }];
            }
            if receiver == FEE {
                f.outflows.push(cc(FEE, "0.5"));
            }
            f
        };
        let params = |receiver: &str| {
            AtomicParams::AtomicDvpSettle(AtomicDvpSettleParams {
                lp_fees: vec![AtomicFeeSpec { receiver: receiver.into(), instrument_admin: DSO.into(), instrument_id: AMULET.into(), amount: "0.5".into() }],
                ..Default::default()
            })
        };
        let pinned = params(FEE);
        assert_eq!(check_with(&e, OwnRequest::Atomic(Some(&pinned)), with_fee(FEE, AMULET), &pins()), Ok(()));
        // A fee leg to the LP used to pass as LP change; it is refused now, directed or not.
        for (receiver, request) in [(BOB, None), (EVE, None), (BOB, Some(params(BOB)))] {
            let request = OwnRequest::Atomic(request.as_ref());
            match check_with(&e, request, with_fee(receiver, AMULET), &pins()) {
                Err(ContentRefusal::BadRequest(text)) => assert!(text.contains(receiver) && text.contains("PARTY_FEE"), "{text}"),
                other => panic!("expected a fee to {receiver} to refuse, got {other:?}"),
            }
        }
        // Without a pin no settle fee passes; another party's settle is not judged by it.
        assert!(matches!(
            check_with(&e, OwnRequest::Atomic(Some(&pinned)), with_fee(FEE, AMULET), &PlatformParties::default()),
            Err(ContentRefusal::PinMissing { pin: FEE_PIN, .. })
        ));
        // A fee the request does not sign is still an unexplained outflow without the pin.
        let mut unsigned = with_fee(FEE, AMULET);
        unsigned.outflows.push(cc(EVE, "0.5"));
        refused_outflow(check_with(&e, OwnRequest::Atomic(Some(&pinned)), unsigned, &PlatformParties::default()));
        let mut theirs = with_fee(BOB, AMULET);
        if let Some(s) = theirs.atomic_settle.as_mut() {
            s.user = EVE.into();
        }
        let mut lp = settle("Buy");
        if let OperationExpectation::AtomicDvpSettle { user_party, .. } = &mut lp {
            *user_party = EVE.into();
        }
        assert_eq!(check_with(&lp, OwnRequest::Atomic(None), TxFacts { outflows: vec![], ..theirs }, &pins()), Ok(()));
    }

    #[test]
    fn lp_change_never_absorbs_the_agents_own_inputs() {
        // A buy of 100 CC for 10 USDCx whose 1 CC fee the agent funds from a 5000 CC input.
        const USDCX: &str = "reg::1220ab";
        let mut e = settle("Buy");
        if let OperationExpectation::AtomicDvpSettle {
            base_amount,
            quote_amount,
            base_instrument_id,
            base_instrument_admin,
            quote_instrument_id,
            quote_instrument_admin,
            ..
        } = &mut e
        {
            *base_amount = "100".into();
            *quote_amount = "10".into();
            *base_instrument_id = AMULET.into();
            *base_instrument_admin = DSO.into();
            *quote_instrument_id = "USDCx".into();
            *quote_instrument_admin = USDCX.into();
        }
        let params = AtomicParams::AtomicDvpSettle(AtomicDvpSettleParams {
            lp_fees: vec![AtomicFeeSpec { receiver: FEE.into(), instrument_admin: DSO.into(), instrument_id: AMULET.into(), amount: "1".into() }],
            ..Default::default()
        });
        let req = OwnRequest::Atomic(Some(&params));
        let pays = || vec![flow(BOB, USDCX, "USDCx", "10", FlowKind::Holding), cc(FEE, "1"), cc(BOB, "900")];
        let settled = |outflows: Vec<ValueFlow>, inflows: Vec<tx_verifier::facts::HoldingFact>| {
            let mut f = settle_facts(outflows);
            f.consumed = vec![held("h1", USDCX, "USDCx", "10"), held("h2", DSO, AMULET, "5000")];
            f.inflows = inflows;
            if let Some(s) = f.atomic_settle.as_mut() {
                s.base_amount = dec("100");
                s.quote_amount = dec("10");
            }
            f
        };
        let honest = || vec![held("c1", DSO, AMULET, "100"), held("c2", DSO, AMULET, "4999")];
        assert_eq!(check_with(&e, req, settled(pays(), honest()), &pins()), Ok(()));
        // Its 4999 CC change sent to the LP would pass for the LP's change.
        let mut robbed = pays();
        robbed.push(cc(BOB, "4999"));
        match check_with(&e, req, settled(robbed, vec![held("c1", DSO, AMULET, "100")]), &pins()) {
            Err(ContentRefusal::BadRequest(text)) => assert!(text.contains("4900") && text.contains(AMULET), "{text}"),
            other => panic!("expected the agent's CC to fall short, got {other:?}"),
        }
        // Short proceeds do not balance either, nor change locked to others.
        let short = vec![held("c1", DSO, AMULET, "99"), held("c2", DSO, AMULET, "4999")];
        assert!(matches!(check_with(&e, req, settled(pays(), short), &pins()), Err(ContentRefusal::BadRequest(_))));
        let mut locked = honest();
        if let Some(change) = locked.last_mut() {
            change.locked = true;
        }
        assert!(matches!(check_with(&e, req, settled(pays(), locked), &pins()), Err(ContentRefusal::BadRequest(_))));
    }

    #[test]
    fn an_unreadable_packages_reason_is_shown_clean() {
        let shown = SignatureRefusal::Packages("a\u{2028}b\nc\u{202E}d".into()).to_string();
        assert!(shown.contains("a b c d"), "{shown:?}");
        assert!(!shown.chars().any(crate::log_text::is_log_unsafe), "{shown:?}");
    }

    #[test]
    fn request_amounts_must_be_exact_decimals() {
        for bad in ["1e3", "", "+1", "1.", ".5", "-1", " 1"] {
            assert!(amount(bad, "x").is_err(), "{bad}");
        }
        assert_eq!(amount("1.50", "x").unwrap(), dec("1.5"));
        assert!(matches!(check(&transfer_cc("1e3"), facts(vec![])), Err(ContentRefusal::BadRequest(_))));
    }

    #[test]
    fn an_undirected_transaction_never_carries_a_directed_command_id() {
        let mut f = facts(vec![cc(BOB, "10")]);
        f.command_id = "ctl-01890a5d-ac96-774b-bcce-b302099a8057".into();
        match check(&transfer_cc("10"), f.clone()) {
            Err(ContentRefusal::BadRequest(text)) => assert!(text.contains("reserved_command_id"), "{text}"),
            other => panic!("expected the reserved command id to refuse, got {other:?}"),
        }
        // The prefix is exact bytes; any other id passes this rule.
        for id in ["CTL-x", "cli-cc-1", "send-transfer-1", ""] {
            f.command_id = id.into();
            assert_eq!(check(&transfer_cc("10"), f.clone()), Ok(()), "{id}");
        }
    }

    /// The directed binding on real prepared transactions, signed commands and replayed states.
    mod directed {
        use super::*;
        use crate::control::commands::tests::{accepting, fixture, signed_command};
        use agent_control::policy::Allowlist;
        use agent_control::{
            Amount, BindingError, CommandOp, DEFAULT_LINKED_RULES, Network, PackageId, Rules, UsageTotals, canton_coin,
        };
        use agent_logic::control_store::testing::{TestChain, party_for};
        use base64::Engine;
        use orderbook_proto::orderbook::PendingCommand;
        use tx_verifier::VerifyMode;

        const SEED: [u8; 32] = [0x5c; 32];

        fn now() -> UtcTime {
            UtcTime::from_unix_secs(agent_logic::clock::now_secs_i64()).unwrap()
        }

        /// A linked state (with an accepted policy of `rules`) and a 10 CC transfer to bob it allows.
        fn case(rules: Option<Rules>) -> (PartyId, ControlState, PendingCommand) {
            let party = party_for(SEED, "agent-1").unwrap();
            let chain = match rules {
                Some(rules) => accepting(SEED, &party, rules).0,
                None => TestChain::build(SEED, &party, Network::Devnet, 1).unwrap(),
            };
            let op = CommandOp::TransferCc {
                receiver: PartyId::parse(&fixture::bob()).unwrap(),
                amount: Amount::parse("10").unwrap(),
                description: None,
                settlement_proposal_id: None,
            };
            let item = signed_command(&party, op, now(), 600, chain.state.head().unwrap());
            (party, chain.state, item)
        }

        fn bound(
            party: &PartyId,
            state: &ControlState,
            item: &PendingCommand,
            alter: impl Fn(&mut fixture::Shape),
        ) -> Result<DirectedAuthorization, SignatureRefusal> {
            bound_in(party, state, item, alter, VerifyMode { strict_all: true, ..VerifyMode::default() }).1
        }

        /// [`bound`] on a verification in `mode`, which it also returns.
        fn bound_in(
            party: &PartyId,
            state: &ControlState,
            item: &PendingCommand,
            alter: impl Fn(&mut fixture::Shape),
            mode: VerifyMode,
        ) -> (VerificationResult, Result<DirectedAuthorization, SignatureRefusal>) {
            let command = Command::decode(&item.command).unwrap();
            let mut shape = fixture::Shape {
                agent: party.to_string(),
                paid: fixture::bob(),
                declared: fixture::bob(),
                amount: "10".into(),
                input: "100".into(),
                change: "90".into(),
                extra: None,
                second_root: false,
                command_id: command.canton_command_id(),
            };
            alter(&mut shape);
            let bytes = fixture::cc_transfer(&shape);
            let expectation = OperationExpectation::TransferCc {
                sender_party: party.to_string(),
                receiver_party: fixture::bob(),
                amount: "10".into(),
                command_id: command.canton_command_id(),
                dso_party: Some(fixture::dso()),
            };
            let hash = tx_verifier::hasher::try_compute_hash(&bytes, "V2").unwrap();
            let server_hash = base64::engine::general_purpose::STANDARD.encode(hash);
            let verification = tx_verifier::verify_and_hash_with(&bytes, &server_hash, "V2", &expectation, mode, false).unwrap();
            let facts = tx_verifier::facts::extract_facts(&bytes, party.as_str()).map_err(|e| e.to_string());
            let envelope = ProofEnvelope::decode(&item.proof).unwrap();
            let cc = canton_coin(&PartyId::parse(&fixture::dso()).unwrap()).unwrap();
            let (platform, usage, now) = (agent_control::PlatformParties::NONE, UsageTotals::new(), now());
            let ctx = EvalContext { agent_party: party, cc: &cc, platform: &platform, now, usage: &usage };
            let directed = DirectedSignature { state, now, command: &item.command, envelope: &envelope, ctx: &ctx };
            let request = OwnRequest::Ledger(None);
            let bound =
                check_directed_transfer(party.as_str(), &PlatformParties::default(), &expectation, request, &verification, &facts, &bytes, &directed);
            (verification, bound)
        }

        #[test]
        fn an_honest_transfer_binds_and_every_rewrite_is_refused_by_its_own_rule() {
            let (party, state, item) = case(None);
            let done = bound(&party, &state, &item, |_| {}).unwrap();
            assert!(done.decision.allowed, "{:?}", done.decision);
            let eve = fixture::eve();
            type Rewrite = fn(&mut fixture::Shape);
            let rewrites: [(Rewrite, String); 4] = [
                (|s| s.second_root = true, "expected 1 root node, got 2".into()),
                (
                    |s| s.command_id = "ctl-00000000-0000-7000-8000-000000000000".into(),
                    "command id ctl-00000000-0000-7000-8000-000000000000 is not the requested ctl-".into(),
                ),
                (|s| s.extra = Some((fixture::eve(), "1".into())), format!("unexpected Amulet of 1 for {eve}")),
                (|s| s.paid = fixture::eve(), format!("unexpected Amulet of 10 for {eve}")),
            ];
            // Linked, the inspection refuses each rewrite first, so its hash is never matched
            let linked = VerifyMode { strict_all: true, ..VerifyMode::default() };
            for (alter, reason) in &rewrites {
                let (verification, refused) = bound_in(&party, &state, &item, alter, linked);
                let rejected = verification.rejection_reason.unwrap_or_default();
                assert!(rejected.contains(reason.as_str()), "{reason}: {rejected}");
                assert_eq!(refused.err(), Some(SignatureRefusal::Content(ContentRefusal::HashNotMatched)), "{reason}");
            }
            // With the inspection only observed, each rewrite is still refused by its own rule
            let observed = VerifyMode { strict_all: false, setting: tx_verifier::VerifySetting::Observe };
            let bound = |alter: Rewrite| bound_in(&party, &state, &item, alter, observed).1;
            match bound(|s| s.second_root = true) {
                Err(SignatureRefusal::Binding(BindingRefusal::Binding(BindingError::RootCount))) => {}
                other => panic!("expected root_count, got {other:?}"),
            }
            match bound(|s| s.command_id = "ctl-00000000-0000-7000-8000-000000000000".into()) {
                Err(SignatureRefusal::Content(ContentRefusal::BadRequest(text))) => {
                    assert!(text.contains("command_id_mismatch"), "{text}")
                }
                other => panic!("expected command_id_mismatch, got {other:?}"),
            }
            match bound(|s| s.extra = Some((fixture::eve(), "1".into()))) {
                Err(SignatureRefusal::Content(ContentRefusal::UnexpectedOutflow { flow, .. })) => {
                    assert_eq!(flow.to, fixture::eve())
                }
                other => panic!("expected the extra outflow to refuse, got {other:?}"),
            }
            match bound(|s| s.paid = fixture::eve()) {
                Err(SignatureRefusal::Content(ContentRefusal::UnexpectedOutflow { .. })) => {}
                other => panic!("expected the substituted leg to refuse, got {other:?}"),
            }
            let refused = SignatureRefusal::Binding(BindingRefusal::Binding(BindingError::RootCount));
            assert_eq!(refused.receipt_code(), (false, 1407, "content_refused"));
        }

        #[test]
        fn the_package_rule_in_force_judges_every_directed_signature() {
            let other = Rules { packages: Allowlist { any: false, items: vec![PackageId([1; 32])] }, ..DEFAULT_LINKED_RULES };
            let (party, state, item) = case(Some(other));
            let refused = bound(&party, &state, &item, |_| {}).unwrap_err();
            assert!(matches!(refused, SignatureRefusal::Package(_)), "{refused:?}");
            assert_eq!(refused.receipt_code(), (true, 19, "package_not_allowed"));
            let ours = PackageId::parse(fixture::PKG).unwrap();
            let selected = Rules { packages: Allowlist { any: false, items: vec![ours] }, ..DEFAULT_LINKED_RULES };
            let (party, state, item) = case(Some(selected));
            assert!(bound(&party, &state, &item, |_| {}).is_ok());
        }

        #[test]
        fn a_package_selection_signs_only_bytes_whose_hash_matched() {
            use agent_logic::config::VettedPackages;
            let bytes = fixture::cc_transfer(&fixture::Shape {
                agent: ME.into(),
                paid: fixture::bob(),
                declared: fixture::bob(),
                amount: "10".into(),
                input: "100".into(),
                change: "90".into(),
                extra: None,
                second_root: false,
                command_id: "cmd-1".into(),
            });
            let ours = PackageId::parse(fixture::PKG).unwrap();
            let listed = VettedPackages::Selected([ours].into_iter().collect());
            let rules = Rules { packages: Allowlist { any: false, items: vec![ours] }, ..DEFAULT_LINKED_RULES };
            let unmatched = [
                (HashCheck::Mismatch { server_hex: "aa".into(), computed_hex: "bb".into() }, UnmatchedHash::Mismatch),
                (HashCheck::Uncomputed { reason: "no hash".into() }, UnmatchedHash::Uncomputed("no hash".into())),
            ];
            for (hash, seen) in &unmatched {
                let refused = Err(PackageRefusal::HashUnmatched(seen.clone()));
                // A selection, local or the policy's, signs nothing it could not bind to its hash
                assert_eq!(check_signature_packages(&bytes, hash, &listed, None), refused);
                assert_eq!(check_signature_packages(&bytes, hash, &VettedPackages::All, Some(&rules)), refused);
                // No selection: nothing changes and nothing is read
                assert_eq!(check_signature_packages(b"not a transaction", hash, &VettedPackages::All, None), Ok(()));
                assert_eq!(check_signature_packages(&bytes, hash, &VettedPackages::All, Some(&DEFAULT_LINKED_RULES)), Ok(()));
            }
            assert_eq!(check_signature_packages(&bytes, &HashCheck::Match, &listed, None), Ok(()));
            assert_eq!(check_signature_packages(&bytes, &HashCheck::Match, &listed, Some(&rules)), Ok(()));
            let mismatch = PackageRefusal::HashUnmatched(UnmatchedHash::Mismatch);
            assert_eq!(
                mismatch.to_string(),
                "package_not_allowed: the local transaction hash does not match the server's, so its packages are unverified"
            );
            let forced = UnmatchedHash::Uncomputed("the inspection refused the transaction".into());
            let uncomputed = PackageRefusal::HashUnmatched(forced);
            assert_eq!(
                uncomputed.to_string(),
                "package_not_allowed: the local transaction hash was not computed (the inspection refused the \
                 transaction), so its packages are unverified"
            );
            // A reason is cut and kept on one line
            let text = |reason: String| PackageRefusal::HashUnmatched(UnmatchedHash::Uncomputed(reason)).to_string();
            let shown = |reason: &str| {
                format!("package_not_allowed: the local transaction hash was not computed ({reason}), so its packages are unverified")
            };
            assert_eq!(text(format!("a\nb\t\u{7f}{}", "x".repeat(300))), shown(&format!("a b  {}", "x".repeat(155))));
            assert_eq!(text("é".repeat(200)), shown(&"é".repeat(160)));
            let unreadable = PackageRefusal::Unreadable("x".into()).signature_refusal().receipt_code();
            for refused in [mismatch, uncomputed] {
                assert_eq!(refused.package(), None);
                assert_eq!(refused.signature_refusal().receipt_code(), unreadable);
            }
        }

        // --- directed burns, on the bridge's burn trees ---

        use crate::control::test_support::burn_tx::{self, BurnShape};

        const ETH: &str = "0x52908400098527886e0f7030069857d2e4169ee7";

        fn usdcx_of(admin: &str) -> InstrumentRef {
            InstrumentRef {
                admin: PartyId::parse(admin).unwrap(),
                id: agent_control::InstrumentId::parse("USDCx").unwrap(),
            }
        }

        /// A linked state (with an accepted policy of `rules`) and `op`, signed by its controller.
        fn case_of(rules: Option<Rules>, op: CommandOp) -> (PartyId, ControlState, PendingCommand) {
            let party = party_for(SEED, "agent-1").unwrap();
            let chain = match rules {
                Some(rules) => accepting(SEED, &party, rules).0,
                None => TestChain::build(SEED, &party, Network::Devnet, 1).unwrap(),
            };
            let item = signed_command(&party, op, now(), 600, chain.state.head().unwrap());
            (party, chain.state, item)
        }

        fn burn_op() -> CommandOp {
            CommandOp::UsdcxBurn {
                amount: Amount::parse("10.5").unwrap(),
                destination: agent_control::EthAddress::parse(ETH).unwrap(),
            }
        }

        /// The burn binding of `item` on the bridge's burn of 10.5 USDCx to [`ETH`] under
        /// `alter`, with the USDCx of `pinned` pinned.
        fn burn_bound(
            party: &PartyId,
            state: &ControlState,
            item: &PendingCommand,
            pinned: &str,
            alter: impl Fn(&mut BurnShape),
        ) -> Result<DirectedAuthorization, SignatureRefusal> {
            let command = Command::decode(&item.command).unwrap();
            let mut shape = BurnShape::honest(
                party.as_str(),
                &fixture::registry(),
                "10.5",
                ETH,
                &command.canton_command_id(),
            );
            shape.request_id = command.usdcx_request_id();
            alter(&mut shape);
            let bytes = burn_tx::usdcx_burn(&shape);
            let expectation = OperationExpectation::UsdcxBurn {
                party: party.to_string(),
                network: "devnet".into(),
                amount: "10.5".into(),
                destination_recipient: ETH.into(),
                request_id: command.usdcx_request_id(),
                command_id: command.canton_command_id(),
            };
            let verification = VerificationResult {
                computed_hash: tx_verifier::hasher::try_compute_hash(&bytes, "V2").unwrap(),
                burn_holding_cids: burn_tx::INPUTS.iter().map(|c| c.to_string()).collect(),
                ..super::matched()
            };
            let facts = tx_verifier::facts::extract_facts(&bytes, party.as_str())
                .map_err(|e| e.to_string());
            let envelope = ProofEnvelope::decode(&item.proof).unwrap();
            let cc = canton_coin(&PartyId::parse(&fixture::dso()).unwrap()).unwrap();
            let (platform, usage, now) = (
                agent_control::PlatformParties::NONE,
                UsageTotals::new(),
                now(),
            );
            let ctx = EvalContext {
                agent_party: party,
                cc: &cc,
                platform: &platform,
                now,
                usage: &usage,
            };
            let directed = DirectedSignature {
                state,
                now,
                command: &item.command,
                envelope: &envelope,
                ctx: &ctx,
            };
            let prepared = Prepared {
                expectation: &expectation,
                request: OwnRequest::Ledger(None),
                verification: &verification,
                facts: &facts,
                prepared_transaction: &bytes,
            };
            check_directed_usdcx_burn(
                party.as_str(),
                &PlatformParties::default(),
                &prepared,
                &directed,
                &usdcx_of(pinned),
            )
        }

        #[test]
        fn an_honest_burn_binds_and_every_rewrite_is_refused_by_its_own_rule() {
            let (party, state, item) = case_of(None, burn_op());
            let registry = fixture::registry();
            let done = burn_bound(&party, &state, &item, &registry, |_| {}).unwrap();
            assert!(done.decision.allowed, "{:?}", done.decision);
            assert_eq!(done.decision.usage.len(), 1, "{:?}", done.decision.usage);
            let content = |refused: &Result<DirectedAuthorization, SignatureRefusal>| {
                matches!(refused, Err(SignatureRefusal::Content(_)))
            };
            let eve = fixture::eve();
            // The content check refuses whatever else the transaction moves, or under another id.
            let extra = burn_bound(&party, &state, &item, &registry, |s| {
                s.extra = Some((eve.clone(), "1".into()))
            });
            assert!(
                matches!(&extra, Err(SignatureRefusal::Content(ContentRefusal::UnexpectedOutflow { flow, .. })) if flow.to == eve),
                "{extra:?}"
            );
            let elsewhere = burn_bound(&party, &state, &item, &registry, |s| {
                s.destination = "0x00000000000000000000000000000000000000bb".into()
            });
            assert!(
                matches!(&elsewhere, Err(SignatureRefusal::Content(ContentRefusal::UnexpectedOutflow { flow, .. })) if flow.kind == FlowKind::Burn),
                "{elsewhere:?}"
            );
            for id in [
                "usdcx-burn-6f1c2c7e",
                "ctl-00000000-0000-7000-8000-000000000000",
            ] {
                let refused = burn_bound(&party, &state, &item, &registry, |s| {
                    s.command_id = id.into()
                });
                assert!(content(&refused), "{id}: {refused:?}");
            }
            // The binding refuses a second root, and a burn of USDCx other than the pinned one.
            let second = burn_bound(&party, &state, &item, &registry, |s| s.second_root = true);
            assert!(
                matches!(
                    &second,
                    Err(SignatureRefusal::Binding(BindingRefusal::Binding(_)))
                ),
                "{second:?}"
            );
            assert_eq!(
                second.unwrap_err().receipt_code(),
                (false, 1407, "content_refused")
            );
            let other_admin = fixture::party("other-registry", 0xc1);
            let unpinned = burn_bound(&party, &state, &item, &other_admin, |_| {});
            assert_eq!(
                unpinned.unwrap_err(),
                SignatureRefusal::Binding(BindingRefusal::Binding(BindingError::ContentMismatch))
            );
            // A transfer command is never bound to a burn.
            let transfer = CommandOp::TransferCc {
                receiver: PartyId::parse(&fixture::bob()).unwrap(),
                amount: Amount::parse("10.5").unwrap(),
                description: None,
                settlement_proposal_id: None,
            };
            let (party, state, item) = case_of(None, transfer);
            let wrong = burn_bound(&party, &state, &item, &registry, |_| {});
            assert_eq!(
                wrong.unwrap_err(),
                SignatureRefusal::Binding(BindingRefusal::Binding(BindingError::WrongOperation))
            );
        }

        #[test]
        fn the_transfer_rules_in_force_judge_a_directed_burn_at_its_signature() {
            let mut none = DEFAULT_LINKED_RULES;
            none.transfers.eth_destinations = Allowlist {
                any: false,
                items: Vec::new(),
            };
            let (party, state, item) = case_of(Some(none), burn_op());
            let refused =
                burn_bound(&party, &state, &item, &fixture::registry(), |_| {}).unwrap_err();
            assert_eq!(refused.receipt_code(), (true, 7, "destination_not_allowed"));
            let mut listed = DEFAULT_LINKED_RULES;
            listed.transfers.eth_destinations = Allowlist {
                any: false,
                items: vec![agent_control::EthAddress::parse(ETH).unwrap()],
            };
            let (party, state, item) = case_of(Some(listed), burn_op());
            assert!(burn_bound(&party, &state, &item, &fixture::registry(), |_| {}).is_ok());
            let mut off = DEFAULT_LINKED_RULES;
            off.usdcx.enabled = false;
            let (party, state, item) = case_of(Some(off), burn_op());
            let refused =
                burn_bound(&party, &state, &item, &fixture::registry(), |_| {}).unwrap_err();
            assert_eq!(refused.receipt_code(), (true, 21, "usdcx_disabled"));
        }
    }

    /// Prepared transactions in the shape the SDK's CC flows produce: the transfer fetches the
    /// DSO config state and logs the holdings change on it, which moves nothing.
    mod real_shape {
        use super::*;
        use prost::Message;
        use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2 as v2;
        use v2::interactive::metadata::input_contract::Contract as InputContractOneof;
        use v2::interactive::metadata::{InputContract, SubmitterInfo};
        use v2::interactive::transaction::v1::{node::NodeType, Create, Exercise, Fetch, Node as V1Node};
        use v2::interactive::{DamlTransaction, Metadata, PreparedTransaction, daml_transaction};
        use v2::value::Sum;
        use v2::{Identifier, Record, RecordField, Value};

        const RULES: (&str, &str) = ("Splice.ExternalPartyAmuletRules", "ExternalPartyAmuletRules");
        const CONFIG: (&str, &str) = ("Splice.ExternalPartyConfigState", "ExternalPartyConfigState");
        const AMULET_T: (&str, &str) = ("Splice.Amulet", "Amulet");

        fn ident((module, entity): (&str, &str)) -> Identifier {
            Identifier { package_id: "pkg".into(), module_name: module.into(), entity_name: entity.into() }
        }

        fn val(sum: Sum) -> Value {
            Value { sum: Some(sum) }
        }

        fn record(fields: Vec<(&str, Value)>) -> Value {
            val(Sum::Record(Record {
                record_id: None,
                fields: fields.into_iter().map(|(label, value)| RecordField { label: label.into(), value: Some(value) }).collect(),
            }))
        }

        fn party(p: &str) -> Value {
            val(Sum::Party(p.into()))
        }

        fn numeric(n: &str) -> Value {
            val(Sum::Numeric(n.into()))
        }

        fn create(cid: &str, template: (&str, &str), argument: Value, signatories: &[&str]) -> Create {
            Create {
                lf_version: "2.1".into(),
                contract_id: cid.into(),
                package_name: "pkg".into(),
                template_id: Some(ident(template)),
                argument: Some(argument),
                signatories: signatories.iter().map(|p| p.to_string()).collect(),
                ..Default::default()
            }
        }

        fn exercise(cid: &str, template: (&str, &str), choice: &str, acting: &[&str], consuming: bool, children: &[&str]) -> Exercise {
            Exercise {
                lf_version: "2.1".into(),
                contract_id: cid.into(),
                package_name: "pkg".into(),
                template_id: Some(ident(template)),
                acting_parties: acting.iter().map(|p| p.to_string()).collect(),
                choice_id: choice.into(),
                chosen_value: Some(val(Sum::Bool(true))),
                consuming,
                children: children.iter().map(|c| c.to_string()).collect(),
                ..Default::default()
            }
        }

        fn node(id: &str, node_type: NodeType) -> daml_transaction::Node {
            daml_transaction::Node {
                node_id: id.into(),
                versioned_node: Some(daml_transaction::node::VersionedNode::V1(V1Node { node_type: Some(node_type) })),
            }
        }

        fn amulet(cid: &str, owner: &str, amount: &str) -> Create {
            let arg = record(vec![
                ("dso", party(DSO)),
                ("owner", party(owner)),
                ("amount", record(vec![("initialAmount", numeric(amount))])),
            ]);
            create(cid, AMULET_T, arg, &[DSO, owner])
        }

        fn config_state(cid: &str) -> Create {
            let arg = record(vec![("dso", party(DSO)), ("amuletPrice", numeric("0.15")), ("targetArchiveAfter", record(vec![]))]);
            create(cid, CONFIG, arg, &[DSO])
        }

        /// The DSO's nonconsuming event-log choice on the config state; it creates nothing.
        fn holdings_change(cid: &str) -> Exercise {
            let mut ex = exercise(cid, CONFIG, "EventLog_HoldingsChange", &[DSO], false, &[]);
            ex.interface_id = Some(ident(("Splice.Api.Token.TransferEventsV2", "EventLog")));
            ex
        }

        /// One CC transfer under `id`: the config fetch, the spent input, the event log, the
        /// payment, the change back to the agent and the activity marker.
        fn transfer_nodes(id: &str, receiver: &str, amount: &str, input: &str, change: &str) -> Vec<daml_transaction::Node> {
            transfer_nodes_with(id, receiver, amount, input, change, &[])
        }

        /// [`transfer_nodes`] whose root also has the nodes `extra` as children.
        fn transfer_nodes_with(
            id: &str,
            receiver: &str,
            amount: &str,
            input: &str,
            change: &str,
            extra: &[&str],
        ) -> Vec<daml_transaction::Node> {
            let child = |n: &str| format!("{id}-{n}");
            let ids = ["f", "s", "l", "t", "c", "m"].map(child);
            let children: Vec<&str> = ids.iter().map(String::as_str).chain(extra.iter().copied()).collect();
            let [f, s, l, t, c, m] = ids.clone();
            vec![
                node(id, NodeType::Exercise(exercise("rules", RULES, "TransferFactory_Transfer", &[ME], false, &children))),
                node(&f, NodeType::Fetch(Fetch {
                    lf_version: "2.1".into(),
                    contract_id: "cs1".into(),
                    package_name: "pkg".into(),
                    template_id: Some(ident(CONFIG)),
                    acting_parties: vec![ME.into()],
                    ..Default::default()
                })),
                node(&s, NodeType::Exercise(exercise(input, AMULET_T, "Archive", &[ME], true, &[]))),
                node(&l, NodeType::Exercise(holdings_change("cs1"))),
                node(&t, NodeType::Create(amulet(&format!("{id}-paid"), receiver, amount))),
                node(&c, NodeType::Create(amulet(&format!("{id}-change"), ME, change))),
                node(&m, NodeType::Create(create(&format!("{id}-marker"), ("Splice.Amulet", "FeaturedAppActivityMarker"), record(vec![]), &[DSO]))),
            ]
        }

        fn encode(roots: &[&str], nodes: Vec<daml_transaction::Node>, inputs: Vec<Create>) -> Vec<u8> {
            PreparedTransaction {
                transaction: Some(DamlTransaction {
                    version: "2.1".into(),
                    roots: roots.iter().map(|r| r.to_string()).collect(),
                    nodes,
                    node_seeds: Vec::new(),
                }),
                metadata: Some(Metadata {
                    submitter_info: Some(SubmitterInfo { act_as: vec![ME.into()], command_id: "cmd".into() }),
                    input_contracts: inputs
                        .into_iter()
                        .map(|c| InputContract { created_at: 1, event_blob: vec![1, 2, 3], contract: Some(InputContractOneof::V1(c)) })
                        .collect(),
                    ..Default::default()
                }),
            }
            .encode_to_vec()
        }

        /// A single CC transfer of `amount` to `receiver` from an input of `amount + change`.
        fn cc_transfer(receiver: &str, amount: &str, input_amount: &str, change: &str) -> Vec<u8> {
            encode(
                &["r"],
                transfer_nodes("r", receiver, amount, "in1", change),
                vec![config_state("cs1"), amulet("in1", ME, input_amount)],
            )
        }

        fn facts_of(bytes: &[u8]) -> Result<TxFacts, String> {
            tx_verifier::facts::extract_facts(bytes, ME).map_err(|e| e.to_string())
        }

        fn checked(e: &OperationExpectation, request: OwnRequest<'_>, bytes: &[u8]) -> Result<(), ContentRefusal> {
            check_before_signing(ME, &pins(), e, request, &matched(), &facts_of(bytes))
        }

        #[test]
        fn a_prepaid_traffic_top_up_passes_with_the_config_state() {
            let bytes = cc_transfer(TRAFFIC, "500.0000000000", "509.5000000000", "9.5000000000");
            let facts = facts_of(&bytes).unwrap();
            assert!(facts.unmodelled.is_empty(), "{facts:?}");
            assert_eq!(facts.outflows, vec![cc(TRAFFIC, "500")]);
            let e = OperationExpectation::PrepayTraffic { sender_party: ME.into(), amount: "500".into(), command_id: "c".into(), receiver_party: None, dso_party: None };
            assert_eq!(checked(&e, OwnRequest::Ledger(None), &bytes), Ok(()));
            // Without the pinned traffic party the same payment is refused for the pin alone.
            let none = check_before_signing(ME, &PlatformParties::default(), &e, OwnRequest::Ledger(None), &matched(), &facts_of(&bytes));
            assert!(matches!(none, Err(ContentRefusal::PinMissing { pin: PREPAID_TRAFFIC_PIN, .. })), "{none:?}");
        }

        #[test]
        fn a_cc_transfer_and_a_fee_payment_pass_with_the_config_state() {
            let transfer = cc_transfer(BOB, "10.0000000000", "100.0000000000", "90.0000000000");
            assert_eq!(checked(&transfer_cc("10"), OwnRequest::Ledger(None), &transfer), Ok(()));
            assert!(matches!(
                checked(&transfer_cc("9"), OwnRequest::Ledger(None), &transfer),
                Err(ContentRefusal::UnexpectedOutflow { .. })
            ));
            let fee = cc_transfer(FEE, "0.3000000000", "10.0000000000", "9.7000000000");
            let e = OperationExpectation::PayFee {
                sender_party: ME.into(),
                fee_party: FEE.into(),
                proposal_id: "p".into(),
                fee_type: "dvp".into(),
            };
            assert_eq!(checked(&e, OwnRequest::Ledger(None), &fee), Ok(()));
        }

        #[test]
        fn a_multicall_of_cc_transfers_passes_with_the_config_state() {
            let mut nodes = vec![node(
                "mc",
                NodeType::Exercise(exercise("mc1", ("MultiCall", "MultiCall"), "Execute_MultiCall", &[ME], false, &["a", "b"])),
            )];
            nodes.extend(transfer_nodes("a", BOB, "10.0000000000", "in1", "90.0000000000"));
            nodes.extend(transfer_nodes("b", EVE, "0.5000000000", "in2", "4.5000000000"));
            let inputs = vec![config_state("cs1"), amulet("in1", ME, "100.0000000000"), amulet("in2", ME, "5.0000000000")];
            let bytes = encode(&["mc"], nodes, inputs);
            let op = |op| MultiCallOp { op: Some(op) };
            let target = |receiver: &str, amount: &str| McTransferTarget { receiver: receiver.into(), amount: amount.into(), description: None };
            let params = Params::ExecuteMulticall(ExecuteMultiCallParams {
                operations: vec![op(McOp::BatchTransfer(McBatchTransfer {
                    instrument_admin: DSO.into(),
                    instrument_id: AMULET.into(),
                    targets: vec![target(BOB, "10"), target(EVE, "0.5")],
                    ..Default::default()
                }))],
                holding_cids: vec![],
            });
            let e = OperationExpectation::ExecuteMulticall { party: ME.into(), op_count: 1, terms: None };
            assert_eq!(checked(&e, OwnRequest::Ledger(Some(&params)), &bytes), Ok(()));
        }

        /// One root create of the agent's own request, as the ledger-service prepares it.
        fn request_tx(cid: &str, template: (&str, &str), argument: Value) -> Vec<u8> {
            encode(&["r"], vec![node("r", NodeType::Create(create(cid, template, argument, &[ME])))], Vec::new())
        }

        #[test]
        fn a_preapproval_and_a_user_service_request_of_a_linked_agent_pass() {
            use orderbook_proto::ledger::{RequestPreapprovalParams, RequestUserServiceParams};
            let dso = val(Sum::Optional(Box::new(v2::Optional { value: Some(Box::new(party(DSO))) })));
            let proposal = record(vec![("receiver", party(ME)), ("provider", party(BOB)), ("expectedDso", dso)]);
            let bytes = request_tx("p1", ("Splice.Wallet.TransferPreapproval", "TransferPreapprovalProposal"), proposal);
            let params = Params::RequestPreapproval(RequestPreapprovalParams {
                instrument_admin: DSO.into(),
                instrument_allowances: vec![],
                operator: BOB.into(),
            });
            let e = OperationExpectation::RequestPreapproval { party: ME.into(), operator: None, instrument_admin: None };
            assert_eq!(checked(&e, OwnRequest::Ledger(Some(&params)), &bytes), Ok(()));
            let user = record(vec![("operator", party(BOB)), ("user", party(ME))]);
            let bytes = request_tx("u1", ("Utility.Settlement.App.V1.Service.User", "UserServiceRequest"), user.clone());
            let params = Params::RequestUserService(RequestUserServiceParams { reference_id: None, party_name: None });
            let e = OperationExpectation::RequestUserService { party: ME.into() };
            assert_eq!(checked(&e, OwnRequest::Ledger(Some(&params)), &bytes), Ok(()));
            // The same entity in another module is still outside the model.
            let bytes = request_tx("u2", ("Utility.Collateral.App.Service.User", "UserServiceRequest"), user);
            match checked(&e, OwnRequest::Ledger(Some(&params)), &bytes) {
                Err(ContentRefusal::Unmodelled(templates)) => {
                    assert_eq!(templates, ["Utility.Collateral.App.Service.User:UserServiceRequest"])
                }
                other => panic!("expected the lookalike to refuse, got {other:?}"),
            }
        }

        const SERVICE_T: (&str, &str) = ("AtomicDVP", "AtomicDVPService");
        const TICKET_T: (&str, &str) = ("AtomicDVP", "SettlementTicket");
        const HOLDING_T: (&str, &str) = ("Utility.Registry.Holding.V0.Holding", "Holding");
        const FACTORY_T: (&str, &str) = ("Utility.Registry.App.V0.Service.AllocationFactory", "AllocationFactory");
        const REG: &str = "reg::1220ab";

        fn reg_holding(cid: &str, owner: &str, amount: &str) -> Create {
            let text = |t: &str| val(Sum::Text(t.into()));
            let instrument = record(vec![("source", party(REG)), ("id", text("TOK")), ("scheme", text("s"))]);
            let arg = record(vec![("registrar", party(REG)), ("owner", party(owner)), ("instrument", instrument), ("amount", numeric(amount))]);
            create(cid, HOLDING_T, arg, &[REG, owner])
        }

        /// The service root `choice` with `children`, as the SDK's AtomicDVPService builders submit it.
        fn service_root(choice: &str, children: &[&str]) -> daml_transaction::Node {
            node("r", NodeType::Exercise(exercise("svc", SERVICE_T, choice, &[ME], false, children)))
        }

        /// A split of the agent's 100 TOK into two outputs of 10 and the change, one
        /// self-transfer per output; the second output is owned by `second`.
        fn split(second: &str) -> Vec<u8> {
            let transfer = |id: &str, children: &[&str]| {
                node(id, NodeType::Exercise(exercise("fac", FACTORY_T, "TransferFactory_Transfer", &[ME], false, children)))
            };
            let archive = |id: &str, cid: &str| node(id, NodeType::Exercise(exercise(cid, HOLDING_T, "Archive", &[REG, ME], true, &[])));
            let nodes = vec![
                service_root("AtomicDVPService_SplitHoldings", &["t1", "t2"]),
                transfer("t1", &["a1", "o1", "c1"]),
                archive("a1", "in1"),
                node("o1", NodeType::Create(reg_holding("out1", ME, "10.0000000000"))),
                node("c1", NodeType::Create(reg_holding("ch1", ME, "90.0000000000"))),
                transfer("t2", &["a2", "o2", "c2"]),
                archive("a2", "ch1"),
                node("o2", NodeType::Create(reg_holding("out2", second, "10.0000000000"))),
                node("c2", NodeType::Create(reg_holding("ch2", ME, "80.0000000000"))),
            ];
            encode(&["r"], nodes, vec![reg_holding("in1", ME, "100.0000000000")])
        }

        fn split_holdings() -> OperationExpectation {
            OperationExpectation::SplitHoldings { lp_party: ME.into(), instrument_id: "TOK".into(), split_count: 1, input_cids: vec!["in1".into()] }
        }

        #[test]
        fn a_split_of_the_agents_own_holdings_passes() {
            let bytes = split(ME);
            let facts = facts_of(&bytes).unwrap();
            assert!(facts.unmodelled.is_empty() && facts.outflows.is_empty(), "{facts:?}");
            assert_eq!(checked(&split_holdings(), OwnRequest::Atomic(None), &bytes), Ok(()));
        }

        #[test]
        fn a_split_output_for_another_party_is_an_unexpected_outflow() {
            let result = checked(&split_holdings(), OwnRequest::Atomic(None), &split(BOB));
            assert!(matches!(&result, Err(ContentRefusal::UnexpectedOutflow { flow, .. }) if flow.to == BOB), "{result:?}");
        }

        #[test]
        fn a_create_of_the_service_stays_outside_the_model() {
            let bytes = request_tx("s1", SERVICE_T, record(vec![("provider", party(ME))]));
            let result = checked(&split_holdings(), OwnRequest::Atomic(None), &bytes);
            assert_eq!(result, Err(ContentRefusal::Unmodelled(vec![SERVICE_TEMPLATE.into()])));
        }

        /// The venue `cid` of the agent with provider BOB for TOK-CC, under the quote key `key`.
        fn venue_contract(cid: &str, key: &str) -> Create {
            let text = |t: &str| val(Sum::Text(t.into()));
            let instrument = |admin: &str, id: &str| record(vec![("admin", party(admin)), ("id", text(id))]);
            let arg = record(vec![
                ("provider", party(BOB)),
                ("lp", party(ME)),
                ("pairName", text("TOK-CC")),
                ("baseInstrumentId", instrument(REG, "TOK")),
                ("quoteInstrumentId", instrument(DSO, "Amulet")),
                ("quotePublicKey", text(key)),
            ]);
            create(cid, ("AtomicDVP", "AtomicDVP"), arg, &[ME, BOB])
        }

        /// The service's venue creation, as its builder submits it, of a venue under `key`.
        fn create_venue(key: &str) -> Vec<u8> {
            let venue = node("1", NodeType::Create(venue_contract("v1", key)));
            encode(&["r"], vec![service_root("AtomicDVPService_CreateVenue", &["1"]), venue], Vec::new())
        }

        #[test]
        fn a_venue_is_signed_only_under_the_requested_key() {
            let create = OperationExpectation::CreateAtomicDvpVenue {
                lp_party: ME.into(),
                pair_name: "TOK-CC".into(),
                quote_public_key_spki_hex: "30aa".into(),
            };
            let params = AtomicParams::CreateAtomicDvpVenue(orderbook_proto::rfqv2::CreateAtomicDvpVenueParams {
                pair_name: "TOK-CC".into(),
                base_instrument_id: "TOK".into(),
                base_instrument_admin: REG.into(),
                quote_instrument_id: "Amulet".into(),
                quote_instrument_admin: DSO.into(),
                quote_public_key_spki_hex: "30aa".into(),
            });
            assert_eq!(checked(&create, OwnRequest::Atomic(Some(&params)), &create_venue("30aa")), Ok(()));
            let result = checked(&create, OwnRequest::Atomic(Some(&params)), &create_venue("30bb"));
            assert!(is_venue_mismatch(&result, "quote key"), "{result:?}");
            // A key update creates the venue again under the new key.
            let update_root = exercise("v1", ("AtomicDVP", "AtomicDVP"), "AtomicDVP_UpdateKey", &[ME], true, &["1"]);
            let update_key = encode(
                &["r"],
                vec![node("r", NodeType::Exercise(update_root)), node("1", NodeType::Create(venue_contract("v2", "30bb")))],
                vec![venue_contract("v1", "30aa")],
            );
            let update = |key: &str| OperationExpectation::UpdateVenueKey {
                lp_party: ME.into(),
                venue_cid: "v1".into(),
                new_key_spki_hex: key.into(),
            };
            assert_eq!(checked(&update("30BB"), OwnRequest::Atomic(None), &update_key), Ok(()));
            let result = checked(&update("30cc"), OwnRequest::Atomic(None), &update_key);
            assert!(is_venue_mismatch(&result, "quote key"), "{result:?}");
            let retire = OperationExpectation::RetireVenue { lp_party: ME.into(), venue_cid: "v1".into() };
            assert!(is_root_mismatch(&checked(&retire, OwnRequest::Atomic(None), &update_key)));
        }

        #[test]
        fn ticket_and_venue_upkeep_on_the_service_passes() {
            let ticket = |cid: &str| create(cid, TICKET_T, record(vec![("lp", party(ME)), ("ticketId", val(Sum::Text(cid.into())))]), &[ME]);
            let issue = encode(
                &["r"],
                vec![
                    service_root("AtomicDVPService_IssueTickets", &["1", "2"]),
                    node("1", NodeType::Create(ticket("tk1"))),
                    node("2", NodeType::Create(ticket("tk2"))),
                ],
                Vec::new(),
            );
            let fetch = Fetch {
                lf_version: "2.1".into(),
                contract_id: "tk1".into(),
                package_name: "pkg".into(),
                template_id: Some(ident(TICKET_T)),
                acting_parties: vec![ME.into()],
                ..Default::default()
            };
            let cancel = encode(
                &["r"],
                vec![
                    service_root("AtomicDVPService_CancelTickets", &["1", "2"]),
                    node("1", NodeType::Fetch(fetch)),
                    node("2", NodeType::Exercise(exercise("tk1", TICKET_T, "Archive", &[ME], true, &[]))),
                ],
                vec![ticket("tk1")],
            );
            let me = || ME.to_string();
            let cases = [
                (OperationExpectation::IssueTickets { lp_party: me(), ticket_count: 2 }, issue),
                (OperationExpectation::CancelTickets { lp_party: me(), ticket_count: 1 }, cancel),
                (
                    OperationExpectation::CreateAtomicDvpVenue { lp_party: me(), pair_name: "TOK-CC".into(), quote_public_key_spki_hex: "30aa".into() },
                    create_venue("30AA"),
                ),
            ];
            for (e, bytes) in &cases {
                let facts = facts_of(bytes).unwrap();
                assert!(facts.unmodelled.is_empty() && facts.outflows.is_empty(), "{e:?}: {facts:?}");
                assert_eq!(checked(e, OwnRequest::Atomic(None), bytes), Ok(()), "{e:?}");
            }
            // Each tree is refused under another of the three operations.
            for (i, (e, _)) in cases.iter().enumerate() {
                let (_, other) = &cases[(i + 1) % cases.len()];
                assert!(is_root_mismatch(&checked(e, OwnRequest::Atomic(None), other)), "{e:?}");
            }
        }

        #[test]
        fn an_unknown_splice_template_still_refuses() {
            let mut nodes = transfer_nodes_with("r", TRAFFIC, "500.0000000000", "in1", "9.5000000000", &["x", "y"]);
            let extra = [
                ("x", ("Splice.ExternalPartyAmuletRules", "ExternalPartyConfigState")),
                ("y", ("Splice.AmuletEventLog", "AmuletEventLogV2")),
            ];
            for (id, template) in extra {
                nodes.push(node(id, NodeType::Create(create(id, template, record(vec![("dso", party(DSO))]), &[DSO]))));
            }
            let bytes = encode(&["r"], nodes, vec![config_state("cs1"), amulet("in1", ME, "509.5000000000")]);
            let e = OperationExpectation::PrepayTraffic { sender_party: ME.into(), amount: "500".into(), command_id: "c".into(), receiver_party: None, dso_party: None };
            match checked(&e, OwnRequest::Ledger(None), &bytes) {
                Err(ContentRefusal::Unmodelled(templates)) => assert_eq!(
                    templates,
                    ["Splice.AmuletEventLog:AmuletEventLogV2", "Splice.ExternalPartyAmuletRules:ExternalPartyConfigState"]
                ),
                other => panic!("expected the unmodelled templates to refuse, got {other:?}"),
            }
        }

        // --- USDCx bridge operations, as utility-bridge-v0 and the registry's burn-mint factory build them ---

        const AGREEMENT_T: (&str, &str) = ("Utility.Bridge.V0.Agreement.User", "BridgeUserAgreement");
        const REQUEST_T: (&str, &str) = ("Utility.Bridge.V0.Agreement.User", "BridgeUserAgreementRequest");
        const TERMINATED_T: (&str, &str) = ("Utility.Bridge.V0.Agreement.User", "TerminatedBridgeUserAgreement");
        const DEPOSIT_T: (&str, &str) = ("Utility.Bridge.V0.Attestation.Deposit", "DepositAttestation");
        const WITHDRAW_T: (&str, &str) = ("Utility.Bridge.V0.Attestation.Withdraw", "WithdrawAttestation");
        const REVOKED_T: (&str, &str) = ("Utility.Bridge.V0.Attestation.Withdraw", "RevokedWithdrawAttestation");
        const CREDENTIAL_T: (&str, &str) = ("Utility.Credential.V0.Credential", "Credential");
        const CONFIGURATION_T: (&str, &str) = ("Utility.Registry.V0.Configuration.Instrument", "InstrumentConfiguration");
        const ETH_TO: &str = "0x00000000000000000000000000000000000000aa";

        fn text(t: &str) -> Value {
            val(Sum::Text(t.into()))
        }

        fn fetch_of(cid: &str, template: (&str, &str)) -> NodeType {
            NodeType::Fetch(Fetch {
                lf_version: "2.1".into(),
                contract_id: cid.into(),
                package_name: "pkg".into(),
                template_id: Some(ident(template)),
                acting_parties: vec![ME.into()],
                ..Default::default()
            })
        }

        fn usdcx_holding(cid: &str, owner: &str, amount: &str) -> Create {
            let instrument = record(vec![("source", party(REG)), ("id", text("USDCx")), ("scheme", text("RegistrarInternalScheme"))]);
            let arg = record(vec![("registrar", party(REG)), ("owner", party(owner)), ("instrument", instrument), ("amount", numeric(amount))]);
            create(cid, HOLDING_T, arg, &[REG, owner])
        }

        fn agreement(cid: &str, pre_approval: bool) -> Create {
            let arg = record(vec![("user", party(ME)), ("preApproval", val(Sum::Bool(pre_approval)))]);
            create(cid, AGREEMENT_T, arg, &[BOB, ME])
        }

        /// The burn-mint step every bridge mint, burn and reclaim runs: a bridge credential is
        /// created and archived around the factory's `BurnMintFactory_BurnMint`, whose
        /// `AllocationFactory_InternalBurnMint` fetches the instrument configuration, reads the
        /// credential, fetches and archives `inputs`, creates `outputs` and logs the change on a
        /// holding. Returns the ids of its top nodes and all of its nodes.
        fn burn_mint(inputs: &[&str], outputs: Vec<Create>) -> (Vec<String>, Vec<daml_transaction::Node>) {
            let anchor = outputs.first().map(|c| c.contract_id.clone()).or_else(|| inputs.first().map(|c| c.to_string())).unwrap();
            let mut inner = vec!["bm-cfg".to_string(), "bm-get".to_string()];
            inner.extend((0..inputs.len()).map(|i| format!("bm-f{i}")));
            inner.extend((0..outputs.len()).map(|i| format!("bm-o{i}")));
            inner.push("bm-log".into());
            inner.extend((0..inputs.len()).map(|i| format!("bm-x{i}")));
            let inner_ids: Vec<&str> = inner.iter().map(String::as_str).collect();
            let mut factory = exercise("fac1", FACTORY_T, "BurnMintFactory_BurnMint", &[ME], false, &["bm-ibm"]);
            factory.interface_id = Some(ident(("Splice.Api.Token.BurnMintV1", "BurnMintFactory")));
            let internal = exercise("fac1", FACTORY_T, "AllocationFactory_InternalBurnMint", &[ME], false, &inner_ids);
            let mut log = exercise(&anchor, HOLDING_T, "EventLog_HoldingsChange", &[REG], false, &[]);
            log.interface_id = Some(ident(("Splice.Api.Token.TransferEventsV2", "EventLog")));
            let credential = create("cred1", CREDENTIAL_T, record(vec![("issuer", party(BOB)), ("holder", party(ME))]), &[BOB]);
            let mut nodes = vec![
                node("bm-c", NodeType::Create(credential)),
                node("bm", NodeType::Exercise(factory)),
                node("bm-ibm", NodeType::Exercise(internal)),
                node("bm-cfg", fetch_of("cfg1", CONFIGURATION_T)),
                node("bm-get", NodeType::Exercise(exercise("cred1", CREDENTIAL_T, "Credential_Get", &[REG], false, &[]))),
            ];
            for (i, cid) in inputs.iter().enumerate() {
                nodes.push(node(&format!("bm-f{i}"), fetch_of(cid, HOLDING_T)));
                nodes.push(node(&format!("bm-x{i}"), NodeType::Exercise(exercise(cid, HOLDING_T, "Archive", &[REG, ME], true, &[]))));
            }
            for (i, c) in outputs.into_iter().enumerate() {
                nodes.push(node(&format!("bm-o{i}"), NodeType::Create(c)));
            }
            nodes.push(node("bm-log", NodeType::Exercise(log)));
            nodes.push(node("bm-a", NodeType::Exercise(exercise("cred1", CREDENTIAL_T, "Archive", &[BOB], true, &[]))));
            (vec!["bm-c".into(), "bm".into(), "bm-a".into()], nodes)
        }

        /// The root `choice` on the agent's agreement `ag1` over `children`, which `nodes` hold.
        fn on_agreement(choice: &str, consuming: bool, children: &[String], mut nodes: Vec<daml_transaction::Node>, inputs: Vec<Create>) -> Vec<u8> {
            let children: Vec<&str> = children.iter().map(String::as_str).collect();
            nodes.push(node("r", NodeType::Exercise(exercise("ag1", AGREEMENT_T, choice, &[ME], consuming, &children))));
            encode(&["r"], nodes, [vec![agreement("ag1", false)], inputs].concat())
        }

        /// A mint of the deposit `dep1`: 10 USDCx for `owner`.
        fn usdcx_mint(owner: &str) -> Vec<u8> {
            let (path, mut nodes) = burn_mint(&[], vec![usdcx_holding("out1", owner, "10.0000000000")]);
            let path: Vec<&str> = path.iter().map(String::as_str).collect();
            nodes.push(node("d", fetch_of("dep1", DEPOSIT_T)));
            nodes.push(node("m", NodeType::Exercise(exercise("dep1", DEPOSIT_T, "DepositAttestation_Mint", &[ME], true, &path))));
            let deposit = record(vec![("recipient", party(owner)), ("amount", numeric("10.0000000000"))]);
            let deposit = create("dep1", DEPOSIT_T, deposit, &[REG, BOB]);
            on_agreement("BridgeUserAgreement_Mint", false, &["d".into(), "m".into()], nodes, vec![deposit])
        }

        /// A burn of `amount` to `destination` from the agent's 10 and 5 USDCx, keeping `change`.
        fn usdcx_burn(destination: &str, amount: &str, change: &str) -> Vec<u8> {
            let (path, mut nodes) = burn_mint(&["in1", "in2"], vec![usdcx_holding("ch1", ME, change)]);
            let valid = val(Sum::Variant(Box::new(v2::Variant { variant_id: None, constructor: "Valid".into(), value: Some(Box::new(party(ME))) })));
            let instrument = record(vec![("admin", party(REG)), ("id", text("USDCx"))]);
            let attestation = record(vec![
                ("amount", numeric(amount)),
                ("sourceDepositor", valid),
                ("destinationRecipient", text(destination)),
                ("instrumentId", instrument),
            ]);
            nodes.push(node("h1", fetch_of("in1", HOLDING_T)));
            nodes.push(node("h2", fetch_of("in2", HOLDING_T)));
            nodes.push(node("w", NodeType::Create(create("w1", WITHDRAW_T, attestation, &[REG, BOB, ME]))));
            let children = [vec!["h1".to_string(), "h2".to_string()], path, vec!["w".to_string()]].concat();
            let inputs = vec![usdcx_holding("in1", ME, "10.0000000000"), usdcx_holding("in2", ME, "5.0000000000")];
            on_agreement("BridgeUserAgreement_Burn", false, &children, nodes, inputs)
        }

        /// A reclaim of the revoked withdrawal `rv1` of 10 USDCx.
        fn usdcx_reclaim() -> Vec<u8> {
            let (path, mut nodes) = burn_mint(&[], vec![usdcx_holding("out1", ME, "10.0000000000")]);
            let path: Vec<&str> = path.iter().map(String::as_str).collect();
            nodes.push(node("f", fetch_of("rv1", REVOKED_T)));
            nodes.push(node(
                "x",
                NodeType::Exercise(exercise("rv1", REVOKED_T, "RevokedWithdrawAttestation_ReclaimHolding", &[ME], true, &path)),
            ));
            let revoked = create("rv1", REVOKED_T, record(vec![("reason", text("expired"))]), &[REG, BOB]);
            on_agreement("BridgeUserAgreement_ReclaimHolding", false, &["f".into(), "x".into()], nodes, vec![revoked])
        }

        fn usdcx_burn_expectation(amount: &str) -> OperationExpectation {
            OperationExpectation::UsdcxBurn {
                party: ME.into(),
                network: "mainnet".into(),
                amount: amount.into(),
                destination_recipient: ETH_TO.into(),
                request_id: "r1".into(),
                command_id: "cmd".into(),
            }
        }

        fn usdcx_mint_expectation() -> OperationExpectation {
            OperationExpectation::UsdcxMint {
                party: ME.into(),
                network: "mainnet".into(),
                deposit_attestation_cid: "dep1".into(),
                command_id: "cmd".into(),
            }
        }

        fn usdcx_request(template: (&str, &str)) -> Vec<u8> {
            request_tx("rq1", template, record(vec![("user", party(ME)), ("preApproval", val(Sum::Bool(false)))]))
        }

        #[test]
        fn usdcx_operations_of_a_linked_agent_pass_with_their_bridge_trees() {
            let net = || "mainnet".to_string();
            let terminated = create("tm1", TERMINATED_T, record(vec![("reason", text(""))]), &[BOB, ME]);
            let cases = [
                (
                    OperationExpectation::UsdcxRequestAgreement { party: ME.into(), network: net(), pre_approval: false, command_id: "cmd".into() },
                    usdcx_request(REQUEST_T),
                ),
                (usdcx_mint_expectation(), usdcx_mint(ME)),
                (usdcx_burn_expectation("10.5"), usdcx_burn(ETH_TO, "10.5000000000", "4.5000000000")),
                (
                    OperationExpectation::UsdcxReclaimHolding {
                        party: ME.into(),
                        network: net(),
                        revoked_withdraw_attestation_cid: "rv1".into(),
                        command_id: "cmd".into(),
                    },
                    usdcx_reclaim(),
                ),
                (
                    OperationExpectation::UsdcxUpdatePreApproval { party: ME.into(), network: net(), pre_approval: true },
                    on_agreement(
                        "BridgeUserAgreement_UpdatePreApproval",
                        true,
                        &["n".into()],
                        vec![node("n", NodeType::Create(agreement("ag2", true)))],
                        Vec::new(),
                    ),
                ),
                (
                    OperationExpectation::UsdcxTerminateAgreement { party: ME.into(), network: net(), reason: String::new() },
                    on_agreement("BridgeUserAgreement_Terminate", true, &["n".into()], vec![node("n", NodeType::Create(terminated))], Vec::new()),
                ),
            ];
            for (e, bytes) in &cases {
                let facts = facts_of(bytes).unwrap();
                assert!(facts.unmodelled.is_empty() && facts.unlisted_inputs.is_empty(), "{e:?}: {facts:?}");
                assert_eq!(checked(e, OwnRequest::Ledger(None), bytes), Ok(()), "{e:?}");
            }
        }

        #[test]
        fn a_usdcx_operation_moves_nothing_beyond_its_own_burn() {
            // A mint whose holding goes to another party is refused as that party's holding.
            let result = checked(&usdcx_mint_expectation(), OwnRequest::Ledger(None), &usdcx_mint(BOB));
            assert!(matches!(&result, Err(ContentRefusal::UnexpectedOutflow { flow, .. }) if flow.to == BOB), "{result:?}");
            // A burn is signed only for the requested amount to the requested address.
            let other_address = usdcx_burn("0x00000000000000000000000000000000000000bb", "10.5000000000", "4.5000000000");
            let more = usdcx_burn(ETH_TO, "11.0000000000", "4.0000000000");
            for bytes in [other_address, more] {
                let result = checked(&usdcx_burn_expectation("10.5"), OwnRequest::Ledger(None), &bytes);
                assert!(
                    matches!(&result, Err(ContentRefusal::UnexpectedOutflow { flow, .. }) if flow.kind == FlowKind::Burn),
                    "{result:?}"
                );
            }
        }

        #[test]
        fn a_bridge_lookalike_in_another_module_stays_outside_the_model() {
            let e = OperationExpectation::UsdcxRequestAgreement {
                party: ME.into(),
                network: "mainnet".into(),
                pre_approval: false,
                command_id: "cmd".into(),
            };
            match checked(&e, OwnRequest::Ledger(None), &usdcx_request(("Utility.Bridge.V1.Agreement.User", "BridgeUserAgreementRequest"))) {
                Err(ContentRefusal::Unmodelled(templates)) => {
                    assert_eq!(templates, ["Utility.Bridge.V1.Agreement.User:BridgeUserAgreementRequest"])
                }
                other => panic!("expected the lookalike to refuse, got {other:?}"),
            }
        }
    }
}
