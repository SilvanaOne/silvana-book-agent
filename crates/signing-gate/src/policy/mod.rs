//! What may be signed for a party: invariants that always hold, then its rules, whose
//! refusals a party in observe mode only logs.

pub mod mapper;
pub mod quote;
pub mod tickets;

use std::collections::BTreeMap;

use agent_control::{
    Amount, DEFAULT_LINKED_RULES, EvalContext, InstrumentId, InstrumentRef, Intent, OperationClass, OperationKind,
    PartyId, PlatformParties, ReasonCode, Rules, UsageDelta, UsageTotals, UtcTime, check_packages, class_of, evaluate,
};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::kind::FeeConsentKind;
use crate::order::PaymentOrder;
use crate::record::{CeremonyKind, Instrument, PartyRecord, PartyState, PolicyMode};
use crate::recompute::{OpSlot, Recomputed, Subject, TransactionSubject};
use crate::refusal::{Refusal, RefusalCode};
use tickets::TicketThresholds;

/// Counts kept beside the evaluator's amounts, each over its own rolling window.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Counter {
    IssueTickets,
    SplitHoldings,
    SessionCerts,
    Quotes,
}

impl Counter {
    pub const ALL: [Self; 4] = [
        Self::IssueTickets,
        Self::SplitHoldings,
        Self::SessionCerts,
        Self::Quotes,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::IssueTickets => "issue_tickets",
            Self::SplitHoldings => "split_holdings",
            Self::SessionCerts => "session_certs",
            Self::Quotes => "quotes",
        }
    }

    /// The window the count is kept over, in seconds.
    pub fn window_secs(self) -> i64 {
        match self {
            Self::IssueTickets | Self::SplitHoldings => 86_400,
            Self::SessionCerts => 3_600,
            Self::Quotes => 60,
        }
    }

    /// The most signatures the record allows inside one window.
    pub fn cap(self, record: &PartyRecord) -> u64 {
        u64::from(match self {
            Self::IssueTickets => record.count_caps.issue_tickets_per_day,
            Self::SplitHoldings => record.count_caps.split_holdings_per_day,
            Self::SessionCerts => record.count_caps.session_certs_per_hour,
            Self::Quotes => record.quote_limits.max_per_minute,
        })
    }
}

/// What a signature adds to the usage once it is made.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    pub amounts: Vec<UsageDelta>,
    pub counts: Vec<Counter>,
}

/// The usage inside each window before this request, as the store read it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UsageSnapshot {
    pub totals: UsageTotals,
    pub counts: BTreeMap<Counter, u64>,
}

impl UsageSnapshot {
    pub fn count(&self, counter: Counter) -> u64 {
        self.counts.get(&counter).copied().unwrap_or(0)
    }
}

/// What policy decides a request by, besides the request itself.
pub struct PolicyInput<'a> {
    pub record: &'a PartyRecord,
    pub rules: &'a Rules,
    pub party: &'a PartyId,
    pub now_micros: i64,
    pub usage: &'a UsageSnapshot,
    pub thresholds: &'a TicketThresholds,
}

impl PolicyInput<'_> {
    fn now(&self) -> Result<UtcTime, Refusal> {
        UtcTime::from_unix_secs(self.now_micros.div_euclid(1_000_000))
            .ok_or_else(|| Refusal::new(RefusalCode::Internal, "the clock is out of range"))
    }
}

/// What policy decided.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// Sign and record `usage`; `observed` is a rules refusal that observe mode only logs.
    Sign {
        usage: Usage,
        observed: Option<Refusal>,
    },
    /// An invariant refused; nothing overrides it.
    Refuse(Refusal),
    /// The rules refused; an approval could override it, recording `usage`.
    RulesRefuse { refusal: Refusal, usage: Usage },
}

impl Verdict {
    /// The refusal, whichever kind refused.
    pub fn refusal(&self) -> Option<&Refusal> {
        match self {
            Self::Sign { .. } => None,
            Self::Refuse(refusal) | Self::RulesRefuse { refusal, .. } => Some(refusal),
        }
    }
}

