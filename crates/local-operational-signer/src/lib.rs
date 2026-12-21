//! A reference operational signer: the signing gate with keys from files, serving
//! `OperationalSigner` on a Unix socket to the uids it allows, each call with its token.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
#![forbid(unsafe_code)]

pub mod admin;
pub mod keys;
pub mod store;
pub mod store_admit;
pub mod tokens;

use std::fs;
use std::future::Future;
use std::io;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll};
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail, ensure};
use orderbook_proto::signer::{self as proto, operational_signer_server::{OperationalSigner, OperationalSignerServer}};
use prost::Message as _;
use signing_gate::gate::{Caller, Gate, NoApprovals, RecordCaller, SystemClock, Timeouts, Trace};
use signing_gate::local::LocalKeys;
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::refusal::{Refusal, RefusalCode};
use signing_gate::request::MAX_SIGN_REQUEST_BYTES;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tokio_stream::StreamExt as _;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::server::{Connected, UdsConnectInfo};
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use crate::store::FileStore;
use crate::tokens::TokenRules;
use agent_store::server::{AgentStoreServer, StoreService};

/// The gate the reference signer runs.
pub type LocalGate = Gate<LocalKeys, FileStore, RecordCaller, NoApprovals, SystemClock>;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const STREAMS_PER_CONNECTION: usize = 32;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;
/// Connections open at once; more are closed as they arrive.
const MAX_CONNECTIONS: usize = 64;
/// How long a signer already on the socket has to answer before it counts as there.
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);

/// Where the signer listens and what it serves.
#[derive(Clone, Debug)]
pub struct Config {
    pub socket: PathBuf,
    pub records: PathBuf,
    /// The agents' store: values, leases, configs and logs, each party within its quotas.
    pub store: PathBuf,
    pub keys: PathBuf,
    /// What every call's token must be; its LP is the caller its record names.
    pub tokens: TokenRules,
    /// Peers allowed in; empty allows only the signer's own uid.
    pub allow_uids: Vec<u32>,
    /// Lets the signer's own uid call it. A caller of that uid could rewrite the records and
    /// read the keys, so the agent should run as another user.
    pub allow_own_uid: bool,
    pub thresholds: TicketThresholds,
}

/// The gRPC service over one gate.
pub struct Service {
    gate: Arc<LocalGate>,
    tokens: TokenRules,
    uids: Vec<u32>,
}

impl Service {
    pub fn new(gate: LocalGate, tokens: TokenRules, uids: Vec<u32>) -> Self {
        Self {
            gate: Arc::new(gate),
            tokens,
            uids,
        }
    }

    fn caller<T>(&self, request: &Request<T>) -> Result<Caller, Status> {
        let uid = request
            .extensions()
            .get::<UdsConnectInfo>()
            .and_then(|info| info.peer_cred)
            .map(|cred| cred.uid());
        match uid {
            Some(uid) if self.uids.contains(&uid) => {}
            _ => {
                warn!(?uid, "a peer outside the allowed uids called");
                return Err(status(&Refusal::new(RefusalCode::Caller, "peer uid not allowed")));
            }
        }
        let bearer = request
            .metadata()
            .get("authorization")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.strip_prefix("Bearer "));
        match self.tokens.check(bearer) {
            Ok(verified) => Ok(Caller {
                principal: crate::tokens::principal(&verified.lp),
                instance: None,
            }),
            Err(reason) => {
                warn!(?reason, "a call whose token the signer does not accept");
                Err(Status::unauthenticated("a token the signer does not accept"))
            }
        }
    }
}

fn status(refusal: &Refusal) -> Status {
    match refusal.code {
        RefusalCode::Unavailable => Status::unavailable(refusal.to_string()),
        _ => Status::permission_denied(refusal.to_string()),
    }
}

/// Runs `work` to its end even when the call that asked for it is dropped, so that the gate
/// releases what it reserved; the gate's own deadline bounds it.
async fn detached<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> Result<T, Status> {
    let runtime = tokio::runtime::Handle::try_current().map_err(|_| Status::unavailable("no runtime"))?;
    runtime
        .spawn(work)
        .await
        .map_err(|_| Status::unavailable("the signing task stopped"))
}

