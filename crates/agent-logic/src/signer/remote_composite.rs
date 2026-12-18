//! Client of the operational signer, which holds a composite party's operational and quote keys.

use std::fmt;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use agent_control::{AgentKey, Network};
use anyhow::{Result, anyhow, bail, ensure};
use atomic_quote::CanonicalQuoteFields;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hyper_util::rt::TokioIo;
use message_signing::agent_session::{CompositeSessionCert, SessionScopes};
use message_signing::{ML_DSA_65_SPKI_LEN, P384_SPKI_LEN, PartyPublicKey};
use orderbook_proto::signer::operational_signer_client::OperationalSignerClient;
use orderbook_proto::signer::{self as proto, sign_request, sign_response, submit_ceremony_response, transaction_intent};
use sha2::Digest as _;
use signing_gate::kind::FeeConsentKind;
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::record::CeremonyKind;
use signing_gate::refusal::RefusalCode;
use signing_gate::request::MAX_SIGN_REQUEST_BYTES;
use tokio::net::UnixStream;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

use super::session::{OpCertBundle, PersistedRootLink};
use super::{FeeConsent, OwnRequestBytes, RequestKind, SigningIntent};

pub const SIGNER_MODE_ENV: &str = "SIGNER_MODE";
pub const SIGNER_MODE_REMOTE: &str = "remote";
pub const SIGNER_SOCKET_ENV: &str = "SIGNER_SOCKET";
pub const DEFAULT_SIGNER_SOCKET: &str = "/run/silvana-signer/signer.sock";

/// Private keys that stop the start when the keys are remote.
pub const PRIVATE_KEY_ENV_VARS: [&str; 6] = [
    "PARTY_AGENT_PRIVATE_KEY",
    "PARTY_AGENT_OP_P384_PRIVATE_KEY",
    "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
    "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
    "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
    "ATOMIC_QUOTE_PRIVATE_KEY",
];

const MAX_IN_FLIGHT: usize = 8;
const ATTEMPTS: u32 = 3;
const ATTEMPT_TIMEOUT: Duration = Duration::from_secs(10);
const CALL_LIMIT: Duration = Duration::from_secs(20);
const SETUP_LIMIT: Duration = Duration::from_secs(5);
const RETRY_PAUSE: Duration = Duration::from_millis(250);
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
const QUOTE_SPKI_LEN: usize = 88;

/// Where the party's keys are.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignerMode {
    Local,
    Remote { socket: PathBuf },
}

impl SignerMode {
    pub fn from_lookup(get: &dyn Fn(&str) -> Option<String>) -> Result<Self> {
        let value = |name: &str| get(name).map(|v| v.trim().to_owned()).filter(|v| !v.is_empty());
        match value(SIGNER_MODE_ENV).map(|v| v.to_ascii_lowercase()).as_deref() {
            None | Some("local") => {
                ensure!(
                    value(SIGNER_SOCKET_ENV).is_none(),
                    "{SIGNER_SOCKET_ENV} is set but {SIGNER_MODE_ENV} is not {SIGNER_MODE_REMOTE}"
                );
                Ok(Self::Local)
            }
            Some(SIGNER_MODE_REMOTE) => {
                let socket = PathBuf::from(
                    value(SIGNER_SOCKET_ENV).unwrap_or_else(|| DEFAULT_SIGNER_SOCKET.to_owned()),
                );
                ensure!(socket.is_absolute(), "{SIGNER_SOCKET_ENV} must be an absolute path");
                Ok(Self::Remote { socket })
            }
            Some(other) => bail!("{SIGNER_MODE_ENV} must be local or {SIGNER_MODE_REMOTE}, not {other:?}"),
        }
    }

    pub fn from_env() -> Result<Self> {
        Self::from_lookup(&|name| std::env::var(name).ok())
    }

    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Remote { .. })
    }
}

/// Stops the start when a private key is set beside a remote signer.
pub fn refuse_private_keys(get: &dyn Fn(&str) -> Option<String>) -> Result<()> {
    let set: Vec<&str> = PRIVATE_KEY_ENV_VARS
        .iter()
        .copied()
        .filter(|name| get(name).is_some_and(|v| !v.trim().is_empty()))
        .collect();
    ensure!(
        set.is_empty(),
        "{SIGNER_MODE_ENV}={SIGNER_MODE_REMOTE} does not start while private keys are set: {}",
        set.join(", ")
    );
    Ok(())
}

/// A refusal from the operational signer; only its code is known here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SignerRefusal {
    pub code: u32,
}

impl SignerRefusal {
    pub fn kind(self) -> Option<RefusalCode> {
        RefusalCode::from_u32(self.code)
    }
}

impl fmt::Display for SignerRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "signing refused by the operational signer (code {})", self.code)
    }
}

impl std::error::Error for SignerRefusal {}

/// What `GetKeys` served for the party, checked against the pinned roots.
#[derive(Clone, Debug)]
pub struct RemoteKeys {
    pub op_p384: [u8; P384_SPKI_LEN],
    pub op_mldsa65: [u8; ML_DSA_65_SPKI_LEN],
    pub op_pending: Option<([u8; P384_SPKI_LEN], [u8; ML_DSA_65_SPKI_LEN])>,
    /// The roots a root rotation moves to, while one is ordered.
    pub root_pending: Option<([u8; P384_SPKI_LEN], [u8; ML_DSA_65_SPKI_LEN])>,
    pub quote_spki_hex: Option<String>,
    pub quote_spki_pending_hex: Option<String>,
    /// Verified up to the party's namespace, for this party, network, keys and serials.
    pub op_cert: Option<OpCertBundle>,
    pub dnd_serial: u32,
    pub ptp_serial: u32,
    pub party_state: String,
    pub ceremony_order: Option<String>,
    pub thresholds: TicketThresholds,
}

struct ReleaseSlot(Arc<AtomicUsize>);

