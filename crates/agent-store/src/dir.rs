//! A store in a folder, for a signer that serves agents from its own disk: values, leases timed
//! by the caller's clock, an admin-written config and dated log files. One process owns it.

use std::fs;
use std::io::{Read as _, Write as _};
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use sha2::{Digest as _, Sha256};

use crate::error::{Result, StoreCode, StoreError};
use crate::names::{Holder, LeaseName, Scope, StateKey, Version, check_prefix};
use crate::store::{
    AgentConfig, ConfigSource, Expect, Item, Lease, LeaseStore, LogEvent, LogSink, RELEASED, StateStore, check_batch,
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

/// `<root>/{state,leases,config,logs}/<network>/<party>/…`, with `<root>/tmp` for writes in flight.
#[derive(Clone)]
pub struct DirStore {
    inner: Arc<Inner>,
}

struct Inner {
    root: PathBuf,
    lock: Mutex<()>,
    next: AtomicU64,
    _owner: fs::File,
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
        Ok(Self { inner: Arc::new(Inner { root, lock: Mutex::new(()), next: AtomicU64::new(0), _owner: owner }) })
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

    fn guard(&self) -> std::sync::MutexGuard<'_, ()> {
        self.lock.lock().unwrap_or_else(PoisonError::into_inner)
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

    fn current(&self, scope: &Scope, key: &StateKey) -> Result<Option<Version>> {
        Ok(self.get(scope, key)?.map(|i| i.version))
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

    fn append(&self, scope: &Scope, events: &[LogEvent]) -> Result<()> {
        let dir = self.dir(LOGS, scope)?;
        Self::make_dir(&dir)?;
        let mut open: Option<(String, fs::File)> = None;
        for e in events {
            let day = day_of(e.unix_ms)?;
            if open.as_ref().is_none_or(|(d, _)| *d != day) {
                if let Some((_, f)) = open.take() {
                    f.sync_all().map_err(io("log"))?;
                }
                let path = dir.join(format!("{day}.jsonl"));
                let f = fs::OpenOptions::new().append(true).create(true).mode(0o600).open(path).map_err(io("log"))?;
                open = Some((day, f));
            }
            let line = format!(
                "{{\"t\":{},\"level\":\"{}\",\"target\":{},\"line\":{}}}\n",
                e.unix_ms,
                e.level.as_str(),
                json_string(&e.target),
                json_string(&e.line)
            );
            if let Some((_, f)) = open.as_mut() {
                f.write_all(line.as_bytes()).map_err(io("log"))?;
            }
        }
        if let Some((_, f)) = open {
            f.sync_all().map_err(io("log"))?;
        }
        Ok(())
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
            let _held = s.guard();
            s.fence(&scope, &lease)?;
            if !expected(s.current(&scope, &key)?.as_ref(), &expect) {
                return Err(conflict());
            }
            s.write(&s.item_path(&scope, &key)?, &value)?;
            version_of(&[&value])
        })
        .await
    }

    async fn delete(&self, scope: &Scope, lease: &Lease, key: &StateKey, expect: &Expect) -> Result<()> {
        let (scope, lease, key, expect) = (scope.clone(), lease.clone(), key.clone(), expect.clone());
        self.run(move |s| {
            let _held = s.guard();
            s.fence(&scope, &lease)?;
            if !expected(s.current(&scope, &key)?.as_ref(), &expect) {
                return Err(conflict());
            }
            Inner::remove(&s.item_path(&scope, &key)?)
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
                None => 1,
                Some(held) if held.holder == holder => held.generation,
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
            s.append(&scope, &events)
        })
        .await
    }
}
