//! An exact copy of the party's unlocked holdings, kept up to date by asking the ledger service
//! for what has changed since the last answer. The rules are in `queries.proto` (SyncHoldings).

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use orderbook_proto::ledger::{SyncHoldingsRequest, SyncHoldingsResponse};
use tracing::{debug, warn};

use crate::acs_worker::{now, LedgerReads, REFRESH_INTERVAL};
use crate::holdings_cache::{CachedHolding, HoldingsNeed};
use crate::ledger_client::RpcStatus;

/// Bound on all pages of one question, as long as the old full read may take.
pub(crate) const SYNC_BUDGET: Duration = Duration::from_secs(600);

/// Most pages of one answer; a list of the largest size takes far fewer.
const MAX_PAGES: usize = 500;

/// How long the old calls serve once the list turned out to be of no use.
const UNUSABLE_FOR: Duration = Duration::from_secs(600);

/// The list as the last complete answer left it.
#[derive(Clone)]
struct ListCopy {
    need: HoldingsNeed,
    epoch: u64,
    position: u64,
    /// By contract id. `None` for one whose amount is no `Decimal`: it counts but cannot be used.
    holdings: HashMap<String, Option<CachedHolding>>,
    /// Whether the last answer was the whole list.
    whole: bool,
}

impl ListCopy {
    /// An empty one, which asks for the whole list.
    fn new(need: &HoldingsNeed) -> Self {
        Self { need: need.clone(), epoch: 0, position: 0, holdings: HashMap::new(), whole: false }
    }

    fn question(&self) -> SyncHoldingsRequest {
        SyncHoldingsRequest {
            epoch: self.epoch,
            position: self.position,
            instruments: self.need.instruments.clone().unwrap_or_default(),
            with_blobs: self.need.blobs,
        }
    }

    fn apply(&mut self, page: SyncHoldingsResponse) {
        if page.reset {
            self.holdings.clear();
            self.whole = true;
        }
        self.epoch = page.epoch;
        self.position = page.position;
        for cid in &page.removed {
            self.holdings.remove(cid);
        }
        for group in page.created {
            for h in group.holdings {
                let holding = h.amount.parse().ok().map(|amount| CachedHolding {
                    contract_id: h.contract_id.clone(),
                    template_id: group.template_id.clone(),
                    instrument: group.instrument.clone(),
                    amount,
                    // As text like the blobs of GetActiveContracts, which disclosures carry on
                    created_event_blob: (!h.created_event_blob.is_empty())
                        .then(|| Arc::from(BASE64.encode(&h.created_event_blob))),
                    synchronizer_id: group.synchronizer_id.clone(),
                    created_at_micros: (h.created_at_micros > 0).then_some(h.created_at_micros),
                    discovered_at: now(),
                });
                self.holdings.insert(h.contract_id, holding);
            }
        }
    }

    /// Every usable holding, as known since `started`.
    fn as_of(&self, started: Instant) -> Vec<CachedHolding> {
        self.holdings
            .values()
            .flatten()
            .map(|h| CachedHolding { discovered_at: started, ..h.clone() })
            .collect()
    }
}

/// A complete answer.
pub(crate) struct Answer {
    pub(crate) holdings: Vec<CachedHolding>,
    /// The whole list came although there was a copy of it, so the next answer may be whole too.
    pub(crate) reloaded: bool,
}

/// Why there is no list this time.
enum Failure {
    /// Asking again soon would not help, or would load the whole list again and again.
    Lasting(anyhow::Error),
    Passing(anyhow::Error),
}

/// UNIMPLEMENTED comes from a service without the call, RESOURCE_EXHAUSTED from one that
/// keeps no list this long.
fn failure(e: anyhow::Error) -> Failure {
    match e.downcast_ref::<RpcStatus>().map(|status| status.code) {
        Some(tonic::Code::Unimplemented | tonic::Code::ResourceExhausted) => Failure::Lasting(e),
        _ => Failure::Passing(e),
    }
}

#[derive(Default)]
pub(crate) struct HoldingsSync {
    copy: Option<ListCopy>,
    /// The old calls serve until then.
    retry_at: Option<Instant>,
}

