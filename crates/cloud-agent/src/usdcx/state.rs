//! Durable local state of the `usdcx` commands, one directory per network and
//! party: the burns this agent signed and the deposits it sent from Ethereum.
//!
//! The burn log is the client's own guard, independent of the server: a
//! second signature for one withdrawal is allowed only when it spends a
//! holding every earlier signature for that withdrawal spent (the burn
//! consumes its input holdings, so at most one of them can commit), and a new
//! withdrawal is refused while an earlier one may still commit.
//!
//! Every read-modify-write runs under an exclusive lock on the log, and every
//! save is atomic and durable (temporary file, fsync, rename, directory fsync).

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::ffi::OsStr;
use std::fs::{self, File, OpenOptions};
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_logic::store::{Expect, LeaseBusy, LeaseGuard, StateKey, StoreHandle, lease};
use anyhow::{Context, Result, anyhow, bail, ensure};
use time::OffsetDateTime;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tracing::warn;

/// The burn log of a party directory.
pub const BURNS_FILE: &str = "burns.json";
/// The deposit log of a party directory.
pub const DEPOSITS_FILE: &str = "deposits.json";
/// The onboarding request in flight, in a party directory.
pub const ONBOARD_FILE: &str = "onboard.json";
/// A log past this size is logged, since the store keeps at most 3 MiB per value.
const STORE_WARN_BYTES: usize = 1024 * 1024;
/// How long writing the onboarding request waits for another command's.
const ONBOARD_LEASE_WAIT: Duration = Duration::from_secs(10);

/// Where a party's files are: its folder, or the agent's store.
#[derive(Clone)]
pub(crate) enum At {
    Dir,
    Store(StoreHandle),
}

/// In signer mode ([`agent_logic::store::installed`]) the agent's store keeps the files.
fn at() -> At {
    match agent_logic::store::installed() {
        Some(handle) => At::Store(handle),
        None => At::Dir,
    }
}

/// The store keeps a party's files under `usdcx/`, by the names its folder uses.
fn store_key(file: &str) -> Result<StateKey> {
    ensure!([BURNS_FILE, DEPOSITS_FILE, ONBOARD_FILE].contains(&file), "{file} is not a USDCx file the store keeps");
    StateKey::new(&format!("usdcx/{file}")).map_err(|e| anyhow!("usdcx/{file}: {}", e.code()))
}

fn file_name(path: &Path) -> Result<&str> {
    path.file_name().and_then(OsStr::to_str).ok_or_else(|| anyhow!("{} names no file", path.display()))
}

fn lease_of(file: &str) -> Result<&'static str> {
    match file {
        BURNS_FILE => Ok(lease::USDCX_BURNS),
        DEPOSITS_FILE => Ok(lease::USDCX_DEPOSITS),
        other => bail!("{other} has no lock"),
    }
}

/// How long a command waits for another one holding the same log.
const LOCK_WAIT: Duration = Duration::from_secs(30);
const LOCK_POLL: Duration = Duration::from_millis(250);

/// The state's folder inside the agent folder.
pub const STATE_DIR: &str = "usdcx";

/// The default base directory, `<agent folder>/usdcx`.
pub fn default_base(agent_dir: &Path) -> PathBuf {
    agent_dir.join(STATE_DIR)
}

/// Where earlier versions kept the state: `$HOME/.silvana-agent/usdcx`.
pub fn legacy_base(home: Option<&OsStr>) -> Option<PathBuf> {
    home.filter(|h| !h.is_empty())
        .map(|h| PathBuf::from(h).join(".silvana-agent").join(STATE_DIR))
}

/// The party directory under `base`, after the one-time move of this party's state from
/// `legacy_base`; that base keeps one folder per network and party, so only this one moves.
pub fn settle_party_dir(
    base: &Path,
    legacy_base: Option<&Path>,
    network: &str,
    party: &str,
) -> Result<PathBuf> {
    let dir = party_dir(base, network, party);
    if matches!(at(), At::Store(_)) {
        return Ok(dir);
    }
    if let Some(legacy) = legacy_base.map(|b| party_dir(b, network, party)) {
        let verify = |copy: &Path| -> Result<()> {
            BurnLog::load(copy)?;
            DepositLog::load(copy)?;
            Ok(())
        };
        let locks = ["burns.json.lock", "deposits.json.lock"];
        agent_logic::agent_dir::move_once("USDCx state", &legacy, &dir, &locks, &verify)?;
    }
    Ok(dir)
}

/// The directory of one party's state on one network.
pub fn party_dir(base: &Path, network: &str, party: &str) -> PathBuf {
    base.join(network).join(file_component(party))
}

/// A party id as a file name: every character outside `[A-Za-z0-9._-]`
/// becomes `_` (party ids are `hint::fingerprint`, so this stays unique).
fn file_component(party: &str) -> String {
    party
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '_'
            }
        })
        .collect()
}

/// An exclusive lock on one log of a party directory, released on drop: a lock file, or in signer
/// mode the log's lease.
pub struct LogLock {
    held: Held,
}

enum Held {
    File(File),
    Lease { _guard: LeaseGuard },
}

impl LogLock {
    /// The lock of `dir/file` when no one holds it; `None` when another holds it.
    pub fn try_acquire(dir: &Path, file: &str) -> Result<Option<Self>> {
        Self::try_acquire_at(&at(), dir, file)
    }