/// Decides `recomputed` for the party: an invariant always refuses, a rule refuses only in
/// enforce mode.
pub fn decide(input: &PolicyInput<'_>, recomputed: &Recomputed) -> Verdict {
    decide_ordered(input, recomputed, None)
}

/// As [`decide`], for a request that came with an order: a transaction is then exactly the
/// ordered payment, and the rules refuse it for good in both modes.
pub fn decide_ordered(input: &PolicyInput<'_>, recomputed: &Recomputed, order: Option<&PaymentOrder>) -> Verdict {
    match judge(input, recomputed, order) {
        Err(refusal) => Verdict::Refuse(refusal),
        Ok(Judged { usage, rules: None }) => Verdict::Sign {
            usage,
            observed: None,
        },
        Ok(Judged {
            usage,
            rules: Some(refusal),
        }) => match input.record.policy_mode {
            PolicyMode::Enforce => Verdict::RulesRefuse { refusal, usage },
            PolicyMode::Observe => Verdict::Sign {
                usage,
                observed: Some(refusal),
            },
        },
    }
}

/// The usage to record and a rules refusal, if any; an `Err` is an invariant refusal.
struct Judged {
    usage: Usage,
    rules: Option<Refusal>,
}

impl Judged {
    fn free() -> Self {
        Self {
            usage: Usage::default(),
            rules: None,
        }
    }
}

fn refusal(code: RefusalCode, reason: impl Into<String>) -> Refusal {
    Refusal::new(code, reason)
}

fn state_refusal(state: PartyState, what: &str) -> Refusal {
    refusal(RefusalCode::PartyState, format!("{what} is not signed in {}", state.as_str()))
}

/// While its operational pair is recovered, a party signs only with the pending pair: the old one
/// is presumed lost or taken.
fn recovering_with_old_keys(record: &PartyRecord, recomputed: &Recomputed) -> bool {
    record.ceremony_order == Some(CeremonyKind::OpRecovery)
        && (recomputed.op.as_ref().is_some_and(|op| op.slot != OpSlot::Pending)
            || recomputed.fee.is_some()
            || recomputed.quote.is_some())
}

fn judge(input: &PolicyInput<'_>, recomputed: &Recomputed, order: Option<&PaymentOrder>) -> Result<Judged, Refusal> {
    if recovering_with_old_keys(input.record, recomputed) {
        return Err(refusal(
            RefusalCode::PartyState,
            "while its operational pair is recovered, the party signs only the recovery",
        ));
    }
    let state = input.record.state;
    let live = state.is_operating() || state == PartyState::Retiring;
    match &recomputed.subject {
        Subject::Transaction(tx) => transaction(input, tx, order),
        Subject::FeeConsent { kind, fees_json, .. } => {
            if !live {
                return Err(state_refusal(state, "a fee consent"));
            }
            if *kind == FeeConsentKind::PayFee && state == PartyState::Retiring {
                return Err(state_refusal(state, "a trade's fee consent"));
            }
            fee_consent(input, *kind, fees_json)
        }
        Subject::SessionCert { order } => {
            if !live {
                return Err(state_refusal(state, "a session certificate"));
            }
            if *order && state == PartyState::Retiring {
                return Err(state_refusal(state, "a session that places orders"));
            }
            within_count(input, Counter::SessionCerts)?;
            Ok(Judged {
                usage: Usage {
                    amounts: Vec::new(),
                    counts: vec![Counter::SessionCerts],
                },
                rules: None,
            })
        }
        Subject::Control => {
            if !live {
                return Err(state_refusal(state, "a control object"));
            }
            Ok(Judged::free())
        }
        Subject::Onboarding(_) => {
            if state != PartyState::Provisioning {
                return Err(state_refusal(state, "an onboarding request"));
            }
            Ok(Judged::free())
        }
        Subject::Ceremony(kind) => {
            if input.record.ceremony_order != Some(*kind) || kind.required_state() != state {
                return Err(refusal(RefusalCode::Ceremony, "the record orders no such ceremony"));
            }
            Ok(Judged::free())
        }
        Subject::Quote(subject) => quote::judge(input, subject),
    }
}

