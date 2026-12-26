//! Intents for the evaluator, read from a rebuilt transaction's facts, never from the
//! expectation the caller sent; only the kinds a liquidity provider signs have one.

use agent_control::{
    Amount, Coverage, Flow, InstrumentId, InstrumentRef, Intent, MarketId, OperationKind, PartyId,
    Recipient, delivery_of,
};
use rust_decimal::Decimal;
use tx_verifier::OperationExpectation;
use tx_verifier::facts::{FlowKind, HoldingFact, ServiceRequestFact, TxFacts, ValueFlow};

use crate::record::{Instrument, PartyRecord};

/// Most tickets one `IssueTickets` transaction may create.
pub const MAX_TICKETS_PER_BATCH: usize = 1_000;

/// The operation kind of an expectation.
pub fn operation_kind(expectation: &OperationExpectation) -> Option<OperationKind> {
    use OperationExpectation as E;
    use OperationKind as K;
    Some(match expectation {
        E::PayFee { fee_type, .. } => match fee_type.as_str() {
            "dvp" => K::PayDvpFee,
            "allocate" => K::PayAllocFee,
            _ => return None,
        },
        E::ProposeDvp { .. } => K::ProposeDvp,
        E::AcceptDvp { .. } => K::AcceptDvp,
        E::Allocate { .. } => K::Allocate,
        E::CancelDvpProposal { .. } => K::CancelDvpProposal,
        E::RejectDvpProposal { .. } => K::RejectDvpProposal,
        E::TransferCc { .. } => K::TransferCc,
        E::PrepayTraffic { .. } => K::PrepayTraffic,
        E::RequestPreapproval { .. } => K::RequestPreapproval,
        E::RequestRecurringPrepaid { .. } => K::RequestRecurringPrepaid,
        E::RequestRecurringPayasyougo { .. } => K::RequestRecurringPayasyougo,
        E::RequestUserService { .. } => K::RequestUserService,
        E::TransferCip56 { .. } => K::TransferCip56,
        E::AcceptCip56 { .. } => K::AcceptCip56,
        E::SplitCc { .. } => K::SplitCc,
        E::ExecuteMulticall { .. } | E::BatchPayCc { .. } => K::ExecuteMultiCall,
        E::AtomicDvpSettle { .. } => K::AtomicDvpSettle,
        E::IssueTickets { .. } => K::IssueTickets,
        E::SplitHoldings { .. } => K::SplitHoldings,
        E::CreateAtomicDvpVenue { .. } => K::CreateAtomicDvpVenue,
        E::UpdateVenueKey { .. } => K::UpdateVenueKey,
        E::RetireVenue { .. } => K::RetireVenue,
        E::CancelTickets { .. } => K::CancelTickets,
        E::UsdcxRequestAgreement { .. } => K::UsdcxRequestAgreement,
        E::UsdcxMint { .. } => K::UsdcxMint,
        E::UsdcxBurn { .. } => K::UsdcxBurn,
        E::UsdcxReclaimHolding { .. } => K::UsdcxReclaimHolding,
        E::UsdcxUpdatePreApproval { .. } => K::UsdcxUpdatePreApproval,
        E::UsdcxTerminateAgreement { .. } => K::UsdcxTerminateAgreement,
    })
}

/// Kinds a liquidity provider gets signed; every other kind is refused before the rules.
pub fn is_lp_kind(kind: OperationKind) -> bool {
    use OperationKind as K;
    matches!(
        kind,
        K::PayDvpFee
            | K::PayAllocFee
            | K::ProposeDvp
            | K::AcceptDvp
            | K::Allocate
            | K::CancelDvpProposal
            | K::RejectDvpProposal
            | K::PrepayTraffic
            | K::TransferCc
            | K::TransferCip56
            | K::AcceptCip56
            | K::RequestPreapproval
            | K::RequestUserService
            | K::SplitCc
            | K::IssueTickets
            | K::SplitHoldings
            | K::CreateAtomicDvpVenue
            | K::UpdateVenueKey
            | K::RetireVenue
            | K::CancelTickets
    )
}

