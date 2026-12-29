//! Config loading rejects bad timer settings at startup.
//! Its own test binary: it sets process environment variables.

#![allow(unsafe_code, clippy::disallowed_methods, reason = "the only test of its process, so no other thread uses the environment")]

use agent_logic::config::{BaseConfig, ConfigOverrides};

fn set(k: &str, v: &str) {
    // SAFETY: the only test of this process.
    unsafe { std::env::set_var(k, v) }
}

fn unset(k: &str) {
    // SAFETY: the only test of this process.
    unsafe { std::env::remove_var(k) }
}

fn load() -> anyhow::Result<BaseConfig> {
    BaseConfig::load_or_defaults_with("/nonexistent/agent.toml", ConfigOverrides::default())
}

// The runtime readers fall back to a default, so only the load-time check stops a bad value
#[test]
fn bad_poll_and_cooldown_values_stop_the_config_load() {
    set("DSO", "dso::1220aa");
    set("PARTY_AGENT", "lp::1220bb");
    let party = test_keys::ed25519::signing_key("agent_logic.startup_env.party");
    set("PARTY_AGENT_PRIVATE_KEY", &bs58::encode(party.to_keypair_bytes()).into_string());
    set("ORDERBOOK_GRPC_URL", "https://example.test:443");
    set("SYNCHRONIZER_ID", "sync::1220cc");
    set("PARTY_SETTLEMENT_OPERATOR", "op::1220dd");
    set("NODE_NAME", "test-node");
    let ledger = test_keys::ed25519::signing_key("agent_logic.startup_env.ledger_service");
    set("LEDGER_SERVICE_PUBLIC_KEY", &bs58::encode(ledger.verifying_key().to_bytes()).into_string());
    load().expect("the base environment loads");

    for (k, v) in [
        ("FORECAST_POLL_SECS", "0"),
        ("FORECAST_POLL_SECS", "abc"),
        ("LEDGER_UNHEALTHY_COOLDOWN_SECS", "abc"),
        ("LEDGER_UNHEALTHY_COOLDOWN_SECS", "86401"),
    ] {
        set(k, v);
        let err = format!("{:#}", load().unwrap_err());
        assert!(err.contains(k), "{k}={v}: {err}");
        unset(k);
    }
    set("FORECAST_POLL_SECS", "3600");
    set("LEDGER_UNHEALTHY_COOLDOWN_SECS", "0");
    load().expect("in-range values load");
}
