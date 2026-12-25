//! Process-wide bounded JWT cache keyed by `(AgentKey, claims shape, control head, session_id)`.
//!
//! Ensures every worker, stream, error reporter, and RPC client sharing a party key
//! reuses the same fresh bearer JWT until `expires_at - refresh_margin`, collapsing
//! redundant signing across concurrent tasks while immediately invalidating on
//! control-head advances or session rotations.

use std::collections::{BTreeMap, HashMap};
use std::sync::{LazyLock, Mutex};

use agent_control::{AgentKey, HeadRef};

/// Maximum cached JWT entries per party key (bounds memory even with dynamic audiences).
const MAX_ENTRIES_PER_KEY: usize = 256;

/// Cache key capturing every claim/header input that alters the minted JWT.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct TokenCacheKey {
    pub sub: String,
    pub role: String,
    pub audience: Option<String>,
    pub node_name: Option<String>,
    pub venue_branch: Option<String>,
    pub ctl_seq: Option<u64>,
    pub ctl_head: Option<String>,
    /// Active session ID, or `None` for legacy party-key JWK tokens.
    pub session_id: Option<String>,
    pub ttl_secs: u64,
}

impl TokenCacheKey {
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn new(
        sub: &str,
        role: &str,
        audience: Option<&str>,
        node_name: Option<&str>,
        venue_branch: Option<&str>,
        head: Option<&HeadRef>,
        session_id: Option<&str>,
        ttl_secs: u64,
    ) -> Self {
        Self {
            sub: sub.to_string(),
            role: role.to_string(),
            audience: audience.map(ToString::to_string),
            node_name: node_name.map(ToString::to_string),
            venue_branch: venue_branch.filter(|b| !b.is_empty()).map(ToString::to_string),
            ctl_seq: head.map(|h| h.seq),
            ctl_head: head.map(|h| h.hash.to_string()),
            session_id: session_id.map(ToString::to_string),
            ttl_secs,
        }
    }
}

#[derive(Clone, Debug)]
struct CachedJwt {
    token: String,
    issued_at: u64,
    expires_at: u64,
}

/// Proactive refresh margin: `(ttl_secs / 6).min(300)` (e.g., 150 s for a 900 s session JWT,
/// 300 s for a 3600 s token, 10 s for a 60 s token).
pub fn refresh_margin_secs(ttl_secs: u64) -> u64 {
    (ttl_secs / 6).min(300)
}

static TOKEN_CACHE: LazyLock<Mutex<BTreeMap<AgentKey, HashMap<TokenCacheKey, CachedJwt>>>> =
    LazyLock::new(|| Mutex::new(BTreeMap::new()));

/// Return a cached JWT if it is valid at `now` and outside its refresh margin.
///
/// Computes the margin from the entry's actual lifetime (`expires_at - issued_at`)
/// rather than the caller's nominal TTL so tokens clamped near a session's `expires_at`
/// stay cached for 5/6 of their remaining window instead of re-signing on every RPC.
pub(crate) fn get_fresh(
    agent_key: &AgentKey,
    key: &TokenCacheKey,
    now: u64,
) -> Option<String> {
    let guard = crate::sync::lock(&TOKEN_CACHE);
    let map = guard.get(agent_key)?;
    let entry = map.get(key)?;
    // Do not return tokens minted in the future relative to a test clock.
    if now < entry.issued_at {
        return None;
    }
    let actual_ttl = entry.expires_at.saturating_sub(entry.issued_at);
    let margin = refresh_margin_secs(actual_ttl);
    if now.saturating_add(margin) < entry.expires_at {
        Some(entry.token.clone())
    } else {
        None
    }
}

/// Insert a freshly signed JWT into the process-wide cache.
pub(crate) fn put(
    agent_key: &AgentKey,
    key: TokenCacheKey,
    token: String,
    issued_at: u64,
    expires_at: u64,
) {
    let mut guard = crate::sync::lock(&TOKEN_CACHE);
    let map = guard.entry(agent_key.clone()).or_default();
    if map.len() >= MAX_ENTRIES_PER_KEY {
        map.retain(|_, v| v.expires_at > issued_at);
        if map.len() >= MAX_ENTRIES_PER_KEY {
            map.clear();
        }
    }
    map.insert(
        key,
        CachedJwt {
            token,
            issued_at,
            expires_at,
        },
    );
}

/// Drop all cached JWTs for `agent_key` (called on session rotation/revocation).
pub fn invalidate_for_key(agent_key: &AgentKey) {
    let mut guard = crate::sync::lock(&TOKEN_CACHE);
    guard.remove(agent_key);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clamped_session_jwt_stays_cached_for_five_sixths_of_actual_ttl() {
        let key = AgentKey::Ed25519(test_keys::dummy::<32>("token_cache.clamped"));
        invalidate_for_key(&key);
        let cache_key = TokenCacheKey::new(
            "party::1",
            "trader",
            None,
            Some("node"),
            None,
            None,
            Some("sid-clamped"),
            900,
        );
        // Nominal TTL is 900s, but session only had 120s left -> clamped expires_at = 1120.
        put(&key, cache_key.clone(), "clamped.jwt.sig".to_string(), 1000, 1120);
        // Actual TTL = 120s -> margin = 20s -> fresh at t = 1099, stale at t = 1100.
        assert_eq!(get_fresh(&key, &cache_key, 1000).as_deref(), Some("clamped.jwt.sig"));
        assert_eq!(get_fresh(&key, &cache_key, 1099).as_deref(), Some("clamped.jwt.sig"));
        assert_eq!(get_fresh(&key, &cache_key, 1100), None);
        invalidate_for_key(&key);
    }
}
