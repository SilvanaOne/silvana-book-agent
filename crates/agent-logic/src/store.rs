//! The agent's config, state and logs on its signer service: which store it uses, the config an
//! agent starts with when its token is all it has, and the leases in place of the lock files.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use agent_store::client::{CALL_TIMEOUT, SignerStore};
use agent_store::{Holder, Lease, LeaseName, LeaseStore, StateStore};
use anyhow::{Result, anyhow, bail, ensure};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tracing::warn;
use zeroize::Zeroizing;

use crate::signer::remote_composite::PRIVATE_KEY_ENV_VARS;
use crate::signer::{SIGNER_ENDPOINT_ENV, SIGNER_JWT_ENV, SignerLink, SignerMode, Wire};

pub mod disk;
pub mod handle;

pub use agent_store::{Expect, Item, MAX_VALUE, Scope, StateKey, StoreCode, StoreError, Version};
#[cfg(any(test, feature = "testkit"))]
pub use agent_store::memory::MemoryStore;
pub use handle::{EXPORTED, IMPORT_INCOMPLETE, LeaseGuard, StoreHandle, lease_for};

/// `disk` or `signer`; unset, `signer` when the signer link has a token.
pub const AGENT_STORE_ENV: &str = "AGENT_STORE";

/// `Q,A`: the pipes a control command's typed confirmations go over instead of the terminal.
pub const PROMPT_FDS_ENV: &str = "CLOUD_AGENT_PROMPT_FDS";

/// One lease per lock file the agent and its commands take today.
pub mod lease {
    /// The agent itself (agent.lock): one per party.
    pub const AGENT: &str = "agent";
    /// The control log and its command book (control.lock).
    pub const CONTROL: &str = "control";
    /// The control spend counters (counters.lock).
    pub const COUNTERS: &str = "counters";
    /// The USDCx burn log (burns.json.lock).
    pub const USDCX_BURNS: &str = "usdcx-burns";
    /// The USDCx deposit log (deposits.json.lock).
    pub const USDCX_DEPOSITS: &str = "usdcx-deposits";
    /// A fill command's progress; no lock file today.
    pub const FILL: &str = "fill";
    /// Session records, written once each; no lock file today.
    pub const SESSIONS: &str = "sessions";
    /// Ceremony files, written once each; no lock file today.
    pub const CEREMONIES: &str = "ceremonies";
    /// The USDCx onboarding request; no lock file today.
    pub const USDCX_ONBOARD: &str = "usdcx-onboard";
}

/// In signer mode, the agent's store, installed once at start; the modules that keep files in
/// disk mode keep them there instead.
static INSTALLED: std::sync::RwLock<Option<StoreHandle>> = std::sync::RwLock::new(None);

/// Signer mode: from now on the agent's state lives in `handle`'s store, not in its folders.
pub fn install(handle: StoreHandle) {
    *crate::sync::write(&INSTALLED) = Some(handle);
}

/// The installed store, in signer mode; `None` in disk mode.
pub fn installed() -> Option<StoreHandle> {
    crate::sync::read(&INSTALLED).clone()
}

/// How long the releases before a forced exit may take.
pub const FORCED_STOP_LIMIT: Duration = Duration::from_secs(2);

/// Before a forced exit: the installed store's leases released and its thread stopped, within
/// [`FORCED_STOP_LIMIT`]; nothing in disk mode.
pub fn stop_installed() {
    if let Some(handle) = installed()
        && let Err(e) = handle.shutdown(FORCED_STOP_LIMIT)
    {
        warn!("the store stopped late: {e:#}");
    }
}

/// How long a lease runs without renewal.
pub const LEASE_TTL: Duration = Duration::from_secs(60);
/// How often a held lease is renewed.
pub const RENEW_EVERY: Duration = Duration::from_secs(20);
/// The longest renewal interval: a third of [`LEASE_TTL`], so two renewals may fail.
const MAX_RENEW: Duration = Duration::from_secs(20);
/// How long the agent's start waits for a lease another holder has.
pub const START_WAIT: Duration = Duration::from_secs(90);
/// The pause between tries while another holder has a lease.
const RETRY_PAUSE: Duration = Duration::from_millis(250);
/// How long a dropped lease's release may take.
const RELEASE_LIMIT: Duration = Duration::from_secs(5);

