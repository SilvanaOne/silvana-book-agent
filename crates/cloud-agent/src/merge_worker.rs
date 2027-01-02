//! Merge worker — periodically consolidates holdings via a self-transfer
//! (sender == receiver), at most one merge per instrument and cycle, only while
//! `MERGE_THRESHOLD` is set.
//!
//! Only free holdings are counted and merged: never spent, reserved or stale
//! ones, nor the splitter reserve. What is merged, always the smallest first:
//! - **without a ladder**: above `MERGE_THRESHOLD` holdings; the largest CC
//!   holding stays free meanwhile, and [`MIN_TOKEN_PIECES`] of a token;
//! - **with a ladder** (RFQ V2), the first that applies:
//!   dust below the smallest size, above `MERGE_THRESHOLD` of it;
//!   a size with more than twice its count, down to 1.5 times the count;
//!   holdings too large for every size, above `MERGE_THRESHOLD` of them.
//!
//! No merge takes a size below 1.5 times its count, so it never causes a split,
//! and a split fills a size only up to its count, so it never causes a merge of
//! that size. Every merge leaves fewer holdings, so merges of merged holdings end.
//! Holdings between two sizes, and those that fit two, are left alone.
//!
//! The inputs become ONE output:
//! - **CC** → the v1 `SplitCc` self-consolidation.
//! - **utility / CIP-56** → a `TransferCip56` self-transfer (receiver == sender)
//!   with explicit `input_holding_cids`; the DA Utility registry classifies a
//!   same-owner multi-input transfer as `TxKind_MergeSplit`, and with
//!   `amount == Σ inputs` it yields exactly one output holding, no change. This
//!   uses the cheap TransferFactory path (NOT `AtomicDVPService_SplitHoldings`).

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::collections::HashSet;
use std::fmt;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::anyhow;
use rust_decimal::Decimal;
use tokio::time::Instant;
use tracing::{debug, info, warn};

use agent_logic::config::BaseConfig;
use agent_logic::num::dec_sum;
use agent_logic::shutdown::Shutdown;
use agent_logic::supervise::{self, Policy, Watch};
use agent_logic::{clock, forecast, sync};
use orderbook_proto::ledger::{
    prepare_transaction_request::Params, ExecuteTransactionResponse, PrepareTransactionRequest,
    SplitCcParams, TransferCip56Params, TransactionOperation,
};
use tx_verifier::OperationExpectation;

use crate::accept_settle::outcome_unknown;
use crate::holdings_cache::{CachedHolding, HoldingsCache};
use crate::ledger_client::{self, DAppProviderClient, SubmitOptions};
use crate::split_worker::{band_top, parse_splits, SplitInstrument, SplitTarget};

/// Wait on one merge cycle; a slower cycle keeps running, holding its
/// reservations until its submit ends, and later cycles wait for it.
const MERGE_SUBMIT_DEADLINE: Duration = Duration::from_secs(300);

/// Most inputs of one merge; `MERGE_MAX_AMULETS` can only lower it.
const MAX_MERGE_INPUTS: usize = 90;

/// A size above twice its count, and a token without a ladder, is merged only while this many
/// holdings can go: a merge of few costs almost as much as one of many.
const MIN_SURPLUS: usize = 10;

/// Holdings of a token without a ladder that a merge leaves, for parallel settlements.
const MIN_TOKEN_PIECES: usize = 10;

/// A token younger than this is left out: its registry may not know it yet.
const MIN_TOKEN_AGE_MICROS: i64 = 300_000_000;

/// Least wait from a failed merge to the next one of the same instrument.
const RETRY_AFTER_FAILURE: Duration = Duration::from_secs(3600);

/// One instrument to merge.
struct MergeTarget {
    instrument: SplitInstrument,
    /// The sizes and counts the split worker keeps; empty without RFQ V2.
    ladder: Vec<(Decimal, u32)>,
    state: Mutex<MergeState>,
}

/// What one merge leaves for the next one of its instrument.
#[derive(Default)]
struct MergeState {
    /// Sizes that exceeded twice their count and are not yet down to 1.5 times it.
    draining: HashSet<Decimal>,
    /// After a failed merge: when the next one may start, and its most inputs.
    after_failure: Option<(Instant, usize)>,
}

impl MergeTarget {
    fn new(target: SplitTarget) -> anyhow::Result<Self> {
        let ladder = parse_splits(&target.denominations)?;
        Ok(Self { instrument: target.instrument, ladder, state: Mutex::default() })
    }

    /// The most inputs of a merge now, of the `configured` ones; `None` while it waits after a failure.
    fn max_inputs(&self, configured: usize) -> Option<usize> {
        let most = configured.min(MAX_MERGE_INPUTS);
        match sync::lock(&self.state).after_failure {
            None => Some(most),
            Some((next, half)) => (Instant::now() >= next).then(|| most.min(half)),
        }
    }
}

/// Everything one merge cycle reads.
struct MergeCtx {
    config: BaseConfig,
    cache: Arc<HoldingsCache>,
    targets: Vec<MergeTarget>,
    threshold: usize,
}

