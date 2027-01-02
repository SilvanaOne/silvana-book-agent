//! Order tracking and settlement verification
//!
//! Maintains an in-memory map of all orders placed by the agent, and verifies
//! settlement proposals against them. User orders (placed via frontend) are
//! imported from the server on demand.

use anyhow::Result;
use base64::Engine;
use rust_decimal::Decimal;
use std::collections::{HashMap, VecDeque};
use std::str::FromStr;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};
use tracing::{debug, info, warn};

use orderbook_proto::orderbook::{Order, OrderType, SettlementProposal};
use rust_decimal::prelude::ToPrimitive;

use crate::signer::{AgentSigner, OrderSignature, OrderToSign};
use crate::state::{
    AdoptedTerms, INACTIVE_MATCHED_RETENTION_MS, INACTIVE_UNMATCHED_RETENTION_MS,
    SavedSettlementOrder, SavedTrackedOrder, StrategyStarts,
};

/// Tracked order with quantity accounting
pub struct TrackedOrder {
    pub order_id: u64,
    pub market_id: String,
    pub order_type: i32, // OrderType as i32
    pub price: Decimal,
    pub quantity: Decimal,
    pub settled_quantity: Decimal,
    pub pending_quantity: Decimal,
    pub nonce: u64,
    pub signature: String,
    pub signed_data: Vec<u8>,
    pub placed_by: String, // "agent" or "user"
    pub is_active: bool,
    /// Epoch millis when the order became inactive (`None` while active).
    pub inactive_since_ms: Option<u64>,
}

/// Result of settlement verification
pub enum VerifyResult {
    /// Order verified, proceed with settlement
    Accepted { order_id: u64 },
    /// Order failed verification
    Rejected { reason: String },
    /// Order not in tracker — caller should fetch from server by order_id
    NeedServerLookup { order_id: u64 },
    /// Order not in tracker while a placement in its market is unconfirmed;
    /// hold the proposal and retry instead of looking it up
    PlacementInFlight { order_id: u64 },
    /// The record of the session that signed the order cannot be read now;
    /// hold the proposal and retry
    SessionUnavailable { order_id: u64 },
}

/// Per-market count of order placements submitted but not yet tracked.
type PlacingCounts = Arc<Mutex<HashMap<String, usize>>>;

/// How long a submit that failed at the transport keeps its market's untracked matches held.
const SUBMIT_FAILED_HOLD: Duration = Duration::from_secs(60);

/// How long a failed submit stays adoptable, should the server turn out to have booked it.
const FAILED_SUBMIT_ADOPT: Duration = Duration::from_secs(3600);

/// Most failed submits kept for adoption; the oldest are dropped first.
const FAILED_SUBMIT_MAX: usize = 256;

/// Signed payload of a submit that returned an error; the server may still have booked it.
#[derive(Clone)]
pub struct FailedSubmit {
    pub market_id: String,
    pub order_type: i32,
    pub price: String,
    pub quantity: String,
    pub nonce: u64,
    pub signature: String,
    pub signed_data: Vec<u8>,
}

/// Marks one order placement in flight for a market until dropped. Take it under
/// the tracker lock before submitting; drop it under the lock that tracks the order.
#[must_use = "the placement is only guarded while this value is alive"]
pub struct PlacementGuard {
    placing: PlacingCounts,
    market_id: String,
}

impl Drop for PlacementGuard {
    fn drop(&mut self) {
        let mut placing = self.placing.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(count) = placing.get_mut(&self.market_id) {
            *count = count.saturating_sub(1);
            if *count == 0 {
                placing.remove(&self.market_id);
            }
        }
    }
}

/// Local record of an adopted settlement: which order it maps to, how much
/// it will consume, and whether that capacity has actually been reserved.
///
/// `reserved == false` between adoption (agent verified + preconfirmed its own
/// side) and the counterparty's preconfirmation; the capacity effect on
/// `pending_quantity` is applied only by `try_reserve_pending` once the
/// counterparty has committed. This keeps one-sided proposals from tying up
/// inventory for the full server timeout window.
pub struct SettlementOrderEntry {
    pub order_id: u64,
    pub quantity: Decimal,
    pub reserved: bool,
    /// The terms adopted with the proposal; None until recorded.
    pub terms: Option<AdoptedTerms>,
}

/// How a proposal compares with the terms recorded when it was adopted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TermsCheck {
    NotTracked,
    /// Tracked without terms, as restored from an older state file.
    Unrecorded,
    Matches,
    /// The named field differs from the recorded terms.
    Differs(&'static str),
}

/// Most fills kept; the oldest are dropped first.
const FILLS_CAP: usize = 4096;

/// One settled match of an agent order.
#[derive(Debug, Clone, PartialEq)]
pub struct Fill {
    pub seq: u64,
    pub at: Instant,
    pub order_id: u64,
    pub market_id: String,
    /// OrderType as i32
    pub side: i32,
    /// The order's limit: exact for our bids, a lower bound for our offers
    pub price: Decimal,
    pub quantity: Decimal,
    /// The settlement this fill came from
    pub proposal_id: String,
}

/// Open settlements and their matched, unsettled amounts in one market.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct MarketActivity {
    pub open_settlements: usize,
    pub pending_bid_base: f64,
    pub pending_bid_quote: f64,
    pub pending_offer_base: f64,
    pub pending_offer_quote: f64,
    pub last_fill_at: Option<Instant>,
}

/// Order tracker with immutable start_time and Ed25519 key
pub struct OrderTracker {
    start_time_ms: u64,
    private_key: crate::secret::SealedPartyKey,
    /// The signer for `private_key`, resolved on first use.
    signer: std::sync::OnceLock<AgentSigner>,
    orders: HashMap<u64, TrackedOrder>,
    /// Maps proposal_id → adoption record for active settlements
    settlement_orders: HashMap<String, SettlementOrderEntry>,
    /// Placements submitted but not yet tracked, per market
    placing: PlacingCounts,
    /// Last submit per market that failed at the transport; the server may still have booked it
    submit_failed_at: HashMap<String, Instant>,
    /// Failed submits by the time they failed, oldest first
    failed_submits: VecDeque<(Instant, FailedSubmit)>,
    /// Recent fills, oldest first, and the last sequence number given out
    fills: VecDeque<Fill>,
    fill_seq: u64,
    /// Strategy start balances, saved with the state
    strategy_starts: StrategyStarts,
    #[cfg(test)]
    fail_signing: bool,
}

impl OrderTracker {
    /// Create a new order tracker with immutable start time
    pub fn new(start_time_ms: u64, private_key: impl Into<crate::secret::SealedPartyKey>) -> Self {
        Self {
            start_time_ms,
            private_key: private_key.into(),
            signer: std::sync::OnceLock::new(),
            orders: HashMap::new(),
            settlement_orders: HashMap::new(),
            placing: Arc::new(Mutex::new(HashMap::new())),
            submit_failed_at: HashMap::new(),
            failed_submits: VecDeque::new(),
            fills: VecDeque::new(),
            fill_seq: 0,
            strategy_starts: StrategyStarts::default(),
            #[cfg(test)]
            fail_signing: false,
        }
    }

    /// Mark an order placement in flight for `market_id` until the guard drops.
    pub fn begin_placement(&self, market_id: &str) -> PlacementGuard {
        {
            let mut placing = self.placing.lock().unwrap_or_else(PoisonError::into_inner);
            let count = placing.entry(market_id.to_string()).or_insert(0);
            *count = count.saturating_add(1);
        }
        PlacementGuard {
            placing: Arc::clone(&self.placing),
            market_id: market_id.to_string(),
        }
    }

    /// True while any placement guard for `market_id` is alive.
    pub fn placement_in_flight(&self, market_id: &str) -> bool {
        let placing = self.placing.lock().unwrap_or_else(PoisonError::into_inner);
        placing.get(market_id).is_some_and(|count| *count > 0)
    }

    /// Record a submit that returned an error at `now`; its payload is kept so the
    /// order can be adopted if the server booked it (see [`Self::adopt_failed_submit`]).
    pub fn note_submit_failed(&mut self, submit: FailedSubmit, now: Instant) {
        self.submit_failed_at
            .retain(|_, at| now.saturating_duration_since(*at) < SUBMIT_FAILED_HOLD);
        self.submit_failed_at.insert(submit.market_id.clone(), now);
        self.prune_failed_submits(now);
        while self.failed_submits.len() >= FAILED_SUBMIT_MAX {
            self.failed_submits.pop_front();
        }
        self.failed_submits.push_back((now, submit));
    }

    fn prune_failed_submits(&mut self, now: Instant) {
        self.failed_submits
            .retain(|(at, _)| now.saturating_duration_since(*at) < FAILED_SUBMIT_ADOPT);
    }

