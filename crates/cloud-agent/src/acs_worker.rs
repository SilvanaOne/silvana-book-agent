//! ACS worker — periodically refreshes the holdings cache from the ledger
//!
//! Runs every 30 seconds, queries the DAppProviderService for unlocked CC
//! amulets AND CIP-56 Holdings in ONE `GetActiveContracts` call, and refreshes
//! the shared `HoldingsCache` (authoritative reconciliation; the updates
//! watcher is the fast path). Also cleans up expired reservations each cycle.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::future::Future;
use std::sync::Arc;
use std::time::{Duration, Instant};

use rust_decimal::Decimal;
use tracing::{debug, info, warn};

use agent_logic::config::BaseConfig;
use agent_logic::liquidity::LiquidityManager;
use agent_logic::shutdown::Shutdown;
use agent_logic::supervise::{self, Bounded, Policy};
use orderbook_proto::ledger::{ActiveContractInfo, GetDsoRatesResponse};

use crate::holdings_cache::{
    instrument_key, CachedAmulet, CachedHolding, HoldingsCache, CC_INSTRUMENT, TEMPLATE_AMULET,
    TEMPLATE_HOLDING,
};
use crate::ledger_client::{self, DAppProviderClient};

/// ACS refresh interval
const REFRESH_INTERVAL_SECS: u64 = 30;

/// Least time from the end of one cycle to an early one asked for by the settlement check.
const WAKE_MIN_GAP: Duration = Duration::from_secs(2);

/// While the CC/USD rate cannot be refreshed, a warning at most this often.
const RATE_WARN_EVERY: Duration = Duration::from_secs(600);

/// Minimum request timeout for the streaming ACS snapshot fetch. The
/// channel-wide request timeout (default 120s) bounds the WHOLE streamed
/// response, so a large ACS could time out mid-stream on every refresh —
/// and a truncated snapshot must never drive eviction (it once evicted the
/// entire denomination ladder every tick: the mainnet split storm).
const ACS_REQUEST_TIMEOUT_SECS: u64 = 600;

/// Snapshot request timeout of the worker's client.
fn acs_request_timeout_secs(config: &BaseConfig) -> u64 {
    config.request_timeout_secs.max(ACS_REQUEST_TIMEOUT_SECS)
}

/// Bound on one fetch: a connect plus the snapshot stream, or the fallback's
/// two calls; above the client's own bounds for each.
fn fetch_budget(config: &BaseConfig) -> Duration {
    let request = acs_request_timeout_secs(config);
    ledger_client::connect_wait(config.connection_timeout_secs, request)
        .saturating_add(ledger_client::stream_wait(request))
}

/// Spawn the ACS worker background task; it restarts if it fails.
pub fn spawn_acs_worker(
    config: BaseConfig,
    cache: Arc<HoldingsCache>,
    liquidity_manager: Arc<LiquidityManager>,
    shutdown: Shutdown,
) -> anyhow::Result<()> {
    let s = shutdown.clone();
    supervise::spawn_supervised("ACS worker", shutdown, Policy::Restart, move || {
        run(config.clone(), cache.clone(), liquidity_manager.clone(), s.clone())
    })?;
    Ok(())
}

