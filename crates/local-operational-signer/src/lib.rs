//! A reference operational signer: the signing gate with keys from files, serving
//! `OperationalSigner` on a Unix socket to the uids it allows. No attestation.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
#![forbid(unsafe_code)]

pub mod keys;
pub mod store;

use std::fs;
use std::future::Future;
use std::os::unix::fs::{FileTypeExt as _, MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};
use orderbook_proto::signer::{self as proto, operational_signer_server::{OperationalSigner, OperationalSignerServer}};
use prost::Message as _;
use signing_gate::gate::{Caller, Gate, NoApprovals, RecordCaller, SystemClock, Timeouts, Trace};
use signing_gate::local::LocalKeys;
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::refusal::{Refusal, RefusalCode};
use signing_gate::request::MAX_SIGN_REQUEST_BYTES;
use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::server::UdsConnectInfo;
use tonic::{Request, Response, Status};
use tracing::{info, warn};

use crate::store::FileStore;

/// The gate the reference signer runs.
pub type LocalGate = Gate<LocalKeys, FileStore, RecordCaller, NoApprovals, SystemClock>;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const STREAMS_PER_CONNECTION: usize = 32;
const MAX_RESPONSE_BYTES: usize = 1024 * 1024;

/// Where the signer listens and what it serves.
#[derive(Clone, Debug)]
pub struct Config {
    pub socket: PathBuf,
    pub records: PathBuf,
    pub keys: PathBuf,
    /// The principal every allowed peer calls as; records name it as their `caller`.
    pub caller: String,
    /// Peers allowed in; empty allows only the signer's own uid.
    pub allow_uids: Vec<u32>,
    pub thresholds: TicketThresholds,
}

/// The gRPC service over one gate.
pub struct Service {
    gate: Arc<LocalGate>,
    caller: String,
    uids: Vec<u32>,
}

impl Service {
    pub fn new(gate: LocalGate, caller: String, uids: Vec<u32>) -> Self {
        Self {
            gate: Arc::new(gate),
            caller,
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
            Some(uid) if self.uids.contains(&uid) => Ok(Caller {
                principal: self.caller.clone(),
                instance: None,
            }),
            _ => {
                warn!(?uid, "a peer outside the allowed uids called");
                Err(status(&Refusal::new(RefusalCode::Caller, "peer uid not allowed")))
            }
        }
    }
}

fn status(refusal: &Refusal) -> Status {
    Status::permission_denied(refusal.to_string())
}

fn log(rpc: &'static str, trace: &Trace) {
    match &trace.refusal {
        Some(refusal) => warn!(
            rpc,
            party = ?trace.party,
            request_id = ?trace.request_id,
            intent = ?trace.intent,
            code = refusal.code.code_name(),
            reason = ?refusal.reason,
            replayed = trace.replayed,
            "refused"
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
            "done"
        ),
    }
}

#[tonic::async_trait]
impl OperationalSigner for Service {
    async fn sign(&self, request: Request<proto::SignRequest>) -> Result<Response<proto::SignResponse>, Status> {
        let caller = self.caller(&request)?;
        let body = request.into_inner().encode_to_vec();
        let (response, trace) = self.gate.sign(&caller, &body).await;
        log("sign", &trace);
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
        let (response, trace) = self.gate.submit_ceremony(&caller, request.get_ref()).await;
        log("submit_ceremony", &trace);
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

/// Binds `path` with mode 0660, replacing a stale socket no one answers on.
pub fn bind(path: &Path) -> Result<UnixListener> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        if !meta.file_type().is_socket() {
            bail!("{} exists and is not a socket", path.display());
        }
        if std::os::unix::net::UnixStream::connect(path).is_ok() {
            bail!("another signer answers on {}", path.display());
        }
        fs::remove_file(path).with_context(|| format!("stale socket {}", path.display()))?;
    }
    let listener = UnixListener::bind(path).with_context(|| format!("bind {}", path.display()))?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o660))
        .with_context(|| format!("socket mode of {}", path.display()))?;
    Ok(listener)
}

/// The gate over `config`'s keys and records.
pub fn gate(config: &Config) -> Result<LocalGate> {
    Ok(Gate {
        keys: keys::load(&config.keys)?,
        store: FileStore::new(config.records.clone()),
        auth: RecordCaller,
        approvals: NoApprovals,
        clock: SystemClock,
        timeouts: Timeouts::default(),
        thresholds: config.thresholds.clone(),
    })
}

/// Serves until `shutdown` resolves, then removes the socket.
pub async fn serve(config: Config, shutdown: impl Future<Output = ()> + Send) -> Result<()> {
    let gate = gate(&config)?;
    let listener = bind(&config.socket)?;
    let own_uid = fs::metadata(&config.socket)?.uid();
    let uids = if config.allow_uids.is_empty() {
        vec![own_uid]
    } else {
        config.allow_uids.clone()
    };
    info!(socket = %config.socket.display(), ?uids, caller = ?config.caller, "operational signer listening");
    let service = OperationalSignerServer::new(Service::new(gate, config.caller.clone(), uids))
        .max_decoding_message_size(MAX_SIGN_REQUEST_BYTES)
        .max_encoding_message_size(MAX_RESPONSE_BYTES);
    let served = tonic::transport::Server::builder()
        .timeout(REQUEST_TIMEOUT)
        .concurrency_limit_per_connection(STREAMS_PER_CONNECTION)
        .add_service(service)
        .serve_with_incoming_shutdown(UnixListenerStream::new(listener), shutdown)
        .await;
    let removed = fs::remove_file(&config.socket);
    served.map_err(|e| anyhow!("signer server: {e}"))?;
    removed.with_context(|| format!("remove {}", config.socket.display()))
}
