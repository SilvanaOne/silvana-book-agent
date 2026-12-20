//! Who may use the agents' store on the reference signer: a caller whose bearer token hashes to
//! a line of `<records>/store-tokens/<network>/<party folder>` (SHA-256, hex), for a party with a record.

use std::fs::Metadata;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;

use agent_store::dir::party_folder;
use agent_store::server::Authorize;
use agent_store::{Scope, StoreCode, StoreError};
use sha2::{Digest as _, Sha256};
use signing_gate::{Network, PartyId};
use tokio::io::AsyncReadExt as _;

/// The token file's largest size: a few hundred tokens.
const MAX_TOKEN_FILE: u64 = 64 * 1024;
/// The most token files a network's folder may hold.
const MAX_PARTIES: usize = 256;
/// The networks a record may name.
const NETWORKS: [&str; 2] = ["devnet", "mainnet"];
const TOKENS: &str = "store-tokens";

pub struct TokenAuthorize {
    records: PathBuf,
    owner: u32,
}

fn denied() -> StoreError {
    StoreError::new(StoreCode::Denied, "a scope the token does not grant")
}

fn unauthenticated() -> StoreError {
    StoreError::new(StoreCode::Unauthenticated, "a token no party lists")
}

fn unavailable(what: &str) -> StoreError {
    StoreError::new(StoreCode::Unavailable, what.to_string())
}

fn hash(token: &str) -> String {
    hex::encode(Sha256::digest(token.as_bytes()))
}

impl TokenAuthorize {
    pub fn new(records: PathBuf, owner: u32) -> Self {
        Self { records, owner }
    }

    fn token_file_ok(&self, meta: &Metadata) -> bool {
        meta.is_file() && meta.len() <= MAX_TOKEN_FILE && meta.uid() == self.owner && meta.mode() & 0o077 == 0
    }

    /// Whether the folders on the way to a network's token files are the signer's alone.
    async fn folders_owned(&self, network: &str) -> bool {
        let top = self.records.join(TOKENS);
        for dir in [top.clone(), top.join(network)] {
            match tokio::fs::symlink_metadata(&dir).await {
                Ok(meta) if meta.is_dir() && crate::ensure_owned(&dir, &meta, self.owner, "token folder").is_ok() => {}
                _ => return false,
            }
        }
        true
    }

    /// The token hashes the admin listed for the scope, if the file and its folders are the
    /// signer's alone; the file is checked again once open.
    async fn hashes(&self, scope: &Scope) -> Option<Vec<String>> {
        let name = party_folder(scope.party()).ok()?;
        if !self.folders_owned(scope.network()).await {
            return None;
        }
        let path = self.records.join(TOKENS).join(scope.network()).join(name);
        let before = tokio::fs::symlink_metadata(&path).await.ok()?;
        if !self.token_file_ok(&before) {
            return None;
        }
        let file = tokio::fs::File::open(&path).await.ok()?;
        let opened = file.metadata().await.ok()?;
        if !self.token_file_ok(&opened) || opened.dev() != before.dev() || opened.ino() != before.ino() {
            return None;
        }
        let mut text = String::new();
        file.take(MAX_TOKEN_FILE.saturating_add(1)).read_to_string(&mut text).await.ok()?;
        if u64::try_from(text.len()).unwrap_or(u64::MAX) > MAX_TOKEN_FILE {
            return None;
        }
        Some(text.lines().map(|l| l.trim().to_ascii_lowercase()).filter(|l| !l.is_empty() && !l.starts_with('#')).collect())
    }

    /// The scopes with a token file in a network's folder; too many, or a folder that cannot be
    /// read, refuses.
    async fn listed_scopes(&self, network: &str) -> Result<Vec<Scope>, StoreError> {
        let mut entries = match tokio::fs::read_dir(self.records.join(TOKENS).join(network)).await {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(_) => return Err(unavailable("token folder")),
        };
        let mut scopes = Vec::new();
        loop {
            match entries.next_entry().await {
                Ok(Some(entry)) => {
                    let party = entry
                        .file_name()
                        .to_str()
                        .and_then(|name| hex::decode(name).ok())
                        .and_then(|bytes| String::from_utf8(bytes).ok());
                    let Some(scope) = party.and_then(|party| Scope::new(network, &party).ok()) else {
                        continue;
                    };
                    scopes.push(scope);
                    if scopes.len() > MAX_PARTIES {
                        return Err(unavailable("too many token files"));
                    }
                }
                Ok(None) => return Ok(scopes),
                Err(_) => return Err(unavailable("token folder")),
            }
        }
    }

    /// Every scope whose token file lists the hash.
    async fn listing(&self, presented: &str) -> Result<Vec<Scope>, StoreError> {
        let mut found = Vec::new();
        for network in NETWORKS {
            for scope in self.listed_scopes(network).await? {
                if self.hashes(&scope).await.is_some_and(|hashes| hashes.iter().any(|h| h == presented)) {
                    found.push(scope);
                }
            }
        }
        Ok(found)
    }
}

impl Authorize for TokenAuthorize {
    /// The one party whose token file lists this token; a token listed for two is refused.
    async fn own_scope(&self, bearer: Option<&str>) -> Result<Scope, StoreError> {
        let token = bearer.ok_or_else(unauthenticated)?;
        let mut found = self.listing(&hash(token)).await?;
        let scope = match (found.pop(), found.is_empty()) {
            (Some(scope), true) => scope,
            _ => return Err(unauthenticated()),
        };
        self.authorize(Some(token), &scope).await?;
        Ok(scope)
    }

    async fn authorize(&self, bearer: Option<&str>, scope: &Scope) -> Result<(), StoreError> {
        let token = bearer.ok_or_else(unauthenticated)?;
        let presented = hash(token);
        if !self.hashes(scope).await.is_some_and(|hashes| hashes.contains(&presented)) {
            let anywhere = !self.listing(&presented).await?.is_empty();
            return Err(if anywhere { denied() } else { unauthenticated() });
        }
        let (Ok(network), Ok(party)) = (Network::parse(scope.network()), PartyId::parse(scope.party())) else {
            return Err(denied());
        };
        match crate::store::find_record(&self.records, self.owner, network, &party).await {
            Ok(Some(_)) => Ok(()),
            _ => Err(denied()),
        }
    }
}