/// Where the agent keeps what must outlive its host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreMode {
    /// Its own folder, as before.
    Disk,
    /// Its signer service, reached with its token.
    Signer,
}

impl StoreMode {
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>, signer: &SignerMode) -> Result<Self> {
        let value = get(AGENT_STORE_ENV).map(|v| v.trim().to_ascii_lowercase()).filter(|v| !v.is_empty());
        let token = matches!(signer, SignerMode::Remote { link } if link.token.is_some());
        match value.as_deref() {
            None => Ok(if token { Self::Signer } else { Self::Disk }),
            Some("disk") => Ok(Self::Disk),
            Some("signer") => {
                ensure!(token, "{AGENT_STORE_ENV}=signer needs SIGNER_MODE=remote and {SIGNER_JWT_ENV}");
                Ok(Self::Signer)
            }
            Some(other) => bail!("{AGENT_STORE_ENV} must be disk or signer, not {other:?}"),
        }
    }
}

/// Variables the store's config may not set: the host gives them, and they choose the signer, the
/// store and who answers a confirmation.
const HOST_KEYS: [&str; 6] =
    ["SIGNER_MODE", SIGNER_ENDPOINT_ENV, "SIGNER_SOCKET", SIGNER_JWT_ENV, AGENT_STORE_ENV, PROMPT_FDS_ENV];

/// A config value from the store, zeroized on drop and never printed.
pub struct EnvValue(Zeroizing<String>);

impl EnvValue {
    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl std::fmt::Debug for EnvValue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EnvValue(..)")
    }
}

/// The config an agent starts with: env pairs, applied as an env file is, and its agent.toml.
pub struct StartConfig {
    pub env: Vec<(String, EnvValue)>,
    pub agent_toml: Option<EnvValue>,
    pub version: String,
}

impl std::fmt::Debug for StartConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StartConfig")
            .field("names", &self.env.iter().map(|(name, _)| name.as_str()).collect::<Vec<_>>())
            .field("agent_toml", &self.agent_toml.is_some())
            .field("version", &self.version)
            .finish()
    }
}

fn code(e: &StoreError) -> anyhow::Error {
    anyhow!("the store refused ({})", e.code())
}

/// The token's own config, from the signer at `link`; it may not set the host's variables or
/// hold a private key. Needs a runtime.
pub async fn start_config(link: &SignerLink) -> Result<StartConfig> {
    let token = link.token.as_ref().ok_or_else(|| anyhow!("{SIGNER_JWT_ENV} is needed to read the agent's config"))?;
    let wire = Wire::open(link)?;
    let store = SignerStore::new(wire.channel().clone()).with_bearer(token.as_str()).map_err(|e| code(&e))?;
    let config = store
        .own_config()
        .await
        .map_err(|e| anyhow!("the signer at {link} gave no config ({})", e.code()))?;
    for (name, _) in &config.env {
        ensure!(!HOST_KEYS.contains(&name.as_str()), "the store's config may not set {name}: the host gives it");
        ensure!(!PRIVATE_KEY_ENV_VARS.contains(&name.as_str()), "the store's config may not hold {name}: the signer holds the keys");
    }
    Ok(StartConfig {
        env: config.env.into_iter().map(|(name, value)| (name, EnvValue(Zeroizing::new(value)))).collect(),
        agent_toml: config.agent_toml.map(|t| EnvValue(Zeroizing::new(t))),
        version: config.version.as_str().to_string(),
    })
}

/// What an agent in signer mode starts from: its config, its place in the store, and the control
/// marker the store keeps for it.
pub struct SignerStart {
    pub config: StartConfig,
    pub scope: Scope,
    pub marker: Option<String>,
}

impl std::fmt::Debug for SignerStart {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SignerStart").field("config", &self.config).field("scope", &self.scope).finish_non_exhaustive()
    }
}