impl HoldingsSync {
    /// The holdings in `need` as the ledger had them at `started` or later; `None` when the old
    /// calls have to serve this time. Only a complete answer changes the copy.
    pub(crate) async fn read<R: LedgerReads>(
        &mut self,
        client: &mut R,
        need: &HoldingsNeed,
        started: Instant,
    ) -> Option<Answer> {
        if self.retry_at.is_some_and(|at| started < at) {
            return None;
        }
        let answer = tokio::time::timeout(SYNC_BUDGET, self.ask(client, need)).await;
        let wait = match answer {
            Ok(Ok(list)) => {
                debug!("holdings sync: {} contracts at position {}", list.holdings.len(), list.position);
                let reloaded = list.whole && self.copy.as_ref().is_some_and(|copy| copy.need == *need);
                let holdings = list.as_of(started);
                self.copy = Some(ListCopy { whole: false, ..list });
                self.retry_at = None;
                return Some(Answer { holdings, reloaded });
            }
            Ok(Err(Failure::Passing(e))) => {
                warn!("holdings sync failed ({e:#}); using the old calls this time");
                REFRESH_INTERVAL
            }
            Ok(Err(Failure::Lasting(e))) => self.give_up(&e),
            Err(_) => self.give_up(&anyhow!("no complete list within {}s", SYNC_BUDGET.as_secs())),
        };
        self.retry_at = now().checked_add(wait);
        None
    }

    fn give_up(&mut self, why: &anyhow::Error) -> Duration {
        warn!("holdings sync cannot be used ({why:#}); using the old calls for {} minutes", UNUSABLE_FOR.as_secs() / 60);
        self.copy = None;
        UNUSABLE_FOR
    }

    /// The copy with every change applied, or the whole list when there is no copy of `need` or
    /// it turns out to be wrong.
    async fn ask<R: LedgerReads>(&self, client: &mut R, need: &HoldingsNeed) -> Result<ListCopy, Failure> {
        let known = self.copy.as_ref().filter(|copy| copy.need == *need);
        if let Some(list) = pages(client, known.cloned().unwrap_or_else(|| ListCopy::new(need))).await? {
            return Ok(list);
        }
        warn!("holdings sync: another number of contracts than the ledger service has; loading the whole list");
        pages(client, ListCopy::new(need))
            .await?
            .ok_or_else(|| Failure::Lasting(anyhow!("another number of contracts again")))
    }
}

/// Apply pages to `list` up to the last one; `None` when it then has another number of contracts
/// than it must have.
async fn pages<R: LedgerReads>(client: &mut R, mut list: ListCopy) -> Result<Option<ListCopy>, Failure> {
    for _ in 0..MAX_PAGES {
        let page = client.sync_page(list.question()).await.map_err(failure)?;
        let (last, count) = (!page.has_more, usize::try_from(page.holding_count));
        list.apply(page);
        if last {
            return Ok((count == Ok(list.holdings.len())).then_some(list));
        }
    }
    Err(Failure::Lasting(anyhow!("no end after {MAX_PAGES} pages")))
}

/// A ledger service for tests, which keeps its list as the proto file says.
#[cfg(test)]
pub(crate) mod fake {
    use std::collections::BTreeMap;
    use std::sync::{Mutex, MutexGuard};

    use orderbook_proto::ledger::{GetDsoRatesResponse, SyncedHolding, SyncedHoldingGroup};
    use tonic::{Code, Status};

    use super::*;
    use crate::acs_worker::AmuletInfo;
    use crate::holdings_cache::CC_INSTRUMENT;
    use crate::ledger_client::status_error;

    pub(crate) const USDC: &str = "reg::1220aa::USDC";
    pub(crate) const CBTC: &str = "reg::1220bb::CBTC";

    /// Repeatable random numbers.
    pub(crate) struct Random(pub(crate) u64);

    impl Random {
        pub(crate) fn below(&mut self, limit: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0 % limit
        }
    }

    #[derive(Clone)]
    pub(crate) struct Contract {
        pub(crate) instrument: &'static str,
        pub(crate) amount: String,
        pub(crate) blob: Vec<u8>,
        pub(crate) created_at_micros: i64,
    }

    /// What goes wrong with SyncHoldings.
    #[derive(Clone, Copy, PartialEq)]
    pub(crate) enum Fault {
        None,
        /// An error at every page after this many.
        After(usize, Code),
        /// This many last pages name a wrong count.
        WrongCounts(usize),
        /// Every page says that another one follows.
        NoEnd,
        Hangs,
        /// A new list for every question, as from a service that restarts all the time.
        NewEpochs,
    }

