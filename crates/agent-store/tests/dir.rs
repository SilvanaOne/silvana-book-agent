//! The folder store: the conformance suite, then what an admin and a reader see on disk.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use agent_store::dir::{DirStore, Quotas, party_folder};
use agent_store::testing::{Caps, Ground, conformance};
use agent_store::{
    ConfigSource, Expect, Holder, LeaseName, LeaseStore, Level, LogEvent, LogSink, Scope, StateKey, StateStore, StoreCode,
};

static N: AtomicU32 = AtomicU32::new(0);

fn folder() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("agent-store-dir-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn the_folder_store_passes_the_conformance_suite_twice_in_one_folder() {
    let root = folder();
    let caps = Caps { lease_expiry: true, bulk: false };
    let store = DirStore::open(root.clone()).unwrap();
    let mut failures = conformance(|| store.clone(), caps, &Ground::new("t1").unwrap()).await;
    drop(store);
    let store = DirStore::open(root.clone()).unwrap();
    failures.extend(conformance(|| store.clone(), caps, &Ground::new("t2").unwrap()).await);
    let leftovers: Vec<_> = std::fs::read_dir(root.join("tmp")).map(|d| d.count()).into_iter().collect();
    let _ = std::fs::remove_dir_all(&root);
    assert!(failures.is_empty(), "{failures:#?}");
    assert_eq!(leftovers, vec![0], "no write left a temp file");
}

