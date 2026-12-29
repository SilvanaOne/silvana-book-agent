//! The reference signer over a real Unix socket: keys, quotes, ceremonies, the peer check and
//! the modes of what it reads and writes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_logic::signer::remote_composite::{TEST_HOST_ROLE, TEST_TOKEN_RING, test_signer_token, test_token_seed};
use agent_store::testing::TestRing;
use agent_store::token::{self, Revocations, Ring};
use hyper_util::rt::TokioIo;
use local_operational_signer::keys::{self, KeyKind};
use local_operational_signer::tokens::TokenRules;
use local_operational_signer::{Config, serve};
use orderbook_proto::signer::operational_signer_client::OperationalSignerClient;
use orderbook_proto::signer::{self as proto, sign_request, sign_response, submit_ceremony_response};
use signing_gate::Network;
use signing_gate::local::sample;
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::record::{PartyRecord, document_sha256};
use tokio::io::AsyncReadExt as _;
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tonic::service::interceptor::InterceptedService;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

/// The test agent's token: LP lp-01 on devnet, from the test ring.
static TOKEN: LazyLock<String> = LazyLock::new(|| test_signer_token("lp-01", "devnet").unwrap());

type Bearer = fn(tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status>;

fn bearer(mut request: tonic::Request<()>) -> Result<tonic::Request<()>, tonic::Status> {
    request.metadata_mut().insert("authorization", format!("Bearer {}", *TOKEN).parse().unwrap());
    Ok(request)
}

/// The test ring, devnet and the test host role.
fn token_rules() -> TokenRules {
    let ring = Ring::parse(&token::ring_entry(&test_token_seed(), TEST_TOKEN_RING).unwrap()).unwrap();
    TokenRules::new(ring, Revocations::default(), Network::Devnet, TEST_HOST_ROLE).unwrap()
}

struct Fixture {
    dir: PathBuf,
    record: PartyRecord,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("los-{name}-{}", std::process::id()));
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
        let fixture = Self { dir, record };
        fixture.write_record();
        fixture
    }

    fn record_file(&self) -> PathBuf {
        self.dir.join("records").join("lp-01.json")
    }

    fn write_record(&self) {
        let json = serde_json::to_string_pretty(&self.record).unwrap();
        fs::write(self.record_file(), json).unwrap();
        set_mode(&self.record_file(), 0o600);
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("signer.sock")
    }

    fn config(&self, allow_uids: Vec<u32>) -> Config {
        Config {
            socket: self.socket(),
            records: self.dir.join("records"),
            store: self.dir.join("records"),
            keys: self.dir.join("keys"),
            tokens: token_rules(),
            allow_uids,
            allow_own_uid: true,
            thresholds: TicketThresholds::parse("USDCx=50").unwrap(),
        }
    }

    async fn start(&self, allow_uids: Vec<u32>) -> oneshot::Sender<()> {
        self.start_with(self.config(allow_uids)).await
    }

    async fn start_with(&self, config: Config) -> oneshot::Sender<()> {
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
                return stop;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the signer did not start");
    }

    fn keys_request(&self) -> proto::GetKeysRequest {
        proto::GetKeysRequest {
            network: "devnet".into(),
            party_id: self.record.party_id.clone(),
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

async fn channel(socket: &Path) -> Result<Channel, tonic::transport::Error> {
    let socket = socket.to_path_buf();
    Endpoint::try_from("http://[::]:50051")
        .unwrap()
        .connect_with_connector(service_fn(move |_: Uri| {
            let socket = socket.clone();
            async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(socket).await?)) }
        }))
        .await
}

/// A client that sends no token.
async fn try_client(socket: &Path) -> Result<OperationalSignerClient<Channel>, tonic::transport::Error> {
    Ok(OperationalSignerClient::new(channel(socket).await?))
}

/// A client that sends the test agent's token on every call.
async fn client(socket: &Path) -> OperationalSignerClient<InterceptedService<Channel, Bearer>> {
    OperationalSignerClient::with_interceptor(channel(socket).await.unwrap(), bearer as Bearer)
}

