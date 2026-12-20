//! Today's folders as a store: each key is the file it always was, and each lease the lock file
//! taken today, so disk mode keeps its paths and its locks. Other keys and leases live under the
//! agent folder's `store/<network>/<party>/`.

use std::collections::HashMap;
use std::fs::{self, File, TryLockError};
use std::io::Read as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use agent_store::{
    Expect, Holder, Item, Lease, LeaseName, LeaseStore, MAX_LIST, MAX_VALUE, Result, Scope, StateKey, StateStore, StoreCode,
    StoreError, Version, check_prefix, check_ttl, check_value, expected,
};
use sha2::{Digest as _, Sha256};

use super::lease;

/// Where today's files are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Layout {
    /// agent-state.json, its sessions and net-positions.json: the working folder.
    pub work: PathBuf,
    /// agent.lock, traffic-topup-payment.json and ceremonies/: the agent folder.
    pub agent: PathBuf,
    /// The control/ folder itself.
    pub control: PathBuf,
    /// op-cert.json, where today's search finds or puts it.
    pub op_cert: PathBuf,
    /// The USDCx logs' base: the agent folder's usdcx/, or `--state-dir`.
    pub usdcx: PathBuf,
}

/// The agent's own folders, through the store's traits.
#[derive(Clone)]
pub struct LegacyDisk {
    inner: Arc<Inner>,
}

struct Inner {
    layout: Layout,
    held: Mutex<HashMap<(Scope, LeaseName), Held>>,
}

/// A lock file this process holds: the lock goes with the file.
struct Held {
    lease: Lease,
    _file: File,
}

/// Generations only grow within the process; another process cannot hold the lock meanwhile.
static GENERATION: AtomicU64 = AtomicU64::new(0);
/// How many folder entries a list may visit.
const MAX_WALK: usize = 4 * MAX_LIST;

fn io(what: &'static str) -> impl Fn(std::io::Error) -> StoreError {
    move |e| StoreError::new(StoreCode::Unavailable, format!("{what}: {e}"))
}

fn malformed(what: &str) -> StoreError {
    StoreError::new(StoreCode::Malformed, what.to_string())
}

/// A party id as a folder name, as the USDCx logs name it: other than `[A-Za-z0-9._-]` is `_`.
pub fn file_component(party: &str) -> String {
    party.chars().map(|c| if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') { c } else { '_' }).collect()
}

/// The key of a session's public record: its id, which is base64url, in hex.
pub fn session_key(session_id: &str) -> Result<StateKey> {
    StateKey::new(&format!("sessions/{}.json", hex::encode(session_id.as_bytes())))
}

fn version_of(bytes: &[u8]) -> Result<Version> {
    Version::new(&format!("s-{}", hex::encode(Sha256::digest(bytes))))
}

impl LegacyDisk {
    pub fn new(layout: Layout) -> Self {
        Self { inner: Arc::new(Inner { layout, held: Mutex::new(HashMap::new()) }) }
    }

    pub fn layout(&self) -> &Layout {
        &self.inner.layout
    }

    async fn run<T: Send + 'static>(&self, f: impl FnOnce(&Inner) -> Result<T> + Send + 'static) -> Result<T> {
        let inner = Arc::clone(&self.inner);
        let handle = tokio::runtime::Handle::try_current()
            .map_err(|_| StoreError::new(StoreCode::Internal, "no runtime for the store"))?;
        handle.spawn_blocking(move || f(&inner)).await.map_err(|_| StoreError::new(StoreCode::Internal, "store task"))?
    }
}

impl Inner {
    fn own(&self, scope: &Scope) -> PathBuf {
        self.layout.agent.join("store").join(scope.network()).join(file_component(scope.party()))
    }

    fn usdcx(&self, scope: &Scope) -> PathBuf {
        self.layout.usdcx.join(scope.network()).join(file_component(scope.party()))
    }

    fn sessions(&self) -> PathBuf {
        self.layout.work.join("agent-state.json.sessions")
    }

    /// The file a key is, today.
    fn path(&self, scope: &Scope, key: &StateKey) -> Result<PathBuf> {
        let k = key.as_str();
        if let Some(rest) = k.strip_prefix("control/") {
            return Ok(self.layout.control.join(rest));
        }
        if let Some(rest) = k.strip_prefix("sessions/") {
            let id = rest.strip_suffix(".json").and_then(|h| hex::decode(h).ok()).and_then(|b| String::from_utf8(b).ok());
            let id = id
                .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'))
                .ok_or_else(|| malformed("a session key"))?;
            return Ok(self.sessions().join(format!("{id}.json")));
        }
        if let Some(rest) = k.strip_prefix("ceremonies/") {
            return Ok(self.layout.agent.join("ceremonies").join(rest));
        }
        if let Some(rest) = k.strip_prefix("usdcx/") {
            return Ok(self.usdcx(scope).join(rest));
        }
        Ok(match k {
            "agent-state.json" | "net-positions.json" => self.layout.work.join(k),
            "traffic-topup-payment.json" => self.layout.agent.join(k),
            "op-cert.json" => self.layout.op_cert.clone(),
            _ => self.own(scope).join(k),
        })
    }