async fn run(
    config: BaseConfig,
    cache: Arc<HoldingsCache>,
    liquidity_manager: Arc<LiquidityManager>,
    shutdown: Shutdown,
) {
    info!("ACS worker started (refresh every {}s)", REFRESH_INTERVAL_SECS);
    let budget = fetch_budget(&config);
    let rate_wait = ledger_client::call_wait(acs_request_timeout_secs(&config));
    let mut rate_warned_at: Option<Instant> = None;
    let mut client: Option<DAppProviderClient> = None;

    loop {
        if shutdown.is_shutting_down() {
            info!("ACS worker shutting down");
            return;
        }

        // A request raised before this cycle starts is answered by it
        liquidity_manager.take_cc_refresh_request();
        let (cache_ref, lm, stop) = (&cache, &liquidity_manager, &shutdown);
        let warned_at = &mut rate_warned_at;
        let existing_client = client.take();
        let client_slot = &mut client;
        let apply = move |(mut c, fetched): (DAppProviderClient, Fetched)| async move {
            let applied = apply_holdings(cache_ref, lm, fetched).await;
            let refreshed = refresh_cc_usd_rate(c.get_dso_rates(), lm, stop, rate_wait).await;
            note_rate_refresh(refreshed, warned_at);
            // Reuse the healthy client/channel across cycles; if fetch failed or timed
            // out above, `apply` never runs and `client_slot` stays `None` so the next
            // cycle reconnects cleanly.
            *client_slot = Some(c);
            applied
        };
        let Some(applied) =
            cycle(&shutdown, budget, fetch_holdings(&config, existing_client), apply, &cache).await
        else {
            info!("ACS worker shutting down");
            return;
        };

        if wait_next_cycle(&shutdown, &liquidity_manager, applied).await {
            info!("ACS worker shutting down");
            return;
        }
    }
}

/// Wait for the next cycle: the full interval, or, after a cycle that applied a complete snapshot,
/// the minimum gap once the settlement check asks for an early CC refresh. True on shutdown.
async fn wait_next_cycle(shutdown: &Shutdown, lm: &LiquidityManager, applied: bool) -> bool {
    let interval = Duration::from_secs(REFRESH_INTERVAL_SECS);
    if !applied {
        return shutdown.sleep(interval).await;
    }
    if shutdown.sleep(WAKE_MIN_GAP).await {
        return true;
    }
    tokio::select! {
        stopped = shutdown.sleep(interval.saturating_sub(WAKE_MIN_GAP)) => stopped,
        () = lm.cc_refresh_requested() => {
            debug!("ACS worker: CC refresh requested, refreshing early");
            shutdown.is_shutting_down()
        }
    }
}

/// One fetch within `budget`, applied unbounded as that changes the cache, then reservation
/// cleanup; whether a complete snapshot was applied, or `None` on shutdown.
async fn cycle<T, F, A, Fut>(shutdown: &Shutdown, budget: Duration, fetch: F, apply: A, cache: &HoldingsCache) -> Option<bool>
where
    F: Future<Output = anyhow::Result<T>>,
    A: FnOnce(T) -> Fut,
    Fut: Future<Output = bool>,
{
    let applied = match supervise::bounded(shutdown, budget, fetch).await {
        Bounded::Done(Ok(fetched)) => apply(fetched).await,
        Bounded::Done(Err(e)) => {
            warn!("ACS worker refresh failed: {:#}", e);
            false
        }
        Bounded::Elapsed => {
            warn!(
                "ACS worker refresh failed: no result within {}s, retrying next cycle",
                budget.as_secs()
            );
            false
        }
        Bounded::Shutdown => return None,
    };
    cache.cleanup_expired_reservations().await;
    Some(applied)
}

/// What one fetch read from the ledger.
enum Fetched {
    /// The parsed snapshot, whether it is complete, and when it started.
    Snapshot {
        holdings: Vec<CachedHolding>,
        complete: bool,
        started: Instant,
    },
    /// The amulet-only fallback, after the snapshot call failed, and when it began.
    Amulets(Vec<AmuletInfo>, Instant),
}