/// What a peer reads first, before it sends anything: the server's settings, or nothing.
async fn first_read(socket: &Path) -> std::io::Result<usize> {
    let mut raw = UnixStream::connect(socket).await?;
    let mut buf = [0u8; 64];
    tokio::time::timeout(Duration::from_secs(5), raw.read(&mut buf))
        .await
        .unwrap()
}

fn now_micros() -> i64 {
    i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros()).unwrap()
}

fn quote_request(record: &PartyRecord, id: u8) -> proto::SignRequest {
    let market = &record.markets[0];
    let now = now_micros();
    proto::SignRequest {
        request_id: vec![id; 16],
        network: "devnet".into(),
        party_id: record.party_id.clone(),
        intent: Some(sign_request::Intent::Quote(proto::QuoteIntent {
            lp: record.party_id.clone(),
            provider: record.venue_provider.clone(),
            pair: market.pair_name.clone(),
            base_admin: market.base.admin.clone(),
            base_id: market.base.id.clone(),
            quote_admin: market.quote.admin.clone(),
            quote_instr_id: market.quote.id.clone(),
            user: format!("user::1220{}", "f".repeat(64)),
            side: "BUY".into(),
            base_amount: "100".into(),
            quote_amount: "15.5".into(),
            quote_nonce: format!("n-{id}"),
            created_at_micros: now - 10_000_000,
            valid_until_micros: now + 110_000_000,
            ticket_id: String::new(),
            lp_fees: Vec::new(),
        })),
        root_signatures: Vec::new(),
    }
}

fn refused_code(response: &proto::SignResponse) -> Option<u32> {
    match &response.outcome {
        Some(sign_response::Outcome::Refused(refused)) => Some(refused.code),
        _ => None,
    }
}

fn own_uid(dir: &Path) -> u32 {
    fs::metadata(dir).unwrap().uid()
}

fn set_mode(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().mode() & 0o777
}

#[tokio::test]
async fn keys_and_quotes_are_served_on_the_socket() {
    let f = Fixture::new("serve");
    let stop = f.start(Vec::new()).await;
    assert_eq!(mode(&f.socket()), 0o600, "only the signer's own user may connect");
    assert!(first_read(&f.socket()).await.unwrap() > 0, "an allowed peer gets the server's settings");
    let mut signer = client(&f.socket()).await;

    let keys = signer.get_keys(f.keys_request()).await.unwrap().into_inner();
    assert_eq!(hex::encode(&keys.op_p384_spki), f.record.op_keys.current.p384_spki);
    assert_eq!(hex::encode(&keys.op_mldsa65_spki), f.record.op_keys.current.mldsa65_spki);

    let request = quote_request(&f.record, 1);
    let first = signer.sign(request.clone()).await.unwrap().into_inner();
    let Some(sign_response::Outcome::Signed(signed)) = &first.outcome else {
        panic!("not signed: {first:?}");
    };
    assert!(!signed.secp256k1_der.is_empty());
    let again = signer.sign(request).await.unwrap().into_inner();
    assert_eq!(again, first, "a retry gets the kept response");

    let mut reused = quote_request(&f.record, 1);
    if let Some(sign_request::Intent::Quote(q)) = &mut reused.intent {
        q.quote_nonce = "another".into();
    }
    let replay = signer.sign(reused).await.unwrap().into_inner();
    assert_eq!(refused_code(&replay), Some(3));
    let _ = stop.send(());
}

#[tokio::test]
async fn the_record_is_read_on_every_call() {
    let mut f = Fixture::new("reload");
    let stop = f.start(Vec::new()).await;
    let mut signer = client(&f.socket()).await;
    assert!(refused_code(&signer.sign(quote_request(&f.record, 1)).await.unwrap().into_inner()).is_none());

    f.record.paused = true;
    f.write_record();
    let paused = signer.sign(quote_request(&f.record, 2)).await.unwrap().into_inner();
    assert_eq!(refused_code(&paused), Some(5));

    f.record.paused = false;
    f.record.lp_id = "lp-09".into();
    f.record.caller = "lp-09-signer".into();
    f.write_record();
    let stranger = signer.sign(quote_request(&f.record, 3)).await.unwrap().into_inner();
    assert_eq!(refused_code(&stranger), Some(2));
    let _ = stop.send(());
}

