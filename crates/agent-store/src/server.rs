//! The store's service on a signer's socket: the signer's side, over any backend, or relayed raw
//! to a service elsewhere. The serving side's clock times leases; only codes leave.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use orderbook_proto::signer as proto;
use orderbook_proto::signer::agent_store_server::AgentStore;
use prost::Message as _;
use tonic::{Request, Response, Status};

use crate::error::{Result, StoreCode, StoreError};
use crate::names::{Holder, LeaseName, Scope, StateKey, check_prefix};
use crate::store::{ConfigSource, Lease, LeaseStore, LogSink, StateStore, check_batch, check_value};
use crate::wire::{config_to, event_from, expect_from, lease_from, lease_to, refused, scope_from};

pub use orderbook_proto::signer::agent_store_server::AgentStoreServer;

/// How long the token check and the backend may take for one call.
const SERVE_LIMIT: Duration = Duration::from_secs(6);
/// How long a relay may take: past its own bound, under the agent's.
const RELAY_LIMIT: Duration = Duration::from_secs(7);

async fn bounded<T>(work: impl Future<Output = Result<T>>) -> Result<T> {
    tokio::time::timeout(SERVE_LIMIT, work)
        .await
        .unwrap_or_else(|_| Err(StoreError::new(StoreCode::Unavailable, "the store did not answer in time")))
}

/// Who may use which scope. `bearer` is the token from `authorization: Bearer`, if one came.
pub trait Authorize: Send + Sync + 'static {
    /// `Unauthenticated` without a token it accepts, `Denied` for a scope the token does not grant.
    fn authorize(&self, bearer: Option<&str>, scope: &Scope) -> impl Future<Output = Result<()>> + Send;
    /// The token's own scope, for an agent that starts knowing only its token.
    fn own_scope(&self, bearer: Option<&str>) -> impl Future<Output = Result<Scope>> + Send;
}

/// The store's calls, by the names a relay carries them under.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreMethod {
    GetConfig,
    GetState,
    PutState,
    DeleteState,
    ListState,
    AcquireLease,
    RenewLease,
    ReleaseLease,
    AppendLogs,
}

impl StoreMethod {
    pub const ALL: [Self; 9] = [
        Self::GetConfig,
        Self::GetState,
        Self::PutState,
        Self::DeleteState,
        Self::ListState,
        Self::AcquireLease,
        Self::RenewLease,
        Self::ReleaseLease,
        Self::AppendLogs,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::GetConfig => "store.get_config",
            Self::GetState => "store.get_state",
            Self::PutState => "store.put_state",
            Self::DeleteState => "store.delete_state",
            Self::ListState => "store.list_state",
            Self::AcquireLease => "store.acquire_lease",
            Self::RenewLease => "store.renew_lease",
            Self::ReleaseLease => "store.release_lease",
            Self::AppendLogs => "store.append_logs",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|m| m.as_str() == name)
    }
}

/// The token after `Bearer `, if the request carries one a header can hold.
fn bearer<T>(request: &Request<T>) -> Option<String> {
    let value = request.metadata().get("authorization")?.to_str().ok()?;
    let token = value.strip_prefix("Bearer ")?;
    (!token.is_empty() && token.len() <= crate::client::MAX_BEARER).then(|| token.to_string())
}

fn now_ms() -> Result<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .ok_or_else(|| StoreError::new(StoreCode::Internal, "the store's clock"))
}

fn refuse(call: StoreMethod, e: &StoreError) -> proto::StoreRefused {
    let call = call.as_str();
    match e.code() {
        StoreCode::Conflict | StoreCode::LeaseHeld | StoreCode::NotFound => {
            tracing::debug!(target: "agent_store", call, code = %e.code(), reason = e.reason(), "store call refused");
        }
        _ => tracing::warn!(target: "agent_store", call, code = %e.code(), reason = e.reason(), "store call refused"),
    }
    refused(e)
}

/// The service over a backend that keeps config, state, leases and logs.
pub struct StoreService<B, A> {
    backend: B,
    auth: A,
}

impl<B, A> StoreService<B, A> {
    pub fn new(backend: B, auth: A) -> Self {
        Self { backend, auth }
    }
}

