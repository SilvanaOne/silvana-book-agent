//! The reference signer over a real Unix socket: keys, quotes, ceremonies and the peer check.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use hyper_util::rt::TokioIo;
use local_operational_signer::keys::{self, KeyKind};
use local_operational_signer::{Config, serve};
use orderbook_proto::signer::operational_signer_client::OperationalSignerClient;
use orderbook_proto::signer::{self as proto, sign_request, sign_response, submit_ceremony_response};
use signing_gate::local::sample;
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::record::{PartyRecord, document_sha256};
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

struct Fixture {
    dir: PathBuf,
    record: PartyRecord,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("los-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("records")).unwrap();
        let keys = dir.join("keys");
        let mut record = sample::record_with_market().unwrap();
        record.op_keys.current.p384_spki = keys::generate(&keys, "op-p384", KeyKind::P384).unwrap();
        record.op_keys.current.mldsa65_spki = keys::generate(&keys, "op-mldsa65", KeyKind::Mldsa65).unwrap();
        record.quote_key.current.spki = keys::generate(&keys, "quote", KeyKind::Secp256k1).unwrap();
        record.caller = "local".into();
        let fixture = Self { dir, record };
        fixture.write_record();
        fixture
    }

    fn write_record(&self) {
        let json = serde_json::to_string_pretty(&self.record).unwrap();
        std::fs::write(self.dir.join("records").join("lp-01.json"), json).unwrap();
    }

    fn socket(&self) -> PathBuf {
        self.dir.join("signer.sock")
    }

    fn config(&self, allow_uids: Vec<u32>) -> Config {
        Config {
            socket: self.socket(),
            records: self.dir.join("records"),
            keys: self.dir.join("keys"),
            caller: "local".into(),
            allow_uids,
            thresholds: TicketThresholds::parse("USDCx=50").unwrap(),
        }
    }

    async fn start(&self, allow_uids: Vec<u32>) -> oneshot::Sender<()> {
        let (stop, stopped) = oneshot::channel::<()>();
        let config = self.config(allow_uids);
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
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

async fn client(socket: &Path) -> OperationalSignerClient<Channel> {
    let socket = socket.to_path_buf();
    let channel = Endpoint::try_from("http://[::]:50051")
        .unwrap()
        .connect_with_connector(service_fn(move |_: Uri| {
            let socket = socket.clone();
            async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(socket).await?)) }
        }))
        .await
        .unwrap();
    OperationalSignerClient::new(channel)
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
    std::fs::metadata(dir).unwrap().uid()
}

#[tokio::test]
async fn keys_and_quotes_are_served_on_the_socket() {
    let f = Fixture::new("serve");
    let stop = f.start(Vec::new()).await;
    let mode = std::fs::metadata(f.socket()).unwrap().mode() & 0o777;
    assert_eq!(mode, 0o660);
    let mut signer = client(&f.socket()).await;

    let keys = signer
        .get_keys(proto::GetKeysRequest {
            network: "devnet".into(),
            party_id: f.record.party_id.clone(),
        })
        .await
        .unwrap()
        .into_inner();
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
    f.record.caller = "someone-else".into();
    f.write_record();
    let stranger = signer.sign(quote_request(&f.record, 3)).await.unwrap().into_inner();
    assert_eq!(refused_code(&stranger), Some(2));
    let _ = stop.send(());
}

#[tokio::test]
async fn peers_outside_the_allowed_uids_are_refused() {
    let f = Fixture::new("uids");
    let other = own_uid(&f.dir).wrapping_add(1);
    let stop = f.start(vec![other]).await;
    let mut signer = client(&f.socket()).await;
    let status = signer
        .get_keys(proto::GetKeysRequest {
            network: "devnet".into(),
            party_id: f.record.party_id.clone(),
        })
        .await
        .unwrap_err();
    assert_eq!(status.code(), tonic::Code::PermissionDenied);
    assert_eq!(status.message(), "request refused (code 2)");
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
    let written = std::fs::read(f.dir.join("records").join("ceremonies").join(format!("{sha}.json"))).unwrap();
    assert_eq!(written, request_json);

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
    std::fs::write(f.socket(), b"not a socket").unwrap();
    let err = serve(f.config(Vec::new()), async {}).await.unwrap_err();
    assert!(err.to_string().contains("is not a socket"), "{err:#}");
    std::fs::remove_file(f.socket()).unwrap();

    drop(std::os::unix::net::UnixListener::bind(f.socket()).unwrap());
    let stop = f.start(Vec::new()).await;
    let err = serve(f.config(Vec::new()), async {}).await.unwrap_err();
    assert!(err.to_string().contains("another signer answers"), "{err:#}");
    let _ = stop.send(());
}
