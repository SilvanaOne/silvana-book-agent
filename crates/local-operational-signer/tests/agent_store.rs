//! The agents' store on the reference signer's socket: the conformance suite for a party with a
//! record, refusals for the rest, and what lands in the records folder.

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_logic::signer::remote_composite::{TEST_HOST_ROLE, TEST_TOKEN_RING, TEST_TOKEN_SEED, test_signer_token};
use agent_store::client::SignerStore;
use agent_store::dir::party_folder;
use agent_store::testing::{Caps, Ground, conformance};
use agent_store::token::{self, Revocations, Ring};
use agent_store::{ConfigSource, Holder, LeaseName, LeaseStore, Scope, StateStore, StoreCode};
use hyper_util::rt::TokioIo;
use local_operational_signer::keys::{self, KeyKind};
use local_operational_signer::tokens::{TokenRules, read_ring};
use local_operational_signer::{Config, serve};
use signing_gate::Network;
use signing_gate::local::sample;
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::record::PartyRecord;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tonic::transport::{Endpoint, Uri};
use tower::service_fn;

/// The test agent's token: LP lp-01, which the record names, on devnet.
static TOKEN: LazyLock<String> = LazyLock::new(|| test_signer_token("lp-01", "devnet").unwrap());

struct Fixture {
    dir: PathBuf,
    record: PartyRecord,
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

/// A devnet token from `seed` for `lp`, presented by `host_role`.
fn mint(seed: &[u8; 32], lp: &str, host_role: &str) -> String {
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    token::mint(
        seed,
        &token::Mint {
            ring_id: TEST_TOKEN_RING,
            token_id: lp,
            lp,
            host_role,
            network: "devnet",
            issued_at: now,
            ttl_secs: 3_600,
        },
    )
    .unwrap()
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

    /// A store client on the signer's socket that presents `token`.
    fn client(&self, token: &str) -> SignerStore {
        let socket = self.socket();
        let channel = Endpoint::try_from("http://[::]:50051").unwrap().connect_with_connector_lazy(service_fn(move |_: Uri| {
            let socket = socket.clone();
            async move { UnixStream::connect(socket).await.map(TokioIo::new) }
        }));
        SignerStore::new(channel).with_bearer(token).unwrap()
    }

    async fn start(&self) -> (oneshot::Sender<()>, SignerStore) {
        let ring = Ring::parse(&token::ring_entry(&TEST_TOKEN_SEED, TEST_TOKEN_RING).unwrap()).unwrap();
        let config = Config {
            socket: self.socket(),
            records: self.records(),
            keys: self.dir.join("keys"),
            tokens: TokenRules::new(ring, Revocations::default(), Network::Devnet, TEST_HOST_ROLE).unwrap(),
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
        (stop, self.client(&TOKEN))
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
async fn other_tokens_parties_and_networks_are_refused_and_the_config_is_the_admins_file() {
    let f = Fixture::new("refusals");
    let (stop, store) = f.start().await;
    let key = agent_store::StateKey::new("agent-state.json").unwrap();
    assert_eq!(store.get(&f.scope(), &key).await.unwrap(), None, "the record's own LP");
    for (token, why) in [
        ("0123456789abcdef".repeat(4), "a random string"),
        (mint(&[8; 32], "lp-01", TEST_HOST_ROLE), "another seed"),
        (mint(&TEST_TOKEN_SEED, "lp-01", "lp-host-02"), "another host role"),
    ] {
        let other = f.client(&token);
        assert_eq!(other.get(&f.scope(), &key).await.unwrap_err().code(), StoreCode::Unauthenticated, "{why}");
        assert_eq!(other.own_config().await.unwrap_err().code(), StoreCode::Unauthenticated, "{why}");
    }
    let other_lp = f.client(&mint(&TEST_TOKEN_SEED, "lp-02", TEST_HOST_ROLE));
    assert_eq!(other_lp.get(&f.scope(), &key).await.unwrap_err().code(), StoreCode::Denied, "another LP's party");
    assert_eq!(other_lp.own_config().await.unwrap_err().code(), StoreCode::Denied, "no record names lp-02");
    let stranger = Scope::new("devnet", &format!("stranger::1220{}", "a".repeat(64))).unwrap();
    assert_eq!(store.get(&stranger, &key).await.unwrap_err().code(), StoreCode::Denied);
    let holder = Holder::new("i-1", "boot-1").unwrap();
    let agent = LeaseName::new("agent").unwrap();
    assert_eq!(store.acquire(&stranger, &agent, &holder, 0, 60_000).await.unwrap_err().code(), StoreCode::Denied);
    let mainnet = Scope::new("mainnet", &f.record.party_id).unwrap();
    assert_eq!(store.get(&mainnet, &key).await.unwrap_err().code(), StoreCode::Denied, "the signer serves devnet");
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

#[test]
fn the_ring_file_is_read_only_while_the_signer_alone_may_write_it() {
    let dir = std::env::temp_dir().join(format!("los-ring-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let file = dir.join("ring");
    fs::write(&file, format!("# the test ring\n\n{}\n", token::ring_entry(&TEST_TOKEN_SEED, TEST_TOKEN_RING).unwrap())).unwrap();
    set_mode(&file, 0o644);
    let owner = fs::metadata(&file).unwrap().uid();
    assert_eq!(read_ring(&file, owner).unwrap().ids().collect::<Vec<_>>(), [TEST_TOKEN_RING]);
    set_mode(&file, 0o664);
    assert!(read_ring(&file, owner).is_err(), "a ring file others may write");
    set_mode(&file, 0o600);
    assert!(read_ring(&file, owner.wrapping_add(1)).is_err(), "another user's ring file");
    let link = dir.join("ring-link");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    assert!(read_ring(&link, owner).is_err(), "a link");
    let empty = dir.join("empty");
    fs::write(&empty, "# no ring\n").unwrap();
    set_mode(&empty, 0o600);
    assert!(read_ring(&empty, owner).is_err(), "a ring file that holds no ring");
    let _ = fs::remove_dir_all(&dir);
}
