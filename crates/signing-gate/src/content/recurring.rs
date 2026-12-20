//! What a subscription request may lock and move. A prepaid request locks the agent's own
//! CC for the app alone: exactly the requested amount, until no later than the requested
//! days, its change back to the agent. A pay-as-you-go request locks and moves nothing.
//! Either creates exactly the request the agent asked for, and nothing else carries one.

use orderbook_proto::ledger::prepare_transaction_request::Params;
use rust_decimal::Decimal;
use tx_verifier::OperationExpectation;
use tx_verifier::facts::{HoldingFact, LockFact, RecurringRequestFact, TxFacts};

use super::{AMULET, ContentEnv, ContentRefusal, LOCK_KINDS, Leg, amount, clean};

/// How far past the requested days a lock may end, after the transaction's preparation, and
/// how far ahead of this signer's clock that preparation may be: the server dates the lock
/// by its own clock just before the participant prepares the transaction, so only the
/// clocks' difference moves it later. The allowance the quote check gives a server's time.
const LOCK_CLOCK_SKEW_MICROS: i64 = crate::policy::quote::QUOTE_CLOCK_SKEW_MICROS;
const MICROS_PER_DAY: i64 = 86_400_000_000;
const MICROS_PER_SEC: i64 = 1_000_000;
/// The decimal places of a Daml `Decimal`.
const DAML_SCALE: u32 = 10;

fn refused(kind: &str, why: impl std::fmt::Display) -> ContentRefusal {
    ContentRefusal::BadRequest(format!("{kind} recurring payment request: {why}"))
}

/// Whole seconds of `micros`, for a refusal's text.
fn secs(micros: i64) -> i64 {
    micros.checked_div(MICROS_PER_SEC).unwrap_or(0)
}

/// The terms the agent asked for, as the created request must state them.
struct Terms<'a> {
    user: &'a str,
    app: &'a str,
    per_day: Decimal,
    limit: Decimal,
    locked_usd: Option<Decimal>,
    lock: Option<&'a LockFact>,
}

