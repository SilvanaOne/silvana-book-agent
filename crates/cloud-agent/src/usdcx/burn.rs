//! Withdrawals: burn USDCx on Canton for a release of USDC on Ethereum.
//!
//! A burn is never started while an earlier withdrawal of the party may still
//! commit, and a withdrawal is retried only under its own request id: every
//! signature is recorded in the burn log before it is made, and an unclear
//! outcome is settled from the ledger (the attestation by request id, the
//! transaction by command id, or an input holding still unspent once no burn
//! could commit any more) before the command ends.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::str::FromStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use agent_logic::clock;
use anyhow::{Result, anyhow, bail, ensure};
use orderbook_proto::ledger::{
    PrepareTransactionRequest, TransactionOperation, UsdcxBurnParams, UsdcxReclaimHoldingParams,
    prepare_transaction_request::Params,
};
use rust_decimal::Decimal;
use tx_verifier::OperationExpectation;
use tx_verifier::usdcx::{burn_command_id, reclaim_command_id};

use alloy_primitives::{B256, U256};

use super::acs::{self, WithdrawalSeen};
use super::chain::EthNetwork;
use super::eth::{EthChain, Release};
use super::progress::{self, Progress};
use super::state::{BURNS_FILE, BurnEntry, BurnLog, BurnStatus, LogLock, Payout, Signature};
use super::relay::is_rate_limited;
use super::{Ctx, circle, ethaddr, in_doubt, pending};
use crate::ledger_client::{PreSignContext, SubmitOptions};

/// After this long without the burn on the ledger, no signature for it can
/// still commit (the server applies a shorter window of its own).
const BURN_WINDOW_MINUTES: i64 = 15;
const SETTLE_POLL: Duration = Duration::from_secs(15);
const OUTCOME_POLL: Duration = Duration::from_secs(20);
/// How often an unchanged state is printed once the USDC has arrived.
const PAID_HEARTBEAT: Duration = Duration::from_secs(5 * 60);
/// What Digital Asset's confirmation usually takes after the burn (MainNet).
const CONFIRMATION_USUALLY: &str = "about 20 minutes";
const FEE_QUOTE_TIMEOUT: Duration = Duration::from_secs(40);

pub(crate) struct BurnArgs {
    pub amount: String,
    pub to: String,
    pub request_id: Option<String>,
    pub fee_on_top: bool,
    pub timeout: Duration,
}

/// A positive USDC amount with at most 6 decimals, normalized.
pub(crate) fn parse_amount(raw: &str) -> Result<Decimal> {
    let d = Decimal::from_str(raw.trim())
        .map_err(|e| anyhow!("amount {raw:?} is not a decimal: {e}"))?
        .normalize();
    ensure!(d > Decimal::ZERO, "amount must be positive");
    ensure!(
        d.scale() <= 6,
        "amount {raw} has more than 6 decimals (USDC has 6)"
    );
    Ok(d)
}

/// The destination as `0x` + 40 lowercase hex (EIP-55 checked when mixed case).
fn parse_destination(raw: &str) -> Result<String> {
    let address = ethaddr::parse_eth_address(raw.trim())?;
    let lower = ethaddr::lower(address);
    ensure!(
        lower != "0x0000000000000000000000000000000000000000",
        "the destination must not be the zero address"
    );
    Ok(lower)
}

/// A request id given on the command line: a UUID v4, lowercase.
fn parse_request_id(raw: &str) -> Result<String> {
    let id = uuid::Uuid::parse_str(raw.trim()).map_err(|e| anyhow!("--request-id {raw:?}: {e}"))?;
    ensure!(
        id.get_version_num() == 4,
        "--request-id {raw} is not a UUID v4"
    );
    Ok(id.hyphenated().to_string())
}

/// The `key=value` tokens that follow `marker` in an error text.
pub(crate) fn marker_fields(text: &str, marker: &str) -> Option<Vec<(String, String)>> {
    let (_, rest) = text.split_once(marker)?;
    let fields = rest
        .split_whitespace()
        .map_while(|token| {
            let (key, value) = token.split_once('=')?;
            let value = value
                .trim_end_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'));
            Some((key.to_string(), value.to_string()))
        })
        .collect();
    Some(fields)
}

pub(crate) fn field(fields: &[(String, String)], key: &str) -> Option<String> {
    fields
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.clone())
        .filter(|v| !v.is_empty() && v != "-")
}

/// What the ledger says about one withdrawal.
#[derive(Clone, Debug)]
pub enum Settled {
    Committed(WithdrawalSeen),
    /// None of its signatures committed or ever can.
    NotCommitted(String),
    /// It may still commit.
    Unsettled(String),
}

/// Settles a signed withdrawal from the ledger.
pub(crate) async fn settle(ctx: &mut Ctx, entry: &BurnEntry) -> Result<Settled> {
    let request_id = entry.request_id.as_str();
    let mut reader = ctx.reader();
    if let Some(w) = reader
        .withdraw_attestations()
        .await?
        .into_iter()
        .find(|w| w.request_id == request_id)
    {
        return Ok(Settled::Committed(WithdrawalSeen {
            attestation_cid: Some(w.cid),
            ..Default::default()
        }));
    }
    if let Some(w) = reader
        .accepted_withdrawals()
        .await?
        .into_iter()
        .find(|w| w.request_id == request_id)
    {
        return Ok(Settled::Committed(WithdrawalSeen {
            accepted: Some((w.cid, w.detail)),
            ..Default::default()
        }));
    }
    if let Some(w) = reader
        .revoked_withdrawals()
        .await?
        .into_iter()
        .find(|w| w.request_id == request_id)
    {
        return Ok(Settled::Committed(WithdrawalSeen {
            revoked: Some((w.cid, w.detail)),
            ..Default::default()
        }));
    }
    // DA may already have archived its outcome: the transactions since the
    // first signature.
    let scan = acs::scan(
        &mut ctx.client,
        entry.ledger_offset,
        &acs::withdraw_filters(),
    )
    .await;
    let complete = match &scan {
        Ok(s) => {
            let seen = acs::find_withdrawal(
                &s.transactions,
                ctx.net,
                &ctx.party,
                request_id,
                &entry.command_ids,
            );
            if seen.committed() {
                return Ok(Settled::Committed(seen));
            }
            s.complete
        }
        Err(_) => false,
    };
    let window_secs = BURN_WINDOW_MINUTES.saturating_mul(60);
    let since_secs = clock::signed_secs_since(clock::now_utc(), entry.last_signed_at);
    if since_secs <= window_secs {
        return Ok(Settled::Unsettled(format!(
            "signed {since_secs}s ago and not on the ledger yet",
        )));
    }
    if complete {
        return Ok(Settled::NotCommitted(format!(
            "no transaction with command id {} since offset {}",
            entry.command_ids.join(", "),
            entry.ledger_offset
        )));
    }
    // Every signature spent the shared holdings: one still active means none committed.
    let holdings = ctx.reader().holdings().await?;
    if let Some(h) = entry
        .shared_holdings
        .iter()
        .find(|h| holdings.iter().any(|a| &a.cid == *h))
    {
        return Ok(Settled::NotCommitted(format!(
            "its input holding {h} is still unspent"
        )));
    }
    Ok(Settled::Unsettled(match scan {
        Err(e) => format!("the ledger could not be scanned: {e:#}"),
        Ok(_) => "the ledger scan was incomplete".to_string(),
    }))
}

/// Records what the ledger said about a withdrawal in the log.
pub(crate) fn apply(log: &mut BurnLog, request_id: &str, settled: &Settled) {
    let Some(entry) = log.get_mut(request_id) else {
        return;
    };
    match settled {
        Settled::Committed(seen) => {
            if !entry.status.is_committed() {
                entry.status = BurnStatus::Committed;
            }
            if seen.burn_update.is_some() {
                entry.update_id.clone_from(&seen.burn_update);
            }
            if seen.attestation_cid.is_some() {
                entry.attestation_cid.clone_from(&seen.attestation_cid);
            }
            if let Some((_, trace)) = &seen.accepted {
                entry.status = BurnStatus::Accepted;
                entry.detail.clone_from(trace);
            }
            if let Some((cid, reason)) = &seen.revoked {
                if entry.status != BurnStatus::Reclaimed {
                    entry.status = BurnStatus::Revoked;
                }
                entry.detail.clone_from(reason);
                entry.revoked_cid = Some(cid.clone());
                // Circle pays no cancelled withdrawal: a payout matched to it was another's.
                if entry.payout.as_ref().is_some_and(|p| !p.confirmed) {
                    entry.payout = None;
                }
            }
        }
        Settled::NotCommitted(why) => {
            entry.status = BurnStatus::Failed;
            entry.detail = Some(why.clone());
        }
        Settled::Unsettled(_) => {}
    }
}

/// How a submission ended, as far as the command can tell.
enum Submitted {
    Committed {
        update_id: Option<String>,
        attestation_cid: Option<String>,
    },
    /// Definitively rejected after signing: this signature did not commit.
    Rejected(String),
    /// It may have committed.
    Unknown(String),
    /// Nothing was signed.
    NotSigned(anyhow::Error),
}

fn classify(
    result: Result<orderbook_proto::ledger::ExecuteTransactionResponse>,
    signed: bool,
) -> Submitted {
    match result {
        Ok(r) if r.success => Submitted::Committed {
            update_id: Some(r.update_id).filter(|u| !u.is_empty()),
            attestation_cid: r.contract_id.filter(|c| !c.is_empty()),
        },
        Ok(r) => {
            let msg = r
                .error_message
                .unwrap_or_else(|| "not executed".to_string());
            if signed {
                Submitted::Unknown(msg)
            } else {
                Submitted::NotSigned(anyhow!(msg))
            }
        }
        Err(e) => {
            let text = format!("{e:#}");
            // The agent's own refusal before signing: no marker its text quotes counts.
            if crate::ledger_client::is_presign_refusal(&e) {
                return if signed { Submitted::Rejected(text) } else { Submitted::NotSigned(e) };
            }
            if let Some(fields) = marker_fields(&text, "USDCX_BURN_COMMITTED") {
                return Submitted::Committed {
                    update_id: field(&fields, "update_id"),
                    attestation_cid: field(&fields, "attestation_cid"),
                };
            }
            if !signed {
                return Submitted::NotSigned(e);
            }
            // An earlier execute that may still commit, or the server's own
            // unknown outcome, decides first.
            if crate::ledger_client::is_ambiguous_execute_error(&e) || text.contains("USDCX_OUTCOME_UNKNOWN") {
                return Submitted::Unknown(text);
            }
            // The server refused before submitting this signature (its reason
            // may quote another request's open burn).
            if text.contains("USDCX_NOT_SUBMITTED") {
                return Submitted::Rejected(text);
            }
            if !in_doubt(&e) && text.contains("Transaction failed:") {
                Submitted::Rejected(text)
            } else {
                Submitted::Unknown(text)
            }
        }
    }
}

