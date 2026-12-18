//! Quotes: their lifetime, rate and ticket rule always hold; then each is an `AtomicQuote`
//! intent under the party's trading rules, the leg the party delivers as its outflow.

use agent_control::{Amount, Flow, Intent, MarketId, OperationKind, PartyId, Recipient};
use atomic_quote::QuoteSide;

use super::tickets::ticket_required;
use super::{Counter, Judged, PolicyInput, instrument_ref, refusal, rules_verdict, state_refusal, within_count};
use crate::recompute::QuoteSubject;
use crate::refusal::{Refusal, RefusalCode};

/// How far a quote's creation time may sit from the signer's clock, in microseconds.
pub const QUOTE_CLOCK_SKEW_MICROS: i64 = 60_000_000;

const MICROS_PER_SEC: i64 = 1_000_000;

pub(super) fn judge(input: &PolicyInput<'_>, quote: &QuoteSubject) -> Result<Judged, Refusal> {
    let record = input.record;
    if !record.state.is_operating() {
        return Err(state_refusal(record.state, "a quote"));
    }
    if record.paused || input.rules.paused {
        return Err(refusal(RefusalCode::Paused, "no quote is signed while paused"));
    }
    check_times(quote, input.now_micros, record.quote_limits.max_validity_secs)?;
    within_count(input, Counter::Quotes)?;
    if quote.ticket_id.is_empty()
        && ticket_required(&quote.quote.id, quote.quote_amount, input.thresholds)
    {
        return Err(refusal(
            RefusalCode::Ticket,
            format!("{} {} needs a ticket", quote.quote_amount, quote.quote.id),
        ));
    }
    let mut judged = rules_verdict(input, &intent_of(quote)?)?;
    judged.usage.counts.push(Counter::Quotes);
    Ok(judged)
}

/// The quote is created near now, not expired, and valid no longer than the record allows.
fn check_times(quote: &QuoteSubject, now_micros: i64, max_validity_secs: u64) -> Result<(), Refusal> {
    let bad = |what: &str| refusal(RefusalCode::Quote, what.to_owned());
    let (created, until) = (quote.created_at_micros, quote.valid_until_micros);
    let span = until
        .checked_sub(created)
        .filter(|span| *span > 0)
        .ok_or_else(|| bad("the quote expires before it is created"))?;
    let max = i64::try_from(max_validity_secs)
        .ok()
        .and_then(|secs| secs.checked_mul(MICROS_PER_SEC))
        .ok_or_else(|| bad("the record's validity is out of range"))?;
    if span > max {
        return Err(bad("the quote is valid for longer than the record allows"));
    }
    if until <= now_micros {
        return Err(bad("the quote has expired"));
    }
    let earliest = now_micros.checked_sub(QUOTE_CLOCK_SKEW_MICROS);
    let latest = now_micros.checked_add(QUOTE_CLOCK_SKEW_MICROS);
    match (earliest, latest) {
        (Some(earliest), Some(latest)) if (earliest..=latest).contains(&created) => Ok(()),
        _ => Err(bad("the quote's creation time is too far from now")),
    }
}

