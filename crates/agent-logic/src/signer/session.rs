//! 1-hour post-quantum (`ML-DSA-65`) delegated session manager.
//!
//! Generates an ephemeral in-memory FIPS-204 `ML-DSA-65` keypair (`Zeroizing` seed,
//! never written to disk), signs one 1-hour `scheme=silvana.agent-session.v1` certificate
//! with the agent's root party key, registers it with `AgentSessionService::OpenSession`,
//! and proactively rotates it ~10 minutes before expiry.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, LazyLock, Mutex, RwLock};
use std::time::{Duration, Instant};

use agent_control::AgentKey;
use anyhow::{Context, Result, anyhow, bail, ensure};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use fips204::ml_dsa_65;
use fips204::traits::{KeyGen as _, SerDes as _, Signer as _};
use message_signing::agent_session::{
    CompositeSessionCert, MAX_SESSION_TTL_SECS, OperationalKeyCert, RootRotationLink, SessionCert,
    SessionScopes, SignedRootRotationLink, VerifiedSessionCert, build_session_cert_canonical,
    canonical_order_v2, compute_session_id, encode_root_link_signatures,
    parse_and_verify_session_cert,
};
use message_signing::{MessageSignatureData, PartyPublicKey, sign_canonical_ml_dsa_65};
use orderbook_proto::orderbook::agent_session_service_client::AgentSessionServiceClient;
use orderbook_proto::orderbook::{AgentSessionCredential, OpenSessionRequest};
use rand::TryRng;
use serde::{Deserialize, Serialize};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};
use zeroize::Zeroizing;

use super::{AgentSigner, OrderToSign, SignedOrder, token_cache};
use crate::shutdown::{Shutdown, ShutdownWatcher};
use crate::store::{Expect, StoreCode, StoreHandle, lease};
use crate::transport::{self, ChannelOpts};

/// Env var selecting agent session authentication mode (`auto` | `legacy` | `session`).
pub const AUTH_MODE_ENV: &str = "SILVANA_AGENT_AUTH_MODE";
/// Refusal code returned by `orderbook-rpc` when a `sid` is unknown or evicted.
pub const UNKNOWN_AGENT_SESSION_CODE: &str = "4185";
/// Rotate session certificate 600 s (+ 0..60 s jitter) before expiry.
const ROTATION_LEAD_SECS: u64 = 600;
const ROTATION_JITTER_SECS: u64 = 60;
/// Prune archived public session certs older than 7 days past expiry when unreferenced.
const ARCHIVE_RETENTION_SECS: u64 = 7 * 24 * 3600;
/// Cooldown after a pre-migration / `AGENT_SESSIONS_ENABLED=false` fallback in `auto` mode.
const FALLBACK_COOLDOWN: Duration = Duration::from_secs(120);
/// Minimum interval between emergency fresh party-key session mints on `4185` recovery.
const FRESH_MINT_COOLDOWN: Duration = Duration::from_secs(30);
/// The same with a remote signer, whose record caps session certificates per hour.
const REMOTE_FRESH_MINT_COOLDOWN: Duration = Duration::from_secs(300);

/// The emergency re-mint interval for `signer`.
fn fresh_mint_cooldown(signer: &AgentSigner) -> Duration {
    if signer.is_remote() {
        REMOTE_FRESH_MINT_COOLDOWN
    } else {
        FRESH_MINT_COOLDOWN
    }
}
/// Upper bound on in-memory historical public certs per key (older ones reload lazily from disk).
const MAX_KNOWN_PUBLIC_CERTS: usize = 256;

/// The store's index of its session records' expiry times, for pruning without reading each.
const SESSION_INDEX: &str = "sessions/expiry.json";
/// How long a session record's write waits while another process writes one.
const SESSION_LEASE_WAIT: Duration = Duration::from_secs(5);
/// The most records one prune removes from the store; the rest go at the next.
const MAX_STORE_PRUNE: usize = 200;
/// The waits before each later try of a session record the store refused.
const RECORD_SAVE_RETRIES: [Duration; 5] = [
    Duration::from_secs(5),
    Duration::from_secs(15),
    Duration::from_secs(30),
    Duration::from_secs(60),
    Duration::from_secs(120),
];
/// The most session records one preload reads.
const MAX_PRELOAD: usize = 256;

/// Session authentication mode for `silvana-book-agent`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AuthMode {
    /// Try `OpenSession`; fall back to legacy party-key signing only on `Unimplemented`
    /// before any session has succeeded, and fail closed once a session is active.
    Auto,
    /// Legacy party-key signing (explicit operator escape hatch; rejected by default on RPC).
    Legacy,
    /// Require an active 1-hour `ML-DSA-65` session; never fall back to party-key JWT/request/order.
    #[default]
    Session,
}

impl AuthMode {
    pub fn from_env() -> Self {
        match std::env::var(AUTH_MODE_ENV)
            .ok()
            .as_deref()
            .map(str::trim)
            .map(str::to_ascii_lowercase)
            .as_deref()
        {
            Some("legacy") => Self::Legacy,
            Some("auto") => Self::Auto,
            Some("session") | None => Self::Session,
            Some(other) => {
                warn!(
                    value = other,
                    env = AUTH_MODE_ENV,
                    "Unknown auth mode; defaulting to 'session'"
                );
                Self::Session
            }
        }
    }
}

/// Active in-memory 1-hour `ML-DSA-65` session keypair and its party-signed certificate.
pub struct ActiveSession {
    /// Ephemeral 32-byte seed kept in zeroizing memory (never persisted to disk).
    _seed: Zeroizing<[u8; 32]>,
    signing_key: Box<ml_dsa_65::PrivateKey>,
    verified: VerifiedSessionCert,
    cert_canonical: Vec<u8>,
    party_signature: Vec<u8>,
    signing_scheme: String,
}

impl std::fmt::Debug for ActiveSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ActiveSession")
            .field("session_id", &self.verified.session_id)
            .field("party_id", &self.verified.party_id())
            .field("expires_at", &self.verified.expires_at())
            .finish_non_exhaustive()
    }
}

/// Public, zero-secret root-signed operational delegation bundle, persisted as the op-cert.json
/// that [`crate::control_store::op_cert_file`] finds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OpCertBundle {
    pub op_cert_canonical_b64: String,
    pub op_cert_sig_b64: String,
    #[serde(default)]
    pub root_links: Vec<PersistedRootLink>,
}

/// Public, zero-secret root rotation link (`dnd_serial -> dnd_serial + 1`) inside `op-cert.json`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PersistedRootLink {
    pub link_canonical_b64: String,
    pub old_root_sig_b64: String,
    pub new_root_sig_b64: String,
}

/// An [`OpCertBundle`] decoded: the cert, its canonical bytes, its signature and the root links.
pub type ParsedOpCert = (
    OperationalKeyCert,
    Vec<u8>,
    Vec<u8>,
    Vec<SignedRootRotationLink>,
);

impl OpCertBundle {
    pub fn to_parsed(&self) -> Result<ParsedOpCert> {
        let op_cert_canonical = STANDARD
            .decode(&self.op_cert_canonical_b64)
            .context("invalid base64 in op_cert_canonical_b64")?;
        let op_cert = OperationalKeyCert::parse_canonical(&op_cert_canonical)?;
        let op_cert_sig = STANDARD
            .decode(&self.op_cert_sig_b64)
            .context("invalid base64 in op_cert_sig_b64")?;
        let mut root_links = Vec::with_capacity(self.root_links.len());
        for rl in &self.root_links {
            let link_canonical = STANDARD
                .decode(&rl.link_canonical_b64)
                .context("invalid base64 in root link canonical")?;
            let _ = RootRotationLink::parse_canonical(&link_canonical)?;
            let old_root_sig = STANDARD
                .decode(&rl.old_root_sig_b64)
                .context("invalid base64 in old_root_sig_b64")?;
            let new_root_sig = STANDARD
                .decode(&rl.new_root_sig_b64)
                .context("invalid base64 in new_root_sig_b64")?;
            let signatures_4of4 = encode_root_link_signatures(&old_root_sig, &new_root_sig)?;
            root_links.push(SignedRootRotationLink {
                link_canonical,
                signatures_4of4,
            });
        }
        Ok((op_cert, op_cert_canonical, op_cert_sig, root_links))
    }
}

/// Persist an `OpCertBundle` (public delegation proof only, zero secrets) to `<dir>/op-cert.json`,
/// replacing it atomically and durably with a 0600 file.
pub fn save_op_cert_bundle(path: &Path, bundle: &OpCertBundle) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("failed to create directory {}", parent.display()))?;
    }
    let json = serde_json::to_vec_pretty(bundle).context("failed to serialize op-cert.json")?;
    crate::control_store::write_atomic_private(path, &json)
        .with_context(|| format!("failed to write {}", path.display()))
}

/// Load an `OpCertBundle` from `<dir>/op-cert.json`.
pub fn load_op_cert_bundle(path: &Path) -> Result<OpCertBundle> {
    let raw = std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    serde_json::from_slice(&raw).with_context(|| format!("failed to parse {}", path.display()))
}

impl ActiveSession {
    pub fn session_id(&self) -> &str {
        &self.verified.session_id
    }

    pub fn verified_cert(&self) -> &VerifiedSessionCert {
        &self.verified
    }

    pub fn expires_at(&self) -> u64 {
        self.verified.expires_at()
    }

    pub fn credential(&self) -> AgentSessionCredential {
        AgentSessionCredential {
            cert_canonical: self.cert_canonical.clone(),
            party_signature: self.party_signature.clone(),
            signing_scheme: self.signing_scheme.clone(),
        }
    }

    /// Sign a compact JWT `header.claims` signing input with pure FIPS-204 `ML-DSA-65` (`ctx = ""`).
    pub(crate) fn sign_jwt_input(&self, input: &[u8]) -> Result<Vec<u8>> {
        let sig = self
            .signing_key
            .try_sign(input, &[])
            .map_err(|e| anyhow!("ML-DSA-65 session JWT signing failed: {e}"))?;
        Ok(sig.to_vec())
    }

    /// Sign a canonical per-RPC request (`ml-dsa-65-sha256-v1`).
    pub(crate) fn sign_request_canonical(&self, canonical: &[u8]) -> Result<MessageSignatureData> {
        sign_canonical_ml_dsa_65(&self.signing_key, canonical)
    }

    /// Sign a CLOB order using `canonical_order_v2` (including `"sid"`) and pure `ML-DSA-65`.
    pub(crate) fn sign_order_v2(&self, order: &OrderToSign<'_>) -> Result<SignedOrder> {
        let signed_data = canonical_order_v2(
            order.market_id,
            order.nonce,
            order.order_type,
            order.price,
            order.quantity,
            &self.verified.session_id,
        )?;
        let sig = self
            .signing_key
            .try_sign(&signed_data, &[])
            .map_err(|e| anyhow!("ML-DSA-65 session order signing failed: {e}"))?;
        Ok(SignedOrder {
            signature: STANDARD.encode(sig),
            signed_data,
        })
    }

    /// Generate a fresh in-memory 1-hour `ML-DSA-65` session and sign its certificate
    /// with the agent's root party key (1 party-key signature).
    #[cfg(test)]
    #[inline(never)]
    fn mint(signer: &AgentSigner, network: &str, party_id: &str, now_secs: u64) -> Result<Self> {
        let unsigned = Self::unsigned(signer, network, party_id, now_secs)?;
        let sig_data = signer.sign_session_cert(&unsigned.cert_canonical)?;
        Self::signed(unsigned, sig_data, network, now_secs)
    }

    /// A fresh session signed by the party key; a remote signer's answer is awaited, so the
    /// caller's worker is free meanwhile.
    #[inline(never)]
    async fn mint_async(signer: &AgentSigner, network: &str, party_id: &str, now_secs: u64) -> Result<Self> {
        let unsigned = Self::unsigned(signer, network, party_id, now_secs)?;
        let sig_data = signer.sign_session_cert_async(&unsigned.cert_canonical).await?;
        Self::signed(unsigned, sig_data, network, now_secs)
    }

    /// A fresh session key and its certificate, not yet signed.
    fn unsigned(signer: &AgentSigner, network: &str, party_id: &str, now_secs: u64) -> Result<UnsignedSession> {
        let mut seed = Zeroizing::new([0u8; 32]);
        rand::rngs::SysRng
            .try_fill_bytes(seed.as_mut())
            .map_err(|e| anyhow!("OS RNG failed generating ML-DSA-65 session seed: {e}"))?;
        let (pk, sk) = ml_dsa_65::KG::keygen_from_seed(&seed);
        let session_pk = PartyPublicKey::from_ml_dsa_65_raw(&pk.into_bytes())?;

        let mut nonce_bytes = [0u8; 16];
        rand::rngs::SysRng
            .try_fill_bytes(&mut nonce_bytes)
            .map_err(|e| anyhow!("OS RNG failed generating session nonce: {e}"))?;
        let nonce = hex::encode(nonce_bytes);

        let cert_canonical = if signer.is_composite() {
            let slot = slot_for(&signer.public_key());
            let bundle = crate::sync::read(&slot.composite_op_cert)
                .clone()
                .ok_or_else(|| {
                    anyhow!(
                        "composite 2-of-2 session requires op-cert.json registered via SessionManager::set_composite_op_cert"
                    )
                })?;
            let (op_cert, op_cert_canonical, op_cert_root_signature, root_links) =
                bundle.to_parsed()?;
            let comp_cert = CompositeSessionCert {
                network: network.to_string(),
                party_id: party_id.to_string(),
                dnd_serial: op_cert.dnd_serial,
                ptp_serial: op_cert.ptp_serial,
                op_p384_public_key: op_cert.op_p384_public_key,
                op_mldsa65_public_key: op_cert.op_mldsa65_public_key,
                op_cert_canonical,
                op_cert_root_signature,
                root_links,
                session_public_key: session_pk,
                scopes: (*crate::sync::read(&slot.scopes)).unwrap_or_else(SessionScopes::all),
                not_before: now_secs,
                expires_at: now_secs.saturating_add(MAX_SESSION_TTL_SECS),
                nonce,
            };
            comp_cert.canonical_bytes()?
        } else {
            let party_pk = signer.party_public_key();
            let cert = SessionCert {
                network: network.to_string(),
                party_id: party_id.to_string(),
                party_key_spec: party_pk.key_spec(),
                party_public_key: party_pk,
                session_public_key: session_pk,
                scopes: SessionScopes::all(),
                not_before: now_secs,
                expires_at: now_secs.saturating_add(MAX_SESSION_TTL_SECS),
                nonce,
            };
            build_session_cert_canonical(&cert)?
        };
        Ok(UnsignedSession {
            seed,
            signing_key: Box::new(sk),
            cert_canonical,
        })
    }

