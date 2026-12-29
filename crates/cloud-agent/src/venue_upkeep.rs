//! The LP's venue and ticket transactions, and remote mode's start-up pass: venues follow
//! the operational signer's quote key, and a retiring party winds its venues and tickets down.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use agent_logic::config::{BaseConfig, MarketConfig};
use agent_logic::signer::RemoteKeys;
use anyhow::{Result, anyhow};
use orderbook_proto::rfqv2::prepare_atomic_transaction_request::Params as AtomicParams;
use orderbook_proto::rfqv2::{
    CancelTicketsParams, CreateAtomicDvpVenueParams, PrepareAtomicTransactionRequest,
    RetireVenueParams, UpdateVenueKeyParams,
};
use signing_gate::record::PartyState;
use tracing::{info, warn};
use tx_verifier::OperationExpectation;

use crate::{
    AtomicProviderClient, atomic_find_venues, atomic_list_live_tickets, atomic_resolve_market_pair,
};

/// How a transaction runs.
#[derive(Clone, Copy, Debug, Default)]
pub struct Flags {
    pub verbose: bool,
    pub dry_run: bool,
    pub force: bool,
}

async fn submit(
    client: &mut AtomicProviderClient,
    params: AtomicParams,
    expectation: &OperationExpectation,
    flags: Flags,
) -> Result<String> {
    let request = PrepareAtomicTransactionRequest {
        params: Some(params),
        request_signature: None,
        controller_command: None,
    };
    let resp = client
        .submit_atomic_transaction(request, expectation, flags.verbose, flags.dry_run, flags.force)
        .await?;
    Ok(resp.update_id)
}

/// The enabled markets that quote through RFQ V2.
pub fn v2_markets(config: &BaseConfig) -> Vec<&MarketConfig> {
    config
        .markets
        .iter()
        .filter(|m| m.enabled)
        .filter(|m| {
            m.rfq
                .as_ref()
                .is_some_and(|r| r.enabled && r.v2.as_ref().is_some_and(|v| v.enabled))
        })
        .collect()
}

/// Creates the party's venue for `market` under the quote key `spki_hex`; returns the update id.
pub async fn create_venue(
    client: &mut AtomicProviderClient,
    config: &BaseConfig,
    market: &str,
    spki_hex: &str,
    flags: Flags,
) -> Result<String> {
    let ((base_id, base_admin), (quote_id, quote_admin)) =
        atomic_resolve_market_pair(config, market)?;
    let expectation = OperationExpectation::CreateAtomicDvpVenue {
        lp_party: config.party_id.clone(),
        pair_name: market.to_string(),
        quote_public_key_spki_hex: spki_hex.to_string(),
    };
    let params = AtomicParams::CreateAtomicDvpVenue(CreateAtomicDvpVenueParams {
        pair_name: market.to_string(),
        base_instrument_id: base_id,
        base_instrument_admin: base_admin,
        quote_instrument_id: quote_id,
        quote_instrument_admin: quote_admin,
        quote_public_key_spki_hex: spki_hex.to_string(),
    });
    submit(client, params, &expectation, flags).await
}

/// Moves the venue `venue_cid` to the quote key `spki_hex`; the venue gets a new contract id.
pub async fn update_venue_key(
    client: &mut AtomicProviderClient,
    config: &BaseConfig,
    venue_cid: &str,
    spki_hex: &str,
    flags: Flags,
) -> Result<String> {
    let expectation = OperationExpectation::UpdateVenueKey {
        lp_party: config.party_id.clone(),
        venue_cid: venue_cid.to_string(),
        new_key_spki_hex: spki_hex.to_string(),
    };
    let params = AtomicParams::UpdateVenueKey(UpdateVenueKeyParams {
        venue_cid: venue_cid.to_string(),
        new_quote_public_key_spki_hex: spki_hex.to_string(),
    });
    submit(client, params, &expectation, flags).await
}

/// Archives the venue `venue_cid`.
pub async fn retire_venue(
    client: &mut AtomicProviderClient,
    config: &BaseConfig,
    venue_cid: &str,
    flags: Flags,
) -> Result<String> {
    let expectation = OperationExpectation::RetireVenue {
        lp_party: config.party_id.clone(),
        venue_cid: venue_cid.to_string(),
    };
    let params = AtomicParams::RetireVenue(RetireVenueParams {
        venue_cid: venue_cid.to_string(),
    });
    submit(client, params, &expectation, flags).await
}

/// Cancels the tickets `ticket_cids`.
pub async fn cancel_tickets(
    client: &mut AtomicProviderClient,
    config: &BaseConfig,
    ticket_cids: Vec<String>,
    flags: Flags,
) -> Result<String> {
    let expectation = OperationExpectation::CancelTickets {
        lp_party: config.party_id.clone(),
        ticket_count: ticket_cids.len(),
    };
    let params = AtomicParams::CancelTickets(CancelTicketsParams { ticket_cids });
    submit(client, params, &expectation, flags).await
}