/// The line of one call; `packages` is what the verifier's package pass found in a transaction,
/// and a signed request is a warning when it found more than anchored packages.
fn log(rpc: &'static str, trace: &Trace) {
    let packages = trace.packages_text();
    match &trace.refusal {
        Some(refusal) => warn!(
            rpc,
            party = ?trace.party,
            request_id = ?trace.request_id,
            intent = ?trace.intent,
            code = refusal.code.code_name(),
            reason = ?refusal.reason,
            replayed = trace.replayed,
            packages = %packages,
            "refused"
        ),
        None if trace.packages_need_warning() => warn!(
            rpc,
            party = ?trace.party,
            request_id = ?trace.request_id,
            intent = ?trace.intent,
            rules = ?trace.rules_sha256,
            observed = ?trace.observed.as_ref().map(|r| &r.reason),
            replayed = trace.replayed,
            store_error = ?trace.store_error,
            packages = %packages,
            "done"
        ),
        None => info!(
            rpc,
            party = ?trace.party,
            request_id = ?trace.request_id,
            intent = ?trace.intent,
            rules = ?trace.rules_sha256,
            observed = ?trace.observed.as_ref().map(|r| &r.reason),
            replayed = trace.replayed,
            store_error = ?trace.store_error,
            packages = %packages,
            "done"
        ),
    }
}

#[tonic::async_trait]
impl OperationalSigner for Service {
    async fn sign(&self, request: Request<proto::SignRequest>) -> Result<Response<proto::SignResponse>, Status> {
        let caller = self.caller(&request)?;
        let body = request.into_inner().encode_to_vec();
        let gate = Arc::clone(&self.gate);
        let response = detached(async move {
            let (response, trace) = gate.sign(&caller, &body).await;
            log("sign", &trace);
            response
        })
        .await?;
        Ok(Response::new(response))
    }

    async fn get_sign_status(
        &self,
        request: Request<proto::GetSignStatusRequest>,
    ) -> Result<Response<proto::SignResponse>, Status> {
        self.caller(&request)?;
        Ok(Response::new(self.gate.sign_status(request.get_ref())))
    }

    async fn get_keys(&self, request: Request<proto::GetKeysRequest>) -> Result<Response<proto::GetKeysResponse>, Status> {
        let caller = self.caller(&request)?;
        match self.gate.get_keys(&caller, request.get_ref()).await {
            Ok(keys) => Ok(Response::new(keys)),
            Err(refusal) => {
                warn!(rpc = "get_keys", code = refusal.code.code_name(), reason = ?refusal.reason, "refused");
                Err(status(&refusal))
            }
        }
    }

    async fn submit_ceremony(
        &self,
        request: Request<proto::CeremonyRequest>,
    ) -> Result<Response<proto::SubmitCeremonyResponse>, Status> {
        let caller = self.caller(&request)?;
        let gate = Arc::clone(&self.gate);
        let request = request.into_inner();
        let response = detached(async move {
            let (response, trace) = gate.submit_ceremony(&caller, &request).await;
            log("submit_ceremony", &trace);
            response
        })
        .await?;
        Ok(Response::new(response))
    }

    async fn get_ceremony(
        &self,
        request: Request<proto::GetCeremonyRequest>,
    ) -> Result<Response<proto::GetCeremonyResponse>, Status> {
        let caller = self.caller(&request)?;
        match self.gate.get_ceremony(&caller, request.get_ref()).await {
            Ok(response) => Ok(Response::new(response)),
            Err(refusal) => {
                warn!(rpc = "get_ceremony", code = refusal.code.code_name(), reason = ?refusal.reason, "refused");
                Err(status(&refusal))
            }
        }
    }
}

/// This process's effective uid: the peer credentials of a socket pair it holds both ends of.
pub fn own_uid() -> Result<u32> {
    tokio::runtime::Handle::try_current().map_err(|_| anyhow!("the signer's uid is read inside its runtime"))?;
    let (one, _other) = UnixStream::pair().context("socket pair")?;
    Ok(one.peer_cred().context("the signer's own credentials")?.uid())
}