    pub(crate) struct Ledger {
        pub(crate) contracts: BTreeMap<String, Contract>,
        /// The list's changes: a contract id, and whether it was created.
        changes: Vec<(String, bool)>,
        epoch: u64,
        created: u64,
        pub(crate) page_size: usize,
        pub(crate) page_takes: Duration,
        pub(crate) fault: Fault,
        /// This many random changes happen between the next pages.
        pub(crate) churn: u64,
        pub(crate) old_calls_fail: bool,
        pub(crate) rates_fail: bool,
        /// Epoch and position of every page asked for.
        pub(crate) questions: Vec<(u64, u64)>,
        pub(crate) calls: BTreeMap<&'static str, usize>,
    }

    impl Ledger {
        pub(crate) fn create(&mut self, instrument: &'static str, amount: &str) -> String {
            self.created += 1;
            let cid = format!("00c{}", self.created);
            let contract = Contract {
                instrument,
                amount: amount.to_string(),
                blob: format!("blob {cid}").into_bytes(),
                created_at_micros: 1_700_000_000_000_000 + self.created as i64,
            };
            self.contracts.insert(cid.clone(), contract);
            self.changes.push((cid.clone(), true));
            cid
        }

        pub(crate) fn archive(&mut self, cid: &str) {
            self.contracts.remove(cid).expect("an existing contract");
            self.changes.push((cid.to_string(), false));
        }

        pub(crate) fn change(&mut self, random: &mut Random) {
            let held = self.contracts.len() as u64;
            if held > 0 && random.below(5) < 2 {
                let cid = self.contracts.keys().nth(random.below(held) as usize).unwrap().clone();
                self.archive(&cid);
            } else {
                let instrument = [CC_INSTRUMENT, USDC, CBTC][random.below(3) as usize];
                self.create(instrument, &format!("{}.5", random.below(1000)));
            }
        }

        /// A new list, as after a restart of the service.
        pub(crate) fn restart(&mut self) {
            self.epoch += 1;
            self.changes = self.contracts.keys().map(|cid| (cid.clone(), true)).collect();
        }

        pub(crate) fn count(&self, call: &str) -> usize {
            self.calls.get(call).copied().unwrap_or(0)
        }

        fn page(&mut self, ask: &SyncHoldingsRequest) -> SyncHoldingsResponse {
            let wanted = |c: &Contract| ask.instruments.is_empty() || ask.instruments.iter().any(|i| i == c.instrument);
            let whole = ask.epoch != self.epoch || ask.position == 0 || ask.position as usize > self.changes.len();
            let from = if whole { 0 } else { ask.position as usize };
            let to = (from + self.page_size).min(self.changes.len());
            let mut page = SyncHoldingsResponse {
                epoch: self.epoch,
                position: to as u64,
                reset: whole,
                has_more: to < self.changes.len() || self.fault == Fault::NoEnd,
                ..Default::default()
            };
            for (cid, created) in &self.changes[from..to] {
                if !created {
                    page.removed.push(cid.clone());
                } else if let Some(c) = self.contracts.get(cid).filter(|c| wanted(c)) {
                    page.created.push(SyncedHoldingGroup {
                        instrument: c.instrument.to_string(),
                        template_id: "pkg:Holding:Holding".to_string(),
                        synchronizer_id: "sync::1".to_string(),
                        holdings: vec![SyncedHolding {
                            contract_id: cid.clone(),
                            amount: c.amount.clone(),
                            created_at_micros: c.created_at_micros,
                            created_event_blob: if ask.with_blobs { c.blob.clone() } else { Vec::new() },
                        }],
                    });
                }
            }
            if !page.has_more {
                page.holding_count = self.contracts.values().filter(|c| wanted(c)).count() as u32;
                if let Fault::WrongCounts(left @ 1..) = self.fault {
                    self.fault = Fault::WrongCounts(left - 1);
                    page.holding_count += 1;
                }
            }
            page
        }