/// Fetch amulets + CIP-56 holdings from the ledger, parsing each streamed
/// contract incrementally so the full protobuf ACS is never materialized.
/// It changes nothing in the cache, so it may be dropped at any point.
async fn fetch_holdings(
    config: &BaseConfig,
    existing_client: Option<DAppProviderClient>,
) -> anyhow::Result<(DAppProviderClient, Fetched)> {
    let mut client = match existing_client {
        Some(c) => c,
        None => DAppProviderClient::new(
            &config.orderbook_grpc_url,
            &config.party_id,
            &config.role,
            &config.private_key,
            config.token_ttl_secs,
            Some(config.node_name.as_str()),
            &config.ledger_service_public_key,
            Some(config.connection_timeout_secs),
            // Streaming ACS snapshots need headroom beyond the channel default —
            // this worker's client is only used for the refresh RPCs.
            Some(acs_request_timeout_secs(config)),
        )
        .await?,
    };

    // Snapshot start marks the merge boundary: cache entries discovered after
    // this instant (updates watcher / own tx results racing the snapshot)
    // survive the refresh.
    let started = Instant::now();
    let party_id = config.party_id.as_str();
    let fetched = match client
        .fold_active_contracts_partial(
            &[TEMPLATE_AMULET.to_string(), TEMPLATE_HOLDING.to_string()],
            Vec::new(),
            |holdings, contract| {
                if let Some(h) = parse_acs_holding_one(contract, party_id, started) {
                    holdings.push(h);
                }
            },
        )
        .await
    {
        Ok((holdings, complete)) => Fetched::Snapshot { holdings, complete, started },
        Err(e) => {
            // CC fallback: the lightweight GetAmulets RPC (no blobs — CC never
            // needs blobs for v1; V2 CC disclosure waits for the next full refresh)
            warn!(
                "holdings refresh failed ({:#}); using amulet-only fallback this cycle",
                e
            );
            let fallback_started = Instant::now();
            Fetched::Amulets(client.get_amulets().await?, fallback_started)
        }
    };
    Ok((client, fetched))
}

/// Merge a fetch into the cache, then update the liquidity manager's CC balance, dated from the
/// start of the read. In-memory only; true when a complete snapshot was applied.
async fn apply_holdings(
    cache: &Arc<HoldingsCache>,
    lm: &LiquidityManager,
    fetched: Fetched,
) -> bool {
    let complete_snapshot = matches!(fetched, Fetched::Snapshot { complete: true, .. });
    let cc_read_at = match fetched {
        Fetched::Snapshot { holdings, complete, started } => {
            debug!(
                "ACS worker: fetched {} holdings (complete={})",
                holdings.len(),
                complete
            );
            if complete {
                cache.refresh_from_acs_snapshot(holdings, started).await;
                // A complete snapshot supersedes the optimistic post-split
                // rungs recorded before it started (they are either in
                // `available` now or never materialized).
                cache.clear_pending_splits_before(started).await;
                Some(started)
            } else {
                // Truncated snapshot: the contracts we DID receive exist on
                // the ledger — merge them additively (backfills blobs and
                // refreshes TTLs) but never evict from partial data.
                warn!(
                    "ACS worker: snapshot incomplete ({} holdings) — merging additively, skipping eviction",
                    holdings.len()
                );
                cache.add_created(holdings).await;
                // A partial view must not stamp the CC balance as current.
                None
            }
        }
        Fetched::Amulets(amulets, started) => {
            let now = Instant::now();
            let cached: Vec<CachedAmulet> = amulets
                .into_iter()
                .map(|a| CachedAmulet {
                    contract_id: a.contract_id,
                    amount: a.amount,
                    discovered_at: now,
                })
                .collect();
            debug!("ACS worker: fetched {} amulets (fallback)", cached.len());
            cache.cc().refresh_from_acs(cached).await;
            Some(started)
        }
    };

    // Release temporary snapshot-parse heap pages back to the OS on Linux glibc.
    agent_logic::memory::trim_allocator();

    // Update liquidity manager with total CC (available minus consumed minus
    // V2-reserved; v1-reserved amulets are still on the ledger and their
    // commitment is tracked separately by LM). Only after a full snapshot or
    // a successful amulet refresh — never from a partial view.
    let Some(read_at) = cc_read_at else {
        return false;
    };
    let total_cc = cache.total_available_amount(CC_INSTRUMENT).await;
    lm.update_cc_balance_as_of(total_cc, read_at).await;
    complete_snapshot
}

