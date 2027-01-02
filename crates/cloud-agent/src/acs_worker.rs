//! ACS worker — periodically refreshes the holdings cache from the ledger
//!
//! Every 30 seconds, and sooner when something asks for it, it brings its copy
//! of the holdings that the cache needs ([`HoldingsNeed`]) up to date
//! ([`HoldingsSync`]) and refreshes the shared `HoldingsCache` from it
//! (authoritative reconciliation; the updates watcher is the fast path). While
//! that call does not work it reads the whole list with `GetActiveContracts`,
//! or only CC with `GetAmulets` when no blobs are needed. Also cleans up
//! expired reservations each cycle.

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
use orderbook_proto::ledger::{
    ActiveContractInfo, GetDsoRatesResponse, SyncHoldingsRequest, SyncHoldingsResponse,
};

use crate::holdings_cache::{
    instrument_key, CachedAmulet, CachedHolding, HoldingsCache, HoldingsNeed, CC_INSTRUMENT,
    TEMPLATE_AMULET, TEMPLATE_HOLDING,
};
use crate::holdings_sync::{Answer, HoldingsSync, SYNC_BUDGET};
use crate::ledger_client::{self, DAppProviderClient};

/// ACS refresh interval
pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(30);

/// Least time from the end of one cycle to an early one.
const WAKE_MIN_GAP: Duration = Duration::from_secs(2);

/// How often the CC/USD rate is read, and how soon after a failure. It is valid for 30 minutes.
const RATE_EVERY: Duration = Duration::from_secs(300);
const RATE_RETRY: Duration = Duration::from_secs(30);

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

/// Bound on one fetch: a connect, the pages of a sync, and the snapshot stream, or the
/// fallback's two calls; above the client's own bounds for each.
fn fetch_budget(config: &BaseConfig) -> Duration {
    let request = acs_request_timeout_secs(config);
    ledger_client::connect_wait(config.connection_timeout_secs, request)
        .saturating_add(SYNC_BUDGET)
        .saturating_add(ledger_client::stream_wait(request))
}

/// Now, by the clock that the waits here follow.
pub(crate) fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

/// The ledger reads of this worker.
pub(crate) trait LedgerReads: Send {
    fn sync_page(
        &mut self,
        ask: SyncHoldingsRequest,
    ) -> impl Future<Output = anyhow::Result<SyncHoldingsResponse>> + Send;

    /// Every unlocked holding of `party_id` with its blob, and whether the list is complete.
    fn all_holdings(
        &mut self,
        party_id: &str,
        started: Instant,
    ) -> impl Future<Output = anyhow::Result<(Vec<CachedHolding>, bool)>> + Send;

    /// All unlocked CC, without blobs.
    fn amulets(&mut self) -> impl Future<Output = anyhow::Result<Vec<AmuletInfo>>> + Send;

    fn dso_rates(&mut self) -> impl Future<Output = anyhow::Result<GetDsoRatesResponse>> + Send;
}

impl LedgerReads for DAppProviderClient {
    async fn sync_page(&mut self, ask: SyncHoldingsRequest) -> anyhow::Result<SyncHoldingsResponse> {
        self.sync_holdings(ask).await
    }

    // Each streamed contract is parsed at once, so the full protobuf ACS is never materialized.
    async fn all_holdings(
        &mut self,
        party_id: &str,
        started: Instant,
    ) -> anyhow::Result<(Vec<CachedHolding>, bool)> {
        self.fold_active_contracts_partial(
            &[TEMPLATE_AMULET.to_string(), TEMPLATE_HOLDING.to_string()],
            Vec::new(),
            |holdings, contract| {
                if let Some(h) = parse_acs_holding_one(contract, party_id, started) {
                    holdings.push(h);
                }
            },
        )
        .await
    }

    async fn amulets(&mut self) -> anyhow::Result<Vec<AmuletInfo>> {
        self.get_amulets().await
    }

    async fn dso_rates(&mut self) -> anyhow::Result<GetDsoRatesResponse> {
        self.get_dso_rates().await
    }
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
    info!("ACS worker started (refresh every {}s)", REFRESH_INTERVAL.as_secs());
    let budget = fetch_budget(&config);
    let rate_wait = ledger_client::call_wait(acs_request_timeout_secs(&config));
    let connect = || create_client(&config);
    refresh_loop(connect, &config.party_id, budget, rate_wait, &cache, &liquidity_manager, &shutdown).await;
    info!("ACS worker shutting down");
}

