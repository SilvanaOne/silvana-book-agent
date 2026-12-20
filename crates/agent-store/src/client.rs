//! The store through the signer's socket: the agent's side. Every call is bounded.

use std::time::Duration;

use orderbook_proto::signer as proto;
use orderbook_proto::signer::agent_store_client::AgentStoreClient;
use tonic::transport::Channel;

use crate::error::{Result, StoreCode, StoreError};
use crate::names::{Holder, LeaseName, Scope, StateKey};
use crate::store::{
    AgentConfig, ConfigSource, Expect, Item, Lease, LeaseStore, LogEvent, LogSink, StateStore, check_batch, check_value,
};
use crate::wire::{
    config_from, event_to, expect_to, item_from, keys_from, lease_from, lease_to, refusal, scope_to,
};

/// How long one call may take before it counts as `Unavailable`.
pub const CALL_TIMEOUT: Duration = Duration::from_secs(5);
/// The largest message either way: a value at its limit, with room for the rest.
pub const MAX_MESSAGE: usize = 4 * 1024 * 1024;

/// The store a signer keeps for its agents, reached over the signer's channel.
#[derive(Clone)]
pub struct SignerStore {
    channel: Channel,
    timeout: Duration,
}

impl SignerStore {
    pub fn new(channel: Channel) -> Self {
        Self { channel, timeout: CALL_TIMEOUT }
    }

    pub fn with_timeout(self, timeout: Duration) -> Self {
        Self { timeout, ..self }
    }

    fn client(&self) -> AgentStoreClient<Channel> {
        AgentStoreClient::new(self.channel.clone())
            .max_decoding_message_size(MAX_MESSAGE)
            .max_encoding_message_size(MAX_MESSAGE)
    }
}

fn status_error(status: &tonic::Status) -> StoreError {
    use tonic::Code;
    let code = match status.code() {
        Code::Unavailable | Code::DeadlineExceeded | Code::Cancelled | Code::ResourceExhausted | Code::Aborted | Code::Unknown => {
            StoreCode::Unavailable
        }
        _ => StoreCode::Internal,
    };
    StoreError::new(code, format!("the signer failed ({:?})", status.code()))
}

async fn bounded<T>(
    timeout: Duration,
    call: impl Future<Output = std::result::Result<tonic::Response<T>, tonic::Status>>,
) -> Result<T> {
    match tokio::time::timeout(timeout, call).await {
        Err(_) => Err(StoreError::new(StoreCode::Unavailable, "the signer did not answer in time")),
        Ok(Err(status)) => Err(status_error(&status)),
        Ok(Ok(response)) => Ok(response.into_inner()),
    }
}

fn empty() -> StoreError {
    StoreError::new(StoreCode::Internal, "an empty answer")
}

fn done<T>(result: Option<T>, refused: impl FnOnce(T) -> Option<proto::StoreRefused>) -> Result<()> {
    match result {
        None => Err(empty()),
        Some(r) => match refused(r) {
            Some(r) => Err(refusal(&r)),
            None => Ok(()),
        },
    }
}

impl StateStore for SignerStore {
    async fn get(&self, scope: &Scope, key: &StateKey) -> Result<Option<Item>> {
        use proto::get_state_response::Result as R;
        let request = proto::GetStateRequest { scope: Some(scope_to(scope)), key: key.as_str().to_string() };
        let mut client = self.client();
        match bounded(self.timeout, client.get_state(request)).await?.result {
            Some(R::Item(item)) => item_from(item).map(Some),
            Some(R::Absent(_)) => Ok(None),
            Some(R::Refused(r)) => Err(refusal(&r)),
            None => Err(empty()),
        }
    }

    async fn put(&self, scope: &Scope, lease: &Lease, key: &StateKey, value: &[u8], expect: &Expect) -> Result<crate::Version> {
        use proto::put_state_response::Result as R;
        check_value(value)?;
        let (expect, expect_version) = expect_to(expect);
        let request = proto::PutStateRequest {
            scope: Some(scope_to(scope)),
            lease: Some(lease_to(lease)),
            key: key.as_str().to_string(),
            value: value.to_vec(),
            expect,
            expect_version,
        };
        let mut client = self.client();
        match bounded(self.timeout, client.put_state(request)).await?.result {
            Some(R::Version(v)) => crate::Version::new(&v),
            Some(R::Refused(r)) => Err(refusal(&r)),
            None => Err(empty()),
        }
    }