        /// Every holding in `need`, as the old full read would give it.
        pub(crate) fn plain_list(&self, need: &HoldingsNeed, started: Instant) -> Vec<CachedHolding> {
            self.contracts
                .iter()
                .filter(|(_, c)| need.instruments.as_ref().is_none_or(|known| known.iter().any(|i| i == c.instrument)))
                .map(|(cid, c)| CachedHolding {
                    contract_id: cid.clone(),
                    template_id: "pkg:Holding:Holding".to_string(),
                    instrument: c.instrument.to_string(),
                    amount: c.amount.parse().unwrap(),
                    created_event_blob: need.blobs.then(|| Arc::from(BASE64.encode(&c.blob))),
                    synchronizer_id: "sync::1".to_string(),
                    created_at_micros: Some(c.created_at_micros),
                    discovered_at: started,
                })
                .collect()
        }
    }

    #[derive(Clone)]
    pub(crate) struct FakeService(Arc<Mutex<Ledger>>, Arc<Mutex<Random>>);

    impl FakeService {
        pub(crate) fn new() -> Self {
            let ledger = Ledger {
                contracts: BTreeMap::new(),
                changes: Vec::new(),
                epoch: 1,
                created: 0,
                page_size: 100,
                page_takes: Duration::ZERO,
                fault: Fault::None,
                churn: 0,
                old_calls_fail: false,
                rates_fail: false,
                questions: Vec::new(),
                calls: BTreeMap::new(),
            };
            Self(Arc::new(Mutex::new(ledger)), Arc::new(Mutex::new(Random(7))))
        }

        pub(crate) fn lock(&self) -> MutexGuard<'_, Ledger> {
            self.0.lock().unwrap()
        }

        /// Note a call; the ledger, unless the old calls fail.
        fn old_call(&self, name: &'static str) -> anyhow::Result<MutexGuard<'_, Ledger>> {
            let mut ledger = self.lock();
            *ledger.calls.entry(name).or_default() += 1;
            anyhow::ensure!(!ledger.old_calls_fail, "{name} fails");
            Ok(ledger)
        }
    }

    impl LedgerReads for FakeService {
        async fn sync_page(&mut self, ask: SyncHoldingsRequest) -> anyhow::Result<SyncHoldingsResponse> {
            let (answer, takes) = {
                let mut ledger = self.lock();
                *ledger.calls.entry("SyncHoldings").or_default() += 1;
                ledger.questions.push((ask.epoch, ask.position));
                if ledger.churn > 0 {
                    ledger.churn -= 1;
                    let mut random = self.1.lock().unwrap();
                    ledger.change(&mut random);
                    if random.below(20) == 0 {
                        ledger.restart();
                    }
                }
                let answer = match ledger.fault {
                    Fault::Hangs => None,
                    Fault::After(0, code) => {
                        Some(Err(status_error("SyncHoldings", &Status::new(code, "no answer"))))
                    }
                    Fault::After(left, code) => {
                        ledger.fault = Fault::After(left - 1, code);
                        Some(Ok(ledger.page(&ask)))
                    }
                    Fault::NewEpochs => {
                        ledger.restart();
                        Some(Ok(ledger.page(&ask)))
                    }
                    Fault::None | Fault::WrongCounts(_) | Fault::NoEnd => Some(Ok(ledger.page(&ask))),
                };
                (answer, ledger.page_takes)
            };
            tokio::time::sleep(takes).await;
            match answer {
                Some(answer) => answer,
                None => std::future::pending().await,
            }
        }

        async fn all_holdings(&mut self, _: &str, started: Instant) -> anyhow::Result<(Vec<CachedHolding>, bool)> {
            let ledger = self.old_call("GetActiveContracts")?;
            Ok((ledger.plain_list(&HoldingsNeed::default(), started), true))
        }

        async fn amulets(&mut self) -> anyhow::Result<Vec<AmuletInfo>> {
            let ledger = self.old_call("GetAmulets")?;
            let list = ledger.plain_list(&HoldingsNeed::cc(), now());
            Ok(list.into_iter().map(|h| AmuletInfo { contract_id: h.contract_id, amount: h.amount }).collect())
        }

        async fn dso_rates(&mut self) -> anyhow::Result<GetDsoRatesResponse> {
            let mut ledger = self.lock();
            *ledger.calls.entry("GetDsoRates").or_default() += 1;
            anyhow::ensure!(!ledger.rates_fail, "GetDsoRates fails");
            Ok(GetDsoRatesResponse { cc_usd_rate: "0.07".to_string(), ..Default::default() })
        }
    }
}

