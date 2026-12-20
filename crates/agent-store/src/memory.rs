//! A store in memory: for tests, and the yardstick the conformance suite holds every backend to.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use crate::error::{Result, StoreCode, StoreError};
use crate::names::{Holder, LeaseName, Scope, StateKey, Version, check_prefix};
use crate::store::{
    AgentConfig, ConfigSource, Expect, Item, Lease, LeaseStore, LogEvent, LogSink, StateStore, check_batch, check_config,
    check_ttl, check_value, expected,
};
use crate::MAX_LIST;

#[derive(Clone, Default)]
pub struct MemoryStore {
    inner: Arc<Mutex<Inner>>,
}

#[derive(Default)]
struct Inner {
    items: BTreeMap<(Scope, StateKey), Item>,
    leases: BTreeMap<(Scope, LeaseName), Lease>,
    configs: BTreeMap<Scope, AgentConfig>,
    logs: BTreeMap<Scope, Vec<LogEvent>>,
    counter: u64,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> Result<MutexGuard<'_, Inner>> {
        self.inner.lock().map_err(|_| StoreError::new(StoreCode::Internal, "memory store poisoned"))
    }

    /// What an admin would write for the scope.
    pub fn set_config(&self, scope: &Scope, config: AgentConfig) -> Result<()> {
        check_config(&config)?;
        self.lock()?.configs.insert(scope.clone(), config);
        Ok(())
    }

    /// Every log event the scope appended, in order.
    pub fn logs(&self, scope: &Scope) -> Result<Vec<LogEvent>> {
        Ok(self.lock()?.logs.get(scope).cloned().unwrap_or_default())
    }
}

fn fence(inner: &Inner, scope: &Scope, lease: &Lease) -> Result<()> {
    match inner.leases.get(&(scope.clone(), lease.name.clone())) {
        Some(held) if held.generation == lease.generation && held.holder == lease.holder => Ok(()),
        _ => Err(StoreError::new(StoreCode::LeaseLost, "write without the current lease")),
    }
}

fn conflict() -> StoreError {
    StoreError::new(StoreCode::Conflict, "item not as expected")
}

impl StateStore for MemoryStore {
    async fn get(&self, scope: &Scope, key: &StateKey) -> Result<Option<Item>> {
        Ok(self.lock()?.items.get(&(scope.clone(), key.clone())).cloned())
    }

    async fn put(&self, scope: &Scope, lease: &Lease, key: &StateKey, value: &[u8], expect: &Expect) -> Result<Version> {
        check_value(value)?;
        let mut inner = self.lock()?;
        fence(&inner, scope, lease)?;
        let id = (scope.clone(), key.clone());
        if !expected(inner.items.get(&id).map(|i| &i.version), expect) {
            return Err(conflict());
        }
        inner.counter = inner.counter.checked_add(1).ok_or_else(|| StoreError::new(StoreCode::Internal, "counter"))?;
        let version = Version::new(&format!("m{}", inner.counter))?;
        inner.items.insert(id, Item { value: value.to_vec(), version: version.clone() });
        Ok(version)
    }

    async fn delete(&self, scope: &Scope, lease: &Lease, key: &StateKey, expect: &Expect) -> Result<()> {
        let mut inner = self.lock()?;
        fence(&inner, scope, lease)?;
        let id = (scope.clone(), key.clone());
        if !expected(inner.items.get(&id).map(|i| &i.version), expect) {
            return Err(conflict());
        }
        inner.items.remove(&id);
        Ok(())
    }

    async fn list(&self, scope: &Scope, prefix: &str) -> Result<Vec<StateKey>> {
        check_prefix(prefix)?;
        let inner = self.lock()?;
        let keys: Vec<StateKey> =
            inner.items.keys().filter(|(s, k)| s == scope && k.has_prefix(prefix)).map(|(_, k)| k.clone()).collect();
        if keys.len() > MAX_LIST {
            return Err(StoreError::too_large("list"));
        }
        Ok(keys)
    }
}

impl LeaseStore for MemoryStore {
    async fn acquire(&self, scope: &Scope, name: &LeaseName, holder: &Holder, now_ms: i64, ttl_ms: i64) -> Result<Lease> {
        let expires_ms = check_ttl(now_ms, ttl_ms)?;
        let mut inner = self.lock()?;
        let id = (scope.clone(), name.clone());
        let generation = match inner.leases.get(&id) {
            None => 1,
            Some(held) if held.holder == *holder => held.generation,
            Some(held) if held.expires_ms > now_ms => {
                return Err(StoreError::new(StoreCode::LeaseHeld, "another holder's lease runs"));
            }
            Some(held) => held.generation.checked_add(1).ok_or_else(|| StoreError::new(StoreCode::Internal, "generation"))?,
        };
        let lease = Lease { name: name.clone(), holder: holder.clone(), generation, expires_ms };
        inner.leases.insert(id, lease.clone());
        Ok(lease)
    }

    async fn renew(&self, scope: &Scope, lease: &Lease, now_ms: i64, ttl_ms: i64) -> Result<Lease> {
        let expires_ms = check_ttl(now_ms, ttl_ms)?;
        let mut inner = self.lock()?;
        fence(&inner, scope, lease)?;
        let renewed = Lease { expires_ms, ..lease.clone() };
        inner.leases.insert((scope.clone(), lease.name.clone()), renewed.clone());
        Ok(renewed)
    }

    async fn release(&self, scope: &Scope, lease: &Lease) -> Result<()> {
        let mut inner = self.lock()?;
        fence(&inner, scope, lease)?;
        inner.leases.insert((scope.clone(), lease.name.clone()), Lease { expires_ms: 0, ..lease.clone() });
        Ok(())
    }
}

impl ConfigSource for MemoryStore {
    async fn config(&self, scope: &Scope) -> Result<AgentConfig> {
        self.lock()?
            .configs
            .get(scope)
            .cloned()
            .ok_or_else(|| StoreError::new(StoreCode::NotFound, "no config for the scope"))
    }
}

impl LogSink for MemoryStore {
    async fn append(&self, scope: &Scope, events: &[LogEvent]) -> Result<()> {
        check_batch(events)?;
        self.lock()?.logs.entry(scope.clone()).or_default().extend_from_slice(events);
        Ok(())
    }
}