    pub(crate) fn try_acquire_at(at: &At, dir: &Path, file: &str) -> Result<Option<Self>> {
        if let At::Store(store) = at {
            return match store.lease_blocking(lease_of(file)?, Duration::ZERO) {
                Ok(guard) => Ok(Some(Self { held: Held::Lease { _guard: guard } })),
                Err(e) if e.downcast_ref::<LeaseBusy>().is_some() => Ok(None),
                Err(e) => Err(e),
            };
        }
        let (path, handle) = Self::open(dir, file)?;
        match handle.try_lock() {
            Ok(()) => Ok(Some(Self { held: Held::File(handle) })),
            Err(std::fs::TryLockError::WouldBlock) => Ok(None),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("lock {}", path.display()))
            }
        }
    }

    fn open(dir: &Path, file: &str) -> Result<(PathBuf, File)> {
        create_private_dir(dir)?;
        let path = dir.join(format!("{file}.lock"));
        let handle = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        Ok((path, handle))
    }

    /// Waits up to [`LOCK_WAIT`] for the lock of `dir/file`.
    pub async fn acquire(dir: &Path, file: &str) -> Result<Self> {
        Self::acquire_at(&at(), dir, file).await
    }

    pub(crate) async fn acquire_at(at: &At, dir: &Path, file: &str) -> Result<Self> {
        if let At::Store(store) = at {
            return match store.lease(lease_of(file)?, LOCK_WAIT).await {
                Ok(guard) => Ok(Self { held: Held::Lease { _guard: guard } }),
                Err(e) if e.downcast_ref::<LeaseBusy>().is_some() => {
                    bail!("another usdcx command of this party holds the store's usdcx/{file} — retry when it finishes")
                }
                Err(e) => Err(e),
            };
        }
        let (path, handle) = Self::open(dir, file)?;
        let deadline = tokio::time::Instant::now().checked_add(LOCK_WAIT);
        loop {
            match handle.try_lock() {
                Ok(()) => return Ok(Self { held: Held::File(handle) }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    if deadline.is_none_or(|d| tokio::time::Instant::now() >= d) {
                        bail!(
                            "another usdcx command of this party holds {} — retry when it finishes",
                            path.display()
                        );
                    }
                    tokio::time::sleep(LOCK_POLL).await;
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(e).with_context(|| format!("lock {}", path.display()));
                }
            }
        }
    }
}

impl Drop for LogLock {
    fn drop(&mut self) {
        if let Held::File(file) = &self.held {
            let _ = file.unlock();
        }
    }
}

fn create_private_dir(dir: &Path) -> Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(dir)
        .with_context(|| format!("create {}", dir.display()))
}

/// Reads `path`; a missing file is the default value.
pub(crate) fn load<T: DeserializeOwned + Default>(path: &Path) -> Result<T> {
    load_at(&at(), path)
}

pub(crate) fn load_at<T: DeserializeOwned + Default>(at: &At, path: &Path) -> Result<T> {
    if let At::Store(store) = at {
        let file = file_name(path)?;
        let item = store.get_blocking(&store_key(file)?).map_err(|e| anyhow!("the store's usdcx/{file} ({})", e.code()))?;
        return match item {
            Some(item) => serde_json::from_slice(&item.value).with_context(|| format!("the store's usdcx/{file} is not a valid usdcx log")),
            None => Ok(T::default()),
        };
    }
    match fs::read(path) {
        Ok(bytes) => serde_json::from_slice(&bytes)
            .with_context(|| format!("{} is not a valid usdcx log", path.display())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(T::default()),
        Err(e) => Err(e).with_context(|| format!("read {}", path.display())),
    }
}

/// Writes `value` to `path` atomically and durably.
pub(crate) fn save<T: Serialize>(path: &Path, value: &T) -> Result<()> {
    save_at(&at(), path, value)
}

pub(crate) fn save_at<T: Serialize>(at: &At, path: &Path, value: &T) -> Result<()> {
    if let At::Store(store) = at {
        let file = file_name(path)?;
        let json = serde_json::to_vec_pretty(value)?;
        if json.len() > STORE_WARN_BYTES {
            warn!(file, bytes = json.len(), "A USDCx log in the store is past 1 MiB; the store keeps at most 3 MiB per value");
        }
        let key = store_key(file)?;
        // The logs are written under their locks; the onboarding request takes its lease here.
        let guard = if file == ONBOARD_FILE { Some(store.lease_blocking(lease::USDCX_ONBOARD, ONBOARD_LEASE_WAIT)?) } else { None };
        let saved = store.put_blocking(&key, &json, &Expect::Any);
        drop(guard);
        return saved.map(|_| ()).map_err(|e| anyhow!("the store refused usdcx/{file} ({})", e.code()));
    }
    let dir = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    create_private_dir(dir)?;
    let json = serde_json::to_vec_pretty(value)?;
    let tmp = path.with_extension("json.tmp");
    {
        let mut options = OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .open(&tmp)
            .with_context(|| format!("create {}", tmp.display()))?;
        file.write_all(&json)?;
        file.sync_all()
            .with_context(|| format!("sync {}", tmp.display()))?;
    }
    fs::rename(&tmp, path).with_context(|| format!("replace {}", path.display()))?;
    sync_dir(dir).with_context(|| format!("sync {}", dir.display()))?;
    Ok(())
}

/// Removes a party file; a missing one is fine.
pub(crate) fn remove(path: &Path) -> Result<()> {
    remove_at(&at(), path)
}

pub(crate) fn remove_at(at: &At, path: &Path) -> Result<()> {
    if let At::Store(store) = at {
        let file = file_name(path)?;
        let key = store_key(file)?;
        let guard = if file == ONBOARD_FILE { Some(store.lease_blocking(lease::USDCX_ONBOARD, ONBOARD_LEASE_WAIT)?) } else { None };
        let removed = store.delete_blocking(&key, &Expect::Any);
        drop(guard);
        return removed.map_err(|e| anyhow!("the store refused to remove usdcx/{file} ({})", e.code()));
    }
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("remove {}", path.display())),
    }
}

