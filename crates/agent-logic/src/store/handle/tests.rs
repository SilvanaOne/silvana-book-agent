use std::time::{Duration, Instant};

use agent_store::memory::MemoryStore;
use agent_store::{Expect, LeaseName, Scope, StateKey, StoreCode};

use super::*;
use crate::store::{LeaseBusy, lease};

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