/// Update the CC/USD rate for fee estimates and strategy amounts, waiting at most
/// `wait`; the error says why no rate was taken.
async fn refresh_cc_usd_rate<F>(
    fetch: F,
    lm: &LiquidityManager,
    shutdown: &Shutdown,
    wait: Duration,
) -> Result<(), String>
where
    F: Future<Output = anyhow::Result<GetDsoRatesResponse>>,
{
    match supervise::bounded(shutdown, wait, fetch).await {
        Bounded::Done(Ok(rates)) => match rates.cc_usd_rate.parse::<Decimal>() {
            Ok(rate) if rate > Decimal::ZERO => {
                lm.update_cc_usd_rate(rate).await;
                Ok(())
            }
            _ => Err(format!("unusable rate {:?}", rates.cc_usd_rate)),
        },
        Bounded::Done(Err(e)) => Err(format!("{e:#}")),
        Bounded::Elapsed => Err(format!("no answer within {}s", wait.as_secs())),
        Bounded::Shutdown => Ok(()),
    }
}

/// A failed rate refresh warns at most every [`RATE_WARN_EVERY`]; a success re-arms it.
fn note_rate_refresh(outcome: Result<(), String>, warned_at: &mut Option<Instant>) {
    match outcome {
        Ok(()) => *warned_at = None,
        Err(e) if warned_at.is_none_or(|at| at.elapsed() >= RATE_WARN_EVERY) => {
            *warned_at = Some(Instant::now());
            warn!("ACS worker: CC/USD rate not refreshed ({}); CC-quoted strategies hold once the last rate is too old", e);
        }
        Err(e) => debug!("ACS worker: CC/USD rate not refreshed: {}", e),
    }
}

fn struct_str<'a>(s: &'a prost_types::Struct, key: &str) -> Option<&'a str> {
    match s.fields.get(key)?.kind.as_ref()? {
        prost_types::value::Kind::StringValue(v) => Some(v.as_str()),
        _ => None,
    }
}

fn struct_nested_str<'a>(
    s: &'a prost_types::Struct,
    outer: &str,
    inner: &str,
) -> Option<&'a str> {
    match s.fields.get(outer)?.kind.as_ref()? {
        prost_types::value::Kind::StructValue(sub) => struct_str(sub, inner),
        _ => None,
    }
}

fn struct_is_unlocked(s: &prost_types::Struct) -> bool {
    matches!(
        s.fields.get("lock").and_then(|v| v.kind.as_ref()),
        None | Some(prost_types::value::Kind::NullValue(_))
    )
}

/// Parse one Amulet or Holding `ActiveContractInfo` directly from its protobuf
/// `create_arguments` struct without materializing an intermediate `serde_json::Value`.
pub(crate) fn parse_acs_holding_one(
    c: ActiveContractInfo,
    party_id: &str,
    now: Instant,
) -> Option<CachedHolding> {
    let args = c.create_arguments.as_ref()?;
    let is_amulet = c.template_id.contains("Splice.Amulet:Amulet")
        && !c.template_id.contains("Locked");
    let is_holding = !is_amulet
        && c.template_id.contains("Utility.Registry.Holding.V0.Holding:Holding");
    if !is_amulet && !is_holding {
        return None;
    }

    if is_amulet {
        let amount: Decimal = struct_nested_str(args, "amount", "initialAmount")
            .and_then(|s| s.parse().ok())?;
        let blob = (!c.created_event_blob.is_empty()).then(|| Arc::<str>::from(c.created_event_blob));
        Some(CachedHolding {
            contract_id: c.contract_id,
            template_id: c.template_id,
            instrument: CC_INSTRUMENT.to_string(),
            amount,
            created_event_blob: blob,
            synchronizer_id: c.synchronizer_id,
            discovered_at: now,
        })
    } else {
        let owner_ok = struct_str(args, "owner") == Some(party_id);
        if !owner_ok || !struct_is_unlocked(args) {
            return None;
        }
        let amount: Decimal = struct_str(args, "amount").and_then(|s| s.parse().ok())?;
        let admin = struct_nested_str(args, "instrument", "source")?;
        let id = struct_nested_str(args, "instrument", "id")?;
        let instrument = instrument_key(admin, id);
        let blob = (!c.created_event_blob.is_empty()).then(|| Arc::<str>::from(c.created_event_blob));
        Some(CachedHolding {
            contract_id: c.contract_id,
            template_id: c.template_id,
            instrument,
            amount,
            created_event_blob: blob,
            synchronizer_id: c.synchronizer_id,
            discovered_at: now,
        })
    }
}

