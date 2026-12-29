//! Agent control: startup attach with the linked-marker rules, the bypass refusals of
//! a linked agent, the control commands, the marker in the env file, and the content check.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

pub mod change;
pub mod commands;
pub mod controller;
pub mod intent;
pub mod link;
pub mod pins;
pub mod policy_accept;
pub mod poller;
pub mod prompt;
pub mod rpc;
pub mod show;
pub mod sync;
#[cfg(test)]
pub(crate) mod test_support;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use agent_control::{
    AgentKey, ForkEvidence, HeadRef, LogComparison, MAX_LOG_ENTRIES, Network, PartyId, SignedEntry,
    VerifiedLog, compare_logs, verify_log, verify_party_key,
};
use agent_logic::config::BaseConfig;
use agent_logic::control_store::{
    ChainNetwork, ControlEnv, ControlLock, ControlMarker, ControlStore, MARKER_ENV,
};
use agent_logic::signer::{AgentSigner, ControlGuard};
use anyhow::{Context, Result, anyhow, bail, ensure};
use tracing::{error, info, warn};

/// The offline controller commands' earlier module path.
pub use controller as controller_tool;
pub use controller::{ControllerCommands, ControllerOptions, run_controller};
pub use intent::{ContentRefusal, FromAgentConfig, OwnRequest, PlatformParties};
pub use rpc::{ControlRpc, RemoteLog, RpcError};

/// Longest wait for the remote log at startup, connection included.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(10);

/// What started the attach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Purpose {
    /// The agent daemon.
    Agent,
    /// A `control` command, which compares logs itself.
    Control,
    /// The `sign` command.
    Sign,
    /// Any other command.
    Other,
}

/// The options of [`attach`].
#[derive(Clone, Copy, Debug)]
pub struct AttachOptions {
    pub purpose: Purpose,
    pub force: bool,
    pub no_reject: bool,
}

/// The platform parties the content check uses, once attach installed them.
static PLATFORM: RwLock<Option<PlatformParties>> = RwLock::new(None);

/// Installs the locally pinned platform parties of this process.
pub fn install_platform_parties(parties: PlatformParties) {
    *agent_logic::sync::write(&PLATFORM) = Some(parties);
}

/// The agent.toml settings every signature of this process applies: `[verify]`,
/// `[vetted_packages]` and `[trusted_packages]`, and the agent's synchronizer; the defaults until
/// attach installs them. The default knows no synchronizer, so nothing is signed until settings
/// are installed.
#[derive(Clone, Default)]
pub struct SigningSettings {
    pub verify: tx_verifier::VerifySetting,
    pub vetted_packages: agent_logic::config::VettedPackages,
    /// The verifier's package pass: its release table and `[trusted_packages]`.
    pub packages: tx_verifier::PackagePolicy,
    /// Where a refusal's package name is looked up; only on a control network.
    pub catalog: Option<Arc<dyn crate::control_survey::PackageCatalog>>,
    /// The synchronizer every signed transaction runs on: the network's pinned one on MainNet
    /// and TestNet, else `SYNCHRONIZER_ID`; the network is the one the operator chose
    /// ([`signing_network`]).
    pub synchronizer: tx_verifier::Synchronizer,
}

impl std::fmt::Debug for SigningSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SigningSettings")
            .field("verify", &self.verify)
            .field("vetted_packages", &self.vetted_packages)
            .field("trusted_packages", &self.packages.trusted().entries().len())
            .field("catalog", &self.catalog.is_some())
            .field("synchronizer", &self.synchronizer)
            .finish()
    }
}

impl SigningSettings {
    pub fn from_config(config: &BaseConfig) -> Self {
        use agent_logic::config::VerifyModeSetting as M;
        let verify = match config.verify.mode {
            M::Default => tx_verifier::VerifySetting::Default,
            M::Observe => tx_verifier::VerifySetting::Observe,
            M::Enforce => tx_verifier::VerifySetting::Enforce,
        };
        let catalog = crate::control_survey::RpcCatalog::for_config(config)
            .map(|catalog| Arc::new(catalog) as Arc<dyn crate::control_survey::PackageCatalog>);
        let synchronizer =
            agent_synchronizer(config.agent_network.as_deref(), &config.orderbook_grpc_url, &config.synchronizer_id);
        let packages = tx_verifier::PackagePolicy::new(config.trusted_packages.clone());
        Self { verify, vetted_packages: config.vetted_packages.clone(), packages, catalog, synchronizer }
    }

    /// How a transaction is verified: by a linked agent (`strict`) or not, under `[verify]`,
    /// on the agent's synchronizer, with its trusted packages.
    pub fn verify_mode(&self, strict: bool) -> tx_verifier::VerifyMode {
        tx_verifier::VerifyMode {
            strict_all: strict,
            setting: self.verify,
            synchronizer: self.synchronizer.clone(),
            packages: self.packages.clone(),
        }
    }

    /// The verification `--force` signs after a field check's refusal ([`tx_verifier::VerifyMode::forced`]).
    pub fn forced_mode(&self) -> tx_verifier::VerifyMode {
        self.verify_mode(false).forced()
    }
}

/// The networks an agent signs on; MainNet and TestNet pin their synchronizer.
const SIGNING_NETWORKS: [&str; 4] = ["mainnet", "testnet", "devnet", "local"];

/// Earlier MainNet rpc hosts.
const EARLIER_MAINNET_HOSTS: [&str; 2] = ["book-rpc.silvana.link", "rpc.silvana.one"];

/// The network of a known rpc endpoint, by its host.
fn endpoint_network(rpc: &str) -> Option<&'static str> {
    let host = |url: &str| {
        let uri: tonic::codegen::http::Uri = url.trim().parse().ok()?;
        uri.host().map(str::to_ascii_lowercase)
    };
    let of = host(rpc)?;
    if host(crate::MAINNET_RPC_URL).as_ref() == Some(&of) || EARLIER_MAINNET_HOSTS.contains(&of.as_str()) {
        Some("mainnet")
    } else if host(crate::DEVNET_RPC_URL).as_ref() == Some(&of) {
        Some("devnet")
    } else {
        None
    }
}

/// The network the agent signs on, from its operator's choices only: `AGENT_NETWORK`, else the
/// network of a known rpc endpoint (`rpc`, which is never server data either). The server's
/// configuration (`CANTON_CHAIN`, the `SYNCHRONIZER_ID` prefix) never decides it; an rpc that is
/// not a known endpoint needs `AGENT_NETWORK`, and the two must agree when both name one.
pub fn signing_network(set: Option<&str>, rpc: &str) -> std::result::Result<&'static str, String> {
    use agent_logic::control_store::NETWORK_ENV;
    let known = endpoint_network(rpc);
    let Some(set) = set.map(str::trim).filter(|s| !s.is_empty()) else {
        return known.ok_or_else(|| {
            format!(
                "the agent's network is not set and its rpc {rpc:?} is not a known endpoint: set {NETWORK_ENV} \
                 to mainnet, testnet, devnet or local in the agent's env file"
            )
        });
    };
    let network = SIGNING_NETWORKS
        .into_iter()
        .find(|n| n.eq_ignore_ascii_case(set))
        .ok_or_else(|| format!("{NETWORK_ENV}={set:?} is not mainnet, testnet, devnet or local"))?;
    match known {
        Some(other) if other != network => {
            Err(format!("{NETWORK_ENV}={network}, but the agent's rpc {rpc:?} is the {other} endpoint"))
        }
        _ => Ok(network),
    }
}