impl<B, A> StoreService<B, A>
where
    B: StateStore + LeaseStore + ConfigSource + LogSink + 'static,
    A: Authorize,
{
    async fn scope(&self, bearer: Option<&str>, scope: Option<&proto::StoreScope>) -> Result<Scope> {
        let scope = scope_from(scope)?;
        self.auth.authorize(bearer, &scope).await?;
        Ok(scope)
    }

    pub async fn handle_get_config(&self, bearer: Option<&str>, r: proto::GetConfigRequest) -> proto::GetConfigResponse {
        use proto::get_config_response::Result as R;
        let result = bounded(async {
            let scope = match r.scope.as_ref() {
                Some(_) => self.scope(bearer, r.scope.as_ref()).await?,
                None => self.auth.own_scope(bearer).await?,
            };
            self.backend.config(&scope).await
        })
        .await;
        let result = match result {
            Ok(config) => R::Config(config_to(&config)),
            Err(e) => R::Refused(refuse(StoreMethod::GetConfig, &e)),
        };
        proto::GetConfigResponse { result: Some(result) }
    }

    pub async fn handle_get_state(&self, bearer: Option<&str>, r: proto::GetStateRequest) -> proto::GetStateResponse {
        use proto::get_state_response::Result as R;
        let result = bounded(async {
            let scope = self.scope(bearer, r.scope.as_ref()).await?;
            let key = StateKey::new(&r.key)?;
            self.backend.get(&scope, &key).await
        })
        .await;
        let result = match result {
            Ok(Some(item)) => R::Item(proto::StoreItem { value: item.value, version: item.version.as_str().to_string() }),
            Ok(None) => R::Absent(proto::StoreDone {}),
            Err(e) => R::Refused(refuse(StoreMethod::GetState, &e)),
        };
        proto::GetStateResponse { result: Some(result) }
    }

    pub async fn handle_put_state(&self, bearer: Option<&str>, r: proto::PutStateRequest) -> proto::PutStateResponse {
        use proto::put_state_response::Result as R;
        let result = bounded(async {
            let scope = self.scope(bearer, r.scope.as_ref()).await?;
            let lease = lease_from(r.lease.as_ref())?;
            let key = StateKey::new(&r.key)?;
            let expect = expect_from(r.expect, &r.expect_version)?;
            check_value(&r.value)?;
            self.backend.put(&scope, &lease, &key, &r.value, &expect).await
        })
        .await;
        let result = match result {
            Ok(version) => R::Version(version.as_str().to_string()),
            Err(e) => R::Refused(refuse(StoreMethod::PutState, &e)),
        };
        proto::PutStateResponse { result: Some(result) }
    }

    pub async fn handle_delete_state(&self, bearer: Option<&str>, r: proto::DeleteStateRequest) -> proto::DeleteStateResponse {
        use proto::delete_state_response::Result as R;
        let result = bounded(async {
            let scope = self.scope(bearer, r.scope.as_ref()).await?;
            let lease = lease_from(r.lease.as_ref())?;
            let key = StateKey::new(&r.key)?;
            let expect = expect_from(r.expect, &r.expect_version)?;
            self.backend.delete(&scope, &lease, &key, &expect).await
        })
        .await;
        let result = match result {
            Ok(()) => R::Done(proto::StoreDone {}),
            Err(e) => R::Refused(refuse(StoreMethod::DeleteState, &e)),
        };
        proto::DeleteStateResponse { result: Some(result) }
    }

    pub async fn handle_list_state(&self, bearer: Option<&str>, r: proto::ListStateRequest) -> proto::ListStateResponse {
        use proto::list_state_response::Result as R;
        let result = bounded(async {
            let scope = self.scope(bearer, r.scope.as_ref()).await?;
            check_prefix(&r.prefix)?;
            self.backend.list(&scope, &r.prefix).await
        })
        .await;
        let result = match result {
            Ok(keys) => R::Keys(proto::StoreKeys { keys: keys.iter().map(|k| k.as_str().to_string()).collect() }),
            Err(e) => R::Refused(refuse(StoreMethod::ListState, &e)),
        };
        proto::ListStateResponse { result: Some(result) }
    }

    pub async fn handle_acquire_lease(&self, bearer: Option<&str>, r: proto::AcquireLeaseRequest) -> proto::LeaseResponse {
        let result = bounded(async {
            let scope = self.scope(bearer, r.scope.as_ref()).await?;
            let name = LeaseName::new(&r.name)?;
            let holder = Holder::new(&r.instance, &r.boot)?;
            self.backend.acquire(&scope, &name, &holder, now_ms()?, r.ttl_ms).await
        })
        .await;
        lease_response(StoreMethod::AcquireLease, result)
    }

    pub async fn handle_renew_lease(&self, bearer: Option<&str>, r: proto::RenewLeaseRequest) -> proto::LeaseResponse {
        let result = bounded(async {
            let scope = self.scope(bearer, r.scope.as_ref()).await?;
            let lease = lease_from(r.lease.as_ref())?;
            self.backend.renew(&scope, &lease, now_ms()?, r.ttl_ms).await
        })
        .await;
        lease_response(StoreMethod::RenewLease, result)
    }

    pub async fn handle_release_lease(&self, bearer: Option<&str>, r: proto::ReleaseLeaseRequest) -> proto::ReleaseLeaseResponse {
        use proto::release_lease_response::Result as R;
        let result = bounded(async {
            let scope = self.scope(bearer, r.scope.as_ref()).await?;
            let lease = lease_from(r.lease.as_ref())?;
            self.backend.release(&scope, &lease).await
        })
        .await;
        let result = match result {
            Ok(()) => R::Done(proto::StoreDone {}),
            Err(e) => R::Refused(refuse(StoreMethod::ReleaseLease, &e)),
        };
        proto::ReleaseLeaseResponse { result: Some(result) }
    }

    pub async fn handle_append_logs(&self, bearer: Option<&str>, r: proto::AppendLogsRequest) -> proto::AppendLogsResponse {
        use proto::append_logs_response::Result as R;
        let result = bounded(async {
            let scope = self.scope(bearer, r.scope.as_ref()).await?;
            if r.events.len() > crate::MAX_LOG_EVENTS {
                return Err(StoreError::too_large("log batch events"));
            }
            let events = r.events.into_iter().map(event_from).collect::<Result<Vec<_>>>()?;
            check_batch(&events)?;
            self.backend.append(&scope, &events).await
        })
        .await;
        let result = match result {
            Ok(()) => R::Done(proto::StoreDone {}),
            Err(e) => R::Refused(refuse(StoreMethod::AppendLogs, &e)),
        };
        proto::AppendLogsResponse { result: Some(result) }
    }

    /// One call from its raw request, as a relay delivers it: the raw response, or `Malformed`
    /// for a request that does not decode.
    pub async fn dispatch(&self, method: StoreMethod, bearer: Option<&str>, body: &[u8]) -> Result<Vec<u8>> {
        fn decode<M: prost::Message + Default>(body: &[u8]) -> Result<M> {
            M::decode(body).map_err(|_| StoreError::malformed("a request that does not decode"))
        }
        Ok(match method {
            StoreMethod::GetConfig => self.handle_get_config(bearer, decode(body)?).await.encode_to_vec(),
            StoreMethod::GetState => self.handle_get_state(bearer, decode(body)?).await.encode_to_vec(),
            StoreMethod::PutState => self.handle_put_state(bearer, decode(body)?).await.encode_to_vec(),
            StoreMethod::DeleteState => self.handle_delete_state(bearer, decode(body)?).await.encode_to_vec(),
            StoreMethod::ListState => self.handle_list_state(bearer, decode(body)?).await.encode_to_vec(),
            StoreMethod::AcquireLease => self.handle_acquire_lease(bearer, decode(body)?).await.encode_to_vec(),
            StoreMethod::RenewLease => self.handle_renew_lease(bearer, decode(body)?).await.encode_to_vec(),
            StoreMethod::ReleaseLease => self.handle_release_lease(bearer, decode(body)?).await.encode_to_vec(),
            StoreMethod::AppendLogs => self.handle_append_logs(bearer, decode(body)?).await.encode_to_vec(),
        })
    }
}

