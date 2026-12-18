//! The content check before a transaction signature: a locally computed hash, the party
//! alone submitting, modelled templates, and only the legs its own request explains.

use std::fmt;

use agent_control::binding::{CC_INSTRUMENT_ID as AMULET, SETTLE_CHOICE, VENUE_TEMPLATE};
use agent_control::{Command, PartyId, check_command_id};
use orderbook_proto::ledger::multi_call_op::Op as McOp;
use orderbook_proto::ledger::prepare_transaction_request::Params;
use orderbook_proto::rfqv2::prepare_atomic_transaction_request::Params as AtomicParams;
use rust_decimal::Decimal;
use tx_verifier::facts::{DvpTerms, ExerciseFact, FlowKind, QuoteSide, SERVICE_TEMPLATE, TxFacts, ValueFlow};
use tx_verifier::{ExpectedDvpTerms, HashCheck, OperationExpectation, VerificationResult};

/// What the check takes from its caller besides the transaction and the request.
pub struct ContentEnv<'a> {
    /// The time allocation deadlines are judged at, in microseconds since the epoch.
    pub now_micros: i64,
    /// Whether a purchase reference is a traffic purchase the caller is paying.
    pub open_purchase: &'a dyn Fn(&str) -> bool,
    /// When set, a venue's quote key must be one of these SPKIs, in hex.
    pub pinned_quote_keys: Option<&'a [String]>,
}

/// Platform parties pinned in the agent's own env, never taken from server data.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlatformParties {
    pub fee: Option<String>,
    pub prepaid_traffic: Option<String>,
    /// Receives top-ups paid in a token other than CC.
    pub traffic_fee: Option<String>,
}

impl PlatformParties {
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
pub const FEE_PIN: &str = "PARTY_FEE";
pub const PREPAID_TRAFFIC_PIN: &str = "PARTY_PREPAID_TRAFFIC";
pub const TRAFFIC_FEE_PIN: &str = "PARTY_TRAFFIC_FEE";

/// `text` with control, line separator and bidi characters replaced by spaces.
pub fn clean(text: &str) -> String {
    text.chars().map(|c| if crate::text::is_log_unsafe(c) { ' ' } else { c }).collect()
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
    env: &ContentEnv<'_>,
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
    let now = env.now_micros;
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
    env: &ContentEnv<'_>,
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
            McOp::Allocate(a) => legs.extend(allocate_legs(env, agent, facts, &a.proposal_id, terms)?),
            McOp::AcceptDvp(a) => legs.extend(allocate_legs(env, agent, facts, &a.proposal_id, terms)?),
            McOp::AcceptDvpAndAllocate(a) => legs.extend(allocate_legs(env, agent, facts, &a.proposal_id, terms)?),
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
    env: &ContentEnv<'_>,
    platform: &PlatformParties,
    receiver: &str,
    reference: Option<&str>,
    facts: &TxFacts,
) -> Result<TrafficFeeLeg, ContentRefusal> {
    let open = reference.filter(|r| (env.open_purchase)(r));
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
    env: &ContentEnv<'_>,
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
                match traffic_fee_leg(env, platform, receiver_party, reference, facts)? {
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
        E::Allocate { proposal_id, terms, .. } => allocate_legs(env, agent, facts, proposal_id, terms.as_ref())?,
        E::ExecuteMulticall { terms, .. } => match ledger_params {
            Some(params) => multicall_legs(env, agent, facts, params, terms.as_ref())?,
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
    env: &ContentEnv<'_>,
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
    if env.pinned_quote_keys.is_some_and(|keys| !keys.iter().any(|k| k.eq_ignore_ascii_case(key))) {
        return refuse("pinned quote key");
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
    env: &ContentEnv<'_>,
    agent: &str,
    platform: &PlatformParties,
    expectation: &OperationExpectation,
    request: OwnRequest<'_>,
    verification: &VerificationResult,
    facts: &Result<TxFacts, String>,
) -> Result<(), ContentRefusal> {
    check_content(env, agent, platform, expectation, request, verification, facts, None)
}

/// [`check_before_signing`] for a transaction `command` directs: it carries exactly the
/// command's Canton command id.
#[allow(clippy::too_many_arguments)]
pub fn check_before_signing_directed(
    env: &ContentEnv<'_>,
    agent: &str,
    platform: &PlatformParties,
    expectation: &OperationExpectation,
    request: OwnRequest<'_>,
    verification: &VerificationResult,
    facts: &Result<TxFacts, String>,
    command: &Command,
) -> Result<(), ContentRefusal> {
    check_content(env, agent, platform, expectation, request, verification, facts, Some(command))
}

#[allow(clippy::too_many_arguments)]
fn check_content(
    env: &ContentEnv<'_>,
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
    let operation = crate::kind::operation_kind(expectation);
    if let Some(root) = expected_root(expectation) {
        check_root(operation, root, facts)?;
    }
    check_venues(env, agent, operation, expectation, request, facts)?;
    check_command_id(directed, &facts.command_id).map_err(|e| {
        ContentRefusal::BadRequest(format!("the transaction's command id {:?} is refused: {}", facts.command_id, e.code_name()))
    })?;
    let (legs, missing_pin) = expected_legs(env, agent, platform, expectation, request, facts)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn request_amounts_must_be_exact_decimals() {
        for bad in ["1e3", "", "+1", "1.", ".5", "-1", " 1"] {
            assert!(amount(bad, "x").is_err(), "{bad}");
        }
        assert_eq!(amount("1.50", "x").unwrap(), Decimal::from_str_exact("1.5").unwrap());
    }
}
