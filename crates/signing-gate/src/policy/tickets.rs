//! The ticket threshold: the quote-leg amount, per quote instrument id, above which a quote
//! must carry a ticket. An instrument it does not list always needs one.

use std::collections::BTreeMap;

use anyhow::{Result, anyhow, ensure};
use rust_decimal::Decimal;

/// The variable both the signer and the agent read.
pub const TICKET_THRESHOLD_AMOUNTS: &str = "TICKET_THRESHOLD_AMOUNTS";

/// Amounts by quote instrument id.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TicketThresholds(BTreeMap<String, Decimal>);

fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 255
        && !id
            .chars()
            .any(|c| c == '=' || c == ',' || c.is_whitespace() || c.is_control())
}

impl TicketThresholds {
    /// Reads `id=amount,…`; an empty value lists no instrument. A malformed amount, an
    /// empty or repeated id, or a negative amount is refused.
    pub fn parse(value: &str) -> Result<Self> {
        let mut amounts = BTreeMap::new();
        let value = value.trim();
        if value.is_empty() {
            return Ok(Self(amounts));
        }
        for entry in value.split(',') {
            let (id, amount) = entry
                .split_once('=')
                .ok_or_else(|| anyhow!("{TICKET_THRESHOLD_AMOUNTS}: `{}` is not id=amount", entry.trim()))?;
            let (id, amount) = (id.trim(), amount.trim());
            ensure!(valid_id(id), "{TICKET_THRESHOLD_AMOUNTS}: `{id}` is not an instrument id");
            let amount = Decimal::from_str_exact(amount)
                .map_err(|_| anyhow!("{TICKET_THRESHOLD_AMOUNTS}: `{amount}` for {id} is not a decimal"))?;
            ensure!(
                !amount.is_sign_negative(),
                "{TICKET_THRESHOLD_AMOUNTS}: the amount for {id} is negative"
            );
            ensure!(
                amounts.insert(id.to_owned(), amount).is_none(),
                "{TICKET_THRESHOLD_AMOUNTS}: {id} is listed twice"
            );
        }
        Ok(Self(amounts))
    }

    /// The thresholds as a map of rendered amounts, as `GetKeys` returns them.
    pub fn from_map<'a>(entries: impl IntoIterator<Item = (&'a String, &'a String)>) -> Result<Self> {
        let joined: Vec<String> = entries
            .into_iter()
            .map(|(id, amount)| format!("{id}={amount}"))
            .collect();
        let mut sorted = joined;
        sorted.sort();
        Self::parse(&sorted.join(","))
    }

    pub fn to_map(&self) -> BTreeMap<String, String> {
        self.0
            .iter()
            .map(|(id, amount)| (id.clone(), amount.to_string()))
            .collect()
    }

    pub fn get(&self, instrument_id: &str) -> Option<Decimal> {
        self.0.get(instrument_id).copied()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The stricter of two: per instrument the lower amount; an instrument missing on either
    /// side stays unlisted.
    pub fn stricter(&self, other: &Self) -> Self {
        Self(
            self.0
                .iter()
                .filter_map(|(id, mine)| other.0.get(id).map(|theirs| (id.clone(), (*mine).min(*theirs))))
                .collect(),
        )
    }

    /// Instruments whose amounts differ between two lists, or that only one lists.
    pub fn differences(&self, other: &Self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .0
            .keys()
            .chain(other.0.keys())
            .filter(|id| self.0.get(*id) != other.0.get(*id))
            .cloned()
            .collect();
        ids.sort();
        ids.dedup();
        ids
    }
}

/// Whether a quote whose quote leg is `amount` of `instrument_id` must carry a ticket.
pub fn ticket_required(instrument_id: &str, amount: Decimal, thresholds: &TicketThresholds) -> bool {
    thresholds
        .get(instrument_id)
        .is_none_or(|limit| amount > limit)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn d(s: &str) -> Decimal {
        Decimal::from_str_exact(s).unwrap()
    }

    #[test]
    fn amounts_parse_per_instrument() {
        let t = TicketThresholds::parse(" USDCx=50, TUSDT=50,Amulet=350.5 ").unwrap();
        assert_eq!(t.get("USDCx"), Some(d("50")));
        assert_eq!(t.get("Amulet"), Some(d("350.5")));
        assert_eq!(t.get("cETH"), None);
        assert!(TicketThresholds::parse("").unwrap().is_empty());
    }

    #[test]
    fn malformed_values_are_refused() {
        for bad in [
            "USDCx", "USDCx=", "=50", "USDCx=fifty", "USDCx=1e3", "USDCx=-1", "USDCx=50,USDCx=60",
            "USDCx=50,", "a b=1", "USDCx=50;TUSDT=50",
        ] {
            assert!(TicketThresholds::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_ticket_is_required_above_the_amount_or_when_unlisted() {
        let t = TicketThresholds::parse("USDCx=50").unwrap();
        assert!(!ticket_required("USDCx", d("50"), &t));
        assert!(!ticket_required("USDCx", d("49.99"), &t));
        assert!(ticket_required("USDCx", d("50.01"), &t));
        assert!(ticket_required("Amulet", d("1"), &t));
        assert!(ticket_required("USDCx", d("1"), &TicketThresholds::default()));
    }

    #[test]
    fn the_stricter_list_keeps_lower_amounts_of_shared_instruments() {
        let agent = TicketThresholds::parse("USDCx=50,Amulet=400").unwrap();
        let signer = TicketThresholds::parse("USDCx=40,TUSDT=50").unwrap();
        let strict = agent.stricter(&signer);
        assert_eq!(strict, TicketThresholds::parse("USDCx=40").unwrap());
        assert_eq!(agent.differences(&signer), vec!["Amulet", "TUSDT", "USDCx"]);
        let round = TicketThresholds::from_map(&signer.to_map()).unwrap();
        assert_eq!(round, signer);
    }
}