impl Drop for ReleaseSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

struct CancelOnDrop(Arc<AtomicBool>);

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Release);
    }
}

/// A runtime of its own, so the blocking signer API never waits on the caller's runtime.
struct Runtime {
    handle: tokio::runtime::Handle,
    in_flight: Arc<AtomicUsize>,
    _shutdown: std::sync::mpsc::SyncSender<()>,
}

impl Runtime {
    fn start() -> Result<Self> {
        let (startup_tx, startup_rx) =
            std::sync::mpsc::sync_channel::<std::result::Result<tokio::runtime::Handle, String>>(1);
        let (shutdown_tx, shutdown_rx) = std::sync::mpsc::sync_channel::<()>(1);
        std::thread::Builder::new()
            .name("operational-signer".to_string())
            .spawn(move || {
                match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(rt) => {
                        let _ = startup_tx.send(Ok(rt.handle().clone()));
                        let _ = shutdown_rx.recv();
                        drop(rt);
                    }
                    Err(e) => {
                        let _ = startup_tx.send(Err(e.to_string()));
                    }
                }
            })
            .map_err(|e| anyhow!("failed to start the operational signer thread: {e}"))?;
        let handle = startup_rx
            .recv_timeout(SETUP_LIMIT)
            .map_err(|_| anyhow!("the operational signer thread did not start"))?
            .map_err(|e| anyhow!("failed to build the operational signer runtime: {e}"))?;
        Ok(Self {
            handle,
            in_flight: Arc::new(AtomicUsize::new(0)),
            _shutdown: shutdown_tx,
        })
    }

    /// Runs `fut` on this runtime and waits for it at most `limit`.
    fn run<T, F>(&self, limit: Duration, fut: F) -> Result<T>
    where
        T: Send + 'static,
        F: Future<Output = Result<T>> + Send + 'static,
    {
        let mut cur = self.in_flight.load(Ordering::Acquire);
        loop {
            ensure!(cur < MAX_IN_FLIGHT, "the operational signer queue is full");
            match self.in_flight.compare_exchange_weak(
                cur,
                cur.saturating_add(1),
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => break,
                Err(next) => cur = next,
            }
        }
        let slot = ReleaseSlot(Arc::clone(&self.in_flight));
        let cancelled = Arc::new(AtomicBool::new(false));
        let _cancel = CancelOnDrop(Arc::clone(&cancelled));
        let deadline = Instant::now()
            .checked_add(limit)
            .ok_or_else(|| anyhow!("operational signer deadline overflow"))?;
        let (reply_tx, reply_rx) = std::sync::mpsc::sync_channel(1);
        self.handle.spawn(async move {
            let _slot = slot;
            if cancelled.load(Ordering::Acquire) {
                return;
            }
            let deadline = tokio::time::Instant::from_std(deadline);
            let result = match tokio::time::timeout_at(deadline, fut).await {
                Ok(result) => result,
                Err(_) => Err(anyhow!("the operational signer did not answer within {limit:?}")),
            };
            let _ = reply_tx.send(result);
        });
        match reply_rx.recv_timeout(limit.saturating_add(Duration::from_millis(50))) {
            Ok(result) => result,
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                Err(anyhow!("the operational signer did not answer within {limit:?}"))
            }
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                Err(anyhow!("the operational signer call failed"))
            }
        }
    }
}

enum Step<T> {
    Done(T),
    Retry(anyhow::Error),
    Fail(anyhow::Error),
}

/// Retries transport failures and busy answers; a retry repeats the same request id.
async fn retrying<T, F, Fut>(mut attempt: F) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Step<T>>,
{
    let mut last = anyhow!("the operational signer was not called");
    for n in 1..=ATTEMPTS {
        match tokio::time::timeout(ATTEMPT_TIMEOUT, attempt()).await {
            Ok(Step::Done(value)) => return Ok(value),
            Ok(Step::Fail(e)) => return Err(e),
            Ok(Step::Retry(e)) => last = e,
            Err(_) => {
                last = anyhow!("the operational signer did not answer within {ATTEMPT_TIMEOUT:?}")
            }
        }
        if n < ATTEMPTS {
            tokio::time::sleep(RETRY_PAUSE.saturating_mul(n)).await;
        }
    }
    Err(last)
}

fn status_step<T>(status: &tonic::Status) -> Step<T> {
    use tonic::Code;
    match status.code() {
        Code::PermissionDenied => Step::Fail(
            SignerRefusal {
                code: RefusalCode::Caller.as_u32(),
            }
            .into(),
        ),
        code @ (Code::Unavailable
        | Code::Unknown
        | Code::Cancelled
        | Code::DeadlineExceeded
        | Code::ResourceExhausted
        | Code::Aborted) => Step::Retry(anyhow!("the operational signer failed ({code:?})")),
        code => Step::Fail(anyhow!("the operational signer failed ({code:?})")),
    }
}

fn client(channel: &Channel) -> OperationalSignerClient<Channel> {
    OperationalSignerClient::new(channel.clone())
        .max_decoding_message_size(MAX_RESPONSE_BYTES)
        .max_encoding_message_size(MAX_SIGN_REQUEST_BYTES)
}

/// A channel over the Unix socket; it connects on first use and reconnects after a failure.
fn lazy_channel(socket: PathBuf) -> Result<Channel> {
    let endpoint = Endpoint::try_from("http://[::]:50051")
        .map_err(|e| anyhow!("operational signer endpoint: {e}"))?
        .connect_timeout(Duration::from_secs(3));
    Ok(endpoint.connect_with_connector_lazy(service_fn(move |_: Uri| {
        let socket = socket.clone();
        async move { UnixStream::connect(socket).await.map(TokioIo::new) }
    })))
}

