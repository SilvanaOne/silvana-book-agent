//! The store through a real Unix socket: the agent's client against a signer's service.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]
#![allow(clippy::disallowed_methods, reason = "a test that fails only stops the test")]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use agent_store::client::SignerStore;
use agent_store::memory::MemoryStore;
use agent_store::server::{AgentStoreServer, Authorize, Relay, RelayService, StoreMethod, StoreService};
use agent_store::testing::{Caps, Ground, conformance};
use agent_store::{
    AgentConfig, ConfigSource, Holder, LeaseName, LeaseStore, Level, LogEvent, LogSink, Scope, StateKey, StateStore, StoreCode,
    StoreError, Version,
};
use hyper_util::rt::TokioIo;
use tokio::net::{UnixListener, UnixStream};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::{Channel, Endpoint, Server, Uri};
use tower::service_fn;

/// One token, good for devnet only.
struct DevnetToken;

const TOKEN: &str = "eyJ.devnet.token";

impl Authorize for DevnetToken {
    async fn authorize(&self, bearer: Option<&str>, scope: &Scope) -> Result<(), StoreError> {
        match bearer {
            Some(TOKEN) if scope.network() == "devnet" => Ok(()),
            Some(TOKEN) => Err(StoreError::new(StoreCode::Denied, "devnet only")),
            _ => Err(StoreError::new(StoreCode::Unauthenticated, "no such token")),
        }
    }

    async fn own_scope(&self, bearer: Option<&str>) -> Result<Scope, StoreError> {
        match bearer {
            Some(TOKEN) => Ok(Scope::new("devnet", "lp-01::1220ab").unwrap()),
            _ => Err(StoreError::new(StoreCode::Unauthenticated, "no such token")),
        }
    }
}

static N: AtomicU32 = AtomicU32::new(0);

