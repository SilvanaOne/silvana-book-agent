//! A store in a folder, for a signer that serves agents from its own disk: values, leases timed
//! by the caller's clock, an admin-written config and dated log files. One process owns it.

use std::collections::HashMap;
use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use sha2::{Digest as _, Sha256};

use crate::error::{Result, StoreCode, StoreError};
use crate::names::{Holder, LeaseName, Scope, StateKey, Version, check_prefix};
use crate::store::{
    AgentConfig, ConfigSource, Expect, Item, Lease, LeaseStore, Level, LogEvent, LogSink, RELEASED, StateStore, check_batch,
    check_config, check_ttl, check_value, expected, fences,
};
use crate::{MAX_CONFIG, MAX_LIST, MAX_VALUE};

const STATE: &str = "state";
const LEASES: &str = "leases";
const CONFIG: &str = "config";
const LOGS: &str = "logs";
const TMP: &str = "tmp";
/// The file whose lock makes one handle the folder's only owner.
const OWNER_LOCK: &str = ".lock";
/// Ends every value file, so a key's file never clashes with the folder of keys under it.
const VALUE_SUFFIX: &str = "~";
/// How many folder entries a list may visit before it gives up.
const MAX_WALK: usize = 4 * MAX_LIST;
/// How long one call's disk work may take.
const TASK_LIMIT: Duration = Duration::from_secs(5);
/// The longest party id a folder can name: its hex must fit one file name.
const MAX_FOLDER_PARTY: usize = 127;

/// What one party may keep in the store.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Quotas {
    /// Values; at most as many as one list returns.
    pub keys: usize,
    /// Bytes of values.
    pub bytes: u64,
    /// Lease names.
    pub leases: usize,
    /// Log bytes in one day of the store's clock.
    pub log_day: u64,
}

impl Default for Quotas {
    fn default() -> Self {
        Self { keys: MAX_LIST, bytes: 256 * 1024 * 1024, leases: 64, log_day: 64 * 1024 * 1024 }
    }
}

/// `<root>/{state,leases,config,logs}/<network>/<party>/…`, with `<root>/tmp` for writes in flight.
#[derive(Clone)]
pub struct DirStore {
    inner: Arc<Inner>,
}

struct Inner {
    root: PathBuf,
    quotas: Quotas,
    /// Held for every change; it keeps each party's values as counted on first use.
    lock: Mutex<HashMap<PathBuf, Usage>>,
    next: AtomicU64,
    _owner: fs::File,
}

/// A party's values and their bytes.
#[derive(Clone, Copy, Debug, Default)]
struct Usage {
    keys: usize,
    bytes: u64,
}

impl Usage {
    /// After a value of `old` bytes is replaced by one of `new`; a change that grows a party past
    /// its quota is `TooLarge`.
    fn replaced(self, old: Option<u64>, new: Option<u64>, quotas: &Quotas) -> Result<Usage> {
        let keys = self.keys.saturating_sub(usize::from(old.is_some())).saturating_add(usize::from(new.is_some()));
        let bytes = self.bytes.saturating_sub(old.unwrap_or(0)).saturating_add(new.unwrap_or(0));
        if (keys > quotas.keys && keys > self.keys) || (bytes > quotas.bytes && bytes > self.bytes) {
            return Err(StoreError::too_large("the party's values are at their quota"));
        }
        Ok(Usage { keys, bytes })
    }
}

fn len64(n: usize) -> u64 {
    u64::try_from(n).unwrap_or(u64::MAX)
}

fn now_ms() -> i64 {
    let ms = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    i64::try_from(ms).unwrap_or(i64::MAX)
}

/// A party's folder name: the hex of its id, which a case-insensitive disk keeps apart.
pub fn party_folder(party: &str) -> Result<String> {
    if party.len() > MAX_FOLDER_PARTY {
        return Err(StoreError::malformed("party id too long for a folder"));
    }
    Ok(hex::encode(party.as_bytes()))
}

fn io(what: &'static str) -> impl Fn(std::io::Error) -> StoreError {
    move |e| StoreError::new(StoreCode::Unavailable, format!("{what}: {e}"))
}

fn version_of(parts: &[&[u8]]) -> Result<Version> {
    let mut h = Sha256::new();
    for part in parts {
        h.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_be_bytes());
        h.update(part);
    }
    Version::new(&format!("s-{}", hex::encode(h.finalize())))
}

fn lost() -> StoreError {
    StoreError::new(StoreCode::LeaseLost, "write without the current lease")
}

fn conflict() -> StoreError {
    StoreError::new(StoreCode::Conflict, "item not as expected")
}

