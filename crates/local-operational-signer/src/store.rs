//! Party records read from a folder on every call; everything else in memory.
//! Ceremony requests are also written to `<records>/ceremonies/<sha256>.json`.

use std::future::Future;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow, ensure};
use signing_gate::gate::{Claim, GateStore, Reserved};
use signing_gate::local::MemoryStore;
use signing_gate::policy::{Usage, UsageSnapshot};
use signing_gate::record::PartyRecord;
use signing_gate::{Network, PartyId};

const MAX_RECORD_FILES: usize = 64;
const MAX_RECORD_BYTES: u64 = 1024 * 1024;

/// The reference signer's store.
pub struct FileStore {
    records: PathBuf,
    memory: MemoryStore,
}

impl FileStore {
    pub fn new(records: PathBuf) -> Self {
        Self {
            records,
            memory: MemoryStore::default(),
        }
    }

    /// The folder ceremony requests are written to.
    pub fn ceremonies(&self) -> PathBuf {
        self.records.join("ceremonies")
    }
}

/// The one record in `dir` for the party on the network.
pub async fn find_record(dir: &Path, network: Network, party: &PartyId) -> Result<Option<PartyRecord>> {
    let mut entries = tokio::fs::read_dir(dir)
        .await
        .with_context(|| format!("record folder {}", dir.display()))?;
    let mut found = None;
    let mut count = 0usize;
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
        ensure!(meta.len() <= MAX_RECORD_BYTES, "record {} is too large", path.display());
        let text = tokio::fs::read_to_string(&path)
            .await
            .with_context(|| format!("record {}", path.display()))?;
        let record = PartyRecord::from_json(&text).with_context(|| format!("record {}", path.display()))?;
        if record.party_id == party.as_str() && record.network().ok() == Some(network) {
            ensure!(found.is_none(), "two records in {} for one party", dir.display());
            found = Some(record);
        }
    }
    Ok(found)
}

impl GateStore for FileStore {
    fn party_record(
        &self,
        network: Network,
        party: &PartyId,
    ) -> impl Future<Output = Result<Option<PartyRecord>>> + Send {
        find_record(&self.records, network, party)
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
        let kept = self.memory.put_ceremony(party, request_sha256, request_json, now_micros);
        let bytes = request_json.to_vec();
        async move {
            ensure!(
                request_sha256.len() == 64 && request_sha256.bytes().all(|b| b.is_ascii_hexdigit()),
                "a ceremony digest is not hex"
            );
            tokio::fs::create_dir_all(&folder)
                .await
                .with_context(|| format!("ceremony folder {}", folder.display()))?;
            tokio::fs::write(&path, &bytes)
                .await
                .with_context(|| format!("ceremony request {}", path.display()))?;
            kept.await
        }
    }
}