/// Parse a mixed Amulet + Holding ACS snapshot into cache entries.
/// Amulet: skip Locked templates, amount = `amount.initialAmount`.
/// Holding: `owner == party` and `lock` null; amount = `amount`;
/// instrument = `instrument.{source,id}` (`InstrumentIdentifier`: admin lives
/// in `source`).
pub fn parse_acs_holdings(
    contracts: Vec<orderbook_proto::ledger::ActiveContractInfo>,
    party_id: &str,
) -> Vec<CachedHolding> {
    let now = std::time::Instant::now();
    contracts
        .into_iter()
        .filter_map(|c| parse_acs_holding_one(c, party_id, now))
        .collect()
}

/// Simple amulet info returned from ledger queries
pub struct AmuletInfo {
    pub contract_id: String,
    pub amount: Decimal,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn to_prost_value(v: &serde_json::Value) -> prost_types::Value {
        use prost_types::value::Kind;
        let kind = match v {
            serde_json::Value::Null => Kind::NullValue(0),
            serde_json::Value::Bool(b) => Kind::BoolValue(*b),
            serde_json::Value::Number(n) => Kind::NumberValue(n.as_f64().unwrap()),
            serde_json::Value::String(s) => Kind::StringValue(s.clone()),
            serde_json::Value::Array(a) => Kind::ListValue(prost_types::ListValue {
                values: a.iter().map(to_prost_value).collect(),
            }),
            serde_json::Value::Object(_) => Kind::StructValue(to_prost_struct(v)),
        };
        prost_types::Value { kind: Some(kind) }
    }

    fn to_prost_struct(v: &serde_json::Value) -> prost_types::Struct {
        prost_types::Struct {
            fields: v
                .as_object()
                .unwrap()
                .iter()
                .map(|(k, v)| (k.clone(), to_prost_value(v)))
                .collect(),
        }
    }

    fn holding_contract(payload: serde_json::Value) -> orderbook_proto::ledger::ActiveContractInfo {
        orderbook_proto::ledger::ActiveContractInfo {
            contract_id: "00cid".to_string(),
            template_id:
                "112742269c282ab77490b7933f65582bc223e3bf6c120d81e0799cf0d99ecd9e:Utility.Registry.Holding.V0.Holding:Holding"
                    .to_string(),
            entity_name: "Holding".to_string(),
            create_arguments: Some(to_prost_struct(&payload)),
            created_event_blob: "blob".to_string(),
            synchronizer_id: "sync".to_string(),
            network_id: String::new(),
        }
    }