async fn create_client(config: &BaseConfig) -> anyhow::Result<DAppProviderClient> {
    DAppProviderClient::new(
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
    .await
}

/// Refresh `cache` and the liquidity manager until shutdown.
async fn refresh_loop<R, C, Fut>(
    mut connect: C,
    party_id: &str,
    budget: Duration,
    rate_wait: Duration,
    cache: &Arc<HoldingsCache>,
    lm: &LiquidityManager,
    shutdown: &Shutdown,
) where
    R: LedgerReads,
    C: FnMut() -> Fut,
    Fut: Future<Output = anyhow::Result<R>>,
{
    let mut sync = HoldingsSync::default();
    let mut rate = RateReads::default();
    let mut client: Option<R> = None;

    while !shutdown.is_shutting_down() {
        // A request raised before this cycle starts is answered by it
        lm.take_cc_refresh_request();
        cache.take_refresh_request();
        let need = cache.need();
        let existing_client = client.take();
        let (sync_ref, connect_ref) = (&mut sync, &mut connect);
        let fetch = async move {
            let mut c = match existing_client {
                Some(c) => c,
                None => connect_ref().await?,
            };
            let fetched = fetch_holdings(&mut c, sync_ref, &need, party_id).await?;
            Ok((c, fetched))
        };
        let (rate_ref, client_slot) = (&mut rate, &mut client);
        let apply = move |(mut c, fetched): (R, Fetched)| async move {
            let early = apply_holdings(cache, lm, fetched).await;
            rate_ref.refresh_if_due(&mut c, lm, shutdown, rate_wait).await;
            // Reuse the healthy client/channel across cycles; if fetch failed or timed
            // out above, `apply` never runs and `client_slot` stays `None` so the next
            // cycle reconnects cleanly.
            *client_slot = Some(c);
            early
        };
        let Some(early) = cycle(shutdown, budget, fetch, apply, cache).await else {
            return;
        };
        if wait_next_cycle(shutdown, lm, cache, early).await {
            return;
        }
    }
}

/// Which requests may start the next cycle before the interval ends. Reading a whole list
/// early must stay rare, so that no fault makes a loop of it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Early {
    /// None: no complete figure was applied.
    Never,
    /// Only the settlement check's for CC: the next cycle may read the whole list.
    CcShort,
    /// Any: the next cycle reads what has changed, or only CC.
    Any,
}

/// Wait for the next cycle: the full interval, or the minimum gap once a request that `early`
/// allows is there. True on shutdown.
async fn wait_next_cycle(shutdown: &Shutdown, lm: &LiquidityManager, cache: &HoldingsCache, early: Early) -> bool {
    if early == Early::Never {
        return shutdown.sleep(REFRESH_INTERVAL).await;
    }
    if shutdown.sleep(WAKE_MIN_GAP).await {
        return true;
    }
    tokio::select! {
        stopped = shutdown.sleep(REFRESH_INTERVAL.saturating_sub(WAKE_MIN_GAP)) => stopped,
        () = lm.cc_refresh_requested() => {
            debug!("ACS worker: CC refresh requested, refreshing early");
            shutdown.is_shutting_down()
        }
        () = cache.refresh_requested(), if early == Early::Any => {
            debug!("ACS worker: holdings refresh requested, refreshing early");
            shutdown.is_shutting_down()
        }
    }
}

/// One fetch within `budget`, applied unbounded as that changes the cache, then reservation
/// cleanup; which requests may start the next one early, or `None` on shutdown.
async fn cycle<T, F, A, Fut>(shutdown: &Shutdown, budget: Duration, fetch: F, apply: A, cache: &HoldingsCache) -> Option<Early>
where
    F: Future<Output = anyhow::Result<T>>,
    A: FnOnce(T) -> Fut,
    Fut: Future<Output = Early>,
{
    let early = match supervise::bounded(shutdown, budget, fetch).await {
        Bounded::Done(Ok(fetched)) => apply(fetched).await,
        Bounded::Done(Err(e)) => {
            warn!("ACS worker refresh failed: {:#}", e);
            Early::Never
        }
        Bounded::Elapsed => {
            warn!(
                "ACS worker refresh failed: no result within {}s, retrying next cycle",
                budget.as_secs()
            );
            Early::Never
        }
        Bounded::Shutdown => return None,
    };
    cache.cleanup_expired_reservations().await;
    Some(early)
}