/// The token's own config, and by the network and party it names, the agent's scope and stored
/// marker; the config may not set the marker, which the store keeps. Needs a runtime.
pub async fn start_signer(link: &SignerLink) -> Result<SignerStart> {
    use crate::control_store::{CHAIN_ENV, MARKER_ENV, MARKER_KEY};
    let config = start_config(link).await?;
    let value = |name: &str| {
        config.env.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str().trim().to_string()).filter(|v| !v.is_empty())
    };
    ensure!(value(MARKER_ENV).is_none(), "the store's config may not set {MARKER_ENV}: in signer mode the store keeps it");
    let network = value(CHAIN_ENV)
        .ok_or_else(|| anyhow!("the store's config must set {CHAIN_ENV}, the agent's network"))?
        .to_ascii_lowercase();
    let party = value("PARTY_AGENT").ok_or_else(|| anyhow!("the store's config must set PARTY_AGENT"))?;
    let scope = Scope::new(&network, &party).map_err(|e| anyhow!("{CHAIN_ENV} and PARTY_AGENT name no scope of the store ({})", e.code()))?;
    link.check_token_for(&network)?;
    let token = link.token.as_ref().ok_or_else(|| anyhow!("{SIGNER_JWT_ENV} is needed to read the agent's state"))?;
    let wire = Wire::open(link)?;
    let store = SignerStore::new(wire.channel().clone()).with_bearer(token.as_str()).map_err(|e| code(&e))?;
    let key = StateKey::new(MARKER_KEY).map_err(|e| code(&e))?;
    let item = store.get(&scope, &key).await.map_err(|e| anyhow!("the store gave no control marker ({})", e.code()))?;
    let marker = match item {
        Some(item) => Some(String::from_utf8(item.value).map_err(|_| anyhow!("the store's control marker is not text"))?),
        None => None,
    };
    Ok(SignerStart { config, scope, marker: marker.map(|m| m.trim().to_string()).filter(|m| !m.is_empty()) })
}

/// A new lease holder: the host's name and a fresh id. Take one per lease, so two tasks of one
/// process exclude each other as two processes do.
pub fn holder() -> Result<Holder> {
    let host = std::fs::read_to_string("/proc/sys/kernel/hostname")
        .ok()
        .map(|h| h.trim().chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-')).take(64).collect::<String>())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "host".to_string());
    let id = crate::clock::uuid_v7()?.to_string();
    Holder::new(&host, &id).map_err(|e| code(&e))
}

fn now_ms() -> Result<i64> {
    let since = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(|_| anyhow!("the clock is before 1970"))?;
    i64::try_from(since.as_millis()).map_err(|_| anyhow!("the clock is out of range"))
}

fn ms(d: Duration) -> i64 {
    i64::try_from(d.as_millis()).unwrap_or(i64::MAX)
}

/// Another holder has the lease; a caller that may skip a round tells this apart from failures.
#[derive(Debug)]
pub struct LeaseBusy {
    pub name: String,
    pub scope: String,
}

impl std::fmt::Display for LeaseBusy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "another process holds the {} lease of {}", self.name, self.scope)
    }
}

impl std::error::Error for LeaseBusy {}

fn timed_out() -> StoreError {
    StoreError::new(StoreCode::Unavailable, "the store did not answer in time")
}

/// When a lease sent at `sent` (this host's `now` then) stops counting: after [`LEASE_TTL`], or
/// sooner if the store granted less.
fn lease_end(sent: Instant, now: i64, lease: &Lease) -> Instant {
    let granted = Duration::from_millis(u64::try_from(lease.expires_ms.saturating_sub(now)).unwrap_or(0));
    sent.checked_add(granted.min(LEASE_TTL)).unwrap_or(sent)
}

/// A lease renewed in the background, and released when dropped; `lost` turns true once another
/// holder has it, or once it would run out before the next renewal could land.
pub struct HeldLease<S: LeaseStore + Clone + 'static> {
    store: S,
    scope: Scope,
    lease: Arc<Mutex<Lease>>,
    lost: watch::Receiver<bool>,
    task: Option<JoinHandle<()>>,
    released: bool,
}