    /// The session of `unsigned` once `sig_data` signs its certificate, which must verify.
    fn signed(unsigned: UnsignedSession, sig_data: MessageSignatureData, network: &str, now_secs: u64) -> Result<Self> {
        let UnsignedSession {
            seed,
            signing_key,
            cert_canonical,
        } = unsigned;
        let party_signature = STANDARD
            .decode(&sig_data.signature_b64)
            .context("failed to decode party signature on session cert")?;
        let verified = parse_and_verify_session_cert(
            &cert_canonical,
            &party_signature,
            &sig_data.signing_scheme,
            Some(network),
            now_secs,
        )
        .context("self-verification of freshly minted session cert failed")?;

        Ok(Self {
            _seed: seed,
            signing_key,
            verified,
            cert_canonical,
            party_signature,
            signing_scheme: sig_data.signing_scheme,
        })
    }
}

/// A session key and its certificate before the party key signs it.
struct UnsignedSession {
    seed: Zeroizing<[u8; 32]>,
    signing_key: Box<ml_dsa_65::PrivateKey>,
    cert_canonical: Vec<u8>,
}

/// Public-only persisted session certificate for verifying resting orders across restarts.
/// Never contains the ephemeral ML-DSA-65 private seed.
#[derive(Serialize, Deserialize)]
struct PersistedPublicCert {
    session_id: String,
    cert_canonical_b64: String,
    party_signature_b64: String,
    signing_scheme: String,
    expires_at: u64,
}

/// Coalescing window for concurrent `4185` session re-registrations on the same party key.
const REOPEN_COALESCE_WINDOW: Duration = Duration::from_secs(2);

struct KeySessionSlot {
    active: RwLock<Option<Arc<ActiveSession>>>,
    ever_activated: AtomicBool,
    shutdown_watchers: Mutex<Vec<ShutdownWatcher>>,
    rotation_task: Mutex<Option<JoinHandle<()>>>,
    grpc_url: RwLock<Option<String>>,
    /// Recorded `(network, party_id)` for emergency fresh-mint recovery on `4185` and network lookup.
    meta: RwLock<Option<(String, String)>>,
    /// Serializes cold-start `open_and_activate` per key so concurrent workers don't stampede KMS.
    activate_lock: tokio::sync::Mutex<()>,
    reopen_lock: tokio::sync::Mutex<Option<Instant>>,
    /// Cooldown deadline after legacy fallback in `auto` mode (`Unimplemented` / `FailedPrecondition`).
    fallback_until: Mutex<Option<Instant>>,
    /// Rate-limits emergency fresh party-key mints during `4185` recovery (max 1 per 30 s).
    last_fresh_mint: Mutex<Option<Instant>>,
    auth_mode: RwLock<Option<AuthMode>>,
    /// True only for ephemeral unit-test keys created by `BaseConfig::test_minimal()`
    /// whose local stub servers do not serve `AgentSessionService`.
    test_minimal_legacy: AtomicBool,
    known_public_certs: RwLock<HashMap<String, VerifiedSessionCert>>,
    archive: RwLock<Option<Archive>>,
    composite_op_cert: RwLock<Option<OpCertBundle>>,
    composite_op_cert_path: RwLock<Option<PathBuf>>,
    /// Scopes a composite key's sessions carry instead of all of them.
    scopes: RwLock<Option<SessionScopes>>,
}

impl KeySessionSlot {
    fn new() -> Self {
        Self {
            active: RwLock::new(None),
            ever_activated: AtomicBool::new(false),
            shutdown_watchers: Mutex::new(Vec::new()),
            rotation_task: Mutex::new(None),
            grpc_url: RwLock::new(None),
            meta: RwLock::new(None),
            activate_lock: tokio::sync::Mutex::new(()),
            reopen_lock: tokio::sync::Mutex::new(None),
            fallback_until: Mutex::new(None),
            last_fresh_mint: Mutex::new(None),
            auth_mode: RwLock::new(None),
            test_minimal_legacy: AtomicBool::new(false),
            known_public_certs: RwLock::new(HashMap::new()),
            archive: RwLock::new(None),
            composite_op_cert: RwLock::new(None),
            composite_op_cert_path: RwLock::new(None),
            scopes: RwLock::new(None),
        }
    }

    fn add_watcher(&self, shutdown: Shutdown) {
        if shutdown.is_shutting_down() {
            return;
        }
        let watcher = shutdown.weak_watcher();
        let mut watchers = crate::sync::lock(&self.shutdown_watchers);
        watchers.retain(ShutdownWatcher::is_live);
        if !watchers.iter().any(|existing| existing.ptr_eq(&watcher)) {
            watchers.push(watcher);
        }
    }

    fn next_live_watcher(&self) -> Option<ShutdownWatcher> {
        let mut watchers = crate::sync::lock(&self.shutdown_watchers);
        watchers.retain(ShutdownWatcher::is_live);
        watchers.first().cloned()
    }
}

/// Recorded session network for `key` if a session or config has already registered one.
pub fn slot_network(key: &AgentKey) -> Option<String> {
    let slot = crate::sync::read(&SESSIONS).get(key).cloned()?;
    let guard = crate::sync::read(&slot.meta);
    guard.as_ref().map(|(net, _)| net.clone())
}

/// Prune archived public session certificates older than 7 days past expiry (both on disk
/// and in the in-memory `known_public_certs` cache) for `agent_key`, preserving any `session_id`
/// in `keep_sids` and the currently active session.
pub fn prune_slot_archived_certs(
    agent_key: &AgentKey,
    now_secs: u64,
    keep_sids: &HashSet<String>,
) -> usize {
    let Some(slot) = crate::sync::read(&SESSIONS).get(agent_key).cloned() else {
        return 0;
    };
    let active_sid = crate::sync::read(&slot.active)
        .as_ref()
        .map(|a| a.session_id().to_string());
    let mut keep = keep_sids.clone();
    if let Some(sid) = active_sid {
        keep.insert(sid);
    }
    let archive = crate::sync::read(&slot.archive).clone();
    let disk_removed = archive.map_or(0, |archive| archive.prune(now_secs, &keep));
    let mut mem = crate::sync::write(&slot.known_public_certs);
    mem.retain(|sid, cert| {
        keep.contains(sid)
            || now_secs <= cert.cert.expires_at.saturating_add(ARCHIVE_RETENTION_SECS)
    });
    disk_removed
}

static SESSIONS: LazyLock<RwLock<BTreeMap<AgentKey, Arc<KeySessionSlot>>>> =
    LazyLock::new(|| RwLock::new(BTreeMap::new()));

fn slot_for(key: &AgentKey) -> Arc<KeySessionSlot> {
    if let Some(slot) = crate::sync::read(&SESSIONS).get(key).cloned() {
        return slot;
    }
    let mut map = crate::sync::write(&SESSIONS);
    Arc::clone(
        map.entry(key.clone())
            .or_insert_with(|| Arc::new(KeySessionSlot::new())),
    )
}

/// Active non-expired session for `key`, if any.
pub fn active_session_for(key: &AgentKey) -> Option<Arc<ActiveSession>> {
    let slot = crate::sync::read(&SESSIONS).get(key).cloned()?;
    let active = crate::sync::read(&slot.active).clone()?;
    let now = crate::clock::now_secs();
    if now < active.expires_at() {
        Some(active)
    } else {
        None
    }
}

fn env_requires_session() -> bool {
    std::env::var(AUTH_MODE_ENV)
        .ok()
        .as_deref()
        .map(str::trim)
        .is_some_and(|v| v.eq_ignore_ascii_case("session"))
}

/// True when `key` must refuse legacy party-key fallback for `{Jwt, Request, Order}`
/// (either `AuthMode::Session` was configured on its slot or explicitly via
/// `SILVANA_AGENT_AUTH_MODE=session`, or a session has already been activated
/// in this process so silent downgrade to party-key signing is forbidden).
pub(crate) fn must_refuse_legacy_fallback(key: &AgentKey) -> bool {
    let Some(slot) = crate::sync::read(&SESSIONS).get(key).cloned() else {
        return env_requires_session();
    };
    if slot.ever_activated.load(Ordering::Acquire) {
        return true;
    }
    match *crate::sync::read(&slot.auth_mode) {
        Some(mode) => mode == AuthMode::Session,
        None => env_requires_session(),
    }
}

/// A public session cert looked up by its session id.
#[derive(Clone, Debug)]
pub(crate) enum CertLookup {
    Found(Box<VerifiedSessionCert>),
    Absent,
    /// The store did not answer: neither found nor absent.
    Unavailable,
}

/// Look up a verified public session cert by `session_id` for `agent_key` (active session,
/// in-memory archive of rotated sessions, or the archive: `<state_file>.sessions/` or the store).
pub(crate) fn find_public_cert_for(agent_key: &AgentKey, session_id: &str) -> CertLookup {
    let Some(slot) = crate::sync::read(&SESSIONS).get(agent_key).cloned() else {
        return CertLookup::Absent;
    };
    if let Some(active) = crate::sync::read(&slot.active).as_ref()
        && active.session_id() == session_id
    {
        return CertLookup::Found(Box::new(active.verified_cert().clone()));
    }
    if let Some(found) = crate::sync::read(&slot.known_public_certs)
        .get(session_id)
        .cloned()
    {
        return CertLookup::Found(Box::new(found));
    }
    let Some(archive) = crate::sync::read(&slot.archive).clone() else {
        return CertLookup::Absent;
    };
    let lookup = archive.find(agent_key, session_id);
    if let CertLookup::Found(cert) = &lookup {
        crate::sync::write(&slot.known_public_certs).insert(session_id.to_string(), cert.as_ref().clone());
    }
    lookup
}

/// Reads the archived records of `session_ids` ahead of the orders that name them, stopping at
/// the first the store cannot answer; how many were found. Blocks: run it off the async workers.
pub fn preload_public_certs(agent_key: &AgentKey, session_ids: &[String]) -> usize {
    let mut found = 0usize;
    for session_id in session_ids.iter().take(MAX_PRELOAD) {
        match find_public_cert_for(agent_key, session_id) {
            CertLookup::Found(_) => found = found.saturating_add(1),
            CertLookup::Absent => {}
            CertLookup::Unavailable => break,
        }
    }
    found
}

/// Saves the public record of `active`; one the store refused is tried again from a thread of
/// its own, since orders it signs are verified by it after a restart.
fn save_or_retry(archive: Archive, active: Arc<ActiveSession>) {
    let Err(e) = archive.save(&active) else {
        return;
    };
    warn!("Failed to archive public session cert to {archive}: {e}");
    if !matches!(archive, Archive::Store(_)) {
        return;
    }
    let retry = move || {
        for wait in RECORD_SAVE_RETRIES {
            std::thread::sleep(wait);
            match archive.save(&active) {
                Ok(()) => {
                    info!(session = %active.session_id(), "The session record was saved on a later try");
                    return;
                }
                Err(e) => debug!(error = %format!("{e:#}"), "The session record was refused again"),
            }
        }
        tracing::error!(
            session = %active.session_id(),
            "The session record was not saved: orders of this session cannot be verified after a restart"
        );
    };
    if std::thread::Builder::new().name("session-record".into()).spawn(retry).is_err() {
        warn!("No thread could save the session record again");
    }
}

/// True if `status` indicates `orderbook-rpc` rejected a session JWT with `4185` (`UnknownAgentSession`).
pub fn is_unknown_agent_session_status(status: &tonic::Status) -> bool {
    if status.code() != tonic::Code::Unauthenticated {
        return false;
    }
    if status
        .metadata()
        .get("x-silvana-refusal-code")
        .and_then(|v| v.to_str().ok())
        == Some(UNKNOWN_AGENT_SESSION_CODE)
    {
        return true;
    }
    let msg = status.message();
    msg.contains(UNKNOWN_AGENT_SESSION_CODE)
        || msg.to_ascii_lowercase().contains("unknown agent session")
}

/// True if `message` came from local `AgentSigner` refusal because a previously
/// activated 1-hour `ML-DSA-65` session has expired locally (e.g. a client without
/// a background rotation task or after an outage longer than the rotation lead window).
fn is_local_expired_session_message(msg: &str) -> bool {
    msg.contains("active 1-hour ML-DSA-65 session required")
        || msg.contains("active session certificate has expired")
}

/// True if `status` indicates a local interceptor refused to sign because the 1-hour
/// `ML-DSA-65` session expired locally and needs to be re-minted.
pub fn is_local_expired_session_status(status: &tonic::Status) -> bool {
    is_local_expired_session_message(status.message())
}

/// True if `err` indicates local signing failed because the 1-hour `ML-DSA-65` session
/// expired locally and needs to be re-minted.
pub fn is_local_expired_session_error(err: &anyhow::Error) -> bool {
    err.chain()
        .any(|cause| is_local_expired_session_message(&cause.to_string()))
}

/// Jittered backoff in `500ms..=2000ms` for transient `OpenSession` retries
/// (`ResourceExhausted` / `Unavailable`) reusing the already-signed certificate.
fn open_session_retry_delay() -> Duration {
    let mut jitter_bytes = [0u8; 4];
    let jitter_ms = if rand::rngs::SysRng.try_fill_bytes(&mut jitter_bytes).is_ok() {
        u64::from(u32::from_le_bytes(jitter_bytes)) % 1501
    } else {
        250
    };
    Duration::from_millis(500u64.saturating_add(jitter_ms))
}

/// Directory storing public archived session certificates for `state_file`.
pub fn sessions_archive_dir(state_file: &Path) -> PathBuf {
    let mut os = state_file.as_os_str().to_os_string();
    os.push(".sessions");
    PathBuf::from(os)
}

/// Where a key's public session records go: the folder beside the state file, or the agent's store.
#[derive(Clone)]
enum Archive {
    Dir(PathBuf),
    Store(StoreHandle),
}

impl std::fmt::Display for Archive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dir(dir) => dir.display().fmt(f),
            Self::Store(_) => f.write_str("the store's sessions/"),
        }
    }
}