/// `usdcx burn`.
pub(crate) async fn burn(ctx: &mut Ctx, args: BurnArgs) -> Result<()> {
    let amount = parse_amount(&args.amount)?;
    let to = parse_destination(&args.to)?;
    let request_id = match args.request_id.as_deref() {
        Some(raw) => parse_request_id(raw)?,
        None => clock::uuid_v4()?.to_string(),
    };
    agent_logic::out!(
        "=== USDCx withdrawal: Canton -> {} ({}) ===",
        ctx.eth.eth_chain_name,
        ctx.net.name
    );
    agent_logic::out!("  Request id:   {request_id}");
    agent_logic::out!(
        "                (if this run is interrupted, continue with `usdcx burn --request-id {request_id} …` or `usdcx track`)"
    );

    let lock = LogLock::acquire(&ctx.dir, BURNS_FILE).await?;
    let mut log = BurnLog::load(&ctx.dir)?;

    // Every other withdrawal must be settled before a new burn.
    let others: Vec<BurnEntry> = log
        .unsettled()
        .filter(|b| b.request_id != request_id)
        .cloned()
        .collect();
    for other in others {
        let settled = settle(ctx, &other).await?;
        apply(&mut log, &other.request_id, &settled);
        log.save(&ctx.dir)?;
        if let Settled::Unsettled(why) = settled {
            if let Some(code) = other.command_code() {
                return Err(pending(format!(
                    "withdrawal {} of direct command {code} may still commit ({why}). The agent \
                     settles it and `usdcx track` follows it; do not start another withdrawal",
                    other.request_id
                )));
            }
            return Err(pending(format!(
                "withdrawal {} may still commit ({why}). Finish it with `usdcx burn --request-id {} \
                 --amount {} --to {}` or `usdcx track`; do not start another withdrawal",
                other.request_id, other.request_id, other.amount, other.destination
            )));
        }
    }

    // A known request id is continued, never repeated with other terms.
    let mut inputs: Vec<String> = Vec::new();
    if let Some(entry) = log.get(&request_id).cloned() {
        ensure_not_directed(&entry)?;
        if entry.status.is_committed() {
            agent_logic::out!("✓ Withdrawal {request_id} has already burned");
            drop(lock);
            return wait_outcome(ctx, &request_id, args.timeout).await;
        }
        if entry.status == BurnStatus::Signed {
            let settled = settle(ctx, &entry).await?;
            apply(&mut log, &request_id, &settled);
            log.save(&ctx.dir)?;
            match settled {
                Settled::Committed(_) => {
                    agent_logic::out!("✓ The burn of withdrawal {request_id} committed");
                    drop(lock);
                    return wait_outcome(ctx, &request_id, args.timeout).await;
                }
                Settled::Unsettled(why) => {
                    return Err(pending(format!(
                        "the earlier burn of withdrawal {request_id} may still commit ({why}); \
                         run this command again later"
                    )));
                }
                Settled::NotCommitted(why) => {
                    agent_logic::out!("  The earlier signature did not commit ({why}); retrying");
                }
            }
        }
        inputs.clone_from(&entry.shared_holdings);
    }

    let eth = ctx.eth;

    let agreement = ctx.reader().require_agreement(eth).await?;

    // Circle's fee is taken from the burned amount on release. A retry keeps
    // the burn amount and destination of its first signature.
    let quote = fee_quote(ctx, &to, amount, args.fee_on_top).await;
    let recorded = log
        .get(&request_id)
        .map(|e| parse_amount(&e.amount).map(|a| (a, e.destination.clone())))
        .transpose()?;
    let (burn_amount, fee) = match recorded {
        Some((recorded, destination)) => {
            ensure!(
                destination == to,
                "withdrawal {request_id} was signed for destination {destination}; a request id is \
                 never reused for other terms"
            );
            ensure!(
                recorded == amount || (args.fee_on_top && amount < recorded),
                "withdrawal {request_id} was signed for {recorded} USDCx; a request id is never \
                 reused for other terms"
            );
            agent_logic::out!("  Continuing withdrawal {request_id} with its first terms");
            (recorded, quote.ok())
        }
        None => match (&quote, args.fee_on_top) {
            (Ok(fee), true) => (
                amount
                    .checked_add(*fee)
                    .ok_or_else(|| anyhow!("amount overflow"))?,
                Some(*fee),
            ),
            (Ok(fee), false) => (amount, Some(*fee)),
            (Err(e), true) => {
                bail!("--fee-on-top needs Circle's fee quote, which is unavailable: {e:#}")
            }
            (Err(_), false) => (amount, None),
        },
    };
    ensure!(
        burn_amount >= agreement.min_burn_value,
        "burn amount {burn_amount} is below the bridge minimum {} USDCx",
        agreement.min_burn_value
    );
    if let Some(fee) = fee {
        ensure!(
            burn_amount > fee,
            "burn amount {burn_amount} does not cover Circle's fee (~{fee} USDC)"
        );
    }
    let holdings = ctx.reader().holdings().await?;
    let unlocked = holdings
        .iter()
        .filter(|h| !h.locked)
        .try_fold(Decimal::ZERO, |sum, h| sum.checked_add(h.amount))
        .ok_or_else(|| anyhow!("balance overflow"))?;
    ensure!(
        unlocked >= burn_amount,
        "{} holds {unlocked} unlocked USDCx; the burn needs {burn_amount}",
        ctx.party
    );

    let burn_text = burn_amount.normalize().to_string();
    agent_logic::out!("  From:         {}", ctx.party);
    agent_logic::out!("  Burn:         {burn_text} USDCx (of {unlocked} unlocked)");
    agent_logic::out!("  Destination:  {to} on {}", ctx.eth.eth_chain_name);
    match fee {
        Some(fee) => {
            let receive = burn_amount.checked_sub(fee).unwrap_or(Decimal::ZERO);
            agent_logic::out!("  Circle fee:   {fee} USDC (quote)");
            agent_logic::out!("  You receive:  ~{receive} USDC, released automatically by Circle");
        }
        None => agent_logic::out!(
            "  Circle fee:   quote unavailable; Circle deducts its fee from the release"
        ),
    }
    ctx.confirm(
        true,
        "Burn USDCx (irreversible)",
        &format!("{burn_text} USDCx to {to}, request {request_id}"),
    )
    .await?;

    // Where Circle's payout is looked for later, and what it should be.
    let eth_block = latest_eth_block(ctx).await;
    let expected = fee
        .and_then(|fee| burn_amount.checked_sub(fee))
        .map(|x| x.normalize().to_string());

    // Submit: one attempt; every signature is recorded before it is made.
    let ledger_offset = ctx.client.get_ledger_end().await?;
    let command_id = burn_command_id(&request_id);
    let expectation = OperationExpectation::UsdcxBurn {
        party: ctx.party.clone(),
        network: ctx.net.name.to_string(),
        amount: burn_text.clone(),
        destination_recipient: to.clone(),
        request_id: request_id.clone(),
        command_id: command_id.clone(),
    };
    let request = PrepareTransactionRequest {
        operation: TransactionOperation::UsdcxBurn as i32,
        params: Some(Params::UsdcxBurn(UsdcxBurnParams {
            amount: burn_text.clone(),
            destination_recipient: to.clone(),
            request_id: request_id.clone(),
            input_holding_cids: inputs,
            max_input_holdings: None,
        })),
        request_signature: None,
        controller_command: None,
    };
    let dir = ctx.dir.clone();
    let mut signed = false;
    let result = {
        let mut record = |pc: &PreSignContext<'_>| -> Result<()> {
            let mut next = BurnLog::load(&dir)?;
            next.record_signature(&Signature {
                request_id: &request_id,
                amount: &burn_text,
                destination: &to,
                holdings: &pc.verification.burn_holding_cids,
                command_id: pc.command_id,
                ledger_offset,
                at: clock::now_utc(),
                eth_block,
                expected_usdc: expected.as_deref(),
                control_command_id: None,
            })?;
            next.save(&dir)?;
            signed = true;
            Ok(())
        };
        let opts = SubmitOptions {
            max_retries: 1,
            pre_sign: Some(&mut record),
        };
        ctx.client
            .submit_transaction_guarded(
                request,
                &expectation,
                ctx.verbose,
                ctx.dry_run,
                false,
                opts,
            )
            .await
    };
    if ctx.dry_run {
        return result.map(|_| agent_logic::out!("(dry run — nothing was signed or submitted)"));
    }
    let mut log = BurnLog::load(&ctx.dir)?;
    match classify(result, signed) {
        Submitted::NotSigned(e) => {
            if format!("{e:#}").contains("USDCX_BURN_PENDING") {
                agent_logic::out!(
                    "  An earlier burn of this party may still commit (the request named below): \
                     retry later — do not start another withdrawal meanwhile"
                );
            }
            return Err(e.context(format!("nothing was signed for withdrawal {request_id}")));
        }
        Submitted::Committed {
            update_id,
            attestation_cid,
        } => {
            let seen = WithdrawalSeen {
                burn_update: update_id.clone(),
                attestation_cid,
                ..Default::default()
            };
            if log.get(&request_id).is_some() {
                apply(&mut log, &request_id, &Settled::Committed(seen));
                log.save(&ctx.dir)?;
            }
            agent_logic::out!(
                "✓ Burned {burn_text} USDCx on Canton (Canton update {})",
                update_id.as_deref().unwrap_or("-")
            );
        }
        Submitted::Rejected(why) => {
            apply(&mut log, &request_id, &Settled::NotCommitted(why.clone()));
            log.save(&ctx.dir)?;
            bail!("the burn was rejected; nothing was burned: {why}");
        }
        Submitted::Unknown(why) => {
            agent_logic::out!("⚠ The burn's outcome is unknown ({why}); checking the ledger");
            settle_until_known(ctx, &request_id).await?;
        }
    }
    drop(lock);
    wait_outcome(ctx, &request_id, args.timeout).await
}

/// Settles one withdrawal, polling until its outcome is known or no
/// signature could still commit. Ends with a pending error when neither.
async fn settle_until_known(ctx: &mut Ctx, request_id: &str) -> Result<()> {
    let window_secs = BURN_WINDOW_MINUTES.saturating_add(1).saturating_mul(60);
    loop {
        let mut log = BurnLog::load(&ctx.dir)?;
        let entry = log
            .get(request_id)
            .cloned()
            .ok_or_else(|| anyhow!("withdrawal {request_id} is not in the burn log"))?;
        let settled = settle(ctx, &entry).await?;
        apply(&mut log, request_id, &settled);
        log.save(&ctx.dir)?;
        match settled {
            Settled::Committed(_) => {
                agent_logic::out!("✓ The burn of withdrawal {request_id} committed");
                return Ok(());
            }
            Settled::NotCommitted(why) => bail!(
                "the burn of withdrawal {request_id} did not commit ({why}); nothing was burned. \
                 Retry with `usdcx burn --request-id {request_id} --amount {} --to {}`",
                entry.amount,
                entry.destination
            ),
            Settled::Unsettled(why) => {
                if clock::signed_secs_since(clock::now_utc(), entry.last_signed_at) > window_secs {
                    return Err(pending(format!(
                        "the outcome of withdrawal {request_id} is still unknown ({why}); \
                         continue with `usdcx track` — do not start another withdrawal"
                    )));
                }
                agent_logic::out!("  … {why}");
                tokio::time::sleep(SETTLE_POLL).await;
            }
        }
    }
}

