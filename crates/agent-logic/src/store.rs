//! The agent's config, state and logs on its signer service: which store it uses, the config an
//! agent starts with when its token is all it has, and the leases in place of the lock files.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use agent_store::client::SignerStore;
use agent_store::{
    Expect, Holder, Item, Lease, LeaseName, LeaseStore, Scope, StateKey, StateStore, StoreCode, StoreError, Version,
};
use anyhow::{Result, anyhow, bail, ensure};
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tracing::warn;
use zeroize::Zeroizing;

use crate::signer::remote_composite::PRIVATE_KEY_ENV_VARS;
use crate::signer::{SIGNER_ENDPOINT_ENV, SIGNER_JWT_ENV, SignerLink, SignerMode, Wire};

pub mod disk;

/// `disk` or `signer`; unset, `signer` when the signer link has a token.
pub const AGENT_STORE_ENV: &str = "AGENT_STORE";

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
}

/// How long a lease runs without renewal.
pub const LEASE_TTL: Duration = Duration::from_secs(60);
/// How often a held lease is renewed.
pub const RENEW_EVERY: Duration = Duration::from_secs(20);
/// How long a start waits for a lease another holder has.
pub const START_WAIT: Duration = Duration::from_secs(90);
/// The pause between tries while another holder has a lease.
const RETRY_PAUSE: Duration = Duration::from_secs(1);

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

/// Variables the store's config may not set: the host gives them, and they choose the signer and
/// the store.
const HOST_KEYS: [&str; 5] = ["SIGNER_MODE", SIGNER_ENDPOINT_ENV, "SIGNER_SOCKET", SIGNER_JWT_ENV, AGENT_STORE_ENV];

/// The config an agent starts with: env pairs, applied as an env file is, and its agent.toml.
pub struct StartConfig {
    pub env: Vec<(String, Zeroizing<String>)>,
    pub agent_toml: Option<Zeroizing<String>>,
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
        env: config.env.into_iter().map(|(name, value)| (name, Zeroizing::new(value))).collect(),
        agent_toml: config.agent_toml.map(Zeroizing::new),
        version: config.version.as_str().to_string(),
    })
}

/// This process as a lease holder: the host's name and an id of its own, so a restart, or a
/// second process on the same host, is a new holder.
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

/// A lease kept alive in the background until it is released; `lost` turns true once another
/// holder has it, or once it would run out before the next renewal could reach the store. After
/// that no write fenced with it is sure to succeed.
pub struct HeldLease<S> {
    store: S,
    scope: Scope,
    lease: Arc<Mutex<Lease>>,
    lost: watch::Receiver<bool>,
    task: Option<JoinHandle<()>>,
}

impl<S: LeaseStore + Clone + 'static> HeldLease<S> {
    /// Takes the lease, waiting up to `wait` while another holder has it, then renews it every
    /// `renew` until it is released.
    pub async fn take(store: S, scope: Scope, name: &str, holder: Holder, wait: Duration, renew: Duration) -> Result<Self> {
        let name = LeaseName::new(name).map_err(|e| code(&e))?;
        let deadline = tokio::time::Instant::now().checked_add(wait).ok_or_else(|| anyhow!("lease wait out of range"))?;
        let lease = loop {
            match store.acquire(&scope, &name, &holder, now_ms()?, ms(LEASE_TTL)).await {
                Ok(lease) => break lease,
                Err(e) if e.code() == StoreCode::LeaseHeld && tokio::time::Instant::now() < deadline => {
                    tokio::time::sleep(RETRY_PAUSE.min(wait)).await;
                }
                Err(e) if e.code() == StoreCode::LeaseHeld => bail!("another process holds the {name} lease of {scope}"),
                Err(e) => bail!("the {name} lease of {scope}: {}", e.code()),
            }
        };
        let shared = Arc::new(Mutex::new(lease));
        let (lost_tx, lost) = watch::channel(false);
        let task = crate::supervise::try_spawn("lease renewal", renew_loop(store.clone(), scope.clone(), Arc::clone(&shared), lost_tx, renew));
        Ok(Self { store, scope, lease: shared, lost, task })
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
        let lease = self.current();
        self.store.release(&self.scope, &lease).await.map_err(|e| code(&e))
    }
}

impl<S> std::fmt::Debug for HeldLease<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let lease = self.lease.lock().unwrap_or_else(PoisonError::into_inner);
        f.debug_struct("HeldLease")
            .field("scope", &self.scope)
            .field("name", &lease.name)
            .field("generation", &lease.generation)
            .finish_non_exhaustive()
    }
}

impl<S> Drop for HeldLease<S> {
    fn drop(&mut self) {
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

async fn renew_loop<S: LeaseStore>(store: S, scope: Scope, shared: Arc<Mutex<Lease>>, lost: watch::Sender<bool>, every: Duration) {
    loop {
        tokio::time::sleep(every).await;
        let lease = shared.lock().unwrap_or_else(PoisonError::into_inner).clone();
        let Ok(now) = now_ms() else { continue };
        match store.renew(&scope, &lease, now, ms(LEASE_TTL)).await {
            Ok(renewed) => *shared.lock().unwrap_or_else(PoisonError::into_inner) = renewed,
            Err(e) if e.code() == StoreCode::LeaseLost => {
                warn!(lease = %lease.name, %scope, "another holder took the lease");
                let _ = lost.send(true);
                return;
            }
            Err(e) if now.saturating_add(ms(every)) >= lease.expires_ms => {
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