/// The synchronizer of an agent: on the network its operator chose ([`signing_network`]), the
/// pinned one on MainNet and TestNet (which `configured` must name, if set), else `configured`;
/// when there is none, the reason nothing is signed.
fn agent_synchronizer(set: Option<&str>, rpc: &str, configured: &str) -> tx_verifier::Synchronizer {
    use tx_verifier::Synchronizer;
    let synchronizer = match signing_network(set, rpc) {
        Err(why) => Synchronizer::NotConfigured(why.into()),
        Ok(network) => match (Synchronizer::for_network(network, configured), Synchronizer::pinned(network)) {
            (Synchronizer::Unknown, Some(pin)) => Synchronizer::NotConfigured(
                format!("SYNCHRONIZER_ID {configured:?} is not {network}'s synchronizer {pin}").into(),
            ),
            (Synchronizer::Unknown, None) => {
                Synchronizer::NotConfigured(format!("SYNCHRONIZER_ID is not set for {network}").into())
            }
            (known, _) => known,
        },
    };
    if let Synchronizer::NotConfigured(why) = &synchronizer {
        error!("nothing will be signed: {why}");
    }
    synchronizer
}

/// Where a process keeps its signing settings.
pub(crate) struct SettingsSlot(RwLock<Option<Arc<SigningSettings>>>);

impl SettingsSlot {
    pub(crate) const fn new() -> Self {
        Self(RwLock::new(None))
    }

    fn install(&self, settings: SigningSettings) {
        *agent_logic::sync::write(&self.0) = Some(Arc::new(settings));
    }

    fn install_unless_installed(&self, settings: SigningSettings) {
        let mut installed = agent_logic::sync::write(&self.0);
        if installed.is_none() {
            *installed = Some(Arc::new(settings));
        }
    }

    /// The installed settings, else `uninstalled()`.
    fn get_or(&self, uninstalled: fn() -> SigningSettings) -> Arc<SigningSettings> {
        agent_logic::sync::read(&self.0).clone().unwrap_or_else(|| Arc::new(uninstalled()))
    }
}

static SIGNING: SettingsSlot = SettingsSlot::new();

/// Installs the signing settings of this process; clients made later carry them.
pub fn install_signing_settings(settings: SigningSettings) {
    SIGNING.install(settings);
}

/// The signing settings of an agent that is onboarding: it has no `agent.toml` yet and does not
/// attach, so it signs with the default checks, on the network its operator chose (`network`,
/// from `AGENT_NETWORK`, else that of a known `rpc`) and the synchronizer `synchronizer_id`.
pub fn onboarding_signing_settings(synchronizer_id: &str, network: Option<&str>, rpc: &str) -> SigningSettings {
    SigningSettings { synchronizer: agent_synchronizer(network, rpc, synchronizer_id), ..SigningSettings::default() }
}

/// Installs `settings` unless settings are installed already (by attach).
pub fn install_signing_settings_unless_installed(settings: SigningSettings) {
    SIGNING.install_unless_installed(settings);
}

/// The installed signing settings, else the defaults, which know no synchronizer; a test
/// process defaults to the tests' synchronizer instead.
pub fn signing_settings() -> Arc<SigningSettings> {
    SIGNING.get_or(uninstalled)
}

/// The settings of a process that installed none: the defaults, which know no synchronizer, so
/// nothing is signed.
pub(crate) fn production_uninstalled() -> SigningSettings {
    SigningSettings::default()
}

#[cfg(not(test))]
fn uninstalled() -> SigningSettings {
    production_uninstalled()
}

#[cfg(test)]
fn uninstalled() -> SigningSettings {
    crate::test_util::signing_settings()
}

/// The installed platform parties, else `PARTY_FEE`, `PARTY_PREPAID_TRAFFIC` and
/// `PARTY_TRAFFIC_FEE` from the env.
pub fn platform_parties() -> Result<PlatformParties> {
    if let Some(parties) = agent_logic::sync::read(&PLATFORM).clone() {
        return Ok(parties);
    }
    Ok(PlatformParties {
        fee: agent_logic::config::pinned_party_env("PARTY_FEE")?,
        prepaid_traffic: agent_logic::config::pinned_party_env("PARTY_PREPAID_TRAFFIC")?,
        traffic_fee: agent_logic::config::pinned_party_env("PARTY_TRAFFIC_FEE")?,
    })
}

/// The control network of `CANTON_CHAIN`, if it is one.
pub fn network_of(config: &BaseConfig) -> ChainNetwork {
    agent_logic::control_store::chain_network(config.canton_chain.as_deref())
}

/// Raises the marker `AGENT_CONTROL_HEAD=<network>:<seq>:<hash>` in the env file, under
/// control.lock; a higher seq is kept, another network or hash at the same seq refused.
pub fn record_marker(env_file: &Path, network: Network, head: HeadRef) -> Result<()> {
    if let Some(store) = agent_logic::store::installed() {
        return record_marker_in(&store, network, head);
    }
    let marker = ControlMarker { network, head };
    let current = crate::read_env_value(env_file, MARKER_ENV).filter(|text| !text.trim().is_empty());
    if let Some(text) = current {
        let current = ControlMarker::parse(&text)
            .with_context(|| format!("refusing to replace {MARKER_ENV} in {}", env_file.display()))?;
        ensure!(
            current.network == network,
            "refusing to replace {MARKER_ENV}={current} in {}: it names another network than {network}",
            env_file.display()
        );
        if current.head.seq > head.seq {
            return Ok(());
        }
        if current.head.seq == head.seq {
            ensure!(
                current.head.hash == head.hash,
                "refusing to replace {MARKER_ENV}={current} in {}: the control log has another entry at seq {}",
                env_file.display(),
                head.seq
            );
            return Ok(());
        }
    }
    crate::upsert_env_value_private(env_file, MARKER_ENV, &marker.to_string())
        .with_context(|| format!("could not record {MARKER_ENV} in {}", env_file.display()))
}

/// [`record_marker`] in the agent's store, under the control lease the caller holds: the same
/// rules, on the key `env/agent-control-head`.
pub(crate) fn record_marker_in(store: &agent_logic::store::StoreHandle, network: Network, head: HeadRef) -> Result<()> {
    use agent_logic::store::{Expect, StateKey};
    let key = StateKey::new(agent_logic::control_store::MARKER_KEY).map_err(|e| anyhow!("{MARKER_ENV}'s key: {}", e.code()))?;
    let marker = ControlMarker { network, head };
    let item = store.get_blocking(&key).map_err(|e| anyhow!("{MARKER_ENV} could not be read from the store ({})", e.code()))?;
    let current = item.as_ref().map(|item| String::from_utf8_lossy(&item.value).trim().to_string()).filter(|text| !text.is_empty());
    if let Some(text) = current {
        let current = ControlMarker::parse(&text).context("refusing to replace the store's marker")?;
        ensure!(
            current.network == network,
            "refusing to replace the store's marker {current}: it names another network than {network}"
        );
        if current.head.seq > head.seq {
            return Ok(());
        }
        if current.head.seq == head.seq {
            ensure!(
                current.head.hash == head.hash,
                "refusing to replace the store's marker {current}: the control log has another entry at seq {}",
                head.seq
            );
            return Ok(());
        }
    }
    let expect = item.map_or(Expect::Absent, |item| Expect::Version(item.version));
    store
        .put_blocking(&key, marker.to_string().as_bytes(), &expect)
        .map(|_| ())
        .map_err(|e| anyhow!("could not record {MARKER_ENV} in the store ({})", e.code()))
}