/// Kinds a winding-down party may still get signed: unwinds and transfers.
pub fn is_wind_down_kind(kind: OperationKind) -> bool {
    kind.is_unwind() || matches!(kind, OperationKind::TransferCc | OperationKind::TransferCip56)
}

/// Kinds only a winding-down party gets signed.
pub fn is_retiring_only_kind(kind: OperationKind) -> bool {
    matches!(kind, OperationKind::RetireVenue | OperationKind::CancelTickets)
}

/// Why no intent could be read.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MapError {
    NotLpKind(String),
    Unverified(OperationKind),
    BadAmount,
    BadParty,
    BadInstrument,
    Venue(String),
    TooManyTickets(usize),
    Service(String),
}

impl std::fmt::Display for MapError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotLpKind(kind) => write!(f, "{kind} is not signed for a liquidity provider"),
            Self::Unverified(kind) => write!(f, "the fields of {} were not checked", kind.name()),
            Self::BadAmount => f.write_str("an amount is not exact"),
            Self::BadParty => f.write_str("a recipient is not a party id"),
            Self::BadInstrument => f.write_str("an instrument is not well formed"),
            Self::Venue(what) => write!(f, "venue: {what}"),
            Self::TooManyTickets(n) => write!(f, "{n} tickets in one batch"),
            Self::Service(what) => write!(f, "user service request: {what}"),
        }
    }
}

/// An intent, the instrument pairs of DvPs that no market of the record lists, and why a
/// proposal or acceptance has no one market.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mapped {
    pub intent: Intent,
    pub unlisted: Vec<String>,
    pub no_market: Option<String>,
}

fn amount(value: Decimal) -> Result<Amount, MapError> {
    Amount::from_decimal(value).map_err(|_| MapError::BadAmount)
}

fn instrument(admin: &str, id: &str) -> Result<InstrumentRef, MapError> {
    match (PartyId::parse(admin), InstrumentId::parse(id)) {
        (Ok(admin), Ok(id)) => Ok(InstrumentRef { admin, id }),
        _ => Err(MapError::BadInstrument),
    }
}

/// A flow keeps its recipient only for a holding or a pending transfer; an allocation,
/// a lock or a burn has none, so it counts against every cap.
fn flow_of(flow: &ValueFlow) -> Result<Flow, MapError> {
    let to = match flow.kind {
        FlowKind::Holding | FlowKind::PendingTransfer => Some(Recipient::Party(
            PartyId::parse(&flow.to).map_err(|_| MapError::BadParty)?,
        )),
        FlowKind::Allocation | FlowKind::Lock | FlowKind::Burn => None,
    };
    Ok(Flow {
        instrument: instrument(&flow.instrument_admin, &flow.instrument_id)?,
        amount: amount(flow.amount)?,
        to,
    })
}

/// What a token transfer that pays nobody else leaves the party: one flow back to itself, summed
/// from the holdings the transaction creates; none unless they are all of one instrument.
fn flow_to_self(facts: &TxFacts, record: &PartyRecord) -> Result<Option<Flow>, MapError> {
    let Some(first) = facts.inflows.first() else {
        return Ok(None);
    };
    let of_first = |h: &HoldingFact| h.instrument_admin == first.instrument_admin && h.instrument_id == first.instrument_id;
    if !facts.inflows.iter().all(of_first) {
        return Ok(None);
    }
    let total = facts
        .inflows
        .iter()
        .try_fold(Decimal::ZERO, |sum, holding| sum.checked_add(holding.amount))
        .ok_or(MapError::BadAmount)?;
    Ok(Some(Flow {
        instrument: instrument(&first.instrument_admin, &first.instrument_id)?,
        amount: amount(total)?,
        to: Some(Recipient::Party(record.party().map_err(|_| MapError::BadParty)?)),
    }))
}

fn pair(base: &Instrument, quote: &Instrument) -> String {
    format!("{}/{}", base.id, quote.id)
}

/// The kinds whose transactions carry DvP terms the market table reads.
fn trades(kind: OperationKind) -> bool {
    use OperationKind as K;
    matches!(
        kind,
        K::ProposeDvp | K::AcceptDvp | K::Allocate | K::PayDvpFee | K::PayAllocFee
    )
}

