//! The three things a store keeps, and the checks every backend applies the same way.

use crate::error::{Result, StoreError};
use crate::names::{Holder, LeaseName, Scope, StateKey, Version};
use crate::{MAX_CONFIG, MAX_LOG_BYTES, MAX_LOG_EVENTS, MAX_LOG_LINE, MAX_TTL_MS, MAX_VALUE};

/// What an admin wrote for a party: its env and its agent.toml. The agent only reads it.
#[derive(Clone, PartialEq, Eq)]
pub struct AgentConfig {
    pub env: Vec<(String, String)>,
    pub agent_toml: Option<String>,
    pub version: Version,
}

impl std::fmt::Debug for AgentConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentConfig")
            .field("names", &self.env.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>())
            .field("agent_toml", &self.agent_toml.is_some())
            .field("version", &self.version)
            .finish()
    }
}

/// Env names a config may not set: the host gives the signer's link and the prompt pipes, and the
/// signer holds the keys.
pub const RESERVED_ENV: [&str; 12] = [
    "SIGNER_MODE",
    "SIGNER_ENDPOINT",
    "SIGNER_SOCKET",
    "SIGNER_JWT",
    "AGENT_STORE",
    "CLOUD_AGENT_PROMPT_FDS",
    "PARTY_AGENT_PRIVATE_KEY",
    "PARTY_AGENT_OP_P384_PRIVATE_KEY",
    "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
    "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
    "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
    "ATOMIC_QUOTE_PRIVATE_KEY",
];

/// An env name: an uppercase letter or `_`, then uppercase letters, digits and `_`, at most 128.
fn env_name_ok(name: &str) -> bool {
    let mut bytes = name.bytes();
    let first = bytes.next().is_some_and(|b| b.is_ascii_uppercase() || b == b'_');
    first && name.len() <= 128 && bytes.all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
}

/// Names well formed, unique and not reserved, no NUL or newline in a value, everything within
/// [`MAX_CONFIG`].
pub fn check_config(config: &AgentConfig) -> Result<()> {
    let mut total = config.agent_toml.as_ref().map_or(0, String::len);
    let mut names = std::collections::BTreeSet::new();
    for (name, value) in &config.env {
        if !env_name_ok(name) || !names.insert(name.as_str()) {
            return Err(StoreError::malformed("config env name"));
        }
        if RESERVED_ENV.contains(&name.as_str()) {
            return Err(StoreError::malformed(format!("config env name {name} is reserved")));
        }
        if value.bytes().any(|b| b == 0 || b == b'\n' || b == b'\r') {
            return Err(StoreError::malformed("config env value"));
        }
        total = total.saturating_add(name.len()).saturating_add(value.len());
    }
    if total > MAX_CONFIG {
        return Err(StoreError::too_large("config"));
    }
    Ok(())
}

/// An env file's `NAME=value` lines, blank lines and `#` comments skipped, as an admin writes it.
pub fn parse_env_text(text: &str) -> Result<Vec<(String, String)>> {
    let mut pairs = Vec::new();
    for line in text.lines().map(str::trim) {
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let (name, value) = line.split_once('=').ok_or_else(|| StoreError::malformed("config env line"))?;
        pairs.push((name.trim().to_string(), value.to_string()));
    }
    Ok(pairs)
}

/// The admin's config for a party; nothing an agent sends can change it.
pub trait ConfigSource: Send + Sync {
    fn config(&self, scope: &Scope) -> impl Future<Output = Result<AgentConfig>> + Send;
}

/// What a write expects to find.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Expect {
    /// Whatever is there, or nothing.
    Any,
    /// Nothing.
    Absent,
    /// Exactly this version.
    Version(Version),
}

/// A state item and its version.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    pub value: Vec<u8>,
    pub version: Version,
}

/// A value within [`MAX_VALUE`].
pub fn check_value(value: &[u8]) -> Result<()> {
    if value.len() > MAX_VALUE { Err(StoreError::too_large("state value")) } else { Ok(()) }
}

/// A lease's end, `now_ms + ttl_ms`, for a ttl of 1 ms to [`MAX_TTL_MS`].
pub fn check_ttl(now_ms: i64, ttl_ms: i64) -> Result<i64> {
    if !(1..=MAX_TTL_MS).contains(&ttl_ms) || now_ms < 0 {
        return Err(StoreError::malformed("lease time"));
    }
    now_ms.checked_add(ttl_ms).ok_or_else(|| StoreError::malformed("lease time"))
}

/// Whether an item at `current` (none: absent) is what `expect` asks for.
pub fn expected(current: Option<&Version>, expect: &Expect) -> bool {
    match (expect, current) {
        (Expect::Any, _) | (Expect::Absent, None) => true,
        (Expect::Version(want), Some(have)) => want == have,
        (Expect::Absent, Some(_)) | (Expect::Version(_), None) => false,
    }
}