/// Appends the pending entry the rpc accepted as `accepted`, records the marker and
/// moves the guard forward.
pub async fn accept_and_mark(
    store: &ControlStore,
    accepted: &HeadRef,
    guard: &ControlGuard,
    env_file: &Path,
) -> Result<HeadRef> {
    let lock = store.lock().await?;
    accept_and_mark_locked(store, lock, accepted, guard, env_file).await
}

/// [`accept_and_mark`] under a lock the caller already holds: the marker is written under
/// it, and it is released before the reload.
pub async fn accept_and_mark_locked(
    store: &ControlStore,
    lock: ControlLock,
    accepted: &HeadRef,
    guard: &ControlGuard,
    env_file: &Path,
) -> Result<HeadRef> {
    let head = store.accept_pending(&lock, accepted)?;
    let marked = record_marker(env_file, store.network(), head);
    drop(lock);
    marked?;
    guard.reload_from(store, None).await?;
    Ok(head)
}

/// Why the remote log could not be read.
#[derive(Debug)]
pub enum ProbeError {
    /// A transport error, a timeout or Unimplemented: the rpc is unreachable.
    Unreachable(String),
    /// Any other answer from the rpc.
    Refused(String),
}

impl From<RpcError> for ProbeError {
    fn from(e: RpcError) -> Self {
        match e {
            RpcError::Unreachable(text) | RpcError::Unimplemented(text) => Self::Unreachable(text),
            RpcError::Refused { status, .. } => Self::Refused(status),
        }
    }
}

/// Where attach reads the remote log from.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait LogSource: Send + Sync {
    async fn fetch(&self, config: &BaseConfig, signer: &AgentSigner) -> Result<RemoteLog, ProbeError>;
}

/// The rpc's AgentControlAgentService.
pub struct RpcLogSource;

#[async_trait::async_trait]
impl LogSource for RpcLogSource {
    async fn fetch(&self, config: &BaseConfig, _signer: &AgentSigner) -> Result<RemoteLog, ProbeError> {
        let probe = async {
            let rpc = ControlRpc::connect(config).await?.with_timeout(PROBE_TIMEOUT);
            rpc.fetch_log().await
        };
        match tokio::time::timeout(PROBE_TIMEOUT, probe).await {
            Ok(result) => result.map_err(ProbeError::from),
            Err(_) => Err(ProbeError::Unreachable(format!("no answer within {PROBE_TIMEOUT:?}"))),
        }
    }
}

/// The rpc's log as this agent reads it: the longest prefix that decodes, counts up
/// from 1 and verifies, and the first seq past it that the rpc stores or reports.
#[derive(Clone, Debug, Default)]
pub(crate) struct RemoteView {
    pub prefix: Option<VerifiedLog>,
    /// Some when the rpc holds rows (or a head) past the prefix: a gap, an edit, a hidden tail.
    pub broken_at: Option<u64>,
}

impl RemoteView {
    pub fn head(&self) -> Option<HeadRef> {
        self.prefix.as_ref().map(VerifiedLog::head)
    }

    fn len(&self) -> u64 {
        self.head().map_or(0, |head| head.seq)
    }
}

/// The longest prefix of `decoded` that verifies, as the rpc's own planner reads it.
fn longest_valid(network: Network, party: &PartyId, mut decoded: Vec<SignedEntry>) -> Option<VerifiedLog> {
    if decoded.is_empty() {
        return None;
    }
    match verify_log(network, party, &decoded) {
        Ok(log) => Some(log),
        Err(e) => {
            let keep = usize::try_from(e.seq.saturating_sub(1)).unwrap_or(0).min(decoded.len());
            decoded.truncate(keep);
            if decoded.is_empty() {
                return None;
            }
            verify_log(network, party, &decoded).ok()
        }
    }
}

/// Reads the remote log for this agent; rows that fail count as missing, not as an error.
pub(crate) fn verify_remote(
    network: Network,
    party: &PartyId,
    _public_key: &AgentKey,
    remote: &RemoteLog,
) -> Result<RemoteView> {
    let mut decoded = Vec::new();
    for (bytes, signature) in remote.entries.iter().take(MAX_LOG_ENTRIES) {
        match SignedEntry::new(bytes.clone(), signature.clone()) {
            Ok(entry) => decoded.push(entry),
            Err(_) => break,
        }
    }
    let prefix = longest_valid(network, party, decoded);
    let view = RemoteView { prefix, broken_at: None };
    let broken_at = (remote.tip() > view.len()).then(|| view.len().saturating_add(1));
    Ok(RemoteView { broken_at, ..view })
}

/// How the rpc's copy stands against the local log.
#[derive(Debug)]
pub(crate) enum Standing {
    Equal,
    /// The rpc lacks these local seqs, or holds copies of them that do not verify; ascending.
    Behind { bad: Vec<u64> },
    /// The rpc stores or reports rows past the local head; `signed` when one is validly signed.
    Ahead { local: HeadRef, remote_tip: u64, signed: bool },
    /// A validly signed entry of the rpc differs from the local one.
    Fork(Box<ForkEvidence>),
}

/// `row` is this key's valid signature over an entry of the local log's network and party.
fn signed_for(local: &VerifiedLog, row: &SignedEntry) -> bool {
    let entry = row.entry();
    let key = local.agent_key();
    if entry.network() != local.network() || entry.agent_party() != local.agent_party() {
        return false;
    }
    match entry.body() {
        agent_control::EntryBody::RotateAgentKey(body) => {
            (entry.agent_key() == key || &body.new_agent_key == key)
                && entry
                    .agent_key()
                    .verify_rotation(&body.new_agent_key, row.bytes(), row.signature())
                    .is_ok()
        }
        _ if entry.seq() == 1 && entry.agent_key().is_composite() => {
            entry.agent_key() == key
                && entry
                    .agent_key()
                    .verify_rotation(entry.agent_key(), row.bytes(), row.signature())
                    .is_ok()
        }
        _ => entry.agent_key() == key && key.verify(row.bytes(), row.signature()).is_ok(),
    }
}

