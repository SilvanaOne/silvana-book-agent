//! Multi-instrument holdings cache — the ONE shared pool used by RFQ v1
//! (CC amulets, via the [`CcView`] handle) and RFQ V2 (any instrument,
//! via [`HoldingsCache::select_for_disclosure`]). Generalization of the old
//! `AmuletCache` three-pool structure:
//!
//! - **available**: holdings known from ACS / updates watcher / own tx results
//! - **consumed**: holdings used in committed transactions (until ACS confirms gone)
//! - **reserved**: holdings tentatively assigned to in-flight work, with a
//!   per-reservation expiry ([`ReservationKind`])
//!
//! Per instrument, the single largest available holding is the **splitter
//! reserve** (only when enabled, i.e. RFQ V2 mode): excluded from V2 disclosure
//! selection unconditionally and from v1 selection with fail-open (v1 settle
//! success outranks reserve preservation), consumed only by the split worker.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use agent_logic::num::dec_sum;
use agent_logic::sync;
use rust_decimal::Decimal;
use tokio::sync::{Notify, RwLock};
use tracing::{debug, info, warn};

/// TTL for available holdings (refreshed by ACS worker every 30s)
pub(crate) const AVAILABLE_TTL_SECS: u64 = 180; // 3 minutes

/// TTL for v1 payment reservations (workers should complete within this time)
const V1_RESERVATION_TTL_SECS: u64 = 60;

/// TTL for split-job reservations
const SPLIT_RESERVATION_TTL_SECS: u64 = 300;

/// Longest hold on the inputs of a failed transaction while no complete refresh
/// shows which of them are gone; by then it can no longer commit.
const UNSETTLED_TTL_SECS: u64 = 3600;

/// How long those of a transaction that may still commit stay reserved while the ledger lists
/// them: the ledger service follows a submission for five minutes.
const UNSETTLED_AT_LEAST_SECS: u64 = 300;

/// TTL for optimistic post-split pending rungs: counted by
/// [`HoldingsCache::count_in_band`] until a COMPLETE ACS snapshot taken after
/// the split confirms them ([`HoldingsCache::clear_pending_splits_before`]) or
/// this many seconds pass.
const PENDING_SPLIT_TTL_SECS: u64 = 300;

/// Window for the per-instrument split-op budget (fail-stop).
const SPLIT_OP_WINDOW_SECS: u64 = 3600;

/// Per-settle dust budget, independent of the funding cap. Caps both the
/// dust-first coverage attempt (fewest dust holdings that fund the settle
/// without breaking a rung) and the consolidation sweep appended to a
/// rung-funded settle. Consolidation is a nice-to-have; each disclosed
/// holding costs ~1.9 KB of request body, so an unbudgeted sweep can pad a
/// one-input settle out to `max_inputs` and blow the submission size limit.
/// Excess dust drains over subsequent settles.
const DUST_MERGE_MAX_INPUTS: usize = 5;

/// CIP-56 Holding template as uploaded on this participant (matches the SDK's
/// `transactions::TEMPLATE_HOLDING`).
pub const TEMPLATE_HOLDING: &str =
    "#utility-registry-holding-v0:Utility.Registry.Holding.V0.Holding:Holding";

/// Canton Coin amulet template.
pub const TEMPLATE_AMULET: &str = "#splice-amulet:Splice.Amulet:Amulet";

/// Instrument pool key: `"CC"` for Canton Coin, `"{admin}::{id}"` otherwise.
pub type InstrumentKey = String;

/// The CC instrument key.
pub const CC_INSTRUMENT: &str = "CC";

/// Shrink a cache map once its bucket allocation is more than 4x its active
/// floor (`len.max(64)`), preventing post-spike hash-table bloat.
fn shrink_map_if_oversized<K: Eq + std::hash::Hash, V>(map: &mut HashMap<K, V>) {
    let floor = map.len().max(64);
    if map.capacity() > floor.saturating_mul(4) {
        map.shrink_to(floor);
    }
}

/// Build the instrument key for a utility instrument.
pub fn instrument_key(admin: &str, id: &str) -> InstrumentKey {
    format!("{}::{}", admin, id)
}

/// A cached holding (CC amulet or CIP-56 Holding).
#[derive(Debug, Clone)]
pub struct CachedHolding {
    pub contract_id: String,
    pub template_id: String,
    pub instrument: InstrumentKey,
    /// CC: `amount.initialAmount`; utility: `amount`
    pub amount: Decimal,
    /// None = blob-pending (watcher-discovered / own-tx-created); such holdings
    /// are selectable by v1 (never needs blobs) but not disclosable by V2 until
    /// the next ACS refresh backfills the blob. Stored as `Arc<str>` so cloning
    /// holdings during selection/disclosure never duplicates multi-KB blobs.
    pub created_event_blob: Option<Arc<str>>,
    pub synchronizer_id: String,
    /// When the ledger created it, in microseconds since 1970; `None` when the source of this
    /// entry does not say. `discovered_at` cannot tell its age: every refresh renews it.
    pub created_at_micros: Option<i64>,
    pub discovered_at: Instant,
}

impl CachedHolding {
    /// Take over what only `known`, an older entry of the same contract, has. A contract never
    /// changes, so an entry with its blob stays as it is and only counts as seen again.
    fn keep_known(&mut self, known: &CachedHolding) {
        let created_at_micros = self.created_at_micros.or(known.created_at_micros);
        if self.created_event_blob.is_none() && known.created_event_blob.is_some() {
            let discovered_at = self.discovered_at;
            *self = CachedHolding { discovered_at, ..known.clone() };
        }
        self.created_at_micros = created_at_micros;
    }
}

/// What the holdings refresh fetches for a cache.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HoldingsNeed {
    /// The tokens, CC among them only when listed; `None` = all.
    pub instruments: Option<Vec<InstrumentKey>>,
    /// Whether their `created_event_blob`s are needed, as for disclosing them.
    pub blobs: bool,
}

impl Default for HoldingsNeed {
    /// Everything.
    fn default() -> Self {
        Self { instruments: None, blobs: true }
    }
}

impl HoldingsNeed {
    /// CC alone, for paying with it.
    pub fn cc() -> Self {
        Self { instruments: Some(vec![CC_INSTRUMENT.to_string()]), blobs: false }
    }
}

/// Legacy CC view of a holding — kept so v1 call sites migrate by renaming only.
#[derive(Debug, Clone)]
pub struct CachedAmulet {
    pub contract_id: String,
    pub amount: Decimal,
    pub discovered_at: Instant,
}

/// Why a holding is reserved, with per-kind expiry.
#[derive(Debug, Clone)]
pub enum ReservationKind {
    /// v1 payment queue / multicall settle (fixed 60 s TTL, as before)
    V1Payment { payment_id: String },
    /// V2 hard reserve backing a signed quote (TTL = valid_until + grace)
    V2Quote { quote_id: String, expires_at: Instant },
    /// Split worker job input
    Split { job_id: String },
    /// Input of a failed transaction; `may_commit` while the ledger can still
    /// commit it ([`HoldingsCache::hold_until_refresh`])
    Unsettled { may_commit: bool },
}

#[derive(Debug, Clone)]
struct ConsumedEntry {
    #[allow(dead_code)]
    reason: String,
    #[allow(dead_code)]
    consumed_at: Instant,
}

#[derive(Debug, Clone)]
struct ReservedEntry {
    kind: ReservationKind,
    reserved_at: Instant,
}

/// Rungs a committed split created but the ACS has not confirmed yet
/// (the atomic split response carries no output cids/amounts).
#[derive(Debug, Clone)]
struct PendingSplit {
    instrument: InstrumentKey,
    denom: Decimal,
    count: u32,
    recorded_at: Instant,
}

impl PendingSplit {
    fn is_expired(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.recorded_at).as_secs() > PENDING_SPLIT_TTL_SECS
    }
}

impl ReservedEntry {
    fn is_expired(&self, now: Instant) -> bool {
        match &self.kind {
            ReservationKind::V1Payment { .. } => {
                now.saturating_duration_since(self.reserved_at).as_secs() > V1_RESERVATION_TTL_SECS
            }
            ReservationKind::V2Quote { expires_at, .. } => now >= *expires_at,
            ReservationKind::Split { .. } => {
                now.saturating_duration_since(self.reserved_at).as_secs() > SPLIT_RESERVATION_TTL_SECS
            }
            ReservationKind::Unsettled { .. } => {
                now.saturating_duration_since(self.reserved_at).as_secs() > UNSETTLED_TTL_SECS
            }
        }
    }
}

/// Multi-instrument three-pool cache. Pools are flat maps keyed by contract id;
/// the instrument partition lives on each [`CachedHolding`].
pub struct HoldingsCache {
    available: RwLock<HashMap<String, CachedHolding>>,
    consumed: RwLock<HashMap<String, ConsumedEntry>>,
    reserved: RwLock<HashMap<String, ReservedEntry>>,
    /// Splitter reserve active only in RFQ V2 mode — otherwise v1 behavior is
    /// unchanged (no permanent exclusion of the largest amulet).
    splitter_reserve_enabled: bool,
    /// Per-instrument dust threshold (= the instrument's smallest ladder
    /// rung). Holdings strictly below it are swept as EXTRA inputs into V2
    /// settles so the settle's change output consolidates them.
    dust_below: RwLock<HashMap<InstrumentKey, Decimal>>,
    /// Optimistic post-split rungs, counted by [`Self::count_in_band`] until a
    /// complete ACS snapshot confirms them or they expire (split-storm guard).
    pending_splits: RwLock<Vec<PendingSplit>>,
    /// Per-instrument split-op submission times within the budget window —
    /// shared state for the cooldown + fail-stop budget, so the maintenance
    /// tick and the on-demand kicks are governed together.
    split_op_times: RwLock<HashMap<InstrumentKey, Vec<Instant>>>,
    need: std::sync::RwLock<HoldingsNeed>,
    /// Asks for an early refresh; requests collapse into one.
    refresh: Notify,
}

impl HoldingsCache {
    pub fn new(splitter_reserve_enabled: bool) -> Arc<Self> {
        Arc::new(Self {
            available: RwLock::new(HashMap::new()),
            consumed: RwLock::new(HashMap::new()),
            reserved: RwLock::new(HashMap::new()),
            splitter_reserve_enabled,
            dust_below: RwLock::new(HashMap::new()),
            pending_splits: RwLock::new(Vec::new()),
            split_op_times: RwLock::new(HashMap::new()),
            need: std::sync::RwLock::default(),
            refresh: Notify::new(),
        })
    }

