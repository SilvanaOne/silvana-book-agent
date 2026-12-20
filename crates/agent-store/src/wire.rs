//! The store's messages on the signer socket, both ways.

use orderbook_proto::signer as proto;

use crate::error::{Result, StoreCode, StoreError};
use crate::names::{Holder, LeaseName, Scope, StateKey, Version};
#[cfg(feature = "grpc-server")]
use crate::store::Level;
use crate::store::{AgentConfig, Expect, Item, Lease, LogEvent};

pub(crate) fn scope_to(scope: &Scope) -> proto::StoreScope {
    proto::StoreScope { network: scope.network().to_string(), party: scope.party().to_string() }
}

#[cfg(feature = "grpc-server")]
pub(crate) fn scope_from(scope: Option<&proto::StoreScope>) -> Result<Scope> {
    let scope = scope.ok_or_else(|| StoreError::malformed("no scope"))?;
    Scope::new(&scope.network, &scope.party)
}

pub(crate) fn lease_to(lease: &Lease) -> proto::StoreLease {
    proto::StoreLease {
        name: lease.name.as_str().to_string(),
        instance: lease.holder.instance().to_string(),
        boot: lease.holder.boot().to_string(),
        generation: lease.generation,
        expires_ms: lease.expires_ms,
    }
}

pub(crate) fn lease_from(lease: Option<&proto::StoreLease>) -> Result<Lease> {
    let lease = lease.ok_or_else(|| StoreError::malformed("no lease"))?;
    Ok(Lease {
        name: LeaseName::new(&lease.name)?,
        holder: Holder::new(&lease.instance, &lease.boot)?,
        generation: lease.generation,
        expires_ms: lease.expires_ms,
    })
}

pub(crate) fn expect_to(expect: &Expect) -> (i32, String) {
    match expect {
        Expect::Any => (proto::StoreExpectation::Any as i32, String::new()),
        Expect::Absent => (proto::StoreExpectation::Absent as i32, String::new()),
        Expect::Version(v) => (proto::StoreExpectation::Version as i32, v.as_str().to_string()),
    }
}

#[cfg(feature = "grpc-server")]
pub(crate) fn expect_from(expect: i32, version: &str) -> Result<Expect> {
    match proto::StoreExpectation::try_from(expect) {
        Ok(proto::StoreExpectation::Any) if version.is_empty() => Ok(Expect::Any),
        Ok(proto::StoreExpectation::Absent) if version.is_empty() => Ok(Expect::Absent),
        Ok(proto::StoreExpectation::Version) => Ok(Expect::Version(Version::new(version)?)),
        _ => Err(StoreError::malformed("expectation")),
    }
}

#[cfg(feature = "grpc-server")]
pub(crate) fn config_to(config: &AgentConfig) -> proto::StoreConfig {
    proto::StoreConfig {
        env: config.env.iter().map(|(name, value)| proto::StoreEnvEntry { name: name.clone(), value: value.clone() }).collect(),
        agent_toml: config.agent_toml.clone(),
        version: config.version.as_str().to_string(),
    }
}

pub(crate) fn config_from(config: proto::StoreConfig) -> Result<AgentConfig> {
    let config = AgentConfig {
        env: config.env.into_iter().map(|e| (e.name, e.value)).collect(),
        agent_toml: config.agent_toml,
        version: Version::new(&config.version)?,
    };
    crate::store::check_config(&config)?;
    Ok(config)
}

pub(crate) fn item_from(item: proto::StoreItem) -> Result<Item> {
    Ok(Item { value: item.value, version: Version::new(&item.version)? })
}

pub(crate) fn keys_from(keys: Vec<String>) -> Result<Vec<StateKey>> {
    if keys.len() > crate::MAX_LIST {
        return Err(StoreError::too_large("list"));
    }
    keys.iter().map(|k| StateKey::new(k)).collect()
}

pub(crate) fn event_to(e: &LogEvent) -> proto::StoreLogEvent {
    proto::StoreLogEvent { unix_ms: e.unix_ms, level: e.level.as_str().to_string(), target: e.target.clone(), line: e.line.clone() }
}

#[cfg(feature = "grpc-server")]
pub(crate) fn event_from(e: proto::StoreLogEvent) -> Result<LogEvent> {
    let level = Level::parse(&e.level).ok_or_else(|| StoreError::malformed("log level"))?;
    Ok(LogEvent { unix_ms: e.unix_ms, level, target: e.target, line: e.line })
}

#[cfg(feature = "grpc-server")]
pub(crate) fn refused(e: &StoreError) -> proto::StoreRefused {
    proto::StoreRefused { code: e.code().as_u32() }
}

pub(crate) fn refusal(r: &proto::StoreRefused) -> StoreError {
    let code = StoreCode::from_u32(r.code).unwrap_or(StoreCode::Internal);
    StoreError::new(code, format!("the store refused ({code})"))
}