/// What one fetch read from the ledger, when it started, and what may start the next one early.
enum Fetched {
    /// The holdings that the cache needs, and whether these are all.
    Holdings {
        holdings: Vec<CachedHolding>,
        complete: bool,
        started: Instant,
        early: Early,
    },
    /// All unlocked CC, without blobs.
    Amulets {
        amulets: Vec<AmuletInfo>,
        started: Instant,
        early: Early,
    },
}

/// Fetch what the cache needs: what has changed since the last time, or while that does not
/// work the whole list, or only CC when that is enough.
/// It changes nothing in the cache, so it may be dropped at any point.
async fn fetch_holdings<R: LedgerReads>(
    client: &mut R,
    sync: &mut HoldingsSync,
    need: &HoldingsNeed,
    party_id: &str,
) -> anyhow::Result<Fetched> {
    // The start marks the merge boundary: cache entries discovered after
    // this instant (updates watcher / own tx results racing the fetch)
    // survive the refresh.
    let started = now();
    if let Some(Answer { holdings, reloaded }) = sync.read(client, need, started).await {
        let early = if reloaded { Early::CcShort } else { Early::Any };
        return Ok(Fetched::Holdings { holdings, complete: true, started, early });
    }

    let started = now();
    // The full read has no filter and always carries blobs; an agent that only pays and merges
    // does without its tokens until the sync works
    if need.instruments.is_some() && !need.blobs {
        return Ok(Fetched::Amulets { amulets: client.amulets().await?, started, early: Early::Any });
    }
    match client.all_holdings(party_id, started).await {
        Ok((holdings, complete)) => {
            let early = if complete { Early::CcShort } else { Early::Never };
            Ok(Fetched::Holdings { holdings, complete, started, early })
        }
        Err(e) => {
            // CC fallback: the lightweight GetAmulets RPC (no blobs — CC never
            // needs blobs for v1; V2 CC disclosure waits for the next full refresh)
            warn!(
                "holdings refresh failed ({:#}); using amulet-only fallback this cycle",
                e
            );
            let started = now();
            Ok(Fetched::Amulets { amulets: client.amulets().await?, started, early: Early::Never })
        }
    }
}

/// Merge a fetch into the cache, then update the liquidity manager's CC balance, dated from the
/// start of the read. In-memory only; which requests may start the next fetch early.
async fn apply_holdings(
    cache: &Arc<HoldingsCache>,
    lm: &LiquidityManager,
    fetched: Fetched,
) -> Early {
    let (cc_read_at, early) = match fetched {
        Fetched::Holdings { holdings, complete, started, early } => {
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
                (Some(started), early)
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
                (None, early)
            }
        }
        Fetched::Amulets { amulets, started, early } => {
            let cached: Vec<CachedAmulet> = amulets
                .into_iter()
                .map(|a| CachedAmulet {
                    contract_id: a.contract_id,
                    amount: a.amount,
                    discovered_at: started,
                })
                .collect();
            debug!("ACS worker: fetched {} amulets (fallback)", cached.len());
            cache.cc().refresh_from_acs(cached, started).await;
            (Some(started), early)
        }
    };

    // Release temporary snapshot-parse heap pages back to the OS on Linux glibc.
    agent_logic::memory::trim_allocator();

    // Update liquidity manager with total CC (available minus consumed minus
    // V2-reserved; v1-reserved amulets are still on the ledger and their
    // commitment is tracked separately by LM). Only after a full snapshot or
    // a successful amulet refresh — never from a partial view.
    let Some(read_at) = cc_read_at else {
        return early;
    };
    let total_cc = cache.total_available_amount(CC_INSTRUMENT).await;
    lm.update_cc_balance_as_of(total_cc, read_at).await;
    early
}

