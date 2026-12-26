//! Party records read from a folder on every call; everything else in memory.
//! Ceremony requests are also written to `<records>/ceremonies/<sha256>.json`.

use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use tokio::io::AsyncWriteExt as _;
use signing_gate::gate::{Claim, GateStore, OrderClaim, Reserved};
use signing_gate::local::MemoryStore;
use signing_gate::policy::{Usage, UsageSnapshot};
use signing_gate::record::PartyRecord;
use signing_gate::{Network, PartyId};

const MAX_RECORD_FILES: usize = 64;
const MAX_RECORD_BYTES: u64 = 1024 * 1024;
const CEREMONY_FOLDER: &str = "ceremonies";

/// The reference signer's store; `owner`, the signer's uid, must own the records. Records of
/// other networks than the one it serves count as absent.
pub struct FileStore {
    records: PathBuf,
    owner: u32,
    network: Network,
    memory: MemoryStore,
}

impl FileStore {
    pub fn new(records: PathBuf, owner: u32, network: Network) -> Self {
        Self {
            records,
            owner,
            network,
            memory: MemoryStore::default(),
        }
    }

    /// The folder ceremony requests are written to.
    pub fn ceremonies(&self) -> PathBuf {
        self.records.join(CEREMONY_FOLDER)
    }
}

/// Refuses a record folder, or a `ceremonies/` in it, that `owner` does not hold alone.
pub fn ensure_records(dir: &Path, owner: u32) -> Result<()> {
    let meta = std::fs::symlink_metadata(dir).with_context(|| format!("record folder {}", dir.display()))?;
    ensure!(meta.is_dir(), "record folder {} is not a folder", dir.display());
    crate::ensure_owned(dir, &meta, owner, "record folder")?;
    let ceremonies = dir.join(CEREMONY_FOLDER);
    match std::fs::symlink_metadata(&ceremonies) {
        Ok(meta) => {
            ensure!(meta.is_dir(), "{} is not a folder", ceremonies.display());
            crate::ensure_owned(&ceremonies, &meta, owner, "ceremony folder")
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e).with_context(|| format!("ceremony folder {}", ceremonies.display())),
    }
}

/// The one record in `dir` for the party on the network; the folder and the records must be
/// `owner`'s alone.
pub async fn find_record(dir: &Path, owner: u32, network: Network, party: &PartyId) -> Result<Option<PartyRecord>> {
    find_record_where(dir, owner, network, |record| record.party_id == party.as_str()).await
}

/// The one record in `dir` on the network whose `lp_id` is `lp`.
pub async fn find_record_for_lp(dir: &Path, owner: u32, network: Network, lp: &str) -> Result<Option<PartyRecord>> {
    find_record_where(dir, owner, network, |record| record.lp_id == lp).await
}

async fn find_record_where(
    dir: &Path,
    owner: u32,
    network: Network,
    wanted: impl Fn(&PartyRecord) -> bool,
) -> Result<Option<PartyRecord>> {
    let meta = tokio::fs::symlink_metadata(dir)
        .await
        .with_context(|| format!("record folder {}", dir.display()))?;
    ensure!(meta.is_dir(), "record folder {} is not a folder", dir.display());
    crate::ensure_owned(dir, &meta, owner, "record folder")?;
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .with_context(|| format!("record folder {}", dir.display()))?;
    let mut found = None;
    let mut count = 0usize;
    let mut lps: Vec<String> = Vec::new();
    while let Some(entry) = entries.next_entry().await? {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("json") {
            continue;
        }
        let meta = tokio::fs::symlink_metadata(&path).await?;
        if !meta.is_file() {
            continue;
        }
        count = count.checked_add(1).ok_or_else(|| anyhow!("too many records"))?;
        ensure!(count <= MAX_RECORD_FILES, "more than {MAX_RECORD_FILES} records in {}", dir.display());
        crate::ensure_owned(&path, &meta, owner, "record")?;
        ensure!(meta.len() <= MAX_RECORD_BYTES, "record {} is too large", path.display());
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("record {}", path.display()))?;
        let record = PartyRecord::from_json(&text).with_context(|| format!("record {}", path.display()))?;
        if record.network().ok() != Some(network) {
            continue;
        }
        lps.push(record.lp_id.clone());
        if wanted(&record) {
            ensure!(found.is_none(), "two records in {} for one party or LP", dir.display());
            found = Some(record);
        }
    }
    // A token names an LP, so the record found must be the one of its LP
    if let Some(record) = &found {
        ensure!(lps.iter().filter(|lp| **lp == record.lp_id).count() == 1, "two records in {} for one LP", dir.display());
    }
    Ok(found)
}