/// Refuses once the window already holds the record's cap.
fn within_count(input: &PolicyInput<'_>, counter: Counter) -> Result<(), Refusal> {
    let cap = counter.cap(input.record);
    if input.usage.count(counter) >= cap {
        return Err(refusal(
            RefusalCode::Cap,
            format!("{} reached {cap} in its window", counter.as_str()),
        ));
    }
    Ok(())
}

/// A payment needs its order, and an order its payment; the evaluator's rules come after that,
/// but a pause before it.
fn transaction(input: &PolicyInput<'_>, tx: &TransactionSubject, order: Option<&PaymentOrder>) -> Result<Judged, Refusal> {
    let record = input.record;
    let mapped = mapper::intent_of(&tx.expectation, &tx.facts, tx.verification.coverage, record)
        .map_err(|e| refusal(RefusalCode::Policy, e.to_string()))?;
    let kind = mapped.intent.kind;
    let state = record.state;
    let allowed = if state.is_operating() {
        !mapper::is_retiring_only_kind(kind)
    } else {
        state == PartyState::Retiring && mapper::is_wind_down_kind(kind)
    };
    if !allowed {
        return Err(state_refusal(state, kind.name()));
    }
    let counter = match kind {
        OperationKind::IssueTickets => Some(Counter::IssueTickets),
        OperationKind::SplitHoldings => Some(Counter::SplitHoldings),
        _ => None,
    };
    if let Some(counter) = counter {
        within_count(input, counter)?;
    }
    let mut intent = mapped.intent;
    if let Some(fees) = &tx.fees_json {
        intent.fee_total_cc = Some(fee_total_cc(fees)?);
    }
    let context = Context::of(input)?;
    let mut judged = verdict_in(&context, input, &intent, order.is_some())?;
    match order {
        Some(order) => order.check(tx, record, input.now_micros).map_err(|what| refusal(RefusalCode::Policy, what))?,
        None if is_payment(&intent, &context.eval(input)) => {
            return Err(refusal(RefusalCode::Policy, format!("{} pays somebody and came without an order", kind.name())));
        }
        None => {}
    }
    if judged.rules.is_none() && !mapped.unlisted.is_empty() {
        judged.rules = Some(refusal(
            RefusalCode::Policy,
            format!("no market lists {}", mapped.unlisted.join(", ")),
        ));
    }
    if judged.rules.is_none()
        && let Some(reason) = mapped.no_market
    {
        judged.rules = Some(refusal(RefusalCode::Policy, reason));
    }
    if judged.rules.is_none()
        && let Some(used) = &tx.packages
        && let Err(package) = check_packages(input.rules, used)
    {
        judged.rules = Some(refusal(
            RefusalCode::Policy,
            format!("package {package} is outside the rules"),
        ));
    }
    if order.is_some()
        && let Some(refused) = judged.rules
    {
        return Err(refused);
    }
    judged.usage.counts.extend(counter);
    Ok(judged)
}

/// Whether an intent is a payment to somebody: whatever is none of the known other classes.
fn is_payment(intent: &Intent, ctx: &EvalContext<'_>) -> bool {
    use OperationClass as C;
    !matches!(
        class_of(intent, ctx),
        C::Maintenance | C::Trading | C::Locks | C::Usdcx | C::FeeConsents
    )
}

fn fee_consent(input: &PolicyInput<'_>, kind: FeeConsentKind, fees_json: &str) -> Result<Judged, Refusal> {
    let kind = match kind {
        FeeConsentKind::Transaction => OperationKind::TxFeesAuthorization,
        FeeConsentKind::PayFee => OperationKind::PayFeeAuthorization,
    };
    let intent = Intent {
        fee_total_cc: Some(fee_total_cc(fees_json)?),
        ..Intent::new(kind)
    };
    rules_verdict(input, &intent)
}

fn rules_verdict(input: &PolicyInput<'_>, intent: &Intent) -> Result<Judged, Refusal> {
    verdict_in(&Context::of(input)?, input, intent, false)
}

/// What the evaluator reads of the record beside its rules.
struct Context {
    cc: InstrumentRef,
    platform: PlatformParties,
    now: UtcTime,
}