#[cfg(unix)]
fn sync_dir(dir: &Path) -> std::io::Result<()> {
    match File::open(dir).and_then(|d| d.sync_all()) {
        // Some filesystems cannot sync a directory
        Err(e) if matches!(e.kind(), ErrorKind::InvalidInput | ErrorKind::Unsupported) => Ok(()),
        other => other,
    }
}

#[cfg(not(unix))]
fn sync_dir(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

// ============================================================================
// Burns
// ============================================================================

/// Where a withdrawal stands, as far as this agent knows.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BurnStatus {
    /// Signed at least once; it may or may not have committed.
    Signed,
    /// The burn committed: DA will release or revoke it.
    Committed,
    /// None of its signatures committed or ever can.
    Failed,
    /// DA accepted it: Circle releases the USDC on Ethereum.
    Accepted,
    /// DA revoked it: reclaim the USDCx.
    Revoked,
    /// The USDCx of the revoked withdrawal was reclaimed.
    Reclaimed,
}

impl BurnStatus {
    /// Whether a burn of this withdrawal may still commit.
    pub fn is_unsettled(self) -> bool {
        self == BurnStatus::Signed
    }

    /// Whether the burn is known to be on the ledger.
    pub fn is_committed(self) -> bool {
        matches!(
            self,
            BurnStatus::Committed
                | BurnStatus::Accepted
                | BurnStatus::Revoked
                | BurnStatus::Reclaimed
        )
    }

    /// Where the withdrawal stands, in words.
    pub fn describe(self) -> &'static str {
        match self {
            BurnStatus::Signed => "signed; whether the burn is on Canton is not known yet",
            BurnStatus::Committed => "burned on Canton; waiting for Digital Asset's confirmation",
            BurnStatus::Failed => "not burned (nothing was spent)",
            BurnStatus::Accepted => "paid: Digital Asset confirmed the payout",
            BurnStatus::Revoked => "cancelled by Digital Asset: the USDCx can be reclaimed",
            BurnStatus::Reclaimed => "cancelled by Digital Asset; the USDCx was reclaimed",
        }
    }
}

/// Circle's payout of a withdrawal on Ethereum.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Payout {
    /// The payout transaction(s), lowercase `0x` hashes, oldest first.
    pub tx_hashes: Vec<String>,
    /// USDC received at the destination, in total.
    pub received: String,
    /// The `transferSpecHash` of each release (lowercase): what owns a release.
    pub spec_hashes: Vec<String>,
    /// Whether Digital Asset's confirmation names it (else the agent matched
    /// it to the withdrawal while waiting for that confirmation).
    #[serde(default)]
    pub confirmed: bool,
    /// The Ethereum block it landed in (the first, when it spans several).
    #[serde(default)]
    pub block: Option<u64>,
}

/// One withdrawal (one request id) and every signature given for it.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BurnEntry {
    pub request_id: String,
    pub amount: String,
    /// `0x` + 40 lowercase hex.
    pub destination: String,
    /// The holdings every signature for this request spent.
    pub shared_holdings: Vec<String>,
    /// The command ids signed for this request.
    pub command_ids: Vec<String>,
    /// Ledger end read before the first signature: scans start here.
    pub ledger_offset: i64,
    #[serde(with = "time::serde::rfc3339")]
    pub first_signed_at: OffsetDateTime,
    #[serde(with = "time::serde::rfc3339")]
    pub last_signed_at: OffsetDateTime,
    pub status: BurnStatus,
    #[serde(default)]
    pub update_id: Option<String>,
    #[serde(default)]
    pub attestation_cid: Option<String>,
    /// DA's trace id (accepted) or reason (revoked).
    #[serde(default)]
    pub detail: Option<String>,
    /// The revoked attestation to reclaim, once revoked.
    #[serde(default)]
    pub revoked_cid: Option<String>,
    /// The Ethereum block before the first signature: the payout is looked for from here.
    #[serde(default)]
    pub eth_block: Option<u64>,
    /// What Circle is expected to pay (the burn minus its fee quote).
    #[serde(default)]
    pub expected_usdc: Option<String>,
    /// Circle's payout, once seen on Ethereum.
    #[serde(default)]
    pub payout: Option<Payout>,
    /// Why the payout of a confirmed withdrawal was not found when looked for
    /// (it is not looked for again).
    #[serde(default)]
    pub payout_missing: Option<String>,
    /// The direct command this withdrawal carries out, when a controller sent it; the agent
    /// settles it, and `usdcx burn` never continues it.
    #[serde(default)]
    pub control_command_id: Option<String>,
}

impl BurnEntry {
    /// `CMD-<command id>` of the direct command it carries out, if any.
    pub fn command_code(&self) -> Option<String> {
        self.control_command_id
            .as_deref()
            .map(|id| format!("{}{id}", crate::control::commands::CODE_PREFIX))
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct BurnLog {
    #[serde(default)]
    pub burns: Vec<BurnEntry>,
}

/// What a signature adds to a withdrawal's entry.
pub struct Signature<'a> {
    pub request_id: &'a str,
    pub amount: &'a str,
    pub destination: &'a str,
    pub holdings: &'a [String],
    pub command_id: &'a str,
    pub ledger_offset: i64,
    pub at: OffsetDateTime,
    /// The latest Ethereum block, when it could be read.
    pub eth_block: Option<u64>,
    /// What Circle is expected to pay, when its fee was quoted.
    pub expected_usdc: Option<&'a str>,
    /// The direct command signing it, if any.
    pub control_command_id: Option<&'a str>,
}

impl BurnLog {
    pub fn load(dir: &Path) -> Result<Self> {
        load(&dir.join(BURNS_FILE))
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        save(&dir.join(BURNS_FILE), self)
    }