/// What one look at the ledger says about a burned withdrawal.
pub(crate) enum Outcome {
    /// Digital Asset confirmed the payout.
    Confirmed(WithdrawalSeen),
    /// Digital Asset cancelled the withdrawal.
    Cancelled(WithdrawalSeen),
    /// Open on Canton: Digital Asset has not answered yet.
    Open,
    /// Not among the active contracts, and no answer in the ledger updates
    /// since the burn yet.
    Scanned,
    /// The ledger could not be read.
    ReadFailed(String),
}

/// Waits for Digital Asset's confirmation of a burned withdrawal. It says
/// what happens next, shows the wait's progress and Circle's payout on
/// Ethereum once it lands (for information: the confirmation ends the wait),
/// and finally what was received and the fee. A zero `timeout` (`track`
/// without `--wait`) looks once.
async fn wait_outcome(ctx: &mut Ctx, request_id: &str, timeout: Duration) -> Result<()> {
    let deadline = clock::deadline_after(timeout);
    let waiting = !timeout.is_zero();
    let mut progress = Progress::new(timeout);
    let mut eth = EthWatch::default();
    let mut seen_open = false;
    loop {
        let entry = BurnLog::load(&ctx.dir)?.get(request_id).cloned();
        match outcome(ctx, request_id, entry.as_ref()).await {
            Outcome::Confirmed(seen) => {
                let trace = seen.accepted.as_ref().and_then(|(_, trace)| trace.clone());
                // The answer is in: recording it is bookkeeping a later `track` redoes.
                if let Err(e) = record_outcome(ctx, request_id, seen).await {
                    tracing::warn!(
                        "withdrawal {request_id}: the confirmation could not be recorded: {e:#}"
                    );
                }
                finish_confirmed(ctx, request_id, &mut eth, trace.as_deref(), seen_open).await;
                return Ok(());
            }
            Outcome::Cancelled(seen) => {
                let (cid, reason) = seen.revoked.clone().unwrap_or_default();
                if let Err(e) = record_outcome(ctx, request_id, seen).await {
                    tracing::warn!(
                        "withdrawal {request_id}: the cancellation could not be recorded: {e:#}"
                    );
                }
                bail!(
                    "{}",
                    cancelled_text(request_id, entry.as_ref(), &cid, reason.as_deref())
                );
            }
            state => {
                if waiting
                    && !seen_open
                    && let Some(e) = &entry
                {
                    for line in next_lines(ctx.eth, e, timeout) {
                        agent_logic::out!("{line}");
                    }
                }
                seen_open = true;
                let paid = match &entry {
                    Some(e) => eth.payout(ctx, e).await,
                    None => None,
                };
                if paid.is_some() {
                    // Only the confirmation is left: a line every few minutes is enough.
                    progress.set_every(PAID_HEARTBEAT);
                }
                let text = state_text(&state, paid.is_some(), eth.note.as_deref(), waiting);
                if !waiting {
                    agent_logic::out!("  {text}");
                    return Err(pending(match state {
                        Outcome::ReadFailed(_) => format!(
                            "withdrawal {request_id}: its state could not be read — `usdcx track` \
                             tries again"
                        ),
                        _ => format!(
                            "withdrawal {request_id} is not confirmed by Digital Asset yet — \
                             `usdcx track --wait` waits for it"
                        ),
                    }));
                }
                progress.update(&text);
                if tokio::time::Instant::now() >= deadline {
                    for line in
                        timeout_lines(ctx.eth, request_id, entry.as_ref(), paid.as_ref(), timeout)
                    {
                        agent_logic::out!("{line}");
                    }
                    return Err(pending(format!(
                        "withdrawal {request_id} is not confirmed by Digital Asset yet"
                    )));
                }
            }
        }
        tokio::time::sleep(OUTCOME_POLL).await;
    }
}

/// Records Digital Asset's answer in the burn log.
pub(crate) async fn record_outcome(
    ctx: &Ctx,
    request_id: &str,
    seen: WithdrawalSeen,
) -> Result<()> {
    let _lock = LogLock::acquire(&ctx.dir, BURNS_FILE).await?;
    let mut log = BurnLog::load(&ctx.dir)?;
    apply(&mut log, request_id, &Settled::Committed(seen));
    log.save(&ctx.dir)
}

/// Digital Asset's answer for a withdrawal, from the ACS, else (DA may
/// archive it) from the transactions since its first signature. A read
/// that fails is a state of its own, so the wait goes on.
async fn outcome(ctx: &mut Ctx, request_id: &str, entry: Option<&BurnEntry>) -> Outcome {
    match look_up(ctx, request_id, entry).await {
        Ok(outcome) => outcome,
        Err(e) => Outcome::ReadFailed(progress::short_error(&e)),
    }
}

/// Digital Asset's answer for a withdrawal, from the ACS, else from the transactions since its
/// first signature.
pub(crate) async fn look_up(
    ctx: &mut Ctx,
    request_id: &str,
    entry: Option<&BurnEntry>,
) -> Result<Outcome> {
    let mut reader = ctx.reader();
    if let Some(w) = reader
        .accepted_withdrawals()
        .await?
        .into_iter()
        .find(|w| w.request_id == request_id)
    {
        return Ok(Outcome::Confirmed(WithdrawalSeen {
            accepted: Some((w.cid, w.detail)),
            ..Default::default()
        }));
    }
    if let Some(w) = reader
        .revoked_withdrawals()
        .await?
        .into_iter()
        .find(|w| w.request_id == request_id)
    {
        return Ok(Outcome::Cancelled(WithdrawalSeen {
            revoked: Some((w.cid, w.detail)),
            ..Default::default()
        }));
    }
    if reader
        .withdraw_attestations()
        .await?
        .iter()
        .any(|w| w.request_id == request_id)
    {
        return Ok(Outcome::Open);
    }
    let Some(entry) = entry else {
        return Ok(Outcome::Scanned);
    };
    let scan = acs::scan(
        &mut ctx.client,
        entry.ledger_offset,
        &acs::withdraw_filters(),
    )
    .await?;
    let seen = acs::find_withdrawal(
        &scan.transactions,
        ctx.net,
        &ctx.party,
        request_id,
        &entry.command_ids,
    );
    Ok(if seen.accepted.is_some() {
        Outcome::Confirmed(seen)
    } else if seen.revoked.is_some() {
        Outcome::Cancelled(seen)
    } else {
        Outcome::Scanned
    })
}

/// Why the amount of a confirmed withdrawal's payout is not known.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PayoutError {
    /// Ethereum or Circle could not be read; a later `track` tries again.
    Unreadable(String),
    /// Looked for and not found; it is not looked for again.
    NotFound(String),
}

/// Prints how a confirmed withdrawal ended: what was received, the fee and
/// the payout transaction, read from the payout Digital Asset's confirmation
/// names. Ethereum failing here never fails the command: the burn is done.
async fn finish_confirmed(
    ctx: &Ctx,
    request_id: &str,
    eth: &mut EthWatch,
    trace: Option<&str>,
    seen_open: bool,
) {
    let entry = BurnLog::load(&ctx.dir)
        .ok()
        .and_then(|log| log.get(request_id).cloned());
    let payout = match &entry {
        Some(e) => {
            let result = confirmed_payout(ctx, eth, e, trace).await;
            let kept = match &result {
                Ok(p) => save_payout(ctx, request_id, p).await.map(|_| ()),
                Err(PayoutError::NotFound(why)) => save_missing(ctx, request_id, why).await,
                Err(PayoutError::Unreadable(_)) => Ok(()),
            };
            if let Err(err) = kept {
                tracing::warn!(
                    "withdrawal {request_id}: the payout could not be recorded: {err:#}"
                );
            }
            result
        }
        None => Err(PayoutError::NotFound(
            "the withdrawal is not in this agent's burn log".to_string(),
        )),
    };
    // How long it took is known when this run saw the withdrawal still open.
    let after = entry.as_ref().filter(|_| seen_open).and_then(|e| {
        u64::try_from(clock::signed_secs_since(clock::now_utc(), e.last_signed_at))
            .ok()
            .map(Duration::from_secs)
    });
    for line in done_lines(
        ctx.eth,
        request_id,
        entry.as_ref(),
        trace,
        payout.as_ref(),
        after,
    ) {
        agent_logic::out!("{line}");
    }
}

/// The payout Digital Asset's confirmation names (`trace`): the releases to
/// the destination in that Ethereum transaction, or those a Circle
/// withdrawal id tags.
pub(crate) async fn confirmed_payout(
    ctx: &Ctx,
    eth: &mut EthWatch,
    entry: &BurnEntry,
    trace: Option<&str>,
) -> std::result::Result<Payout, PayoutError> {
    let limited = AtomicBool::new(false);
    let result = payout_named(ctx, eth, entry, trace, &limited).await;
    eth.limited |= limited.load(Ordering::Relaxed);
    result
}