/// Compares the rpc's rows with the local log: the verified prefix entry by entry, then
/// every row past it. Only a validly signed divergent row is a fork.
pub(crate) fn standing(local: &VerifiedLog, remote: &RemoteLog, view: &RemoteView) -> Result<Standing> {
    if let Some(prefix) = &view.prefix {
        match compare_logs(local, prefix).map_err(|e| anyhow!("the logs cannot be compared: {}", e.code_name()))? {
            LogComparison::Fork(evidence) => return Ok(Standing::Fork(evidence)),
            LogComparison::RemoteAhead { local, remote } => {
                return Ok(Standing::Ahead { local, remote_tip: remote.seq, signed: true });
            }
            LogComparison::Equal | LogComparison::RemoteBehind { .. } => {}
        }
    }
    let local_head = local.head();
    let prefix_len = view.len();
    let mut good: Vec<bool> = local.entries().iter().map(|entry| entry.seq() <= prefix_len).collect();
    let mut signed_beyond = false;
    for (seq, bytes, signature) in remote.rows().filter(|(seq, ..)| *seq > prefix_len) {
        let Ok(row) = SignedEntry::new(bytes.to_vec(), signature) else {
            continue;
        };
        if row.seq() != seq {
            continue;
        }
        match local.entry(seq) {
            Some(mine) if mine.hash() == row.hash() => {
                let valid = mine.signature() == row.signature() || signed_for(local, &row);
                let slot = usize::try_from(seq.saturating_sub(1)).ok().and_then(|i| good.get_mut(i));
                if let (true, Some(slot)) = (valid, slot) {
                    *slot = true;
                }
            }
            Some(mine) => {
                let evidence = ForkEvidence::new(mine.clone(), row);
                if evidence
                    .verify_with_key(local.network(), local.agent_party(), mine.entry().agent_key())
                    .is_ok()
                {
                    return Ok(Standing::Fork(Box::new(evidence)));
                }
            }
            None => signed_beyond |= signed_for(local, &row),
        }
    }
    let remote_tip = remote.tip();
    if signed_beyond || remote_tip > local_head.seq {
        return Ok(Standing::Ahead { local: local_head, remote_tip, signed: signed_beyond });
    }
    let bad: Vec<u64> = local
        .entries()
        .iter()
        .zip(&good)
        .filter(|(_, good)| !**good)
        .map(|(entry, _)| entry.seq())
        .collect();
    Ok(if bad.is_empty() { Standing::Equal } else { Standing::Behind { bad } })
}

/// The control settings of `config` over the process ones.
pub(crate) fn control_env(config: &BaseConfig, process: ControlEnv) -> ControlEnv {
    ControlEnv {
        chain: config.canton_chain.clone().or(process.chain.clone()),
        party: Some(config.party_id.clone()),
        ..process
    }
}

/// Startup: loads the control state, compares it with the rpc's log and installs the
/// guard. A linked agent refuses `--force`, `--no-reject` and `sign`.
pub async fn attach(config: &BaseConfig, opts: AttachOptions) -> Result<Arc<ControlGuard>> {
    let env = control_env(config, ControlEnv::from_process());
    attach_with(config, opts, &env, &RpcLogSource).await
}

/// [`attach`] with explicit control settings and log source.
pub async fn attach_with(
    config: &BaseConfig,
    opts: AttachOptions,
    env: &ControlEnv,
    source: &dyn LogSource,
) -> Result<Arc<ControlGuard>> {
    install_platform_parties(PlatformParties::from_config(config));
    install_signing_settings(SigningSettings::from_config(config));
    let signer = agent_logic::signer::resolve_with(&config.private_key, env)
        .context("refusing to start")?;
    let guard = Arc::clone(signer.guard());
    let public_key = guard.public_key();
    let marker = if env.marker_covers(public_key.as_bytes()) {
        env.marker().context("refusing to start")?
    } else {
        None
    };
    if let Some(marker) = &marker {
        let view = guard.view().ok_or_else(|| {
            anyhow!("refusing to start: {MARKER_ENV}={marker} is set but this agent is not linked")
        })?;
        marker.check(view.log()).context("refusing to start")?;
    }
    if guard.is_linked() {
        guard.reload().await.context("refusing to start")?;
        if let Some(party) = guard.party() {
            ensure!(
                party.as_str() == config.party_id,
                "refusing to start: the control log is for {party}, not {}",
                config.party_id
            );
        }
    }

    let compare = match env.network() {
        ChainNetwork::Mapped(network) if opts.purpose != Purpose::Control => Some(network),
        _ => None,
    };
    if let Some(network) = compare {
        compare_with_rpc(config, &signer, &guard, network, marker.as_ref(), source).await?;
    }

    if guard.is_linked() {
        ensure!(!opts.force, "--force is refused for a linked agent");
        ensure!(
            !(opts.no_reject && opts.purpose == Purpose::Agent),
            "--no-reject is refused for a linked agent"
        );
        ensure!(opts.purpose != Purpose::Sign, "the sign command is refused for a linked agent");
        if let Some(head) = guard.head() {
            info!("agent control: linked at seq {} ({})", head.seq, head.hash);
        }
        if let Some(text) = pins::unset_warning(config).filter(|_| opts.purpose == Purpose::Agent) {
            warn!("agent control: {text}");
        }
    }
    Ok(guard)
}

/// The remote log against the local state; with the marker any failure stops startup.
/// Returns the notice logged for a remote copy that `control sync` brings in line.
async fn compare_with_rpc(
    config: &BaseConfig,
    signer: &AgentSigner,
    guard: &ControlGuard,
    network: Network,
    marker: Option<&ControlMarker>,
    source: &dyn LogSource,
) -> Result<Option<String>> {
    let continuing = if guard.is_linked() { "continuing with the local control log" } else { "continuing unlinked" };
    let remote = match source.fetch(config, signer).await {
        Ok(remote) => remote,
        Err(ProbeError::Unreachable(reason)) => {
            if let Some(marker) = marker {
                bail!(
                    "refusing to start: this agent is linked ({MARKER_ENV}={marker}) and the rpc's \
                     control log cannot be read: {reason}"
                );
            }
            warn!("agent control: the rpc's control log cannot be read ({reason}); {continuing}");
            return Ok(None);
        }
        Err(ProbeError::Refused(reason)) => {
            if let Some(marker) = marker {
                bail!(
                    "refusing to start: this agent is linked ({MARKER_ENV}={marker}) and the rpc \
                     refused the control log query: {reason}"
                );
            }
            warn!("agent control: the rpc refused the control log query ({reason}); {continuing}");
            return Ok(None);
        }
    };
    let party = match PartyId::parse(&config.party_id) {
        Ok(party) => party,
        Err(_) if marker.is_none() => {
            if !remote.is_empty() {
                warn!("agent control: {} is not a party id control accepts; {continuing}", config.party_id);
            }
            return Ok(None);
        }
        Err(_) => bail!("refusing to start: {} is not a party id control accepts", config.party_id),
    };
    let view = match verify_remote(network, &party, &guard.public_key(), &remote) {
        Ok(view) => view,
        Err(e) if marker.is_none() => {
            warn!("agent control: the rpc's control log for this agent does not verify ({e:#}); {continuing}");
            return Ok(None);
        }
        Err(e) => bail!("refusing to start: the rpc's control log for this agent is invalid: {e:#}"),
    };
    let Some(local) = guard.view() else {
        if let Some(remote) = view.head() {
            bail!(
                "refusing to start: the rpc holds a control log for this agent (seq {}) but there \
                 is no local copy: run `cloud-agent control restore`",
                remote.seq
            );
        }
        if view.broken_at.is_some() {
            warn!("agent control: the rpc holds control rows for this agent that do not verify; {continuing}");
        }
        return Ok(None);
    };
    let notice = |text: String| -> Result<Option<String>> {
        error!("agent control: {text}");
        Ok(Some(text))
    };
    if remote.is_empty() {
        return notice(format!(
            "the rpc holds no control log for this linked agent (local seq {}): run `cloud-agent control sync`",
            local.head().seq
        ));
    }
    match standing(local.log(), &remote, &view).map_err(|e| anyhow!("refusing to start: {e:#}"))? {
        Standing::Equal => Ok(None),
        Standing::Behind { bad } if view.broken_at.is_some() => notice(format!(
            "the rpc's control log for this agent is broken at seq {} ({} entries missing or not \
             verifying); the local copy is intact: run `cloud-agent control sync` to repair it",
            bad.first().copied().unwrap_or(1),
            bad.len()
        )),
        Standing::Behind { .. } => notice(format!(
            "the rpc's control log (seq {}) is behind the local one (seq {}): run `cloud-agent control sync`",
            view.len(),
            local.head().seq
        )),
        Standing::Ahead { local, remote_tip, signed: true } => bail!(
            "refusing to start: the rpc's control log (seq {remote_tip}) is ahead of the local copy (seq {}): \
             run `cloud-agent control restore`",
            local.seq
        ),
        Standing::Ahead { local, remote_tip, signed: false } => bail!(
            "refusing to start: the rpc reports control rows up to seq {remote_tip}, past the local copy \
             (seq {}), that this key did not sign; check the rpc's log",
            local.seq
        ),
        Standing::Fork(evidence) => {
            error!("agent control fork at seq {}", evidence.seq());
            bail!(
                "refusing to start: the rpc's control log diverges from the local one at seq {}",
                evidence.seq()
            )
        }
    }
}