/// A held lease. Its generation only grows, so a write fenced with an older one is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lease {
    pub name: LeaseName,
    pub holder: Holder,
    pub generation: u64,
    /// Unix milliseconds from which another holder may take it; [`RELEASED`] once let go.
    pub expires_ms: i64,
}

/// A released lease's end. It keeps its generation, so its holder neither writes nor renews.
pub const RELEASED: i64 = 0;

/// Whether `held`, the lease a backend keeps, lets `lease` write and renew.
pub fn fences(held: &Lease, lease: &Lease) -> bool {
    held.generation == lease.generation && held.holder == lease.holder && held.expires_ms != RELEASED
}

/// The agent's own state. A write must carry a current lease of the scope; which lease guards which
/// key is the caller's rule. `Unavailable` on a write may mean it was written.
pub trait StateStore: Send + Sync {
    fn get(&self, scope: &Scope, key: &StateKey) -> impl Future<Output = Result<Option<Item>>> + Send;
    /// The new version; `Conflict` when the item is not as `expect` says. A version names the
    /// content, so writing the same bytes may keep it.
    fn put(
        &self,
        scope: &Scope,
        lease: &Lease,
        key: &StateKey,
        value: &[u8],
        expect: &Expect,
    ) -> impl Future<Output = Result<Version>> + Send;
    /// Deleting what is not there succeeds only with [`Expect::Any`] or [`Expect::Absent`].
    fn delete(&self, scope: &Scope, lease: &Lease, key: &StateKey, expect: &Expect) -> impl Future<Output = Result<()>> + Send;
    /// The keys that start with `prefix`, sorted; more than [`crate::MAX_LIST`] is `TooLarge`.
    fn list(&self, scope: &Scope, prefix: &str) -> impl Future<Output = Result<Vec<StateKey>>> + Send;
}

/// One holder per scope and lease name at a time. A backend without expiry (a file lock) ignores
/// the times.
pub trait LeaseStore: Send + Sync {
    /// The lease, with a new generation; the same holder gets its own lease back, extended.
    /// `LeaseHeld` while another holder's lease runs.
    fn acquire(
        &self,
        scope: &Scope,
        name: &LeaseName,
        holder: &Holder,
        now_ms: i64,
        ttl_ms: i64,
    ) -> impl Future<Output = Result<Lease>> + Send;
    /// The same generation, extended; `LeaseLost` once another holder took it, or it was released.
    fn renew(&self, scope: &Scope, lease: &Lease, now_ms: i64, ttl_ms: i64) -> impl Future<Output = Result<Lease>> + Send;
    /// Lets another holder take it at once; the generation is kept.
    fn release(&self, scope: &Scope, lease: &Lease) -> impl Future<Output = Result<()>> + Send;
}

/// A log line's level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Level {
    Error,
    Warn,
    Info,
    Debug,
    Trace,
}

impl Level {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "ERROR",
            Self::Warn => "WARN",
            Self::Info => "INFO",
            Self::Debug => "DEBUG",
            Self::Trace => "TRACE",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        [Self::Error, Self::Warn, Self::Info, Self::Debug, Self::Trace].into_iter().find(|l| l.as_str() == s)
    }
}

/// One log line, already redacted: its time, level, target and a JSON line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogEvent {
    pub unix_ms: i64,
    pub level: Level,
    pub target: String,
    pub line: String,
}

/// The last log time a dated file can name: the end of the year 9999.
pub const MAX_LOG_TIME_MS: i64 = 253_402_300_799_999;

/// Within the batch limits, each line single and within [`MAX_LOG_LINE`], times in order.
pub fn check_batch(events: &[LogEvent]) -> Result<()> {
    if events.len() > MAX_LOG_EVENTS {
        return Err(StoreError::too_large("log batch events"));
    }
    let mut bytes = 0usize;
    let mut last = i64::MIN;
    for e in events {
        if e.line.len() > MAX_LOG_LINE || e.target.len() > 256 {
            return Err(StoreError::too_large("log line"));
        }
        if e.line.contains(['\n', '\r']) || e.target.contains(['\n', '\r']) {
            return Err(StoreError::malformed("log line breaks"));
        }
        if e.unix_ms < last || !(0..=MAX_LOG_TIME_MS).contains(&e.unix_ms) {
            return Err(StoreError::malformed("log times out of order"));
        }
        last = e.unix_ms;
        bytes = bytes.saturating_add(e.line.len()).saturating_add(e.target.len());
    }
    if bytes > MAX_LOG_BYTES {
        return Err(StoreError::too_large("log batch bytes"));
    }
    Ok(())
}

/// Where an agent's logs go. A refusal must not stop the agent: the caller counts and drops.
pub trait LogSink: Send + Sync {
    fn append(&self, scope: &Scope, events: &[LogEvent]) -> impl Future<Output = Result<()>> + Send;
}