/// [`confirmed_payout`]; `limited` is set when the rpc refused a read for the party's limit.
async fn payout_named(
    ctx: &Ctx,
    eth: &mut EthWatch,
    entry: &BurnEntry,
    trace: Option<&str>,
    limited: &AtomicBool,
) -> std::result::Result<Payout, PayoutError> {
    use PayoutError::{NotFound, Unreadable};
    let unreadable = |e: anyhow::Error| {
        if is_rate_limited(&e) {
            limited.store(true, Ordering::Relaxed);
        }
        Unreadable(progress::short_error(&e))
    };
    if let Some(p) = entry.payout.as_ref().filter(|p| p.confirmed) {
        return Ok(p.clone());
    }
    let trace = trace
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| NotFound("Digital Asset's confirmation names no payout".to_string()))?;
    let recipient = ethaddr::parse_eth_address(&entry.destination)
        .map_err(|e| NotFound(progress::short_error(&e)))?;
    let chain = eth.chain(ctx).await.map_err(unreadable)?;
    let releases: Vec<Release> = if ethaddr::is_bytes32_hex(trace) {
        let hash: B256 = trace
            .parse()
            .map_err(|_| NotFound(format!("{trace} is not a transaction hash")))?;
        let receipt = chain.receipt(hash).await.map_err(unreadable)?;
        let Some(block) = receipt.and_then(|r| r.block_number) else {
            return Err(Unreadable(
                "the Ethereum node does not show the payout transaction yet".to_string(),
            ));
        };
        let found: Vec<Release> = chain
            .find_releases(recipient, block)
            .await
            .map_err(unreadable)?
            .into_iter()
            .filter(|r| r.tx_hash == hash)
            .collect();
        if found.is_empty() {
            return Err(NotFound(format!(
                "Ethereum transaction {trace} pays nothing to {}",
                entry.destination
            )));
        }
        found
    } else {
        // A Circle withdrawal id: its transferSpecHashes tag the releases.
        let relay = ctx.relay();
        let read = circle::withdrawal(relay.as_ref(), ctx.eth.name, trace);
        let withdrawal = tokio::time::timeout(FEE_QUOTE_TIMEOUT, read)
            .await
            .map_err(|_| Unreadable("Circle did not answer in time".to_string()))?
            .map_err(unreadable)?
            .ok_or_else(|| NotFound(format!("Circle has no withdrawal with id {trace}")))?;
        let specs: Vec<String> = withdrawal
            .transfer_spec_hashes
            .iter()
            .map(|s| s.trim().to_ascii_lowercase())
            .collect();
        let head = chain.block_number().await.map_err(unreadable)?;
        let from = search_from(entry, head, clock::now_utc());
        let found: Vec<Release> = chain
            .find_releases(recipient, from)
            .await
            .map_err(unreadable)?
            .into_iter()
            .filter(|r| specs.contains(&r.owner_key()))
            .collect();
        if found.is_empty() {
            return Err(NotFound(format!(
                "no release to {} for Circle withdrawal {trace} since Ethereum block {from}",
                entry.destination
            )));
        }
        found
    };
    let refs: Vec<&Release> = releases.iter().collect();
    payout_of(&refs, true).ok_or_else(|| NotFound("the payout amount is out of range".to_string()))
}

/// Blocks of margin before the estimated block of a burn without a recorded one.
const SEARCH_MARGIN_BLOCKS: u64 = 25;
/// Seconds per Ethereum block (slots are 12 s; a missed slot only widens the search).
pub(super) const ETH_BLOCK_SECS: u64 = 12;
/// Longest wait for the Ethereum block read before a burn is signed.
const ETH_BLOCK_TIMEOUT: Duration = Duration::from_secs(15);
/// The fee assumed when Circle's quote is unknown (and the least one assumed).
const FALLBACK_FEE: Decimal = Decimal::TWO;

/// Where the payout of `entry` is looked for from: the block recorded before
/// its burn, else one estimated from when it was signed, with a margin.
fn search_from(entry: &BurnEntry, head: u64, now: time::OffsetDateTime) -> u64 {
    if let Some(block) = entry.eth_block {
        return block;
    }
    let secs = u64::try_from(clock::signed_secs_since(now, entry.last_signed_at)).unwrap_or(0);
    let blocks = secs
        .checked_div(ETH_BLOCK_SECS)
        .unwrap_or(0)
        .saturating_add(SEARCH_MARGIN_BLOCKS);
    head.saturating_sub(blocks)
}

/// The amounts a withdrawal's payout can have: at most what was burned, at
/// least the burn minus the larger of the quoted and the fallback fee, minus
/// 1 USDC of slack.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Window {
    burned: Decimal,
    low: Decimal,
    expected: Option<Decimal>,
}

impl Window {
    fn of(entry: &BurnEntry) -> Option<Self> {
        let burned = Decimal::from_str(entry.amount.trim()).ok()?;
        let expected = entry
            .expected_usdc
            .as_deref()
            .and_then(|x| Decimal::from_str(x.trim()).ok());
        let fee = expected
            .and_then(|x| burned.checked_sub(x))
            .unwrap_or(FALLBACK_FEE)
            .max(FALLBACK_FEE);
        let low = burned
            .checked_sub(fee)
            .and_then(|x| x.checked_sub(Decimal::ONE))
            .unwrap_or(Decimal::ZERO)
            .max(Decimal::ZERO);
        Some(Self {
            burned,
            low,
            expected,
        })
    }

    fn accepts(&self, amount: Decimal) -> bool {
        amount >= self.low && amount <= self.burned
    }
}

/// Ethereum as a withdrawal's wait sees it: for information only.
#[derive(Default)]
pub(crate) struct EthWatch {
    chain: Option<Box<dyn EthChain>>,
    /// The last connection attempt failed.
    unreachable: bool,
    /// The rpc refused a read for the party's limit.
    limited: bool,
    next_look: Option<tokio::time::Instant>,
    shown: bool,
    /// Why Ethereum could not be read at the last look.
    note: Option<String>,
}

impl EthWatch {
    /// The connection: made on first use, and again after a failed attempt.
    async fn chain(&mut self, ctx: &Ctx) -> Result<&dyn EthChain> {
        if self.chain.is_none() {
            let connected = super::deposit::chain(ctx).await;
            self.unreachable = connected.is_err();
            self.chain = Some(connected?);
        }
        self.chain
            .as_deref()
            .ok_or_else(|| anyhow!("Ethereum is not connected"))
    }

    /// Circle's payout of `entry`: the one already recorded, else looked for
    /// at most once a minute. It is shown once; a failed look is kept in
    /// `note` and never ends the wait.
    async fn payout(&mut self, ctx: &Ctx, entry: &BurnEntry) -> Option<Payout> {
        let found = match &entry.payout {
            Some(p) => Some(p.clone()),
            None => {
                let now = tokio::time::Instant::now();
                if self.next_look.is_some_and(|at| now < at) {
                    return None;
                }
                self.next_look = now.checked_add(progress::HEARTBEAT);
                match self.look(ctx, entry).await {
                    Ok(found) => {
                        self.note = None;
                        found
                    }
                    Err(e) => {
                        self.note = Some(format!(
                            "Ethereum: could not read ({})",
                            progress::short_error(&e)
                        ));
                        None
                    }
                }
            }
        };
        if let Some(p) = &found
            && !self.shown
        {
            self.shown = true;
            for line in paid_lines(ctx.eth, entry, p) {
                agent_logic::out!("{line}");
            }
        }
        found
    }

    /// Looks for the payout on Ethereum and keeps it in the burn log.
    async fn look(&mut self, ctx: &Ctx, entry: &BurnEntry) -> Result<Option<Payout>> {
        let recipient = ethaddr::parse_eth_address(&entry.destination)?;
        let Some(own) = Window::of(entry) else {
            return Ok(None);
        };
        let chain = self.chain(ctx).await?;
        let head = chain.block_number().await?;
        let from = search_from(entry, head, clock::now_utc());
        let releases = chain.find_releases(recipient, from).await?;
        let log = BurnLog::load(&ctx.dir)?;
        let held = held_by_others(&log, &entry.request_id);
        let rivals = rivals_of(&log, entry);
        let Some(payout) = pick_payout(&releases, &held, &own, &rivals) else {
            return Ok(None);
        };
        match save_payout(ctx, &entry.request_id, &payout).await {
            Ok(kept) => Ok(kept.then_some(payout)),
            Err(e) => {
                // Shown all the same; a later look records it.
                tracing::warn!(
                    "withdrawal {}: the payout could not be recorded: {e:#}",
                    entry.request_id
                );
                Ok(Some(payout))
            }
        }
    }
}

/// The releases other withdrawals of this agent hold (their
/// transferSpecHashes); a cancelled or failed withdrawal holds none.
fn held_by_others(log: &BurnLog, request_id: &str) -> Vec<String> {
    log.burns
        .iter()
        .filter(|b| b.request_id != request_id)
        .filter(|b| {
            !matches!(
                b.status,
                BurnStatus::Revoked | BurnStatus::Reclaimed | BurnStatus::Failed
            )
        })
        .filter_map(|b| b.payout.as_ref())
        .flat_map(|p| p.spec_hashes.iter().cloned())
        .collect()
}

/// The older open withdrawals of this agent to the same destination that have
/// no payout yet: they get a matching release first.
fn rivals_of(log: &BurnLog, entry: &BurnEntry) -> Vec<Window> {
    let mut older: Vec<&BurnEntry> = log
        .burns
        .iter()
        .filter(|b| b.request_id != entry.request_id && b.destination == entry.destination)
        .filter(|b| matches!(b.status, BurnStatus::Signed | BurnStatus::Committed))
        .filter(|b| b.payout.is_none() && b.first_signed_at < entry.first_signed_at)
        .collect();
    older.sort_by_key(|b| b.first_signed_at);
    older.into_iter().filter_map(Window::of).collect()
}

/// The payout of a withdrawal among `releases` (to its destination since its
/// burn, oldest first), one transaction each. A transaction another
/// withdrawal holds, or whose amount does not fit `own`, is never taken; the
/// older withdrawals (`rivals`) take theirs first; then the one paying exactly
/// the expected amount is preferred, else the oldest that fits.
fn pick_payout(
    releases: &[Release],
    held: &[String],
    own: &Window,
    rivals: &[Window],
) -> Option<Payout> {
    let mut txs: Vec<Vec<&Release>> = Vec::new();
    for r in releases.iter().filter(|r| !held.contains(&r.owner_key())) {
        match txs
            .iter_mut()
            .find(|group| group.first().is_some_and(|g| g.tx_hash == r.tx_hash))
        {
            Some(group) => group.push(r),
            None => txs.push(vec![r]),
        }
    }
    let mut candidates: Vec<(Payout, Decimal, bool)> = txs
        .iter()
        .filter_map(|group| payout_of(group, false))
        .filter_map(|p| {
            let amount = Decimal::from_str(&p.received).ok()?;
            Some((p, amount, false))
        })
        .collect();
    for rival in rivals {
        if let Some(slot) = candidates
            .iter_mut()
            .find(|(_, amount, taken)| !*taken && rival.accepts(*amount))
        {
            slot.2 = true;
        }
    }
    let free = |want: &dyn Fn(Decimal) -> bool| {
        candidates
            .iter()
            .position(|(_, amount, taken)| !*taken && own.accepts(*amount) && want(*amount))
    };
    let pick = own
        .expected
        .and_then(|x| free(&|amount| amount == x))
        .or_else(|| free(&|_| true))?;
    candidates.into_iter().nth(pick).map(|(p, _, _)| p)
}

/// Releases as one payout: their transactions (oldest first, once each),
/// the total and the spec hashes.
fn payout_of(releases: &[&Release], confirmed: bool) -> Option<Payout> {
    if releases.is_empty() {
        return None;
    }
    let mut total = U256::ZERO;
    let mut tx_hashes: Vec<String> = Vec::new();
    for r in releases {
        total = total.checked_add(r.value)?;
        let tx = r.tx_hash.to_string().to_ascii_lowercase();
        if !tx_hashes.contains(&tx) {
            tx_hashes.push(tx);
        }
    }
    let received = ethaddr::units_to_decimal(total).ok()?;
    Some(Payout {
        tx_hashes,
        received: received.normalize().to_string(),
        spec_hashes: releases.iter().map(|r| r.owner_key()).collect(),
        confirmed,
        block: releases.iter().map(|r| r.block_number).min(),
    })
}