/// What every control command works with.
pub struct ControlContext {
    pub config: BaseConfig,
    pub network: Network,
    pub party: PartyId,
    pub store: ControlStore,
    pub signer: AgentSigner,
    pub guard: Arc<ControlGuard>,
    /// The marker as the process started with it.
    pub marker: Option<ControlMarker>,
    /// The agent's env file, where the marker is written.
    pub env_file: Option<PathBuf>,
    /// The pins this context uses: the startup ones, filled in by [`Self::pick_up_pins`].
    platform: RwLock<PlatformParties>,
}

impl ControlContext {
    /// The platform parties this context uses: the startup pins, and any picked up since.
    pub fn platform(&self) -> PlatformParties {
        agent_logic::sync::read(&self.platform).clone()
    }

    /// Fills each unset pin from the env file, here and for the content check; a set pin is
    /// never replaced. With `linked_now` a pin still unset is warned about.
    pub fn pick_up_pins(&self, linked_now: bool) {
        let current = self.platform();
        // In signer mode the pins come only from the config the agent started with.
        let next = match &self.env_file {
            Some(file) if agent_logic::store::installed().is_none() => pins::fill_unset(file, &current, linked_now),
            _ => current.clone(),
        };
        if next != current {
            *agent_logic::sync::write(&self.platform) = next.clone();
            install_platform_parties(next.clone());
        }
        if let Some(text) =
            pins::unset_warning_of(&next, &self.config.prepaid_traffic_topup_tokens).filter(|_| linked_now)
        {
            warn!("agent control: {text}");
        }
    }

    fn parts(config: &BaseConfig, env: &ControlEnv) -> Result<(Network, PartyId, ControlStore)> {
        let network = match env.network() {
            ChainNetwork::Mapped(network) => network,
            ChainNetwork::Unset => bail!("control needs CANTON_CHAIN=devnet or CANTON_CHAIN=mainnet"),
            ChainNetwork::Unmapped(chain) => bail!("CANTON_CHAIN={chain} is not a control network (devnet or mainnet)"),
        };
        let party = PartyId::parse(&config.party_id)
            .map_err(|_| anyhow!("PARTY_AGENT={} is not a party id control accepts", config.party_id))?;
        let store = ControlStore::locate(env, network, &party)?;
        Ok((network, party, store))
    }

    fn assemble(
        config: BaseConfig,
        env: &ControlEnv,
        env_file: Option<PathBuf>,
        guard: Arc<ControlGuard>,
    ) -> Result<Self> {
        let (network, party, store) = Self::parts(&config, env)?;
        let signer = agent_logic::signer::resolve_with(&config.private_key, env)?;
        if signer.is_composite() && agent_logic::store::installed().is_some() {
            // Signer mode keeps no op-cert on disk: the signer serves it, as at session setup.
            agent_logic::signer::SessionManager::load_op_cert(&signer)?;
        } else if signer.is_composite() {
            // The env that located the store, so --control-dir applies here too.
            let op_cert_file = env.op_cert_file()?;
            if op_cert_file.is_file()
                && agent_logic::signer::SessionManager::composite_op_cert(&signer.public_key()).is_none()
            {
                let bundle = agent_logic::signer::load_op_cert_bundle(&op_cert_file)?;
                agent_logic::signer::SessionManager::set_composite_op_cert(
                    &signer.public_key(),
                    bundle,
                );
                agent_logic::signer::SessionManager::set_composite_op_cert_path(
                    &signer.public_key(),
                    op_cert_file,
                );
            }
        }
        ensure!(Arc::ptr_eq(signer.guard(), &guard), "a different control guard is installed for this key");
        let party_bound = verify_party_key(&party, signer.public_key().as_bytes())
            || (signer.is_composite()
                && (guard.party().as_ref() == Some(&party)
                    || agent_logic::signer::SessionManager::composite_op_cert(&signer.public_key())
                        .and_then(|b| b.to_parsed().ok())
                        .is_some_and(|(op_cert, _, _, _)| op_cert.party_id == party.as_str())));
        ensure!(
            party_bound,
            "PARTY_AGENT={party} does not belong to this agent's key"
        );
        let marker = if env.marker_covers(signer.public_key().as_bytes()) { env.marker()? } else { None };
        let platform = RwLock::new(PlatformParties::from_config(&config));
        Ok(Self { config, network, party, store, signer, guard, marker, env_file, platform })
    }

    /// The context of every control command but `restore`: the attach rules apply.
    pub async fn open(config: BaseConfig, env: &ControlEnv, env_file: Option<PathBuf>) -> Result<Self> {
        let env = control_env(&config, env.clone());
        Self::parts(&config, &env)?;
        let opts = AttachOptions { purpose: Purpose::Control, force: false, no_reject: false };
        let guard = attach_with(&config, opts, &env, &RpcLogSource).await?;
        Self::assemble(config, &env, env_file, guard)
    }