impl DirStore {
    /// The store in `root`, which must be a folder; what it needs inside is made 0700. A second
    /// handle on the same folder, from this process or another, is refused while this one lives.
    pub fn open(root: PathBuf) -> Result<Self> {
        Self::open_with(root, Quotas::default())
    }

    /// [`DirStore::open`], each party held to `quotas`.
    pub fn open_with(root: PathBuf, quotas: Quotas) -> Result<Self> {
        let meta = fs::metadata(&root).map_err(io("store folder"))?;
        if !meta.is_dir() {
            return Err(StoreError::malformed("the store folder is not a folder"));
        }
        let owner = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(root.join(OWNER_LOCK))
            .map_err(io("store lock"))?;
        match owner.try_lock() {
            Ok(()) => {}
            Err(fs::TryLockError::WouldBlock) => return Err(StoreError::new(StoreCode::Unavailable, "the store folder is in use")),
            Err(fs::TryLockError::Error(e)) => return Err(io("store lock")(e)),
        }
        if let Ok(entries) = fs::read_dir(root.join(TMP)) {
            for entry in entries.flatten() {
                let _ = fs::remove_file(entry.path());
            }
        }
        let inner = Inner { root, quotas, lock: Mutex::new(HashMap::new()), next: AtomicU64::new(0), _owner: owner };
        Ok(Self { inner: Arc::new(inner) })
    }

    async fn run<T: Send + 'static>(&self, f: impl FnOnce(&Inner) -> Result<T> + Send + 'static) -> Result<T> {
        let inner = self.inner.clone();
        let handle =
            tokio::runtime::Handle::try_current().map_err(|_| StoreError::new(StoreCode::Internal, "no runtime for the store"))?;
        match tokio::time::timeout(TASK_LIMIT, handle.spawn_blocking(move || f(&inner))).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(StoreError::new(StoreCode::Internal, "store task")),
            Err(_) => Err(StoreError::new(StoreCode::Unavailable, "the disk did not answer in time")),
        }
    }
}

impl Inner {
    fn dir(&self, kind: &str, scope: &Scope) -> Result<PathBuf> {
        Ok(self.root.join(kind).join(scope.network()).join(party_folder(scope.party())?))
    }

    fn guard(&self) -> std::sync::MutexGuard<'_, HashMap<PathBuf, Usage>> {
        self.lock.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The values under the party's folder `dir`, as counted once and kept since.
    fn usage(held: &mut HashMap<PathBuf, Usage>, dir: &Path) -> Result<Usage> {
        if let Some(usage) = held.get(dir) {
            return Ok(*usage);
        }
        let usage = Self::count(dir)?;
        held.insert(dir.to_path_buf(), usage);
        Ok(usage)
    }

    /// The value files under `dir` and their bytes, visiting at most [`MAX_WALK`] entries.
    fn count(dir: &Path) -> Result<Usage> {
        let mut usage = Usage::default();
        let mut stack = vec![dir.to_path_buf()];
        let mut visited = 0usize;
        while let Some(dir) = stack.pop() {
            let entries = match fs::read_dir(&dir) {
                Ok(entries) => entries,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(io("count")(e)),
            };
            for entry in entries {
                visited = visited.saturating_add(1);
                if visited > MAX_WALK {
                    return Err(StoreError::too_large("the party's values are at their quota"));
                }
                let entry = entry.map_err(io("count"))?;
                let kind = entry.file_type().map_err(io("count"))?;
                if kind.is_dir() {
                    stack.push(entry.path());
                } else if kind.is_file() && entry.file_name().to_str().is_some_and(|n| n.ends_with(VALUE_SUFFIX)) {
                    let bytes = entry.metadata().map_err(io("count"))?.len();
                    usage = Usage { keys: usage.keys.saturating_add(1), bytes: usage.bytes.saturating_add(bytes) };
                }
            }
        }
        Ok(usage)
    }