    pub fn get(&self, request_id: &str) -> Option<&BurnEntry> {
        self.burns.iter().find(|b| b.request_id == request_id)
    }

    pub fn get_mut(&mut self, request_id: &str) -> Option<&mut BurnEntry> {
        self.burns.iter_mut().find(|b| b.request_id == request_id)
    }

    /// Withdrawals that may still commit.
    pub fn unsettled(&self) -> impl Iterator<Item = &BurnEntry> {
        self.burns.iter().filter(|b| b.status.is_unsettled())
    }

    /// Records a signature for a withdrawal, refusing it when it could make a
    /// second burn of the same withdrawal commit: a new signature must spend a
    /// holding that every earlier one spent. Refuses a new withdrawal while
    /// another may still commit, and different terms under a known request id.
    pub fn record_signature(&mut self, s: &Signature<'_>) -> Result<()> {
        if s.holdings.is_empty() {
            bail!("the burn spends no holdings");
        }
        if let Some(other) = self
            .burns
            .iter()
            .find(|b| b.status.is_unsettled() && b.request_id != s.request_id)
        {
            bail!(
                "withdrawal {} may still commit: settle it before signing another",
                other.request_id
            );
        }
        match self.get_mut(s.request_id) {
            None => {
                self.burns.push(BurnEntry {
                    request_id: s.request_id.to_string(),
                    amount: s.amount.to_string(),
                    destination: s.destination.to_string(),
                    shared_holdings: s.holdings.to_vec(),
                    command_ids: vec![s.command_id.to_string()],
                    ledger_offset: s.ledger_offset,
                    first_signed_at: s.at,
                    last_signed_at: s.at,
                    status: BurnStatus::Signed,
                    update_id: None,
                    attestation_cid: None,
                    detail: None,
                    revoked_cid: None,
                    eth_block: s.eth_block,
                    expected_usdc: s.expected_usdc.map(str::to_string),
                    payout: None,
                    payout_missing: None,
                    control_command_id: s.control_command_id.map(str::to_string),
                });
                Ok(())
            }
            Some(entry) => {
                if entry.status.is_committed() {
                    bail!("withdrawal {} has already burned", entry.request_id);
                }
                if entry.control_command_id.as_deref() != s.control_command_id {
                    bail!(
                        "withdrawal {} was signed for {}; a request id is never shared",
                        entry.request_id,
                        entry
                            .command_code()
                            .unwrap_or_else(|| "a `usdcx burn`".to_string())
                    );
                }
                if entry.amount != s.amount || entry.destination != s.destination {
                    bail!(
                        "withdrawal {} was signed for {} USDCx to {}; a request id is never reused \
                         for other terms",
                        entry.request_id,
                        entry.amount,
                        entry.destination
                    );
                }
                let shared: Vec<String> = entry
                    .shared_holdings
                    .iter()
                    .filter(|h| s.holdings.contains(h))
                    .cloned()
                    .collect();
                if shared.is_empty() {
                    bail!(
                        "this burn of withdrawal {} spends none of the holdings every earlier \
                         signature for it spent ({}): signing it could burn twice",
                        entry.request_id,
                        entry.shared_holdings.join(", ")
                    );
                }
                entry.shared_holdings = shared;
                if !entry.command_ids.iter().any(|c| c == s.command_id) {
                    entry.command_ids.push(s.command_id.to_string());
                }
                entry.last_signed_at = s.at;
                // The payout is looked for from the first signature that may
                // commit: after a failed one (none of its signatures can
                // commit), the new signature's block and quote are taken.
                let renew = entry.status == BurnStatus::Failed;
                if renew || entry.eth_block.is_none() {
                    entry.eth_block = s.eth_block.or(entry.eth_block);
                }
                if renew || entry.expected_usdc.is_none() {
                    entry.expected_usdc = s
                        .expected_usdc
                        .map(str::to_string)
                        .or(entry.expected_usdc.take());
                }
                entry.status = BurnStatus::Signed;
                Ok(())
            }
        }
    }
}

// ============================================================================
// Deposits
// ============================================================================

/// Where a deposit sent from this agent stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DepositStatus {
    /// Recorded; no deposit transaction signed yet (an approve may be on its way).
    Started,
    /// The deposit transaction is signed and persisted; it may be on its way.
    Sent,
    /// Mined with a DepositedToRemote event for the party.
    Confirmed,
    /// The DepositAttestation is on Canton, not yet minted.
    Attested,
    /// The USDCx is minted.
    Minted,
    /// Nothing reached xReserve (refused, reverted, replaced or never sent).
    Failed,
}

impl DepositStatus {
    /// Whether the deposit may still be mined (a new one is refused meanwhile).
    pub fn may_be_unmined(self) -> bool {
        matches!(self, DepositStatus::Started | DepositStatus::Sent)
    }

    pub fn is_terminal(self) -> bool {
        matches!(self, DepositStatus::Minted | DepositStatus::Failed)
    }