impl GateStore for FileStore {
    fn party_record(
        &self,
        network: Network,
        party: &PartyId,
    ) -> impl Future<Output = Result<Option<PartyRecord>>> + Send {
        let served = network == self.network;
        let found = find_record(&self.records, self.owner, network, party);
        async move { if served { found.await } else { Ok(None) } }
    }

    fn claim(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        body_sha384: [u8; 48],
        now_micros: i64,
    ) -> impl Future<Output = Result<Claim>> + Send {
        self.memory.claim(party, request_id, body_sha384, now_micros)
    }

    fn unclaim(&self, party: &PartyId, request_id: [u8; 16]) -> impl Future<Output = Result<()>> + Send {
        self.memory.unclaim(party, request_id)
    }

    fn finish(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        response: &[u8],
    ) -> impl Future<Output = Result<()>> + Send {
        self.memory.finish(party, request_id, response)
    }

    fn usage(
        &self,
        party: &PartyId,
        now_micros: i64,
    ) -> impl Future<Output = Result<(UsageSnapshot, u64)>> + Send {
        self.memory.usage(party, now_micros)
    }

    fn reserve(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        version: u64,
        usage: &Usage,
        now_micros: i64,
    ) -> impl Future<Output = Result<Reserved>> + Send {
        self.memory.reserve(party, request_id, version, usage, now_micros)
    }

    fn release(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        usage: &Usage,
        reserved_at_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send {
        self.memory.release(party, request_id, usage, reserved_at_micros)
    }

    fn claim_order(
        &self,
        party: &PartyId,
        order_id: [u8; 16],
        transaction_hash: &[u8],
        now_micros: i64,
    ) -> impl Future<Output = Result<OrderClaim>> + Send {
        self.memory.claim_order(party, order_id, transaction_hash, now_micros)
    }

    fn signed_transaction(
        &self,
        party: &PartyId,
        transaction_id: &str,
        now_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send {
        self.memory.signed_transaction(party, transaction_id, now_micros)
    }

    fn transaction_signed_at(
        &self,
        party: &PartyId,
        transaction_id: &str,
    ) -> impl Future<Output = Result<Option<i64>>> + Send {
        self.memory.transaction_signed_at(party, transaction_id)
    }

    fn put_ceremony(
        &self,
        party: &PartyId,
        request_sha256: &str,
        request_json: &[u8],
        now_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send {
        let folder = self.ceremonies();
        let path = folder.join(format!("{request_sha256}.json"));
        let temp = folder.join(format!(".{request_sha256}.{now_micros}.tmp"));
        let owner = self.owner;
        let kept = self.memory.put_ceremony(party, request_sha256, request_json, now_micros);
        let bytes = request_json.to_vec();
        async move {
            ensure!(
                request_sha256.len() == 64 && request_sha256.bytes().all(|b| b.is_ascii_hexdigit()),
                "a ceremony digest is not hex"
            );
            write_whole(&folder, &temp, &path, &bytes, owner)
                .await
                .with_context(|| format!("ceremony request {}", path.display()))?;
            kept.await
        }
    }
}

/// Writes `bytes` to `path` whole or not at all: a synced 0600 file `temp` renamed in place, in a
/// 0700 folder that `owner` holds alone.
async fn write_whole(folder: &Path, temp: &Path, path: &Path, bytes: &[u8], owner: u32) -> Result<()> {
    if let Err(e) = tokio::fs::DirBuilder::new().mode(0o700).create(folder).await {
        ensure!(e.kind() == std::io::ErrorKind::AlreadyExists, "ceremony folder {}: {e}", folder.display());
    }
    let meta = tokio::fs::symlink_metadata(folder).await?;
    ensure!(meta.is_dir(), "{} is not a folder", folder.display());
    crate::ensure_owned(folder, &meta, owner, "ceremony folder")?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(temp)
        .await?;
    let written = async {
        file.write_all(bytes).await?;
        file.sync_all().await
    }
    .await;
    drop(file);
    let placed = match written {
        Ok(()) => tokio::fs::rename(temp, path).await,
        Err(e) => Err(e),
    };
    if placed.is_err() {
        let _ = tokio::fs::remove_file(temp).await;
    }
    placed?;
    tokio::fs::File::open(folder).await?.sync_all().await?;
    Ok(())
}