#[cfg(test)]
mod tests {
    use tonic::Code;

    use super::fake::{FakeService, Fault, Random, CBTC, USDC};
    use super::*;
    use crate::holdings_cache::CC_INSTRUMENT;

    fn sorted(mut holdings: Vec<CachedHolding>) -> Vec<String> {
        holdings.sort_by(|a, b| a.contract_id.cmp(&b.contract_id));
        holdings.iter().map(|h| format!("{h:?}")).collect()
    }

    /// One question at `service`, whose answer must be what its ledger holds now.
    async fn read_exactly(sync: &mut HoldingsSync, service: &FakeService, need: &HoldingsNeed) -> Answer {
        let started = now();
        let answer = sync.read(&mut service.clone(), need, started).await.expect("a complete answer");
        let expected = service.lock().plain_list(need, started);
        assert_eq!(sorted(answer.holdings.clone()), sorted(expected));
        answer
    }

    async fn refuses(sync: &mut HoldingsSync, service: &FakeService) -> bool {
        sync.read(&mut service.clone(), &HoldingsNeed::default(), now()).await.is_none()
    }

    /// A copy of a list with three changes, and the service that keeps it in pages of one.
    async fn synced() -> (HoldingsSync, FakeService) {
        let service = FakeService::new();
        {
            let mut ledger = service.lock();
            ledger.page_size = 1;
            for instrument in [CC_INSTRUMENT, USDC, CBTC] {
                ledger.create(instrument, "12.5");
            }
        }
        let mut sync = HoldingsSync::default();
        read_exactly(&mut sync, &service, &HoldingsNeed::default()).await;
        service.lock().questions.clear();
        (sync, service)
    }