/// The first term of `request` that is not the one asked for.
fn differing_term(request: &RecurringRequestFact, want: &Terms<'_>) -> Option<&'static str> {
    let lock = want.lock;
    [
        (request.user == want.user, "user"),
        (request.app == want.app, "app"),
        (request.amount_per_day_usd == want.per_day, "amount per day"),
        (request.limit_usd == want.limit, "limit"),
        (
            request.required_locked_amount_usd == want.locked_usd,
            "locked amount",
        ),
        (
            request.locked_amulet_cid.as_deref() == lock.map(|l| l.contract_id.as_str()),
            "locked amulet",
        ),
        (request.locked_amount == lock.map(|l| l.amount), "locked CC"),
        (
            request.lock_expires_at_micros == lock.and_then(|l| l.expires_at_micros),
            "lock expiry",
        ),
    ]
    .into_iter()
    .find(|(same, _)| !same)
    .map(|(_, term)| term)
}

/// The one request the transaction creates, with the terms asked for.
fn check_request(facts: &TxFacts, want: &Terms<'_>) -> Result<(), String> {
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
fn is_locked_cc(cc: Decimal, usd: Decimal, price: Decimal) -> bool {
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
fn check_funding(facts: &TxFacts, lock: &LockFact) -> Result<(), String> {
    let cc = |h: &&HoldingFact| {
        !h.locked && h.instrument_id == AMULET && h.instrument_admin == lock.instrument_admin
    };
    let named = |h: &HoldingFact| {
        let locked = if h.locked { "locked " } else { "" };
        let amount = h.amount.normalize();
        format!(
            "{amount} {locked}{}@{}",
            clean(&h.instrument_id),
            clean(&h.instrument_admin)
        )
    };
    if let Some(h) = facts.consumed.iter().find(|h| !cc(h)) {
        return Err(format!(
            "it spends the agent's {}, not only its unlocked CC",
            named(h)
        ));
    }
    if let Some(h) = facts.inflows.iter().find(|h| !cc(h)) {
        return Err(format!(
            "it gives the agent {}, not only its CC change",
            named(h)
        ));
    }
    if !facts.unlisted_inputs.is_empty() {
        return Err("it spends contracts that are not among its inputs".to_string());
    }
    let total = |holdings: &[HoldingFact]| {
        holdings
            .iter()
            .try_fold(Decimal::ZERO, |sum, h| sum.checked_add(h.amount))
    };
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

/// The lock ends no later than `days` after the transaction's preparation, which is no
/// later than this signer's clock, each within [`LOCK_CLOCK_SKEW_MICROS`].
fn check_expiry(
    env: &ContentEnv<'_>,
    facts: &TxFacts,
    lock: &LockFact,
    days: u32,
) -> Result<(), String> {
    let prepared = facts
        .prepared_at_micros
        .ok_or("the transaction states no preparation time")?;
    let ahead = prepared.saturating_sub(env.now_micros);
    if ahead > LOCK_CLOCK_SKEW_MICROS {
        return Err(format!(
            "the transaction was prepared {} s ahead of this signer's clock",
            secs(ahead)
        ));
    }
    let expires = lock.expires_at_micros.ok_or("the lock states no expiry")?;
    let end = i64::from(days)
        .checked_mul(MICROS_PER_DAY)
        .and_then(|d| d.checked_add(prepared));
    let Some(end) = end else {
        return Err(format!("{days} lock days are past the time range"));
    };
    let over = expires.saturating_sub(end);
    if over > LOCK_CLOCK_SKEW_MICROS {
        return Err(format!(
            "the lock ends {} s past the requested {days} day(s) after the transaction's preparation",
            secs(over)
        ));
    }
    Ok(())
}

/// The one leg of a prepaid request: the agent's CC locked for the app alone through the
/// app's own service, the requested USD at the price of the round the service reads, until
/// no later than the requested days after the transaction's preparation; funded only from
/// the agent's own CC, its change back to it; and the request as asked.
pub(super) fn prepaid_legs(
    env: &ContentEnv<'_>,
    agent: &str,
    app_party: &str,
    per_day: &str,
    params: Option<&Params>,
    facts: &TxFacts,
) -> Result<Vec<Leg>, ContentRefusal> {
    let refuse = |why: String| refused("prepaid", why);
    let Some(Params::RequestRecurringPrepaid(p)) = params else {
        return Err(refuse(
            "the agent's own request carries no prepaid terms".to_string(),
        ));
    };
    let per_day = amount(per_day, "the amount per day")?;
    if p.app_party != app_party || amount(&p.amount, "the amount per day")? != per_day {
        return Err(refuse(
            "the agent's own request and its expectation name other terms".to_string(),
        ));
    }
    let limit = amount(&p.limit, "the limit")?;
    let locked_usd = amount(&p.locked_amount, "the locked amount")?;

    let [service] = facts.recurring_services.as_slice() else {
        return Err(refuse(format!(
            "it exercises {} recurring payment services, not one",
            facts.recurring_services.len()
        )));
    };
    match &service.app {
        Some(app) if app == app_party => {}
        Some(app) => {
            return Err(refuse(format!(
                "the service it exercises is {}'s, not the app's",
                clean(app)
            )));
        }
        None => {
            return Err(refuse(
                "the service it exercises is not among its inputs".to_string(),
            ));
        }
    }
    if facts.roots.first().map(|r| r.contract_id.as_str()) != Some(service.contract_id.as_str()) {
        return Err(refuse("its root is not the service's exercise".to_string()));
    }

    let [lock] = facts.locks.as_slice() else {
        return Err(refuse(format!(
            "it locks {} amulets of the agent, not one",
            facts.locks.len()
        )));
    };
    if lock.holders != [app_party] {
        let holders: Vec<String> = lock.holders.iter().map(|h| clean(h)).collect();
        return Err(refuse(format!(
            "the lock is held by [{}], not by the app alone",
            holders.join(", ")
        )));
    }
    check_expiry(env, facts, lock, p.lock_days).map_err(refuse)?;
    let want = Terms {
        user: agent,
        app: app_party,
        per_day,
        limit,
        locked_usd: Some(locked_usd),
        lock: Some(lock),
    };
    check_request(facts, &want).map_err(refuse)?;

    let [round] = facts.round_reads.as_slice() else {
        return Err(refuse(format!(
            "it reads {} mining rounds, not one",
            facts.round_reads.len()
        )));
    };
    let Some(price) = round.amulet_price else {
        return Err(refuse(
            "the round it reads is not among its inputs".to_string(),
        ));
    };
    if !is_locked_cc(lock.amount, locked_usd, price) {
        return Err(refuse(format!(
            "the lock holds {} CC, not the requested {} USD at {} USD per CC",
            lock.amount.normalize(),
            locked_usd.normalize(),
            price.normalize()
        )));
    }
    check_funding(facts, lock).map_err(refuse)?;

    let leg = Leg::exact(
        app_party,
        Some(&lock.instrument_admin),
        Some(AMULET),
        lock.amount,
        LOCK_KINDS,
    );
    if !facts.outflows.iter().any(|flow| leg.matches(flow)) {
        return Err(refuse(
            "the lock is no lock of the agent's CC for the app".to_string(),
        ));
    }
    Ok(vec![leg])
}

/// A pay-as-you-go request: the one create of the request as asked, its limit the amount
/// per day as the server's builder sets it, with nothing of the agent locked, spent or moved.
pub(super) fn payasyougo_legs(
    agent: &str,
    app_party: &str,
    per_day: &str,
    params: Option<&Params>,
    facts: &TxFacts,
) -> Result<Vec<Leg>, ContentRefusal> {
    let refuse = |why: String| refused("pay-as-you-go", why);
    let per_day = amount(per_day, "the amount per day")?;
    match params {
        None => {}
        Some(Params::RequestRecurringPayasyougo(p)) => {
            if p.app_party != app_party || amount(&p.amount, "the amount per day")? != per_day {
                return Err(refuse(
                    "the agent's own request and its expectation name other terms".to_string(),
                ));
            }
        }
        Some(_) => {
            return Err(refuse(
                "the agent's own request is not a pay-as-you-go request".to_string(),
            ));
        }
    }
    if facts.root_nodes != 1 || !facts.roots.is_empty() {
        return Err(refuse(
            "it is not the one create of the request".to_string(),
        ));
    }
    if !facts.locks.is_empty() || !facts.outflows.is_empty() {
        return Err(refuse("it locks or moves the agent's holdings".to_string()));
    }
    if !facts.consumed.is_empty() || !facts.inflows.is_empty() {
        return Err(refuse(
            "it spends or creates holdings of the agent".to_string(),
        ));
    }
    let want = Terms {
        user: agent,
        app: app_party,
        per_day,
        limit: per_day,
        locked_usd: None,
        lock: None,
    };
    check_request(facts, &want).map_err(refuse)?;
    Ok(Vec::new())
}

/// Only a subscription request creates a recurring payment request or exercises a
/// recurring payment service.
pub(super) fn check_elsewhere(
    operation: &'static str,
    expectation: &OperationExpectation,
    facts: &TxFacts,
) -> Result<(), ContentRefusal> {
    use OperationExpectation as E;
    let subscribes = matches!(
        expectation,
        E::RequestRecurringPrepaid { .. } | E::RequestRecurringPayasyougo { .. }
    );
    if subscribes || !facts.has_recurring_payment() {
        return Ok(());
    }
    Err(ContentRefusal::BadRequest(format!(
        "the transaction creates a recurring payment request or exercises a recurring payment service, which no {operation} request does"
    )))
}

#[cfg(test)]
mod tests {
    use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
    use orderbook_proto::ledger::{
        RequestRecurringPayasyougoParams, RequestRecurringPrepaidParams,
    };
    use rust_decimal::Decimal;
    use tx_verifier::facts::{FlowKind, HoldingFact, TxFacts, ValueFlow, extract_facts};
    use tx_verifier::{
        OperationExpectation, Synchronizer, VerificationResult, VerifyMode, VerifySetting,
    };

    use super::super::{
        ContentEnv, ContentRefusal, OwnRequest, PlatformParties, check_before_signing,
    };
    use super::{LOCK_CLOCK_SKEW_MICROS, MICROS_PER_DAY, Params};

    /// Requests prepared by a participant from the server's builders, with synthetic parties.
    const FIXTURES: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../tx-verifier/tests/fixtures/recurring/recurring_requests.jsonl"
    );
    const SYNCHRONIZER: &str =
        "global-domain::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7aac881bb471a";
    const USER: &str =
        "user------------::122004f8996da763b7a969b1028ee3007569eaf3a635486ddab211d512c85b9df8fb";
    const APP: &str =
        "app-------------::1220a172cedcae47474b615c54d510a5d84a8dea3032e958587430b413538be3f333";
    const DSO: &str = "DSO::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7aac881bb471a";
    const OTHER: &str = "provider::1220cc";
    const SECOND: i64 = 1_000_000;

    /// A recorded request: what the agent asked for, the verification of its bytes and their facts.
    struct Recorded {
        expectation: OperationExpectation,
        params: Params,
        verification: VerificationResult,
        facts: TxFacts,
    }

    fn recorded(id: &str) -> Recorded {
        let body = std::fs::read_to_string(FIXTURES).unwrap();
        let line = body
            .lines()
            .map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
            .find(|l| l["fixture_id"] == id)
            .unwrap();
        let text = |v: &serde_json::Value, key: &str| v[key].as_str().map(str::to_string);
        let bytes = BASE64
            .decode(text(&line, "prepared_transaction").unwrap())
            .unwrap();
        let expectation: OperationExpectation =
            serde_json::from_value(line["expectation"].clone()).unwrap();
        let mode = VerifyMode {
            strict_all: true,
            setting: VerifySetting::Default,
            synchronizer: Synchronizer::expected(SYNCHRONIZER),
            packages: Default::default(),
        };
        let (hash, scheme) = (
            text(&line, "prepared_transaction_hash").unwrap(),
            text(&line, "hashing_scheme_version").unwrap(),
        );
        let verification =
            tx_verifier::verify_and_hash_with(&bytes, &hash, &scheme, &expectation, mode, false)
                .unwrap();
        let p = &line["params"];
        let params = match &expectation {
            OperationExpectation::RequestRecurringPrepaid { .. } => {
                Params::RequestRecurringPrepaid(RequestRecurringPrepaidParams {
                    app_party: text(p, "app_party").unwrap(),
                    amount: text(p, "amount").unwrap(),
                    limit: text(p, "limit").unwrap(),
                    locked_amount: text(p, "locked_amount").unwrap(),
                    lock_days: u32::try_from(p["lock_days"].as_u64().unwrap()).unwrap(),
                    description: text(p, "description"),
                    reference: text(p, "reference"),
                })
            }
            _ => Params::RequestRecurringPayasyougo(RequestRecurringPayasyougoParams {
                app_party: text(p, "app_party").unwrap(),
                amount: text(p, "amount").unwrap(),
                description: text(p, "description"),
                reference: text(p, "reference"),
            }),
        };
        Recorded {
            facts: extract_facts(&bytes, USER).unwrap(),
            expectation,
            params,
            verification,
        }
    }

    fn prepaid() -> Recorded {
        recorded("recurring_prepaid")
    }

    fn payasyougo() -> Recorded {
        recorded("recurring_payasyougo")
    }

    fn check_with(
        now: i64,
        r: &Recorded,
        expectation: &OperationExpectation,
        params: Option<&Params>,
        facts: TxFacts,
    ) -> Result<(), ContentRefusal> {
        let env = ContentEnv {
            now_micros: now,
            open_purchase: &|_: &str| false,
            pinned_quote_keys: None,
        };
        let platform = PlatformParties::default();
        check_before_signing(
            &env,
            USER,
            &platform,
            expectation,
            OwnRequest::Ledger(params),
            &r.verification,
            &Ok(facts),
        )
    }

    /// The content check one second after the transaction's preparation.
    fn check(r: &Recorded, facts: TxFacts) -> Result<(), ContentRefusal> {
        check_with(
            prepared(r) + SECOND,
            r,
            &r.expectation,
            Some(&r.params),
            facts,
        )
    }

    fn check_params(r: &Recorded, params: &Params) -> Result<(), ContentRefusal> {
        check_with(
            prepared(r) + SECOND,
            r,
            &r.expectation,
            Some(params),
            r.facts.clone(),
        )
    }

    fn prepared(r: &Recorded) -> i64 {
        r.facts.prepared_at_micros.unwrap_or(1_797_697_213_420_880)
    }

    fn refused(result: Result<(), ContentRefusal>, why: &str) {
        match result {
            Err(e) => assert!(e.to_string().contains(why), "{e} does not name {why:?}"),
            Ok(()) => panic!("passed, not refused for {why:?}"),
        }
    }

    fn dec(s: &str) -> Decimal {
        Decimal::from_str_exact(s).unwrap()
    }

    fn cc(to: &str, amount: &str, kind: FlowKind) -> ValueFlow {
        ValueFlow {
            to: to.into(),
            instrument_admin: DSO.into(),
            instrument_id: "Amulet".into(),
            amount: dec(amount),
            kind,
        }
    }

    fn prepaid_params(
        r: &Recorded,
        change: impl FnOnce(&mut RequestRecurringPrepaidParams),
    ) -> Params {
        let Params::RequestRecurringPrepaid(mut p) = r.params.clone() else {
            panic!("not a prepaid request")
        };
        change(&mut p);
        Params::RequestRecurringPrepaid(p)
    }

    /// `facts` with the lock and the request ending at `expires`.
    fn ending(mut facts: TxFacts, expires: i64) -> TxFacts {
        facts.locks[0].expires_at_micros = Some(expires);
        facts.recurring_requests[0].lock_expires_at_micros = Some(expires);
        facts
    }

    /// `facts` with the lock, its flow and the request at `amount` CC.
    fn locking(mut facts: TxFacts, amount: &str) -> TxFacts {
        facts.locks[0].amount = dec(amount);
        facts.outflows[0].amount = dec(amount);
        facts.recurring_requests[0].locked_amount = Some(dec(amount));
        facts
    }

    #[test]
    fn the_recorded_requests_pass_the_content_check() {
        for r in [prepaid(), payasyougo()] {
            assert!(
                r.verification.accepted,
                "{:?}",
                r.verification.rejection_reason
            );
            assert_eq!(check(&r, r.facts.clone()), Ok(()), "{:?}", r.expectation);
        }
        // the lock is the one value that leaves the agent: 10 USD at 0.005 USD per CC
        assert_eq!(
            prepaid().facts.outflows,
            vec![cc(APP, "2000", FlowKind::Lock)]
        );
        // a pay-as-you-go request needs no parameters of its own
        let r = payasyougo();
        assert_eq!(
            check_with(
                prepared(&r) + SECOND,
                &r,
                &r.expectation,
                None,
                r.facts.clone()
            ),
            Ok(())
        );
    }

    #[test]
    fn a_prepaid_lock_is_exactly_the_requested_amount() {
        let r = prepaid();
        refused(
            check_params(&r, &prepaid_params(&r, |p| p.locked_amount = "10.5".into())),
            "locked amount",
        );
        // a lock of other CC than the requested USD at the round's price, the request agreeing
        for amount in ["2000.0000000001", "1999", "4000"] {
            refused(
                check(&r, locking(r.facts.clone(), amount)),
                "not the requested 10 USD at 0.005 USD per CC",
            );
        }
        // at another price
        let mut f = r.facts.clone();
        f.round_reads[0].amulet_price = Some(dec("0.004"));
        refused(check(&r, f), "not the requested 10 USD");
        // a price the transaction does not carry, or two rounds read
        let mut f = r.facts.clone();
        f.round_reads[0].amulet_price = None;
        refused(check(&r, f), "the round it reads is not among its inputs");
        let mut f = r.facts.clone();
        f.round_reads.push(f.round_reads[0].clone());
        refused(check(&r, f), "it reads 2 mining rounds, not one");
    }

    #[test]
    fn a_prepaid_lock_is_held_for_the_app_alone() {
        let r = prepaid();
        let held_by = |holders: &[&str], to: &str| {
            let mut f = r.facts.clone();
            f.locks[0].holders = holders.iter().map(|h| h.to_string()).collect();
            f.outflows[0].to = to.into();
            f
        };
        refused(
            check(&r, held_by(&[OTHER], OTHER)),
            "the lock is held by [provider::1220cc], not by the app alone",
        );
        refused(
            check(&r, held_by(&[APP, OTHER], &format!("{APP},{OTHER}"))),
            "not by the app alone",
        );
        // the agent as a second holder hides from the flow, not from the lock
        refused(
            check(&r, held_by(&[APP, USER], APP)),
            "not by the app alone",
        );
        refused(check(&r, held_by(&[], USER)), "not by the app alone");
    }

    #[test]
    fn a_prepaid_request_makes_one_lock() {
        let r = prepaid();
        let mut f = r.facts.clone();
        let mut second = f.locks[0].clone();
        second.contract_id = "00second".into();
        f.locks.push(second);
        f.outflows.push(cc(APP, "2000", FlowKind::Lock));
        refused(check(&r, f), "it locks 2 amulets of the agent, not one");
        let mut f = r.facts.clone();
        f.locks.clear();
        f.outflows.clear();
        refused(check(&r, f), "it locks 0 amulets of the agent, not one");
        // a lock without its flow is no lock of the agent's CC for the app
        let mut f = r.facts.clone();
        f.outflows.clear();
        refused(check(&r, f), "no lock of the agent's CC for the app");
    }

    #[test]
    fn a_prepaid_lock_ends_within_the_requested_days() {
        let r = prepaid();
        refused(
            check_params(&r, &prepaid_params(&r, |p| p.lock_days = 29)),
            "past the requested 29 day(s)",
        );
        let thirty_days = prepared(&r) + 30 * MICROS_PER_DAY;
        assert_eq!(
            check(
                &r,
                ending(r.facts.clone(), thirty_days + LOCK_CLOCK_SKEW_MICROS)
            ),
            Ok(())
        );
        refused(
            check(
                &r,
                ending(
                    r.facts.clone(),
                    thirty_days + LOCK_CLOCK_SKEW_MICROS + SECOND,
                ),
            ),
            "the lock ends 61 s past the requested 30 day(s) after the transaction's preparation",
        );
        // the lock and the request end together
        let mut f = r.facts.clone();
        f.recurring_requests[0].lock_expires_at_micros = Some(thirty_days - SECOND);
        refused(
            check(&r, f),
            "the request's lock expiry is not the one asked for",
        );
        let mut f = r.facts.clone();
        f.locks[0].expires_at_micros = None;
        refused(check(&r, f), "the lock states no expiry");
        // the reference is the transaction's own preparation, never ahead of this signer's clock
        let mut f = r.facts.clone();
        f.prepared_at_micros = None;
        refused(check(&r, f), "the transaction states no preparation time");
        let params = Some(&r.params);
        let early = prepared(&r) - LOCK_CLOCK_SKEW_MICROS;
        assert_eq!(
            check_with(early, &r, &r.expectation, params, r.facts.clone()),
            Ok(())
        );
        refused(
            check_with(early - SECOND, &r, &r.expectation, params, r.facts.clone()),
            "the transaction was prepared 61 s ahead of this signer's clock",
        );
    }

    #[test]
    fn a_prepaid_lock_is_funded_only_from_the_agents_own_cc() {
        let r = prepaid();
        let token = HoldingFact {
            contract_id: "00tok".into(),
            instrument_admin: OTHER.into(),
            instrument_id: "TOK".into(),
            amount: dec("5"),
            locked: false,
        };
        let mut f = r.facts.clone();
        f.consumed.push(token.clone());
        refused(
            check(&r, f),
            "it spends the agent's 5 TOK@provider::1220cc, not only its unlocked CC",
        );
        let mut f = r.facts.clone();
        f.consumed[0].locked = true;
        refused(check(&r, f), "not only its unlocked CC");
        let mut f = r.facts.clone();
        f.inflows.push(token);
        refused(
            check(&r, f),
            "it gives the agent 5 TOK@provider::1220cc, not only its CC change",
        );
        let mut f = r.facts.clone();
        f.inflows[0].locked = true;
        refused(check(&r, f), "not only its CC change");
        // the lock and the change come out of what the agent spends
        let mut f = r.facts.clone();
        f.inflows[0].amount = dec("216000");
        refused(
            check(&r, f),
            "the lock and the change, 218000 CC, are more than the 217999 CC it spends",
        );
        let mut f = r.facts.clone();
        f.unlisted_inputs.push("00elsewhere".into());
        refused(check(&r, f), "not among its inputs");
        // a fee burnt from the inputs is a CC transfer's fee
        let mut f = r.facts.clone();
        f.inflows[0].amount = dec("215998.5");
        assert_eq!(check(&r, f), Ok(()));
    }

    #[test]
    fn no_cc_leaves_the_agent_but_the_prepaid_lock() {
        let r = prepaid();
        for flow in [
            cc(OTHER, "1", FlowKind::Holding),
            cc(APP, "1.5", FlowKind::Holding),
            cc(APP, "2000", FlowKind::PendingTransfer),
        ] {
            let mut f = r.facts.clone();
            f.outflows.push(flow.clone());
            match check(&r, f) {
                Err(ContentRefusal::UnexpectedOutflow {
                    operation,
                    flow: refused,
                }) => {
                    assert_eq!((operation, refused), ("request_recurring_prepaid", flow));
                }
                other => panic!("{other:?}"),
            }
        }
        let r = payasyougo();
        let mut f = r.facts.clone();
        f.outflows.push(cc(OTHER, "1", FlowKind::Holding));
        refused(check(&r, f), "it locks or moves the agent's holdings");
    }

    #[test]
    fn a_payasyougo_request_locks_nothing() {
        let r = payasyougo();
        let lock = prepaid().facts.locks[0].clone();
        let mut f = r.facts.clone();
        f.locks.push(lock);
        f.outflows.push(cc(APP, "2000", FlowKind::Lock));
        refused(check(&r, f), "it locks or moves the agent's holdings");
        let mut f = r.facts.clone();
        f.consumed = prepaid().facts.consumed;
        refused(check(&r, f), "it spends or creates holdings of the agent");
        // the request itself asks for no lock, and its limit is the amount per day
        let mut f = r.facts.clone();
        f.recurring_requests[0].required_locked_amount_usd = Some(dec("10"));
        refused(
            check(&r, f),
            "the request's locked amount is not the one asked for",
        );
        let mut f = r.facts.clone();
        f.recurring_requests[0].limit_usd = dec("1000");
        refused(check(&r, f), "the request's limit is not the one asked for");
        // the one create of the request, nothing else
        let mut f = r.facts.clone();
        f.roots = prepaid().facts.roots;
        refused(check(&r, f), "it is not the one create of the request");
        let mut f = r.facts.clone();
        f.recurring_requests.push(f.recurring_requests[0].clone());
        refused(
            check(&r, f),
            "it creates 2 recurring payment requests, not one",
        );
    }

    #[test]
    fn the_request_and_the_service_are_for_the_requested_app() {
        let r = prepaid();
        // the agent asks another app than the one whose service locks the funds
        let other_app = OperationExpectation::RequestRecurringPrepaid {
            party: USER.into(),
            app_party: OTHER.into(),
            amount: "1.5".into(),
        };
        let params = prepaid_params(&r, |p| p.app_party = OTHER.into());
        refused(
            check_with(
                prepared(&r) + SECOND,
                &r,
                &other_app,
                Some(&params),
                r.facts.clone(),
            ),
            "the service it exercises is app-------------",
        );
        let mut f = r.facts.clone();
        f.recurring_services[0].app = Some(OTHER.into());
        refused(
            check(&r, f),
            "the service it exercises is provider::1220cc's, not the app's",
        );
        let mut f = r.facts.clone();
        f.recurring_services[0].app = None;
        refused(
            check(&r, f),
            "the service it exercises is not among its inputs",
        );
        for (term, change) in [
            (
                "app",
                Box::new(|f: &mut TxFacts| f.recurring_requests[0].app = OTHER.into())
                    as Box<dyn Fn(&mut TxFacts)>,
            ),
            (
                "user",
                Box::new(|f: &mut TxFacts| f.recurring_requests[0].user = OTHER.into()),
            ),
            (
                "amount per day",
                Box::new(|f: &mut TxFacts| f.recurring_requests[0].amount_per_day_usd = dec("1.6")),
            ),
            (
                "limit",
                Box::new(|f: &mut TxFacts| f.recurring_requests[0].limit_usd = dec("31")),
            ),
            (
                "locked amulet",
                Box::new(|f: &mut TxFacts| {
                    f.recurring_requests[0].locked_amulet_cid = Some("00other".into())
                }),
            ),
        ] {
            let mut f = r.facts.clone();
            change(&mut f);
            refused(
                check(&r, f),
                &format!("the request's {term} is not the one asked for"),
            );
        }
        // a pay-as-you-go request for another app
        let r = payasyougo();
        let other_app = OperationExpectation::RequestRecurringPayasyougo {
            party: USER.into(),
            app_party: OTHER.into(),
            amount: "2".into(),
        };
        refused(
            check_with(prepared(&r) + SECOND, &r, &other_app, None, r.facts.clone()),
            "the request's app is not the one asked for",
        );
        let mut f = r.facts.clone();
        f.recurring_requests[0].app = OTHER.into();
        refused(check(&r, f), "the request's app is not the one asked for");
    }

    #[test]
    fn the_agents_own_request_must_agree_with_its_expectation() {
        let r = prepaid();
        refused(
            check_with(
                prepared(&r) + SECOND,
                &r,
                &r.expectation,
                None,
                r.facts.clone(),
            ),
            "carries no prepaid terms",
        );
        refused(
            check_params(&r, &prepaid_params(&r, |p| p.amount = "2".into())),
            "name other terms",
        );
        refused(
            check_params(&r, &prepaid_params(&r, |p| p.limit = "31".into())),
            "the request's limit",
        );
        let r = payasyougo();
        refused(
            check_params(&r, &prepaid().params),
            "not a pay-as-you-go request",
        );
        let Params::RequestRecurringPayasyougo(mut p) = r.params.clone() else {
            panic!()
        };
        p.amount = "3".into();
        refused(
            check_params(&r, &Params::RequestRecurringPayasyougo(p)),
            "name other terms",
        );
    }

    #[test]
    fn only_a_subscription_request_carries_one() {
        let r = payasyougo();
        let transfer: OperationExpectation = serde_json::from_value(serde_json::json!({
            "TransferCc": {"sender_party": USER, "receiver_party": OTHER, "amount": "1", "command_id": "c1"}
        }))
        .unwrap();
        refused(
            check_with(prepared(&r) + SECOND, &r, &transfer, None, r.facts.clone()),
            "which no transfer_cc request does",
        );
        let mut f = r.facts.clone();
        f.recurring_requests.clear();
        f.recurring_services = prepaid().facts.recurring_services;
        refused(
            check_with(prepared(&r) + SECOND, &r, &transfer, None, f),
            "which no transfer_cc request does",
        );
    }
}