    /// True while a failed submit for `market_id`, or for any market with `None`, may still turn up in a
    /// list of live orders. It is known by its signature, so such a list must have them.
    pub fn awaits_booked(&mut self, market_id: Option<&str>, now: Instant) -> bool {
        self.prune_failed_submits(now);
        self.failed_submits.iter().any(|(_, s)| market_id.is_none_or(|id| s.market_id == id))
    }

    /// Track a server order booked by one of our failed submits, like any agent order.
    /// True if `order` matched a kept submit by nonce, signature and signed data.
    pub fn adopt_failed_submit(&mut self, order: &Order, now: Instant) -> bool {
        self.prune_failed_submits(now);
        if self.orders.contains_key(&order.order_id) {
            return false;
        }
        let Some(pos) = self.failed_submits.iter().position(|(_, s)| {
            s.nonce == order.nonce
                && s.market_id == order.market_id
                && order.signature.as_deref() == Some(s.signature.as_str())
                && s.signed_data == order.signed_data
        }) else {
            return false;
        };
        let Some((_, s)) = self.failed_submits.remove(pos) else {
            return false;
        };
        info!(
            "Adopted order {} booked by a failed submit: market={}, price={}, qty={}",
            order.order_id, s.market_id, s.price, s.quantity
        );
        self.track_order(
            order.order_id, &s.market_id, s.order_type,
            &s.price, &s.quantity, s.nonce, &s.signature, &s.signed_data,
        );
        true
    }

    /// [`Self::adopt_failed_submit`] over listed orders; returns how many were adopted. An order
    /// without its signature says nothing about a failed submit, which stays kept.
    pub fn adopt_listed(&mut self, orders: &[Order], now: Instant) -> usize {
        if self.failed_submits.is_empty() {
            return 0;
        }
        orders.iter().filter(|o| self.adopt_failed_submit(o, now)).count()
    }

    /// Failed submits still kept for adoption, oldest first.
    #[cfg(test)]
    pub(crate) fn failed_submits(&self) -> Vec<FailedSubmit> {
        self.failed_submits.iter().map(|(_, s)| s.clone()).collect()
    }

    /// End every failed-submit hold now, keeping the payloads.
    #[cfg(test)]
    pub(crate) fn expire_submit_holds(&mut self) {
        self.submit_failed_at.clear();
    }

    /// True within [`SUBMIT_FAILED_HOLD`] of a failed submit for `market_id`.
    fn submit_failed_recently(&self, market_id: &str, now: Instant) -> bool {
        self.submit_failed_at
            .get(market_id)
            .is_some_and(|at| now.saturating_duration_since(*at) < SUBMIT_FAILED_HOLD)
    }

    /// Make the next `sign_order` calls fail (test hook for error paths).
    #[cfg(test)]
    pub(crate) fn set_fail_signing(&mut self, fail: bool) {
        self.fail_signing = fail;
    }

    /// Sign order data and return (signature, signed_data_bytes, nonce)
    ///
    /// Creates canonical JSON with sorted keys, signs with Ed25519.
    pub fn sign_order(
        &self,
        market_id: &str,
        order_type: &str,
        price: &str,
        quantity: &str,
    ) -> Result<(String, Vec<u8>, u64)> {
        #[cfg(test)]
        if self.fail_signing {
            anyhow::bail!("order signing disabled for test");
        }

        let nonce = crate::clock::now_millis();

        // Canonical JSON with sorted keys, built and signed by the signer
        let signed = self.signer()?.sign_order(&OrderToSign { market_id, order_type, price, quantity, nonce })?;

        Ok((signed.signature, signed.signed_data, nonce))
    }

    /// The signer for the agent key.
    fn signer(&self) -> Result<&AgentSigner> {
        if let Some(signer) = self.signer.get() {
            return Ok(signer);
        }
        let signer = crate::signer::resolve(&self.private_key)?;
        Ok(self.signer.get_or_init(|| signer))
    }

    /// Track an order placed by the agent
    #[allow(clippy::too_many_arguments)]
    pub fn track_order(
        &mut self,
        order_id: u64,
        market_id: &str,
        order_type: i32,
        price: &str,
        quantity: &str,
        nonce: u64,
        signature: &str,
        signed_data: &[u8],
    ) {
        let order = TrackedOrder {
            order_id,
            market_id: market_id.to_string(),
            order_type,
            price: Decimal::from_str(price).unwrap_or_default(),
            quantity: Decimal::from_str(quantity).unwrap_or_default(),
            settled_quantity: Decimal::ZERO,
            pending_quantity: Decimal::ZERO,
            nonce,
            signature: signature.to_string(),
            signed_data: signed_data.to_vec(),
            placed_by: "agent".to_string(),
            is_active: true,
            inactive_since_ms: None,
        };
        debug!("Tracking agent order: id={}, market={}, type={}, price={}, qty={}",
            order_id, market_id, order_type, price, quantity);
        self.orders.insert(order_id, order);
    }

    /// Import a server-fetched order (user order) into the tracker after verification
    fn import_order_from_server(&mut self, order: &Order) {
        let order_id = order.order_id;
        if self.orders.contains_key(&order_id) {
            return; // Already tracked
        }

        let tracked = TrackedOrder {
            order_id,
            market_id: order.market_id.clone(),
            order_type: order.order_type,
            price: Decimal::from_str(&order.price).unwrap_or_default(),
            quantity: Decimal::from_str(&order.quantity).unwrap_or_default(),
            settled_quantity: Decimal::from_str(&order.filled_quantity).unwrap_or_default(),
            pending_quantity: Decimal::from_str(&order.pending_quantity).unwrap_or_default(),
            nonce: order.nonce,
            signature: order.signature.clone().unwrap_or_default(),
            signed_data: order.signed_data.clone(),
            placed_by: "user".to_string(),
            is_active: true,
            inactive_since_ms: None,
        };
        info!("Imported user order from server: id={}, market={}, price={}, qty={}",
            order_id, &order.market_id, &order.price, &order.quantity);
        self.orders.insert(order_id, tracked);
    }

    /// Verify a settlement proposal against tracked orders
    ///
    /// Returns Accepted or Rejected for tracked orders; for untracked ones
    /// PlacementInFlight (market placement pending) or NeedServerLookup.
    pub fn verify_settlement(
        &self,
        proposal: &SettlementProposal,
        our_party: &str,
    ) -> VerifyResult {
        // Determine our side and extract order_id from order_match
        let order_match = match &proposal.order_match {
            Some(om) => om,
            None => {
                return VerifyResult::Rejected {
                    reason: "No order_match data in proposal".to_string(),
                };
            }
        };

        let is_buyer = proposal.buyer == our_party;
        let order_id = if is_buyer {
            order_match.bid_order_id
        } else {
            order_match.offer_order_id
        };

        // Path A: Check internal tracker
        if let Some(tracked) = self.orders.get(&order_id) {
            return self.verify_tracked_order(tracked, proposal, order_id);
        }

        // A fresh agent order can match before it is tracked, or after a failed submit; hold, don't look up
        if self.placement_in_flight(&proposal.market_id)
            || self.submit_failed_recently(&proposal.market_id, Instant::now())
        {
            return VerifyResult::PlacementInFlight { order_id };
        }

        // Path B: Order not in tracker — need server lookup
        VerifyResult::NeedServerLookup { order_id }
    }

    /// Verify a tracked order against a settlement proposal
    fn verify_tracked_order(
        &self,
        tracked: &TrackedOrder,
        proposal: &SettlementProposal,
        order_id: u64,
    ) -> VerifyResult {
        // Allow settlements for cancelled orders — the match happened on the server
        // before cancellation. Signature + nonce + capacity checks are sufficient.
        if !tracked.is_active {
            info!("Order {} is cancelled but accepting settlement (match happened before cancellation)", order_id);
        }

        // Verify signature
        let signer = match self.signer() {
            Ok(signer) => signer,
            Err(e) => return VerifyResult::Rejected { reason: format!("Order {order_id}: signing key unavailable: {e}") },
        };
        match signer.check_order_signature(&tracked.signed_data, &tracked.signature) {
            OrderSignature::Valid => {}
            OrderSignature::Invalid => {
                return VerifyResult::Rejected {
                    reason: format!("Order {} has invalid signature", order_id),
                };
            }
            OrderSignature::Unknown => return VerifyResult::SessionUnavailable { order_id },
        }

        // Verify nonce > start_time
        if tracked.nonce <= self.start_time_ms {
            return VerifyResult::Rejected {
                reason: format!(
                    "Order {} nonce {} <= start_time {}",
                    order_id, tracked.nonce, self.start_time_ms
                ),
            };
        }

        // Verify remaining capacity
        check_capacity(tracked, order_id, &proposal.base_quantity)
    }