    /// Set what the refresh fetches, before it starts; everything unless set.
    pub fn set_need(&self, need: HoldingsNeed) {
        *sync::write(&self.need) = need;
    }

    pub fn need(&self) -> HoldingsNeed {
        sync::read(&self.need).clone()
    }

    /// Ask for a refresh at once, as something here is missing or has just changed on the
    /// ledger. While only whole lists can be read, it waits for the next regular one.
    pub fn request_refresh(&self) {
        self.refresh.notify_one();
    }

    /// Resolves once a refresh is requested.
    pub(crate) async fn refresh_requested(&self) {
        self.refresh.notified().await;
    }

    /// Take a pending request, as a refresh that starts now answers it.
    pub(crate) fn take_refresh_request(&self) -> bool {
        std::pin::pin!(self.refresh.notified()).enable()
    }

    /// Set the per-instrument dust-merge thresholds (smallest ladder rung per
    /// instrument). Called once at startup from the split-target derivation.
    pub async fn set_dust_thresholds(&self, thresholds: HashMap<InstrumentKey, Decimal>) {
        *self.dust_below.write().await = thresholds;
    }

    /// Selections wait while the returned guard is held.
    #[cfg(test)]
    pub(crate) async fn block_selection_for_tests(
        &self,
    ) -> tokio::sync::RwLockWriteGuard<'_, HashMap<InstrumentKey, Decimal>> {
        self.dust_below.write().await
    }

    /// Reservation releases wait while the returned guard is held.
    #[cfg(test)]
    pub(crate) async fn block_releases_for_tests(&self) -> impl Sized + '_ {
        self.reserved.read().await
    }

    /// The dust-merge threshold for an instrument (its smallest ladder rung), or
    /// `None` if no ladder is configured for it. Holdings below it are sub-rung
    /// dust; holdings at/above it are ladder rungs the split worker maintains.
    pub async fn dust_threshold(&self, instrument: &str) -> Option<Decimal> {
        self.dust_below.read().await.get(instrument).copied()
    }

    /// The exact legacy `AmuletCache` method surface, scoped to CC.
    pub fn cc(self: &Arc<Self>) -> CcView {
        CcView(self.clone())
    }

    /// Refresh from a full ACS snapshot covering ALL tracked instruments.
    ///
    /// MERGE, not replace: entries discovered after `snapshot_start` (watcher /
    /// own-tx additions racing the snapshot) are kept even if absent from the
    /// snapshot. Consumed entries no longer in the ACS are pruned (the ledger
    /// has fully processed them). Blobs backfill onto blob-pending entries, and an entry
    /// that has its blob keeps it when `holdings` come without.
    pub async fn refresh_from_acs_snapshot(
        &self,
        holdings: Vec<CachedHolding>,
        snapshot_start: Instant,
    ) {
        let mut new_available: HashMap<String, CachedHolding> = holdings
            .into_iter()
            .map(|h| (h.contract_id.clone(), h))
            .collect();
        let new_count = new_available.len();

        {
            // The pools change under all their locks, in the readers' order, so a
            // cancelled refresh changes none.
            let mut available = self.available.write().await;
            let mut consumed = self.consumed.write().await;
            let mut reserved = self.reserved.write().await;

            for (cid, h) in &mut new_available {
                if let Some(known) = available.get(cid) {
                    h.keep_known(known);
                }
            }
            available.retain(|_, h| h.discovered_at > snapshot_start);
            let kept_recent = available.len();
            for (cid, h) in new_available {
                // The ACS snapshot is authoritative (and carries blobs) — it
                // wins over any racing watcher entry for the same cid.
                available.insert(cid, h);
            }

            // A kept entry keeps its spent mark, so the total cannot count it again
            let before = consumed.len();
            consumed.retain(|cid, _| available.contains_key(cid));
            let removed = before.saturating_sub(consumed.len());
            if removed > 0 {
                debug!("Cleaned {} consumed entries no longer in ACS", removed);
            }
            // This read shows which inputs of a failed transaction are gone. One that is left is
            // free again, unless the transaction can still commit. An entry that the read only
            // kept, as a CC-only refresh does with tokens, is not.
            let now = Instant::now();
            reserved.retain(|cid, r| {
                let ReservationKind::Unsettled { may_commit } = r.kind else {
                    return true;
                };
                let held_for = now.saturating_duration_since(r.reserved_at);
                let can_commit = may_commit && held_for.as_secs() < UNSETTLED_AT_LEAST_SECS;
                r.reserved_at >= snapshot_start
                    || available.get(cid).is_some_and(|h| can_commit || h.discovered_at < snapshot_start)
            });
            if kept_recent > 0 {
                debug!(
                    "ACS refresh: kept {} entr(ies) discovered after snapshot start",
                    kept_recent
                );
            }
            shrink_map_if_oversized(&mut available);
            shrink_map_if_oversized(&mut consumed);
        }

        debug!("ACS refresh: {} holdings available", new_count);
    }

    /// Selectable holdings for one instrument: available − consumed − reserved
    /// (unexpired), sorted ascending by amount. `exclude_splitter_reserve`
    /// removes the single largest available holding of the instrument.
    pub async fn get_selectable(
        &self,
        instrument: &str,
        exclude_splitter_reserve: bool,
    ) -> Vec<CachedHolding> {
        let now = Instant::now();
        let available = self.available.read().await;
        let consumed = self.consumed.read().await;
        let reserved = self.reserved.read().await;

        let splitter_cid = if exclude_splitter_reserve && self.splitter_reserve_enabled {
            Self::splitter_reserve_cid(&available, &consumed, now, instrument)
        } else {
            None
        };

        let mut selectable: Vec<CachedHolding> = available
            .values()
            .filter(|h| h.instrument == instrument)
            .filter(|h| {
                if now.saturating_duration_since(h.discovered_at).as_secs() > AVAILABLE_TTL_SECS {
                    return false;
                }
                if consumed.contains_key(&h.contract_id) {
                    return false;
                }
                if let Some(entry) = reserved.get(&h.contract_id)
                    && !entry.is_expired(now)
                {
                    return false;
                }
                Some(&h.contract_id) != splitter_cid.as_ref()
            })
            .cloned()
            .collect();

        selectable.sort_by_key(|a| a.amount);
        selectable
    }

    /// The splitter-reserve holding (largest available, ignoring reservations)
    /// for an instrument, if the reserve is enabled.
    ///
    /// Honors consumed + TTL: a consumed or TTL-stale holding is never the
    /// reserve, so a stale cache HALTS splitting (no funding source) instead
    /// of funding a split loop off a holding whose true state is unknown.
    pub async fn splitter_reserve(&self, instrument: &str) -> Option<CachedHolding> {
        if !self.splitter_reserve_enabled {
            return None;
        }
        let now = Instant::now();
        let available = self.available.read().await;
        let consumed = self.consumed.read().await;
        let cid = Self::splitter_reserve_cid(&available, &consumed, now, instrument)?;
        available.get(&cid).cloned()
    }

    /// Largest fresh (non-consumed, non-TTL-stale) holding of the instrument.
    fn splitter_reserve_cid(
        available: &HashMap<String, CachedHolding>,
        consumed: &HashMap<String, ConsumedEntry>,
        now: Instant,
        instrument: &str,
    ) -> Option<String> {
        available
            .values()
            .filter(|h| h.instrument == instrument)
            .filter(|h| !consumed.contains_key(&h.contract_id))
            .filter(|h| now.saturating_duration_since(h.discovered_at).as_secs() <= AVAILABLE_TTL_SECS)
            .max_by(|a, b| {
                a.amount
                    .cmp(&b.amount)
                    // deterministic tie-break so the reserve is stable
                    .then_with(|| a.contract_id.cmp(&b.contract_id))
            })
            .map(|h| h.contract_id.clone())
    }

    /// EXISTENCE count of holdings with `lo <= amount < hi` for the ladder
    /// deficit computation: available − consumed, INCLUDING TTL-stale,
    /// reserved, and blob-pending entries (a rung that exists on the ledger
    /// but is temporarily unusable still exists — counting only *usable*
    /// rungs turned invisibility into phantom deficits, the mainnet split
    /// storm). The splitter reserve is excluded (it funds the ladder, it is
    /// not part of it). Unexpired [`Self::record_pending_split`] rungs are
    /// included so a just-committed split satisfies the count before the ACS
    /// confirms its outputs.
    pub async fn count_in_band(&self, instrument: &str, lo: Decimal, hi: Decimal) -> u32 {
        let now = Instant::now();
        let available = self.available.read().await;
        let consumed = self.consumed.read().await;
        let splitter_cid = if self.splitter_reserve_enabled {
            Self::splitter_reserve_cid(&available, &consumed, now, instrument)
        } else {
            None
        };

        let existing = available
            .values()
            .filter(|h| h.instrument == instrument)
            .filter(|h| !consumed.contains_key(&h.contract_id))
            .filter(|h| Some(&h.contract_id) != splitter_cid.as_ref())
            .filter(|h| h.amount >= lo && h.amount < hi)
            .count();
        let existing = u32::try_from(existing).unwrap_or(u32::MAX);

        let pending = self
            .pending_splits
            .read()
            .await
            .iter()
            .filter(|p| p.instrument == instrument && !p.is_expired(now))
            .filter(|p| p.denom >= lo && p.denom < hi)
            .fold(0u32, |acc, p| acc.saturating_add(p.count));

        existing.saturating_add(pending)
    }

    /// Record the rungs a just-committed split or merge created (optimistic post-split
    /// accounting): counted by [`Self::count_in_band`] until a complete ACS
    /// snapshot taken after the split confirms them or they expire. Asks for that snapshot.
    pub async fn record_pending_split(&self, instrument: &str, splits: &[(Decimal, u32)]) {
        let now = Instant::now();
        let mut pending = self.pending_splits.write().await;
        pending.retain(|p| !p.is_expired(now));
        for (denom, count) in splits {
            pending.push(PendingSplit {
                instrument: instrument.to_string(),
                denom: *denom,
                count: *count,
                recorded_at: now,
            });
        }
        self.request_refresh();
    }

    /// Drop pending-split entries recorded before `snapshot_start`. Called by
    /// the ACS worker after a COMPLETE snapshot refresh — that snapshot either
    /// carries the split outputs (now in `available`) or proves they never
    /// materialized; either way the optimistic entries are superseded.
    pub async fn clear_pending_splits_before(&self, snapshot_start: Instant) {
        let mut pending = self.pending_splits.write().await;
        let before = pending.len();
        pending.retain(|p| p.recorded_at >= snapshot_start);
        let removed = before.saturating_sub(pending.len());
        if removed > 0 {
            debug!("Cleared {} pending-split entr(ies) confirmed by ACS snapshot", removed);
        }
    }

    /// Record a split-op submission for the per-instrument cooldown + hourly
    /// fail-stop budget (attempts count too — a storm of failing submissions
    /// must also self-stop).
    pub async fn record_split_op(&self, instrument: &str) {
        let now = Instant::now();
        let mut ops = self.split_op_times.write().await;
        let entry = ops.entry(instrument.to_string()).or_default();
        entry.retain(|t| now.saturating_duration_since(*t).as_secs() < SPLIT_OP_WINDOW_SECS);
        entry.push(now);
    }

    /// Split-op submission times within the budget window (pruned), for the
    /// pure gate decision in the split worker.
    pub async fn split_ops(&self, instrument: &str) -> Vec<Instant> {
        let now = Instant::now();
        self.split_op_times
            .read()
            .await
            .get(instrument)
            .map(|ops| {
                ops.iter()
                    .filter(|t| now.saturating_duration_since(**t).as_secs() < SPLIT_OP_WINDOW_SECS)
                    .copied()
                    .collect()
            })
            .unwrap_or_default()
    }

    /// V2 disclosure selection (design §5.1). `target` = `amount` for utility
    /// instruments, `amount * 1.02 + 1` for CC (holding-fee decay margin).
    /// Dust-first: if at most [`DUST_MERGE_MAX_INPUTS`] sub-rung holdings can
    /// cover the target, the fewest that fit fund the settle outright — no
    /// rung is broken and nothing extra is swept in. Otherwise coverage is
    /// smallest-single-fit (the smallest rung with enough balance), else
    /// greedy largest-first capped at `max_inputs` with a tighten-last pass,
    /// and then up to [`DUST_MERGE_MAX_INPUTS`] sub-rung holdings are swept
    /// in for consolidation — a budget separate from (and bounded by)
    /// `max_inputs`, so a one-input settle stays a small request. The
    /// splitter reserve is NEVER included. Only blob-ready holdings are
    /// candidates — a blob-pending holding (a fresh watcher-observed output
    /// awaiting ACS backfill) cannot be disclosed, and must not poison
    /// combinations blob-ready coverage can fund. The caller reserves the
    /// returned cids via [`Self::reserve_v2`].
    pub async fn select_for_disclosure(
        &self,
        instrument: &InstrumentKey,
        amount: Decimal,
        max_inputs: usize,
        is_cc: bool,
    ) -> Option<Vec<CachedHolding>> {
        self.select_for_disclosure_with(instrument, amount, max_inputs, is_cc, false)
            .await
    }

    /// [`Self::select_for_disclosure`] with the splitter reserve opted IN
    /// (`include_reserve`) — the taker path spends the user's own funds, and
    /// the reserve is just their largest holding, not LP ladder inventory.
    pub async fn select_for_disclosure_with(
        &self,
        instrument: &InstrumentKey,
        amount: Decimal,
        max_inputs: usize,
        is_cc: bool,
        include_reserve: bool,
    ) -> Option<Vec<CachedHolding>> {
        if amount <= Decimal::ZERO || max_inputs == 0 {
            return None;
        }
        let target = if is_cc {
            amount.checked_mul(Decimal::new(102, 2))?.checked_add(Decimal::ONE)?
        } else {
            amount
        };

        let mut selectable = self.get_selectable(instrument, !include_reserve).await;
        let known = selectable.len();
        selectable.retain(|h| h.created_event_blob.is_some());
        let blobs_missing = selectable.len() < known;

        let dust_below = self.dust_below.read().await.get(instrument).copied();

        // Dust-first: fund the settle from sub-rung holdings alone when the
        // fewest that fit stay within the dust budget — the settle's change
        // output consolidates them and no rung is broken. Minimal count by
        // construction (single-fit, else greedy + tighten), no sweep on top.
        if let Some(threshold) = dust_below {
            let dust_pool: Vec<CachedHolding> =
                selectable.iter().filter(|h| h.amount < threshold).cloned().collect();
            if let Some(picks) =
                select_from(&dust_pool, target, DUST_MERGE_MAX_INPUTS.min(max_inputs))
            {
                debug!(
                    "select_for_disclosure({instrument}): funding from {} dust holding(s) (< {threshold}), no rung",
                    picks.len()
                );
                return Some(picks);
            }
        }

        let Some(mut picks) = select_from(&selectable, target, max_inputs) else {
            if blobs_missing {
                self.request_refresh();
            }
            return None;
        };

        // Dust merge: sweep sub-rung holdings into the rung-funded settle as
        // extra inputs (smallest first) so the change output consolidates
        // them. Only after coverage is met, never past max_inputs and never
        // more than DUST_MERGE_MAX_INPUTS dust inputs in one settle (coverage
        // picks below the threshold count against that budget too).
        if let Some(threshold) = dust_below {
            let picked: std::collections::HashSet<&str> =
                picks.iter().map(|h| h.contract_id.as_str()).collect();
            let dust_in_picks = picks.iter().filter(|h| h.amount < threshold).count();
            let dust: Vec<CachedHolding> = selectable
                .iter() // ascending by amount
                .filter(|h| h.amount < threshold && !picked.contains(h.contract_id.as_str()))
                .take(
                    DUST_MERGE_MAX_INPUTS
                        .saturating_sub(dust_in_picks)
                        .min(max_inputs.saturating_sub(picks.len())),
                )
                .cloned()
                .collect();
            if !dust.is_empty() {
                debug!(
                    "select_for_disclosure({instrument}): sweeping {} dust holding(s) (< {threshold}) for consolidation",
                    dust.len()
                );
                picks.extend(dust);
            }
        }
        Some(picks)
    }

    /// [`Self::select_for_disclosure_with`] retried on `poll` cadence until
    /// `deadline` — an empty selection is often a seconds-long gap (fresh
    /// proceeds blob-pending until the next ACS snapshot, holdings
    /// momentarily reserved), not depletion. Shared by the taker pay/fee
    /// legs; the LP confirm path runs its own loop interleaved with the
    /// on-demand split kick.
    #[allow(clippy::too_many_arguments)]
    pub async fn select_for_disclosure_until(
        &self,
        instrument: &InstrumentKey,
        amount: Decimal,
        max_inputs: usize,
        is_cc: bool,
        include_reserve: bool,
        deadline: Instant,
        poll: Duration,
    ) -> Option<Vec<CachedHolding>> {
        let mut picks = self
            .select_for_disclosure_with(instrument, amount, max_inputs, is_cc, include_reserve)
            .await;
        while picks.is_none() && Instant::now() < deadline {
            tokio::time::sleep(poll).await;
            picks = self
                .select_for_disclosure_with(instrument, amount, max_inputs, is_cc, include_reserve)
                .await;
        }
        picks
    }

    /// Reserve holdings for a V2 quote (all-or-nothing).
    pub async fn reserve_v2(
        &self,
        contract_ids: &[String],
        quote_id: &str,
        expires_at: Instant,
    ) -> bool {
        self.reserve_with_kind(
            contract_ids,
            ReservationKind::V2Quote {
                quote_id: quote_id.to_string(),
                expires_at,
            },
        )
        .await
    }

    /// Reserve holdings for a split job (all-or-nothing).
    pub async fn reserve_split(&self, contract_ids: &[String], job_id: &str) -> bool {
        self.reserve_with_kind(
            contract_ids,
            ReservationKind::Split {
                job_id: job_id.to_string(),
            },
        )
        .await
    }

    async fn reserve_with_kind(&self, contract_ids: &[String], kind: ReservationKind) -> bool {
        let now = Instant::now();
        let consumed = self.consumed.read().await;
        let mut reserved = self.reserved.write().await;

        for cid in contract_ids {
            if consumed.contains_key(cid) {
                debug!("Cannot reserve {}: already consumed", cid);
                return false;
            }
            if let Some(entry) = reserved.get(cid)
                && !entry.is_expired(now)
            {
                debug!("Cannot reserve {}: already reserved ({:?})", cid, entry.kind);
                return false;
            }
        }

        for cid in contract_ids {
            reserved.insert(
                cid.clone(),
                ReservedEntry {
                    kind: kind.clone(),
                    reserved_at: now,
                },
            );
        }
        debug!("Reserved {} holdings ({:?})", contract_ids.len(), kind);
        true
    }

    /// Restore a V2 reservation from saved state (restart inside the signed
    /// validity window). Unconditional — the cids may not be in `available`
    /// yet (first ACS refresh hasn't run); the reservation must exist BEFORE it.
    pub async fn restore_v2_reservation(
        &self,
        contract_ids: &[String],
        quote_id: &str,
        expires_at: Instant,
    ) {
        let now = Instant::now();
        let mut reserved = self.reserved.write().await;
        for cid in contract_ids {
            reserved.insert(
                cid.clone(),
                ReservedEntry {
                    kind: ReservationKind::V2Quote {
                        quote_id: quote_id.to_string(),
                        expires_at,
                    },
                    reserved_at: now,
                },
            );
        }
    }

    /// The quote_id of an unexpired V2 reservation on `cid`, if any.
    pub async fn v2_reservation_quote(&self, cid: &str) -> Option<String> {
        let now = Instant::now();
        let reserved = self.reserved.read().await;
        match reserved.get(cid) {
            Some(entry) if !entry.is_expired(now) => match &entry.kind {
                ReservationKind::V2Quote { quote_id, .. } => Some(quote_id.clone()),
                _ => None,
            },
            _ => None,
        }
    }

    /// Mark holdings as consumed (after a committed transaction or an observed
    /// archive). Moves them from reserved to consumed.
    pub async fn mark_consumed(&self, contract_ids: &[String], reason: &str) {
        let now = Instant::now();
        let mut consumed = self.consumed.write().await;
        let mut reserved = self.reserved.write().await;
        for cid in contract_ids {
            reserved.remove(cid);
            consumed.insert(
                cid.clone(),
                ConsumedEntry {
                    reason: reason.to_string(),
                    consumed_at: now,
                },
            );
        }
        debug!("Marked {} holdings as consumed ({})", contract_ids.len(), reason);
    }

    /// Release reservations (on failure / expiry / reject paths).
    pub async fn release_reservations(&self, contract_ids: &[String]) {
        let mut reserved = self.reserved.write().await;
        for cid in contract_ids {
            reserved.remove(cid);
        }
        debug!("Released {} holding reservations", contract_ids.len());
    }

    /// Keep the inputs of a failed transaction reserved until a complete refresh that starts
    /// later shows which are left. If it `may_commit` all the same, those that are left stay
    /// reserved for [`UNSETTLED_AT_LEAST_SECS`]. One that is spent, or reserved for something
    /// else, stays so.
    pub async fn hold_until_refresh(&self, contract_ids: &[String], may_commit: bool) {
        let now = Instant::now();
        let consumed = self.consumed.read().await;
        let mut reserved = self.reserved.write().await;
        for cid in contract_ids {
            let taken = reserved.get(cid).is_some_and(|r| {
                !r.is_expired(now) && !matches!(r.kind, ReservationKind::Split { .. })
            });
            if !taken && !consumed.contains_key(cid) {
                let kind = ReservationKind::Unsettled { may_commit };
                reserved.insert(cid.clone(), ReservedEntry { kind, reserved_at: now });
            }
        }
        debug!("Holding {} inputs of a failed transaction (may still commit: {may_commit})", contract_ids.len());
        self.request_refresh();
    }

    /// Add newly created holdings (own tx results / updates watcher); one already spent is
    /// skipped, as contract ids are not reused. Asks for a refresh when one comes without the
    /// blob that it needs here.
    pub async fn add_created(&self, holdings: Vec<CachedHolding>) {
        if holdings.is_empty() {
            return;
        }
        let mut available = self.available.write().await;
        let consumed = self.consumed.read().await;
        let mut added = 0usize;
        let mut blobs_missing = false;
        for mut h in holdings {
            if consumed.contains_key(&h.contract_id) {
                continue;
            }
            if let Some(known) = available.get(&h.contract_id) {
                h.keep_known(known);
            }
            blobs_missing |= h.created_event_blob.is_none();
            available.insert(h.contract_id.clone(), h);
            added = added.saturating_add(1);
        }
        debug!("Added {} newly created holdings to cache", added);
        if blobs_missing && self.need().blobs {
            self.request_refresh();
        }
    }

    /// Drop expired reservations (called periodically by the ACS worker).
    pub async fn cleanup_expired_reservations(&self) {
        let now = Instant::now();
        let mut reserved = self.reserved.write().await;
        let before = reserved.len();
        reserved.retain(|_, entry| !entry.is_expired(now));
        let removed = before.saturating_sub(reserved.len());
        if removed > 0 {
            info!("Cleaned up {} expired holding reservations", removed);
        }
        shrink_map_if_oversized(&mut reserved);
    }

    /// Total available amount for one instrument, excluding consumed and
    /// excluding unexpired **V2** reservations (their outflow is committed —
    /// design §5.5 step 7: an amount must be excluded from availability exactly
    /// once). V1/Split reservations stay counted: those holdings are still on
    /// the ledger and their commitments are tracked by the LiquidityManager.
    pub async fn total_available_amount(&self, instrument: &str) -> Decimal {
        let now = Instant::now();
        let available = self.available.read().await;
        let consumed = self.consumed.read().await;
        let reserved = self.reserved.read().await;
        let amounts = available
            .values()
            .filter(|h| h.instrument == instrument)
            .filter(|h| !consumed.contains_key(&h.contract_id))
            .filter(|h| match reserved.get(&h.contract_id) {
                Some(entry) if !entry.is_expired(now) => {
                    !matches!(entry.kind, ReservationKind::V2Quote { .. })
                }
                _ => true,
            })
            .map(|h| h.amount);
        total_or_max(instrument, amounts)
    }

    /// Total amount [`Self::select_for_disclosure_with`] could actually cover
    /// right now: selectable (fresh, unconsumed, unreserved, splitter reserve
    /// per `include_reserve`) AND blob-ready, counting only the largest
    /// `max_inputs` holdings (selection is input-capped, so a fragmented
    /// cache must not report coverage the selection cannot assemble). Lets a
    /// caller size work against the cache's spendable view instead of a
    /// server-side balance that still counts reserved/blob-pending/stale
    /// holdings.
    pub async fn selectable_blob_ready_total(
        &self,
        instrument: &str,
        max_inputs: usize,
        include_reserve: bool,
    ) -> Decimal {
        let now = Instant::now();
        let available = self.available.read().await;
        let consumed = self.consumed.read().await;
        let reserved = self.reserved.read().await;
        let splitter_cid = if !include_reserve && self.splitter_reserve_enabled {
            Self::splitter_reserve_cid(&available, &consumed, now, instrument)
        } else {
            None
        };
        let mut amounts: Vec<Decimal> = available
            .values()
            .filter(|h| h.instrument == instrument)
            .filter(|h| now.saturating_duration_since(h.discovered_at).as_secs() <= AVAILABLE_TTL_SECS)
            .filter(|h| !consumed.contains_key(&h.contract_id))
            .filter(|h| match reserved.get(&h.contract_id) {
                Some(entry) => entry.is_expired(now),
                None => true,
            })
            .filter(|h| Some(&h.contract_id) != splitter_cid.as_ref())
            .filter(|h| h.created_event_blob.is_some())
            .map(|h| h.amount)
            .collect();
        amounts.sort_unstable_by(|a, b| b.cmp(a));
        total_or_max(instrument, amounts.into_iter().take(max_inputs))
    }

    /// Contract-ids that WOULD be selectable for disclosure (fresh, unconsumed,
    /// no unexpired reservation, splitter reserve honored per `include_reserve`)
    /// EXCEPT their `created_event_blob` is still `None` — watcher-/own-tx-
    /// discovered outputs awaiting blob backfill. The atomic layer re-fetches
    /// these via a targeted GetAtomicContracts so a cold cache self-heals
    /// instead of waiting for the 30s ACS cycle. Largest-first, capped at 100
    /// (the settle-side input cap) to bound the fetch body.
    pub async fn blob_pending_cids(&self, instrument: &str, include_reserve: bool) -> Vec<String> {
        let now = Instant::now();
        let available = self.available.read().await;
        let consumed = self.consumed.read().await;
        let reserved = self.reserved.read().await;
        let splitter_cid = if !include_reserve && self.splitter_reserve_enabled {
            Self::splitter_reserve_cid(&available, &consumed, now, instrument)
        } else {
            None
        };
        let mut pending: Vec<&CachedHolding> = available
            .values()
            .filter(|h| h.instrument == instrument)
            .filter(|h| now.saturating_duration_since(h.discovered_at).as_secs() <= AVAILABLE_TTL_SECS)
            .filter(|h| !consumed.contains_key(&h.contract_id))
            .filter(|h| match reserved.get(&h.contract_id) {
                Some(entry) => entry.is_expired(now),
                None => true,
            })
            .filter(|h| Some(&h.contract_id) != splitter_cid.as_ref())
            .filter(|h| h.created_event_blob.is_none())
            .collect();
        pending.sort_unstable_by_key(|h| std::cmp::Reverse(h.amount));
        pending.into_iter().take(100).map(|h| h.contract_id.clone()).collect()
    }

    /// Cache statistics for one instrument: (available, consumed, reserved, selectable).
    pub async fn stats(&self, instrument: &str) -> (usize, usize, usize, usize) {
        let now = Instant::now();
        let available = self.available.read().await;
        let consumed = self.consumed.read().await;
        let reserved = self.reserved.read().await;

        let avail_count = available
            .values()
            .filter(|h| h.instrument == instrument)
            .count();
        let selectable = available
            .values()
            .filter(|h| h.instrument == instrument)
            .filter(|h| {
                if now.saturating_duration_since(h.discovered_at).as_secs() > AVAILABLE_TTL_SECS {
                    return false;
                }
                if consumed.contains_key(&h.contract_id) {
                    return false;
                }
                if let Some(entry) = reserved.get(&h.contract_id)
                    && !entry.is_expired(now)
                {
                    return false;
                }
                true
            })
            .count();

        (avail_count, consumed.len(), reserved.len(), selectable)
    }

    /// Per-holding amounts for one instrument, for the LIQUIDITY histogram log.
    /// Returns `(total, reserved, [(amount, is_reserved)])` over available −
    /// consumed holdings (age-agnostic — reserved holdings are still on-ledger
    /// so they belong in the total, flagged). `is_reserved` = an unexpired
    /// reservation of any kind holds the cid (mirrors the `stats()` filters).
    pub async fn holdings_for_instrument(
        &self,
        instrument: &str,
    ) -> (usize, usize, Vec<(Decimal, bool)>) {
        let now = Instant::now();
        let available = self.available.read().await;
        let consumed = self.consumed.read().await;
        let reserved = self.reserved.read().await;

        let mut out: Vec<(Decimal, bool)> = Vec::new();
        let mut reserved_count = 0usize;
        for h in available.values() {
            if h.instrument != instrument {
                continue;
            }
            if consumed.contains_key(&h.contract_id) {
                continue;
            }
            let is_reserved = matches!(
                reserved.get(&h.contract_id),
                Some(entry) if !entry.is_expired(now)
            );
            if is_reserved {
                reserved_count = reserved_count.saturating_add(1);
            }
            out.push((h.amount, is_reserved));
        }
        (out.len(), reserved_count, out)
    }

    /// Look up a cached holding by contract id.
    pub async fn get(&self, cid: &str) -> Option<CachedHolding> {
        self.available.read().await.get(cid).cloned()
    }
}