#[tokio::test]
async fn config_is_the_admins_files() {
    let root = folder();
    let store = DirStore::open(root.clone()).unwrap();
    let scope = Scope::new("devnet", "lp-01::1220ab").unwrap();
    assert_eq!(store.config(&scope).await.unwrap_err().code(), StoreCode::NotFound);
    let dir = root.join("config/devnet").join(party_folder("lp-01::1220ab").unwrap());
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("env"), "# a comment\n\nLOG_LEVEL=info\nORDERBOOK_URL=https://x?a=b\n").unwrap();
    let first = store.config(&scope).await.unwrap();
    assert_eq!(first.env, vec![("LOG_LEVEL".to_string(), "info".to_string()), ("ORDERBOOK_URL".to_string(), "https://x?a=b".to_string())]);
    assert_eq!(first.agent_toml, None);
    std::fs::write(dir.join("agent.toml"), "[agent]\n").unwrap();
    let second = store.config(&scope).await.unwrap();
    assert_ne!(first.version, second.version, "agent.toml changes the version");
    std::fs::write(dir.join("env"), "not a pair\n").unwrap();
    assert_eq!(store.config(&scope).await.unwrap_err().code(), StoreCode::Malformed);
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn logs_land_in_the_file_of_the_stores_day_as_json_lines() {
    let root = folder();
    let store = DirStore::open(root.clone()).unwrap();
    let scope = Scope::new("devnet", "lp-01::1220ab").unwrap();
    let day = 1_766_188_800_000i64;
    let events = vec![
        LogEvent { unix_ms: day - 1, level: Level::Info, target: "agent".into(), line: "{\"m\":\"late\"}".into() },
        LogEvent { unix_ms: day, level: Level::Warn, target: "agent".into(), line: "a \"quoted\" \\ line\u{1}".into() },
    ];
    store.append(&scope, &events).await.unwrap();
    let dir = root.join("logs/devnet").join(party_folder("lp-01::1220ab").unwrap());
    let files: Vec<String> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
    let [file] = files.as_slice() else { panic!("{files:?}") };
    let date = file.strip_suffix(".jsonl").unwrap();
    assert!(date.len() == 10 && date.starts_with("20") && date.as_bytes()[4] == b'-', "{file}");
    assert_eq!(
        std::fs::read_to_string(dir.join(file)).unwrap(),
        "{\"t\":1766188799999,\"level\":\"INFO\",\"target\":\"agent\",\"line\":\"{\\\"m\\\":\\\"late\\\"}\"}\n\
         {\"t\":1766188800000,\"level\":\"WARN\",\"target\":\"agent\",\"line\":\"a \\\"quoted\\\" \\\\ line\\u0001\"}\n"
    );
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn each_party_is_held_to_its_quotas() {
    let root = folder();
    let quotas = Quotas { keys: 2, bytes: 10, leases: 2, log_day: 400 };
    let store = DirStore::open_with(root.clone(), quotas).unwrap();
    let (a, b) = (Scope::new("devnet", "lp-01::1220ab").unwrap(), Scope::new("devnet", "lp-02::1220cd").unwrap());
    let holder = Holder::new("i-1", "boot-1").unwrap();
    let (now, ttl) = (1_766_188_800_000i64, 60_000i64);
    let name = |n: &str| LeaseName::new(n).unwrap();
    let key = |k: &str| StateKey::new(k).unwrap();
    fn full<T>(r: agent_store::Result<T>) -> bool {
        r.err().map(|e| e.code()) == Some(StoreCode::TooLarge)
    }
    let lease = store.acquire(&a, &name("agent"), &holder, now, ttl).await.unwrap();
    store.put(&a, &lease, &key("one"), b"12345", &Expect::Any).await.unwrap();
    assert!(full(store.put(&a, &lease, &key("two"), b"123456", &Expect::Any).await), "past the bytes");
    store.put(&a, &lease, &key("two"), b"12345", &Expect::Any).await.unwrap();
    assert!(full(store.put(&a, &lease, &key("three"), b"", &Expect::Any).await), "past the keys");
    store.put(&a, &lease, &key("two"), b"1", &Expect::Any).await.unwrap();
    store.delete(&a, &lease, &key("one"), &Expect::Any).await.unwrap();
    store.put(&a, &lease, &key("three"), b"123456789", &Expect::Any).await.unwrap();
    drop(store);
    let store = DirStore::open_with(root.clone(), quotas).unwrap();
    assert!(full(store.put(&a, &lease, &key("two"), b"12", &Expect::Any).await), "counted again from the disk");

    store.acquire(&a, &name("fill"), &holder, now, ttl).await.unwrap();
    assert!(full(store.acquire(&a, &name("usdcx"), &holder, now, ttl).await), "past the lease names");
    store.acquire(&a, &name("fill"), &holder, now, ttl).await.unwrap();
    let other = store.acquire(&b, &name("agent"), &holder, now, ttl).await.unwrap();
    store.put(&b, &other, &key("one"), b"1234567890", &Expect::Any).await.unwrap();

    let line = |level, n: usize| LogEvent { unix_ms: now, level, target: "agent".into(), line: "x".repeat(n) };
    store.append(&a, &[line(Level::Info, 100)]).await.unwrap();
    assert!(full(store.append(&a, &[line(Level::Info, 100)]).await), "past the day's share for INFO and finer");
    store.append(&a, &[line(Level::Warn, 100)]).await.unwrap();
    assert!(full(store.append(&a, &[line(Level::Error, 100)]).await), "past the day's log");
    store.append(&b, &[line(Level::Info, 100)]).await.unwrap();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn values_live_under_their_scope_and_key() {
    let root = folder();
    let store = DirStore::open(root.clone()).unwrap();
    let scope = Scope::new("mainnet", "lp-02::1220cd").unwrap();
    assert!(store.list(&scope, "").await.unwrap().is_empty());
    assert!(DirStore::open(root.join("missing")).is_err());
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn one_handle_owns_the_folder_and_parties_differing_in_case_stay_apart() {
    let root = folder();
    let store = DirStore::open(root.clone()).unwrap();
    assert_eq!(DirStore::open(root.clone()).err().map(|e| e.code()), Some(StoreCode::Unavailable), "a second handle waits");
    let (upper, lower) = (party_folder("Lp-01::1220ab").unwrap(), party_folder("lp-01::1220ab").unwrap());
    assert_ne!(upper.to_ascii_lowercase(), lower.to_ascii_lowercase());
    assert!(party_folder(&"p".repeat(128)).is_err(), "a folder name holds at most 254 hex digits");
    drop(store);
    assert!(DirStore::open(root.clone()).is_ok(), "the folder is free once its handle is gone");
    let _ = std::fs::remove_dir_all(&root);
}