    /// Verify a server-fetched order and import it into tracker if valid
    ///
    /// Called for user orders that weren't in the internal tracker.
    pub fn verify_and_import_order(
        &mut self,
        order: &Order,
        proposal: &SettlementProposal,
    ) -> VerifyResult {
        let order_id = order.order_id;

        // Must have signature
        let signature = match &order.signature {
            Some(sig) if !sig.is_empty() => sig.clone(),
            _ => {
                return VerifyResult::Rejected {
                    reason: format!("Order {} has no signature", order_id),
                };
            }
        };

        // Verify signature with our key
        let signer = match self.signer() {
            Ok(signer) => signer,
            Err(e) => return VerifyResult::Rejected { reason: format!("Order {order_id}: signing key unavailable: {e}") },
        };
        match signer.check_order_signature(&order.signed_data, &signature) {
            OrderSignature::Valid => {}
            OrderSignature::Invalid => {
                return VerifyResult::Rejected {
                    reason: format!("Order {} signature verification failed (not signed by our key)", order_id),
                };
            }
            OrderSignature::Unknown => return VerifyResult::SessionUnavailable { order_id },
        }

        // Verify nonce > start_time
        if order.nonce <= self.start_time_ms {
            return VerifyResult::Rejected {
                reason: format!(
                    "Order {} nonce {} <= start_time {} (stale order)",
                    order_id, order.nonce, self.start_time_ms
                ),
            };
        }

        // Server-supplied amounts are never negative; such an order is not imported
        let negative = [&order.quantity, &order.filled_quantity, &order.pending_quantity]
            .into_iter()
            .any(|raw| Decimal::from_str(raw).is_ok_and(|v| v < Decimal::ZERO));
        if negative {
            return VerifyResult::Rejected {
                reason: format!("Order {order_id} has a negative quantity"),
            };
        }

        // Import into tracker
        self.import_order_from_server(order);

        // Now verify remaining capacity against the proposal
        if let Some(tracked) = self.orders.get(&order_id) {
            return check_capacity(tracked, order_id, &proposal.base_quantity);
        }

        VerifyResult::Accepted { order_id }
    }

    /// Record the local adoption decision for a settlement (at adoption time,
    /// after verification). Does NOT touch `pending_quantity` — the capacity
    /// reservation is deferred to `try_reserve_pending` once the counterparty
    /// has preconfirmed. Idempotent: an existing entry (e.g. restored from
    /// saved state) is left untouched, preserving its `reserved` flag.
    pub fn record_settlement_order(&mut self, proposal_id: &str, order_id: u64, quantity: Decimal) {
        if self.settlement_orders.contains_key(proposal_id) {
            return;
        }
        debug!(
            "[{}] Recorded settlement order mapping: order={}, qty={} (unreserved)",
            proposal_id, order_id, quantity
        );
        self.settlement_orders.insert(
            proposal_id.to_string(),
            SettlementOrderEntry { order_id, quantity, reserved: false, terms: None },
        );
    }

    /// Records the terms adopted for a tracked proposal; terms already recorded are kept.
    pub fn record_terms(&mut self, proposal_id: &str, proposal: &SettlementProposal) {
        if let Some(entry) = self.settlement_orders.get_mut(proposal_id) {
            entry.terms.get_or_insert_with(|| AdoptedTerms::of(proposal));
        }
    }

    /// How `proposal` compares with the terms recorded for `proposal_id`.
    pub fn terms_check(&self, proposal_id: &str, proposal: &SettlementProposal) -> TermsCheck {
        match self.settlement_orders.get(proposal_id).map(|entry| entry.terms.as_ref()) {
            None => TermsCheck::NotTracked,
            Some(None) => TermsCheck::Unrecorded,
            Some(Some(terms)) => terms.first_difference(proposal).map_or(TermsCheck::Matches, TermsCheck::Differs),
        }
    }

    /// Reserve the order capacity for an adopted settlement — called on the
    /// first post-preconfirm action (i.e. once the counterparty has committed).
    ///
    /// Returns `Ok(true)` if newly reserved, `Ok(false)` if already reserved
    /// (idempotent re-entry, incl. entries restored as reserved from saved
    /// state), `Err` if the proposal was never adopted or the order no longer
    /// has capacity. The capacity re-check is the atomic backstop for
    /// adoption-time checks that overlapped while nothing was reserved.
    pub fn try_reserve_pending(&mut self, proposal_id: &str) -> Result<bool, String> {
        let entry = self
            .settlement_orders
            .get_mut(proposal_id)
            .ok_or_else(|| "settlement not adopted (no local settlement order record)".to_string())?;
        if entry.reserved {
            return Ok(false);
        }
        if entry.order_id != 0
            && let Some(order) = self.orders.get(&entry.order_id)
        {
            let remaining = remaining_capacity(order).ok_or_else(|| {
                format!("order {} capacity arithmetic overflow at reservation", entry.order_id)
            })?;
            if remaining < entry.quantity {
                return Err(format!(
                    "order {} insufficient capacity at reservation: remaining={}, requested={}",
                    entry.order_id, remaining, entry.quantity
                ));
            }
        }
        entry.reserved = true;
        let (order_id, quantity) = (entry.order_id, entry.quantity);
        if let Some(order) = self.orders.get_mut(&order_id) {
            order.pending_quantity = order.pending_quantity.saturating_add(quantity);
            info!(
                "Order {} pending += {} (total pending: {}, settled: {})",
                order_id, quantity, order.pending_quantity, order.settled_quantity
            );
        }
        Ok(true)
    }

    /// Mark settlement as completed — move pending → settled
    pub fn mark_settled(&mut self, proposal_id: &str) {
        if let Some(entry) = self.settlement_orders.remove(proposal_id) {
            // A settlement only reaches Settled after reservation; the guard
            // protects the accounting if a terminal ever arrives earlier.
            if !entry.reserved {
                return;
            }
            if let Some(order) = self.orders.get_mut(&entry.order_id) {
                order.pending_quantity =
                    order.pending_quantity.saturating_sub(entry.quantity).max(Decimal::ZERO);
                order.settled_quantity = order.settled_quantity.saturating_add(entry.quantity);
                info!(
                    "[{}] Order {} settled: {} (pending={}, settled={})",
                    proposal_id, entry.order_id, entry.quantity, order.pending_quantity, order.settled_quantity
                );
                let (market_id, side, price) = (order.market_id.clone(), order.order_type, order.price);
                self.push_fill(entry.order_id, market_id, side, price, entry.quantity, proposal_id);
            }
        }
    }

    fn push_fill(&mut self, order_id: u64, market_id: String, side: i32, price: Decimal, quantity: Decimal, proposal_id: &str) {
        self.fill_seq = self.fill_seq.saturating_add(1);
        if self.fills.len() >= FILLS_CAP {
            self.fills.pop_front();
        }
        let at = Instant::now();
        let proposal_id = proposal_id.to_string();
        self.fills.push_back(Fill { seq: self.fill_seq, at, order_id, market_id, side, price, quantity, proposal_id });
    }

    /// Whether an order was matched at all: settled, pending, or with a settlement under way.
    pub(crate) fn order_matched(&self, order_id: u64) -> bool {
        let traded = self
            .orders
            .get(&order_id)
            .is_some_and(|o| o.settled_quantity > Decimal::ZERO || o.pending_quantity > Decimal::ZERO);
        traded || self.settlement_orders.values().any(|e| e.order_id == order_id)
    }

    /// Fills with a sequence number above `seq`, oldest first.
    pub fn fills_after(&self, seq: u64) -> Vec<Fill> {
        self.fills.iter().filter(|f| f.seq > seq).cloned().collect()
    }

    /// Sequence number of the latest fill (0 before any).
    pub fn last_fill_seq(&self) -> u64 {
        self.fill_seq
    }

    pub(crate) fn strategy_starts(&self) -> &StrategyStarts {
        &self.strategy_starts
    }

    pub(crate) fn strategy_starts_mut(&mut self) -> &mut StrategyStarts {
        &mut self.strategy_starts
    }

    /// Open settlements of tracked orders in `market_id`, with their pending amounts.
    pub fn market_activity(&self, market_id: &str) -> MarketActivity {
        let mut activity = MarketActivity::default();
        for entry in self.settlement_orders.values() {
            let Some(order) = self.orders.get(&entry.order_id).filter(|o| o.market_id == market_id) else {
                continue;
            };
            activity.open_settlements = activity.open_settlements.saturating_add(1);
            let base = entry.quantity.to_f64().unwrap_or(0.0);
            let quote = base * order.price.to_f64().unwrap_or(0.0);
            if order.order_type == OrderType::Bid as i32 {
                activity.pending_bid_base += base;
                activity.pending_bid_quote += quote;
            } else if order.order_type == OrderType::Offer as i32 {
                activity.pending_offer_base += base;
                activity.pending_offer_quote += quote;
            }
        }
        activity.last_fill_at = self.fills.iter().rev().find(|f| f.market_id == market_id).map(|f| f.at);
        activity
    }