impl Archive {
    fn same(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Dir(a), Self::Dir(b)) => a == b,
            (Self::Store(_), Self::Store(_)) => true,
            _ => false,
        }
    }

    fn save(&self, active: &ActiveSession) -> Result<()> {
        match self {
            Self::Dir(dir) => save_public_cert(dir, active),
            Self::Store(handle) => save_public_cert_to(handle, active),
        }
    }

    fn find(&self, agent_key: &AgentKey, session_id: &str) -> CertLookup {
        let found = |cert: Option<VerifiedSessionCert>| cert.map_or(CertLookup::Absent, |c| CertLookup::Found(Box::new(c)));
        match self {
            Self::Dir(dir) => found(load_single_archived_cert(dir, agent_key, session_id)),
            Self::Store(handle) => {
                let Ok(key) = crate::store::disk::session_key(session_id) else {
                    return CertLookup::Absent;
                };
                match handle.get_blocking(&key) {
                    Ok(Some(item)) => found(verify_archived_cert(&item.value, agent_key, session_id)),
                    Ok(None) => CertLookup::Absent,
                    Err(e) => {
                        warn!(code = %e.code(), "A session record could not be read from the store");
                        CertLookup::Unavailable
                    }
                }
            }
        }
    }

    fn prune(&self, now_secs: u64, keep: &HashSet<String>) -> usize {
        match self {
            Self::Dir(dir) => prune_archived_certs(dir, now_secs, keep),
            Self::Store(handle) => prune_store_certs(handle, now_secs, keep).unwrap_or_else(|e| {
                warn!(error = %format!("{e:#}"), "Archived session records in the store were not pruned");
                0
            }),
        }
    }
}

fn persisted_cert_json(active: &ActiveSession) -> Result<Vec<u8>> {
    let persisted = PersistedPublicCert {
        session_id: active.session_id().to_string(),
        cert_canonical_b64: URL_SAFE_NO_PAD.encode(&active.cert_canonical),
        party_signature_b64: STANDARD.encode(&active.party_signature),
        signing_scheme: active.signing_scheme.clone(),
        expires_at: active.expires_at(),
    };
    Ok(serde_json::to_vec_pretty(&persisted)?)
}

fn session_index_key() -> Result<crate::store::StateKey> {
    crate::store::StateKey::new(SESSION_INDEX).map_err(|e| anyhow!("{SESSION_INDEX}: {}", e.code()))
}

/// The record, written once under the sessions lease, and its expiry in the store's index.
fn save_public_cert_to(handle: &StoreHandle, active: &ActiveSession) -> Result<()> {
    let key = crate::store::disk::session_key(active.session_id()).map_err(|e| anyhow!("a session record's key ({})", e.code()))?;
    let json = persisted_cert_json(active)?;
    let held = handle.lease_blocking(lease::SESSIONS, SESSION_LEASE_WAIT)?;
    let saved = record_session(handle, &key, &json, active.session_id(), active.expires_at());
    if let Err(e) = held.release_blocking() {
        debug!(error = %format!("{e:#}"), "The sessions lease was not released; it runs out by itself");
    }
    saved
}

fn record_session(handle: &StoreHandle, key: &crate::store::StateKey, json: &[u8], session_id: &str, expires_at: u64) -> Result<()> {
    match handle.put_blocking(key, json, &Expect::Absent) {
        Ok(_) => {}
        // The id names the certificate, so a record already there is this one.
        Err(e) if e.code() == StoreCode::Conflict => {}
        Err(e) => bail!("the store refused the session record ({})", e.code()),
    }
    let index_key = session_index_key()?;
    let current = handle.get_blocking(&index_key).map_err(|e| anyhow!("the store's session index ({})", e.code()))?;
    let mut index: BTreeMap<String, u64> = match current.as_ref().map(|item| serde_json::from_slice(&item.value)) {
        Some(Ok(index)) => index,
        Some(Err(e)) => {
            warn!("The store's session index does not parse ({e}); starting a new one");
            BTreeMap::new()
        }
        None => BTreeMap::new(),
    };
    index.insert(session_id.to_string(), expires_at);
    let expect = current.map_or(Expect::Absent, |item| Expect::Version(item.version));
    handle
        .put_blocking(&index_key, &serde_json::to_vec(&index)?, &expect)
        .map(|_| ())
        .map_err(|e| anyhow!("the store refused the session index ({})", e.code()))
}

/// Copies the public session records in `dir` into the store, with their index; the caller holds
/// the sessions lease. Files that do not parse as a record of their name are skipped, as at load.
pub fn import_session_records(handle: &StoreHandle, dir: &Path) -> Result<usize> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(0);
    };
    let mut index: BTreeMap<String, u64> = BTreeMap::new();
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()).filter(|_| path.extension().and_then(|s| s.to_str()) == Some("json")) else {
            continue;
        };
        let raw = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
        let Ok(persisted) = serde_json::from_slice::<PersistedPublicCert>(&raw) else {
            continue;
        };
        let Ok(key) = crate::store::disk::session_key(stem) else {
            continue;
        };
        if persisted.session_id != stem {
            continue;
        }
        handle.put_blocking(&key, &raw, &Expect::Any).map_err(|e| anyhow!("the store refused {} ({})", path.display(), e.code()))?;
        index.insert(stem.to_string(), persisted.expires_at);
    }
    if !index.is_empty() {
        handle
            .put_blocking(&session_index_key()?, &serde_json::to_vec(&index)?, &Expect::Any)
            .map_err(|e| anyhow!("the store refused the session index ({})", e.code()))?;
    }
    Ok(index.len())
}

/// Removes records more than 7 days past expiry that `keep` does not name, by the index.
fn prune_store_certs(handle: &StoreHandle, now_secs: u64, keep: &HashSet<String>) -> Result<usize> {
    let held = handle.lease_blocking(lease::SESSIONS, SESSION_LEASE_WAIT)?;
    let pruned = prune_by_index(handle, now_secs, keep);
    if let Err(e) = held.release_blocking() {
        debug!(error = %format!("{e:#}"), "The sessions lease was not released; it runs out by itself");
    }
    pruned
}

fn prune_by_index(handle: &StoreHandle, now_secs: u64, keep: &HashSet<String>) -> Result<usize> {
    let index_key = session_index_key()?;
    let Some(current) = handle.get_blocking(&index_key).map_err(|e| anyhow!("the store's session index ({})", e.code()))? else {
        return Ok(0);
    };
    let mut index: BTreeMap<String, u64> =
        serde_json::from_slice(&current.value).map_err(|e| anyhow!("the store's session index does not parse ({e})"))?;
    let expired: Vec<String> = index
        .iter()
        .filter(|(sid, expires_at)| !keep.contains(*sid) && now_secs > expires_at.saturating_add(ARCHIVE_RETENTION_SECS))
        .map(|(sid, _)| sid.clone())
        .take(MAX_STORE_PRUNE)
        .collect();
    if expired.is_empty() {
        return Ok(0);
    }
    let mut removed = 0usize;
    for sid in expired {
        let Ok(key) = crate::store::disk::session_key(&sid) else {
            index.remove(&sid);
            continue;
        };
        if let Err(e) = handle.delete_blocking(&key, &Expect::Any) {
            warn!(code = %e.code(), "An archived session record was not removed; the next prune tries again");
            break;
        }
        index.remove(&sid);
        removed = removed.saturating_add(1);
    }
    handle
        .put_blocking(&index_key, &serde_json::to_vec(&index)?, &Expect::Version(current.version))
        .map_err(|e| anyhow!("the store refused the session index ({})", e.code()))?;
    Ok(removed)
}

fn save_public_cert(dir: &Path, active: &ActiveSession) -> Result<()> {
    std::fs::create_dir_all(dir)
        .with_context(|| format!("failed to create sessions archive dir {}", dir.display()))?;
    let json = persisted_cert_json(active)?;
    let path = dir.join(format!("{}.json", active.session_id()));
    std::fs::write(&path, json)
        .with_context(|| format!("failed to write public session cert {}", path.display()))?;
    Ok(())
}

fn load_single_archived_cert(
    dir: &Path,
    expected_agent_key: &AgentKey,
    session_id: &str,
) -> Option<VerifiedSessionCert> {
    if !session_id
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
    {
        return None;
    }
    let path = dir.join(format!("{session_id}.json"));
    let raw = std::fs::read(&path).ok()?;
    verify_archived_cert(&raw, expected_agent_key, session_id)
}

/// A public session record's bytes, verified against `expected_agent_key` and `session_id`.
fn verify_archived_cert(raw: &[u8], expected_agent_key: &AgentKey, session_id: &str) -> Option<VerifiedSessionCert> {
    if !session_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
        return None;
    }
    let persisted: PersistedPublicCert = serde_json::from_slice(raw).ok()?;
    if persisted.session_id != session_id {
        return None;
    }
    let cert_canonical = URL_SAFE_NO_PAD.decode(&persisted.cert_canonical_b64).ok()?;
    if compute_session_id(&cert_canonical) != session_id {
        return None;
    }
    let party_sig = STANDARD.decode(&persisted.party_signature_b64).ok()?;
    // Verify cryptographically using the cert's own `not_before` timestamp so historical
    // resting orders remain verifiable even after the 1-hour session has expired.
    if cert_canonical.starts_with(b"scheme=silvana.agent-session.v2\n") {
        let parsed = CompositeSessionCert::parse_canonical(&cert_canonical).ok()?;
        let verified = parse_and_verify_session_cert(
            &cert_canonical,
            &party_sig,
            &persisted.signing_scheme,
            None,
            parsed.not_before,
        )
        .ok()?;
        if !expected_agent_key.is_composite() {
            return None;
        }
        // `parse_and_verify_session_cert` already verified the full cryptographic
        // `genesis_root -> root_links -> op_cert -> session` delegation chain anchored to `party_id`.
        return Some(verified);
    }
    let expected_party_pk = match expected_agent_key {
        AgentKey::Ed25519(raw) => PartyPublicKey::Ed25519(*raw),
        AgentKey::EcP384(spki) => PartyPublicKey::EcP384(*spki),
        AgentKey::MlDsa65(spki) => PartyPublicKey::MlDsa65(*spki),
        AgentKey::CompositeP384MlDsa65(_) => return None,
    };
    let parsed = SessionCert::parse_canonical(&cert_canonical).ok()?;
    if parsed.party_public_key != expected_party_pk {
        return None;
    }
    parse_and_verify_session_cert(
        &cert_canonical,
        &party_sig,
        &persisted.signing_scheme,
        None,
        parsed.not_before,
    )
    .ok()
}

fn load_all_archived_certs(
    dir: &Path,
    expected_agent_key: &AgentKey,
) -> HashMap<String, VerifiedSessionCert> {
    let mut loaded = HashMap::new();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return loaded;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if let Some(verified) = load_single_archived_cert(dir, expected_agent_key, stem) {
            loaded.insert(stem.to_string(), verified);
        }
    }
    loaded
}

/// Remove archived public session certs older than 7 days past expiry unless referenced by `keep_sids`.
pub fn prune_archived_certs(
    dir: &Path,
    now_secs: u64,
    keep_sids: &std::collections::HashSet<String>,
) -> usize {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("json") {
            continue;
        }
        let Ok(raw) = std::fs::read(&path) else {
            continue;
        };
        let Ok(persisted) = serde_json::from_slice::<PersistedPublicCert>(&raw) else {
            continue;
        };
        if keep_sids.contains(&persisted.session_id) {
            continue;
        }
        if now_secs > persisted.expires_at.saturating_add(ARCHIVE_RETENTION_SECS)
            && std::fs::remove_file(&path).is_ok()
        {
            removed = removed.saturating_add(1);
        }
    }
    removed
}

/// Coordinator for 1-hour post-quantum agent sessions.
pub struct SessionManager;

impl SessionManager {
    /// Register the public root-signed operational key certificate bundle (`op-cert.json`) for a
    /// composite P-384+ML-DSA-65 agent key so `OpenSession` can mint `silvana.agent-session.v2`.
    pub fn set_composite_op_cert(agent_key: &AgentKey, bundle: OpCertBundle) {
        let slot = slot_for(agent_key);
        *crate::sync::write(&slot.composite_op_cert) = Some(bundle);
    }

    /// The scopes the composite key's sessions carry from now on; a recovery's leave out `order`.
    pub fn set_session_scopes(agent_key: &AgentKey, scopes: SessionScopes) {
        let slot = slot_for(agent_key);
        *crate::sync::write(&slot.scopes) = Some(scopes);
    }

    /// Remove any in-memory composite operational key certificate bundle registered for `agent_key`.
    pub fn clear_composite_op_cert(agent_key: &AgentKey) {
        let Some(slot) = crate::sync::read(&SESSIONS).get(agent_key).cloned() else {
            return;
        };
        *crate::sync::write(&slot.composite_op_cert) = None;
    }

    /// Remember the on-disk path of `op-cert.json` for a composite key so long-running daemons
    /// can hot-reload an updated root-rotation delegation bundle after `PermissionDenied`.
    pub fn set_composite_op_cert_path(agent_key: &AgentKey, path: PathBuf) {
        let slot = slot_for(agent_key);
        *crate::sync::write(&slot.composite_op_cert_path) = Some(path);
    }

    /// Remove any recorded on-disk `op-cert.json` path registered for `agent_key`.
    pub fn clear_composite_op_cert_path(agent_key: &AgentKey) {
        let Some(slot) = crate::sync::read(&SESSIONS).get(agent_key).cloned() else {
            return;
        };
        *crate::sync::write(&slot.composite_op_cert_path) = None;
    }

    /// Return the currently recorded on-disk `op-cert.json` path, if any.
    pub fn composite_op_cert_path(agent_key: &AgentKey) -> Option<PathBuf> {
        let slot = crate::sync::read(&SESSIONS).get(agent_key).cloned()?;
        crate::sync::read(&slot.composite_op_cert_path).clone()
    }

    /// Return the currently registered composite operational key certificate bundle, if any.
    pub fn composite_op_cert(agent_key: &AgentKey) -> Option<OpCertBundle> {
        let slot = crate::sync::read(&SESSIONS).get(agent_key).cloned()?;
        crate::sync::read(&slot.composite_op_cert).clone()
    }

    /// The signer's op-cert, for commands that skip session setup.
    /// In signer mode ([`crate::store::installed`]) it stays in memory.
    pub fn load_op_cert(signer: &AgentSigner) -> Result<()> {
        Self::maybe_autoload_composite_op_cert(signer, &signer.public_key())
    }

    fn attach_state_archive(
        slot: &KeySessionSlot,
        signer: &AgentSigner,
        state_file: Option<&Path>,
    ) {
        let archive = match crate::store::installed() {
            Some(handle) => Archive::Store(handle),
            None => match state_file {
                Some(sf) => Archive::Dir(sessions_archive_dir(sf)),
                None => return,
            },
        };
        let already_same = crate::sync::read(&slot.archive)
            .as_ref()
            .is_some_and(|existing| existing.same(&archive));
        if already_same {
            return;
        }
        // The store's records are read when needed, not all at once.
        if let Archive::Dir(dir) = &archive {
            let loaded = load_all_archived_certs(dir, &signer.public_key());
            if !loaded.is_empty() {
                debug!(
                    count = loaded.len(),
                    dir = %dir.display(),
                    "Loaded archived public session certificates for order verification"
                );
                crate::sync::write(&slot.known_public_certs).extend(loaded);
            }
        }
        *crate::sync::write(&slot.archive) = Some(archive.clone());
        if let Some(active) = crate::sync::read(&slot.active).clone() {
            save_or_retry(archive, active);
        }
    }