impl Context {
    fn of(input: &PolicyInput<'_>) -> Result<Self, Refusal> {
        let platform = input.record.platform.parties().pinned();
        Ok(Self {
            cc: instrument_ref(&input.record.cc)?,
            platform: platform.map_err(|e| refusal(RefusalCode::Internal, e))?,
            now: input.now()?,
        })
    }

    fn eval<'a>(&'a self, input: &PolicyInput<'a>) -> EvalContext<'a> {
        EvalContext {
            agent_party: input.party,
            cc: &self.cc,
            platform: &self.platform,
            now: self.now,
            usage: &input.usage.totals,
        }
    }
}

/// The evaluator's verdict under the party's rules, paused also by the record; a pause is an
/// invariant, every other refusal a rule. An order stands for the direction the rules may ask.
fn verdict_in(context: &Context, input: &PolicyInput<'_>, intent: &Intent, ordered: bool) -> Result<Judged, Refusal> {
    let mut rules = input.rules.clone();
    rules.paused = rules.paused || input.record.paused;
    rules.transfers.directed_only = rules.transfers.directed_only && !ordered;
    let ctx = context.eval(input);
    let decision = evaluate(&rules, &ctx, intent, None);
    if decision.allowed {
        return Ok(Judged {
            usage: Usage {
                amounts: decision.usage,
                counts: Vec::new(),
            },
            rules: None,
        });
    }
    let reason = format!("{} refused: {:?}", intent.kind.name(), decision.reason);
    if decision.reason == ReasonCode::Paused {
        return Err(refusal(RefusalCode::Paused, reason));
    }
    Ok(Judged {
        usage: Usage {
            amounts: usage_regardless(&ctx, intent),
            counts: Vec::new(),
        },
        rules: Some(refusal(code_of(decision.reason), reason)),
    })
}

/// What `intent` adds to the usage whatever the rules decide: the evaluator's tally under rules
/// that allow everything, for an operation signed past a refusal.
fn usage_regardless(ctx: &EvalContext<'_>, intent: &Intent) -> Vec<agent_control::UsageDelta> {
    let open = Rules {
        transfers: agent_control::policy::TransferRules {
            directed_only: false,
            ..DEFAULT_LINKED_RULES.transfers
        },
        ..DEFAULT_LINKED_RULES
    };
    evaluate(&open, ctx, intent, None).usage
}

fn code_of(reason: ReasonCode) -> RefusalCode {
    match reason {
        ReasonCode::PerOperationCap
        | ReasonCode::DailyCap
        | ReasonCode::FeePerConsentCap
        | ReasonCode::FeeDailyCap
        | ReasonCode::TrafficDailyCap
        | ReasonCode::AmountOverflow => RefusalCode::Cap,
        ReasonCode::Paused => RefusalCode::Paused,
        _ => RefusalCode::Policy,
    }
}