/// The party delivers the base when the user buys and the quote when the user sells.
fn intent_of(quote: &QuoteSubject) -> Result<Intent, Refusal> {
    let bad = |what: &str| refusal(RefusalCode::Quote, what.to_owned());
    let base = instrument_ref(&quote.base)?;
    let quote_instrument = instrument_ref(&quote.quote)?;
    let (delivered, amount) = match quote.side {
        QuoteSide::Buy => (base.clone(), quote.base_amount),
        QuoteSide::Sell => (quote_instrument.clone(), quote.quote_amount),
    };
    let user = PartyId::parse(&quote.user).map_err(|_| bad("the user is not a party id"))?;
    let amount = Amount::from_decimal(amount).map_err(|_| bad("an amount is not exact"))?;
    let market = MarketId::parse(&quote.market_id).map_err(|_| bad("the market id is not valid"))?;
    Ok(Intent {
        outgoing: vec![Flow {
            instrument: delivered,
            amount,
            to: Some(Recipient::Party(user)),
        }],
        instruments: vec![base, quote_instrument],
        market: Some(market),
        ..Intent::new(OperationKind::AtomicQuote)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::mapper::tests::record_with_market;
    use crate::policy::tickets::TicketThresholds;
    use crate::policy::{UsageSnapshot, Verdict, decide};
    use crate::recompute::{Recomputed, Subject};
    use crate::record::PolicyMode;
    use rust_decimal::Decimal;

    const NOW: i64 = 1_800_000_000_000_000;

    fn subject(record: &crate::record::PartyRecord, side: QuoteSide, ticket: &str) -> QuoteSubject {
        let market = &record.markets[0];
        QuoteSubject {
            canonical: String::new(),
            market_id: market.market_id.clone(),
            base: market.base.clone(),
            quote: market.quote.clone(),
            side,
            base_amount: Decimal::from_str_exact("100").unwrap(),
            quote_amount: Decimal::from_str_exact("25").unwrap(),
            user: format!("user::1220{}", "f".repeat(64)),
            ticket_id: ticket.into(),
            created_at_micros: NOW - 10_000_000,
            valid_until_micros: NOW + 110_000_000,
            lp_fees: Vec::new(),
        }
    }

    fn verdict(
        record: &crate::record::PartyRecord,
        quote: QuoteSubject,
        usage: &UsageSnapshot,
        thresholds: &str,
    ) -> Verdict {
        let rules = record.rules().unwrap();
        let party = record.party().unwrap();
        let thresholds = TicketThresholds::parse(thresholds).unwrap();
        let input = PolicyInput {
            record,
            rules: &rules,
            party: &party,
            now_micros: NOW,
            usage,
            thresholds: &thresholds,
        };
        decide(
            &input,
            &Recomputed {
                op: None,
                fee: None,
                quote: Some(quote.canonical.clone()),
                subject: Subject::Quote(Box::new(quote)),
            },
        )
    }

    fn refused(v: &Verdict) -> Option<RefusalCode> {
        v.refusal().map(|r| r.code)
    }

    #[test]
    fn a_ticketless_quote_needs_a_listed_instrument_and_a_small_amount() {
        let record = record_with_market();
        let usage = UsageSnapshot::default();
        let q = || subject(&record, QuoteSide::Buy, "");
        assert_eq!(refused(&verdict(&record, q(), &usage, "USDCx=50")), None);
        assert_eq!(refused(&verdict(&record, q(), &usage, "USDCx=20")), Some(RefusalCode::Ticket));
        assert_eq!(refused(&verdict(&record, q(), &usage, "TUSDT=50")), Some(RefusalCode::Ticket));
        assert_eq!(refused(&verdict(&record, q(), &usage, "")), Some(RefusalCode::Ticket));
        let ticketed = subject(&record, QuoteSide::Buy, "ticket-1");
        assert_eq!(refused(&verdict(&record, ticketed, &usage, "")), None);
    }

    #[test]
    fn quote_lifetimes_and_rates_are_bounded() {
        let record = record_with_market();
        let usage = UsageSnapshot::default();
        let with = |f: fn(&mut QuoteSubject)| {
            let mut q = subject(&record, QuoteSide::Sell, "t");
            f(&mut q);
            refused(&verdict(&record, q, &usage, ""))
        };
        assert_eq!(with(|_| {}), None);
        assert_eq!(with(|q| q.valid_until_micros = q.created_at_micros), Some(RefusalCode::Quote));
        assert_eq!(with(|q| q.valid_until_micros = NOW + 400_000_000), Some(RefusalCode::Quote));
        assert_eq!(with(|q| q.valid_until_micros = NOW), Some(RefusalCode::Quote));
        assert_eq!(with(|q| q.created_at_micros = NOW + 61_000_000), Some(RefusalCode::Quote));
        assert_eq!(with(|q| q.created_at_micros = NOW - 61_000_000), Some(RefusalCode::Quote));
        let mut busy = UsageSnapshot::default();
        busy.counts.insert(Counter::Quotes, u64::from(record.quote_limits.max_per_minute));
        let q = subject(&record, QuoteSide::Sell, "t");
        assert_eq!(refused(&verdict(&record, q, &busy, "")), Some(RefusalCode::Cap));
    }

    #[test]
    fn quotes_stop_while_paused_or_not_operating_even_in_observe_mode() {
        let mut record = record_with_market();
        record.policy_mode = PolicyMode::Observe;
        record.paused = true;
        let usage = UsageSnapshot::default();
        let q = subject(&record, QuoteSide::Buy, "t");
        assert_eq!(refused(&verdict(&record, q.clone(), &usage, "")), Some(RefusalCode::Paused));
        record.paused = false;
        record.state = crate::record::PartyState::Retiring;
        assert_eq!(refused(&verdict(&record, q, &usage, "")), Some(RefusalCode::PartyState));
    }

    #[test]
    fn the_delivered_leg_follows_the_user_s_side() {
        let record = record_with_market();
        let buy = intent_of(&subject(&record, QuoteSide::Buy, "t")).unwrap();
        assert_eq!(buy.outgoing[0].amount, Amount::parse("100").unwrap());
        assert_eq!(buy.outgoing[0].instrument.id.as_str(), "Amulet");
        let sell = intent_of(&subject(&record, QuoteSide::Sell, "t")).unwrap();
        assert_eq!(sell.outgoing[0].amount, Amount::parse("25").unwrap());
        assert_eq!(sell.outgoing[0].instrument.id.as_str(), "USDCx");
        assert_eq!(sell.kind, OperationKind::AtomicQuote);
    }
}
