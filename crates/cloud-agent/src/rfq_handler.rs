//! RFQ Handler for LP cloud agents
//!
//! Handles incoming RFQ requests from the orderbook server and responds
//! with quotes or rejections based on market configuration and mid-prices.
//!
//! When a LiquidityManager is configured, the handler:
//! 1. Rejects RFQs when the LP lacks sufficient balance for the allocation + fees
//! 2. Widens spreads based on token depletion rate (depletion coefficient)
//!
//! The pricing + gating pipeline is shared between RFQ v1
//! (`handle_rfq_request`) and the RFQ V2 atomic stream (`price_rfq`).

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use agent_logic::clock;
use agent_logic::config::{
    resolve_rfq_config, BaseConfig, LiquidityProviderConfig, MarketConfig, VenueOverride,
};
use agent_logic::liquidity::{Adoption, LiquidityManager};
use agent_logic::net_position::NetPositionTracker;
use agent_logic::num::Px;
use agent_logic::pool_impact::{self, ImpactSide, MarketMid};
use agent_logic::runner::{prune_expired_quoted_trades, QuotedTrade, QUOTED_TRADE_GRACE};
use rust_decimal::prelude::ToPrimitive;
use rust_decimal::{Decimal, RoundingStrategy};
use std::borrow::Cow;
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use tokio::sync::{Mutex, RwLock};
use tracing::{debug, info, warn};

static STALE_WARN_AT: std::sync::Mutex<Option<std::time::Instant>> = std::sync::Mutex::new(None);

/// Log a stale-balance rejection at most once per minute.
fn warn_stale_rate_limited(token: &str, age_secs: u64) {
    let mut last = agent_logic::sync::lock(&STALE_WARN_AT);
    if last.is_none_or(|t| t.elapsed() >= std::time::Duration::from_secs(60)) {
        *last = Some(std::time::Instant::now());
        warn!("rejecting RFQs: {} balance stale for {}s", token, age_secs);
    }
}

static DEFER_WARN_AT: std::sync::Mutex<Vec<(String, std::time::Instant)>> = std::sync::Mutex::new(Vec::new());

/// Log a quote held back for an unknown figure at WARN at most once per minute per reason.
fn warn_deferred_rate_limited(rfq_id: impl std::fmt::Display, why: &str) {
    let due = {
        let mut last = agent_logic::sync::lock(&DEFER_WARN_AT);
        let now = std::time::Instant::now();
        match last.iter_mut().find(|(reason, _)| reason == why) {
            Some((_, at)) if at.elapsed() < std::time::Duration::from_secs(60) => false,
            Some((_, at)) => {
                *at = now;
                true
            }
            None => {
                if last.len() >= 16 {
                    last.clear();
                }
                last.push((why.to_string(), now));
                true
            }
        }
    };
    if due {
        warn!("RFQ {}: rejected — {} (repeats logged at debug for a minute)", rfq_id, why);
    } else {
        debug!("RFQ {}: rejected — {}", rfq_id, why);
    }
}

use orderbook_proto::settlement::{
    RfqRequest, RfqQuote, RfqReject, RfqRejectionReason,
};

/// RFQ handler that computes quotes based on market config and mid-prices
pub struct RfqHandler {
    lp_config: LiquidityProviderConfig,
    markets: Vec<MarketConfig>,
    /// Venue/branch-scoped `[markets.rfq]` overlays (`[[venue_overrides]]`),
    /// resolved per request in `price_rfq` — RFQ V2 only (V1 has no venue).
    venue_overrides: Vec<VenueOverride>,
    /// Market mid-prices: market_id -> mid + the pool depth it arrived with
    /// (one entry, so depth can never outlive its mid)
    mid_prices: Arc<RwLock<HashMap<String, MarketMid>>>,
    party_id: String,
    /// Trades we quoted (for settlement verification)
    quoted_trades: Arc<Mutex<Vec<QuotedTrade>>>,
    /// Liquidity manager for balance checks and depletion-based spread adjustment
    liquidity_manager: Option<Arc<LiquidityManager>>,
    /// Trailing per-counterparty net tracker feeding the size term.
    /// None = no per-party/size term is ever applied.
    net_positions: Option<Arc<NetPositionTracker>>,
    /// rfq_v2_only mode: the V1 stream is never opened, so no V1 RfqRequest
    /// should ever reach this handler — belt-and-braces reject if one does.
    /// `price_rfq` is NOT gated (the V2 atomic stream shares it).
    rfq_v2_only: bool,
}

/// Result of handling an RFQ request
pub enum RfqResponse {
    Quote(RfqQuote),
    Reject(RfqReject),
}

/// A priced (accepted) RFQ — shared output of the v1/V2 pricing pipeline.
/// The Decimals are parsed from the 10-decimal `*_str` wire strings and agree digit-for-digit.
pub(crate) struct PricedQuote {
    #[allow(dead_code)] // consumed by the user-mode phase (atomic_swap)
    pub market_id: String,
    #[allow(dead_code)] // consumed by the user-mode phase (atomic_swap)
    pub price: Decimal,
    pub quantity: Decimal,
    pub quote_quantity: Decimal,
    pub price_str: String,
    pub quantity_str: String,
    pub quote_quantity_str: String,
    /// (token symbol, amount) the LP pays/allocates on this trade
    pub lp_pays: (String, Decimal),
    /// USD notional of the quote leg, when a USD reference price exists
    pub notional_usd: Option<f64>,
    pub valid_for_secs: u32,
    pub allocate_before_secs: u32,
    pub settle_before_secs: u32,
    /// Present iff the size adjustment was applied: the inputs the
    /// confirm-time re-check needs to recompute a fair price.
    pub pool_pricing: Option<PoolPricingSnapshot>,
}

/// Pricing inputs captured at quote time so `handle_confirm` can detect a
/// stale, taker-favourable held price. Confirm cannot re-price, so it rejects.
#[derive(Debug, Clone)]
pub(crate) struct PoolPricingSnapshot {
    /// Size reference used at pricing time.
    pub base_reserve: f64,
    /// Trailing signed net used at pricing time.
    pub net_used: f64,
    /// Impact percent applied on top of the stress-composed spread.
    pub impact_pct: f64,
    /// `side_spread × stress` at pricing time (percent, before impact) — the
    /// re-check rebuilds `fair = mid_now·(1 ± (this + impact_now)/100)`.
    pub eff_spread_base: f64,
}

/// A rejection from the shared pricing pipeline.
#[derive(Debug)]
pub(crate) struct RejectInfo {
    pub reason: RfqRejectionReason,
    pub reason_detail: Option<String>,
    pub min_quantity: Option<String>,
    pub max_quantity: Option<String>,
}

impl RejectInfo {
    fn new(reason: RfqRejectionReason, detail: impl Into<String>) -> Self {
        Self {
            reason,
            reason_detail: Some(detail.into()),
            min_quantity: None,
            max_quantity: None,
        }
    }
}

/// The overload+depletion stress coefficient may only WIDEN the LP's edge, never
/// shrink it. A protective spread (`>= 0`, quote on the LP-favourable side of
/// mid) receives the full `multiplier`; a negative spread — an intentional
/// aggressive quote on the same side of mid as the opposite leg (e.g. an offer
/// below mid to offload inventory) — is honoured raw (`1.0`) so overload/
/// depletion can never push it further against the LP into a fire-sale.
///
/// Relies on `multiplier >= 1` (spread_multiplier ∈ {1,2,3}, depletion ≥ 0): for
/// a protective spread the coefficient can only move the quote further onto the
/// favourable side, so no clamp is needed there.
fn stress_coefficient(spread_percent: f64, multiplier: f64) -> f64 {
    if spread_percent >= 0.0 {
        multiplier
    } else {
        1.0
    }
}

/// V1 worst-case fee in USD: x4 on ($0.3 dvp + max($0.7, 0.1% of notional)), less the
/// order-book discount in percent (none: full price). `None` when out of `Decimal` range.
fn v1_fee_headroom_usd(notional_usd: Option<f64>, discount_pct: Option<Decimal>) -> Option<Decimal> {
    let alloc = match notional_usd {
        Some(n) => Decimal::from_f64_retain(n * 0.001)?,
        None => Decimal::ZERO,
    }
    .max(Decimal::new(7, 1));
    let worst = Decimal::new(3, 1)
        .checked_add(alloc)?
        .checked_mul(Decimal::from(4))?;
    match discount_pct.filter(|p| *p >= Decimal::ZERO && *p < Decimal::ONE_HUNDRED) {
        Some(pct) => worst
            .checked_mul(Decimal::ONE_HUNDRED.checked_sub(pct)?)?
            .checked_div(Decimal::ONE_HUNDRED),
        None => Some(worst),
    }
}

/// The requested size (base or quote) as an exact Decimal cut to 10 decimals toward
/// zero, kept only when it agrees with `priced`, the f64 every check uses.
fn exact_base_quantity(quantity_str: &str, priced: f64) -> Option<Decimal> {
    let s = quantity_str.trim();
    let parsed = match s.split_once(['e', 'E']) {
        // from_scientific rounds a long mantissa; take it only when the mantissa is exact.
        Some((mantissa, _)) => {
            Decimal::from_str_exact(mantissa).and_then(|_| Decimal::from_scientific(s))
        }
        None => Decimal::from_str_exact(s),
    };
    let d = parsed.ok()?.round_dp_with_strategy(10, RoundingStrategy::ToZero);
    let tolerance = priced.abs() * 1e-12 + 1e-10;
    ((d.to_f64()? - priced).abs() <= tolerance).then_some(d)
}

/// `d` with 10 decimals like the f64 `{:.10}` strings, fewer only past the
/// mantissa (`{:.10}` on a Decimal can overflow its fixed buffer).
fn render_10dp(mut d: Decimal) -> String {
    d.rescale(10);
    d.to_string()
}

impl RfqHandler {
    pub fn new(config: &BaseConfig) -> Option<Self> {
        let lp_config = config.liquidity_provider.clone()?;

        Some(Self {
            lp_config,
            markets: config.markets.clone(),
            venue_overrides: config.venue_overrides.clone(),
            mid_prices: Arc::new(RwLock::new(HashMap::new())),
            party_id: config.party_id.clone(),
            quoted_trades: Arc::new(Mutex::new(Vec::new())),
            liquidity_manager: None,
            net_positions: None,
            rfq_v2_only: config.rfq_v2_only,
        })
    }

    /// Set the liquidity manager for balance checks and spread adjustment
    pub fn set_liquidity_manager(&mut self, lm: Arc<LiquidityManager>) {
        self.liquidity_manager = Some(lm);
    }

    /// Set the net-position tracker feeding the pool-impact pricing term.
    pub fn set_net_positions(&mut self, tracker: Arc<NetPositionTracker>) {
        self.net_positions = Some(tracker);
    }

    /// Get a reference to mid_prices for external updates
    pub fn mid_prices(&self) -> Arc<RwLock<HashMap<String, MarketMid>>> {
        self.mid_prices.clone()
    }

    /// Get a reference to quoted trades for settlement verification
    pub fn quoted_trades(&self) -> Arc<Mutex<Vec<QuotedTrade>>> {
        self.quoted_trades.clone()
    }

    /// USD price of a token from mid_prices. USDC/USDCx ≈ $1; others resolve
    /// from a `{token}-USDCx` or `{token}-USDC` market (mainnet/devnet naming).
    /// Returns None if no USD reference is available.
    async fn token_usd_price(&self, token: &str) -> Option<f64> {
        if token.starts_with("USDC") {
            return Some(1.0);
        }
        let mids = self.mid_prices.read().await;
        for stable in ["USDCx", "USDC"] {
            if let Some(m) = mids.get(&format!("{token}-{stable}"))
                && m.mid > 0.0
            {
                return Some(m.mid);
            }
        }
        None
    }