/// Spawn the merge worker background task for the given instruments; it
/// restarts if it fails. Without `config.merge_threshold` there is none.
/// An instrument whose ladder is invalid is not merged.
pub fn spawn_merge_worker(
    config: BaseConfig,
    cache: Arc<HoldingsCache>,
    targets: Vec<SplitTarget>,
    shutdown: Shutdown,
) -> anyhow::Result<()> {
    let Some(threshold) = config.merge_threshold else {
        return Ok(());
    };
    let interval = Duration::from_secs(config.merge_poll_interval_sec);
    let targets = targets
        .into_iter()
        .filter_map(|target| {
            let key = target.instrument.key.clone();
            MergeTarget::new(target)
                .inspect_err(|e| warn!("{key}: not merged, bad denominations: {e:#}"))
                .ok()
        })
        .collect();
    let ctx = Arc::new(MergeCtx { config, cache, targets, threshold });
    let s = shutdown.clone();
    supervise::spawn_supervised("merge worker", shutdown, Policy::Restart, move || {
        run(Arc::clone(&ctx), interval, s.clone())
    })?;
    Ok(())
}

/// Whether the network is too busy for work that can wait: it pushed a transaction back a
/// moment ago, or its predicted coefficient counts as overload.
pub(crate) fn network_asks_for_pause() -> bool {
    ledger_client::background_pause_remaining().is_some() || forecast::is_sequencer_overloaded()
}

async fn run(ctx: Arc<MergeCtx>, interval: Duration, shutdown: Shutdown) {
    let keys: Vec<&str> = ctx.targets.iter().map(|t| t.instrument.key.as_str()).collect();
    info!(
        "Merge worker started (threshold={}, max_inputs={}, poll={}s, instruments={:?})",
        ctx.threshold, ctx.config.merge_max_amulets.min(MAX_MERGE_INPUTS), interval.as_secs(), keys
    );

    // Initial delay to let ACS cache populate (cancellable)
    if shutdown.sleep(Duration::from_secs(30)).await {
        info!("Merge worker shutting down");
        return;
    }

    let report = |watch: Watch<()>| match watch {
        Watch::Done(()) => {}
        Watch::Slow => warn!(
            "Merge cycle still running after {}s; its inputs stay reserved until it ends",
            MERGE_SUBMIT_DEADLINE.as_secs()
        ),
        Watch::Busy => debug!("Merge cycle skipped: the previous cycle is still running"),
        Watch::Failed(why) => warn!("Merge cycle failed: {why}"),
    };
    let cycle = || {
        let ctx = Arc::clone(&ctx);
        let shutdown = shutdown.clone();
        async move { merge_cycle(&ctx, &shutdown, network_asks_for_pause).await }
    };
    supervise::run_watched("merge cycle", MERGE_SUBMIT_DEADLINE, interval, &shutdown, report, cycle).await;
    info!("Merge worker shutting down");
}

/// One merge at most per instrument; none once `paused` says so.
async fn merge_cycle(ctx: &MergeCtx, shutdown: &Shutdown, paused: impl Fn() -> bool) {
    // One client per cycle, created lazily on the first instrument that
    // actually merges (most cycles merge nothing).
    let mut client: Option<DAppProviderClient> = None;
    for target in &ctx.targets {
        if shutdown.is_shutting_down() {
            break;
        }
        if paused() {
            debug!("Merge cycle stopped: the network asks for a pause");
            break;
        }
        if let Err(e) = check_and_merge_instrument(ctx, target, &mut client).await {
            warn!("Merge {} failed: {:#}", target.instrument.key, e);
        }
    }
}

/// Why holdings are merged.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Reason {
    Dust,
    /// More than twice the count of this size.
    Surplus(Decimal),
    /// Too large for every size.
    Oversized,
    /// Too many holdings of an instrument without sizes.
    AboveThreshold,
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Dust => f.write_str("dust"),
            Self::Surplus(size) => write!(f, "surplus of size {size}"),
            Self::Oversized => f.write_str("oversized"),
            Self::AboveThreshold => f.write_str("above threshold"),
        }
    }
}

