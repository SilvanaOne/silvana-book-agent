use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use agent_store::memory::MemoryStore;
use agent_store::server::{AgentStoreServer, Authorize, StoreService};
use agent_store::{AgentConfig, Expect, Holder, Lease, LeaseName, LeaseStore, Scope, StateKey, StateStore, StoreCode, StoreError, Version};
use tokio::net::UnixListener;
use tokio_stream::wrappers::UnixListenerStream;

use super::*;
use crate::signer::remote_composite::test_signer_token;
use crate::signer::{SignerEndpoint, SignerToken};

fn lookup(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
    move |name| map.get(name).cloned()
}

fn remote(token: Option<&str>) -> SignerMode {
    SignerMode::Remote {
        link: SignerLink {
            endpoint: SignerEndpoint::Unix(PathBuf::from("/run/lp-signer/signer.sock")),
            token: token.map(|t| SignerToken::new(t).unwrap()),
        },
    }
}

#[test]
fn the_store_follows_the_token_unless_told_otherwise() {
    let mode = |pairs: &[(&str, &str)], signer: &SignerMode| StoreMode::from_lookup(&lookup(pairs), signer);
    assert_eq!(mode(&[], &SignerMode::Local).unwrap(), StoreMode::Disk);
    assert_eq!(mode(&[], &remote(None)).unwrap(), StoreMode::Disk);
    let token = test_signer_token("lp-01", "devnet").unwrap();
    assert_eq!(mode(&[], &remote(Some(&token))).unwrap(), StoreMode::Signer);
    assert_eq!(mode(&[(AGENT_STORE_ENV, " Disk ")], &remote(Some(&token))).unwrap(), StoreMode::Disk);
    assert_eq!(mode(&[(AGENT_STORE_ENV, "signer")], &remote(Some(&token))).unwrap(), StoreMode::Signer);
    assert!(mode(&[(AGENT_STORE_ENV, "signer")], &remote(None)).is_err(), "the signer's store needs a token");
    assert!(mode(&[(AGENT_STORE_ENV, "signer")], &SignerMode::Local).is_err());
    assert!(mode(&[(AGENT_STORE_ENV, "dynamo")], &SignerMode::Local).is_err());
}

fn scope() -> Scope {
    Scope::new("devnet", "lp-01::1220ab").unwrap()
}

fn other_holder() -> Holder {
    Holder::new("other-host", "other-process").unwrap()
}

#[tokio::test]
async fn a_lease_is_one_process_s_until_it_lets_go() {
    let store = MemoryStore::new();
    let first = HeldLease::take(store.clone(), scope(), lease::AGENT, holder().unwrap(), Duration::ZERO, RENEW_EVERY).await.unwrap();
    let started = tokio::time::Instant::now();
    let second = HeldLease::take(store.clone(), scope(), lease::AGENT, holder().unwrap(), Duration::from_millis(300), RENEW_EVERY).await;
    assert!(second.unwrap_err().to_string().contains("another process holds the agent lease"));
    assert!(started.elapsed() >= Duration::from_millis(300), "it waited before giving up");
    let control = HeldLease::take(store.clone(), scope(), lease::CONTROL, holder().unwrap(), Duration::ZERO, RENEW_EVERY).await;
    assert!(control.is_ok(), "another lease name is another lock");
    let old = first.current();
    first.release().await.unwrap();
    let second = HeldLease::take(store.clone(), scope(), lease::AGENT, holder().unwrap(), Duration::ZERO, RENEW_EVERY).await.unwrap();
    assert!(second.current().generation > old.generation);
    let key = StateKey::new("agent-state.json").unwrap();
    assert_eq!(store.put(&scope(), &old, &key, b"x", &Expect::Any).await.unwrap_err().code(), StoreCode::LeaseLost);
    store.put(&scope(), &second.current(), &key, b"x", &Expect::Any).await.unwrap();
}