async fn call_sign(channel: Channel, request: proto::SignRequest) -> Result<proto::SignResponse> {
    let busy = RefusalCode::Unavailable.as_u32();
    retrying(|| {
        let mut client = client(&channel);
        let request = request.clone();
        async move {
            match client.sign(request).await {
                Ok(response) => {
                    let response = response.into_inner();
                    match &response.outcome {
                        Some(sign_response::Outcome::Refused(r)) if r.code == busy => {
                            Step::Retry(SignerRefusal { code: r.code }.into())
                        }
                        _ => Step::Done(response),
                    }
                }
                Err(status) => status_step(&status),
            }
        }
    })
    .await
}

async fn call_submit_ceremony(
    channel: Channel,
    request: proto::CeremonyRequest,
) -> Result<proto::SubmitCeremonyResponse> {
    let busy = RefusalCode::Unavailable.as_u32();
    retrying(|| {
        let mut client = client(&channel);
        let request = request.clone();
        async move {
            match client.submit_ceremony(request).await {
                Ok(response) => {
                    let response = response.into_inner();
                    match &response.outcome {
                        Some(submit_ceremony_response::Outcome::Refused(r)) if r.code == busy => {
                            Step::Retry(SignerRefusal { code: r.code }.into())
                        }
                        _ => Step::Done(response),
                    }
                }
                Err(status) => status_step(&status),
            }
        }
    })
    .await
}

async fn call_get_ceremony(
    channel: Channel,
    request: proto::GetCeremonyRequest,
) -> Result<proto::GetCeremonyResponse> {
    retrying(|| {
        let mut client = client(&channel);
        let request = request.clone();
        async move {
            match client.get_ceremony(request).await {
                Ok(response) => Step::Done(response.into_inner()),
                Err(status) => status_step(&status),
            }
        }
    })
    .await
}

async fn call_get_keys(
    channel: Channel,
    request: proto::GetKeysRequest,
) -> Result<proto::GetKeysResponse> {
    retrying(|| {
        let mut client = client(&channel);
        let request = request.clone();
        async move {
            match client.get_keys(request).await {
                Ok(response) => Step::Done(response.into_inner()),
                Err(status) => status_step(&status),
            }
        }
    })
    .await
}

fn p384_spki(raw: &[u8], what: &str) -> Result<[u8; P384_SPKI_LEN]> {
    match PartyPublicKey::from_bytes(raw) {
        Ok(PartyPublicKey::EcP384(spki)) => Ok(spki),
        _ => bail!("the operational signer serves a {what} key that is not a P-384 SPKI"),
    }
}

fn mldsa65_spki(raw: &[u8], what: &str) -> Result<[u8; ML_DSA_65_SPKI_LEN]> {
    match PartyPublicKey::from_bytes(raw) {
        Ok(PartyPublicKey::MlDsa65(spki)) => Ok(spki),
        _ => bail!("the operational signer serves a {what} key that is not an ML-DSA-65 SPKI"),
    }
}

fn quote_spki_hex(raw: &[u8]) -> Result<Option<String>> {
    if raw.is_empty() {
        return Ok(None);
    }
    let spki = hex::encode(raw);
    ensure!(
        raw.len() == QUOTE_SPKI_LEN && spki.starts_with(atomic_quote::SPKI_PREFIX_SECP256K1_UNCOMPRESSED),
        "the operational signer serves a quote key that is not a secp256k1 SPKI"
    );
    Ok(Some(spki))
}

fn optional(raw: &str) -> Option<String> {
    Some(raw.trim().to_owned()).filter(|v| !v.is_empty())
}

/// The party, network and pinned roots every answer is checked against.
struct Scope {
    network: Network,
    party_id: String,
    root_p384: [u8; P384_SPKI_LEN],
    root_mldsa65: [u8; ML_DSA_65_SPKI_LEN],
}

impl Scope {
    fn keys_request(&self) -> proto::GetKeysRequest {
        proto::GetKeysRequest {
            network: self.network.as_str().to_owned(),
            party_id: self.party_id.clone(),
        }
    }

    fn check(&self, response: proto::GetKeysResponse) -> Result<RemoteKeys> {
        ensure!(
            response.root_p384_spki.as_slice() == self.root_p384.as_slice()
                && response.root_mldsa65_spki.as_slice() == self.root_mldsa65.as_slice(),
            "the operational signer serves other root keys than the pinned ones"
        );
        let op_p384 = p384_spki(&response.op_p384_spki, "operational P-384")?;
        let op_mldsa65 = mldsa65_spki(&response.op_mldsa65_spki, "operational ML-DSA-65")?;
        let op_pending = match (
            response.op_p384_spki_pending.is_empty(),
            response.op_mldsa65_spki_pending.is_empty(),
        ) {
            (true, true) => None,
            (false, false) => Some((
                p384_spki(&response.op_p384_spki_pending, "pending P-384")?,
                mldsa65_spki(&response.op_mldsa65_spki_pending, "pending ML-DSA-65")?,
            )),
            _ => bail!("the operational signer serves half of a pending key pair"),
        };
        let root_pending = match (
            response.root_p384_spki_pending.is_empty(),
            response.root_mldsa65_spki_pending.is_empty(),
        ) {
            (true, true) => None,
            (false, false) => Some((
                p384_spki(&response.root_p384_spki_pending, "pending root P-384")?,
                mldsa65_spki(&response.root_mldsa65_spki_pending, "pending root ML-DSA-65")?,
            )),
            _ => bail!("the operational signer serves half of a pending root pair"),
        };
        let op_cert = if response.op_cert_canonical.is_empty() {
            None
        } else {
            let bundle = OpCertBundle {
                op_cert_canonical_b64: STANDARD.encode(&response.op_cert_canonical),
                op_cert_sig_b64: STANDARD.encode(&response.op_cert_root_signature),
                root_links: response
                    .root_links
                    .iter()
                    .map(|link| PersistedRootLink {
                        link_canonical_b64: STANDARD.encode(&link.canonical),
                        old_root_sig_b64: STANDARD.encode(&link.old_root_signature),
                        new_root_sig_b64: STANDARD.encode(&link.new_root_signature),
                    })
                    .collect(),
            };
            self.check_op_cert(&bundle, &op_p384, &op_mldsa65, response.dnd_serial, response.ptp_serial)?;
            Some(bundle)
        };
        Ok(RemoteKeys {
            op_p384,
            op_mldsa65,
            op_pending,
            root_pending,
            quote_spki_hex: quote_spki_hex(&response.quote_spki)?,
            quote_spki_pending_hex: quote_spki_hex(&response.quote_spki_pending)?,
            op_cert,
            dnd_serial: response.dnd_serial,
            ptp_serial: response.ptp_serial,
            party_state: response.party_state,
            ceremony_order: optional(&response.ceremony_order),
            thresholds: TicketThresholds::from_map(&response.ticket_threshold_amounts)
                .map_err(|e| anyhow!("the operational signer serves malformed ticket thresholds: {e:#}"))?,
        })
    }