/// Keeps `payout` in the withdrawal's entry. A payout the agent matched
/// never takes a release another withdrawal holds; one Digital Asset's
/// confirmation names does, and the other withdrawal's match is dropped.
/// Returns whether it was kept.
pub(crate) async fn save_payout(ctx: &Ctx, request_id: &str, payout: &Payout) -> Result<bool> {
    let _lock = LogLock::acquire(&ctx.dir, BURNS_FILE).await?;
    let mut log = BurnLog::load(&ctx.dir)?;
    let overlaps = |p: &Payout| p.spec_hashes.iter().any(|h| payout.spec_hashes.contains(h));
    for other in log.burns.iter_mut().filter(|b| b.request_id != request_id) {
        let Some(theirs) = &other.payout else {
            continue;
        };
        if overlaps(theirs) {
            if !payout.confirmed || theirs.confirmed {
                return Ok(false);
            }
            other.payout = None;
        }
    }
    let Some(entry) = log.get_mut(request_id) else {
        return Ok(false);
    };
    if entry.payout.as_ref().is_some_and(|p| p.confirmed) && !payout.confirmed {
        return Ok(false);
    }
    entry.payout = Some(payout.clone());
    entry.payout_missing = None;
    log.save(&ctx.dir)?;
    Ok(true)
}

/// Records that a confirmed withdrawal's payout was looked for and not
/// found, so `track` does not look again.
pub(crate) async fn save_missing(ctx: &Ctx, request_id: &str, why: &str) -> Result<()> {
    let _lock = LogLock::acquire(&ctx.dir, BURNS_FILE).await?;
    let mut log = BurnLog::load(&ctx.dir)?;
    if let Some(entry) = log.get_mut(request_id)
        && !entry.payout.as_ref().is_some_and(|p| p.confirmed)
    {
        entry.payout_missing = Some(why.to_string());
        log.save(&ctx.dir)?;
    }
    Ok(())
}

/// A paid withdrawal in one line: what was received, the fee and the payout
/// transaction; none until Digital Asset's confirmation names the payout.
pub(super) fn payout_summary(eth: &EthNetwork, entry: &BurnEntry) -> Option<String> {
    let p = entry.payout.as_ref().filter(|p| p.confirmed)?;
    let tx = p.tx_hashes.first()?;
    let fee = fee_of(&entry.amount, &p.received)
        .map(|f| format!(", fee {f} USDC"))
        .unwrap_or_default();
    Some(format!(
        "received {} USDC{fee}; Ethereum payout transaction {tx}: {}",
        p.received,
        progress::tx_link(eth, tx)
    ))
}

/// Digital Asset's reference for a payout, said plainly: on MainNet it is the
/// Ethereum payout transaction; else a Circle withdrawal id.
pub(super) fn payout_reference(eth: &EthNetwork, trace: Option<&str>) -> String {
    match trace.map(str::trim).filter(|t| !t.is_empty()) {
        Some(t) if ethaddr::is_bytes32_hex(t) => format!(
            "Ethereum payout transaction {t}: {}",
            progress::tx_link(eth, t)
        ),
        Some(t) => format!("Circle's reference for the payout: {t}"),
        None => "Digital Asset confirmed the payout".to_string(),
    }
}

/// The fee of a payout: burned minus received, when both read as amounts.
fn fee_of(burned: &str, received: &str) -> Option<String> {
    let burned = Decimal::from_str(burned.trim()).ok()?;
    let received = Decimal::from_str(received.trim()).ok()?;
    burned
        .checked_sub(received)
        .filter(|fee| *fee >= Decimal::ZERO)
        .map(|fee| fee.normalize().to_string())
}

/// The payout transaction(s) with their explorer links.
fn tx_lines(eth: &EthNetwork, txs: &[String]) -> Vec<String> {
    match txs {
        [one] => vec![
            format!("  Ethereum payout transaction: {one}"),
            format!("  Check it on Etherscan: {}", progress::tx_link(eth, one)),
        ],
        many => {
            let mut lines = vec!["  Ethereum payout transactions:".to_string()];
            lines.extend(
                many.iter()
                    .map(|t| format!("    {t}: {}", progress::tx_link(eth, t))),
            );
            lines
        }
    }
}

/// What a burned withdrawal waits for, printed once.
fn next_lines(eth: &EthNetwork, entry: &BurnEntry, timeout: Duration) -> Vec<String> {
    let amount = entry
        .expected_usdc
        .as_deref()
        .map_or_else(|| "the USDC".to_string(), |x| format!("~{x} USDC"));
    vec![
        "What happens next:".to_string(),
        format!(
            "  1. Circle pays {amount} to {} on {}, usually within minutes.",
            entry.destination, eth.eth_chain_name
        ),
        format!(
            "     See it arrive: {}",
            progress::address_link(eth, &entry.destination)
        ),
        format!(
            "  2. Digital Asset then confirms the payout on Canton, usually {CONFIRMATION_USUALLY} \
             after the burn;"
        ),
        format!(
            "     this command waits for that confirmation (checking every {}, for up to {}; \
             --timeout-mins).",
            progress::duration_text(OUTCOME_POLL),
            progress::duration_text(timeout)
        ),
        "     Ctrl-C is safe: `usdcx track --wait` picks it up again.".to_string(),
    ]
}

/// A payout that matches the withdrawal, once it is seen on Ethereum (before
/// Digital Asset's confirmation names it).
fn paid_lines(eth: &EthNetwork, entry: &BurnEntry, payout: &Payout) -> Vec<String> {
    let fee = fee_of(&entry.amount, &payout.received)
        .map(|f| format!(" (fee {f} USDC)"))
        .unwrap_or_default();
    let when = arrival_text(entry.eth_block, payout.block)
        .map(|w| format!(" {w}"))
        .unwrap_or_default();
    let mut lines = vec![format!(
        "✓ Ethereum: {} USDC arrived at {}{when}{fee}, matching this withdrawal",
        payout.received, entry.destination
    )];
    lines.extend(tx_lines(eth, &payout.tx_hashes));
    lines
}

/// When a payout landed, from its block and the block before the burn:
/// "within a minute of the burn" or "about N min after the burn". None when
/// either block is unknown.
fn arrival_text(burn_block: Option<u64>, payout_block: Option<u64>) -> Option<String> {
    let blocks = payout_block?.saturating_sub(burn_block?);
    let secs = blocks.saturating_mul(ETH_BLOCK_SECS);
    if secs < 60 {
        return Some("within a minute of the burn".to_string());
    }
    let minutes = secs.saturating_add(30).checked_div(60).unwrap_or(0);
    Some(format!("about {minutes} min after the burn"))
}

/// The state line of a withdrawal Digital Asset has not confirmed yet;
/// `waiting` is false for a single look, which retries nothing.
fn state_text(outcome: &Outcome, paid: bool, eth_note: Option<&str>, waiting: bool) -> String {
    let canton = match outcome {
        Outcome::ReadFailed(e) if waiting => format!("could not read the ledger ({e}); retrying"),
        Outcome::ReadFailed(e) => {
            format!("could not read the ledger ({e}): the withdrawal's state is unknown")
        }
        Outcome::Scanned => "waiting for Digital Asset's confirmation (looking through the ledger \
                             updates since the burn)"
            .to_string(),
        _ => "waiting for Digital Asset's confirmation".to_string(),
    };
    match (paid, eth_note) {
        (true, _) => format!("the USDC has arrived · {canton}"),
        (false, Some(note)) if waiting => format!("{canton} · {note}; retrying"),
        (false, Some(note)) => format!("{canton} · {note}"),
        (false, None) => canton,
    }
}

/// How a confirmed withdrawal ended, line by line.
fn done_lines(
    eth: &EthNetwork,
    request_id: &str,
    entry: Option<&BurnEntry>,
    trace: Option<&str>,
    payout: std::result::Result<&Payout, &PayoutError>,
    after: Option<Duration>,
) -> Vec<String> {
    let mut lines = vec![match after {
        Some(after) => format!(
            "✓ Done, {} after the burn: Digital Asset confirmed the payout of withdrawal \
             {request_id}.",
            progress::duration_text(after)
        ),
        None => format!("✓ Done: Digital Asset confirmed the payout of withdrawal {request_id}."),
    }];
    let destination = entry.map(|e| e.destination.as_str());
    match payout {
        Ok(p) => {
            if let Some(to) = destination {
                lines.push(format!(
                    "  Received:  {} USDC at {to} on {}",
                    p.received, eth.eth_chain_name
                ));
            }
            if let Some(e) = entry
                && let Some(fee) = fee_of(&e.amount, &p.received)
            {
                lines.push(format!(
                    "  Fee:       {fee} USDC (burned {} USDCx on Canton, received {} USDC)",
                    e.amount, p.received
                ));
            }
            lines.extend(tx_lines(eth, &p.tx_hashes));
        }
        Err(err) => {
            let trace = trace.map(str::trim).filter(|t| !t.is_empty());
            match trace {
                Some(t) if ethaddr::is_bytes32_hex(t) => {
                    lines.extend(tx_lines(eth, &[t.to_string()]));
                }
                other => {
                    if let Some(t) = other {
                        lines.push(format!("  Circle's reference for the payout: {t}"));
                    }
                    if let Some(to) = destination {
                        lines.push(format!(
                            "  The payout is among the token transfers of {to}: {}",
                            progress::address_link(eth, to)
                        ));
                    }
                }
            }
            let expected = entry.and_then(|e| {
                e.expected_usdc
                    .as_deref()
                    .map(|x| (x, fee_of(&e.amount, x)))
            });
            lines.push(match expected {
                Some((x, Some(fee))) => format!(
                    "  Received:  see Etherscan (expected ~{x} USDC; Circle's fee quote was {fee} USDC)"
                ),
                Some((x, None)) => format!("  Received:  see Etherscan (expected ~{x} USDC)"),
                None => "  Received:  see Etherscan".to_string(),
            });
            lines.push(match err {
                PayoutError::Unreadable(why) => {
                    format!("  (Ethereum could not be read: {why}; `usdcx track` tries again.)")
                }
                PayoutError::NotFound(why) => {
                    format!("  (The amount was not found on Ethereum: {why}.)")
                }
            });
        }
    }
    lines
}

/// Why a withdrawal ended without a payout.
fn cancelled_text(
    request_id: &str,
    entry: Option<&BurnEntry>,
    revoked_cid: &str,
    reason: Option<&str>,
) -> String {
    let amount = entry.map(|e| format!("{} ", e.amount)).unwrap_or_default();
    format!(
        "Digital Asset cancelled withdrawal {request_id} ({}): Circle did not pay it. Get the \
         {amount}USDCx back with `usdcx reclaim --revoked-cid {revoked_cid}`",
        reason.unwrap_or("no reason given")
    )
}