    /// The daemon's context over the guard attach installed; `None` when CANTON_CHAIN is
    /// not a control network or the party is not one control accepts.
    pub fn for_daemon(config: BaseConfig, guard: Arc<ControlGuard>, env_file: Option<PathBuf>) -> Result<Option<Self>> {
        let env = control_env(&config, ControlEnv::from_process());
        if !matches!(env.network(), ChainNetwork::Mapped(_)) || PartyId::parse(&config.party_id).is_err() {
            return Ok(None);
        }
        Self::assemble(config, &env, env_file, guard).map(Some)
    }

    /// The context of `restore`: the marker is checked against the rpc's log, not the local store.
    /// A store an earlier version kept is moved without the marker rule: restore checks it.
    pub fn open_for_restore(config: BaseConfig, env: &ControlEnv, env_file: Option<PathBuf>) -> Result<Self> {
        let env = control_env(&config, env.clone());
        let unmarked = ControlEnv { marker: None, ..env.clone() };
        Self::parts(&config, &unmarked)?;
        let signer = agent_logic::signer::resolve_with(&config.private_key, &unmarked)
            .context("the local control store cannot be loaded; move it aside, then restore")?;
        let guard = Arc::clone(signer.guard());
        let mut context = Self::assemble(config, &unmarked, env_file, guard)?;
        context.marker = if env.marker_covers(context.signer.public_key().as_bytes()) { env.marker()? } else { None };
        if let Some(marker) = &context.marker {
            ensure!(marker.network == context.network, "{MARKER_ENV} names {} but CANTON_CHAIN is {}", marker.network, context.network);
        }
        Ok(context)
    }

    /// The context of an op recovery, whose `config` is the pending pair's: the log still ends under
    /// `lost`, so its state is read under that key, and nothing opens a session of that pair.
    pub fn open_for_recovery(
        config: BaseConfig,
        env: &ControlEnv,
        env_file: Option<PathBuf>,
        lost: &AgentKey,
    ) -> Result<Self> {
        let env = control_env(&config, env.clone());
        let (network, party, store) = Self::parts(&config, &env)?;
        let signer = agent_logic::signer::resolve_with(&config.private_key, &ControlEnv::default())?;
        let guard = Arc::new(ControlGuard::unlinked(lost.clone()));
        let marker = env.marker()?;
        let platform = RwLock::new(PlatformParties::from_config(&config));
        Ok(Self { config, network, party, store, signer, guard, marker, env_file, platform })
    }

    /// The env file the marker goes to; signing needs it.
    pub fn require_env_file(&self) -> Result<&Path> {
        self.env_file.as_deref().ok_or_else(|| {
            anyhow!("no env file to record {MARKER_ENV} in: pass --env-file with the agent's .env before signing")
        })
    }

    /// Records `head` as the marker, or says what to set when no env file is known.
    pub fn mark<W: Write + ?Sized>(&self, head: HeadRef, out: &mut W) -> Result<()> {
        match &self.env_file {
            Some(file) => record_marker(file, self.network, head),
            None => {
                let marker = ControlMarker { network: self.network, head };
                let _ = writeln!(out, "Set {MARKER_ENV}={marker} in the agent's env file.");
                Ok(())
            }
        }
    }
}

/// The `control` commands.
#[derive(Clone, Debug, clap::Subcommand)]
pub enum ControlCommands {
    /// Link this agent to its owner's first controllers, from a link code (LNK-…)
    Link {
        /// The code from the Agent page
        #[arg(long)]
        code: String,
        /// Do not ask for the typed confirmation
        #[arg(long)]
        yes: bool,
        /// Path to cold-storage root keys `.env` file when composite root private keys were detached
        #[arg(long)]
        root_keys_file: Option<PathBuf>,
    },
    /// Add one controller: an add code (LNK-…) or a local Ed25519 key
    Add {
        /// The add code from the Agent page
        #[arg(long, required_unless_present = "ed25519", conflicts_with_all = ["ed25519", "label", "capabilities"])]
        code: Option<String>,
        /// An Ed25519 public key (64 hex characters or base58)
        #[arg(long, requires_all = ["label", "capabilities"])]
        ed25519: Option<String>,
        /// Label of the Ed25519 controller
        #[arg(long)]
        label: Option<String>,
        /// Capabilities of the Ed25519 controller, e.g. policy,direct,read
        #[arg(long)]
        capabilities: Option<String>,
        /// Do not ask for the typed confirmation
        #[arg(long)]
        yes: bool,
    },
    /// Remove a controller: its capabilities end 1 h (devnet) or 24 h (mainnet) after the signature
    Remove {
        /// A unique id prefix (at least 8 hex characters) or the exact label
        controller: String,
        /// Allow leaving a capability without any controller (typed freeze; no --yes)
        #[arg(long)]
        force: bool,
        /// Do not ask for the typed confirmation (not with --force)
        #[arg(long, conflicts_with = "force")]
        yes: bool,
    },
    /// Set a controller's capabilities, e.g. policy,read
    Capabilities {
        /// A unique id prefix (at least 8 hex characters) or the exact label
        controller: String,
        /// The new capabilities
        capabilities: String,
        /// Allow leaving a capability without any controller (typed freeze; no --yes)
        #[arg(long)]
        force: bool,
        /// Do not ask for the typed confirmation (not with --force)
        #[arg(long, conflicts_with = "force")]
        yes: bool,
    },
    /// Show controllers, pending changes, the policy, the log head and the marker
    Show {
        #[arg(long)]
        json: bool,
        /// Use the local copy only
        #[arg(long)]
        offline: bool,
    },
    /// Policy commands
    Policy {
        #[command(subcommand)]
        command: PolicyCommands,
    },
    /// Execute a pending direct command after the typed confirmation; exits 3 when the command is or
    /// may be signed and its outcome is still open: run it again later
    Execute {
        /// The code from the Agent page: CMD-<command id>
        #[arg(long)]
        code: String,
    },
    /// List the direct commands waiting for this agent
    Commands,
    /// Rebuild the local control log from the rpc's verified copy
    Restore,
    /// Compare with the rpc's log, upload what it lacks and settle a pending entry
    Sync,
    /// Release a signed entry the rpc refused or never received
    DiscardPending,
}

/// `control policy` commands.
#[derive(Clone, Debug, clap::Subcommand)]
pub enum PolicyCommands {
    /// Show the policy in force and any scheduled one
    Show {
        /// Also list the policies waiting for the agent, as it would judge them
        #[arg(long)]
        pending: bool,
        #[arg(long)]
        json: bool,
    },
    /// Accept a pending policy after a typed confirmation; an invalid one is refused
    Accept {
        /// The policy's hash (64 hex characters); without it, the only pending policy
        #[arg(long)]
        hash: Option<String>,
        /// Do not ask for the typed confirmation (refused when the policy widens anything)
        #[arg(long)]
        yes: bool,
    },
}

/// Where a control command runs.
#[derive(Clone, Debug, Default)]
pub struct ControlOptions {
    /// Overrides SILVANA_CONTROL_DIR: the folder that holds `control/` instead of the agent folder.
    pub control_dir: Option<PathBuf>,
    /// The agent's env file, for the marker.
    pub env_file: Option<PathBuf>,
    /// `--dry-run`: only the commands that change nothing run.
    pub dry_run: bool,
}