/// Sum of holding amounts, or `Decimal::MAX` with a warning when it overflows.
fn total_or_max(instrument: &str, amounts: impl IntoIterator<Item = Decimal>) -> Decimal {
    dec_sum(amounts).unwrap_or_else(|| {
        warn!("{instrument}: holdings total exceeds the Decimal range; reporting the maximum");
        Decimal::MAX
    })
}

/// Smallest-single-fit, else greedy largest-first (capped) + tighten-last.
fn select_from(
    selectable_asc: &[CachedHolding],
    target: Decimal,
    max_inputs: usize,
) -> Option<Vec<CachedHolding>> {
    // Smallest single holding covering the target (ascending scan).
    for h in selectable_asc {
        if h.amount >= target {
            return Some(vec![h.clone()]);
        }
    }

    // Greedy largest-first, capped at max_inputs.
    let mut picks: Vec<CachedHolding> = Vec::new();
    let mut total = Decimal::ZERO;
    for h in selectable_asc.iter().rev() {
        if picks.len() >= max_inputs {
            break;
        }
        picks.push(h.clone());
        total = total.checked_add(h.amount)?;
        if total >= target {
            break;
        }
    }
    if total < target {
        return None;
    }

    // Tighten-last: replace the last (smallest) pick with the smallest single
    // holding covering the residual — near-optimal at minimal count.
    let replacement = match picks.split_last() {
        Some((last, rest)) if !rest.is_empty() => total
            .checked_sub(last.amount)
            .and_then(|others| target.checked_sub(others))
            .and_then(|residual| {
                let picked_cids: std::collections::HashSet<&str> =
                    rest.iter().map(|h| h.contract_id.as_str()).collect();
                selectable_asc
                    .iter()
                    .find(|h| h.amount >= residual && !picked_cids.contains(h.contract_id.as_str()))
                    .cloned()
            }),
        _ => None,
    };
    if let (Some(replacement), Some(last)) = (replacement, picks.last_mut()) {
        *last = replacement;
    }

    Some(picks)
}