    /// Shared pricing + gating pipeline (v1 semantics, byte-identical outputs).
    ///
    /// `direction`: 1 = BUY (user buys base, LP sells base), 2 = SELL (user
    /// sells base, LP buys base / sells quote) — the v1 `RfqRequest.direction`
    /// enum values. `rfq_id` is used for logging only.
    /// The taker sizes the trade in EITHER the base (`quantity_str`) OR the
    /// quote instrument (`quote_quantity_str`, empty when unused). In quote
    /// mode the base is derived as `quote_quantity / price` after pricing, and
    /// the base min/max bounds are checked against that derived value.
    ///
    /// `enforce_min_notional`: apply the USD `min_notional_usd` floor. TRUE on
    /// the RFQ V1 path — the LP pays its own dvp+allocation fees on a V1
    /// settle, and a dust trade would cost more in fees than it moves. FALSE
    /// on RFQ V2: the user pays every V2 fee
    /// (the server charges 3x below `min_order_value_usd`), the LP pays none,
    /// so the LP quotes any size; the base `min_quantity` bound still applies.
    ///
    /// `venue`/`venue_branch`: the requesting swap venue (RFQ V2:
    /// `AtomicRfqRequest.venue_name` — falling back to the VA2
    /// `quote_id_prefix` on older servers — and `.venue_branch`) — selects
    /// any matching `[[venue_overrides]]` overlay of the pair's RFQ config.
    /// V1 carries no venue identity and passes `(None, None)` (pair defaults).
    ///
    /// `user_party`: keys the trailing net accumulator. V1 passes `None`,
    /// which prices from net = 0.
    #[allow(clippy::too_many_arguments)]
    pub(crate) async fn price_rfq(
        &self,
        rfq_id: &str,
        market_id: &str,
        direction: i32,
        quantity_str: &str,
        quote_quantity_str: &str,
        enforce_min_notional: bool,
        venue: Option<&str>,
        venue_branch: Option<&str>,
        user_party: Option<&str>,
    ) -> Result<PricedQuote, RejectInfo> {
        // Find market config
        let market_config = self.markets.iter().find(|m| m.market_id == market_id);
        let market_config = match market_config {
            Some(m) if m.enabled => m,
            _ => {
                debug!("RFQ {}: market {} not configured or disabled", rfq_id, market_id);
                return Err(RejectInfo::new(
                    RfqRejectionReason::MarketNotSupported,
                    format!("Market {} not supported", market_id),
                ));
            }
        };

        // RFQ market config + venue/branch overlay. The `enabled` check runs
        // on the EFFECTIVE config, so an overlay can close a pair to one
        // venue (`enabled = false`) — and a more specific entry can re-open
        // after a broader entry's close. It can NOT open a pair-disabled
        // market: the V2 stream never subscribes those, so no venue request
        // reaches this point (assemble() rejects overrides attempting it).
        let pair_rfq = match &market_config.rfq {
            Some(rfq) => rfq,
            None => {
                debug!("RFQ {}: RFQ not enabled for market {}", rfq_id, market_id);
                return Err(RejectInfo::new(
                    RfqRejectionReason::MarketNotSupported,
                    "RFQ not enabled for this market",
                ));
            }
        };
        let rfq_config = resolve_rfq_config(
            pair_rfq,
            &self.venue_overrides,
            market_id,
            venue,
            venue_branch,
        );
        let venue_override_applied = matches!(rfq_config, Cow::Owned(_));
        let rfq_config = rfq_config.as_ref();
        if !rfq_config.enabled {
            debug!(
                "RFQ {}: RFQ not enabled for market {} (venue {:?}/{:?})",
                rfq_id, market_id, venue, venue_branch
            );
            return Err(RejectInfo::new(
                RfqRejectionReason::MarketNotSupported,
                if pair_rfq.enabled {
                    "RFQ not available for this venue"
                } else {
                    "RFQ not enabled for this market"
                },
            ));
        }

        // One-sided pair. Tests `direction == 1` like the pricing below, so a
        // malformed direction cannot fall through into the closed side.
        let side_closed = if direction == 1 {
            rfq_config.disable_offer_side
        } else {
            rfq_config.disable_bid_side
        };
        if side_closed {
            debug!(
                "RFQ {}: side closed for market {} (direction {})",
                rfq_id, market_id, direction
            );
            return Err(RejectInfo::new(
                RfqRejectionReason::MarketNotSupported,
                "RFQ not available for this side",
            ));
        }

        // Size mode: the taker gives EITHER a base `quantity` OR a
        // `quote_quantity` (quote-instrument amount, e.g. "pay 50 USDC"). In
        // quote mode the base is unknown until price is computed below, so the
        // base min/max bounds check is deferred until after the inversion.
        let requested_quote_quantity: Option<f64> = if !quote_quantity_str.trim().is_empty() {
            match quote_quantity_str.parse::<f64>() {
                Ok(q) if q > 0.0 && q.is_finite() => Some(q),
                _ => {
                    return Err(RejectInfo::new(
                        RfqRejectionReason::Unspecified,
                        "Invalid quote_quantity",
                    ));
                }
            }
        } else {
            None
        };

        // Base mode: parse now. Quote mode: derived after pricing (placeholder).
        let mut quantity: f64 = if requested_quote_quantity.is_none() {
            match quantity_str.parse() {
                Ok(q) => q,
                Err(_) => {
                    return Err(RejectInfo::new(
                        RfqRejectionReason::Unspecified,
                        "Invalid quantity",
                    ));
                }
            }
        } else {
            0.0
        };

        // Reject RFQs when ledger submission is failing (sequencer unreachable /
        // SEQUENCER_REQUEST_FAILED). Quoting into an outage reserves inventory that
        // can never settle at CreateDvp/allocate, saturating the reservation pool
        // and pinning available liquidity at ~0. Ledger-wide, since a sequencer
        // outage is instrument-agnostic. Self-clears when submissions recover or
        // the cooldown elapses (time-based probe). Quote-time only — do not reject
        // already-accepted proposals here (their reject path itself submits to the
        // down ledger); the settlement watchdog drains those internally.
        if agent_logic::ledger_health::is_unhealthy() {
            warn!("RFQ {}: rejected — ledger temporarily unavailable (sequencer submission failing)", rfq_id);
            return Err(RejectInfo::new(
                RfqRejectionReason::TemporarilyUnavailable,
                "Ledger temporarily unavailable",
            ));
        }

        // Reject RFQs when sequencer is critically overloaded (coefficient < OVERLOAD_THRESHOLD - 0.1).
        // At this level even proposing new trades would fail with SEQUENCER_BACKPRESSURE.
        if agent_logic::forecast::is_rfq_rejected_by_overload() {
            warn!("RFQ {}: rejected — sequencer critically overloaded", rfq_id);
            return Err(RejectInfo::new(
                RfqRejectionReason::MarketConditions,
                "High demand, try later",
            ));
        }

        // Get the mid-price and the pool depth that arrived WITH it (one map
        // entry, so depth can never outlive its mid).
        let (mid_price, pool_depth) = {
            let mid_prices = self.mid_prices.read().await;
            match mid_prices.get(market_id) {
                Some(m) if m.mid > 0.0 => (m.mid, m.pool_depth.clone()),
                _ => {
                    warn!("RFQ {}: no mid-price for market {}", rfq_id, market_id);
                    return Err(RejectInfo::new(
                        RfqRejectionReason::TemporarilyUnavailable,
                        "No mid-price available",
                    ));
                }
            }
        };

        // Parse market_id into base/quote tokens (e.g. "CC-USDCx" → ["CC", "USDCx"])
        let market_parts: Vec<&str> = market_id.split('-').collect();
        let (base_token, quote_token) = match market_parts.as_slice() {
            [base, quote] => (*base, *quote),
            _ => (market_id, ""),
        };

        // Compute price based on direction and spread.
        // Widen spreads when sequencer is under load:
        //   3x when coefficient < SEQUENCER_OVERLOAD_THRESHOLD (extreme load)
        //   2x when forecast is LOW (heavy load)
        //   1x otherwise
        // direction 1 = BUY (user buys, LP sells base → offer price = mid + spread)
        // direction 2 = SELL (user sells, LP buys base/sells quote → bid price = mid - spread)
        // Per-market opt-out: `disable_overload_spread_widening` pins this factor
        // at 1x so the market always quotes its raw configured spread.
        let spread_multiplier = if rfq_config.disable_overload_spread_widening {
            1.0
        } else if agent_logic::forecast::is_sequencer_overloaded() {
            3.0
        } else if agent_logic::forecast::is_forecast_low() {
            2.0
        } else {
            1.0
        };

        // Depletion coefficient: widen spread on the side that depletes a scarce
        // token. Per-market opt-out: `disable_depletion_spread_widening` pins it
        // at 0 (and skips the liquidity lookup entirely).
        let depletion_coeff = if rfq_config.disable_depletion_spread_widening {
            0.0
        } else if let Some(ref lm) = self.liquidity_manager {
            // The token being sold by the LP is the one that depletes
            let depleting_token = if direction == 1 {
                base_token // LP sells base (e.g. CC)
            } else {
                quote_token // LP sells quote (e.g. USDCx)
            };
            lm.depletion_coefficient(depleting_token).await
        } else {
            0.0
        };

        // The active side's configured spread (offer for a buy, bid for a sell).
        let side_spread = if direction == 1 {
            rfq_config.offer_spread_percent
        } else {
            rfq_config.bid_spread_percent
        };
        // Stress-widening may only improve the LP's price: apply the multiplier to
        // a protective (>= 0) spread; honour a negative (aggressive) spread raw so
        // overload/depletion never deepens it. See `stress_coefficient`.
        let stress = stress_coefficient(side_spread, spread_multiplier + depletion_coeff);
        // Base spread WITHOUT the impact term: impact composes outside and
        // additive to stress, which returns 1.0 for a negative spread.
        let eff_spread_base = side_spread * stress;
        let impact_side = if direction == 1 {
            ImpactSide::UserBuys
        } else {
            ImpactSide::UserSells
        };
        // Both the config section and a live size reference must be present;
        // either absent = no adjustment. Not gated by the widening flags.
        let impact_ctx = match (&rfq_config.pool_impact, &pool_depth) {
            (Some(cfg), Some(depth)) => Some((cfg, depth)),
            _ => None,
        };
        // Trailing signed net of this counterparty (+ = they net-bought from
        // us). No party or no tracker ⇒ 0, i.e. a pure size term.
        let signed_net = match (impact_ctx, user_party, &self.net_positions) {
            (Some(_), Some(party), Some(tracker)) => tracker.net(party, base_token),
            _ => 0.0,
        };

        // Audit-only captures, kept off the pricing path so the fast path
        // stays byte-identical.
        let pool_ctx_present = impact_ctx.is_some();
        let audit_reserve = impact_ctx.map(|(_, d)| d.base_reserve).unwrap_or(f64::NAN);
        let mut shadow_impact_pct = 0.0_f64;

        let price: f64;
        let quote_quantity: f64;
        let applied_impact_pct: f64;
        match impact_ctx {
            Some((cfg, depth)) if cfg.enabled => {
                let dir_price = |eff: f64| {
                    if direction == 1 {
                        // User is buying → LP offers at mid + spread + impact
                        mid_price * (1.0 + eff / 100.0)
                    } else {
                        // User is selling → LP bids at mid - spread - impact
                        mid_price * (1.0 - eff / 100.0)
                    }
                };
                match requested_quote_quantity {
                    None => {
                        // Base-denominated: one marginal-impact evaluation,
                        // charged from the party's trailing net.
                        applied_impact_pct = pool_impact::pool_impact_percent(
                            impact_side,
                            quantity,
                            signed_net,
                            depth,
                            cfg,
                        );
                        price = dir_price(eff_spread_base + applied_impact_pct);
                        quote_quantity = quantity * price;
                    }
                    Some(q_quote) => {
                        // Quote-denominated: price depends on base quantity, so
                        // solve the fixed point by bisection, not iteration.
                        let price_at = |b: f64| {
                            dir_price(
                                eff_spread_base
                                    + pool_impact::pool_impact_percent(
                                        impact_side,
                                        b,
                                        signed_net,
                                        depth,
                                        cfg,
                                    ),
                            )
                        };
                        // Monotonic in b, bounded by the unadjusted price on one
                        // side and the capped price on the other.
                        let p0 = price_at(0.0);
                        let p_cap =
                            dir_price(eff_spread_base + cfg.max_impact_percent.max(0.0))
                                .max(mid_price * 1e-9);
                        let (floor, ceil) = (p0.min(p_cap), p0.max(p_cap));
                        match pool_impact::solve_base_for_quote(q_quote, floor, ceil, price_at)
                        {
                            Some(b) if b.is_finite() && b > 0.0 => {
                                applied_impact_pct = pool_impact::pool_impact_percent(
                                    impact_side,
                                    b,
                                    signed_net,
                                    depth,
                                    cfg,
                                );
                                price = dir_price(eff_spread_base + applied_impact_pct);
                                quantity = q_quote / price;
                                quote_quantity = q_quote;
                            }
                            _ => {
                                warn!(
                                    "RFQ {}: quote-mode impact solve failed (Q={}, R={}, net={})",
                                    rfq_id, q_quote, depth.base_reserve, signed_net
                                );
                                return Err(RejectInfo::new(
                                    RfqRejectionReason::TemporarilyUnavailable,
                                    "Price computation error",
                                ));
                            }
                        }
                    }
                }
            }
            ctx => {
                // Fast path (no section or no reference) and the shadow arm
                // (present but disabled): compute + log, apply nothing.
                price = if direction == 1 {
                    // User is buying → LP offers at mid + spread
                    mid_price * (1.0 + eff_spread_base / 100.0)
                } else {
                    // User is selling → LP bids at mid - spread
                    mid_price * (1.0 - eff_spread_base / 100.0)
                };
                match requested_quote_quantity {
                    Some(q) => {
                        quantity = q / price;
                        quote_quantity = q;
                    }
                    None => quote_quantity = quantity * price,
                }
                applied_impact_pct = 0.0;
                if let Some((cfg, depth)) = ctx {
                    shadow_impact_pct = pool_impact::pool_impact_percent(
                        impact_side,
                        quantity,
                        signed_net,
                        depth,
                        cfg,
                    );
                }
            }
        }
        let effective_spread = eff_spread_base + applied_impact_pct;

        // Audit line on its own tracing target, so the quote is re-derivable
        // from one record. In shadow mode the would-be value rides alongside.
        if pool_ctx_present {
            info!(
                target: "pool_impact_audit",
                rfq_id = %rfq_id,
                market = %market_id,
                direction,
                party = user_party.unwrap_or("<none>"),
                mid = mid_price,
                spread_base = eff_spread_base,
                impact_pct = applied_impact_pct,
                shadow_impact_pct,
                effective_spread,
                price,
                base_qty = quantity,
                quote_qty = quote_quantity,
                net_used = signed_net,
                pool_base_reserve = audit_reserve,
                enforced = applied_impact_pct > 0.0,
                "rfq pool impact"
            );
        }

        // Guard against NaN/infinity from misconfigured spreads (or a
        // non-positive price that would make the quote-mode division blow up).
        if !price.is_finite()
            || !quote_quantity.is_finite()
            || !quantity.is_finite()
            || price <= 0.0
        {
            warn!("RFQ {}: computed invalid price {} or quantity {:.6}", rfq_id, Px(price, 6), quote_quantity);
            return Err(RejectInfo::new(
                RfqRejectionReason::TemporarilyUnavailable,
                "Price computation error",
            ));
        }

        // Base min/max bounds — checked against the (possibly derived) base
        // quantity, so quote-denominated requests are validated too. (Reject
        // bounds stay base-denominated; the client converts for display.)
        let min_qty: f64 = rfq_config.min_quantity.parse().unwrap_or(0.0);
        let max_qty: f64 = match rfq_config.max_quantity.parse::<f64>() {
            Ok(m) if m.is_finite() && m > 0.0 => m,
            _ => {
                warn!(
                    "RFQ {}: max_quantity '{}' for {} is not a positive number — rejecting",
                    rfq_id, rfq_config.max_quantity, market_id
                );
                return Err(RejectInfo::new(
                    RfqRejectionReason::MarketNotSupported,
                    "RFQ not available for this market",
                ));
            }
        };
        if quantity < min_qty {
            return Err(RejectInfo {
                reason: RfqRejectionReason::AmountTooSmall,
                reason_detail: Some(format!("Min quantity: {}", min_qty)),
                min_quantity: Some(rfq_config.min_quantity.clone()),
                max_quantity: Some(rfq_config.max_quantity.clone()),
            });
        }
        if quantity > max_qty {
            return Err(RejectInfo {
                reason: RfqRejectionReason::AmountTooLarge,
                reason_detail: Some(format!("Max quantity: {}", max_qty)),
                min_quantity: Some(rfq_config.min_quantity.clone()),
                max_quantity: Some(rfq_config.max_quantity.clone()),
            });
        }

        // USD reference for the quote leg (feeds the min-notional floor and the
        // V2 ticket-threshold decision).
        let usd_per_quote = self.token_usd_price(quote_token).await;
        let notional_usd = usd_per_quote.map(|p| quote_quantity * p);

        // USD minimum-value floor (global LP default, per-market override).
        // V1 ONLY (`enforce_min_notional`): refuse to quote RFQs whose USD
        // value falls below the configured minimum — on V1 the LP pays its own
        // settle fees. V2 skips this floor: the user pays all V2 fees (3x for
        // dust, server-side), the LP pays none.
        let min_notional_usd = rfq_config
            .min_notional_usd
            .unwrap_or(self.lp_config.min_notional_usd);
        if enforce_min_notional && min_notional_usd > 0.0 {
            match notional_usd {
                Some(value_usd) => {
                    if value_usd < min_notional_usd {
                        info!(
                            "RFQ {}: value ${:.2} < min ${:.2} — rejecting",
                            rfq_id, value_usd, min_notional_usd
                        );
                        return Err(RejectInfo::new(
                            RfqRejectionReason::AmountTooSmall,
                            format!("Min notional: ${:.2}", min_notional_usd),
                        ));
                    }
                }
                // Missing cross price → fail open (don't block trading on a transient gap).
                None => warn!(
                    "RFQ {}: no USD price for quote asset {} — skipping min-notional check",
                    rfq_id, quote_token
                ),
            }
        }

        // LP allocates base when user buys (dir=1), quote when user sells (dir=2)
        let (alloc_token, alloc_amount) = if direction == 1 {
            (base_token, quantity)     // LP sells base
        } else {
            (quote_token, quote_quantity) // LP sells quote
        };

        // Liquidity gate: reject if LP lacks sufficient balance for the allocation + estimated fees
        if let Some(ref lm) = self.liquidity_manager {
            // Reject early if balances haven't been loaded yet (e.g. just after restart),
            // otherwise lm.available() returns 0 and we'd report "insufficient" when we
            // simply don't know the balance yet.
            if !lm.is_ready().await {
                warn!(
                    "RFQ {}: rejecting — liquidity manager not yet ready (balances loading)",
                    rfq_id
                );
                return Err(RejectInfo::new(
                    RfqRejectionReason::TemporarilyUnavailable,
                    "Balances loading",
                ));
            }

            // Reject on a stale balance rather than quote from it.
            if let Some(age) = lm.is_stale(alloc_token).await {
                warn_stale_rate_limited(alloc_token, age.as_secs());
                return Err(RejectInfo::new(
                    RfqRejectionReason::TemporarilyUnavailable,
                    "Balances stale",
                ));
            }

            // Fee headroom the LP itself needs for this settle:
            //  - V1 (enforce_min_notional): the LP pays its own dvp +
            //    allocation fees from prepaid credit. Worst non-dust share-count multiplier
            //    (2026-08 rule) is x4 on ($0.3 dvp + max($0.7, 0.1% x
            //    notional) alloc); unknown notional falls back to the $0.7
            //    alloc minimum.
            //  - V2: ZERO — the user submits the settle and pays every fee
            //    leg (see rfq_v2.rs: try_commit passes a zero fee term), so
            //    requiring CC here would spuriously reject V2 quotes on a
            //    CC-poor LP.
            let fee_usd = if enforce_min_notional {
                let discount = lm.orderbook_fee_discount_pct().await;
                let Some(fee_usd) = v1_fee_headroom_usd(notional_usd, discount) else {
                    warn!(
                        "RFQ {}: rejected — fee headroom out of range (notional {:?} USD)",
                        rfq_id, notional_usd
                    );
                    return Err(RejectInfo::new(
                        RfqRejectionReason::AmountTooLarge,
                        "Amount out of range",
                    ));
                };
                fee_usd
            } else {
                Decimal::ZERO
            };
            let Some(alloc_dec) = Decimal::from_f64_retain(alloc_amount) else {
                warn!(
                    "RFQ {}: rejected — {} amount {} out of range",
                    rfq_id, alloc_token, alloc_amount
                );
                return Err(RejectInfo::new(
                    RfqRejectionReason::TemporarilyUnavailable,
                    "Insufficient liquidity",
                ));
            };
            // The allocation from inventory, the fees from prepaid fee capacity: the adoption check
            // A V2 quote is checked as its confirm commit is: no fee or traffic hold
            let verdict = if enforce_min_notional {
                lm.adoption_check(alloc_token, alloc_dec, fee_usd).await
            } else {
                lm.quote_check(alloc_token, alloc_dec).await
            };
            match verdict {
                Adoption::Accept => {}
                Adoption::Defer(why) | Adoption::AwaitCc(why) => {
                    warn_deferred_rate_limited(rfq_id, &why);
                    return Err(RejectInfo::new(
                        RfqRejectionReason::TemporarilyUnavailable,
                        "Balances loading",
                    ));
                }
                Adoption::Reject(reason) => {
                    warn!("RFQ {}: rejected — {}", rfq_id, reason);
                    return Err(RejectInfo::new(
                        RfqRejectionReason::TemporarilyUnavailable,
                        "Insufficient liquidity",
                    ));
                }
            }
        }

        let valid_for_secs = rfq_config
            .quote_valid_secs
            .unwrap_or(self.lp_config.default_quote_valid_secs);

        // The exact v1 wire strings; the Decimals mirror them digit-for-digit.
        let price_str = format!("{price:.10}");
        // A sized request signs its own digits, base or quote; the f64 only prices it.
        let (exact_base, exact_quote) = match requested_quote_quantity {
            None => (exact_base_quantity(quantity_str, quantity), None),
            Some(_) => (None, exact_base_quantity(quote_quantity_str, quote_quantity)),
        };
        let quantity_dec_str = exact_base.map_or_else(|| format!("{quantity:.10}"), render_10dp);
        let quote_quantity_str = exact_quote.map_or_else(|| format!("{quote_quantity:.10}"), render_10dp);
        let (Ok(price_dec), Ok(quantity_dec), Ok(quote_quantity_dec)) = (
            Decimal::from_str(&price_str),
            Decimal::from_str(&quantity_dec_str),
            Decimal::from_str(&quote_quantity_str),
        ) else {
            warn!(
                "RFQ {}: amounts out of Decimal range (price {}, quantity {}, quote {})",
                rfq_id, price_str, quantity_dec_str, quote_quantity_str
            );
            return Err(RejectInfo::new(
                RfqRejectionReason::TemporarilyUnavailable,
                "Price computation error",
            ));
        };
        // A leg that rounds to zero at 10 decimals could never settle.
        if quantity_dec.is_zero() || quote_quantity_dec.is_zero() {
            warn!(
                "RFQ {}: a leg rounds to zero (quantity {}, quote {})",
                rfq_id, quantity_dec_str, quote_quantity_str
            );
            return Err(RejectInfo::new(
                RfqRejectionReason::TemporarilyUnavailable,
                "Price computation error",
            ));
        }
        let lp_pays_amount = if direction == 1 {
            quantity_dec
        } else {
            quote_quantity_dec
        };

        // `effective_spread` (side_spread × applied coefficient) was computed with
        // the price above. Annotations reflect only the multiplier that was
        // actually applied — a stress-capped aggressive quote (side_spread < 0)
        // must not falsely advertise OVERLOAD/depletion widening.
        info!(
            "RFQ {}: quoting {} {} @ {} (mid={}, spread={:.2}%{}{}{}{})",
            rfq_id,
            quantity,
            market_id,
            Px(price, 6),
            Px(mid_price, 6),
            effective_spread,
            if side_spread >= 0.0 && spread_multiplier >= 3.0 { " OVERLOAD 3x" } else if side_spread >= 0.0 && spread_multiplier > 1.0 { " LOW-ISS 2x" } else { "" },
            if side_spread >= 0.0 && depletion_coeff > 0.0 { format!(" depl={:.1}", depletion_coeff) } else { String::new() },
            if applied_impact_pct > 0.0 {
                format!(" impact={applied_impact_pct:.3}% (net={signed_net:.0})")
            } else {
                String::new()
            },
            if venue_override_applied {
                format!(
                    " venue-ovr({}{})",
                    venue.unwrap_or("?"),
                    venue_branch.map(|b| format!("/{b}")).unwrap_or_default()
                )
            } else {
                String::new()
            }
        );

        Ok(PricedQuote {
            market_id: market_id.to_string(),
            price: price_dec,
            quantity: quantity_dec,
            quote_quantity: quote_quantity_dec,
            price_str,
            quantity_str: quantity_dec_str,
            quote_quantity_str,
            lp_pays: (alloc_token.to_string(), lp_pays_amount),
            notional_usd,
            valid_for_secs,
            allocate_before_secs: rfq_config.allocate_before_secs,
            settle_before_secs: rfq_config.settle_before_secs,
            // Present only when the adjustment applied; its presence is what
            // arms the confirm-time re-check.
            pool_pricing: match impact_ctx {
                Some((cfg, depth)) if cfg.enabled => Some(PoolPricingSnapshot {
                    base_reserve: depth.base_reserve,
                    net_used: signed_net,
                    impact_pct: applied_impact_pct,
                    eff_spread_base,
                }),
                _ => None,
            },
        })
    }

