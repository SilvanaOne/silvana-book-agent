//! Settlement execution for the orderbook agent
//!
//! Uses an event-driven architecture: polls GetSettlementStatus for each active
//! settlement to get the server-computed NextAction, then dispatches to the
//! appropriate handler.
//!
//! The executor is generic over `SettlementBackend`, allowing different
//! implementations for direct ledger access vs. cloud proxy.
//!
//! Settlements advance in parallel via tokio::spawn, bounded by a semaphore.
//! Each spawned task receives cloned deps and returns AdvanceResult via oneshot.
//! The main thread applies results to active_settlements.
//!
//! Flow: ProposalCreated → preconfirm → poll NextAction
//!       → PAY_DVP_FEE → pay fee
//!       → CREATE_DVP → propose DVP (buyer)
//!       → ACCEPT_DVP → accept DVP (seller)
//!       → PAY_ALLOC_FEE → pay fee
//!       → ALLOCATE → allocate tokens + save disclosed contracts
//!       → WAIT → sleep (counterparty's turn)
//!       → NONE → done (settled/failed/cancelled)

use anyhow::Result;
use async_trait::async_trait;
use futures::future::join_all;
use indexmap::{IndexMap, IndexSet};
use rust_decimal::Decimal;
use rust_decimal::prelude::ToPrimitive;
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, Semaphore};
use tracing::{debug, error, info, warn};

use orderbook_proto::{
    orderbook::{SettlementProposal, SettlementStatus, SettlementUpdate, settlement_update::EventType},
    DvpStepStatusEnum, GetSettlementStatusResponse, NextAction,
    RecordSettlementEventRequest, SettlementEventType, SettlementEventResult, RecordedByRole,
};

use crate::clock;
use crate::client::OrderbookClient;
use crate::config::{BaseConfig, UNRESOLVED_INSTRUMENT};
use crate::liquidity::{self, LiquidityManager};
use crate::order_tracker::{OrderTracker, TermsCheck, VerifyResult};
use crate::rpc_client::OrderbookRpcClient;
use crate::runner::{AcceptedRfqTrade, QuotedTrade};
use crate::shutdown::Shutdown;
use crate::supervise::try_spawn;
use crate::sync;
use crate::types::{AdvanceResult, CidWaitingType, FailedSettlement, SettlementStage, SettlementState};

/// Outcome of the server-side user-order verification (Path B of proposal
/// verification). `LookupFailed` is deliberately distinct from `Rejected`:
/// an infrastructure failure (server unreachable, or the market gated as
/// not_found by the inactive-market invisibility change) carries NO verdict
/// about the trade and must never trigger a proposal reject — the proposal is
/// held instead, to be retried or cleaned up by the server's expiry cancel.
#[derive(Debug)]
enum UserOrderVerdict {
    Verified(u64),
    Rejected(String),
    LookupFailed(String),
}

/// Result from a settlement step operation
#[derive(Debug, Clone)]
pub struct StepResult {
    pub contract_id: String,
    pub update_id: String,
    pub traffic_total: u64,
    /// CC an off-chain fee payment debited from prepaid, as the server stated it.
    pub fee_cc: Option<Decimal>,
}

/// Maximum number of spawn-loop iterations that may actually spawn a task in a
/// single `advance_all_settlements` call. Bounds worst-case spawn-loop cost
/// when `failed_settlements` is empty (post-restart) or when many cooldowns
/// expire simultaneously. Remaining proposals are picked up by the next 2s
/// `collect_and_readvance` tick.
const MAX_ADVANCE_SPAWNS_PER_CYCLE: usize = 50;

/// Advance cadence for proposals already past their deadline. Their retry/Wait
/// cooldowns are capped to this in `apply_result`, and the backoff bypass in
/// `advance_all_settlements` only cuts short cooldowns LONGER than this — so an
/// expired proposal is advanced (and its reservation released by the deadline
/// watchdog) within ~30s, without the 2s-tick hammering a full bypass would
/// cause, and without burning through retries in seconds during an RPC outage.
const EXPIRED_RETRY_SECS: u64 = 30;

/// Consecutive Waits (about 3.5 min of cooldown) after which a stalled proposal is reported once at INFO.
const STILL_WAITING_REPORT: u32 = 4;

/// Stream-touched proposals spawned without start jitter; the rest are staggered.
const STREAM_IMMEDIATE_SPAWNS: usize = 4;

/// Upper bound for one on-chain contract sync.
const SYNC_CONTRACTS_TIMEOUT: Duration = Duration::from_secs(60);

/// Minimum spacing of on-chain syncs while no proposal is waiting for a CID.
const SYNC_MIN_INTERVAL: Duration = Duration::from_secs(15);

/// Poll re-feed delay for a held proposal; doubles per hold up to `HOLD_MAX`.
const HOLD_INITIAL: Duration = Duration::from_secs(30);
const HOLD_MAX: Duration = Duration::from_secs(300);

/// Poll re-feed delay for a proposal waiting for a CC refresh.
const CC_RECHECK: Duration = Duration::from_secs(5);

/// Bound on waiting for in-flight settlement tasks at shutdown; the rest are aborted.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(300);

/// Bound on collecting the drained tasks' results at shutdown.
const COLLECT_AT_DRAIN_TIMEOUT: Duration = Duration::from_secs(10);

/// A settlement step still running after this long is logged; it is never cut short.
#[cfg(not(test))]
const STEP_SLOW_AFTER: Duration = Duration::from_secs(300);
/// Short in unit tests, so a step can outlive it in real time.
#[cfg(test)]
const STEP_SLOW_AFTER: Duration = Duration::from_millis(100);

/// Most stream updates taken into one batch.
pub const STREAM_BATCH_MAX: usize = 64;

/// Time budget for handling one stream batch; the remainder stays queued.
pub const STREAM_BATCH_BUDGET: Duration = Duration::from_secs(2);

/// Summary of one `apply_stream_batch` call.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamBatchOutcome {
    /// Updates taken from the backlog, whatever their result
    pub handled: usize,
    /// Distinct proposals the batch tried to advance
    pub touched: usize,
    /// Advancement tasks spawned for them
    pub spawned: usize,
    /// True when any handled update can change the order grid
    pub affects_grid: bool,
}

/// True for stream events that can free inventory or fill grid orders.
pub fn affects_grid(update: &SettlementUpdate) -> bool {
    match EventType::try_from(update.event_type) {
        Ok(EventType::Settled | EventType::Failed | EventType::Cancelled) => true,
        Ok(EventType::ProposalCreated) => update
            .proposal
            .as_ref()
            .is_some_and(|p| p.order_match.is_some()),
        _ => false,
    }
}

/// A terminal server status of a settlement proposal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FinalStatus {
    Settled,
    Failed,
    Cancelled,
}

impl FinalStatus {
    /// The terminal status `proposal` reports; None while it is pending or unspecified.
    pub fn of(proposal: &SettlementProposal) -> Option<FinalStatus> {
        if proposal.settled_at.is_some() {
            return Some(FinalStatus::Settled);
        }
        match SettlementStatus::try_from(proposal.status) {
            Ok(SettlementStatus::Settled) => Some(FinalStatus::Settled),
            Ok(SettlementStatus::Failed) => Some(FinalStatus::Failed),
            Ok(SettlementStatus::Cancelled) => Some(FinalStatus::Cancelled),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            FinalStatus::Settled => "settled",
            FinalStatus::Failed => "failed",
            FinalStatus::Cancelled => "cancelled",
        }
    }
}

/// Bounds of one pass over settlement records that no stream event, poll or task attends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ReconcilePass {
    /// A record never read before is read only once its id is this old
    pub min_age: Duration,
    pub max_reads: usize,
    pub concurrency: usize,
    pub per_read: Duration,
    /// Bound on all reads of the pass together
    pub budget: Duration,
}

/// The pass run once at startup, over every restored record.
pub const STARTUP_RECONCILE: ReconcilePass = ReconcilePass {
    min_age: Duration::ZERO,
    max_reads: 64,
    concurrency: 8,
    per_read: Duration::from_secs(3),
    budget: Duration::from_secs(5),
};

/// The pass run every `RECONCILE_EVERY` while the agent runs.
pub const PERIODIC_RECONCILE: ReconcilePass = ReconcilePass {
    min_age: Duration::from_secs(600),
    max_reads: 32,
    concurrency: 4,
    per_read: Duration::from_secs(3),
    budget: Duration::from_secs(5),
};

#[cfg(not(test))]
pub const RECONCILE_EVERY: Duration = Duration::from_secs(300);
/// Short in unit tests, so the agent loop runs periodic passes in real time.
#[cfg(test)]
pub const RECONCILE_EVERY: Duration = Duration::from_secs(1);

/// Bound on each tracker lock a reconcile pass takes.
#[cfg(not(test))]
const RECONCILE_LOCK_LIMIT: Duration = Duration::from_secs(2);
#[cfg(test)]
const RECONCILE_LOCK_LIMIT: Duration = Duration::from_millis(200);

/// Counts of one reconcile pass; reads cut short by the pass budget count as failed.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReconcileReport {
    pub read: usize,
    pub cleared: usize,
    /// Still pending or unspecified on the server
    pub open: usize,
    /// Not found, or a reply about another proposal or party
    pub unknown: usize,
    pub errors: usize,
}

/// Milliseconds since the epoch at which the UUIDv7 `id` was made; 0 for any other id.
fn id_created_ms(id: &str) -> u64 {
    match uuid::Uuid::parse_str(id) {
        Ok(u) if u.get_version_num() == 7 => uuid_v7_ms(id),
        _ => 0,
    }
}

/// A fresh JWT for the configured party.
fn config_jwt(config: &BaseConfig) -> Result<String> {
    config.jwt()
}

/// Wall-clock seconds since the Unix epoch; 0 if the clock is before it.
fn unix_now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Seconds from `created` to `now`, saturating on out-of-range server values.
fn age_secs(now: i64, created: i64) -> i64 {
    now.saturating_sub(created)
}

/// A proposal's wait for a CC refresh: its start, a copy to re-check while the listing fails,
/// and whether a figure covering it was logged.
struct CcWaitEntry {
    since: Instant,
    proposal: SettlementProposal,
    covered: bool,
}

/// The proposal's age by server time (`created_at`, else its UUIDv7 time); `None` when unknown.
fn proposal_age(proposal: &SettlementProposal) -> Option<Duration> {
    let created = match &proposal.created_at {
        Some(t) => t.seconds,
        None => i64::try_from(id_created_ms(&proposal.proposal_id).checked_div(1000)?)
            .ok()
            .filter(|secs| *secs > 0)?,
    };
    u64::try_from(age_secs(unix_now_secs(), created)).ok().map(Duration::from_secs)
}

/// Stages before the agent's own allocation.
fn is_pre_allocation_stage(stage: SettlementStage) -> bool {
    matches!(
        stage,
        SettlementStage::ProposalReceived
            | SettlementStage::DvpFeePaid
            | SettlementStage::DvpProposed
            | SettlementStage::DvpAccepted
            | SettlementStage::AllocationFeePaid
    )
}

/// True when `result` is the transient missing-CID error for a CID merged in since.
fn cid_since_found(result: &AdvanceResult, gained_proposal_cid: bool, gained_dvp_cid: bool) -> bool {
    let AdvanceResult::Error { error, .. } = result else {
        return false;
    };
    (gained_proposal_cid && error.contains("No DvpProposal CID found"))
        || (gained_dvp_cid && error.contains("No Dvp contract ID found"))
}

/// rfq_v2_only disposition for an encountered V1 settlement: true = leave it
/// alone (do NOT cancel). The server's CancelSettlement guard only refuses
/// after the settlement transaction is submitted — it does NOT protect a
/// proposal this agent has already allocated for, which can still settle via
/// the operator without any further agent action. So the agent self-gates on
/// its OWN allocation step (Submitted/Completed/Confirmed); Failed/Rejected/
/// Withdrawn/Cancelled/Timeout allocation attempts left nothing standing and
/// are safe to cancel. The settlement-step and terminal-stage checks are
/// belt-and-braces against races with the operator between the status read
/// and the cancel. `stage` alone is party-agnostic (Allocating/Allocated can
/// mean only the COUNTERPARTY allocated), so it never triggers leave-alone
/// below Settling.
fn v1_settlement_leave_alone(status: &GetSettlementStatusResponse, is_buyer: bool) -> bool {
    let my_alloc = if is_buyer {
        status.allocation_buyer.as_ref()
    } else {
        status.allocation_seller.as_ref()
    };
    // Settling=10, Settled=11, Failed=12, Cancelled=13 (contiguous tail).
    step_at_least_submitted(my_alloc)
        || step_at_least_submitted(status.settlement.as_ref())
        || status.stage >= orderbook_proto::SettlementStage::Settling as i32
}

/// Submitted, Completed or Confirmed.
fn step_at_least_submitted(step: Option<&orderbook_proto::DvpStepStatus>) -> bool {
    matches!(
        step.map(|s| s.status),
        Some(s) if s == DvpStepStatusEnum::DvpStepStatusSubmitted as i32
            || s == DvpStepStatusEnum::DvpStepStatusCompleted as i32
            || s == DvpStepStatusEnum::DvpStepStatusConfirmed as i32
    )
}

/// Completed or Confirmed.
fn step_reached(step: Option<&orderbook_proto::DvpStepStatus>) -> bool {
    matches!(
        step.map(|s| s.status),
        Some(s) if s == DvpStepStatusEnum::DvpStepStatusCompleted as i32
            || s == DvpStepStatusEnum::DvpStepStatusConfirmed as i32
    )
}

/// RFQ takers settle in one multicall outside this executor; other proposals are stepped.
fn multicall_capable(proposal: &SettlementProposal) -> bool {
    proposal.origin == "rfq"
}

/// The party that creates the proposal's DvpProposal: unset or empty means the buyer.
fn dvp_proposer(proposal: &SettlementProposal) -> &str {
    match proposal.dvp_proposer_party.as_deref() {
        Some(p) if !p.is_empty() => p,
        _ => &proposal.buyer,
    }
}

/// A fee step waits while the DVP request is reported but not yet on-chain;
/// a status without the request step keeps the old behaviour.
fn fee_waits_for_dvp(action: NextAction, status: &GetSettlementStatusResponse) -> bool {
    matches!(action, NextAction::PayDvpFee | NextAction::PayAllocFee)
        && status.dvp_request.is_some()
        && !step_reached(status.dvp_request.as_ref())
        && !step_reached(status.dvp_accept.as_ref())
        && !step_reached(status.settlement.as_ref())
}

/// Counterparty (DVP fee, allocation fee, allocation) statuses still awaited before
/// allocating: an LP waits for all three, a trader only for the two fees.
fn allocate_wait(
    lp_mode: bool,
    is_buyer: bool,
    status: &GetSettlementStatusResponse,
) -> Option<(i32, i32, i32)> {
    let (fee, alloc_fee, alloc) = if is_buyer {
        (
            &status.dvp_processing_fee_seller,
            &status.allocation_processing_fee_seller,
            &status.allocation_seller,
        )
    } else {
        (
            &status.dvp_processing_fee_buyer,
            &status.allocation_processing_fee_buyer,
            &status.allocation_buyer,
        )
    };
    let of = |s: &Option<orderbook_proto::DvpStepStatus>| s.as_ref().map_or(0, |s| s.status);
    let confirmed = DvpStepStatusEnum::DvpStepStatusConfirmed as i32;
    let seen = (of(fee), of(alloc_fee), of(alloc));
    let ready = seen.0 == confirmed && seen.1 == confirmed && (!lp_mode || seen.2 == confirmed);
    (!ready).then_some(seen)
}

/// Which of this side's processing fees the server already shows as paid.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct PaidFees {
    dvp: bool,
    allocation: bool,
}

impl PaidFees {
    /// A fee step at Submitted or later is paid: the debit runs before Submitted is recorded.
    fn of(status: &GetSettlementStatusResponse, is_buyer: bool) -> Self {
        let (dvp, allocation) = if is_buyer {
            (&status.dvp_processing_fee_buyer, &status.allocation_processing_fee_buyer)
        } else {
            (&status.dvp_processing_fee_seller, &status.allocation_processing_fee_seller)
        };
        Self {
            dvp: step_at_least_submitted(dvp.as_ref()),
            allocation: step_at_least_submitted(allocation.as_ref()),
        }
    }

    /// This side's fees in USD not yet paid; an overflowing sum reads as unaffordable.
    fn unpaid_usd(self, proposal: &SettlementProposal, is_buyer: bool) -> Decimal {
        let (dvp, allocation) = side_fees_usd(proposal, is_buyer);
        let owed = |paid: bool, fee: Decimal| if paid { Decimal::ZERO } else { fee };
        owed(self.dvp, dvp)
            .checked_add(owed(self.allocation, allocation))
            .unwrap_or(Decimal::MAX)
    }
}

/// Bound on a local liquidity update after a fee payment; the next prepaid poll corrects a miss.
const FEE_NOTE_TIMEOUT: Duration = Duration::from_secs(2);

/// This side's processing fee, as the fee arms of `advance_single` see it.
struct FeeStep<'a> {
    fee_type: &'static str,
    label: &'static str,
    amount: &'a str,
    own_step: Option<&'a orderbook_proto::DvpStepStatus>,
    submitted_event: SettlementEventType,
    stage: SettlementStage,
    /// This side's other fee is already paid.
    last_leg: bool,
}

/// Debit first, record after: a failed debit leaves no row and backs off, so the
/// server asks for the fee again. A zero fee is recorded without a debit.
async fn pay_fee_step<B: SettlementBackend>(
    backend: &B,
    liquidity_manager: Option<&LiquidityManager>,
    rpc_client: &mut OrderbookRpcClient,
    proposal_id: String,
    party_id: &str,
    is_buyer: bool,
    step: FeeStep<'_>,
) -> AdvanceResult {
    let already_submitted = step_at_least_submitted(step.own_step);
    let zero_fee = Decimal::from_str(step.amount).is_ok_and(|v| v.is_zero());
    let mut debited = None;
    if zero_fee {
        if already_submitted {
            // Nothing to debit; a repeated prompt waits instead of re-running.
            return AdvanceResult::Wait { proposal_id };
        }
    } else {
        match backend.pay_fee(&proposal_id, step.fee_type).await {
            Ok(paid) => debited = Some(paid.fee_cc),
            Err(e) => {
                return AdvanceResult::Error {
                    proposal_id,
                    error: format!("{} debit failed: {:#}", step.label, e),
                };
            }
        }
    }
    if let Some(lm) = liquidity_manager {
        // The prepaid figure drops now, not at the next poll; after the last fee no margin stays held.
        let note = async {
            if let Some(paid_cc) = debited {
                lm.record_fee_paid(&proposal_id, paid_cc, Decimal::from_str(step.amount).ok()).await;
            }
            if step.last_leg {
                lm.clear_fee_commitment(&proposal_id).await;
            }
        };
        if tokio::time::timeout(FEE_NOTE_TIMEOUT, note).await.is_err() {
            warn!(
                "[{}] {} recorded without the local prepaid update (timed out); the next poll carries it",
                proposal_id, step.label
            );
        }
    }
    if !already_submitted {
        record_step_submitted(rpc_client, &proposal_id, party_id, is_buyer, step.submitted_event)
            .await;
    }
    AdvanceResult::StepCompleted {
        proposal_id,
        stage: step.stage,
        dvp_proposal_cid: None,
        dvp_cid: None,
        allocation_cid: None,
        pending_traffic: 0,
        allocated_at: None,
    }
}

/// Extract the 48-bit ms-since-epoch timestamp from a UUID-v7 string.
/// Used to sort the spawn queue freshest-first so a brand-new RFQ-driven
/// proposal is never starved behind stale buyer-abandoned ones.
/// Returns 0 on parse failure (sorts oldest — never starves valid work).
fn uuid_v7_ms(id: &str) -> u64 {
    let mut chars = id.chars().filter(|c| *c != '-');
    let mut hex = String::with_capacity(12);
    for _ in 0..12 {
        match chars.next() {
            Some(c) => hex.push(c),
            None => return 0,
        }
    }
    u64::from_str_radix(&hex, 16).unwrap_or(0)
}

/// A contract discovered via on-chain sync
#[derive(Debug, Clone)]
pub struct DiscoveredContract {
    pub settlement_id: String,
    pub contract_id: String,
    /// "DvpProposal" or "Dvp"
    pub contract_type: String,
}

/// Backend for executing settlement operations
///
/// Implementations provide the actual transaction execution:
/// - `DirectSettlementBackend` — calls Canton ledger API directly
/// - (future) `CloudSettlementBackend` — calls LedgerGatewayService via gRPC
// async-trait already marks the futures it returns as #[must_use].
#[allow(clippy::double_must_use)]
#[async_trait]
pub trait SettlementBackend: Send + Sync {
    /// Pay DVP or allocation processing fee
    async fn pay_fee(&self, proposal_id: &str, fee_type: &str) -> Result<StepResult>;

    /// Propose DVP; `proposal` is the agent's own record of the match.
    async fn propose_dvp(&self, proposal: &SettlementProposal) -> Result<StepResult>;

    /// Accept the DVP proposal of the agent's own record of the match.
    async fn accept_dvp(&self, proposal: &SettlementProposal, dvp_proposal_cid: &str) -> Result<StepResult>;

    /// Allocate the agent's leg of its own record of the match.
    /// `allocation_cc`: Some(amount) if allocating CC amulets (needs amulet pre-selection),
    /// None if allocating CIP-56 tokens.
    async fn allocate(
        &self,
        proposal: &SettlementProposal,
        dvp_cid: &str,
        allocation_cc: Option<Decimal>,
    ) -> Result<StepResult>;

    /// Sync on-chain contracts for given settlement IDs
    async fn sync_contracts(&self, settlement_ids: &[String]) -> Result<Vec<DiscoveredContract>>;

    /// Get current payment queue depth: (allocations, fees).
    fn queue_depth(&self) -> (u64, u64);

    /// Get amulet cache stats: (available, consumed, reserved, selectable).
    /// Returns None if the backend doesn't use an amulet cache.
    async fn cache_stats(&self) -> Option<(usize, usize, usize, usize)> {
        None
    }

    /// Get per-pool worker utilization:
    /// (alloc_active, alloc_max, fee_active, fee_max)
    fn worker_utilization(&self) -> Option<(u64, usize, u64, usize)> {
        None
    }

    /// Per-instrument RFQ V2 holdings histogram for the LIQUIDITY log, keyed by
    /// LiquidityManager token symbol. Returns None if the backend has no
    /// holdings cache. Computed in the backend (which owns the cache + USD
    /// prices) and returned as plain data.
    async fn holdings_histogram(&self, _token: &str) -> Option<HoldingsHistogram> {
        None
    }

    /// Check if background housekeeping (DvpProposal GC) is paused by sequencer
    /// backpressure. Returns Some(remaining_secs) if paused, None otherwise.
    fn background_pause_secs(&self) -> Option<u64> {
        None
    }

    /// Signal the payment queue to stop dispatching new work (for graceful shutdown).
    fn shutdown(&self) {}

    /// Get the liquidity manager (if available).
    fn liquidity_manager(&self) -> Option<Arc<crate::liquidity::LiquidityManager>> {
        None
    }
}

/// One instrument's RFQ V2 holdings, bucketed by USD value for the LIQUIDITY
/// heartbeat log. `total`/`reserved` are always meaningful; the USD buckets are
/// only populated when `priced` (a USD price was available). Buckets are
/// half-open: `under_10` = [0,10), `b10_20` = [10,20), … `over_100` = [100,∞).
#[derive(Clone, Copy, Default, Debug)]
pub struct HoldingsHistogram {
    pub total: usize,
    pub reserved: usize,
    pub under_10: usize,
    pub b10_20: usize,
    pub b20_50: usize,
    pub b50_100: usize,
    pub over_100: usize,
    pub priced: bool,
}

/// Cap on in-memory completed/rejected proposal dedup sets (FIFO eviction).
const MAX_IN_MEMORY_DEDUP: usize = 4_000;

/// Insert `id` into a FIFO-bounded `IndexSet`, evicting the oldest entry once
/// at `MAX_IN_MEMORY_DEDUP`.
fn insert_bounded_dedup(set: &mut IndexSet<String>, id: String) {
    if set.contains(&id) {
        return;
    }
    while set.len() >= MAX_IN_MEMORY_DEDUP {
        let _ = set.shift_remove_index(0);
    }
    set.insert(id);
}

/// Settlement executor handles the DVP workflow
pub struct SettlementExecutor<B: SettlementBackend> {
    config: BaseConfig,
    backend: Arc<B>,
    active_settlements: IndexMap<String, SettlementState>,
    /// Proposals we already rejected — skip in polling to avoid re-discovery loop (FIFO-bounded)
    rejected_proposals: IndexSet<String>,
    /// Proposals that completed successfully — skip in polling to avoid re-processing (FIFO-bounded)
    completed_proposals: IndexSet<String>,
    /// Shared with the runner — same `AtomicBool` + `Notify`. Polled at the
    /// top of every loop iteration and used to cancel all bare jitter sleeps
    /// inside spawn_settlement_task.
    shutdown: Shutdown,
    tracker: Arc<Mutex<OrderTracker>>,
    /// Client for querying orders from server (user order lookup)
    query_client: Option<OrderbookClient>,
    // Parallel processing
    semaphore: Arc<Semaphore>,
    in_progress: HashMap<String, Instant>,
    failed_settlements: HashMap<String, FailedSettlement>,
    pending_results: Vec<(String, tokio::sync::oneshot::Receiver<(AdvanceResult, SettlementState)>)>,
    task_handles: Vec<tokio::task::JoinHandle<()>>,
    /// Settlements that completed a step inline and need re-advancing on the next tick
    needs_readvance: HashSet<String>,
    /// Stream-touched while a task was running; a Wait result re-advances them
    rearm_on_result: HashSet<String>,
    /// Shared log for consolidating NextAction entries across parallel tasks
    action_log: Arc<Mutex<Vec<(String, &'static str)>>>,
    /// Shared counter of settlements where this agent must act (not waiting/terminal)
    actionable_count: Arc<AtomicUsize>,
    /// Buyer: accepted RFQ trades keyed by proposal_id (for settlement verification)
    accepted_rfq_trades: Option<Arc<Mutex<HashMap<String, AcceptedRfqTrade>>>>,
    /// Buyer: proposal_ids we've rejected — fill loop drains this to undo
    /// optimistic `filled_total` bookkeeping when a quote fails to settle.
    rejected_rfq_trades: Option<Arc<Mutex<HashSet<String>>>>,
    /// LP: trades we quoted on (for settlement verification by attribute matching)
    quoted_rfq_trades: Option<Arc<Mutex<Vec<QuotedTrade>>>>,
    /// Skip all verification and accept every proposal (migration from old worker without saved state)
    no_reject: bool,
    /// Liquidity manager for balance tracking and commitment gating
    liquidity_manager: Option<Arc<LiquidityManager>>,
    /// Held proposals the poll skips until the instant; the delay doubles per hold
    held_until: HashMap<String, (Instant, Duration)>,
    /// Proposals waiting for a CC refresh
    cc_waits: HashMap<String, CcWaitEntry>,
    /// Start of the last on-chain contract sync
    last_sync: Option<Instant>,
    /// Last reconcile read of each tracked settlement record; None for one a pass found due
    /// but left past its read limit, due at the next pass whatever its age
    reconcile_reads: HashMap<String, Option<Instant>>,
    /// User-order lookups attempted against the server
    #[cfg(test)]
    server_lookups: usize,
    /// Answers user-order lookups in place of the server
    #[cfg(test)]
    stub_orders: Option<Vec<orderbook_proto::orderbook::Order>>,
    /// User-order lookups never answer
    #[cfg(test)]
    stub_lookup_hangs: bool,
    /// Rejects never complete, as against a server that never answers
    #[cfg(test)]
    reject_black_hole: bool,
    /// Error events reported by the executor itself
    #[cfg(test)]
    reported_errors: Vec<orderbook_proto::settlement::ErrorEvent>,
}

impl<B: SettlementBackend + 'static> SettlementExecutor<B> {
    /// Create a new settlement executor with shared order tracker and backend.
    /// Fails when `settlement_thread_count` is outside the semaphore's range.
    pub fn new(config: &BaseConfig, tracker: Arc<Mutex<OrderTracker>>, backend: B) -> Result<Self> {
        let semaphore = sync::semaphore(config.settlement_thread_count)?;
        Ok(Self {
            config: config.clone(),
            backend: Arc::new(backend),
            active_settlements: IndexMap::new(),
            rejected_proposals: IndexSet::new(),
            completed_proposals: IndexSet::new(),
            shutdown: Shutdown::new(),
            tracker,
            query_client: None,
            semaphore: Arc::new(semaphore),
            in_progress: HashMap::new(),
            failed_settlements: HashMap::new(),
            pending_results: Vec::new(),
            task_handles: Vec::new(),
            needs_readvance: HashSet::new(),
            rearm_on_result: HashSet::new(),
            action_log: Arc::new(Mutex::new(Vec::new())),
            actionable_count: Arc::new(AtomicUsize::new(0)),
            accepted_rfq_trades: None,
            rejected_rfq_trades: None,
            quoted_rfq_trades: None,
            no_reject: false,
            liquidity_manager: None,
            held_until: HashMap::new(),
            cc_waits: HashMap::new(),
            last_sync: None,
            reconcile_reads: HashMap::new(),
            #[cfg(test)]
            server_lookups: 0,
            #[cfg(test)]
            stub_orders: None,
            #[cfg(test)]
            stub_lookup_hangs: false,
            #[cfg(test)]
            reject_black_hole: false,
            #[cfg(test)]
            reported_errors: Vec::new(),
        })
    }

    /// Get the shared actionable settlement counter
    pub fn actionable_count(&self) -> Arc<AtomicUsize> {
        self.actionable_count.clone()
    }

    /// Replace the actionable count Arc with an externally-provided one
    pub fn set_actionable_count(&mut self, count: Arc<AtomicUsize>) {
        self.actionable_count = count;
    }

    /// Set buyer RFQ trade tracking (for proposal verification)
    pub fn set_accepted_rfq_trades(&mut self, trades: Arc<Mutex<HashMap<String, AcceptedRfqTrade>>>) {
        self.accepted_rfq_trades = Some(trades);
    }

    /// Set buyer RFQ rejection feedback channel. Proposal ids are pushed here
    /// whenever the executor rejects a previously-accepted proposal so that
    /// the fill loop can undo its optimistic bookkeeping.
    pub fn set_rejected_rfq_trades(&mut self, trades: Arc<Mutex<HashSet<String>>>) {
        self.rejected_rfq_trades = Some(trades);
    }

    /// Set LP quoted trade tracking (for proposal verification)
    pub fn set_quoted_rfq_trades(&mut self, trades: Arc<Mutex<Vec<QuotedTrade>>>) {
        self.quoted_rfq_trades = Some(trades);
    }

    /// Set liquidity manager for balance gating
    pub fn set_liquidity_manager(&mut self, lm: Arc<LiquidityManager>) {
        self.liquidity_manager = Some(lm);
    }

    /// Get the liquidity manager (for heartbeat stats)
    pub fn liquidity_manager(&self) -> Option<&Arc<LiquidityManager>> {
        self.liquidity_manager.as_ref()
    }

    /// Release liquidity commitment for a proposal (helper for terminal states)
    fn release_commitment(&self, proposal_id: &str) {
        if let Some(ref lm) = self.liquidity_manager {
            let lm = lm.clone();
            let pid = proposal_id.to_string();
            try_spawn("liquidity release", async move { lm.release(&pid).await });
        }
    }

    /// Note what an accepted settlement will reserve within its allocate window, so a prepaid
    /// top-up leaves it alone.
    async fn note_claim(&self, proposal_id: &str) {
        let (Some(lm), Some(state)) = (self.liquidity_manager.as_ref(), self.active_settlements.get(proposal_id)) else {
            return;
        };
        let (token, amount, _) = reservation_inputs(&state.proposal, state.is_buyer, &self.config.cc_token_id);
        let (allocate_window, _) =
            expiry_windows(&state.proposal.origin, self.config.allocate_before_secs, self.config.settle_before_secs);
        lm.claim(proposal_id, &token, amount, Duration::from_secs(allocate_window)).await;
    }

    /// Record when this side's allocation finished, so a later balance read stops counting it twice.
    fn mark_allocated(&self, proposal_id: &str, at: Instant) {
        if let Some(ref lm) = self.liquidity_manager {
            let lm = lm.clone();
            let pid = proposal_id.to_string();
            try_spawn("liquidity allocated", async move { lm.mark_allocated(&pid, at).await });
        }
    }

    /// True when a still-tracked settlement has not yet allocated on-chain (stage
    /// strictly before `Allocated`). Only such proposals are safe for the agent
    /// to cancel on the server: cETH locks on-chain only at the reserver's own
    /// `Allocate`, so before that the reservation is internal accounting and no
    /// live/settling DVP is torn down.
    fn is_pre_allocation(&self, proposal_id: &str) -> bool {
        matches!(
            self.active_settlements.get(proposal_id).map(|s| s.stage),
            Some(
                SettlementStage::ProposalReceived
                    | SettlementStage::DvpFeePaid
                    | SettlementStage::DvpProposed
                    | SettlementStage::DvpAccepted
                    | SettlementStage::AllocationFeePaid
            )
        )
    }

    /// Best-effort server-side cancel for a proposal the agent is permanently
    /// abandoning. Without this the server keeps the proposal `pending`, so
    /// `poll_pending_proposals` re-surfaces it (and after a restart the capped
    /// `rejected_proposals` dedup set can re-adopt it) — the rediscovery ratchet.
    /// Cancelling flips it to a terminal DB status so it drops out of
    /// `get_pending_proposals`.
    ///
    /// Spawned (non-blocking) so a slow/failed RPC never stalls the apply loop.
    /// The RPC targets the orderbook server (not the sequencer), so it still
    /// works during a ledger outage. Local cleanup (release + removal) is done by
    /// the caller regardless of whether this RPC succeeds. MUST only be called
    /// when `is_pre_allocation` — never cancel a DVP the agent already allocated
    /// for, which could still settle.
    fn notify_server_cancel(&self, proposal_id: &str, reason: &str) {
        let config = self.config.clone();
        let pid = proposal_id.to_string();
        let reason = reason.to_string();
        try_spawn("best-effort settlement cancel", async move {
            let jwt = match config_jwt(&config) {
                Ok(j) => j,
                Err(e) => {
                    debug!("[{}] Best-effort cancel: JWT generation failed: {}", pid, e);
                    return;
                }
            };
            let mut client = match OrderbookRpcClient::connect(&config.orderbook_grpc_url, Some(jwt))
                .await
                .and_then(|c| c.with_config(&config))
            {
                Ok(c) => c,
                Err(e) => {
                    debug!("[{}] Best-effort cancel: RPC connect failed: {}", pid, e);
                    return;
                }
            };
            match client.cancel_settlement(&pid, &reason).await {
                Ok(true) => info!("[{}] Server settlement cancelled (agent abandoned): {}", pid, reason),
                Ok(false) => debug!("[{}] Server declined cancel (already terminal?)", pid),
                Err(e) => debug!("[{}] Best-effort cancel RPC failed: {}", pid, e),
            }
        });
    }

    /// Queue one error report for a proposal abandoned over an unresolvable leg.
    fn report_unresolved_leg(&mut self, proposal_id: &str, error: &str) {
        let market_id = self
            .active_settlements
            .get(proposal_id)
            .map(|s| s.proposal.market_id.as_str());
        let event = unresolved_leg_event(&self.config.party_id, proposal_id, market_id, error);
        #[cfg(test)]
        self.reported_errors.push(event.clone());
        crate::error_reporter::report(event);
    }

    /// rfq_v2_only: actively abort an encountered V1 settlement instead of
    /// adopting it (server-side cancel via the unary CancelSettlement RPC —
    /// no V1 LP stream needed). Proposals this agent already allocated for —
    /// or whose settlement transaction is already in flight / terminal — are
    /// left alone: they can still settle via the operator without agent
    /// action (see `v1_settlement_leave_alone`). Failures do NOT insert into
    /// `rejected_proposals`, so `poll_pending_proposals` re-surfaces the
    /// proposal and retries at poll cadence; the server cancel is idempotent
    /// (already-terminal → success=true).
    async fn abort_v1_settlement(&mut self, proposal: &SettlementProposal, is_buyer: bool) {
        let proposal_id = proposal.proposal_id.clone();

        let jwt = match self.create_jwt() {
            Ok(j) => j,
            Err(e) => {
                warn!("[{}] rfq_v2_only abort: JWT generation failed: {:#} — retrying next poll", proposal_id, e);
                return;
            }
        };
        let mut rpc_client = match OrderbookRpcClient::connect(
            &self.config.orderbook_grpc_url,
            Some(jwt),
        )
        .await
        .and_then(|c| c.with_config(&self.config))
        {
                Ok(c) => c,
                Err(e) => {
                    warn!("[{}] rfq_v2_only abort: RPC connect failed: {:#} — retrying next poll", proposal_id, e);
                    return;
                }
            };
        let status = match rpc_client
            .get_settlement_status_with(&proposal_id, multicall_capable(proposal))
            .await
        {
            Ok(s) => s,
            Err(e) => {
                warn!("[{}] rfq_v2_only abort: GetSettlementStatus failed: {:#} — retrying next poll", proposal_id, e);
                return;
            }
        };

        if v1_settlement_leave_alone(&status, is_buyer) {
            info!(
                "[{}] rfq_v2_only: leaving in-flight V1 settlement to complete/expire \
                 (stage={}, own allocation or settlement tx already submitted)",
                proposal_id, status.stage
            );
            // Do NOT mark_failed here: a later Settled stream event needs the
            // preserved settlement_orders entry for tracker accounting.
            insert_bounded_dedup(&mut self.rejected_proposals, proposal_id);
            return;
        }

        match rpc_client
            .cancel_settlement(
                &proposal_id,
                "rfq_v2_only: agent is RFQ V2 (AtomicDVP) only; aborting V1 settlement",
            )
            .await
        {
            Ok(true) => {
                info!(
                    "[{}] rfq_v2_only: V1 settlement aborted server-side (stage={})",
                    proposal_id, status.stage
                );
                // Release a restored order reservation, if any (no-op when
                // untracked) — mirrors the restored-abandon arm above.
                {
                    let mut tracker = self.tracker.lock().await;
                    tracker.mark_failed(&proposal_id);
                }
                // Buyer fill-loop feedback parity with the reject arms.
                if let Some(ref rejected) = self.rejected_rfq_trades {
                    rejected.lock().await.insert(proposal_id.clone());
                }
                insert_bounded_dedup(&mut self.rejected_proposals, proposal_id);
            }
            Ok(false) => {
                // Settlement tx submitted between the status read and the
                // cancel — next poll's status check classifies it leave-alone.
                warn!("[{}] rfq_v2_only: server declined cancel — re-checking next poll", proposal_id);
            }
            Err(e) => {
                warn!("[{}] rfq_v2_only: cancel RPC failed: {:#} — retrying next poll", proposal_id, e);
            }
        }
    }

    /// True when a tracked settlement has outlived its settlement window — or its
    /// allocation window while allocation is still pending per the locally-tracked
    /// stage. Used to bypass the retry backoff so the deadline watchdog in
    /// `advance_single` (which decides on fresh server data) runs promptly and the
    /// liquidity reservation is released at the deadline, not up to a full Wait
    /// cooldown later.
    fn past_deadline(&self, proposal_id: &str) -> bool {
        let Some(state) = self.active_settlements.get(proposal_id) else {
            return false;
        };
        let Some(created_at) = &state.proposal.created_at else {
            return false;
        };
        let age = age_secs(unix_now_secs(), created_at.seconds);
        let (allocate_window, settle_window) = expiry_windows(
            &state.proposal.origin,
            self.config.allocate_before_secs,
            self.config.settle_before_secs,
        );
        if age > settle_window as i64 {
            return true;
        }
        let pre_allocation = matches!(
            state.stage,
            SettlementStage::ProposalReceived
                | SettlementStage::DvpFeePaid
                | SettlementStage::DvpProposed
                | SettlementStage::DvpAccepted
                | SettlementStage::AllocationFeePaid
        );
        pre_allocation && age > allocate_window as i64
    }

    /// Record the inflow (token received from the counterparty) for a settling
    /// proposal — exactly once.
    ///
    /// Reads the still-present `active_settlements` state, so callers MUST invoke
    /// this BEFORE `shift_remove`. No-op if the proposal is no longer tracked
    /// (the other terminal path already removed it). `record_inflow` is `+=` and
    /// thus NOT idempotent, so this guard is what keeps the dominant stream
    /// terminal path and the self-driven `Terminal` path from double-counting.
    fn record_settlement_inflow(&self, proposal_id: &str) {
        if let (Some(lm), Some(state)) =
            (&self.liquidity_manager, self.active_settlements.get(proposal_id))
        {
            let received_token = if state.is_buyer {
                &state.proposal.base_instrument
            } else {
                &state.proposal.quote_instrument
            };
            let received_amount = if state.is_buyer {
                &state.proposal.base_quantity
            } else {
                &state.proposal.quote_quantity
            };
            let token_key = match &self.config.cc_token_id {
                Some(cc_id) if received_token == cc_id => liquidity::CC_TOKEN.to_string(),
                _ => received_token.clone(),
            };
            if let Ok(amount) = received_amount.parse::<f64>() {
                let lm = lm.clone();
                try_spawn("liquidity inflow record", async move { lm.record_inflow(&token_key, amount).await });
            }
        }
    }

    /// Get the liquidity manager from the backend (for initial injection)
    pub fn backend_liquidity_manager(&self) -> Option<Arc<LiquidityManager>> {
        self.backend.liquidity_manager()
    }

    /// Enable no-reject mode: accept all proposals without verification
    pub fn set_no_reject(&mut self, no_reject: bool) {
        self.no_reject = no_reject;
    }

    /// Get current payment queue depth: (allocations, fees).
    pub fn queue_depth(&self) -> (u64, u64) {
        self.backend.queue_depth()
    }

    /// Get amulet cache stats: (available, consumed, reserved, selectable).
    pub async fn cache_stats(&self) -> Option<(usize, usize, usize, usize)> {
        self.backend.cache_stats().await
    }

    /// Get per-pool worker utilization (delegated to backend).
    pub fn worker_utilization(&self) -> Option<(u64, usize, u64, usize)> {
        self.backend.worker_utilization()
    }

    /// Per-instrument RFQ V2 holdings histogram (delegated to backend).
    pub async fn holdings_histogram(&self, token: &str) -> Option<HoldingsHistogram> {
        self.backend.holdings_histogram(token).await
    }

    /// Check if background housekeeping is paused (sequencer backpressure).
    pub fn background_pause_secs(&self) -> Option<u64> {
        self.backend.background_pause_secs()
    }

    /// Return (in_progress, max_threads, in_backoff, waiting) for thread utilization logging.
    ///
    /// `in_progress`, `in_backoff` and `waiting` partition the active set: a
    /// backoff entry is counted only when its proposal is still active AND not
    /// currently in-progress. Without those guards the counts would overlap (a
    /// cut-short proposal spawned while still holding a future `next_retry` is
    /// both in-progress and in backoff) or count stale `failed_settlements`
    /// entries for already-removed proposals — either of which understates
    /// `waiting` and could hide genuine permit starvation.
    pub fn thread_utilization(&self) -> (usize, usize, usize, usize) {
        let now = Instant::now();
        let in_progress = self.in_progress.len();
        let in_backoff = self.failed_settlements.iter()
            .filter(|(pid, f)| now < f.next_retry
                && self.active_settlements.contains_key(*pid)
                && !self.in_progress.contains_key(*pid))
            .count();
        let total = self.active_settlements.len();
        let waiting = total.saturating_sub(in_progress).saturating_sub(in_backoff);
        (in_progress, self.config.settlement_thread_count, in_backoff, waiting)
    }

    /// Log a one-line summary of proposals waiting for CIDs (called from heartbeat).
    pub fn log_cid_waiting_summary(&self) {
        let mut no_proposal_ids: Vec<&str> = Vec::new();
        let mut no_dvp_ids: Vec<&str> = Vec::new();
        let mut stuck_10m = 0u32;

        for (id, entry) in &self.failed_settlements {
            match entry.cid_waiting {
                Some(CidWaitingType::DvpProposal) => no_proposal_ids.push(id),
                Some(CidWaitingType::DvpContract) => no_dvp_ids.push(id),
                None => continue,
            }
            if entry.first_transient_at
                .map(|t| t.elapsed().as_secs() > 600)
                .unwrap_or(false)
            {
                stuck_10m = stuck_10m.saturating_add(1);
            }
        }

        let total = no_proposal_ids.len().saturating_add(no_dvp_ids.len());
        if total > 0 {
            warn!(
                "CID waiting: {} proposals ({} no DvpProposal, {} no Dvp contract, {} stuck >10min)\n  \
                 no DvpProposal: {:?}\n  no Dvp contract: {:?}",
                total, no_proposal_ids.len(), no_dvp_ids.len(), stuck_10m,
                no_proposal_ids, no_dvp_ids,
            );
        }
    }

    /// Count settlements where this agent must act (not waiting or terminal)
    fn count_actionable_settlements(&self) -> usize {
        self.active_settlements.values()
            .filter(|s| !matches!(s.stage,
                SettlementStage::AwaitingSettlement |
                SettlementStage::Settled |
                SettlementStage::Failed |
                SettlementStage::Cancelled
            ))
            .count()
    }

    /// Update the shared actionable count
    fn update_actionable_count(&self) {
        self.actionable_count.store(self.count_actionable_settlements(), Ordering::Relaxed);
    }

    /// Lazily initialize the query client for server order lookups
    async fn get_query_client(&mut self) -> Result<&mut OrderbookClient> {
        if self.query_client.is_none() {
            self.query_client = Some(OrderbookClient::new(&self.config).await?);
        }
        self.query_client
            .as_mut()
            .ok_or_else(|| anyhow::anyhow!("query client unavailable"))
    }

    /// Signal that we are shutting down — reject new proposals, drain confirmed ones
    pub fn set_shutting_down(&mut self) {
        self.shutdown.signal();
    }

    /// Signal the backend's payment queue to stop dispatching new work.
    pub fn shutdown_backend(&self) {
        self.backend.shutdown();
    }

    /// Replace the shutdown signal with an externally-provided one (shares
    /// the runner's Ctrl-C `Shutdown`). Used so spawned settlement tasks
    /// observe Ctrl-C the moment it fires and so jitter sleeps inside this
    /// module wake up immediately on shutdown.
    pub fn set_shutdown(&mut self, shutdown: Shutdown) {
        self.shutdown = shutdown;
    }

    /// Reject all unconfirmed settlements (still at ProposalReceived stage)
    pub async fn reject_unconfirmed(&mut self) {
        let unconfirmed: Vec<String> = self.active_settlements.iter()
            .filter(|(_, s)| s.stage == SettlementStage::ProposalReceived)
            .map(|(id, _)| id.clone())
            .collect();

        for proposal_id in unconfirmed {
            // Release the CC reservation + pending tracker quantity before rejecting
            self.release_commitment(&proposal_id);
            {
                let mut tracker = self.tracker.lock().await;
                tracker.mark_failed(&proposal_id);
            }
            if let Err(e) = self.reject_proposal(&proposal_id).await {
                warn!("[{}] Failed to reject unconfirmed proposal: {}", proposal_id, e);
                self.active_settlements.shift_remove(&proposal_id);
            }
        }
        self.update_actionable_count();
    }

    /// Cancel a settlement proactively (e.g., on timeout or strategy change)
    ///
    /// Calls the CancelSettlement RPC and removes from active settlements.
    /// The streaming event will also arrive via handle_settlement_update.
    pub async fn cancel_settlement(&mut self, proposal_id: &str, reason: &str, config: &BaseConfig) -> Result<()> {
        let jwt = config_jwt(config)?;
        let mut rpc_client = OrderbookRpcClient::connect(&config.orderbook_grpc_url, Some(jwt))
            .await?
            .with_config(config)?;
        let success = rpc_client.cancel_settlement(proposal_id, reason).await?;
        if success {
            info!("[{}] Settlement cancelled: {}", proposal_id, reason);
            self.release_commitment(proposal_id);
            self.active_settlements.shift_remove(proposal_id);
            self.in_progress.remove(proposal_id);
            self.rearm_on_result.remove(proposal_id);
        }
        Ok(())
    }

    /// Handle a settlement update from the stream
    pub async fn handle_settlement_update(&mut self, update: SettlementUpdate) -> Result<()> {
        let event_type = EventType::try_from(update.event_type)
            .unwrap_or(EventType::Unspecified);

        match event_type {
            EventType::ProposalCreated => {
                if let Some(proposal) = update.proposal {
                    self.handle_proposal_created(proposal).await?;
                }
            }
            EventType::StatusChanged => {
                if let Some(proposal) = update.proposal {
                    self.handle_status_changed(&proposal).await?;
                }
            }
            EventType::Settled => {
                if let Some(proposal) = update.proposal {
                    info!("Settlement completed: {}", proposal.proposal_id);
                    // Most settlements end here, so this must release the reservation and record
                    // the inflow; both no-op when the advance loop already finalized the proposal.
                    self.apply_final(&proposal.proposal_id, FinalStatus::Settled).await;
                }
            }
            EventType::Failed | EventType::Cancelled => {
                if let Some(proposal) = update.proposal {
                    let status =
                        if event_type == EventType::Failed { FinalStatus::Failed } else { FinalStatus::Cancelled };
                    warn!("Settlement {}: {}", status.label(), proposal.proposal_id);
                    self.apply_final(&proposal.proposal_id, status).await;
                }
            }
            _ => {}
        }

        self.update_actionable_count();
        Ok(())
    }

    /// Ends a settlement with a terminal server status: its tracker record, reservation,
    /// dedup set and executor state. Applying it twice changes nothing more.
    async fn apply_final(&mut self, proposal_id: &str, status: FinalStatus) {
        {
            let mut tracker = self.tracker.lock().await;
            match status {
                FinalStatus::Settled => tracker.mark_settled(proposal_id),
                FinalStatus::Failed | FinalStatus::Cancelled => tracker.mark_failed(proposal_id),
            }
        }
        if status == FinalStatus::Settled {
            self.record_settlement_inflow(proposal_id);
        }
        self.release_commitment(proposal_id);
        if status == FinalStatus::Settled {
            insert_bounded_dedup(&mut self.completed_proposals, proposal_id.to_string());
        } else {
            insert_bounded_dedup(&mut self.rejected_proposals, proposal_id.to_string());
        }
        self.active_settlements.shift_remove(proposal_id);
        self.in_progress.remove(proposal_id);
        self.failed_settlements.remove(proposal_id);
        self.rearm_on_result.remove(proposal_id);
        self.held_until.remove(proposal_id);
        self.cc_waits.remove(proposal_id);
    }

    /// Handle a new settlement proposal
    async fn handle_proposal_created(&mut self, proposal: SettlementProposal) -> Result<()> {
        // Only the hold arms below re-arm a hold; every other outcome ends it
        let prior_hold = self.held_until.remove(&proposal.proposal_id).map(|(_, delay)| delay);

        // Deduplicate: ignore if already processing, completed, or rejected (stream replay)
        if self.active_settlements.contains_key(&proposal.proposal_id) {
            debug!("[{}] Duplicate ProposalCreated, ignoring", proposal.proposal_id);
            return Ok(());
        }
        if self.completed_proposals.contains(&proposal.proposal_id) {
            debug!("[{}] Already completed, ignoring stream replay", proposal.proposal_id);
            return Ok(());
        }
        if self.rejected_proposals.contains(&proposal.proposal_id) {
            debug!("[{}] Already rejected, ignoring stream replay", proposal.proposal_id);
            return Ok(());
        }

        // Skip proposals that already settled on-chain — on restart the agent may
        // rediscover them via polling but should not attempt to reject them.
        if proposal.settled_at.is_some() {
            info!(
                "[{}] Already settled on-chain, adding to completed set",
                proposal.proposal_id
            );
            insert_bounded_dedup(&mut self.completed_proposals, proposal.proposal_id.clone());
            return Ok(());
        }

        let is_buyer = proposal.buyer == self.config.party_id;
        let is_seller = proposal.seller == self.config.party_id;

        if !is_buyer && !is_seller {
            return Ok(());
        }

        let proposal_id = proposal.proposal_id.clone();

        // Amounts no real trade carries are refused before any path can adopt them
        if let Some((field, raw)) = implausible_amount(&proposal) {
            warn!("[{}] Rejecting proposal: implausible {} {}", proposal_id, field, raw);
            // A proposal restored from saved state releases what it reserved
            self.tracker.lock().await.mark_failed(&proposal_id);
            self.release_commitment(&proposal_id);
            if let Err(e) = self.reject_proposal(&proposal_id).await {
                warn!("[{}] Failed to reject: {}", proposal_id, e);
            }
            if let Some(ref rejected) = self.rejected_rfq_trades {
                rejected.lock().await.insert(proposal_id.clone());
            }
            return Ok(());
        }

        // Another client of this party runs this RFQ trade as taker: neither reject nor adopt it
        if self.is_untracked_rfq_taker(&proposal).await {
            info!("[{}] RFQ proposal as taker is not tracked by this agent; ignoring it", proposal_id);
            insert_bounded_dedup(&mut self.rejected_proposals, proposal_id);
            return Ok(());
        }

        // rfq_v2_only: never adopt V1 settlements — every proposal reaching
        // this pipeline is V1 by construction (RFQ V2 / AtomicDVP settles
        // atomically and never creates settlement proposals). Actively abort
        // it server-side unless this agent already allocated (it can still
        // settle via the operator) or the settlement tx is already in flight.
        // Must precede the restore / --no-reject / liquidity-not-ready
        // bypasses below, all of which would otherwise adopt.
        if self.config.rfq_v2_only {
            self.abort_v1_settlement(&proposal, is_buyer).await;
            return Ok(());
        }

        // Check if this proposal was already verified and tracked before shutdown.
        // settlement_orders is restored from saved state — if present, the proposal
        // was previously accepted and pending_quantity is already accounted for.
        // Skip verification (RFQ trade may have been consumed) and mark_pending
        // (would double-count pending_quantity).
        {
            let tracker = self.tracker.lock().await;
            if tracker.has_settlement_order(&proposal_id) {
                drop(tracker);

                // Restart hygiene: don't re-adopt/re-advance a proposal already past
                // its settle deadline. It cannot complete (its on-chain settleBefore
                // has passed) and would otherwise sit in active_settlements churning
                // re-advances until the watchdog grinds it down — the mechanism that
                // ballooned active_settlements across restarts during the outage.
                // Best-effort cancel it on the server so it reaches a terminal DB
                // status; the server's own settled/in-flight guards make this safe
                // even if it had allocated (past settleBefore it can't settle anyway).
                if let Some(created_at) = &proposal.created_at {
                    let (_allocate_window, settle_window) = expiry_windows(
                        &proposal.origin,
                        self.config.allocate_before_secs,
                        self.config.settle_before_secs,
                    );
                    let age = age_secs(unix_now_secs(), created_at.seconds);
                    if age > settle_window as i64 {
                        info!(
                            "[{}] Restored proposal past settle deadline ({}s old, max {}s) — abandoning instead of re-advancing",
                            proposal_id, age, settle_window
                        );
                        // Release the order's pending_quantity + drop the
                        // settlement_orders entry, exactly as the exhausted-abandon
                        // arms do. Without this, abandoning here (never re-adopting,
                        // so the deadline watchdog never runs and — if the server
                        // declines the cancel because the proposal already allocated
                        // — no terminal stream event ever fires) permanently strands
                        // the reserved pending_quantity, understating that order's
                        // remaining capacity across restarts.
                        {
                            let mut t = self.tracker.lock().await;
                            t.mark_failed(&proposal_id);
                        }
                        insert_bounded_dedup(&mut self.rejected_proposals, proposal_id.clone());
                        self.notify_server_cancel(&proposal_id, "agent abandoned on restart: past settle deadline");
                        self.update_actionable_count();
                        return Ok(());
                    }
                }

                info!(
                    "[{}] Restored proposal from saved state, skipping re-verification (role: {})",
                    proposal_id,
                    if is_buyer { "buyer" } else { "seller" }
                );
                // Kept either way; its steps run only on the terms adopted before the restart
                let check = {
                    let mut t = self.tracker.lock().await;
                    let check = t.terms_check(&proposal_id, &proposal);
                    if check == TermsCheck::Unrecorded {
                        t.record_terms(&proposal_id, &proposal);
                    }
                    check
                };
                if let TermsCheck::Differs(field) = check {
                    warn!(
                        "[{}] Restored proposal differs from its adopted terms ({}); no terms recorded, its steps are refused",
                        proposal_id, field
                    );
                }
                let state = SettlementState::new(proposal, is_buyer);
                self.active_settlements.insert(proposal_id.clone(), state);
                self.note_claim(&proposal_id).await;
                if self.config.auto_settle {
                    self.needs_readvance.insert(proposal_id.clone());
                }
                self.update_actionable_count();
                return Ok(());
            }
        }

        // --no-reject mode: skip all verification, accept every proposal.
        // Used when migrating from an old worker that didn't save state —
        // start_time_ms = now would cause all pre-existing orders to fail
        // the nonce check, and RFQ trade maps are empty.
        if self.no_reject {
            info!(
                "[{}] Accepting proposal without verification (--no-reject mode, role: {})",
                proposal_id,
                if is_buyer { "buyer" } else { "seller" }
            );
            let order_id = proposal.order_match.as_ref().map_or(0u64, |om| {
                if is_buyer { om.bid_order_id } else { om.offer_order_id }
            });
            {
                let base_quantity = Decimal::from_str(&proposal.base_quantity).unwrap_or_default();
                let mut tracker = self.tracker.lock().await;
                tracker.record_settlement_order(&proposal_id, order_id, base_quantity);
                tracker.record_terms(&proposal_id, &proposal);
            }
            let state = SettlementState::new(proposal, is_buyer);
            self.active_settlements.insert(proposal_id.clone(), state);
            self.note_claim(&proposal_id).await;
            if self.config.auto_settle {
                self.needs_readvance.insert(proposal_id.clone());
            }
            self.update_actionable_count();
            return Ok(());
        }

        let role = if is_buyer { "buyer" } else { "seller" };
        if self.cc_waits.contains_key(&proposal_id) {
            debug!("New settlement proposal: {} (role: {})", proposal_id, role);
        } else {
            info!("New settlement proposal: {} (role: {})", proposal_id, role);
        }

        // Reject new proposals during shutdown
        if self.shutdown.is_shutting_down() {
            info!("[{}] Rejecting proposal (shutting down)", proposal_id);
            if let Err(e) = self.reject_proposal(&proposal_id).await {
                warn!("[{}] Failed to reject proposal during shutdown: {}", proposal_id, e);
            }
            return Ok(());
        }

        // Per-counterparty cap: refuse new proposals from a counterparty that
        // already has too many pending settlements. Prevents a broken or
        // spamming counterparty (one that never preconfirms its side) from
        // piling up one-sided settlements that would otherwise sit until the
        // server's allocation-window timeout. Dedup above guarantees a live
        // already-adopted proposal is never re-checked here.
        let counterparty = if is_buyer { &proposal.seller } else { &proposal.buyer };
        let cp_pending = self
            .active_settlements
            .values()
            .filter(|s| {
                let cp = if s.is_buyer { &s.proposal.seller } else { &s.proposal.buyer };
                cp == counterparty
            })
            .count();
        if cp_pending >= self.config.max_pending_per_counterparty {
            warn!(
                "[{}] Rejecting proposal: counterparty {} has {} pending settlements (cap {})",
                proposal_id, counterparty, cp_pending, self.config.max_pending_per_counterparty
            );
            // Mirror the liquidity-gate reject below (incl. the RFQ feedback
            // insert — a cap-rejected buyer-RFQ proposal must revert the fill
            // loop's optimistic accounting).
            if let Err(e) = self.reject_proposal(&proposal_id).await {
                warn!("[{}] Failed to reject: {}", proposal_id, e);
            }
            if let Some(ref rejected) = self.rejected_rfq_trades {
                rejected.lock().await.insert(proposal_id.clone());
            }
            return Ok(());
        }

        // Liquidity gate (advisory): reject if agent lacks balance for
        // allocation + fees. Mirrors RFQ V2's indicative-phase availability
        // check — no commitment is made here. The actual reservation (LM
        // commitment + order pending_quantity + depletion outflow) is deferred
        // to `ensure_reserved`, which runs on the first post-preconfirm action,
        // i.e. once the counterparty has preconfirmed. One-sided proposals from
        // a counterparty that never commits therefore reserve nothing.
        // Don't reject based on zero balances at startup — wait for ACS worker to load them
        if let Some(lm) = self.liquidity_manager.clone() {
            if !lm.is_ready().await {
                info!("[{}] Balances not loaded yet, deferring preconfirmation", proposal_id);
                self.hold(&proposal_id, prior_hold);
                return Ok(());
            }
            let (allocation_token, allocation_amount, my_fees_usd) =
                reservation_inputs(&proposal, is_buyer, &self.config.cc_token_id);
            // A stale balance defers preconfirmation the same way an unloaded
            // one does — never commit to a settlement from an aged number.
            if lm.is_stale(&allocation_token).await.is_some() {
                info!("[{}] Balances stale, deferring preconfirmation", proposal_id);
                self.hold(&proposal_id, prior_hold);
                return Ok(());
            }
            // Fees are paid from prepaid credit: an unknown figure or rate defers, a shortfall rejects.
            lm.note_fill_fee(&proposal.market_id, my_fees_usd).await;
            // A CC shortfall on a figure behind the ledger waits for a CC refresh, within bounds
            let now = Instant::now();
            let since = self.cc_waits.get(&proposal_id).map(|w| w.since);
            let promised_cc = if allocation_token == liquidity::CC_TOKEN {
                self.promised_cc(&lm, &proposal_id).await
            } else {
                Decimal::ZERO
            };
            let wait = liquidity::CcWait { since, proposal_age: proposal_age(&proposal), promised_cc };
            match lm.proposal_check(&allocation_token, allocation_amount, my_fees_usd, &wait, now).await {
                liquidity::Adoption::Accept => {
                    if let Some(w) = self.cc_waits.get_mut(&proposal_id).filter(|w| !w.covered) {
                        w.covered = true;
                        let waited = now.saturating_duration_since(w.since).as_secs();
                        info!("[{}] CC refresh covers the allocation after {}s", proposal_id, waited);
                    }
                }
                liquidity::Adoption::Defer(why) => {
                    info!("[{}] {}, deferring preconfirmation", proposal_id, why);
                    self.hold(&proposal_id, prior_hold);
                    return Ok(());
                }
                liquidity::Adoption::AwaitCc(why) => {
                    if since.is_none() {
                        info!("[{}] {}, deferring preconfirmation", proposal_id, why);
                        let entry = CcWaitEntry { since: now, proposal: proposal.clone(), covered: false };
                        self.cc_waits.insert(proposal_id.clone(), entry);
                        lm.request_cc_refresh();
                    } else {
                        debug!("[{}] {}, deferring preconfirmation", proposal_id, why);
                    }
                    self.hold_for_cc(&proposal_id, prior_hold);
                    return Ok(());
                }
                liquidity::Adoption::Reject(reason) => {
                    let waited = since.map_or(String::new(), |since| {
                        format!(" after waiting {}s for a CC refresh", now.saturating_duration_since(since).as_secs())
                    });
                    warn!("[{}] Rejecting proposal: {}{}", proposal_id, reason, waited);
                    match self.reject_proposal(&proposal_id).await {
                        Ok(()) => {
                            self.cc_waits.remove(&proposal_id);
                        }
                        Err(e) => warn!("[{}] Failed to reject: {}", proposal_id, e),
                    }
                    if let Some(ref rejected) = self.rejected_rfq_trades {
                        rejected.lock().await.insert(proposal_id.clone());
                    }
                    return Ok(());
                }
            }
        }

        // RFQ proposals (no order_match) — verify against agent's in-memory state
        if proposal.order_match.is_none() {
            let rfq_verified = self.verify_rfq_proposal(&proposal).await;
            if !rfq_verified {
                warn!("[{}] RFQ proposal rejected: not in agent's tracked RFQ state", proposal_id);
                if let Err(e) = self.reject_proposal(&proposal_id).await {
                    warn!("[{}] Failed to reject: {}", proposal_id, e);
                }
                if let Some(ref rejected) = self.rejected_rfq_trades {
                    rejected.lock().await.insert(proposal_id.clone());
                }
                return Ok(());
            }
            // RFQ verified — order_id=0 (no orderbook order to track)
            let order_id = 0u64;
            {
                let base_quantity = Decimal::from_str(&proposal.base_quantity).unwrap_or_default();
                let mut tracker = self.tracker.lock().await;
                tracker.record_settlement_order(&proposal_id, order_id, base_quantity);
                tracker.record_terms(&proposal_id, &proposal);
            }
            let state = SettlementState::new(proposal, is_buyer);
            self.active_settlements.insert(proposal_id.clone(), state);
            self.note_claim(&proposal_id).await;
            self.cc_waits.remove(&proposal_id);
            if self.config.auto_settle {
                self.needs_readvance.insert(proposal_id.clone());
            }
            self.update_actionable_count();
            return Ok(());
        }

        // Orderbook proposals — verify order via tracker
        let verify_result = {
            let tracker = self.tracker.lock().await;
            tracker.verify_settlement(&proposal, &self.config.party_id)
        };

        let order_id = match verify_result {
            VerifyResult::Accepted { order_id } => order_id,
            VerifyResult::Rejected { reason } => {
                warn!("[{}] Settlement rejected: {}", proposal_id, reason);
                if let Err(e) = self.reject_proposal(&proposal_id).await {
                    warn!("[{}] Failed to reject: {}", proposal_id, e);
                }
                return Ok(());
            }
            VerifyResult::PlacementInFlight { order_id: pending_id } => {
                // Neither adopted nor rejected; the next poll re-feeds it once tracked
                info!("[{proposal_id}] Order {pending_id} placement in flight, holding proposal");
                return Ok(());
            }
            VerifyResult::SessionUnavailable { order_id: held_id } => {
                self.hold(&proposal_id, prior_hold);
                warn!("[{proposal_id}] Order {held_id}: its session record cannot be read now, holding proposal");
                return Ok(());
            }
            VerifyResult::NeedServerLookup { order_id: lookup_id } => {
                // Path B: User order — fetch from server and verify
                info!("[{}] Order {} not in tracker, fetching from server", proposal_id, lookup_id);
                // Held across the lookup, so a cancelled handler keeps its backoff
                self.hold(&proposal_id, prior_hold);
                let market_id = proposal.market_id.clone();
                match self.verify_user_order(&proposal, lookup_id, &market_id).await {
                    UserOrderVerdict::Verified(oid) => {
                        self.held_until.remove(&proposal_id);
                        oid
                    }
                    UserOrderVerdict::Rejected(reason) => {
                        self.held_until.remove(&proposal_id);
                        warn!("[{}] User order verification failed: {}", proposal_id, reason);
                        if let Err(e) = self.reject_proposal(&proposal_id).await {
                            warn!("[{}] Failed to reject: {}", proposal_id, e);
                        }
                        return Ok(());
                    }
                    UserOrderVerdict::LookupFailed(reason) => {
                        // No verdict — HOLD, never reject. The proposal stays
                        // pending: a later notification retries it, and if none
                        // comes the server's expiry cancel releases it cleanly.
                        // Rejecting here burned legitimate settlements when the
                        // lookup failed for infra reasons (e.g. the market
                        // deactivated after the match — GetOrders answers
                        // not_found under the invisibility invariant).
                        warn!(
                            "[{}] User order lookup failed, holding proposal (no verdict): {}",
                            proposal_id, reason
                        );
                        return Ok(());
                    }
                }
            }
        };

        // Order verified — record the local adoption decision and proceed.
        // (Capacity reservation is deferred to the counterparty's preconfirm.)
        {
            let base_quantity = Decimal::from_str(&proposal.base_quantity).unwrap_or_default();
            let mut tracker = self.tracker.lock().await;
            tracker.record_settlement_order(&proposal_id, order_id, base_quantity);
            tracker.record_terms(&proposal_id, &proposal);
        }

        let state = SettlementState::new(proposal, is_buyer);
        self.active_settlements.insert(proposal_id.clone(), state);
        self.note_claim(&proposal_id).await;
        self.cc_waits.remove(&proposal_id);

        // Mark for advancement by the parallel thread pool
        if self.config.auto_settle {
            self.needs_readvance.insert(proposal_id.clone());
        }

        Ok(())
    }

    /// An RFQ proposal this party takes but did not propose, which this agent has not adopted.
    async fn is_untracked_rfq_taker(&self, proposal: &SettlementProposal) -> bool {
        if proposal.origin != "rfq"
            || proposal.order_match.is_some()
            || dvp_proposer(proposal) == self.config.party_id
        {
            return false;
        }
        if self.tracker.lock().await.has_settlement_order(&proposal.proposal_id) {
            return false;
        }
        match &self.accepted_rfq_trades {
            Some(accepted) => !accepted.lock().await.contains_key(&proposal.proposal_id),
            None => true,
        }
    }

    /// Keep a held proposal out of poll re-feeds: `HOLD_INITIAL`, doubling up to `HOLD_MAX`.
    fn hold(&mut self, proposal_id: &str, prior: Option<Duration>) {
        let delay = prior.filter(|d| !d.is_zero()).map_or(HOLD_INITIAL, |d| d.saturating_mul(2).min(HOLD_MAX));
        let now = Instant::now();
        let until = now.checked_add(delay).unwrap_or(now);
        self.held_until.insert(proposal_id.to_string(), (until, delay));
    }

    /// Hold a proposal waiting for a CC refresh for `CC_RECHECK`; other holds keep their back-off.
    fn hold_for_cc(&mut self, proposal_id: &str, prior: Option<Duration>) {
        let now = Instant::now();
        let until = now.checked_add(CC_RECHECK).unwrap_or(now);
        self.held_until.insert(proposal_id.to_string(), (until, prior.unwrap_or(Duration::ZERO)));
    }

    /// CC that adopted settlements will allocate but have not committed yet, apart from `except`.
    /// One reserved before a restart is left out: it has allocated already or re-commits itself.
    async fn promised_cc(&self, lm: &LiquidityManager, except: &str) -> Decimal {
        let adopted: Vec<(String, Decimal)> = {
            let tracker = self.tracker.lock().await;
            self.active_settlements
                .iter()
                .filter(|(id, _)| id.as_str() != except && !tracker.is_reserved(id))
                .filter_map(|(id, s)| {
                    let (token, amount, _) = reservation_inputs(&s.proposal, s.is_buyer, &self.config.cc_token_id);
                    (token == liquidity::CC_TOKEN).then(|| (id.clone(), amount))
                })
                .collect()
        };
        lm.promised_cc(&adopted).await
    }

    /// Proposals currently held (neither adopted nor rejected yet).
    pub fn held_count(&self) -> usize {
        self.held_until.len()
    }

    /// Handle status change for an existing settlement
    async fn handle_status_changed(&mut self, proposal: &SettlementProposal) -> Result<()> {
        if let Some(state) = self.active_settlements.get(&proposal.proposal_id) {
            // Skip if status hasn't actually changed (stream replays)
            if state.proposal.status == proposal.status {
                return Ok(());
            }
            let status_name = match proposal.status {
                0 => "Unspecified",
                1 => "Pending",
                2 => "Settled",
                3 => "Cancelled",
                4 => "Failed",
                _ => "Unknown",
            };
            info!("[{}] Settlement status changed: {}", proposal.proposal_id, status_name);
            self.needs_readvance.insert(proposal.proposal_id.clone());
        }
        Ok(())
    }

    /// Advance all active settlements in parallel (called by polling timer)
    ///
    /// Spawns each settlement as a tokio task bounded by the semaphore.
    /// Results are collected on the next call via `collect_results()`.
    pub async fn advance_all_settlements(&mut self) {
        // First, collect results from previously spawned tasks
        let readvance_ids = self.collect_results().await;
        self.needs_readvance.extend(readvance_ids);

        // Drain needs_readvance: these settlements have actual work to do
        // (on-chain state change detected, step completed in-task, etc.).
        // Clear their cooldowns so they're immediately eligible, and spawn
        // them before the rest to prevent starvation by Wait polling.
        let mut priority_ids: Vec<String> = self.needs_readvance.drain()
            .filter(|pid| self.active_settlements.contains_key(pid))
            .collect();
        for pid in &priority_ids {
            self.failed_settlements.remove(pid);
        }
        // Within priority bucket, newest first.
        priority_ids.sort_by_key(|id| std::cmp::Reverse(uuid_v7_ms(id)));

        // Build spawn list: priority IDs first, then remaining active settlements
        // sorted newest-first by UUID-v7 timestamp. Fresh RFQ-driven proposals
        // must never queue behind stale buyer-abandoned flows.
        // HashSet for O(1) membership checks (avoids O(n²) Vec::contains at scale).
        let seen: HashSet<&str> = priority_ids.iter().map(|s| s.as_str()).collect();
        let mut tail: Vec<String> = self.active_settlements.keys()
            .filter(|k| !seen.contains(k.as_str()))
            .cloned()
            .collect();
        drop(seen);
        tail.sort_by_key(|id| std::cmp::Reverse(uuid_v7_ms(id)));

        let mut proposal_ids: Vec<String> = Vec::with_capacity(priority_ids.len().saturating_add(tail.len()));
        proposal_ids.extend(priority_ids);
        proposal_ids.extend(tail);

        let total_proposals = proposal_ids.len();
        let mut spawned: usize = 0;
        let mut skipped_in_progress: usize = 0;
        let mut skipped_backoff: usize = 0;
        let mut hit_cap = false;

        for proposal_id in proposal_ids {
            // Skip if already being processed by a spawned task
            if self.in_progress.contains_key(&proposal_id) {
                skipped_in_progress = skipped_in_progress.saturating_add(1);
                continue;
            }

            // Skip if in backoff from a previous failure. A proposal already past
            // its deadline cuts short a long PRE-expiry cooldown once (so the
            // deadline watchdog can release the reservation promptly instead of
            // after up to 10 min of Wait cooldown); cooldowns set AFTER expiry are
            // already capped at EXPIRED_RETRY_SECS in apply_result, bounding the
            // advance cadence rather than re-polling on every 2s tick.
            if let Some(f) = self.failed_settlements.get(&proposal_id)
                && Instant::now() < f.next_retry
            {
                let cut_short = f.next_retry
                    > crate::order_manager::deadline_after(Duration::from_secs(EXPIRED_RETRY_SECS))
                    && self.past_deadline(&proposal_id);
                if !cut_short {
                    skipped_backoff = skipped_backoff.saturating_add(1);
                    continue;
                }
            }

            // Cap actual spawns per cycle. Remaining proposals get picked up
            // on the next 2s `collect_and_readvance` tick. Skipped items
            // (already in_progress / in backoff) don't count toward the cap.
            if spawned >= MAX_ADVANCE_SPAWNS_PER_CYCLE {
                hit_cap = true;
                break;
            }

            // Try to acquire a semaphore permit (non-blocking)
            let permit = match self.semaphore.clone().try_acquire_owned() {
                Ok(p) => p,
                Err(_) => {
                    // Report waiting (runnable, blocked only on a permit) and
                    // backoff (cooling down, not runnable yet) separately —
                    // lumping them together made a burst of cooldown wake-ups
                    // read as a huge runnable queue. Reaching here always means
                    // the current proposal is runnable (it passed the
                    // in-progress and backoff skips above) yet no permit was
                    // free, so there is genuine permit contention → warn.
                    let (in_progress, max_threads, in_backoff, waiting) =
                        self.thread_utilization();
                    warn!(
                        "All {} settlement threads busy ({} in-progress, {} waiting, {} in backoff), will retry next cycle",
                        max_threads, in_progress, waiting, in_backoff,
                    );
                    break;
                }
            };

            if self.spawn_settlement_task(proposal_id, permit, true) {
                spawned = spawned.saturating_add(1);
            }

            // No spawn-site stagger: spawned tasks each do 0–2s jitter inside
            // before any Canton tx (see spawn_settlement_task initial_jitter),
            // and the semaphore caps RPC concurrency.
            if self.shutdown.is_shutting_down() {
                break;
            }
        }

        if hit_cap {
            let deferred = total_proposals
                .saturating_sub(spawned)
                .saturating_sub(skipped_in_progress)
                .saturating_sub(skipped_backoff);
            info!(
                "advance_all hit spawn cap ({}): {} deferred to next cycle (in_progress={}, backoff={})",
                MAX_ADVANCE_SPAWNS_PER_CYCLE, deferred, skipped_in_progress, skipped_backoff,
            );
        }
    }

    /// Handle queued stream updates in order within `budget`, then advance
    /// each proposal they touched once. Unhandled updates stay in `backlog`.
    pub async fn apply_stream_batch(
        &mut self,
        backlog: &mut VecDeque<SettlementUpdate>,
        per_update: Duration,
        budget: Duration,
    ) -> StreamBatchOutcome {
        let started = Instant::now();
        let mut outcome = StreamBatchOutcome::default();
        let mut touched: IndexSet<String> = IndexSet::new();

        while !self.shutdown.is_shutting_down() {
            // The first update always runs, so a zero budget still progresses
            if outcome.handled > 0 && started.elapsed() >= budget {
                break;
            }
            let Some(update) = backlog.pop_front() else { break };
            outcome.handled = outcome.handled.saturating_add(1);
            outcome.affects_grid |= affects_grid(&update);

            let update_proposal_id = update.proposal.as_ref().map(|p| p.proposal_id.clone());
            let update_desc = format!(
                "{} event={} market={}",
                update.proposal.as_ref().map(|p| p.proposal_id.as_str()).unwrap_or("?"),
                update.event_type,
                update.proposal.as_ref().map(|p| p.market_id.as_str()).unwrap_or("?"),
            );
            match tokio::time::timeout(per_update, self.handle_settlement_update(update)).await {
                Ok(Ok(())) => {
                    if let Some(pid) = update_proposal_id {
                        touched.insert(pid);
                    }
                }
                Ok(Err(e)) => error!("[{}] Error handling settlement update: {:#}", update_desc, e),
                Err(_) => warn!(
                    "[{}] Settlement update handling timed out after {}s",
                    update_desc,
                    per_update.as_secs()
                ),
            }
        }

        outcome.touched = touched.len();
        outcome.spawned = self.advance_proposals(touched).await;
        outcome
    }

    /// Advance the given proposals now (stream-driven), each at most once.
    /// Busy permits or the spawn cap defer the rest to `needs_readvance`.
    pub async fn advance_proposals(&mut self, proposal_ids: IndexSet<String>) -> usize {
        // Collect finished results first (frees semaphore permits)
        let readvance_ids = self.collect_results().await;
        self.needs_readvance.extend(readvance_ids);

        let mut spawned = 0usize;
        for proposal_id in proposal_ids {
            // Must be active and not already in-progress
            if !self.active_settlements.contains_key(&proposal_id) {
                continue;
            }
            if self.in_progress.contains_key(&proposal_id) {
                // The running task may return a Wait from state older than this event
                self.rearm_on_result.insert(proposal_id);
                continue;
            }

            // Clear backoff — stream update means new state to process
            self.failed_settlements.remove(&proposal_id);
            self.needs_readvance.remove(&proposal_id);

            if spawned >= MAX_ADVANCE_SPAWNS_PER_CYCLE || self.shutdown.is_shutting_down() {
                self.needs_readvance.insert(proposal_id);
                continue;
            }
            let Ok(permit) = self.semaphore.clone().try_acquire_owned() else {
                self.needs_readvance.insert(proposal_id);
                continue;
            };

            // Act now for the first few; stagger the rest of a large batch
            let jitter = spawned >= STREAM_IMMEDIATE_SPAWNS;
            if self.spawn_settlement_task(proposal_id, permit, jitter) {
                spawned = spawned.saturating_add(1);
            }
        }
        spawned
    }

    /// Spawn a single settlement advancement task; false if the proposal is gone.
    /// Shared by advance_all_settlements() and advance_proposals().
    fn spawn_settlement_task(
        &mut self,
        proposal_id: String,
        permit: tokio::sync::OwnedSemaphorePermit,
        initial_jitter: bool,
    ) -> bool {
        let Some(state) = self.active_settlements.get(&proposal_id).cloned() else {
            drop(permit);
            return false;
        };
        let config = self.config.clone();
        let backend = Arc::clone(&self.backend);
        let tracker = Arc::clone(&self.tracker);
        let liquidity_manager = self.liquidity_manager.clone();
        let shutdown = self.shutdown.clone();
        let action_log = Arc::clone(&self.action_log);
        let pid = proposal_id.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<(AdvanceResult, SettlementState)>();

        let handle = try_spawn("settlement task", async move {
            let mut permit = Some(permit); // droppable before allocate

            if initial_jitter {
                // Initial jitter to stagger threads (0-2s) — wakes early on shutdown
                let jitter = clock::jitter_ms(2000);
                shutdown.sleep(Duration::from_millis(jitter)).await;
            }

            let step = |local_state: SettlementState, is_shutting_down: bool| {
                advance_single(
                    pid.clone(),
                    local_state,
                    config.clone(),
                    backend.clone(),
                    tracker.clone(),
                    liquidity_manager.clone(),
                    is_shutting_down,
                    action_log.clone(),
                )
            };
            let (advance_result, local_state) = step_until_done(&pid, state, &shutdown, step).await;
            // NeedsAllocate: release settlement permit before blocking on payment queue
            if let AdvanceResult::NeedsAllocate {
                ref proposal_id, ref dvp_cid, allocation_cc, is_buyer,
            } = advance_result {
                // Release settlement permit — allows other settlements to start
                drop(permit.take());

                let alloc_result = tokio::time::timeout(
                    Duration::from_secs(600),
                    backend.allocate(&local_state.proposal, dvp_cid, allocation_cc),
                ).await;
                let alloc_result = match alloc_result {
                    Ok(r) => r,
                    Err(_) => Err(anyhow::anyhow!("Allocate timed out after 600s")),
                };
                match alloc_result {
                    Ok(step_result) => {
                        let allocated_at = Instant::now();
                        // Record allocation completed event
                        let event_type = if is_buyer {
                            SettlementEventType::AllocationBuyerCompleted
                        } else {
                            SettlementEventType::AllocationSellerCompleted
                        };
                        let jwt = match config_jwt(&config) {
                            Ok(j) => j,
                            Err(e) => {
                                warn!("[{}] JWT gen for alloc event failed: {}", proposal_id, e);
                                String::new()
                            }
                        };
                        if !jwt.is_empty()
                            && let Ok(mut rpc_client) = OrderbookRpcClient::connect(
                                &config.orderbook_grpc_url, Some(jwt),
                            ).await.and_then(|c| c.with_config(&config))
                        {
                            record_step_completed(
                                &mut rpc_client, proposal_id, &config.party_id,
                                is_buyer, event_type,
                                &step_result.update_id, &step_result.contract_id,
                            ).await;
                        }

                        let final_result = AdvanceResult::StepCompleted {
                            proposal_id: proposal_id.clone(),
                            stage: SettlementStage::Allocated,
                            dvp_proposal_cid: None,
                            dvp_cid: None,
                            allocation_cid: Some(step_result.contract_id),
                            pending_traffic: 0,
                            allocated_at: Some(allocated_at),
                        };
                        let _ = tx.send((final_result, local_state));
                    }
                    Err(e) => {
                        let err_result = AdvanceResult::Error {
                            proposal_id: proposal_id.clone(),
                            error: format!("Allocate failed: {:#}", e),
                        };
                        let _ = tx.send((err_result, local_state));
                    }
                }
                return;
            }

            let _ = tx.send((advance_result, local_state));
        });
        let Some(handle) = handle else { return false };
        self.in_progress.insert(proposal_id.clone(), Instant::now());
        self.pending_results.push((proposal_id, rx));
        self.task_handles.push(handle);
        true
    }


    /// Collect completed results from spawned tasks.
    ///
    /// Returns proposal IDs that completed a step and should be re-advanced.
    async fn collect_results(&mut self) -> Vec<String> {
        let mut still_pending = Vec::new();
        let mut completed = Vec::new();
        let mut readvance_ids = Vec::new();

        let mut orphaned: Vec<String> = Vec::new();
        for (proposal_id, mut rx) in self.pending_results.drain(..) {
            match rx.try_recv() {
                Ok((result, mut final_state)) => {
                    self.in_progress.remove(&proposal_id);
                    let mut gained = (false, false);
                    // Update active_settlements with accumulated state from the task
                    if let Some(state) = self.active_settlements.get_mut(&proposal_id) {
                        gained = (
                            final_state.dvp_proposal_cid.is_none() && state.dvp_proposal_cid.is_some(),
                            final_state.dvp_cid.is_none() && state.dvp_cid.is_some(),
                        );
                        // Keep CIDs that sync discovered while the task was in flight
                        final_state.dvp_proposal_cid =
                            final_state.dvp_proposal_cid.or(state.dvp_proposal_cid.take());
                        final_state.dvp_cid = final_state.dvp_cid.or(state.dvp_cid.take());
                        final_state.allocation_cid =
                            final_state.allocation_cid.or(state.allocation_cid.take());
                        *state = final_state;
                    } else {
                        // Stream-terminal race: a Settled/Cancelled stream event
                        // removed this settlement while its task was mid-advance.
                        // The task may have made the reservation (ensure_reserved)
                        // AFTER the terminal handler's release ran against nothing.
                        // Release both halves — the LM half would self-heal via
                        // retain_commitments, but the tracker's pending_quantity
                        // has no reconciler and would leak permanently (and be
                        // persisted across restarts).
                        orphaned.push(proposal_id.clone());
                    }
                    completed.push((result, gained));
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Empty) => {
                    // Still running
                    still_pending.push((proposal_id, rx));
                }
                Err(tokio::sync::oneshot::error::TryRecvError::Closed) => {
                    // Task panicked or was cancelled
                    warn!("[{}] Settlement task dropped without sending result", proposal_id);
                    self.in_progress.remove(&proposal_id);
                    self.rearm_on_result.remove(&proposal_id);
                }
            }
        }

        self.pending_results = still_pending;

        // Release reservations for results that raced a stream terminal
        for proposal_id in orphaned {
            {
                let mut t = self.tracker.lock().await;
                t.mark_failed(&proposal_id);
            }
            self.release_commitment(&proposal_id);
        }

        // Emit consolidated NextAction summary
        let actions: Vec<(String, &'static str)> = self.action_log.lock().await.drain(..).collect();
        if !actions.is_empty() {
            let mut by_action: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
            for (pid, action) in &actions {
                by_action.entry(action).or_default().push(pid.as_str());
            }
            let summary: Vec<String> = by_action.iter()
                .map(|(action, ids)| format!("{}({})", action, ids.join(", ")))
                .collect();
            info!("Settlement actions: {}", summary.join(", "));
        }

        // Apply all completed results
        for (result, (gained_proposal_cid, gained_dvp_cid)) in completed {
            let pid = result.proposal_id().to_string();
            let is_wait = matches!(result, AdvanceResult::Wait { .. });
            let cid_found = cid_since_found(&result, gained_proposal_cid, gained_dvp_cid);
            if result.should_readvance() {
                readvance_ids.push(pid.clone());
            }
            self.apply_result(result).await;
            // Touched while running: drop the cooldown a stale Wait just set
            if self.rearm_on_result.remove(&pid) && is_wait && self.active_settlements.contains_key(&pid) {
                self.failed_settlements.remove(&pid);
                readvance_ids.push(pid);
            } else if cid_found && self.active_settlements.contains_key(&pid) {
                // Sync merged the missing CID while the task ran: retry without the CID backoff
                self.failed_settlements.remove(&pid);
                readvance_ids.push(pid);
            }
        }

        // Warn about long-running tasks (may be stuck, holding semaphore permit)
        for (pid, started_at) in &self.in_progress {
            if started_at.elapsed() > Duration::from_secs(600) {
                warn!("[{}] Settlement task running for {:?} (may be stuck)", pid, started_at.elapsed());
            }
        }

        // Clean up finished JoinHandles
        self.task_handles.retain(|h| !h.is_finished());
        readvance_ids
    }

    /// Collect results from spawned tasks and re-advance any that completed a step.
    ///
    /// Called by the 2s result-collection timer in the runner. This ensures:
    /// 1. Spawned task results are collected quickly (not waiting for next poll cycle)
    /// 2. Settlements that completed a step are immediately re-advanced (looping)
    pub async fn collect_and_readvance(&mut self) {
        let readvance_ids = self.collect_results().await;

        // Merge spawned task results with needs_readvance
        for pid in readvance_ids {
            self.needs_readvance.insert(pid);
        }

        // Spawn parallel tasks for all settlements needing advancement.
        // advance_all_settlements iterates active_settlements and spawns
        // tasks for any not already in_progress or in backoff.
        self.advance_all_settlements().await;
    }

    /// Apply a single AdvanceResult to the executor state
    async fn apply_result(&mut self, result: AdvanceResult) {
        match result {
            AdvanceResult::StepCompleted {
                proposal_id, stage, dvp_proposal_cid, dvp_cid, allocation_cid, pending_traffic, allocated_at,
            } => {
                if let Some(at) = allocated_at {
                    self.mark_allocated(&proposal_id, at);
                }
                if let Some(state) = self.active_settlements.get_mut(&proposal_id) {
                    state.stage = stage;
                    if dvp_proposal_cid.is_some() {
                        state.dvp_proposal_cid = dvp_proposal_cid;
                    }
                    if dvp_cid.is_some() {
                        state.dvp_cid = dvp_cid;
                    }
                    if allocation_cid.is_some() {
                        state.allocation_cid = allocation_cid;
                    }
                    state.pending_traffic = pending_traffic;
                }
                self.failed_settlements.remove(&proposal_id);
            }
            AdvanceResult::Preconfirmed { proposal_id } => {
                if let Some(state) = self.active_settlements.get_mut(&proposal_id) {
                    state.stage = SettlementStage::ProposalReceived;
                }
                self.failed_settlements.remove(&proposal_id);
            }
            AdvanceResult::Rejected { proposal_id } => {
                self.release_commitment(&proposal_id);
                insert_bounded_dedup(&mut self.rejected_proposals, proposal_id.clone());
                self.active_settlements.shift_remove(&proposal_id);
                self.failed_settlements.remove(&proposal_id);
                self.needs_readvance.remove(&proposal_id);
            }
            AdvanceResult::Terminal { proposal_id } => {
                // Record the inflow (token received from the counterparty) before
                // removing the entry, then release the CC reservation.
                self.record_settlement_inflow(&proposal_id);
                self.release_commitment(&proposal_id);
                insert_bounded_dedup(&mut self.completed_proposals, proposal_id.clone());
                self.active_settlements.shift_remove(&proposal_id);
                self.failed_settlements.remove(&proposal_id);
                self.needs_readvance.remove(&proposal_id);
            }
            AdvanceResult::Wait { proposal_id } => {
                // Exponential cooldown for consecutive Waits: 30, 60, 120, 240,
                // 480, 600 (capped). Without this, Wait settlements are re-polled
                // every 2s, consuming semaphore permits and starving actionable
                // settlements. When counterparty acts, sync_on_chain_contracts
                // / stream-driven advance_proposals / step completion all
                // `.remove()` the entry — so `or_insert` creates a fresh one with
                // wait_count=0, resetting the backoff naturally.
                let expired = self.past_deadline(&proposal_id);
                let entry = self.failed_settlements.entry(proposal_id.clone())
                    .or_insert(FailedSettlement {
                        retry_count: 0,
                        wait_count: 0,
                        next_retry: Instant::now(),
                        first_transient_at: None,
                        cid_waiting: None,
                    });
                entry.retry_count = 0; // Not a failure — don't accumulate
                entry.wait_count = entry.wait_count.saturating_add(1);
                if entry.wait_count == STILL_WAITING_REPORT {
                    info!("[{}] Still waiting on the counterparty after {} checks", proposal_id, entry.wait_count);
                }
                let mut delay = FailedSettlement::wait_delay(entry.wait_count);
                if expired {
                    // Past-deadline: keep advancing at a bounded cadence so the
                    // deadline watchdog can conclude and release the reservation.
                    delay = delay.min(Duration::from_secs(EXPIRED_RETRY_SECS));
                }
                entry.next_retry = crate::order_manager::deadline_after(delay);
                entry.cid_waiting = None;
                debug!(
                    "[{}] Wait #{}: cooldown {}s",
                    proposal_id, entry.wait_count, delay.as_secs()
                );
            }
            AdvanceResult::Error { proposal_id, error } => {
                let unresolvable = error.contains(UNRESOLVED_INSTRUMENT);
                let is_permanent = unresolvable
                    || error.contains("deadline-exceeded")
                    || error.contains("DA.Exception.PreconditionFailed")
                    || error.contains("PreconditionFailed")
                    || error.contains("PRECONDITION_FAILED");
                let is_inactive = error.contains("INACTIVE_CONTRACTS");
                let is_transient = !is_permanent && (is_inactive
                    || error.contains(liquidity::FEE_CAPACITY_UNKNOWN)
                    || error.contains("No Dvp contract ID found")
                    || error.contains("No DvpProposal CID found"));
                let expired = self.past_deadline(&proposal_id);
                let entry = self.failed_settlements.entry(proposal_id.clone())
                    .or_insert(FailedSettlement {
                        retry_count: 0,
                        wait_count: 0,
                        next_retry: Instant::now(),
                        first_transient_at: None,
                        cid_waiting: None,
                    });
                if is_permanent {
                    entry.retry_count = FailedSettlement::max_retries();
                } else if !is_transient {
                    entry.retry_count = entry.retry_count.saturating_add(1);
                }

                if entry.is_exhausted() {
                    error!(
                        "[{}] Settlement permanently failed after {} retries: {:#}",
                        proposal_id, entry.retry_count, error
                    );
                    // Tell the server we've abandoned it (pre-allocation only) so it
                    // reaches a terminal DB status and stops being re-surfaced by
                    // poll_pending_proposals. Best-effort; read stage before removal.
                    if self.is_pre_allocation(&proposal_id) {
                        let reason = if unresolvable {
                            "agent abandoned: an instrument has no registry admin"
                        } else {
                            "agent abandoned: deadline/error exhausted"
                        };
                        self.notify_server_cancel(&proposal_id, reason);
                    }
                    if unresolvable {
                        self.report_unresolved_leg(&proposal_id, &error);
                    }
                    self.release_commitment(&proposal_id);
                    {
                        let mut t = self.tracker.lock().await;
                        t.mark_failed(&proposal_id);
                    }
                    // Record as terminal so polling won't re-discover and re-add it
                    // (and so a restart won't resume it). Mirrors the Rejected arm.
                    // Without this, an expired/permanently-failed proposal that the
                    // server still returns as pending loops forever.
                    insert_bounded_dedup(&mut self.rejected_proposals, proposal_id.clone());
                    self.active_settlements.shift_remove(&proposal_id);
                    self.failed_settlements.remove(&proposal_id);
                    self.needs_readvance.remove(&proposal_id);
                    self.update_actionable_count();
                    return;
                }

                let mut delay = if is_transient {
                    Duration::from_secs(10)
                } else {
                    FailedSettlement::retry_delay(entry.retry_count)
                };
                if expired {
                    // Past-deadline: bounded cadence (see EXPIRED_RETRY_SECS) —
                    // fast enough for prompt release, slow enough that an RPC
                    // outage doesn't burn through retries in seconds.
                    delay = delay.min(Duration::from_secs(EXPIRED_RETRY_SECS));
                }
                entry.next_retry = crate::order_manager::deadline_after(delay);
                if is_transient {
                    let is_cid_waiting = error.contains("No Dvp contract ID found")
                        || error.contains("No DvpProposal CID found");

                    if is_cid_waiting {
                        if entry.first_transient_at.is_none() {
                            entry.first_transient_at = Some(Instant::now());
                        }
                        entry.cid_waiting = Some(if error.contains("No DvpProposal CID found") {
                            CidWaitingType::DvpProposal
                        } else {
                            CidWaitingType::DvpContract
                        });
                        let waiting_secs = entry.first_transient_at
                            .map(|t| t.elapsed().as_secs())
                            .unwrap_or(0);
                        if waiting_secs > 600 {
                            warn!(
                                "[{}] Waiting {:?}: {} (stuck for {}s)",
                                proposal_id, delay, error, waiting_secs
                            );
                        } else {
                            info!(
                                "[{}] Waiting {:?}: {}",
                                proposal_id, delay, error
                            );
                        }
                    } else {
                        // INACTIVE_CONTRACTS and other transient: keep as info
                        entry.cid_waiting = None;
                        info!(
                            "[{}] Waiting {:?}: {}",
                            proposal_id, delay, error
                        );
                    }
                } else {
                    entry.cid_waiting = None;
                    warn!(
                        "[{}] Settlement error (retry {}/{} in {:?}): {:#}",
                        proposal_id, entry.retry_count, FailedSettlement::max_retries(), delay, error
                    );
                }
            }
            AdvanceResult::Timeout { proposal_id } => {
                let entry = self.failed_settlements.entry(proposal_id.clone())
                    .or_insert(FailedSettlement {
                        retry_count: 0,
                        wait_count: 0,
                        next_retry: Instant::now(),
                        first_transient_at: None,
                        cid_waiting: None,
                    });
                entry.retry_count = entry.retry_count.saturating_add(1);

                if entry.is_exhausted() {
                    error!(
                        "[{}] Settlement permanently failed after {} timeouts",
                        proposal_id, entry.retry_count
                    );
                    // Tell the server we've abandoned it (pre-allocation only) so it
                    // reaches a terminal DB status and stops being re-surfaced. Best-
                    // effort; read stage before removal.
                    if self.is_pre_allocation(&proposal_id) {
                        self.notify_server_cancel(&proposal_id, "agent abandoned: settlement timed out");
                    }
                    // Release the CC reservation, mirroring the sibling terminal
                    // arms (Rejected/Terminal/Error-exhausted). Without this the
                    // orphan leaks until the next heartbeat reconcile.
                    self.release_commitment(&proposal_id);
                    {
                        let mut t = self.tracker.lock().await;
                        t.mark_failed(&proposal_id);
                    }
                    // Record as terminal so polling won't re-discover and re-add it
                    // (and so a restart won't resume it). Mirrors the Rejected arm.
                    insert_bounded_dedup(&mut self.rejected_proposals, proposal_id.clone());
                    self.active_settlements.shift_remove(&proposal_id);
                    self.failed_settlements.remove(&proposal_id);
                    self.needs_readvance.remove(&proposal_id);
                    self.update_actionable_count();
                    return;
                }

                // Short backoff for timeouts (likely transient sequencer backpressure)
                entry.next_retry = crate::order_manager::deadline_after(Duration::from_secs(10));
                warn!(
                    "[{}] Settlement timed out (retry {}/{} in 10s)",
                    proposal_id, entry.retry_count, FailedSettlement::max_retries()
                );
            }
            AdvanceResult::NeedsAllocate { .. } => {
                // Should never reach apply_result — handled in the spawned task loop
                warn!("Unexpected NeedsAllocate in apply_result");
            }
        }
        self.update_actionable_count();
    }

    /// Drain all in-progress tasks (for graceful shutdown)
    pub async fn drain_tasks(&mut self) -> usize {
        self.drain_tasks_until(std::future::pending()).await
    }

    /// [`Self::drain_tasks`] that also ends when `stop` resolves.
    pub async fn drain_tasks_until(&mut self, stop: impl std::future::Future<Output = ()>) -> usize {
        self.drain_tasks_within(DRAIN_TIMEOUT, stop).await
    }

    /// Wait up to `limit`, or until `stop`, for in-progress tasks, then abort the ones still running.
    async fn drain_tasks_within(&mut self, limit: Duration, stop: impl std::future::Future<Output = ()>) -> usize {
        let handles: Vec<_> = std::mem::take(&mut self.task_handles);
        let count = handles.len();
        if count > 0 {
            info!("Waiting for {} in-progress settlement task(s)...", count);
            let started = Instant::now();
            let aborts: Vec<_> = handles.iter().map(|h| h.abort_handle()).collect();
            let ended = tokio::select! {
                biased;
                joined = tokio::time::timeout(limit, join_all(handles)) => joined.is_err().then_some("drain bound reached"),
                () = stop => Some("stop window ended"),
            };
            if let Some(why) = ended {
                let left = aborts.iter().filter(|a| !a.is_finished()).count();
                warn!(
                    "{} settlement task(s) still running after {}s ({}); aborting them",
                    left, started.elapsed().as_secs(), why,
                );
                for a in &aborts {
                    a.abort();
                }
            }
            info!("Settlement task drain ended after {}ms", started.elapsed().as_millis());
            if tokio::time::timeout(COLLECT_AT_DRAIN_TIMEOUT, self.collect_results()).await.is_err() {
                warn!(
                    "Collecting settlement results still running after {}s; not waiting for the rest",
                    COLLECT_AT_DRAIN_TIMEOUT.as_secs()
                );
            }
        }
        count
    }

    /// Reset retry backoffs for all failed settlements.
    ///
    /// Called when connectivity is restored (stream reconnect or poll recovery)
    /// so that settlements stuck in long backoff retry immediately.
    pub fn reset_failed_backoffs(&mut self) {
        if self.failed_settlements.is_empty() {
            return;
        }
        let count = self.failed_settlements.len();
        for entry in self.failed_settlements.values_mut() {
            entry.next_retry = Instant::now();
        }
        info!(
            "Connectivity restored: reset backoff for {} failed settlement(s)",
            count
        );
    }

    /// Poll for pending settlement proposals and process any new ones
    ///
    /// This is a fallback for missed stream events — discovers proposals via
    /// GetSettlementProposals RPC and feeds them through the normal handler.
    ///
    /// Returns `true` if the RPC call succeeded, `false` on connection failure.
    pub async fn poll_pending_proposals(&mut self, client: &mut OrderbookClient) -> bool {
        let proposals = match client.get_pending_proposals().await {
            Ok(p) => p,
            Err(e) => {
                warn!("Failed to poll pending proposals: {}", e);
                self.recheck_cc_waits().await;
                return false;
            }
        };
        self.feed_polled_proposals(proposals).await;
        true
    }

    /// Re-check proposals waiting for a CC refresh from their copies once their hold ends, so a
    /// wait still ends while the listing fails.
    async fn recheck_cc_waits(&mut self) {
        let now = Instant::now();
        let due: Vec<SettlementProposal> = self
            .cc_waits
            .iter()
            .filter(|(id, _)| !self.held_until.get(*id).is_some_and(|(until, _)| now < *until))
            .map(|(_, w)| w.proposal.clone())
            .collect();
        for proposal in due {
            let update = SettlementUpdate {
                event_type: EventType::ProposalCreated as i32,
                proposal: Some(proposal),
                timestamp: None,
            };
            if let Err(e) = self.handle_settlement_update(update).await {
                warn!("Error re-checking a proposal waiting for CC: {}", e);
            }
        }
    }

    /// Feed polled proposals through the normal handler, skipping held ones;
    /// holds on ids the server no longer returns are dropped.
    async fn feed_polled_proposals(&mut self, proposals: Vec<SettlementProposal>) {
        let returned: HashSet<&str> = proposals.iter().map(|p| p.proposal_id.as_str()).collect();
        self.held_until.retain(|id, _| returned.contains(id.as_str()));
        self.cc_waits.retain(|id, _| returned.contains(id.as_str()));

        for proposal in proposals {
            if self.active_settlements.contains_key(&proposal.proposal_id) {
                continue;
            }
            if self.rejected_proposals.contains(&proposal.proposal_id) {
                continue;
            }
            if self.completed_proposals.contains(&proposal.proposal_id) {
                continue;
            }
            let now = Instant::now();
            if self.held_until.get(&proposal.proposal_id).is_some_and(|(until, _)| now < *until) {
                continue;
            }
            if self.cc_waits.contains_key(&proposal.proposal_id) {
                debug!("Discovered pending proposal via polling: {}", proposal.proposal_id);
            } else {
                info!("Discovered pending proposal via polling: {}", proposal.proposal_id);
            }
            let update = SettlementUpdate {
                event_type: EventType::ProposalCreated as i32,
                proposal: Some(proposal),
                timestamp: None,
            };
            if let Err(e) = self.handle_settlement_update(update).await {
                warn!("Error processing polled proposal: {}", e);
            }
        }
    }

    /// Reads the server status of tracker records that no stream event, poll or task attends,
    /// and ends those the server reports terminal as a stream event would; bounded by `pass`.
    pub async fn reconcile_unattended<F, Fut>(&mut self, read: F, pass: ReconcilePass) -> ReconcileReport
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<Option<SettlementProposal>>>,
    {
        use futures::StreamExt;
        let mut report = ReconcileReport::default();
        if self.shutdown.is_shutting_down() {
            return report;
        }
        let tracked = match tokio::time::timeout(RECONCILE_LOCK_LIMIT, self.tracker.lock()).await {
            Ok(tracker) => tracker.settlement_ids(),
            Err(_) => {
                debug!("Settlement reconcile skipped: order tracker still locked after {:?}", RECONCILE_LOCK_LIMIT);
                return report;
            }
        };
        let candidates = self.reconcile_candidates(tracked, pass);
        if candidates.is_empty() {
            return report;
        }
        let started = Instant::now();
        for id in &candidates {
            self.reconcile_reads.insert(id.clone(), Some(started));
        }

        let per_read = pass.per_read;
        let reads = candidates.iter().cloned().map(|id| {
            let pending = read(id.clone());
            async move { (id, tokio::time::timeout(per_read, pending).await) }
        });
        let mut reads = futures::stream::iter(reads).buffer_unordered(pass.concurrency.max(1));
        let mut results = Vec::new();
        let shutdown = self.shutdown.clone();
        let collect = async {
            loop {
                tokio::select! {
                    next = reads.next() => match next {
                        Some(result) => results.push(result),
                        None => break,
                    },
                    _ = shutdown.wait() => break,
                }
            }
        };
        if tokio::time::timeout_at(clock::deadline_after(pass.budget), collect).await.is_err() {
            debug!("Settlement reconcile: the {:?} budget ended with reads still running", pass.budget);
        }
        drop(reads);

        report.read = candidates.len();
        report.errors = candidates.len().saturating_sub(results.len());
        let party = self.config.party_id.clone();
        // After one lock wait runs out the rest are left, so the pass waits at most once
        let mut tracker_stuck = false;
        for (id, outcome) in results {
            let proposal = match outcome {
                Ok(Ok(Some(p))) if p.proposal_id == id && (p.buyer == party || p.seller == party) => p,
                Ok(Ok(_)) => {
                    report.unknown = report.unknown.saturating_add(1);
                    continue;
                }
                Ok(Err(e)) => {
                    report.errors = report.errors.saturating_add(1);
                    debug!("[{}] Settlement reconcile read failed: {:#}", id, e);
                    continue;
                }
                Err(_) => {
                    report.errors = report.errors.saturating_add(1);
                    debug!("[{}] Settlement reconcile read timed out after {:?}", id, per_read);
                    continue;
                }
            };
            let attended = self.active_settlements.contains_key(&id) || self.in_progress.contains_key(&id);
            let Some(status) = FinalStatus::of(&proposal).filter(|_| !attended) else {
                report.open = report.open.saturating_add(1);
                continue;
            };
            if tracker_stuck
                || tokio::time::timeout(RECONCILE_LOCK_LIMIT, self.apply_final(&id, status)).await.is_err()
            {
                tracker_stuck = true;
                report.errors = report.errors.saturating_add(1);
                debug!("[{}] Settlement reconcile: order tracker still locked after {:?}", id, RECONCILE_LOCK_LIMIT);
                continue;
            }
            report.cleared = report.cleared.saturating_add(1);
            info!("[{}] Settlement reconciled: market {}, server status {}", id, proposal.market_id, status.label());
        }
        if report.cleared > 0 {
            self.update_actionable_count();
        }

        let ReconcileReport { read, cleared, open, unknown, errors } = report;
        if errors > 0 {
            warn!(
                "Settlement reconcile: {} read, {} cleared, {} still open, {} unknown, {} failed reads",
                read, cleared, open, unknown, errors
            );
        } else {
            info!(
                "Settlement reconcile: {} read, {} cleared, {} still open, {} unknown, {} failed reads",
                read, cleared, open, unknown, errors
            );
        }
        report
    }

    /// Records due for a reconcile read: never read ones first, oldest id first, then the least
    /// recently read. Those past `max_reads` stay due at any age; untracked ones are forgotten.
    fn reconcile_candidates(&mut self, tracked: Vec<String>, pass: ReconcilePass) -> Vec<String> {
        let known: HashSet<&str> = tracked.iter().map(String::as_str).collect();
        self.reconcile_reads.retain(|id, _| known.contains(id.as_str()));
        let now_ms = clock::now_millis();
        let min_age_ms = u64::try_from(pass.min_age.as_millis()).unwrap_or(u64::MAX);
        let mut never_read = Vec::new();
        let mut read_before = Vec::new();
        for id in tracked {
            if self.active_settlements.contains_key(&id) || self.in_progress.contains_key(&id) {
                continue;
            }
            match self.reconcile_reads.get(&id) {
                Some(Some(at)) => read_before.push((*at, id)),
                Some(None) => never_read.push((id_created_ms(&id), id)),
                None => {
                    let created = id_created_ms(&id);
                    if now_ms.saturating_sub(created) >= min_age_ms {
                        never_read.push((created, id));
                    }
                }
            }
        }
        never_read.sort_unstable();
        read_before.sort_unstable();
        let mut due = never_read
            .into_iter()
            .map(|(_, id)| id)
            .chain(read_before.into_iter().map(|(_, id)| id));
        let candidates: Vec<String> = due.by_ref().take(pass.max_reads).collect();
        for id in due {
            self.reconcile_reads.entry(id).or_insert(None);
        }
        candidates
    }

    /// True when a sync can help: every call while a proposal waits for a CID, else
    /// at most every `SYNC_MIN_INTERVAL` while a pre-allocation settlement lacks its Dvp CID.
    fn sync_due(&self, now: Instant) -> bool {
        let cid_waiting = self.failed_settlements.iter().any(|(id, f)| {
            f.cid_waiting.is_some() && self.active_settlements.contains_key(id)
        });
        if cid_waiting {
            return true;
        }
        let lacks_cid = self.active_settlements.values().any(|s| {
            is_pre_allocation_stage(s.stage) && s.dvp_cid.is_none()
        });
        lacks_cid
            && self
                .last_sync
                .is_none_or(|t| now.saturating_duration_since(t) >= SYNC_MIN_INTERVAL)
    }

    /// Sync on-chain DvpProposal and Dvp contracts with local state.
    pub async fn sync_on_chain_contracts(&mut self) {
        let now = Instant::now();
        if self.active_settlements.is_empty() || !self.sync_due(now) {
            return;
        }
        self.last_sync = Some(now);

        let settlement_ids: Vec<String> = self.active_settlements.keys().cloned().collect();
        let sync = self.backend.sync_contracts(&settlement_ids);
        let contracts = match tokio::time::timeout(SYNC_CONTRACTS_TIMEOUT, sync).await {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                warn!("sync_on_chain_contracts: {} ({} active settlements)", e, settlement_ids.len());
                return;
            }
            Err(_) => {
                warn!(
                    "sync_on_chain_contracts: timed out after {}s ({} active settlements)",
                    SYNC_CONTRACTS_TIMEOUT.as_secs(),
                    settlement_ids.len()
                );
                return;
            }
        };

        let mut found_proposals = 0u32;
        let mut found_dvps = 0u32;
        let mut found_allocations = 0u32;

        for contract in &contracts {
            let Some(state) = self.active_settlements.get_mut(&contract.settlement_id) else { continue };

            if contract.contract_type == "DvpProposal" && state.dvp_proposal_cid.is_none() {
                debug!("[{}] Discovered DvpProposal on-chain: {}", contract.settlement_id, contract.contract_id);
                state.dvp_proposal_cid = Some(contract.contract_id.clone());
                self.failed_settlements.remove(&contract.settlement_id);
                found_proposals = found_proposals.saturating_add(1);
            } else if contract.contract_type == "Dvp" && state.dvp_cid.is_none() {
                debug!("[{}] Discovered Dvp on-chain: {}", contract.settlement_id, contract.contract_id);
                state.dvp_cid = Some(contract.contract_id.clone());
                self.failed_settlements.remove(&contract.settlement_id);
                found_dvps = found_dvps.saturating_add(1);
            } else if contract.contract_type == "Allocation" && state.allocation_cid.is_none() {
                debug!("[{}] Discovered Allocation on-chain: {}", contract.settlement_id, contract.contract_id);
                state.allocation_cid = Some(contract.contract_id.clone());
                self.failed_settlements.remove(&contract.settlement_id);
                found_allocations = found_allocations.saturating_add(1);
            }
        }

        // Identify settlements still waiting for CIDs (only those already flagged as cid_waiting)
        let missing_proposal_ids: Vec<&str> = self.failed_settlements.iter()
            .filter(|(_, f)| matches!(f.cid_waiting, Some(CidWaitingType::DvpProposal)))
            .map(|(id, _)| id.as_str())
            .collect();
        let missing_dvp_ids: Vec<&str> = self.failed_settlements.iter()
            .filter(|(_, f)| matches!(f.cid_waiting, Some(CidWaitingType::DvpContract)))
            .map(|(id, _)| id.as_str())
            .collect();

        if !missing_proposal_ids.is_empty() || !missing_dvp_ids.is_empty() {
            warn!(
                "sync_on_chain_contracts: gRPC returned {} contracts (new: {} DvpProposal, {} Dvp, {} Allocation). \
                 Still missing: {} DvpProposal {:?}, {} Dvp {:?}",
                contracts.len(), found_proposals, found_dvps, found_allocations,
                missing_proposal_ids.len(), missing_proposal_ids,
                missing_dvp_ids.len(), missing_dvp_ids,
            );
        } else if found_proposals > 0 || found_dvps > 0 || found_allocations > 0 {
            info!(
                "sync_on_chain_contracts: gRPC returned {} contracts (new: {} DvpProposal, {} Dvp, {} Allocation)",
                contracts.len(), found_proposals, found_dvps, found_allocations,
            );
        }
    }

    /// Verify a user order by fetching it from the server.
    ///
    /// Distinguishes a definitive verdict from a failed lookup — only the
    /// former may drive a proposal reject (see the call site).
    async fn verify_user_order(
        &mut self,
        proposal: &SettlementProposal,
        order_id: u64,
        market_id: &str,
    ) -> UserOrderVerdict {
        // Infrastructure failures are NOT verdicts. In particular, GetOrders
        // with a market filter returns NOT_FOUND for a market deactivated
        // after the match — rejecting on that would burn a legitimate
        // in-flight settlement on what is an infra/lookup condition. Held
        // proposals are retried on the next server notification or cleaned up
        // by the server's expiry cancel; both are recoverable, a reject is not.
        #[cfg(test)]
        {
            self.server_lookups = self.server_lookups.saturating_add(1);
        }
        let orders = match self.lookup_active_orders(market_id).await {
            Ok(o) => o,
            Err(reason) => return UserOrderVerdict::LookupFailed(reason),
        };

        // The server answered — an absent order is a definitive verdict.
        let Some(order) = orders.into_iter().find(|o| o.order_id == order_id) else {
            return UserOrderVerdict::Rejected(format!("Order {} not found on server", order_id));
        };

        let mut tracker = self.tracker.lock().await;
        // Our own order booked by a submit that errored: capacity starts fresh, as for any agent order
        if tracker.adopt_failed_submit(&order, Instant::now()) {
            return match tracker.verify_settlement(proposal, &self.config.party_id) {
                VerifyResult::Accepted { order_id } => UserOrderVerdict::Verified(order_id),
                VerifyResult::Rejected { reason } => UserOrderVerdict::Rejected(reason),
                VerifyResult::NeedServerLookup { .. } | VerifyResult::PlacementInFlight { .. } => {
                    UserOrderVerdict::LookupFailed("adopted order not tracked".to_string())
                }
                VerifyResult::SessionUnavailable { .. } => {
                    UserOrderVerdict::LookupFailed("its session record cannot be read now".to_string())
                }
            };
        }
        match tracker.verify_and_import_order(&order, proposal) {
            VerifyResult::Accepted { order_id } => UserOrderVerdict::Verified(order_id),
            VerifyResult::Rejected { reason } => UserOrderVerdict::Rejected(reason),
            VerifyResult::NeedServerLookup { .. } => {
                UserOrderVerdict::Rejected("Unexpected NeedServerLookup".to_string())
            }
            VerifyResult::PlacementInFlight { .. } => {
                UserOrderVerdict::LookupFailed("order placement still in flight".to_string())
            }
            VerifyResult::SessionUnavailable { .. } => {
                UserOrderVerdict::LookupFailed("its session record cannot be read now".to_string())
            }
        }
    }

    /// Live orders in `market_id` for a user-order lookup; Err carries the failure reason.
    async fn lookup_active_orders(
        &mut self,
        market_id: &str,
    ) -> Result<Vec<orderbook_proto::orderbook::Order>, String> {
        #[cfg(test)]
        if self.stub_lookup_hangs {
            std::future::pending::<()>().await;
        }
        #[cfg(test)]
        if let Some(orders) = self.stub_orders.clone() {
            return Ok(orders);
        }
        let client = self
            .get_query_client()
            .await
            .map_err(|e| format!("Failed to create query client: {e}"))?;
        client
            .get_active_orders(market_id)
            .await
            .map_err(|e| format!("Failed to fetch orders: {e}"))
    }

    /// Verify an RFQ proposal against agent's own in-memory state.
    ///
    /// Buyer path: match by proposal_id, then verify all trade parameters.
    /// LP path: match by (market_id, price, base_quantity, quote_quantity).
    /// Returns true if verified, false if rejected.
    async fn verify_rfq_proposal(&self, proposal: &SettlementProposal) -> bool {
        // Path 1: Buyer — match by proposal_id, verify all amounts
        if let Some(ref accepted) = self.accepted_rfq_trades {
            let mut map = accepted.lock().await;
            if let Some(trade) = map.remove(&proposal.proposal_id) {
                if trade.market_id != proposal.market_id {
                    warn!("[{}] RFQ verification failed: market_id mismatch (expected={}, got={})",
                        proposal.proposal_id, trade.market_id, proposal.market_id);
                    return false;
                }
                if trade.price != proposal.settlement_price {
                    warn!("[{}] RFQ verification failed: price mismatch (expected={}, got={})",
                        proposal.proposal_id, trade.price, proposal.settlement_price);
                    return false;
                }
                if trade.base_quantity != proposal.base_quantity {
                    warn!("[{}] RFQ verification failed: base_quantity mismatch (expected={}, got={})",
                        proposal.proposal_id, trade.base_quantity, proposal.base_quantity);
                    return false;
                }
                if trade.quote_quantity != proposal.quote_quantity {
                    warn!("[{}] RFQ verification failed: quote_quantity mismatch (expected={}, got={})",
                        proposal.proposal_id, trade.quote_quantity, proposal.quote_quantity);
                    return false;
                }
                info!("[{}] RFQ verified: buyer trade params match (market={}, price={}, qty={}, quote_qty={})",
                    proposal.proposal_id, trade.market_id, trade.price, trade.base_quantity, trade.quote_quantity);
                return true;
            }
        }

        // Path 2: LP — match by ALL trade parameters (exact string comparison)
        if let Some(ref trades) = self.quoted_rfq_trades {
            let mut trades = trades.lock().await;
            crate::runner::prune_expired_quoted_trades(&mut trades, Instant::now());
            if let Some(idx) = trades.iter().position(|t| {
                t.market_id == proposal.market_id
                    && t.price == proposal.settlement_price
                    && t.base_quantity == proposal.base_quantity
                    && t.quote_quantity == proposal.quote_quantity
            }) {
                let matched = trades.swap_remove(idx);
                info!("[{}] RFQ verified: LP quoted matching trade (market={}, price={}, qty={}, quote_qty={})",
                    proposal.proposal_id, matched.market_id, matched.price,
                    matched.base_quantity, matched.quote_quantity);
                return true;
            }
        }

        false
    }

    // ========================================================================
    // Step handlers
    // ========================================================================

    /// Reject a proposal (send preconfirmation with accept=false) and remove it.
    /// New proposals are never made active before this, so a dropped reject leaves nothing to accept.
    async fn reject_proposal(&mut self, proposal_id: &str) -> Result<()> {
        #[cfg(test)]
        if self.reject_black_hole {
            std::future::pending::<()>().await;
        }
        let jwt = self.create_jwt()?;
        let mut rpc_client =
            OrderbookRpcClient::connect(&self.config.orderbook_grpc_url, Some(jwt))
                .await?
                .with_config(&self.config)?;
        rpc_client.submit_preconfirmation(
            proposal_id,
            proposal_id,
            &self.config.party_id,
            false,
        ).await?;
        insert_bounded_dedup(&mut self.rejected_proposals, proposal_id.to_string());
        self.active_settlements.shift_remove(proposal_id);
        info!("[{}] Proposal rejected", proposal_id);
        Ok(())
    }

    // ========================================================================
    // Helper methods
    // ========================================================================

    fn create_jwt(&self) -> Result<String> {
        config_jwt(&self.config)
    }

    /// Get list of active settlements
    pub fn active_settlements(&self) -> &IndexMap<String, SettlementState> {
        &self.active_settlements
    }

    /// Get completed proposals set (for state persistence)
    pub fn completed_proposals(&self) -> &IndexSet<String> {
        &self.completed_proposals
    }

    /// Get rejected proposals set (for state persistence)
    pub fn rejected_proposals(&self) -> &IndexSet<String> {
        &self.rejected_proposals
    }

    /// Inject previously saved completed proposals (for state restoration)
    pub fn inject_completed_proposals(&mut self, proposals: impl IntoIterator<Item = String>) {
        self.completed_proposals.clear();
        for id in proposals {
            insert_bounded_dedup(&mut self.completed_proposals, id);
        }
    }

    /// Inject previously saved rejected proposals (for state restoration)
    pub fn inject_rejected_proposals(&mut self, proposals: impl IntoIterator<Item = String>) {
        self.rejected_proposals.clear();
        for id in proposals {
            insert_bounded_dedup(&mut self.rejected_proposals, id);
        }
    }
}

// ============================================================================
// Settlement event recording helper
// ============================================================================

/// Record a "Completed" settlement event via RPC.
///
/// This centralizes event recording so both direct and cloud backends
/// get events written to `settlement_proposal_history`. The direct backend
/// also records events internally, so duplicates are harmless.
///
/// Failures are logged but not propagated — the step itself succeeded,
/// and the event will be re-recorded on the next advance cycle if needed.
async fn record_step_completed(
    rpc_client: &mut OrderbookRpcClient,
    proposal_id: &str,
    party_id: &str,
    is_buyer: bool,
    event_type: SettlementEventType,
    update_id: &str,
    contract_id: &str,
) {
    let recorded_by_role = if is_buyer {
        RecordedByRole::Buyer as i32
    } else {
        RecordedByRole::Seller as i32
    };

    let request = RecordSettlementEventRequest {
        auth: None,
        proposal_id: proposal_id.to_string(),
        recorded_by: party_id.to_string(),
        recorded_by_role,
        event_type: event_type as i32,
        submission_id: None,
        update_id: Some(update_id.to_string()),
        contract_id: Some(contract_id.to_string()),
        template_id: None,
        result: SettlementEventResult::Success as i32,
        error_message: None,
        metadata: None,
    };

    match rpc_client.record_settlement_event(request).await {
        Ok(event_id) => {
            debug!(
                "[{}] Recorded settlement event {:?} (event_id={})",
                proposal_id, event_type, event_id
            );
        }
        Err(e) => {
            warn!(
                "[{}] Failed to record settlement event {:?}: {}",
                proposal_id, event_type, e
            );
        }
    }
}

/// Record a "Submitted" settlement event via RPC (fee queued for background payment).
///
/// Unlike record_step_completed, this records a Submitted event with Pending result
/// and no update_id/contract_id (payment hasn't happened yet).
async fn record_step_submitted(
    rpc_client: &mut OrderbookRpcClient,
    proposal_id: &str,
    party_id: &str,
    is_buyer: bool,
    event_type: SettlementEventType,
) {
    let recorded_by_role = if is_buyer {
        RecordedByRole::Buyer as i32
    } else {
        RecordedByRole::Seller as i32
    };

    let request = RecordSettlementEventRequest {
        auth: None,
        proposal_id: proposal_id.to_string(),
        recorded_by: party_id.to_string(),
        recorded_by_role,
        event_type: event_type as i32,
        submission_id: None,
        update_id: None,
        contract_id: None,
        template_id: None,
        result: SettlementEventResult::Pending as i32,
        error_message: None,
        metadata: None,
    };

    match rpc_client.record_settlement_event(request).await {
        Ok(event_id) => {
            debug!(
                "[{}] Recorded fee submitted event {:?} (event_id={})",
                proposal_id, event_type, event_id
            );
        }
        Err(e) => {
            warn!(
                "[{}] Failed to record fee submitted event {:?}: {}",
                proposal_id, event_type, e
            );
        }
    }
}

// ============================================================================
// Free function: advance a single settlement (runs in spawned task)
// ============================================================================

/// Compute this side's reservation inputs from locally-stored proposal terms:
/// `(allocation_token, allocation_amount, my_fees_usd)`.
///
/// Shared by the adoption-time advisory check (`can_commit`) and the
/// post-preconfirm reservation (`ensure_reserved` → `try_commit`) so the two
/// can never drift. The buyer allocates the quote leg, the seller the base leg.
fn reservation_inputs(
    proposal: &SettlementProposal,
    is_buyer: bool,
    cc_token_id: &Option<String>,
) -> (String, Decimal, Decimal) {
    let my_instrument = if is_buyer {
        &proposal.quote_instrument // buyer allocates quote
    } else {
        &proposal.base_instrument // seller allocates base
    };
    let allocation_amount = Decimal::from_str(
        if is_buyer { &proposal.quote_quantity } else { &proposal.base_quantity }
    ).unwrap_or(Decimal::ONE);

    let allocation_token = match cc_token_id {
        Some(cc_id) if my_instrument == cc_id => liquidity::CC_TOKEN.to_string(),
        _ => my_instrument.clone(),
    };

    let (dvp_fee, allocation_fee) = side_fees_usd(proposal, is_buyer);
    // An overflowing sum reads as unaffordable
    let my_fees_usd = dvp_fee.checked_add(allocation_fee).unwrap_or(Decimal::MAX);

    (allocation_token, allocation_amount, my_fees_usd)
}

/// This side's (DVP, allocation) processing fees in USD; an unparsable fee reads as zero.
fn side_fees_usd(proposal: &SettlementProposal, is_buyer: bool) -> (Decimal, Decimal) {
    let (dvp_fee, allocation_fee) = if is_buyer {
        (&proposal.dvp_processing_fee_buyer, &proposal.allocation_processing_fee_buyer)
    } else {
        (&proposal.dvp_processing_fee_seller, &proposal.allocation_processing_fee_seller)
    };
    (
        Decimal::from_str(dvp_fee).unwrap_or_default(),
        Decimal::from_str(allocation_fee).unwrap_or_default(),
    )
}

/// Largest amount a proposal may carry in any quantity or fee field.
const MAX_PROPOSAL_AMOUNT: u64 = 1_000_000_000_000_000_000;

/// First quantity or fee that parses but is negative or above [`MAX_PROPOSAL_AMOUNT`].
fn implausible_amount(proposal: &SettlementProposal) -> Option<(&'static str, &str)> {
    let max = Decimal::from(MAX_PROPOSAL_AMOUNT);
    [
        ("base_quantity", proposal.base_quantity.as_str()),
        ("quote_quantity", proposal.quote_quantity.as_str()),
        ("dvp_processing_fee_buyer", proposal.dvp_processing_fee_buyer.as_str()),
        ("dvp_processing_fee_seller", proposal.dvp_processing_fee_seller.as_str()),
        ("allocation_processing_fee_buyer", proposal.allocation_processing_fee_buyer.as_str()),
        ("allocation_processing_fee_seller", proposal.allocation_processing_fee_seller.as_str()),
    ]
    .into_iter()
    .find(|(_, raw)| Decimal::from_str(raw).is_ok_and(|v| v < Decimal::ZERO || v > max))
}

/// The refusal of a step whose proposal no longer carries its adopted terms.
const TERMS_DIFFER: &str = "proposal differs from its adopted terms";

/// The registry check's verdict on one settlement step.
#[derive(Debug, PartialEq, Eq)]
enum LegCheck {
    /// Both legs resolve, or the step commits to nothing.
    Pass,
    /// A leg does not resolve, but the DVP terms were fixed at the accept.
    Warn(String),
    /// A leg does not resolve and the step must not run.
    Refuse(String),
}

/// Checks both legs of `proposal` against the registry before `action` runs.
fn leg_check(config: &BaseConfig, proposal: &SettlementProposal, action: NextAction) -> LegCheck {
    let unresolved = || {
        [
            proposal.base_instrument.as_str(),
            proposal.quote_instrument.as_str(),
        ]
        .into_iter()
        .find_map(|id| config.try_resolve_instrument(id).err())
        .map(|e| format!("{e:#}"))
    };
    match action {
        NextAction::Preconfirm
        | NextAction::PayDvpFee
        | NextAction::CreateDvp
        | NextAction::AcceptDvp => unresolved().map_or(LegCheck::Pass, LegCheck::Refuse),
        NextAction::PayAllocFee | NextAction::Allocate => {
            unresolved().map_or(LegCheck::Pass, LegCheck::Warn)
        }
        NextAction::Wait | NextAction::MulticallAccept | NextAction::None => LegCheck::Pass,
    }
}

/// The error event for a settlement abandoned over an unresolvable leg.
fn unresolved_leg_event(
    party_id: &str,
    proposal_id: &str,
    market_id: Option<&str>,
    error: &str,
) -> orderbook_proto::settlement::ErrorEvent {
    let event = crate::error_reporter::ErrorEventBuilder::new("VALIDATION_ERROR", error)
        .error_code(UNRESOLVED_INSTRUMENT)
        .module("settlement")
        .party(party_id)
        .settlement_proposal_id(proposal_id);
    match market_id {
        Some(market_id) => event.market_id(market_id).build(),
        None => event.build(),
    }
}

/// Reserve the resources for a settlement whose counterparty has committed
/// (server returned a post-preconfirm action). Idempotent; strictly on
/// locally-stored terms (`state.proposal` + the tracker's adoption record).
///
/// Two halves, each independently idempotent:
/// - Tracker: `try_reserve_pending` applies the order's `pending_quantity`
///   once (capacity re-checked — the atomic backstop for adoption-time
///   advisory checks that overlapped).
/// - LiquidityManager: `try_commit` — SKIPPED entirely when a commitment
///   already exists: `try_commit`'s availability check counts this proposal's
///   own commitment, so a bare re-commit under tight inventory would
///   spuriously fail a healthy, fully-reserved settlement. Restored-reserved
///   proposals (flag persisted, in-memory commitment lost with the process)
///   lazily re-commit here.
///
/// Depletion outflow is recorded only when the tracker reservation is NEW —
/// never per-step, never again after a restart restore.
///
/// Only the fees `paid` leaves unpaid are held: a restored settlement past a
/// fee step already had that fee debited from prepaid.
async fn ensure_reserved(
    state: &SettlementState,
    config: &BaseConfig,
    liquidity_manager: &Option<Arc<LiquidityManager>>,
    tracker: &Arc<Mutex<OrderTracker>>,
    proposal_id: &str,
    paid: PaidFees,
) -> Result<(), String> {
    // Precompute reservation inputs once (used for both the LM commit and the
    // depletion outflow) so the two can never diverge.
    let inputs = liquidity_manager
        .as_ref()
        .map(|_| reservation_inputs(&state.proposal, state.is_buyer, &config.cc_token_id));

    // LM commitment FIRST — before latching the tracker reservation. If the
    // commit fails (balance dipped since the adoption-time advisory check), we
    // return Err with NOTHING half-applied, so the Error-backoff retry re-runs
    // cleanly. Skipped when a commitment already exists (its own commitment
    // counts against availability, so a bare re-commit would spuriously fail;
    // and this is the restart lazy-recommit path). Idempotent.
    if let (Some(lm), Some((allocation_token, allocation_amount, _))) =
        (liquidity_manager, inputs.as_ref())
        && !lm.has_commitment(proposal_id).await {
            let unpaid_usd = paid.unpaid_usd(&state.proposal, state.is_buyer);
            let fee_cc = lm
                .try_commit_settlement(proposal_id, allocation_token, *allocation_amount, unpaid_usd)
                .await?;
            info!(
                "[{}] Reserved {} {} + {:.4} CC fees (counterparty committed)",
                proposal_id, allocation_amount, allocation_token, liquidity::shown(fee_cc)
            );
        }

    // Tracker latch LAST. `try_reserve_pending` is the idempotent
    // once-per-settlement latch (Ok(true) exactly once ever; Ok(false) for a
    // restart-restored reserved entry). Because it runs only after the LM
    // commit succeeded, gating the depletion outflow on `newly_reserved` books
    // the outflow exactly once — never lost on a partial-failure retry (LM
    // failed first → tracker never latched → clean retry) and never
    // double-booked on a restart re-commit (restored entry → Ok(false)).
    let newly_reserved = {
        let mut t = tracker.lock().await;
        t.try_reserve_pending(proposal_id)?
    };

    if newly_reserved
        && let (Some(lm), Some((allocation_token, allocation_amount, _))) =
            (liquidity_manager, &inputs)
    {
        lm.record_outflow(allocation_token, allocation_amount.to_f64().unwrap_or(0.0))
            .await;
    }

    Ok(())
}

/// Deadline windows for orderbook-origin settlements. These proposals carry no
/// LP-quoted windows — the server's env defaults (ALLOCATE_DEADLINE_SECS /
/// SETTLE_DEADLINE_SECS, 6h/12h) are stamped into their on-chain DVP terms —
/// so the agent must NOT judge them by its own much tighter RFQ windows:
/// a human counterparty may legitimately take hours (frontend may be closed).
const ORDERBOOK_ALLOCATE_BEFORE_SECS: u64 = 21_600; // 6 hours
const ORDERBOOK_SETTLE_BEFORE_SECS: u64 = 43_200; // 12 hours

/// Resolve the (allocate, settle) expiry windows for a proposal by origin:
/// RFQ settlements use the agent's own quoted windows; orderbook (or unknown/
/// legacy origin) settlements use the server's 6h/12h defaults.
fn expiry_windows(origin: &str, rfq_allocate_secs: u64, rfq_settle_secs: u64) -> (u64, u64) {
    if origin == "rfq" {
        (rfq_allocate_secs, rfq_settle_secs)
    } else {
        (ORDERBOOK_ALLOCATE_BEFORE_SECS, ORDERBOOK_SETTLE_BEFORE_SECS)
    }
}

/// Deadline watchdog verdict for an in-flight settlement.
///
/// Returns the permanent `deadline-exceeded` error message when the proposal has
/// outlived its settlement window — or its allocation window while the server
/// still expects a pre-allocation action from us. Past `allocateBefore` the DVP
/// contract rejects further allocation steps on-chain, so such a settlement is
/// doomed even though the settle window is still open; abandoning it right away
/// releases the liquidity reservation instead of holding it until the (later)
/// settle deadline or a server-sent terminal event. `Wait` is excluded from the
/// allocation gate: it can mean "allocated, waiting for the operator", which
/// only the settle window covers. `None` never expires — an already-terminal
/// proposal is handled by the terminal arm of the state machine.
fn deadline_expiry_error(
    created_at_secs: i64,
    now_secs: i64,
    my_action: NextAction,
    allocate_before_secs: u64,
    settle_before_secs: u64,
) -> Option<String> {
    if my_action == NextAction::None {
        return None;
    }
    let age = age_secs(now_secs, created_at_secs);
    if age > settle_before_secs as i64 {
        return Some(format!(
            "Settlement expired: deadline-exceeded (created {}s ago, max {}s)",
            age, settle_before_secs
        ));
    }
    let pre_allocation = matches!(
        my_action,
        NextAction::Preconfirm
            | NextAction::PayDvpFee
            | NextAction::CreateDvp
            | NextAction::AcceptDvp
            | NextAction::PayAllocFee
            | NextAction::Allocate
            | NextAction::MulticallAccept
    );
    if pre_allocation && age > allocate_before_secs as i64 {
        return Some(format!(
            "Settlement expired: deadline-exceeded (allocation window: created {}s ago, max {}s, pending action {:?})",
            age, allocate_before_secs, my_action
        ));
    }
    None
}

/// Run `step` until a result is not re-advanced or needs an allocation; every
/// step runs to its end. Returns that result and the state it ended with.
#[doc(hidden)]
pub async fn step_until_done<S, F>(
    pid: &str,
    mut local_state: SettlementState,
    shutdown: &Shutdown,
    mut step: S,
) -> (AdvanceResult, SettlementState)
where
    S: FnMut(SettlementState, bool) -> F,
    F: std::future::Future<Output = AdvanceResult>,
{
    loop {
        // Check shutdown flag before each step
        let is_shutting_down = shutdown.is_shutting_down();
        let next = step(local_state.clone(), is_shutting_down);
        let advance_result = await_step(next, STEP_SLOW_AFTER, pid, &local_state).await;

        let again = advance_result.should_readvance() && !shutdown.is_shutting_down();
        if matches!(advance_result, AdvanceResult::NeedsAllocate { .. }) || !again {
            return (advance_result, local_state);
        }
        advance_result.apply_to_state(&mut local_state);
        // Jitter between steps (200-1000ms) — wakes early on shutdown
        let step_jitter = 200u64.saturating_add(clock::jitter_ms(800));
        shutdown.sleep(Duration::from_millis(step_jitter)).await;
    }
}

/// Await one settlement step to its end, warning once it runs past `slow_after`.
async fn await_step<T>(
    step: impl std::future::Future<Output = T>,
    slow_after: Duration,
    pid: &str,
    state: &SettlementState,
) -> T {
    let on_slow = || {
        warn!(
            "[{}] Settlement step still running after {}s (role={}, stage={}); waiting for it to finish",
            pid,
            slow_after.as_secs(),
            state.role(),
            state.stage,
        );
    };
    crate::supervise::run_to_end(step, slow_after, on_slow).await.0
}

/// Advance a single settlement by checking NextAction from the server.
///
/// This is the core settlement state machine, extracted as a free function
/// so it can run in a spawned tokio task. It receives all dependencies as
/// parameters and returns an AdvanceResult for the main thread to apply.
///
/// Terminal state tracker updates (mark_settled/mark_failed) happen here
/// since we have Arc<Mutex<OrderTracker>>.
#[allow(clippy::too_many_arguments)]
async fn advance_single<B: SettlementBackend>(
    proposal_id: String,
    state: SettlementState,
    config: BaseConfig,
    backend: Arc<B>,
    tracker: Arc<Mutex<OrderTracker>>,
    liquidity_manager: Option<Arc<LiquidityManager>>,
    shutting_down: bool,
    action_log: Arc<Mutex<Vec<(String, &'static str)>>>,
) -> AdvanceResult {
    debug!(
        "[{}] Advancing (role={}, stage={})",
        proposal_id,
        if state.is_buyer { "buyer" } else { "seller" },
        state.stage,
    );

    // Create RPC client (uses cached global channel — fast)
    let jwt = match config_jwt(&config) {
        Ok(j) => j,
        Err(e) => return AdvanceResult::Error {
            proposal_id,
            error: format!("JWT generation failed: {:#}", e),
        },
    };

    let mut rpc_client = match OrderbookRpcClient::connect(&config.orderbook_grpc_url, Some(jwt))
        .await
        .and_then(|c| c.with_config(&config))
    {
        Ok(c) => c,
        Err(e) => return AdvanceResult::Error {
            proposal_id,
            error: format!("RPC connect failed: {:#}", e),
        },
    };

    // Get settlement status from server
    let status = match rpc_client
        .get_settlement_status_with(&proposal_id, multicall_capable(&state.proposal))
        .await
    {
        Ok(s) => s,
        Err(e) => return AdvanceResult::Error {
            proposal_id,
            error: format!("GetSettlementStatus failed: {:#}", e),
        },
    };

    let raw_action = if state.is_buyer { status.buyer_next_action } else { status.seller_next_action };
    // An action this build does not know waits; the deadline check below still ends a stuck one
    let my_action = NextAction::try_from(raw_action).unwrap_or_else(|_| {
        warn!("[{}] Unknown next action {}; waiting", proposal_id, raw_action);
        NextAction::Wait
    });

    // Abandon any still-in-flight proposal that has blown past its settlement
    // deadline (or its allocation deadline while allocation is still pending),
    // regardless of which action is pending. Without this, a proposal
    // stuck in `Wait` (e.g. the counterparty abandoned the flow and the server
    // emits no terminal event) is re-polled forever, never exhausts (the `Wait`
    // handler keeps resetting `retry_count`), and its CC reservation leaks for
    // the process lifetime — invisible to the heartbeat reconcile because the
    // proposal stays in `active_settlements`. Routing it through the
    // `deadline-exceeded` permanent-error path releases the reservation and
    // removes the entry. `None` is excluded so an already-terminal proposal is
    // handled by the terminal arm below instead of being marked failed.
    if let Some(created_at) = &state.proposal.created_at {
        let now = unix_now_secs();
        let (allocate_window, settle_window) = expiry_windows(
            &state.proposal.origin,
            config.allocate_before_secs,
            config.settle_before_secs,
        );
        if let Some(error) = deadline_expiry_error(
            created_at.seconds,
            now,
            my_action,
            allocate_window,
            settle_window,
        ) {
            return AdvanceResult::Error { proposal_id, error };
        }
    }

    // Unresolvable legs: no preconfirm, reservation, fee, DVP or accept; the
    // allocation steps only warn, as the DVP terms were fixed at the accept.
    match leg_check(&config, &state.proposal, my_action) {
        LegCheck::Pass => {}
        LegCheck::Warn(reason) => warn!(
            "[{}] {:?} goes ahead on the accepted DVP terms: {}",
            proposal_id, my_action, reason
        ),
        LegCheck::Refuse(error) => return AdvanceResult::Error { proposal_id, error },
    }

    // A step commits to the proposal's terms, so it runs only on the adopted ones
    if !matches!(my_action, NextAction::Wait | NextAction::MulticallAccept | NextAction::None) {
        let terms = tracker.lock().await.terms_check(&proposal_id, &state.proposal);
        if let TermsCheck::Differs(field) = terms {
            return AdvanceResult::Error {
                proposal_id,
                error: format!("{TERMS_DIFFER} ({field})"),
            };
        }
    }

    // Fees wait for the DVP proposal, so one that is never made costs nothing.
    if fee_waits_for_dvp(my_action, &status) {
        debug!("[{}] {:?} deferred until the DVP proposal exists", proposal_id, my_action);
        return AdvanceResult::Wait { proposal_id };
    }

    // Reserve on the first post-preconfirm action: any action other than
    // Preconfirm/Wait/None means the counterparty has committed its side
    // (the server only emits progress actions after both preconfirmations,
    // or — for the DVP acceptor — after the counterparty's on-chain DVP).
    // Until then nothing is reserved, so one-sided proposals cost no
    // inventory. Idempotent; a failure (balance dropped since the adoption
    // advisory check) routes through the Error backoff/retry path.
    // A multicall accept is never run here, so it reserves nothing.
    // Fee legs are read from the server status: the local stage is reset on restore.
    let paid = PaidFees::of(&status, state.is_buyer);
    if !matches!(
        my_action,
        NextAction::Preconfirm | NextAction::Wait | NextAction::MulticallAccept | NextAction::None
    )
        && let Err(e) =
            ensure_reserved(&state, &config, &liquidity_manager, &tracker, &proposal_id, paid).await
        {
            return AdvanceResult::Error {
                proposal_id,
                error: format!("reservation failed: {}", e),
            };
        }

    match my_action {
        NextAction::Preconfirm => {
            if shutting_down {
                info!("[{}] Rejecting proposal (shutting down)", proposal_id);
                {
                    let mut t = tracker.lock().await;
                    t.mark_failed(&proposal_id);
                }
                // Submit rejection
                if let Err(e) = rpc_client.submit_preconfirmation(
                    &proposal_id, &proposal_id, &config.party_id, false,
                ).await {
                    warn!("[{}] Failed to reject during shutdown: {}", proposal_id, e);
                }
                AdvanceResult::Rejected { proposal_id }
            } else {
                action_log.lock().await.push((proposal_id.clone(), "Preconfirm"));
                match rpc_client.submit_preconfirmation(
                    &proposal_id, &proposal_id, &config.party_id, true,
                ).await {
                    Ok(()) => {
                        info!("[{}] Preconfirmation submitted", proposal_id);
                        AdvanceResult::Preconfirmed { proposal_id }
                    }
                    Err(e) => AdvanceResult::Error {
                        proposal_id,
                        error: format!("Preconfirmation failed: {:#}", e),
                    },
                }
            }
        }
        NextAction::PayDvpFee => {
            action_log.lock().await.push((proposal_id.clone(), "PayDvpFee"));
            // Off-chain debit from the prepaid balance; the ledger refuses a second
            // debit of the same fee, so buyer and seller each pay theirs once.
            let step = if state.is_buyer {
                FeeStep {
                    fee_type: "dvp",
                    label: "DVP processing fee",
                    amount: &state.proposal.dvp_processing_fee_buyer,
                    own_step: status.dvp_processing_fee_buyer.as_ref(),
                    submitted_event: SettlementEventType::DvpProcessingFeeBuyerSubmitted,
                    stage: SettlementStage::DvpFeePaid,
                    last_leg: paid.allocation,
                }
            } else {
                FeeStep {
                    fee_type: "dvp",
                    label: "DVP processing fee",
                    amount: &state.proposal.dvp_processing_fee_seller,
                    own_step: status.dvp_processing_fee_seller.as_ref(),
                    submitted_event: SettlementEventType::DvpProcessingFeeSellerSubmitted,
                    stage: SettlementStage::DvpFeePaid,
                    last_leg: paid.allocation,
                }
            };
            pay_fee_step(&*backend, liquidity_manager.as_deref(), &mut rpc_client, proposal_id, &config.party_id, state.is_buyer, step)
                .await
        }
        NextAction::CreateDvp => {
            action_log.lock().await.push((proposal_id.clone(), "CreateDvp"));
            match backend.propose_dvp(&state.proposal).await {
                Ok(result) => {
                    record_step_completed(
                        &mut rpc_client, &proposal_id, &config.party_id,
                        state.is_buyer, SettlementEventType::DvpRequestCompleted,
                        &result.update_id, &result.contract_id,
                    ).await;

                    AdvanceResult::StepCompleted {
                        proposal_id,
                        stage: SettlementStage::DvpProposed,
                        dvp_proposal_cid: Some(result.contract_id),
                        dvp_cid: None,
                        allocation_cid: None,
                        pending_traffic: 0,
                        allocated_at: None,
                    }
                }
                Err(e) => AdvanceResult::Error {
                    proposal_id,
                    error: format!("CreateDvp failed: {:#}", e),
                },
            }
        }
        NextAction::AcceptDvp => {
            // (Deadline expiry is checked up-front for all in-flight actions.)
            action_log.lock().await.push((proposal_id.clone(), "AcceptDvp"));
            let dvp_proposal_cid = match state.dvp_proposal_cid {
                Some(ref cid) => cid.clone(),
                None => return AdvanceResult::Error {
                    proposal_id,
                    error: "No DvpProposal CID found (not yet proposed?)".into(),
                },
            };
            debug!("[{}] Using DvpProposal from on-chain sync: {}", proposal_id, dvp_proposal_cid);
            match backend.accept_dvp(&state.proposal, &dvp_proposal_cid).await {
                Ok(result) => {
                    record_step_completed(
                        &mut rpc_client, &proposal_id, &config.party_id,
                        state.is_buyer, SettlementEventType::DvpAcceptCompleted,
                        &result.update_id, &result.contract_id,
                    ).await;

                    AdvanceResult::StepCompleted {
                        proposal_id,
                        stage: SettlementStage::DvpAccepted,
                        dvp_proposal_cid: None,
                        // An unreported Dvp id is left to the on-chain sync.
                        dvp_cid: Some(result.contract_id).filter(|cid| !cid.is_empty()),
                        allocation_cid: None,
                        pending_traffic: 0,
                        allocated_at: None,
                    }
                }
                Err(e) => AdvanceResult::Error {
                    proposal_id,
                    error: format!("AcceptDvp failed: {:#}", e),
                },
            }
        }
        NextAction::PayAllocFee => {
            action_log.lock().await.push((proposal_id.clone(), "PayAllocFee"));
            // Same debit path as the DVP fee, keyed 'allocate:<role>:<proposal_id>'.
            let step = if state.is_buyer {
                FeeStep {
                    fee_type: "allocate",
                    label: "Allocation processing fee",
                    amount: &state.proposal.allocation_processing_fee_buyer,
                    own_step: status.allocation_processing_fee_buyer.as_ref(),
                    submitted_event: SettlementEventType::AllocationProcessingFeeBuyerSubmitted,
                    stage: SettlementStage::AllocationFeePaid,
                    last_leg: paid.dvp,
                }
            } else {
                FeeStep {
                    fee_type: "allocate",
                    label: "Allocation processing fee",
                    amount: &state.proposal.allocation_processing_fee_seller,
                    own_step: status.allocation_processing_fee_seller.as_ref(),
                    submitted_event: SettlementEventType::AllocationProcessingFeeSellerSubmitted,
                    stage: SettlementStage::AllocationFeePaid,
                    last_leg: paid.dvp,
                }
            };
            pay_fee_step(&*backend, liquidity_manager.as_deref(), &mut rpc_client, proposal_id, &config.party_id, state.is_buyer, step)
                .await
        }
        NextAction::Allocate => {
            // Operator-witnessed counterparty fees (and, for an LP, its allocation) come first.
            let lp_mode = config.liquidity_provider.is_some();
            if let Some((dvp_fee, alloc_fee, alloc)) = allocate_wait(lp_mode, state.is_buyer, &status) {
                info!(
                    "[{}] Allocate: waiting for counterparty witnesses — dvp_fee={} alloc_fee={} alloc={} (need 4{})",
                    proposal_id, dvp_fee, alloc_fee, alloc,
                    if lp_mode { " each" } else { " for both fees" }
                );
                return AdvanceResult::Wait { proposal_id };
            }

            action_log.lock().await.push((proposal_id.clone(), "Allocate"));
            let dvp_cid = match state.dvp_cid {
                Some(ref cid) => cid.clone(),
                None => return AdvanceResult::Error {
                    proposal_id,
                    error: "No Dvp contract ID found (not yet accepted?)".into(),
                },
            };

            // Determine if this is a CC allocation (needs amulet pre-selection)
            let my_instrument = if state.is_buyer {
                &state.proposal.quote_instrument  // buyer allocates quote (payment leg)
            } else {
                &state.proposal.base_instrument   // seller allocates base (delivery leg)
            };
            let allocation_cc = match &config.cc_token_id {
                Some(cc_id) if my_instrument == cc_id => {
                    let amount_str = if state.is_buyer {
                        &state.proposal.quote_quantity
                    } else {
                        &state.proposal.base_quantity
                    };
                    Some(Decimal::from_str(amount_str).unwrap_or(Decimal::ONE))
                }
                _ => None,
            };

            // Return NeedsAllocate so the caller can release the settlement
            // permit before blocking on the payment queue.
            AdvanceResult::NeedsAllocate {
                proposal_id,
                dvp_cid,
                allocation_cc,
                is_buyer: state.is_buyer,
            }
        }
        NextAction::Wait => {
            debug!("[{}] NextAction: Wait (counterparty's turn)", proposal_id);
            AdvanceResult::Wait { proposal_id }
        }
        NextAction::MulticallAccept => {
            action_log.lock().await.push((proposal_id.clone(), "MulticallAccept"));
            warn!(
                "[{}] Server asked for a multicall accept, which this executor does not run; waiting",
                proposal_id
            );
            AdvanceResult::Wait { proposal_id }
        }
        NextAction::None => {
            let is_settled = status.stage == orderbook_proto::SettlementStage::Settled as i32;
            if is_settled {
                info!("[{}] Settlement completed successfully", proposal_id);
                let mut t = tracker.lock().await;
                t.mark_settled(&proposal_id);
            } else {
                info!("[{}] Settlement terminal (stage={})", proposal_id, status.stage);
                let mut t = tracker.lock().await;
                t.mark_failed(&proposal_id);
            }
            AdvanceResult::Terminal { proposal_id }
        }
    }
}

/// Raw-bytes gRPC pieces for stub servers in tests.
#[cfg(test)]
pub(crate) mod test_grpc {
    /// Writes pre-encoded message bytes; reads every request as its raw bytes.
    #[derive(Clone, Copy, Default)]
    pub(crate) struct RawCodec;
    pub(crate) struct RawEncoder;
    pub(crate) struct RawDecoder;

    impl tonic::codec::Encoder for RawEncoder {
        type Item = Vec<u8>;
        type Error = tonic::Status;
        fn encode(
            &mut self,
            item: Vec<u8>,
            dst: &mut tonic::codec::EncodeBuf<'_>,
        ) -> Result<(), tonic::Status> {
            use tokio::io::AsyncReadExt;
            let mut rest = item.as_slice();
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            while !rest.is_empty() {
                let mut copy = std::pin::pin!(rest.read_buf(dst));
                if !matches!(copy.as_mut().poll(&mut cx), std::task::Poll::Ready(Ok(n)) if n > 0) {
                    return Err(tonic::Status::internal("short write"));
                }
            }
            Ok(())
        }
    }

    impl tonic::codec::Decoder for RawDecoder {
        type Item = Vec<u8>;
        type Error = tonic::Status;
        fn decode(
            &mut self,
            src: &mut tonic::codec::DecodeBuf<'_>,
        ) -> Result<Option<Vec<u8>>, tonic::Status> {
            use prost::bytes::Buf;
            Ok(Some(src.copy_to_bytes(src.remaining()).to_vec()))
        }
    }

    impl tonic::codec::Codec for RawCodec {
        type Encode = Vec<u8>;
        type Decode = Vec<u8>;
        type Encoder = RawEncoder;
        type Decoder = RawDecoder;
        fn encoder(&mut self) -> RawEncoder {
            RawEncoder
        }
        fn decoder(&mut self) -> RawDecoder {
            RawDecoder
        }
    }

    /// Answers a unary call with fixed message bytes.
    pub(crate) struct Reply(pub(crate) Vec<u8>);

    impl tonic::server::UnaryService<Vec<u8>> for Reply {
        type Response = Vec<u8>;
        type Future = std::future::Ready<Result<tonic::Response<Vec<u8>>, tonic::Status>>;
        fn call(&mut self, _: tonic::Request<Vec<u8>>) -> Self::Future {
            std::future::ready(Ok(tonic::Response::new(std::mem::take(&mut self.0))))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use super::test_grpc::RawCodec;

    /// Backend stub — none of its methods are exercised by the stream-update
    /// terminal-path tests below (they only touch tracker + liquidity state).
    struct MockBackend;

    #[async_trait]
    impl SettlementBackend for MockBackend {
        async fn pay_fee(&self, _: &str, _: &str) -> Result<StepResult> {
            Err(anyhow::anyhow!("mock backend: pay_fee not used in test"))
        }
        async fn propose_dvp(&self, _: &orderbook_proto::orderbook::SettlementProposal) -> Result<StepResult> {
            Err(anyhow::anyhow!("mock backend: propose_dvp not used in test"))
        }
        async fn accept_dvp(
            &self, _: &orderbook_proto::orderbook::SettlementProposal, _: &str,
        ) -> Result<StepResult> {
            Err(anyhow::anyhow!("mock backend: accept_dvp not used in test"))
        }
        async fn allocate(&self, _: &orderbook_proto::orderbook::SettlementProposal, _: &str, _: Option<Decimal>) -> Result<StepResult> {
            Err(anyhow::anyhow!("mock backend: allocate not used in test"))
        }
        async fn sync_contracts(&self, _: &[String]) -> Result<Vec<DiscoveredContract>> {
            Ok(Vec::new())
        }
        fn queue_depth(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    fn test_proposal(id: &str) -> SettlementProposal {
        SettlementProposal {
            proposal_id: id.to_string(),
            base_instrument: "USDCx".to_string(),
            base_quantity: "1000".to_string(),
            quote_instrument: "CCY".to_string(),
            quote_quantity: "500".to_string(),
            ..Default::default()
        }
    }

    /// Executor with one committed proposal "p1": seller (is_buyer=false)
    /// allocating 1000 USDCx + ~11 CC fees. Fee capacity drops 100 -> 89.
    async fn committed_executor() -> (SettlementExecutor<MockBackend>, Arc<LiquidityManager>) {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::from(100)).await;
        lm.update_token_balance("USDCx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::from_str("0.10").unwrap()).await;
        lm.update_prepaid(Decimal::from(100), std::time::Instant::now()).await;
        let fee_cc = lm.estimate_fee_cc(Decimal::ONE).await;
        assert!(fee_cc > Decimal::ZERO);
        lm.try_commit("p1", "USDCx", Decimal::from(1000), fee_cc).await.unwrap();
        // Reservation in effect: allocation + fee both held.
        assert_eq!(lm.available("USDCx").await, Decimal::from(4000));
        assert!(lm.fee_capacity().await.unwrap() < Decimal::from(100));

        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
        exec.set_liquidity_manager(lm.clone());
        exec.active_settlements
            .insert("p1".to_string(), SettlementState::new(test_proposal("p1"), false));
        (exec, lm)
    }

    /// Spawned release/inflow tasks need a chance to run before asserting.
    async fn drain_spawned() {
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }

    // Regression for Fix 1: the dominant terminal path (stream EventType::Settled)
    // must release the CC reservation. Before the fix this arm removed the entry
    // from active_settlements but leaked the reservation, draining available_cc
    // to 0 over ~2 days.
    #[tokio::test]
    async fn test_stream_settled_releases_commitment() {
        let (mut exec, lm) = committed_executor().await;
        exec.handle_settlement_update(SettlementUpdate {
            event_type: EventType::Settled as i32,
            proposal: Some(test_proposal("p1")),
            ..Default::default()
        })
        .await
        .unwrap();
        drain_spawned().await;

        assert_eq!(lm.available("USDCx").await, Decimal::from(5000));
        assert_eq!(lm.available_cc().await, Decimal::from(95));
        assert_eq!(lm.fee_capacity().await, Some(Decimal::from(100)));
        assert!(!exec.active_settlements.contains_key("p1"));
        assert!(exec.completed_proposals.contains("p1"));
    }

    // The cancel-on-abandon safety gate: the agent may tell the server to cancel
    // a proposal it abandons only while it is pre-allocation (stage < Allocated).
    // cETH locks on-chain at the reserver's own Allocate, so cancelling at/after
    // Allocated could tear down a still-settling DVP.
    #[tokio::test]
    async fn test_is_pre_allocation_gate_by_stage() {
        let (mut exec, _lm) = committed_executor().await;
        for (stage, expected) in [
            (SettlementStage::ProposalReceived, true),
            (SettlementStage::DvpFeePaid, true),
            (SettlementStage::DvpProposed, true),
            (SettlementStage::DvpAccepted, true),
            (SettlementStage::AllocationFeePaid, true),
            (SettlementStage::Allocated, false),
            (SettlementStage::AwaitingSettlement, false),
            (SettlementStage::Settled, false),
        ] {
            exec.active_settlements.get_mut("p1").unwrap().stage = stage;
            assert_eq!(exec.is_pre_allocation("p1"), expected, "stage {stage:?}");
        }
        // Unknown proposal is never cancellable.
        assert!(!exec.is_pre_allocation("nope"));
    }

    #[tokio::test]
    async fn test_stream_cancelled_releases_commitment() {
        let (mut exec, lm) = committed_executor().await;
        exec.handle_settlement_update(SettlementUpdate {
            event_type: EventType::Cancelled as i32,
            proposal: Some(test_proposal("p1")),
            ..Default::default()
        })
        .await
        .unwrap();
        drain_spawned().await;

        assert_eq!(lm.available("USDCx").await, Decimal::from(5000));
        assert_eq!(lm.available_cc().await, Decimal::from(95));
        assert_eq!(lm.fee_capacity().await, Some(Decimal::from(100)));
        assert!(!exec.active_settlements.contains_key("p1"));
        assert!(exec.rejected_proposals.contains("p1"));
    }

    // Regression: a permanently-failed settlement (deadline-exceeded) must be
    // recorded in rejected_proposals so polling does not re-discover and re-add
    // it. Before the fix this arm removed the entry from active_settlements but
    // skipped the dedup insert, so an expired proposal the server still returned
    // as pending looped forever (re-failing every poll, across restarts).
    #[tokio::test]
    async fn test_deadline_exceeded_marks_rejected_and_removes_active() {
        let (mut exec, _lm) = committed_executor().await;
        assert!(exec.active_settlements.contains_key("p1"));

        exec.apply_result(AdvanceResult::Error {
            proposal_id: "p1".to_string(),
            error: "Settlement expired: deadline-exceeded (created 13078s ago, max 7200s)".to_string(),
        })
        .await;
        drain_spawned().await;

        // Terminal: gone from the active set AND recorded so polling skips it.
        assert!(!exec.active_settlements.contains_key("p1"));
        assert!(exec.rejected_proposals.contains("p1"));
        assert!(!exec.failed_settlements.contains_key("p1"));
    }

    // Same guarantee for the Timeout-exhausted terminal arm.
    #[tokio::test]
    async fn test_timeout_exhausted_marks_rejected_and_removes_active() {
        let (mut exec, _lm) = committed_executor().await;
        // Drive Timeout until retries are exhausted (each Timeout increments by 1).
        for _ in 0..FailedSettlement::max_retries() {
            exec.apply_result(AdvanceResult::Timeout {
                proposal_id: "p1".to_string(),
            })
            .await;
        }
        drain_spawned().await;

        assert!(!exec.active_settlements.contains_key("p1"));
        assert!(exec.rejected_proposals.contains("p1"));
        assert!(!exec.failed_settlements.contains_key("p1"));
    }

    // A step past 300s used to be cut, possibly mid-submit, and re-advanced blind
    #[tokio::test]
    async fn a_slow_settlement_step_runs_to_its_end() {
        let state = SettlementState::new(test_proposal("p1"), false);
        let step = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            AdvanceResult::Wait { proposal_id: "p1".to_string() }
        };
        let result = await_step(step, Duration::from_millis(50), "p1", &state).await;
        assert!(matches!(result, AdvanceResult::Wait { .. }), "the step's own result comes back");
    }

    // The settlement task's own step loop: a step past the slow mark keeps its result
    #[tokio::test]
    async fn the_settlement_task_keeps_a_slow_steps_result() {
        let shutdown = Shutdown::new();
        let mut calls = 0u32;
        let step = |state: SettlementState, _: bool| {
            calls += 1;
            let first = calls == 1;
            async move {
                if first {
                    tokio::time::sleep(STEP_SLOW_AFTER * 4).await;
                    return AdvanceResult::StepCompleted {
                        proposal_id: "p1".to_string(),
                        stage: SettlementStage::DvpProposed,
                        dvp_proposal_cid: Some("cid-from-the-slow-step".to_string()),
                        dvp_cid: None,
                        allocation_cid: None,
                        pending_traffic: 0,
                        allocated_at: None,
                    };
                }
                let error = format!("next step saw {:?}", state.dvp_proposal_cid);
                AdvanceResult::Error { proposal_id: "p1".to_string(), error }
            }
        };
        let state = SettlementState::new(test_proposal("p1"), false);
        let (result, state) = step_until_done("p1", state, &shutdown, step).await;
        assert_eq!(state.dvp_proposal_cid.as_deref(), Some("cid-from-the-slow-step"));
        let AdvanceResult::Error { error, .. } = result else { panic!("the second step's result") };
        assert_eq!(error, "next step saw Some(\"cid-from-the-slow-step\")");
        assert_eq!(calls, 2);
    }

    // --- deadline_expiry_error: the watchdog verdict (pure) ---
    // Windows: allocate 900s, settle 1800s.

    #[test]
    fn test_expiry_settle_window_fires_for_any_pending_action() {
        for action in [NextAction::Wait, NextAction::Allocate, NextAction::Preconfirm] {
            let err = deadline_expiry_error(0, 1861, action, 900, 1800)
                .expect("settle window expired");
            assert!(err.contains("deadline-exceeded"), "got: {err}");
        }
        // Inside the settle window, Wait does not expire
        assert!(deadline_expiry_error(0, 1799, NextAction::Wait, 900, 1800).is_none());
    }

    #[test]
    fn test_expiry_allocation_window_fires_only_for_pre_allocation_actions() {
        // Past allocateBefore, still inside settleBefore
        let err = deadline_expiry_error(0, 901, NextAction::Allocate, 900, 1800)
            .expect("allocation window expired for pending Allocate");
        assert!(err.contains("allocation window"), "got: {err}");
        for action in [
            NextAction::Preconfirm,
            NextAction::PayDvpFee,
            NextAction::CreateDvp,
            NextAction::AcceptDvp,
            NextAction::PayAllocFee,
            NextAction::MulticallAccept,
        ] {
            assert!(
                deadline_expiry_error(0, 901, action, 900, 1800).is_some(),
                "expected allocation-window expiry for {action:?}"
            );
        }
        // Wait may mean "allocated, waiting for the operator" — only the settle
        // window applies to it.
        assert!(deadline_expiry_error(0, 901, NextAction::Wait, 900, 1800).is_none());
        // Inside the allocation window nothing expires
        assert!(deadline_expiry_error(0, 899, NextAction::Allocate, 900, 1800).is_none());
    }

    #[test]
    fn test_expiry_none_action_never_expires() {
        assert!(deadline_expiry_error(0, 1_000_000, NextAction::None, 900, 1800).is_none());
    }

    // past_deadline (backoff bypass): settle window applies to any stage; the
    // allocation window only to pre-allocation stages; windows are origin-aware.
    #[tokio::test]
    async fn test_past_deadline_bypasses_backoff_by_stage() {
        let (mut exec, _lm) = committed_executor().await;
        exec.config.allocate_before_secs = 900;
        exec.config.settle_before_secs = 1800;
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_secs() as i64;

        // Fresh RFQ proposal: not past any deadline
        {
            let state = exec.active_settlements.get_mut("p1").unwrap();
            state.proposal.origin = "rfq".to_string();
            state.proposal.created_at = Some(prost_types::Timestamp { seconds: now, nanos: 0 });
            state.stage = SettlementStage::ProposalReceived;
        }
        assert!(!exec.past_deadline("p1"));

        // Un-allocated past the allocation window
        {
            let state = exec.active_settlements.get_mut("p1").unwrap();
            state.proposal.created_at = Some(prost_types::Timestamp { seconds: now - 1000, nanos: 0 });
        }
        assert!(exec.past_deadline("p1"));

        // Allocated: allocation window no longer applies, settle window not hit
        {
            let state = exec.active_settlements.get_mut("p1").unwrap();
            state.stage = SettlementStage::Allocated;
        }
        assert!(!exec.past_deadline("p1"));

        // Allocated but past the settle window
        {
            let state = exec.active_settlements.get_mut("p1").unwrap();
            state.proposal.created_at = Some(prost_types::Timestamp { seconds: now - 2000, nanos: 0 });
        }
        assert!(exec.past_deadline("p1"));

        // Orderbook-origin proposal (empty/legacy origin too): agent RFQ windows
        // do NOT apply — the server's 6h/12h windows govern.
        {
            let state = exec.active_settlements.get_mut("p1").unwrap();
            state.proposal.origin = "orderbook".to_string();
            state.stage = SettlementStage::ProposalReceived;
        }
        assert!(!exec.past_deadline("p1")); // 2000s: inside 6h allocate window
        {
            let state = exec.active_settlements.get_mut("p1").unwrap();
            state.proposal.created_at = Some(prost_types::Timestamp { seconds: now - 21_700, nanos: 0 });
        }
        assert!(exec.past_deadline("p1")); // past 6h allocate window, unallocated

        // Unknown proposal: never bypass
        assert!(!exec.past_deadline("unknown"));
    }

    #[test]
    fn test_expiry_windows_by_origin() {
        assert_eq!(expiry_windows("rfq", 900, 1800), (900, 1800));
        assert_eq!(
            expiry_windows("orderbook", 900, 1800),
            (ORDERBOOK_ALLOCATE_BEFORE_SECS, ORDERBOOK_SETTLE_BEFORE_SECS)
        );
        // Legacy servers send no origin — treat as orderbook (lenient)
        assert_eq!(
            expiry_windows("", 900, 1800),
            (ORDERBOOK_ALLOCATE_BEFORE_SECS, ORDERBOOK_SETTLE_BEFORE_SECS)
        );
    }

    /// Fresh LM: 100 CC + 5000 USDCx, rate 0.10, ready.
    async fn ready_lm() -> Arc<LiquidityManager> {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_prepaid(Decimal::from(1000), std::time::Instant::now()).await;
        lm.update_cc_balance(Decimal::from(100)).await;
        lm.update_token_balance("USDCx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::from_str("0.10").unwrap()).await;
        lm
    }

    fn created_update(proposal: SettlementProposal) -> SettlementUpdate {
        SettlementUpdate {
            event_type: EventType::ProposalCreated as i32,
            proposal: Some(proposal),
            ..Default::default()
        }
    }

    // Per-counterparty cap: a counterparty at the cap gets refused; a different
    // counterparty (or the same one under the cap) still adopts.
    #[tokio::test]
    async fn test_per_counterparty_cap() {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.max_pending_per_counterparty = 2;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();

        // Two active settlements with counterparty "cp-x" (we are the seller,
        // so the counterparty is the buyer).
        for pid in ["p1", "p2"] {
            let mut p = test_proposal(pid);
            p.buyer = "cp-x".to_string();
            p.seller = "test-party".to_string();
            exec.active_settlements
                .insert(pid.to_string(), SettlementState::new(p, false));
        }

        // Third proposal from cp-x: hits the cap → refused. (reject_proposal's
        // RPC fails in tests — empty URL — so it never lands in
        // rejected_proposals; either way it is NOT adopted.)
        let mut p3 = test_proposal("p3");
        p3.buyer = "cp-x".to_string();
        p3.seller = "test-party".to_string();
        exec.handle_settlement_update(created_update(p3)).await.unwrap();
        assert!(!exec.active_settlements.contains_key("p3"));
        assert!(!exec.tracker.lock().await.has_settlement_order("p3"));

        // Proposal from cp-y passes the cap and adopts via the quoted-RFQ path.
        let quoted = Arc::new(Mutex::new(vec![QuotedTrade {
            market_id: String::new(),
            price: String::new(),
            base_quantity: "1000".to_string(),
            quote_quantity: "500".to_string(),
            expires_at: None,
        }]));
        exec.set_quoted_rfq_trades(quoted);
        let mut p4 = test_proposal("p4");
        p4.buyer = "cp-y".to_string();
        p4.seller = "test-party".to_string();
        exec.handle_settlement_update(created_update(p4)).await.unwrap();
        assert!(exec.active_settlements.contains_key("p4"));
        assert!(exec.tracker.lock().await.has_settlement_order("p4"));
    }

    // rfq_v2_only disposition classifier: only the agent's OWN allocation step
    // (or an in-flight/terminal settlement) protects a V1 settlement from the
    // active abort. Counterparty progress and party-agnostic Allocating/
    // Allocated stages must NOT protect it.
    #[test]
    fn test_v1_leave_alone_disposition() {
        use orderbook_proto::DvpStepStatus;
        fn step(status: i32) -> Option<DvpStepStatus> {
            Some(DvpStepStatus { status, ..Default::default() })
        }

        // Fresh proposal: cancel (both roles).
        let fresh = GetSettlementStatusResponse::default();
        assert!(!v1_settlement_leave_alone(&fresh, true));
        assert!(!v1_settlement_leave_alone(&fresh, false));

        // My allocation Submitted/Completed/Confirmed → leave alone; the same
        // step on the COUNTERPARTY's side must not protect.
        for s in [2, 3, 4] {
            let mut st = GetSettlementStatusResponse::default();
            st.allocation_buyer = step(s);
            assert!(v1_settlement_leave_alone(&st, true), "buyer alloc status {s}");
            assert!(!v1_settlement_leave_alone(&st, false), "counterparty alloc status {s}");
            let mut st = GetSettlementStatusResponse::default();
            st.allocation_seller = step(s);
            assert!(v1_settlement_leave_alone(&st, false), "seller alloc status {s}");
            assert!(!v1_settlement_leave_alone(&st, true), "counterparty alloc status {s}");
        }

        // Pending or failed-flavour allocation attempts left nothing standing.
        for s in [0, 1, 5, 6, 7, 8, 9] {
            let mut st = GetSettlementStatusResponse::default();
            st.allocation_buyer = step(s);
            assert!(!v1_settlement_leave_alone(&st, true), "alloc status {s}");
        }

        // Settlement tx in flight/done → leave alone regardless of role.
        for s in [2, 3, 4] {
            let mut st = GetSettlementStatusResponse::default();
            st.settlement = step(s);
            assert!(v1_settlement_leave_alone(&st, true), "settlement status {s}");
            assert!(v1_settlement_leave_alone(&st, false), "settlement status {s}");
        }

        // Terminal-ish stages (Settling=10..Cancelled=13) → leave alone;
        // Allocating/Allocated (8/9) alone do not (party-agnostic).
        for stage in [10, 11, 12, 13] {
            let mut st = GetSettlementStatusResponse::default();
            st.stage = stage;
            assert!(v1_settlement_leave_alone(&st, true), "stage {stage}");
        }
        for stage in [8, 9] {
            let mut st = GetSettlementStatusResponse::default();
            st.stage = stage;
            assert!(!v1_settlement_leave_alone(&st, true), "stage {stage}");
        }
    }

    // rfq_v2_only: a V1 proposal is never adopted — even with a matching
    // quoted trade that would adopt it with the switch off (see
    // test_adoption_defers_reservation_until_counterparty_commits). In-harness
    // the abort's GetSettlementStatus RPC fails (empty URL), so the pid must
    // stay OUT of rejected_proposals — retry-able on the next poll — and a
    // replayed delivery is equally inert.
    #[tokio::test]
    async fn test_rfq_v2_only_never_adopts_and_stays_retryable() {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.rfq_v2_only = true;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
        let quoted = Arc::new(Mutex::new(vec![QuotedTrade {
            market_id: String::new(),
            price: String::new(),
            base_quantity: "1000".to_string(),
            quote_quantity: "500".to_string(),
            expires_at: None,
        }]));
        exec.set_quoted_rfq_trades(quoted);

        let mut p1 = test_proposal("p1");
        p1.seller = "test-party".to_string();
        p1.buyer = "cp-x".to_string();
        exec.handle_settlement_update(created_update(p1.clone())).await.unwrap();

        assert!(!exec.active_settlements.contains_key("p1"));
        assert!(!exec.tracker.lock().await.has_settlement_order("p1"));
        assert!(!exec.rejected_proposals.contains("p1"), "RPC failed → must stay retry-able");

        // Replay (poll re-synthesizes ProposalCreated) — equally inert.
        exec.handle_settlement_update(created_update(p1)).await.unwrap();
        assert!(!exec.active_settlements.contains_key("p1"));
    }

    // rfq_v2_only precedes BOTH adoption bypasses: the restored-tracker path
    // and --no-reject would otherwise adopt without verification.
    #[tokio::test]
    async fn test_rfq_v2_only_branch_precedes_restore_and_no_reject() {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.rfq_v2_only = true;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();

        // Case A: restored settlement order (state restore) — would re-adopt.
        {
            let mut t = exec.tracker.lock().await;
            t.record_settlement_order("p1", 0, Decimal::from(1000));
        }
        let mut p1 = test_proposal("p1");
        p1.seller = "test-party".to_string();
        p1.buyer = "cp-x".to_string();
        exec.handle_settlement_update(created_update(p1)).await.unwrap();
        assert!(!exec.active_settlements.contains_key("p1"));
        // Tracker entry preserved: the abort's RPC failed before any
        // disposition, so no mark_failed ran.
        assert!(exec.tracker.lock().await.has_settlement_order("p1"));

        // Case B: --no-reject — would adopt everything.
        exec.set_no_reject(true);
        let mut p2 = test_proposal("p2");
        p2.seller = "test-party".to_string();
        p2.buyer = "cp-x".to_string();
        exec.handle_settlement_update(created_update(p2)).await.unwrap();
        assert!(!exec.active_settlements.contains_key("p2"));
        assert!(!exec.tracker.lock().await.has_settlement_order("p2"));
    }

    // Deferred reservation: adoption records the local decision but commits
    // nothing; ensure_reserved (counterparty committed) reserves exactly once
    // and is safe to re-enter even under tight inventory.
    #[tokio::test]
    async fn test_adoption_defers_reservation_until_counterparty_commits() {
        let config = BaseConfig::test_minimal().unwrap();
        let lm = ready_lm().await;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();
        exec.set_liquidity_manager(lm.clone());
        let quoted = Arc::new(Mutex::new(vec![QuotedTrade {
            market_id: String::new(),
            price: String::new(),
            base_quantity: "1000".to_string(),
            quote_quantity: "500".to_string(),
            expires_at: None,
        }]));
        exec.set_quoted_rfq_trades(quoted);

        let mut p1 = test_proposal("p1");
        p1.seller = "test-party".to_string();
        p1.buyer = "cp-x".to_string();
        exec.handle_settlement_update(created_update(p1)).await.unwrap();

        // Adopted — but NOTHING reserved: no LM commitment, full availability.
        assert!(exec.active_settlements.contains_key("p1"));
        assert!(exec.tracker.lock().await.has_settlement_order("p1"));
        assert!(!lm.has_commitment("p1").await);
        assert_eq!(lm.available("USDCx").await, Decimal::from(5000));

        // Counterparty commits (server would now return a progress action):
        // ensure_reserved commits both halves.
        let state = exec.active_settlements.get("p1").unwrap().clone();
        let lm_opt = Some(lm.clone());
        ensure_reserved(&state, &exec.config, &lm_opt, &tracker, "p1", PaidFees::default())
            .await
            .unwrap();
        assert!(lm.has_commitment("p1").await);
        assert_eq!(lm.available("USDCx").await, Decimal::from(4000));

        // Idempotent re-entry — nothing double-reserved.
        ensure_reserved(&state, &exec.config, &lm_opt, &tracker, "p1", PaidFees::default())
            .await
            .unwrap();
        assert_eq!(lm.available("USDCx").await, Decimal::from(4000));

        // Terminal releases both halves.
        exec.handle_settlement_update(SettlementUpdate {
            event_type: EventType::Settled as i32,
            proposal: Some(test_proposal("p1")),
            ..Default::default()
        })
        .await
        .unwrap();
        drain_spawned().await;
        assert!(!lm.has_commitment("p1").await);
        assert_eq!(lm.available("USDCx").await, Decimal::from(5000));
    }

    // Tight-inventory re-entry: once this proposal's own commitment consumes
    // the remaining balance, a re-entered ensure_reserved must NOT fail (the
    // has_commitment gate skips try_commit, whose availability check counts
    // the proposal's own commitment).
    #[tokio::test]
    async fn test_ensure_reserved_reentry_under_tight_inventory() {
        let config = BaseConfig::test_minimal().unwrap();
        let lm = LiquidityManager::new(0.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::from(10)).await;
        lm.update_prepaid(Decimal::from(1000), std::time::Instant::now()).await;
        lm.update_token_balance("USDCx", Decimal::from(1000)).await; // exactly the leg
        lm.update_cc_usd_rate(Decimal::from_str("0.10").unwrap()).await;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        tracker
            .lock()
            .await
            .record_settlement_order("p1", 0, Decimal::from(1000));

        let state = SettlementState::new(test_proposal("p1"), false);
        let lm_opt = Some(lm.clone());
        ensure_reserved(&state, &config, &lm_opt, &tracker, "p1", PaidFees::default()).await.unwrap();
        assert_eq!(lm.available("USDCx").await, Decimal::ZERO);

        // Re-entry with zero remaining availability must still succeed.
        ensure_reserved(&state, &config, &lm_opt, &tracker, "p1", PaidFees::default()).await.unwrap();

        // Unadopted proposal → invariant error, nothing reserved.
        let state2 = SettlementState::new(test_proposal("p2"), false);
        assert!(ensure_reserved(&state2, &config, &lm_opt, &tracker, "p2", PaidFees::default()).await.is_err());
        assert!(!lm.has_commitment("p2").await);
    }

    // Stream-terminal race: a task result arriving for a proposal that a
    // Settled/Cancelled stream event already removed must release both the
    // tracker reservation and the LM commitment (the collect_results orphan
    // reconciler).
    #[tokio::test]
    async fn test_collect_results_releases_orphaned_reservation() {
        let config = BaseConfig::test_minimal().unwrap();
        let lm = ready_lm().await;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();
        exec.set_liquidity_manager(lm.clone());

        // Task reserved both halves, then the stream terminal removed the
        // settlement (not in active_settlements) before the result landed.
        {
            let mut t = tracker.lock().await;
            t.record_settlement_order("p1", 0, Decimal::from(1000));
            t.try_reserve_pending("p1").unwrap();
        }
        lm.try_commit("p1", "USDCx", Decimal::from(1000), Decimal::ZERO)
            .await
            .unwrap();

        let (tx, rx) = tokio::sync::oneshot::channel::<(AdvanceResult, SettlementState)>();
        assert!(tx
            .send((
                AdvanceResult::Wait { proposal_id: "p1".to_string() },
                SettlementState::new(test_proposal("p1"), false),
            ))
            .is_ok());
        exec.in_progress.insert("p1".to_string(), Instant::now());
        exec.pending_results.push(("p1".to_string(), rx));

        exec.collect_results().await;
        drain_spawned().await;

        assert!(!exec.tracker.lock().await.has_settlement_order("p1"));
        assert!(!lm.has_commitment("p1").await);
        assert_eq!(lm.available("USDCx").await, Decimal::from(5000));
    }

    // Review finding 1: a partial-failure re-entry must still reserve exactly
    // once. With the LM commit ordered BEFORE the tracker latch, a first
    // attempt that fails the LM commit latches NOTHING (no tracker reservation,
    // no commitment), so the retry runs cleanly — and the once-only outflow,
    // gated on the same tracker latch, is neither lost nor double-booked.
    #[tokio::test]
    async fn test_ensure_reserved_partial_failure_then_retry_reserves_once() {
        let config = BaseConfig::test_minimal().unwrap();
        let lm = LiquidityManager::new(0.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::from(50)).await;
        lm.update_prepaid(Decimal::from(1000), std::time::Instant::now()).await;
        lm.update_token_balance("USDCx", Decimal::from(500)).await; // < the 1000 leg
        lm.update_cc_usd_rate(Decimal::from_str("0.10").unwrap()).await;

        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [7u8; 32]).unwrap())));
        tracker
            .lock()
            .await
            .record_settlement_order("p1", 0, Decimal::from(1000));
        // Seller allocates base = USDCx 1000.
        let mut proposal = test_proposal("p1");
        proposal.base_instrument = "USDCx".to_string();
        proposal.base_quantity = "1000".to_string();
        let state = SettlementState::new(proposal, false);
        let lm_opt = Some(lm.clone());

        // First attempt: LM commit fails (500 < 1000) → Err, NOTHING latched
        // (LM ordered first, so the tracker was never reached).
        assert!(ensure_reserved(&state, &config, &lm_opt, &tracker, "p1", PaidFees::default()).await.is_err());
        assert!(!lm.has_commitment("p1").await);
        assert_eq!(lm.available("USDCx").await, Decimal::from(500));

        // Balance recovers; retry succeeds and commits exactly the leg once.
        lm.update_token_balance("USDCx", Decimal::from(2000)).await;
        ensure_reserved(&state, &config, &lm_opt, &tracker, "p1", PaidFees::default()).await.unwrap();
        assert!(lm.has_commitment("p1").await);
        assert_eq!(lm.available("USDCx").await, Decimal::from(1000)); // 2000 − 1000, once

        // Idempotent re-entry: no second commit, availability unchanged.
        ensure_reserved(&state, &config, &lm_opt, &tracker, "p1", PaidFees::default()).await.unwrap();
        assert_eq!(lm.available("USDCx").await, Decimal::from(1000));
    }

    // Review finding 2: thread_utilization must partition the active set —
    // a backoff entry that is also in-progress (cut-short spawn) or references
    // a no-longer-active proposal must NOT be subtracted from `waiting`, else a
    // genuinely runnable-but-blocked proposal is hidden.
    #[tokio::test]
    async fn test_thread_utilization_partitions_active_set() {
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();

        // active: a1 (in-progress + stale backoff entry), a2 (runnable/waiting)
        exec.active_settlements.insert("a1".to_string(), SettlementState::new(test_proposal("a1"), false));
        exec.active_settlements.insert("a2".to_string(), SettlementState::new(test_proposal("a2"), false));
        exec.in_progress.insert("a1".to_string(), Instant::now());
        // a1 also carries a future-dated backoff entry (cut-short case)...
        let future = Instant::now() + Duration::from_secs(300);
        exec.failed_settlements.insert("a1".to_string(), FailedSettlement {
            retry_count: 0, wait_count: 1, next_retry: future,
            first_transient_at: None, cid_waiting: None,
        });
        // ...and a stale backoff entry for a proposal no longer active.
        exec.failed_settlements.insert("ghost".to_string(), FailedSettlement {
            retry_count: 0, wait_count: 1, next_retry: future,
            first_transient_at: None, cid_waiting: None,
        });

        let (in_progress, _max, in_backoff, waiting) = exec.thread_utilization();
        assert_eq!(in_progress, 1);
        assert_eq!(in_backoff, 0); // a1 excluded (in-progress); ghost excluded (not active)
        assert_eq!(waiting, 1);    // a2 is genuinely runnable — must not be hidden
    }

    fn status_update(pid: &str) -> SettlementUpdate {
        SettlementUpdate {
            event_type: EventType::StatusChanged as i32,
            proposal: Some(test_proposal(pid)),
            ..Default::default()
        }
    }

    fn executor_with_active(threads: usize, pids: &[&str]) -> SettlementExecutor<MockBackend> {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.settlement_thread_count = threads;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
        for pid in pids {
            exec.active_settlements
                .insert(pid.to_string(), SettlementState::new(test_proposal(pid), false));
        }
        exec
    }

    const LONG: Duration = Duration::from_secs(30);

    #[tokio::test]
    async fn test_stream_batch_advances_each_proposal_once() {
        let mut exec = executor_with_active(8, &["p1", "p2"]);
        let mut backlog: VecDeque<SettlementUpdate> =
            ["p1", "p1", "p2", "p1"].into_iter().map(status_update).collect();

        let outcome = exec.apply_stream_batch(&mut backlog, LONG, LONG).await;

        assert!(backlog.is_empty());
        assert_eq!(
            outcome,
            StreamBatchOutcome { handled: 4, touched: 2, spawned: 2, affects_grid: false }
        );
        // One task per proposal, each started after the whole batch was handled
        let spawns = |id: &str| exec.pending_results.iter().filter(|(pid, _)| pid == id).count();
        assert_eq!((spawns("p1"), spawns("p2")), (1, 1));
        assert_eq!(exec.pending_results.len(), 2);
        assert!(exec.rearm_on_result.is_empty(), "no update was handled while its task ran");
        assert!(exec.in_progress.contains_key("p1"));
        assert!(exec.in_progress.contains_key("p2"));
    }

    // A stuck update is cut off at `per_update`; the rest of the batch still runs
    #[tokio::test]
    async fn test_stream_batch_times_out_a_stuck_update() {
        let mut exec = executor_with_active(8, &["p1", "p2"]);
        let cancelled = SettlementUpdate {
            event_type: EventType::Cancelled as i32,
            proposal: Some(test_proposal("p1")),
            ..Default::default()
        };
        let mut backlog = VecDeque::from([cancelled, status_update("p2")]);

        // A terminal event needs the tracker lock, held here for the whole batch
        let tracker = Arc::clone(&exec.tracker);
        let held = tracker.lock().await;
        let batch = exec.apply_stream_batch(&mut backlog, Duration::from_millis(100), LONG);
        let outcome = tokio::time::timeout(Duration::from_secs(10), batch)
            .await
            .expect("each update is bounded");
        drop(held);

        assert!(backlog.is_empty());
        assert_eq!(
            outcome,
            StreamBatchOutcome { handled: 2, touched: 1, spawned: 1, affects_grid: true }
        );
        // The cut-off handler removed nothing and its proposal was not advanced
        assert!(exec.active_settlements.contains_key("p1"));
        assert!(!exec.rejected_proposals.contains("p1"));
        assert!(!exec.in_progress.contains_key("p1"));
        assert!(exec.in_progress.contains_key("p2"));
    }

    #[tokio::test]
    async fn test_stream_batch_respects_budget() {
        let mut exec = executor_with_active(8, &["p1", "p2", "p3"]);
        let mut backlog: VecDeque<SettlementUpdate> =
            ["p1", "p2", "p3"].into_iter().map(status_update).collect();

        // An exhausted budget still handles one update; the rest stay queued in order
        let outcome = exec.apply_stream_batch(&mut backlog, LONG, Duration::ZERO).await;
        assert_eq!(outcome.handled, 1);
        assert_eq!(outcome.spawned, 1);
        let queued: Vec<String> = backlog
            .iter()
            .filter_map(|u| u.proposal.as_ref().map(|p| p.proposal_id.clone()))
            .collect();
        assert_eq!(queued, ["p2", "p3"]);

        let outcome = exec.apply_stream_batch(&mut backlog, LONG, LONG).await;
        assert_eq!(outcome.handled, 2);
        assert!(backlog.is_empty());
    }

    #[tokio::test]
    async fn test_stream_batch_defers_to_needs_readvance_without_permit() {
        let mut exec = executor_with_active(1, &["p1", "p2"]);
        // p2 sits in a long backoff; the stream event must clear it
        exec.failed_settlements.insert("p2".to_string(), FailedSettlement {
            retry_count: 0, wait_count: 3, next_retry: Instant::now() + Duration::from_secs(300),
            first_transient_at: None, cid_waiting: None,
        });
        let mut backlog: VecDeque<SettlementUpdate> =
            ["p1", "p2"].into_iter().map(status_update).collect();

        let outcome = exec.apply_stream_batch(&mut backlog, LONG, LONG).await;

        assert_eq!(outcome.touched, 2);
        assert_eq!(outcome.spawned, 1);
        assert!(exec.in_progress.contains_key("p1"));
        assert!(!exec.needs_readvance.contains("p1"));
        // No free permit: deferred, not dropped, and its backoff is cleared
        assert!(!exec.in_progress.contains_key("p2"));
        assert!(exec.needs_readvance.contains("p2"));
        assert!(!exec.failed_settlements.contains_key("p2"));
    }

    #[tokio::test]
    async fn test_affects_grid_by_event() {
        use orderbook_proto::orderbook::OrderMatch;
        let event = |event_type: EventType, proposal: SettlementProposal| SettlementUpdate {
            event_type: event_type as i32,
            proposal: Some(proposal),
            ..Default::default()
        };
        let mut matched = test_proposal("p1");
        matched.order_match = Some(OrderMatch::default());

        for terminal in [EventType::Settled, EventType::Failed, EventType::Cancelled] {
            assert!(affects_grid(&event(terminal, test_proposal("p1"))), "{terminal:?}");
        }
        assert!(affects_grid(&event(EventType::ProposalCreated, matched)));
        // RFQ proposals carry no order match and never touch the grid
        assert!(!affects_grid(&event(EventType::ProposalCreated, test_proposal("p1"))));
        assert!(!affects_grid(&event(EventType::StatusChanged, test_proposal("p1"))));
        assert!(!affects_grid(&event(EventType::Unspecified, test_proposal("p1"))));

        // The batch outcome carries the flag for a terminal event
        let mut exec = executor_with_active(8, &["p1", "p2"]);
        let mut backlog = VecDeque::from([
            status_update("p2"),
            event(EventType::Cancelled, test_proposal("p1")),
        ]);
        let outcome = exec.apply_stream_batch(&mut backlog, LONG, LONG).await;
        assert!(outcome.affects_grid);
        assert_eq!(outcome.touched, 2);
        assert_eq!(outcome.spawned, 1); // p1 is terminal and no longer active
        assert!(!exec.active_settlements.contains_key("p1"));
    }

    #[tokio::test]
    async fn test_placement_in_flight_proposal_held_then_adopted() {
        use orderbook_proto::orderbook::{OrderMatch, OrderType};
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [3u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();

        let mut proposal = test_proposal("p-grid");
        proposal.market_id = "USDCx-CCY".to_string();
        proposal.seller = "test-party".to_string();
        proposal.buyer = "cp-x".to_string();
        proposal.order_match = Some(OrderMatch {
            settlement_proposal_id: "p-grid".to_string(),
            bid_order_id: 7,
            offer_order_id: 42,
            matched_quantity: "1000".to_string(),
            matched_price: "0.5".to_string(),
            created_at: None,
        });

        // Order 42 matched before the placing task tracked it
        let placement = tracker.lock().await.begin_placement("USDCx-CCY");
        exec.handle_settlement_update(created_update(proposal.clone())).await.unwrap();
        assert!(!exec.active_settlements.contains_key("p-grid"));
        assert!(!exec.rejected_proposals.contains("p-grid"));
        assert!(!exec.tracker.lock().await.has_settlement_order("p-grid"));
        assert_eq!(exec.server_lookups, 0, "held without a server lookup");
        assert_eq!(exec.held_count(), 0, "no poll backoff while placement is in flight");

        // The guard covers its own market only; elsewhere the order is looked up
        let mut elsewhere = proposal.clone();
        elsewhere.proposal_id = "p-other".to_string();
        elsewhere.market_id = "OTHER-CCY".to_string();
        exec.handle_settlement_update(created_update(elsewhere)).await.unwrap();
        assert_eq!(exec.server_lookups, 1);

        // Placement completes: tracked, then the guard is released under the same lock
        {
            let mut t = tracker.lock().await;
            let (signature, signed_data, nonce) =
                t.sign_order("USDCx-CCY", "offer", "0.5", "1000").unwrap();
            t.track_order(42, "USDCx-CCY", OrderType::Offer as i32, "0.5", "1000", nonce, &signature, &signed_data);
            drop(placement);
        }

        // The next poll re-feeds the held proposal, which now adopts
        exec.handle_settlement_update(created_update(proposal)).await.unwrap();
        assert!(exec.active_settlements.contains_key("p-grid"));
        assert!(exec.tracker.lock().await.has_settlement_order("p-grid"));
        assert!(!exec.rejected_proposals.contains("p-grid"));
        assert_eq!(exec.server_lookups, 1, "adopted from the tracker, not the server");
    }

    // A user-order reject cut off mid-flight leaves nothing a later advance could accept
    #[tokio::test]
    async fn test_dropped_user_order_reject_leaves_nothing_active() {
        use orderbook_proto::orderbook::OrderMatch;
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [3u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
        // The server answers without the order: a definitive verdict
        exec.stub_orders = Some(Vec::new());
        exec.reject_black_hole = true;

        let mut proposal = our_sale("p-user");
        proposal.market_id = "USDCx-CCY".to_string();
        proposal.order_match = Some(OrderMatch {
            settlement_proposal_id: "p-user".to_string(),
            bid_order_id: 7,
            offer_order_id: 42,
            matched_quantity: "1000".to_string(),
            matched_price: "0.5".to_string(),
            created_at: None,
        });
        let handled =
            tokio::time::timeout(Duration::from_millis(200), exec.handle_settlement_update(created_update(proposal)))
                .await;
        assert!(handled.is_err(), "the reject was still in flight when dropped");
        assert_eq!(exec.server_lookups, 1);
        assert!(!exec.active_settlements.contains_key("p-user"), "left active");
        assert!(!exec.rejected_proposals.contains("p-user"), "a later delivery retries it");
    }

    #[tokio::test]
    async fn test_collect_results_keeps_cid_found_during_task() {
        let (mut exec, _lm) = committed_executor().await;
        {
            // Sync found these while the task was in flight
            let state = exec.active_settlements.get_mut("p1").unwrap();
            state.dvp_cid = Some("dvp-sync".to_string());
            state.dvp_proposal_cid = Some("proposal-sync".to_string());
        }
        // The task ran from an older snapshot and found its own CIDs
        let mut task_state = SettlementState::new(test_proposal("p1"), false);
        task_state.dvp_proposal_cid = Some("proposal-task".to_string());
        task_state.allocation_cid = Some("alloc-task".to_string());

        let (tx, rx) = tokio::sync::oneshot::channel::<(AdvanceResult, SettlementState)>();
        assert!(tx
            .send((AdvanceResult::Wait { proposal_id: "p1".to_string() }, task_state))
            .is_ok());
        exec.in_progress.insert("p1".to_string(), Instant::now());
        exec.pending_results.push(("p1".to_string(), rx));

        exec.collect_results().await;

        let state = exec.active_settlements.get("p1").unwrap();
        assert_eq!(state.dvp_cid.as_deref(), Some("dvp-sync"));
        assert_eq!(state.dvp_proposal_cid.as_deref(), Some("proposal-task"));
        assert_eq!(state.allocation_cid.as_deref(), Some("alloc-task"));
        assert!(!exec.in_progress.contains_key("p1"));
    }

    /// Marks `pid` as running with a result channel that has not been sent yet.
    fn park_in_flight(
        exec: &mut SettlementExecutor<MockBackend>,
        pid: &str,
    ) -> tokio::sync::oneshot::Sender<(AdvanceResult, SettlementState)> {
        let (tx, rx) = tokio::sync::oneshot::channel::<(AdvanceResult, SettlementState)>();
        exec.in_progress.insert(pid.to_string(), Instant::now());
        exec.pending_results.push((pid.to_string(), rx));
        tx
    }

    fn send_result(tx: tokio::sync::oneshot::Sender<(AdvanceResult, SettlementState)>, result: AdvanceResult) {
        let pid = result.proposal_id().to_string();
        assert!(tx.send((result, SettlementState::new(test_proposal(&pid), false))).is_ok());
    }

    #[tokio::test]
    async fn test_stream_touch_during_task_rearms_after_wait() {
        let mut exec = executor_with_active(8, &["p1"]);
        let tx = park_in_flight(&mut exec, "p1");

        let mut backlog = VecDeque::from([status_update("p1")]);
        let outcome = exec.apply_stream_batch(&mut backlog, LONG, LONG).await;
        assert_eq!(outcome.touched, 1);
        assert_eq!(outcome.spawned, 0);
        assert!(exec.rearm_on_result.contains("p1"));

        // The task finishes with a Wait from older state; the touch undoes its cooldown
        send_result(tx, AdvanceResult::Wait { proposal_id: "p1".to_string() });
        let ids = exec.collect_results().await;
        assert!(ids.iter().any(|id| id == "p1"));
        assert!(!exec.failed_settlements.contains_key("p1"));
        assert!(exec.rearm_on_result.is_empty());

        // Control: an untouched Wait keeps its cooldown
        let tx = park_in_flight(&mut exec, "p1");
        send_result(tx, AdvanceResult::Wait { proposal_id: "p1".to_string() });
        let ids = exec.collect_results().await;
        assert!(!ids.iter().any(|id| id == "p1"));
        assert!(exec.failed_settlements.contains_key("p1"));
    }

    #[tokio::test]
    async fn test_stream_touch_during_task_keeps_error_backoff() {
        let mut exec = executor_with_active(8, &["p1"]);
        let tx = park_in_flight(&mut exec, "p1");

        let touched: IndexSet<String> = ["p1".to_string()].into_iter().collect();
        assert_eq!(exec.advance_proposals(touched).await, 0);
        assert!(exec.rearm_on_result.contains("p1"));

        let error = AdvanceResult::Error { proposal_id: "p1".to_string(), error: "boom".to_string() };
        send_result(tx, error);
        let ids = exec.collect_results().await;
        assert!(!ids.iter().any(|id| id == "p1"));
        assert!(exec.failed_settlements.get("p1").is_some_and(|f| f.retry_count == 1));
        assert!(exec.rearm_on_result.is_empty());
    }

    #[tokio::test]
    async fn test_stream_terminal_clears_rearm() {
        let mut exec = executor_with_active(8, &["p1"]);
        let _tx = park_in_flight(&mut exec, "p1");
        exec.rearm_on_result.insert("p1".to_string());

        exec.handle_settlement_update(SettlementUpdate {
            event_type: EventType::Cancelled as i32,
            proposal: Some(test_proposal("p1")),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(exec.rearm_on_result.is_empty());
    }

    #[tokio::test]
    async fn test_advance_all_prioritises_collected_readvance() {
        // A UUIDv7-shaped id sorts newest in the tail; "p1" (ms 0) sorts oldest
        let newer = "ffffffff-ffff-7fff-8fff-ffffffffffff";
        let mut exec = executor_with_active(1, &["p1", newer]);
        let tx = park_in_flight(&mut exec, "p1");
        let step = AdvanceResult::Preconfirmed { proposal_id: "p1".to_string() };
        assert!(step.should_readvance());
        send_result(tx, step);

        exec.advance_all_settlements().await;

        // The collected readvance id takes the only permit ahead of the newer tail entry
        assert!(exec.in_progress.contains_key("p1"));
        assert!(!exec.in_progress.contains_key(newer));
    }

    #[tokio::test]
    async fn test_advance_proposals_defers_past_spawn_cap() {
        let ids: Vec<String> =
            (0..MAX_ADVANCE_SPAWNS_PER_CYCLE + 2).map(|i| format!("p{i}")).collect();
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let mut exec = executor_with_active(64, &refs);

        let spawned = exec.advance_proposals(ids.iter().cloned().collect()).await;

        assert_eq!(spawned, MAX_ADVANCE_SPAWNS_PER_CYCLE);
        for id in ids.iter().skip(MAX_ADVANCE_SPAWNS_PER_CYCLE) {
            assert!(exec.needs_readvance.contains(id));
            assert!(!exec.in_progress.contains_key(id));
        }
    }

    #[tokio::test]
    async fn test_age_saturates_on_extreme_created_at() {
        assert_eq!(age_secs(0, i64::MIN), i64::MAX);
        assert_eq!(age_secs(i64::MIN, i64::MAX), i64::MIN);

        let (mut exec, _lm) = committed_executor().await;
        exec.active_settlements.get_mut("p1").unwrap().proposal.created_at =
            Some(prost_types::Timestamp { seconds: i64::MIN, nanos: 0 });
        assert!(exec.past_deadline("p1"));
        exec.active_settlements.get_mut("p1").unwrap().proposal.created_at =
            Some(prost_types::Timestamp { seconds: i64::MAX, nanos: 0 });
        assert!(!exec.past_deadline("p1"));

        assert!(deadline_expiry_error(i64::MIN, 0, NextAction::Wait, 900, 1800).is_some());
        assert!(deadline_expiry_error(i64::MAX, i64::MIN, NextAction::Allocate, 900, 1800).is_none());

        // A restored proposal with such a timestamp is abandoned, not re-adopted
        exec.tracker.lock().await.record_settlement_order("p9", 0, Decimal::from(1000));
        let mut p9 = test_proposal("p9");
        p9.seller = "test-party".to_string();
        p9.created_at = Some(prost_types::Timestamp { seconds: i64::MIN, nanos: 0 });
        exec.handle_settlement_update(created_update(p9)).await.unwrap();
        assert!(!exec.active_settlements.contains_key("p9"));
        assert!(exec.rejected_proposals.contains("p9"));
    }

    #[tokio::test]
    async fn test_collect_results_retries_cid_error_once_sync_found_it() {
        let (mut exec, _lm) = committed_executor().await;
        // Sync found the Dvp while the task ran from a snapshot without it
        exec.active_settlements.get_mut("p1").unwrap().dvp_cid = Some("dvp-sync".to_string());
        let tx = park_in_flight(&mut exec, "p1");
        let error = "No Dvp contract ID found (not yet accepted?)".to_string();
        send_result(tx, AdvanceResult::Error { proposal_id: "p1".to_string(), error });

        let ids = exec.collect_results().await;

        assert!(ids.iter().any(|id| id == "p1"), "re-advanced at once");
        assert!(!exec.failed_settlements.contains_key("p1"), "no CID backoff left");
        assert_eq!(exec.active_settlements.get("p1").unwrap().dvp_cid.as_deref(), Some("dvp-sync"));

        // Control: an error for a CID still unknown keeps its backoff
        let tx = park_in_flight(&mut exec, "p1");
        let error = "No DvpProposal CID found (not yet proposed?)".to_string();
        send_result(tx, AdvanceResult::Error { proposal_id: "p1".to_string(), error });
        let ids = exec.collect_results().await;
        assert!(!ids.iter().any(|id| id == "p1"));
        assert!(exec.failed_settlements.get("p1").is_some_and(|f| f.cid_waiting.is_some()));
    }

    fn our_sale(id: &str) -> SettlementProposal {
        let mut p = test_proposal(id);
        p.seller = "test-party".to_string();
        p.buyer = "cp-x".to_string();
        p
    }

    fn hold_delay(exec: &SettlementExecutor<MockBackend>, id: &str) -> Option<Duration> {
        exec.held_until.get(id).map(|(_, delay)| *delay)
    }

    fn expire_hold(exec: &mut SettlementExecutor<MockBackend>, id: &str) {
        let entry = exec.held_until.get_mut(id).unwrap();
        entry.0 = Instant::now();
    }

    // Fees come from prepaid credit: a 0-CC seller owing $1.00 (~14.67 CC) adopts on 94,
    // rejects on 10, and holds while the figure is unknown.
    #[tokio::test]
    async fn test_fee_gate_counts_prepaid_credit() {
        let config = BaseConfig::test_minimal().unwrap();
        for (prepaid, adopted, held) in [(Some(94), true, false), (Some(10), false, false), (None, false, true)] {
            let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
            lm.update_cc_balance(Decimal::ZERO).await;
            lm.update_token_balance("USDCx", Decimal::from(5000)).await;
            lm.update_cc_usd_rate(Decimal::from_str("0.075").unwrap()).await;
            if let Some(p) = prepaid {
                lm.update_prepaid(Decimal::from(p), std::time::Instant::now()).await;
            }
            let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
            let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
            exec.set_liquidity_manager(lm.clone());
            exec.set_quoted_rfq_trades(Arc::new(Mutex::new(vec![QuotedTrade {
                market_id: String::new(),
                price: String::new(),
                base_quantity: "1000".to_string(),
                quote_quantity: "500".to_string(),
                expires_at: None,
            }])));
            let rejected = Arc::new(Mutex::new(HashSet::new()));
            exec.set_rejected_rfq_trades(rejected.clone());
            let mut p1 = our_sale("p1");
            p1.dvp_processing_fee_seller = "0.3".to_string();
            p1.allocation_processing_fee_seller = "0.7".to_string();
            exec.handle_settlement_update(created_update(p1)).await.unwrap();
            assert_eq!(exec.active_settlements.contains_key("p1"), adopted, "prepaid {prepaid:?}");
            assert_eq!(exec.held_until.contains_key("p1"), held, "prepaid {prepaid:?}");
            assert_eq!(rejected.lock().await.contains("p1"), !adopted && !held, "prepaid {prepaid:?}");
        }
    }

    /// Backend whose fee debit succeeds; nothing else is used.
    struct PayingBackend(Option<Decimal>);

    #[async_trait]
    impl SettlementBackend for PayingBackend {
        async fn pay_fee(&self, _: &str, _: &str) -> Result<StepResult> {
            Ok(StepResult { contract_id: String::new(), update_id: String::new(), traffic_total: 0, fee_cc: self.0 })
        }
        async fn propose_dvp(&self, _: &SettlementProposal) -> Result<StepResult> {
            Err(anyhow::anyhow!("unused"))
        }
        async fn accept_dvp(&self, _: &SettlementProposal, _: &str) -> Result<StepResult> {
            Err(anyhow::anyhow!("unused"))
        }
        async fn allocate(&self, _: &SettlementProposal, _: &str, _: Option<Decimal>) -> Result<StepResult> {
            Err(anyhow::anyhow!("unused"))
        }
        async fn sync_contracts(&self, _: &[String]) -> Result<Vec<DiscoveredContract>> {
            Ok(Vec::new())
        }
        fn queue_depth(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    // A paid fee lowers the prepaid figure before the next poll
    #[tokio::test]
    async fn test_paid_fee_is_debited_from_prepaid_at_once() {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_token_balance("USDCx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::from_str("0.075").unwrap()).await;
        lm.update_prepaid(Decimal::from(94), std::time::Instant::now()).await;
        let channel = tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        let mut rpc = OrderbookRpcClient::with_channel(channel, Some("t".to_string()), Duration::from_millis(100));
        let submitted = orderbook_proto::DvpStepStatus {
            status: DvpStepStatusEnum::DvpStepStatusSubmitted as i32,
            ..Default::default()
        };
        let step = |amount| FeeStep {
            fee_type: "dvp",
            label: "DVP processing fee",
            amount,
            own_step: Some(&submitted),
            submitted_event: SettlementEventType::DvpProcessingFeeSellerSubmitted,
            stage: SettlementStage::DvpFeePaid,
            last_leg: false,
        };
        let paid = pay_fee_step(&PayingBackend(None), Some(&*lm), &mut rpc, "p1".to_string(), "test-party", false, step("0.3")).await;
        assert!(matches!(paid, AdvanceResult::StepCompleted { .. }));
        // 0.3 / 0.075 * 1.1 = 4.4 CC
        let after = lm.fee_capacity().await.unwrap();
        assert!((after - Decimal::from_str("89.6").unwrap()).abs() < Decimal::from_str("0.0001").unwrap(), "{after}");
        // A zero fee debits nothing
        let zero = pay_fee_step(&PayingBackend(None), Some(&*lm), &mut rpc, "p1".to_string(), "test-party", false, step("0")).await;
        assert!(matches!(zero, AdvanceResult::Wait { .. }));
        assert_eq!(lm.fee_capacity().await, Some(after));
        // The amount the server states it debited replaces the estimate (0.7 / 0.075 * 1.1 = 10.27)
        let stated = PayingBackend(Some(Decimal::from_str("9.3").unwrap()));
        let mut alloc = step("0.7");
        alloc.fee_type = "allocate";
        let paid = pay_fee_step(&stated, Some(&*lm), &mut rpc, "p1".to_string(), "test-party", false, alloc).await;
        assert!(matches!(paid, AdvanceResult::StepCompleted { .. }));
        assert_eq!(lm.fee_capacity().await, Some(after - Decimal::from_str("9.3").unwrap()));
    }

    // A prepaid figure gone stale before the reservation waits; it never uses up the retries
    #[tokio::test]
    async fn test_unknown_fee_capacity_at_reservation_is_transient() {
        let config = BaseConfig::test_minimal().unwrap();
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::ZERO).await;
        lm.update_token_balance("USDCx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::from_str("0.075").unwrap()).await;
        let polled = Instant::now().checked_sub(Duration::from_secs(121)).unwrap();
        lm.update_prepaid(Decimal::from(94), polled).await;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();
        exec.set_liquidity_manager(lm.clone());
        let mut p1 = our_sale("p1");
        p1.dvp_processing_fee_seller = "0.3".to_string();
        p1.allocation_processing_fee_seller = "0.7".to_string();
        let state = SettlementState::new(p1, false);
        exec.active_settlements.insert("p1".to_string(), state.clone());
        let err = ensure_reserved(&state, &config, &Some(lm.clone()), &tracker, "p1", PaidFees::default()).await.unwrap_err();
        assert!(!lm.has_commitment("p1").await);
        for _ in 0..3 {
            let error = format!("reservation failed: {err}");
            exec.apply_result(AdvanceResult::Error { proposal_id: "p1".to_string(), error }).await;
        }
        assert_eq!(exec.failed_settlements.get("p1").map(|f| f.retry_count), Some(0), "{err}");
        assert!(exec.active_settlements.contains_key("p1"));
    }

    // A restored settlement past its fee steps holds only what is still unpaid, plus its traffic
    #[tokio::test]
    async fn test_a_restored_settlement_holds_only_its_unpaid_fees() {
        use DvpStepStatusEnum::{DvpStepStatusConfirmed as CONFIRMED, DvpStepStatusFailed as FAILED, DvpStepStatusSubmitted as SUBMITTED};
        let config = BaseConfig::test_minimal().unwrap();
        let traffic = liquidity::DEFAULT_SETTLEMENT_TRAFFIC_CC;
        let both = GetSettlementStatusResponse {
            dvp_processing_fee_seller: step_status(SUBMITTED),
            allocation_processing_fee_seller: step_status(CONFIRMED),
            ..Default::default()
        };
        let dvp_only = GetSettlementStatusResponse {
            dvp_processing_fee_seller: step_status(CONFIRMED),
            allocation_processing_fee_seller: step_status(FAILED),
            ..Default::default()
        };
        let buyer_paid = GetSettlementStatusResponse {
            dvp_processing_fee_buyer: step_status(SUBMITTED),
            allocation_processing_fee_buyer: step_status(SUBMITTED),
            ..Default::default()
        };
        assert_eq!(PaidFees::of(&both, false), PaidFees { dvp: true, allocation: true });
        assert_eq!(PaidFees::of(&dvp_only, false), PaidFees { dvp: true, allocation: false });
        assert_eq!(PaidFees::of(&buyer_paid, false), PaidFees::default());
        assert_eq!(PaidFees::of(&buyer_paid, true), PaidFees { dvp: true, allocation: true });
        let rate = Decimal::from_str("0.075").unwrap();
        let reference = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        reference.update_cc_usd_rate(rate).await;
        let alloc_fee_cc = reference.estimate_fee_cc(Decimal::from_str("0.7").unwrap()).await;
        let none = GetSettlementStatusResponse::default();
        // (status, prepaid, demand once reserved; None = refused)
        for (status, prepaid, demand) in [
            (&both, traffic, Some(traffic)),
            (&dvp_only, traffic + alloc_fee_cc, Some(traffic + alloc_fee_cc)),
            (&none, traffic + alloc_fee_cc, None),
        ] {
            let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
            lm.update_cc_balance(Decimal::ZERO).await;
            lm.update_token_balance("USDCx", Decimal::from(5000)).await;
            lm.update_cc_usd_rate(rate).await;
            lm.update_prepaid(prepaid, std::time::Instant::now()).await;
            let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
            tracker.lock().await.record_settlement_order("p1", 0, Decimal::from(1000));
            let mut p1 = our_sale("p1");
            p1.dvp_processing_fee_seller = "0.3".to_string();
            p1.allocation_processing_fee_seller = "0.7".to_string();
            let state = SettlementState::new(p1, false);
            let reserved = ensure_reserved(&state, &config, &Some(lm.clone()), &tracker, "p1", PaidFees::of(status, false)).await;
            match demand {
                Some(demand) => {
                    reserved.unwrap();
                    assert_eq!(lm.prepaid_demand().await, demand);
                }
                None => {
                    assert!(reserved.unwrap_err().contains("insufficient fee capacity"));
                    assert!(!lm.has_commitment("p1").await);
                }
            }
        }
    }

    // The last fee leg leaves only the traffic held, whatever margin the estimate carried
    #[tokio::test]
    async fn test_the_last_fee_leg_leaves_only_the_traffic_held() {
        let traffic = liquidity::DEFAULT_SETTLEMENT_TRAFFIC_CC;
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_token_balance("USDCx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::from_str("0.075").unwrap()).await;
        lm.update_prepaid(Decimal::from(94), std::time::Instant::now()).await;
        lm.try_commit_settlement("p1", "USDCx", Decimal::ONE, Decimal::ONE).await.unwrap();
        let channel = tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        let mut rpc = OrderbookRpcClient::with_channel(channel, Some("t".to_string()), Duration::from_millis(100));
        let submitted = orderbook_proto::DvpStepStatus {
            status: DvpStepStatusEnum::DvpStepStatusSubmitted as i32,
            ..Default::default()
        };
        let step = |fee_type, amount, last_leg| FeeStep {
            fee_type,
            label: "processing fee",
            amount,
            own_step: Some(&submitted),
            submitted_event: SettlementEventType::DvpProcessingFeeSellerSubmitted,
            stage: SettlementStage::DvpFeePaid,
            last_leg,
        };
        // The server states debits without the margin: 4 + 9.3333 CC of the 14.67 held
        let dvp = pay_fee_step(&PayingBackend(Some(Decimal::from(4))), Some(&*lm), &mut rpc, "p1".to_string(), "test-party", false, step("dvp", "0.3", false)).await;
        assert!(matches!(dvp, AdvanceResult::StepCompleted { .. }));
        assert!(lm.prepaid_demand().await > traffic + Decimal::from(9));
        let stated = PayingBackend(Some(Decimal::from_str("9.3333").unwrap()));
        let alloc = pay_fee_step(&stated, Some(&*lm), &mut rpc, "p1".to_string(), "test-party", false, step("allocate", "0.7", true)).await;
        assert!(matches!(alloc, AdvanceResult::StepCompleted { .. }));
        assert_eq!(lm.prepaid_demand().await, traffic);
        // A zero last fee also leaves no margin held
        lm.try_commit_settlement("p2", "USDCx", Decimal::ONE, Decimal::ONE).await.unwrap();
        let none = pay_fee_step(&PayingBackend(None), Some(&*lm), &mut rpc, "p2".to_string(), "test-party", false, FeeStep { own_step: None, ..step("allocate", "0", true) }).await;
        assert!(matches!(none, AdvanceResult::StepCompleted { .. }));
        assert_eq!(lm.prepaid_demand().await, traffic + traffic);
    }

    // A paid fee is reported even while the liquidity state is locked elsewhere
    #[tokio::test]
    async fn test_a_paid_fee_never_waits_on_a_held_liquidity_lock() {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        let channel = tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        let mut rpc = OrderbookRpcClient::with_channel(channel, Some("t".to_string()), Duration::from_millis(100));
        let submitted = orderbook_proto::DvpStepStatus {
            status: DvpStepStatusEnum::DvpStepStatusSubmitted as i32,
            ..Default::default()
        };
        let step = FeeStep {
            fee_type: "dvp",
            label: "DVP processing fee",
            amount: "0.3",
            own_step: Some(&submitted),
            submitted_event: SettlementEventType::DvpProcessingFeeSellerSubmitted,
            stage: SettlementStage::DvpFeePaid,
            last_leg: true,
        };
        let held = lm.hold_lock().await;
        let paid = pay_fee_step(&PayingBackend(None), Some(&*lm), &mut rpc, "p1".to_string(), "test-party", false, step);
        let paid = tokio::time::timeout(FEE_NOTE_TIMEOUT.saturating_mul(3), paid).await;
        drop(held);
        assert!(matches!(paid, Ok(AdvanceResult::StepCompleted { .. })), "the fee step waited on the lock");
    }

    // The adoption gate keeps each market's per-side fee for the grid's per-fill need
    #[tokio::test]
    async fn test_the_adoption_gate_notes_the_market_fee() {
        let config = BaseConfig::test_minimal().unwrap();
        let lm = ready_lm().await;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
        exec.set_liquidity_manager(lm.clone());
        let mut p1 = our_sale("p1");
        p1.market_id = "USDCx-CCY".to_string();
        p1.dvp_processing_fee_seller = "0.6".to_string();
        p1.allocation_processing_fee_seller = "1.4".to_string();
        exec.handle_settlement_update(created_update(p1)).await.unwrap();
        let two = lm.estimate_fee_cc(Decimal::from(2)).await;
        let (_, by_market) = lm.fill_needs().await;
        assert_eq!(by_market, vec![("USDCx-CCY".to_string(), two + liquidity::DEFAULT_SETTLEMENT_TRAFFIC_CC)]);
    }

    #[tokio::test]
    async fn test_held_proposal_backs_off_poll_refeeds() {
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
        // No balances yet: every proposal is held
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        exec.set_liquidity_manager(lm.clone());

        exec.feed_polled_proposals(vec![our_sale("p1")]).await;
        assert_eq!(hold_delay(&exec, "p1"), Some(HOLD_INITIAL));
        assert_eq!(exec.held_count(), 1);

        // Still held: the poll skips it, so the hold is not re-armed
        exec.feed_polled_proposals(vec![our_sale("p1")]).await;
        assert_eq!(hold_delay(&exec, "p1"), Some(HOLD_INITIAL));

        // Each expired hold is re-verified and doubles, up to the cap
        for secs in [60, 120, 240, 300, 300] {
            expire_hold(&mut exec, "p1");
            exec.feed_polled_proposals(vec![our_sale("p1")]).await;
            assert_eq!(hold_delay(&exec, "p1"), Some(Duration::from_secs(secs)));
        }

        // The server no longer returns it: the hold is dropped
        exec.feed_polled_proposals(Vec::new()).await;
        assert_eq!(exec.held_count(), 0);

        // A terminal stream event ends a hold
        exec.feed_polled_proposals(vec![our_sale("p2")]).await;
        assert_eq!(exec.held_count(), 1);
        exec.handle_settlement_update(SettlementUpdate {
            event_type: EventType::Cancelled as i32,
            proposal: Some(our_sale("p2")),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(exec.held_count(), 0);
        exec.feed_polled_proposals(vec![our_sale("p4")]).await;
        assert_eq!(exec.held_count(), 1);
        exec.handle_settlement_update(SettlementUpdate {
            event_type: EventType::Settled as i32,
            proposal: Some(our_sale("p4")),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(exec.held_count(), 0);

        // A reject ends a hold
        exec.feed_polled_proposals(vec![our_sale("p3")]).await;
        assert_eq!(exec.held_count(), 1);
        exec.config.max_pending_per_counterparty = 0;
        expire_hold(&mut exec, "p3");
        exec.feed_polled_proposals(vec![our_sale("p3")]).await;
        assert_eq!(exec.held_count(), 0);
        exec.config.max_pending_per_counterparty = 1000;

        // Balances load: the next re-feed adopts and ends the hold
        exec.feed_polled_proposals(vec![our_sale("p1")]).await;
        assert_eq!(hold_delay(&exec, "p1"), Some(HOLD_INITIAL));
        lm.update_cc_balance(Decimal::from(100)).await;
        lm.update_token_balance("USDCx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::from_str("0.10").unwrap()).await;
        lm.update_prepaid(Decimal::from(100), std::time::Instant::now()).await;
        exec.set_quoted_rfq_trades(Arc::new(Mutex::new(vec![QuotedTrade {
            market_id: String::new(),
            price: String::new(),
            base_quantity: "1000".to_string(),
            quote_quantity: "500".to_string(),
            expires_at: None,
        }])));

        // Loaded but stale balances hold it as well
        lm.set_stale_after(Duration::ZERO);
        expire_hold(&mut exec, "p1");
        exec.feed_polled_proposals(vec![our_sale("p1")]).await;
        assert_eq!(hold_delay(&exec, "p1"), Some(HOLD_INITIAL * 2));
        lm.set_stale_after(Duration::from_secs(120));

        expire_hold(&mut exec, "p1");
        exec.feed_polled_proposals(vec![our_sale("p1")]).await;
        assert!(exec.active_settlements.contains_key("p1"));
        assert_eq!(exec.held_count(), 0);
    }

    fn secs_ago(secs: u64) -> Instant {
        Instant::now().checked_sub(Duration::from_secs(secs)).unwrap()
    }

    /// An agent selling 164.3395 CC on a CC figure read 25 s before, while a ledger read
    /// 2 s old already shows the CC of a sale that has just settled.
    async fn cc_wait_executor(quotes: usize) -> (SettlementExecutor<MockBackend>, Arc<LiquidityManager>, Arc<Mutex<HashSet<String>>>) {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.cc_token_id = Some("CCY".to_string());
        config.max_pending_per_counterparty = 1000;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_prepaid(Decimal::from(1000), Instant::now()).await;
        lm.update_cc_balance_as_of(Decimal::from_str("146.9797").unwrap(), secs_ago(25)).await;
        lm.update_token_balance("USDCx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::from_str("0.10").unwrap()).await;
        lm.note_ledger_cc(Decimal::from_str("310.3").unwrap(), secs_ago(2)).await;
        exec.set_liquidity_manager(lm.clone());
        let quote = QuotedTrade {
            market_id: String::new(),
            price: String::new(),
            base_quantity: "164.3395".to_string(),
            quote_quantity: "12.17".to_string(),
            expires_at: None,
        };
        exec.set_quoted_rfq_trades(Arc::new(Mutex::new(vec![quote; quotes])));
        let rejected = Arc::new(Mutex::new(HashSet::new()));
        exec.set_rejected_rfq_trades(rejected.clone());
        (exec, lm, rejected)
    }

    fn cc_sale(id: &str) -> SettlementProposal {
        let mut p = our_sale(id);
        p.base_instrument = "CCY".to_string();
        p.base_quantity = "164.3395".to_string();
        p.quote_instrument = "USDCx".to_string();
        p.quote_quantity = "12.17".to_string();
        p
    }

    // A CC sale on a figure behind the ledger waits for a CC refresh, then is adopted
    #[tokio::test]
    async fn test_cc_shortfall_on_a_lagging_figure_is_held_then_adopted() {
        use futures::FutureExt;
        let logs = crate::test_logs::LogBuf::default();
        let _guard = logs.capture(tracing::Level::INFO);
        let (mut exec, lm, rejected) = cc_wait_executor(1).await;
        exec.handle_settlement_update(created_update(cc_sale("p1"))).await.unwrap();
        assert!(!exec.active_settlements.contains_key("p1"));
        assert!(!rejected.lock().await.contains("p1"));
        let since = exec.cc_waits.get("p1").map(|w| w.since).expect("waiting");
        assert_eq!(hold_delay(&exec, "p1"), Some(Duration::ZERO));
        assert!(exec.held_until["p1"].0 <= Instant::now() + CC_RECHECK);
        assert!(lm.cc_refresh_requested().now_or_never().is_some(), "a CC refresh was asked for");

        // Re-checked before the refresh lands: still waiting from the same start, logged once,
        // and no second refresh is asked for
        expire_hold(&mut exec, "p1");
        exec.feed_polled_proposals(vec![cc_sale("p1")]).await;
        assert_eq!(exec.cc_waits.get("p1").map(|w| w.since), Some(since));
        assert!(exec.held_until.contains_key("p1"));
        assert_eq!(logs.count("deferring preconfirmation"), 1);
        assert_eq!(logs.count("Discovered pending proposal via polling"), 0);
        assert!(lm.cc_refresh_requested().now_or_never().is_none());

        lm.update_cc_balance_as_of(Decimal::from_str("310.3").unwrap(), Instant::now()).await;
        expire_hold(&mut exec, "p1");
        exec.feed_polled_proposals(vec![cc_sale("p1")]).await;
        assert!(exec.active_settlements.contains_key("p1"));
        assert!(exec.cc_waits.is_empty());
        assert_eq!(exec.held_count(), 0);
        assert_eq!(logs.count("CC refresh covers the allocation"), 1);
        assert!(!rejected.lock().await.contains("p1"));
    }

    #[tokio::test]
    async fn test_cc_wait_refuses_when_the_fresh_figure_is_still_short() {
        let logs = crate::test_logs::LogBuf::default();
        let _guard = logs.capture(tracing::Level::INFO);
        let (mut exec, lm, rejected) = cc_wait_executor(1).await;
        exec.handle_settlement_update(created_update(cc_sale("p1"))).await.unwrap();
        assert!(exec.cc_waits.contains_key("p1"));
        lm.update_cc_balance_as_of(Decimal::from_str("146.9797").unwrap(), Instant::now()).await;
        expire_hold(&mut exec, "p1");
        exec.feed_polled_proposals(vec![cc_sale("p1")]).await;
        assert!(rejected.lock().await.contains("p1"));
        assert!(!exec.active_settlements.contains_key("p1"));
        let refused = "Rejecting proposal: insufficient CC (146.9797 available, 164.3395 needed for allocation) after waiting";
        assert_eq!(logs.count(refused), 1);
        // The reject RPC failed here, so the wait keeps its start for the next re-check
        assert!(exec.cc_waits.contains_key("p1"));
    }

    #[tokio::test]
    async fn test_cc_wait_refuses_at_its_cap() {
        let (mut exec, lm, rejected) = cc_wait_executor(1).await;
        let cap = liquidity::CC_WAIT_MAX.as_secs();
        // The figure predates the whole wait, so only the cap can end it
        lm.update_cc_balance_as_of(Decimal::from_str("146.9797").unwrap(), secs_ago(cap + 30)).await;
        exec.handle_settlement_update(created_update(cc_sale("p1"))).await.unwrap();
        assert!(exec.cc_waits.contains_key("p1"));
        exec.cc_waits.get_mut("p1").unwrap().since = secs_ago(cap - 1);
        expire_hold(&mut exec, "p1");
        exec.feed_polled_proposals(vec![cc_sale("p1")]).await;
        assert!(!rejected.lock().await.contains("p1"), "still within the cap");
        exec.cc_waits.get_mut("p1").unwrap().since = secs_ago(cap + 1);
        expire_hold(&mut exec, "p1");
        exec.feed_polled_proposals(vec![cc_sale("p1")]).await;
        assert!(rejected.lock().await.contains("p1"));
    }

    // The server's creation time bounds the wait, so a restart cannot start it again
    #[tokio::test]
    async fn test_an_old_proposal_never_waits() {
        let (mut exec, _lm, rejected) = cc_wait_executor(1).await;
        let mut old = cc_sale("p1");
        let created = unix_now_secs().saturating_sub(i64::try_from(liquidity::CC_WAIT_MAX.as_secs()).unwrap());
        old.created_at = Some(prost_types::Timestamp { seconds: created, nanos: 0 });
        exec.handle_settlement_update(created_update(old)).await.unwrap();
        assert!(rejected.lock().await.contains("p1"));
        assert!(exec.cc_waits.is_empty());
    }

    #[tokio::test]
    async fn test_a_cc_wait_ends_with_its_proposal() {
        let (mut exec, _lm, _rejected) = cc_wait_executor(2).await;
        exec.handle_settlement_update(created_update(cc_sale("p1"))).await.unwrap();
        exec.handle_settlement_update(created_update(cc_sale("p2"))).await.unwrap();
        assert_eq!(exec.cc_waits.len(), 2);
        // The server no longer lists p1; p2 is cancelled
        exec.feed_polled_proposals(vec![cc_sale("p2")]).await;
        assert!(!exec.cc_waits.contains_key("p1"));
        exec.handle_settlement_update(SettlementUpdate {
            event_type: EventType::Cancelled as i32,
            proposal: Some(cc_sale("p2")),
            ..Default::default()
        })
        .await
        .unwrap();
        assert!(exec.cc_waits.is_empty());
        assert_eq!(exec.held_count(), 0);
    }

    // Of two waits released by one refresh, only one is adopted on the same CC
    #[tokio::test]
    async fn test_two_cc_waits_released_by_one_refresh_adopt_one() {
        let logs = crate::test_logs::LogBuf::default();
        let _guard = logs.capture(tracing::Level::INFO);
        let (mut exec, lm, rejected) = cc_wait_executor(2).await;
        exec.handle_settlement_update(created_update(cc_sale("p1"))).await.unwrap();
        exec.handle_settlement_update(created_update(cc_sale("p2"))).await.unwrap();
        assert_eq!(exec.cc_waits.len(), 2);
        lm.update_cc_balance_as_of(Decimal::from_str("310.3").unwrap(), Instant::now()).await;
        expire_hold(&mut exec, "p1");
        expire_hold(&mut exec, "p2");
        exec.feed_polled_proposals(vec![cc_sale("p1"), cc_sale("p2")]).await;
        assert!(exec.active_settlements.contains_key("p1"));
        assert!(!exec.active_settlements.contains_key("p2"));
        assert!(rejected.lock().await.contains("p2"));
        assert_eq!(logs.count("[p2] Rejecting proposal: insufficient CC"), 1);
    }

    #[tokio::test]
    async fn test_a_cc_recheck_keeps_the_back_off_of_other_holds() {
        let (mut exec, lm, _rejected) = cc_wait_executor(2).await;
        // A stale-balance hold, then a CC wait, then stale again
        lm.set_stale_after(Duration::ZERO);
        exec.handle_settlement_update(created_update(cc_sale("p1"))).await.unwrap();
        assert_eq!(hold_delay(&exec, "p1"), Some(HOLD_INITIAL));
        lm.set_stale_after(Duration::from_secs(120));
        expire_hold(&mut exec, "p1");
        exec.feed_polled_proposals(vec![cc_sale("p1")]).await;
        assert!(exec.cc_waits.contains_key("p1"));
        assert_eq!(hold_delay(&exec, "p1"), Some(HOLD_INITIAL));
        assert!(exec.held_until["p1"].0 <= Instant::now() + CC_RECHECK);
        lm.set_stale_after(Duration::ZERO);
        expire_hold(&mut exec, "p1");
        exec.feed_polled_proposals(vec![cc_sale("p1")]).await;
        assert_eq!(hold_delay(&exec, "p1"), Some(HOLD_INITIAL * 2));

        // A CC wait first: a later stale hold starts its own back-off
        lm.set_stale_after(Duration::from_secs(120));
        exec.handle_settlement_update(created_update(cc_sale("p2"))).await.unwrap();
        assert_eq!(hold_delay(&exec, "p2"), Some(Duration::ZERO));
        lm.set_stale_after(Duration::ZERO);
        expire_hold(&mut exec, "p2");
        exec.feed_polled_proposals(vec![cc_sale("p2")]).await;
        assert_eq!(hold_delay(&exec, "p2"), Some(HOLD_INITIAL));
    }

    // A settlement restored as reserved has allocated already or re-commits itself, so its CC
    // is not promised a second time
    #[tokio::test]
    async fn test_a_restored_reserved_settlement_is_not_promised_again() {
        let (mut exec, _lm, rejected) = cc_wait_executor(1).await;
        let mut restored = cc_sale("r1");
        restored.base_quantity = "150".to_string();
        {
            let mut t = exec.tracker.lock().await;
            t.record_settlement_order("r1", 0, Decimal::from(150));
            t.try_reserve_pending("r1").unwrap();
        }
        exec.active_settlements.insert("r1".to_string(), SettlementState::new(restored, false));
        // 310.3 less a second 150 and the reserve would not cover 164.3395
        exec.handle_settlement_update(created_update(cc_sale("p1"))).await.unwrap();
        assert!(exec.cc_waits.contains_key("p1"));
        assert!(!rejected.lock().await.contains("p1"));
    }

    // While the listing fails, a waiting proposal is still re-checked from its copy
    #[tokio::test]
    async fn test_a_cc_wait_is_rechecked_while_the_listing_fails() {
        let (mut exec, lm, rejected) = cc_wait_executor(1).await;
        exec.handle_settlement_update(created_update(cc_sale("p1"))).await.unwrap();
        assert!(exec.cc_waits.contains_key("p1"));
        lm.update_cc_balance_as_of(Decimal::from_str("310.3").unwrap(), Instant::now()).await;
        exec.recheck_cc_waits().await;
        assert!(!exec.active_settlements.contains_key("p1"), "not due before its hold ends");
        expire_hold(&mut exec, "p1");
        exec.recheck_cc_waits().await;
        assert!(exec.active_settlements.contains_key("p1"));
        assert!(exec.cc_waits.is_empty());
        assert!(!rejected.lock().await.contains("p1"));
    }

    // A finished allocation stops its commitment counting once a balance read shows it
    #[tokio::test]
    async fn test_a_finished_allocation_is_recorded_on_its_commitment() {
        let (mut exec, lm) = committed_executor().await;
        assert_eq!(lm.available("USDCx").await, Decimal::from(4000));
        exec.apply_result(AdvanceResult::StepCompleted {
            proposal_id: "p1".to_string(),
            stage: SettlementStage::Allocated,
            dvp_proposal_cid: None,
            dvp_cid: None,
            allocation_cid: Some("alloc".to_string()),
            pending_traffic: 0,
            allocated_at: Some(secs_ago(5)),
        })
        .await;
        drain_spawned().await;
        lm.update_token_balances_as_of(&[("USDCx".to_string(), Decimal::from(4000))], Instant::now()).await;
        assert_eq!(lm.available("USDCx").await, Decimal::from(4000), "not subtracted twice");
        assert!(lm.has_commitment("p1").await);
    }

    #[tokio::test]
    async fn test_failed_user_order_lookup_is_held_with_backoff() {
        use orderbook_proto::orderbook::OrderMatch;
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
        let mut proposal = our_sale("p-user");
        proposal.market_id = "USDCx-CCY".to_string();
        proposal.order_match = Some(OrderMatch {
            settlement_proposal_id: "p-user".to_string(),
            bid_order_id: 7,
            offer_order_id: 42,
            matched_quantity: "1000".to_string(),
            matched_price: "0.5".to_string(),
            created_at: None,
        });

        // Order 42 is not tracked and the server lookup cannot run: held, not rejected
        exec.feed_polled_proposals(vec![proposal.clone()]).await;
        assert!(!exec.active_settlements.contains_key("p-user"));
        assert!(!exec.rejected_proposals.contains("p-user"));
        assert_eq!(hold_delay(&exec, "p-user"), Some(HOLD_INITIAL));

        exec.feed_polled_proposals(vec![proposal.clone()]).await;
        assert_eq!(hold_delay(&exec, "p-user"), Some(HOLD_INITIAL), "skipped while held");
        expire_hold(&mut exec, "p-user");
        exec.feed_polled_proposals(vec![proposal]).await;
        assert_eq!(hold_delay(&exec, "p-user"), Some(HOLD_INITIAL * 2));
    }

    // A handler dropped during the lookup (a caller's timeout) keeps the proposal held
    #[tokio::test]
    async fn test_hold_survives_a_lookup_cut_short_by_a_timeout() {
        use orderbook_proto::orderbook::OrderMatch;
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
        let mut proposal = our_sale("p-user");
        proposal.market_id = "USDCx-CCY".to_string();
        proposal.order_match = Some(OrderMatch {
            settlement_proposal_id: "p-user".to_string(),
            bid_order_id: 7,
            offer_order_id: 42,
            matched_quantity: "1000".to_string(),
            matched_price: "0.5".to_string(),
            created_at: None,
        });

        exec.feed_polled_proposals(vec![proposal.clone()]).await;
        assert_eq!(hold_delay(&exec, "p-user"), Some(HOLD_INITIAL));

        expire_hold(&mut exec, "p-user");
        exec.stub_lookup_hangs = true;
        let fed = tokio::time::timeout(Duration::from_millis(50), exec.feed_polled_proposals(vec![proposal])).await;
        assert!(fed.is_err(), "the lookup should still be pending");
        assert_eq!(hold_delay(&exec, "p-user"), Some(HOLD_INITIAL * 2));
        assert!(!exec.active_settlements.contains_key("p-user"));
        assert!(!exec.rejected_proposals.contains("p-user"));
    }

    // A submit that errored may still book the order; its match is adopted, not rejected
    #[tokio::test]
    async fn test_order_booked_by_a_failed_submit_is_adopted() {
        use orderbook_proto::orderbook::{Order, OrderMatch, OrderStatus, OrderType};
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [3u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();

        // The submit fails at the transport, so the order id never comes back
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut grid_config = BaseConfig::test_minimal().unwrap();
        grid_config.orderbook_grpc_url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let client = OrderbookClient::lazy_for_tests(&grid_config).unwrap();
        let mut om = crate::order_manager::OrderManager::new(grid_config, client, tracker.clone());
        assert!(om.place_offer("USDCx-CCY", "0.5", "1000", None).await.is_err());
        let submit = tracker.lock().await.failed_submits().pop().unwrap();

        // Yet the server booked it as order 42, with all of it matched and pending
        exec.stub_orders = Some(vec![Order {
            order_id: 42,
            market_id: "USDCx-CCY".to_string(),
            order_type: OrderType::Offer as i32,
            price: "0.5".to_string(),
            quantity: "1000".to_string(),
            filled_quantity: "0".to_string(),
            pending_quantity: "1000".to_string(),
            status: OrderStatus::Partial as i32,
            nonce: submit.nonce,
            signature: Some(submit.signature.clone()),
            signed_data: submit.signed_data.clone(),
            ..Default::default()
        }]);
        let mut proposal = our_sale("p-booked");
        proposal.market_id = "USDCx-CCY".to_string();
        proposal.order_match = Some(OrderMatch {
            settlement_proposal_id: "p-booked".to_string(),
            bid_order_id: 7,
            offer_order_id: 42,
            matched_quantity: "1000".to_string(),
            matched_price: "0.5".to_string(),
            created_at: None,
        });

        // Held while the failure is fresh
        exec.handle_settlement_update(created_update(proposal.clone())).await.unwrap();
        assert!(!exec.active_settlements.contains_key("p-booked"));
        assert_eq!(exec.server_lookups, 0);

        // Past the hold the lookup finds our own order and adopts it once
        tracker.lock().await.expire_submit_holds();
        exec.handle_settlement_update(created_update(proposal)).await.unwrap();
        assert_eq!(exec.server_lookups, 1);
        assert!(exec.active_settlements.contains_key("p-booked"));
        assert_eq!(exec.held_count(), 0, "a lookup adoption ends the hold");
        assert!(tracker.lock().await.has_settlement_order("p-booked"));
        assert!(tracker.lock().await.failed_submits().is_empty());
    }

    // The grid lists a booked failed submit before it can cancel it; its match is accepted after the hold
    #[tokio::test]
    async fn test_failed_submit_listed_by_the_grid_is_adopted_before_its_cancel() {
        use crate::config::{MarketConfig, PriceLevel};
        use orderbook_proto::ledger::TokenBalance;
        use orderbook_proto::orderbook::{Order, OrderMatch, OrderStatus, OrderType};
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [3u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();

        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut grid_config = BaseConfig::test_minimal().unwrap();
        grid_config.orderbook_grpc_url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let level = |delta_percent: f64| PriceLevel { delta_percent, quantity: "1000".to_string() };
        grid_config.markets = vec![MarketConfig {
            market_id: "USDCx-CCY".to_string(),
            enabled: true,
            base_order_size: None,
            bid_levels: vec![level(-1.0), level(-2.0)],
            offer_levels: vec![level(1.0), level(2.0)],
            price_change_threshold_percent: 1.0,
            rfq: None,
        }];
        let client = OrderbookClient::lazy_for_tests(&grid_config).unwrap();
        let mut om = crate::order_manager::OrderManager::new(grid_config, client, tracker.clone());
        assert!(om.place_offer("USDCx-CCY", "0.5", "1000", None).await.is_err());
        let submit = tracker.lock().await.failed_submits().pop().unwrap();
        let booked = Order {
            order_id: 42,
            market_id: "USDCx-CCY".to_string(),
            order_type: OrderType::Offer as i32,
            price: "0.5".to_string(),
            quantity: "1000".to_string(),
            filled_quantity: "0".to_string(),
            pending_quantity: "1000".to_string(),
            status: OrderStatus::Partial as i32,
            nonce: submit.nonce,
            signature: Some(submit.signature.clone()),
            signed_data: submit.signed_data.clone(),
            ..Default::default()
        };
        let mut proposal = our_sale("p-booked");
        proposal.market_id = "USDCx-CCY".to_string();
        proposal.order_match = Some(OrderMatch {
            settlement_proposal_id: "p-booked".to_string(),
            bid_order_id: 7,
            offer_order_id: 42,
            matched_quantity: "1000".to_string(),
            matched_price: "0.5".to_string(),
            created_at: None,
        });
        exec.handle_settlement_update(created_update(proposal.clone())).await.unwrap();
        assert!(!exec.active_settlements.contains_key("p-booked"));

        // A grid visit lists order 42 and re-places the side, cancelling it
        let balance = |id: &str, amount: &str, cc: bool| TokenBalance {
            instrument_id: id.to_string(),
            unlocked_amount: amount.to_string(),
            is_canton_coin: cc,
            ..Default::default()
        };
        om.set_balances(vec![balance("Amulet", "100", true), balance("USDCx", "10000", false), balance("CCY", "10000", false)]);
        om.stub_book(0.5, vec![booked]);
        let stop = Shutdown::new();
        let report = om.update_cycle(&stop, Instant::now() + Duration::from_secs(30)).await.unwrap();
        assert_eq!(report.refreshed, 1);
        assert!(matches!(
            tracker.lock().await.verify_settlement(&proposal, &config.party_id),
            VerifyResult::Accepted { order_id: 42 }
        ));

        // Cancelled, the order is gone from the live listing; the tracked order is still accepted
        exec.stub_orders = Some(Vec::new());
        tracker.lock().await.expire_submit_holds();
        exec.handle_settlement_update(created_update(proposal)).await.unwrap();
        assert_eq!(exec.server_lookups, 0);
        assert!(exec.active_settlements.contains_key("p-booked"));
        assert!(!exec.rejected_proposals.contains("p-booked"));
    }

    // Amounts that would overflow the fee or capacity arithmetic are refused, never adopted
    #[tokio::test]
    async fn test_implausible_amounts_are_rejected_without_panic() {
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::from(100)).await;
        lm.update_token_balance("USDCx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::from_str("0.15").unwrap()).await;
        exec.set_liquidity_manager(lm);
        let rejected = Arc::new(Mutex::new(HashSet::new()));
        exec.set_rejected_rfq_trades(rejected.clone());

        let mut fees = our_sale("p-fees");
        fees.dvp_processing_fee_seller = Decimal::MAX.to_string();
        fees.allocation_processing_fee_seller = Decimal::MAX.to_string();
        assert_eq!(reservation_inputs(&fees, false, &None).2, Decimal::MAX);

        // A negative CC sale that a quoted trade would otherwise adopt
        let mut negative = our_sale("p-negative");
        negative.base_instrument = liquidity::CC_TOKEN.to_string();
        negative.base_quantity = "-5".to_string();
        exec.set_quoted_rfq_trades(Arc::new(Mutex::new(vec![QuotedTrade {
            market_id: String::new(),
            price: String::new(),
            base_quantity: "-5".to_string(),
            quote_quantity: "500".to_string(),
            expires_at: None,
        }])));

        for proposal in [fees, negative] {
            let id = proposal.proposal_id.clone();
            exec.handle_settlement_update(created_update(proposal)).await.unwrap();
            assert!(!exec.active_settlements.contains_key(&id), "{id}");
            assert!(!tracker.lock().await.has_settlement_order(&id), "{id}");
            assert!(rejected.lock().await.contains(&id), "{id}");
        }
    }

    // A restored proposal refused as implausible gives back what it reserved
    #[tokio::test]
    async fn test_implausible_restored_proposal_releases_its_reservation() {
        use crate::state::{SavedSettlementOrder, SavedTrackedOrder};
        use orderbook_proto::orderbook::OrderType;
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();
        let lm = ready_lm().await;
        exec.set_liquidity_manager(lm.clone());
        tracker.lock().await.import_state(
            vec![SavedTrackedOrder {
                order_id: 42,
                market_id: "USDCx-CCY".to_string(),
                order_type: OrderType::Offer as i32,
                price: "0.5".to_string(),
                quantity: "5000".to_string(),
                settled_quantity: "0".to_string(),
                pending_quantity: "1500".to_string(),
                nonce: 1,
                signature: String::new(),
                signed_data: String::new(),
                placed_by: "test-party".to_string(),
                is_active: true,
                inactive_since_ms: None,
            }],
            vec![SavedSettlementOrder {
                proposal_id: "p-restored".to_string(),
                order_id: 42,
                quantity: "1000".to_string(),
                reserved: true,
                terms: None,
            }],
        );
        lm.try_commit("p-restored", "USDCx", Decimal::from(1000), Decimal::ZERO).await.unwrap();

        let mut proposal = our_sale("p-restored");
        proposal.dvp_processing_fee_seller = "-1".to_string();
        exec.feed_polled_proposals(vec![proposal]).await;
        drain_spawned().await;

        assert!(!exec.active_settlements.contains_key("p-restored"));
        let (_, orders, settlement_orders) = tracker.lock().await.export_state();
        assert!(settlement_orders.is_empty());
        assert_eq!(orders[0].pending_quantity, "500");
        assert!(!lm.has_commitment("p-restored").await);
    }

    // An accepted settlement claims the funds it will reserve, so a top-up leaves them alone
    #[tokio::test]
    async fn an_accepted_settlement_claims_its_funds_until_it_reserves() {
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();
        let lm = ready_lm().await;
        exec.set_liquidity_manager(lm.clone());
        exec.set_quoted_rfq_trades(Arc::new(Mutex::new(vec![QuotedTrade {
            market_id: String::new(),
            price: String::new(),
            base_quantity: "1000".to_string(),
            quote_quantity: "500".to_string(),
            expires_at: None,
        }])));
        exec.handle_settlement_update(created_update(our_sale("p1"))).await.unwrap();
        assert!(exec.active_settlements.contains_key("p1"));
        let usdcx = Some(("USDCx".to_string(), Decimal::from(1000)));
        assert_eq!(lm.claim_of("p1").await, usdcx);
        // The reservation after the counterparty commits replaces the claim
        let state = exec.active_settlements.get("p1").unwrap();
        ensure_reserved(state, &config, &Some(lm.clone()), &tracker, "p1", PaidFees::default()).await.unwrap();
        assert_eq!(lm.claim_of("p1").await, None);
        // An unverified adoption claims too, and the settlement's end releases it
        exec.set_no_reject(true);
        exec.handle_settlement_update(created_update(our_sale("p2"))).await.unwrap();
        assert_eq!(lm.claim_of("p2").await, usdcx);
        lm.release("p2").await;
        assert_eq!(lm.claim_of("p2").await, None);
    }

    // An order-book settlement claims for its own allocate window, hours longer than an RFQ one
    #[tokio::test]
    async fn an_order_book_settlement_claims_its_funds_for_its_allocate_window() {
        use orderbook_proto::orderbook::{OrderMatch, OrderType};
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [3u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();
        let lm = ready_lm().await;
        exec.set_liquidity_manager(lm.clone());
        {
            let mut t = tracker.lock().await;
            let (signature, signed_data, nonce) = t.sign_order("USDCx-CCY", "offer", "0.5", "1000").unwrap();
            t.track_order(42, "USDCx-CCY", OrderType::Offer as i32, "0.5", "1000", nonce, &signature, &signed_data);
        }
        let mut proposal = our_sale("p-book");
        proposal.market_id = "USDCx-CCY".to_string();
        proposal.order_match = Some(OrderMatch {
            settlement_proposal_id: "p-book".to_string(),
            bid_order_id: 7,
            offer_order_id: 42,
            matched_quantity: "1000".to_string(),
            matched_price: "0.5".to_string(),
            created_at: None,
        });
        exec.handle_settlement_update(created_update(proposal)).await.unwrap();
        assert!(exec.active_settlements.contains_key("p-book"));
        assert_eq!(lm.claim_of("p-book").await, Some(("USDCx".to_string(), Decimal::from(1000))));
        let hours = Duration::from_secs(ORDERBOOK_ALLOCATE_BEFORE_SECS.saturating_sub(60));
        assert!(lm.claim_lasts("p-book").await.is_some_and(|lasts| lasts > hours));
    }

    // A settlement restored from saved state re-reserves only at its next step: it claims meanwhile
    #[tokio::test]
    async fn a_restored_settlement_claims_its_funds() {
        use crate::state::{SavedSettlementOrder, SavedTrackedOrder};
        use orderbook_proto::orderbook::OrderType;
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker.clone(), MockBackend).unwrap();
        let lm = ready_lm().await;
        exec.set_liquidity_manager(lm.clone());
        tracker.lock().await.import_state(
            vec![SavedTrackedOrder {
                order_id: 42,
                market_id: "USDCx-CCY".to_string(),
                order_type: OrderType::Offer as i32,
                price: "0.5".to_string(),
                quantity: "5000".to_string(),
                settled_quantity: "0".to_string(),
                pending_quantity: "1000".to_string(),
                nonce: 1,
                signature: String::new(),
                signed_data: String::new(),
                placed_by: "test-party".to_string(),
                is_active: true,
                inactive_since_ms: None,
            }],
            vec![SavedSettlementOrder {
                proposal_id: "p-restored".to_string(),
                order_id: 42,
                quantity: "1000".to_string(),
                reserved: true,
                terms: None,
            }],
        );
        exec.feed_polled_proposals(vec![our_sale("p-restored")]).await;
        assert!(exec.active_settlements.contains_key("p-restored"));
        assert!(!lm.has_commitment("p-restored").await);
        assert_eq!(lm.claim_of("p-restored").await, Some(("USDCx".to_string(), Decimal::from(1000))));
    }

    // A fee too large for fixed-precision formatting is logged capped
    #[tokio::test]
    async fn test_reserving_a_huge_fee_logs_without_panicking() {
        let logs = crate::test_logs::LogBuf::default();
        let _guard = logs.capture(tracing::Level::INFO);
        let config = BaseConfig::test_minimal().unwrap();
        let lm = LiquidityManager::new(0.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::MAX).await;
        lm.update_token_balance("USDCx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::from_str("0.0000000001").unwrap()).await;
        lm.update_prepaid(Decimal::MAX, std::time::Instant::now()).await;
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        tracker.lock().await.record_settlement_order("p1", 0, Decimal::from(1000));
        let mut proposal = test_proposal("p1");
        proposal.dvp_processing_fee_seller = "100000000000000000".to_string();
        let state = SettlementState::new(proposal, false);
        assert!(lm.estimate_fee_cc(Decimal::from(100_000_000_000_000_000u64)).await >= Decimal::from_scientific("1e27").unwrap());

        ensure_reserved(&state, &config, &Some(lm.clone()), &tracker, "p1", PaidFees::default()).await.unwrap();
        assert!(lm.has_commitment("p1").await);
        assert_eq!(logs.count("18446744073709551615.0000 CC fees (counterparty committed)"), 1);
    }

    /// Counts on-chain syncs; every other method is unused.
    struct SyncCounter(Arc<AtomicUsize>);

    #[async_trait]
    impl SettlementBackend for SyncCounter {
        async fn pay_fee(&self, _: &str, _: &str) -> Result<StepResult> {
            Err(anyhow::anyhow!("unused"))
        }
        async fn propose_dvp(&self, _: &orderbook_proto::orderbook::SettlementProposal) -> Result<StepResult> {
            Err(anyhow::anyhow!("unused"))
        }
        async fn accept_dvp(
            &self, _: &orderbook_proto::orderbook::SettlementProposal, _: &str,
        ) -> Result<StepResult> {
            Err(anyhow::anyhow!("unused"))
        }
        async fn allocate(&self, _: &orderbook_proto::orderbook::SettlementProposal, _: &str, _: Option<Decimal>) -> Result<StepResult> {
            Err(anyhow::anyhow!("unused"))
        }
        async fn sync_contracts(&self, _: &[String]) -> Result<Vec<DiscoveredContract>> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(Vec::new())
        }
        fn queue_depth(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    fn cid_wait(cid: CidWaitingType) -> FailedSettlement {
        FailedSettlement {
            retry_count: 0,
            wait_count: 0,
            next_retry: Instant::now() + Duration::from_secs(10),
            first_transient_at: Some(Instant::now()),
            cid_waiting: Some(cid),
        }
    }

    #[tokio::test]
    async fn test_sync_runs_only_while_a_cid_is_missing() {
        let calls = Arc::new(AtomicUsize::new(0));
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        let mut exec = SettlementExecutor::new(&config, tracker, SyncCounter(Arc::clone(&calls))).unwrap();
        let syncs = || calls.load(Ordering::SeqCst);

        // Allocated, or holding both CIDs: nothing left to discover
        let mut allocated = SettlementState::new(test_proposal("p-alloc"), false);
        allocated.stage = SettlementStage::Allocated;
        exec.active_settlements.insert("p-alloc".to_string(), allocated);
        let mut both = SettlementState::new(test_proposal("p-both"), true);
        both.stage = SettlementStage::AllocationFeePaid;
        both.dvp_proposal_cid = Some("proposal".to_string());
        both.dvp_cid = Some("dvp".to_string());
        exec.active_settlements.insert("p-both".to_string(), both);
        exec.sync_on_chain_contracts().await;
        assert_eq!(syncs(), 0);

        // Restored past the accept: the Dvp is known and its proposal is gone
        let mut restored = SettlementState::new(test_proposal("p-restored"), false);
        restored.dvp_cid = Some("dvp".to_string());
        exec.active_settlements.insert("p-restored".to_string(), restored);
        exec.sync_on_chain_contracts().await;
        assert_eq!(syncs(), 0);

        // A pre-allocation settlement lacking a CID: at most once per interval
        exec.active_settlements
            .insert("p1".to_string(), SettlementState::new(test_proposal("p1"), false));
        exec.sync_on_chain_contracts().await;
        exec.sync_on_chain_contracts().await;
        assert_eq!(syncs(), 1);
        exec.last_sync = Instant::now().checked_sub(SYNC_MIN_INTERVAL);
        exec.sync_on_chain_contracts().await;
        assert_eq!(syncs(), 2);

        // A CID-waiting entry for a proposal no longer active changes nothing
        exec.failed_settlements.insert("ghost".to_string(), cid_wait(CidWaitingType::DvpContract));
        exec.sync_on_chain_contracts().await;
        assert_eq!(syncs(), 2);

        // A proposal waiting for a CID syncs on every call
        exec.failed_settlements.insert("p1".to_string(), cid_wait(CidWaitingType::DvpProposal));
        exec.sync_on_chain_contracts().await;
        exec.sync_on_chain_contracts().await;
        assert_eq!(syncs(), 4);
    }

    fn plain_executor(config: &BaseConfig) -> Result<SettlementExecutor<MockBackend>> {
        let tracker = Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())));
        SettlementExecutor::new(config, tracker, MockBackend)
    }

    // A thread count the semaphore cannot hold is an error, not a panic or a stalled executor
    #[test]
    fn executor_rejects_a_thread_count_outside_the_semaphore_range() {
        let mut config = BaseConfig::test_minimal().unwrap();
        for bad in [0, crate::sync::MAX_PERMITS + 1, usize::MAX] {
            config.settlement_thread_count = bad;
            assert!(plain_executor(&config).is_err(), "count {bad}");
        }
        config.settlement_thread_count = crate::sync::MAX_PERMITS;
        let exec = plain_executor(&config).unwrap();
        assert_eq!(exec.semaphore.available_permits(), crate::sync::MAX_PERMITS);
    }

    struct SetOnDrop(Arc<std::sync::atomic::AtomicBool>);

    impl Drop for SetOnDrop {
        fn drop(&mut self) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    // Tasks still running when the drain bound passes are aborted, not left behind
    #[tokio::test]
    async fn drain_aborts_tasks_still_running_after_the_limit() {
        let mut exec = plain_executor(&BaseConfig::test_minimal().unwrap()).unwrap();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = SetOnDrop(dropped.clone());
        exec.task_handles.push(tokio::spawn(async move {
            let _guard = guard;
            std::future::pending::<()>().await;
        }));
        exec.task_handles.push(tokio::spawn(async {}));
        let started = Instant::now();
        assert_eq!(exec.drain_tasks_within(Duration::from_millis(100), std::future::pending()).await, 2);
        assert!(started.elapsed() < Duration::from_secs(5));
        for _ in 0..100 {
            if dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(dropped.load(Ordering::SeqCst), "the stuck task must be aborted");
        assert!(exec.task_handles.is_empty());
    }

    // A drain ends when its stop future resolves, well before the drain bound
    #[tokio::test]
    async fn a_drain_ends_when_its_stop_resolves() {
        let mut exec = plain_executor(&BaseConfig::test_minimal().unwrap()).unwrap();
        let dropped = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let guard = SetOnDrop(dropped.clone());
        exec.task_handles.extend(try_spawn("stuck", async move {
            let _guard = guard;
            std::future::pending::<()>().await
        }));
        let started = Instant::now();
        let drained = exec.drain_tasks_until(tokio::time::sleep(Duration::from_millis(100))).await;
        assert_eq!(drained, 1);
        let took = started.elapsed();
        assert!(took >= Duration::from_millis(95) && took < Duration::from_secs(5), "{took:?}");
        for _ in 0..100 {
            if dropped.load(Ordering::SeqCst) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(dropped.load(Ordering::SeqCst), "the task still running must be aborted");
        assert!(exec.task_handles.is_empty());

        // Tasks that finish first end the drain; the stop is not waited for
        exec.task_handles.extend(try_spawn("done", async {}));
        let started = Instant::now();
        assert_eq!(exec.drain_tasks_until(std::future::pending()).await, 1);
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    // Outside a runtime these spawns are skipped instead of panicking
    #[test]
    fn spawning_helpers_do_not_panic_without_a_runtime() {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let (mut exec, _lm) = rt.block_on(committed_executor());
        drop(rt);
        exec.release_commitment("p1");
        exec.record_settlement_inflow("p1");
        exec.notify_server_cancel("p1", "test");
        let permit = exec.semaphore.clone().try_acquire_owned().unwrap();
        assert!(!exec.spawn_settlement_task("p1".to_string(), permit, false));
        assert!(exec.in_progress.is_empty() && exec.pending_results.is_empty() && exec.task_handles.is_empty());
        assert_eq!(exec.semaphore.available_permits(), 1, "the permit is returned");
    }

    // A signing key that cannot be opened fails the JWT instead of panicking
    #[test]
    fn a_key_that_cannot_be_opened_fails_the_jwt() {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.private_key = crate::secret::SealedPartyKey::corrupt_for_tests();
        let exec = plain_executor(&config).unwrap();
        assert_eq!(exec.create_jwt().unwrap_err().to_string(), "sealed secret is corrupt");
        assert!(config_jwt(&BaseConfig::test_minimal().unwrap()).is_ok());
    }

    #[tokio::test]
    async fn backend_stats_are_awaited_and_default_to_none() {
        let exec = plain_executor(&BaseConfig::test_minimal().unwrap()).unwrap();
        assert!(exec.cache_stats().await.is_none());
        assert!(exec.holdings_histogram("CC").await.is_none());
    }

    /// A registry that lists test_proposal's legs (USDCx, CCY) and Canton Coin.
    fn registry_config() -> BaseConfig {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.dso_party = "dso::1220aa".to_string();
        let listed =
            |id: &str, kind: &str, registry: &str| orderbook_proto::orderbook::Instrument {
                instrument_id: id.to_string(),
                instrument_type: kind.to_string(),
                symbol: id.to_string(),
                registry: Some(registry.to_string()),
                ..Default::default()
            };
        config.populate_instruments_from_rpc(vec![
            listed("USDCx", "fiat", "usdc-reg::1220bb"),
            listed("CCY", "fiat", "ccy-reg::1220cc"),
            listed("CC", "token", "dso::1220aa"),
        ]);
        config
    }

    // AcceptDvp used to carry an empty admin for a leg the registry lacked, which the verifier skips
    #[test]
    fn a_leg_without_a_registry_admin_stops_every_committing_step() {
        let committing = [
            NextAction::Preconfirm,
            NextAction::PayDvpFee,
            NextAction::CreateDvp,
            NextAction::AcceptDvp,
        ];
        let allocation = [NextAction::PayAllocFee, NextAction::Allocate];
        let passive = [
            NextAction::Wait,
            NextAction::MulticallAccept,
            NextAction::None,
        ];
        let config = registry_config();
        let known = test_proposal("p1");
        let mut unlisted = test_proposal("p2");
        unlisted.base_instrument = "UNLISTED".to_string();
        for action in committing.into_iter().chain(allocation).chain(passive) {
            assert_eq!(
                leg_check(&config, &known, action),
                LegCheck::Pass,
                "{action:?}"
            );
        }
        for action in committing {
            let LegCheck::Refuse(reason) = leg_check(&config, &unlisted, action) else {
                panic!("{action:?} was not refused")
            };
            assert!(
                reason.starts_with(UNRESOLVED_INSTRUMENT) && reason.contains("'UNLISTED'"),
                "{reason}"
            );
            let empty = BaseConfig::test_minimal().unwrap();
            assert!(
                matches!(leg_check(&empty, &known, action), LegCheck::Refuse(_)),
                "an empty registry refuses {action:?}"
            );
        }
        for action in allocation {
            let verdict = leg_check(&config, &unlisted, action);
            assert!(
                matches!(&verdict, LegCheck::Warn(r) if r.starts_with(UNRESOLVED_INSTRUMENT)),
                "{action:?}: {verdict:?}"
            );
        }
        for action in passive {
            assert_eq!(
                leg_check(&config, &unlisted, action),
                LegCheck::Pass,
                "{action:?}"
            );
        }
    }

    // The refusal is permanent: one abandon and one error report, never a retry loop
    #[tokio::test]
    async fn an_unresolvable_leg_abandons_the_settlement_at_once() {
        let (mut exec, lm) = committed_executor().await;
        exec.active_settlements
            .get_mut("p1")
            .unwrap()
            .proposal
            .market_id = "USDCx-CCY".to_string();
        let mut unlisted = test_proposal("p1");
        unlisted.base_instrument = "UNLISTED".to_string();
        let LegCheck::Refuse(reason) =
            leg_check(&registry_config(), &unlisted, NextAction::AcceptDvp)
        else {
            panic!("the unlisted leg was not refused")
        };
        let error = format!("AcceptDvp failed: {reason}");
        exec.apply_result(AdvanceResult::Error {
            proposal_id: "p1".to_string(),
            error,
        })
        .await;
        drain_spawned().await;
        assert!(!exec.active_settlements.contains_key("p1"));
        assert!(exec.rejected_proposals.contains("p1"));
        assert!(!exec.failed_settlements.contains_key("p1"));
        assert_eq!(
            lm.available("USDCx").await,
            Decimal::from(5000),
            "the reservation is released"
        );
        let [event] = exec.reported_errors.as_slice() else {
            panic!(
                "expected one error report, got {}",
                exec.reported_errors.len()
            )
        };
        assert_eq!(event.error_type, "VALIDATION_ERROR");
        assert_eq!(event.error_code.as_deref(), Some(UNRESOLVED_INSTRUMENT));
        assert_eq!(event.settlement_proposal_id.as_deref(), Some("p1"));
        assert_eq!(event.market_id.as_deref(), Some("USDCx-CCY"));
        assert_eq!(event.party_id.as_deref(), Some("test-party"));
        assert!(
            event.error_message.contains("'UNLISTED'"),
            "{}",
            event.error_message
        );

        // Any other error keeps the settlement for a retry and reports nothing
        let (mut exec, _lm) = committed_executor().await;
        let error = "AcceptDvp failed: connection reset".to_string();
        exec.apply_result(AdvanceResult::Error {
            proposal_id: "p1".to_string(),
            error,
        })
        .await;
        assert!(exec.active_settlements.contains_key("p1"));
        assert_eq!(
            exec.failed_settlements.get("p1").map(|f| f.retry_count),
            Some(1)
        );
        assert!(exec.reported_errors.is_empty());
    }

    /// Records every backend call; each one fails unless `pays` names the contract id to answer.
    #[derive(Default)]
    struct RecordingBackend {
        calls: std::sync::Mutex<Vec<&'static str>>,
        pays: Option<&'static str>,
    }

    impl RecordingBackend {
        fn paying(contract_id: &'static str) -> Self {
            Self { pays: Some(contract_id), ..Default::default() }
        }

        fn record(&self, call: &'static str) -> Result<StepResult> {
            sync::lock(&self.calls).push(call);
            match self.pays {
                Some(cid) => Ok(StepResult {
                    contract_id: cid.to_string(),
                    update_id: "u1".to_string(),
                    traffic_total: 0,
                    fee_cc: None,
                }),
                None => Err(anyhow::anyhow!("recording backend: {call} is not answered")),
            }
        }

        fn calls(&self) -> Vec<&'static str> {
            sync::lock(&self.calls).clone()
        }
    }

    #[async_trait]
    impl SettlementBackend for RecordingBackend {
        async fn pay_fee(&self, _: &str, _: &str) -> Result<StepResult> {
            self.record("pay_fee")
        }
        async fn propose_dvp(&self, _: &orderbook_proto::orderbook::SettlementProposal) -> Result<StepResult> {
            self.record("propose_dvp")
        }
        async fn accept_dvp(&self, _: &orderbook_proto::orderbook::SettlementProposal, _: &str) -> Result<StepResult> {
            self.record("accept_dvp")
        }
        async fn allocate(&self, _: &orderbook_proto::orderbook::SettlementProposal, _: &str, _: Option<Decimal>) -> Result<StepResult> {
            self.record("allocate")
        }
        async fn sync_contracts(&self, _: &[String]) -> Result<Vec<DiscoveredContract>> {
            Ok(Vec::new())
        }
        fn queue_depth(&self) -> (u64, u64) {
            (0, 0)
        }
    }

    /// Answers a unary call with fixed message bytes; for a status read it
    /// records the `supports_multicall` the request carried.
    struct Fixed {
        reply: Vec<u8>,
        multicall: Option<Arc<std::sync::Mutex<Vec<bool>>>>,
    }

    impl tonic::server::UnaryService<Vec<u8>> for Fixed {
        type Response = Vec<u8>;
        type Future = tonic::codegen::BoxFuture<tonic::Response<Vec<u8>>, tonic::Status>;
        fn call(&mut self, req: tonic::Request<Vec<u8>>) -> Self::Future {
            if let Some(asked) = &self.multicall {
                let request = <orderbook_proto::GetSettlementStatusRequest as prost::Message>::decode(
                    req.get_ref().as_slice(),
                )
                .expect("a GetSettlementStatusRequest");
                sync::lock(asked).push(request.supports_multicall);
            }
            let reply = std::mem::take(&mut self.reply);
            Box::pin(async move { Ok(tonic::Response::new(reply)) })
        }
    }

    /// Answers GetSettlementStatus with the next scripted status (the last one
    /// repeats) and other calls with an empty message; records each request path.
    #[derive(Clone)]
    struct StatusServer {
        statuses: Arc<std::sync::Mutex<VecDeque<Vec<u8>>>>,
        calls: Arc<std::sync::Mutex<Vec<String>>>,
        multicall: Arc<std::sync::Mutex<Vec<bool>>>,
    }

    impl tonic::server::NamedService for StatusServer {
        const NAME: &'static str = "silvana.settlement.v1.SettlementService";
    }

    impl<B> tonic::codegen::Service<tonic::codegen::http::Request<B>> for StatusServer
    where
        B: tonic::codegen::Body + Send + 'static,
        B::Error: Into<tonic::codegen::StdError> + Send + 'static,
    {
        type Response = tonic::codegen::http::Response<tonic::body::Body>;
        type Error = std::convert::Infallible;
        type Future = tonic::codegen::BoxFuture<Self::Response, Self::Error>;

        fn poll_ready(
            &mut self,
            _: &mut std::task::Context<'_>,
        ) -> std::task::Poll<Result<(), Self::Error>> {
            std::task::Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: tonic::codegen::http::Request<B>) -> Self::Future {
            let path = req.uri().path().to_string();
            let status = path.ends_with("/GetSettlementStatus");
            let reply = if status {
                let mut statuses = sync::lock(&self.statuses);
                if statuses.len() > 1 {
                    statuses.pop_front().unwrap_or_default()
                } else {
                    statuses.front().cloned().unwrap_or_default()
                }
            } else {
                Vec::new()
            };
            sync::lock(&self.calls).push(path);
            let multicall = status.then(|| self.multicall.clone());
            Box::pin(async move {
                Ok(tonic::server::Grpc::new(RawCodec)
                    .unary(Fixed { reply, multicall }, req)
                    .await)
            })
        }
    }

    /// Append protobuf varint `v` to `out`.
    fn varint(mut v: u64, out: &mut Vec<u8>) {
        loop {
            let byte = (v & 0x7F) as u8;
            v >>= 7;
            if v == 0 {
                out.push(byte);
                return;
            }
            out.push(byte | 0x80);
        }
    }

    /// GetSettlementStatusResponse field: a side's next action (buyer 24, seller 25).
    fn next(field: u64, action: NextAction) -> Vec<u8> {
        let mut out = Vec::new();
        varint(field << 3, &mut out);
        varint(action as u64, &mut out);
        out
    }

    /// GetSettlementStatusResponse field: a DvpStepStatus with only `status` set.
    fn step(field: u64, status: DvpStepStatusEnum) -> Vec<u8> {
        let mut out = Vec::new();
        varint((field << 3) | 2, &mut out);
        out.extend([0x02, 0x10, status as u8]);
        out
    }

    // Step fields of GetSettlementStatusResponse
    const DVP_FEE_BUYER: u64 = 10;
    const DVP_FEE_SELLER: u64 = 11;
    const ALLOC_FEE_BUYER: u64 = 12;
    const DVP_REQUEST: u64 = 14;
    const DVP_ACCEPT: u64 = 15;
    const ALLOCATION_BUYER: u64 = 16;
    const SELLER_NEXT: u64 = 25;
    const CONFIRMED: DvpStepStatusEnum = DvpStepStatusEnum::DvpStepStatusConfirmed;
    const COMPLETED: DvpStepStatusEnum = DvpStepStatusEnum::DvpStepStatusCompleted;

    /// GetSettlementStatusResponse with only `seller_next_action` (field 25) set.
    fn seller_status(action: NextAction) -> Vec<u8> {
        next(SELLER_NEXT, action)
    }

    /// A registry config in LP mode.
    fn lp_config() -> BaseConfig {
        let mut config = registry_config();
        config.liquidity_provider = Some(crate::config::LiquidityProviderConfig {
            name: "lp".to_string(),
            max_concurrent_rfqs: 1,
            default_quote_valid_secs: 30,
            min_notional_usd: 0.0,
            rfq_v2: None,
        });
        config
    }

    /// What one advance did: its result, the backend and server calls, the reservation,
    /// and the `supports_multicall` of each status read.
    struct Advanced {
        result: AdvanceResult,
        backend: Vec<&'static str>,
        server: Vec<String>,
        reserved: bool,
        multicall: Vec<bool>,
    }

    /// Advance the seller's `state` once against a server whose status names `action`.
    async fn advance_with(action: NextAction, state: SettlementState) -> Advanced {
        advance_against(
            vec![seller_status(action)],
            registry_config(),
            RecordingBackend::default(),
            state,
            false,
        )
        .await
    }

    /// Advance `state` against scripted statuses: once, or through `step_until_done`
    /// as the executor runs it when `until_done` is set.
    async fn advance_against(
        statuses: Vec<Vec<u8>>,
        config: BaseConfig,
        backend: RecordingBackend,
        state: SettlementState,
        until_done: bool,
    ) -> Advanced {
        let tracker = Arc::new(Mutex::new(OrderTracker::new(
            0,
            crate::secret::Secret::seal(&mut [0u8; 32]).unwrap(),
        )));
        tracker
            .lock()
            .await
            .record_settlement_order(&state.proposal.proposal_id, 0, Decimal::ONE);
        advance_tracked(statuses, config, backend, state, until_done, tracker).await
    }

    /// [`advance_against`] with the adoption records of `tracker`.
    async fn advance_tracked(
        statuses: Vec<Vec<u8>>,
        mut config: BaseConfig,
        backend: RecordingBackend,
        state: SettlementState,
        until_done: bool,
        tracker: Arc<Mutex<OrderTracker>>,
    ) -> Advanced {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        config.orderbook_grpc_url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let multicall = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = StatusServer {
            statuses: Arc::new(std::sync::Mutex::new(statuses.into())),
            calls: calls.clone(),
            multicall: multicall.clone(),
        };
        let serve = tonic::transport::Server::builder()
            .add_service(server)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener));
        let serving = try_spawn("status server", serve).expect("a test runtime");
        let backend = Arc::new(backend);
        let lm = ready_lm().await;
        // The buyer side reserves the quote leg
        lm.update_token_balance("CCY", Decimal::from(5000)).await;
        let pid = state.proposal.proposal_id.clone();
        let log = Arc::new(Mutex::new(Vec::new()));
        let advance = |s: SettlementState, shutting_down: bool| {
            advance_single(
                pid.clone(),
                s,
                config.clone(),
                backend.clone(),
                tracker.clone(),
                Some(lm.clone()),
                shutting_down,
                log.clone(),
            )
        };
        let result = if until_done {
            let shutdown = Shutdown::new();
            let steps = step_until_done(&pid, state, &shutdown, advance);
            tokio::time::timeout(Duration::from_secs(30), steps)
                .await
                .expect("the steps are bounded")
                .0
        } else {
            tokio::time::timeout(Duration::from_secs(30), advance(state, false))
                .await
                .expect("the advance is bounded")
        };
        serving.abort();
        let server = sync::lock(&calls).clone();
        let reserved = lm.has_commitment(&pid).await;
        let multicall = sync::lock(&multicall).clone();
        Advanced {
            result,
            backend: backend.calls(),
            server,
            reserved,
            multicall,
        }
    }

    /// A seller state for test_proposal("p1") with an unresolvable quote leg.
    fn unlisted_quote_state() -> SettlementState {
        let mut proposal = test_proposal("p1");
        proposal.quote_instrument = "UNLISTED".to_string();
        let mut state = SettlementState::new(proposal, false);
        state.dvp_proposal_cid = Some("00proposal".to_string());
        state.dvp_cid = Some("00dvp".to_string());
        state
    }

    // Without the check these steps reserved and reached the backend or the server first
    #[tokio::test]
    async fn the_leg_check_runs_before_any_reservation_backend_or_step_call() {
        for action in [
            NextAction::Preconfirm,
            NextAction::PayDvpFee,
            NextAction::CreateDvp,
            NextAction::AcceptDvp,
        ] {
            let run = advance_with(action, unlisted_quote_state()).await;
            let AdvanceResult::Error { error, .. } = run.result else {
                panic!("{action:?} was not refused")
            };
            assert!(
                error.starts_with(UNRESOLVED_INSTRUMENT) && error.contains("'UNLISTED'"),
                "{action:?}: {error}"
            );
            assert!(run.backend.is_empty(), "{action:?}: {:?}", run.backend);
            assert!(!run.reserved, "{action:?} reserved");
            assert_eq!(
                run.server,
                ["/silvana.settlement.v1.SettlementService/GetSettlementStatus"],
                "{action:?}"
            );
        }
    }

    // The accept fixed the DVP terms, so the allocation steps go ahead with a warning
    #[tokio::test]
    async fn the_allocation_steps_go_ahead_with_a_warning() {
        let logs = crate::test_logs::LogBuf::default();
        let _guard = logs.capture(tracing::Level::WARN);
        // The fee is attempted; this backend refuses it, so the step backs off
        let run = advance_with(NextAction::PayAllocFee, unlisted_quote_state()).await;
        let AdvanceResult::Error { error, .. } = &run.result else {
            panic!("a refused fee debit is an error")
        };
        assert!(error.starts_with("Allocation processing fee debit failed"), "{error}");
        assert_eq!(run.backend, ["pay_fee"]);
        assert!(run.reserved);
        // No counterparty witnesses yet: Allocate waits instead of being refused
        let run = advance_with(NextAction::Allocate, unlisted_quote_state()).await;
        assert!(matches!(run.result, AdvanceResult::Wait { .. }));
        assert!(run.reserved);
        assert_eq!(
            logs.count("goes ahead on the accepted DVP terms: unresolved-instrument"),
            2
        );
    }

    /// A listed state for test_proposal("p1") with the DvpProposal id known.
    fn listed_state(is_buyer: bool) -> SettlementState {
        let mut state = SettlementState::new(test_proposal("p1"), is_buyer);
        state.dvp_proposal_cid = Some("00proposal".to_string());
        state
    }

    /// A status naming this side's next action, plus the counterparty's two fees confirmed.
    fn side_status(is_buyer: bool, action: NextAction, counterparty_fees: bool) -> Vec<u8> {
        let mut out = next(if is_buyer { 24 } else { SELLER_NEXT }, action);
        if counterparty_fees {
            let (dvp_fee, alloc_fee) = if is_buyer { (11, 13) } else { (DVP_FEE_BUYER, ALLOC_FEE_BUYER) };
            out.extend(step(dvp_fee, CONFIRMED));
            out.extend(step(alloc_fee, CONFIRMED));
        }
        out
    }

    fn rows(run: &Advanced) -> usize {
        run.server.iter().filter(|p| p.ends_with("/RecordSettlementEvent")).count()
    }

    fn step_status(status: DvpStepStatusEnum) -> Option<orderbook_proto::DvpStepStatus> {
        Some(orderbook_proto::DvpStepStatus { status: status as i32, ..Default::default() })
    }

    #[test]
    fn only_rfq_proposals_ask_for_a_multicall_accept() {
        let mut proposal = test_proposal("p1");
        for (origin, multicall) in [("rfq", true), ("orderbook", false), ("", false)] {
            proposal.origin = origin.to_string();
            assert_eq!(multicall_capable(&proposal), multicall, "{origin:?}");
        }
    }

    // Every status read used to ask for a multicall accept, which this executor never runs
    #[tokio::test]
    async fn the_status_read_carries_the_multicall_flag_of_the_origin() {
        for (origin, multicall) in [("orderbook", false), ("", false), ("rfq", true)] {
            let mut state = listed_state(false);
            state.proposal.origin = origin.to_string();
            let run = advance_with(NextAction::Wait, state).await;
            assert_eq!(run.multicall, [multicall], "{origin:?}");
        }
    }

    #[test]
    fn fees_wait_for_the_dvp_only_while_the_request_is_pending() {
        let pending = DvpStepStatusEnum::DvpStepStatusPending;
        let with_request = |s: DvpStepStatusEnum| GetSettlementStatusResponse {
            dvp_request: step_status(s),
            ..Default::default()
        };
        let accepted = GetSettlementStatusResponse {
            dvp_request: step_status(pending),
            dvp_accept: step_status(COMPLETED),
            ..Default::default()
        };
        for action in [NextAction::PayDvpFee, NextAction::PayAllocFee] {
            assert!(fee_waits_for_dvp(action, &with_request(pending)), "{action:?}");
            assert!(!fee_waits_for_dvp(action, &with_request(COMPLETED)), "{action:?}");
            assert!(!fee_waits_for_dvp(action, &with_request(CONFIRMED)), "{action:?}");
            assert!(!fee_waits_for_dvp(action, &accepted), "{action:?}");
            // A status without the request step keeps the old behaviour
            assert!(!fee_waits_for_dvp(action, &GetSettlementStatusResponse::default()), "{action:?}");
        }
        for action in [NextAction::CreateDvp, NextAction::AcceptDvp, NextAction::Allocate] {
            assert!(!fee_waits_for_dvp(action, &with_request(pending)), "{action:?}");
        }
    }

    #[test]
    fn an_lp_waits_for_the_counterparty_allocation_and_a_trader_only_for_its_fees() {
        let fees = GetSettlementStatusResponse {
            dvp_processing_fee_buyer: step_status(CONFIRMED),
            allocation_processing_fee_buyer: step_status(CONFIRMED),
            ..Default::default()
        };
        // The seller checks the buyer's steps
        assert_eq!(allocate_wait(false, false, &fees), None, "a trader allocates on confirmed fees");
        assert_eq!(allocate_wait(true, false, &fees), Some((4, 4, 0)), "an LP also waits for the allocation");
        let allocated = GetSettlementStatusResponse {
            allocation_buyer: step_status(CONFIRMED),
            ..fees.clone()
        };
        assert_eq!(allocate_wait(true, false, &allocated), None);
        let submitted = GetSettlementStatusResponse {
            dvp_processing_fee_buyer: step_status(DvpStepStatusEnum::DvpStepStatusSubmitted),
            allocation_processing_fee_buyer: step_status(CONFIRMED),
            ..Default::default()
        };
        assert_eq!(allocate_wait(false, false, &submitted), Some((2, 4, 0)));
        assert_eq!(allocate_wait(true, false, &submitted), Some((2, 4, 0)));
        // The buyer checks the seller's steps, not its own
        assert_eq!(allocate_wait(false, true, &fees), Some((0, 0, 0)));
    }

    // A refused debit used to count as paid and re-run every second for hours
    #[tokio::test]
    async fn a_failed_fee_debit_backs_off_instead_of_spinning() {
        let status = side_status(false, NextAction::PayDvpFee, false);
        let run = advance_against(vec![status], registry_config(), RecordingBackend::default(), listed_state(false), true)
            .await;
        let AdvanceResult::Error { error, .. } = &run.result else {
            panic!("a refused debit is an error")
        };
        assert!(error.starts_with("DVP processing fee debit failed"), "{error}");
        assert_eq!(run.backend, ["pay_fee"], "one attempt, then the error backoff");
        assert_eq!(rows(&run), 0, "no submitted row: {:?}", run.server);
    }

    #[tokio::test]
    async fn a_paid_fee_writes_one_submitted_row() {
        let status = side_status(false, NextAction::PayDvpFee, false);
        let run = advance_against(vec![status], registry_config(), RecordingBackend::paying(""), listed_state(false), false)
            .await;
        assert!(matches!(run.result, AdvanceResult::StepCompleted { stage: SettlementStage::DvpFeePaid, .. }));
        assert_eq!(run.backend, ["pay_fee"]);
        assert_eq!(rows(&run), 1, "{:?}", run.server);
    }

    // A Submitted row whose debit never landed is paid now, with no second row
    #[tokio::test]
    async fn a_retry_writes_no_second_row() {
        let mut status = side_status(false, NextAction::PayDvpFee, false);
        status.extend(step(DVP_FEE_SELLER, DvpStepStatusEnum::DvpStepStatusSubmitted));
        let run = advance_against(vec![status], registry_config(), RecordingBackend::paying(""), listed_state(false), false)
            .await;
        assert!(matches!(run.result, AdvanceResult::StepCompleted { .. }));
        assert_eq!(run.backend, ["pay_fee"]);
        assert_eq!(rows(&run), 0, "{:?}", run.server);
    }

    // A zero fee keeps the record-only path; a repeat prompt waits instead of re-running
    #[tokio::test]
    async fn a_zero_fee_is_recorded_without_a_debit() {
        let mut state = listed_state(false);
        state.proposal.dvp_processing_fee_seller = "0.0000000000".to_string();
        let status = side_status(false, NextAction::PayDvpFee, false);
        let run = advance_against(vec![status.clone()], registry_config(), RecordingBackend::default(), state.clone(), false)
            .await;
        assert!(matches!(run.result, AdvanceResult::StepCompleted { stage: SettlementStage::DvpFeePaid, .. }));
        assert!(run.backend.is_empty(), "{:?}", run.backend);
        assert_eq!(rows(&run), 1, "{:?}", run.server);
        let repeat = [status, step(DVP_FEE_SELLER, DvpStepStatusEnum::DvpStepStatusSubmitted)].concat();
        let run = advance_against(vec![repeat], registry_config(), RecordingBackend::default(), state, false).await;
        assert!(matches!(run.result, AdvanceResult::Wait { .. }));
        assert!(run.backend.is_empty(), "{:?}", run.backend);
    }

    // Paying before the DVP existed cost both fees whenever the proposer never created it
    #[tokio::test]
    async fn fee_steps_wait_until_the_dvp_exists() {
        let pending = [
            side_status(false, NextAction::PayDvpFee, false),
            step(DVP_REQUEST, DvpStepStatusEnum::DvpStepStatusPending),
        ]
        .concat();
        let run = advance_against(vec![pending], registry_config(), RecordingBackend::paying(""), listed_state(false), false)
            .await;
        assert!(matches!(run.result, AdvanceResult::Wait { .. }));
        assert!(run.backend.is_empty(), "{:?}", run.backend);
        assert!(!run.reserved, "nothing is reserved before the DVP exists");
        let created = [side_status(false, NextAction::PayDvpFee, false), step(DVP_REQUEST, COMPLETED)].concat();
        let run = advance_against(vec![created], registry_config(), RecordingBackend::paying(""), listed_state(false), false)
            .await;
        assert!(matches!(run.result, AdvanceResult::StepCompleted { .. }));
        assert_eq!(run.backend, ["pay_fee"]);
    }

    #[tokio::test]
    async fn a_multicall_accept_waits_without_reserving() {
        let logs = crate::test_logs::LogBuf::default();
        let _guard = logs.capture(tracing::Level::WARN);
        let run = advance_with(NextAction::MulticallAccept, listed_state(false)).await;
        assert!(matches!(run.result, AdvanceResult::Wait { .. }));
        assert!(run.backend.is_empty(), "{:?}", run.backend);
        assert!(!run.reserved);
        assert_eq!(logs.count("multicall accept"), 1);
    }

    #[tokio::test]
    async fn an_unreported_dvp_id_is_left_to_the_sync() {
        for (cid, expected) in [("", None), ("00dvp", Some("00dvp"))] {
            let status = side_status(false, NextAction::AcceptDvp, false);
            let run = advance_against(vec![status], registry_config(), RecordingBackend::paying(cid), listed_state(false), false)
                .await;
            let AdvanceResult::StepCompleted { dvp_cid, .. } = &run.result else {
                panic!("the accept did not complete")
            };
            assert_eq!(dvp_cid.as_deref(), expected, "{cid:?}");
        }
    }

    // A trader acceptor used to sit at MulticallAccept until the deadline; stepped,
    // it accepts, pays both fees and reaches its allocation in one task
    #[tokio::test]
    async fn a_trader_acceptor_accepts_pays_and_allocates_in_one_task() {
        for is_buyer in [false, true] {
            let accepted = step(DVP_ACCEPT, COMPLETED);
            let statuses = vec![
                side_status(is_buyer, NextAction::AcceptDvp, false),
                [side_status(is_buyer, NextAction::PayDvpFee, false), accepted.clone()].concat(),
                [side_status(is_buyer, NextAction::PayAllocFee, false), accepted.clone()].concat(),
                [side_status(is_buyer, NextAction::Allocate, true), accepted].concat(),
            ];
            let run = advance_against(
                statuses,
                registry_config(),
                RecordingBackend::paying("00dvp"),
                listed_state(is_buyer),
                true,
            )
            .await;
            let AdvanceResult::NeedsAllocate { dvp_cid, is_buyer: side, .. } = &run.result else {
                panic!("the acceptor (buyer={is_buyer}) did not reach its allocation")
            };
            assert_eq!(dvp_cid, "00dvp");
            assert_eq!(*side, is_buyer);
            assert_eq!(run.backend, ["accept_dvp", "pay_fee", "pay_fee"], "buyer={is_buyer}");
            assert_eq!(rows(&run), 3, "accept plus one row per fee: {:?}", run.server);
        }
    }

    #[tokio::test]
    async fn an_lp_still_allocates_last() {
        let fees = side_status(false, NextAction::Allocate, true);
        let mut state = listed_state(false);
        state.dvp_cid = Some("00dvp".to_string());
        let run = advance_against(vec![fees.clone()], lp_config(), RecordingBackend::default(), state.clone(), false)
            .await;
        assert!(matches!(run.result, AdvanceResult::Wait { .. }), "the LP waits for the buyer's allocation");
        let allocated = [fees, step(ALLOCATION_BUYER, CONFIRMED)].concat();
        let run = advance_against(vec![allocated], lp_config(), RecordingBackend::default(), state, false).await;
        assert!(matches!(run.result, AdvanceResult::NeedsAllocate { .. }));
    }

    /// Our purchase p1 of 1 USDCx for 2 CCY.
    fn our_purchase() -> SettlementProposal {
        let mut p = test_proposal("p1");
        p.buyer = "test-party".to_string();
        p.seller = "cp-x".to_string();
        p.base_quantity = "1".to_string();
        p.quote_quantity = "2".to_string();
        p
    }

    fn empty_tracker() -> Arc<Mutex<OrderTracker>> {
        Arc::new(Mutex::new(OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap())))
    }

    /// The adoption records after adopting `proposal` on the no-reject path.
    async fn adopted(proposal: SettlementProposal) -> Arc<Mutex<OrderTracker>> {
        let tracker = empty_tracker();
        let mut exec = SettlementExecutor::new(&registry_config(), tracker.clone(), MockBackend).unwrap();
        exec.set_no_reject(true);
        exec.handle_settlement_update(created_update(proposal)).await.unwrap();
        tracker
    }

    /// Restores the saved adoption records of `saved` into a new tracker, as after a
    /// restart, and streams `resent` to a new executor; returns it and the kept settlement.
    async fn restore(
        saved: &Arc<Mutex<OrderTracker>>,
        resent: SettlementProposal,
    ) -> (Arc<Mutex<OrderTracker>>, Option<SettlementState>) {
        let (_, orders, entries) = saved.lock().await.export_state();
        let entries = serde_json::from_str(&serde_json::to_string(&entries).unwrap()).unwrap();
        let tracker = empty_tracker();
        tracker.lock().await.import_state(orders, entries);
        let id = resent.proposal_id.clone();
        let mut exec = SettlementExecutor::new(&registry_config(), tracker.clone(), MockBackend).unwrap();
        exec.handle_settlement_update(created_update(resent)).await.unwrap();
        let state = exec.active_settlements.get(&id).cloned();
        (tracker, state)
    }

    /// One advance of the buyer's restored settlement against `status`.
    async fn advance_restored(
        tracker: &Arc<Mutex<OrderTracker>>,
        state: &Option<SettlementState>,
        status: Vec<u8>,
    ) -> Advanced {
        let mut state = state.clone().expect("the restored settlement is kept");
        state.dvp_proposal_cid = Some("00proposal".to_string());
        state.dvp_cid = Some("00dvp".to_string());
        let backend = RecordingBackend::paying("00dvp");
        advance_tracked(vec![status], registry_config(), backend, state, false, tracker.clone()).await
    }

    fn restored_statuses() -> [Vec<u8>; 2] {
        [
            side_status(true, NextAction::AcceptDvp, false),
            [side_status(true, NextAction::Allocate, true), step(DVP_ACCEPT, COMPLETED)].concat(),
        ]
    }

    #[tokio::test]
    async fn a_restored_proposal_with_its_adopted_terms_goes_ahead() {
        let mut reformatted = our_purchase();
        reformatted.quote_quantity = "2.0".to_string();
        for resent in [our_purchase(), reformatted] {
            let (tracker, state) = restore(&adopted(our_purchase()).await, resent.clone()).await;
            let [accept, allocate] = restored_statuses();
            let run = advance_restored(&tracker, &state, accept).await;
            assert!(matches!(run.result, AdvanceResult::StepCompleted { .. }), "{resent:?}");
            assert_eq!(run.backend, ["accept_dvp"]);
            let run = advance_restored(&tracker, &state, allocate).await;
            assert!(matches!(run.result, AdvanceResult::NeedsAllocate { .. }), "{resent:?}");
        }
    }

    // After a restart, a re-sent proposal with other terms is never signed for
    #[tokio::test]
    async fn a_restored_proposal_with_changed_terms_is_neither_accepted_nor_allocated() {
        let logs = crate::test_logs::LogBuf::default();
        let _guard = logs.capture(tracing::Level::WARN);
        let mut changed = our_purchase();
        changed.quote_quantity = "3".to_string();
        let (tracker, state) = restore(&adopted(our_purchase()).await, changed.clone()).await;
        // A second restart keeps the terms adopted first
        let (again, state_again) = restore(&tracker, changed).await;
        for (tracker, state) in [(tracker, state), (again, state_again)] {
            for status in restored_statuses() {
                let run = advance_restored(&tracker, &state, status).await;
                assert!(
                    matches!(&run.result, AdvanceResult::Error { error, .. } if error.contains("quote_quantity")),
                    "the changed terms went ahead"
                );
                assert!(run.backend.is_empty(), "{:?}", run.backend);
                assert!(!run.reserved);
            }
        }
        assert_eq!(logs.count("differs from its adopted terms (quote_quantity)"), 2);
    }

    // An older state file has no terms: the first restore records the re-sent ones
    #[tokio::test]
    async fn a_restore_from_an_older_state_file_records_the_terms() {
        let legacy = empty_tracker();
        let entries = serde_json::from_str(r#"[{"proposal_id":"p1","order_id":0,"quantity":"1","reserved":false}]"#);
        legacy.lock().await.import_state(Vec::new(), entries.unwrap());
        let (tracker, state) = restore(&legacy, our_purchase()).await;
        let run = advance_restored(&tracker, &state, side_status(true, NextAction::AcceptDvp, false)).await;
        assert_eq!(run.backend, ["accept_dvp"]);

        let mut changed = our_purchase();
        changed.base_quantity = "1.5".to_string();
        let (tracker, state) = restore(&tracker, changed).await;
        let run = advance_restored(&tracker, &state, side_status(true, NextAction::AcceptDvp, false)).await;
        assert!(matches!(&run.result, AdvanceResult::Error { error, .. } if error.contains("base_quantity")));
        assert!(run.backend.is_empty(), "{:?}", run.backend);
    }

    #[tokio::test]
    async fn a_long_wait_is_reported_once_at_info() {
        let logs = crate::test_logs::LogBuf::default();
        let _guard = logs.capture(tracing::Level::INFO);
        let (mut exec, _lm) = committed_executor().await;
        for _ in 0..7 {
            exec.apply_result(AdvanceResult::Wait { proposal_id: "p1".to_string() }).await;
        }
        assert_eq!(logs.count("Still waiting on the counterparty"), 1);
    }

    /// The path of the preconfirmation a reject sends.
    const PRECONFIRMATION: &str = "/silvana.settlement.v1.SettlementService/SubmitPreconfirmation";

    /// An executor whose server records the path of each call made to it.
    async fn executor_recording(
        mut config: BaseConfig,
    ) -> (
        SettlementExecutor<MockBackend>,
        Arc<std::sync::Mutex<Vec<String>>>,
        tokio::task::JoinHandle<Result<(), tonic::transport::Error>>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        config.orderbook_grpc_url = format!("http://{}", listener.local_addr().unwrap());
        let calls = Arc::new(std::sync::Mutex::new(Vec::new()));
        let server = StatusServer {
            statuses: Arc::new(std::sync::Mutex::new(VecDeque::new())),
            calls: calls.clone(),
            multicall: Arc::new(std::sync::Mutex::new(Vec::new())),
        };
        let serve = tonic::transport::Server::builder()
            .add_service(server)
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener));
        let serving = try_spawn("status server", serve).expect("a test runtime");
        let exec = SettlementExecutor::new(&config, empty_tracker(), MockBackend).unwrap();
        (exec, calls, serving)
    }

    /// An RFQ proposal where `buyer` buys from `seller`; `proposer` creates its DvpProposal.
    fn rfq_proposal(pid: &str, buyer: &str, seller: &str, proposer: Option<&str>) -> SettlementProposal {
        let mut p = test_proposal(pid);
        p.origin = "rfq".to_string();
        p.buyer = buyer.to_string();
        p.seller = seller.to_string();
        p.dvp_proposer_party = proposer.map(str::to_string);
        p
    }

    // A reject here ended the RFQ trade another client of this party runs as taker
    #[tokio::test]
    async fn an_untracked_rfq_proposal_as_taker_is_ignored_not_rejected() {
        let lp = "lp::1220aa";
        for setup in ["plain", "rfq_v2_only", "shutting down"] {
            let mut config = BaseConfig::test_minimal().unwrap();
            config.rfq_v2_only = setup == "rfq_v2_only";
            let me = config.party_id.clone();
            let (mut exec, calls, serving) = executor_recording(config).await;
            if setup == "shutting down" {
                exec.set_shutting_down();
            }
            // Taker selling, taker buying, and an unset proposer (the buyer proposes)
            for p in [
                rfq_proposal("p1", lp, &me, Some(lp)),
                rfq_proposal("p2", &me, lp, Some(lp)),
                rfq_proposal("p3", lp, &me, None),
            ] {
                let pid = p.proposal_id.clone();
                for _ in 0..2 {
                    exec.handle_settlement_update(created_update(p.clone())).await.unwrap();
                }
                assert!(!exec.active_settlements.contains_key(&pid), "{setup}: {pid} adopted");
                assert!(!exec.tracker.lock().await.has_settlement_order(&pid), "{setup}: {pid} recorded");
                assert!(exec.rejected_proposals.contains(&pid), "{setup}: {pid} is not remembered");
            }
            serving.abort();
            let calls = sync::lock(&calls).clone();
            assert!(calls.is_empty(), "{setup}: {calls:?}");
        }
    }

    #[tokio::test]
    async fn an_rfq_proposal_this_party_makes_without_its_quote_is_rejected() {
        let config = BaseConfig::test_minimal().unwrap();
        let me = config.party_id.clone();
        let taker = "taker::1220bb";
        let (mut exec, calls, serving) = executor_recording(config).await;
        // This party proposes as the seller, and as the buyer when the proposer is unset
        for p in [rfq_proposal("p1", taker, &me, Some(&me)), rfq_proposal("p2", &me, taker, None)] {
            exec.handle_settlement_update(created_update(p)).await.unwrap();
        }
        serving.abort();
        let calls = sync::lock(&calls).clone();
        assert_eq!(calls, [PRECONFIRMATION, PRECONFIRMATION]);
        assert!(exec.rejected_proposals.contains("p1") && exec.rejected_proposals.contains("p2"));
        assert!(exec.active_settlements.is_empty());
    }

    #[tokio::test]
    async fn an_rfq_proposal_as_taker_this_agent_tracks_is_still_adopted() {
        let config = BaseConfig::test_minimal().unwrap();
        let me = config.party_id.clone();
        let lp = "lp::1220aa";
        let (mut exec, calls, serving) = executor_recording(config).await;
        let accepted = rfq_proposal("p1", &me, lp, Some(lp));
        let trade = AcceptedRfqTrade {
            proposal_id: "p1".to_string(),
            market_id: accepted.market_id.clone(),
            price: accepted.settlement_price.clone(),
            base_quantity: accepted.base_quantity.clone(),
            quote_quantity: accepted.quote_quantity.clone(),
        };
        exec.set_accepted_rfq_trades(Arc::new(Mutex::new(HashMap::from([("p1".to_string(), trade)]))));
        // Adopted before a restart
        let restored = rfq_proposal("p2", lp, &me, Some(lp));
        exec.tracker.lock().await.record_settlement_order("p2", 0, Decimal::ONE);
        for p in [accepted, restored] {
            exec.handle_settlement_update(created_update(p)).await.unwrap();
        }
        serving.abort();
        let calls = sync::lock(&calls).clone();
        assert!(calls.is_empty(), "{calls:?}");
        assert!(exec.active_settlements.contains_key("p1") && exec.active_settlements.contains_key("p2"));
    }

    #[tokio::test]
    async fn an_rfq_proposal_this_party_quoted_and_proposes_is_adopted() {
        let config = BaseConfig::test_minimal().unwrap();
        let me = config.party_id.clone();
        let taker = "taker::1220bb";
        let (mut exec, calls, serving) = executor_recording(config).await;
        // This party quoted both trades and proposes them, as the seller and as the buyer
        let trades = [rfq_proposal("p1", taker, &me, Some(&me)), rfq_proposal("p2", &me, taker, Some(&me))];
        let quotes = trades.iter().map(|p| QuotedTrade {
            market_id: p.market_id.clone(),
            price: p.settlement_price.clone(),
            base_quantity: p.base_quantity.clone(),
            quote_quantity: p.quote_quantity.clone(),
            expires_at: None,
        });
        exec.set_quoted_rfq_trades(Arc::new(Mutex::new(quotes.collect())));
        for p in trades {
            exec.handle_settlement_update(created_update(p)).await.unwrap();
        }
        serving.abort();
        let calls = sync::lock(&calls).clone();
        assert!(calls.is_empty(), "{calls:?}");
        assert!(exec.active_settlements.contains_key("p1") && exec.active_settlements.contains_key("p2"));
        assert!(exec.rejected_proposals.is_empty());
    }

    // An action this build does not know used to end the settlement as failed
    #[tokio::test]
    async fn an_unknown_next_action_waits() {
        let mut unknown = Vec::new();
        varint(SELLER_NEXT << 3, &mut unknown);
        varint(99, &mut unknown);
        let state = SettlementState::new(test_proposal("p1"), false);
        let run = advance_against(vec![unknown], registry_config(), RecordingBackend::default(), state, false).await;
        assert!(matches!(run.result, AdvanceResult::Wait { .. }), "the unknown action did not wait");
        assert!(run.backend.is_empty(), "{:?}", run.backend);
        assert!(!run.reserved);
    }

    // ---- reconcile of settlements nothing else attends ----

    /// A tracker restored from saved JSON: bid order 7 (100 at 2 in M-1) with a
    /// reserved settlement of 4 on it for each of `ids`.
    async fn restored_tracker(ids: &[&str]) -> Arc<Mutex<OrderTracker>> {
        use orderbook_proto::orderbook::OrderType;
        let mut saved = OrderTracker::new(0, crate::secret::Secret::seal(&mut [0u8; 32]).unwrap());
        saved.track_order(7, "M-1", OrderType::Bid as i32, "2", "100", 7, "sig", b"d");
        for id in ids {
            saved.record_settlement_order(id, 7, Decimal::from(4));
            saved.try_reserve_pending(id).unwrap();
        }
        let (_, orders, entries) = saved.export_state();
        let orders = serde_json::from_str(&serde_json::to_string(&orders).unwrap()).unwrap();
        let entries = serde_json::from_str(&serde_json::to_string(&entries).unwrap()).unwrap();
        let tracker = empty_tracker();
        tracker.lock().await.import_state(orders, entries);
        tracker
    }

    fn reconcile_executor(tracker: &Arc<Mutex<OrderTracker>>) -> SettlementExecutor<MockBackend> {
        SettlementExecutor::new(&BaseConfig::test_minimal().unwrap(), tracker.clone(), MockBackend).unwrap()
    }

    /// The server's copy of our purchase `id` in M-1 with `status`.
    fn served(id: &str, status: SettlementStatus) -> SettlementProposal {
        let mut p = test_proposal(id);
        p.market_id = "M-1".to_string();
        p.buyer = "test-party".to_string();
        p.seller = "cp-x".to_string();
        p.status = status as i32;
        p
    }

    fn answering(status: SettlementStatus) -> impl Fn(String) -> std::future::Ready<Result<Option<SettlementProposal>>> {
        move |id| std::future::ready(Ok(Some(served(&id, status))))
    }

    fn terminal_update(id: &str, event: EventType) -> SettlementUpdate {
        SettlementUpdate { event_type: event as i32, proposal: Some(test_proposal(id)), ..Default::default() }
    }

    /// The tracker's saved records and its fills, without the fill instants.
    async fn tracker_view(tracker: &Arc<Mutex<OrderTracker>>) -> (serde_json::Value, Vec<String>) {
        let t = tracker.lock().await;
        let saved = serde_json::to_value(t.export_state()).unwrap();
        let fills = t.fills_after(0).into_iter().map(|f| {
            format!("{} {} {} {} {} {} {}", f.seq, f.order_id, f.market_id, f.side, f.price, f.quantity, f.proposal_id)
        });
        (saved, fills.collect())
    }

    fn report(read: usize, cleared: usize, open: usize, unknown: usize, errors: usize) -> ReconcileReport {
        ReconcileReport { read, cleared, open, unknown, errors }
    }

    #[test]
    fn final_status_reads_the_server_status() {
        let mut p = test_proposal("p1");
        for (status, expected) in [
            (SettlementStatus::Unspecified, None),
            (SettlementStatus::Pending, None),
            (SettlementStatus::Settled, Some(FinalStatus::Settled)),
            (SettlementStatus::Failed, Some(FinalStatus::Failed)),
            (SettlementStatus::Cancelled, Some(FinalStatus::Cancelled)),
        ] {
            p.status = status as i32;
            assert_eq!(FinalStatus::of(&p), expected, "{status:?}");
        }
        p.status = 99;
        assert_eq!(FinalStatus::of(&p), None);
        p.status = SettlementStatus::Pending as i32;
        p.settled_at = Some(prost_types::Timestamp::default());
        assert_eq!(FinalStatus::of(&p), Some(FinalStatus::Settled));
        let labels = [FinalStatus::Settled, FinalStatus::Failed, FinalStatus::Cancelled].map(FinalStatus::label);
        assert_eq!(labels, ["settled", "failed", "cancelled"]);
    }

    #[tokio::test]
    async fn reconcile_clears_a_restored_settlement_the_server_settled() {
        let tracker = restored_tracker(&["p1"]).await;
        assert_eq!(tracker.lock().await.market_activity("M-1").open_settlements, 1);
        let mut exec = reconcile_executor(&tracker);
        let done = exec.reconcile_unattended(answering(SettlementStatus::Settled), STARTUP_RECONCILE).await;
        assert_eq!(done, report(1, 1, 0, 0, 0));
        {
            let t = tracker.lock().await;
            assert!(!t.has_settlement_order("p1"));
            let a = t.market_activity("M-1");
            assert_eq!((a.open_settlements, a.pending_bid_base, a.pending_bid_quote), (0, 0.0, 0.0));
            let (_, orders, _) = t.export_state();
            assert_eq!((orders[0].settled_quantity.as_str(), orders[0].pending_quantity.as_str()), ("4", "0"));
        }
        assert!(exec.completed_proposals().contains("p1") && !exec.rejected_proposals().contains("p1"));

        // The same record cleared by a stream Settled event
        let twin = restored_tracker(&["p1"]).await;
        let mut twin_exec = reconcile_executor(&twin);
        twin_exec.handle_settlement_update(terminal_update("p1", EventType::Settled)).await.unwrap();
        let view = tracker_view(&tracker).await;
        assert_eq!(view.1.len(), 1);
        assert_eq!(view, tracker_view(&twin).await);
        assert_eq!(exec.completed_proposals(), twin_exec.completed_proposals());
    }

    #[tokio::test]
    async fn reconcile_applies_failed_and_cancelled_like_the_stream() {
        for (status, event) in [
            (SettlementStatus::Failed, EventType::Failed),
            (SettlementStatus::Cancelled, EventType::Cancelled),
        ] {
            let lm = ready_lm().await;
            let fee = lm.estimate_fee_cc(Decimal::ONE).await;
            lm.try_commit("p1", "USDCx", Decimal::from(10), fee).await.unwrap();
            let tracker = restored_tracker(&["p1"]).await;
            let mut exec = reconcile_executor(&tracker);
            exec.set_liquidity_manager(lm.clone());
            let done = exec.reconcile_unattended(answering(status), STARTUP_RECONCILE).await;
            drain_spawned().await;
            assert_eq!(done, report(1, 1, 0, 0, 0), "{status:?}");
            assert!(!lm.has_commitment("p1").await, "{status:?}");
            {
                let t = tracker.lock().await;
                assert!(!t.has_settlement_order("p1"));
                assert!(t.fills_after(0).is_empty(), "{status:?}");
                let (_, orders, _) = t.export_state();
                assert_eq!((orders[0].settled_quantity.as_str(), orders[0].pending_quantity.as_str()), ("0", "0"));
            }
            assert!(exec.rejected_proposals().contains("p1") && !exec.completed_proposals().contains("p1"));

            let twin = restored_tracker(&["p1"]).await;
            let mut twin_exec = reconcile_executor(&twin);
            twin_exec.handle_settlement_update(terminal_update("p1", event)).await.unwrap();
            assert_eq!(tracker_view(&tracker).await, tracker_view(&twin).await, "{status:?}");
            assert_eq!(exec.rejected_proposals(), twin_exec.rejected_proposals());
        }
    }

    #[tokio::test]
    async fn reconcile_leaves_pending_and_unknown_records() {
        let ids = ["pending", "unspecified", "missing", "other-id", "not-ours"];
        let tracker = restored_tracker(&ids).await;
        let before = tracker_view(&tracker).await;
        let mut exec = reconcile_executor(&tracker);
        let read = |id: String| {
            let answer = match id.as_str() {
                "pending" => Some(served(&id, SettlementStatus::Pending)),
                "unspecified" => Some(served(&id, SettlementStatus::Unspecified)),
                "missing" => None,
                "other-id" => Some(served("p-other", SettlementStatus::Settled)),
                _ => {
                    let mut p = served(&id, SettlementStatus::Settled);
                    p.buyer = "cp-y".to_string();
                    Some(p)
                }
            };
            std::future::ready(Ok(answer))
        };
        assert_eq!(exec.reconcile_unattended(read, STARTUP_RECONCILE).await, report(5, 0, 2, 3, 0));
        assert_eq!(tracker_view(&tracker).await, before);
        for id in ids {
            assert!(!exec.completed_proposals().contains(id) && !exec.rejected_proposals().contains(id), "{id}");
        }
    }

    #[tokio::test]
    async fn a_failed_read_keeps_the_record_and_the_next_pass_clears_it() {
        let tracker = restored_tracker(&["down", "hangs"]).await;
        let before = tracker_view(&tracker).await;
        let mut exec = reconcile_executor(&tracker);
        let pass = ReconcilePass { per_read: Duration::from_millis(100), ..STARTUP_RECONCILE };
        let failing = |id: String| async move {
            if id == "down" { Err(anyhow::anyhow!("unavailable")) } else { std::future::pending().await }
        };
        let started = Instant::now();
        assert_eq!(exec.reconcile_unattended(failing, pass).await, report(2, 0, 0, 0, 2));
        assert!(started.elapsed() < Duration::from_secs(2), "a hanging read ends at its own bound");
        assert_eq!(tracker_view(&tracker).await, before);

        // A read still running when the pass budget ends counts as failed
        let cut = ReconcilePass { per_read: Duration::from_secs(30), budget: Duration::from_millis(200), ..pass };
        let started = Instant::now();
        assert_eq!(exec.reconcile_unattended(failing, cut).await, report(2, 0, 0, 0, 2));
        assert!(started.elapsed() < Duration::from_secs(2), "the pass ends at its budget");
        assert_eq!(tracker_view(&tracker).await, before);

        assert_eq!(exec.reconcile_unattended(answering(SettlementStatus::Settled), pass).await, report(2, 2, 0, 0, 0));
        assert!(tracker.lock().await.settlement_ids().is_empty());
    }

    #[tokio::test]
    async fn reconcile_reads_only_unattended_records_once_each() {
        let hour_ago = clock::now_millis().saturating_sub(3_600_000);
        let old_uuid = uuid::Builder::from_unix_timestamp_millis(hour_ago, &[0; 10]).into_uuid().to_string();
        let young = clock::uuid_v7().unwrap().to_string();
        let mut ids: Vec<String> = (0..20).map(|n| format!("old-{n:02}")).collect();
        ids.extend([old_uuid, young.clone(), "active".to_string(), "running".to_string()]);
        let refs: Vec<&str> = ids.iter().map(String::as_str).collect();
        let tracker = restored_tracker(&refs).await;
        let mut exec = reconcile_executor(&tracker);
        exec.active_settlements.insert("active".to_string(), SettlementState::new(test_proposal("active"), true));
        exec.in_progress.insert("running".to_string(), Instant::now());

        let reads = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let in_flight = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let read = |id: String| {
            let (reads, in_flight, peak) = (reads.clone(), in_flight.clone(), peak.clone());
            async move {
                sync::lock(&reads).push(id.clone());
                let now = in_flight.fetch_add(1, Ordering::SeqCst).saturating_add(1);
                peak.fetch_max(now, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(10)).await;
                in_flight.fetch_sub(1, Ordering::SeqCst);
                Ok(Some(served(&id, SettlementStatus::Pending)))
            }
        };
        let pass = ReconcilePass { max_reads: 8, concurrency: 3, ..PERIODIC_RECONCILE };
        let mut seen = HashSet::new();
        for n in 0..3 {
            assert_eq!(exec.reconcile_unattended(&read, pass).await, report(8, 0, 8, 0, 0), "pass {n}");
            let this_pass: Vec<String> = std::mem::take(&mut *sync::lock(&reads));
            let distinct: HashSet<&String> = this_pass.iter().collect();
            assert_eq!(distinct.len(), this_pass.len(), "pass {n} read an id twice: {this_pass:?}");
            seen.extend(this_pass);
        }
        assert_eq!(peak.load(Ordering::SeqCst), 3);
        assert_eq!(seen.len(), 21, "every old unattended record is read within three passes");
        for skipped in [young.as_str(), "active", "running"] {
            assert!(!seen.contains(skipped), "{skipped} was read");
        }
        assert_eq!(tracker.lock().await.settlement_ids().len(), 24);
    }

    // Records past the startup read limit are read first by the next pass, under its min_age
    #[tokio::test]
    async fn records_the_startup_pass_left_unread_are_read_first_by_the_next_pass() {
        let minute_ago = clock::now_millis().saturating_sub(60_000);
        let ids: Vec<String> = (0..70u64)
            .map(|n| uuid::Builder::from_unix_timestamp_millis(minute_ago + n, &[0; 10]).into_uuid().to_string())
            .collect();
        let tracker = empty_tracker();
        {
            let mut t = tracker.lock().await;
            for id in &ids {
                t.record_settlement_order(id, 0, Decimal::ONE);
            }
        }
        let mut exec = reconcile_executor(&tracker);
        let (oldest, newest) = ids.split_at_checked(STARTUP_RECONCILE.max_reads).unwrap();
        let reads = std::sync::Mutex::new(Vec::<String>::new());
        // The newest settled just before the stop; the others are still pending
        let read = |id: String| {
            sync::lock(&reads).push(id.clone());
            let status = if newest.contains(&id) { SettlementStatus::Settled } else { SettlementStatus::Pending };
            std::future::ready(Ok(Some(served(&id, status))))
        };
        assert_eq!(exec.reconcile_unattended(&read, STARTUP_RECONCILE).await, report(64, 0, 64, 0, 0));
        let mut first = std::mem::take(&mut *sync::lock(&reads));
        first.sort();
        assert_eq!(first, oldest);

        assert_eq!(exec.reconcile_unattended(&read, PERIODIC_RECONCILE).await, report(32, 6, 26, 0, 0));
        let second = std::mem::take(&mut *sync::lock(&reads));
        assert!(newest.iter().all(|id| second.contains(id)), "{second:?}");
        let left = tracker.lock().await.settlement_ids();
        assert_eq!(left.len(), 64);
        assert!(newest.iter().all(|id| !left.contains(id)));
    }

    #[tokio::test]
    async fn a_stream_event_after_a_reconcile_changes_nothing() {
        let tracker = restored_tracker(&["p1"]).await;
        let mut exec = reconcile_executor(&tracker);
        exec.reconcile_unattended(answering(SettlementStatus::Settled), STARTUP_RECONCILE).await;
        let once = tracker_view(&tracker).await;
        assert_eq!(once.1.len(), 1);
        exec.handle_settlement_update(terminal_update("p1", EventType::Settled)).await.unwrap();
        assert_eq!(tracker_view(&tracker).await, once);

        // The stream first: the reconcile then reads nothing
        let twin = restored_tracker(&["p1"]).await;
        let mut twin_exec = reconcile_executor(&twin);
        twin_exec.handle_settlement_update(terminal_update("p1", EventType::Settled)).await.unwrap();
        let reads = AtomicUsize::new(0);
        let read = |id: String| {
            reads.fetch_add(1, Ordering::SeqCst);
            answering(SettlementStatus::Settled)(id)
        };
        assert_eq!(twin_exec.reconcile_unattended(read, STARTUP_RECONCILE).await, ReconcileReport::default());
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        assert_eq!(tracker_view(&twin).await, once);
    }

    #[tokio::test]
    async fn reconcile_logs_the_proposal_market_and_status() {
        let logs = crate::test_logs::LogBuf::default();
        let _guard = logs.capture(tracing::Level::INFO);
        let tracker = restored_tracker(&["p1", "p2"]).await;
        let mut exec = reconcile_executor(&tracker);
        let first = |id: String| {
            std::future::ready(if id == "p1" {
                Ok(Some(served(&id, SettlementStatus::Cancelled)))
            } else {
                Err(anyhow::anyhow!("unavailable"))
            })
        };
        exec.reconcile_unattended(first, STARTUP_RECONCILE).await;
        assert_eq!(logs.count("[p1] Settlement reconciled: market M-1, server status cancelled"), 1);
        let summary = "WARN agent_logic::settlement: Settlement reconcile: 2 read, 1 cleared, 0 still open, 0 unknown, 1 failed reads";
        assert_eq!(logs.count(summary), 1);
        exec.reconcile_unattended(answering(SettlementStatus::Settled), STARTUP_RECONCILE).await;
        assert_eq!(logs.count("[p2] Settlement reconciled: market M-1, server status settled"), 1);
        let summary = "INFO agent_logic::settlement: Settlement reconcile: 1 read, 1 cleared, 0 still open, 0 unknown, 0 failed reads";
        assert_eq!(logs.count(summary), 1);
        // Nothing left to read: no call and no line
        exec.reconcile_unattended(answering(SettlementStatus::Settled), STARTUP_RECONCILE).await;
        assert_eq!(logs.count("Settlement reconcile:"), 2);
    }

    #[tokio::test]
    async fn an_lp_rfq_record_is_reconciled_without_a_fill() {
        let lm = ready_lm().await;
        let fee = lm.estimate_fee_cc(Decimal::ONE).await;
        lm.try_commit("rfq-1", "USDCx", Decimal::from(10), fee).await.unwrap();
        lm.try_commit("rfqv2:t1", "USDCx", Decimal::from(10), fee).await.unwrap();
        let tracker = empty_tracker();
        {
            let mut t = tracker.lock().await;
            t.record_settlement_order("rfq-1", 0, Decimal::from(10));
            t.try_reserve_pending("rfq-1").unwrap();
        }
        let mut exec = reconcile_executor(&tracker);
        exec.set_liquidity_manager(lm.clone());
        let done = exec.reconcile_unattended(answering(SettlementStatus::Settled), STARTUP_RECONCILE).await;
        drain_spawned().await;
        assert_eq!(done, report(1, 1, 0, 0, 0));
        assert!(tracker.lock().await.settlement_ids().is_empty());
        assert!(tracker.lock().await.fills_after(0).is_empty());
        assert!(!lm.has_commitment("rfq-1").await);
        assert!(lm.has_commitment("rfqv2:t1").await, "RFQ V2 reservations are not tracker records");
        assert!(exec.completed_proposals().contains("rfq-1"));
    }

    #[tokio::test]
    async fn reconcile_skips_the_pass_while_shutting_down_or_the_tracker_stays_locked() {
        let tracker = restored_tracker(&["p1"]).await;
        let mut exec = reconcile_executor(&tracker);
        let reads = AtomicUsize::new(0);
        let read = |id: String| {
            reads.fetch_add(1, Ordering::SeqCst);
            answering(SettlementStatus::Settled)(id)
        };
        let held = tracker.lock().await;
        let skipped = tokio::time::timeout(Duration::from_secs(5), exec.reconcile_unattended(&read, STARTUP_RECONCILE))
            .await
            .expect("the pass gives up on a held tracker");
        drop(held);
        assert_eq!(skipped, ReconcileReport::default());
        exec.set_shutting_down();
        assert_eq!(exec.reconcile_unattended(&read, STARTUP_RECONCILE).await, ReconcileReport::default());
        assert_eq!(reads.load(Ordering::SeqCst), 0);
        assert!(tracker.lock().await.has_settlement_order("p1"));
    }

    #[test]
    fn dedup_set_evicts_oldest_fifo_at_cap() {
        let mut set = IndexSet::new();
        for i in 0..(MAX_IN_MEMORY_DEDUP + 25) {
            insert_bounded_dedup(&mut set, format!("p-{i}"));
        }
        assert_eq!(set.len(), MAX_IN_MEMORY_DEDUP);
        // Oldest 25 were evicted; newest are retained.
        assert!(!set.contains("p-0"));
        assert!(!set.contains("p-24"));
        assert!(set.contains("p-25"));
        assert!(set.contains(&format!("p-{}", MAX_IN_MEMORY_DEDUP + 24)));
        // Re-inserting an existing id does not evict anything.
        insert_bounded_dedup(&mut set, "p-25".to_string());
        assert_eq!(set.len(), MAX_IN_MEMORY_DEDUP);
        assert!(set.contains("p-25"));
    }

    #[tokio::test]
    async fn expired_quoted_trades_are_evicted_before_verification() {
        let config = BaseConfig::test_minimal().unwrap();
        let tracker = Arc::new(Mutex::new(OrderTracker::new(
            0,
            crate::secret::Secret::seal(&mut [0u8; 32]).unwrap(),
        )));
        let mut exec = SettlementExecutor::new(&config, tracker, MockBackend).unwrap();
        let expired = Instant::now().checked_sub(Duration::from_secs(5)).unwrap();
        let live = Instant::now().checked_add(Duration::from_secs(60)).unwrap();
        let quoted = Arc::new(Mutex::new(vec![
            QuotedTrade {
                market_id: "USDCx-CCY".to_string(),
                price: "0.5".to_string(),
                base_quantity: "100".to_string(),
                quote_quantity: "50".to_string(),
                expires_at: Some(expired),
            },
            QuotedTrade {
                market_id: "USDCx-CCY".to_string(),
                price: "0.5".to_string(),
                base_quantity: "200".to_string(),
                quote_quantity: "100".to_string(),
                expires_at: Some(live),
            },
        ]));
        exec.set_quoted_rfq_trades(quoted.clone());

        let mut p_expired = our_sale("p-exp");
        p_expired.market_id = "USDCx-CCY".to_string();
        p_expired.settlement_price = "0.5".to_string();
        p_expired.base_quantity = "100".to_string();
        p_expired.quote_quantity = "50".to_string();
        assert!(!exec.verify_rfq_proposal(&p_expired).await);
        // Expired quote was pruned; live quote remains.
        assert_eq!(quoted.lock().await.len(), 1);

        let mut p_live = our_sale("p-live");
        p_live.market_id = "USDCx-CCY".to_string();
        p_live.settlement_price = "0.5".to_string();
        p_live.base_quantity = "200".to_string();
        p_live.quote_quantity = "100".to_string();
        assert!(exec.verify_rfq_proposal(&p_live).await);
        assert!(quoted.lock().await.is_empty());
    }
}