/// Releases reserved holdings when dropped, also on unwind or cancellation,
/// unless `disarm` hands them back first.
pub(crate) struct ReservationGuard {
    cache: Arc<HoldingsCache>,
    cids: Vec<String>,
}

impl ReservationGuard {
    pub(crate) fn new(cache: Arc<HoldingsCache>, cids: Vec<String>) -> Self {
        Self { cache, cids }
    }

    pub(crate) fn cids(&self) -> &[String] {
        &self.cids
    }

    /// The reserved ids; the caller now settles the reservation itself.
    pub(crate) fn disarm(mut self) -> Vec<String> {
        std::mem::take(&mut self.cids)
    }
}

impl Drop for ReservationGuard {
    fn drop(&mut self) {
        if self.cids.is_empty() {
            return;
        }
        let cache = Arc::clone(&self.cache);
        let cids = std::mem::take(&mut self.cids);
        let _ = agent_logic::supervise::try_spawn("reservation release", async move {
            cache.release_reservations(&cids).await;
        });
    }
}

// ============================================================================
// CcView — the legacy AmuletCache surface (CC pool only)
// ============================================================================

/// CC-scoped handle over the shared [`HoldingsCache`], exposing the exact
/// legacy `AmuletCache` async method surface so v1 call sites migrate by
/// renaming only.
#[derive(Clone)]
pub struct CcView(Arc<HoldingsCache>);

