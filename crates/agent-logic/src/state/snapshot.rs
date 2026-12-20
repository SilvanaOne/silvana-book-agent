//! The agent's snapshot in its store: the state's JSON in parts under one generation, published
//! by the head, so a save cut short leaves the previous snapshot whole.

use std::path::PathBuf;

use agent_store::MAX_VALUE;
use anyhow::{Result, anyhow, ensure};
use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use tracing::{info, warn};

use super::{STATE_VERSION, SavedState, delete_state, load_state, save_state};
use crate::store::{Expect, StateKey, StoreError, StoreHandle};

const HEAD: &str = "agent-state/head.json";
const PREFIX: &str = "agent-state/";
/// At most this many parts of the store's largest value.
pub const MAX_PARTS: usize = 8;

/// Which generation is current, and what its parts add up to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Head {
    generation: u64,
    parts: usize,
    bytes: usize,
    sha256: String,
}

/// Where the agent's snapshot lives: today's file, or the agent's store.
#[derive(Clone, Debug)]
pub enum Snapshot {
    File(PathBuf),
    Store(StoreHandle),
}

impl Snapshot {
    /// The saved state, if any. A corrupt one is a warning and none, as for the file; a store
    /// that cannot be read is an error, never "no state".
    pub fn load(&self) -> Result<Option<SavedState>> {
        match self {
            Self::File(path) => Ok(load_state(path)),
            Self::Store(handle) => load_parts(handle),
        }
    }

    /// Replaces the snapshot; it blocks, so call it from a blocking thread.
    pub fn save(&self, state: &SavedState) -> Result<()> {
        match self {
            Self::File(path) => save_state(path, state),
            Self::Store(handle) => save_parts(handle, state, MAX_VALUE, MAX_PARTS),
        }
    }

    /// Removes the snapshot the agent started from; a failure is a warning, as for the file.
    pub fn delete(&self) {
        match self {
            Self::File(path) => delete_state(path),
            Self::Store(handle) => {
                if let Err(e) = delete_parts(handle) {
                    warn!(error = %format!("{e:#}"), "The snapshot was not removed from the store");
                }
            }
        }
    }
}

fn key(text: &str) -> Result<StateKey> {
    StateKey::new(text).map_err(|e| anyhow!("{text}: {}", e.code()))
}

fn part_key(generation: u64, n: usize) -> Result<StateKey> {
    key(&format!("{PREFIX}{generation}/{n}"))
}

fn refused(what: &str, e: &StoreError) -> anyhow::Error {
    anyhow!("the store refused {what} ({})", e.code())
}

/// The generation a part's key names; the head names none.
fn generation_of(key: &str) -> Option<u64> {
    let (generation, _) = key.strip_prefix(PREFIX)?.split_once('/')?;
    generation.parse().ok()
}

fn save_parts(handle: &StoreHandle, state: &SavedState, part_size: usize, max_parts: usize) -> Result<()> {
    let json = serde_json::to_vec(state)?;
    let parts: Vec<&[u8]> = json.chunks(part_size.max(1)).collect();
    ensure!(
        parts.len() <= max_parts,
        "the snapshot is {} bytes, more than the store keeps ({max_parts} parts of {part_size} bytes)",
        json.len()
    );
    let head_key = key(HEAD)?;
    let current = handle.get_blocking(&head_key).map_err(|e| refused("the snapshot's head", &e))?;
    let keys = handle.list_blocking(PREFIX).map_err(|e| refused("the snapshot's parts", &e))?;
    let newest = keys.iter().filter_map(|k| generation_of(k.as_str())).max().unwrap_or(0);
    let published = current.as_ref().and_then(|item| serde_json::from_slice::<Head>(&item.value).ok()).map_or(0, |h| h.generation);
    let generation = newest.max(published).checked_add(1).ok_or_else(|| anyhow!("snapshot generations ran out"))?;
    for (n, part) in parts.iter().enumerate() {
        handle.put_blocking(&part_key(generation, n)?, part, &Expect::Absent).map_err(|e| refused("a snapshot part", &e))?;
    }
    let head = Head { generation, parts: parts.len(), bytes: json.len(), sha256: hex::encode(Sha256::digest(&json)) };
    let expect = current.map_or(Expect::Absent, |item| Expect::Version(item.version));
    handle.put_blocking(&head_key, &serde_json::to_vec(&head)?, &expect).map_err(|e| refused("the snapshot's head", &e))?;
    for old in keys.iter().filter(|k| generation_of(k.as_str()).is_some_and(|g| g != generation)) {
        if let Err(e) = handle.delete_blocking(old, &Expect::Any) {
            warn!(code = %e.code(), "An old snapshot part was not removed; the next save removes it");
        }
    }
    info!(bytes = head.bytes, parts = head.parts, "State saved to the store");
    Ok(())
}

fn load_parts(handle: &StoreHandle) -> Result<Option<SavedState>> {
    let Some(item) = handle.get_blocking(&key(HEAD)?).map_err(|e| refused("the snapshot's head", &e))? else {
        return Ok(None);
    };
    let head: Head = match serde_json::from_slice(&item.value) {
        Ok(head) => head,
        Err(e) => {
            warn!("The snapshot's head in the store does not parse ({e}); starting without it");
            return Ok(None);
        }
    };
    if head.parts == 0 || head.parts > MAX_PARTS || head.bytes > MAX_PARTS.saturating_mul(MAX_VALUE) {
        warn!(parts = head.parts, bytes = head.bytes, "The snapshot's head in the store is out of range; starting without it");
        return Ok(None);
    }
    let mut json = Vec::with_capacity(head.bytes);
    for n in 0..head.parts {
        match handle.get_blocking(&part_key(head.generation, n)?).map_err(|e| refused("a snapshot part", &e))? {
            Some(part) => json.extend_from_slice(&part.value),
            None => {
                warn!(generation = head.generation, part = n, "A snapshot part is missing in the store; starting without it");
                return Ok(None);
            }
        }
    }
    if json.len() != head.bytes || hex::encode(Sha256::digest(&json)) != head.sha256 {
        warn!(generation = head.generation, "The snapshot's parts do not match its head; starting without it");
        return Ok(None);
    }
    match serde_json::from_slice::<SavedState>(&json) {
        Ok(state) if state.version == STATE_VERSION => {
            info!(
                "Loaded state from the store (saved at {}, {} completed, {} rejected, {} orders)",
                state.saved_at,
                state.completed_proposals.len(),
                state.rejected_proposals.len(),
                state.orders.len(),
            );
            Ok(Some(state))
        }
        Ok(state) => {
            warn!("State in the store has version {} != expected {}, ignoring", state.version, STATE_VERSION);
            Ok(None)
        }
        Err(e) => {
            warn!("State in the store does not parse ({e}); starting without it");
            Ok(None)
        }
    }
}

fn delete_parts(handle: &StoreHandle) -> Result<()> {
    handle.delete_blocking(&key(HEAD)?, &Expect::Any).map_err(|e| refused("the snapshot's head", &e))?;
    for part in handle.list_blocking(PREFIX).map_err(|e| refused("the snapshot's parts", &e))? {
        handle.delete_blocking(&part, &Expect::Any).map_err(|e| refused("a snapshot part", &e))?;
    }
    info!("Deleted the snapshot from the store");
    Ok(())
}

#[cfg(test)]
mod tests;