/// The name of a control command that records, signs or sends something, which `--dry-run`
/// cannot hold back; `None` for one that only reads.
fn changes_something(command: &ControlCommands) -> Option<&'static str> {
    match command {
        ControlCommands::Show { .. }
        | ControlCommands::Policy {
            command: PolicyCommands::Show { .. },
        }
        | ControlCommands::Commands => None,
        ControlCommands::Link { .. } => Some("link"),
        ControlCommands::Add { .. } => Some("add"),
        ControlCommands::Remove { .. } => Some("remove"),
        ControlCommands::Capabilities { .. } => Some("capabilities"),
        ControlCommands::Policy {
            command: PolicyCommands::Accept { .. },
        } => Some("policy accept"),
        ControlCommands::Execute { .. } => Some("execute"),
        ControlCommands::Restore => Some("restore"),
        ControlCommands::Sync => Some("sync"),
        ControlCommands::DiscardPending => Some("discard-pending"),
    }
}

/// What `--dry-run` refuses outright: a command that records, signs or sends, such as
/// executing a direct command, before anything is recorded or signed.
pub fn refuse_dry_run(options: &ControlOptions, command: &ControlCommands) -> Result<()> {
    match changes_something(command).filter(|_| options.dry_run) {
        Some("execute") => {
            bail!(
                "--dry-run cannot execute a direct command: nothing was recorded or signed; run it without --dry-run"
            )
        }
        Some(name) => bail!(
            "--dry-run cannot run `control {name}`, which records, signs or sends: nothing was recorded or signed; \
             run it without --dry-run"
        ),
        None => Ok(()),
    }
}

/// Runs one `control` command on the terminal, or with the pipes given in its place.
pub async fn run_control(config: BaseConfig, options: ControlOptions, command: ControlCommands) -> Result<()> {
    refuse_dry_run(&options, &command)?;
    let mut env = ControlEnv::from_process();
    if let Some(dir) = &options.control_dir {
        env.control_dir = Some(dir.clone().into_os_string());
    }
    let mut out = std::io::stdout();
    run_control_with(config, &env, options.env_file, command, prompt::prompter(), &mut out).await
}

async fn connect(config: &BaseConfig) -> Result<ControlRpc> {
    ControlRpc::connect(config).await.map_err(|e| anyhow!("{e}"))
}

/// Loads detached composite root private keys from `path` and attaches them to `private_key`
/// after verifying their derived SPKIs match the pinned root public keys.
fn attach_root_keys_file(
    private_key: &mut agent_logic::secret::SealedPartyKey,
    path: &Path,
) -> Result<()> {
    let agent_logic::secret::SealedPartyKey::CompositeP384MlDsa65(comp) = private_key else {
        bail!("--root-keys-file is only valid for composite (P-384 + ML-DSA-65) agents");
    };
    ensure!(
        path.is_file(),
        "root keys file {} does not exist",
        path.display()
    );
    let root_vars = crate::env::FileVars::load_if_exists(path)?;
    let r_p384_raw = root_vars
        .get("PARTY_AGENT_ROOT_P384_PRIVATE_KEY")
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| anyhow!("{} missing PARTY_AGENT_ROOT_P384_PRIVATE_KEY", path.display()))?;
    let r_mldsa_raw = root_vars
        .get("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY")
        .filter(|v| !v.trim().is_empty())
        .ok_or_else(|| {
            anyhow!(
                "{} missing PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
                path.display()
            )
        })?;
    let r_p384 = match agent_logic::config::decode_party_private_key(r_p384_raw)? {
        agent_logic::secret::SealedPartyKey::EcP384(s) => s,
        _ => bail!(
            "PARTY_AGENT_ROOT_P384_PRIVATE_KEY in {} is not a P-384 private key",
            path.display()
        ),
    };
    let r_mldsa = match agent_logic::config::decode_party_private_key(r_mldsa_raw)? {
        k @ (agent_logic::secret::SealedPartyKey::MlDsa65Seed(_)
        | agent_logic::secret::SealedPartyKey::MlDsa65Expanded(_)) => k,
        _ => bail!(
            "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY in {} is not an ML-DSA-65 private key",
            path.display()
        ),
    };
    let derived_p384 = agent_logic::config::derive_party_public_key(
        &agent_logic::secret::SealedPartyKey::EcP384(r_p384.clone()),
    )?;
    let derived_mldsa = agent_logic::config::derive_party_public_key(&r_mldsa)?;
    ensure!(
        derived_p384 == message_signing::PartyPublicKey::EcP384(comp.root_p384_spki)
            && derived_mldsa == message_signing::PartyPublicKey::MlDsa65(comp.root_mldsa65_spki),
        "root private keys in {} do not match pinned root public keys in .env",
        path.display()
    );
    comp.root_p384 = Some(r_p384);
    comp.root_mldsa65 = Some(Box::new(r_mldsa));
    Ok(())
}

/// `control execute`, from its start to its exit status.
async fn execute(
    config: BaseConfig,
    env: &ControlEnv,
    env_file: Option<PathBuf>,
    prompter: &dyn prompt::Prompter,
    out: &mut dyn Write,
    code: &str,
) -> Result<()> {
    let ctx = ControlContext::open(config, env, env_file).await?;
    let rpc = connect(&ctx.config).await?;
    // Control commands do not attach, so the directed transaction gets the agent's
    // signing settings here: without its synchronizer, nothing would be signed.
    install_signing_settings(SigningSettings::from_config(&ctx.config));
    let mut ledger = commands::LazyLedger::new(ctx.config.clone());
    let handled = Box::pin(commands::run_execute(&ctx, &rpc, &mut ledger, prompter, out, code)).await?;
    commands::exit_status(&handled)
}