    fn build_reject(&self, rfq_id: String, r: RejectInfo) -> RfqReject {
        RfqReject {
            rfq_id,
            lp_party_id: self.party_id.clone(),
            lp_name: self.lp_config.name.clone(),
            reason: r.reason as i32,
            reason_detail: r.reason_detail,
            rejected_at: Some(prost_types::Timestamp {
                seconds: clock::now_secs_i64(),
                nanos: 0,
            }),
            min_quantity: r.min_quantity,
            max_quantity: r.max_quantity,
        }
    }

    /// Reject for an RFQ that could not be priced in time.
    pub(crate) fn unavailable(&self, rfq_id: String) -> RfqResponse {
        RfqResponse::Reject(self.build_reject(
            rfq_id,
            RejectInfo::new(RfqRejectionReason::TemporarilyUnavailable, "Temporarily unavailable"),
        ))
    }

    /// LP display name (used by the V2 stream handshake / messages).
    pub fn lp_name(&self) -> &str {
        &self.lp_config.name
    }

    /// True when the pair's RFQ config opts out of V1 (`v1_enabled = false`).
    fn v1_disabled_for(&self, market_id: &str) -> bool {
        self.markets
            .iter()
            .find(|m| m.market_id == market_id)
            .and_then(|m| m.rfq.as_ref())
            .is_some_and(|r| !r.v1_enabled)
    }

