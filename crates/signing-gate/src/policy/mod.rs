//! What may be signed for a party: invariants that always hold, then its rules, whose
//! refusals a party in observe mode only logs.

pub mod mapper;
pub mod quote;
pub mod tickets;

use std::collections::BTreeMap;

use agent_control::{
    Amount, EvalContext, InstrumentId, InstrumentRef, Intent, OperationKind, PartyId, ReasonCode,
    Rules, UsageDelta, UsageTotals, UtcTime, evaluate,
};
use rust_decimal::Decimal;
use serde::Deserialize;

use crate::kind::FeeConsentKind;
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
    /// The rules refused; an approval could override it, recording only `usage`'s counts.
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
    match judge(input, recomputed) {
        Err(refusal) => Verdict::Refuse(refusal),
        Ok(Judged { usage, rules: None }) => Verdict::Sign {
            usage,
            observed: None,
        },
        Ok(Judged {
            usage,
            rules: Some(refusal),
        }) => {
            let counts_only = Usage {
                amounts: Vec::new(),
                counts: usage.counts,
            };
            match input.record.policy_mode {
                PolicyMode::Enforce => Verdict::RulesRefuse {
                    refusal,
                    usage: counts_only,
                },
                PolicyMode::Observe => Verdict::Sign {
                    usage: counts_only,
                    observed: Some(refusal),
                },
            }
        }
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

fn judge(input: &PolicyInput<'_>, recomputed: &Recomputed) -> Result<Judged, Refusal> {
    if recovering_with_old_keys(input.record, recomputed) {
        return Err(refusal(
            RefusalCode::PartyState,
            "while its operational pair is recovered, the party signs only the recovery",
        ));
    }
    let state = input.record.state;
    let live = state.is_operating() || state == PartyState::Retiring;
    match &recomputed.subject {
        Subject::Transaction(tx) => transaction(input, tx),
        Subject::FeeConsent { kind, fees_json, .. } => {
            if !live {
                return Err(state_refusal(state, "a fee consent"));
            }
            fee_consent(input, *kind, fees_json)
        }
        Subject::SessionCert => {
            if !live {
                return Err(state_refusal(state, "a session certificate"));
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

fn transaction(input: &PolicyInput<'_>, tx: &TransactionSubject) -> Result<Judged, Refusal> {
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
    let mut judged = rules_verdict(input, &intent)?;
    if judged.rules.is_none() && !mapped.unlisted.is_empty() {
        judged.rules = Some(refusal(
            RefusalCode::Policy,
            format!("no market lists {}", mapped.unlisted.join(", ")),
        ));
    }
    judged.usage.counts.extend(counter);
    Ok(judged)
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

/// The evaluator's verdict under the party's rules, paused also by the record; a pause is
/// an invariant, every other refusal a rule.
fn rules_verdict(input: &PolicyInput<'_>, intent: &Intent) -> Result<Judged, Refusal> {
    let record = input.record;
    let mut rules = input.rules.clone();
    rules.paused = rules.paused || record.paused;
    let cc = instrument_ref(&record.cc)?;
    let platform = record
        .platform
        .parties()
        .pinned()
        .map_err(|e| refusal(RefusalCode::Internal, e))?;
    let ctx = EvalContext {
        agent_party: input.party,
        cc: &cc,
        platform: &platform,
        now: input.now()?,
        usage: &input.usage.totals,
    };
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
        usage: Usage::default(),
        rules: Some(refusal(code_of(decision.reason), reason)),
    })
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
        usage.counts.insert(Counter::SessionCerts, 4);
        assert_eq!(input(&usage).unwrap_err().code, RefusalCode::Cap);
        assert_eq!(Counter::Quotes.window_secs(), 60);
    }
}