#[tokio::test]
async fn a_held_lease_is_renewed_and_reports_a_takeover() {
    let store = MemoryStore::new();
    let held = HeldLease::take(store.clone(), scope(), lease::AGENT, holder().unwrap(), Duration::ZERO, Duration::from_millis(20)).await.unwrap();
    let first = held.current();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(held.current().expires_ms > first.expires_ms, "renewed in the background");
    let mut lost = held.lost();
    assert!(!*lost.borrow());
    let later = first.expires_ms.saturating_add(120_000);
    let name = LeaseName::new(lease::AGENT).unwrap();
    store.acquire(&scope(), &name, &other_holder(), later, 60_000).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), lost.changed()).await.unwrap().unwrap();
    assert!(*lost.borrow(), "the next renewal saw another holder");
}

/// A store that grants short leases and then cannot be reached to renew them.
#[derive(Clone)]
struct Unreachable(MemoryStore);

impl LeaseStore for Unreachable {
    async fn acquire(&self, scope: &Scope, name: &LeaseName, holder: &Holder, now_ms: i64, _ttl_ms: i64) -> agent_store::Result<Lease> {
        self.0.acquire(scope, name, holder, now_ms, 2_000).await
    }

    async fn renew(&self, _scope: &Scope, _lease: &Lease, _now_ms: i64, _ttl_ms: i64) -> agent_store::Result<Lease> {
        Err(StoreError::new(StoreCode::Unavailable, "out of reach"))
    }

    async fn release(&self, scope: &Scope, lease: &Lease) -> agent_store::Result<()> {
        self.0.release(scope, lease).await
    }
}

#[tokio::test]
async fn a_lease_the_store_cannot_renew_is_lost_before_it_runs_out() {
    let held = HeldLease::take(Unreachable(MemoryStore::new()), scope(), lease::AGENT, holder().unwrap(), Duration::ZERO, Duration::from_millis(20))
        .await
        .unwrap();
    let expires = held.current().expires_ms;
    let mut lost = held.lost();
    tokio::time::timeout(Duration::from_secs(2), lost.changed()).await.unwrap().unwrap();
    assert!(*lost.borrow());
    assert!(now_ms().unwrap() < expires, "reported while the lease still ran");
}

#[tokio::test]
async fn a_dropped_lease_is_let_go_and_a_busy_one_is_its_own_error() {
    let store = MemoryStore::new();
    let held = HeldLease::take(store.clone(), scope(), lease::CONTROL, holder().unwrap(), Duration::ZERO, RENEW_EVERY).await.unwrap();
    let busy = HeldLease::take(store.clone(), scope(), lease::CONTROL, holder().unwrap(), Duration::ZERO, RENEW_EVERY).await.unwrap_err();
    assert!(busy.downcast_ref::<LeaseBusy>().is_some(), "{busy:#}");
    drop(held);
    let started = tokio::time::Instant::now();
    let next = HeldLease::take(store.clone(), scope(), lease::CONTROL, holder().unwrap(), Duration::from_secs(5), RENEW_EVERY).await;
    assert!(next.is_ok() && started.elapsed() < Duration::from_secs(2), "the dropped lease was let go at once");
    for bad in [Duration::ZERO, Duration::from_secs(21)] {
        assert!(HeldLease::take(store.clone(), scope(), lease::AGENT, holder().unwrap(), Duration::ZERO, bad).await.is_err(), "{bad:?}");
    }
}

struct OneToken;

static TOKEN: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| test_signer_token("lp-01", "devnet").unwrap());

impl Authorize for OneToken {
    async fn authorize(&self, bearer: Option<&str>, s: &Scope) -> Result<(), StoreError> {
        if bearer == Some(TOKEN.as_str()) && *s == scope() { Ok(()) } else { Err(StoreError::new(StoreCode::Unauthenticated, "token")) }
    }

    async fn own_scope(&self, bearer: Option<&str>) -> Result<Scope, StoreError> {
        if bearer == Some(TOKEN.as_str()) { Ok(scope()) } else { Err(StoreError::new(StoreCode::Unauthenticated, "token")) }
    }
}

static N: AtomicU32 = AtomicU32::new(0);