    /// Mark settlement as failed — release pending quantity (if it was reserved)
    pub fn mark_failed(&mut self, proposal_id: &str) {
        if let Some(entry) = self.settlement_orders.remove(proposal_id) {
            if !entry.reserved {
                debug!("[{}] Settlement failed before reservation — nothing to release", proposal_id);
                return;
            }
            if let Some(order) = self.orders.get_mut(&entry.order_id) {
                order.pending_quantity =
                    order.pending_quantity.saturating_sub(entry.quantity).max(Decimal::ZERO);
                warn!(
                    "[{}] Order {} settlement failed: released {} pending (now pending={}, settled={})",
                    proposal_id, entry.order_id, entry.quantity, order.pending_quantity, order.settled_quantity
                );
            }
        }
    }

    /// Export tracker state for persistence
    ///
    /// Returns (start_time_ms, orders, settlement_orders) as serializable types.
    pub fn export_state(&self) -> (u64, Vec<SavedTrackedOrder>, Vec<SavedSettlementOrder>) {
        let orders: Vec<SavedTrackedOrder> = self
            .orders
            .values()
            .map(|o| SavedTrackedOrder {
                order_id: o.order_id,
                market_id: o.market_id.clone(),
                order_type: o.order_type,
                price: o.price.to_string(),
                quantity: o.quantity.to_string(),
                settled_quantity: o.settled_quantity.to_string(),
                pending_quantity: o.pending_quantity.to_string(),
                nonce: o.nonce,
                signature: o.signature.clone(),
                signed_data: base64::engine::general_purpose::STANDARD.encode(&o.signed_data),
                placed_by: o.placed_by.clone(),
                is_active: o.is_active,
                inactive_since_ms: o.inactive_since_ms,
            })
            .collect();

        let settlement_orders: Vec<SavedSettlementOrder> = self
            .settlement_orders
            .iter()
            .map(|(proposal_id, entry)| SavedSettlementOrder {
                proposal_id: proposal_id.clone(),
                order_id: entry.order_id,
                quantity: entry.quantity.to_string(),
                reserved: entry.reserved,
                terms: entry.terms.clone(),
            })
            .collect();

        (self.start_time_ms, orders, settlement_orders)
    }

    /// Import previously saved state into this tracker
    ///
    /// Used on restart to restore order verification and quantity accounting.
    /// The key the tracked orders are verified against.
    pub fn agent_key(&self) -> Result<agent_control::AgentKey> {
        self.signer().map(AgentSigner::public_key)
    }

    /// The sessions that signed the tracked orders, each once.
    pub fn session_ids(&self) -> Vec<String> {
        let ids: std::collections::BTreeSet<String> = self
            .orders
            .values()
            .filter_map(|o| message_signing::agent_session::extract_order_session_id(&o.signed_data))
            .collect();
        ids.into_iter().collect()
    }

    pub fn import_state(
        &mut self,
        orders: Vec<SavedTrackedOrder>,
        settlement_orders: Vec<SavedSettlementOrder>,
    ) {
        let now_ms = crate::clock::now_millis();
        for saved in orders {
            let signed_data = base64::engine::general_purpose::STANDARD
                .decode(&saved.signed_data)
                .unwrap_or_default();
            let inactive_since_ms = if saved.is_active {
                None
            } else {
                Some(saved.inactive_since_ms.unwrap_or(now_ms))
            };
            let order = TrackedOrder {
                order_id: saved.order_id,
                market_id: saved.market_id,
                order_type: saved.order_type,
                price: Decimal::from_str(&saved.price).unwrap_or_default(),
                quantity: Decimal::from_str(&saved.quantity).unwrap_or_default(),
                settled_quantity: Decimal::from_str(&saved.settled_quantity).unwrap_or_default(),
                pending_quantity: Decimal::from_str(&saved.pending_quantity).unwrap_or_default(),
                nonce: saved.nonce,
                signature: saved.signature,
                signed_data,
                placed_by: saved.placed_by,
                is_active: saved.is_active,
                inactive_since_ms,
            };
            self.orders.insert(order.order_id, order);
        }

        for saved in settlement_orders {
            let quantity = Decimal::from_str(&saved.quantity).unwrap_or_default();
            self.settlement_orders.insert(
                saved.proposal_id,
                SettlementOrderEntry {
                    order_id: saved.order_id,
                    quantity,
                    // Legacy state files predate the reserved flag; their
                    // entries all had pending_quantity applied (serde default
                    // = true preserves that accounting through the upgrade).
                    reserved: saved.reserved,
                    terms: saved.terms,
                },
            );
        }

        info!(
            "Restored {} order(s) and {} settlement mapping(s) from saved state",
            self.orders.len(),
            self.settlement_orders.len()
        );
    }

    /// Check if a proposal is already tracked in settlement_orders.
    /// Used on restart to skip re-verification of restored proposals.
    pub fn has_settlement_order(&self, proposal_id: &str) -> bool {
        self.settlement_orders.contains_key(proposal_id)
    }

    /// Whether a settlement's capacity was reserved, here or before a restart.
    pub fn is_reserved(&self, proposal_id: &str) -> bool {
        self.settlement_orders.get(proposal_id).is_some_and(|e| e.reserved)
    }

    /// Ids of every settlement still recorded as open, in no particular order.
    pub fn settlement_ids(&self) -> Vec<String> {
        self.settlement_orders.keys().cloned().collect()
    }

    /// Cancel a specific order
    pub fn cancel_order(&mut self, order_id: u64) {
        if let Some(order) = self.orders.get_mut(&order_id)
            && order.is_active
        {
            order.is_active = false;
            order.inactive_since_ms.get_or_insert_with(crate::clock::now_millis);
        }
    }

    /// Cancel all tracked orders
    pub fn cancel_all(&mut self) {
        let now_ms = crate::clock::now_millis();
        for order in self.orders.values_mut() {
            if order.is_active {
                order.is_active = false;
                order.inactive_since_ms.get_or_insert(now_ms);
            }
        }
    }

    /// Evict cancelled orders whose post-cancel retention window has elapsed and
    /// shrink the underlying `HashMap` bucket table when over-allocated.
    ///
    /// Active orders, orders with pending quantity, and orders referenced by an
    /// open settlement are always retained.
    pub fn prune_inactive_orders(&mut self, now_ms: u64) -> usize {
        let referenced: std::collections::HashSet<u64> =
            self.settlement_orders.values().map(|e| e.order_id).collect();
        let before = self.orders.len();
        self.orders.retain(|order_id, o| {
            if o.is_active
                || referenced.contains(order_id)
                || o.pending_quantity > Decimal::ZERO
            {
                return true;
            }
            let since_ms = o.inactive_since_ms.unwrap_or(now_ms);
            let window = if o.settled_quantity > Decimal::ZERO {
                INACTIVE_MATCHED_RETENTION_MS
            } else {
                INACTIVE_UNMATCHED_RETENTION_MS
            };
            now_ms.saturating_sub(since_ms) < window
        });
        let floor = self.orders.len().max(256);
        if self.orders.capacity() > floor.saturating_mul(4) {
            self.orders.shrink_to(floor.saturating_mul(2));
        }
        before.saturating_sub(self.orders.len())
    }
}

/// Quantity still free on an order; None if the amounts fall outside the Decimal range.
fn remaining_capacity(order: &TrackedOrder) -> Option<Decimal> {
    order
        .quantity
        .checked_sub(order.settled_quantity)?
        .checked_sub(order.pending_quantity)
}

