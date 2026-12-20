//! The agents' store on the reference signer's socket: the conformance suite for a party with a
//! record, refusals for the rest, and what lands in the records folder.

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_store::client::SignerStore;
use agent_store::dir::party_folder;
use agent_store::testing::{Caps, Ground, conformance};
use agent_store::{ConfigSource, Holder, LeaseName, LeaseStore, Scope, StateStore, StoreCode};
use hyper_util::rt::TokioIo;
use local_operational_signer::keys::{self, KeyKind};
use local_operational_signer::{Config, serve};
use sha2::{Digest as _, Sha256};
use signing_gate::local::sample;
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::record::PartyRecord;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tonic::transport::{Endpoint, Uri};
use tower::service_fn;

const TOKEN: &str = "eyJhbGciOiJNTC1EU0EtNjUifQ.lp-01.token";

struct Fixture {
    dir: PathBuf,
    record: PartyRecord,
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("los-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("records")).unwrap();
        set_mode(&dir, 0o700);
        set_mode(&dir.join("records"), 0o700);
        let keys = dir.join("keys");
        let mut record = sample::record_with_market().unwrap();
        record.op_keys.current.p384_spki = keys::generate(&keys, "op-p384", KeyKind::P384).unwrap();
        record.op_keys.current.mldsa65_spki = keys::generate(&keys, "op-mldsa65", KeyKind::Mldsa65).unwrap();
        record.quote_key.current.spki = keys::generate(&keys, "quote", KeyKind::Secp256k1).unwrap();
        record.op_cert = Some(sample::op_cert(&record).unwrap());
        record.caller = "local".into();
        let file = dir.join("records").join("lp-01.json");
        fs::write(&file, serde_json::to_string_pretty(&record).unwrap()).unwrap();
        set_mode(&file, 0o600);
        Self { dir, record }
    }

    fn records(&self) -> PathBuf {
        self.dir.join("records")
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("signer.sock")
    }

    fn scope(&self) -> Scope {
        Scope::new("devnet", &self.record.party_id).unwrap()
    }

    /// What the admin writes: the token's hash, in a file only the signer may read.
    fn allow_token(&self, token: &str, mode: u32) -> PathBuf {
        let dir = self.records().join("store-tokens/devnet");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join(party_folder(&self.record.party_id).unwrap());
        fs::write(&file, format!("# agent lp-01\n{}\n", hex::encode(Sha256::digest(token.as_bytes())))).unwrap();
        set_mode(&file, mode);
        file
    }