/// What a wait that ends with the withdrawal still open says.
fn timeout_lines(
    eth: &EthNetwork,
    request_id: &str,
    entry: Option<&BurnEntry>,
    paid: Option<&Payout>,
    limit: Duration,
) -> Vec<String> {
    let mut lines = vec![format!(
        "⚠ Digital Asset has not confirmed withdrawal {request_id} within {}. The burn is done.",
        progress::duration_text(limit)
    )];
    lines.push(match (paid, entry) {
        (Some(p), _) => format!(
            "  A payout matching it arrived on Ethereum: {} USDC ({}). `usdcx track` finishes \
             the withdrawal once Digital Asset confirms it.",
            p.received,
            p.tx_hashes
                .first()
                .map(|t| progress::tx_link(eth, t))
                .unwrap_or_default()
        ),
        (None, Some(e)) => format!(
            "  Circle usually pays before that confirmation: see {}. `usdcx track` finishes the \
             withdrawal once Digital Asset confirms it; `usdcx track --wait` keeps waiting.",
            progress::address_link(eth, &e.destination)
        ),
        (None, None) => "  `usdcx track --wait` keeps waiting.".to_string(),
    });
    lines
}

/// The latest Ethereum block, where the payout of a burn signed now is
/// looked for; none when Ethereum cannot be read within a few seconds.
pub(crate) async fn latest_eth_block(ctx: &Ctx) -> Option<u64> {
    let read = async {
        let chain = super::deposit::chain(ctx).await.ok()?;
        chain.block_number().await.ok()
    };
    tokio::time::timeout(ETH_BLOCK_TIMEOUT, read)
        .await
        .ok()
        .flatten()
}

/// Circle's fee for this withdrawal (the request DA's page sends).
pub(crate) async fn fee_quote(
    ctx: &Ctx,
    to: &str,
    amount: Decimal,
    fee_on_top: bool,
) -> Result<Decimal> {
    let relay = ctx.relay();
    let quote = circle::quote_withdrawal_fee(relay.as_ref(), ctx.eth.name, to, amount, !fee_on_top);
    tokio::time::timeout(FEE_QUOTE_TIMEOUT, quote)
        .await
        .map_err(|_| anyhow!("Circle's fee quote did not arrive within {}s", FEE_QUOTE_TIMEOUT.as_secs()))?
}

/// ` for CMD-<id>` after a withdrawal a direct command carries out; empty otherwise.
pub(crate) fn directed_note(entry: &BurnEntry) -> String {
    entry
        .command_code()
        .map(|code| format!(" for {code}"))
        .unwrap_or_default()
}

/// A withdrawal a direct command carries out is settled by the agent and never continued by
/// `usdcx burn`.
fn ensure_not_directed(entry: &BurnEntry) -> Result<()> {
    match entry.command_code() {
        Some(code) => bail!(
            "withdrawal {} belongs to direct command {code}: the agent settles it, and `usdcx track` \
             follows it; `usdcx burn` never continues it",
            entry.request_id
        ),
        None => Ok(()),
    }
}

/// `usdcx track` for withdrawals: settles signed ones, follows burned ones,
/// and reads the payout of confirmed ones whose amounts are not known yet.
pub(crate) async fn track(ctx: &mut Ctx, wait: bool, timeout: Duration) -> Result<()> {
    let log = BurnLog::load(&ctx.dir)?;
    let open: Vec<BurnEntry> = log
        .burns
        .iter()
        .filter(|b| matches!(b.status, BurnStatus::Signed | BurnStatus::Committed))
        .cloned()
        .collect();
    // Confirmed withdrawals whose payout was neither read nor found missing.
    let unread: Vec<BurnEntry> = log
        .burns
        .iter()
        .filter(|b| {
            b.status == BurnStatus::Accepted
                && !b.payout.as_ref().is_some_and(|p| p.confirmed)
                && b.payout_missing.is_none()
        })
        .cloned()
        .collect();
    if open.is_empty() && unread.is_empty() {
        agent_logic::out!("No open withdrawals");
        return Ok(());
    }
    // One Ethereum connection for all of them; none tried again once it fails.
    let mut eth = EthWatch::default();
    for entry in unread {
        agent_logic::out!(
            "--- withdrawal {}{} ({} USDCx to {}): {}",
            entry.request_id,
            directed_note(&entry),
            entry.amount,
            entry.destination,
            entry.status.describe()
        );
        finish_confirmed(
            ctx,
            &entry.request_id,
            &mut eth,
            entry.detail.as_deref(),
            false,
        )
        .await;
        if eth.unreachable {
            agent_logic::out!(
                "  (Ethereum could not be reached: the payouts of other confirmed withdrawals are \
                 read by a later `usdcx track`.)"
            );
            break;
        }
        if eth.limited {
            agent_logic::out!(
                "  (The rpc's limit for this party is reached: the payouts of other confirmed \
                 withdrawals are read by a later `usdcx track`.)"
            );
            break;
        }
    }
    if wait && open.len() > 1 {
        agent_logic::out!(
            "{} open withdrawals: each is waited for up to {}",
            open.len(),
            progress::duration_text(timeout)
        );
    }
    let mut still_open = 0usize;
    let mut failed = 0usize;
    for entry in open {
        agent_logic::out!(
            "--- withdrawal {}{} ({} USDCx to {}): {}",
            entry.request_id,
            directed_note(&entry),
            entry.amount,
            entry.destination,
            entry.status.describe()
        );
        if entry.status == BurnStatus::Signed {
            let _lock = LogLock::acquire(&ctx.dir, BURNS_FILE).await?;
            let mut log = BurnLog::load(&ctx.dir)?;
            let settled = settle(ctx, &entry).await?;
            apply(&mut log, &entry.request_id, &settled);
            log.save(&ctx.dir)?;
            match settled {
                Settled::Committed(_) => agent_logic::out!("✓ burned on Canton"),
                Settled::NotCommitted(why) => {
                    agent_logic::out!("✗ did not commit ({why}); nothing was burned");
                    failed = failed.saturating_add(1);
                    continue;
                }
                Settled::Unsettled(why) => {
                    agent_logic::out!("⚠ outcome still unknown ({why})");
                    still_open = still_open.saturating_add(1);
                    continue;
                }
            }
        }
        let budget = if wait { timeout } else { Duration::ZERO };
        match wait_outcome(ctx, &entry.request_id, budget).await {
            Ok(()) => {}
            Err(e) if super::is_pending(&e) => {
                agent_logic::out!("⚠ {e:#}");
                still_open = still_open.saturating_add(1);
            }
            Err(e) => {
                agent_logic::out!("✗ {e:#}");
                failed = failed.saturating_add(1);
            }
        }
    }
    if still_open > 0 {
        return Err(pending(format!("{still_open} withdrawal(s) still open")));
    }
    if failed > 0 {
        bail!("{failed} withdrawal(s) need attention");
    }
    Ok(())
}