    async fn delete(&self, scope: &Scope, lease: &Lease, key: &StateKey, expect: &Expect) -> Result<()> {
        use proto::delete_state_response::Result as R;
        let (expect, expect_version) = expect_to(expect);
        let request = proto::DeleteStateRequest {
            scope: Some(scope_to(scope)),
            lease: Some(lease_to(lease)),
            key: key.as_str().to_string(),
            expect,
            expect_version,
        };
        let mut client = self.client();
        let result = bounded(self.timeout, client.delete_state(request)).await?.result;
        done(result, |r| match r {
            R::Done(_) => None,
            R::Refused(r) => Some(r),
        })
    }

    async fn list(&self, scope: &Scope, prefix: &str) -> Result<Vec<StateKey>> {
        use proto::list_state_response::Result as R;
        crate::names::check_prefix(prefix)?;
        let request = proto::ListStateRequest { scope: Some(scope_to(scope)), prefix: prefix.to_string() };
        let mut client = self.client();
        match bounded(self.timeout, client.list_state(request)).await?.result {
            Some(R::Keys(keys)) => keys_from(keys.keys),
            Some(R::Refused(r)) => Err(refusal(&r)),
            None => Err(empty()),
        }
    }
}

fn lease_answer(result: Option<proto::lease_response::Result>) -> Result<Lease> {
    use proto::lease_response::Result as R;
    match result {
        Some(R::Lease(lease)) => lease_from(Some(&lease)),
        Some(R::Refused(r)) => Err(refusal(&r)),
        None => Err(empty()),
    }
}

/// The signer times leases with its own clock; the times given here are not sent.
impl LeaseStore for SignerStore {
    async fn acquire(&self, scope: &Scope, name: &LeaseName, holder: &Holder, _now_ms: i64, ttl_ms: i64) -> Result<Lease> {
        let request = proto::AcquireLeaseRequest {
            scope: Some(scope_to(scope)),
            name: name.as_str().to_string(),
            instance: holder.instance().to_string(),
            boot: holder.boot().to_string(),
            ttl_ms,
        };
        let mut client = self.client();
        lease_answer(bounded(self.timeout, client.acquire_lease(request)).await?.result)
    }

    async fn renew(&self, scope: &Scope, lease: &Lease, _now_ms: i64, ttl_ms: i64) -> Result<Lease> {
        let request = proto::RenewLeaseRequest { scope: Some(scope_to(scope)), lease: Some(lease_to(lease)), ttl_ms };
        let mut client = self.client();
        lease_answer(bounded(self.timeout, client.renew_lease(request)).await?.result)
    }

    async fn release(&self, scope: &Scope, lease: &Lease) -> Result<()> {
        use proto::release_lease_response::Result as R;
        let request = proto::ReleaseLeaseRequest { scope: Some(scope_to(scope)), lease: Some(lease_to(lease)) };
        let mut client = self.client();
        let result = bounded(self.timeout, client.release_lease(request)).await?.result;
        done(result, |r| match r {
            R::Done(_) => None,
            R::Refused(r) => Some(r),
        })
    }
}

impl ConfigSource for SignerStore {
    async fn config(&self, scope: &Scope) -> Result<AgentConfig> {
        use proto::get_config_response::Result as R;
        let request = proto::GetConfigRequest { scope: Some(scope_to(scope)) };
        let mut client = self.client();
        match bounded(self.timeout, client.get_config(request)).await?.result {
            Some(R::Config(config)) => config_from(config),
            Some(R::Refused(r)) => Err(refusal(&r)),
            None => Err(empty()),
        }
    }
}

impl LogSink for SignerStore {
    async fn append(&self, scope: &Scope, events: &[LogEvent]) -> Result<()> {
        use proto::append_logs_response::Result as R;
        check_batch(events)?;
        let request = proto::AppendLogsRequest { scope: Some(scope_to(scope)), events: events.iter().map(event_to).collect() };
        let mut client = self.client();
        let result = bounded(self.timeout, client.append_logs(request)).await?.result;
        done(result, |r| match r {
            R::Done(_) => None,
            R::Refused(r) => Some(r),
        })
    }
}
