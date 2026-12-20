//! Who may use the agents' store on the reference signer: a caller whose bearer token hashes to
//! a line of `<records>/store-tokens/<network>/<party>` (SHA-256, hex), for a party with a record.

use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;

use agent_store::server::Authorize;
use agent_store::{Scope, StoreCode, StoreError};
use sha2::{Digest as _, Sha256};
use signing_gate::{Network, PartyId};

/// The token file's largest size: a few hundred tokens.
const MAX_TOKEN_FILE: u64 = 64 * 1024;
/// The most token files read per network when a token looks for its own scope.
const MAX_PARTIES: usize = 256;
/// The networks a record may name.
const NETWORKS: [&str; 2] = ["devnet", "mainnet"];

pub struct TokenAuthorize {
    records: PathBuf,
    owner: u32,
}

impl TokenAuthorize {
    pub fn new(records: PathBuf, owner: u32) -> Self {
        Self { records, owner }
    }

    /// The token hashes the admin listed for the scope, if the file is the signer's alone.
    async fn hashes(&self, scope: &Scope) -> Option<Vec<String>> {
        let path = self.records.join("store-tokens").join(scope.network()).join(scope.party());
        let meta = tokio::fs::symlink_metadata(&path).await.ok()?;
        if !meta.is_file() || meta.len() > MAX_TOKEN_FILE || meta.uid() != self.owner || meta.mode() & 0o077 != 0 {
            return None;
        }
        let text = tokio::fs::read_to_string(&path).await.ok()?;
        Some(text.lines().map(|l| l.trim().to_ascii_lowercase()).filter(|l| !l.is_empty() && !l.starts_with('#')).collect())
    }
}

fn denied() -> StoreError {
    StoreError::new(StoreCode::Denied, "no record for the scope")
}

fn unauthenticated() -> StoreError {
    StoreError::new(StoreCode::Unauthenticated, "the token is not listed for the scope")
}

impl Authorize for TokenAuthorize {
    /// The one party whose token file lists this token; a token listed for two is refused.
    async fn own_scope(&self, bearer: Option<&str>) -> Result<Scope, StoreError> {
        let token = bearer.ok_or_else(unauthenticated)?;
        let presented = hex::encode(Sha256::digest(token.as_bytes()));
        let mut found: Option<Scope> = None;
        for network in NETWORKS {
            let Ok(mut entries) = tokio::fs::read_dir(self.records.join("store-tokens").join(network)).await else {
                continue;
            };
            let mut read = 0usize;
            while let Ok(Some(entry)) = entries.next_entry().await {
                read = read.saturating_add(1);
                if read > MAX_PARTIES {
                    break;
                }
                let Some(scope) = entry.file_name().to_str().and_then(|party| Scope::new(network, party).ok()) else {
                    continue;
                };
                if self.hashes(&scope).await.is_some_and(|hashes| hashes.contains(&presented)) {
                    if found.is_some() {
                        return Err(unauthenticated());
                    }
                    found = Some(scope);
                }
            }
        }
        let scope = found.ok_or_else(unauthenticated)?;
        self.authorize(Some(token), &scope).await?;
        Ok(scope)
    }

    async fn authorize(&self, bearer: Option<&str>, scope: &Scope) -> Result<(), StoreError> {
        let token = bearer.ok_or_else(unauthenticated)?;
        let (Ok(network), Ok(party)) = (Network::parse(scope.network()), PartyId::parse(scope.party())) else {
            return Err(denied());
        };
        if !matches!(crate::store::find_record(&self.records, self.owner, network, &party).await, Ok(Some(_))) {
            return Err(denied());
        }
        let presented = hex::encode(Sha256::digest(token.as_bytes()));
        match self.hashes(scope).await {
            Some(hashes) if hashes.contains(&presented) => Ok(()),
            _ => Err(unauthenticated()),
        }
    }
}