impl CcView {
    pub fn inner(&self) -> &Arc<HoldingsCache> {
        &self.0
    }

    fn amulet_to_holding(a: CachedAmulet) -> CachedHolding {
        CachedHolding {
            contract_id: a.contract_id,
            template_id: TEMPLATE_AMULET.to_string(),
            instrument: CC_INSTRUMENT.to_string(),
            amount: a.amount,
            created_event_blob: None,
            synchronizer_id: String::new(),
            created_at_micros: None,
            discovered_at: a.discovered_at,
        }
    }

    fn holding_to_amulet(h: CachedHolding) -> CachedAmulet {
        CachedAmulet {
            contract_id: h.contract_id,
            amount: h.amount,
            discovered_at: h.discovered_at,
        }
    }

    /// CC-only ACS refresh (fallback path — the multi-instrument
    /// refresh in acs_worker is the primary feed) from a read that began at
    /// `snapshot_start`. Merge semantics: only the CC portion of the pool is replaced.
    pub async fn refresh_from_acs(&self, amulets: Vec<CachedAmulet>, snapshot_start: Instant) {
        let holdings: Vec<CachedHolding> = amulets.into_iter().map(Self::amulet_to_holding).collect();
        // CC-only snapshot: preserve every non-CC entry regardless of age.
        let non_cc: Vec<CachedHolding> = {
            let available = self.0.available.read().await;
            available
                .values()
                .filter(|h| h.instrument != CC_INSTRUMENT)
                .cloned()
                .collect()
        };
        let mut all = holdings;
        all.extend(non_cc);
        self.0.refresh_from_acs_snapshot(all, snapshot_start).await;
    }

    /// Selectable CC amulets, ascending by amount. Excludes the splitter
    /// reserve when it is enabled — use
    /// [`Self::get_selectable_amulets_incl_reserve`] for the v1 fail-open retry.
    pub async fn get_selectable_amulets(&self) -> Vec<CachedAmulet> {
        self.0
            .get_selectable(CC_INSTRUMENT, true)
            .await
            .into_iter()
            .map(Self::holding_to_amulet)
            .collect()
    }

    /// The CC dust-merge threshold (smallest CC ladder rung), or `None` when no
    /// CC ladder is configured. CC amulets below it are sub-rung dust the merge
    /// worker may consolidate; those at/above it are ladder rungs it must not
    /// touch (see `merge_worker`).
    pub async fn dust_threshold(&self) -> Option<Decimal> {
        self.0.dust_threshold(CC_INSTRUMENT).await
    }

    /// Selectable CC amulets INCLUDING the splitter reserve. v1 fail-open: if
    /// a selection over `get_selectable_amulets` fails, retry over this set —
    /// v1 settle success outranks splitter-reserve preservation.
    pub async fn get_selectable_amulets_incl_reserve(&self) -> Vec<CachedAmulet> {
        self.0
            .get_selectable(CC_INSTRUMENT, false)
            .await
            .into_iter()
            .map(Self::holding_to_amulet)
            .collect()
    }

    pub async fn reserve(&self, contract_ids: &[String], payment_id: &str) -> bool {
        self.0
            .reserve_with_kind(
                contract_ids,
                ReservationKind::V1Payment {
                    payment_id: payment_id.to_string(),
                },
            )
            .await
    }

    pub async fn mark_consumed(&self, contract_ids: &[String], reason: &str) {
        self.0.mark_consumed(contract_ids, reason).await
    }

    pub async fn release_reservations(&self, contract_ids: &[String]) {
        self.0.release_reservations(contract_ids).await
    }

    pub async fn add_created_amulets(&self, amulets: Vec<CachedAmulet>) {
        self.0
            .add_created(amulets.into_iter().map(Self::amulet_to_holding).collect())
            .await
    }

    pub async fn cleanup_expired_reservations(&self) {
        self.0.cleanup_expired_reservations().await
    }

    pub async fn total_available_amount(&self) -> Decimal {
        self.0.total_available_amount(CC_INSTRUMENT).await
    }