#[tokio::test]
async fn peers_outside_the_allowed_uids_are_closed_before_a_byte_is_read() {
    let f = Fixture::new("uids");
    let mut config = f.config(vec![own_uid(&f.dir).wrapping_add(1)]);
    config.allow_own_uid = false;
    let stop = f.start_with(config).await;
    assert_eq!(mode(&f.socket()), 0o660, "the allowed users' group may connect");

    let read = first_read(&f.socket()).await;
    assert!(matches!(read, Ok(0) | Err(_)), "a refused peer was answered: {read:?}");

    let outcome = tokio::time::timeout(Duration::from_secs(10), async {
        let mut signer = try_client(&f.socket()).await.map_err(|_| None)?;
        signer.get_keys(f.keys_request()).await.map_err(|status| Some(status.code()))
    })
    .await
    .unwrap();
    match outcome {
        Ok(_) => panic!("a refused peer was served"),
        Err(code) => assert_ne!(code, Some(tonic::Code::PermissionDenied), "the service saw a refused peer"),
    }
    let _ = stop.send(());
}

#[tokio::test]
async fn the_signer_s_own_uid_is_let_in_only_when_asked() {
    let f = Fixture::new("own");
    let own = own_uid(&f.dir);
    assert_eq!(local_operational_signer::own_uid().unwrap(), own);
    for allow in [Vec::new(), vec![own], vec![own.wrapping_add(1), own]] {
        let mut config = f.config(allow);
        config.allow_own_uid = false;
        let err = serve(config, async {}).await.unwrap_err();
        assert!(err.to_string().contains("own uid"), "{err:#}");
        assert!(!f.socket().exists(), "nothing was bound");
    }
}

#[tokio::test]
async fn folders_and_records_others_may_write_are_refused() {
    let f = Fixture::new("modes");
    let records = f.dir.join("records");

    set_mode(&records, 0o770);
    let err = serve(f.config(Vec::new()), async {}).await.unwrap_err();
    assert!(err.to_string().contains("record folder"), "{err:#}");
    assert!(err.to_string().contains("may be written by group or others"), "{err:#}");
    set_mode(&records, 0o700);

    let ceremonies = records.join("ceremonies");
    fs::create_dir(&ceremonies).unwrap();
    set_mode(&ceremonies, 0o777);
    let err = serve(f.config(Vec::new()), async {}).await.unwrap_err();
    assert!(err.to_string().contains("ceremony folder"), "{err:#}");
    set_mode(&ceremonies, 0o700);

    let run = f.dir.join("run");
    fs::create_dir(&run).unwrap();
    set_mode(&run, 0o775);
    let mut config = f.config(Vec::new());
    config.socket = run.join("signer.sock");
    let err = serve(config, async {}).await.unwrap_err();
    assert!(err.to_string().contains("socket folder"), "{err:#}");
    assert!(!run.join("signer.sock").exists(), "nothing was bound");

    let stop = f.start(Vec::new()).await;
    let mut signer = client(&f.socket()).await;
    set_mode(&f.record_file(), 0o664);
    let status = signer.get_keys(f.keys_request()).await.unwrap_err();
    assert_eq!(status.code(), tonic::Code::Unavailable, "a record others may write is not read");
    set_mode(&f.record_file(), 0o600);
    assert!(signer.get_keys(f.keys_request()).await.is_ok());
    let _ = stop.send(());
}