    /// Handle an incoming (v1) RFQ request
    pub async fn handle_rfq_request(&self, request: RfqRequest) -> RfqResponse {
        let rfq_id = request.rfq_id.clone();

        if self.rfq_v2_only {
            tracing::warn!(
                "RFQ V1 request {} (market {}) received while rfq_v2_only=true — refusing to quote",
                rfq_id, request.market_id
            );
            return RfqResponse::Reject(self.build_reject(
                rfq_id,
                RejectInfo::new(
                    RfqRejectionReason::TemporarilyUnavailable,
                    "LP is RFQ V2 (AtomicDVP) only",
                ),
            ));
        }

        if self.v1_disabled_for(&request.market_id) {
            debug!("RFQ V1 request {} refused: market {} is V2-only", rfq_id, request.market_id);
            return RfqResponse::Reject(self.build_reject(
                rfq_id,
                RejectInfo::new(
                    RfqRejectionReason::MarketNotSupported,
                    "RFQ V1 not offered for this market",
                ),
            ));
        }

        let priced = match self
            // v1 RFQ is base-only (no quote-denominated sizing) and carries
            // no venue identity and no user party, so no per-party term.
            .price_rfq(&rfq_id, &request.market_id, request.direction, &request.quantity, "", true, None, None, None)
            .await
        {
            Ok(p) => p,
            Err(reject) => return RfqResponse::Reject(self.build_reject(rfq_id, reject)),
        };

        let quote_id = match clock::uuid_v7() {
            Ok(id) => id.to_string(),
            Err(e) => {
                warn!("RFQ {}: no quote id available: {:#}", rfq_id, e);
                return RfqResponse::Reject(self.build_reject(
                    rfq_id,
                    RejectInfo::new(
                        RfqRejectionReason::TemporarilyUnavailable,
                        "Temporarily unavailable",
                    ),
                ));
            }
        };
        let now_secs = clock::now_secs_i64();
        let valid_until_secs = now_secs.saturating_add(i64::from(priced.valid_for_secs));

        // Record trade for settlement verification (v1 only — V2 settles are
        // watcher-verified, never proposal-verified)
        {
            let now = std::time::Instant::now();
            let ttl = std::time::Duration::from_secs(u64::from(priced.valid_for_secs))
                .saturating_add(QUOTED_TRADE_GRACE);
            let mut trades = self.quoted_trades.lock().await;
            prune_expired_quoted_trades(&mut trades, now);
            trades.push(QuotedTrade {
                market_id: request.market_id.clone(),
                price: priced.price_str.clone(),
                base_quantity: priced.quantity_str.clone(),
                quote_quantity: priced.quote_quantity_str.clone(),
                expires_at: now.checked_add(ttl),
            });
        }

        RfqResponse::Quote(RfqQuote {
            rfq_id,
            quote_id,
            market_id: request.market_id,
            direction: request.direction,
            quantity: priced.quantity_str,
            price: priced.price_str,
            quote_quantity: priced.quote_quantity_str,
            valid_for_secs: priced.valid_for_secs,
            valid_until: Some(prost_types::Timestamp {
                seconds: valid_until_secs,
                nanos: 0,
            }),
            lp_party_id: self.party_id.clone(),
            lp_name: self.lp_config.name.clone(),
            quoted_at: Some(prost_types::Timestamp {
                seconds: now_secs,
                nanos: 0,
            }),
            allocate_before_secs: Some(priced.allocate_before_secs),
            settle_before_secs: Some(priced.settle_before_secs),
        })
    }
}

#[cfg(test)]
mod price_rfq_tests {
    use super::*;
    use crate::test_util::warn_logging;
    use uuid::Uuid;

    const MID: f64 = 0.0136; // EDELx ≈ $0.0136 (the pathological cheap-base case)

    /// Mid-map entry without pool depth (the pre-impact shape).
    fn mm(mid: f64) -> MarketMid {
        MarketMid { mid, pool_depth: None }
    }

    /// Zero-spread EDELx-USDC LP so price == mid, min base bound 50, min
    /// notional $10. `liquidity_manager: None` skips the balance gate.
    fn handler() -> RfqHandler {
        let lp_config: LiquidityProviderConfig =
            serde_json::from_str(r#"{"name":"LP test","min_notional_usd":10.0}"#).unwrap();
        let market: MarketConfig = serde_json::from_str(
            r#"{"market_id":"EDELx-USDC","rfq":{"min_quantity":"50","max_quantity":"10000","bid_spread_percent":0.0,"offer_spread_percent":0.0}}"#,
        )
        .unwrap();
        let mut mids = HashMap::new();
        mids.insert("EDELx-USDC".to_string(), mm(MID));
        RfqHandler {
            lp_config,
            markets: vec![market],
            venue_overrides: Vec::new(),
            mid_prices: Arc::new(RwLock::new(mids)),
            party_id: "lp::test".to_string(),
            quoted_trades: Arc::new(Mutex::new(Vec::new())),
            liquidity_manager: None,
            net_positions: None,
            rfq_v2_only: false,
        }
    }

    fn f(s: &str) -> f64 {
        s.parse().unwrap()
    }

    /// rfq_v2_only rejects every V1 request before pricing (belt-and-braces —
    /// the V1 stream is never opened in that mode), while the same request
    /// quotes normally with the switch off.
    #[tokio::test]
    async fn rfq_v2_only_rejects_v1_requests() {
        let req = || RfqRequest {
            rfq_id: "rfq-1".to_string(),
            market_id: "EDELx-USDC".to_string(),
            direction: 1,
            quantity: "1000".to_string(),
            ..Default::default()
        };

        let mut h = handler();
        h.rfq_v2_only = true;
        match h.handle_rfq_request(req()).await {
            RfqResponse::Reject(r) => {
                assert_eq!(r.reason, RfqRejectionReason::TemporarilyUnavailable as i32);
                assert!(r.reason_detail.unwrap().contains("V2"));
            }
            RfqResponse::Quote(_) => panic!("must not quote V1 in rfq_v2_only mode"),
        }

        // Same request with the switch off quotes (1000 EDELx ≈ $13.6 > $10).
        match handler().handle_rfq_request(req()).await {
            RfqResponse::Quote(_) => {}
            RfqResponse::Reject(r) => {
                panic!("expected quote with switch off: {:?}", r.reason_detail)
            }
        }
    }

    /// `v1_enabled = false` refuses V1 for that market only; the V2 pricing
    /// path for the same market is untouched, and the default stays V1-on.
    #[tokio::test]
    async fn v1_disabled_market_refuses_v1_but_still_prices_v2() {
        let req = || RfqRequest {
            rfq_id: "rfq-1".to_string(),
            market_id: "EDELx-USDC".to_string(),
            direction: 1,
            quantity: "1000".to_string(),
            ..Default::default()
        };
        assert!(handler().markets[0].rfq.as_ref().is_some_and(|r| r.v1_enabled), "default on");

        let mut h = handler();
        if let Some(rfq) = h.markets[0].rfq.as_mut() {
            rfq.v1_enabled = false;
        }
        match h.handle_rfq_request(req()).await {
            RfqResponse::Reject(r) => {
                assert_eq!(r.reason, RfqRejectionReason::MarketNotSupported as i32);
                assert!(r.reason_detail.unwrap_or_default().contains("V1"));
            }
            RfqResponse::Quote(_) => panic!("must not quote V1 on a V2-only market"),
        }
        // The shared pricing path (what V2 calls) still prices the market.
        let priced = h
            .price_rfq("q-1", "EDELx-USDC", 1, "1000", "", false, None, None, None)
            .await;
        assert!(priced.is_ok(), "V2 pricing must be unaffected");

        let parsed: MarketConfig = serde_json::from_str(
            r#"{"market_id":"X-CC","rfq":{"min_quantity":"1","max_quantity":"2","v1_enabled":false}}"#,
        )
        .unwrap();
        assert!(parsed.rfq.is_some_and(|r| !r.v1_enabled), "parses from toml/json");
    }

    /// Quote-denominated buy: "pay 50 USDC" prices at $50 (clears the $10
    /// floor) and derives base = 50 / price.
    #[tokio::test]
    async fn quote_denominated_inverts_and_passes_min_notional() {
        // direction 1 = buy.
        let priced = match handler().price_rfq("t", "EDELx-USDC", 1, "", "50", true, None, None, None).await {
            Ok(p) => p,
            Err(e) => panic!("quote-denominated 50 USDC must be quotable (>$10): {:?}", e.reason_detail),
        };
        // Quote leg is the exact taker input.
        assert!((f(&priced.quote_quantity_str) - 50.0).abs() < 1e-6);
        // Base derived from price (== mid at zero spread).
        assert!((f(&priced.quantity_str) - 50.0 / MID).abs() < 1e-3, "{}", priced.quantity_str);
    }

    /// Base-denominated path is unchanged: quote = base * price. 1000 EDELx ≈
    /// $13.6 clears the $10 floor.
    #[tokio::test]
    async fn base_denominated_unchanged() {
        let priced = match handler().price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await {
            Ok(p) => p,
            Err(e) => panic!("1000 EDELx base ($13.6) is within [50, 10000] and >$10: {:?}", e.reason_detail),
        };
        assert!((f(&priced.quantity_str) - 1000.0).abs() < 1e-6);
        assert!((f(&priced.quote_quantity_str) - 1000.0 * MID).abs() < 1e-6);
    }

    /// A quote-denominated request that inverts to a base below the base
    /// min_quantity is rejected on the (moved) base bound, not silently taken.
    #[tokio::test]
    async fn quote_denominated_below_base_min_rejected() {
        // 0.5 USDC / 0.0136 ≈ 36.8 EDELx < min 50.
        let err = match handler().price_rfq("t", "EDELx-USDC", 1, "", "0.5", true, None, None, None).await {
            Ok(_) => panic!("derived base below min_quantity must reject"),
            Err(e) => e,
        };
        assert!(matches!(err.reason, RfqRejectionReason::AmountTooSmall));
        assert!(err.reason_detail.as_deref().unwrap_or("").contains("Min quantity"));
    }

    /// V2 (`enforce_min_notional = false`) quotes dust the V1 path refuses:
    /// 100 EDELx ≈ $1.36 is under the $10 floor but above the base min (50).
    /// The server charges the user the 3x dust fee; the LP pays nothing on V2,
    /// so the floor must not fire. The base `min_quantity` bound still applies
    /// on both paths.
    #[tokio::test]
    async fn v2_skips_min_notional_floor_but_keeps_base_bound() {
        // V1: $1.36 < $10 → refused on the notional floor.
        let err = match handler().price_rfq("t", "EDELx-USDC", 1, "100", "", true, None, None, None).await {
            Ok(_) => panic!("V1 dust must still reject on min_notional_usd"),
            Err(e) => e,
        };
        assert!(matches!(err.reason, RfqRejectionReason::AmountTooSmall));
        assert!(err.reason_detail.as_deref().unwrap_or("").contains("Min notional"));

        // V2: same request quotes.
        let priced = match handler().price_rfq("t", "EDELx-USDC", 1, "100", "", false, None, None, None).await {
            Ok(p) => p,
            Err(e) => panic!("V2 dust must be quotable: {:?}", e.reason_detail),
        };
        assert!((f(&priced.quantity_str) - 100.0).abs() < 1e-6);

        // V2 still enforces the base min_quantity bound (49 < 50).
        let err = match handler().price_rfq("t", "EDELx-USDC", 1, "49", "", false, None, None, None).await {
            Ok(_) => panic!("V2 below base min_quantity must reject"),
            Err(e) => e,
        };
        assert!(matches!(err.reason, RfqRejectionReason::AmountTooSmall));
        assert!(err.reason_detail.as_deref().unwrap_or("").contains("Min quantity"));
    }

    /// A stale non-CC balance is rejected with its own reason, not quoted from.
    #[tokio::test]
    async fn stale_balances_rejected_with_distinct_reason() {
        let lm = agent_logic::liquidity::LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::from(100)).await;
        lm.update_token_balance("EDELx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::new(1, 1)).await;
        let mut h = handler();
        h.liquidity_manager = Some(Arc::clone(&lm));

        lm.set_stale_after(std::time::Duration::ZERO);
        let err = match h.price_rfq("t", "EDELx-USDC", 1, "1000", "", false, None, None, None).await {
            Ok(_) => panic!("stale balance must reject"),
            Err(e) => e,
        };
        assert!(matches!(err.reason, RfqRejectionReason::TemporarilyUnavailable));
        assert_eq!(err.reason_detail.as_deref(), Some("Balances stale"));

        lm.set_stale_after(agent_logic::liquidity::DEFAULT_BALANCE_STALE_AFTER);
        if let Err(e) = h.price_rfq("t", "EDELx-USDC", 1, "1000", "", false, None, None, None).await {
            panic!("fresh balance must quote: {:?}", e.reason_detail);
        }
    }

    /// The liquidity gate's fee headroom is V1-only: the LP pays its own
    /// dvp+alloc fees on a V1 settle (~$4 worst non-dust ⇒ 44 CC at $0.10 ×
    /// 1.1 margin), but pays NOTHING on V2 — a credit-poor LP must still quote V2.
    #[tokio::test]
    async fn v1_fee_headroom_requires_cc_but_v2_needs_none() {
        let lm = agent_logic::liquidity::LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::from(6)).await; // 1 CC free above the 5 reserve
        lm.update_token_balance("EDELx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::new(1, 1)).await; // $0.10 per CC
        lm.update_prepaid(Decimal::ONE, std::time::Instant::now()).await; // 1 CC of fee credit
        let mut h = handler();
        h.liquidity_manager = Some(lm);

        // V1 (enforce_min_notional=true): fee_cc = 4×(0.3+0.7)/0.10×1.1 = 44 CC
        // needed for fees, 1 CC free ⇒ rejected on liquidity, not min-notional
        // (1000 EDELx ≈ $13.6 clears the $10 floor).
        let err = match h.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await {
            Ok(_) => panic!("V1 must reject on CC fee headroom"),
            Err(e) => e,
        };
        assert!(matches!(err.reason, RfqRejectionReason::TemporarilyUnavailable));
        assert_eq!(err.reason_detail.as_deref(), Some("Insufficient liquidity"));

        // V2 (false): fee headroom is ZERO — same 1 free CC quotes fine.
        if let Err(e) = h.price_rfq("t", "EDELx-USDC", 1, "1000", "", false, None, None, None).await {
            panic!("V2 must quote with no CC headroom: {:?}", e.reason_detail);
        }
    }

    /// V1 fee headroom is prepaid fee capacity, not wallet CC: a 0-CC LP quotes
    /// on enough credit, rejects on too little, and holds off while it is unknown.
    #[tokio::test]
    async fn v1_fee_headroom_uses_prepaid_capacity() {
        let lm = agent_logic::liquidity::LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::ZERO).await;
        lm.update_token_balance("EDELx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::new(1, 1)).await; // 44 CC of worst-case V1 fees
        let mut h = handler();
        h.liquidity_manager = Some(Arc::clone(&lm));
        let Err(unknown) = h.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await else { panic!("V1 must wait for the prepaid figure") };
        assert!(matches!(unknown.reason, RfqRejectionReason::TemporarilyUnavailable));
        assert_eq!(unknown.reason_detail.as_deref(), Some("Balances loading"));

        lm.update_prepaid(Decimal::from(40), std::time::Instant::now()).await;
        let Err(short) = h.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await else { panic!("40 CC of credit is short of 44") };
        assert_eq!(short.reason_detail.as_deref(), Some("Insufficient liquidity"));

        lm.update_prepaid(Decimal::from(50), std::time::Instant::now()).await;
        if let Err(e) = h.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await {
            panic!("50 CC of credit covers the V1 fees: {:?}", e.reason_detail);
        }
    }

    #[test]
    fn v1_fee_headroom_scales_with_the_order_book_discount() {
        assert_eq!(v1_fee_headroom_usd(None, Some(dec("90"))), Some(dec("0.4")));
        assert_eq!(v1_fee_headroom_usd(Some(1_000_000.0), Some(dec("90"))), Some(dec("400.12")));
        assert_eq!(v1_fee_headroom_usd(None, Some(dec("12.5"))), Some(dec("3.5")));
        assert_eq!(v1_fee_headroom_usd(None, Some(Decimal::ZERO)), Some(Decimal::from(4)));
        // Out of range reads as full price, never as a free settle
        for bad in [dec("100"), dec("-5"), dec("150")] {
            assert_eq!(v1_fee_headroom_usd(None, Some(bad)), Some(Decimal::from(4)), "{bad}");
        }
        assert_eq!(v1_fee_headroom_usd(Some(1e33), Some(dec("90"))), None);
    }

    /// The discount from the prepaid poll lowers the V1 fee headroom: 10% of 44 CC, with the
    /// settlement's own traffic hold, fits in 10 CC of credit; the full 44 does not.
    #[tokio::test]
    async fn v1_fee_headroom_uses_the_cached_discount() {
        let lm = agent_logic::liquidity::LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::ZERO).await;
        lm.update_token_balance("EDELx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::new(1, 1)).await;
        lm.update_prepaid(Decimal::from(10), std::time::Instant::now()).await;
        let mut h = handler();
        h.liquidity_manager = Some(Arc::clone(&lm));
        let Err(full) = h.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await else {
            panic!("10 CC of credit is short of the full 44")
        };
        assert_eq!(full.reason_detail.as_deref(), Some("Insufficient liquidity"));
        lm.set_orderbook_fee_discount_pct(Some(Decimal::from(90))).await;
        if let Err(e) = h.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await {
            panic!("4.4 CC of discounted fees fit in 10: {:?}", e.reason_detail);
        }
    }

    /// While the prepaid figure is unknown, a WARN at most once a minute per reason, not one per RFQ.
    #[tokio::test]
    async fn deferred_v1_quotes_warn_at_most_once_a_minute() {
        let logs = crate::test_util::LogBuf::default();
        let _guard = logs.capture(tracing::Level::WARN);
        let lm = agent_logic::liquidity::LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::ZERO).await;
        lm.update_token_balance("EDELx", Decimal::from(5000)).await;
        lm.update_cc_usd_rate(Decimal::new(1, 1)).await;
        let mut h = handler();
        h.liquidity_manager = Some(lm);
        for _ in 0..3 {
            let Err(e) = h.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await else { panic!("V1 must wait for the prepaid figure") };
            assert_eq!(e.reason_detail.as_deref(), Some("Balances loading"));
        }
        let warned = logs.count("rejected — Prepaid balance not loaded yet");
        assert!(warned <= 1, "{warned} WARN lines for 3 RFQs");
    }