    /// Room for one more lease name in the party's folder.
    fn lease_room(&self, scope: &Scope) -> Result<()> {
        let entries = match fs::read_dir(self.dir(LEASES, scope)?) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(io("leases")(e)),
        };
        if entries.take(self.quotas.leases).count() >= self.quotas.leases {
            return Err(StoreError::too_large("the party's leases are at their quota"));
        }
        Ok(())
    }

    fn make_dir(path: &Path) -> Result<()> {
        fs::DirBuilder::new().recursive(true).mode(0o700).create(path).map_err(io("store folder"))
    }

    /// The file's bytes, none if it is missing; more than `limit` is `TooLarge`.
    fn read(path: &Path, limit: usize) -> Result<Option<Vec<u8>>> {
        let file = match fs::File::open(path) {
            Ok(f) => f,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(io("read")(e)),
        };
        let mut bytes = Vec::new();
        let cap = u64::try_from(limit).unwrap_or(u64::MAX).saturating_add(1);
        file.take(cap).read_to_end(&mut bytes).map_err(io("read"))?;
        if bytes.len() > limit {
            return Err(StoreError::too_large("stored file"));
        }
        Ok(Some(bytes))
    }

    fn sync_dir(path: &Path) -> Result<()> {
        match path.parent() {
            Some(parent) => fs::File::open(parent).and_then(|d| d.sync_all()).map_err(io("sync folder")),
            None => Ok(()),
        }
    }

    /// Written in `tmp/`, synced, then renamed into place.
    fn write(&self, path: &Path, bytes: &[u8]) -> Result<()> {
        let tmp_dir = self.root.join(TMP);
        Self::make_dir(&tmp_dir)?;
        if let Some(parent) = path.parent() {
            Self::make_dir(parent)?;
        }
        let (tmp, mut file) = self.temp_file(&tmp_dir)?;
        let written = file.write_all(bytes).and_then(|()| file.sync_all()).and_then(|()| fs::rename(&tmp, path));
        if let Err(e) = written {
            let _ = fs::remove_file(&tmp);
            return Err(io("write")(e));
        }
        Self::sync_dir(path)
    }

    /// A new temp file; only this handle writes in the folder, so a name in use is a leftover.
    fn temp_file(&self, dir: &Path) -> Result<(PathBuf, fs::File)> {
        for _ in 0..8 {
            let n = self.next.fetch_add(1, Ordering::Relaxed);
            let tmp = dir.join(format!("{}.{n}", std::process::id()));
            match fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&tmp) {
                Ok(file) => return Ok((tmp, file)),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(io("write")(e)),
            }
        }
        Err(StoreError::new(StoreCode::Unavailable, "no free temp name"))
    }

    fn remove(path: &Path) -> Result<()> {
        match fs::remove_file(path) {
            Ok(()) => Self::sync_dir(path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(io("remove")(e)),
        }
    }

    fn lease_path(&self, scope: &Scope, name: &LeaseName) -> Result<PathBuf> {
        Ok(self.dir(LEASES, scope)?.join(name.as_str()))
    }

    /// `<generation> <expires_ms> <instance> <boot>`.
    fn read_lease(&self, scope: &Scope, name: &LeaseName) -> Result<Option<Lease>> {
        let Some(bytes) = Self::read(&self.lease_path(scope, name)?, 1024)? else {
            return Ok(None);
        };
        let text = String::from_utf8(bytes).map_err(|_| StoreError::new(StoreCode::Internal, "lease file"))?;
        let parts: Vec<&str> = text.split_whitespace().collect();
        let [generation, expires_ms, instance, boot] = parts.as_slice() else {
            return Err(StoreError::new(StoreCode::Internal, "lease file"));
        };
        let bad = |_| StoreError::new(StoreCode::Internal, "lease file");
        Ok(Some(Lease {
            name: name.clone(),
            holder: Holder::new(instance, boot)?,
            generation: generation.parse().map_err(bad)?,
            expires_ms: expires_ms.parse().map_err(bad)?,
        }))
    }

    fn write_lease(&self, scope: &Scope, lease: &Lease) -> Result<()> {
        let line = format!("{} {} {} {}\n", lease.generation, lease.expires_ms, lease.holder.instance(), lease.holder.boot());
        self.write(&self.lease_path(scope, &lease.name)?, line.as_bytes())
    }

    fn fence(&self, scope: &Scope, lease: &Lease) -> Result<()> {
        match self.read_lease(scope, &lease.name)? {
            Some(held) if fences(&held, lease) => Ok(()),
            _ => Err(lost()),
        }
    }

    fn item_path(&self, scope: &Scope, key: &StateKey) -> Result<PathBuf> {
        Ok(self.dir(STATE, scope)?.join(format!("{key}{VALUE_SUFFIX}")))
    }

    fn get(&self, scope: &Scope, key: &StateKey) -> Result<Option<Item>> {
        Self::read(&self.item_path(scope, key)?, MAX_VALUE)?
            .map(|value| version_of(&[&value]).map(|version| Item { value, version }))
            .transpose()
    }

    fn list(&self, scope: &Scope, prefix: &str) -> Result<Vec<StateKey>> {
        let base = self.dir(STATE, scope)?;
        let folder = prefix.rfind('/').and_then(|i| prefix.get(..i)).unwrap_or("");
        let start = if folder.is_empty() { base } else { base.join(folder) };
        let mut keys = Vec::new();
        let mut stack = vec![(start, folder.to_string())];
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
                    return Err(StoreError::too_large("list"));
                }
                let entry = entry.map_err(io("list"))?;
                let Some(name) = entry.file_name().to_str().map(str::to_string) else { continue };
                let path = if rel.is_empty() { name } else { format!("{rel}/{name}") };
                let kind = entry.file_type().map_err(io("list"))?;
                if kind.is_dir() {
                    stack.push((entry.path(), path));
                } else if kind.is_file()
                    && let Some(name) = path.strip_suffix(VALUE_SUFFIX)
                    && let Ok(key) = StateKey::new(name)
                    && key.has_prefix(prefix)
                {
                    keys.push(key);
                }
            }
        }
        if keys.len() > MAX_LIST {
            return Err(StoreError::too_large("list"));
        }
        keys.sort();
        Ok(keys)
    }

    fn config(&self, scope: &Scope) -> Result<AgentConfig> {
        let dir = self.dir(CONFIG, scope)?;
        let env = Self::read(&dir.join("env"), MAX_CONFIG)?.ok_or_else(|| StoreError::new(StoreCode::NotFound, "no config"))?;
        let toml = Self::read(&dir.join("agent.toml"), MAX_CONFIG)?;
        let version = version_of(&[&env, toml.as_deref().unwrap_or_default()])?;
        let text = String::from_utf8(env).map_err(|_| StoreError::malformed("config env is not UTF-8"))?;
        let pairs = crate::store::parse_env_text(&text)?;
        let agent_toml = toml
            .map(String::from_utf8)
            .transpose()
            .map_err(|_| StoreError::malformed("agent.toml is not UTF-8"))?;
        let config = AgentConfig { env: pairs, agent_toml, version };
        check_config(&config)?;
        Ok(config)
    }

    /// Into the file of the store's day, each line with its own time, within the day's quota.
    fn append(&self, scope: &Scope, events: &[LogEvent], now_ms: i64) -> Result<()> {
        let dir = self.dir(LOGS, scope)?;
        Self::make_dir(&dir)?;
        let mut text = String::new();
        for e in events {
            text.push_str(&format!(
                "{{\"t\":{},\"level\":\"{}\",\"target\":{},\"line\":{}}}\n",
                e.unix_ms,
                e.level.as_str(),
                json_string(&e.target),
                json_string(&e.line)
            ));
        }
        let path = dir.join(format!("{}.jsonl", day_of(now_ms)?));
        let mut f = fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path).map_err(io("log"))?;
        let size = f.metadata().map_err(io("log"))?.len();
        // INFO and finer lines may fill three quarters of the day, so WARN and ERROR keep room.
        let quiet = events.iter().any(|e| matches!(e.level, Level::Info | Level::Debug | Level::Trace));
        let cap = if quiet { self.quotas.log_day.saturating_mul(3).checked_div(4).unwrap_or(0) } else { self.quotas.log_day };
        if size.saturating_add(len64(text.len())) > cap {
            let what = if quiet { "its INFO and finer lines" } else { "the day" };
            return Err(StoreError::too_large(format!("the party's log is at its quota for {what}")));
        }
        f.write_all(text.as_bytes()).and_then(|()| f.sync_all()).map_err(io("log"))
    }
}