/// The text of `path`, at most `max` bytes: a regular file and folder of `owner` that no one else
/// may write (nor read, when `secret`), the file read being the one checked, never a link.
pub fn read_private(path: &Path, owner: u32, what: &str, max: u64, secret: bool) -> Result<zeroize::Zeroizing<String>> {
    use std::io::Read as _;
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let folder_meta = fs::symlink_metadata(folder).with_context(|| format!("{what} folder {}", folder.display()))?;
    ensure!(folder_meta.is_dir(), "{what} folder {} is not a folder", folder.display());
    ensure_owned(folder, &folder_meta, owner, &format!("{what} folder"))?;
    let named = fs::symlink_metadata(path).with_context(|| format!("{what} {}", path.display()))?;
    ensure!(named.file_type().is_file(), "{what} {} is not a regular file", path.display());
    let file = fs::File::open(path).with_context(|| format!("{what} {}", path.display()))?;
    let opened = file.metadata().with_context(|| format!("{what} {}", path.display()))?;
    ensure!(
        (opened.dev(), opened.ino()) == (named.dev(), named.ino()),
        "{what} {} changed while it was opened",
        path.display()
    );
    ensure_owned(path, &opened, owner, what)?;
    ensure!(!secret || opened.mode() & 0o077 == 0, "{what} {} may be read by group or others", path.display());
    ensure!(opened.len() <= max, "{what} {} is too large", path.display());
    let mut text = zeroize::Zeroizing::new(String::new());
    file.take(max).read_to_string(&mut text).with_context(|| format!("{what} {}", path.display()))?;
    Ok(text)
}

/// Refuses a file or folder that `owner` does not own, or that group or others may write.
pub fn ensure_owned(path: &Path, meta: &fs::Metadata, owner: u32, what: &str) -> Result<()> {
    ensure!(meta.uid() == owner, "{what} {} is not owned by the signer's user", path.display());
    ensure!(meta.mode() & 0o022 == 0, "{what} {} may be written by group or others", path.display());
    Ok(())
}

/// Binds `path` with mode 0600, or 0660 when `shared` with other uids, in a folder only `owner`
/// may write; a stale socket no one answers on is replaced.
pub async fn bind(path: &Path, owner: u32, shared: bool) -> Result<UnixListener> {
    let folder = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    let meta = fs::metadata(folder).with_context(|| format!("socket folder {}", folder.display()))?;
    ensure!(meta.is_dir(), "{} is not a folder", folder.display());
    ensure_owned(folder, &meta, owner, "socket folder")?;
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            bail!("{} exists and is not a socket", path.display());
        }
        if !matches!(tokio::time::timeout(PROBE_TIMEOUT, UnixStream::connect(path)).await, Ok(Err(_))) {
            bail!("another signer answers on {}", path.display());
        }
        fs::remove_file(path).with_context(|| format!("stale socket {}", path.display()))?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    let meta = fs::symlink_metadata(path).with_context(|| format!("socket {}", path.display()))?;
    ensure!(
        meta.file_type().is_socket() && meta.uid() == owner,
        "{} is not the socket just bound",
        path.display()
    );
    let mode = if shared { 0o660 } else { 0o600 };
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .with_context(|| format!("socket mode of {}", path.display()))?;
    Ok(listener)
}

/// A connection from an allowed uid; its slot frees when it closes.
pub struct Peer {
    stream: UnixStream,
    _slot: OwnedSemaphorePermit,
}

impl Connected for Peer {
    type ConnectInfo = UdsConnectInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.stream.connect_info()
    }
}

impl AsyncRead for Peer {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_read(cx, buf)
    }
}