    pub async fn stats(&self) -> (usize, usize, usize, usize) {
        self.0.stats(CC_INSTRUMENT).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn holding_at(
        cid: &str,
        instrument: &str,
        amount: &str,
        blob: bool,
        discovered_at: Instant,
    ) -> CachedHolding {
        CachedHolding {
            contract_id: cid.to_string(),
            template_id: if instrument == CC_INSTRUMENT {
                TEMPLATE_AMULET.to_string()
            } else {
                TEMPLATE_HOLDING.to_string()
            },
            instrument: instrument.to_string(),
            amount: amount.parse().unwrap(),
            created_event_blob: blob.then(|| Arc::<str>::from(format!("blob-{cid}"))),
            synchronizer_id: "sync::1".to_string(),
            created_at_micros: None,
            discovered_at,
        }
    }

    fn holding(cid: &str, instrument: &str, amount: &str, blob: bool) -> CachedHolding {
        holding_at(cid, instrument, amount, blob, Instant::now())
    }

    /// An Instant `AVAILABLE_TTL_SECS`+20s in the past, or `None` when the
    /// platform's monotonic clock is too young (freshly-booted machine).
    fn stale_instant() -> Option<Instant> {
        Instant::now().checked_sub(std::time::Duration::from_secs(AVAILABLE_TTL_SECS + 20))
    }

    const USDC: &str = "reg::USDC";

    // A watcher entry or a CC-only read has no blobs; a known one must outlive both
    #[tokio::test]
    async fn a_known_blob_is_never_lost() {
        let cache = HoldingsCache::new(false);
        let seen = Instant::now();
        let known = |cid| CachedHolding { created_at_micros: Some(7), ..holding_at(cid, CC_INSTRUMENT, "10", true, seen) };
        cache.add_created(vec![known("a"), known("b")]).await;
        let bare = |cid: &str, at| CachedAmulet { contract_id: cid.into(), amount: Decimal::TEN, discovered_at: at };
        let again = seen + std::time::Duration::from_secs(1);
        cache.cc().add_created_amulets(vec![bare("a", again)]).await;
        let read = seen + std::time::Duration::from_secs(2);
        cache.cc().refresh_from_acs(vec![bare("a", read), bare("b", read)], read).await;
        for cid in ["a", "b"] {
            let h = cache.get(cid).await.unwrap();
            assert_eq!(h.created_event_blob, known(cid).created_event_blob, "{cid}");
            assert_eq!((h.created_at_micros, h.synchronizer_id.as_str()), (Some(7), "sync::1"), "{cid}");
            assert_eq!(h.discovered_at, read, "{cid} counts as seen again");
        }

        // A complete entry replaces a bare one, and keeps the time that it does not know itself
        let cache = HoldingsCache::new(false);
        let timed = CachedHolding { created_at_micros: Some(9), ..holding("c", USDC, "5", false) };
        cache.add_created(vec![timed]).await;
        cache.refresh_from_acs_snapshot(vec![holding("c", USDC, "5", true)], Instant::now()).await;
        let c = cache.get("c").await.unwrap();
        assert_eq!((c.created_event_blob.as_deref(), c.created_at_micros), (Some("blob-c"), Some(9)));
    }

    #[tokio::test]
    async fn what_is_missing_or_changed_asks_for_a_refresh() {
        let cache = HoldingsCache::new(false);
        assert!(!cache.take_refresh_request());

        cache.add_created(vec![holding("a", USDC, "10", true)]).await;
        assert!(!cache.take_refresh_request(), "nothing is missing");
        cache.add_created(vec![holding("b", USDC, "10", false)]).await;
        assert!(cache.take_refresh_request(), "a new holding without its blob");
        assert!(!cache.take_refresh_request(), "a request is taken once");

        let usdc = USDC.to_string();
        assert!(cache.select_for_disclosure(&usdc, Decimal::from(5), 20, true).await.is_some());
        assert!(!cache.take_refresh_request());
        assert!(cache.select_for_disclosure(&usdc, Decimal::from(15), 20, true).await.is_none());
        assert!(cache.take_refresh_request(), "the blob of b would do");

        cache.record_pending_split(USDC, &[(Decimal::from(3), 1)]).await;
        assert!(cache.take_refresh_request(), "a split or merge");

        let result = orderbook_proto::ledger::ExecuteTransactionResponse::default();
        crate::payment_queue::process_tx_result(&cache.cc(), &["a".to_string()], &result).await;
        assert!(cache.take_refresh_request(), "an own payment");

        cache.set_need(HoldingsNeed::cc());
        cache.add_created(vec![holding("c", CC_INSTRUMENT, "10", false)]).await;
        assert!(!cache.take_refresh_request(), "an agent that discloses nothing misses no blob");
    }

    async fn free(cache: &HoldingsCache, instrument: &str) -> Vec<String> {
        let mut cids: Vec<String> =
            cache.get_selectable(instrument, false).await.into_iter().map(|h| h.contract_id).collect();
        cids.sort();
        cids
    }

    // The inputs of a failed transaction used to be marked as spent, or freed, before anyone knew
    #[tokio::test]
    async fn inputs_of_a_failed_transaction_stay_held_until_a_later_complete_refresh() {
        let cache = HoldingsCache::new(false);
        let cids = ["a".to_string(), "b".to_string()];
        let seen = |at: Instant| vec![holding_at("a", USDC, "10", true, at), holding_at("b", USDC, "20", true, at)];
        cache.refresh_from_acs_snapshot(seen(Instant::now()), Instant::now()).await;
        assert!(cache.reserve_split(&cids, "merge").await);
        let before = Instant::now();
        std::thread::sleep(Duration::from_millis(2));
        cache.hold_until_refresh(&cids, true).await;

        // A read that began before the failure proves nothing, nor does a later one of Canton Coin
        // alone, which keeps the older entries of the tokens
        cache.refresh_from_acs_snapshot(seen(before), before).await;
        cache.refresh_from_acs_snapshot(seen(before), Instant::now()).await;
        cache.cleanup_expired_reservations().await;
        assert!(free(&cache, USDC).await.is_empty());
        assert!(!cache.reserve_v2(&cids, "q", Instant::now() + Duration::from_secs(60)).await);

        // A later one without `a`: it is gone. The transaction can still spend `b`, for a while
        let refresh = async || {
            let later = Instant::now();
            cache.refresh_from_acs_snapshot(vec![holding_at("b", USDC, "20", true, later)], later).await;
        };
        refresh().await;
        assert!(free(&cache, USDC).await.is_empty());
        assert_eq!(cache.stats(USDC).await.2, 1, "only `b` stays reserved");
        for (held_for, is_free) in [(UNSETTLED_AT_LEAST_SECS - 10, false), (UNSETTLED_AT_LEAST_SECS, true)] {
            let reserved_at = Instant::now().checked_sub(Duration::from_secs(held_for)).expect("a clock that began before");
            if let Some(held) = cache.reserved.write().await.get_mut("b") {
                held.reserved_at = reserved_at;
            }
            refresh().await;
            assert_eq!(free(&cache, USDC).await == ["b"], is_free, "after {held_for} s");
        }
        assert_eq!(cache.stats(USDC).await.2, 0, "nothing stays reserved");
    }

    #[test]
    fn a_hold_outlasts_a_split_reservation_but_ends_without_any_refresh() {
        let now = Instant::now();
        let held = ReservedEntry { kind: ReservationKind::Unsettled { may_commit: true }, reserved_at: now };
        assert!(!held.is_expired(now + Duration::from_secs(SPLIT_RESERVATION_TTL_SECS * 2)));
        assert!(held.is_expired(now + Duration::from_secs(3601)));
    }

    // While a slow merge ran, its reservation can have ended and an input backs a quote by now
    #[tokio::test]
    async fn a_hold_leaves_spent_inputs_and_those_of_a_quote_alone() {
        let cache = HoldingsCache::new(false);
        let cids = ["spent".to_string(), "quoted".to_string(), "merging".to_string()];
        cache.add_created(cids.iter().map(|cid| holding(cid, USDC, "10", true)).collect()).await;
        cache.mark_consumed(&cids[..1], "u").await;
        assert!(cache.reserve_v2(&cids[1..2], "q", Instant::now() + Duration::from_secs(60)).await);
        assert!(cache.reserve_split(&cids[2..], "merge").await);
        cache.hold_until_refresh(&cids, false).await;
        assert_eq!(cache.v2_reservation_quote("quoted").await.as_deref(), Some("q"));
        assert_eq!(cache.stats(USDC).await, (3, 1, 2, 0));
    }

    #[tokio::test]
    async fn select_single_fit() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding("a", USDC, "10", true),
                holding("b", USDC, "50", true),
                holding("c", USDC, "100", true),
                holding("reserve", USDC, "1000", true),
            ])
            .await;
        // smallest single covering 40 is "b" (50); "reserve" (largest) excluded
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "40".parse().unwrap(), 20, false)
            .await
            .unwrap();
        assert_eq!(picks.len(), 1);
        assert_eq!(picks[0].contract_id, "b");
    }

    #[tokio::test]
    async fn select_multi_with_tighten() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding("a", USDC, "10", true),
                holding("b", USDC, "20", true),
                holding("c", USDC, "60", true),
                holding("d", USDC, "70", true),
                holding("reserve", USDC, "10000", true),
            ])
            .await;
        // target 100 > any single (reserve excluded). Greedy largest-first:
        // d(70) + c(60) = 130 >= 100. Tighten-last: residual = 100 - 70 = 30
        // → smallest single >= 30 that isn't d → c(60) stays (a=10, b=20 too small).
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "100".parse().unwrap(), 20, false)
            .await
            .unwrap();
        let cids: Vec<&str> = picks.iter().map(|h| h.contract_id.as_str()).collect();
        assert_eq!(cids, vec!["d", "c"]);

        // target 75: greedy d(70) + a? no — largest-first: d(70), then c(60)
        // total 130 >= 75 after two picks... tighten: residual = 75 - 70 = 5 →
        // smallest single >= 5 that isn't d → a(10). Final: d + a.
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "75".parse().unwrap(), 20, false)
            .await
            .unwrap();
        let cids: Vec<&str> = picks.iter().map(|h| h.contract_id.as_str()).collect();
        assert_eq!(cids, vec!["d", "a"]);
    }

    #[tokio::test]
    async fn select_respects_cap_and_insufficiency() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding("a", USDC, "10", true),
                holding("b", USDC, "10", true),
                holding("c", USDC, "10", true),
                holding("reserve", USDC, "10000", true),
            ])
            .await;
        // cap 2 → max coverage 20 < 25 → None (reserve never fail-opens for V2)
        assert!(cache
            .select_for_disclosure(&USDC.to_string(), "25".parse().unwrap(), 2, false)
            .await
            .is_none());
        // cap 3 → 30 >= 25
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "25".parse().unwrap(), 3, false)
            .await
            .unwrap();
        assert_eq!(picks.len(), 3);
    }

    #[tokio::test]
    async fn dust_merge_appends_sub_rung_holdings_up_to_cap() {
        let cache = HoldingsCache::new(true);
        cache
            .set_dust_thresholds(
                [(USDC.to_string(), "15".parse().unwrap())].into_iter().collect(),
            )
            .await;
        cache
            .add_created(vec![
                holding("reserve", USDC, "1000", true), // splitter reserve — excluded
                holding("rung", USDC, "25", true),      // covers the target alone
                holding("dust1", USDC, "0.5", true),
                holding("dust2", USDC, "3", true),
                holding("dust3", USDC, "7", true),
                holding("dust-noblob", USDC, "1", false), // blob-pending — never swept
            ])
            .await;

        // Coverage from "rung", then dust ascending up to the cap.
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "20".parse().unwrap(), 4, false)
            .await
            .unwrap();
        let cids: Vec<&str> = picks.iter().map(|h| h.contract_id.as_str()).collect();
        assert_eq!(cids[0], "rung");
        assert_eq!(&cids[1..], &["dust1", "dust2", "dust3"]);

        // Cap respected: max_inputs 2 → coverage + one dust only.
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "20".parse().unwrap(), 2, false)
            .await
            .unwrap();
        assert_eq!(picks.len(), 2);

        // No threshold configured → no sweep.
        cache.set_dust_thresholds(Default::default()).await;
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "20".parse().unwrap(), 4, false)
            .await
            .unwrap();
        assert_eq!(picks.len(), 1);
    }

    /// The dust budget binds before `max_inputs` does: a one-input settle with
    /// a deep dust pile must not pad out to the funding cap (that inflated a
    /// real settle's disclosed contracts to 100 and blew the request size).
    #[tokio::test]
    async fn dust_merge_is_capped_at_dust_budget() {
        let cache = HoldingsCache::new(true);
        cache
            .set_dust_thresholds(
                [(USDC.to_string(), "15".parse().unwrap())].into_iter().collect(),
            )
            .await;
        let mut holdings = vec![
            holding("reserve", USDC, "1000", true), // splitter reserve — excluded
            holding("rung", USDC, "25", true),      // covers the target alone
        ];
        // 20 dust holdings at 0.1 .. 2.0 — all under the 15 threshold, and
        // ascending in cid order so the expected sweep is easy to state.
        for i in 1..=20 {
            holdings.push(holding(
                &format!("dust{i:02}"),
                USDC,
                &format!("{}", Decimal::new(i, 1)),
                true,
            ));
        }
        cache.add_created(holdings).await;

        // max_inputs is the full protocol bound; the dust budget is what binds.
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "20".parse().unwrap(), 100, false)
            .await
            .unwrap();
        assert_eq!(picks.len(), 1 + DUST_MERGE_MAX_INPUTS);
        let cids: Vec<&str> = picks.iter().map(|h| h.contract_id.as_str()).collect();
        assert_eq!(cids[0], "rung");
        // The budget's worth of smallest dust, ascending.
        let expected: Vec<String> =
            (1..=DUST_MERGE_MAX_INPUTS).map(|i| format!("dust{i:02}")).collect();
        assert_eq!(&cids[1..], expected.as_slice());

        // A max_inputs tighter than the dust budget still wins.
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "20".parse().unwrap(), 4, false)
            .await
            .unwrap();
        assert_eq!(picks.len(), 4);
    }

    /// Dust that can cover the target within the dust budget funds the settle
    /// outright: fewest dust holdings that fit, no rung broken, and remaining
    /// dust is NOT padded in on top.
    #[tokio::test]
    async fn dust_only_coverage_skips_rung() {
        let cache = HoldingsCache::new(true);
        cache
            .set_dust_thresholds(
                [(USDC.to_string(), "15".parse().unwrap())].into_iter().collect(),
            )
            .await;
        cache
            .add_created(vec![
                holding("reserve", USDC, "1000", true), // splitter reserve — excluded
                holding("rung", USDC, "25", true),      // would cover alone — must NOT be used
                holding("d9", USDC, "9", true),
                holding("d8", USDC, "8", true),
                holding("d7", USDC, "7", true),
                holding("d1", USDC, "1", true),
            ])
            .await;

        // Greedy largest-first over dust: 9 + 8 + 7 = 24 >= 20. Three dust
        // holdings, no rung, and d1 is not swept in (minimal count).
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "20".parse().unwrap(), 10, false)
            .await
            .unwrap();
        let cids: Vec<&str> = picks.iter().map(|h| h.contract_id.as_str()).collect();
        assert_eq!(cids, vec!["d9", "d8", "d7"]);
    }

    /// A single dust holding covering the target is the whole selection —
    /// one input, no consolidation sweep appended.
    #[tokio::test]
    async fn dust_only_single_fit_is_minimal() {
        let cache = HoldingsCache::new(true);
        cache
            .set_dust_thresholds(
                [(USDC.to_string(), "15".parse().unwrap())].into_iter().collect(),
            )
            .await;
        cache
            .add_created(vec![
                holding("reserve", USDC, "1000", true), // splitter reserve — excluded
                holding("rung", USDC, "25", true),
                holding("d05", USDC, "0.5", true),
                holding("d3", USDC, "3", true),
                holding("d7", USDC, "7", true),
            ])
            .await;

        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "5".parse().unwrap(), 10, false)
            .await
            .unwrap();
        let cids: Vec<&str> = picks.iter().map(|h| h.contract_id.as_str()).collect();
        assert_eq!(cids, vec!["d7"]);
    }

    /// max_inputs binds the dust-first attempt too: when dust can't cover
    /// within min(budget, max_inputs), selection falls back to the smallest
    /// covering rung plus a sweep within the remaining headroom.
    #[tokio::test]
    async fn dust_only_respects_max_inputs() {
        let cache = HoldingsCache::new(true);
        cache
            .set_dust_thresholds(
                [(USDC.to_string(), "15".parse().unwrap())].into_iter().collect(),
            )
            .await;
        cache
            .add_created(vec![
                holding("reserve", USDC, "1000", true), // splitter reserve — excluded
                holding("rung", USDC, "25", true),
                holding("d9", USDC, "9", true),
                holding("d8", USDC, "8", true),
                holding("d7", USDC, "7", true),
                holding("d1", USDC, "1", true),
            ])
            .await;

        // Dust cap min(budget, 2) = 2 → 9 + 8 = 17 < 20 → rung path, with
        // one sweep slot left for the smallest dust.
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "20".parse().unwrap(), 2, false)
            .await
            .unwrap();
        let cids: Vec<&str> = picks.iter().map(|h| h.contract_id.as_str()).collect();
        assert_eq!(cids, vec!["rung", "d1"]);
    }

    #[tokio::test]
    async fn splitter_reserve_excluded_for_v2_included_by_fail_open() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding("small", CC_INSTRUMENT, "5", true),
                holding("big", CC_INSTRUMENT, "500", true),
            ])
            .await;
        // V2: only "big" covers 100·1.02+1 but it IS the splitter reserve → None
        assert!(cache
            .select_for_disclosure(&CC_INSTRUMENT.to_string(), "100".parse().unwrap(), 20, true)
            .await
            .is_none());
        // v1 fail-open surface: excluded from the default set, present in _incl_reserve
        let cc = cache.cc();
        let without = cc.get_selectable_amulets().await;
        assert_eq!(without.len(), 1);
        assert_eq!(without[0].contract_id, "small");
        let with = cc.get_selectable_amulets_incl_reserve().await;
        assert_eq!(with.len(), 2);
    }

    #[tokio::test]
    async fn splitter_reserve_disabled_means_v1_unchanged() {
        let cache = HoldingsCache::new(false);
        cache
            .add_created(vec![
                holding("small", CC_INSTRUMENT, "5", true),
                holding("big", CC_INSTRUMENT, "500", true),
            ])
            .await;
        let cc = cache.cc();
        assert_eq!(cc.get_selectable_amulets().await.len(), 2);
    }

    #[tokio::test]
    async fn blob_pending_pick_returns_none() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding("a", USDC, "100", false), // blob-pending
                holding("reserve", USDC, "10000", true),
            ])
            .await;
        assert!(cache
            .select_for_disclosure(&USDC.to_string(), "50".parse().unwrap(), 20, false)
            .await
            .is_none());
    }

    #[tokio::test]
    async fn blob_pending_pick_falls_back_to_blob_ready_subset() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                // Smallest single fit for 50 — but blob-pending.
                holding("fresh", USDC, "100", false),
                holding("rung", USDC, "200", true),
                holding("reserve", USDC, "10000", true),
            ])
            .await;
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "50".parse().unwrap(), 20, false)
            .await
            .expect("blob-ready coverage exists");
        assert_eq!(
            picks.iter().map(|h| h.contract_id.as_str()).collect::<Vec<_>>(),
            vec!["rung"]
        );
    }

    #[tokio::test]
    async fn spend_reserve_selection_includes_the_largest_holding() {
        let cache = HoldingsCache::new(true);
        cache.add_created(vec![holding("only", USDC, "100", true)]).await;
        // Default view: the single holding IS the splitter reserve → None.
        assert!(cache
            .select_for_disclosure(&USDC.to_string(), "50".parse().unwrap(), 20, false)
            .await
            .is_none());
        // Taker view (spend_reserve): the party's own largest holding spends.
        let picks = cache
            .select_for_disclosure_with(&USDC.to_string(), "50".parse().unwrap(), 20, false, true)
            .await
            .expect("reserve included");
        assert_eq!(picks[0].contract_id, "only");
    }

    #[tokio::test]
    async fn v2_reservation_lifecycle() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding("a", USDC, "100", true),
                holding("b", USDC, "100", true),
                holding("reserve", USDC, "10000", true),
            ])
            .await;
        let expires = Instant::now() + std::time::Duration::from_secs(60);
        assert!(cache.reserve_v2(&["a".into()], "q1", expires).await);
        assert_eq!(cache.v2_reservation_quote("a").await.as_deref(), Some("q1"));
        // reserved cid is not selectable
        let picks = cache
            .select_for_disclosure(&USDC.to_string(), "50".parse().unwrap(), 20, false)
            .await
            .unwrap();
        assert_eq!(picks[0].contract_id, "b");
        // all-or-nothing: overlapping reserve fails
        assert!(!cache.reserve_v2(&["a".into(), "b".into()], "q2", expires).await);
        // V2-reserved amount excluded from availability totals (design §5.5 step 7)
        assert_eq!(
            cache.total_available_amount(USDC).await,
            "10100".parse::<Decimal>().unwrap()
        );
        cache.release_reservations(&["a".into()]).await;
        assert!(cache.v2_reservation_quote("a").await.is_none());
    }

    #[tokio::test]
    async fn refresh_merge_keeps_entries_discovered_after_snapshot() {
        let cache = HoldingsCache::new(false);
        let snapshot_start = Instant::now();
        // watcher discovers "new" AFTER the snapshot was taken
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        cache.add_created(vec![holding("new", USDC, "10", false)]).await;
        // snapshot (taken earlier) doesn't include "new"
        cache
            .refresh_from_acs_snapshot(vec![holding("old", USDC, "20", true)], snapshot_start)
            .await;
        let selectable = cache.get_selectable(USDC, false).await;
        let cids: std::collections::HashSet<&str> =
            selectable.iter().map(|h| h.contract_id.as_str()).collect();
        assert!(cids.contains("new"));
        assert!(cids.contains("old"));
    }

    // The refresh used to prune `consumed` before taking `available`, so one
    // cancelled in between made a spent holding selectable again
    #[tokio::test]
    async fn a_cancelled_snapshot_refresh_changes_nothing() {
        let cache = HoldingsCache::new(false);
        cache.add_created(vec![holding("spent", USDC, "10", true)]).await;
        cache.mark_consumed(&["spent".to_string()], "settled").await;
        {
            let _reader = cache.available.read().await;
            let refresh = cache.refresh_from_acs_snapshot(Vec::new(), Instant::now());
            let waited = tokio::time::timeout(std::time::Duration::from_millis(50), refresh).await;
            assert!(waited.is_err(), "the refresh waits for the reader and is then dropped");
        }
        assert!(cache.get_selectable(USDC, false).await.is_empty(), "the spent holding stays unselectable");
        cache.refresh_from_acs_snapshot(Vec::new(), Instant::now()).await;
        assert_eq!(cache.stats(USDC).await, (0, 0, 0, 0), "a finished refresh prunes both pools");
    }

    // A merge keeps the spent mark of an entry it keeps, so a total dated at a snapshot's
    // start cannot count a holding archived after a late report of it
    #[tokio::test]
    async fn a_merge_keeps_the_spent_mark_of_an_entry_it_keeps() {
        let cache = HoldingsCache::new(false);
        let snapshot_start = Instant::now();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        cache.add_created(vec![holding("x", USDC, "10", false)]).await;
        cache.mark_consumed(&["x".to_string()], "archived").await;
        cache.refresh_from_acs_snapshot(Vec::new(), snapshot_start).await;
        assert_eq!(cache.total_available_amount(USDC).await, Decimal::ZERO);
        assert!(cache.get_selectable(USDC, false).await.is_empty());
    }

    // Contract ids are not reused: a late report of a spent holding never brings it back
    #[tokio::test]
    async fn a_spent_holding_is_never_added_back() {
        let cache = HoldingsCache::new(false);
        cache.add_created(vec![holding("x", USDC, "10", true)]).await;
        cache.mark_consumed(&["x".to_string()], "allocated").await;
        let snapshot_start = Instant::now();
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        cache.add_created(vec![holding("x", USDC, "10", false)]).await;
        assert_eq!(cache.total_available_amount(USDC).await, Decimal::ZERO);
        cache.refresh_from_acs_snapshot(Vec::new(), snapshot_start).await;
        assert_eq!(cache.stats(USDC).await, (0, 0, 0, 0), "nothing of it is kept");
    }

    #[tokio::test]
    async fn count_in_band_counts_existence_not_usability() {
        let Some(stale_at) = stale_instant() else { return };
        let cache = HoldingsCache::new(true);
        let lo: Decimal = "100".parse().unwrap();
        let hi: Decimal = "200".parse().unwrap();
        cache
            .add_created(vec![
                holding("reserve", USDC, "10000", true), // splitter reserve — out of band anyway
                holding("fresh", USDC, "100", true),
                holding_at("stale", USDC, "150", true, stale_at), // TTL-stale: still EXISTS
                holding("quoted", USDC, "120", true),             // gets a live V2 reservation
                holding("spent", USDC, "110", true),              // marked consumed
                holding("noblob", USDC, "130", false),            // blob-pending: still exists
                holding("outband", USDC, "50", true),
            ])
            .await;
        cache
            .reserve_v2(
                &["quoted".to_string()],
                "q1",
                Instant::now() + std::time::Duration::from_secs(120),
            )
            .await;
        cache.mark_consumed(&["spent".to_string()], "settle").await;

        // stale + reserved + blob-pending count (existence ≠ usability);
        // consumed and out-of-band don't — the old get_selectable-based count
        // dropped "stale" and "quoted" here and manufactured phantom deficits.
        assert_eq!(cache.count_in_band(USDC, lo, hi).await, 4);
        let selectable_in_band = cache
            .get_selectable(USDC, true)
            .await
            .into_iter()
            .filter(|h| h.amount >= lo && h.amount < hi)
            .count();
        assert_eq!(selectable_in_band, 2, "usability view stays strict (fresh + noblob)");

        // optimistic post-split rungs count until confirmed…
        let before_split = Instant::now();
        cache
            .record_pending_split(USDC, &[("100".parse().unwrap(), 3), ("500".parse().unwrap(), 2)])
            .await;
        assert_eq!(cache.count_in_band(USDC, lo, hi).await, 7);

        // …a snapshot started BEFORE the split cannot confirm them…
        cache.clear_pending_splits_before(before_split).await;
        assert_eq!(cache.count_in_band(USDC, lo, hi).await, 7);

        // …but a complete snapshot started after the split supersedes them.
        cache.clear_pending_splits_before(Instant::now()).await;
        assert_eq!(cache.count_in_band(USDC, lo, hi).await, 4);
    }

    #[tokio::test]
    async fn count_in_band_excludes_the_splitter_reserve() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding("a", USDC, "100", true),
                holding("b", USDC, "150", true), // largest fresh = splitter reserve
            ])
            .await;
        let lo: Decimal = "100".parse().unwrap();
        let hi: Decimal = "200".parse().unwrap();
        assert_eq!(cache.count_in_band(USDC, lo, hi).await, 1);

        // splitter reserve disabled → both count
        let cache = HoldingsCache::new(false);
        cache
            .add_created(vec![
                holding("a", USDC, "100", true),
                holding("b", USDC, "150", true),
            ])
            .await;
        assert_eq!(cache.count_in_band(USDC, lo, hi).await, 2);
    }

    #[tokio::test]
    async fn splitter_reserve_honors_consumed_and_ttl() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding("big", USDC, "1000", true),
                holding("mid", USDC, "500", true),
            ])
            .await;
        assert_eq!(cache.splitter_reserve(USDC).await.unwrap().contract_id, "big");

        // consumed holdings can no longer be the reserve
        cache.mark_consumed(&["big".to_string()], "split").await;
        assert_eq!(cache.splitter_reserve(USDC).await.unwrap().contract_id, "mid");

        // a fully TTL-stale cache HALTS splitting: no reserve at all
        let Some(stale_at) = stale_instant() else { return };
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding_at("big", USDC, "1000", true, stale_at),
                holding_at("mid", USDC, "500", true, stale_at),
            ])
            .await;
        assert!(cache.splitter_reserve(USDC).await.is_none());
    }

    #[tokio::test]
    async fn blob_pending_cids_returns_only_backfillable_holdings() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding("pending-big", USDC, "80", false),
                holding("pending-small", USDC, "20", false),
                holding("ready", USDC, "50", true),
                holding("pending-consumed", USDC, "30", false),
                holding("pending-reserved", USDC, "40", false),
                // largest AVAILABLE holding = splitter reserve (blob-pending on
                // purpose: the reserve exclusion must still apply to it)
                holding("pending-reserve", USDC, "1000", false),
                holding("other-instr", "reg::CBTC", "60", false),
            ])
            .await;
        cache.mark_consumed(&["pending-consumed".to_string()], "settle").await;
        assert!(
            cache
                .reserve_v2(
                    &["pending-reserved".to_string()],
                    "q1",
                    Instant::now() + std::time::Duration::from_secs(60),
                )
                .await
        );

        // Reserve-excluding view (LP confirm; include_reserve=false): the
        // splitter reserve, consumed, reserved, blob-ready, and foreign-
        // instrument entries all drop out. Largest-first order.
        let cids = cache.blob_pending_cids(USDC, false).await;
        assert_eq!(cids, vec!["pending-big".to_string(), "pending-small".to_string()]);

        // spend_reserve view (taker): the splitter reserve is fetchable too.
        let cids = cache.blob_pending_cids(USDC, true).await;
        assert_eq!(
            cids,
            vec![
                "pending-reserve".to_string(),
                "pending-big".to_string(),
                "pending-small".to_string()
            ]
        );

        // TTL-stale blob-pending entries are not worth fetching: even with a
        // backfilled blob get_selectable would still drop them.
        if let Some(stale_at) = stale_instant() {
            let cache = HoldingsCache::new(true);
            cache
                .add_created(vec![holding_at("stale-pending", USDC, "70", false, stale_at)])
                .await;
            assert!(cache.blob_pending_cids(USDC, true).await.is_empty());
        }
    }

    #[tokio::test]
    async fn split_op_recording_feeds_the_gate() {
        let cache = HoldingsCache::new(true);
        assert!(cache.split_ops(USDC).await.is_empty());
        cache.record_split_op(USDC).await;
        cache.record_split_op(USDC).await;
        assert_eq!(cache.split_ops(USDC).await.len(), 2);
        // per-instrument isolation
        assert!(cache.split_ops("reg::CBTC").await.is_empty());
    }

    #[tokio::test]
    async fn holdings_for_instrument_totals_and_reserved_flag() {
        let cache = HoldingsCache::new(true);
        cache
            .add_created(vec![
                holding("a", USDC, "12", true),
                holding("b", USDC, "20", true),
                holding("c", USDC, "60", true),
                holding("x", "reg::CBTC", "0.0002", true), // different instrument
            ])
            .await;
        // Reserve "b" as a live V2 quote.
        cache
            .reserve_v2(
                &["b".to_string()],
                "quote-1",
                Instant::now() + std::time::Duration::from_secs(120),
            )
            .await;

        let (total, reserved, holdings) = cache.holdings_for_instrument(USDC).await;
        assert_eq!(total, 3, "only the 3 USDC holdings");
        assert_eq!(reserved, 1, "b is reserved");
        // The reserved flag tracks "b" (amount 20), not a/c.
        let flag_for = |amt: &str| {
            holdings
                .iter()
                .find(|(a, _)| *a == amt.parse::<Decimal>().unwrap())
                .map(|(_, r)| *r)
        };
        assert_eq!(flag_for("20"), Some(true));
        assert_eq!(flag_for("12"), Some(false));
        assert_eq!(flag_for("60"), Some(false));
    }

    // Totals beyond the Decimal range report the maximum instead of panicking
    #[tokio::test]
    async fn totals_beyond_the_decimal_range_report_the_maximum() {
        let cache = HoldingsCache::new(false);
        let huge = "50000000000000000000000000000";
        cache.add_created(vec![holding("a", USDC, huge, true), holding("b", USDC, huge, true)]).await;
        assert_eq!(cache.total_available_amount(USDC).await, Decimal::MAX);
        assert_eq!(cache.selectable_blob_ready_total(USDC, 10, true).await, Decimal::MAX);
    }

    #[tokio::test]
    async fn selections_beyond_the_decimal_range_find_nothing() {
        let cache = HoldingsCache::new(false);
        let cc = CC_INSTRUMENT.to_string();
        assert!(cache.select_for_disclosure(&cc, Decimal::MAX, 10, true).await.is_none());
        let huge = "50000000000000000000000000000";
        let picks = [holding("a", USDC, huge, true), holding("b", USDC, huge, true)];
        assert!(select_from(&picks, Decimal::MAX, 5).is_none());
    }

    #[tokio::test]
    async fn pending_split_counts_saturate() {
        let cache = HoldingsCache::new(false);
        cache.record_pending_split(USDC, &[(Decimal::ONE, u32::MAX), (Decimal::ONE, 5)]).await;
        assert_eq!(cache.count_in_band(USDC, Decimal::ONE, Decimal::TWO).await, u32::MAX);
    }

    // The guard releases on unwind, and keeps the reservation once disarmed
    #[tokio::test]
    async fn a_reservation_guard_releases_on_unwind_unless_disarmed() {
        let cache = HoldingsCache::new(false);
        let cids = vec!["x".to_string()];
        assert!(cache.reserve_split(&cids, "job").await);
        let guard = ReservationGuard::new(Arc::clone(&cache), cids.clone());
        let unwound = tokio::spawn(async move {
            let _guard = guard;
            panic!("worker failed");
        })
        .await;
        assert!(unwound.is_err());
        for _ in 0..100 {
            if cache.stats(USDC).await.2 == 0 {
                break;
            }
            tokio::task::yield_now().await;
        }
        assert_eq!(cache.stats(USDC).await.2, 0, "released by the guard");

        assert!(cache.reserve_split(&cids, "job").await);
        let kept = ReservationGuard::new(Arc::clone(&cache), cids.clone()).disarm();
        assert_eq!(kept, cids);
        tokio::task::yield_now().await;
        assert_eq!(cache.stats(USDC).await.2, 1, "a disarmed guard leaves it to the caller");
    }
}