/// An instrument of the record as the evaluator names it.
pub fn instrument_ref(instrument: &Instrument) -> Result<InstrumentRef, Refusal> {
    match (PartyId::parse(&instrument.admin), InstrumentId::parse(&instrument.id)) {
        (Ok(admin), Ok(id)) => Ok(InstrumentRef { admin, id }),
        _ => Err(refusal(
            RefusalCode::Internal,
            format!("the record's instrument {} is not well formed", instrument.id),
        )),
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct FeeLine {
    #[serde(rename = "type")]
    _kind: String,
    #[serde(rename = "desc")]
    _desc: String,
    amount: String,
}

/// The total of a fee schedule, `[{"type","desc","amount"}]` in CC, summed exactly.
pub fn fee_total_cc(fees_json: &str) -> Result<Amount, Refusal> {
    let bad = |what: String| refusal(RefusalCode::Content, format!("fee schedule: {what}"));
    let lines: Vec<FeeLine> =
        serde_json::from_str(fees_json).map_err(|e| bad(format!("does not parse: {e}")))?;
    lines.iter().try_fold(Amount::ZERO, |total, line| {
        let value = Decimal::from_str_exact(&line.amount)
            .map_err(|_| bad(format!("`{}` is not a decimal", line.amount)))?;
        if value.is_sign_negative() {
            return Err(bad(format!("`{}` is negative", line.amount)));
        }
        let amount = Amount::from_decimal(value)
            .map_err(|_| bad(format!("`{}` is not an amount", line.amount)))?;
        total
            .checked_add(amount)
            .ok_or_else(|| bad("the total overflows".into()))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::record::tests::sample_record;
    use std::collections::BTreeSet;
    use tx_verifier::facts::{FlowKind, TxFacts, ValueFlow};
    use tx_verifier::{HashCheck, VerificationResult};

    const NOW: i64 = 1_800_000_000_000_000;

    fn decided(record: &PartyRecord, recomputed: &Recomputed) -> Verdict {
        let rules = record.rules().unwrap();
        let party = record.party().unwrap();
        let usage = UsageSnapshot::default();
        let thresholds = TicketThresholds::default();
        let input = PolicyInput {
            record,
            rules: &rules,
            party: &party,
            now_micros: NOW,
            usage: &usage,
            thresholds: &thresholds,
        };
        decide(&input, recomputed)
    }

    fn with_rules(record: &mut PartyRecord, edit: impl FnOnce(&mut Rules)) {
        use sha2::Digest as _;
        let mut rules = record.rules().unwrap();
        edit(&mut rules);
        let bytes = rules.encode().unwrap();
        record.rules = String::from_utf8(bytes.clone()).unwrap().lines().map(str::to_owned).collect();
        record.rules_sha256 = hex::encode(sha2::Sha256::digest(&bytes));
    }

    /// Rules as an LP's: a traffic cap and fee caps, so maintenance and locks are limited.
    fn lp_rules(record: &mut PartyRecord) {
        with_rules(record, |rules| {
            rules.maintenance.traffic_cc_per_day = Some(Amount::parse("100").unwrap());
            rules.fees.cc_per_consent = Some(Amount::parse("5").unwrap());
            rules.fees.cc_per_day = Some(Amount::parse("500").unwrap());
        });
    }

    fn transaction(
        expectation: &str,
        facts: TxFacts,
        coverage: tx_verifier::Coverage,
        packages: Option<BTreeSet<agent_control::PackageId>>,
    ) -> Recomputed {
        Recomputed {
            op: None,
            fee: None,
            quote: None,
            subject: Subject::Transaction(Box::new(TransactionSubject {
                expectation: serde_json::from_str(expectation).unwrap(),
                verification: VerificationResult {
                    accepted: true,
                    computed_hash: [1; 32],
                    summary: String::new(),
                    warnings: Vec::new(),
                    rejection_reason: None,
                    refusal: None,
                    burn_holding_cids: Vec::new(),
                    hash_check: HashCheck::Match,
                    coverage,
                    would_refuse: Vec::new(),
                    packages: Default::default(),
                },
                facts,
                transaction_id: "tx-1".into(),
                fees_json: None,
                packages,
            })),
        }
    }

    fn signs(verdict: &Verdict) -> bool {
        matches!(verdict, Verdict::Sign { observed: None, .. })
    }

    #[test]
    fn a_retiring_party_retires_its_venue_and_cancels_its_tickets_under_enforced_rules() {
        let mut record = sample_record();
        lp_rules(&mut record);
        record.state = PartyState::Retiring;
        let lp = record.party_id.clone();
        let retire = format!(r#"{{"RetireVenue":{{"lp_party":"{lp}","venue_cid":"v1"}}}}"#);
        let cancel = format!(r#"{{"CancelTickets":{{"lp_party":"{lp}","ticket_count":2}}}}"#);
        for expectation in [&retire, &cancel] {
            let checked = transaction(expectation, TxFacts::default(), tx_verifier::Coverage::Fields, None);
            let verdict = decided(&record, &checked);
            assert!(signs(&verdict), "{expectation}: {verdict:?}");
            let unchecked = transaction(expectation, TxFacts::default(), tx_verifier::Coverage::Unverified, None);
            assert!(decided(&record, &unchecked).refusal().is_some(), "{expectation}: unchecked fields");
        }
        record.state = PartyState::Active;
        let verdict = decided(&record, &transaction(&retire, TxFacts::default(), tx_verifier::Coverage::Fields, None));
        assert_eq!(verdict.refusal().map(|r| r.code), Some(RefusalCode::PartyState), "only while retiring");
    }

    #[test]
    fn the_rules_packages_bound_what_a_transaction_uses() {
        let mut record = sample_record();
        let allowed = agent_control::PackageId::parse(&"02".repeat(32)).unwrap();
        let other = agent_control::PackageId::parse(&"03".repeat(32)).unwrap();
        with_rules(&mut record, |rules| {
            rules.packages = agent_control::policy::Allowlist {
                any: false,
                items: vec![allowed],
            };
        });
        let lp = record.party_id.clone();
        let issue = format!(r#"{{"IssueTickets":{{"lp_party":"{lp}","ticket_count":2}}}}"#);
        let used = |ids: &[agent_control::PackageId]| Some(ids.iter().copied().collect::<BTreeSet<_>>());
        let fine = transaction(&issue, TxFacts::default(), tx_verifier::Coverage::Fields, used(&[allowed]));
        assert!(signs(&decided(&record, &fine)));
        let refused = transaction(&issue, TxFacts::default(), tx_verifier::Coverage::Fields, used(&[allowed, other]));
        let verdict = decided(&record, &refused);
        assert!(matches!(&verdict, Verdict::RulesRefuse { refusal, .. } if refusal.code == RefusalCode::Policy && refusal.reason.contains("package")), "{verdict:?}");
    }

    /// A CC transfer of `amount` from the record's party to `to`.
    fn cc_transfer(record: &PartyRecord, to: &str, amount: &str) -> Recomputed {
        let expectation = serde_json::json!({ "TransferCc": {
            "sender_party": record.party_id, "receiver_party": to, "amount": amount, "command_id": "c"
        }});
        let facts = TxFacts {
            outflows: vec![ValueFlow {
                to: to.to_owned(),
                instrument_admin: record.cc.admin.clone(),
                instrument_id: record.cc.id.clone(),
                amount: amount.parse().unwrap(),
                kind: FlowKind::Holding,
            }],
            ..TxFacts::default()
        };
        transaction(&expectation.to_string(), facts, tx_verifier::Coverage::Fields, None)
    }

    #[test]
    fn a_refused_operation_signed_anyway_counts_its_amounts() {
        let mut record = sample_record();
        let fee_party = format!("fees::1220{}", "a".repeat(64));
        record.platform.fee = Some(fee_party.clone());
        with_rules(&mut record, |rules| rules.fees.cc_per_consent = Some(Amount::parse("99").unwrap()));
        let recomputed = cc_transfer(&record, &fee_party, "100");
        let counted = |usage: &Usage| usage.amounts.iter().any(|d| d.amount == Amount::parse("100").unwrap());
        match decided(&record, &recomputed) {
            Verdict::RulesRefuse { refusal, usage } => {
                assert!(refusal.reason.contains("FeePerConsentCap"), "{refusal:?}");
                assert!(counted(&usage), "an approval records the amounts: {usage:?}");
            }
            other => panic!("not a rules refusal: {other:?}"),
        }
        record.policy_mode = PolicyMode::Observe;
        match decided(&record, &recomputed) {
            Verdict::Sign { usage, observed: Some(_) } => assert!(counted(&usage), "{usage:?}"),
            other => panic!("not signed under observation: {other:?}"),
        }
    }

    #[test]
    fn a_transfer_to_somebody_else_without_an_order_is_refused_for_good() {
        let mut record = sample_record();
        let recomputed = cc_transfer(&record, &format!("other::1220{}", "a".repeat(64)), "100");
        for mode in [PolicyMode::Observe, PolicyMode::Enforce] {
            record.policy_mode = mode;
            for directed_only in [true, false] {
                with_rules(&mut record, |rules| rules.transfers.directed_only = directed_only);
                let verdict = decided(&record, &recomputed);
                assert!(
                    matches!(&verdict, Verdict::Refuse(refusal) if refusal.code == RefusalCode::Policy),
                    "{mode:?}, directed only {directed_only}: {verdict:?}"
                );
            }
        }
        record.paused = true;
        let verdict = decided(&record, &recomputed);
        assert!(matches!(&verdict, Verdict::Refuse(refusal) if refusal.code == RefusalCode::Paused), "{verdict:?}");
    }

    #[test]
    fn an_outflow_that_its_operation_does_not_explain_is_a_payment() {
        let mut record = sample_record();
        record.policy_mode = PolicyMode::Observe;
        let lp = record.party_id.clone();
        let split = format!(r#"{{"SplitHoldings":{{"lp_party":"{lp}","instrument_id":"Amulet","split_count":2,"input_cids":[]}}}}"#);
        let Subject::Transaction(paid) = cc_transfer(&record, &format!("other::1220{}", "a".repeat(64)), "1").subject else {
            panic!("not a transaction")
        };
        let own = transaction(&split, TxFacts::default(), tx_verifier::Coverage::Fields, None);
        assert!(matches!(decided(&record, &own), Verdict::Sign { .. }));
        let verdict = decided(&record, &transaction(&split, paid.facts, tx_verifier::Coverage::Fields, None));
        assert!(matches!(&verdict, Verdict::Refuse(refusal) if refusal.code == RefusalCode::Policy), "{verdict:?}");
    }

    #[test]
    fn a_retiring_party_places_no_orders_and_pays_no_trade_fees() {
        let mut record = sample_record();
        record.state = PartyState::Retiring;
        let session = |order: bool| Recomputed {
            op: None,
            fee: None,
            quote: None,
            subject: Subject::SessionCert { order },
        };
        assert_eq!(decided(&record, &session(true)).refusal().map(|r| r.code), Some(RefusalCode::PartyState));
        assert!(signs(&decided(&record, &session(false))));
        let consent = |kind: FeeConsentKind| Recomputed {
            op: None,
            fee: None,
            quote: None,
            subject: Subject::FeeConsent {
                kind,
                transaction_id: "tx-1".into(),
                fees_json: "[]".into(),
            },
        };
        assert_eq!(
            decided(&record, &consent(FeeConsentKind::PayFee)).refusal().map(|r| r.code),
            Some(RefusalCode::PartyState)
        );
        assert!(signs(&decided(&record, &consent(FeeConsentKind::Transaction))));
        record.state = PartyState::Active;
        assert!(signs(&decided(&record, &session(true))));
        assert!(signs(&decided(&record, &consent(FeeConsentKind::PayFee))));
    }

    #[test]
    fn fee_totals_are_exact_and_strict() {
        let total = fee_total_cc(
            r#"[{"type":"agent","desc":"Agent fee (accept)","amount":"0.035"},{"type":"traffic","desc":"Traffic fee","amount":"0.001"}]"#,
        )
        .unwrap();
        assert_eq!(total, Amount::parse("0.036").unwrap());
        assert_eq!(fee_total_cc("[]").unwrap(), Amount::ZERO);
        for bad in [
            "",
            "{}",
            r#"[{"type":"a","desc":"b"}]"#,
            r#"[{"type":"a","desc":"b","amount":"1","extra":1}]"#,
            r#"[{"type":"a","desc":"b","amount":"-1"}]"#,
            r#"[{"type":"a","desc":"b","amount":"1e2"}]"#,
            r#"[{"type":"a","desc":"b","amount":1}]"#,
        ] {
            assert!(fee_total_cc(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn counters_cap_inside_their_windows() {
        let record = sample_record();
        let rules = record.rules().unwrap();
        let party = record.party().unwrap();
        let mut usage = UsageSnapshot::default();
        let thresholds = TicketThresholds::default();
        let input = |usage: &UsageSnapshot| {
            within_count(
                &PolicyInput {
                    record: &record,
                    rules: &rules,
                    party: &party,
                    now_micros: 1_800_000_000_000_000,
                    usage,
                    thresholds: &thresholds,
                },
                Counter::SessionCerts,
            )
        };
        assert!(input(&usage).is_ok());
        usage.counts.insert(Counter::SessionCerts, 11);
        assert!(input(&usage).is_ok());
        usage.counts.insert(Counter::SessionCerts, 12);
        assert_eq!(input(&usage).unwrap_err().code, RefusalCode::Cap);
        assert_eq!(Counter::Quotes.window_secs(), 60);
    }
}