/// What the RFQ V2 start does after the pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Quote,
    /// The party retires: its venues and tickets are gone and nothing is quoted.
    WoundDown,
}

/// The key every venue should carry: the one the signer signs quotes with.
pub fn target_key(keys: &RemoteKeys) -> Option<&str> {
    keys.quote_signing_spki_hex()
}

/// What the pass does in the signer's party state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Plan {
    Align,
    WindDown,
    Retired,
}

fn plan(party_state: PartyState) -> Plan {
    match party_state {
        PartyState::Retired => Plan::Retired,
        PartyState::Retiring => Plan::WindDown,
        _ => Plan::Align,
    }
}

/// Remote mode's pass before RFQ V2 starts, from the signer's keys and state.
pub async fn start_pass(config: &BaseConfig, keys: &RemoteKeys) -> Result<Outcome> {
    let flags = Flags::default();
    match plan(keys.party_state) {
        Plan::Retired => Err(anyhow!("the party is retired")),
        Plan::WindDown => {
            let mut client = crate::atomic_swap::create_atomic_client(config).await?;
            wind_down(&mut client, config, flags).await?;
            Ok(Outcome::WoundDown)
        }
        Plan::Align => {
            let key = target_key(keys).ok_or_else(|| anyhow!("the operational signer has no quote key"))?;
            let mut client = crate::atomic_swap::create_atomic_client(config).await?;
            align(&mut client, config, key, flags).await?;
            Ok(Outcome::Quote)
        }
    }
}

async fn wind_down(client: &mut AtomicProviderClient, config: &BaseConfig, flags: Flags) -> Result<()> {
    let tickets = atomic_list_live_tickets(client, &config.party_id).await?;
    if !tickets.is_empty() {
        let count = tickets.len();
        let update = cancel_tickets(client, config, tickets, flags).await?;
        info!("RFQ V2: the party is retiring: {count} ticket(s) cancelled (update {update})");
    }
    for venue in atomic_find_venues(client, &config.party_id).await? {
        let update = retire_venue(client, config, &venue.contract_id, flags).await?;
        info!("RFQ V2: the party is retiring: venue {} retired (update {update})", venue.pair_name);
    }
    Ok(())
}

async fn align(client: &mut AtomicProviderClient, config: &BaseConfig, key: &str, flags: Flags) -> Result<()> {
    let venues = atomic_find_venues(client, &config.party_id).await?;
    for market in v2_markets(config) {
        let id = market.market_id.as_str();
        let done = match venues.iter().find(|v| v.pair_name == id) {
            Some(v) if v.quote_public_key.eq_ignore_ascii_case(key) => continue,
            Some(v) => update_venue_key(client, config, &v.contract_id, key, flags)
                .await
                .map(|update| format!("venue moved to the signer's quote key (update {update})")),
            None => create_venue(client, config, id, key, flags)
                .await
                .map(|update| format!("venue created under the signer's quote key (update {update})")),
        };
        match done {
            Ok(done) => info!("RFQ V2: {id}: {done}"),
            Err(e) => warn!("RFQ V2: {id}: venue upkeep failed: {e:#}"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_party_state_decides_the_pass() {
        assert_eq!(plan(PartyState::Retiring), Plan::WindDown);
        assert_eq!(plan(PartyState::Retired), Plan::Retired);
        use PartyState as S;
        for state in [S::Active, S::RotatingQuote, S::RotatingOp, S::RotatingRoot, S::Provisioning] {
            assert_eq!(plan(state), Plan::Align, "{state:?}");
        }
    }

    #[test]
    fn venues_follow_the_pending_quote_key_only_while_it_rotates_in() {
        let mut keys = agent_logic::signer::RemoteKeys {
            op_p384: [0; message_signing::P384_SPKI_LEN],
            op_mldsa65: [0; message_signing::ML_DSA_65_SPKI_LEN],
            op_pending: None,
            root_pending: None,
            quote_spki_hex: Some("30aa".into()),
            quote_spki_pending_hex: None,
            op_cert: None,
            root_links: Vec::new(),
            dnd_serial: 1,
            ptp_serial: 1,
            party_state: PartyState::Active,
            ceremony_order: None,
            thresholds: Default::default(),
            hosting: signing_gate::record::Hosting { hosts: Vec::new(), confirmation_threshold: 1 },
        };
        assert_eq!(target_key(&keys), Some("30aa"));
        keys.quote_spki_pending_hex = Some("30bb".into());
        assert_eq!(target_key(&keys), Some("30aa"), "a pending key outside its rotation is not used");
        keys.party_state = PartyState::RotatingQuote;
        assert_eq!(target_key(&keys), Some("30bb"));
        keys.quote_spki_hex = None;
        keys.quote_spki_pending_hex = None;
        assert_eq!(target_key(&keys), None);
    }
}