impl AsyncWrite for Peer {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

/// Lets an accepted connection in only from an allowed uid and while a slot is free; any other is
/// closed before a byte of it is read.
fn admit(accepted: io::Result<UnixStream>, uids: &[u32], slots: &Arc<Semaphore>) -> Option<io::Result<Peer>> {
    let stream = match accepted {
        Ok(stream) => stream,
        Err(e) => return Some(Err(e)),
    };
    let uid = stream.peer_cred().ok().map(|cred| cred.uid());
    if !uid.is_some_and(|uid| uids.contains(&uid)) {
        warn!(?uid, "closed a connection from outside the allowed uids");
        return None;
    }
    match Arc::clone(slots).try_acquire_owned() {
        Ok(slot) => Some(Ok(Peer { stream, _slot: slot })),
        Err(_) => {
            warn!("closed a connection: {MAX_CONNECTIONS} are open");
            None
        }
    }
}

/// A semaphore of `n` permits, `n` in `1..=MAX_CONNECTIONS`.
#[expect(clippy::disallowed_methods, reason = "the signer's one validated construction site")]
fn slots(n: usize) -> Result<Arc<Semaphore>> {
    ensure!((1..=MAX_CONNECTIONS).contains(&n), "{n} connection slots outside 1..={MAX_CONNECTIONS}");
    Ok(Arc::new(Semaphore::new(n)))
}

/// The gate over `config`'s keys and records, which `owner` must own.
pub fn gate(config: &Config, owner: u32) -> Result<LocalGate> {
    Ok(Gate {
        keys: keys::load(&config.keys)?,
        store: FileStore::new(config.records.clone(), owner, config.tokens.network),
        auth: RecordCaller,
        approvals: NoApprovals,
        clock: SystemClock,
        timeouts: Timeouts::default(),
        thresholds: config.thresholds.clone(),
    })
}

/// Serves until `shutdown` resolves, then removes the socket.
pub async fn serve(config: Config, shutdown: impl Future<Output = ()> + Send) -> Result<()> {
    let own = own_uid()?;
    let uids = if config.allow_uids.is_empty() {
        vec![own]
    } else {
        config.allow_uids.clone()
    };
    ensure!(
        config.allow_own_uid || !uids.contains(&own),
        "the signer's own uid {own} is allowed in, so its callers could rewrite its records and read its keys: \
         run the agent as another user and pass --allow-uid with its uid, or pass --allow-own-uid"
    );
    store::ensure_records(&config.records, own)?;
    let store_meta = fs::symlink_metadata(&config.store).with_context(|| format!("store folder {}", config.store.display()))?;
    ensure!(store_meta.is_dir(), "store folder {} is not a folder", config.store.display());
    ensure_owned(&config.store, &store_meta, own, "store folder")?;
    let gate = gate(&config, own)?;
    let shared = uids.iter().any(|uid| *uid != own);
    let listener = bind(&config.socket, own, shared).await?;
    info!(
        socket = %config.socket.display(),
        ?uids,
        network = config.tokens.network.as_str(),
        host_role = %config.tokens.host_role,
        rings = ?config.tokens.ring,
        "operational signer listening"
    );
    let service = OperationalSignerServer::new(Service::new(gate, config.tokens.clone(), uids.clone()))
        .max_decoding_message_size(MAX_SIGN_REQUEST_BYTES)
        .max_encoding_message_size(MAX_RESPONSE_BYTES);
    let backend = agent_store::dir::DirStore::open(config.store.clone()).map_err(|e| anyhow!("agent store: {e}"))?;
    let store = AgentStoreServer::new(StoreService::new(backend, crate::store_admit::TokenAuthorize::new(config.records.clone(), own, config.tokens.clone())))
        .max_decoding_message_size(agent_store::client::MAX_MESSAGE)
        .max_encoding_message_size(agent_store::client::MAX_MESSAGE);
    let slots = slots(MAX_CONNECTIONS)?;
    let incoming = UnixListenerStream::new(listener).filter_map(move |accepted| admit(accepted, &uids, &slots));
    let served = tonic::transport::Server::builder()
        .timeout(REQUEST_TIMEOUT)
        .concurrency_limit_per_connection(STREAMS_PER_CONNECTION)
        .add_service(service)
        .add_service(store)
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await;
    let removed = fs::remove_file(&config.socket);
    served.map_err(|e| anyhow!("signer server: {e}"))?;
    removed.with_context(|| format!("remove {}", config.socket.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn connections_are_let_in_by_uid_and_while_a_slot_is_free() {
        let own = own_uid().unwrap();
        let slots = slots(1).unwrap();
        let (stranger, _s) = UnixStream::pair().unwrap();
        assert!(admit(Ok(stranger), &[own.wrapping_add(1)], &slots).is_none(), "another uid is closed");
        assert!(matches!(admit(Err(io::Error::other("accept")), &[own], &slots), Some(Err(_))));
        let (first, _f) = UnixStream::pair().unwrap();
        let first = admit(Ok(first), &[own], &slots);
        assert!(matches!(first, Some(Ok(_))));
        let (second, _s2) = UnixStream::pair().unwrap();
        assert!(admit(Ok(second), &[own], &slots).is_none(), "no slot is free");
        drop(first);
        let (third, _t) = UnixStream::pair().unwrap();
        assert!(matches!(admit(Ok(third), &[own], &slots), Some(Ok(_))), "the slot frees on close");
    }
}