    /// The op-cert must name these keys and serials and chain up to the party's namespace.
    fn check_op_cert(
        &self,
        bundle: &OpCertBundle,
        op_p384: &[u8; P384_SPKI_LEN],
        op_mldsa65: &[u8; ML_DSA_65_SPKI_LEN],
        dnd_serial: u32,
        ptp_serial: u32,
    ) -> Result<()> {
        let (cert, canonical, signature, root_links) = bundle.to_parsed()?;
        ensure!(
            cert.network == self.network.as_str() && cert.party_id == self.party_id,
            "the operational signer serves an op-cert for another party or network"
        );
        ensure!(
            cert.dnd_serial == dnd_serial && cert.ptp_serial == ptp_serial,
            "the operational signer serves an op-cert for other serials"
        );
        ensure!(
            cert.op_p384_public_key == PartyPublicKey::EcP384(*op_p384)
                && cert.op_mldsa65_public_key == PartyPublicKey::MlDsa65(*op_mldsa65),
            "the operational signer serves an op-cert for other operational keys"
        );
        ensure!(
            cert.root_p384_public_key == PartyPublicKey::EcP384(self.root_p384)
                && cert.root_mldsa65_public_key == PartyPublicKey::MlDsa65(self.root_mldsa65),
            "the operational signer serves an op-cert under other root keys"
        );
        let chain = CompositeSessionCert {
            network: cert.network.clone(),
            party_id: cert.party_id.clone(),
            dnd_serial: cert.dnd_serial,
            ptp_serial: cert.ptp_serial,
            op_p384_public_key: cert.op_p384_public_key.clone(),
            op_mldsa65_public_key: cert.op_mldsa65_public_key.clone(),
            op_cert_canonical: canonical,
            op_cert_root_signature: signature,
            root_links,
            session_public_key: cert.op_mldsa65_public_key.clone(),
            scopes: SessionScopes::empty(),
            not_before: 0,
            expires_at: 0,
            nonce: String::new(),
        };
        chain
            .verify_delegation_chain()
            .map_err(|e| anyhow!("the operational signer serves an op-cert that does not verify: {e:#}"))?;
        Ok(())
    }

    /// `keys` as a recovery sees them: the pending pair is the party's, at the next hosting serial,
    /// under `bundle`, the op-cert the roots certified for it.
    fn recovery_view(&self, keys: RemoteKeys, bundle: &OpCertBundle) -> Result<RemoteKeys> {
        ensure!(
            keys.ceremony_order.as_deref() == Some(CeremonyKind::OpRecovery.as_str()),
            "the signer's record orders no op recovery"
        );
        let (op_p384, op_mldsa65) = keys
            .op_pending
            .ok_or_else(|| anyhow!("the signer's record names no pending operational pair"))?;
        let ptp_serial = keys
            .ptp_serial
            .checked_add(1)
            .ok_or_else(|| anyhow!("serial overflow"))?;
        self.check_op_cert(bundle, &op_p384, &op_mldsa65, keys.dnd_serial, ptp_serial)
            .map_err(|e| anyhow!("the recovery op-cert: {e:#}"))?;
        Ok(RemoteKeys {
            op_p384,
            op_mldsa65,
            op_pending: None,
            op_cert: Some(bundle.clone()),
            ptp_serial,
            ..keys
        })
    }
}

/// A composite party's keys held by the operational signer; this side holds no secret.
pub struct RemoteComposite {
    socket: PathBuf,
    scope: Scope,
    keys: RwLock<Arc<RemoteKeys>>,
    channel: Channel,
    runtime: Runtime,
    /// The op-cert of a recovery's pending pair, which this view signs as.
    recovery: Option<OpCertBundle>,
}

impl fmt::Debug for RemoteComposite {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RemoteComposite")
            .field("socket", &self.socket)
            .field("network", &self.scope.network)
            .field("party_id", &self.scope.party_id)
            .finish_non_exhaustive()
    }
}

impl RemoteComposite {
    /// Connects and reads the party's keys; the roots must be the pinned ones.
    pub fn connect(
        socket: &Path,
        network: Network,
        party_id: &str,
        root_p384: [u8; P384_SPKI_LEN],
        root_mldsa65: [u8; ML_DSA_65_SPKI_LEN],
    ) -> Result<Arc<Self>> {
        Self::open(socket, network, party_id, root_p384, root_mldsa65, None)
    }

    /// The view of a recovery: the record must order one, and `bundle` must certify its pending
    /// pair at the next hosting serial under the pinned roots. Its key is the pending pair's.
    pub fn connect_recovery(
        socket: &Path,
        network: Network,
        party_id: &str,
        root_p384: [u8; P384_SPKI_LEN],
        root_mldsa65: [u8; ML_DSA_65_SPKI_LEN],
        bundle: OpCertBundle,
    ) -> Result<Arc<Self>> {
        Self::open(socket, network, party_id, root_p384, root_mldsa65, Some(bundle))
    }