/// Accepted when `requested` is a positive quantity within the order's remaining capacity.
fn check_capacity(order: &TrackedOrder, order_id: u64, requested: &str) -> VerifyResult {
    let base_quantity = Decimal::from_str(requested).unwrap_or_default();
    if base_quantity <= Decimal::ZERO {
        return VerifyResult::Rejected {
            reason: format!("Order {order_id} invalid requested quantity {requested:?}"),
        };
    }
    match remaining_capacity(order) {
        None => VerifyResult::Rejected {
            reason: format!("Order {order_id} capacity arithmetic overflow"),
        },
        Some(remaining) if remaining < base_quantity => VerifyResult::Rejected {
            reason: format!(
                "Order {order_id} insufficient capacity: remaining={remaining}, requested={base_quantity}"
            ),
        },
        Some(_) => VerifyResult::Accepted { order_id },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::{sign_order_data, verify_order_signature};
    use orderbook_proto::orderbook::OrderType;

    fn test_private_key() -> [u8; 32] {
        test_keys::seed32("agent_logic.order_tracker.tests.party")
    }

    fn make_proposal(buyer: &str, seller: &str, base_qty: &str, bid_order_id: u64, offer_order_id: u64) -> SettlementProposal {
        use orderbook_proto::orderbook::OrderMatch;
        SettlementProposal {
            proposal_id: "test-proposal-1".to_string(),
            market_id: "BTC-USD".to_string(),
            buyer: buyer.to_string(),
            seller: seller.to_string(),
            base_instrument: "BTC".to_string(),
            quote_instrument: "USD".to_string(),
            base_quantity: base_qty.to_string(),
            quote_quantity: "1000.0".to_string(),
            settlement_price: "100.50".to_string(),
            dvp_processing_fee_buyer: "0".to_string(),
            dvp_processing_fee_seller: "0".to_string(),
            allocation_processing_fee_buyer: "0".to_string(),
            allocation_processing_fee_seller: "0".to_string(),
            status: 0,
            error_message: None,
            created_at: None,
            settled_at: None,
            cancelled_at: None,
            failed_at: None,
            order_match: Some(OrderMatch {
                settlement_proposal_id: "test-proposal-1".to_string(),
                bid_order_id,
                offer_order_id,
                matched_quantity: base_qty.to_string(),
                matched_price: "100.50".to_string(),
                created_at: None,
            }),
            dvp_proposer_party: None,
            origin: String::new(),
            fee_token_buyer: String::new(),
            fee_token_seller: String::new(),
            fee_discount_pct_buyer: None,
            fee_discount_pct_seller: None,
        }
    }

    #[test]
    fn test_sign_and_verify_order() {
        let key = test_private_key();
        let tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let (signature, signed_data, nonce) = tracker.sign_order("BTC-USD", "bid", "100.50", "1.0").unwrap();

        assert!(!signature.is_empty());
        assert!(!signed_data.is_empty());
        assert!(nonce > 1000);

        // Verify the signature
        assert!(verify_order_signature(&key, &signed_data, &signature));

        // Tampered data should fail
        let mut tampered = signed_data.clone();
        tampered[0] ^= 0xFF;
        assert!(!verify_order_signature(&key, &tampered, &signature));
    }

    #[test]
    fn test_settlement_matching_agent_order() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let (signature, signed_data, nonce) = tracker.sign_order("BTC-USD", "bid", "100.50", "5.0").unwrap();

        tracker.track_order(42, "BTC-USD", OrderType::Bid as i32, "100.50", "5.0", nonce, &signature, &signed_data);

        let proposal = make_proposal("our-party", "counterparty", "2.0", 42, 99);

        match tracker.verify_settlement(&proposal, "our-party") {
            VerifyResult::Accepted { order_id } => assert_eq!(order_id, 42),
            other => panic!("Expected Accepted, got {:?}", match other {
                VerifyResult::Rejected { reason } => format!("Rejected: {}", reason),
                VerifyResult::NeedServerLookup { order_id } => format!("NeedServerLookup: {}", order_id),
                _ => "unknown".to_string(),
            }),
        }
    }

    #[test]
    fn test_quantity_tracking() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let (signature, signed_data, nonce) = tracker.sign_order("BTC-USD", "bid", "100.50", "5.0").unwrap();
        tracker.track_order(42, "BTC-USD", OrderType::Bid as i32, "100.50", "5.0", nonce, &signature, &signed_data);

        // First settlement: 2.0
        let proposal1 = make_proposal("our-party", "counterparty", "2.0", 42, 99);
        assert!(matches!(tracker.verify_settlement(&proposal1, "our-party"), VerifyResult::Accepted { .. }));
        tracker.record_settlement_order("proposal-1", 42, Decimal::from_str("2.0").unwrap());
        assert!(tracker.try_reserve_pending("proposal-1").unwrap());

        // Second settlement: 2.0 (total pending = 4.0, remaining = 1.0)
        let mut proposal2 = make_proposal("our-party", "counterparty", "2.0", 42, 99);
        proposal2.proposal_id = "test-proposal-2".to_string();
        assert!(matches!(tracker.verify_settlement(&proposal2, "our-party"), VerifyResult::Accepted { .. }));
        tracker.record_settlement_order("proposal-2", 42, Decimal::from_str("2.0").unwrap());
        assert!(tracker.try_reserve_pending("proposal-2").unwrap());

        // Third settlement: 2.0 should fail (remaining = 1.0)
        let mut proposal3 = make_proposal("our-party", "counterparty", "2.0", 42, 99);
        proposal3.proposal_id = "test-proposal-3".to_string();
        assert!(matches!(tracker.verify_settlement(&proposal3, "our-party"), VerifyResult::Rejected { .. }));

        // Fail first settlement (releases pending capacity), then third should work
        tracker.mark_failed("proposal-1");
        // Now: settled=0, pending=2.0, remaining=3.0 — enough for 2.0
        assert!(matches!(tracker.verify_settlement(&proposal3, "our-party"), VerifyResult::Accepted { .. }));
    }

    #[test]
    fn test_stale_nonce_rejected() {
        let key = test_private_key();
        let start_time = crate::clock::now_millis();
        let mut tracker = OrderTracker::new(start_time, crate::secret::Secret::seal(&mut { key }).unwrap());

        // Create signed data with old nonce
        let old_nonce = start_time - 1000; // Before start_time
        let signed_data = serde_json::to_vec(&serde_json::json!({
            "market_id": "BTC-USD",
            "nonce": old_nonce,
            "order_type": "bid",
            "placed_by": "agent",
            "price": "100.50",
            "quantity": "1.0",
        })).unwrap();
        let signature = sign_order_data(&key, &signed_data);

        tracker.track_order(42, "BTC-USD", OrderType::Bid as i32, "100.50", "1.0", old_nonce, &signature, &signed_data);

        let proposal = make_proposal("our-party", "counterparty", "1.0", 42, 99);

        match tracker.verify_settlement(&proposal, "our-party") {
            VerifyResult::Rejected { reason } => assert!(reason.contains("nonce"), "Expected nonce rejection, got: {}", reason),
            _ => panic!("Expected Rejected for stale nonce"),
        }
    }

    #[test]
    fn test_unknown_order_needs_server_lookup() {
        let key = test_private_key();
        let tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        // Order 42 is not in the tracker
        let proposal = make_proposal("our-party", "counterparty", "1.0", 42, 99);

        match tracker.verify_settlement(&proposal, "our-party") {
            VerifyResult::NeedServerLookup { order_id } => assert_eq!(order_id, 42),
            _ => panic!("Expected NeedServerLookup"),
        }
    }

    #[test]
    fn test_invalid_signature_rejected() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let nonce = crate::clock::now_millis();
        let signed_data = serde_json::to_vec(&serde_json::json!({
            "market_id": "BTC-USD",
            "nonce": nonce,
            "order_type": "bid",
            "placed_by": "agent",
            "price": "100.50",
            "quantity": "1.0",
        })).unwrap();

        // Use a different key to sign
        let wrong_key = test_keys::seed32("agent_logic.order_tracker.tests.wrong_key");
        let bad_signature = sign_order_data(&wrong_key, &signed_data);

        tracker.track_order(42, "BTC-USD", OrderType::Bid as i32, "100.50", "1.0", nonce, &bad_signature, &signed_data);

        let proposal = make_proposal("our-party", "counterparty", "1.0", 42, 99);

        match tracker.verify_settlement(&proposal, "our-party") {
            VerifyResult::Rejected { reason } => assert!(reason.contains("signature"), "Expected signature rejection, got: {}", reason),
            _ => panic!("Expected Rejected for invalid signature"),
        }
    }

    #[test]
    fn test_failed_settlement_releases_pending() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let (signature, signed_data, nonce) = tracker.sign_order("BTC-USD", "bid", "100.50", "3.0").unwrap();
        tracker.track_order(42, "BTC-USD", OrderType::Bid as i32, "100.50", "3.0", nonce, &signature, &signed_data);

        // Pending 2.0
        tracker.record_settlement_order("proposal-1", 42, Decimal::from_str("2.0").unwrap());
        assert!(tracker.try_reserve_pending("proposal-1").unwrap());

        // Can't fit another 2.0 (remaining = 1.0)
        let proposal2 = make_proposal("our-party", "counterparty", "2.0", 42, 99);
        assert!(matches!(tracker.verify_settlement(&proposal2, "our-party"), VerifyResult::Rejected { .. }));

        // Fail the first settlement
        tracker.mark_failed("proposal-1");

        // Now 2.0 fits again (remaining = 3.0)
        assert!(matches!(tracker.verify_settlement(&proposal2, "our-party"), VerifyResult::Accepted { .. }));
    }

    #[test]
    fn recorded_terms_are_kept_once_recorded() {
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { test_private_key() }).unwrap());
        let adopted = make_proposal("our-party", "counterparty", "2.0", 42, 99);
        let mut resent = adopted.clone();
        resent.quote_quantity = format!("{}1", resent.quote_quantity);
        assert_eq!(tracker.terms_check("proposal-1", &adopted), TermsCheck::NotTracked);
        tracker.record_terms("proposal-1", &adopted);
        assert_eq!(tracker.terms_check("proposal-1", &adopted), TermsCheck::NotTracked);

        tracker.record_settlement_order("proposal-1", 42, Decimal::from_str("2.0").unwrap());
        assert_eq!(tracker.terms_check("proposal-1", &adopted), TermsCheck::Unrecorded);
        tracker.record_terms("proposal-1", &adopted);
        tracker.record_terms("proposal-1", &resent);
        assert_eq!(tracker.terms_check("proposal-1", &adopted), TermsCheck::Matches);
        assert_eq!(tracker.terms_check("proposal-1", &resent), TermsCheck::Differs("quote_quantity"));

        let (_, _, saved) = tracker.export_state();
        let mut restored = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { test_private_key() }).unwrap());
        restored.import_state(Vec::new(), saved);
        assert_eq!(restored.terms_check("proposal-1", &resent), TermsCheck::Differs("quote_quantity"));
    }

    // Deferred reservation: recording the adoption decision must not consume
    // order capacity; only try_reserve_pending (counterparty committed) does.
    #[test]
    fn test_record_does_not_consume_capacity() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let (signature, signed_data, nonce) = tracker.sign_order("BTC-USD", "bid", "100.50", "3.0").unwrap();
        tracker.track_order(42, "BTC-USD", OrderType::Bid as i32, "100.50", "3.0", nonce, &signature, &signed_data);

        tracker.record_settlement_order("proposal-1", 42, Decimal::from_str("2.0").unwrap());
        assert!(tracker.has_settlement_order("proposal-1"));

        // Capacity untouched: another 2.0 still verifies (remaining = 3.0)
        let proposal2 = make_proposal("our-party", "counterparty", "2.0", 42, 99);
        assert!(matches!(tracker.verify_settlement(&proposal2, "our-party"), VerifyResult::Accepted { .. }));

        // Unreserved failure releases nothing and removes the record
        tracker.mark_failed("proposal-1");
        assert!(!tracker.has_settlement_order("proposal-1"));
        assert!(matches!(tracker.verify_settlement(&proposal2, "our-party"), VerifyResult::Accepted { .. }));
    }

    #[test]
    fn test_try_reserve_pending_idempotent_and_missing() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let (signature, signed_data, nonce) = tracker.sign_order("BTC-USD", "bid", "100.50", "5.0").unwrap();
        tracker.track_order(42, "BTC-USD", OrderType::Bid as i32, "100.50", "5.0", nonce, &signature, &signed_data);

        // Missing entry → invariant error
        assert!(tracker.try_reserve_pending("nope").is_err());

        tracker.record_settlement_order("proposal-1", 42, Decimal::from_str("2.0").unwrap());
        assert!(tracker.try_reserve_pending("proposal-1").unwrap()); // newly reserved
        assert!(!tracker.try_reserve_pending("proposal-1").unwrap()); // idempotent re-entry

        // pending applied exactly once: a 3.0 proposal fits (remaining = 3.0),
        // a 4.0 proposal would not.
        let fits = make_proposal("our-party", "counterparty", "3.0", 42, 99);
        assert!(matches!(tracker.verify_settlement(&fits, "our-party"), VerifyResult::Accepted { .. }));
    }

    // The reservation-time capacity re-check is the atomic backstop for
    // adoption-time advisory checks that overlapped while nothing was reserved.
    #[test]
    fn test_reserve_capacity_backstop() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let (signature, signed_data, nonce) = tracker.sign_order("BTC-USD", "bid", "100.50", "3.0").unwrap();
        tracker.track_order(42, "BTC-USD", OrderType::Bid as i32, "100.50", "3.0", nonce, &signature, &signed_data);

        // Both adopted while capacity looked fine (nothing reserved yet)
        tracker.record_settlement_order("proposal-1", 42, Decimal::from_str("2.0").unwrap());
        tracker.record_settlement_order("proposal-2", 42, Decimal::from_str("2.0").unwrap());

        assert!(tracker.try_reserve_pending("proposal-1").unwrap());
        // Second reservation exceeds remaining (1.0 < 2.0) → rejected
        assert!(tracker.try_reserve_pending("proposal-2").is_err());

        // RFQ-style entries (order_id = 0) skip the capacity check
        tracker.record_settlement_order("rfq-1", 0, Decimal::from_str("9.9").unwrap());
        assert!(tracker.try_reserve_pending("rfq-1").unwrap());
    }

    fn market_proposal(market_id: &str, offer_order_id: u64) -> SettlementProposal {
        let mut p = make_proposal("counterparty", "our-party", "1.0", 7, offer_order_id);
        p.market_id = market_id.to_string();
        p
    }

    #[test]
    fn test_placement_guard_holds_untracked_orders_in_its_market_only() {
        let key = test_private_key();
        let tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let guard = tracker.begin_placement("BTC-USD");
        assert!(tracker.placement_in_flight("BTC-USD"));
        match tracker.verify_settlement(&market_proposal("BTC-USD", 42), "our-party") {
            VerifyResult::PlacementInFlight { order_id } => assert_eq!(order_id, 42),
            _ => panic!("expected PlacementInFlight for the guarded market"),
        }
        // Other markets still go to the server lookup
        assert!(matches!(
            tracker.verify_settlement(&market_proposal("ETH-USD", 42), "our-party"),
            VerifyResult::NeedServerLookup { order_id: 42 }
        ));

        drop(guard);
        assert!(!tracker.placement_in_flight("BTC-USD"));
        assert!(matches!(
            tracker.verify_settlement(&market_proposal("BTC-USD", 42), "our-party"),
            VerifyResult::NeedServerLookup { order_id: 42 }
        ));
    }

    #[test]
    fn test_placement_guard_counts_nested_placements() {
        let key = test_private_key();
        let tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let first = tracker.begin_placement("BTC-USD");
        let second = tracker.begin_placement("BTC-USD");
        drop(first);
        assert!(tracker.placement_in_flight("BTC-USD"));
        drop(second);
        assert!(!tracker.placement_in_flight("BTC-USD"));
    }

    #[test]
    fn test_tracked_order_wins_over_placement_guard() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());

        let guard = tracker.begin_placement("BTC-USD");
        let (signature, signed_data, nonce) =
            tracker.sign_order("BTC-USD", "offer", "100.50", "5.0").unwrap();
        tracker.track_order(42, "BTC-USD", OrderType::Offer as i32, "100.50", "5.0", nonce, &signature, &signed_data);

        // The guard is still alive (the next rung is placing); the tracked order wins
        assert!(tracker.placement_in_flight("BTC-USD"));
        assert!(matches!(
            tracker.verify_settlement(&market_proposal("BTC-USD", 42), "our-party"),
            VerifyResult::Accepted { order_id: 42 }
        ));
        drop(guard);
    }

    /// A signed offer on `market_id` whose submit returned an error.
    fn failed_offer(tracker: &OrderTracker, market_id: &str, quantity: &str) -> FailedSubmit {
        let (signature, signed_data, nonce) =
            tracker.sign_order(market_id, "offer", "100.50", quantity).unwrap();
        FailedSubmit {
            market_id: market_id.to_string(),
            order_type: OrderType::Offer as i32,
            price: "100.50".to_string(),
            quantity: quantity.to_string(),
            nonce,
            signature,
            signed_data,
        }
    }

    /// How the server lists a booked order whose whole quantity is matched but unsettled.
    fn booked(order_id: u64, s: &FailedSubmit) -> Order {
        Order {
            order_id,
            market_id: s.market_id.clone(),
            order_type: s.order_type,
            price: s.price.clone(),
            quantity: s.quantity.clone(),
            filled_quantity: "0".to_string(),
            pending_quantity: s.quantity.clone(),
            nonce: s.nonce,
            signature: Some(s.signature.clone()),
            signed_data: s.signed_data.clone(),
            ..Default::default()
        }
    }

    #[test]
    fn test_failed_submit_holds_untracked_orders_for_a_while() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());
        let now = std::time::Instant::now();

        let submit = failed_offer(&tracker, "BTC-USD", "1.0");
        tracker.note_submit_failed(submit, now);
        assert!(!tracker.placement_in_flight("BTC-USD"), "no guard is involved");
        assert!(matches!(
            tracker.verify_settlement(&market_proposal("BTC-USD", 42), "our-party"),
            VerifyResult::PlacementInFlight { order_id: 42 }
        ));
        assert!(matches!(
            tracker.verify_settlement(&market_proposal("ETH-USD", 42), "our-party"),
            VerifyResult::NeedServerLookup { order_id: 42 }
        ));

        // A tracked order still verifies normally
        let (signature, signed_data, nonce) =
            tracker.sign_order("BTC-USD", "offer", "100.50", "5.0").unwrap();
        tracker.track_order(43, "BTC-USD", OrderType::Offer as i32, "100.50", "5.0", nonce, &signature, &signed_data);
        assert!(matches!(
            tracker.verify_settlement(&market_proposal("BTC-USD", 43), "our-party"),
            VerifyResult::Accepted { order_id: 43 }
        ));

        // Past the window the lookup resumes
        if let Some(old) = now.checked_sub(SUBMIT_FAILED_HOLD + Duration::from_secs(1)) {
            let submit = failed_offer(&tracker, "BTC-USD", "1.0");
            tracker.note_submit_failed(submit, old);
            assert!(matches!(
                tracker.verify_settlement(&market_proposal("BTC-USD", 42), "our-party"),
                VerifyResult::NeedServerLookup { order_id: 42 }
            ));
        }
    }

    #[test]
    fn test_order_booked_by_a_failed_submit_is_adopted_with_fresh_capacity() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());
        let now = Instant::now();
        let submit = failed_offer(&tracker, "BTC-USD", "1.0");
        tracker.note_submit_failed(submit.clone(), now);

        // Another market, nonce or signature is not ours to adopt
        let mut other = booked(42, &submit);
        other.market_id = "ETH-USD".to_string();
        assert!(!tracker.adopt_failed_submit(&other, now));
        let mut other = booked(42, &submit);
        other.nonce = submit.nonce.wrapping_add(1);
        assert!(!tracker.adopt_failed_submit(&other, now));
        let mut other = booked(42, &submit);
        other.signature = Some("forged".to_string());
        assert!(!tracker.adopt_failed_submit(&other, now));

        // Ours is tracked with nothing settled or pending, so its match fits; adopted once
        assert!(tracker.adopt_failed_submit(&booked(42, &submit), now));
        assert!(tracker.failed_submits().is_empty());
        assert!(matches!(
            tracker.verify_settlement(&market_proposal("BTC-USD", 42), "our-party"),
            VerifyResult::Accepted { order_id: 42 }
        ));
        assert!(!tracker.adopt_failed_submit(&booked(42, &submit), now));
    }

    #[test]
    fn a_failed_submit_is_waited_for_in_its_market_until_a_list_with_signatures_shows_it() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());
        let now = Instant::now();
        assert!(!tracker.awaits_booked(None, now));
        let submit = failed_offer(&tracker, "BTC-USD", "1.0");
        tracker.note_submit_failed(submit.clone(), now);
        let waits = |tracker: &mut OrderTracker, at| {
            [None, Some("BTC-USD"), Some("ETH-USD")].map(|market_id| tracker.awaits_booked(market_id, at))
        };
        assert_eq!(waits(&mut tracker, now), [true, true, false]);

        // Listed without its signature it is neither ours nor missing, and so is an empty list
        let unsigned = Order { signature: None, ..booked(42, &submit) };
        assert_eq!(tracker.adopt_listed(&[unsigned], now), 0);
        assert_eq!(tracker.adopt_listed(&[], now), 0);
        assert_eq!(waits(&mut tracker, now), [true, true, false]);

        assert_eq!(tracker.adopt_listed(&[booked(42, &submit)], now), 1);
        assert_eq!(waits(&mut tracker, now), [false; 3]);

        // One that was never booked is waited for only as long as it may be adopted
        tracker.note_submit_failed(failed_offer(&tracker, "BTC-USD", "2.0"), now);
        let ends = now.checked_add(FAILED_SUBMIT_ADOPT).unwrap();
        let before = ends.checked_sub(Duration::from_secs(1)).unwrap();
        assert_eq!(waits(&mut tracker, before), [true, true, false]);
        assert_eq!(waits(&mut tracker, ends), [false; 3]);
    }

    #[test]
    fn test_failed_submits_are_kept_for_a_window_and_a_bounded_count() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());
        let now = Instant::now();
        let first = failed_offer(&tracker, "BTC-USD", "1.0");
        tracker.note_submit_failed(first.clone(), now);
        for _ in 0..FAILED_SUBMIT_MAX {
            let submit = failed_offer(&tracker, "BTC-USD", "2.0");
            tracker.note_submit_failed(submit, now);
        }
        assert_eq!(tracker.failed_submits().len(), FAILED_SUBMIT_MAX);
        assert!(!tracker.adopt_failed_submit(&booked(1, &first), now), "the oldest was dropped");

        if let Some(later) = now.checked_add(FAILED_SUBMIT_ADOPT) {
            let last = tracker.failed_submits().pop().unwrap();
            assert!(!tracker.adopt_failed_submit(&booked(2, &last), later));
            assert!(tracker.failed_submits().is_empty());
        }
    }

    #[test]
    fn test_server_order_with_out_of_range_amounts_is_rejected_without_panic() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());
        let (signature, signed_data, nonce) = tracker.sign_order("BTC-USD", "bid", "100.50", "1").unwrap();
        let order = Order {
            order_id: 42,
            market_id: "BTC-USD".to_string(),
            order_type: OrderType::Bid as i32,
            price: "100.50".to_string(),
            quantity: "1".to_string(),
            filled_quantity: "0".to_string(),
            pending_quantity: "-79228162514264337593543950335".to_string(),
            nonce,
            signature: Some(signature),
            signed_data,
            ..Default::default()
        };
        let proposal = make_proposal("our-party", "counterparty", "1", 42, 99);
        assert!(matches!(
            tracker.verify_and_import_order(&order, &proposal),
            VerifyResult::Rejected { .. }
        ));
        assert!(!tracker.orders.contains_key(&42));

        // Small negatives would otherwise inflate the capacity to 6
        for (id, filled, pending) in [(43u64, "0", "-5"), (44, "-5", "0")] {
            let (signature, signed_data, nonce) = tracker.sign_order("BTC-USD", "bid", "100.50", "1").unwrap();
            let order = Order {
                order_id: id,
                market_id: "BTC-USD".to_string(),
                order_type: OrderType::Bid as i32,
                price: "100.50".to_string(),
                quantity: "1".to_string(),
                filled_quantity: filled.to_string(),
                pending_quantity: pending.to_string(),
                nonce,
                signature: Some(signature),
                signed_data,
                ..Default::default()
            };
            let proposal = make_proposal("our-party", "counterparty", "5", id, 99);
            assert!(
                matches!(
                    tracker.verify_and_import_order(&order, &proposal),
                    VerifyResult::Rejected { ref reason } if reason.contains("negative")
                ),
                "order {id}"
            );
            assert!(!tracker.orders.contains_key(&id), "order {id}");
        }
    }

    #[test]
    fn test_out_of_range_requested_or_tracked_amounts_are_rejected_without_panic() {
        let key = test_private_key();
        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());
        let (signature, signed_data, nonce) = tracker.sign_order("BTC-USD", "bid", "100.50", "5").unwrap();
        tracker.track_order(42, "BTC-USD", OrderType::Bid as i32, "100.50", "5", nonce, &signature, &signed_data);

        for requested in ["-79228162514264337593543950335", "0", "junk"] {
            let proposal = make_proposal("our-party", "counterparty", requested, 42, 99);
            assert!(
                matches!(tracker.verify_settlement(&proposal, "our-party"), VerifyResult::Rejected { .. }),
                "requested {requested}"
            );
        }

        // Tracked amounts at the edge of the Decimal range are refused, not computed
        tracker.orders.get_mut(&42).unwrap().pending_quantity = Decimal::MIN;
        let proposal = make_proposal("our-party", "counterparty", "1", 42, 99);
        match tracker.verify_settlement(&proposal, "our-party") {
            VerifyResult::Rejected { reason } => assert!(reason.contains("overflow"), "{reason}"),
            _ => panic!("expected an overflow reject"),
        }
        tracker.record_settlement_order("p-reserve", 42, Decimal::ONE);
        assert!(tracker.try_reserve_pending("p-reserve").is_err());

        // Releasing or settling a reservation saturates instead of overflowing
        tracker.record_settlement_order("p-fail", 42, Decimal::MAX);
        tracker.settlement_orders.get_mut("p-fail").unwrap().reserved = true;
        tracker.mark_failed("p-fail");
        assert_eq!(tracker.orders[&42].pending_quantity, Decimal::ZERO);
        tracker.orders.get_mut(&42).unwrap().settled_quantity = Decimal::MAX;
        tracker.orders.get_mut(&42).unwrap().pending_quantity = Decimal::MIN;
        tracker.record_settlement_order("p-settle", 42, Decimal::MAX);
        tracker.settlement_orders.get_mut("p-settle").unwrap().reserved = true;
        tracker.mark_settled("p-settle");
        assert_eq!(tracker.orders[&42].settled_quantity, Decimal::MAX);
        assert_eq!(tracker.orders[&42].pending_quantity, Decimal::ZERO);
    }

    fn rejected_reason(r: VerifyResult) -> String {
        match r {
            VerifyResult::Rejected { reason } => reason,
            _ => panic!("expected a reject"),
        }
    }

    // A signing key that cannot be opened rejects instead of panicking
    #[test]
    fn a_key_that_cannot_be_opened_rejects_and_fails_signing() {
        let key = test_private_key();
        let good = OrderTracker::new(1000, crate::secret::Secret::seal(&mut { key }).unwrap());
        let (signature, signed_data, nonce) = good.sign_order("BTC-USD", "bid", "100.50", "5.0").unwrap();

        let mut tracker = OrderTracker::new(1000, crate::secret::Secret::corrupt_for_tests());
        assert!(tracker.sign_order("BTC-USD", "bid", "100.50", "5.0").is_err());
        tracker.track_order(42, "BTC-USD", OrderType::Bid as i32, "100.50", "5.0", nonce, &signature, &signed_data);
        let proposal = make_proposal("our-party", "counterparty", "2.0", 42, 99);
        let reason = rejected_reason(tracker.verify_settlement(&proposal, "our-party"));
        assert!(reason.contains("signing key unavailable"), "{reason}");

        let order = Order {
            order_id: 43,
            market_id: "BTC-USD".to_string(),
            order_type: OrderType::Bid as i32,
            price: "100.50".to_string(),
            quantity: "5.0".to_string(),
            filled_quantity: "0".to_string(),
            nonce,
            signature: Some(signature),
            signed_data,
            ..Default::default()
        };
        let proposal = make_proposal("our-party", "counterparty", "2.0", 43, 99);
        let reason = rejected_reason(tracker.verify_and_import_order(&order, &proposal));
        assert!(reason.contains("signing key unavailable"), "{reason}");
        assert!(!tracker.orders.contains_key(&43));
    }

    // ---- fills ----

    fn settle_one(tracker: &mut OrderTracker, proposal_id: &str, order_id: u64, quantity: &str) {
        tracker.record_settlement_order(proposal_id, order_id, Decimal::from_str(quantity).unwrap());
        tracker.try_reserve_pending(proposal_id).unwrap();
    }

    fn fills_tracker() -> OrderTracker {
        let mut tracker = OrderTracker::new(0, crate::secret::Secret::seal(&mut test_keys::seed32("agent_logic.order_tracker.tests.fills")).unwrap());
        tracker.track_order(1, "HTEST-USDC", OrderType::Bid as i32, "0.0016", "10000", 1, "sig", b"d");
        tracker.track_order(2, "HTEST-USDC", OrderType::Offer as i32, "0.0017", "10000", 2, "sig", b"d");
        tracker.track_order(3, "CC-USDC", OrderType::Bid as i32, "0.15", "100", 3, "sig", b"d");
        tracker
    }

    #[test]
    fn each_settlement_records_one_fill_and_failures_none() {
        let mut tracker = fills_tracker();
        settle_one(&mut tracker, "p1", 1, "2500");
        settle_one(&mut tracker, "p2", 2, "1000");
        tracker.mark_settled("p1");
        tracker.mark_settled("p1"); // a repeat finds no entry
        tracker.mark_failed("p2");
        tracker.record_settlement_order("p3", 3, Decimal::from_str("10").unwrap());
        tracker.mark_settled("p3"); // never reserved
        let fills = tracker.fills_after(0);
        assert_eq!(fills.len(), 1);
        let f = &fills[0];
        assert_eq!((f.seq, f.order_id, f.market_id.as_str(), f.side), (1, 1, "HTEST-USDC", OrderType::Bid as i32));
        assert_eq!((f.price, f.quantity), (Decimal::from_str("0.0016").unwrap(), Decimal::from_str("2500").unwrap()));
        assert_eq!(tracker.last_fill_seq(), 1);
        assert!(tracker.fills_after(1).is_empty());
    }

    #[test]
    fn the_fill_ring_keeps_the_newest() {
        let mut tracker = fills_tracker();
        for n in 0..(FILLS_CAP + 10) {
            let id = format!("p{n}");
            settle_one(&mut tracker, &id, 1, "1");
            tracker.mark_settled(&id);
        }
        let fills = tracker.fills_after(0);
        assert_eq!(fills.len(), FILLS_CAP);
        assert_eq!(fills.first().map(|f| f.seq), Some(11));
        assert_eq!(tracker.last_fill_seq(), u64::try_from(FILLS_CAP + 10).unwrap());
    }

    #[test]
    fn market_activity_sums_open_settlements_per_side() {
        let mut tracker = fills_tracker();
        assert_eq!(tracker.market_activity("HTEST-USDC"), MarketActivity::default());
        settle_one(&mut tracker, "p1", 1, "2500");
        settle_one(&mut tracker, "p2", 2, "1000");
        tracker.record_settlement_order("p3", 2, Decimal::from_str("500").unwrap()); // adopted, unreserved
        settle_one(&mut tracker, "p4", 3, "10");
        let a = tracker.market_activity("HTEST-USDC");
        assert_eq!(a.open_settlements, 3);
        assert!((a.pending_bid_base - 2500.0).abs() < 1e-9 && (a.pending_bid_quote - 4.0).abs() < 1e-9);
        assert!((a.pending_offer_base - 1500.0).abs() < 1e-9 && (a.pending_offer_quote - 2.55).abs() < 1e-9);
        assert_eq!(a.last_fill_at, None);
        tracker.mark_settled("p1");
        let a = tracker.market_activity("HTEST-USDC");
        assert_eq!(a.open_settlements, 2);
        assert!(a.last_fill_at.is_some());
        assert_eq!(tracker.market_activity("CC-USDC").open_settlements, 1);
        assert_eq!(tracker.market_activity("CC-USDC").last_fill_at, None);
    }

    #[test]
    fn settlement_ids_lists_every_open_record() {
        let mut tracker = fills_tracker();
        assert!(tracker.settlement_ids().is_empty());
        settle_one(&mut tracker, "p1", 1, "1");
        tracker.record_settlement_order("rfq-1", 0, Decimal::ONE);
        let mut ids = tracker.settlement_ids();
        ids.sort();
        assert_eq!(ids, ["p1", "rfq-1"]);
        tracker.mark_settled("p1");
        assert_eq!(tracker.settlement_ids(), ["rfq-1"]);
    }

    #[test]
    fn prune_inactive_orders_uses_cancel_time_and_shrinks_capacity() {
        let mut tracker = OrderTracker::new(0, crate::secret::Secret::seal(&mut test_private_key()).unwrap());
        let now_ms = crate::clock::now_millis();
        let placed_12h_ago = now_ms - 12 * 3600 * 1000;

        // 1. Resting order placed 12h ago, cancelled 1s ago -> MUST stay protected
        tracker.track_order(1, "USX-USDCx", OrderType::Bid as i32, "1.0", "10", placed_12h_ago, "s", b"d");
        tracker.cancel_order(1);
        tracker.orders.get_mut(&1).unwrap().inactive_since_ms = Some(now_ms - 1_000);

        // 2. Unmatched order cancelled 16m ago -> MUST be evicted
        tracker.track_order(2, "USX-USDCx", OrderType::Bid as i32, "1.0", "10", placed_12h_ago, "s", b"d");
        tracker.cancel_order(2);
        tracker.orders.get_mut(&2).unwrap().inactive_since_ms = Some(now_ms - 16 * 60 * 1000);

        // 3. Matched order cancelled 16m ago -> KEPT (within 2h matched window)
        tracker.track_order(3, "USX-USDCx", OrderType::Bid as i32, "1.0", "10", placed_12h_ago, "s", b"d");
        tracker.orders.get_mut(&3).unwrap().settled_quantity = Decimal::ONE;
        tracker.cancel_order(3);
        tracker.orders.get_mut(&3).unwrap().inactive_since_ms = Some(now_ms - 16 * 60 * 1000);

        // 4. Old cancelled order referenced by an open settlement -> KEPT
        tracker.track_order(4, "USX-USDCx", OrderType::Bid as i32, "1.0", "10", placed_12h_ago, "s", b"d");
        tracker.cancel_order(4);
        tracker.orders.get_mut(&4).unwrap().inactive_since_ms = Some(now_ms - 10 * 3600 * 1000);
        tracker.record_settlement_order("prop-open", 4, Decimal::ONE);

        // 5. Bulk 10,000 old cancelled grid orders to verify bucket table shrinks
        for id in 100..10_100u64 {
            tracker.track_order(id, "CC-USDCx", OrderType::Bid as i32, "0.1", "10", placed_12h_ago, "s", b"d");
            tracker.cancel_order(id);
            tracker.orders.get_mut(&id).unwrap().inactive_since_ms = Some(now_ms - 20 * 60 * 1000);
        }
        assert!(tracker.orders.capacity() >= 10_000);

        let pruned = tracker.prune_inactive_orders(now_ms);
        assert_eq!(pruned, 10_001);
        assert!(tracker.orders.contains_key(&1), "recently cancelled resting order must remain");
        assert!(!tracker.orders.contains_key(&2), "unmatched order >15m after cancel must be pruned");
        assert!(tracker.orders.contains_key(&3), "matched order within 2h must remain");
        assert!(tracker.orders.contains_key(&4), "settlement-referenced order must remain");
        assert!(tracker.orders.capacity() <= 1_024, "capacity should shrink after bulk prune: {}", tracker.orders.capacity());
    }
}