    // Whatever happens before and between the pages, a complete answer is the ledger's list
    #[tokio::test(start_paused = true)]
    async fn every_history_of_changes_gives_the_list_of_the_ledger() {
        let needs = [
            HoldingsNeed::default(),
            HoldingsNeed::cc(),
            HoldingsNeed { instruments: Some(vec![CC_INSTRUMENT.into(), USDC.into()]), blobs: false },
            HoldingsNeed { instruments: Some(vec![CBTC.into()]), blobs: true },
        ];
        for seed in 1..=40 {
            let mut random = Random(seed);
            let service = FakeService::new();
            let mut sync = HoldingsSync::default();
            let mut need = &needs[0];
            for _ in 0..40 {
                {
                    let mut ledger = service.lock();
                    ledger.page_size = 1 + random.below(6) as usize;
                    for _ in 0..random.below(10) {
                        ledger.change(&mut random);
                    }
                    ledger.churn = random.below(4);
                    if random.below(12) == 0 {
                        ledger.restart();
                    }
                }
                if random.below(8) == 0 {
                    need = &needs[random.below(4) as usize];
                }
                read_exactly(&mut sync, &service, need).await;
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn a_later_question_asks_only_for_what_changed() {
        let (mut sync, service) = synced().await;
        assert!(!read_exactly(&mut sync, &service, &HoldingsNeed::default()).await.reloaded);
        service.lock().create(CC_INSTRUMENT, "1");
        assert!(!read_exactly(&mut sync, &service, &HoldingsNeed::default()).await.reloaded);
        assert_eq!(service.lock().questions, [(1, 3), (1, 3)]);

        // A new list replaces the copy, which does not learn what is gone in any other way
        service.lock().archive("00c1");
        service.lock().restart();
        service.lock().questions.clear();
        assert!(read_exactly(&mut sync, &service, &HoldingsNeed::default()).await.reloaded);
        assert_eq!(service.lock().questions, [(1, 4), (2, 1), (2, 2)], "loaded once");
        service.lock().questions.clear();
        assert!(!read_exactly(&mut sync, &service, &HoldingsNeed::cc()).await.reloaded);
        assert_eq!(service.lock().questions[0], (0, 0), "another need is another list");
    }

    #[tokio::test(start_paused = true)]
    async fn a_page_that_fails_in_the_middle_leaves_the_old_copy() {
        let (mut sync, service) = synced().await;
        {
            let mut ledger = service.lock();
            ledger.archive("00c1");
            ledger.create(USDC, "7");
            ledger.create(USDC, "8");
            ledger.fault = Fault::After(2, Code::Unavailable);
        }
        assert!(refuses(&mut sync, &service).await);
        assert_eq!(service.lock().questions, [(1, 3), (1, 4), (1, 5)]);
        service.lock().questions.clear();

        service.lock().fault = Fault::None;
        tokio::time::advance(REFRESH_INTERVAL).await;
        read_exactly(&mut sync, &service, &HoldingsNeed::default()).await;
        assert_eq!(service.lock().questions, [(1, 3), (1, 4), (1, 5)], "from where the old copy stands");
    }

    #[tokio::test(start_paused = true)]
    async fn a_wrong_count_loads_the_whole_list_once_and_then_gives_up() {
        let (mut sync, service) = synced().await;
        service.lock().page_size = 100;
        service.lock().fault = Fault::WrongCounts(1);
        assert!(read_exactly(&mut sync, &service, &HoldingsNeed::default()).await.reloaded);
        assert_eq!(service.lock().questions, [(1, 3), (0, 0)]);
        service.lock().questions.clear();

        service.lock().fault = Fault::WrongCounts(2);
        assert!(refuses(&mut sync, &service).await);
        assert_eq!(service.lock().questions, [(1, 3), (0, 0)]);
        tokio::time::advance(Duration::from_secs(599)).await;
        assert!(refuses(&mut sync, &service).await);
        assert_eq!(service.lock().questions.len(), 2, "not asked again for ten minutes");
        tokio::time::advance(Duration::from_secs(1)).await;
        read_exactly(&mut sync, &service, &HoldingsNeed::default()).await;
        assert_eq!(service.lock().questions[2..], [(0, 0)]);
    }

    /// How long a question is not repeated after `fault`, in seconds.
    async fn pause_after(fault: Fault) -> u64 {
        let (mut sync, service) = synced().await;
        service.lock().fault = fault;
        assert!(refuses(&mut sync, &service).await);
        service.lock().fault = Fault::None;
        let failed = tokio::time::Instant::now();
        while refuses(&mut sync, &service).await {
            tokio::time::advance(Duration::from_secs(1)).await;
            assert!(failed.elapsed() < Duration::from_secs(3600));
        }
        failed.elapsed().as_secs()
    }

    #[tokio::test(start_paused = true)]
    async fn only_a_lasting_failure_stops_the_question_for_ten_minutes() {
        for code in [Code::Unimplemented, Code::ResourceExhausted] {
            assert_eq!(pause_after(Fault::After(0, code)).await, 600, "{code:?}");
        }
        let passing = [Code::Unavailable, Code::FailedPrecondition, Code::DeadlineExceeded, Code::Internal, Code::Unauthenticated];
        for code in passing {
            assert_eq!(pause_after(Fault::After(0, code)).await, 30, "{code:?}");
        }
    }

    #[tokio::test(start_paused = true)]
    async fn an_answer_without_an_end_is_bounded_in_pages_and_time() {
        assert_eq!(pause_after(Fault::NoEnd).await, 600);
        let started = tokio::time::Instant::now();
        assert_eq!(pause_after(Fault::Hangs).await, 600);
        assert_eq!(started.elapsed(), SYNC_BUDGET + UNUSABLE_FOR);
    }

    // Blobs have the same text form as those of GetActiveContracts
    #[tokio::test(start_paused = true)]
    async fn a_contract_is_taken_over_as_the_service_tells_it() {
        let (mut sync, service) = synced().await;
        {
            let mut ledger = service.lock();
            ledger.archive("00c2");
            ledger.contracts.get_mut("00c1").unwrap().blob = vec![0xfb, 0xff];
            let unreadable = ledger.contracts.get_mut("00c3").unwrap();
            unreadable.amount = "1e999".to_string();
            ledger.restart();
        }
        let answer = sync.read(&mut service.clone(), &HoldingsNeed::default(), now()).await.unwrap();
        let [cc] = answer.holdings.as_slice() else {
            panic!("the contract without a usable amount is counted but not given: {:?}", answer.holdings);
        };
        assert_eq!((cc.contract_id.as_str(), cc.created_event_blob.as_deref()), ("00c1", Some("+/8=")));
    }
}