    /// Real devnet Holding shape: `instrument: {id, scheme, source}` (the
    /// admin party lives in `source`); unlocked holdings omit `lock`.
    #[test]
    fn parses_real_holding_shape() {
        let lp = "lp::1220aa";
        let unlocked = holding_contract(serde_json::json!({
            "operator": "op::1220bb",
            "provider": "reg::1220cc",
            "registrar": "reg::1220cc",
            "owner": lp,
            "instrument": {
                "id": "USDC",
                "scheme": "RegistrarInternalScheme",
                "source": "test-token-1::122034"
            },
            "label": "",
            "amount": "1234.0000000000"
        }));
        let locked = holding_contract(serde_json::json!({
            "operator": "op::1220bb",
            "provider": "reg::1220cc",
            "registrar": "reg::1220cc",
            "owner": lp,
            "instrument": {
                "id": "USDC",
                "scheme": "RegistrarInternalScheme",
                "source": "test-token-1::122034"
            },
            "label": "",
            "amount": "1.6101587500",
            "lock": { "context": "alloc", "lockers": { "map": [] } }
        }));
        let other_owner = holding_contract(serde_json::json!({
            "owner": "someone-else::1220dd",
            "instrument": { "id": "USDC", "scheme": "RegistrarInternalScheme", "source": "test-token-1::122034" },
            "amount": "9.0"
        }));

        let parsed = parse_acs_holdings(vec![unlocked, locked, other_owner], lp);
        assert_eq!(parsed.len(), 1, "only the unlocked own holding survives");
        assert_eq!(parsed[0].instrument, "test-token-1::122034::USDC");
        assert_eq!(parsed[0].amount, Decimal::new(1234, 0));
    }

    async fn cache_with_expired_reservation() -> Arc<HoldingsCache> {
        let cache = HoldingsCache::new(false);
        let now = std::time::Instant::now();
        assert!(cache.reserve_v2(&["00gone".to_string()], "q", now).await);
        assert_eq!(cache.stats(CC_INSTRUMENT).await.2, 1);
        cache
    }

    fn nothing_to_apply(_: ()) -> std::future::Ready<bool> {
        std::future::ready(false)
    }

    // A refresh that never answers ends at the budget; the cleanup still runs
    #[tokio::test(start_paused = true)]
    async fn a_hung_refresh_is_bounded_and_the_cleanup_still_runs() {
        let cache = cache_with_expired_reservation().await;
        let hung = std::future::pending::<anyhow::Result<()>>();
        let ran = tokio::time::timeout(
            Duration::from_secs(3600),
            cycle(&Shutdown::new(), Duration::from_secs(60), hung, nothing_to_apply, &cache),
        )
        .await
        .expect("the budget ends the refresh");
        assert_eq!(ran, Some(false));
        assert_eq!(cache.stats(CC_INSTRUMENT).await.2, 0, "expired reservation cleaned");
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_a_refresh_in_progress() {
        let cache = cache_with_expired_reservation().await;
        let shutdown = Shutdown::new();
        shutdown.signal();
        let hung = std::future::pending::<anyhow::Result<()>>();
        assert_eq!(cycle(&shutdown, Duration::MAX, hung, nothing_to_apply, &cache).await, None);
    }

    // The cache update used to share the fetch budget, which could stop it halfway
    #[tokio::test(start_paused = true)]
    async fn the_cache_update_runs_outside_the_fetch_budget() {
        let cache = cache_with_expired_reservation().await;
        let applied = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let done = applied.clone();
        let fetched = async { Ok::<_, anyhow::Error>(()) };
        let apply = |()| async move {
            tokio::time::sleep(Duration::from_secs(120)).await;
            done.store(true, std::sync::atomic::Ordering::SeqCst);
            true
        };
        assert_eq!(cycle(&Shutdown::new(), Duration::from_secs(60), fetched, apply, &cache).await, Some(true));
        assert!(applied.load(std::sync::atomic::Ordering::SeqCst), "the update ran to its end");
        assert_eq!(cache.stats(CC_INSTRUMENT).await.2, 0, "the cleanup ran after it");
    }

    // The budget used to leave out the stream open deadline, so a slow open
    // followed by a long stream dropped the partial snapshot every cycle
    #[test]
    fn the_fetch_budget_covers_the_client_bounds() {
        let mut config = BaseConfig::test_minimal().unwrap();
        for connect_secs in [1, 30, 300] {
            for request in [30, 120, 600, 3600] {
                config.connection_timeout_secs = connect_secs;
                config.request_timeout_secs = request;
                let r = acs_request_timeout_secs(&config);
                let connect = Duration::from_secs(connect_secs + 15);
                let (open, stream_total) = (Duration::from_secs(r + 5), Duration::from_secs(r + 30));
                let budget = fetch_budget(&config);
                assert!(budget > connect + open + stream_total, "connect {connect_secs} request {request}");
                assert!(budget > connect + open + open, "the amulet fallback fits too");
            }
        }
    }

    fn rates(rate: &str) -> GetDsoRatesResponse {
        GetDsoRatesResponse { cc_usd_rate: rate.to_string(), ..Default::default() }
    }

    // A refresh takes only a positive rate, and says why it took none
    #[tokio::test]
    async fn a_rate_refresh_takes_only_a_usable_rate() {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        let shutdown = Shutdown::new();
        let refresh = |reply: anyhow::Result<GetDsoRatesResponse>| {
            refresh_cc_usd_rate(std::future::ready(reply), &lm, &shutdown, Duration::from_secs(1))
        };
        for bad in ["", "abc", "0", "-0.07"] {
            assert!(refresh(Ok(rates(bad))).await.is_err(), "{bad}");
        }
        assert!(refresh(Err(anyhow::anyhow!("unavailable"))).await.is_err());
        assert_eq!(lm.cc_usd_rate().await, None);
        assert_eq!(refresh(Ok(rates("0.0746"))).await, Ok(()));
        assert_eq!(lm.cc_usd_rate().await, Some(Decimal::new(746, 4)));
        // A slow answer is dropped at the bound, and the last rate stays
        let slow = async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(rates("0.08"))
        };
        let e = refresh_cc_usd_rate(slow, &lm, &shutdown, Duration::from_millis(20)).await.unwrap_err();
        assert!(e.contains("no answer"), "{e}");
        assert_eq!(lm.cc_usd_rate().await, Some(Decimal::new(746, 4)));
    }