    fn open(
        socket: &Path,
        network: Network,
        party_id: &str,
        root_p384: [u8; P384_SPKI_LEN],
        root_mldsa65: [u8; ML_DSA_65_SPKI_LEN],
        recovery: Option<OpCertBundle>,
    ) -> Result<Arc<Self>> {
        let runtime = Runtime::start()?;
        let path = socket.to_path_buf();
        let channel = runtime.run(SETUP_LIMIT, async move { lazy_channel(path) })?;
        let scope = Scope {
            network,
            party_id: party_id.to_owned(),
            root_p384,
            root_mldsa65,
        };
        let response = runtime
            .run(CALL_LIMIT, call_get_keys(channel.clone(), scope.keys_request()))
            .map_err(|e| anyhow!("the operational signer at {} did not serve the keys: {e:#}", socket.display()))?;
        let keys = scope.check(response)?;
        let keys = match &recovery {
            Some(bundle) => scope.recovery_view(keys, bundle)?,
            None => keys,
        };
        Ok(Arc::new(Self {
            socket: socket.to_path_buf(),
            scope,
            keys: RwLock::new(Arc::new(keys)),
            channel,
            runtime,
            recovery,
        }))
    }

    /// Whether this view signs as a recovery's pending pair.
    pub fn is_recovery(&self) -> bool {
        self.recovery.is_some()
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    pub fn network(&self) -> Network {
        self.scope.network
    }

    pub fn party_id(&self) -> &str {
        &self.scope.party_id
    }

    pub fn root_spkis(&self) -> (&[u8; P384_SPKI_LEN], &[u8; ML_DSA_65_SPKI_LEN]) {
        (&self.scope.root_p384, &self.scope.root_mldsa65)
    }

    /// The keys last read.
    pub fn keys(&self) -> Arc<RemoteKeys> {
        Arc::clone(&crate::sync::read(&self.keys))
    }

    /// Reads the keys again; signatures are then checked against the new ones.
    pub fn refresh(&self) -> Result<Arc<RemoteKeys>> {
        let response = self.runtime.run(
            CALL_LIMIT,
            call_get_keys(self.channel.clone(), self.scope.keys_request()),
        )?;
        let keys = self.scope.check(response)?;
        let keys = Arc::new(match &self.recovery {
            Some(bundle) => self.scope.recovery_view(keys, bundle)?,
            None => keys,
        });
        *crate::sync::write(&self.keys) = Arc::clone(&keys);
        Ok(keys)
    }

    /// The composite agent key of the keys last read.
    pub fn agent_key(&self) -> Result<AgentKey> {
        agent_key_of(&self.scope, &self.keys())
    }

    fn sign(&self, intent: sign_request::Intent) -> Result<proto::Signed> {
        self.sign_with_roots(intent, Vec::new())
    }

    fn sign_with_roots(
        &self,
        intent: sign_request::Intent,
        root_signatures: Vec<proto::RootSignature>,
    ) -> Result<proto::Signed> {
        let request = proto::SignRequest {
            request_id: crate::clock::uuid_v4()?.into_bytes().to_vec(),
            network: self.scope.network.as_str().to_owned(),
            party_id: self.scope.party_id.clone(),
            intent: Some(intent),
            root_signatures,
        };
        let response = self
            .runtime
            .run(CALL_LIMIT, call_sign(self.channel.clone(), request))?;
        match response.outcome {
            Some(sign_response::Outcome::Signed(signed)) => Ok(signed),
            Some(sign_response::Outcome::Refused(refused)) => Err(SignerRefusal { code: refused.code }.into()),
            Some(sign_response::Outcome::Pending(_)) => {
                bail!("the operational signer holds the request for an approval; nothing was signed")
            }
            None => bail!("the operational signer answered nothing"),
        }
    }

    /// Signs `intent` with the operational pair; returns the composite signature of the
    /// message and, for a transaction with its fee consent, of the fee message.
    pub(super) fn sign_intent(&self, intent: &SigningIntent<'_>) -> Result<(AgentKey, Vec<u8>, Option<Vec<u8>>)> {
        let (request, fee_message) = proto_intent(intent)?;
        let keys = self.keys();
        let agent_key = agent_key_of(&self.scope, &keys)?;
        let signed = self.sign(request)?;
        ensure!(
            signed.ptp_serial == keys.ptp_serial,
            "the operational signer signed at another serial; nothing was used"
        );
        let signature = op_signature(&keys, &intent.message(), &signed.p384_der, &signed.mldsa65)?;
        let fee = match fee_message {
            None => {
                ensure!(
                    signed.fee_p384_der.is_empty() && signed.fee_mldsa65.is_empty(),
                    "the operational signer signed a fee consent that was not asked for"
                );
                None
            }
            Some(message) => Some(op_signature(&keys, &message, &signed.fee_p384_der, &signed.fee_mldsa65)?),
        };
        Ok((agent_key, signature, fee))
    }

    /// Hands a ceremony request to the signer, which keeps it while the record orders that
    /// ceremony; returns its SHA-256.
    pub fn submit_ceremony(&self, request_json: &[u8]) -> Result<[u8; 32]> {
        let request = proto::CeremonyRequest {
            request_id: crate::clock::uuid_v4()?.into_bytes().to_vec(),
            network: self.scope.network.as_str().to_owned(),
            party_id: self.scope.party_id.clone(),
            request_json: request_json.to_vec(),
        };
        let response = self
            .runtime
            .run(CALL_LIMIT, call_submit_ceremony(self.channel.clone(), request))?;
        match response.outcome {
            Some(submit_ceremony_response::Outcome::RequestSha256(kept)) => {
                let expected: [u8; 32] = sha2::Sha256::digest(request_json).into();
                ensure!(kept == expected, "the operational signer kept another document");
                Ok(expected)
            }
            Some(submit_ceremony_response::Outcome::Refused(refused)) => Err(SignerRefusal { code: refused.code }.into()),
            None => bail!("the operational signer answered nothing"),
        }
    }

    /// The response to a submitted ceremony, once the record holds the offline half.
    pub fn ceremony_response(&self, request_sha256: &[u8; 32]) -> Result<Option<Vec<u8>>> {
        let request = proto::GetCeremonyRequest {
            network: self.scope.network.as_str().to_owned(),
            party_id: self.scope.party_id.clone(),
            request_sha256: request_sha256.to_vec(),
        };
        let response = self
            .runtime
            .run(CALL_LIMIT, call_get_ceremony(self.channel.clone(), request))?;
        Ok(Some(response.response_json).filter(|json| !json.is_empty()))
    }

    /// The operational pair's signature over a ceremony's topology hash `message`, which the
    /// signer gives once the roots' signatures check; both halves must verify under `pair`.
    pub fn sign_topology(
        &self,
        transactions: Vec<Vec<u8>>,
        root_signatures: Vec<proto::RootSignature>,
        message: &[u8],
        pair: &([u8; P384_SPKI_LEN], [u8; ML_DSA_65_SPKI_LEN]),
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let intent = sign_request::Intent::Topology(proto::TopologyIntent {
            transactions,
            op_cert_canonical: Vec::new(),
        });
        let signed = self.sign_with_roots(intent, root_signatures)?;
        verify_pair(pair, message, &signed.p384_der, &signed.mldsa65)?;
        Ok((signed.p384_der, signed.mldsa65))
    }

    /// The current operational pair's half of the first control entry `bytes`, given once the
    /// roots' signature checks; both halves must verify under `pair`.
    pub fn sign_genesis_entry(
        &self,
        bytes: &[u8],
        root_signature: proto::RootSignature,
        pair: &([u8; P384_SPKI_LEN], [u8; ML_DSA_65_SPKI_LEN]),
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let intent = sign_request::Intent::ControlGenesis(canonical(bytes));
        let signed = self.sign_with_roots(intent, vec![root_signature])?;
        verify_pair(pair, bytes, &signed.p384_der, &signed.mldsa65)?;
        Ok((signed.p384_der, signed.mldsa65))
    }

    /// The pending operational pair's half of the key rotation entry `bytes`, given once the
    /// roots' signature checks; both halves must verify under `pair`.
    pub fn sign_rotation_entry(
        &self,
        bytes: &[u8],
        root_signature: proto::RootSignature,
        pair: &([u8; P384_SPKI_LEN], [u8; ML_DSA_65_SPKI_LEN]),
    ) -> Result<(Vec<u8>, Vec<u8>)> {
        let intent = sign_request::Intent::RotationEntry(canonical(bytes));
        let signed = self.sign_with_roots(intent, vec![root_signature])?;
        verify_pair(pair, bytes, &signed.p384_der, &signed.mldsa65)?;
        Ok((signed.p384_der, signed.mldsa65))
    }

    /// Signs a quote: the signer rebuilds its canonical from the fields; DER hex.
    pub fn sign_quote(&self, fields: &CanonicalQuoteFields<'_>, canonical: &str) -> Result<String> {
        let keys = self.keys();
        let spki = keys
            .quote_spki_hex
            .as_deref()
            .ok_or_else(|| anyhow!("the operational signer holds no quote key"))?;
        let signed = self.sign(sign_request::Intent::Quote(quote_intent(fields)))?;
        let der_hex = hex::encode(&signed.secp256k1_der);
        ensure!(
            atomic_quote::verify_quote(&der_hex, canonical, spki),
            "the quote signature does not verify against the quote key"
        );
        Ok(der_hex)
    }
}

/// Both halves must verify over `message` under `pair`.
fn verify_pair(
    pair: &([u8; P384_SPKI_LEN], [u8; ML_DSA_65_SPKI_LEN]),
    message: &[u8],
    p384_der: &[u8],
    mldsa65: &[u8],
) -> Result<()> {
    let (p384, mldsa65_key) = pair;
    message_signing::verify_canton_hash_signature(&PartyPublicKey::EcP384(*p384), message, &STANDARD.encode(p384_der))
        .map_err(|e| anyhow!("the operational P-384 signature does not verify: {e:#}"))?;
    message_signing::verify_canton_hash_signature(
        &PartyPublicKey::MlDsa65(*mldsa65_key),
        message,
        &STANDARD.encode(mldsa65),
    )
    .map_err(|e| anyhow!("the operational ML-DSA-65 signature does not verify: {e:#}"))?;
    Ok(())
}

fn agent_key_of(scope: &Scope, keys: &RemoteKeys) -> Result<AgentKey> {
    AgentKey::composite_p384_mldsa65(
        &scope.root_p384,
        &scope.root_mldsa65,
        &keys.op_p384,
        &keys.op_mldsa65,
    )
    .map_err(|e| anyhow!("invalid composite agent key: {}", e.code_name()))
}

/// Both signatures must verify over `message` under the operational keys read.
fn op_signature(keys: &RemoteKeys, message: &[u8], p384_der: &[u8], mldsa65: &[u8]) -> Result<Vec<u8>> {
    message_signing::verify_canton_hash_signature(
        &PartyPublicKey::EcP384(keys.op_p384),
        message,
        &STANDARD.encode(p384_der),
    )
    .map_err(|e| anyhow!("the operational P-384 signature does not verify: {e:#}"))?;
    message_signing::verify_canton_hash_signature(
        &PartyPublicKey::MlDsa65(keys.op_mldsa65),
        message,
        &STANDARD.encode(mldsa65),
    )
    .map_err(|e| anyhow!("the operational ML-DSA-65 signature does not verify: {e:#}"))?;
    message_signing::encode_composite_p384_mldsa65_signature(p384_der, mldsa65)
}

fn canonical(bytes: &[u8]) -> proto::Canonical {
    proto::Canonical {
        bytes: bytes.to_vec(),
    }
}

/// A control entry at seq 1 needs the root pair as well.
pub(super) fn is_control_genesis(bytes: &[u8]) -> bool {
    std::str::from_utf8(bytes).is_ok_and(|s| s.contains("\nseq=1\n"))
}

/// The request for `intent`, and the fee message signed with it, if any.
fn proto_intent(intent: &SigningIntent<'_>) -> Result<(sign_request::Intent, Option<Vec<u8>>)> {
    let intent = match intent {
        SigningIntent::Transaction {
            hash,
            context,
            fee,
            ..
        } => {
            ensure!(
                !hash.is_server_fallback(),
                "signing refused: the transaction hash was not computed locally"
            );
            let context = context.ok_or_else(|| {
                anyhow!("signing refused: the operational signer needs the transaction, not only its hash")
            })?;
            let (fees_json, fee_message) = match fee {
                None => (None, None),
                Some(consent @ FeeConsent::Transaction { transaction_id, fees_json, .. }) => {
                    ensure!(
                        *transaction_id == context.transaction_id,
                        "signing refused: the fee consent is for another transaction"
                    );
                    (
                        Some((*fees_json).to_owned()),
                        Some(signing_gate::bytes::canonical_message(&consent.canonical())),
                    )
                }
                Some(FeeConsent::PayFee { .. }) => {
                    bail!("signing refused: a transaction carries only its own fee consent")
                }
            };
            let own_request = match context.own_request {
                OwnRequestBytes::Ledger(raw) => transaction_intent::OwnRequest::LedgerRequest(raw.to_vec()),
                OwnRequestBytes::Atomic(raw) => transaction_intent::OwnRequest::AtomicRequest(raw.to_vec()),
            };
            let intent = sign_request::Intent::Transaction(proto::TransactionIntent {
                prepared_transaction: context.prepared_transaction.to_vec(),
                hashing_scheme_version: context.hashing_scheme_version.to_owned(),
                server_hash_b64: context.server_hash_b64.to_owned(),
                expectation_json: context.expectation_json.to_owned(),
                own_request: Some(own_request),
                transaction_id: context.transaction_id.to_owned(),
                fees_json,
            });
            return Ok((intent, fee_message));
        }
        SigningIntent::FeeConsent {
            consent,
            server_signature,
            ..
        } => sign_request::Intent::FeeConsent(fee_consent_intent(consent, *server_signature)),
        SigningIntent::SessionCert(bytes) => sign_request::Intent::SessionCert(canonical(bytes)),
        SigningIntent::ControlEntry(signable) => {
            ensure!(
                !is_control_genesis(signable.bytes()),
                "signing refused: control genesis is signed in a ceremony"
            );
            sign_request::Intent::ControlEntry(canonical(signable.bytes()))
        }
        SigningIntent::Receipt(signable) => sign_request::Intent::Receipt(canonical(signable.bytes())),
        SigningIntent::HeadClaim(signable) => sign_request::Intent::HeadClaim(canonical(signable.bytes())),
        SigningIntent::Request(bytes) => {
            ensure!(
                RequestKind::of(bytes).is_some_and(RequestKind::is_onboarding),
                "signing refused: requests are signed with the session key"
            );
            sign_request::Intent::OnboardingRequest(canonical(bytes))
        }
        SigningIntent::Jwt(_) => bail!("signing refused: tokens are signed with the session key"),
        SigningIntent::Order(_) => bail!("signing refused: orders are signed with the session key"),
        SigningIntent::OnboardingMultihash(_) => {
            bail!("signing refused: topology is signed in a ceremony")
        }
        SigningIntent::RawCli(_) => bail!("signing refused: the operational signer signs no raw bytes"),
    };
    Ok((intent, None))
}

fn fee_consent_intent(consent: &FeeConsent<'_>, server_signature: Option<&[u8]>) -> proto::FeeConsentIntent {
    let server_signature = server_signature.map(<[u8]>::to_vec).unwrap_or_default();
    match *consent {
        FeeConsent::Transaction {
            transaction_id,
            fees_json,
            ..
        } => proto::FeeConsentIntent {
            kind: FeeConsentKind::Transaction.msg_type().to_owned(),
            transaction_id: transaction_id.to_owned(),
            fees_json: fees_json.to_owned(),
            server_signature,
            ..Default::default()
        },
        FeeConsent::PayFee {
            session_id,
            proposal_id,
            fee_type,
            fees_json,
            ..
        } => proto::FeeConsentIntent {
            kind: FeeConsentKind::PayFee.msg_type().to_owned(),
            session_id: session_id.to_owned(),
            proposal_id: proposal_id.to_owned(),
            fee_type: fee_type.to_owned(),
            fees_json: fees_json.to_owned(),
            server_signature,
            ..Default::default()
        },
    }
}

fn quote_intent(fields: &CanonicalQuoteFields<'_>) -> proto::QuoteIntent {
    proto::QuoteIntent {
        lp: fields.lp.to_owned(),
        provider: fields.provider.to_owned(),
        pair: fields.pair.to_owned(),
        base_admin: fields.base_admin.to_owned(),
        base_id: fields.base_id.to_owned(),
        quote_admin: fields.quote_admin.to_owned(),
        quote_instr_id: fields.quote_instr_id.to_owned(),
        user: fields.user.to_owned(),
        side: fields.side.daml().to_owned(),
        base_amount: fields.base_amount.to_string(),
        quote_amount: fields.quote_amount.to_string(),
        quote_nonce: fields.quote_nonce.to_owned(),
        created_at_micros: fields.created_at_micros,
        valid_until_micros: fields.valid_until_micros,
        ticket_id: fields.ticket_id.to_owned(),
        lp_fees: fields
            .lp_fees
            .iter()
            .flatten()
            .map(|fee| proto::LpFee {
                receiver: fee.receiver.to_owned(),
                admin: fee.admin.to_owned(),
                id: fee.id.to_owned(),
                amount: fee.amount.to_string(),
            })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::signer::{Authorization, TxContext, TxHash};
    use std::collections::HashMap;

    fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let map: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        move |name| map.get(name).cloned()
    }

    #[test]
    fn the_signer_mode_is_read_strictly() {
        let mode = |pairs: &[(&str, &str)]| SignerMode::from_lookup(&lookup(pairs));
        assert_eq!(mode(&[]).unwrap(), SignerMode::Local);
        assert_eq!(mode(&[(SIGNER_MODE_ENV, " Local ")]).unwrap(), SignerMode::Local);
        assert_eq!(
            mode(&[(SIGNER_MODE_ENV, "remote")]).unwrap(),
            SignerMode::Remote { socket: PathBuf::from(DEFAULT_SIGNER_SOCKET) }
        );
        assert_eq!(
            mode(&[(SIGNER_MODE_ENV, "REMOTE"), (SIGNER_SOCKET_ENV, "/tmp/s.sock")]).unwrap(),
            SignerMode::Remote { socket: PathBuf::from("/tmp/s.sock") }
        );
        assert!(mode(&[(SIGNER_MODE_ENV, "remote"), (SIGNER_SOCKET_ENV, "s.sock")]).is_err());
        assert!(mode(&[(SIGNER_SOCKET_ENV, "/tmp/s.sock")]).is_err());
        assert!(mode(&[(SIGNER_MODE_ENV, "kms")]).is_err());
    }

    #[test]
    fn a_private_key_beside_a_remote_signer_stops_the_start() {
        assert!(refuse_private_keys(&lookup(&[])).is_ok());
        assert!(refuse_private_keys(&lookup(&[("PARTY_AGENT_PRIVATE_KEY", "  ")])).is_ok());
        for name in PRIVATE_KEY_ENV_VARS {
            let err = refuse_private_keys(&lookup(&[(name, "x")])).unwrap_err().to_string();
            assert!(err.contains(name), "{err}");
        }
    }

    #[test]
    fn a_refusal_shows_only_its_code() {
        let refusal = SignerRefusal { code: 7 };
        assert_eq!(refusal.to_string(), "signing refused by the operational signer (code 7)");
        assert_eq!(SignerRefusal { code: 99 }.kind(), None);
    }

    fn context<'a>(transaction_id: &'a str) -> TxContext<'a> {
        TxContext {
            prepared_transaction: b"tx",
            hashing_scheme_version: "HASHING_SCHEME_VERSION_V2",
            server_hash_b64: "AA==",
            expectation_json: "{}",
            own_request: OwnRequestBytes::Atomic(b"req"),
            transaction_id,
        }
    }

    #[test]
    fn transactions_go_with_their_context_and_only_their_own_fee() {
        let auth = Authorization::unrestricted(1);
        let local = TxHash::self_computed([7; 32]).unwrap();
        let fallback = TxHash::server_fallback(&[7; 32]).unwrap();
        let ctx = context("tx-1");
        let own = FeeConsent::Transaction { party_id: "p::1220", transaction_id: "tx-1", fees_json: "[]" };
        let other = FeeConsent::Transaction { party_id: "p::1220", transaction_id: "tx-2", fees_json: "[]" };
        let pay = FeeConsent::PayFee { party_id: "p::1220", session_id: "s", proposal_id: "d", fee_type: "dvp", fees_json: "[]" };
        let tx = |hash, context, fee| SigningIntent::Transaction { hash, authorization: &auth, context, fee };

        let (intent, fee) = proto_intent(&tx(&local, Some(&ctx), Some(&own))).unwrap();
        let sign_request::Intent::Transaction(t) = intent else { panic!("not a transaction") };
        assert_eq!((t.transaction_id.as_str(), t.fees_json.as_deref()), ("tx-1", Some("[]")));
        assert!(matches!(t.own_request, Some(transaction_intent::OwnRequest::AtomicRequest(_))));
        assert_eq!(fee, Some(signing_gate::bytes::canonical_message(&own.canonical())));
        assert!(proto_intent(&tx(&local, Some(&ctx), None)).unwrap().1.is_none());

        for (what, intent) in [
            ("server hash", tx(&fallback, Some(&ctx), None)),
            ("no context", tx(&local, None, None)),
            ("another transaction's fee", tx(&local, Some(&ctx), Some(&other))),
            ("a pay-fee consent", tx(&local, Some(&ctx), Some(&pay))),
        ] {
            assert!(proto_intent(&intent).is_err(), "{what}");
        }
    }

    #[test]
    fn session_key_and_ceremony_intents_never_reach_the_signer() {
        let request = |kind: &str| format!("msg_type={kind}\nparty=p::1220\n").into_bytes();
        let onboarding = request("RegisterCompositeAgentRequest");
        assert!(matches!(
            proto_intent(&SigningIntent::Request(&onboarding)).unwrap().0,
            sign_request::Intent::OnboardingRequest(_)
        ));
        let other = request("PrepareTransactionRequest");
        for (what, intent) in [
            ("a session request", SigningIntent::Request(&other)),
            ("a token", SigningIntent::Jwt(b"jwt")),
            ("an order", SigningIntent::Order(b"order")),
            ("a topology multihash", SigningIntent::OnboardingMultihash(b"hash")),
            ("raw bytes", SigningIntent::RawCli(b"raw")),
        ] {
            assert!(proto_intent(&intent).is_err(), "{what}");
        }
        assert!(is_control_genesis(b"silvana.agent.control.v1\nseq=1\nprev=\n"));
        assert!(!is_control_genesis(b"silvana.agent.control.v1\nseq=12\nprev=ab\n"));
    }
}
