//! The running agent follows its withdrawals as `usdcx track` does: every 120 s, while the burn
//! log holds one that may still commit, one burned and not answered yet, or one paid whose
//! amount is not read yet, it settles, looks up and reads them in bounded steps. Direct burns
//! and `usdcx burn` share the log. A withdrawal last signed over a week ago is left to
//! `usdcx track`.

#![cfg_attr(
    not(test),
    allow(renamed_and_removed_lints),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::unchecked_duration_subtraction,
        clippy::arithmetic_side_effects,
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_methods
    ),
    warn(renamed_and_removed_lints)
)]

use std::future::Future;
use std::time::Duration;

use agent_logic::config::BaseConfig;
use agent_logic::shutdown::Shutdown;
use agent_logic::supervise::{self, Policy};
use anyhow::{Result, anyhow};
use tracing::{debug, info, warn};

use super::burn::{self, EthWatch, Outcome, PayoutError, Settled};
use super::state::{BURNS_FILE, BurnEntry, BurnLog, BurnStatus, LogLock};
use super::{Ctx, Home};

/// Time between two rounds.
pub const FOLLOW_INTERVAL: Duration = Duration::from_secs(120);
/// Bound on one step: a settle, a look-up or a payout read.
const STEP_TIMEOUT: Duration = Duration::from_secs(120);
/// Bound on connecting the ledger client.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// Withdrawals followed in one round.
const MAX_PER_ROUND: usize = 8;
/// Withdrawals last signed longer ago are not followed here.
const MAX_AGE_DAYS: i64 = 7;

/// What a round does for one withdrawal.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    /// Signed: is the burn on the ledger?
    Settle,
    /// Burned: has Digital Asset answered?
    LookUp,
    /// Paid: what arrived on Ethereum?
    Payout,
}

fn step_of(entry: &BurnEntry) -> Option<Step> {
    match entry.status {
        BurnStatus::Signed => Some(Step::Settle),
        BurnStatus::Committed => Some(Step::LookUp),
        BurnStatus::Accepted
            if !entry.payout.as_ref().is_some_and(|p| p.confirmed)
                && entry.payout_missing.is_none() =>
        {
            Some(Step::Payout)
        }
        _ => None,
    }
}

/// The withdrawals a round follows at `now`, oldest signature first, at most
/// [`MAX_PER_ROUND`], none last signed over [`MAX_AGE_DAYS`] ago.
fn steps_of(log: &BurnLog, now: time::OffsetDateTime) -> Vec<(BurnEntry, Step)> {
    let max_age_secs = MAX_AGE_DAYS.saturating_mul(86_400);
    let recent = |b: &&BurnEntry| {
        agent_logic::clock::signed_secs_since(now, b.last_signed_at) <= max_age_secs
    };
    let mut steps: Vec<(BurnEntry, Step)> = log
        .burns
        .iter()
        .filter(recent)
        .filter_map(|b| step_of(b).map(|step| (b.clone(), step)))
        .collect();
    steps.sort_by_key(|(b, _)| b.first_signed_at);
    steps.truncate(MAX_PER_ROUND);
    steps
}

/// Starts the follower of this agent's withdrawals on a network with the bridge; never under a
/// dry run.
pub fn spawn(config: &BaseConfig, dry_run: bool, shutdown: Shutdown) {
    if dry_run {
        debug!("usdcx: withdrawals are not followed under --dry-run");
        return;
    }
    let home = match super::agent_home(config) {
        Ok(home) => home,
        Err(e) => {
            debug!("usdcx: no withdrawals are followed: {e:#}");
            return;
        }
    };
    let config = config.clone();
    let task_shutdown = shutdown.clone();
    let spawned =
        supervise::spawn_supervised("usdcx follower", shutdown, Policy::Restart, move || {
            follow_loop(config.clone(), home.clone(), task_shutdown.clone())
        });
    if let Err(e) = spawned {
        warn!("usdcx: the withdrawal follower is not started: {e:#}");
    }
}

async fn follow_loop(config: BaseConfig, home: Home, shutdown: Shutdown) {
    loop {
        if shutdown.sleep(FOLLOW_INTERVAL).await {
            return;
        }
        round(&config, &home).await;
    }
}

/// `work` within [`STEP_TIMEOUT`].
async fn bounded<T>(what: &str, work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(STEP_TIMEOUT, work)
        .await
        .map_err(|_| anyhow!("{what} did not finish within {STEP_TIMEOUT:?}"))?
}