fn lease_response(call: StoreMethod, result: Result<Lease>) -> proto::LeaseResponse {
    use proto::lease_response::Result as R;
    let result = match result {
        Ok(lease) => R::Lease(lease_to(&lease)),
        Err(e) => R::Refused(refuse(call, &e)),
    };
    proto::LeaseResponse { result: Some(result) }
}

#[tonic::async_trait]
impl<B, A> AgentStore for StoreService<B, A>
where
    B: StateStore + LeaseStore + ConfigSource + LogSink + 'static,
    A: Authorize,
{
    async fn get_config(&self, request: Request<proto::GetConfigRequest>) -> std::result::Result<Response<proto::GetConfigResponse>, Status> {
        let bearer = bearer(&request);
        Ok(Response::new(self.handle_get_config(bearer.as_deref(), request.into_inner()).await))
    }

    async fn get_state(&self, request: Request<proto::GetStateRequest>) -> std::result::Result<Response<proto::GetStateResponse>, Status> {
        let bearer = bearer(&request);
        Ok(Response::new(self.handle_get_state(bearer.as_deref(), request.into_inner()).await))
    }

    async fn put_state(&self, request: Request<proto::PutStateRequest>) -> std::result::Result<Response<proto::PutStateResponse>, Status> {
        let bearer = bearer(&request);
        Ok(Response::new(self.handle_put_state(bearer.as_deref(), request.into_inner()).await))
    }

    async fn delete_state(&self, request: Request<proto::DeleteStateRequest>) -> std::result::Result<Response<proto::DeleteStateResponse>, Status> {
        let bearer = bearer(&request);
        Ok(Response::new(self.handle_delete_state(bearer.as_deref(), request.into_inner()).await))
    }

    async fn list_state(&self, request: Request<proto::ListStateRequest>) -> std::result::Result<Response<proto::ListStateResponse>, Status> {
        let bearer = bearer(&request);
        Ok(Response::new(self.handle_list_state(bearer.as_deref(), request.into_inner()).await))
    }

    async fn acquire_lease(&self, request: Request<proto::AcquireLeaseRequest>) -> std::result::Result<Response<proto::LeaseResponse>, Status> {
        let bearer = bearer(&request);
        Ok(Response::new(self.handle_acquire_lease(bearer.as_deref(), request.into_inner()).await))
    }

    async fn renew_lease(&self, request: Request<proto::RenewLeaseRequest>) -> std::result::Result<Response<proto::LeaseResponse>, Status> {
        let bearer = bearer(&request);
        Ok(Response::new(self.handle_renew_lease(bearer.as_deref(), request.into_inner()).await))
    }

    async fn release_lease(&self, request: Request<proto::ReleaseLeaseRequest>) -> std::result::Result<Response<proto::ReleaseLeaseResponse>, Status> {
        let bearer = bearer(&request);
        Ok(Response::new(self.handle_release_lease(bearer.as_deref(), request.into_inner()).await))
    }

    async fn append_logs(&self, request: Request<proto::AppendLogsRequest>) -> std::result::Result<Response<proto::AppendLogsResponse>, Status> {
        let bearer = bearer(&request);
        Ok(Response::new(self.handle_append_logs(bearer.as_deref(), request.into_inner()).await))
    }
}

