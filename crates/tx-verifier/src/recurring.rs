//! What a subscription request may create, lock and spend, read from its facts: a prepaid
//! request locks the agent's CC for the app alone, a pay-as-you-go request is one create.

use rust_decimal::Decimal;

use crate::facts::{HoldingFact, LockFact, RecurringRequestFact, TxFacts};

/// Canton Coin's instrument id.
const AMULET: &str = "Amulet";
const MICROS_PER_DAY: i64 = 86_400_000_000;
const MICROS_PER_SEC: i64 = 1_000_000;
/// The decimal places of a Daml `Decimal`.
const DAML_SCALE: u32 = 10;
/// How far past the requested days a lock may end, after the transaction's preparation.
pub const LOCK_END_SKEW_MICROS: i64 = 60_000_000;

/// `text` with the characters that could forge a log line replaced.
fn clean(text: &str) -> String {
    let unsafe_char = |c: char| {
        c.is_control()
            || matches!(c, '\u{2028}' | '\u{2029}' | '\u{061C}' | '\u{200E}' | '\u{200F}')
            || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}')
    };
    text.chars().map(|c| if unsafe_char(c) { ' ' } else { c }).collect()
}

/// Whole seconds of `micros`, for a refusal's text.
fn secs(micros: i64) -> i64 {
    micros.checked_div(MICROS_PER_SEC).unwrap_or(0)
}

/// The terms the agent asked for, as the created request must state them.
pub struct Terms<'a> {
    pub user: &'a str,
    pub app: &'a str,
    pub per_day: Decimal,
    pub limit: Decimal,
    pub locked_usd: Option<Decimal>,
    pub lock: Option<&'a LockFact>,
}

/// The first term of `request` that is not the one asked for.
fn differing_term(request: &RecurringRequestFact, want: &Terms<'_>) -> Option<&'static str> {
    let lock = want.lock;
    [
        (request.user == want.user, "user"),
        (request.app == want.app, "app"),
        (request.amount_per_day_usd == want.per_day, "amount per day"),
        (request.limit_usd == want.limit, "limit"),
        (request.required_locked_amount_usd == want.locked_usd, "locked amount"),
        (
            request.locked_amulet_cid.as_deref() == lock.map(|l| l.contract_id.as_str()),
            "locked amulet",
        ),
        (request.locked_amount == lock.map(|l| l.amount), "locked CC"),
        (request.lock_expires_at_micros == lock.and_then(|l| l.expires_at_micros), "lock expiry"),
    ]
    .into_iter()
    .find(|(same, _)| !same)
    .map(|(_, term)| term)
}

/// The one request the transaction creates, with the terms asked for.
pub fn check_request(facts: &TxFacts, want: &Terms<'_>) -> Result<(), String> {
    let [request] = facts.recurring_requests.as_slice() else {
        return Err(format!(
            "it creates {} recurring payment requests, not one",
            facts.recurring_requests.len()
        ));
    };
    match differing_term(request, want) {
        Some(term) => Err(format!("the request's {term} is not the one asked for")),
        None => Ok(()),
    }
}

/// `value` in units of 10^-10; `None` with more decimal places, or past the range.
fn daml_units(value: Decimal) -> Option<i128> {
    let value = value.normalize();
    let shift = DAML_SCALE.checked_sub(value.scale())?;
    value.mantissa().checked_mul(10_i128.checked_pow(shift)?)
}

/// Whether `cc` is `usd` divided by `price` as the template divides: a Daml `Decimal`
/// quotient, to 10 decimal places, an exact half rounded either way.
pub fn is_locked_cc(cc: Decimal, usd: Decimal, price: Decimal) -> bool {
    let quotient = || {
        let (cc, usd, price) = (daml_units(cc)?, daml_units(usd)?, daml_units(price)?);
        if price <= 0 {
            return None;
        }
        let scaled = usd.checked_mul(10_i128.checked_pow(DAML_SCALE)?)?;
        let (whole, rest) = (scaled.checked_div(price)?, scaled.checked_rem(price)?);
        let up = whole.checked_add(1)?;
        Some(match rest.checked_mul(2)?.cmp(&price) {
            std::cmp::Ordering::Less => cc == whole,
            std::cmp::Ordering::Equal => cc == whole || cc == up,
            std::cmp::Ordering::Greater => cc == up,
        })
    };
    quotient().unwrap_or(false)
}

/// The lock and the agent's change come out of the CC the agent spends, the rest burnt as a
/// CC transfer's fee; nothing else of the agent is spent, and only CC comes back to it.
pub fn check_funding(facts: &TxFacts, lock: &LockFact) -> Result<(), String> {
    let cc = |h: &&HoldingFact| !h.locked && h.instrument_id == AMULET && h.instrument_admin == lock.instrument_admin;
    let named = |h: &HoldingFact| {
        let locked = if h.locked { "locked " } else { "" };
        let amount = h.amount.normalize();
        format!("{amount} {locked}{}@{}", clean(&h.instrument_id), clean(&h.instrument_admin))
    };
    if let Some(h) = facts.consumed.iter().find(|h| !cc(h)) {
        return Err(format!("it spends the agent's {}, not only its unlocked CC", named(h)));
    }
    if let Some(h) = facts.inflows.iter().find(|h| !cc(h)) {
        return Err(format!("it gives the agent {}, not only its CC change", named(h)));
    }
    if !facts.unlisted_inputs.is_empty() {
        return Err("it spends contracts that are not among its inputs".to_string());
    }
    let total = |holdings: &[HoldingFact]| holdings.iter().try_fold(Decimal::ZERO, |sum, h| sum.checked_add(h.amount));
    let spent = total(&facts.consumed);
    let out = total(&facts.inflows).and_then(|change| change.checked_add(lock.amount));
    match (spent, out) {
        (Some(spent), Some(out)) if out <= spent => Ok(()),
        (Some(spent), Some(out)) => Err(format!(
            "the lock and the change, {} CC, are more than the {} CC it spends",
            out.normalize(),
            spent.normalize()
        )),
        _ => Err("the agent's CC overflows a decimal".to_string()),
    }
}

/// The lock ends no later than `days` after the transaction's preparation, within
/// `skew_micros`.
pub fn check_lock_end(facts: &TxFacts, lock: &LockFact, days: u32, skew_micros: i64) -> Result<(), String> {
    let prepared = facts.prepared_at_micros.ok_or("the transaction states no preparation time")?;
    let expires = lock.expires_at_micros.ok_or("the lock states no expiry")?;
    let end = i64::from(days).checked_mul(MICROS_PER_DAY).and_then(|d| d.checked_add(prepared));
    let Some(end) = end else {
        return Err(format!("{days} lock days are past the time range"));
    };
    let over = expires.saturating_sub(end);
    if over > skew_micros {
        return Err(format!(
            "the lock ends {} s past the requested {days} day(s) after the transaction's preparation",
            secs(over)
        ));
    }
    Ok(())
}

/// What a prepaid request asks for.
pub struct Prepaid<'a> {
    pub agent: &'a str,
    pub app: &'a str,
    pub per_day: Decimal,
    pub limit: Decimal,
    pub locked_usd: Decimal,
    pub lock_days: u32,
}