    // Failures warn once per window; a success re-arms the warning
    #[test]
    fn rate_refresh_failures_warn_at_most_once_per_window() {
        let logs = crate::test_util::LogBuf::default();
        let _guard = logs.capture(tracing::Level::WARN);
        let mut warned_at = None;
        for outcome in [Err("x".to_string()), Err("y".to_string()), Ok(()), Err("z".to_string())] {
            note_rate_refresh(outcome, &mut warned_at);
        }
        assert_eq!(logs.count("CC/USD rate not refreshed"), 2);
    }

    fn ago(secs: u64) -> Instant {
        Instant::now().checked_sub(Duration::from_secs(secs)).unwrap()
    }

    // With no request the next cycle comes after the full interval; a request ends the wait
    // once the minimum gap has passed, and requests collapse into one
    #[tokio::test(start_paused = true)]
    async fn an_early_cc_refresh_starts_the_next_cycle_after_the_minimum_gap() {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        let shutdown = Shutdown::new();
        let full = Duration::from_secs(REFRESH_INTERVAL_SECS);
        let timed = |started: tokio::time::Instant| started.elapsed();

        let started = tokio::time::Instant::now();
        assert!(!wait_next_cycle(&shutdown, &lm, true).await);
        assert_eq!(timed(started), full);

        lm.request_cc_refresh();
        let started = tokio::time::Instant::now();
        assert!(!wait_next_cycle(&shutdown, &lm, true).await);
        assert_eq!(timed(started), WAKE_MIN_GAP);

        let started = tokio::time::Instant::now();
        let request = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            lm.request_cc_refresh();
        };
        let (stopped, ()) = tokio::join!(wait_next_cycle(&shutdown, &lm, true), request);
        assert!(!stopped);
        assert_eq!(timed(started), Duration::from_secs(10));