impl<S: LeaseStore + Clone + 'static> HeldLease<S> {
    /// Takes the lease, waiting up to `wait` while another holder has it, then renews it every
    /// `renew` (at most a third of [`LEASE_TTL`]) until it is released.
    pub async fn take(store: S, scope: Scope, name: &str, holder: Holder, wait: Duration, renew: Duration) -> Result<Self> {
        ensure!(!renew.is_zero() && renew <= MAX_RENEW, "a lease is renewed every 1 ms to {MAX_RENEW:?}");
        let name = LeaseName::new(name).map_err(|e| code(&e))?;
        let until = Instant::now().checked_add(wait).ok_or_else(|| anyhow!("lease wait out of range"))?;
        let (lease, deadline) = loop {
            let (sent, now) = (Instant::now(), now_ms()?);
            let tried = tokio::time::timeout(CALL_TIMEOUT, store.acquire(&scope, &name, &holder, now, ms(LEASE_TTL)))
                .await
                .unwrap_or_else(|_| Err(timed_out()));
            match tried {
                Ok(lease) => {
                    let end = lease_end(sent, now, &lease);
                    break (lease, end);
                }
                Err(e) if e.code() == StoreCode::LeaseHeld && Instant::now() < until => {
                    tokio::time::sleep(RETRY_PAUSE.min(wait)).await;
                }
                Err(e) if e.code() == StoreCode::LeaseHeld => {
                    return Err(LeaseBusy { name: name.to_string(), scope: scope.to_string() }.into());
                }
                Err(e) => bail!("the {name} lease of {scope}: {}", e.code()),
            }
        };
        let shared = Arc::new(Mutex::new(lease));
        let (lost_tx, lost) = watch::channel(false);
        let renewal = renew_loop(store.clone(), scope.clone(), Arc::clone(&shared), lost_tx, renew, deadline);
        let Some(task) = crate::supervise::try_spawn("lease renewal", renewal) else {
            let current = shared.lock().unwrap_or_else(PoisonError::into_inner).clone();
            let _ = tokio::time::timeout(RELEASE_LIMIT, store.release(&scope, &current)).await;
            bail!("nothing could renew the {name} lease of {scope}");
        };
        Ok(Self { store, scope, lease: shared, lost, task: Some(task), released: false })
    }

    /// The lease as last renewed, to fence writes with.
    pub fn current(&self) -> Lease {
        self.lease.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Turns true once another holder has the lease, or the store stayed out of reach until it
    /// was about to run out.
    pub fn lost(&self) -> watch::Receiver<bool> {
        self.lost.clone()
    }

    /// Stops renewing and lets another holder take it at once.
    pub async fn release(mut self) -> Result<()> {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        self.released = true;
        let lease = self.current();
        tokio::time::timeout(RELEASE_LIMIT, self.store.release(&self.scope, &lease))
            .await
            .unwrap_or_else(|_| Err(timed_out()))
            .map_err(|e| code(&e))
    }
}

impl<S: LeaseStore + Clone + 'static> std::fmt::Debug for HeldLease<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lease = self.lease.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("HeldLease")
            .field("scope", &self.scope)
            .field("name", &lease.name)
            .field("generation", &lease.generation)
            .finish_non_exhaustive()
    }
}

impl<S: LeaseStore + Clone + 'static> Drop for HeldLease<S> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
        if self.released {
            return;
        }
        let (store, scope, lease) = (self.store.clone(), self.scope.clone(), self.current());
        let _ = crate::supervise::try_spawn("lease release", async move {
            let _ = tokio::time::timeout(RELEASE_LIMIT, store.release(&scope, &lease)).await;
        });
    }
}