/// Answers a store call given raw: a service elsewhere, which checks the token itself.
pub trait Relay: Send + Sync + 'static {
    fn call(&self, method: StoreMethod, bearer: Option<&str>, body: Vec<u8>) -> impl Future<Output = Result<Vec<u8>>> + Send;
}

/// The store's service on a socket, each call handed raw to a relay with the caller's token. A
/// relay that fails answers with its code, as a refusal.
pub struct RelayService<R> {
    relay: R,
}

impl<R> RelayService<R> {
    pub fn new(relay: R) -> Self {
        Self { relay }
    }
}

async fn relayed<R: Relay, Q: prost::Message, P: prost::Message + Default>(
    relay: &R,
    method: StoreMethod,
    request: Request<Q>,
    refused: impl FnOnce(proto::StoreRefused) -> P,
) -> std::result::Result<Response<P>, Status> {
    let bearer = bearer(&request);
    let body = request.into_inner().encode_to_vec();
    let code = |code: StoreCode| proto::StoreRefused { code: code.as_u32() };
    let called = tokio::time::timeout(RELAY_LIMIT, relay.call(method, bearer.as_deref(), body))
        .await
        .unwrap_or_else(|_| Err(StoreError::new(StoreCode::Unavailable, "the relay did not answer in time")));
    let reply = match called {
        Ok(bytes) => P::decode(bytes.as_slice()).unwrap_or_else(|_| refused(code(StoreCode::Internal))),
        Err(e) => {
            tracing::warn!(target: "agent_store", call = method.as_str(), code = %e.code(), reason = e.reason(), "store relay failed");
            refused(code(e.code()))
        }
    };
    Ok(Response::new(reply))
}

