//! Circle's xReserve API through the rpc relay: deposit attestations, withdrawals and the
//! withdrawal fee quote. Used for status and fees only — never as a source of addresses.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use alloy_primitives::B256;
use anyhow::{Result, anyhow, ensure};
use orderbook_proto::orderbook::XReserveAttestation;
use rust_decimal::Decimal;

use super::chain::CANTON_DOMAIN;
use super::ethaddr::parse_eth_address;
use super::relay::{RelayApi, circle_error};

/// Decimals of USDC.
const USDC_DECIMALS: u32 = 6;
/// Largest withdrawal fee quote accepted (USDC).
const MAX_FEE: Decimal = Decimal::from_parts(50, 0, 0, false, 0);
/// Length of the longest Circle withdrawal id asked about.
const MAX_WITHDRAWAL_ID: usize = 64;

#[derive(Debug, Clone)]
pub struct Attestation {
    pub payload: String,
    pub message_hash: String,
}

fn tx_hash_of(tx_hash: &str) -> Result<B256> {
    tx_hash
        .trim()
        .parse()
        .map_err(|_| anyhow!("{tx_hash} is not a transaction hash"))
}

/// An answer for `network` only: the rpc names the network it serves.
fn same_network(served: &str, network: &str) -> Result<()> {
    ensure!(
        served == network,
        "the rpc answers Circle requests for {}, not {network}",
        if served.is_empty() { "another network" } else { served }
    );
    Ok(())
}

async fn all_attestations(
    api: &dyn RelayApi,
    network: &str,
    tx_hash: &str,
) -> Result<Vec<XReserveAttestation>> {
    let answer = api
        .attestations(tx_hash_of(tx_hash)?)
        .await
        .map_err(|s| circle_error("xReserve API attestations", &s))?;
    same_network(&answer.network, network)?;
    Ok(answer.attestations)
}

/// Circle's attestations for a deposit tx; empty while Ethereum finality is pending.
pub(crate) async fn attestations_by_tx(
    api: &dyn RelayApi,
    network: &str,
    tx_hash: &str,
) -> Result<Vec<Attestation>> {
    Ok(canton_bound(all_attestations(api, network, tx_hash).await?))
}

/// Whether Circle has confirmed (attested) anything in deposit tx `tx_hash`.
/// Only an empty list says no: a failed read is an error, never "not confirmed".
pub(crate) async fn tx_attested(api: &dyn RelayApi, network: &str, tx_hash: &str) -> Result<bool> {
    Ok(!all_attestations(api, network, tx_hash).await?.is_empty())
}

/// The Canton-bound attestations of a relayed list.
fn canton_bound(list: Vec<XReserveAttestation>) -> Vec<Attestation> {
    list.into_iter()
        .filter(|a| {
            a.remote_domain == Some(CANTON_DOMAIN)
                && !a.payload.is_empty()
                && !a.message_hash.is_empty()
        })
        .map(|a| Attestation {
            payload: a.payload,
            message_hash: a.message_hash,
        })
        .collect()
}

/// Circle's view of a withdrawal by Circle withdrawal id (unknown -> None).
#[derive(Debug, Clone)]
pub struct Withdrawal {
    pub status: String,
    pub transfer_spec_hashes: Vec<String>,
}

/// Whether `id` has the form of a Circle withdrawal id: letters, digits and `-`.
fn is_withdrawal_id(id: &str) -> bool {
    (1..=MAX_WITHDRAWAL_ID).contains(&id.len())
        && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// None for an id Circle does not know, also one that is not of a withdrawal id's form.
pub(crate) async fn withdrawal(
    api: &dyn RelayApi,
    network: &str,
    id: &str,
) -> Result<Option<Withdrawal>> {
    let id = id.trim();
    if !is_withdrawal_id(id) {
        return Ok(None);
    }
    let answer = api
        .withdrawal(id)
        .await
        .map_err(|s| circle_error("xReserve API withdrawal", &s))?;
    same_network(&answer.network, network)?;
    Ok(answer.found.then_some(Withdrawal {
        status: answer.status,
        transfer_spec_hashes: answer.transfer_spec_hashes,
    }))
}

/// Circle's withdrawal fee for a Canton -> Ethereum burn of this agent's party. `fee_included`:
/// `amount` is the gross burn (fee taken out of it) instead of the net.
pub(crate) async fn quote_withdrawal_fee(
    api: &dyn RelayApi,
    network: &str,
    recipient: &str,
    amount: Decimal,
    fee_included: bool,
) -> Result<Decimal> {
    let recipient = parse_eth_address(recipient)?;
    let answer = api
        .quote_fee(recipient, amount.normalize().to_string(), fee_included)
        .await
        .map_err(|s| circle_error("xReserve API prepare-withdrawal", &s))?;
    same_network(&answer.network, network)?;
    let fee = fee_of(&answer.fee)?;
    ensure!(
        fee < amount && fee <= MAX_FEE,
        "Circle's fee quote {fee} USDC is out of range for {} USDC",
        amount.normalize()
    );
    Ok(fee)
}

/// A relayed USDC fee: a plain non-negative decimal of at most 6 places.
fn fee_of(text: &str) -> Result<Decimal> {
    let fee = Decimal::from_str_exact(text.trim())
        .map_err(|_| anyhow!("the rpc sent a fee that is not a number"))?;
    ensure!(
        !fee.is_sign_negative() && fee.scale() <= USDC_DECIMALS,
        "the rpc sent a fee out of range"
    );
    Ok(fee.normalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(domain: Option<u32>, payload: &str, hash: &str) -> XReserveAttestation {
        XReserveAttestation {
            remote_domain: domain,
            payload: payload.into(),
            message_hash: hash.into(),
        }
    }

    #[test]
    fn attestations_keep_canton_entries_only() {
        let list = canton_bound(vec![
            entry(Some(10001), "0x01", "0xaa"),
            entry(Some(7), "0x02", "0xbb"),
            entry(Some(10001), "0x03", ""),
            entry(None, "0x04", "0xcc"),
        ]);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].payload, "0x01");
        assert_eq!(list[0].message_hash, "0xaa");
    }

    #[test]
    fn fees_are_plain_usdc_amounts() {
        assert_eq!(fee_of("2.0035").unwrap(), Decimal::new(20035, 4));
        assert_eq!(fee_of(" 2.000000 ").unwrap(), Decimal::TWO);
        assert_eq!(fee_of("0").unwrap(), Decimal::ZERO);
        for bad in ["", "x", "-1", "1e3", "0.0000001", "NaN"] {
            assert!(fee_of(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn a_transaction_hash_is_checked_before_asking() {
        assert!(tx_hash_of(&format!("0x{}", "ab".repeat(32))).is_ok());
        assert!(tx_hash_of("0x1234").is_err());
        assert!(tx_hash_of("../v1/info").is_err());
    }
}