/// When the CC/USD rate is read next, and when a failure was last warned about.
#[derive(Default)]
struct RateReads {
    due: Option<Instant>,
    warned_at: Option<Instant>,
}

impl RateReads {
    async fn refresh_if_due<R: LedgerReads>(
        &mut self,
        client: &mut R,
        lm: &LiquidityManager,
        shutdown: &Shutdown,
        wait: Duration,
    ) {
        if self.due.is_some_and(|due| now() < due) {
            return;
        }
        let outcome = refresh_cc_usd_rate(client.dso_rates(), lm, shutdown, wait).await;
        self.due = now().checked_add(if outcome.is_ok() { RATE_EVERY } else { RATE_RETRY });
        note_rate_refresh(outcome, &mut self.warned_at);
    }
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
            created_at_micros: None,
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
            created_at_micros: None,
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
    use crate::holdings_cache::AVAILABLE_TTL_SECS;
    use crate::holdings_sync::fake::{FakeService, Fault, CBTC, USDC};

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

    fn nothing_to_apply(_: ()) -> std::future::Ready<Early> {
        std::future::ready(Early::Any)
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
        assert_eq!(ran, Some(Early::Never));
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
            Early::Any
        };
        assert_eq!(cycle(&Shutdown::new(), Duration::from_secs(60), fetched, apply, &cache).await, Some(Early::Any));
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
                assert!(budget > connect + SYNC_BUDGET + open + stream_total, "connect {connect_secs} request {request}");
                assert!(budget > connect + SYNC_BUDGET + open + open, "the amulet fallback fits too");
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
    async fn an_early_refresh_starts_the_next_cycle_after_the_minimum_gap() {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        let cache = HoldingsCache::new(false);
        let shutdown = Shutdown::new();
        let waited = async |early: Early| {
            let started = tokio::time::Instant::now();
            assert!(!wait_next_cycle(&shutdown, &lm, &cache, early).await);
            started.elapsed()
        };
        let requests: [(&dyn Fn(), [Early; 2]); 2] = [
            (&|| lm.request_cc_refresh(), [Early::CcShort, Early::Any]),
            (&|| cache.request_refresh(), [Early::Any, Early::Any]),
        ];
        for (request, allowing) in requests {
            for early in allowing {
                assert_eq!(waited(early).await, REFRESH_INTERVAL);

                request();
                request();
                assert_eq!(waited(early).await, WAKE_MIN_GAP);
                assert_eq!(waited(early).await, REFRESH_INTERVAL);

                let later = async {
                    tokio::time::sleep(Duration::from_secs(10)).await;
                    request();
                };
                assert_eq!(tokio::join!(waited(early), later).0, Duration::from_secs(10));
            }
        }
    }

    // A failed cycle waits the full interval, so a broken fetch cannot run every few seconds,
    // and a whole list is read early only for the settlement check
    #[tokio::test(start_paused = true)]
    async fn a_cycle_that_may_not_repeat_early_ignores_requests() {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        let cache = HoldingsCache::new(false);
        let shutdown = Shutdown::new();
        cache.request_refresh();
        for early in [Early::Never, Early::CcShort] {
            let started = tokio::time::Instant::now();
            assert!(!wait_next_cycle(&shutdown, &lm, &cache, early).await);
            assert_eq!(started.elapsed(), REFRESH_INTERVAL, "{early:?}");
        }
        lm.request_cc_refresh();
        let started = tokio::time::Instant::now();
        assert!(!wait_next_cycle(&shutdown, &lm, &cache, Early::Never).await);
        assert_eq!(started.elapsed(), REFRESH_INTERVAL);
        // The request is kept for the next cycle that applies a figure
        let started = tokio::time::Instant::now();
        assert!(!wait_next_cycle(&shutdown, &lm, &cache, Early::CcShort).await);
        assert_eq!(started.elapsed(), WAKE_MIN_GAP);
    }

