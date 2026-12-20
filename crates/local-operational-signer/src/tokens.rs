//! The token every caller presents: an ML-DSA-65 JWT under the signer's ring, for its network and
//! host role. It names an LP, which calls as `<lp>-signer`, the `caller` its record names.

use std::fs;
use std::io::Read as _;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_store::token::{self, Revocations, Ring, Verified};
use anyhow::{Context, Result, ensure};
use signing_gate::Network;

/// The largest ring file read.
const MAX_RING_FILE: u64 = 64 * 1024;

/// What a caller's token must be.
#[derive(Clone, Debug)]
pub struct TokenRules {
    pub ring: Ring,
    pub revoked: Revocations,
    /// The network this signer serves: the token's audience, and the only records it reads.
    pub network: Network,
    /// The host role every token must name: this signer's.
    pub host_role: String,
}

impl TokenRules {
    pub fn new(ring: Ring, revoked: Revocations, network: Network, host_role: &str) -> Result<Self> {
        ensure!(token::is_host_role(host_role), "the host role is lp-host-NN, with 2 to 4 digits");
        Ok(Self {
            ring,
            revoked,
            network,
            host_role: host_role.to_owned(),
        })
    }

    /// The bearer's token checked; a refusal's reason is for the log only.
    pub fn check(&self, bearer: Option<&str>) -> std::result::Result<Verified, String> {
        let token = bearer.ok_or_else(|| "no token".to_string())?;
        let audience = token::audience(self.network.as_str());
        let verified =
            token::verify(token, &self.ring, &self.revoked, &audience, now_secs()).map_err(|e| format!("{e:#}"))?;
        if verified.host_role != self.host_role {
            return Err(format!("the token {} is for {}", verified.kid, verified.host_role));
        }
        Ok(verified)
    }
}

/// The principal an LP's token calls as.
pub fn principal(lp: &str) -> String {
    format!("{lp}-signer")
}

/// The ring file: `<ring>=<base64url SHA-256>` lines and `#` comments, written by the signer's
/// user alone.
pub fn read_ring(path: &Path, owner: u32) -> Result<Ring> {
    let meta = fs::symlink_metadata(path).with_context(|| format!("ring file {}", path.display()))?;
    ensure!(meta.is_file(), "ring file {} is not a file", path.display());
    crate::ensure_owned(path, &meta, owner, "ring file")?;
    ensure!(meta.len() <= MAX_RING_FILE, "ring file {} is too large", path.display());
    let mut text = String::new();
    fs::File::open(path)
        .with_context(|| format!("ring file {}", path.display()))?
        .take(MAX_RING_FILE)
        .read_to_string(&mut text)
        .with_context(|| format!("ring file {}", path.display()))?;
    let entries: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')).collect();
    Ring::parse(&entries.join(","))
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}
