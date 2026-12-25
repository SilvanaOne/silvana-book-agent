use std::time::{Duration, Instant};

use agent_store::memory::MemoryStore;
use agent_store::{Expect, Holder, LeaseName, Scope, StateKey, StoreCode};

use super::*;
use crate::store::{LeaseBusy, lease};

/// A store whose log appends take `delay`; all else is `inner`'s.
#[derive(Clone)]
struct SlowLogs {
    inner: MemoryStore,
    delay: Duration,
    released: Arc<Mutex<Option<Instant>>>,
}

impl StateStore for SlowLogs {
    async fn get(&self, scope: &Scope, key: &StateKey) -> agent_store::Result<Option<Item>> {
        self.inner.get(scope, key).await
    }

    async fn put(&self, scope: &Scope, lease: &Lease, key: &StateKey, value: &[u8], expect: &Expect) -> agent_store::Result<Version> {
        self.inner.put(scope, lease, key, value, expect).await
    }

    async fn delete(&self, scope: &Scope, lease: &Lease, key: &StateKey, expect: &Expect) -> agent_store::Result<()> {
        self.inner.delete(scope, lease, key, expect).await
    }

    async fn list(&self, scope: &Scope, prefix: &str) -> agent_store::Result<Vec<StateKey>> {
        self.inner.list(scope, prefix).await
    }
}

impl LeaseStore for SlowLogs {
    async fn acquire(&self, scope: &Scope, name: &LeaseName, holder: &Holder, now_ms: i64, ttl_ms: i64) -> agent_store::Result<Lease> {
        self.inner.acquire(scope, name, holder, now_ms, ttl_ms).await
    }

    async fn renew(&self, scope: &Scope, lease: &Lease, now_ms: i64, ttl_ms: i64) -> agent_store::Result<Lease> {
        self.inner.renew(scope, lease, now_ms, ttl_ms).await
    }

    async fn release(&self, scope: &Scope, lease: &Lease) -> agent_store::Result<()> {
        self.inner.release(scope, lease).await?;
        *self.released.lock().unwrap() = Some(Instant::now());
        Ok(())
    }
}

impl LogSink for SlowLogs {
    async fn append(&self, scope: &Scope, events: &[LogEvent]) -> agent_store::Result<()> {
        tokio::time::sleep(self.delay).await;
        self.inner.append(scope, events).await
    }
}

fn scope() -> Scope {
    Scope::new("devnet", "lp-01::1220ab").unwrap()
}

fn key(k: &str) -> StateKey {
    StateKey::new(k).unwrap()
}

fn start(store: &MemoryStore) -> StoreHandle {
    let store = store.clone();
    StoreHandle::start(scope(), move || Ok(store)).unwrap()
}

const STOP: Duration = Duration::from_secs(10);

#[test]
fn every_key_has_its_lease() {
    let guarded = [
        ("agent-state/head.json", lease::AGENT),
        ("agent-state/7/0", lease::AGENT),
        ("net-positions.json", lease::AGENT),
        ("traffic-topup-payment.json", lease::AGENT),
        ("import-incomplete", lease::AGENT),
        ("fill-state.json", lease::FILL),
        ("sessions/6162.json", lease::SESSIONS),
        ("control/log.json", lease::CONTROL),
        ("control/policies/ab.json", lease::CONTROL),
        ("control/evidence/discarded-3-ab.json", lease::CONTROL),
        ("control/counters.json", lease::COUNTERS),
        ("env/agent-control-head", lease::CONTROL),
        ("usdcx/burns.json", lease::USDCX_BURNS),
        ("usdcx/deposits.json", lease::USDCX_DEPOSITS),
        ("usdcx/onboard.json", lease::USDCX_ONBOARD),
        ("ceremonies/ab.json", lease::CEREMONIES),
    ];
    for (k, name) in guarded {
        assert_eq!(lease_for(k), Some(name), "{k}");
        assert!(LeaseName::new(name).is_ok(), "{name} is a lease name");
    }
    for k in ["agent-state.json", "usdcx/other.json", "env/other", "op-cert.json", "notes.json"] {
        assert_eq!(lease_for(k), None, "{k}");
    }
}

#[test]
fn blocking_calls_work_with_and_without_a_runtime() {
    let handle = start(&MemoryStore::new());
    let guard = handle.lease_blocking(lease::AGENT, Duration::ZERO).unwrap();
    assert!(!guard.is_lost());
    let k = key("net-positions.json");
    handle.put_blocking(&k, b"one", &Expect::Absent).unwrap();
    assert_eq!(handle.get_blocking(&k).unwrap().unwrap().value, b"one");
    assert_eq!(handle.list_blocking("").unwrap(), vec![k.clone()]);

    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let inside = handle.clone();
    let read = runtime.block_on(async move {
        let rt = tokio::runtime::Handle::try_current().unwrap();
        rt.spawn(async move { inside.get_blocking(&key("net-positions.json")) }).await.unwrap()
    });
    assert_eq!(read.unwrap().unwrap().value, b"one", "a blocking call from a runtime's worker");

    handle.delete_blocking(&k, &Expect::Any).unwrap();
    assert_eq!(handle.get_blocking(&k).unwrap(), None);
    guard.release_blocking().unwrap();
    handle.shutdown(STOP).unwrap();
}