    /// The stress coefficient widens a protective (>= 0) spread by the full
    /// multiplier but leaves a negative (aggressive) spread raw, so overload/
    /// depletion can only ever move the LP quote in its favour, never worsen it.
    #[test]
    fn stress_coefficient_only_widens_protective_spreads() {
        // Protective spread: full multiplier applied (e.g. overload 3 + depl 10).
        assert_eq!(stress_coefficient(2.5, 13.0), 13.0);
        assert_eq!(stress_coefficient(0.5, 3.0), 3.0);
        // Zero spread: multiplier returned but effect is nil (0 * m == 0).
        assert_eq!(stress_coefficient(0.0, 5.0), 5.0);
        // Aggressive (below-mid) spread: honoured raw — NOT amplified (no fire-sale).
        assert_eq!(stress_coefficient(-2.4, 13.0), 1.0);
        assert_eq!(stress_coefficient(-0.1, 3.0), 1.0);
    }

    /// A negative offer_spread (aggressive below-mid sell to offload inventory)
    /// is accepted — not rejected by the `price <= 0` guard — and prices exactly
    /// `mid * (1 + offer_spread/100)`, i.e. below mid. With `liquidity_manager:
    /// None` and no overload the coefficient is 1, pinning down that the negative
    /// spread is honoured at its raw configured value.
    #[tokio::test]
    async fn negative_offer_spread_sells_below_mid() {
        let lp_config: LiquidityProviderConfig =
            serde_json::from_str(r#"{"name":"LP test","min_notional_usd":10.0}"#).unwrap();
        // bid 2.5 + offer -2.4 → the EDELx/cETH 0.1%-spread offload config.
        let market: MarketConfig = serde_json::from_str(
            r#"{"market_id":"EDELx-USDC","rfq":{"min_quantity":"50","max_quantity":"10000","bid_spread_percent":2.5,"offer_spread_percent":-2.4}}"#,
        )
        .unwrap();
        let mut mids = HashMap::new();
        mids.insert("EDELx-USDC".to_string(), mm(MID));
        let handler = RfqHandler {
            lp_config,
            markets: vec![market],
            venue_overrides: Vec::new(),
            mid_prices: Arc::new(RwLock::new(mids)),
            party_id: "lp::test".to_string(),
            quoted_trades: Arc::new(Mutex::new(Vec::new())),
            liquidity_manager: None,
            net_positions: None,
            rfq_v2_only: false,
        };
        // direction 1 = buy (LP sells base); 1000 EDELx ≈ $13.3 clears the $10 floor.
        let priced = match handler.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await {
            Ok(p) => p,
            Err(e) => panic!("negative offer_spread must be quotable, not rejected: {:?}", e.reason_detail),
        };
        let expected = MID * (1.0 - 0.024);
        assert!((f(&priced.price_str) - expected).abs() < 1e-9, "price {} vs expected {}", priced.price_str, expected);
        assert!(f(&priced.price_str) < MID, "aggressive offer must be below mid");
    }

    /// `disable_overload_spread_widening` pins the spread at its raw configured
    /// value under real sequencer overload, while an unflagged market still
    /// widens 3x. Coefficient 0.45 ∈ [0.4, 0.5) triggers overload (3x
    /// multiplier) WITHOUT tripping the RFQ-reject threshold (0.4). Safe with
    /// concurrent tests: they use zero spreads (0 × 3 = 0) or a negative spread
    /// (stress-gated to raw), so a transient global overload cannot move them.
    #[tokio::test]
    async fn disable_overload_widening_pins_raw_spread() {
        let _overload_guard = crate::test_util::OVERLOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let lp_config: LiquidityProviderConfig =
            serde_json::from_str(r#"{"name":"LP test","min_notional_usd":10.0}"#).unwrap();
        // Same bid spread on both markets; only the flag differs. The absent
        // flag on the second market also proves the serde default is `false`.
        let pinned: MarketConfig = serde_json::from_str(
            r#"{"market_id":"EDELx-USDC","rfq":{"min_quantity":"50","max_quantity":"10000","bid_spread_percent":2.5,"offer_spread_percent":-2.4,"disable_overload_spread_widening":true,"disable_depletion_spread_widening":true}}"#,
        )
        .unwrap();
        let widening: MarketConfig = serde_json::from_str(
            r#"{"market_id":"EDELx-USDCx","rfq":{"min_quantity":"50","max_quantity":"10000","bid_spread_percent":2.5,"offer_spread_percent":-2.4}}"#,
        )
        .unwrap();
        let mut mids = HashMap::new();
        mids.insert("EDELx-USDC".to_string(), mm(MID));
        mids.insert("EDELx-USDCx".to_string(), mm(MID));
        let handler = RfqHandler {
            lp_config,
            markets: vec![pinned, widening],
            venue_overrides: Vec::new(),
            mid_prices: Arc::new(RwLock::new(mids)),
            party_id: "lp::test".to_string(),
            quoted_trades: Arc::new(Mutex::new(Vec::new())),
            liquidity_manager: None,
            net_positions: None,
            rfq_v2_only: false,
        };

        agent_logic::forecast::update_forecast(0, Some("0.45".to_string()));
        assert!(agent_logic::forecast::is_sequencer_overloaded(), "0.45 < 0.5 must count as overload");
        assert!(!agent_logic::forecast::is_rfq_rejected_by_overload(), "0.45 >= 0.4 must still quote");

        // direction 2 = user sells → LP bids mid - bid_spread. 1000 EDELx ≈ $13 clears the floor.
        let pinned_bid = handler.price_rfq("t", "EDELx-USDC", 2, "1000", "", true, None, None, None).await;
        let widened_bid = handler.price_rfq("t", "EDELx-USDCx", 2, "1000", "", true, None, None, None).await;
        // Reset global overload state BEFORE asserting so a failure cannot leak it.
        agent_logic::forecast::update_forecast(0, None);
        assert!(!agent_logic::forecast::is_sequencer_overloaded());

        let pinned_bid = match pinned_bid {
            Ok(p) => p,
            Err(e) => panic!("pinned market must quote under overload: {:?}", e.reason_detail),
        };
        let widened_bid = match widened_bid {
            Ok(p) => p,
            Err(e) => panic!("widening market must quote under overload: {:?}", e.reason_detail),
        };
        // Flagged market: raw 2.5% regardless of overload.
        let expected_raw = MID * (1.0 - 0.025);
        assert!((f(&pinned_bid.price_str) - expected_raw).abs() < 1e-9, "pinned {} vs {}", pinned_bid.price_str, expected_raw);
        // Unflagged market: 2.5% × 3 = 7.5% under overload (also proves flag default = false).
        let expected_widened = MID * (1.0 - 0.075);
        assert!((f(&widened_bid.price_str) - expected_widened).abs() < 1e-9, "widened {} vs {}", widened_bid.price_str, expected_widened);
    }

    /// Build the zero-spread handler() fixture with `[[venue_overrides]]`
    /// entries (JSON mirrors the TOML shape 1:1).
    fn handler_with_overrides(overrides_json: &str) -> RfqHandler {
        let mut h = handler();
        h.venue_overrides = serde_json::from_str(overrides_json).unwrap();
        h
    }

    /// A venue override re-prices ONLY the matching venue: the overlaid offer
    /// spread applies to that venue's quotes while another venue and the
    /// venue-less (V1) path keep the pair's raw config.
    #[tokio::test]
    async fn venue_override_changes_spread_for_matching_venue_only() {
        // Positive spread ⇒ overload-sensitive ⇒ hold the global-state lock.
        let _overload_guard = crate::test_util::OVERLOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let h = handler_with_overrides(
            r#"[{"venue":"walley","rfq":{"offer_spread_percent":2.0}}]"#,
        );

        // Matching venue: pair offer spread 0.0 overridden to 2.0.
        let priced = h
            .price_rfq("t", "EDELx-USDC", 1, "1000", "", true, Some("walley"), None, None)
            .await
            .expect("override venue must quote");
        let expected = MID * 1.02;
        assert!((f(&priced.price_str) - expected).abs() < 1e-9, "walley {} vs {}", priced.price_str, expected);

        // Non-matching venue and no venue: raw pair config (price == mid).
        for venue in [Some("lattice"), None] {
            let priced = h
                .price_rfq("t", "EDELx-USDC", 1, "1000", "", true, venue, None, None)
                .await
                .expect("non-override path must quote");
            assert!((f(&priced.price_str) - MID).abs() < 1e-9, "{:?} {} vs mid {}", venue, priced.price_str, MID);
        }
    }

    /// A venue override can pin widening for one venue while the pair keeps
    /// widening for everyone else — the venue-scoped mirror of
    /// `disable_overload_widening_pins_raw_spread`.
    #[tokio::test]
    async fn venue_override_pins_widening_for_matching_venue() {
        let _overload_guard = crate::test_util::OVERLOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let lp_config: LiquidityProviderConfig =
            serde_json::from_str(r#"{"name":"LP test","min_notional_usd":10.0}"#).unwrap();
        // Pair has NO disable flags — widens 3x under overload by default.
        let market: MarketConfig = serde_json::from_str(
            r#"{"market_id":"EDELx-USDC","rfq":{"min_quantity":"50","max_quantity":"10000","bid_spread_percent":2.5,"offer_spread_percent":-2.4}}"#,
        )
        .unwrap();
        let mut mids = HashMap::new();
        mids.insert("EDELx-USDC".to_string(), mm(MID));
        let handler = RfqHandler {
            lp_config,
            markets: vec![market],
            venue_overrides: serde_json::from_str(
                r#"[{"venue":"walley","rfq":{"disable_overload_spread_widening":true,"disable_depletion_spread_widening":true}}]"#,
            )
            .unwrap(),
            mid_prices: Arc::new(RwLock::new(mids)),
            party_id: "lp::test".to_string(),
            quoted_trades: Arc::new(Mutex::new(Vec::new())),
            liquidity_manager: None,
            net_positions: None,
            rfq_v2_only: false,
        };

        agent_logic::forecast::update_forecast(0, Some("0.45".to_string()));
        assert!(agent_logic::forecast::is_sequencer_overloaded());

        // direction 2 = user sells → LP bids mid - bid_spread.
        let pinned = handler.price_rfq("t", "EDELx-USDC", 2, "1000", "", true, Some("walley"), None, None).await;
        let widened = handler.price_rfq("t", "EDELx-USDC", 2, "1000", "", true, Some("lattice"), None, None).await;
        // Reset global overload state BEFORE asserting so a failure cannot leak it.
        agent_logic::forecast::update_forecast(0, None);

        let pinned = pinned.expect("override venue must quote under overload");
        let widened = widened.expect("other venue must quote under overload");
        // Override venue: raw 2.5% regardless of overload.
        let expected_raw = MID * (1.0 - 0.025);
        assert!((f(&pinned.price_str) - expected_raw).abs() < 1e-9, "pinned {} vs {}", pinned.price_str, expected_raw);
        // Everyone else: 2.5% × 3 = 7.5%.
        let expected_widened = MID * (1.0 - 0.075);
        assert!((f(&widened.price_str) - expected_widened).abs() < 1e-9, "widened {} vs {}", widened.price_str, expected_widened);
    }

    /// `enabled = false` in an override closes the pair to that venue only;
    /// the venue-less path (and other venues) still quote.
    #[tokio::test]
    async fn venue_override_disabled_venue_rejected() {
        let h = handler_with_overrides(r#"[{"venue":"walley","rfq":{"enabled":false}}]"#);

        let err = match h
            .price_rfq("t", "EDELx-USDC", 1, "1000", "", true, Some("walley"), None, None)
            .await
        {
            Ok(_) => panic!("venue-disabled override must reject"),
            Err(e) => e,
        };
        assert!(matches!(err.reason, RfqRejectionReason::MarketNotSupported));
        assert!(err.reason_detail.as_deref().unwrap_or("").contains("venue"));

        if let Err(e) = h.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await {
            panic!("venue-less path must still quote: {:?}", e.reason_detail);
        }
    }

    /// A venue-scoped `min_quantity` bounds ONLY that venue's requests.
    #[tokio::test]
    async fn venue_override_min_quantity_bound() {
        let h = handler_with_overrides(r#"[{"venue":"walley","rfq":{"min_quantity":"2000"}}]"#);

        let err = match h
            .price_rfq("t", "EDELx-USDC", 1, "1000", "", true, Some("walley"), None, None)
            .await
        {
            Ok(_) => panic!("1000 < venue min 2000 must reject"),
            Err(e) => e,
        };
        assert!(matches!(err.reason, RfqRejectionReason::AmountTooSmall));
        assert_eq!(err.min_quantity.as_deref(), Some("2000"), "reject must carry the VENUE bound");

        // Pair default min (50) still governs the venue-less path.
        if let Err(e) = h.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await {
            panic!("1000 > pair min 50 must quote without the override: {:?}", e.reason_detail);
        }
    }

    // Size-aware pricing

    use agent_logic::pool_impact::PoolDepth;

    const R: f64 = 1_000_000.0; // synthetic size reference

    /// Market with a NEGATIVE offer spread, positive bid spread, wide bounds
    /// and a `pool_impact` section; enabled/depth are per-test knobs.
    fn impact_handler(enabled: bool, with_depth: bool) -> RfqHandler {
        let lp_config: LiquidityProviderConfig =
            serde_json::from_str(r#"{"name":"LP test","min_notional_usd":0.0}"#).unwrap();
        let market: MarketConfig = serde_json::from_str(&format!(
            r#"{{"market_id":"TKN-USDCx","rfq":{{"min_quantity":"1","max_quantity":"10000000",
                "bid_spread_percent":2.55,"offer_spread_percent":-1.95,
                "pool_impact":{{"enabled":{enabled},"max_impact_percent":50.0,
                                "max_pool_fraction":0.9,"impact_multiplier":1.0,
                                "free_zone_base":0.0,"window_hours":24.0}}}}}}"#,
        ))
        .unwrap();
        let mut mids = HashMap::new();
        mids.insert(
            "TKN-USDCx".to_string(),
            MarketMid {
                mid: MID,
                pool_depth: with_depth.then(|| PoolDepth {
                    base_reserve: R,
                }),
            },
        );
        RfqHandler {
            lp_config,
            markets: vec![market],
            venue_overrides: Vec::new(),
            mid_prices: Arc::new(RwLock::new(mids)),
            party_id: "lp::test".to_string(),
            quoted_trades: Arc::new(Mutex::new(Vec::new())),
            liquidity_manager: None,
            net_positions: None,
            rfq_v2_only: false,
        }
    }

    fn tracker() -> Arc<agent_logic::net_position::NetPositionTracker> {
        let path = std::env::temp_dir()
            .join("silvana-rfq-impact-tests")
            .join(format!("{}.json", Uuid::now_v7()));
        let _ = std::fs::create_dir_all(path.parent().unwrap());
        agent_logic::net_position::NetPositionTracker::load_or_new(
            path,
            24.0,
            agent_logic::config::RfqV2Config::default().stale_pending_after(),
        )
    }

    /// INVARIANT 1: a negative offer spread still receives the adjustment,
    /// because it composes outside the stress coefficient.
    #[tokio::test]
    async fn negative_offer_spread_still_receives_impact() {
        let h = impact_handler(true, true);
        // Buy 100k against a 1M reference from net 0.
        let priced = h
            .price_rfq("t", "TKN-USDCx", 1, "100000", "", false, None, None, Some("party-a::1"))
            .await
            .expect("must quote");
        let impact = 100.0 * 0.1 / 0.9;
        let expected = MID * (1.0 + (-1.95 + impact) / 100.0);
        assert!(
            (f(&priced.price_str) - expected).abs() < 1e-9,
            "price {} vs expected {} (impact must survive the negative spread)",
            priced.price_str,
            expected
        );
        assert!(f(&priced.price_str) > MID, "11.1% impact must overwhelm the -1.95% shift");
        let pp = priced.pool_pricing.expect("applied impact must be carried on PricedQuote");
        assert!((pp.impact_pct - impact).abs() < 1e-9);
        assert_eq!(pp.base_reserve, R);
        assert_eq!(pp.eff_spread_base, -1.95);
    }

    /// INVARIANT 2: no depth produces byte-identical wire strings to a handler
    /// with no config at all. Same for shadow mode with depth.
    #[tokio::test]
    async fn no_depth_and_shadow_are_byte_identical_to_legacy() {
        // dir=2 prices the POSITIVE 2.55 bid spread ⇒ overload-sensitive.
        let _overload_guard = crate::test_util::OVERLOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        // Legacy = section enabled but no depth arriving (the pre-A3 server).
        let legacy = impact_handler(true, false);
        let shadow = impact_handler(false, true);
        for (dir, qty, qq) in [(1, "100000", ""), (2, "100000", ""), (1, "", "1360")] {
            let l = legacy
                .price_rfq("t", "TKN-USDCx", dir, qty, qq, false, None, None, Some("p::1"))
                .await
                .expect("legacy must quote");
            let s = shadow
                .price_rfq("t", "TKN-USDCx", dir, qty, qq, false, None, None, Some("p::1"))
                .await
                .expect("shadow must quote");
            assert_eq!(l.price_str, s.price_str, "dir={dir}");
            assert_eq!(l.quantity_str, s.quantity_str, "dir={dir}");
            assert_eq!(l.quote_quantity_str, s.quote_quantity_str, "dir={dir}");
            assert!(l.pool_pricing.is_none(), "no-depth must not arm the re-check");
            assert!(s.pool_pricing.is_none(), "shadow must not arm the re-check");
            // And both equal the raw -1.95/2.55 spread math.
            let expected = if dir == 1 { MID * (1.0 - 0.0195) } else { MID * (1.0 - 0.0255) };
            assert!((f(&l.price_str) - expected).abs() < 1e-12);
        }
    }

    /// Buy X then sell X returns the net to ≈0, so the next quote on either
    /// side carries only that trade's own size term.
    #[tokio::test]
    async fn round_trip_ends_with_fresh_counterparty_pricing() {
        // dir=2 legs price the POSITIVE bid spread ⇒ overload-sensitive.
        let _overload_guard = crate::test_util::OVERLOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut h = impact_handler(true, true);
        let t = tracker();
        h.net_positions = Some(t.clone());

        // Fresh-counterparty reference prices for a small follow-up trade.
        let fresh_buy = h
            .price_rfq("t", "TKN-USDCx", 1, "1000", "", false, None, None, Some("bob::1"))
            .await
            .unwrap();
        let fresh_sell = h
            .price_rfq("t", "TKN-USDCx", 2, "1000", "", false, None, None, Some("bob::1"))
            .await
            .unwrap();

        // Alice round-trips 200k.
        t.record_confirm("q-buy", Some("alice::1"), "TKN", 200_000.0);
        t.settle("q-buy");
        t.record_confirm("q-sell", Some("alice::1"), "TKN", -200_000.0);
        t.settle("q-sell");
        assert!(t.net("alice::1", "TKN").abs() < 1.0);

        let rt_buy = h
            .price_rfq("t", "TKN-USDCx", 1, "1000", "", false, None, None, Some("alice::1"))
            .await
            .unwrap();
        let rt_sell = h
            .price_rfq("t", "TKN-USDCx", 2, "1000", "", false, None, None, Some("alice::1"))
            .await
            .unwrap();
        // Decay over test microseconds is negligible; prices agree to <1e-9.
        assert!((f(&rt_buy.price_str) - f(&fresh_buy.price_str)).abs() < 1e-9);
        assert!((f(&rt_sell.price_str) - f(&fresh_sell.price_str)).abs() < 1e-9);
    }

    /// With the net accumulating, each successive same-size buy quotes a
    /// strictly higher offer price.
    #[tokio::test]
    async fn buy_and_hold_widens_progressively() {
        let mut h = impact_handler(true, true);
        let t = tracker();
        h.net_positions = Some(t.clone());

        let mut last = 0.0;
        for i in 0..5 {
            let priced = h
                .price_rfq("t", "TKN-USDCx", 1, "50000", "", false, None, None, Some("party-b::1"))
                .await
                .unwrap();
            let p = f(&priced.price_str);
            assert!(p > last, "step {i}: {p} must exceed {last}");
            last = p;
            let qid = format!("q{i}");
            t.record_confirm(&qid, Some("party-b::1"), "TKN", 50_000.0);
            t.settle(&qid);
        }
    }

    /// Quote-denominated mode: the solution satisfies b·price = Q, checked
    /// numerically for consistency and monotonicity.
    #[tokio::test]
    async fn quote_denominated_solves_fixed_point() {
        let h = impact_handler(true, true);
        // Pay 1,360 USDCx (≈ 100k base at the unadjusted mid).
        let priced = h
            .price_rfq("t", "TKN-USDCx", 1, "", "1360", false, None, None, Some("party-b::1"))
            .await
            .expect("must quote");
        let b = f(&priced.quantity_str);
        let p = f(&priced.price_str);
        // The two legs are consistent to the bisection tolerance plus the
        // {:.10} wire-string rounding of the price (~4e-9 relative here).
        assert!((b * p - 1360.0).abs() / 1360.0 < 1e-7, "b·p = {} vs Q = 1360", b * p);
        // The derived base is STRICTLY LESS than the impact-free inversion —
        // slicing the request cannot manufacture extra base.
        let naive_b = 1360.0 / (MID * (1.0 - 0.0195));
        assert!(b < naive_b, "impact must shrink the base leg: {b} vs naive {naive_b}");
        // And the impact actually applied is the marginal charge at b.
        let pp = priced.pool_pricing.expect("applied");
        let expect_impact = {
            let u = (b / R).clamp(0.0, 0.9);
            100.0 * u / (1.0 - u)
        };
        assert!((pp.impact_pct - expect_impact).abs() < 1e-6);
    }

    /// The sell side keys on negative net: a net-seller gets a lower bid, a
    /// net-buyer selling back gets the plain bid.
    #[tokio::test]
    async fn sell_side_sign_conventions() {
        // dir=2 prices the POSITIVE bid spread ⇒ overload-sensitive.
        let _overload_guard = crate::test_util::OVERLOAD_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let mut h = impact_handler(true, true);
        let t = tracker();
        h.net_positions = Some(t.clone());

        // seller::1 has net-sold us 300k (net = -300k).
        t.record_confirm("s1", Some("seller::1"), "TKN", -300_000.0);
        t.settle("s1");
        // buyer::1 holds +300k (round-tripping back).
        t.record_confirm("b1", Some("buyer::1"), "TKN", 300_000.0);
        t.settle("b1");

        let widened = h
            .price_rfq("t", "TKN-USDCx", 2, "10000", "", false, None, None, Some("seller::1"))
            .await
            .unwrap();
        let plain = h
            .price_rfq("t", "TKN-USDCx", 2, "10000", "", false, None, None, Some("buyer::1"))
            .await
            .unwrap();
        assert!(
            f(&widened.price_str) < f(&plain.price_str),
            "persistent net-seller must be bid lower: {} vs {}",
            widened.price_str,
            plain.price_str
        );
        // The round-tripping buyer pays no sell-side penalty at all: the plain
        // bid equals the raw 2.55% spread.
        let raw_bid = MID * (1.0 - 0.0255);
        assert!((f(&plain.price_str) - raw_bid).abs() < 1e-9);
    }

    // Garbage-rate and out-of-range inputs

    /// handler() with a custom EDELx-USDC mid and max_quantity.
    fn handler_at(mid: f64, max_quantity: &str) -> RfqHandler {
        let mut h = handler();
        h.markets = vec![serde_json::from_str(&format!(
            r#"{{"market_id":"EDELx-USDC","rfq":{{"min_quantity":"50","max_quantity":"{max_quantity}","bid_spread_percent":0.0,"offer_spread_percent":0.0}}}}"#
        ))
        .unwrap()];
        h.mid_prices = Arc::new(RwLock::new(HashMap::from([(
            "EDELx-USDC".to_string(),
            mm(mid),
        )])));
        h
    }

    async fn lm_with(
        margin: f64,
        tokens: &[(&str, Decimal)],
        cc_usd_rate: Decimal,
    ) -> Arc<LiquidityManager> {
        let lm = LiquidityManager::new(5.0, margin, 4.0, 12.0, 1.0);
        lm.update_cc_balance(Decimal::from(100)).await;
        for (token, balance) in tokens {
            lm.update_token_balance(token, *balance).await;
        }
        lm.update_cc_usd_rate(cc_usd_rate).await;
        lm
    }

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    #[test]
    fn v1_fee_headroom_follows_the_fee_rule() {
        assert_eq!(v1_fee_headroom_usd(None, None), Some(Decimal::from(4)));
        assert_eq!(v1_fee_headroom_usd(Some(13.6), None), Some(Decimal::from(4)));
        assert_eq!(v1_fee_headroom_usd(Some(1_000_000.0), None), Some(dec("4001.2")));
        assert_eq!(v1_fee_headroom_usd(Some(1e33), None), None);
        assert_eq!(v1_fee_headroom_usd(Some(3e31), None), None);
        assert_eq!(v1_fee_headroom_usd(Some(f64::NAN), None), None);
    }

    // An unusable CC/USD rate gives the Decimal::MAX fee sentinel; V1 rejects
    // before adding or formatting it
    #[tokio::test]
    async fn fee_sentinel_from_garbage_rate_rejects() {
        let _logs = warn_logging();
        let garbage = Decimal::new(1, 28);
        let mut h = handler();
        h.liquidity_manager =
            Some(lm_with(2.0, &[("EDELx", Decimal::from(5000))], garbage).await);
        let err = h
            .price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None)
            .await
            .err()
            .expect("garbage rate must reject");
        assert!(matches!(err.reason, RfqRejectionReason::TemporarilyUnavailable));
        assert_eq!(err.reason_detail.as_deref(), Some("Insufficient liquidity"));

        // CC allocation: the fee sentinel would be added to the CC leg
        let market: MarketConfig = serde_json::from_str(
            r#"{"market_id":"CC-USDC","rfq":{"min_quantity":"50","max_quantity":"10000","bid_spread_percent":0.0,"offer_spread_percent":0.0}}"#,
        )
        .unwrap();
        let mut h = handler();
        h.markets = vec![market];
        h.mid_prices = Arc::new(RwLock::new(HashMap::from([("CC-USDC".to_string(), mm(0.15))])));
        let lm = lm_with(2.0, &[("USDC", Decimal::from(1000))], garbage).await;
        lm.update_cc_balance(Decimal::from(1_000_000)).await;
        h.liquidity_manager = Some(lm);
        let err = h
            .price_rfq("t", "CC-USDC", 1, "1000", "", true, None, None, None)
            .await
            .err()
            .expect("garbage rate must reject the CC leg");
        assert_eq!(err.reason_detail.as_deref(), Some("Insufficient liquidity"));
    }

    // A CC allocation plus a large (non-sentinel) fee past Decimal range rejects
    #[tokio::test]
    async fn cc_leg_plus_fee_overflow_rejects() {
        let market: MarketConfig = serde_json::from_str(
            r#"{"market_id":"CC-USDC","rfq":{"min_quantity":"50","max_quantity":"1e30","bid_spread_percent":0.0,"offer_spread_percent":0.0}}"#,
        )
        .unwrap();
        let mut h = handler();
        h.markets = vec![market];
        h.mid_prices = Arc::new(RwLock::new(HashMap::from([("CC-USDC".to_string(), mm(0.15))])));
        let lm = lm_with(1.1, &[("USDC", Decimal::from(1000))], Decimal::new(1, 3)).await;
        lm.update_cc_balance(Decimal::from(1_000_000)).await;
        h.liquidity_manager = Some(lm.clone());
        assert!(lm.estimate_fee_cc(Decimal::from_scientific("3e25").unwrap()).await < Decimal::MAX, "fee stays below the sentinel");
        let err = h
            .price_rfq("t", "CC-USDC", 1, "5e28", "", true, None, None, None)
            .await
            .err()
            .expect("CC leg plus fees past Decimal range must reject");
        assert_eq!(err.reason_detail.as_deref(), Some("Insufficient liquidity"));
    }

    // Liquidity rejects log amounts at or above 1e27 without panicking
    #[tokio::test]
    async fn liquidity_reject_logs_huge_amounts_without_panic() {
        let _logs = warn_logging();
        let huge = dec("5000000000000000000000000000");
        let mut h = handler_at(MID, "1e30");
        h.liquidity_manager =
            Some(lm_with(1.1, &[("EDELx", huge)], Decimal::new(1, 1)).await);
        // base short (V2, no fee headroom), then base and CC short (V1)
        for v1 in [false, true] {
            let err = h
                .price_rfq("t", "EDELx-USDC", 1, "6e27", "", v1, None, None, None)
                .await
                .err()
                .expect("must reject on liquidity");
            assert_eq!(err.reason_detail.as_deref(), Some("Insufficient liquidity"), "v1={v1}");
        }

        // Fee capacity short only, with a fee estimate above 1e27
        let mut h = handler();
        let lm = lm_with(1.1, &[("EDELx", Decimal::from(5000))], Decimal::new(1, 28)).await;
        lm.update_prepaid(Decimal::from(100), std::time::Instant::now()).await;
        h.liquidity_manager = Some(lm);
        let err = h
            .price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None)
            .await
            .err()
            .expect("must reject on CC fee headroom");
        assert_eq!(err.reason_detail.as_deref(), Some("Insufficient liquidity"));
    }

