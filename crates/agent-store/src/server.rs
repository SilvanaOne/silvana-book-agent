//! The store's service on a signer's socket: the signer's side, over any backend. The signer's
//! clock times leases; only codes leave, the reasons go to the signer's log.

use std::time::{SystemTime, UNIX_EPOCH};

use orderbook_proto::signer as proto;
use orderbook_proto::signer::agent_store_server::AgentStore;
use tonic::{Request, Response, Status};

use crate::error::{Result, StoreCode, StoreError};
use crate::names::{Holder, LeaseName, Scope, StateKey};
use crate::store::{ConfigSource, LeaseStore, LogSink, StateStore};
use crate::wire::{config_to, event_from, expect_from, lease_from, lease_to, refused, scope_from};

pub use orderbook_proto::signer::agent_store_server::AgentStoreServer;

/// Which scopes this signer serves; anything else is `Denied`.
pub trait Admit: Send + Sync + 'static {
    fn admits(&self, scope: &Scope) -> impl Future<Output = bool> + Send;
}

/// The service over a backend that keeps config, state, leases and logs.
pub struct StoreService<B, A> {
    backend: B,
    admit: A,
}

impl<B, A> StoreService<B, A> {
    pub fn new(backend: B, admit: A) -> Self {
        Self { backend, admit }
    }
}

fn now_ms() -> Result<i64> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|d| i64::try_from(d.as_millis()).ok())
        .ok_or_else(|| StoreError::new(StoreCode::Internal, "the signer's clock"))
}

fn refuse(call: &'static str, e: &StoreError) -> proto::StoreRefused {
    match e.code() {
        StoreCode::Conflict | StoreCode::LeaseHeld | StoreCode::NotFound => {
            tracing::debug!(target: "agent_store", call, code = %e.code(), reason = e.reason(), "store call refused");
        }
        _ => tracing::warn!(target: "agent_store", call, code = %e.code(), reason = e.reason(), "store call refused"),
    }
    refused(e)
}

impl<B, A: Admit> StoreService<B, A> {
    async fn scope(&self, scope: Option<&proto::StoreScope>) -> Result<Scope> {
        let scope = scope_from(scope)?;
        if self.admit.admits(&scope).await {
            Ok(scope)
        } else {
            Err(StoreError::new(StoreCode::Denied, "a scope this signer does not serve"))
        }
    }
}

