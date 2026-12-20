//! Configuration for the cloud orderbook agent
//!
//! Uses `BaseConfig` from `orderbook-agent-logic` directly — no ledger URLs needed
//! since all ledger operations go through the LedgerGatewayService gRPC proxy.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use anyhow::Result;
use std::path::Path;

use agent_logic::config::{BaseConfig, ConfigOverrides};

/// Strict loader — `agent.toml` must exist. Use for commands that read
/// market/LP config (`agent`).
pub fn load<P: AsRef<Path>>(agent_toml_path: P) -> Result<BaseConfig> {
    BaseConfig::load(agent_toml_path)
}

/// [`load`] with CLI-supplied overrides for the env-sourced identity fields.
pub fn load_with<P: AsRef<Path>>(
    agent_toml_path: P,
    overrides: ConfigOverrides,
) -> Result<BaseConfig> {
    BaseConfig::load_with(agent_toml_path, overrides)
}

/// [`load_with`] from agent.toml's text, as signer mode's config holds it.
pub fn load_with_text(agent_toml: &str, source: &str, overrides: ConfigOverrides) -> Result<BaseConfig> {
    BaseConfig::load_with_text(agent_toml, source, overrides)
}

/// [`load_or_defaults_with`] from agent.toml's text, when the config holds one.
pub fn load_or_defaults_with_text(agent_toml: Option<&str>, source: &str, overrides: ConfigOverrides) -> Result<BaseConfig> {
    BaseConfig::load_or_defaults_with_text(agent_toml, source, overrides)
}

/// Lenient loader — missing `agent.toml` is OK (serde defaults fill in).
/// Use for commands that only touch env-sourced fields (faucet, transfer, etc.).
pub fn load_or_defaults<P: AsRef<Path>>(agent_toml_path: P) -> Result<BaseConfig> {
    BaseConfig::load_or_defaults(agent_toml_path)
}

/// [`load_or_defaults`] with CLI-supplied overrides for the env-sourced identity fields.
pub fn load_or_defaults_with<P: AsRef<Path>>(
    agent_toml_path: P,
    overrides: ConfigOverrides,
) -> Result<BaseConfig> {
    BaseConfig::load_or_defaults_with(agent_toml_path, overrides)
}