/// The kinds that carry their DvP's terms, so they must trade in exactly one market; an
/// allocation and a fee payment name no instruments pair.
fn names_its_market(kind: OperationKind) -> bool {
    matches!(kind, OperationKind::ProposeDvp | OperationKind::AcceptDvp)
}

/// The markets of the DvPs, and every pair no market lists.
fn dvp_markets(facts: &TxFacts, record: &PartyRecord) -> (Vec<MarketId>, Vec<String>) {
    let mut markets: Vec<MarketId> = Vec::new();
    let mut unlisted: Vec<String> = Vec::new();
    for dvp in &facts.dvp {
        let base = Instrument {
            admin: dvp.delivery.instrument_admin.clone(),
            id: dvp.delivery.instrument_id.clone(),
        };
        let quote = Instrument {
            admin: dvp.payment.instrument_admin.clone(),
            id: dvp.payment.instrument_id.clone(),
        };
        match record
            .market_of(&base, &quote)
            .and_then(|m| MarketId::parse(&m.market_id).ok())
        {
            Some(market) if !markets.contains(&market) => markets.push(market),
            Some(_) => {}
            None => {
                let name = pair(&base, &quote);
                if !unlisted.contains(&name) {
                    unlisted.push(name);
                }
            }
        }
    }
    (markets, unlisted)
}

/// The market of the one venue a creation makes, checked against the record.
fn venue_market(facts: &TxFacts, record: &PartyRecord) -> Result<MarketId, MapError> {
    let [venue] = facts.venues.as_slice() else {
        return Err(MapError::Venue("not one venue".into()));
    };
    let terms = &venue.terms;
    if terms.lp != record.party_id {
        return Err(MapError::Venue("another lp".into()));
    }
    if terms.provider != record.venue_provider {
        return Err(MapError::Venue("another provider".into()));
    }
    let base = Instrument {
        admin: terms.base.admin.clone(),
        id: terms.base.id.clone(),
    };
    let quote = Instrument {
        admin: terms.quote.admin.clone(),
        id: terms.quote.id.clone(),
    };
    let market = record
        .market_of(&base, &quote)
        .ok_or_else(|| MapError::Venue(format!("{} is not a market", pair(&base, &quote))))?;
    if terms.pair_name != market.pair_name {
        return Err(MapError::Venue("the pair name is not the market's".into()));
    }
    MarketId::parse(&market.market_id).map_err(|_| MapError::Venue("bad market id".into()))
}

/// The kinds whose fields must have been checked before they are signed.
fn needs_fields(kind: OperationKind) -> bool {
    use OperationKind as K;
    matches!(
        kind,
        K::IssueTickets
            | K::SplitHoldings
            | K::CreateAtomicDvpVenue
            | K::UpdateVenueKey
            | K::RetireVenue
            | K::CancelTickets
    )
}

/// A user-service request names the record's party and its settlement operator, the venue
/// provider; no other kind creates one.
fn check_service_requests(kind: OperationKind, requests: &[ServiceRequestFact], record: &PartyRecord) -> Result<(), MapError> {
    if kind != OperationKind::RequestUserService {
        if requests.is_empty() {
            return Ok(());
        }
        return Err(MapError::Service(format!("{} creates one", kind.name())));
    }
    let [request] = requests else {
        return Err(MapError::Service(format!("{} created, not one", requests.len())));
    };
    if request.user != record.party_id {
        return Err(MapError::Service("for another user".into()));
    }
    if request.operator != record.venue_provider {
        return Err(MapError::Service("to another operator".into()));
    }
    Ok(())
}