/// The next merge of one instrument, of its `free` holdings (ascending by amount); see the
/// module's rules.
///
/// A token merges only once the ledger's creation time shows that it is old enough. While the
/// ledger service gives no times at all, its dust is merged without one.
fn plan_merge(
    free: &[CachedHolding],
    is_cc: bool,
    ladder: &[(Decimal, u32)],
    threshold: usize,
    max_inputs: usize,
    now_micros: i64,
    draining: &mut HashSet<Decimal>,
) -> Option<(Reason, Vec<CachedHolding>)> {
    let old = |h: &CachedHolding| {
        is_cc || h.created_at_micros.is_some_and(|at| now_micros.saturating_sub(at) >= MIN_TOKEN_AGE_MICROS)
    };
    let smallest = |reason: Reason, pieces: &[&CachedHolding], n: usize| {
        let n = n.min(max_inputs);
        (n >= 2).then(|| (reason, pieces.iter().take(n).map(|h| (*h).clone()).collect()))
    };
    let Some(floor) = ladder.iter().map(|(size, _)| *size).min() else {
        let pieces: Vec<&CachedHolding> = free.iter().filter(|h| old(h)).collect();
        let surplus = pieces.len().saturating_sub(if is_cc { 1 } else { MIN_TOKEN_PIECES });
        if pieces.len() <= threshold || (!is_cc && surplus < MIN_SURPLUS) {
            return None;
        }
        return smallest(Reason::AboveThreshold, &pieces, surplus);
    };

    let timeless = free.iter().all(|h| h.created_at_micros.is_none());
    let dust: Vec<&CachedHolding> = free.iter().filter(|h| h.amount < floor && (timeless || old(h))).collect();
    if dust.len() > threshold
        && let Some(merge) = smallest(Reason::Dust, &dust, dust.len())
    {
        return Some(merge);
    }

    let fits = |h: &CachedHolding, size: Decimal| h.amount >= size && h.amount < band_top(size);
    for (size, count) in ladder {
        let count = *count as usize;
        // A holding that fits two sizes may be needed for the other one
        let pieces: Vec<&CachedHolding> = free
            .iter()
            .filter(|h| fits(h, *size) && old(h) && ladder.iter().filter(|(s, _)| fits(h, *s)).count() == 1)
            .collect();
        let surplus = pieces.len().saturating_sub(count.saturating_add(count.div_ceil(2)));
        if surplus < MIN_SURPLUS {
            draining.remove(size);
        } else if pieces.len() > count.saturating_mul(2) {
            draining.insert(*size);
        }
        if draining.contains(size)
            && let Some(merge) = smallest(Reason::Surplus(*size), &pieces, surplus)
        {
            return Some(merge);
        }
    }

    let top = ladder.iter().map(|(size, _)| band_top(*size)).max()?;
    let oversized: Vec<&CachedHolding> = free.iter().filter(|h| h.amount >= top && old(h)).collect();
    if oversized.len() <= threshold {
        return None;
    }
    smallest(Reason::Oversized, &oversized, oversized.len())
}

/// Merge this instrument once if it needs it; whether it did.
async fn check_and_merge_instrument(
    ctx: &MergeCtx,
    target: &MergeTarget,
    client: &mut Option<DAppProviderClient>,
) -> anyhow::Result<bool> {
    let (config, cache, inst) = (&ctx.config, &ctx.cache, &target.instrument);
    let Some(max_inputs) = target.max_inputs(config.merge_max_amulets) else {
        return Ok(false);
    };
    // Ascending by amount, splitter reserve excluded
    let free = cache.get_selectable(&inst.key, true).await;
    let planned = plan_merge(
        &free,
        inst.is_cc,
        &target.ladder,
        ctx.threshold,
        max_inputs,
        clock::now_micros_i64(),
        &mut sync::lock(&target.state).draining,
    );
    let Some((reason, to_merge)) = planned else {
        return Ok(false);
    };
    let merge_count = to_merge.len();
    let total_amount = dec_sum(to_merge.iter().map(|a| a.amount)).ok_or_else(|| {
        anyhow!("total of {} {} holdings is out of range", merge_count, inst.key)
    })?;
    let cids: Vec<String> = to_merge.iter().map(|a| a.contract_id.clone()).collect();

    // Lazily create (and reuse) the ledger client for this cycle, before
    // reserving, so a failed connect leaves nothing reserved.
    if client.is_none() {
        *client = Some(
            DAppProviderClient::new(
                &config.orderbook_grpc_url,
                &config.party_id,
                &config.role,
                &config.private_key,
                config.token_ttl_secs,
                Some(config.node_name.as_str()),
                &config.ledger_service_public_key,
                Some(config.connection_timeout_secs),
                Some(config.request_timeout_secs),
            )
            .await?,
        );
    }
    let Some(client) = client.as_mut() else {
        return Err(anyhow!("no ledger client for the merge of {}", inst.key));
    };

    // Reserve the inputs so no other selection (split worker, settlement) grabs
    // them mid-flight. All-or-nothing. They stay reserved if this task dies.
    let job_id = format!("merge-{}-{}", inst.key, clock::now_millis());
    if !cache.reserve_split(&cids, &job_id).await {
        return Err(anyhow!(
            "Failed to reserve {} holdings for merge of {}", merge_count, inst.key
        ));
    }

    // Build the self-consolidation op: CC via SplitCc, utility via a
    // self-transfer (receiver == sender) with amount == Σ inputs → one output.
    let amount_str = total_amount.to_string();
    let (request, expectation) = if inst.is_cc {
        (
            PrepareTransactionRequest {
                operation: TransactionOperation::SplitCc as i32,
                params: Some(Params::SplitCc(SplitCcParams {
                    output_amounts: vec![amount_str.clone()],
                    amulet_cids: cids.clone(),
                })),
                request_signature: None,
                controller_command: None,
            },
            OperationExpectation::SplitCc {
                party: config.party_id.clone(),
                output_amounts: vec![amount_str.clone()],
                amulet_cids: cids.clone(),
                dso_party: crate::named_party(&config.dso_party),
            },
        )
    } else {
        (
            PrepareTransactionRequest {
                operation: TransactionOperation::TransferCip56 as i32,
                params: Some(Params::TransferCip56(TransferCip56Params {
                    instrument_id: inst.on_chain_id.clone(),
                    instrument_admin: inst.admin.clone(),
                    receiver_party: config.party_id.clone(), // self-transfer = merge
                    amount: amount_str.clone(),
                    reference: None,
                    input_holding_cids: cids.clone(),
                    // Ignored: explicit cids take the pass-through path.
                    max_input_holdings: None,
                    direct_only: false,
                })),
                request_signature: None,
                controller_command: None,
            },
            OperationExpectation::TransferCip56 {
                sender_party: config.party_id.clone(),
                receiver_party: config.party_id.clone(),
                instrument_id: inst.on_chain_id.clone(),
                instrument_admin: inst.admin.clone(),
                amount: amount_str.clone(),
                command_id: None,
                input_holding_cids: cids.clone(),
            },
        )
    };

    // One attempt: the inputs are fixed, so a retry would only load the network
    let options = SubmitOptions { max_retries: 1, pre_sign: None };
    let result = client
        .submit_transaction_guarded(request, &expectation, false, false, false, options)
        .await;
    finish_merge(cache, target, reason, &cids, total_amount, result).await?;
    Ok(true)
}