    async fn start(&self) -> (oneshot::Sender<()>, SignerStore) {
        let config = Config {
            socket: self.socket(),
            records: self.records(),
            keys: self.dir.join("keys"),
            caller: "local".into(),
            allow_uids: Vec::new(),
            allow_own_uid: true,
            thresholds: TicketThresholds::parse("USDCx=50").unwrap(),
        };
        let (stop, stopped) = oneshot::channel::<()>();
        tokio::runtime::Handle::try_current().unwrap().spawn(async move {
            serve(config, async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
        });
        for _ in 0..100 {
            if UnixStream::connect(self.socket()).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let socket = self.socket();
        let channel = Endpoint::try_from("http://[::]:50051").unwrap().connect_with_connector_lazy(service_fn(move |_: Uri| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }));
        (stop, SignerStore::new(channel).with_bearer(TOKEN).unwrap())
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

#[tokio::test]
async fn a_party_with_a_record_gets_a_store_that_passes_the_suite() {
    let f = Fixture::new("suite");
    f.allow_token(TOKEN, 0o600);
    let (stop, store) = f.start().await;
    let ground = Ground::with(f.scope(), None, "t1").unwrap();
    let failures = conformance(|| store.clone(), Caps { lease_expiry: false, bulk: false }, &ground).await;
    assert!(failures.is_empty(), "{failures:#?}");
    let state = f.records().join("state/devnet").join(party_folder(&f.record.party_id).unwrap());
    assert!(state.join("t1/versions/control/head.json~").is_file(), "values sit under the party's folder");
    for path in [f.records().join("state"), state.clone(), f.records().join("leases")] {
        assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o700, "{}", path.display());
    }
    assert_eq!(fs::metadata(state.join("t1/versions/control/head.json~")).unwrap().mode() & 0o777, 0o600);
    let _ = stop.send(());
}

#[tokio::test]
async fn other_parties_are_refused_and_the_config_is_the_admins_file() {
    let f = Fixture::new("refusals");
    let (stop, store) = f.start().await;
    let key0 = agent_store::StateKey::new("agent-state.json").unwrap();
    assert_eq!(store.get(&f.scope(), &key0).await.unwrap_err().code(), StoreCode::Unauthenticated, "no token listed yet");
    assert_eq!(store.own_config().await.unwrap_err().code(), StoreCode::Unauthenticated, "no party lists the token yet");
    let file = f.allow_token(TOKEN, 0o640);
    assert_eq!(store.get(&f.scope(), &key0).await.unwrap_err().code(), StoreCode::Unauthenticated, "a token file others may read");
    set_mode(&file, 0o600);
    assert_eq!(store.get(&f.scope(), &key0).await.unwrap(), None);
    f.allow_token("another-token", 0o600);
    assert_eq!(store.get(&f.scope(), &key0).await.unwrap_err().code(), StoreCode::Unauthenticated, "a token no longer listed");
    f.allow_token(TOKEN, 0o600);
    let stranger = Scope::new("devnet", &format!("stranger::1220{}", "a".repeat(64))).unwrap();
    let key = agent_store::StateKey::new("agent-state.json").unwrap();
    assert_eq!(store.get(&stranger, &key).await.unwrap_err().code(), StoreCode::Denied);
    let holder = Holder::new("i-1", "boot-1").unwrap();
    let agent = LeaseName::new("agent").unwrap();
    assert_eq!(store.acquire(&stranger, &agent, &holder, 0, 60_000).await.unwrap_err().code(), StoreCode::Denied);
    let mainnet = Scope::new("mainnet", &f.record.party_id).unwrap();
    assert_eq!(store.get(&mainnet, &key).await.unwrap_err().code(), StoreCode::Denied, "the record is a devnet one");
    let not_a_party = Scope::new("devnet", "lp-01").unwrap();
    assert_eq!(store.get(&not_a_party, &key).await.unwrap_err().code(), StoreCode::Denied);

    assert_eq!(store.config(&f.scope()).await.unwrap_err().code(), StoreCode::NotFound);
    let config_dir = f.records().join("config/devnet").join(party_folder(&f.record.party_id).unwrap());
    fs::create_dir_all(&config_dir).unwrap();
    fs::write(config_dir.join("env"), "LOG_LEVEL=info\n").unwrap();
    let config = store.config(&f.scope()).await.unwrap();
    assert_eq!(config.env, vec![("LOG_LEVEL".to_string(), "info".to_string())]);
    assert_eq!(store.own_config().await.unwrap(), config, "the token finds its own party's config");
    assert_eq!(store.get(&f.scope(), &key).await.unwrap(), None);
    let _ = stop.send(());
}

#[tokio::test]
async fn a_token_file_behind_a_link_or_in_an_open_folder_is_not_read() {
    let f = Fixture::new("links");
    let real = f.allow_token(TOKEN, 0o600);
    let (stop, store) = f.start().await;
    let key = agent_store::StateKey::new("agent-state.json").unwrap();
    assert_eq!(store.get(&f.scope(), &key).await.unwrap(), None);
    let elsewhere = f.dir.join("tokens-elsewhere");
    fs::rename(&real, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, &real).unwrap();
    assert_eq!(store.get(&f.scope(), &key).await.unwrap_err().code(), StoreCode::Unauthenticated, "a link");
    fs::remove_file(&real).unwrap();
    fs::rename(&elsewhere, &real).unwrap();
    let folder = real.parent().unwrap().to_path_buf();
    set_mode(&folder, 0o777);
    assert_eq!(store.get(&f.scope(), &key).await.unwrap_err().code(), StoreCode::Unauthenticated, "a folder others may write");
    set_mode(&folder, 0o700);
    assert_eq!(store.get(&f.scope(), &key).await.unwrap(), None);
    let _ = stop.send(());
}