    /// Auto-load the op-cert.json that [`crate::control_store::op_cert_file`] finds, if any.
    fn maybe_autoload_composite_op_cert(signer: &AgentSigner, agent_key: &AgentKey) -> Result<()> {
        let env = crate::control_store::ControlEnv::from_process();
        Self::maybe_autoload_composite_op_cert_with_env(signer, agent_key, &env)
    }

    fn maybe_autoload_composite_op_cert_with_env(
        signer: &AgentSigner,
        agent_key: &AgentKey,
        env: &crate::control_store::ControlEnv,
    ) -> Result<()> {
        if !signer.is_composite() || Self::composite_op_cert(agent_key).is_some() {
            return Ok(());
        }
        if let Some(remote) = signer.remote() {
            return Self::load_remote_op_cert(remote, agent_key, env);
        }
        // Without SILVANA_CONTROL_DIR and an agent folder there is nothing to look in.
        let Ok(op_cert_file) = env.op_cert_file() else {
            return Ok(());
        };
        if op_cert_file.is_file() {
            let bundle = load_op_cert_bundle(&op_cert_file)?;
            let (cert, _, _, _) = bundle.to_parsed()?;
            if let Some((exp_p384, exp_mldsa)) = agent_key.operational_spki_bytes()
                && (cert.op_p384_public_key.as_bytes() != exp_p384
                    || cert.op_mldsa65_public_key.as_bytes() != exp_mldsa)
            {
                warn!(
                    path = %op_cert_file.display(),
                    "Ignoring auto-loaded composite op-cert.json whose operational public keys do not match this signer"
                );
                return Ok(());
            }
            Self::set_composite_op_cert(agent_key, bundle);
            Self::set_composite_op_cert_path(agent_key, op_cert_file);
        }
        Ok(())
    }

    /// The op-cert the operational signer serves, verified up to the party's namespace when its
    /// keys were read; saved where the local `op-cert.json` would be.
    fn load_remote_op_cert(
        remote: &super::RemoteComposite,
        agent_key: &AgentKey,
        env: &crate::control_store::ControlEnv,
    ) -> Result<()> {
        ensure!(
            remote.agent_key()? == *agent_key,
            "the operational signer's keys changed; restart to sign with them"
        );
        let bundle =
            remote.keys().op_cert.clone().ok_or_else(|| {
                anyhow!(
                    "the operational signer serves no op-cert for this party. If its record orders an onboarding or \
                     an op_recovery, run `cloud-agent ceremony run`; the agent starts once that is closed"
                )
            })?;
        if crate::store::installed().is_none()
            && let Ok(op_cert_file) = env.op_cert_file()
        {
            save_op_cert_bundle(&op_cert_file, &bundle)?;
            Self::set_composite_op_cert_path(agent_key, op_cert_file);
        }
        Self::set_composite_op_cert(agent_key, bundle);
        Ok(())
    }

    /// Re-read `op-cert.json` from the slot's recorded path if present on disk and replace the
    /// in-memory bundle when its operational public keys match `agent_key` and its canonical cert,
    /// root signature, or root link chain changed.
    fn reload_composite_op_cert_from_disk(
        slot: &KeySessionSlot,
        agent_key: &AgentKey,
    ) -> Result<bool> {
        let Some((expected_op_p384, expected_op_mldsa)) = agent_key.operational_spki_bytes() else {
            return Ok(false);
        };
        let path = crate::sync::read(&slot.composite_op_cert_path).clone();
        let Some(path) = path else {
            return Ok(false);
        };
        if !path.is_file() {
            return Ok(false);
        }
        let fresh = load_op_cert_bundle(&path)?;
        let (cert, _, _, _) = fresh.to_parsed()?;
        if cert.op_p384_public_key.as_bytes() != expected_op_p384
            || cert.op_mldsa65_public_key.as_bytes() != expected_op_mldsa
        {
            warn!(
                path = %path.display(),
                "Ignoring composite op-cert.json on disk whose operational public keys do not match this signer"
            );
            return Ok(false);
        }
        let mut guard = crate::sync::write(&slot.composite_op_cert);
        if let Some(prev) = guard.as_ref()
            && let Ok((prev_cert, _, _, _)) = prev.to_parsed()
            && (cert.dnd_serial < prev_cert.dnd_serial || cert.ptp_serial < prev_cert.ptp_serial)
        {
            warn!(
                path = %path.display(),
                disk_dnd_serial = cert.dnd_serial,
                disk_ptp_serial = cert.ptp_serial,
                current_dnd_serial = prev_cert.dnd_serial,
                current_ptp_serial = prev_cert.ptp_serial,
                "Ignoring composite op-cert.json on disk with lower topology serial than active in-memory bundle"
            );
            return Ok(false);
        }
        let changed = match guard.as_ref() {
            Some(prev) => {
                prev.op_cert_canonical_b64 != fresh.op_cert_canonical_b64
                    || prev.op_cert_sig_b64 != fresh.op_cert_sig_b64
                    || prev.root_links.len() != fresh.root_links.len()
            }
            None => true,
        };
        if changed {
            *guard = Some(fresh);
        }
        Ok(changed)
    }

    /// The operational signer's op-cert for this pair, when it is not the one the slot holds.
    async fn reload_remote_op_cert(remote: &super::RemoteComposite, slot: &KeySessionSlot) -> Result<bool> {
        let Some(fresh) = remote.reread_op_cert_async().await? else {
            return Ok(false);
        };
        let mut guard = crate::sync::write(&slot.composite_op_cert);
        let changed = guard.as_ref().is_none_or(|prev| {
            prev.op_cert_canonical_b64 != fresh.op_cert_canonical_b64
                || prev.op_cert_sig_b64 != fresh.op_cert_sig_b64
                || prev.root_links.len() != fresh.root_links.len()
        });
        if changed {
            *guard = Some(fresh);
        }
        Ok(changed)
    }

