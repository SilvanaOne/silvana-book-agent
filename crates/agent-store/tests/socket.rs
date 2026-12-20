//! The store through a real Unix socket: the agent's client against a signer's service.

#![allow(clippy::disallowed_methods)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use agent_store::client::SignerStore;
use agent_store::memory::MemoryStore;
use agent_store::server::{Admit, AgentStoreServer, StoreService};
use agent_store::testing::{Caps, Ground, conformance};
use agent_store::{
    AgentConfig, ConfigSource, Holder, LeaseName, LeaseStore, Level, LogEvent, LogSink, Scope, StateKey, StateStore, StoreCode,
    Version,
};
use hyper_util::rt::TokioIo;
use tokio::net::{UnixListener, UnixStream};
use tokio_stream::wrappers::UnixListenerStream;
use tonic::transport::{Channel, Endpoint, Server, Uri};
use tower::service_fn;

struct DevnetOnly;

impl Admit for DevnetOnly {
    async fn admits(&self, scope: &Scope) -> bool {
        scope.network() == "devnet"
    }
}

static N: AtomicU32 = AtomicU32::new(0);

async fn serve(backend: MemoryStore) -> (PathBuf, Channel) {
    let dir = std::env::temp_dir().join(format!("agent-store-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("s.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let service = AgentStoreServer::new(StoreService::new(backend, DevnetOnly))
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
    let failures =
        conformance(|| SignerStore::new(channel.clone()), Caps { lease_expiry: false }, &Ground::new("t1").unwrap()).await;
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
    let store = SignerStore::new(channel);
    assert_eq!(store.config(&devnet).await.unwrap(), config);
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