    /// The lock file a lease is, today.
    fn lock_path(&self, scope: &Scope, name: &LeaseName) -> PathBuf {
        match name.as_str() {
            lease::AGENT => self.layout.agent.join("agent.lock"),
            lease::CONTROL => self.layout.control.join("control.lock"),
            lease::COUNTERS => self.layout.control.join("counters.lock"),
            lease::USDCX_BURNS => self.usdcx(scope).join("burns.json.lock"),
            lease::USDCX_DEPOSITS => self.usdcx(scope).join("deposits.json.lock"),
            other => self.own(scope).join("locks").join(format!("{other}.lock")),
        }
    }

    fn make_dir(path: &Path) -> Result<()> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(path).map_err(io("store folder"))
    }

    fn held(&self) -> std::sync::MutexGuard<'_, HashMap<(Scope, LeaseName), Held>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn fence(&self, scope: &Scope, lease: &Lease) -> Result<()> {
        match self.held().get(&(scope.clone(), lease.name.clone())) {
            Some(h) if h.lease.generation == lease.generation && h.lease.holder == lease.holder => Ok(()),
            _ => Err(StoreError::new(StoreCode::LeaseLost, "write without the current lease")),
        }
    }

    fn read(path: &Path) -> Result<Option<Vec<u8>>> {
        let file = match File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io("read")(e)),
        };
        let mut bytes = Vec::new();
        let cap = u64::try_from(MAX_VALUE).unwrap_or(u64::MAX).saturating_add(1);
        file.take(cap).read_to_end(&mut bytes).map_err(io("read"))?;
        if bytes.len() > MAX_VALUE {
            return Err(StoreError::new(StoreCode::TooLarge, "stored file"));
        }
        Ok(Some(bytes))
    }

    fn get(&self, scope: &Scope, key: &StateKey) -> Result<Option<Item>> {
        let path = self.path(scope, key)?;
        Self::read(&path)?.map(|value| version_of(&value).map(|version| Item { value, version })).transpose()
    }

    fn check(&self, scope: &Scope, lease: &Lease, key: &StateKey, expect: &Expect) -> Result<PathBuf> {
        self.fence(scope, lease)?;
        let path = self.path(scope, key)?;
        let current = Self::read(&path)?.map(|v| version_of(&v)).transpose()?;
        if expected(current.as_ref(), expect) {
            Ok(path)
        } else {
            Err(StoreError::new(StoreCode::Conflict, "item not as expected"))
        }
    }

    fn put(&self, scope: &Scope, lease: &Lease, key: &StateKey, value: &[u8], expect: &Expect) -> Result<Version> {
        let path = self.check(scope, lease, key, expect)?;
        if let Some(parent) = path.parent() {
            Self::make_dir(parent)?;
        }
        crate::control_store::write_atomic_private(&path, value)
            .map_err(|e| StoreError::new(StoreCode::Unavailable, format!("write: {e:#}")))?;
        version_of(value)
    }

    fn delete(&self, scope: &Scope, lease: &Lease, key: &StateKey, expect: &Expect) -> Result<()> {
        let path = self.check(scope, lease, key, expect)?;
        match fs::remove_file(&path) {
            Ok(()) => path.parent().map_or(Ok(()), |p| File::open(p).and_then(|d| d.sync_all()).map_err(io("sync folder"))),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io("remove")(e)),
        }
    }

    /// The folder a prefix lists, and how its files map back to keys.
    fn list(&self, scope: &Scope, prefix: &str) -> Result<Vec<StateKey>> {
        let (base, root, sessions) = if prefix.starts_with("control/") {
            (self.layout.control.clone(), "control/".to_string(), false)
        } else if prefix.starts_with("sessions/") {
            (self.sessions(), "sessions/".to_string(), true)
        } else if prefix.starts_with("ceremonies/") {
            (self.layout.agent.join("ceremonies"), "ceremonies/".to_string(), false)
        } else if prefix.starts_with("usdcx/") {
            (self.usdcx(scope), "usdcx/".to_string(), false)
        } else {
            (self.own(scope), String::new(), false)
        };
        let mut keys = Vec::new();
        let mut stack = vec![(base, String::new())];
        let mut visited = 0usize;
        while let Some((dir, rel)) = stack.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io("list")(e)),
            };
            for entry in entries {
                visited = visited.saturating_add(1);
                if visited > MAX_WALK {
                    return Err(StoreError::new(StoreCode::TooLarge, "list"));
                }
                let entry = entry.map_err(io("list"))?;
                let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
                if name.starts_with('.') || name.ends_with(".lock") {
                    continue;
                }
                let kind = entry.file_type().map_err(io("list"))?;
                let rel_name = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
                if kind.is_dir() {
                    if !sessions && !(root.is_empty() && rel.is_empty() && name == "locks") {
                        stack.push((entry.path(), rel_name));
                    }
                    continue;
                }
                let key = if sessions {
                    name.strip_suffix(".json").and_then(|id| session_key(id).ok())
                } else {
                    StateKey::new(&format!("{root}{rel_name}")).ok()
                };
                if let Some(key) = key.filter(|k| k.has_prefix(prefix)) {
                    keys.push(key);
                }
            }
        }
        if keys.len() > MAX_LIST {
            return Err(StoreError::new(StoreCode::TooLarge, "list"));
        }
        keys.sort();
        Ok(keys)
    }

    fn acquire(&self, scope: &Scope, name: &LeaseName, holder: &Holder, expires_ms: i64) -> Result<Lease> {
        let mut held = self.held();
        let id = (scope.clone(), name.clone());
        if let Some(h) = held.get_mut(&id) {
            if h.lease.holder == *holder {
                h.lease.expires_ms = expires_ms;
                return Ok(h.lease.clone());
            }
            return Err(StoreError::new(StoreCode::LeaseHeld, "another holder in this process has it"));
        }
        let path = self.lock_path(scope, name);
        if let Some(parent) = path.parent() {
            Self::make_dir(parent)?;
        }
        let file = fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(&path)
            .map_err(io("lock file"))?;
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(StoreError::new(StoreCode::LeaseHeld, "another process holds the lock")),
            Err(TryLockError::Error(e)) => return Err(io("lock")(e)),
        }
        let generation = GENERATION.fetch_add(1, Ordering::Relaxed).saturating_add(1);
        let lease = Lease { name: name.clone(), holder: holder.clone(), generation, expires_ms };
        held.insert(id, Held { lease: lease.clone(), _file: file });
        Ok(lease)
    }

    fn renew(&self, scope: &Scope, lease: &Lease, expires_ms: i64) -> Result<Lease> {
        let mut held = self.held();
        match held.get_mut(&(scope.clone(), lease.name.clone())) {
            Some(h) if h.lease.generation == lease.generation && h.lease.holder == lease.holder => {
                h.lease.expires_ms = expires_ms;
                Ok(h.lease.clone())
            }
            _ => Err(StoreError::new(StoreCode::LeaseLost, "not this holder's lease")),
        }
    }

    fn release(&self, scope: &Scope, lease: &Lease) -> Result<()> {
        let mut held = self.held();
        let id = (scope.clone(), lease.name.clone());
        match held.get(&id) {
            Some(h) if h.lease.generation == lease.generation && h.lease.holder == lease.holder => {
                held.remove(&id);
                Ok(())
            }
            _ => Err(StoreError::new(StoreCode::LeaseLost, "not this holder's lease")),
        }
    }
}