/// The UTC day of a time, `YYYY-MM-DD`.
fn day_of(unix_ms: i64) -> Result<String> {
    let t = time::OffsetDateTime::from_unix_timestamp(unix_ms.div_euclid(1000)).map_err(|_| StoreError::malformed("log time"))?;
    Ok(format!("{:04}-{:02}-{:02}", t.year(), u8::from(t.month()), t.day()))
}

fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len().saturating_add(2));
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if u32::from(c) < 0x20 => out.push_str(&format!("\\u{:04x}", u32::from(c))),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

impl StateStore for DirStore {
    async fn get(&self, scope: &Scope, key: &StateKey) -> Result<Option<Item>> {
        let (scope, key) = (scope.clone(), key.clone());
        self.run(move |s| s.get(&scope, &key)).await
    }

    async fn put(&self, scope: &Scope, lease: &Lease, key: &StateKey, value: &[u8], expect: &Expect) -> Result<Version> {
        check_value(value)?;
        let (scope, lease, key, value, expect) = (scope.clone(), lease.clone(), key.clone(), value.to_vec(), expect.clone());
        self.run(move |s| {
            let mut held = s.guard();
            s.fence(&scope, &lease)?;
            let current = s.get(&scope, &key)?;
            if !expected(current.as_ref().map(|i| &i.version), &expect) {
                return Err(conflict());
            }
            let dir = s.dir(STATE, &scope)?;
            let old = current.map(|i| len64(i.value.len()));
            let after = Inner::usage(&mut held, &dir)?.replaced(old, Some(len64(value.len())), &s.quotas)?;
            if let Err(e) = s.write(&s.item_path(&scope, &key)?, &value) {
                held.remove(&dir);
                return Err(e);
            }
            held.insert(dir, after);
            version_of(&[&value])
        })
        .await
    }

