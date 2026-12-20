//! Where an agent keeps what must outlive its host: the config an admin wrote, the state it
//! writes itself under a lease, and its logs. Backends: its own folder, its signer, a cloud store.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
#![forbid(unsafe_code)]

mod error;
mod names;
mod store;
#[cfg(feature = "grpc")]
mod wire;

#[cfg(feature = "grpc")]
pub mod client;
#[cfg(feature = "dir")]
pub mod dir;
#[cfg(feature = "grpc-server")]
pub mod server;
#[cfg(feature = "token")]
pub mod token;

#[cfg(any(test, feature = "testing"))]
pub mod memory;
#[cfg(any(test, feature = "testing"))]
pub mod testing;

pub use error::{Result, StoreCode, StoreError};
pub use names::{Holder, LeaseName, Scope, StateKey, Version, check_prefix};
pub use store::{
    AgentConfig, ConfigSource, Expect, Item, Lease, LeaseStore, Level, LogEvent, LogSink, MAX_LOG_TIME_MS, RELEASED, RESERVED_ENV,
    StateStore, check_batch, check_config, check_ttl, check_value, expected, fences, parse_env_text,
};

/// The longest state key.
pub const MAX_KEY: usize = 200;
/// The largest state value; a backend with smaller items splits it.
pub const MAX_VALUE: usize = 3 * 1024 * 1024;
/// The most keys one list returns; more is an error, never a silent cut.
pub const MAX_LIST: usize = 10_000;
/// The largest config: the env and agent.toml together.
pub const MAX_CONFIG: usize = 64 * 1024;
/// The most events in one log batch.
pub const MAX_LOG_EVENTS: usize = 10_000;
/// The most bytes in one log batch, lines and targets together.
pub const MAX_LOG_BYTES: usize = 900 * 1024;
/// The longest log line.
pub const MAX_LOG_LINE: usize = 64 * 1024;
/// The longest lease a caller may ask for.
pub const MAX_TTL_MS: i64 = 3_600_000;