/// Renews on this host's monotonic clock: the lease counts until `deadline` ([`lease_end`] of the
/// last renewal), whatever the store's clock says.
async fn renew_loop<S: LeaseStore>(
    store: S,
    scope: Scope,
    shared: Arc<Mutex<Lease>>,
    lost: watch::Sender<bool>,
    every: Duration,
    mut deadline: Instant,
) {
    loop {
        tokio::time::sleep(every).await;
        let lease = shared.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let Ok(now) = now_ms() else {
            warn!(lease = %lease.name, %scope, "the clock cannot be read, so the lease counts as lost");
            let _ = lost.send(true);
            return;
        };
        let sent = Instant::now();
        let renewed = tokio::time::timeout(CALL_TIMEOUT, store.renew(&scope, &lease, now, ms(LEASE_TTL)))
            .await
            .unwrap_or_else(|_| Err(timed_out()));
        match renewed {
            Ok(renewed) => {
                deadline = lease_end(sent, now, &renewed);
                *shared.lock().unwrap_or_else(PoisonError::into_inner) = renewed;
            }
            Err(e) if e.code() == StoreCode::LeaseLost => {
                warn!(lease = %lease.name, %scope, "another holder took the lease");
                let _ = lost.send(true);
                return;
            }
            Err(e) if Instant::now().checked_add(every).and_then(|t| t.checked_add(CALL_TIMEOUT)).is_none_or(|t| t >= deadline) => {
                warn!(lease = %lease.name, %scope, code = %e.code(), "lease renewal failed and the lease runs out before the next try");
                let _ = lost.send(true);
                return;
            }
            Err(e) => warn!(lease = %lease.name, %scope, code = %e.code(), "lease renewal failed; trying again"),
        }
    }
}

/// The store the agent uses: its own folders, or its signer's service.
#[derive(Clone)]
pub enum AgentStore {
    Disk(disk::LegacyDisk),
    Signer(SignerStore),
}

impl StateStore for AgentStore {
    async fn get(&self, scope: &Scope, key: &StateKey) -> agent_store::Result<Option<Item>> {
        match self {
            Self::Disk(s) => s.get(scope, key).await,
            Self::Signer(s) => s.get(scope, key).await,
        }
    }

    async fn put(&self, scope: &Scope, lease: &Lease, key: &StateKey, value: &[u8], expect: &Expect) -> agent_store::Result<Version> {
        match self {
            Self::Disk(s) => s.put(scope, lease, key, value, expect).await,
            Self::Signer(s) => s.put(scope, lease, key, value, expect).await,
        }
    }

    async fn delete(&self, scope: &Scope, lease: &Lease, key: &StateKey, expect: &Expect) -> agent_store::Result<()> {
        match self {
            Self::Disk(s) => s.delete(scope, lease, key, expect).await,
            Self::Signer(s) => s.delete(scope, lease, key, expect).await,
        }
    }

    async fn list(&self, scope: &Scope, prefix: &str) -> agent_store::Result<Vec<StateKey>> {
        match self {
            Self::Disk(s) => s.list(scope, prefix).await,
            Self::Signer(s) => s.list(scope, prefix).await,
        }
    }
}

impl LeaseStore for AgentStore {
    async fn acquire(&self, scope: &Scope, name: &LeaseName, holder: &Holder, now_ms: i64, ttl_ms: i64) -> agent_store::Result<Lease> {
        match self {
            Self::Disk(s) => s.acquire(scope, name, holder, now_ms, ttl_ms).await,
            Self::Signer(s) => s.acquire(scope, name, holder, now_ms, ttl_ms).await,
        }
    }

    async fn renew(&self, scope: &Scope, lease: &Lease, now_ms: i64, ttl_ms: i64) -> agent_store::Result<Lease> {
        match self {
            Self::Disk(s) => s.renew(scope, lease, now_ms, ttl_ms).await,
            Self::Signer(s) => s.renew(scope, lease, now_ms, ttl_ms).await,
        }
    }

    async fn release(&self, scope: &Scope, lease: &Lease) -> agent_store::Result<()> {
        match self {
            Self::Disk(s) => s.release(scope, lease).await,
            Self::Signer(s) => s.release(scope, lease).await,
        }
    }
}

#[cfg(test)]
mod tests;