/// [`run_control`] with explicit settings, answers and output.
pub async fn run_control_with(
    mut config: BaseConfig,
    env: &ControlEnv,
    env_file: Option<PathBuf>,
    command: ControlCommands,
    prompter: &dyn prompt::Prompter,
    out: &mut dyn Write,
) -> Result<()> {
    if matches!(command, ControlCommands::Restore) {
        let ctx = ControlContext::open_for_restore(config, env, env_file)?;
        let rpc = connect(&ctx.config).await?;
        return Box::pin(sync::run_restore(&ctx, &rpc, prompter, out)).await;
    }
    if let ControlCommands::Execute { code } = &command {
        // Found first: the start can fail too while an earlier run's signed command is open.
        let (.., store) = ControlContext::parts(&config, &control_env(&config, env.clone()))?;
        let ran = Box::pin(execute(config, env, env_file, prompter, out, code)).await;
        return ran.map_err(|e| commands::still_open(&store, code, e));
    }
    if let ControlCommands::Link {
        root_keys_file: Some(ref path),
        ..
    } = command
    {
        attach_root_keys_file(&mut config.private_key, path)?;
    }
    let ctx = ControlContext::open(config, env, env_file).await?;
    match command {
        ControlCommands::Show { json, offline: true } => {
            Box::pin(show::run_show(&ctx, None, out, json)).await
        }
        ControlCommands::Show { json, offline: false } => {
            let rpc = connect(&ctx.config).await;
            match rpc {
                Ok(rpc) => Box::pin(show::run_show(&ctx, Some(&rpc), out, json)).await,
                Err(e) => {
                    warn!("agent control: {e:#}; showing the local copy");
                    Box::pin(show::run_show(&ctx, None, out, json)).await
                }
            }
        }
        ControlCommands::Policy { command: PolicyCommands::Show { pending, json } } => {
            let rpc = if pending { Some(connect(&ctx.config).await?) } else { None };
            Box::pin(show::run_policy_show(&ctx, rpc.as_ref(), out, json)).await
        }
        ControlCommands::Policy { command: PolicyCommands::Accept { hash, yes } } => {
            let rpc = connect(&ctx.config).await?;
            Box::pin(policy_accept::run_accept(&ctx, &rpc, prompter, out, hash.as_deref(), yes))
                .await
                .map(|_| ())
        }
        ControlCommands::Commands => {
            let rpc = connect(&ctx.config).await?;
            Box::pin(commands::run_list(&ctx, &rpc, out)).await
        }
        ControlCommands::Link {
            code,
            yes,
            root_keys_file: _,
        } => {
            let rpc = connect(&ctx.config).await?;
            Box::pin(link::run_link(&ctx, &rpc, prompter, out, &code, yes)).await.map(|_| ())
        }
        ControlCommands::Add { code, ed25519, label, capabilities, yes } => {
            let rpc = connect(&ctx.config).await?;
            let source = match (&code, &ed25519) {
                (Some(code), None) => link::AddSource::Code(code),
                (None, Some(key)) => link::AddSource::Ed25519 {
                    key,
                    label: label.as_deref().ok_or_else(|| anyhow!("--label is required with --ed25519"))?,
                    capabilities: capabilities
                        .as_deref()
                        .ok_or_else(|| anyhow!("--capabilities is required with --ed25519"))?,
                },
                _ => bail!("give either --code or --ed25519"),
            };
            Box::pin(link::run_add(&ctx, &rpc, prompter, out, source, yes)).await.map(|_| ())
        }
        ControlCommands::Remove { controller, force, yes } => {
            let rpc = connect(&ctx.config).await?;
            Box::pin(change::run_change(&ctx, &rpc, prompter, out, &controller, change::Change::Remove, force, yes))
                .await
                .map(|_| ())
        }
        ControlCommands::Capabilities { controller, capabilities, force, yes } => {
            let set = link::parse_capabilities(&capabilities)?;
            let rpc = connect(&ctx.config).await?;
            Box::pin(change::run_change(
                &ctx,
                &rpc,
                prompter,
                out,
                &controller,
                change::Change::Capabilities(set),
                force,
                yes,
            ))
            .await
            .map(|_| ())
        }
        ControlCommands::Sync => {
            let rpc = connect(&ctx.config).await?;
            Box::pin(sync::run_sync(&ctx, &rpc, out)).await
        }
        ControlCommands::DiscardPending => {
            let rpc = connect(&ctx.config).await?;
            Box::pin(sync::run_discard_pending(&ctx, &rpc, prompter, out)).await
        }
        ControlCommands::Restore => bail!("internal: restore is handled above"),
        ControlCommands::Execute { .. } => bail!("internal: execute is handled above"),
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod gate_tests;

#[cfg(test)]
mod r4_tests {
    use super::*;
    use agent_logic::secret::{CompositeSealedKey, SealedPartyKey};
    use message_signing::{PartyKeySpec, PartyPublicKey};

    #[test]
    fn attach_root_keys_file_verifies_spkis_and_rejects_mismatches_r4_5() {
        let (r_p384_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (r_mldsa_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (other_p384_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (op_p384_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (op_mldsa_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();

        let SealedPartyKey::EcP384(r_p384_s) =
            agent_logic::config::decode_party_private_key(r_p384_priv.as_str()).unwrap()
        else {
            panic!("expected p384");
        };
        let r_mldsa_s =
            agent_logic::config::decode_party_private_key(r_mldsa_priv.as_str()).unwrap();
        let PartyPublicKey::EcP384(root_p384_spki) =
            agent_logic::config::derive_party_public_key(&SealedPartyKey::EcP384(r_p384_s))
                .unwrap()
        else {
            panic!("expected p384 spki");
        };
        let PartyPublicKey::MlDsa65(root_mldsa65_spki) =
            agent_logic::config::derive_party_public_key(&r_mldsa_s).unwrap()
        else {
            panic!("expected mldsa spki");
        };
        let SealedPartyKey::EcP384(op_p384_s) =
            agent_logic::config::decode_party_private_key(op_p384_priv.as_str()).unwrap()
        else {
            panic!("expected op p384");
        };
        let op_mldsa_s =
            agent_logic::config::decode_party_private_key(op_mldsa_priv.as_str()).unwrap();

        let cold_composite = || {
            SealedPartyKey::from_composite(CompositeSealedKey {
                op_p384: op_p384_s.clone(),
                op_mldsa65: Box::new(op_mldsa_s.clone()),
                root_p384_spki,
                root_mldsa65_spki,
                root_p384: None,
                root_mldsa65: None,
            })
        };

        let mut rand_bytes = [0u8; 8];
        let _ = rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut rand_bytes);
        let dir = std::env::temp_dir().join(format!("ctrl-r4-5-{}", hex::encode(rand_bytes)));
        std::fs::create_dir_all(&dir).unwrap();

        let good_file = dir.join("cold-root.env");
        std::fs::write(
            &good_file,
            format!(
                "PARTY_AGENT_ROOT_P384_PRIVATE_KEY={}\nPARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY={}\n",
                r_p384_priv.as_str(),
                r_mldsa_priv.as_str()
            ),
        )
        .unwrap();

        // Matching cold root keys attach cleanly
        let mut sealed = cold_composite();
        attach_root_keys_file(&mut sealed, &good_file).unwrap();
        let SealedPartyKey::CompositeP384MlDsa65(comp) = &sealed else {
            panic!("expected composite");
        };
        assert!(comp.root_p384.is_some() && comp.root_mldsa65.is_some());

        // Mismatched root keys are rejected
        let bad_file = dir.join("wrong-root.env");
        std::fs::write(
            &bad_file,
            format!(
                "PARTY_AGENT_ROOT_P384_PRIVATE_KEY={}\nPARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY={}\n",
                other_p384_priv.as_str(),
                r_mldsa_priv.as_str()
            ),
        )
        .unwrap();
        let mut sealed = cold_composite();
        let err = attach_root_keys_file(&mut sealed, &bad_file)
            .unwrap_err()
            .to_string();
        assert!(err.contains("do not match pinned root public keys"), "{err}");

        // Non-existent file is rejected
        let missing = dir.join("does-not-exist.env");
        let err = attach_root_keys_file(&mut sealed, &missing)
            .unwrap_err()
            .to_string();
        assert!(err.contains("does not exist"), "{err}");

        // Single-key agent rejects --root-keys-file
        let mut ed = SealedPartyKey::seal_ed25519(&mut test_keys::seed32("cloud_agent.control.single_key_agent")).unwrap();
        let err = attach_root_keys_file(&mut ed, &good_file)
            .unwrap_err()
            .to_string();
        assert!(err.contains("only valid for composite"), "{err}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