async fn serve(backend: MemoryStore) -> (PathBuf, Channel) {
    let dir = std::env::temp_dir().join(format!("agent-store-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("s.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let service = AgentStoreServer::new(StoreService::new(backend, DevnetToken))
        .max_decoding_message_size(agent_store::client::MAX_MESSAGE)
        .max_encoding_message_size(agent_store::client::MAX_MESSAGE);
    tokio::spawn(Server::builder().add_service(service).serve_with_incoming(UnixListenerStream::new(listener)));
    let path = socket.clone();
    let channel = Endpoint::try_from("http://[::]:50051").unwrap().connect_with_connector_lazy(service_fn(move |_: Uri| {
        let path = path.clone();
        async move { UnixStream::connect(path).await.map(TokioIo::new) }
    }));
    (dir, channel)
}

#[tokio::test]
async fn the_signer_store_passes_the_conformance_suite_through_the_socket() {
    let (dir, channel) = serve(MemoryStore::new()).await;
    let store = SignerStore::new(channel).with_bearer(TOKEN).unwrap();
    let failures = conformance(|| store.clone(), Caps { lease_expiry: false, bulk: false }, &Ground::new("t1").unwrap()).await;
    let _ = std::fs::remove_dir_all(dir);
    assert!(failures.is_empty(), "{failures:#?}");
}

#[tokio::test]
async fn config_logs_and_scopes_cross_the_socket() {
    let backend = MemoryStore::new();
    let devnet = Scope::new("devnet", "lp-01::1220ab").unwrap();
    let config = AgentConfig {
        env: vec![("LOG_LEVEL".into(), "info".into())],
        agent_toml: Some("[agent]\n".into()),
        version: Version::new("7").unwrap(),
    };
    backend.set_config(&devnet, config.clone()).unwrap();
    let (dir, channel) = serve(backend.clone()).await;
    let anonymous = SignerStore::new(channel.clone());
    assert_eq!(anonymous.config(&devnet).await.unwrap_err().code(), StoreCode::Unauthenticated);
    let wrong = SignerStore::new(channel.clone()).with_bearer("another-token").unwrap();
    assert_eq!(wrong.get(&devnet, &StateKey::new("x").unwrap()).await.unwrap_err().code(), StoreCode::Unauthenticated);
    assert_eq!(SignerStore::new(channel.clone()).with_bearer("two words").err().map(|e| e.code()), Some(StoreCode::Malformed));
    assert_eq!(anonymous.own_config().await.unwrap_err().code(), StoreCode::Unauthenticated);
    let store = SignerStore::new(channel).with_bearer(TOKEN).unwrap();
    assert_eq!(store.config(&devnet).await.unwrap(), config);
    assert_eq!(store.own_config().await.unwrap(), config, "the token's own config, asked without a scope");
    let elsewhere = Scope::new("devnet", "lp-02::1220ab").unwrap();
    assert_eq!(store.config(&elsewhere).await.unwrap_err().code(), StoreCode::NotFound);
    let mainnet = Scope::new("mainnet", "lp-01::1220ab").unwrap();
    assert_eq!(store.config(&mainnet).await.unwrap_err().code(), StoreCode::Denied);
    assert_eq!(store.get(&mainnet, &StateKey::new("x").unwrap()).await.unwrap_err().code(), StoreCode::Denied);
    let holder = Holder::new("i-1", "boot-1").unwrap();
    let agent = LeaseName::new("agent").unwrap();
    assert_eq!(store.acquire(&mainnet, &agent, &holder, 0, 60_000).await.unwrap_err().code(), StoreCode::Denied);
    let events = vec![
        LogEvent { unix_ms: 1, level: Level::Warn, target: "agent".into(), line: "{\"m\":\"a\"}".into() },
        LogEvent { unix_ms: 2, level: Level::Info, target: "agent".into(), line: "{\"m\":\"b\"}".into() },
    ];
    store.append(&devnet, &events).await.unwrap();
    assert_eq!(backend.logs(&devnet).unwrap(), events);
    let lease = store.acquire(&devnet, &agent, &holder, 0, 60_000).await.unwrap();
    assert!(lease.expires_ms > 1_700_000_000_000, "the signer's clock times the lease");
    let _ = std::fs::remove_dir_all(dir);
}

/// A relay that answers in process, as a store service elsewhere would.
struct Local(StoreService<MemoryStore, DevnetToken>);

impl Relay for Local {
    async fn call(&self, method: StoreMethod, bearer: Option<&str>, body: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        self.0.dispatch(method, bearer, &body).await
    }
}

/// A relay whose service is down.
struct Down;

impl Relay for Down {
    async fn call(&self, _: StoreMethod, _: Option<&str>, _: Vec<u8>) -> Result<Vec<u8>, StoreError> {
        Err(StoreError::new(StoreCode::Unavailable, "no answer"))
    }
}

async fn serve_relay<R: Relay>(relay: R) -> (PathBuf, Channel) {
    let dir = std::env::temp_dir().join(format!("agent-store-relay-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("s.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let service = AgentStoreServer::new(RelayService::new(relay))
        .max_decoding_message_size(agent_store::client::MAX_MESSAGE)
        .max_encoding_message_size(agent_store::client::MAX_MESSAGE);
    tokio::spawn(Server::builder().add_service(service).serve_with_incoming(UnixListenerStream::new(listener)));
    let path = socket.clone();
    let channel = Endpoint::try_from("http://[::]:50051").unwrap().connect_with_connector_lazy(service_fn(move |_: Uri| {
        let path = path.clone();
        async move { UnixStream::connect(path).await.map(TokioIo::new) }
    }));
    (dir, channel)
}

#[tokio::test]
async fn a_relayed_store_passes_the_suite_with_the_caller_s_token() {
    let (dir, channel) = serve_relay(Local(StoreService::new(MemoryStore::new(), DevnetToken))).await;
    let store = SignerStore::new(channel.clone()).with_bearer(TOKEN).unwrap();
    let failures = conformance(|| store.clone(), Caps { lease_expiry: false, bulk: false }, &Ground::new("t1").unwrap()).await;
    assert!(failures.is_empty(), "{failures:#?}");
    let anonymous = SignerStore::new(channel);
    let scope = Scope::new("devnet", "lp-01::1220ab").unwrap();
    assert_eq!(anonymous.get(&scope, &StateKey::new("x").unwrap()).await.unwrap_err().code(), StoreCode::Unauthenticated, "the token travels with the call");
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn a_relay_that_fails_answers_with_its_code() {
    let (dir, channel) = serve_relay(Down).await;
    let store = SignerStore::new(channel).with_bearer(TOKEN).unwrap();
    let scope = Scope::new("devnet", "lp-01::1220ab").unwrap();
    assert_eq!(store.get(&scope, &StateKey::new("x").unwrap()).await.unwrap_err().code(), StoreCode::Unavailable);
    assert_eq!(store.own_config().await.unwrap_err().code(), StoreCode::Unavailable);
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn dispatch_refuses_bytes_that_do_not_decode() {
    let service = StoreService::new(MemoryStore::new(), DevnetToken);
    let refused = service.dispatch(StoreMethod::PutState, Some(TOKEN), &[0xff, 0xff, 0xff]).await;
    assert_eq!(refused.unwrap_err().code(), StoreCode::Malformed);
    for method in StoreMethod::ALL {
        assert_eq!(StoreMethod::parse(method.as_str()), Some(method));
    }
    assert_eq!(StoreMethod::parse("store.drop_table"), None);
}