    // An allocation that does not fit a Decimal fails closed instead of reading as zero
    #[tokio::test]
    async fn allocation_beyond_decimal_range_fails_closed() {
        let mut h = handler_at(1e30, "10000");
        h.liquidity_manager =
            Some(lm_with(1.1, &[("USDC", Decimal::from(1000))], Decimal::new(1, 1)).await);
        let err = h
            .price_rfq("t", "EDELx-USDC", 2, "1000", "", false, None, None, None)
            .await
            .err()
            .expect("a 1e33 quote leg must not pass the liquidity gate");
        assert!(matches!(err.reason, RfqRejectionReason::TemporarilyUnavailable));
        assert_eq!(err.reason_detail.as_deref(), Some("Insufficient liquidity"));
    }

    // A V1 notional whose fee headroom is out of Decimal range is rejected as too large
    #[tokio::test]
    async fn v1_fee_headroom_out_of_range_rejects() {
        for mid in [1e30, 3e28] {
            let mut h = handler_at(mid, "10000");
            h.liquidity_manager =
                Some(lm_with(1.1, &[("EDELx", Decimal::from(5000))], Decimal::new(1, 1)).await);
            let err = h
                .price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None)
                .await
                .err()
                .expect("must reject");
            assert!(matches!(err.reason, RfqRejectionReason::AmountTooLarge), "mid {mid}");
        }
    }

    // Wire amounts beyond Decimal range reject instead of signing zero amounts
    #[tokio::test]
    async fn wire_amounts_beyond_decimal_range_reject() {
        let h = handler_at(1e30, "10000");
        let err = h
            .price_rfq("t", "EDELx-USDC", 1, "1000", "", false, None, None, None)
            .await
            .err()
            .expect("must reject");
        assert!(matches!(err.reason, RfqRejectionReason::TemporarilyUnavailable));
        assert_eq!(err.reason_detail.as_deref(), Some("Price computation error"));
    }

    // A quote leg that rounds to zero at 10 decimals is refused, never signed
    #[tokio::test]
    async fn zero_rounded_leg_rejects() {
        let h = handler_at(1e-14, "10000");
        let err = h
            .price_rfq("t", "EDELx-USDC", 1, "1000", "", false, None, None, None)
            .await
            .err()
            .expect("must reject");
        assert!(matches!(err.reason, RfqRejectionReason::TemporarilyUnavailable));
        assert_eq!(err.reason_detail.as_deref(), Some("Price computation error"));

        // A small but representable leg still quotes.
        let ok = handler_at(1e-9, "10000")
            .price_rfq("t", "EDELx-USDC", 1, "1000", "", false, None, None, None)
            .await;
        assert!(ok.is_ok(), "{:?}", ok.err().map(|e| e.reason_detail));
    }

    // A large base request signs its exact digits, cut toward zero past 10 decimals
    #[tokio::test]
    async fn base_request_signs_its_exact_digits() {
        let h = handler_at(MID, "1000000000000");
        for (dir, req, want) in [
            (2, "40360000000.1234567890", "40360000000.1234567890"),
            (1, "40360000000.1234567890", "40360000000.1234567890"),
            (2, "12345678901.1235", "12345678901.1235000000"),
            (2, "40360000000.12345678909", "40360000000.1234567890"),
            (1, "1000.99999999999", "1000.9999999999"),
        ] {
            let priced = h
                .price_rfq("t", "EDELx-USDC", dir, req, "", false, None, None, None)
                .await
                .unwrap_or_else(|e| panic!("{req} must quote: {:?}", e.reason_detail));
            assert_eq!(priced.quantity_str, want, "{req}");
            assert_eq!(priced.quantity, dec(want), "{req}");
            assert!(priced.quantity <= dec(req), "{req}: signed base above the request");
            // The confirm signs this Decimal; it must decimal-equal the quoted string.
            assert_eq!(dec(&atomic_quote::render_decimal(priced.quantity).unwrap()), dec(&priced.quantity_str));
            let lp_leg = if dir == 1 { priced.quantity } else { priced.quote_quantity };
            assert_eq!(priced.lp_pays.1, lp_leg, "{req}");
        }

        // The V1 quote and the recorded trade carry the same base string.
        let req = RfqRequest {
            rfq_id: "rfq-1".to_string(),
            market_id: "EDELx-USDC".to_string(),
            direction: 2,
            quantity: "40360000000.1234567890".to_string(),
            ..Default::default()
        };
        match h.handle_rfq_request(req).await {
            RfqResponse::Quote(q) => assert_eq!(q.quantity, "40360000000.1234567890"),
            RfqResponse::Reject(r) => panic!("expected a quote: {:?}", r.reason_detail),
        }
        let trades = h.quoted_trades.lock().await;
        assert_eq!(trades.last().map(|t| t.base_quantity.as_str()), Some("40360000000.1234567890"));
    }

    // At a tiny price the quote leg uses the full-precision price, not the price string
    #[tokio::test]
    async fn tiny_price_quote_leg_keeps_full_precision() {
        let mid = 2.0123456789e-9;
        let base = "40360000000.1234567890";
        let priced = handler_at(mid, "1000000000000")
            .price_rfq("t", "EDELx-USDC", 2, base, "", false, None, None, None)
            .await
            .expect("must quote");
        assert_eq!(priced.price_str, "0.0000000020");
        assert_eq!(priced.quantity_str, base);
        assert_eq!(priced.quote_quantity_str, format!("{:.10}", f(base) * mid));
        assert!((f(&priced.quote_quantity_str) - f(base) * 2e-9).abs() > 0.4);
    }

    // Scientific-notation base requests still quote, at their exact value
    #[tokio::test]
    async fn scientific_base_request_quotes() {
        let mut h = handler();
        h.markets = vec![serde_json::from_str(
            r#"{"market_id":"EDELx-USDC","rfq":{"min_quantity":"0.0000000001","max_quantity":"1000000000000","bid_spread_percent":0.0,"offer_spread_percent":0.0}}"#,
        )
        .unwrap()];
        for (req, want) in [
            ("9.088e-7", "0.0000009088"),
            ("4.036E10", "40360000000.0000000000"),
            ("1.5e+3", "1500.0000000000"),
            ("1.23456789012345e3", "1234.5678901234"),
        ] {
            let priced = h
                .price_rfq("t", "EDELx-USDC", 2, req, "", false, None, None, None)
                .await
                .unwrap_or_else(|e| panic!("{req} must quote: {:?}", e.reason_detail));
            assert_eq!(priced.quantity_str, want, "{req}");
        }
    }

    // A string whose exact parse would disagree with the priced f64 signs the priced amount
    #[tokio::test]
    async fn base_parse_never_diverges_from_the_priced_amount() {
        for (mid, max, req) in [
            (0.01, "1000000", "5.0000000000000000000000000000000001e4"),
            (0.01, "1000000", "9.9999000000000000000000000000000001e1"),
            (0.01, "1000000", "99999.000000000000000000000000000001"),
            (0.01, "1000000", "50000.00000000000000000000000000000000001"),
            (0.01, "1000000", "5e4"),
            (2e-9, "100000000000", "0.00000000000000009999999999995e27"),
        ] {
            let h = handler_at(mid, max);
            for dir in [1, 2] {
                let priced = h
                    .price_rfq("t", "EDELx-USDC", dir, req, "", false, None, None, None)
                    .await
                    .unwrap_or_else(|e| panic!("{req} must quote: {:?}", e.reason_detail));
                let want = f64::from_str(req).unwrap();
                assert_eq!(priced.quantity_str, format!("{want:.10}"), "{req} dir {dir}");
            }
        }
    }

    // Ordinary base requests render as the f64 strings did; quote-sized requests are unchanged
    #[tokio::test]
    async fn ordinary_requests_render_as_before() {
        let h = handler();
        for req in ["1000", "50", "99.99", "1234.5", "9999.123456789"] {
            for dir in [1, 2] {
                let priced = h
                    .price_rfq("t", "EDELx-USDC", dir, req, "", false, None, None, None)
                    .await
                    .unwrap_or_else(|e| panic!("{req} must quote: {:?}", e.reason_detail));
                let q = f(req);
                assert_eq!(priced.quantity_str, format!("{q:.10}"), "{req}");
                assert_eq!(priced.quote_quantity_str, format!("{:.10}", q * MID), "{req}");
                assert_eq!(priced.price_str, format!("{MID:.10}"));
                assert_eq!(priced.quantity.scale(), 10, "{req}");
            }
        }
        let priced = h
            .price_rfq("t", "EDELx-USDC", 1, "", "50", false, None, None, None)
            .await
            .expect("quote-sized request must quote");
        assert_eq!(priced.quantity_str, format!("{:.10}", 50.0 / MID));
    }

    // A quote-sized request signs the requested quote digits, not the f64's rendering of them
    #[tokio::test]
    async fn a_quote_sized_request_signs_its_own_quote_digits() {
        let h = handler_at(MID, "1000000000000");
        for dir in [1, 2] {
            for req in ["12345678.1234567891", "50", "1234.5678901234", "99.99"] {
                let priced = h
                    .price_rfq("t", "EDELx-USDC", dir, "", req, false, None, None, None)
                    .await
                    .unwrap_or_else(|e| panic!("{req} must quote: {:?}", e.reason_detail));
                assert_eq!(priced.quote_quantity, dec(req), "{req} dir {dir}");
                assert_eq!(priced.quote_quantity_str, render_10dp(dec(req)), "{req} dir {dir}");
            }
        }
        assert_ne!(format!("{:.10}", f("12345678.1234567891")), "12345678.1234567891");
    }

    #[test]
    fn render_10dp_pads_without_overflowing() {
        assert_eq!(render_10dp(dec("1000")), "1000.0000000000");
        assert_eq!(render_10dp(dec("0.0000009088")), "0.0000009088");
        // Past the mantissa it keeps fewer decimals instead of overflowing.
        assert_eq!(render_10dp(dec("6000000000000000000000000000")), "6000000000000000000000000000.0");
        assert_eq!(render_10dp(Decimal::MAX), Decimal::MAX.to_string());
    }

    // A max_quantity that is not a positive number closes the market instead of lifting the cap
    #[tokio::test]
    async fn unusable_max_quantity_rejects() {
        for max in ["lots", "inf", "NaN", "0", "-5", ""] {
            let err = handler_at(MID, max)
                .price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None)
                .await
                .err()
                .unwrap_or_else(|| panic!("max_quantity {max:?} must reject"));
            assert!(matches!(err.reason, RfqRejectionReason::MarketNotSupported), "{max:?}");
        }
    }

    #[tokio::test]
    async fn v1_quote_validity_matches_valid_for_secs() {
        let req = RfqRequest {
            rfq_id: "rfq-1".to_string(),
            market_id: "EDELx-USDC".to_string(),
            direction: 1,
            quantity: "1000".to_string(),
            ..Default::default()
        };
        match handler().handle_rfq_request(req).await {
            RfqResponse::Quote(q) => {
                let quoted = q.quoted_at.unwrap().seconds;
                let until = q.valid_until.unwrap().seconds;
                assert_eq!(until - quoted, i64::from(q.valid_for_secs));
                assert!(quoted > 1_700_000_000);
                assert_eq!(Uuid::parse_str(&q.quote_id).unwrap().get_version_num(), 7);
            }
            RfqResponse::Reject(r) => panic!("expected a quote: {:?}", r.reason_detail),
        }
    }

    /// Zero-spread LP with one side closed per market: `EDELx-USDC` refuses the
    /// offer side (the wind-down shape), `EDELx-USDCx` refuses the bid side.
    fn one_sided_handler() -> RfqHandler {
        let lp_config: LiquidityProviderConfig =
            serde_json::from_str(r#"{"name":"LP test","min_notional_usd":10.0}"#).unwrap();
        let bid_only: MarketConfig = serde_json::from_str(
            r#"{"market_id":"EDELx-USDC","rfq":{"min_quantity":"50","max_quantity":"10000","bid_spread_percent":0.0,"offer_spread_percent":0.0,"disable_offer_side":true}}"#,
        )
        .unwrap();
        let offer_only: MarketConfig = serde_json::from_str(
            r#"{"market_id":"EDELx-USDCx","rfq":{"min_quantity":"50","max_quantity":"10000","bid_spread_percent":0.0,"offer_spread_percent":0.0,"disable_bid_side":true}}"#,
        )
        .unwrap();
        let mut mids = HashMap::new();
        mids.insert("EDELx-USDC".to_string(), mm(MID));
        mids.insert("EDELx-USDCx".to_string(), mm(MID));
        RfqHandler {
            lp_config,
            markets: vec![bid_only, offer_only],
            venue_overrides: Vec::new(),
            mid_prices: Arc::new(RwLock::new(mids)),
            party_id: "lp::test".to_string(),
            quoted_trades: Arc::new(Mutex::new(Vec::new())),
            liquidity_manager: None,
            net_positions: None,
            rfq_v2_only: false,
        }
    }

    /// A closed side is refused as MarketNotSupported while the open side still
    /// prices at exactly the ungated mid — the gate must not skew the survivor.
    #[tokio::test]
    async fn a_closed_side_is_refused_and_the_open_side_is_unchanged() {
        let handler = one_sided_handler();
        // direction 1 = user buys base (LP offers); 2 = user sells (LP bids).
        let refused = handler.price_rfq("t", "EDELx-USDC", 1, "1000", "", true, None, None, None).await;
        let err = refused.err().expect("a closed offer side must not quote");
        assert_eq!(err.reason, RfqRejectionReason::MarketNotSupported);
        // Pin WHICH gate refused: several paths share MarketNotSupported.
        assert_eq!(err.reason_detail.as_deref(), Some("RFQ not available for this side"));

        let open = match handler.price_rfq("t", "EDELx-USDC", 2, "1000", "", true, None, None, None).await {
            Ok(p) => p,
            Err(e) => panic!("the open bid side must still quote: {:?}", e.reason_detail),
        };
        assert!((f(&open.price_str) - MID).abs() < 1e-12, "price {} vs mid {}", open.price_str, MID);

        // Mirror: bid closed, offer open.
        let refused = handler.price_rfq("t", "EDELx-USDCx", 2, "1000", "", true, None, None, None).await;
        let err = refused.err().expect("a closed bid side must not quote");
        assert_eq!(err.reason, RfqRejectionReason::MarketNotSupported);

        let open = match handler.price_rfq("t", "EDELx-USDCx", 1, "1000", "", true, None, None, None).await {
            Ok(p) => p,
            Err(e) => panic!("the open offer side must still quote: {:?}", e.reason_detail),
        };
        assert!((f(&open.price_str) - MID).abs() < 1e-12, "price {} vs mid {}", open.price_str, MID);
    }

    /// Both flags absent — the shape of every market today — quotes both ways.
    #[tokio::test]
    async fn an_ungated_pair_quotes_both_directions() {
        let handler = handler();
        for direction in [1, 2] {
            if let Err(e) = handler
                .price_rfq("t", "EDELx-USDC", direction, "1000", "", true, None, None, None)
                .await
            {
                panic!("ungated direction {direction} must quote: {:?}", e.reason_detail);
            }
        }
    }

    /// Pricing treats any non-1 direction as a bid, so the bid gate must catch a
    /// malformed one rather than letting it through as the closed side.
    #[tokio::test]
    async fn a_malformed_direction_cannot_slip_a_closed_bid_side() {
        let handler = one_sided_handler();
        let refused = handler.price_rfq("t", "EDELx-USDCx", 3, "1000", "", true, None, None, None).await;
        let err = refused.err().expect("direction 3 must be refused on a closed bid side");
        assert_eq!(err.reason, RfqRejectionReason::MarketNotSupported);
    }
}