/// One round; errors are logged, never returned.
async fn round(config: &BaseConfig, home: &Home) {
    let steps = match BurnLog::load(&home.dir) {
        Ok(log) => steps_of(&log, agent_logic::clock::now_utc()),
        Err(e) => {
            warn!("usdcx: the burn log cannot be read: {e:#}");
            return;
        }
    };
    if steps.is_empty() {
        return;
    }
    let connected = tokio::time::timeout(CONNECT_TIMEOUT, Ctx::for_agent(config, home)).await;
    let mut ctx = match connected {
        Ok(Ok(ctx)) => ctx,
        Ok(Err(e)) => {
            warn!("usdcx: withdrawals are not followed this round: {e:#}");
            return;
        }
        Err(_) => {
            warn!("usdcx: the ledger service did not answer within {CONNECT_TIMEOUT:?}");
            return;
        }
    };
    // Another run that holds the log is settling it: this round is skipped.
    let lock = match LogLock::try_acquire(&home.dir, BURNS_FILE) {
        Ok(Some(lock)) => lock,
        Ok(None) => {
            debug!("usdcx: the burn log is busy; the withdrawals are followed next round");
            return;
        }
        Err(e) => {
            warn!("usdcx: the burn log cannot be locked: {e:#}");
            return;
        }
    };
    // Settles write the log under the lock; the other steps take it themselves.
    for (entry, _) in steps.iter().filter(|(_, step)| *step == Step::Settle) {
        if let Err(e) = bounded("the settle", settle_signed(&mut ctx, entry)).await {
            warn!("usdcx: withdrawal {}: {e:#}", entry.request_id);
        }
    }
    drop(lock);
    let mut eth = EthWatch::default();
    for (entry, step) in &steps {
        let done = match step {
            Step::Settle => continue,
            Step::LookUp => bounded("the look-up", look_up(&mut ctx, entry)).await,
            Step::Payout => bounded("the payout read", payout(&ctx, &mut eth, entry)).await,
        };
        if let Err(e) = done {
            warn!("usdcx: withdrawal {}: {e:#}", entry.request_id);
        }
    }
}

/// Settles a signed withdrawal from the ledger; the caller holds the log's lock.
async fn settle_signed(ctx: &mut Ctx, entry: &BurnEntry) -> Result<()> {
    let settled = burn::settle(ctx, entry).await?;
    let mut log = BurnLog::load(&ctx.dir)?;
    burn::apply(&mut log, &entry.request_id, &settled);
    log.save(&ctx.dir)?;
    let name = name_of(entry);
    match &settled {
        Settled::Committed(seen) => {
            info!("usdcx: withdrawal {name}: burned on Canton");
            if let Some((cid, reason)) = &seen.revoked {
                cancelled(ctx, entry, cid, reason.as_deref());
            }
        }
        Settled::NotCommitted(why) => {
            info!("usdcx: withdrawal {name}: not burned, nothing was spent ({why})");
        }
        Settled::Unsettled(why) => debug!("usdcx: withdrawal {name}: not settled yet ({why})"),
    }
    Ok(())
}

/// Digital Asset's answer for a burned withdrawal, recorded once it is in.
async fn look_up(ctx: &mut Ctx, entry: &BurnEntry) -> Result<()> {
    let name = name_of(entry);
    match burn::look_up(ctx, &entry.request_id, Some(entry)).await? {
        Outcome::Confirmed(seen) => {
            burn::record_outcome(ctx, &entry.request_id, seen).await?;
            info!("usdcx: withdrawal {name}: Digital Asset confirmed the payout");
        }
        Outcome::Cancelled(seen) => {
            let (cid, reason) = seen.revoked.clone().unwrap_or_default();
            burn::record_outcome(ctx, &entry.request_id, seen).await?;
            cancelled(ctx, entry, &cid, reason.as_deref());
        }
        Outcome::Open | Outcome::Scanned => {
            debug!("usdcx: withdrawal {name}: waiting for Digital Asset's confirmation");
        }
        Outcome::ReadFailed(why) => debug!("usdcx: withdrawal {name}: {why}"),
    }
    Ok(())
}

/// The payout of a confirmed withdrawal, read from Ethereum and kept.
async fn payout(ctx: &Ctx, eth: &mut EthWatch, entry: &BurnEntry) -> Result<()> {
    let name = name_of(entry);
    match burn::confirmed_payout(ctx, eth, entry, entry.detail.as_deref()).await {
        Ok(paid) => {
            if burn::save_payout(ctx, &entry.request_id, &paid).await? {
                info!(
                    "usdcx: withdrawal {name}: {} USDC received at {}",
                    paid.received, entry.destination
                );
            }
        }
        Err(PayoutError::NotFound(why)) => {
            burn::save_missing(ctx, &entry.request_id, &why).await?;
            info!("usdcx: withdrawal {name}: the payout was not found ({why})");
        }
        Err(PayoutError::Unreadable(why)) => {
            debug!("usdcx: withdrawal {name}: Ethereum could not be read ({why})");
        }
    }
    Ok(())
}