/// Record how a merge of `cids` ended, in the cache and for the next merge of this instrument.
async fn finish_merge(
    cache: &HoldingsCache,
    target: &MergeTarget,
    reason: Reason,
    cids: &[String],
    total: Decimal,
    result: anyhow::Result<ExecuteTransactionResponse>,
) -> anyhow::Result<()> {
    let key = &target.instrument.key;
    match result {
        Ok(resp) => {
            // Consume the inputs; the single merged output re-enters via the ACS
            // refresh / updates watcher (same as the split worker — the response
            // carries no amounts for the atomic-free path).
            cache.mark_consumed(cids, &resp.update_id).await;
            cache.record_pending_split(key, &[(total, 1)]).await;
            sync::lock(&target.state).after_failure = None;
            info!("Merged {} {} holdings ({}), {} in total → update_id={}", cids.len(), key, reason, total, resp.update_id);
            Ok(())
        }
        Err(e) => {
            // Only a refusal before the signature proves that the inputs are untouched
            if ledger_client::is_presign_refusal(&e) {
                cache.release_reservations(cids).await;
            } else {
                cache.hold_until_refresh(cids, outcome_unknown(&e)).await;
            }
            let half = (cids.len() / 2).max(2);
            sync::lock(&target.state).after_failure = Some((clock::deadline_after(RETRY_AFTER_FAILURE), half));
            Err(e.context(format!(
                "{} holdings ({reason}); the next merge has at most {half}, in {} minutes at the earliest",
                cids.len(),
                RETRY_AFTER_FAILURE.as_secs() / 60
            )))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::split_worker::{cap_split_outputs, fund_splits, ladder_overfull, plan_ladder_refill, MAX_SPLIT_OUTPUTS_PER_TX};
    use crate::test_util::{Fake, FakeLedger, LogBuf};

    const USDC: &str = "reg::USDC";
    /// The time of the planner's tests, in microseconds; the other tests have the real one.
    const NOW: i64 = 1_800_000_000_000_000;
    const OLD: Option<i64> = Some(NOW - MIN_TOKEN_AGE_MICROS);

    fn piece(cid: String, amount: Decimal, created_at_micros: Option<i64>) -> CachedHolding {
        CachedHolding {
            contract_id: cid,
            template_id: "T".to_string(),
            instrument: USDC.to_string(),
            amount,
            created_event_blob: None,
            synchronizer_id: "sync".to_string(),
            created_at_micros,
            discovered_at: std::time::Instant::now(),
        }
    }

    /// `count` holdings of each amount, ascending by amount.
    fn pieces(spec: &[(&str, usize)], created_at_micros: Option<i64>) -> Vec<CachedHolding> {
        let mut out = Vec::new();
        for (amount, count) in spec {
            for i in 0..*count {
                out.push(piece(format!("{amount}-{i}"), amount.parse().unwrap(), created_at_micros));
            }
        }
        out.sort_by_key(|h| h.amount);
        out
    }

    fn ladder(specs: &[&str]) -> Vec<(Decimal, u32)> {
        parse_splits(&specs.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
    }

    /// The reason and the amounts of a token's first merge.
    fn plan(free: &[CachedHolding], specs: &[&str], threshold: usize, max: usize) -> Option<(Reason, Vec<Decimal>)> {
        plan_merge(free, false, &ladder(specs), threshold, max, NOW, &mut HashSet::new())
            .map(|(reason, inputs)| (reason, inputs.iter().map(|h| h.amount).collect()))
    }

    fn amount(n: u32) -> Decimal {
        Decimal::from(n)
    }

    #[test]
    fn sizes_up_to_twice_their_count_and_dust_up_to_the_threshold_stay() {
        let free = pieces(&[("50", 100), ("150", 200)], OLD);
        assert_eq!(plan(&free, &["150x100"], 100, 90), None);
    }

    #[test]
    fn dust_above_the_threshold_is_merged_and_nothing_else() {
        let free = pieces(&[("50", 120), ("150", 200)], OLD);
        assert_eq!(plan(&free, &["150x100"], 100, 10), Some((Reason::Dust, vec![amount(50); 10])));
    }

    #[test]
    fn without_sizes_the_smallest_holdings_above_the_threshold_are_merged() {
        let all: Vec<(String, usize)> = (1..=150).map(|i| (i.to_string(), 1)).collect();
        let all: Vec<(&str, usize)> = all.iter().map(|(a, n)| (a.as_str(), *n)).collect();
        let smallest: Vec<Decimal> = (1..=10).map(amount).collect();
        assert_eq!(plan(&pieces(&all, OLD), &[], 100, 10), Some((Reason::AboveThreshold, smallest)));
        assert_eq!(plan(&pieces(&all[..100], OLD), &[], 100, 10), None);
    }

    #[test]
    fn a_token_without_sizes_keeps_ten_pieces_and_canton_coin_need_not() {
        let merged = |n: usize, is_cc: bool| {
            let free = pieces(&[("5", n)], OLD);
            plan_merge(&free, is_cc, &[], 5, 90, NOW, &mut HashSet::new()).map_or(0, |(_, inputs)| inputs.len())
        };
        assert_eq!((merged(40, false), merged(20, false), merged(19, false)), (30, 10, 0));
        assert_eq!((merged(40, true), merged(11, true)), (39, 10));
    }

    #[test]
    fn a_surplus_of_1369_pieces_of_a_size_with_count_120_ends_at_180() {
        let mut free = pieces(&[("7500", 1369)], OLD);
        let target = target(&["7500x120"]);
        let (max, mut draining, mut merges) = (target.max_inputs(100).unwrap(), HashSet::new(), 0);
        while let Some((reason, inputs)) = plan_merge(&free, false, &target.ladder, 200, max, NOW, &mut draining) {
            assert_eq!(reason, Reason::Surplus(amount(7500)));
            assert!((2..=90).contains(&inputs.len()));
            free.drain(..inputs.len());
            merges += 1;
            assert!(merges < 100, "the merges do not end");
        }
        assert_eq!(free.len(), 180);
        assert_eq!(merges, 14);
    }

    #[test]
    fn a_surplus_is_merged_only_above_twice_the_count_and_if_ten_pieces_can_go() {
        let merged = |n: usize, spec: &str| plan(&pieces(&[("100", n)], OLD), &[spec], 200, 90).map_or(0, |(_, i)| i.len());
        assert_eq!((merged(240, "100x120"), merged(241, "100x120")), (0, 61));
        // 1.5 times an odd count is rounded up: 5 keeps 8
        assert_eq!((merged(17, "100x5"), merged(18, "100x5")), (0, 10));
    }

    #[test]
    fn a_piece_that_fits_two_sizes_is_left_alone() {
        let specs = ["100x2", "150x2"];
        assert_eq!(plan(&pieces(&[("160", 60)], OLD), &specs, 200, 90), None);
        let free = pieces(&[("120", 60), ("160", 60)], OLD);
        assert_eq!(plan(&free, &specs, 200, 90), Some((Reason::Surplus(amount(100)), vec![amount(120); 57])));
    }

    #[test]
    fn pieces_too_large_for_every_size_are_merged_above_the_threshold() {
        let specs = ["1000x5", "100x5"];
        // 300 lies between the sizes: no dust, no size, not too large
        let free = pieces(&[("300", 90), ("2000", 60), ("2500", 41)], OLD);
        let (reason, inputs) = plan(&free, &specs, 100, 90).unwrap();
        assert_eq!((reason, inputs.len(), inputs[59], inputs[60]), (Reason::Oversized, 90, amount(2000), amount(2500)));
        assert_eq!(plan(&free, &specs, 101, 90), None);
    }

    // The registry may not know a token's holding for some minutes, and refuses it then
    #[test]
    fn a_token_merges_only_when_its_creation_is_known_and_five_minutes_ago() {
        let too_new = [None, Some(NOW - MIN_TOKEN_AGE_MICROS + 1), Some(NOW), Some(NOW + 1_000_000), Some(i64::MAX)];
        for (specs, held) in [(vec![], "5"), (vec!["5x5"], "5"), (vec!["1x5"], "5"), (vec!["9x5"], "5")] {
            assert!(plan(&pieces(&[(held, 50)], OLD), &specs, 20, 90).is_some(), "{specs:?}");
            for created in too_new {
                let free = pieces(&[(held, 50)], created);
                let as_before = specs == ["9x5"] && created.is_none();
                assert_eq!(plan(&free, &specs, 20, 90).is_some(), as_before, "{specs:?} {created:?}");
                let coins = plan_merge(&free, true, &ladder(&specs), 20, 90, NOW, &mut HashSet::new());
                assert!(coins.is_some(), "Canton Coin has no registry: {specs:?} {created:?}");
            }
        }
    }

    // The updates watcher adds holdings without a time; the next refresh brings it
    #[test]
    fn dust_without_a_time_is_new_once_the_ledger_gives_times() {
        let mut free = pieces(&[("1", 30)], None);
        free.extend(pieces(&[("2", 30)], OLD));
        assert_eq!(plan(&free, &["9x5"], 20, 90), Some((Reason::Dust, vec![amount(2); 30])));
    }

    fn target(specs: &[&str]) -> MergeTarget {
        MergeTarget::new(SplitTarget {
            instrument: SplitInstrument::new("USDC".into(), "reg".into()),
            denominations: specs.iter().map(|s| s.to_string()).collect(),
        })
        .unwrap()
    }

    // Without its sizes, its holdings would be merged by their number, those of the ladder too
    #[test]
    fn an_instrument_with_an_invalid_ladder_is_no_target() {
        for bad in ["100", "0x5", "100xfive"] {
            let denominations = vec!["150x100".to_string(), bad.to_string()];
            assert!(MergeTarget::new(SplitTarget { instrument: SplitInstrument::cc(), denominations }).is_err(), "{bad}");
        }
    }

    fn done(update_id: &str) -> anyhow::Result<ExecuteTransactionResponse> {
        Ok(ExecuteTransactionResponse { success: true, update_id: update_id.into(), ..Default::default() })
    }

    /// A cache with `amounts` as free holdings, reserved for a merge.
    async fn reserved(amounts: usize) -> (Arc<HoldingsCache>, Vec<String>) {
        let cache = HoldingsCache::new(false);
        let held = pieces(&[("5", amounts)], OLD);
        let cids: Vec<String> = held.iter().map(|h| h.contract_id.clone()).collect();
        cache.add_created(held).await;
        assert!(cache.reserve_split(&cids, "merge").await);
        (cache, cids)
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_merge_halves_the_next_one_and_delays_it_by_an_hour() {
        let target = target(&[]);
        assert_eq!((target.max_inputs(1000), target.max_inputs(10)), (Some(90), Some(10)));
        for (tried, half) in [(90, 45), (45, 22), (3, 2), (2, 2)] {
            let (cache, cids) = reserved(tried).await;
            let failed = finish_merge(&cache, &target, Reason::Dust, &cids, amount(5), Err(anyhow!("refused"))).await;
            assert!(failed.is_err());
            tokio::time::advance(Duration::from_secs(3599)).await;
            assert_eq!(target.max_inputs(100), None);
            tokio::time::advance(Duration::from_secs(1)).await;
            assert_eq!(target.max_inputs(100), Some(half));
        }
        let (cache, cids) = reserved(2).await;
        finish_merge(&cache, &target, Reason::Dust, &cids, amount(10), done("u-1")).await.unwrap();
        assert_eq!(target.max_inputs(100), Some(90));
    }

    // Any INACTIVE_CONTRACTS used to mark all inputs as spent, and other failures freed them at once
    #[tokio::test]
    async fn a_failed_merge_holds_its_inputs_until_a_refresh_shows_what_is_left() {
        for (error, may_commit) in [
            ("INACTIVE_CONTRACTS after 1 attempts: x", false),
            ("EXECUTE_OUTCOME_UNKNOWN: earlier execute c may still commit: x", true),
            ("Command already submitted (DUPLICATE_COMMAND): x", true),
            ("PrepareTransaction RPC failed (Unavailable): x", false),
        ] {
            let (cache, cids) = reserved(3).await;
            let result = finish_merge(&cache, &target(&[]), Reason::Dust, &cids, amount(15), Err(anyhow!(error))).await;
            assert!(format!("{:#}", result.unwrap_err()).ends_with(error));
            assert_eq!(cache.stats(USDC).await, (3, 0, 3, 0), "held, not spent: {error}");
            std::thread::sleep(Duration::from_millis(2));
            let started = std::time::Instant::now();
            let left = pieces(&[("5", 2)], OLD).into_iter().map(|h| CachedHolding { discovered_at: started, ..h });
            cache.refresh_from_acs_snapshot(left.collect(), started).await;
            let still_held = if may_commit { (2, 0, 2, 0) } else { (2, 0, 0, 2) };
            assert_eq!(cache.stats(USDC).await, still_held, "{error}");
        }
    }

    #[tokio::test]
    async fn a_refusal_before_the_signature_frees_the_inputs_at_once() {
        let (cache, cids) = reserved(3).await;
        let refusal = crate::control::intent::ContentRefusal::Unmodelled(vec!["Foo:Bar".into()]);
        let result = finish_merge(&cache, &target(&[]), Reason::Dust, &cids, amount(15), Err(refusal.into())).await;
        assert!(result.is_err());
        assert_eq!(cache.stats(USDC).await, (3, 0, 0, 3));
    }

    #[tokio::test]
    async fn a_merge_logs_one_line_with_its_number_reason_and_update() {
        for (reason, text) in [
            (Reason::Dust, "(dust)"),
            (Reason::Surplus(amount(7500)), "(surplus of size 7500)"),
            (Reason::Oversized, "(oversized)"),
            (Reason::AboveThreshold, "(above threshold)"),
        ] {
            let (cache, cids) = reserved(3).await;
            let logs = LogBuf::default();
            let guard = logs.capture(tracing::Level::INFO);
            finish_merge(&cache, &target(&[]), reason, &cids, amount(15), done("u-7")).await.unwrap();
            drop(guard);
            assert_eq!(logs.count("\n"), 1);
            assert_eq!(logs.count(&format!("Merged 3 {USDC} holdings {text}, 15 in total → update_id=u-7")), 1);
            assert_eq!(cache.stats(USDC).await.1, 3, "spent");
        }
    }

    fn context(config: BaseConfig, cache: &Arc<HoldingsCache>, threshold: usize) -> MergeCtx {
        MergeCtx { config, cache: Arc::clone(cache), targets: vec![target(&["100x5"])], threshold }
    }

    /// The largest is the splitter's reserve.
    async fn cache_with(amounts: &[&str]) -> Arc<HoldingsCache> {
        let cache = HoldingsCache::new(true);
        cache.add_created(pieces(&amounts.iter().map(|a| (*a, 1)).collect::<Vec<_>>(), None)).await;
        cache
    }

    // The fake ledger's answer to the prepare is unsigned, so the merge fails there
    #[tokio::test]
    async fn a_cycle_sends_nothing_during_a_pause_and_tries_a_merge_once() {
        let ledger = FakeLedger::start(Fake::Answer).await;
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = ledger.url.clone();
        config.merge_max_amulets = 100;
        let cache = cache_with(&["1", "2", "3", "4"]).await;
        let (ctx, shutdown) = (context(config, &cache, 1), Shutdown::new());
        let cycle = async |paused: bool| {
            tokio::time::timeout(Duration::from_secs(30), merge_cycle(&ctx, &shutdown, || paused)).await.unwrap();
        };

        cycle(true).await;
        assert_eq!((ledger.connections(), cache.stats(USDC).await.2), (0, 0));
        cycle(false).await;
        assert_eq!((ledger.calls("PrepareTransaction"), cache.stats(USDC).await), (1, (4, 0, 3, 1)));
        // Free again, but the next merge waits
        cache.release_reservations(&["1-0".into(), "2-0".into(), "3-0".into()]).await;
        cycle(false).await;
        assert_eq!((ledger.calls("PrepareTransaction"), cache.stats(USDC).await.3), (1, 4));
        ledger.stop().await;
    }

    // An out-of-range total fails before anything is reserved
    #[tokio::test]
    async fn an_out_of_range_total_fails_before_reserving() {
        let cache = HoldingsCache::new(false);
        cache.add_created(pieces(&[("50000000000000000000000000000", 20)], Some(0))).await;
        let mut ctx = context(BaseConfig::test_minimal().unwrap(), &cache, 1);
        ctx.config.merge_max_amulets = 10;
        ctx.targets = vec![target(&[])];
        let err = check_and_merge_instrument(&ctx, &ctx.targets[0], &mut None).await.unwrap_err();
        assert!(err.to_string().contains("out of range"), "{err}");
        assert_eq!(cache.stats(USDC).await.2, 0);
    }

    // While the client connects, the inputs stay free for other selections
    #[tokio::test]
    async fn nothing_is_reserved_while_the_client_connects() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = format!("https://127.0.0.1:{}", listener.local_addr().unwrap().port());
        config.merge_max_amulets = 10;
        let cache = cache_with(&["1", "2", "3"]).await;
        let ctx = context(config, &cache, 1);
        let task = tokio::spawn(async move {
            check_and_merge_instrument(&ctx, &ctx.targets[0], &mut None).await.map(|_| ())
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!task.is_finished(), "the TLS handshake stalls");
        assert_eq!(cache.stats(USDC).await.2, 0);
        task.abort();
        drop(listener);
    }

    #[test]
    fn only_a_threshold_starts_the_worker_and_outside_a_runtime_that_is_an_error() {
        let spawn = |threshold: Option<usize>| {
            let mut config = BaseConfig::test_minimal().unwrap();
            config.merge_threshold = threshold;
            let targets = vec![SplitTarget::without_ladder(SplitInstrument::cc())];
            spawn_merge_worker(config, HoldingsCache::new(false), targets, Shutdown::new())
        };
        assert!(spawn(None).is_ok(), "nothing to start");
        assert!(spawn(Some(200)).is_err());
    }

    /// What the split worker would split off its reserve now, and the reserve.
    async fn plan_split(cache: &HoldingsCache, sizes: &[(Decimal, u32)], divisor: u32) -> Option<(CachedHolding, Vec<(Decimal, u32)>)> {
        let mut haves = Vec::new();
        for (size, _) in sizes {
            haves.push(cache.count_in_band(USDC, *size, band_top(*size)).await);
        }
        let deficits = plan_ladder_refill(sizes, &haves, divisor);
        if deficits.is_empty() || ladder_overfull(sizes, &haves) {
            return None;
        }
        let reserve = cache.splitter_reserve(USDC).await?;
        let splits = cap_split_outputs(&fund_splits(reserve.amount, deficits), MAX_SPLIT_OUTPUTS_PER_TX);
        let free = cache.reserve_split(std::slice::from_ref(&reserve.contract_id), "split").await;
        (free && !splits.is_empty()).then_some((reserve, splits))
    }

    /// Free holdings per size that fit this size only.
    fn free_per_size(free: &[CachedHolding], sizes: &[(Decimal, u32)]) -> Vec<usize> {
        let fits = |h: &CachedHolding, size: Decimal| h.amount >= size && h.amount < band_top(size);
        let only = |h: &CachedHolding, size: Decimal| fits(h, size) && sizes.iter().filter(|(s, _)| fits(h, *s)).count() == 1;
        sizes.iter().map(|(size, _)| free.iter().filter(|h| only(h, *size)).count()).collect()
    }

    // A merge that took what the split worker keeps, or whose output is merged again and again,
    // would never come to rest
    #[tokio::test]
    async fn merging_and_splitting_come_to_rest_on_any_inventory() {
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = move |n: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % n
        };
        let (mut merges, mut splits, mut surpluses, mut oversized, mut both) = (0, 0, 0, 0, 0);
        for case in 0..400 {
            let mut sizes: Vec<(Decimal, u32)> = Vec::new();
            for _ in 0..=random(4) {
                let size = amount([10, 15, 25, 50, 100, 170, 1000, 5000][random(8) as usize]);
                if !sizes.iter().any(|(s, _)| *s == size) {
                    sizes.push((size, 1 + random(20) as u32));
                }
            }
            let (threshold, max, divisor) = (random(30) as usize, 2 + random(89) as usize, 1 + random(5) as u32);
            let (smallest, largest) = (sizes.iter().map(|s| s.0).min().unwrap(), sizes.iter().map(|s| s.0).max().unwrap());
            let cache = HoldingsCache::new(true);
            let (mut held, mut quoted) = (Vec::new(), Vec::new());
            // Few holdings, or none of some sizes, give the splitter work
            let (most, stocked) = ([20, 100, 300][random(3) as usize], 1 + random(sizes.len() as u64));
            for i in 0..random(most) {
                let percent = Decimal::new(1 + random(99) as i64, 2);
                let size = sizes[random(stocked) as usize].0;
                let of = match random(4) {
                    0 => smallest * percent,
                    1 => largest * (amount(2) + amount(random(40) as u32) * percent),
                    _ => size + size * percent * amount(random(2) as u32),
                };
                held.push(piece(format!("c{i}"), of, OLD));
                if random(5) == 0 {
                    quoted.push(format!("c{i}"));
                }
            }
            let total: Decimal = held.iter().map(|h| h.amount).sum();
            cache.add_created(held).await;
            let expires = std::time::Instant::now() + Duration::from_secs(3600);
            assert!(cache.reserve_v2(&quoted, "q", expires).await);

            let (mut draining, mut next, mut steps) = (HashSet::new(), 0, 0);
            let before = (merges, splits);
            loop {
                let mut changed = false;
                let free = cache.get_selectable(USDC, true).await;
                if let Some((reason, inputs)) = plan_merge(&free, false, &sizes, threshold, max, NOW, &mut draining) {
                    assert!((2..=max).contains(&inputs.len()), "case {case}");
                    let cids: Vec<String> = inputs.iter().map(|h| h.contract_id.clone()).collect();
                    let reserve = cache.splitter_reserve(USDC).await.unwrap().contract_id;
                    assert!(!cids.iter().any(|c| quoted.contains(c) || *c == reserve), "case {case}");
                    cache.mark_consumed(&cids, "merge").await;
                    let left = cache.get_selectable(USDC, true).await;
                    for ((before, after), (size, count)) in
                        free_per_size(&free, &sizes).into_iter().zip(free_per_size(&left, &sizes)).zip(&sizes)
                    {
                        let kept = (*count as usize * 3).div_ceil(2);
                        assert!(after == before || after >= kept, "case {case}: {before} of {size}x{count} became {after}");
                    }
                    let output = inputs.iter().map(|h| h.amount).sum();
                    cache.add_created(vec![piece(format!("m{next}"), output, OLD)]).await;
                    match reason {
                        Reason::Surplus(_) => surpluses += 1,
                        Reason::Oversized => oversized += 1,
                        _ => {}
                    }
                    (next, merges, changed) = (next + 1, merges + 1, true);
                }
                if let Some((reserve, parts)) = plan_split(&cache, &sizes, divisor).await {
                    cache.mark_consumed(std::slice::from_ref(&reserve.contract_id), "split").await;
                    let mut change = reserve.amount;
                    for (size, count) in parts {
                        for _ in 0..count {
                            cache.add_created(vec![piece(format!("s{next}"), size, OLD)]).await;
                            (next, change) = (next + 1, change - size);
                        }
                    }
                    cache.add_created(vec![piece(format!("s{next}"), change, OLD)]).await;
                    (next, splits, changed) = (next + 1, splits + 1, true);
                } else if let Some(reserve) = cache.splitter_reserve(USDC).await
                    && !quoted.contains(&reserve.contract_id)
                {
                    cache.release_reservations(&[reserve.contract_id]).await;
                }
                if !changed {
                    break;
                }
                steps += 1;
                assert!(steps < 1000, "case {case}: merging and splitting alternate: {sizes:?}");
            }
            both += usize::from(merges > before.0 && splits > before.1);
            let (_, _, rest) = cache.holdings_for_instrument(USDC).await;
            assert_eq!(rest.iter().map(|(a, _)| *a).sum::<Decimal>(), total, "case {case}");
        }
        // Each kind of step took part
        assert!(
            merges > 200 && splits > 50 && surpluses > 20 && oversized > 20 && both > 20,
            "{merges} {splits} {surpluses} {oversized} {both}"
        );
    }
}