        lm.request_cc_refresh();
        lm.request_cc_refresh();
        let started = tokio::time::Instant::now();
        assert!(!wait_next_cycle(&shutdown, &lm, true).await);
        assert_eq!(timed(started), WAKE_MIN_GAP);
        let started = tokio::time::Instant::now();
        assert!(!wait_next_cycle(&shutdown, &lm, true).await);
        assert_eq!(timed(started), full);
    }

    // A failed cycle waits the full interval, so a broken fetch cannot run every few seconds
    #[tokio::test(start_paused = true)]
    async fn a_cycle_that_applied_nothing_ignores_early_requests() {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        let shutdown = Shutdown::new();
        lm.request_cc_refresh();
        let started = tokio::time::Instant::now();
        assert!(!wait_next_cycle(&shutdown, &lm, false).await);
        assert_eq!(started.elapsed(), Duration::from_secs(REFRESH_INTERVAL_SECS));
        // The request is kept for the next cycle that applies a figure
        let started = tokio::time::Instant::now();
        assert!(!wait_next_cycle(&shutdown, &lm, true).await);
        assert_eq!(started.elapsed(), WAKE_MIN_GAP);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_wait_for_the_next_cycle() {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        let shutdown = Shutdown::new();
        let started = tokio::time::Instant::now();
        let stop = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            shutdown.signal();
        };
        let (stopped, ()) = tokio::join!(wait_next_cycle(&shutdown, &lm, true), stop);
        assert!(stopped);
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert!(wait_next_cycle(&shutdown, &lm, false).await);
        assert!(wait_next_cycle(&shutdown, &lm, true).await);
    }

    async fn cc_verdict(lm: &LiquidityManager) -> agent_logic::liquidity::Adoption {
        use agent_logic::liquidity::{CcWait, CC_TOKEN};
        let wait = CcWait { since: None, proposal_age: None, promised_cc: Decimal::ZERO };
        lm.proposal_check(CC_TOKEN, Decimal::from(100), Decimal::ZERO, &wait, Instant::now()).await
    }

    async fn lm_with_a_ledger_read() -> Arc<LiquidityManager> {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        lm.note_ledger_cc(Decimal::from(500), ago(1)).await;
        lm
    }

    // A CC figure is dated from the start of its read; a truncated snapshot changes nothing
    #[tokio::test]
    async fn a_cc_figure_is_dated_from_the_start_of_its_read() {
        use agent_logic::liquidity::Adoption;
        let cache = HoldingsCache::new(false);

        let lm = lm_with_a_ledger_read().await;
        let snapshot = Fetched::Snapshot { holdings: Vec::new(), complete: true, started: ago(2) };
        assert!(apply_holdings(&cache, &lm, snapshot).await);
        assert!(matches!(cc_verdict(&lm).await, Adoption::AwaitCc(_)), "read before the ledger read");

        let lm = lm_with_a_ledger_read().await;
        let snapshot = Fetched::Snapshot { holdings: Vec::new(), complete: true, started: Instant::now() };
        assert!(apply_holdings(&cache, &lm, snapshot).await);
        assert!(matches!(cc_verdict(&lm).await, Adoption::Reject(_)), "read after the ledger read");

        // The fallback applies its figure but allows no early cycle, which would retry the failing snapshot
        let lm = lm_with_a_ledger_read().await;
        assert!(!apply_holdings(&cache, &lm, Fetched::Amulets(Vec::new(), ago(2))).await);
        assert!(matches!(cc_verdict(&lm).await, Adoption::AwaitCc(_)), "amulet fallback");

        let lm = lm_with_a_ledger_read().await;
        let truncated = Fetched::Snapshot { holdings: Vec::new(), complete: false, started: ago(2) };
        assert!(!apply_holdings(&cache, &lm, truncated).await);
        assert_eq!(cc_verdict(&lm).await, Adoption::Defer("Balances not loaded yet".to_string()));
    }

    #[test]
    fn spawning_outside_a_runtime_is_an_error() {
        let config = BaseConfig::test_minimal().unwrap();
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        assert!(spawn_acs_worker(config, HoldingsCache::new(false), lm, Shutdown::new()).is_err());
    }
}