/// The intent of an LP transaction: its kind, every outflow or a merge's flow to the party
/// itself, the instruments it moves and trades, its market, memos and delivery.
pub fn intent_of(
    expectation: &OperationExpectation,
    facts: &TxFacts,
    coverage: tx_verifier::Coverage,
    record: &PartyRecord,
) -> Result<Mapped, MapError> {
    let kind = operation_kind(expectation)
        .filter(|kind| is_lp_kind(*kind))
        .ok_or_else(|| MapError::NotLpKind(crate::kind::operation_kind(expectation).to_owned()))?;
    let coverage = match coverage {
        tx_verifier::Coverage::Fields => Coverage::Fields,
        tx_verifier::Coverage::Unverified => Coverage::Unverified,
    };
    if needs_fields(kind) && coverage != Coverage::Fields {
        return Err(MapError::Unverified(kind));
    }
    check_service_requests(kind, &facts.service_requests, record)?;
    let issued = tickets_issued(expectation);
    if issued > MAX_TICKETS_PER_BATCH {
        return Err(MapError::TooManyTickets(issued));
    }
    let mut outgoing = facts
        .outflows
        .iter()
        .map(flow_of)
        .collect::<Result<Vec<_>, MapError>>()?;
    if kind == OperationKind::TransferCip56 && coverage == Coverage::Fields && outgoing.is_empty() {
        outgoing.extend(flow_to_self(facts, record)?);
    }
    let mut instruments: Vec<InstrumentRef> = Vec::new();
    let mut seen = |i: InstrumentRef| {
        if !instruments.contains(&i) {
            instruments.push(i);
        }
    };
    for flow in &outgoing {
        seen(flow.instrument.clone());
    }
    for dvp in &facts.dvp {
        seen(instrument(&dvp.delivery.instrument_admin, &dvp.delivery.instrument_id)?);
        seen(instrument(&dvp.payment.instrument_admin, &dvp.payment.instrument_id)?);
    }
    let (market, unlisted, no_market) = if trades(kind) {
        let (markets, unlisted) = dvp_markets(facts, record);
        let no_market = match markets.len() {
            _ if !unlisted.is_empty() || !names_its_market(kind) => None,
            0 => Some(format!("{} names no market", kind.name())),
            1 => None,
            n => Some(format!("{} spans {n} markets", kind.name())),
        };
        let market = match markets.as_slice() {
            [one] if unlisted.is_empty() => Some(one.clone()),
            _ => None,
        };
        (market, unlisted, no_market)
    } else if kind == OperationKind::CreateAtomicDvpVenue {
        (Some(venue_market(facts, record)?), Vec::new(), None)
    } else {
        (None, Vec::new(), None)
    };
    Ok(Mapped {
        intent: Intent {
            outgoing,
            instruments,
            market,
            coverage,
            memos: facts.memos.clone(),
            delivery: delivery_of(facts),
            ..Intent::new(kind)
        },
        unlisted,
        no_market,
    })
}