#[tonic::async_trait]
impl<B, A> AgentStore for StoreService<B, A>
where
    B: StateStore + LeaseStore + ConfigSource + LogSink + 'static,
    A: Admit,
{
    async fn get_config(&self, request: Request<proto::GetConfigRequest>) -> std::result::Result<Response<proto::GetConfigResponse>, Status> {
        use proto::get_config_response::Result as R;
        let r = request.into_inner();
        let result = match self.scope(r.scope.as_ref()).await {
            Ok(scope) => self.backend.config(&scope).await,
            Err(e) => Err(e),
        };
        let result = match result {
            Ok(config) => R::Config(config_to(&config)),
            Err(e) => R::Refused(refuse("get_config", &e)),
        };
        Ok(Response::new(proto::GetConfigResponse { result: Some(result) }))
    }

    async fn get_state(&self, request: Request<proto::GetStateRequest>) -> std::result::Result<Response<proto::GetStateResponse>, Status> {
        use proto::get_state_response::Result as R;
        let r = request.into_inner();
        let result = async {
            let scope = self.scope(r.scope.as_ref()).await?;
            let key = StateKey::new(&r.key)?;
            self.backend.get(&scope, &key).await
        }
        .await;
        let result = match result {
            Ok(Some(item)) => R::Item(proto::StoreItem { value: item.value, version: item.version.as_str().to_string() }),
            Ok(None) => R::Absent(proto::StoreDone {}),
            Err(e) => R::Refused(refuse("get_state", &e)),
        };
        Ok(Response::new(proto::GetStateResponse { result: Some(result) }))
    }

    async fn put_state(&self, request: Request<proto::PutStateRequest>) -> std::result::Result<Response<proto::PutStateResponse>, Status> {
        use proto::put_state_response::Result as R;
        let r = request.into_inner();
        let result = async {
            let scope = self.scope(r.scope.as_ref()).await?;
            let lease = lease_from(r.lease.as_ref())?;
            let key = StateKey::new(&r.key)?;
            let expect = expect_from(r.expect, &r.expect_version)?;
            self.backend.put(&scope, &lease, &key, &r.value, &expect).await
        }
        .await;
        let result = match result {
            Ok(version) => R::Version(version.as_str().to_string()),
            Err(e) => R::Refused(refuse("put_state", &e)),
        };
        Ok(Response::new(proto::PutStateResponse { result: Some(result) }))
    }

    async fn delete_state(&self, request: Request<proto::DeleteStateRequest>) -> std::result::Result<Response<proto::DeleteStateResponse>, Status> {
        use proto::delete_state_response::Result as R;
        let r = request.into_inner();
        let result = async {
            let scope = self.scope(r.scope.as_ref()).await?;
            let lease = lease_from(r.lease.as_ref())?;
            let key = StateKey::new(&r.key)?;
            let expect = expect_from(r.expect, &r.expect_version)?;
            self.backend.delete(&scope, &lease, &key, &expect).await
        }
        .await;
        let result = match result {
            Ok(()) => R::Done(proto::StoreDone {}),
            Err(e) => R::Refused(refuse("delete_state", &e)),
        };
        Ok(Response::new(proto::DeleteStateResponse { result: Some(result) }))
    }

    async fn list_state(&self, request: Request<proto::ListStateRequest>) -> std::result::Result<Response<proto::ListStateResponse>, Status> {
        use proto::list_state_response::Result as R;
        let r = request.into_inner();
        let result = async {
            let scope = self.scope(r.scope.as_ref()).await?;
            self.backend.list(&scope, &r.prefix).await
        }
        .await;
        let result = match result {
            Ok(keys) => R::Keys(proto::StoreKeys { keys: keys.iter().map(|k| k.as_str().to_string()).collect() }),
            Err(e) => R::Refused(refuse("list_state", &e)),
        };
        Ok(Response::new(proto::ListStateResponse { result: Some(result) }))
    }

    async fn acquire_lease(&self, request: Request<proto::AcquireLeaseRequest>) -> std::result::Result<Response<proto::LeaseResponse>, Status> {
        let r = request.into_inner();
        let result = async {
            let scope = self.scope(r.scope.as_ref()).await?;
            let name = LeaseName::new(&r.name)?;
            let holder = Holder::new(&r.instance, &r.boot)?;
            self.backend.acquire(&scope, &name, &holder, now_ms()?, r.ttl_ms).await
        }
        .await;
        Ok(Response::new(lease_response("acquire_lease", result)))
    }

    async fn renew_lease(&self, request: Request<proto::RenewLeaseRequest>) -> std::result::Result<Response<proto::LeaseResponse>, Status> {
        let r = request.into_inner();
        let result = async {
            let scope = self.scope(r.scope.as_ref()).await?;
            let lease = lease_from(r.lease.as_ref())?;
            self.backend.renew(&scope, &lease, now_ms()?, r.ttl_ms).await
        }
        .await;
        Ok(Response::new(lease_response("renew_lease", result)))
    }

    async fn release_lease(&self, request: Request<proto::ReleaseLeaseRequest>) -> std::result::Result<Response<proto::ReleaseLeaseResponse>, Status> {
        use proto::release_lease_response::Result as R;
        let r = request.into_inner();
        let result = async {
            let scope = self.scope(r.scope.as_ref()).await?;
            let lease = lease_from(r.lease.as_ref())?;
            self.backend.release(&scope, &lease).await
        }
        .await;
        let result = match result {
            Ok(()) => R::Done(proto::StoreDone {}),
            Err(e) => R::Refused(refuse("release_lease", &e)),
        };
        Ok(Response::new(proto::ReleaseLeaseResponse { result: Some(result) }))
    }

    async fn append_logs(&self, request: Request<proto::AppendLogsRequest>) -> std::result::Result<Response<proto::AppendLogsResponse>, Status> {
        use proto::append_logs_response::Result as R;
        let r = request.into_inner();
        let result = async {
            let scope = self.scope(r.scope.as_ref()).await?;
            if r.events.len() > crate::MAX_LOG_EVENTS {
                return Err(StoreError::too_large("log batch events"));
            }
            let events = r.events.into_iter().map(event_from).collect::<Result<Vec<_>>>()?;
            self.backend.append(&scope, &events).await
        }
        .await;
        let result = match result {
            Ok(()) => R::Done(proto::StoreDone {}),
            Err(e) => R::Refused(refuse("append_logs", &e)),
        };
        Ok(Response::new(proto::AppendLogsResponse { result: Some(result) }))
    }
}

fn lease_response(call: &'static str, result: Result<crate::Lease>) -> proto::LeaseResponse {
    use proto::lease_response::Result as R;
    let result = match result {
        Ok(lease) => R::Lease(lease_to(&lease)),
        Err(e) => R::Refused(refuse(call, &e)),
    };
    proto::LeaseResponse { result: Some(result) }
}