#[tokio::test]
async fn a_write_without_its_lease_is_refused() {
    let handle = start(&MemoryStore::new());
    let head = key("control/head.json");
    assert_eq!(handle.put(&head, b"{}", &Expect::Absent).await.unwrap_err().code(), StoreCode::LeaseLost);
    let _agent = handle.lease(lease::AGENT, Duration::ZERO).await.unwrap();
    assert_eq!(
        handle.put(&head, b"{}", &Expect::Absent).await.unwrap_err().code(),
        StoreCode::LeaseLost,
        "another lease does not guard the key"
    );
    assert_eq!(handle.put(&key("notes.json"), b"{}", &Expect::Absent).await.unwrap_err().code(), StoreCode::Malformed);

    let control = handle.lease(lease::CONTROL, Duration::ZERO).await.unwrap();
    handle.put(&head, b"{}", &Expect::Absent).await.unwrap();
    control.release().await.unwrap();
    assert_eq!(
        handle.delete(&head, &Expect::Any).await.unwrap_err().code(),
        StoreCode::LeaseLost,
        "a released lease guards nothing"
    );
    handle.shutdown(STOP).unwrap();
}

#[tokio::test]
async fn one_holder_per_lease_across_handles_and_within_one() {
    let store = MemoryStore::new();
    let (first, second) = (start(&store), start(&store));
    let held = first.lease(lease::AGENT, Duration::ZERO).await.unwrap();

    let started = Instant::now();
    let busy = second.lease(lease::AGENT, Duration::from_millis(300)).await.unwrap_err();
    assert!(busy.downcast_ref::<LeaseBusy>().is_some(), "{busy:#}");
    assert!(started.elapsed() >= Duration::from_millis(300), "it waited before giving up");
    let again = first.lease(lease::AGENT, Duration::ZERO).await.unwrap_err();
    assert!(again.downcast_ref::<LeaseBusy>().is_some(), "a second take in one process waits as another process would");

    drop(held);
    assert!(second.lease(lease::AGENT, Duration::from_secs(5)).await.is_ok(), "a dropped guard lets the lease go");
    first.shutdown(STOP).unwrap();
    second.shutdown(STOP).unwrap();
}

#[test]
fn a_stopped_thread_answers_unavailable() {
    let handle = start(&MemoryStore::new());
    handle.shutdown(STOP).unwrap();
    assert_eq!(handle.get_blocking(&key("net-positions.json")).unwrap_err().code(), StoreCode::Unavailable);
    assert!(handle.lease_blocking(lease::AGENT, Duration::ZERO).is_err());
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    assert_eq!(runtime.block_on(handle.list("")).unwrap_err().code(), StoreCode::Unavailable);
    assert!(handle.shutdown(STOP).is_ok(), "a second stop is harmless");
}

#[test]
fn shutdown_releases_after_the_runtime_has_ended() {
    let store = MemoryStore::new();
    let handle = start(&store);
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let _guard = runtime.block_on(handle.lease(lease::AGENT, Duration::ZERO)).unwrap();
    drop(runtime);
    handle.shutdown(STOP).unwrap();
    let next = start(&store);
    assert!(
        next.lease_blocking(lease::AGENT, Duration::ZERO).is_ok(),
        "the lease was released, not left to run out"
    );
    next.shutdown(STOP).unwrap();
}

#[test]
fn a_client_that_cannot_be_built_stops_the_start() {
    let refused = StoreHandle::start::<MemoryStore, _>(scope(), || anyhow::bail!("no endpoint"));
    assert!(format!("{:#}", refused.unwrap_err()).contains("no endpoint"));
}

#[test]
fn a_guard_dropped_just_before_shutdown_is_released() {
    let store = MemoryStore::new();
    for round in 0..20 {
        let handle = start(&store);
        let guard = handle.lease_blocking(lease::CEREMONIES, Duration::ZERO).unwrap();
        drop(guard);
        handle.shutdown(STOP).unwrap();
        let next = start(&store);
        let taken = next.lease_blocking(lease::CEREMONIES, Duration::ZERO);
        assert!(taken.is_ok(), "round {round}: the release was cut off by the stop");
        drop(taken);
        next.shutdown(STOP).unwrap();
    }
}