/// The tickets an `IssueTickets` transaction creates, as its checked fields state them.
pub fn tickets_issued(expectation: &OperationExpectation) -> usize {
    match expectation {
        OperationExpectation::IssueTickets { ticket_count, .. } => *ticket_count,
        _ => 0,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use tx_verifier::facts::{
        CreatedVenue, DvpTerms, Instrument as FactInstrument, Quantity, VenueTerms,
    };

    fn expectation(json: &str) -> OperationExpectation {
        serde_json::from_str(json).unwrap()
    }

    pub(crate) fn record_with_market() -> PartyRecord {
        crate::local::sample::record_with_market().unwrap()
    }

    fn quantity(i: &Instrument, amount: &str) -> Quantity {
        Quantity {
            instrument_admin: i.admin.clone(),
            instrument_id: i.id.clone(),
            amount: amount.parse().unwrap(),
        }
    }

    #[test]
    fn expectation_kinds_map_and_only_lp_kinds_pass() {
        let pay = expectation(
            r#"{"PayFee":{"sender_party":"a","fee_party":"b","proposal_id":"p","fee_type":"dvp"}}"#,
        );
        assert_eq!(operation_kind(&pay), Some(OperationKind::PayDvpFee));
        let odd = expectation(
            r#"{"PayFee":{"sender_party":"a","fee_party":"b","proposal_id":"p","fee_type":"x"}}"#,
        );
        assert_eq!(operation_kind(&odd), None);
        for kind in [
            OperationKind::RequestRecurringPrepaid,
            OperationKind::ExecuteMultiCall,
            OperationKind::AtomicDvpSettle,
            OperationKind::UsdcxBurn,
            OperationKind::UsdcxReclaimHolding,
        ] {
            assert!(!is_lp_kind(kind), "{kind:?}");
        }
        assert!(is_wind_down_kind(OperationKind::CancelTickets));
        assert!(is_wind_down_kind(OperationKind::TransferCip56));
        assert!(!is_wind_down_kind(OperationKind::ProposeDvp));
        assert!(is_retiring_only_kind(OperationKind::RetireVenue));
        assert!(!is_retiring_only_kind(OperationKind::UpdateVenueKey));
    }

    #[test]
    fn dvp_markets_come_from_the_record() {
        let record = record_with_market();
        let market = &record.markets[0];
        let mut facts = TxFacts::default();
        facts.dvp.push(DvpTerms {
            proposal_id: Some("p".into()),
            buyer: "b".into(),
            seller: "s".into(),
            delivery: quantity(&market.base, "10"),
            payment: quantity(&market.quote, "2.5"),
        });
        let (markets, unlisted) = dvp_markets(&facts, &record);
        assert_eq!(markets, vec![MarketId::parse("CC-USDCx").unwrap()]);
        assert!(unlisted.is_empty());
        facts.dvp[0].delivery = quantity(&market.quote, "10");
        facts.dvp[0].payment = quantity(&market.base, "2.5");
        let (markets, unlisted) = dvp_markets(&facts, &record);
        assert!(markets.is_empty());
        assert_eq!(unlisted, vec!["USDCx/Amulet".to_owned()]);
    }

    #[test]
    fn a_proposal_or_acceptance_trades_in_exactly_one_market() {
        let mut record = record_with_market();
        let other = Instrument {
            admin: format!("registry::1220{}", "e".repeat(64)),
            id: "TOK".into(),
        };
        record.markets.push(crate::record::Market {
            market_id: "TOK-USDCx".into(),
            pair_name: "TOK/USDCx".into(),
            base: other.clone(),
            quote: record.markets[0].quote.clone(),
        });
        let terms = |base: &Instrument| DvpTerms {
            proposal_id: Some("p".into()),
            buyer: "b".into(),
            seller: "s".into(),
            delivery: quantity(base, "10"),
            payment: quantity(&record.markets[0].quote, "2.5"),
        };
        let propose = expectation(r#"{"ProposeDvp":{"proposer":"a","counterparty":"b","proposal_id":"p","synchronizer_id":"s"}}"#);
        let allocate = expectation(r#"{"Allocate":{"party":"a","proposal_id":"p","dvp_cid":"d"}}"#);
        let mapped = |e: &OperationExpectation, dvp: Vec<DvpTerms>| {
            let facts = TxFacts {
                dvp,
                ..TxFacts::default()
            };
            intent_of(e, &facts, tx_verifier::Coverage::Fields, &record).unwrap()
        };
        let one = mapped(&propose, vec![terms(&record.markets[0].base)]);
        assert_eq!((one.intent.market, one.no_market), (Some(MarketId::parse("CC-USDCx").unwrap()), None));
        let none = mapped(&propose, Vec::new());
        assert_eq!(none.intent.market, None);
        assert!(none.no_market.is_some_and(|reason| reason.contains("names no market")));
        let two = mapped(&propose, vec![terms(&record.markets[0].base), terms(&other)]);
        assert!(two.no_market.is_some_and(|reason| reason.contains("spans 2 markets")));
        let allocation = mapped(&allocate, Vec::new());
        assert_eq!((allocation.intent.market, allocation.no_market), (None, None), "an allocation names no pair");
    }

    #[test]
    fn a_venue_must_be_the_party_s_own_in_a_listed_market() {
        let record = record_with_market();
        let market = record.markets[0].clone();
        let venue = |lp: &str, provider: &str, pair_name: &str| CreatedVenue {
            contract_id: "00".into(),
            terms: VenueTerms {
                lp: lp.into(),
                provider: provider.into(),
                pair_name: pair_name.into(),
                base: FactInstrument {
                    admin: market.base.admin.clone(),
                    id: market.base.id.clone(),
                },
                quote: FactInstrument {
                    admin: market.quote.admin.clone(),
                    id: market.quote.id.clone(),
                },
            },
            quote_public_key: String::new(),
        };
        let (party, provider) = (record.party_id.clone(), record.venue_provider.clone());
        let mut facts = TxFacts::default();
        facts.venues.push(venue(&party, &provider, &market.pair_name));
        assert_eq!(venue_market(&facts, &record), Ok(MarketId::parse("CC-USDCx").unwrap()));
        let mut swapped = venue(&party, &provider, &market.pair_name);
        std::mem::swap(&mut swapped.terms.base, &mut swapped.terms.quote);
        let mut other_base = venue(&party, &provider, &market.pair_name);
        other_base.terms.base.admin = provider.clone();
        let mut other_quote = venue(&party, &provider, &market.pair_name);
        other_quote.terms.quote.id = "OTHER".into();
        for wrong in [
            venue(&provider, &provider, &market.pair_name),
            venue(&party, &party, &market.pair_name),
            venue(&party, &provider, "CC/OTHER"),
            swapped,
            other_base,
            other_quote,
        ] {
            facts.venues[0] = wrong;
            assert!(venue_market(&facts, &record).is_err());
        }
        facts.venues.clear();
        assert!(venue_market(&facts, &record).is_err());
    }

    #[test]
    fn unchecked_ticket_kinds_and_big_batches_are_refused() {
        let record = record_with_market();
        let issue = |n: usize| {
            expectation(&format!(
                r#"{{"IssueTickets":{{"lp_party":"{}","ticket_count":{n}}}}}"#,
                record.party_id
            ))
        };
        let facts = TxFacts::default();
        assert_eq!(
            intent_of(&issue(10), &facts, tx_verifier::Coverage::Unverified, &record),
            Err(MapError::Unverified(OperationKind::IssueTickets))
        );
        let mapped = intent_of(&issue(10), &facts, tx_verifier::Coverage::Fields, &record).unwrap();
        assert_eq!(mapped.intent.kind, OperationKind::IssueTickets);
        assert!(mapped.intent.outgoing.is_empty());
        assert_eq!(
            intent_of(&issue(1_001), &facts, tx_verifier::Coverage::Fields, &record),
            Err(MapError::TooManyTickets(1_001))
        );
    }

    #[test]
    fn a_user_service_request_is_signed_only_for_the_records_operator() {
        let record = record_with_market();
        let user = expectation(&format!(r#"{{"RequestUserService":{{"party":"{}"}}}}"#, record.party_id));
        let request = |user: &str, operator: &str| ServiceRequestFact { operator: operator.into(), user: user.into() };
        let with = |requests: Vec<ServiceRequestFact>| TxFacts { service_requests: requests, ..TxFacts::default() };
        let pinned = with(vec![request(&record.party_id, &record.venue_provider)]);
        let mapped = intent_of(&user, &pinned, tx_verifier::Coverage::Unverified, &record).unwrap();
        assert_eq!(mapped.intent.kind, OperationKind::RequestUserService);
        assert!(mapped.intent.outgoing.is_empty());
        for wrong in [
            vec![],
            vec![request(&record.party_id, "other::1220ab")],
            vec![request("other::1220ab", &record.venue_provider)],
            vec![request(&record.party_id, &record.venue_provider); 2],
        ] {
            let refused = intent_of(&user, &with(wrong.clone()), tx_verifier::Coverage::Unverified, &record);
            assert!(matches!(refused, Err(MapError::Service(_))), "{wrong:?}: {refused:?}");
        }
        let issue = expectation(&format!(r#"{{"IssueTickets":{{"lp_party":"{}","ticket_count":1}}}}"#, record.party_id));
        let refused = intent_of(&issue, &pinned, tx_verifier::Coverage::Fields, &record);
        assert!(matches!(refused, Err(MapError::Service(_))), "another kind creates none: {refused:?}");
    }
}