    #[tokio::test(start_paused = true)]
    async fn shutdown_ends_the_wait_for_the_next_cycle() {
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        let cache = HoldingsCache::new(false);
        let shutdown = Shutdown::new();
        let started = tokio::time::Instant::now();
        let stop = async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            shutdown.signal();
        };
        let (stopped, ()) = tokio::join!(wait_next_cycle(&shutdown, &lm, &cache, Early::Any), stop);
        assert!(stopped);
        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert!(wait_next_cycle(&shutdown, &lm, &cache, Early::Never).await);
        assert!(wait_next_cycle(&shutdown, &lm, &cache, Early::Any).await);
    }

    async fn cc_verdict(lm: &LiquidityManager) -> agent_logic::liquidity::Adoption {
        use agent_logic::liquidity::{CcWait, CC_TOKEN};
        let wait = CcWait { since: None, proposal_age: None, promised_cc: Decimal::ZERO };
        lm.proposal_check(CC_TOKEN, Decimal::from(100), Decimal::ZERO, &wait, now()).await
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

        let all = |complete, started| Fetched::Holdings { holdings: Vec::new(), complete, started, early: Early::Any };

        let lm = lm_with_a_ledger_read().await;
        assert_eq!(apply_holdings(&cache, &lm, all(true, ago(2))).await, Early::Any);
        assert!(matches!(cc_verdict(&lm).await, Adoption::AwaitCc(_)), "read before the ledger read");

        let lm = lm_with_a_ledger_read().await;
        assert_eq!(apply_holdings(&cache, &lm, all(true, Instant::now())).await, Early::Any);
        assert!(matches!(cc_verdict(&lm).await, Adoption::Reject(_)), "read after the ledger read");

        let lm = lm_with_a_ledger_read().await;
        let amulets = Fetched::Amulets { amulets: Vec::new(), started: ago(2), early: Early::Never };
        assert_eq!(apply_holdings(&cache, &lm, amulets).await, Early::Never);
        assert!(matches!(cc_verdict(&lm).await, Adoption::AwaitCc(_)), "amulet fallback");

        let lm = lm_with_a_ledger_read().await;
        apply_holdings(&cache, &lm, all(false, ago(2))).await;
        assert_eq!(cc_verdict(&lm).await, Adoption::Defer("Balances not loaded yet".to_string()));
    }

    /// The worker at work on a fake ledger.
    struct Running {
        service: FakeService,
        cache: Arc<HoldingsCache>,
        lm: Arc<LiquidityManager>,
        shutdown: Shutdown,
        task: tokio::task::JoinHandle<()>,
    }

    /// Four holdings, 30 CC in all, and the worker of an agent with `need`.
    fn running(need: HoldingsNeed, fault: Fault) -> Running {
        let service = FakeService::new();
        {
            let mut ledger = service.lock();
            for (instrument, amount) in [(CC_INSTRUMENT, "10"), (CC_INSTRUMENT, "20"), (USDC, "5"), (CBTC, "6")] {
                ledger.create(instrument, amount);
            }
            ledger.fault = fault;
        }
        let cache = HoldingsCache::new(false);
        cache.set_need(need);
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        let shutdown = Shutdown::new();
        let task = tokio::spawn({
            let (service, cache, lm, shutdown) = (service.clone(), cache.clone(), lm.clone(), shutdown.clone());
            async move {
                let connect = || std::future::ready(anyhow::Ok(service.clone()));
                let (budget, rate_wait) = (Duration::from_secs(1800), Duration::from_secs(10));
                refresh_loop(connect, "lp::1220", budget, rate_wait, &cache, &lm, &shutdown).await;
            }
        });
        Running { service, cache, lm, shutdown, task }
    }

    impl Running {
        /// Let time pass, with `each_second` called every second.
        async fn for_secs(&self, secs: u64, each_second: impl Fn()) {
            for _ in 0..secs {
                each_second();
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        }

        /// How often each of the three ways to read holdings was used since the last time.
        fn reads(&self) -> [usize; 3] {
            let mut ledger = self.service.lock();
            let reads = ["SyncHoldings", "GetActiveContracts", "GetAmulets"].map(|call| ledger.count(call));
            ledger.calls.clear();
            reads
        }

        /// The cached holdings that were seen within the time they stay usable, with their blobs.
        async fn usable(&self) -> Vec<(&'static str, bool)> {
            let mut usable = Vec::new();
            for cid in ["00c1", "00c2", "00c3", "00c4"] {
                if let Some(h) = self.cache.get(cid).await
                    && now().saturating_duration_since(h.discovered_at).as_secs() < AVAILABLE_TTL_SECS
                {
                    usable.push((cid, h.created_event_blob.is_some()));
                }
            }
            usable
        }

        async fn stop(self) {
            self.shutdown.signal();
            tokio::time::timeout(Duration::from_secs(5), self.task).await.expect("it stops").unwrap();
        }
    }

    const EVERYTHING: [(&str, bool); 4] = [("00c1", true), ("00c2", true), ("00c3", true), ("00c4", true)];

    // An answer without changes renews the time of every holding and of the CC figure
    #[tokio::test(start_paused = true)]
    async fn an_hour_without_changes_keeps_every_holding_and_the_cc_figure_fresh() {
        use agent_logic::liquidity::Adoption;
        let run = running(HoldingsNeed::default(), Fault::None);
        for _ in 0..355 {
            run.for_secs(10, || ()).await;
            assert_eq!(run.usable().await, EVERYTHING);
        }
        assert_eq!(run.service.lock().questions.len(), 119, "one question every 30 s");
        assert!(run.service.lock().questions[1..].iter().all(|asked| *asked == (1, 4)), "only for changes");
        assert_eq!(run.service.lock().count("GetDsoRates"), 12, "the rate every 5 minutes");
        assert_eq!(run.reads(), [119, 0, 0]);

        let ledger_read_ago = async |secs: u64| {
            let read_at = now().checked_sub(Duration::from_secs(secs)).unwrap();
            run.lm.note_ledger_cc(Decimal::from(500), read_at).await;
            cc_verdict(&run.lm).await
        };
        assert!(matches!(ledger_read_ago(31).await, Adoption::Reject(_)), "the CC figure is newer than 31 s");
        assert!(matches!(ledger_read_ago(0).await, Adoption::AwaitCc(_)));
        run.stop().await;
    }

    // Asking once a second all the time shows what a request can start at most
    #[tokio::test(start_paused = true)]
    async fn each_fallback_makes_only_so_many_calls_in_ten_minutes() {
        use tonic::Code;
        let all = HoldingsNeed::default;
        let merging = || HoldingsNeed { instruments: Some(vec![CC_INSTRUMENT.into(), USDC.into()]), blobs: false };
        let (old, busy) = (Fault::After(0, Code::Unimplemented), Fault::After(0, Code::Unavailable));
        // SyncHoldings, GetActiveContracts and GetAmulets: quiet, then with requests
        let cases = [
            ("works", all(), Fault::None, [20, 0, 0], [300, 0, 0]),
            ("unknown call", all(), old, [1, 20, 0], [1, 20, 0]),
            ("unknown call, CC", HoldingsNeed::cc(), old, [1, 0, 20], [1, 0, 300]),
            ("unknown call, merging", merging(), old, [1, 0, 20], [1, 0, 300]),
            ("too long", all(), Fault::After(0, Code::ResourceExhausted), [1, 20, 0], [1, 20, 0]),
            ("wrong count", all(), Fault::WrongCounts(1000), [2, 20, 0], [2, 20, 0]),
            ("busy", all(), busy, [20, 20, 0], [20, 20, 0]),
            ("busy, CC", HoldingsNeed::cc(), busy, [20, 0, 20], [20, 0, 300]),
            ("always a new list", all(), Fault::NewEpochs, [20, 0, 0], [21, 0, 0]),
        ];
        for (name, need, fault, quiet, requested) in cases {
            let run = running(need.clone(), fault);
            run.for_secs(599, || ()).await;
            assert_eq!(run.reads(), quiet, "{name}");
            run.stop().await;

            let run = running(need, fault);
            run.for_secs(599, || run.cache.request_refresh()).await;
            let reads = run.reads();
            for (got, most) in reads.into_iter().zip(requested) {
                assert!(got <= most && got * 20 >= most * 19, "{name} with requests: {reads:?}");
            }
            run.stop().await;
        }
    }

    // Nothing works: one try of each call in every interval, whatever is asked
    #[tokio::test(start_paused = true)]
    async fn no_failure_makes_a_loop_of_full_reads() {
        let run = running(HoldingsNeed::default(), Fault::After(0, tonic::Code::Internal));
        run.service.lock().old_calls_fail = true;
        run.for_secs(599, || {
            run.cache.request_refresh();
            run.lm.request_cc_refresh();
        })
        .await;
        assert_eq!(run.reads(), [20, 20, 20]);
        assert!(run.usable().await.is_empty());
        run.stop().await;
    }

    #[tokio::test(start_paused = true)]
    async fn the_sync_is_tried_again_after_ten_minutes_and_then_serves_alone() {
        let run = running(HoldingsNeed::default(), Fault::After(0, tonic::Code::Unimplemented));
        run.for_secs(590, || ()).await;
        assert_eq!(run.usable().await, EVERYTHING);
        run.service.lock().fault = Fault::None;
        run.reads();
        run.for_secs(30, || ()).await;
        assert_eq!(run.reads(), [1, 0, 0]);
        run.for_secs(600, || ()).await;
        assert_eq!(run.reads(), [20, 0, 0]);
        assert_eq!(run.usable().await, EVERYTHING);
        run.stop().await;
    }

    // Requests before a fetch are answered by it; those during one share the next, which starts
    // after the minimum gap
    #[tokio::test(start_paused = true)]
    async fn a_fetch_answers_every_request_before_it() {
        let run = running(HoldingsNeed::default(), Fault::None);
        run.cache.request_refresh();
        run.for_secs(25, || ()).await;
        assert_eq!(run.reads(), [1, 0, 0]);
        run.stop().await;

        let run = running(HoldingsNeed::default(), Fault::None);
        run.service.lock().page_takes = Duration::from_secs(5);
        run.for_secs(4, || run.cache.request_refresh()).await;
        assert_eq!(run.reads(), [1, 0, 0], "never two at a time");
        run.for_secs(7, || ()).await;
        assert_eq!(run.reads(), [1, 0, 0], "5 s + 2 s");
        run.for_secs(25, || ()).await;
        assert_eq!(run.reads(), [0, 0, 0]);
        run.stop().await;
    }

    // An agent that discloses holdings keeps its tokens and blobs, also while only CC without
    // blobs can be read; one that only pays holds nothing but CC
    #[tokio::test(start_paused = true)]
    async fn an_agent_holds_what_it_needs() {
        let run = running(HoldingsNeed::default(), Fault::None);
        run.for_secs(40, || ()).await;
        assert_eq!(run.usable().await, EVERYTHING);
        let amulets = vec![CachedAmulet { contract_id: "00c1".into(), amount: Decimal::from(10), discovered_at: now() }];
        run.cache.cc().refresh_from_acs(amulets, now()).await;
        assert_eq!(run.usable().await, [("00c1", true), ("00c3", true), ("00c4", true)]);
        run.stop().await;

        for (need, held) in [
            (HoldingsNeed::cc(), vec![("00c1", false), ("00c2", false)]),
            (
                HoldingsNeed { instruments: Some(vec![CC_INSTRUMENT.into(), USDC.into()]), blobs: false },
                vec![("00c1", false), ("00c2", false), ("00c3", false)],
            ),
        ] {
            let run = running(need, Fault::None);
            run.for_secs(40, || ()).await;
            assert_eq!(run.usable().await, held);
            run.stop().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_failed_rate_is_read_again_after_half_a_minute() {
        let run = running(HoldingsNeed::cc(), Fault::None);
        run.service.lock().rates_fail = true;
        run.for_secs(95, || ()).await;
        assert_eq!(run.service.lock().count("GetDsoRates"), 4);
        run.service.lock().rates_fail = false;
        run.for_secs(290, || run.cache.request_refresh()).await;
        assert_eq!(run.service.lock().count("GetDsoRates"), 5);
        assert_eq!(run.lm.cc_usd_rate().await, Some(Decimal::new(7, 2)));
        run.stop().await;
    }

    #[test]
    fn spawning_outside_a_runtime_is_an_error() {
        let config = BaseConfig::test_minimal().unwrap();
        let lm = LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        assert!(spawn_acs_worker(config, HoldingsCache::new(false), lm, Shutdown::new()).is_err());
    }
}