#[tonic::async_trait]
impl<R: Relay> AgentStore for RelayService<R> {
    async fn get_config(&self, request: Request<proto::GetConfigRequest>) -> std::result::Result<Response<proto::GetConfigResponse>, Status> {
        use proto::get_config_response::Result as R;
        relayed(&self.relay, StoreMethod::GetConfig, request, |r| proto::GetConfigResponse { result: Some(R::Refused(r)) }).await
    }

    async fn get_state(&self, request: Request<proto::GetStateRequest>) -> std::result::Result<Response<proto::GetStateResponse>, Status> {
        use proto::get_state_response::Result as R;
        relayed(&self.relay, StoreMethod::GetState, request, |r| proto::GetStateResponse { result: Some(R::Refused(r)) }).await
    }

    async fn put_state(&self, request: Request<proto::PutStateRequest>) -> std::result::Result<Response<proto::PutStateResponse>, Status> {
        use proto::put_state_response::Result as R;
        relayed(&self.relay, StoreMethod::PutState, request, |r| proto::PutStateResponse { result: Some(R::Refused(r)) }).await
    }

    async fn delete_state(&self, request: Request<proto::DeleteStateRequest>) -> std::result::Result<Response<proto::DeleteStateResponse>, Status> {
        use proto::delete_state_response::Result as R;
        relayed(&self.relay, StoreMethod::DeleteState, request, |r| proto::DeleteStateResponse { result: Some(R::Refused(r)) }).await
    }

    async fn list_state(&self, request: Request<proto::ListStateRequest>) -> std::result::Result<Response<proto::ListStateResponse>, Status> {
        use proto::list_state_response::Result as R;
        relayed(&self.relay, StoreMethod::ListState, request, |r| proto::ListStateResponse { result: Some(R::Refused(r)) }).await
    }

    async fn acquire_lease(&self, request: Request<proto::AcquireLeaseRequest>) -> std::result::Result<Response<proto::LeaseResponse>, Status> {
        use proto::lease_response::Result as R;
        relayed(&self.relay, StoreMethod::AcquireLease, request, |r| proto::LeaseResponse { result: Some(R::Refused(r)) }).await
    }

    async fn renew_lease(&self, request: Request<proto::RenewLeaseRequest>) -> std::result::Result<Response<proto::LeaseResponse>, Status> {
        use proto::lease_response::Result as R;
        relayed(&self.relay, StoreMethod::RenewLease, request, |r| proto::LeaseResponse { result: Some(R::Refused(r)) }).await
    }

    async fn release_lease(&self, request: Request<proto::ReleaseLeaseRequest>) -> std::result::Result<Response<proto::ReleaseLeaseResponse>, Status> {
        use proto::release_lease_response::Result as R;
        relayed(&self.relay, StoreMethod::ReleaseLease, request, |r| proto::ReleaseLeaseResponse { result: Some(R::Refused(r)) }).await
    }

    async fn append_logs(&self, request: Request<proto::AppendLogsRequest>) -> std::result::Result<Response<proto::AppendLogsResponse>, Status> {
        use proto::append_logs_response::Result as R;
        relayed(&self.relay, StoreMethod::AppendLogs, request, |r| proto::AppendLogsResponse { result: Some(R::Refused(r)) }).await
    }
}
