#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use agent_store::memory::MemoryStore;
use agent_store::testing::{Caps, Ground, conformance};
use agent_store::{
    AgentConfig, ConfigSource, Level, LogEvent, LogSink, RESERVED_ENV, Scope, StoreCode, StoreError, Version, check_batch,
    check_config,
};

#[tokio::test]
async fn the_memory_store_passes_the_conformance_suite() {
    let shared = MemoryStore::new();
    let failures = conformance(|| shared.clone(), Caps { lease_expiry: true, bulk: true }, &Ground::new("t1").unwrap()).await;
    assert!(failures.is_empty(), "{failures:#?}");
}

fn config(env: &[(&str, &str)]) -> AgentConfig {
    AgentConfig {
        env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        agent_toml: Some("[agent]\n".into()),
        version: Version::new("1").unwrap(),
    }
}

#[tokio::test]
async fn config_is_what_the_admin_set_and_nothing_else() {
    let store = MemoryStore::new();
    let s = Scope::new("devnet", "lp-01::1220ab").unwrap();
    assert_eq!(store.config(&s).await.unwrap_err().code(), StoreCode::NotFound);
    store.set_config(&s, config(&[("LOG_LEVEL", "info"), ("ORDERBOOK_URL", "https://x")])).unwrap();
    assert_eq!(store.config(&s).await.unwrap().env.len(), 2);
    let other = Scope::new("mainnet", "lp-01::1220ab").unwrap();
    assert_eq!(store.config(&other).await.unwrap_err().code(), StoreCode::NotFound);
}

#[test]
fn config_checks() {
    check_config(&config(&[("A_1", "x")])).unwrap();
    for bad in [config(&[("a", "x")]), config(&[("1A", "x")]), config(&[("A", "x"), ("A", "y")]), config(&[("A", "x\ny")]), config(&[("SIGNER_JWT", "x")])] {
        assert_eq!(check_config(&bad).unwrap_err().code(), StoreCode::Malformed);
    }
    let big = "x".repeat(agent_store::MAX_CONFIG);
    assert_eq!(check_config(&config(&[("A", &big)])).unwrap_err().code(), StoreCode::TooLarge);
}

#[test]
fn a_config_may_not_set_what_the_host_gives_or_hold_a_key() {
    for name in ["SIGNER_JWT", "AGENT_STORE", "CLOUD_AGENT_PROMPT_FDS", "PARTY_AGENT_PRIVATE_KEY"] {
        assert!(RESERVED_ENV.contains(&name), "{name}");
    }
    for name in RESERVED_ENV {
        let refused = check_config(&config(&[("LOG_LEVEL", "info"), (name, "3,4")])).unwrap_err();
        assert_eq!(refused.code(), StoreCode::Malformed, "{name}");
        assert!(refused.to_string().contains(name), "{name}: {refused}");
    }
}

fn event(ms: i64, line: &str) -> LogEvent {
    LogEvent { unix_ms: ms, level: Level::Info, target: "agent".into(), line: line.into() }
}

#[tokio::test]
async fn logs_append_in_order_within_the_limits() {
    let store = MemoryStore::new();
    let s = Scope::new("devnet", "lp-01::1220ab").unwrap();
    store.append(&s, &[event(1, "{\"a\":1}"), event(2, "{\"a\":2}")]).await.unwrap();
    store.append(&s, &[event(3, "{\"a\":3}")]).await.unwrap();
    assert_eq!(store.logs(&s).unwrap().iter().map(|e| e.unix_ms).collect::<Vec<_>>(), vec![1, 2, 3]);
    let code = |r: Result<(), StoreError>| r.unwrap_err().code();
    assert_eq!(code(check_batch(&[event(2, "x"), event(1, "y")])), StoreCode::Malformed);
    assert_eq!(code(check_batch(&[event(1, "x\ny")])), StoreCode::Malformed);
    assert_eq!(code(check_batch(&[event(1, &"x".repeat(agent_store::MAX_LOG_LINE + 1))])), StoreCode::TooLarge);
    let many: Vec<LogEvent> = (0..=agent_store::MAX_LOG_EVENTS as i64).map(|i| event(i, "x")).collect();
    assert_eq!(code(check_batch(&many)), StoreCode::TooLarge);
    assert_eq!(Level::parse("WARN"), Some(Level::Warn));
}

#[test]
fn codes_are_stable() {
    for (code, n) in StoreCode::ALL.iter().zip(1u32..) {
        assert_eq!(code.as_u32(), n);
        assert_eq!(StoreCode::from_u32(n), Some(*code));
    }
    assert_eq!(StoreCode::from_u32(0), None);
}