/// `usdcx reclaim`: takes back the USDCx of a revoked withdrawal.
pub(crate) async fn reclaim(ctx: &mut Ctx, revoked_cid: &str) -> Result<()> {
    let eth = ctx.eth;
    ctx.reader().require_agreement(eth).await?;
    let revoked = ctx
        .reader()
        .revoked_withdrawals()
        .await?
        .into_iter()
        .find(|w| w.cid == revoked_cid)
        .ok_or_else(|| anyhow!("{revoked_cid} is not a revoked withdrawal of {}", ctx.party))?;
    agent_logic::out!(
        "Reclaiming {} USDCx of revoked withdrawal {} ({})",
        revoked.amount,
        revoked.request_id,
        revoked.detail.as_deref().unwrap_or("no reason given")
    );
    ctx.confirm(false, "Reclaim USDCx", revoked_cid).await?;
    let command_id = reclaim_command_id(revoked_cid);
    let expectation = OperationExpectation::UsdcxReclaimHolding {
        party: ctx.party.clone(),
        network: ctx.net.name.to_string(),
        revoked_withdraw_attestation_cid: revoked_cid.to_string(),
        command_id,
    };
    let request = PrepareTransactionRequest {
        operation: TransactionOperation::UsdcxReclaimHolding as i32,
        params: Some(Params::UsdcxReclaimHolding(UsdcxReclaimHoldingParams {
            revoked_withdraw_attestation_cid: revoked_cid.to_string(),
        })),
        request_signature: None,
        controller_command: None,
    };
    // The command id is keyed on the revoked attestation, which the reclaim
    // consumes: retries cannot commit twice.
    let opts = SubmitOptions {
        max_retries: 3,
        pre_sign: None,
    };
    let result = ctx
        .client
        .submit_transaction_guarded(request, &expectation, ctx.verbose, ctx.dry_run, false, opts)
        .await;
    if ctx.dry_run {
        return result.map(|_| agent_logic::out!("(dry run — nothing was signed or submitted)"));
    }
    match result {
        Ok(r) => {
            agent_logic::out!(
                "✓ Reclaimed {} USDCx (update {}, holding {})",
                revoked.amount,
                r.update_id,
                r.contract_id.as_deref().unwrap_or("-")
            );
            let _lock = LogLock::acquire(&ctx.dir, BURNS_FILE).await?;
            let mut log = BurnLog::load(&ctx.dir)?;
            if let Some(entry) = log.get_mut(&revoked.request_id) {
                entry.status = BurnStatus::Reclaimed;
                log.save(&ctx.dir)?;
            }
            Ok(())
        }
        Err(e) if in_doubt(&e) => Err(pending(format!(
            "the reclaim may have committed ({e:#}); run the same command again to finish it"
        ))),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn amounts_are_positive_with_six_decimals() {
        assert_eq!(parse_amount("10.500000").unwrap().to_string(), "10.5");
        assert!(parse_amount("0").is_err());
        assert!(parse_amount("-1").is_err());
        assert!(parse_amount("1.0000001").is_err());
        assert!(parse_amount("x").is_err());
    }

    #[test]
    fn request_ids_are_uuid_v4() {
        assert_eq!(
            parse_request_id("6F1C2C7E-4B8A-4C41-9A3E-2D5B7F0C9E11").unwrap(),
            "6f1c2c7e-4b8a-4c41-9a3e-2d5b7f0c9e11"
        );
        // A v7 is refused.
        assert!(parse_request_id("019a7c1e-6f3a-7c41-9a3e-2d5b7f0c9e11").is_err());
        assert!(parse_request_id("nope").is_err());
    }

    #[test]
    fn server_markers_are_read_from_error_text() {
        let text = "status: Internal, message: \"USDCX_BURN_COMMITTED request_id=r-1 update_id=1220ab attestation_cid=- status=burned\", details: []";
        let fields = marker_fields(text, "USDCX_BURN_COMMITTED").unwrap();
        assert_eq!(field(&fields, "request_id").as_deref(), Some("r-1"));
        assert_eq!(field(&fields, "update_id").as_deref(), Some("1220ab"));
        assert_eq!(field(&fields, "attestation_cid"), None);
        assert_eq!(field(&fields, "status").as_deref(), Some("burned"));
        assert!(marker_fields(text, "USDCX_BURN_PENDING").is_none());
    }

    #[test]
    fn submissions_are_classified_by_what_was_signed() {
        let err = |s: &str| -> Result<orderbook_proto::ledger::ExecuteTransactionResponse> {
            Err(anyhow!("{s}"))
        };
        // A committed marker wins, signed or not.
        assert!(matches!(
            classify(
                err("x: USDCX_BURN_COMMITTED request_id=r update_id=u"),
                false
            ),
            Submitted::Committed { .. }
        ));
        // Nothing signed: nothing submitted.
        assert!(matches!(
            classify(err("Transaction failed: X"), false),
            Submitted::NotSigned(_)
        ));
        // Signed, then a definite rejection.
        assert!(matches!(
            classify(err("Transaction failed: INSUFFICIENT_FUNDS"), true),
            Submitted::Rejected(_)
        ));
        assert!(matches!(
            classify(err("Transaction failed: USDCX_NOT_SUBMITTED: row"), true),
            Submitted::Rejected(_)
        ));
        // Not submitted, even when the reason quotes another request's open burn.
        assert!(matches!(
            classify(
                err(
                    "Transaction failed: USDCX_NOT_SUBMITTED: another burn of the party is open: USDCX_BURN_PENDING request_id=r command_id=c"
                ),
                true
            ),
            Submitted::Rejected(_)
        ));
        // Unless an earlier execute of this command may still commit.
        assert!(matches!(
            classify(
                err(
                    "EXECUTE_OUTCOME_UNKNOWN: earlier execute c may still commit: Transaction failed: USDCX_NOT_SUBMITTED: x"
                ),
                true
            ),
            Submitted::Unknown(_)
        ));
        // Signed, then anything in doubt.
        for doubt in [
            "EXECUTE_OUTCOME_UNKNOWN: earlier execute c may still commit: x",
            "Transaction failed: USDCX_OUTCOME_UNKNOWN command_id=c: timeout",
            "Transaction failed: DUPLICATE_COMMAND",
            "Command already submitted (DUPLICATE_COMMAND): x",
            "transport error",
        ] {
            assert!(
                matches!(classify(err(doubt), true), Submitted::Unknown(_)),
                "{doubt}"
            );
        }
    }

    #[test]
    fn a_refusal_before_signing_is_never_an_unknown_outcome_whatever_its_text() {
        use crate::control::intent::{ContentRefusal, PackageRefusal, SignatureRefusal};
        let markers = "Transaction failed: USDCX_BURN_COMMITTED request_id=r update_id=u EXECUTE_OUTCOME_UNKNOWN \
                       ATOMIC_EXECUTE_AMBIGUOUS USDCX_OUTCOME_UNKNOWN USDCX_BURN_PENDING DUPLICATE_COMMAND \
                       SUBMISSION_ALREADY_IN_FLIGHT Command already submitted USDCX_NOT_SUBMITTED transport error";
        let refusals = |text: &str| -> [anyhow::Error; 3] {
            [
                anyhow::Error::new(PackageRefusal::Unreadable(text.into())),
                anyhow::Error::new(ContentRefusal::BadRequest(text.into())),
                anyhow::Error::new(SignatureRefusal::Packages(text.into())).context("refused before signing"),
            ]
        };
        for refusal in refusals(markers) {
            let shown = format!("{refusal:#}");
            assert!(shown.contains("EXECUTE_OUTCOME_UNKNOWN") && shown.contains("USDCX_OUTCOME_UNKNOWN"), "{shown}");
            assert!(matches!(classify(Err(refusal), true), Submitted::Rejected(_)), "{shown}");
        }
        for refusal in refusals(markers) {
            assert!(matches!(classify(Err(refusal), false), Submitted::NotSigned(_)));
        }
        // An earlier execute that may still commit is re-raised as a fresh, untyped error.
        for refusal in refusals("the request is not this agent's") {
            let marked = crate::ledger_client::mark_uncertain(refusal, Some("c"));
            assert!(matches!(classify(Err(marked), true), Submitted::Unknown(_)));
        }
    }

    #[test]
    fn a_later_refusal_never_closes_a_burn_an_earlier_signature_may_commit() {
        use crate::control::intent::{ContentRefusal, PackageRefusal, SignatureRefusal};
        // Reasons that, from this attempt alone, read as a definite rejection.
        for text in [
            "Transaction failed: INSUFFICIENT_FUNDS",
            "Transaction failed: USDCX_NOT_SUBMITTED: row",
            "the request is not this agent's",
        ] {
            let refusals: [anyhow::Error; 3] = [
                anyhow::Error::new(PackageRefusal::Unreadable(text.into())),
                anyhow::Error::new(ContentRefusal::BadRequest(text.into())),
                anyhow::Error::new(SignatureRefusal::Packages(text.into())).context("refused before signing"),
            ];
            for refusal in refusals {
                // Attempt 1 signed and its execute may still commit; attempt 2 was refused before
                // signing. The guarded submit hands the refusal back as it does then.
                let delivered = crate::ledger_client::mark_uncertain(refusal, Some("usdcx-burn-attempt-1"));
                let shown = format!("{delivered:#}");
                // Unknown runs the ledger check (settle_until_known); Rejected would mark the burn
                // Failed and NotSigned would end the command with no check.
                assert!(matches!(classify(Err(delivered), true), Submitted::Unknown(_)), "{shown}");
            }
        }
        // With no earlier execute in doubt, the refusal leaves this attempt unsigned.
        let alone = anyhow::Error::new(PackageRefusal::Unreadable("Transaction failed: X".into()));
        let delivered = crate::ledger_client::mark_uncertain(alone, None);
        assert!(matches!(classify(Err(delivered), false), Submitted::NotSigned(_)));
    }

    // --- the payout of a withdrawal, and how its wait reads ---

    use super::super::chain::{MAINNET, TESTNET};

    const TO: &str = "0x1234567890abcdef1234567890abcdef12345678";
    const TX: &str = "0xabababababababababababababababababababababababababababababababab";
    const RID: &str = "0b3f0e1a-5c2d-4e6f-8a9b-1c2d3e4f5a6b";

    fn release(tx: u8, spec: u8, usdc: u64) -> Release {
        Release {
            tx_hash: B256::repeat_byte(tx),
            log_index: 0,
            block_number: 100,
            transfer_spec_hash: B256::repeat_byte(spec),
            source_domain: 0,
            value: U256::from(usdc.saturating_mul(1_000_000)),
        }
    }

    fn entry(amount: &str, expected: Option<&str>, payout: Option<Payout>) -> BurnEntry {
        let at = clock::now_utc();
        BurnEntry {
            request_id: RID.to_string(),
            amount: amount.to_string(),
            destination: TO.to_string(),
            shared_holdings: vec!["h1".to_string()],
            command_ids: vec!["c1".to_string()],
            ledger_offset: 7,
            first_signed_at: at,
            last_signed_at: at,
            status: BurnStatus::Committed,
            update_id: None,
            attestation_cid: None,
            detail: None,
            revoked_cid: None,
            eth_block: Some(100),
            expected_usdc: expected.map(str::to_string),
            payout,
            payout_missing: None,
            control_command_id: None,
        }
    }

    fn paid(received: &str, txs: &[&str], confirmed: bool) -> Payout {
        Payout {
            tx_hashes: txs.iter().map(|t| t.to_string()).collect(),
            received: received.to_string(),
            spec_hashes: vec!["0xaa".to_string()],
            confirmed,
            block: Some(105),
        }
    }

    fn window(amount: &str, expected: Option<&str>) -> Window {
        Window::of(&entry(amount, expected, None)).unwrap()
    }

    #[test]
    fn a_payout_must_fit_what_was_burned() {
        // 95 burned, 93 expected: 92..=95 fits; another withdrawal's 48 never does.
        let own = window("95", Some("93"));
        assert!(own.accepts(Decimal::from(93)) && own.accepts(Decimal::from(92)));
        assert!(!own.accepts(Decimal::from(48)) && !own.accepts(Decimal::from(96)));
        assert!(pick_payout(&[release(1, 0xa1, 48)], &[], &own, &[]).is_none());
        // Without a quote, the fallback fee of 2 USDC and 1 USDC of slack.
        let unquoted = window("10", None);
        assert!(unquoted.accepts(Decimal::from(7)) && !unquoted.accepts(Decimal::new(69, 1)));
        // --fee-on-top: 97 burned so that 95 arrives.
        assert!(window("97", Some("95")).accepts(Decimal::from(95)));
    }

    #[test]
    fn a_payout_is_one_transaction_and_older_withdrawals_choose_first() {
        let releases = [
            release(1, 0xa1, 93),
            release(2, 0xb1, 90),
            release(2, 0xb2, 3),
            release(3, 0xc1, 93),
        ];
        let own = window("95", Some("93"));
        // Oldest fitting transaction, exact amount first: tx 1 pays 93.
        let p = pick_payout(&releases, &[], &own, &[]).unwrap();
        assert_eq!(
            (p.received.as_str(), p.tx_hashes.clone()),
            ("93", vec![B256::repeat_byte(1).to_string()])
        );
        assert!(!p.confirmed);
        // An older open withdrawal of the same size takes tx 1; this one gets tx 2 (90 + 3).
        let p = pick_payout(&releases, &[], &own, &[own]).unwrap();
        assert_eq!((p.received.as_str(), p.spec_hashes.len()), ("93", 2));
        // A release another withdrawal holds is never taken.
        let held = vec![B256::repeat_byte(0xa1).to_string()];
        let p = pick_payout(&releases, &held, &own, &[]).unwrap();
        assert_eq!(p.tx_hashes, vec![B256::repeat_byte(2).to_string()]);
        assert!(pick_payout(&[], &[], &own, &[]).is_none());
    }

    #[test]
    fn rivals_are_older_open_withdrawals_to_the_same_address_without_a_payout() {
        let me = entry("95", Some("93"), None);
        let mut older = entry("50", Some("48"), None);
        older.request_id = "r-older".into();
        older.first_signed_at = me.first_signed_at - time::Duration::minutes(5);
        let mut newer = older.clone();
        newer.request_id = "r-newer".into();
        newer.first_signed_at = me.first_signed_at + time::Duration::minutes(5);
        let mut paid_older = older.clone();
        paid_older.request_id = "r-paid".into();
        paid_older.payout = Some(paid("48", &[TX], false));
        let mut elsewhere = older.clone();
        elsewhere.request_id = "r-elsewhere".into();
        elsewhere.destination = "0x0000000000000000000000000000000000000001".into();
        let mut cancelled = paid_older.clone();
        cancelled.request_id = "r-cancelled".into();
        cancelled.status = BurnStatus::Revoked;
        let log = BurnLog {
            burns: vec![me.clone(), older, newer, paid_older, elsewhere, cancelled],
        };
        assert_eq!(rivals_of(&log, &me), vec![window("50", Some("48"))]);
        // A cancelled withdrawal holds no release; a paid one does.
        assert_eq!(held_by_others(&log, RID), vec!["0xaa".to_string()]);
    }

    #[test]
    fn the_payout_is_looked_for_from_the_burns_block_or_its_time() {
        let mut e = entry("95", None, None);
        let now = e.last_signed_at;
        assert_eq!(search_from(&e, 10_000, now), 100);
        e.eth_block = None;
        // An hour after the burn: 300 blocks back, plus a margin of 25.
        assert_eq!(
            search_from(&e, 10_000, now + time::Duration::hours(1)),
            9_675
        );
        assert_eq!(search_from(&e, 10, now + time::Duration::hours(1)), 0);
    }

    #[test]
    fn a_cancelled_withdrawal_keeps_no_matched_payout() {
        let mut log = BurnLog {
            burns: vec![entry("95", None, Some(paid("93", &[TX], false)))],
        };
        let seen = WithdrawalSeen {
            revoked: Some(("00cid".into(), Some("release failed".into()))),
            ..Default::default()
        };
        apply(&mut log, RID, &Settled::Committed(seen));
        let e = log.get(RID).unwrap();
        assert_eq!((e.status, e.payout.as_ref()), (BurnStatus::Revoked, None));
    }

    #[test]
    fn the_fee_is_what_was_burned_minus_what_arrived() {
        assert_eq!(fee_of("95", "93").as_deref(), Some("2"));
        assert_eq!(fee_of("10", "8.9965").as_deref(), Some("1.0035"));
        // With --fee-on-top the burn includes the fee: 97 burned, 95 received.
        assert_eq!(fee_of("97", "95").as_deref(), Some("2"));
        assert_eq!(fee_of("5", "6"), None);
        assert_eq!(fee_of("x", "1"), None);
    }

    #[test]
    fn a_confirmed_withdrawal_says_what_arrived_where_and_the_fee() {
        let e = entry("95", Some("93"), None);
        let p = paid("93", &[TX], true);
        let lines = done_lines(
            &MAINNET,
            RID,
            Some(&e),
            Some(TX),
            Ok(&p),
            Some(Duration::from_secs(400)),
        );
        assert_eq!(
            lines,
            vec![
                format!(
                    "✓ Done, 6m 40s after the burn: Digital Asset confirmed the payout of withdrawal {RID}."
                ),
                format!("  Received:  93 USDC at {TO} on Ethereum mainnet"),
                "  Fee:       2 USDC (burned 95 USDCx on Canton, received 93 USDC)".to_string(),
                format!("  Ethereum payout transaction: {TX}"),
                format!("  Check it on Etherscan: https://etherscan.io/tx/{TX}"),
            ]
        );
        assert!(lines.iter().all(|l| !l.contains("trace")));
        // Without a measured wait, no duration is claimed.
        let lines = done_lines(&MAINNET, RID, Some(&e), Some(TX), Ok(&p), None);
        assert!(lines.first().unwrap().starts_with("✓ Done: "));
    }

    #[test]
    fn an_unknown_amount_says_why_and_whether_track_tries_again() {
        let e = entry("95", Some("93"), None);
        let unreadable = PayoutError::Unreadable("node down".into());
        let lines = done_lines(&TESTNET, RID, Some(&e), Some(TX), Err(&unreadable), None);
        assert!(lines.contains(&format!(
            "  Check it on Etherscan: https://sepolia.etherscan.io/tx/{TX}"
        )));
        assert!(
            lines.contains(
                &"  Received:  see Etherscan (expected ~93 USDC; Circle's fee quote was 2 USDC)"
                    .to_string()
            )
        );
        assert_eq!(
            lines.last().unwrap(),
            "  (Ethereum could not be read: node down; `usdcx track` tries again.)"
        );
        // Not found: no promise to look again; a Circle id names the address page.
        let missing = PayoutError::NotFound("Circle has no withdrawal with id x".into());
        let circle_id = "6f1c2c7e-4b8a-4c41-9a3e-2d5b7f0c9e11";
        let lines = done_lines(
            &MAINNET,
            RID,
            Some(&e),
            Some(circle_id),
            Err(&missing),
            None,
        );
        assert!(lines.contains(&format!("  Circle's reference for the payout: {circle_id}")));
        assert!(
            lines
                .iter()
                .any(|l| l.ends_with(&format!("https://etherscan.io/address/{TO}#tokentxns")))
        );
        assert_eq!(
            lines.last().unwrap(),
            "  (The amount was not found on Ethereum: Circle has no withdrawal with id x.)"
        );
        assert!(lines.iter().all(|l| !l.contains("trace")));
    }

    #[test]
    fn the_wait_says_what_happens_next_and_where_it_stands() {
        let e = entry("95", Some("93"), None);
        let next = next_lines(&MAINNET, &e, Duration::from_secs(3600));
        assert_eq!(next.first().unwrap(), "What happens next:");
        assert!(
            next.iter()
                .any(|l| l.contains(&format!("Circle pays ~93 USDC to {TO} on Ethereum mainnet")))
        );
        assert!(
            next.iter()
                .any(|l| l.ends_with(&format!("https://etherscan.io/address/{TO}#tokentxns")))
        );
        assert!(
            next.iter()
                .any(|l| l.contains("checking every 20s, for up to 1h 00m"))
        );
        assert!(next.iter().any(|l| l.contains(
            "Digital Asset then confirms the payout on Canton, usually about 20 minutes after the burn"
        )));
        assert_eq!(
            state_text(&Outcome::Open, false, None, true),
            "waiting for Digital Asset's confirmation"
        );
        assert_eq!(
            state_text(&Outcome::Open, true, None, true),
            "the USDC has arrived · waiting for Digital Asset's confirmation"
        );
        assert_eq!(
            state_text(
                &Outcome::ReadFailed("boom".into()),
                false,
                Some("Ethereum: could not read (x)"),
                true
            ),
            "could not read the ledger (boom); retrying · Ethereum: could not read (x); retrying"
        );
        // 5 blocks after the burn's block: about a minute.
        let matched = paid_lines(&MAINNET, &e, &paid("93", &[TX], false));
        assert_eq!(
            matched.first().unwrap(),
            &format!(
                "✓ Ethereum: 93 USDC arrived at {TO} about 1 min after the burn (fee 2 USDC), matching this withdrawal"
            )
        );
        // Without the burn's block, no time is claimed.
        let mut unknown = e.clone();
        unknown.eth_block = None;
        let matched = paid_lines(&MAINNET, &unknown, &paid("93", &[TX], false));
        assert_eq!(
            matched.first().unwrap(),
            &format!("✓ Ethereum: 93 USDC arrived at {TO} (fee 2 USDC), matching this withdrawal")
        );
    }

    #[test]
    fn the_payout_time_is_counted_in_blocks_from_the_burn() {
        assert_eq!(
            arrival_text(Some(100), Some(102)).as_deref(),
            Some("within a minute of the burn")
        );
        assert_eq!(
            arrival_text(Some(100), Some(105)).as_deref(),
            Some("about 1 min after the burn")
        );
        // 93 blocks: 18m 36s, about 19 minutes.
        assert_eq!(
            arrival_text(Some(100), Some(193)).as_deref(),
            Some("about 19 min after the burn")
        );
        assert_eq!(arrival_text(None, Some(105)), None);
        assert_eq!(arrival_text(Some(100), None), None);
        // A payout is in the block of its first release.
        let p = payout_of(&[&release(1, 0xa1, 5)], false).unwrap();
        assert_eq!(p.block, Some(100));
    }

    #[test]
    fn a_single_look_promises_no_retry() {
        let one = state_text(
            &Outcome::ReadFailed("boom".into()),
            false,
            Some("Ethereum: x"),
            false,
        );
        assert_eq!(
            one,
            "could not read the ledger (boom): the withdrawal's state is unknown · Ethereum: x"
        );
        assert!(!one.contains("retrying"));
    }

    #[test]
    fn a_wait_that_ends_open_or_cancelled_says_what_to_do() {
        let e = entry("95", None, None);
        let open = timeout_lines(&MAINNET, RID, Some(&e), None, Duration::from_secs(3600));
        assert!(
            open.first()
                .unwrap()
                .starts_with("⚠ Digital Asset has not confirmed withdrawal")
        );
        assert!(
            open.first()
                .unwrap()
                .contains("within 1h 00m. The burn is done.")
        );
        assert!(open.iter().any(|l| l.contains("#tokentxns")));
        let p = paid("93", &[TX], false);
        let arrived = timeout_lines(&MAINNET, RID, Some(&e), Some(&p), Duration::from_secs(2700));
        assert!(
            arrived
                .iter()
                .any(|l| l.contains("A payout matching it arrived on Ethereum: 93 USDC"))
        );
        assert!(arrived.iter().all(|l| !l.contains("nothing is missing")));
        let cancelled = cancelled_text(RID, Some(&e), "00cid", Some("release failed"));
        assert!(cancelled.contains("(release failed): Circle did not pay it"));
        assert!(
            cancelled.ends_with("Get the 95 USDCx back with `usdcx reclaim --revoked-cid 00cid`")
        );
    }

    #[test]
    fn a_withdrawal_of_a_direct_command_is_never_continued_by_usdcx_burn() {
        let mut e = entry("10", Some("8"), None);
        assert!(ensure_not_directed(&e).is_ok());
        assert_eq!(directed_note(&e), "");
        e.control_command_id = Some("01890a5d-ac96-774b-bcce-b302099a8057".into());
        let err = ensure_not_directed(&e).unwrap_err();
        assert!(
            format!("{err:#}").contains("direct command CMD-01890a5d-ac96-774b-bcce-b302099a8057"),
            "{err:#}"
        );
        assert_eq!(
            directed_note(&e),
            " for CMD-01890a5d-ac96-774b-bcce-b302099a8057"
        );
    }

    #[test]
    fn status_names_only_a_confirmed_payout() {
        let e = entry("95", None, Some(paid("93", &[TX], true)));
        assert_eq!(
            payout_summary(&MAINNET, &e).unwrap(),
            format!(
                "received 93 USDC, fee 2 USDC; Ethereum payout transaction {TX}: https://etherscan.io/tx/{TX}"
            )
        );
        assert_eq!(
            payout_summary(&MAINNET, &entry("95", None, Some(paid("93", &[TX], false)))),
            None
        );
        assert_eq!(payout_summary(&MAINNET, &entry("95", None, None)), None);
        assert_eq!(
            payout_reference(&MAINNET, Some(TX)),
            format!("Ethereum payout transaction {TX}: https://etherscan.io/tx/{TX}")
        );
        assert_eq!(
            payout_reference(&MAINNET, Some("abc")),
            "Circle's reference for the payout: abc"
        );
        assert_eq!(
            payout_reference(&MAINNET, None),
            "Digital Asset confirmed the payout"
        );
    }
}