/// A prepaid request's facts: the app's own service exercised at the root; one amulet of the
/// agent locked for the app alone, ending within the days; the request as asked; the CC the
/// requested USD buys at the round's price; funded from the agent's CC alone. Gives the lock.
pub fn check_prepaid<'f>(facts: &'f TxFacts, want: &Prepaid<'_>, skew_micros: i64) -> Result<&'f LockFact, String> {
    let [service] = facts.recurring_services.as_slice() else {
        return Err(format!(
            "it exercises {} recurring payment services, not one",
            facts.recurring_services.len()
        ));
    };
    match &service.app {
        Some(app) if app == want.app => {}
        Some(app) => return Err(format!("the service it exercises is {}'s, not the app's", clean(app))),
        None => return Err("the service it exercises is not among its inputs".to_string()),
    }
    if facts.roots.first().map(|r| r.contract_id.as_str()) != Some(service.contract_id.as_str()) {
        return Err("its root is not the service's exercise".to_string());
    }
    let [lock] = facts.locks.as_slice() else {
        return Err(format!("it locks {} amulets of the agent, not one", facts.locks.len()));
    };
    if lock.holders != [want.app] {
        let holders: Vec<String> = lock.holders.iter().map(|h| clean(h)).collect();
        return Err(format!("the lock is held by [{}], not by the app alone", holders.join(", ")));
    }
    check_lock_end(facts, lock, want.lock_days, skew_micros)?;
    let terms = Terms {
        user: want.agent,
        app: want.app,
        per_day: want.per_day,
        limit: want.limit,
        locked_usd: Some(want.locked_usd),
        lock: Some(lock),
    };
    check_request(facts, &terms)?;
    let [round] = facts.round_reads.as_slice() else {
        return Err(format!("it reads {} mining rounds, not one", facts.round_reads.len()));
    };
    let Some(price) = round.amulet_price else {
        return Err("the round it reads is not among its inputs".to_string());
    };
    if round.dso.as_deref() != Some(lock.instrument_admin.as_str()) || round.signatories != [lock.instrument_admin.as_str()] {
        return Err("the round it reads is not signed by the locked CC's admin alone".to_string());
    }
    if !is_locked_cc(lock.amount, want.locked_usd, price) {
        return Err(format!(
            "the lock holds {} CC, not the requested {} USD at {} USD per CC",
            lock.amount.normalize(),
            want.locked_usd.normalize(),
            price.normalize()
        ));
    }
    check_funding(facts, lock)?;
    Ok(lock)
}

/// A pay-as-you-go request's facts: the one create of the request as asked, its limit the
/// amount per day as the server's builder sets it, with nothing of the agent locked, spent or
/// moved.
pub fn check_payasyougo(facts: &TxFacts, agent: &str, app: &str, per_day: Decimal) -> Result<(), String> {
    if facts.root_nodes != 1 || !facts.roots.is_empty() {
        return Err("it is not the one create of the request".to_string());
    }
    if !facts.locks.is_empty() || !facts.outflows.is_empty() {
        return Err("it locks or moves the agent's holdings".to_string());
    }
    if !facts.consumed.is_empty() || !facts.inflows.is_empty() {
        return Err("it spends or creates holdings of the agent".to_string());
    }
    let want = Terms { user: agent, app, per_day, limit: per_day, locked_usd: None, lock: None };
    check_request(facts, &want)
}