async fn signer_with(env: &[(&str, &str)]) -> (PathBuf, SignerLink) {
    let backend = MemoryStore::new();
    let config = AgentConfig {
        env: env.iter().map(|(k, v)| ((*k).to_string(), (*v).to_string())).collect(),
        agent_toml: Some("[agent]\n".into()),
        version: Version::new("3").unwrap(),
    };
    backend.set_config(&scope(), config).unwrap();
    let dir = std::env::temp_dir().join(format!("agent-logic-store-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    let socket = dir.join("s.sock");
    let listener = UnixListener::bind(&socket).unwrap();
    let service = AgentStoreServer::new(StoreService::new(backend, OneToken));
    #[allow(clippy::disallowed_methods)]
    tokio::spawn(tonic::transport::Server::builder().add_service(service).serve_with_incoming(UnixListenerStream::new(listener)));
    let link = SignerLink { endpoint: SignerEndpoint::Unix(socket), token: Some(SignerToken::new(&TOKEN).unwrap()) };
    (dir, link)
}

#[tokio::test]
async fn an_agent_with_only_its_token_reads_its_config() {
    let (dir, link) = signer_with(&[("LOG_LEVEL", "info"), ("CHAIN", "devnet")]).await;
    let config = start_config(&link).await.unwrap();
    let names: Vec<&str> = config.env.iter().map(|(n, _)| n.as_str()).collect();
    assert_eq!(names, vec!["LOG_LEVEL", "CHAIN"]);
    assert_eq!(config.agent_toml.as_ref().map(EnvValue::as_str), Some("[agent]\n"));
    assert!(!format!("{config:?}").contains("devnet"), "values are not printed");
    let anonymous = SignerLink { token: None, ..link.clone() };
    assert!(start_config(&anonymous).await.is_err());
    let wrong = SignerLink { token: Some(SignerToken::new(&test_signer_token("lp-02", "devnet").unwrap()).unwrap()), ..link };
    assert!(start_config(&wrong).await.unwrap_err().to_string().contains("unauthenticated"));
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn signer_mode_starts_from_its_config_its_scope_and_its_marker() {
    let (dir, link) = signer_with(&[("CANTON_CHAIN", "DevNet"), ("PARTY_AGENT", "lp-01::1220ab")]).await;
    let start = start_signer(&link).await.unwrap();
    assert_eq!((&start.scope, start.marker.as_deref()), (&scope(), None));
    let wire = Wire::open(&link).unwrap();
    let client = SignerStore::new(wire.channel().clone()).with_bearer(&TOKEN).unwrap();
    let held = client.acquire(&scope(), &LeaseName::new(lease::CONTROL).unwrap(), &holder().unwrap(), now_ms().unwrap(), 60_000).await.unwrap();
    let key = StateKey::new(crate::control_store::MARKER_KEY).unwrap();
    client.put(&scope(), &held, &key, b"devnet:3:abcd\n", &Expect::Absent).await.unwrap();
    assert_eq!(start_signer(&link).await.unwrap().marker.as_deref(), Some("devnet:3:abcd"), "the store's marker comes with it");
    let _ = std::fs::remove_dir_all(dir);

    let (dir, link) = signer_with(&[("PARTY_AGENT", "lp-01::1220ab")]).await;
    assert!(start_signer(&link).await.unwrap_err().to_string().contains("CANTON_CHAIN"), "no network, no scope");
    let _ = std::fs::remove_dir_all(dir);
    let (dir, link) = signer_with(&[("CANTON_CHAIN", "devnet"), ("PARTY_AGENT", "lp-01::1220ab"), ("AGENT_CONTROL_HEAD", "devnet:1:ab")]).await;
    assert!(start_signer(&link).await.unwrap_err().to_string().contains("AGENT_CONTROL_HEAD"), "the store keeps the marker");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn the_store_s_config_may_not_redirect_the_signer_answer_a_confirmation_or_hold_keys() {
    assert!(HOST_KEYS.contains(&PROMPT_FDS_ENV));
    for name in HOST_KEYS.iter().chain(PRIVATE_KEY_ENV_VARS.iter()) {
        assert!(agent_store::RESERVED_ENV.contains(name), "{name} is refused by the agent but not by the stores");
        let config = AgentConfig {
            env: vec![("LOG_LEVEL".into(), "info".into()), ((*name).to_string(), "x".into())],
            agent_toml: None,
            version: Version::new("1").unwrap(),
        };
        let err = MemoryStore::new().set_config(&scope(), config).unwrap_err();
        assert_eq!(err.code(), StoreCode::Malformed, "{name}");
        assert!(err.to_string().contains(name), "{name}: {err}");
    }
}

mod legacy {
    use std::fs::File;
    use std::os::unix::fs::MetadataExt as _;

    use agent_store::testing::{Caps, Ground, conformance};

    use super::*;
    use crate::store::disk::{Layout, LegacyDisk, session_key};

    fn folder(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("agent-logic-legacy-{name}-{}-{}", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn layout(root: &std::path::Path) -> Layout {
        Layout {
            work: root.join("work"),
            agent: root.join("agent"),
            control: root.join("agent/control"),
            op_cert: root.join("agent/control/op-cert.json"),
            usdcx: root.join("agent/usdcx/testnet/lp-01__1220ab"),
        }
    }

    #[tokio::test]
    async fn today_s_folders_pass_the_conformance_suite() {
        let root = folder("suite");
        let disk = LegacyDisk::new(layout(&root));
        let failures = conformance(|| disk.clone(), Caps { lease_expiry: false, bulk: false }, &Ground::new("t1").unwrap()).await;
        let _ = std::fs::remove_dir_all(&root);
        assert!(failures.is_empty(), "{failures:#?}");
    }

    #[tokio::test]
    async fn each_key_is_the_file_it_always_was() {
        let root = folder("paths");
        let disk = LegacyDisk::new(layout(&root));
        let s = scope();
        let held = HeldLease::take(disk.clone(), s.clone(), lease::AGENT, holder().unwrap(), Duration::ZERO, RENEW_EVERY).await.unwrap();
        let session = session_key("AbC-_x9").unwrap();
        let cases: Vec<(StateKey, PathBuf)> = vec![
            (StateKey::new("agent-state.json").unwrap(), root.join("work/agent-state.json")),
            (StateKey::new("net-positions.json").unwrap(), root.join("work/net-positions.json")),
            (session.clone(), root.join("work/agent-state.json.sessions/AbC-_x9.json")),
            (StateKey::new("control/head.json").unwrap(), root.join("agent/control/head.json")),
            (StateKey::new("control/policies/ab12.json").unwrap(), root.join("agent/control/policies/ab12.json")),
            (StateKey::new("op-cert.json").unwrap(), root.join("agent/control/op-cert.json")),
            (StateKey::new("traffic-topup-payment.json").unwrap(), root.join("agent/traffic-topup-payment.json")),
            (StateKey::new("ceremonies/ab12.json").unwrap(), root.join("agent/ceremonies/ab12.json")),
            (StateKey::new("usdcx/burns.json").unwrap(), root.join("agent/usdcx/testnet/lp-01__1220ab/burns.json")),
        ];
        for (key, path) in &cases {
            disk.put(&s, &held.current(), key, key.as_str().as_bytes(), &Expect::Absent).await.unwrap();
            assert_eq!(std::fs::read(path).unwrap(), key.as_str().as_bytes(), "{key} at {}", path.display());
            assert_eq!(std::fs::metadata(path).unwrap().mode() & 0o777, 0o600, "{key}");
        }
        assert_eq!(disk.list(&s, "sessions/").await.unwrap(), vec![session.clone()]);
        assert_eq!(disk.list(&s, "control/policies/").await.unwrap(), vec![StateKey::new("control/policies/ab12.json").unwrap()]);
        assert!(session_key("not/a session").is_err(), "a session id is base64url");
        assert!(disk.get(&s, &StateKey::new("sessions/zz.json").unwrap()).await.is_err());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn each_lease_is_the_lock_file_taken_today() {
        let root = folder("locks");
        let disk = LegacyDisk::new(layout(&root));
        let s = scope();
        for (name, file) in [
            (lease::AGENT, root.join("agent/agent.lock")),
            (lease::CONTROL, root.join("agent/control/control.lock")),
            (lease::COUNTERS, root.join("agent/control/counters.lock")),
            (lease::USDCX_BURNS, root.join("agent/usdcx/testnet/lp-01__1220ab/burns.json.lock")),
            (lease::USDCX_DEPOSITS, root.join("agent/usdcx/testnet/lp-01__1220ab/deposits.json.lock")),
        ] {
            let held = HeldLease::take(disk.clone(), s.clone(), name, holder().unwrap(), Duration::ZERO, RENEW_EVERY).await.unwrap();
            let old_style = File::options().write(true).open(&file).unwrap();
            assert!(old_style.try_lock().is_err(), "{name}: the lock file is taken");
            held.release().await.unwrap();
            assert!(old_style.try_lock().is_ok(), "{name}: released");
            old_style.unlock().unwrap();
        }
        let old_style = File::options().write(true).create(true).truncate(false).open(root.join("agent/agent.lock")).unwrap();
        old_style.try_lock().unwrap();
        let refused = HeldLease::take(disk.clone(), s.clone(), lease::AGENT, holder().unwrap(), Duration::ZERO, RENEW_EVERY).await;
        assert!(refused.unwrap_err().to_string().contains("another process holds"), "an old-style holder keeps it");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn writes_under_one_lease_take_turns() {
        let root = folder("turns");
        let disk = LegacyDisk::new(layout(&root));
        let s = scope();
        let held = HeldLease::take(disk.clone(), s.clone(), lease::CONTROL, holder().unwrap(), Duration::ZERO, RENEW_EVERY).await.unwrap();
        let key = StateKey::new("control/head.json").unwrap();
        let v0 = disk.put(&s, &held.current(), &key, b"v0", &Expect::Absent).await.unwrap();
        let mut tasks = Vec::new();
        for i in 0..8 {
            let (disk, s, key, lease, v0) = (disk.clone(), s.clone(), key.clone(), held.current(), v0.clone());
            tasks.push(tokio::spawn(async move { disk.put(&s, &lease, &key, format!("w{i}").as_bytes(), &Expect::Version(v0)).await }));
        }
        let mut written = 0;
        for task in tasks {
            match task.await.unwrap() {
                Ok(_) => written += 1,
                Err(e) => assert_eq!(e.code(), StoreCode::Conflict),
            }
        }
        assert_eq!(written, 1, "one write at v0 lands, the others see it");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[tokio::test]
    async fn list_sees_every_mapped_place_and_lock_files_are_not_keys() {
        let root = folder("list");
        let disk = LegacyDisk::new(layout(&root));
        let s = scope();
        let held = HeldLease::take(disk.clone(), s.clone(), lease::AGENT, holder().unwrap(), Duration::ZERO, RENEW_EVERY).await.unwrap();
        for k in ["agent-state.json", "control/head.json", "usdcx/burns.json", "notes/a.json"] {
            disk.put(&s, &held.current(), &StateKey::new(k).unwrap(), b"x", &Expect::Any).await.unwrap();
        }
        let names = |keys: Vec<StateKey>| keys.iter().map(|k| k.as_str().to_string()).collect::<Vec<_>>();
        assert_eq!(names(disk.list(&s, "").await.unwrap()), vec!["agent-state.json", "control/head.json", "notes/a.json", "usdcx/burns.json"]);
        assert_eq!(names(disk.list(&s, "c").await.unwrap()), vec!["control/head.json"]);
        for bad in ["control/control.lock", "usdcx/burns.json.lock", "locks/agent.lock", "control/op-cert.json"] {
            let err = disk.put(&s, &held.current(), &StateKey::new(bad).unwrap(), b"x", &Expect::Any).await.unwrap_err();
            assert_eq!(err.code(), StoreCode::Malformed, "{bad}");
        }
        let _ = std::fs::remove_dir_all(&root);
    }
}