    /// Where the deposit stands, in words.
    pub fn describe(self) -> &'static str {
        match self {
            DepositStatus::Started => "recorded; no deposit transaction sent yet",
            DepositStatus::Sent => "sent on Ethereum; waiting for it to be mined",
            DepositStatus::Confirmed => "mined on Ethereum; waiting for finality and Digital Asset",
            DepositStatus::Attested => "ready to mint on Canton",
            DepositStatus::Minted => "minted on Canton",
            DepositStatus::Failed => "failed (nothing reached xReserve)",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DepositEntry {
    /// Local id (UUIDv7).
    pub id: String,
    pub amount: String,
    /// The Ethereum account, lowercase.
    pub depositor: String,
    /// Whether the agent signed it (false: registered from a wallet).
    pub signed_here: bool,
    /// Ethereum block before sending: scans start here.
    pub eth_block: u64,
    /// Ledger end before sending: the mint is found after it.
    pub ledger_offset: i64,
    #[serde(default)]
    pub approve_tx: Option<String>,
    #[serde(default)]
    pub tx_hash: Option<String>,
    #[serde(default)]
    pub tx_nonce: Option<u64>,
    /// The signed deposit transaction (no secret), kept for a rebroadcast.
    #[serde(default)]
    pub raw_tx: Option<String>,
    /// The deposit nonce from the receipt (re-read while it may still reorg).
    #[serde(default)]
    pub deposit_nonce: Option<String>,
    #[serde(default)]
    pub message_hash: Option<String>,
    #[serde(default)]
    pub attestation_cid: Option<String>,
    #[serde(default)]
    pub update_id: Option<String>,
    #[serde(default)]
    pub holding_cid: Option<String>,
    pub status: DepositStatus,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(with = "time::serde::rfc3339")]
    pub created_at: OffsetDateTime,
    /// The block the deposit was mined in, once seen: a node behind it has
    /// not seen the receipt yet, which never means the deposit was replaced.
    #[serde(default)]
    pub mined_block: Option<u64>,
    /// The block at which the deposit first looked replaced (its nonce used,
    /// the transaction unknown): it is called replaced only if it still looks
    /// so some blocks later, since a node behind the others can show that.
    #[serde(default)]
    pub replaced_suspect_block: Option<u64>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
pub struct DepositLog {
    #[serde(default)]
    pub deposits: Vec<DepositEntry>,
}

impl DepositLog {
    pub fn load(dir: &Path) -> Result<Self> {
        load(&dir.join(DEPOSITS_FILE))
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        save(&dir.join(DEPOSITS_FILE), self)
    }

    pub fn get_mut(&mut self, id: &str) -> Option<&mut DepositEntry> {
        self.deposits.iter_mut().find(|d| d.id == id)
    }

    /// The nonces of deposits signed here for `depositor` that failed unmined: the address's
    /// next transaction takes one still unused, so such a deposit and the next cannot both be mined.
    pub fn failed_nonces(&self, depositor: &str) -> Vec<u64> {
        self.deposits
            .iter()
            .filter(|d| d.signed_here && d.status == DepositStatus::Failed && d.mined_block.is_none() && d.depositor == depositor)
            .filter_map(|d| d.tx_nonce)
            .collect()
    }

    /// A deposit this agent signed that may still be mined.
    pub fn open_unmined(&self) -> Option<&DepositEntry> {
        self.deposits
            .iter()
            .find(|d| d.signed_here && d.status.may_be_unmined())
    }

    pub fn open(&self) -> impl Iterator<Item = &DepositEntry> {
        self.deposits.iter().filter(|d| !d.status.is_terminal())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Only failed, unmined deposits this agent signed for the address lend their nonces
    #[test]
    fn failed_unmined_deposits_of_the_address_give_their_nonces() {
        let entry = |status, nonce: u64, mined: Option<u64>, depositor: &str, signed_here| {
            let mut e: DepositEntry = serde_json::from_value(serde_json::json!({
                "id": format!("d-{nonce}"), "amount": "1", "depositor": depositor, "signed_here": signed_here,
                "eth_block": 1, "ledger_offset": 1, "status": "started", "created_at": "2025-01-02T00:00:00Z"
            }))
            .unwrap();
            e.status = status;
            e.tx_nonce = Some(nonce);
            e.mined_block = mined;
            e
        };
        let log = DepositLog {
            deposits: vec![
                entry(DepositStatus::Failed, 5, None, "0xaa", true),
                entry(DepositStatus::Failed, 6, Some(9), "0xaa", true),
                entry(DepositStatus::Failed, 7, None, "0xbb", true),
                entry(DepositStatus::Failed, 8, None, "0xaa", false),
                entry(DepositStatus::Sent, 9, None, "0xaa", true),
            ],
            ..Default::default()
        };
        assert_eq!(log.failed_nonces("0xaa"), vec![5]);
    }

    fn at(minute: u32) -> OffsetDateTime {
        agent_logic::clock::parse_rfc3339_utc(&format!("2026-11-12T10:{minute:02}:00Z")).unwrap()
    }

    fn sig<'a>(request_id: &'a str, holdings: &'a [String], command_id: &'a str) -> Signature<'a> {
        Signature {
            request_id,
            amount: "10",
            destination: "0x1234567890abcdef1234567890abcdef12345678",
            holdings,
            command_id,
            ledger_offset: 7,
            at: at(0),
            eth_block: None,
            expected_usdc: None,
            control_command_id: None,
        }
    }

    fn cids(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    // In signer mode the logs live in the store under their leases and the onboarding request
    // under its own; the guard holds after a reload, and no folder is made.
    #[tokio::test]
    async fn the_logs_live_in_the_store_under_their_leases() {
        use agent_logic::store::{MemoryStore, Scope, StoreHandle};
        let handle = StoreHandle::in_memory(Scope::new("mainnet", "party::1").unwrap(), &MemoryStore::new()).unwrap();
        let store = At::Store(handle.clone());
        let dir = std::env::temp_dir().join(format!("usdcx-store-{}", std::process::id())).join("never-made");
        let burns = dir.join(BURNS_FILE);
        let mut log: BurnLog = load_at(&store, &burns).unwrap();
        log.record_signature(&sig("r1", &cids(&["h1", "h2"]), "c1")).unwrap();
        assert!(save_at(&store, &burns, &log).is_err(), "not without the log's lock");

        let lock = LogLock::acquire_at(&store, &dir, BURNS_FILE).await.unwrap();
        assert!(LogLock::try_acquire_at(&store, &dir, BURNS_FILE).unwrap().is_none(), "a second taker is told it is held");
        save_at(&store, &burns, &log).unwrap();
        drop(lock);
        let mut back: BurnLog = load_at(&store, &burns).unwrap();
        assert!(back.get("r1").is_some());
        let err = back.record_signature(&sig("r1", &cids(&["h3"]), "c2")).unwrap_err();
        assert!(format!("{err:#}").contains("could burn twice"), "the guard holds after a reload: {err:#}");

        let onboard = dir.join(ONBOARD_FILE);
        save_at(&store, &onboard, &serde_json::json!({ "request_id": "r-1" })).unwrap();
        let record: serde_json::Value = load_at(&store, &onboard).unwrap();
        assert_eq!(record["request_id"], "r-1");
        remove_at(&store, &onboard).unwrap();
        assert_eq!(load_at::<serde_json::Value>(&store, &onboard).unwrap(), serde_json::Value::Null);
        assert!(save_at(&store, &dir.join("other.json"), &1).is_err(), "only the USDCx files");
        assert!(!dir.exists(), "no folder is made");
        handle.shutdown(std::time::Duration::from_secs(10)).unwrap();
    }

    #[test]
    fn a_second_signature_must_share_a_holding_with_every_earlier_one() {
        let mut log = BurnLog::default();
        log.record_signature(&sig("r1", &cids(&["h1", "h2"]), "c1"))
            .unwrap();
        // Disjoint holdings could both commit: refused.
        let err = log
            .record_signature(&sig("r1", &cids(&["h3"]), "c2"))
            .unwrap_err();
        assert!(format!("{err:#}").contains("could burn twice"), "{err:#}");
        // Sharing h2 is allowed and narrows the shared set to h2.
        log.record_signature(&sig("r1", &cids(&["h2", "h3"]), "c1"))
            .unwrap();
        assert_eq!(log.get("r1").unwrap().shared_holdings, cids(&["h2"]));
        // A third signature sharing nothing with all earlier ones (h3 was not in the first) is refused.
        assert!(
            log.record_signature(&sig("r1", &cids(&["h3", "h4"]), "c1"))
                .is_err()
        );
        assert!(
            log.record_signature(&sig("r1", &cids(&["h2"]), "c1"))
                .is_ok()
        );
        assert_eq!(log.get("r1").unwrap().command_ids, cids(&["c1"]));
    }

    #[test]
    fn a_new_withdrawal_waits_for_every_earlier_one_to_settle() {
        let mut log = BurnLog::default();
        log.record_signature(&sig("r1", &cids(&["h1"]), "c1"))
            .unwrap();
        let err = log
            .record_signature(&sig("r2", &cids(&["h9"]), "c9"))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("r1 may still commit"),
            "{err:#}"
        );
        log.get_mut("r1").unwrap().status = BurnStatus::Failed;
        log.record_signature(&sig("r2", &cids(&["h9"]), "c9"))
            .unwrap();
        // A committed burn is settled too, but is never signed again.
        log.get_mut("r2").unwrap().status = BurnStatus::Committed;
        assert!(
            log.record_signature(&sig("r2", &cids(&["h9"]), "c9"))
                .is_err()
        );
        assert!(
            log.record_signature(&sig("r3", &cids(&["h5"]), "c5"))
                .is_ok()
        );
    }

    #[test]
    fn the_payout_is_looked_for_from_the_signature_that_may_commit() {
        let mut log = BurnLog::default();
        let h1 = cids(&["h1"]);
        let mut first = sig("r1", &h1, "c1");
        first.eth_block = Some(100);
        first.expected_usdc = Some("8");
        log.record_signature(&first).unwrap();
        // Another signature while the first may still commit keeps the first block.
        let mut again = sig("r1", &h1, "c1");
        again.eth_block = Some(150);
        log.record_signature(&again).unwrap();
        assert_eq!(log.get("r1").unwrap().eth_block, Some(100));
        // After a failed one, the retry's block is taken; its quote too, when it has one.
        log.get_mut("r1").unwrap().status = BurnStatus::Failed;
        let mut retry = sig("r1", &h1, "c2");
        retry.eth_block = Some(200);
        log.record_signature(&retry).unwrap();
        let e = log.get("r1").unwrap();
        assert_eq!(
            (e.eth_block, e.expected_usdc.as_deref(), e.status),
            (Some(200), Some("8"), BurnStatus::Signed)
        );
        // A retry fills in what the first signature could not read.
        let mut log = BurnLog::default();
        log.record_signature(&sig("r2", &h1, "c1")).unwrap();
        log.get_mut("r2").unwrap().status = BurnStatus::Failed;
        log.record_signature(&retry_of("r2", &h1)).unwrap();
        assert_eq!(log.get("r2").unwrap().eth_block, Some(300));
    }

    fn retry_of<'a>(request_id: &'a str, holdings: &'a [String]) -> Signature<'a> {
        let mut s = sig(request_id, holdings, "c3");
        s.eth_block = Some(300);
        s
    }

    #[test]
    fn logs_written_before_the_payout_fields_still_load() {
        let burns = r#"{"burns":[{"request_id":"r1","amount":"95","destination":"0x1234567890abcdef1234567890abcdef12345678",
            "shared_holdings":["h1"],"command_ids":["c1"],"ledger_offset":7,
            "first_signed_at":"2026-12-04T10:00:00Z","last_signed_at":"2026-12-04T10:00:00Z",
            "status":"accepted","update_id":"u1","attestation_cid":"a1","detail":"0xf1fa","revoked_cid":null}]}"#;
        let log: BurnLog = serde_json::from_str(burns).unwrap();
        let e = log.get("r1").unwrap();
        assert_eq!(e.status, BurnStatus::Accepted);
        assert_eq!(
            (e.eth_block, e.expected_usdc.as_ref(), e.payout.as_ref()),
            (None, None, None)
        );
        let deposits = r#"{"deposits":[{"id":"d1","amount":"10","depositor":"0x01","signed_here":true,
            "eth_block":5,"ledger_offset":7,"status":"confirmed","created_at":"2026-12-04T10:00:00Z"}]}"#;
        let log: DepositLog = serde_json::from_str(deposits).unwrap();
        assert_eq!(log.deposits.first().unwrap().mined_block, None);
    }

    #[test]
    fn a_log_written_before_direct_burns_still_loads_and_a_command_keeps_its_request() {
        let burns = r#"{"burns":[{"request_id":"r1","amount":"10","destination":"0x1234567890abcdef1234567890abcdef12345678",
            "shared_holdings":["h1"],"command_ids":["usdcx-burn-r1"],"ledger_offset":7,
            "first_signed_at":"2026-12-04T10:00:00Z","last_signed_at":"2026-12-04T10:00:00Z",
            "status":"failed","eth_block":5,"expected_usdc":"8"}]}"#;
        let mut log: BurnLog = serde_json::from_str(burns).unwrap();
        let e = log.get("r1").unwrap();
        assert_eq!(
            (e.control_command_id.as_deref(), e.command_code()),
            (None, None)
        );
        // A direct command never takes over a request id `usdcx burn` used, nor the reverse.
        let h1 = cids(&["h1"]);
        let mut directed = sig("r1", &h1, "ctl-01890a5d-ac96-774b-bcce-b302099a8057");
        directed.control_command_id = Some("01890a5d-ac96-774b-bcce-b302099a8057");
        let err = log.record_signature(&directed).unwrap_err();
        assert!(format!("{err:#}").contains("a `usdcx burn`"), "{err:#}");
        directed.request_id = "r2";
        log.record_signature(&directed).unwrap();
        assert_eq!(
            log.get("r2").unwrap().command_code().as_deref(),
            Some("CMD-01890a5d-ac96-774b-bcce-b302099a8057")
        );
        log.get_mut("r2").unwrap().status = BurnStatus::Failed;
        let err = log
            .record_signature(&sig("r2", &h1, "usdcx-burn-r2"))
            .unwrap_err();
        assert!(
            format!("{err:#}").contains("CMD-01890a5d-ac96-774b-bcce-b302099a8057"),
            "{err:#}"
        );
        // Saved and read again, the command stays with its withdrawal.
        let text = serde_json::to_string(&log).unwrap();
        let back: BurnLog = serde_json::from_str(&text).unwrap();
        assert_eq!(
            back.get("r2").unwrap().control_command_id.as_deref(),
            Some("01890a5d-ac96-774b-bcce-b302099a8057")
        );
    }

    #[tokio::test]
    async fn a_held_log_lock_is_not_taken_without_waiting() {
        let base = std::env::temp_dir().join(format!("usdcx-try-lock-{}", std::process::id()));
        let held = LogLock::acquire(&base, BURNS_FILE).await.unwrap();
        assert!(LogLock::try_acquire(&base, BURNS_FILE).unwrap().is_none());
        drop(held);
        assert!(LogLock::try_acquire(&base, BURNS_FILE).unwrap().is_some());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn withdrawal_states_read_as_words() {
        for status in [
            BurnStatus::Signed,
            BurnStatus::Committed,
            BurnStatus::Failed,
            BurnStatus::Accepted,
            BurnStatus::Revoked,
            BurnStatus::Reclaimed,
        ] {
            let text = status.describe();
            assert!(
                !text.is_empty() && !text.contains(&format!("{status:?}")),
                "{text}"
            );
        }
        assert_eq!(
            BurnStatus::Committed.describe(),
            "burned on Canton; waiting for Digital Asset's confirmation"
        );
    }

    #[test]
    fn a_request_id_keeps_its_terms() {
        let mut log = BurnLog::default();
        let h1 = cids(&["h1"]);
        log.record_signature(&sig("r1", &h1, "c1")).unwrap();
        log.get_mut("r1").unwrap().status = BurnStatus::Failed;
        let mut other = sig("r1", &h1, "c1");
        other.amount = "11";
        assert!(log.record_signature(&other).is_err());
        let mut other = sig("r1", &h1, "c1");
        other.destination = "0x0000000000000000000000000000000000000001";
        assert!(log.record_signature(&other).is_err());
        assert!(log.record_signature(&sig("r1", &[], "c1")).is_err());
    }

    #[test]
    fn logs_survive_a_reload_and_party_dirs_are_file_names() {
        let base = std::env::temp_dir().join(format!("usdcx-state-{}", std::process::id()));
        let dir = party_dir(&base, "mainnet", "tester::1220ab");
        assert!(dir.ends_with("mainnet/tester__1220ab"));
        let mut log = BurnLog::default();
        log.record_signature(&sig("r1", &cids(&["h1"]), "c1"))
            .unwrap();
        log.save(&dir).unwrap();
        let raw = fs::read_to_string(dir.join(BURNS_FILE)).unwrap();
        assert!(
            raw.contains("\"first_signed_at\": \"2026-11-12T10:00:00Z\""),
            "persisted timestamps must be RFC 3339 strings: {raw}"
        );
        let back = BurnLog::load(&dir).unwrap();
        assert_eq!(back.get("r1").unwrap().status, BurnStatus::Signed);
        assert!(DepositLog::load(&dir).unwrap().deposits.is_empty());
        // Legacy chrono RFC 3339 with fractional seconds and +00:00 offset also deserializes.
        let legacy = r#"{"deposits":[{"id":"d2","amount":"5","depositor":"0x01","signed_here":true,
            "eth_block":5,"ledger_offset":7,"status":"confirmed","created_at":"2026-12-04T10:00:00.123456+00:00"}]}"#;
        let dep: DepositLog = serde_json::from_str(legacy).unwrap();
        assert_eq!(dep.deposits[0].created_at.unix_timestamp(), 1_796_378_400);
        let reserialized = serde_json::to_string(&dep).unwrap();
        assert!(reserialized.contains("2026-12-04T10:00:00.123456Z"), "{reserialized}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn the_state_lives_in_the_agent_folder_and_moves_only_this_partys_state() {
        let root = std::env::temp_dir().join(format!("usdcx-move-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let folder = root.join("agent");
        assert_eq!(default_base(&folder), folder.join("usdcx"));
        assert_eq!(
            legacy_base(Some(OsStr::new("/h"))),
            Some(PathBuf::from("/h/.silvana-agent/usdcx"))
        );
        assert_eq!(legacy_base(None), None);
        let legacy = root.join("home/.silvana-agent/usdcx");
        let mut log = BurnLog::default();
        log.record_signature(&sig("r1", &cids(&["h1"]), "c1"))
            .unwrap();
        log.save(&party_dir(&legacy, "mainnet", "tester::1220ab"))
            .unwrap();
        log.save(&party_dir(&legacy, "mainnet", "other::1220cd"))
            .unwrap();
        let before = fs::read(party_dir(&legacy, "mainnet", "tester::1220ab").join(BURNS_FILE)).unwrap();
        let base = default_base(&folder);
        let dir = settle_party_dir(&base, Some(&legacy), "mainnet", "tester::1220ab").unwrap();
        assert_eq!(dir, party_dir(&base, "mainnet", "tester::1220ab"));
        assert_eq!(BurnLog::load(&dir).unwrap().get("r1").unwrap().status, BurnStatus::Signed);
        assert!(!base.join("mainnet").join("other__1220cd").exists(), "only this party's state");
        assert_eq!(fs::read(party_dir(&legacy, "mainnet", "tester::1220ab").join(BURNS_FILE)).unwrap(), before);
        // Moved once; later runs use it. A state not moved from the old one is refused.
        assert_eq!(settle_party_dir(&base, Some(&legacy), "mainnet", "tester::1220ab").unwrap(), dir);
        fs::create_dir_all(party_dir(&root.join("b"), "mainnet", "other::1220cd")).unwrap();
        let err = settle_party_dir(&root.join("b"), Some(&legacy), "mainnet", "other::1220cd").unwrap_err();
        assert!(format!("{err:#}").contains(&*legacy.to_string_lossy()), "{err:#}");
        // A copy that does not load is refused and removed.
        fs::create_dir_all(party_dir(&legacy, "mainnet", "bad::1220ef")).unwrap();
        fs::write(party_dir(&legacy, "mainnet", "bad::1220ef").join(BURNS_FILE), b"x").unwrap();
        assert!(settle_party_dir(&base, Some(&legacy), "mainnet", "bad::1220ef").is_err());
        assert!(!party_dir(&base, "mainnet", "bad::1220ef").exists());
        assert!(!base.join("mainnet").join("bad__1220ef.migrating").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_agent_folder_holding_the_old_state_uses_it_in_place() {
        let root = std::env::temp_dir().join(format!("usdcx-in-place-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let legacy = root.join("home/.silvana-agent/usdcx");
        let mut log = BurnLog::default();
        log.record_signature(&sig("r1", &cids(&["h1"]), "c1"))
            .unwrap();
        log.save(&party_dir(&legacy, "mainnet", "tester::1220ab"))
            .unwrap();
        let base = default_base(&root.join("home/.silvana-agent"));
        assert_eq!(base, legacy);
        let dir = settle_party_dir(&base, Some(&legacy), "mainnet", "tester::1220ab").unwrap();
        assert_eq!(dir, party_dir(&legacy, "mainnet", "tester::1220ab"));
        assert!(!fs::exists(dir.join(agent_logic::agent_dir::MOVED_FROM_FILE)).unwrap());
        let _ = fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn the_log_lock_is_exclusive() {
        let base = std::env::temp_dir().join(format!("usdcx-lock-{}", std::process::id()));
        let first = LogLock::acquire(&base, BURNS_FILE).await.unwrap();
        // The same process takes a second handle: try_lock reports it held.
        let path = base.join(format!("{BURNS_FILE}.lock"));
        let other = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        assert!(matches!(
            other.try_lock(),
            Err(std::fs::TryLockError::WouldBlock)
        ));
        drop(first);
        assert!(other.try_lock().is_ok());
        let _ = fs::remove_dir_all(&base);
    }
}