// A take whose caller stopped waiting, before or after its answer, leaves no lease behind
#[tokio::test]
async fn a_lease_no_caller_turned_into_a_guard_is_released() {
    let store = MemoryStore::new();
    let (first, second) = (start(&store), start(&store));
    let (tx, rx) = oneshot::channel();
    drop(rx);
    first.tx.send((Op::Take { name: lease::FILL, wait: Duration::ZERO }, Responder::Async(tx))).unwrap();
    assert!(second.lease(lease::FILL, Duration::from_secs(5)).await.is_ok(), "the answer was never taken");

    let (tx, rx) = oneshot::channel();
    first.tx.send((Op::Take { name: lease::CONTROL, wait: Duration::ZERO }, Responder::Async(tx))).unwrap();
    let answer = rx.await.unwrap().unwrap();
    assert!(matches!(answer, Answer::Lease { .. }));
    drop(answer);
    assert!(second.lease(lease::CONTROL, Duration::from_secs(5)).await.is_ok(), "the answer was dropped unused");
    first.shutdown(STOP).unwrap();
    second.shutdown(STOP).unwrap();
}

// A stop releases every lease at once, within one release limit
#[test]
fn a_stop_releases_every_lease_together() {
    let store = MemoryStore::new();
    let handle = start(&store);
    let names = [lease::AGENT, lease::FILL, lease::CONTROL, lease::COUNTERS, lease::SESSIONS];
    let guards: Vec<LeaseGuard> = names.iter().map(|name| handle.lease_blocking(name, Duration::ZERO).unwrap()).collect();
    std::mem::forget(guards);
    let started = Instant::now();
    handle.shutdown(STOP).unwrap();
    assert!(started.elapsed() < RELEASE_LIMIT.saturating_add(MARGIN), "one limit for all");
    let next = start(&store);
    for name in names {
        assert!(next.lease_blocking(name, Duration::ZERO).is_ok(), "{name} was released");
    }
    next.shutdown(STOP).unwrap();
}

// An own key's writes each expect the last version: one sent before a newer write and landing
// after it is refused, and another writer's change is read again once
#[test]
fn a_late_write_of_an_own_key_cannot_replace_a_newer_one() {
    let handle = start(&MemoryStore::new());
    let key = key("net-positions.json");
    let _held = handle.lease_blocking(lease_for(key.as_str()).unwrap(), Duration::ZERO).unwrap();
    let value = |h: &StoreHandle| h.get_blocking(&key).unwrap().map(|item| item.value);
    let first = handle.put_own_blocking(&key, b"1").unwrap();
    handle.put_own_blocking(&key, b"2").unwrap();
    let late = handle.put_blocking(&key, b"1", &Expect::Version(first)).unwrap_err();
    assert_eq!(late.code(), StoreCode::Conflict);
    assert_eq!(value(&handle).as_deref(), Some(&b"2"[..]));
    handle.put_blocking(&key, b"3", &Expect::Any).unwrap();
    handle.put_own_blocking(&key, b"4").unwrap();
    assert_eq!(value(&handle).as_deref(), Some(&b"4"[..]));
    handle.delete_own_blocking(&key).unwrap();
    assert_eq!(value(&handle), None);
    handle.put_own_blocking(&key, b"5").unwrap();
    assert_eq!(value(&handle).as_deref(), Some(&b"5"[..]));
    handle.shutdown(STOP).unwrap();
}

// A log append in flight holds up no lease release: the leases go first, the append gets the time left
#[test]
fn ar2_a_slow_log_append_holds_up_no_lease_release() {
    let inner = MemoryStore::new();
    let released = Arc::new(Mutex::new(None));
    let slow = SlowLogs { inner: inner.clone(), delay: Duration::from_secs(50), released: released.clone() };
    let handle = StoreHandle::start(scope(), move || Ok(slow)).unwrap();
    std::mem::forget(handle.lease_blocking(lease::AGENT, Duration::ZERO).unwrap());
    let appender = handle.clone();
    let event = LogEvent { unix_ms: 1, level: agent_store::Level::Error, target: "t".into(), line: "{}".into() };
    let in_flight = std::thread::spawn(move || appender.append_logs_blocking(vec![event]));
    std::thread::sleep(Duration::from_millis(200));
    let limit = Duration::from_secs(3);
    let started = Instant::now();
    let _ = handle.shutdown_with_logs(limit, Duration::from_millis(200));
    // The caller stops waiting when the append's time is up, a moment before the thread ends.
    while !handle.is_stopped() {
        assert!(started.elapsed() < Duration::from_secs(30), "the thread waits for the append");
        std::thread::sleep(Duration::from_millis(10));
    }
    let released = released.lock().unwrap().expect("the lease was released").duration_since(started);
    assert!(released < limit, "released only after the append's time was up: {released:?}");
    let next = start(&inner);
    assert!(next.lease_blocking(lease::AGENT, Duration::ZERO).is_ok());
    next.shutdown(STOP).unwrap();
    let _ = in_flight.join();
}

#[test]
fn appended_log_lines_reach_the_store_in_their_order() {
    let store = MemoryStore::new();
    let handle = start(&store);
    let at = |unix_ms, line: &str| agent_store::LogEvent { unix_ms, level: agent_store::Level::Info, target: "t".into(), line: line.into() };
    let batch = vec![at(1, "{\"n\":1}"), at(2, "{\"n\":2}")];
    handle.append_logs_blocking(batch.clone()).unwrap();
    assert_eq!(store.logs(&scope()).unwrap(), batch);
    handle.shutdown(STOP).unwrap();
}