#[tokio::test]
async fn an_ordered_ceremony_request_is_written_for_the_operator() {
    let mut f = Fixture::new("ceremony");
    let (rotating, document) = sample::verified_op_rotation("lp-1").unwrap();
    f.record = PartyRecord {
        caller: f.record.caller.clone(),
        ..rotating
    };
    f.write_record();
    let stop = f.start(Vec::new()).await;
    let mut signer = client(&f.socket()).await;
    let request_json = serde_json::to_vec(&document).unwrap();
    let response = signer
        .submit_ceremony(proto::CeremonyRequest {
            request_id: vec![9; 16],
            network: "devnet".into(),
            party_id: f.record.party_id.clone(),
            request_json: request_json.clone(),
        })
        .await
        .unwrap()
        .into_inner();
    let Some(submit_ceremony_response::Outcome::RequestSha256(sha)) = response.outcome else {
        panic!("not kept: {response:?}");
    };
    let sha = hex::encode(sha);
    assert_eq!(sha, document_sha256(&request_json));
    let folder = f.dir.join("records").join("ceremonies");
    let written = folder.join(format!("{sha}.json"));
    assert_eq!(fs::read(&written).unwrap(), request_json);
    assert_eq!(mode(&written), 0o600);
    assert_eq!(mode(&folder), 0o700);
    let names: Vec<_> = fs::read_dir(&folder).unwrap().map(|e| e.unwrap().file_name()).collect();
    assert_eq!(names.len(), 1, "no temporary file is left: {names:?}");

    let none = signer
        .get_ceremony(proto::GetCeremonyRequest {
            network: "devnet".into(),
            party_id: f.record.party_id.clone(),
            request_sha256: hex::decode(&sha).unwrap(),
        })
        .await
        .unwrap()
        .into_inner();
    assert!(none.response_json.is_empty(), "no response until the operator imports one");
    let _ = stop.send(());
}

#[tokio::test]
async fn the_socket_path_is_guarded() {
    let f = Fixture::new("guard");
    fs::write(f.socket(), b"not a socket").unwrap();
    let err = serve(f.config(Vec::new()), async {}).await.unwrap_err();
    assert!(err.to_string().contains("is not a socket"), "{err:#}");
    fs::remove_file(f.socket()).unwrap();

    let elsewhere = f.dir.join("elsewhere.sock");
    drop(std::os::unix::net::UnixListener::bind(&elsewhere).unwrap());
    std::os::unix::fs::symlink(&elsewhere, f.socket()).unwrap();
    let err = serve(f.config(Vec::new()), async {}).await.unwrap_err();
    assert!(err.to_string().contains("is not a socket"), "a link to a socket is not followed: {err:#}");
    fs::remove_file(f.socket()).unwrap();

    drop(std::os::unix::net::UnixListener::bind(f.socket()).unwrap());
    let stop = f.start(Vec::new()).await;
    let err = serve(f.config(Vec::new()), async {}).await.unwrap_err();
    assert!(err.to_string().contains("another signer answers"), "{err:#}");
    let _ = stop.send(());
}

#[tokio::test]
async fn every_call_needs_a_token_from_the_ring_for_this_host_and_the_records_lp() {
    let f = Fixture::new("tokens");
    let mut config = f.config(Vec::new());
    config.tokens.revoked = Revocations::parse("test-ring.lp-09", "").unwrap();
    let stop = f.start_with(config).await;
    let mut plain = try_client(&f.socket()).await.unwrap();
    let with = |token: &str| {
        let mut request = tonic::Request::new(f.keys_request());
        request.metadata_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        request
    };
    let mint = |seed: &[u8; 32], lp: &str, host_role: &str, network: &str| {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
        token::mint(seed, &token::Mint { ring_id: TEST_TOKEN_RING, token_id: lp, lp, host_role, network, issued_at: now, ttl_secs: 3_600 })
            .unwrap()
    };
    assert_eq!(plain.get_keys(f.keys_request()).await.unwrap_err().code(), tonic::Code::Unauthenticated, "no token");
    for (token, why) in [
        ("0123456789abcdef".repeat(4), "a random string"),
        (mint(&TestRing::new("other").seed(), "lp-01", TEST_HOST_ROLE, "devnet"), "another seed"),
        (mint(&test_token_seed(), "lp-01", "lp-host-02", "devnet"), "another host role"),
        (mint(&test_token_seed(), "lp-01", TEST_HOST_ROLE, "mainnet"), "another network"),
        (mint(&test_token_seed(), "lp-09", TEST_HOST_ROLE, "devnet"), "a revoked token"),
    ] {
        assert_eq!(plain.get_keys(with(&token)).await.unwrap_err().code(), tonic::Code::Unauthenticated, "{why}");
    }
    let other_lp = mint(&test_token_seed(), "lp-02", TEST_HOST_ROLE, "devnet");
    assert_eq!(plain.get_keys(with(&other_lp)).await.unwrap_err().code(), tonic::Code::PermissionDenied, "another LP's record");
    assert!(plain.get_keys(with(&TOKEN)).await.is_ok(), "the record's own LP");
    let _ = stop.send(());
}