/// The request id, and the command a direct burn carries out.
fn name_of(entry: &BurnEntry) -> String {
    format!("{}{}", entry.request_id, burn::directed_note(entry))
}

/// What a cancelled withdrawal needs: its USDCx is reclaimed by hand.
fn cancelled_text(entry: &BurnEntry, revoked_cid: &str, reason: Option<&str>) -> String {
    format!(
        "withdrawal {} of {} USDCx was cancelled by Digital Asset ({}); get the USDCx back with \
         `usdcx reclaim --revoked-cid {revoked_cid}`",
        name_of(entry),
        entry.amount,
        reason.unwrap_or("no reason given")
    )
}

fn cancelled(ctx: &Ctx, entry: &BurnEntry, revoked_cid: &str, reason: Option<&str>) {
    let text = cancelled_text(entry, revoked_cid, reason);
    warn!("usdcx: {text}");
    agent_logic::error_reporter::ErrorEventBuilder::new("USDCX_WITHDRAWAL_REVOKED", text)
        .severity("error")
        .module("usdcx.follow")
        .party(ctx.party.as_str())
        .contract_id(revoked_cid)
        .send();
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usdcx::state::Payout;

    fn entry(request_id: &str, status: BurnStatus, minute: i64) -> BurnEntry {
        let at = time::OffsetDateTime::from_unix_timestamp(1_795_000_000 + minute * 60).unwrap();
        BurnEntry {
            request_id: request_id.into(),
            amount: "10".into(),
            destination: "0x1234567890abcdef1234567890abcdef12345678".into(),
            shared_holdings: vec!["h1".into()],
            command_ids: vec!["c1".into()],
            ledger_offset: 7,
            first_signed_at: at,
            last_signed_at: at,
            status,
            update_id: None,
            attestation_cid: None,
            detail: None,
            revoked_cid: None,
            eth_block: None,
            expected_usdc: None,
            payout: None,
            payout_missing: None,
            control_command_id: None,
        }
    }

    #[test]
    fn a_round_follows_only_what_is_still_open_oldest_first() {
        let paid = Payout {
            tx_hashes: vec!["0xab".into()],
            received: "8".into(),
            spec_hashes: vec!["0xcd".into()],
            confirmed: true,
            block: Some(5),
        };
        let mut read = entry("read", BurnStatus::Accepted, 0);
        read.payout = Some(paid);
        let mut missing = entry("missing", BurnStatus::Accepted, 1);
        missing.payout_missing = Some("not found".into());
        let log = BurnLog {
            burns: vec![
                entry("burned", BurnStatus::Committed, 5),
                entry("signed", BurnStatus::Signed, 3),
                entry("unread", BurnStatus::Accepted, 4),
                read,
                missing,
                entry("failed", BurnStatus::Failed, 0),
                entry("revoked", BurnStatus::Revoked, 0),
                entry("reclaimed", BurnStatus::Reclaimed, 0),
            ],
        };
        let now = time::OffsetDateTime::from_unix_timestamp(1_795_000_000 + 3600).unwrap();
        let steps: Vec<(String, Step)> = steps_of(&log, now)
            .into_iter()
            .map(|(b, s)| (b.request_id, s))
            .collect();
        assert_eq!(
            steps,
            vec![
                ("signed".to_string(), Step::Settle),
                ("unread".to_string(), Step::Payout),
                ("burned".to_string(), Step::LookUp)
            ]
        );
        assert!(steps_of(&BurnLog::default(), now).is_empty());
        let many = BurnLog {
            burns: (0..20)
                .map(|n| entry(&format!("r{n}"), BurnStatus::Signed, n))
                .collect(),
        };
        assert_eq!(steps_of(&many, now).len(), MAX_PER_ROUND);
        // A week and more after its last signature, a withdrawal is left to `usdcx track`.
        let later = now + time::Duration::days(MAX_AGE_DAYS) + time::Duration::hours(1);
        assert!(steps_of(&log, later).is_empty());
    }

    #[test]
    fn a_cancelled_withdrawal_names_its_command_and_how_to_reclaim() {
        let mut e = entry("r1", BurnStatus::Revoked, 0);
        e.control_command_id = Some("01890a5d-ac96-774b-bcce-b302099a8057".into());
        assert_eq!(
            cancelled_text(&e, "00rv", Some("expired")),
            "withdrawal r1 for CMD-01890a5d-ac96-774b-bcce-b302099a8057 of 10 USDCx was cancelled \
             by Digital Asset (expired); get the USDCx back with `usdcx reclaim --revoked-cid 00rv`"
        );
    }
}