    /// Open and activate an initial 1-hour `ML-DSA-65` session against `grpc_url`.
    ///
    /// Returns `Ok(None)` only when `auth_mode == AuthMode::Legacy` or when `auth_mode == AuthMode::Auto`
    /// and the server returns `Code::Unimplemented` before any session has ever been activated.
    pub async fn open_and_activate(
        signer: &AgentSigner,
        grpc_url: &str,
        network: &str,
        party_id: &str,
        state_file: Option<&Path>,
        auth_mode: AuthMode,
    ) -> Result<Option<Arc<ActiveSession>>> {
        let agent_key = signer.public_key();
        Self::maybe_autoload_composite_op_cert(signer, &agent_key)?;
        let slot = slot_for(&agent_key);
        *crate::sync::write(&slot.auth_mode) = Some(auth_mode);
        if !grpc_url.trim().is_empty() {
            *crate::sync::write(&slot.grpc_url) = Some(grpc_url.to_string());
        }
        if !network.trim().is_empty() && !party_id.trim().is_empty() {
            *crate::sync::write(&slot.meta) = Some((network.to_string(), party_id.to_string()));
        }

        Self::attach_state_archive(&slot, signer, state_file);

        if auth_mode == AuthMode::Legacy {
            if !slot.test_minimal_legacy.load(Ordering::Acquire) {
                warn!(
                    "SILVANA_AGENT_AUTH_MODE=legacy: skipping 1-hour ML-DSA-65 session registration \
                     (explicit escape hatch; rejected by default on orderbook-rpc)"
                );
            }
            return Ok(None);
        }

        let channel = transport::connect_channel(grpc_url, ChannelOpts::default()).await?;
        let now_secs = crate::clock::now_secs();
        let mut active = Arc::new(Box::pin(ActiveSession::mint_async(signer, network, party_id, now_secs)).await?);

        let mut client = AgentSessionServiceClient::new(channel);
        const OPEN_SESSION_MAX_RETRIES: u32 = 2;
        let mut transient_attempts: u32 = 0;
        let mut reloaded_op_cert = false;
        let last_err;
        loop {
            let req = OpenSessionRequest {
                credential: Some(active.credential()),
            };

            match tokio::time::timeout(transport::RPC_TIMEOUT, client.open_session(req)).await {
                Ok(Ok(resp)) => {
                    let inner = resp.into_inner();
                    ensure!(
                        inner.session_id == active.session_id(),
                        "OpenSession returned unexpected session_id '{}' (expected '{}')",
                        inner.session_id,
                        active.session_id()
                    );
                    *crate::sync::lock(&slot.fallback_until) = None;
                    activate_slot(&agent_key, &slot, Arc::clone(&active));
                    Self::maybe_spawn_rotation_if_watched(
                        &slot, signer, grpc_url, network, party_id,
                    );
                    debug!(
                        session_id = %active.session_id(),
                        expires_at = active.expires_at(),
                        network,
                        "Activated 1-hour post-quantum (ML-DSA-65) agent session"
                    );
                    return Ok(Some(active));
                }
                Ok(Err(status))
                    if matches!(
                        status.code(),
                        tonic::Code::Unimplemented | tonic::Code::FailedPrecondition
                    ) && auth_mode == AuthMode::Auto
                        && !slot.ever_activated.load(Ordering::Acquire) =>
                {
                    *crate::sync::lock(&slot.fallback_until) =
                        Instant::now().checked_add(FALLBACK_COOLDOWN);
                    warn!(
                        code = ?status.code(),
                        "orderbook-rpc does not currently serve AgentSessionService::OpenSession ({}); \
                         staying in legacy auth mode (will re-check in {}s)",
                        status.message(),
                        FALLBACK_COOLDOWN.as_secs()
                    );
                    return Ok(None);
                }
                Ok(Err(status))
                    if transient_attempts < OPEN_SESSION_MAX_RETRIES
                        && matches!(
                            status.code(),
                            tonic::Code::ResourceExhausted | tonic::Code::Unavailable
                        ) =>
                {
                    transient_attempts = transient_attempts.saturating_add(1);
                    let delay = open_session_retry_delay();
                    warn!(
                        attempt = transient_attempts,
                        code = ?status.code(),
                        delay_ms = delay.as_millis(),
                        "AgentSessionService::OpenSession transiently failed ({}); \
                         retrying with the same session cert (0 extra party-key signatures)",
                        status.message()
                    );
                    tokio::time::sleep(delay).await;
                    continue;
                }
                Ok(Err(status))
                    if status.code() == tonic::Code::PermissionDenied
                        && signer.is_composite()
                        && !reloaded_op_cert =>
                {
                    reloaded_op_cert = true;
                    let reloaded = match signer.remote() {
                        Some(remote) => Self::reload_remote_op_cert(remote, &slot).await,
                        None => Self::reload_composite_op_cert_from_disk(&slot, &agent_key),
                    };
                    match reloaded {
                        Ok(true) => {
                            active = Arc::new(
                                Box::pin(ActiveSession::mint_async(
                                    signer,
                                    network,
                                    party_id,
                                    crate::clock::now_secs(),
                                ))
                                .await?,
                            );
                            info!(
                                party_id,
                                "Reloaded the updated composite op-cert after PermissionDenied; retrying OpenSession"
                            );
                            continue;
                        }
                        Ok(false) => {
                            last_err = Some(
                                anyhow::Error::new(status)
                                    .context("AgentSessionService::OpenSession failed"),
                            );
                            break;
                        }
                        Err(reload_err) => {
                            warn!(
                                party_id,
                                error = %reload_err,
                                "Failed reloading composite op-cert.json after PermissionDenied"
                            );
                            last_err = Some(
                                anyhow::Error::new(status)
                                    .context("AgentSessionService::OpenSession failed"),
                            );
                            break;
                        }
                    }
                }
                Ok(Err(status)) => {
                    last_err = Some(
                        anyhow::Error::new(status)
                            .context("AgentSessionService::OpenSession failed"),
                    );
                    break;
                }
                Err(_) => {
                    last_err = Some(anyhow::Error::new(tonic::Status::deadline_exceeded(
                        "AgentSessionService::OpenSession timed out",
                    )));
                    break;
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow!("AgentSessionService::OpenSession failed")))
    }

    /// Idempotently re-register the already-signed active session credential on `4185`
    /// (`UnknownAgentSession`), costing **0 party-key / KMS signatures**.
    pub async fn reopen_current(signer: &AgentSigner, grpc_url: &str) -> Result<bool> {
        match Self::reopen_current_classified(signer, grpc_url).await {
            Ok(ok) => Ok(ok),
            Err(ReopenOutcome::CertRejected(msg)) => bail!("{msg}"),
            Err(ReopenOutcome::Other(e)) => Err(e),
        }
    }

    async fn reopen_current_classified(
        signer: &AgentSigner,
        grpc_url: &str,
    ) -> std::result::Result<bool, ReopenOutcome> {
        let Some(active) = active_session_for(&signer.public_key()) else {
            return Ok(false);
        };
        let channel = transport::connect_channel(grpc_url, ChannelOpts::default())
            .await
            .map_err(ReopenOutcome::Other)?;
        let mut client = AgentSessionServiceClient::new(channel);
        let req = OpenSessionRequest {
            credential: Some(active.credential()),
        };
        let resp =
            match tokio::time::timeout(transport::RPC_TIMEOUT, client.open_session(req)).await {
                Ok(Ok(r)) => r.into_inner(),
                Ok(Err(status)) => {
                    if matches!(
                        status.code(),
                        tonic::Code::PermissionDenied
                            | tonic::Code::InvalidArgument
                            | tonic::Code::Unauthenticated
                            | tonic::Code::FailedPrecondition
                    ) {
                        return Err(ReopenOutcome::CertRejected(format!(
                            "OpenSession rejected existing session cert ({}): {}",
                            status.code(),
                            status.message()
                        )));
                    }
                    return Err(ReopenOutcome::Other(anyhow!(
                        "OpenSession re-registration failed ({}): {}",
                        status.code(),
                        status.message()
                    )));
                }
                Err(_) => {
                    return Err(ReopenOutcome::Other(anyhow!(
                        "OpenSession re-registration timed out"
                    )));
                }
            };
        if resp.session_id != active.session_id() {
            return Err(ReopenOutcome::Other(anyhow!(
                "OpenSession re-registration returned mismatched session_id"
            )));
        }
        info!(
            session_id = %active.session_id(),
            "Re-registered existing 1-hour ML-DSA-65 session (0 party-key signatures)"
        );
        Ok(true)
    }

    /// Re-register the active session for `signer` using the `grpc_url` recorded when the
    /// session was activated, coalescing concurrent `4185` recoveries per party key.
    ///
    /// If the active session has expired or the server rejects the existing certificate
    /// (revoked / server clock ahead of expiry), invalidates the stale session + JWT cache
    /// and mints a fresh 1-hour session (rate-limited to at most 1 fresh mint per 30 s).
    pub async fn reopen_for_signer(signer: &AgentSigner) -> Result<bool> {
        let agent_key = signer.public_key();
        let Some(slot) = crate::sync::read(&SESSIONS).get(&agent_key).cloned() else {
            return Ok(false);
        };
        let Some(grpc_url) = crate::sync::read(&slot.grpc_url).clone() else {
            return Ok(false);
        };
        let mut last_reopen = slot.reopen_lock.lock().await;
        if let Some(prev) = *last_reopen
            && prev.elapsed() < REOPEN_COALESCE_WINDOW
            && active_session_for(&agent_key).is_some()
        {
            return Ok(true);
        }

        let now = crate::clock::now_secs();
        let can_reregister_existing = active_session_for(&agent_key)
            .is_some_and(|active| now.saturating_add(5) < active.expires_at());
        let need_fresh_mint = if can_reregister_existing {
            match Self::reopen_current_classified(signer, &grpc_url).await {
                Ok(true) => {
                    *last_reopen = Some(Instant::now());
                    return Ok(true);
                }
                Ok(false) => true,
                Err(ReopenOutcome::CertRejected(why)) => {
                    warn!(
                        "Active ML-DSA-65 session cert rejected during 4185 recovery ({why}); \
                         invalidating cached tokens and minting a fresh session"
                    );
                    *crate::sync::write(&slot.active) = None;
                    token_cache::invalidate_for_key(&agent_key);
                    true
                }
                Err(ReopenOutcome::Other(e)) => return Err(e),
            }
        } else {
            *crate::sync::write(&slot.active) = None;
            token_cache::invalidate_for_key(&agent_key);
            slot.ever_activated.load(Ordering::Acquire) || must_refuse_legacy_fallback(&agent_key)
        };

        if !need_fresh_mint {
            return Ok(false);
        }

        let Some((network, party_id)) = crate::sync::read(&slot.meta).clone() else {
            return Ok(false);
        };
        {
            let mut last_mint = crate::sync::lock(&slot.last_fresh_mint);
            let cooldown = fresh_mint_cooldown(signer);
            if let Some(prev) = *last_mint
                && prev.elapsed() < cooldown
            {
                warn!(
                    party_id = %party_id,
                    "Skipping emergency session re-mint within {}s cooldown",
                    cooldown.as_secs()
                );
                return Ok(false);
            }
            *last_mint = Some(Instant::now());
        }
        let mode = if slot.ever_activated.load(Ordering::Acquire) {
            AuthMode::Session
        } else {
            (*crate::sync::read(&slot.auth_mode)).unwrap_or_else(AuthMode::from_env)
        };
        let activated = Box::pin(Self::open_and_activate(
            signer, &grpc_url, &network, &party_id, None, mode,
        ))
        .await?;
        if activated.is_some() {
            *last_reopen = Some(Instant::now());
            Ok(true)
        } else {
            Ok(false)
        }
    }

    /// If a previously activated 1-hour `ML-DSA-65` session has expired locally (for example,
    /// in a long-lived client created without a `Shutdown` rotator, or after a network outage
    /// longer than the rotation lead window), re-mint and activate a fresh session before signing.
    ///
    /// Fast `O(1)` no-op when a live session is already active or legacy mode is configured.
    pub async fn ensure_active_or_reopen(signer: &AgentSigner) -> Result<bool> {
        let key = signer.public_key();
        if active_session_for(&key).is_some() {
            return Ok(false);
        }
        if !must_refuse_legacy_fallback(&key) {
            return Ok(false);
        }
        Self::reopen_for_signer(signer).await
    }

    /// Ensure a 1-hour `ML-DSA-65` session is active for `config`'s party key.
    ///
    /// Fast `O(1)` in-memory return when an active session already exists for that key;
    /// if `shutdown` is `Some`, ensures a background rotation task is running while any
    /// registered `Shutdown` handle remains live.
    pub async fn ensure_for_config(
        config: &crate::config::BaseConfig,
        state_file: Option<&Path>,
        shutdown: Option<Shutdown>,
    ) -> Result<()> {
        let signer = config.signer()?;
        Self::ensure_for_signer(
            &signer,
            &config.orderbook_grpc_url,
            config.session_network(),
            &config.party_id,
            state_file,
            shutdown,
        )
        .await
    }

    /// Ensure a 1-hour `ML-DSA-65` session is active for a standalone `SealedPartyKey`
    /// (used by library embedders like `rfqv2-test` that build one-shot clients without `BaseConfig`).
    pub async fn ensure_for_key(
        key: &crate::secret::SealedPartyKey,
        grpc_url: &str,
        network: &str,
        party_id: &str,
    ) -> Result<()> {
        let signer = super::resolve(key)?;
        Self::ensure_for_signer(&signer, grpc_url, network, party_id, None, None).await
    }

    /// Mark a key created by test fixtures (`BaseConfig::test_minimal()` or fake-server
    /// test harnesses) so offline/stub unit tests that do not serve `AgentSessionService`
    /// skip session registration unless `SILVANA_AGENT_AUTH_MODE` is explicitly overridden
    /// or a session is activated. Hidden from docs — never use outside tests.
    #[cfg(any(test, feature = "testkit"))]
    #[doc(hidden)]
    pub fn mark_test_minimal_key(key: &AgentKey) {
        let slot = slot_for(key);
        slot.test_minimal_legacy.store(true, Ordering::Release);
        *crate::sync::write(&slot.auth_mode) = Some(AuthMode::Legacy);
    }

    /// Ensure a 1-hour `ML-DSA-65` session is active for an already-resolved [`AgentSigner`].
    pub async fn ensure_for_signer(
        signer: &AgentSigner,
        grpc_url: &str,
        network: &str,
        party_id: &str,
        state_file: Option<&Path>,
        shutdown: Option<Shutdown>,
    ) -> Result<()> {
        let agent_key = signer.public_key();
        Self::maybe_autoload_composite_op_cert(signer, &agent_key)?;
        let slot = slot_for(&agent_key);
        let auth_mode = if std::env::var_os(AUTH_MODE_ENV).is_none()
            && slot.test_minimal_legacy.load(Ordering::Acquire)
            && !slot.ever_activated.load(Ordering::Acquire)
        {
            AuthMode::Legacy
        } else {
            AuthMode::from_env()
        };
        Self::ensure_for_signer_with_mode(
            signer, grpc_url, network, party_id, state_file, shutdown, auth_mode,
        )
        .await
    }

    async fn ensure_for_signer_with_mode(
        signer: &AgentSigner,
        grpc_url: &str,
        network: &str,
        party_id: &str,
        state_file: Option<&Path>,
        shutdown: Option<Shutdown>,
        auth_mode: AuthMode,
    ) -> Result<()> {
        let agent_key = signer.public_key();
        Self::maybe_autoload_composite_op_cert(signer, &agent_key)?;
        let slot = slot_for(&agent_key);
        *crate::sync::write(&slot.auth_mode) = Some(auth_mode);
        if !grpc_url.trim().is_empty() {
            *crate::sync::write(&slot.grpc_url) = Some(grpc_url.to_string());
        }
        if !network.trim().is_empty() && !party_id.trim().is_empty() {
            *crate::sync::write(&slot.meta) = Some((network.to_string(), party_id.to_string()));
        }
        if let Some(sd) = shutdown {
            slot.add_watcher(sd);
        }
        Self::attach_state_archive(&slot, signer, state_file);
        let now = crate::clock::now_secs();
        if let Some(active) = active_session_for(&agent_key) {
            Self::maybe_spawn_rotation_if_watched(&slot, signer, grpc_url, network, party_id);
            let near_expiry_without_rotator = slot.next_live_watcher().is_none()
                && active.expires_at().saturating_sub(now) < ROTATION_LEAD_SECS;
            if !near_expiry_without_rotator {
                return Ok(());
            }
        }

        let _activate_guard = slot.activate_lock.lock().await;
        let now_after_lock = crate::clock::now_secs();
        if let Some(active) = active_session_for(&agent_key) {
            Self::maybe_spawn_rotation_if_watched(&slot, signer, grpc_url, network, party_id);
            let still_near_expiry = slot.next_live_watcher().is_none()
                && active.expires_at().saturating_sub(now_after_lock) < ROTATION_LEAD_SECS;
            if !still_near_expiry {
                return Ok(());
            }
        }
        if auth_mode == AuthMode::Auto && !slot.ever_activated.load(Ordering::Acquire) {
            let in_cooldown =
                crate::sync::lock(&slot.fallback_until).is_some_and(|until| Instant::now() < until);
            if in_cooldown {
                return Ok(());
            }
        }

        let effective_mode = if slot.ever_activated.load(Ordering::Acquire) {
            AuthMode::Session
        } else {
            auth_mode
        };
        match Box::pin(Self::open_and_activate(
            signer,
            grpc_url,
            network,
            party_id,
            state_file,
            effective_mode,
        ))
        .await
        {
            Ok(Some(_)) | Ok(None) => Ok(()),
            Err(e) => {
                if effective_mode == AuthMode::Session || must_refuse_legacy_fallback(&agent_key) {
                    return Err(e);
                }
                *crate::sync::lock(&slot.fallback_until) =
                    Instant::now().checked_add(FALLBACK_COOLDOWN);
                warn!(
                    party_id,
                    "1-hour ML-DSA-65 session activation failed in auto mode \
                     (falling back to legacy for {}s): {e}",
                    FALLBACK_COOLDOWN.as_secs()
                );
                Ok(())
            }
        }
    }

    fn maybe_spawn_rotation_if_watched(
        slot: &Arc<KeySessionSlot>,
        signer: &AgentSigner,
        grpc_url: &str,
        network: &str,
        party_id: &str,
    ) {
        if slot.next_live_watcher().is_none() {
            return;
        }
        let mut task_guard = crate::sync::lock(&slot.rotation_task);
        let needs_spawn = task_guard.as_ref().is_none_or(|h| h.is_finished());
        if needs_spawn {
            *task_guard = Self::spawn_slot_rotation_task(
                Arc::clone(slot),
                signer.clone(),
                grpc_url.to_string(),
                network.to_string(),
                party_id.to_string(),
            );
        }
    }

    #[cfg(test)]
    fn ensure_rotation_task(
        slot: &Arc<KeySessionSlot>,
        signer: &AgentSigner,
        grpc_url: &str,
        network: &str,
        party_id: &str,
        shutdown: Shutdown,
    ) {
        slot.add_watcher(shutdown);
        Self::maybe_spawn_rotation_if_watched(slot, signer, grpc_url, network, party_id);
    }

    fn spawn_slot_rotation_task(
        slot: Arc<KeySessionSlot>,
        signer: AgentSigner,
        grpc_url: String,
        network: String,
        party_id: String,
    ) -> Option<JoinHandle<()>> {
        crate::supervise::try_spawn("agent-session-rotation", async move {
            let mut skip_next_wait = false;
            while let Some(watcher) = slot.next_live_watcher() {
                if skip_next_wait {
                    skip_next_wait = false;
                } else {
                    let wait_secs = match active_session_for(&signer.public_key()) {
                        Some(active) => {
                            let now = crate::clock::now_secs();
                            let mut jitter_bytes = [0u8; 4];
                            let jitter =
                                if rand::rngs::SysRng.try_fill_bytes(&mut jitter_bytes).is_ok() {
                                    u64::from(u32::from_le_bytes(jitter_bytes))
                                        % ROTATION_JITTER_SECS
                                } else {
                                    0
                                };
                            let target = active
                                .expires_at()
                                .saturating_sub(ROTATION_LEAD_SECS.saturating_add(jitter));
                            target.saturating_sub(now).max(30)
                        }
                        None if slot.ever_activated.load(Ordering::Acquire) => 0,
                        None => 60,
                    };
                    if wait_secs > 0 && watcher.sleep(Duration::from_secs(wait_secs)).await {
                        // Re-check whether another stack/caller sharing this key is still alive.
                        continue;
                    }
                }
                let current_url = crate::sync::read(&slot.grpc_url)
                    .clone()
                    .unwrap_or_else(|| grpc_url.clone());
                match Self::open_and_activate(
                    &signer,
                    &current_url,
                    &network,
                    &party_id,
                    None,
                    AuthMode::Session,
                )
                .await
                {
                    Ok(Some(next)) => {
                        debug!(
                            session_id = %next.session_id(),
                            expires_at = next.expires_at(),
                            "Rotated 1-hour post-quantum (ML-DSA-65) agent session"
                        );
                    }
                    Ok(None) => {}
                    Err(e) => {
                        warn!(
                            "Failed to rotate 1-hour ML-DSA-65 agent session (will retry in 30s): {e}"
                        );
                        let Some(w) = slot.next_live_watcher() else {
                            break;
                        };
                        let _ = w.sleep(Duration::from_secs(30)).await;
                        skip_next_wait = true;
                    }
                }
            }
        })
    }

    /// Spawn a background task that proactively rotates the 1-hour `ML-DSA-65` session
    /// ~10 minutes (+ 0..60 s jitter) before expiry until `shutdown` fires.
    pub fn spawn_rotation_task(
        signer: AgentSigner,
        grpc_url: String,
        network: String,
        party_id: String,
        shutdown: Shutdown,
    ) -> Option<JoinHandle<()>> {
        let slot = slot_for(&signer.public_key());
        if !grpc_url.trim().is_empty() {
            *crate::sync::write(&slot.grpc_url) = Some(grpc_url.clone());
        }
        if !network.trim().is_empty() && !party_id.trim().is_empty() {
            *crate::sync::write(&slot.meta) = Some((network.clone(), party_id.clone()));
        }
        slot.add_watcher(shutdown);
        Self::spawn_slot_rotation_task(slot, signer, grpc_url, network, party_id)
    }

    /// Activate a freshly minted 1-hour `ML-DSA-65` session directly in memory for unit tests
    /// (performs the real party-key signature & guard validation without requiring a live RPC server).
    #[cfg(test)]
    pub(crate) fn activate_local_for_tests(
        signer: &AgentSigner,
        network: &str,
        party_id: &str,
        now_secs: u64,
    ) -> Result<Arc<ActiveSession>> {
        let agent_key = signer.public_key();
        Self::maybe_autoload_composite_op_cert(signer, &agent_key)?;
        let slot = slot_for(&agent_key);
        *crate::sync::write(&slot.auth_mode) = Some(AuthMode::Session);
        let active = Arc::new(ActiveSession::mint(signer, network, party_id, now_secs)?);
        activate_slot(&agent_key, &slot, Arc::clone(&active));
        Ok(active)
    }

    /// Clear any session state for `key` (tests only).
    #[cfg(test)]
    pub(crate) fn clear_for_tests(key: &AgentKey) {
        crate::sync::write(&SESSIONS).remove(key);
        token_cache::invalidate_for_key(key);
    }
}

/// Remove any in-memory composite operational key certificate bundle registered for `agent_key`.
pub fn clear_composite_op_cert(agent_key: &agent_control::AgentKey) {
    SessionManager::clear_composite_op_cert(agent_key);
}

/// Remove any recorded on-disk `op-cert.json` path registered for `agent_key`.
pub fn clear_composite_op_cert_path(agent_key: &agent_control::AgentKey) {
    SessionManager::clear_composite_op_cert_path(agent_key);
}

enum ReopenOutcome {
    CertRejected(String),
    Other(anyhow::Error),
}

fn activate_slot(agent_key: &AgentKey, slot: &KeySessionSlot, active: Arc<ActiveSession>) {
    let archive = crate::sync::read(&slot.archive).clone();
    if let Some(archive) = archive {
        save_or_retry(archive, Arc::clone(&active));
    }
    {
        let mut known = crate::sync::write(&slot.known_public_certs);
        if known.len() >= MAX_KNOWN_PUBLIC_CERTS {
            let now = crate::clock::now_secs();
            known.retain(|_, cert| {
                now <= cert.cert.expires_at.saturating_add(ARCHIVE_RETENTION_SECS)
            });
            if known.len() >= MAX_KNOWN_PUBLIC_CERTS {
                known.clear();
            }
        }
        known.insert(
            active.session_id().to_string(),
            active.verified_cert().clone(),
        );
    }
    *crate::sync::write(&slot.active) = Some(active);
    slot.ever_activated.store(true, Ordering::Release);
    token_cache::invalidate_for_key(agent_key);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::Secret;

    #[tokio::test]
    async fn rotation_task_survives_first_shutdown_and_respawns_after_all_stop() {
        let mut seed = test_keys::seed32("agent_logic.session.rotation");
        let party_id = crate::control_store::testing::party_for(seed, "rot")
            .unwrap()
            .to_string();
        let sealed = Secret::seal(&mut seed).unwrap();
        let signer = crate::signer::resolve(&sealed).unwrap();
        let key = signer.public_key();
        SessionManager::clear_for_tests(&key);

        let now = crate::clock::now_secs();
        SessionManager::activate_local_for_tests(&signer, "devnet", &party_id, now).unwrap();

        let sd1 = Shutdown::new();
        let sd2 = Shutdown::new();
        let slot = slot_for(&key);
        SessionManager::ensure_rotation_task(
            &slot,
            &signer,
            "http://127.0.0.1:1",
            "devnet",
            &party_id,
            sd1.clone(),
        );
        SessionManager::ensure_rotation_task(
            &slot,
            &signer,
            "http://127.0.0.1:1",
            "devnet",
            &party_id,
            sd2.clone(),
        );

        // Stopping only the first stack must NOT terminate rotation while sd2 is alive.
        sd1.signal();
        tokio::time::sleep(Duration::from_millis(30)).await;
        {
            let guard = crate::sync::lock(&slot.rotation_task);
            assert!(
                guard.as_ref().is_some_and(|h| !h.is_finished()),
                "rotation task must stay alive while another Shutdown watcher is active"
            );
        }

        // Stopping the last active stack ends the rotation task cleanly.
        sd2.signal();
        for _ in 0..40 {
            if crate::sync::lock(&slot.rotation_task)
                .as_ref()
                .is_some_and(|h| h.is_finished())
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert!(
            crate::sync::lock(&slot.rotation_task)
                .as_ref()
                .is_some_and(|h| h.is_finished()),
            "rotation task should exit once all Shutdown watchers are signalled"
        );

        // Re-adding a dynamic stack later must spawn a fresh rotation task.
        let sd3 = Shutdown::new();
        SessionManager::ensure_rotation_task(
            &slot,
            &signer,
            "http://127.0.0.1:1",
            "devnet",
            &party_id,
            sd3.clone(),
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
        {
            let guard = crate::sync::lock(&slot.rotation_task);
            assert!(
                guard.as_ref().is_some_and(|h| !h.is_finished()),
                "re-adding a stack after shutdown must spawn a fresh rotation task"
            );
        }
        sd3.signal();
        SessionManager::clear_for_tests(&key);
    }

    #[tokio::test]
    async fn weak_shutdown_watcher_deduplicates_and_prunes_dropped_handles() {
        let mut seed = test_keys::seed32("agent_logic.session.watchers");
        let sealed = Secret::seal(&mut seed).unwrap();
        let signer = crate::signer::resolve(&sealed).unwrap();
        let key = signer.public_key();
        SessionManager::clear_for_tests(&key);

        let slot = slot_for(&key);
        let sd = Shutdown::new();
        slot.add_watcher(sd.clone());
        slot.add_watcher(sd.clone());
        assert_eq!(crate::sync::lock(&slot.shutdown_watchers).len(), 1);
        assert!(slot.next_live_watcher().is_some());

        // Dropping the owning Shutdown without signalling must prune the watcher cleanly.
        drop(sd);
        assert!(slot.next_live_watcher().is_none());
        assert!(crate::sync::lock(&slot.shutdown_watchers).is_empty());
        SessionManager::clear_for_tests(&key);
    }

    #[tokio::test]
    async fn fallback_cooldown_suppresses_repeated_attempts_in_auto_mode() {
        let mut seed = test_keys::seed32("agent_logic.session.cooldown");
        let party_id = crate::control_store::testing::party_for(seed, "cool")
            .unwrap()
            .to_string();
        let sealed = Secret::seal(&mut seed).unwrap();
        let signer = crate::signer::resolve(&sealed).unwrap();
        let key = signer.public_key();
        SessionManager::clear_for_tests(&key);

        let slot = slot_for(&key);
        *crate::sync::lock(&slot.fallback_until) = Some(Instant::now() + Duration::from_secs(60));
        // Even with an unreachable URL, cooldown returns Ok(()) immediately with 0 party-key sigs.
        let before = super::super::signing_audit_snapshot().party.session_cert;
        SessionManager::ensure_for_signer_with_mode(
            &signer,
            "http://127.0.0.1:1",
            "devnet",
            &party_id,
            None,
            None,
            AuthMode::Auto,
        )
        .await
        .unwrap();
        let after = super::super::signing_audit_snapshot().party.session_cert;
        assert_eq!(before, after, "cooldown must not burn party-key signatures");
        SessionManager::clear_for_tests(&key);
    }

    #[tokio::test]
    async fn default_auth_mode_is_session_and_refuses_legacy_fallback_after_failed_open() {
        assert_eq!(AuthMode::default(), AuthMode::Session);

        let mut seed = test_keys::seed32("agent_logic.session.strict_session");
        let party_id = crate::control_store::testing::party_for(seed, "strict-session")
            .unwrap()
            .to_string();
        let sealed = Secret::seal(&mut seed).unwrap();
        let signer = crate::signer::resolve(&sealed).unwrap();
        let key = signer.public_key();
        SessionManager::clear_for_tests(&key);

        let err = SessionManager::ensure_for_signer_with_mode(
            &signer,
            "http://127.0.0.1:1",
            "devnet",
            &party_id,
            None,
            None,
            AuthMode::default(),
        )
        .await
        .unwrap_err();
        assert!(
            !err.to_string().is_empty(),
            "Session mode must fail closed when OpenSession cannot reach orderbook-rpc"
        );
        assert!(
            must_refuse_legacy_fallback(&key),
            "slot registered under default Session mode must refuse legacy jwk fallback"
        );
        let jwt_err = signer
            .sign_jwt(&super::super::JwtRequest {
                sub: &party_id,
                role: "agent",
                ttl_secs: 900,
                node_name: None,
                venue_branch: None,
            })
            .unwrap_err();
        assert!(
            jwt_err.to_string().contains("ML-DSA-65 session required"),
            "unexpected error: {jwt_err}"
        );
        SessionManager::clear_for_tests(&key);
    }

    #[tokio::test]
    async fn reopen_for_signer_mints_fresh_session_when_existing_cert_rejected() {
        use orderbook_proto::orderbook::OpenSessionResponse;
        use std::convert::Infallible;
        use std::task::{Context, Poll};
        use tonic::codegen::http;

        #[derive(Clone)]
        struct MockAgentSessionServer(Arc<Mutex<Option<String>>>);

        impl tonic::server::NamedService for MockAgentSessionServer {
            const NAME: &'static str = "silvana.orderbook.v1.AgentSessionService";
        }

        struct OpenSessionSvc(Arc<Mutex<Option<String>>>);
        impl tonic::server::UnaryService<OpenSessionRequest> for OpenSessionSvc {
            type Response = OpenSessionResponse;
            type Future = tonic::codegen::BoxFuture<tonic::Response<Self::Response>, tonic::Status>;

            fn call(&mut self, request: tonic::Request<OpenSessionRequest>) -> Self::Future {
                let rejected = Arc::clone(&self.0);
                Box::pin(async move {
                    let cred = request
                        .into_inner()
                        .credential
                        .ok_or_else(|| tonic::Status::invalid_argument("missing credential"))?;
                    let sid = compute_session_id(&cred.cert_canonical);
                    if rejected.lock().unwrap().as_deref() == Some(sid.as_str()) {
                        return Err(tonic::Status::permission_denied("session revoked"));
                    }
                    Ok(tonic::Response::new(OpenSessionResponse {
                        session_id: sid,
                        expires_at_unix: crate::clock::now_secs() + 3600,
                    }))
                })
            }
        }

        struct TestProstCodec<T, U>(std::marker::PhantomData<(T, U)>);
        struct TestEncoder<T>(std::marker::PhantomData<T>);
        struct TestDecoder<U>(std::marker::PhantomData<U>);
        impl<T: prost::Message + 'static> tonic::codec::Encoder for TestEncoder<T> {
            type Item = T;
            type Error = tonic::Status;
            fn encode(
                &mut self,
                item: Self::Item,
                dst: &mut tonic::codec::EncodeBuf<'_>,
            ) -> std::result::Result<(), Self::Error> {
                item.encode(dst)
                    .map_err(|e| tonic::Status::internal(e.to_string()))
            }
        }
        impl<U: prost::Message + Default + 'static> tonic::codec::Decoder for TestDecoder<U> {
            type Item = U;
            type Error = tonic::Status;
            fn decode(
                &mut self,
                src: &mut tonic::codec::DecodeBuf<'_>,
            ) -> std::result::Result<Option<Self::Item>, Self::Error> {
                U::decode(src)
                    .map(Some)
                    .map_err(|e| tonic::Status::internal(e.to_string()))
            }
        }
        impl<T: prost::Message + 'static, U: prost::Message + Default + 'static> tonic::codec::Codec
            for TestProstCodec<T, U>
        {
            type Encode = T;
            type Decode = U;
            type Encoder = TestEncoder<T>;
            type Decoder = TestDecoder<U>;
            fn encoder(&mut self) -> Self::Encoder {
                TestEncoder(std::marker::PhantomData)
            }
            fn decoder(&mut self) -> Self::Decoder {
                TestDecoder(std::marker::PhantomData)
            }
        }

        impl<B> tonic::codegen::Service<http::Request<B>> for MockAgentSessionServer
        where
            B: tonic::codegen::Body + Send + 'static,
            B::Error: Into<tonic::codegen::StdError> + Send + 'static,
        {
            type Response = http::Response<tonic::body::Body>;
            type Error = Infallible;
            type Future = tonic::codegen::BoxFuture<Self::Response, Infallible>;

            fn poll_ready(
                &mut self,
                _: &mut Context<'_>,
            ) -> Poll<std::result::Result<(), Infallible>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, req: http::Request<B>) -> Self::Future {
                let rejected = Arc::clone(&self.0);
                Box::pin(async move {
                    let mut grpc = tonic::server::Grpc::new(TestProstCodec::<
                        OpenSessionResponse,
                        OpenSessionRequest,
                    >(
                        std::marker::PhantomData
                    ));
                    Ok(grpc.unary(OpenSessionSvc(rejected), req).await)
                })
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let rejected_sid = Arc::new(Mutex::new(None::<String>));
        let mock_rejected = Arc::clone(&rejected_sid);

        let server_handle = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(MockAgentSessionServer(mock_rejected))
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );

        let mut seed = test_keys::seed32("agent_logic.session.remint");
        let party_id = crate::control_store::testing::party_for(seed, "remint")
            .unwrap()
            .to_string();
        let sealed = Secret::seal(&mut seed).unwrap();
        let signer = crate::signer::resolve(&sealed).unwrap();
        let key = signer.public_key();
        SessionManager::clear_for_tests(&key);

        let initial = SessionManager::open_and_activate(
            &signer,
            &url,
            "devnet",
            &party_id,
            None,
            AuthMode::Session,
        )
        .await
        .unwrap()
        .expect("initial session active");
        let sid1 = initial.session_id().to_string();

        // Populate TOKEN_CACHE with sid1 JWT.
        let jwt1 = signer
            .sign_jwt(&super::super::JwtRequest {
                sub: &party_id,
                role: "agent",
                ttl_secs: 900,
                node_name: None,
                venue_branch: None,
            })
            .unwrap();

        // Server revokes sid1; reopen_for_signer must invalidate sid1 + TOKEN_CACHE and mint sid2.
        *rejected_sid.lock().unwrap() = Some(sid1.clone());
        let recovered = SessionManager::reopen_for_signer(&signer).await.unwrap();
        assert!(
            recovered,
            "reopen_for_signer must recover by minting a fresh session"
        );

        let sid2 = active_session_for(&key)
            .expect("fresh session must be active")
            .session_id()
            .to_string();
        assert_ne!(sid1, sid2, "revoked sid1 must be replaced by fresh sid2");

        let jwt2 = signer
            .sign_jwt(&super::super::JwtRequest {
                sub: &party_id,
                role: "agent",
                ttl_secs: 900,
                node_name: None,
                venue_branch: None,
            })
            .unwrap();
        assert_ne!(
            jwt1, jwt2,
            "TOKEN_CACHE must not return stale sid1 JWT after re-mint"
        );

        server_handle.abort();
        SessionManager::clear_for_tests(&key);
    }

    #[tokio::test]
    async fn ensure_attaches_state_archive_on_fast_path_and_reopens_expired_session() {
        use orderbook_proto::orderbook::OpenSessionResponse;
        use std::convert::Infallible;
        use std::sync::atomic::AtomicUsize;
        use std::task::{Context, Poll};
        use tonic::codegen::http;

        #[derive(Clone)]
        struct RetryableSessionServer {
            fail_first_n: Arc<AtomicUsize>,
            seen_sids: Arc<Mutex<Vec<String>>>,
        }

        impl tonic::server::NamedService for RetryableSessionServer {
            const NAME: &'static str = "silvana.orderbook.v1.AgentSessionService";
        }

        struct Svc(RetryableSessionServer);
        impl tonic::server::UnaryService<OpenSessionRequest> for Svc {
            type Response = OpenSessionResponse;
            type Future = tonic::codegen::BoxFuture<tonic::Response<Self::Response>, tonic::Status>;

            fn call(&mut self, request: tonic::Request<OpenSessionRequest>) -> Self::Future {
                let server = self.0.clone();
                Box::pin(async move {
                    let cred = request
                        .into_inner()
                        .credential
                        .ok_or_else(|| tonic::Status::invalid_argument("missing credential"))?;
                    let sid = compute_session_id(&cred.cert_canonical);
                    server.seen_sids.lock().unwrap().push(sid.clone());
                    let prev = server.fail_first_n.load(Ordering::Acquire);
                    if prev > 0 {
                        server.fail_first_n.fetch_sub(1, Ordering::AcqRel);
                        return Err(tonic::Status::resource_exhausted("too many opens"));
                    }
                    Ok(tonic::Response::new(OpenSessionResponse {
                        session_id: sid,
                        expires_at_unix: crate::clock::now_secs() + 3600,
                    }))
                })
            }
        }

        struct TestCodec<T, U>(std::marker::PhantomData<(T, U)>);
        struct TestEnc<T>(std::marker::PhantomData<T>);
        struct TestDec<U>(std::marker::PhantomData<U>);
        impl<T: prost::Message + 'static> tonic::codec::Encoder for TestEnc<T> {
            type Item = T;
            type Error = tonic::Status;
            fn encode(
                &mut self,
                item: Self::Item,
                dst: &mut tonic::codec::EncodeBuf<'_>,
            ) -> std::result::Result<(), Self::Error> {
                item.encode(dst)
                    .map_err(|e| tonic::Status::internal(e.to_string()))
            }
        }
        impl<U: prost::Message + Default + 'static> tonic::codec::Decoder for TestDec<U> {
            type Item = U;
            type Error = tonic::Status;
            fn decode(
                &mut self,
                src: &mut tonic::codec::DecodeBuf<'_>,
            ) -> std::result::Result<Option<Self::Item>, Self::Error> {
                U::decode(src)
                    .map(Some)
                    .map_err(|e| tonic::Status::internal(e.to_string()))
            }
        }
        impl<T: prost::Message + 'static, U: prost::Message + Default + 'static> tonic::codec::Codec
            for TestCodec<T, U>
        {
            type Encode = T;
            type Decode = U;
            type Encoder = TestEnc<T>;
            type Decoder = TestDec<U>;
            fn encoder(&mut self) -> Self::Encoder {
                TestEnc(std::marker::PhantomData)
            }
            fn decoder(&mut self) -> Self::Decoder {
                TestDec(std::marker::PhantomData)
            }
        }
        impl<B> tonic::codegen::Service<http::Request<B>> for RetryableSessionServer
        where
            B: tonic::codegen::Body + Send + 'static,
            B::Error: Into<tonic::codegen::StdError> + Send + 'static,
        {
            type Response = http::Response<tonic::body::Body>;
            type Error = Infallible;
            type Future = tonic::codegen::BoxFuture<Self::Response, Infallible>;
            fn poll_ready(
                &mut self,
                _: &mut Context<'_>,
            ) -> Poll<std::result::Result<(), Infallible>> {
                Poll::Ready(Ok(()))
            }
            fn call(&mut self, req: http::Request<B>) -> Self::Future {
                let server = self.clone();
                Box::pin(async move {
                    let mut grpc = tonic::server::Grpc::new(TestCodec::<
                        OpenSessionResponse,
                        OpenSessionRequest,
                    >(
                        std::marker::PhantomData
                    ));
                    Ok(grpc.unary(Svc(server), req).await)
                })
            }
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let seen_sids = Arc::new(Mutex::new(Vec::<String>::new()));
        let mock = RetryableSessionServer {
            fail_first_n: Arc::new(AtomicUsize::new(1)),
            seen_sids: Arc::clone(&seen_sids),
        };
        let server_handle = tokio::spawn(
            tonic::transport::Server::builder()
                .add_service(mock)
                .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
        );

        let mut seed = test_keys::seed32("agent_logic.session.archive_reopen");
        let party_id = crate::control_store::testing::party_for(seed, "archive-reopen")
            .unwrap()
            .to_string();
        let sealed = Secret::seal(&mut seed).unwrap();
        let signer = crate::signer::resolve(&sealed).unwrap();
        let key = signer.public_key();
        SessionManager::clear_for_tests(&key);

        // 1. Initial OpenSession hits one ResourceExhausted and retries with the SAME cert (0 extra party sigs).
        SessionManager::ensure_for_signer_with_mode(
            &signer,
            &url,
            "devnet",
            &party_id,
            None,
            None,
            AuthMode::Session,
        )
        .await
        .unwrap();
        let sid1 = active_session_for(&key).unwrap().session_id().to_string();
        {
            let seen = seen_sids.lock().unwrap();
            assert_eq!(seen.len(), 2, "expected 1 ResourceExhausted + 1 retry");
            assert_eq!(seen[0], sid1);
            assert_eq!(
                seen[1], sid1,
                "retry must reuse the exact same minted session cert"
            );
        }

        // 2. Subsequent ensure_for_signer_with_mode with Some(state_file) hits fast-path
        //    but STILL attaches archive_dir and persists sid1 to disk.
        let tmp_dir = std::env::temp_dir().join(format!(
            "silvana-session-archive-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        let state_file = tmp_dir.join("agent_state.json");
        SessionManager::ensure_for_signer_with_mode(
            &signer,
            &url,
            "devnet",
            &party_id,
            Some(&state_file),
            None,
            AuthMode::Session,
        )
        .await
        .unwrap();
        let archived_path = sessions_archive_dir(&state_file).join(format!("{sid1}.json"));
        assert!(
            archived_path.exists(),
            "fast-path ensure with state_file must persist active cert to {}",
            archived_path.display()
        );

        // 3. Simulate local 60-minute expiry: slot.active holds an expired session so
        //    active_session_for returns None, sign_jwt fails with local expired error,
        //    and ensure_active_or_reopen skips re-registering the expired cert and mints fresh.
        let mut expired =
            ActiveSession::mint(&signer, "devnet", &party_id, crate::clock::now_secs()).unwrap();
        expired.verified.cert.expires_at = crate::clock::now_secs().saturating_sub(10);
        {
            let slot = slot_for(&key);
            *crate::sync::write(&slot.active) = Some(Arc::new(expired));
        }
        assert!(active_session_for(&key).is_none());
        let local_err = signer
            .sign_jwt(&super::super::JwtRequest {
                sub: &party_id,
                role: "agent",
                ttl_secs: 900,
                node_name: None,
                venue_branch: None,
            })
            .unwrap_err();
        assert!(is_local_expired_session_error(&local_err));

        let reopened = SessionManager::ensure_active_or_reopen(&signer)
            .await
            .unwrap();
        assert!(
            reopened,
            "ensure_active_or_reopen must mint a fresh session after 60m expiry"
        );
        let sid2 = active_session_for(&key).unwrap().session_id().to_string();
        assert_ne!(sid1, sid2);

        let _ = std::fs::remove_dir_all(&tmp_dir);
        server_handle.abort();
        SessionManager::clear_for_tests(&key);
    }

    fn composite_p384_scalar(tag: u8) -> [u8; 48] {
        test_keys::p384::scalar(format!("agent_logic.session.composite_p384.{tag}"))
    }

    fn composite_mldsa_seed(tag: u8) -> [u8; 32] {
        test_keys::mldsa65::seed(format!("agent_logic.session.composite_mldsa65.{tag}"))
    }

    fn test_composite_spkis(
        tag: u8,
    ) -> (
        PartyPublicKey,
        PartyPublicKey,
        [u8; message_signing::P384_SPKI_LEN],
        [u8; message_signing::ML_DSA_65_SPKI_LEN],
    ) {
        let mut p384_scalar = composite_p384_scalar(tag);
        let mut mldsa_seed = composite_mldsa_seed(tag);
        let p384_pk = crate::config::derive_party_public_key(
            &crate::secret::SealedPartyKey::seal_p384(&mut p384_scalar).unwrap(),
        )
        .unwrap();
        let mldsa_pk = crate::config::derive_party_public_key(
            &crate::secret::SealedPartyKey::seal_ml_dsa_65_seed(&mut mldsa_seed).unwrap(),
        )
        .unwrap();
        let p384_spki = *p384_pk.p384_spki_bytes().unwrap();
        let mldsa_spki = *mldsa_pk.ml_dsa_65_spki_bytes().unwrap();
        (p384_pk, mldsa_pk, p384_spki, mldsa_spki)
    }

    fn make_test_op_cert_bundle(
        dnd_serial: u32,
        ptp_serial: u32,
        root_p384: &PartyPublicKey,
        root_mldsa: &PartyPublicKey,
        op_p384: &PartyPublicKey,
        op_mldsa: &PartyPublicKey,
        root_links: Vec<PersistedRootLink>,
    ) -> OpCertBundle {
        let cert = OperationalKeyCert {
            network: "devnet".to_string(),
            party_id:
                "comp-test::1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
            dnd_serial,
            ptp_serial,
            root_p384_public_key: root_p384.clone(),
            root_mldsa65_public_key: root_mldsa.clone(),
            op_p384_public_key: op_p384.clone(),
            op_mldsa65_public_key: op_mldsa.clone(),
            issued_at: 1_700_000_000,
        };
        let framed_sig = message_signing::encode_composite_p384_mldsa65_signature(
            &[0x30; 70],
            &[0x11; message_signing::ML_DSA_65_SIGNATURE_LEN],
        )
        .unwrap();
        OpCertBundle {
            op_cert_canonical_b64: STANDARD.encode(cert.canonical_bytes().unwrap()),
            op_cert_sig_b64: STANDARD.encode(framed_sig),
            root_links,
        }
    }

    #[test]
    fn reload_composite_op_cert_from_disk_detects_updated_bundle() {
        let (r1_p384, r1_mldsa, r1_p384_spki, r1_mldsa_spki) = test_composite_spkis(0x11);
        let (r2_p384, r2_mldsa, _, _) = test_composite_spkis(0x22);
        let (op_p384, op_mldsa, op_p384_spki, op_mldsa_spki) = test_composite_spkis(0x33);
        let key = AgentKey::composite_p384_mldsa65(
            &r1_p384_spki,
            &r1_mldsa_spki,
            &op_p384_spki,
            &op_mldsa_spki,
        )
        .unwrap();
        SessionManager::clear_for_tests(&key);
        let tmp_dir = std::env::temp_dir().join(format!(
            "silvana-op-cert-reload-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let path = tmp_dir.join("op-cert.json");

        let b1 =
            make_test_op_cert_bundle(1, 1, &r1_p384, &r1_mldsa, &op_p384, &op_mldsa, Vec::new());
        std::fs::write(&path, serde_json::to_vec(&b1).unwrap()).unwrap();
        SessionManager::set_composite_op_cert(&key, b1.clone());
        SessionManager::set_composite_op_cert_path(&key, path.clone());

        let slot = slot_for(&key);
        assert!(
            !SessionManager::reload_composite_op_cert_from_disk(&slot, &key).unwrap(),
            "unchanged op-cert.json must return false"
        );

        let link = RootRotationLink {
            network: "devnet".to_string(),
            party_id:
                "comp-test::1220aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
                    .to_string(),
            from_dnd_serial: 1,
            to_dnd_serial: 2,
            old_root_p384_public_key: r1_p384,
            old_root_mldsa65_public_key: r1_mldsa,
            new_root_p384_public_key: r2_p384.clone(),
            new_root_mldsa65_public_key: r2_mldsa.clone(),
            issued_at: 1_700_000_060,
        };
        let framed_sig = message_signing::encode_composite_p384_mldsa65_signature(
            &[0x30; 70],
            &[0x22; message_signing::ML_DSA_65_SIGNATURE_LEN],
        )
        .unwrap();
        let b2 = make_test_op_cert_bundle(
            2,
            1,
            &r2_p384,
            &r2_mldsa,
            &op_p384,
            &op_mldsa,
            vec![PersistedRootLink {
                link_canonical_b64: STANDARD.encode(link.canonical_bytes().unwrap()),
                old_root_sig_b64: STANDARD.encode(&framed_sig),
                new_root_sig_b64: STANDARD.encode(&framed_sig),
            }],
        );
        std::fs::write(&path, serde_json::to_vec(&b2).unwrap()).unwrap();
        assert!(
            SessionManager::reload_composite_op_cert_from_disk(&slot, &key).unwrap(),
            "root-rotated op-cert.json with matching operational keys must reload and return true"
        );
        let reloaded = SessionManager::composite_op_cert(&key).unwrap();
        assert_eq!(reloaded.op_cert_canonical_b64, b2.op_cert_canonical_b64);
        assert_eq!(reloaded.root_links.len(), 1);

        let _ = std::fs::remove_dir_all(&tmp_dir);
        SessionManager::clear_for_tests(&key);
    }

    #[test]
    fn reload_composite_op_cert_from_disk_ignores_mismatched_op_keys_and_clear_removes_bundle() {
        let (r_p384, r_mldsa, r_p384_spki, r_mldsa_spki) = test_composite_spkis(0x41);
        let (op1_p384, op1_mldsa, op1_p384_spki, op1_mldsa_spki) = test_composite_spkis(0x42);
        let (op2_p384, op2_mldsa, _, _) = test_composite_spkis(0x43);

        let key = AgentKey::composite_p384_mldsa65(
            &r_p384_spki,
            &r_mldsa_spki,
            &op1_p384_spki,
            &op1_mldsa_spki,
        )
        .unwrap();
        SessionManager::clear_for_tests(&key);

        let tmp_dir = std::env::temp_dir().join(format!(
            "silvana-op-cert-mismatch-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let path = tmp_dir.join("op-cert.json");

        let b_old =
            make_test_op_cert_bundle(1, 1, &r_p384, &r_mldsa, &op1_p384, &op1_mldsa, Vec::new());
        SessionManager::set_composite_op_cert(&key, b_old.clone());
        SessionManager::set_composite_op_cert_path(&key, path.clone());

        // Write a post-operational-rotation op-cert.json for op2 keys onto disk.
        let b_new_op =
            make_test_op_cert_bundle(1, 2, &r_p384, &r_mldsa, &op2_p384, &op2_mldsa, Vec::new());
        std::fs::write(&path, serde_json::to_vec(&b_new_op).unwrap()).unwrap();

        let slot = slot_for(&key);
        assert!(
            !SessionManager::reload_composite_op_cert_from_disk(&slot, &key).unwrap(),
            "op-cert.json for rotated operational keys must not poison old_signer's slot"
        );
        let kept = SessionManager::composite_op_cert(&key).unwrap();
        assert_eq!(kept.op_cert_canonical_b64, b_old.op_cert_canonical_b64);

        // Non-composite AgentKey also refuses reload.
        let non_comp = AgentKey::Ed25519(test_keys::dummy::<32>("session.non_composite"));
        assert!(
            !SessionManager::reload_composite_op_cert_from_disk(&slot, &non_comp).unwrap(),
            "non-composite AgentKey must ignore composite op-cert reload"
        );

        // clear_composite_op_cert removes the cached bundle without breaking the slot.
        SessionManager::clear_composite_op_cert(&key);
        assert!(SessionManager::composite_op_cert(&key).is_none());

        // Top-level clear_composite_op_cert helper works identically and does not allocate on miss.
        SessionManager::set_composite_op_cert(&key, b_old);
        assert!(SessionManager::composite_op_cert(&key).is_some());
        clear_composite_op_cert(&key);
        assert!(SessionManager::composite_op_cert(&key).is_none());

        let unknown = AgentKey::Ed25519(test_keys::dummy::<32>("session.unknown_op_cert"));
        SessionManager::clear_for_tests(&unknown);
        clear_composite_op_cert(&unknown);
        assert!(crate::sync::read(&SESSIONS).get(&unknown).is_none());

        let _ = std::fs::remove_dir_all(&tmp_dir);
        SessionManager::clear_for_tests(&key);
    }

    #[test]
    fn composite_op_cert_lookup_and_registration_do_not_enable_session_fallback_refusal() {
        let key = AgentKey::Ed25519(test_keys::dummy::<32>("session.lookup_only"));
        SessionManager::clear_for_tests(&key);

        // Read-only lookup must not allocate a slot in SESSIONS.
        assert!(SessionManager::composite_op_cert(&key).is_none());
        assert!(
            crate::sync::read(&SESSIONS).get(&key).is_none(),
            "composite_op_cert must not allocate a session slot on read"
        );
        assert!(!must_refuse_legacy_fallback(&key));

        // Pre-registering composite op-cert metadata before ensure_for_signer must not flip
        // must_refuse_legacy_fallback until a session mode is explicitly configured.
        SessionManager::set_composite_op_cert(
            &key,
            OpCertBundle {
                op_cert_canonical_b64: "Y2VydDE=".to_string(),
                op_cert_sig_b64: "c2lnMQ==".to_string(),
                root_links: Vec::new(),
            },
        );
        SessionManager::set_composite_op_cert_path(
            &key,
            PathBuf::from("/tmp/nonexistent-op-cert.json"),
        );
        assert!(SessionManager::composite_op_cert(&key).is_some());
        assert!(!must_refuse_legacy_fallback(&key));

        SessionManager::clear_for_tests(&key);
    }

    #[test]
    fn reload_composite_op_cert_from_disk_refuses_serial_downgrade_and_path_clear_works() {
        let (r1_p384, r1_mldsa, r1_p384_spki, r1_mldsa_spki) = test_composite_spkis(0x51);
        let (r2_p384, r2_mldsa, _, _) = test_composite_spkis(0x52);
        let (op_p384, op_mldsa, op_p384_spki, op_mldsa_spki) = test_composite_spkis(0x53);

        let key = AgentKey::composite_p384_mldsa65(
            &r1_p384_spki,
            &r1_mldsa_spki,
            &op_p384_spki,
            &op_mldsa_spki,
        )
        .unwrap();
        SessionManager::clear_for_tests(&key);

        let tmp_dir = std::env::temp_dir().join(format!(
            "silvana-op-cert-downgrade-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let path = tmp_dir.join("op-cert.json");

        // In-memory bundle is at (dnd=3, ptp=4)
        let b_high =
            make_test_op_cert_bundle(3, 4, &r2_p384, &r2_mldsa, &op_p384, &op_mldsa, Vec::new());
        SessionManager::set_composite_op_cert(&key, b_high.clone());
        SessionManager::set_composite_op_cert_path(&key, path.clone());
        assert_eq!(
            SessionManager::composite_op_cert_path(&key),
            Some(path.clone())
        );

        let slot = slot_for(&key);

        // Lower dnd_serial (2 < 3) with matching operational SPKIs MUST be refused
        let b_lower_dnd =
            make_test_op_cert_bundle(2, 4, &r1_p384, &r1_mldsa, &op_p384, &op_mldsa, Vec::new());
        std::fs::write(&path, serde_json::to_vec(&b_lower_dnd).unwrap()).unwrap();
        assert!(
            !SessionManager::reload_composite_op_cert_from_disk(&slot, &key).unwrap(),
            "stale disk op-cert.json with lower dnd_serial must not overwrite active bundle"
        );
        assert_eq!(
            SessionManager::composite_op_cert(&key)
                .unwrap()
                .op_cert_canonical_b64,
            b_high.op_cert_canonical_b64
        );

        // Lower ptp_serial (3 < 4) with matching operational SPKIs MUST be refused
        let b_lower_ptp =
            make_test_op_cert_bundle(3, 3, &r2_p384, &r2_mldsa, &op_p384, &op_mldsa, Vec::new());
        std::fs::write(&path, serde_json::to_vec(&b_lower_ptp).unwrap()).unwrap();
        assert!(
            !SessionManager::reload_composite_op_cert_from_disk(&slot, &key).unwrap(),
            "stale disk op-cert.json with lower ptp_serial must not overwrite active bundle"
        );
        assert_eq!(
            SessionManager::composite_op_cert(&key)
                .unwrap()
                .op_cert_canonical_b64,
            b_high.op_cert_canonical_b64
        );

        // clear_composite_op_cert_path clears path without allocating on unknown key
        SessionManager::clear_composite_op_cert_path(&key);
        assert!(SessionManager::composite_op_cert_path(&key).is_none());
        SessionManager::set_composite_op_cert_path(&key, path.clone());
        clear_composite_op_cert_path(&key);
        assert!(SessionManager::composite_op_cert_path(&key).is_none());

        let unknown = AgentKey::Ed25519(test_keys::dummy::<32>("session.unknown_op_cert"));
        SessionManager::clear_for_tests(&unknown);
        assert!(SessionManager::composite_op_cert_path(&unknown).is_none());
        clear_composite_op_cert_path(&unknown);
        assert!(crate::sync::read(&SESSIONS).get(&unknown).is_none());

        let _ = std::fs::remove_dir_all(&tmp_dir);
        SessionManager::clear_for_tests(&key);
    }

    #[test]
    fn maybe_autoload_composite_op_cert_refuses_mismatched_operational_spkis() {
        let (r_p384, r_mldsa, r_p384_spki, r_mldsa_spki) = test_composite_spkis(0x61);
        let (op1_p384, op1_mldsa, _, _) = test_composite_spkis(0x62);
        let (op2_p384, op2_mldsa, _, _) = test_composite_spkis(0x63);

        let mut op1_p384_scalar = composite_p384_scalar(0x62);
        let mut op1_mldsa_seed = composite_mldsa_seed(0x62);
        let sealed =
            crate::secret::SealedPartyKey::from_composite(crate::secret::CompositeSealedKey {
                op_p384: crate::secret::Secret::seal(&mut op1_p384_scalar).unwrap(),
                op_mldsa65: Box::new(
                    crate::secret::SealedPartyKey::seal_ml_dsa_65_seed(&mut op1_mldsa_seed)
                        .unwrap(),
                ),
                root_p384_spki: r_p384_spki,
                root_mldsa65_spki: r_mldsa_spki,
                root_p384: None,
                root_mldsa65: None,
            });
        let signer =
            crate::signer::resolve_with(&sealed, &crate::control_store::ControlEnv::default())
                .unwrap();
        let key = signer.public_key();
        SessionManager::clear_for_tests(&key);

        let tmp_dir = std::env::temp_dir().join(format!(
            "silvana-op-cert-autoload-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&tmp_dir);
        std::fs::create_dir_all(&tmp_dir).unwrap();
        let path = tmp_dir.join("op-cert.json");
        let env = crate::control_store::ControlEnv {
            control_dir: Some(tmp_dir.clone().into_os_string()),
            ..crate::control_store::ControlEnv::default()
        };

        // Write bundle for op2 keys (mismatched with signer's op1 keys)
        let b_mismatched =
            make_test_op_cert_bundle(1, 2, &r_p384, &r_mldsa, &op2_p384, &op2_mldsa, Vec::new());
        std::fs::write(&path, serde_json::to_vec(&b_mismatched).unwrap()).unwrap();

        SessionManager::maybe_autoload_composite_op_cert_with_env(&signer, &key, &env).unwrap();
        assert!(
            SessionManager::composite_op_cert(&key).is_none(),
            "mismatched op-cert.json must not be auto-loaded into composite_op_cert"
        );
        assert!(
            SessionManager::composite_op_cert_path(&key).is_none(),
            "mismatched op-cert.json must not be recorded in composite_op_cert_path"
        );

        // Now write bundle matching signer's op1 keys -> auto-loads both bundle and path
        let b_matching =
            make_test_op_cert_bundle(1, 1, &r_p384, &r_mldsa, &op1_p384, &op1_mldsa, Vec::new());
        std::fs::write(&path, serde_json::to_vec(&b_matching).unwrap()).unwrap();

        SessionManager::maybe_autoload_composite_op_cert_with_env(&signer, &key, &env).unwrap();
        assert_eq!(
            SessionManager::composite_op_cert(&key)
                .unwrap()
                .op_cert_canonical_b64,
            b_matching.op_cert_canonical_b64
        );
        assert_eq!(SessionManager::composite_op_cert_path(&key), Some(path));

        let _ = std::fs::remove_dir_all(&tmp_dir);
        SessionManager::clear_for_tests(&key);
    }

    // An order of a session only the store knows is neither valid nor invalid while it is down
    #[test]
    fn an_order_whose_session_record_cannot_be_read_is_neither_valid_nor_invalid() {
        use crate::signer::{OrderSignature, OrderToSign};
        use crate::store::{MemoryStore, Scope, StoreHandle};
        let mut seed = test_keys::seed32("agent_logic.session.store_unavailable");
        let party_id = crate::control_store::testing::party_for(seed, "store-unavailable").unwrap().to_string();
        let sealed = Secret::seal(&mut seed).unwrap();
        let signer = crate::signer::resolve(&sealed).unwrap();
        let key = signer.public_key();
        SessionManager::clear_for_tests(&key);
        SessionManager::activate_local_for_tests(&signer, "devnet", &party_id, crate::clock::now_secs()).unwrap();
        let order = OrderToSign { market_id: "CC-USDC", order_type: "bid", price: "0.15", quantity: "10", nonce: 7 };
        let signed = signer.sign_order(&order).unwrap();
        let check = || signer.check_order_signature(&signed.signed_data, &signed.signature);
        assert_eq!(check(), OrderSignature::Valid);
        let slot = slot_for(&key);
        *crate::sync::write(&slot.active) = None;
        crate::sync::write(&slot.known_public_certs).clear();
        let handle = StoreHandle::in_memory(Scope::new("devnet", "lp-01::1220ab").unwrap(), &MemoryStore::new()).unwrap();
        *crate::sync::write(&slot.archive) = Some(Archive::Store(handle.clone()));
        assert_eq!(check(), OrderSignature::Invalid, "no record of the session");
        handle.shutdown(Duration::from_secs(10)).unwrap();
        assert_eq!(check(), OrderSignature::Unknown, "a store that does not answer");
        assert!(!signer.verify_order_signature(&signed.signed_data, &signed.signature));
        SessionManager::clear_for_tests(&key);
    }

    // In signer mode a record goes to the store once, under the sessions lease, is found by its
    // id, and is pruned by the store's index once 7 days past expiry unless an order names it.
    #[test]
    fn session_records_in_the_store_are_written_once_found_and_pruned() {
        use crate::store::{MemoryStore, Scope, StoreHandle};
        let mut seed = test_keys::seed32("agent_logic.session.store_archive");
        let party_id = crate::control_store::testing::party_for(seed, "store-archive").unwrap().to_string();
        let sealed = Secret::seal(&mut seed).unwrap();
        let signer = crate::signer::resolve(&sealed).unwrap();
        let key = signer.public_key();
        let handle = StoreHandle::in_memory(Scope::new("devnet", "lp-01::1220ab").unwrap(), &MemoryStore::new()).unwrap();
        let archive = Archive::Store(handle.clone());
        let first = ActiveSession::mint(&signer, "devnet", &party_id, crate::clock::now_secs()).unwrap();
        archive.save(&first).unwrap();
        archive.save(&first).unwrap();
        let CertLookup::Found(found) = archive.find(&key, first.session_id()) else {
            panic!("found by its id")
        };
        assert_eq!(found.session_id, first.session_id());
        assert!(matches!(archive.find(&key, "unknown-session"), CertLookup::Absent));
        let index_item = handle.get_blocking(&session_index_key().unwrap()).unwrap().unwrap();
        let index: BTreeMap<String, u64> = serde_json::from_slice(&index_item.value).unwrap();
        assert_eq!(index.get(first.session_id()), Some(&first.expires_at()));

        let late = first.expires_at() + ARCHIVE_RETENTION_SECS + 1;
        let named: HashSet<String> = [first.session_id().to_string()].into();
        assert_eq!(archive.prune(late, &named), 0, "an order still names it");
        assert_eq!(archive.prune(first.expires_at(), &HashSet::new()), 0, "not yet 7 days past expiry");
        assert_eq!(archive.prune(late, &HashSet::new()), 1);
        assert!(matches!(archive.find(&key, first.session_id()), CertLookup::Absent));
        handle.shutdown(Duration::from_secs(10)).unwrap();
        assert!(
            matches!(archive.find(&key, "unknown-session"), CertLookup::Unavailable),
            "a store that does not answer is no absent record"
        );
    }
}