    async fn delete(&self, scope: &Scope, lease: &Lease, key: &StateKey, expect: &Expect) -> Result<()> {
        let (scope, lease, key, expect) = (scope.clone(), lease.clone(), key.clone(), expect.clone());
        self.run(move |s| {
            let mut held = s.guard();
            s.fence(&scope, &lease)?;
            let current = s.get(&scope, &key)?;
            if !expected(current.as_ref().map(|i| &i.version), &expect) {
                return Err(conflict());
            }
            let dir = s.dir(STATE, &scope)?;
            let removed = Inner::remove(&s.item_path(&scope, &key)?);
            match (held.get(&dir).copied(), current) {
                (Some(usage), Some(old)) if removed.is_ok() => {
                    held.insert(dir, usage.replaced(Some(len64(old.value.len())), None, &s.quotas)?);
                }
                _ if removed.is_err() => {
                    held.remove(&dir);
                }
                _ => {}
            }
            removed
        })
        .await
    }

    async fn list(&self, scope: &Scope, prefix: &str) -> Result<Vec<StateKey>> {
        check_prefix(prefix)?;
        let (scope, prefix) = (scope.clone(), prefix.to_string());
        self.run(move |s| s.list(&scope, &prefix)).await
    }
}

impl LeaseStore for DirStore {
    async fn acquire(&self, scope: &Scope, name: &LeaseName, holder: &Holder, now_ms: i64, ttl_ms: i64) -> Result<Lease> {
        let expires_ms = check_ttl(now_ms, ttl_ms)?;
        let (scope, name, holder) = (scope.clone(), name.clone(), holder.clone());
        self.run(move |s| {
            let _held = s.guard();
            let generation = match s.read_lease(&scope, &name)? {
                None => {
                    s.lease_room(&scope)?;
                    1
                }
                Some(held) if held.holder == holder && held.expires_ms != RELEASED => held.generation,
                Some(held) if held.expires_ms > now_ms => {
                    return Err(StoreError::new(StoreCode::LeaseHeld, "another holder's lease runs"));
                }
                Some(held) => {
                    held.generation.checked_add(1).ok_or_else(|| StoreError::new(StoreCode::Internal, "generation"))?
                }
            };
            let lease = Lease { name, holder, generation, expires_ms };
            s.write_lease(&scope, &lease)?;
            Ok(lease)
        })
        .await
    }

    async fn renew(&self, scope: &Scope, lease: &Lease, now_ms: i64, ttl_ms: i64) -> Result<Lease> {
        let expires_ms = check_ttl(now_ms, ttl_ms)?;
        let (scope, lease) = (scope.clone(), lease.clone());
        self.run(move |s| {
            let _held = s.guard();
            s.fence(&scope, &lease)?;
            let renewed = Lease { expires_ms, ..lease };
            s.write_lease(&scope, &renewed)?;
            Ok(renewed)
        })
        .await
    }

    async fn release(&self, scope: &Scope, lease: &Lease) -> Result<()> {
        let (scope, lease) = (scope.clone(), lease.clone());
        self.run(move |s| {
            let _held = s.guard();
            s.fence(&scope, &lease)?;
            s.write_lease(&scope, &Lease { expires_ms: RELEASED, ..lease })
        })
        .await
    }
}

impl ConfigSource for DirStore {
    async fn config(&self, scope: &Scope) -> Result<AgentConfig> {
        let scope = scope.clone();
        self.run(move |s| s.config(&scope)).await
    }
}

impl LogSink for DirStore {
    async fn append(&self, scope: &Scope, events: &[LogEvent]) -> Result<()> {
        check_batch(events)?;
        let (scope, events) = (scope.clone(), events.to_vec());
        self.run(move |s| {
            let _held = s.guard();
            s.append(&scope, &events, now_ms())
        })
        .await
    }
}