impl StateStore for LegacyDisk {
    async fn get(&self, scope: &Scope, key: &StateKey) -> Result<Option<Item>> {
        let (scope, key) = (scope.clone(), key.clone());
        self.run(move |s| s.get(&scope, &key)).await
    }

    async fn put(&self, scope: &Scope, lease: &Lease, key: &StateKey, value: &[u8], expect: &Expect) -> Result<Version> {
        check_value(value)?;
        let (scope, lease, key, value, expect) = (scope.clone(), lease.clone(), key.clone(), value.to_vec(), expect.clone());
        self.run(move |s| s.put(&scope, &lease, &key, &value, &expect)).await
    }

    async fn delete(&self, scope: &Scope, lease: &Lease, key: &StateKey, expect: &Expect) -> Result<()> {
        let (scope, lease, key, expect) = (scope.clone(), lease.clone(), key.clone(), expect.clone());
        self.run(move |s| s.delete(&scope, &lease, &key, &expect)).await
    }

    async fn list(&self, scope: &Scope, prefix: &str) -> Result<Vec<StateKey>> {
        check_prefix(prefix)?;
        let (scope, prefix) = (scope.clone(), prefix.to_string());
        self.run(move |s| s.list(&scope, &prefix)).await
    }
}

/// A lock file has no expiry: the times are only carried in the lease.
impl LeaseStore for LegacyDisk {
    async fn acquire(&self, scope: &Scope, name: &LeaseName, holder: &Holder, now_ms: i64, ttl_ms: i64) -> Result<Lease> {
        let expires_ms = check_ttl(now_ms, ttl_ms)?;
        let (scope, name, holder) = (scope.clone(), name.clone(), holder.clone());
        self.run(move |s| s.acquire(&scope, &name, &holder, expires_ms)).await
    }

    async fn renew(&self, scope: &Scope, lease: &Lease, now_ms: i64, ttl_ms: i64) -> Result<Lease> {
        let expires_ms = check_ttl(now_ms, ttl_ms)?;
        let (scope, lease) = (scope.clone(), lease.clone());
        self.run(move |s| s.renew(&scope, &lease, expires_ms)).await
    }

    async fn release(&self, scope: &Scope, lease: &Lease) -> Result<()> {
        let (scope, lease) = (scope.clone(), lease.clone());
        self.run(move |s| s.release(&scope, &lease)).await
    }
}
