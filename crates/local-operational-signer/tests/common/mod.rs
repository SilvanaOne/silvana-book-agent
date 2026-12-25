//! A reference signer on a thread of its own, the agent's remote signer in front of it, and
//! captured devnet transactions moved onto a party whose keys the signer holds.

#![allow(dead_code)]

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use agent_control::{
    AgentKey, Capability, CapabilitySet, ControlState, ControllerDescriptor, ControllerKey, EntryBuilder, Label,
    LinkDescriptor, LinkPurpose, Network, Nonce16, OwnerAccount, PartyId, RpPolicy, UtcTime,
};
use agent_logic::control_store::ControlEnv;
use agent_logic::secret::SealedPartyKey;
use agent_logic::signer::remote_composite::{TEST_HOST_ROLE, TEST_TOKEN_RING, test_signer_token, test_token_seed};
use agent_logic::signer::{AgentSigner, Authorization, LedgerSignatures, OwnRequestBytes, RemoteComposite, TxContext};
use agent_store::token::{self, Revocations, Ring};
use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hyper_util::rt::TokioIo;
use local_operational_signer::tokens::TokenRules;
use local_operational_signer::{Config, serve};
use message_signing::PartyPublicKey;
use message_signing::agent_session::{CompositeSessionCert, SessionScopes};
use orderbook_proto::signer::operational_signer_client::OperationalSignerClient;
use orderbook_proto::signer::{self as proto, sign_request, sign_response, transaction_intent};
use sha2::{Digest, Sha256};
use signing_gate::gate::KeyBackend as _;
use signing_gate::local::sample;
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::record::{Instrument, Market, PartyRecord, PlatformPins};
use tokio::net::UnixStream;
use tokio::sync::oneshot;
use tonic::transport::{Channel, Endpoint, Uri};
use tower::service_fn;

/// The principal the test agent's token calls as: LP lp-01.
pub const CALLER: &str = "lp-01-signer";

/// The rules the test signers hold: the test ring, devnet and the test host role.
pub fn token_rules() -> TokenRules {
    let ring = Ring::parse(&token::ring_entry(&test_token_seed(), TEST_TOKEN_RING).unwrap()).unwrap();
    TokenRules::new(ring, Revocations::default(), Network::Devnet, TEST_HOST_ROLE).unwrap()
}

/// The test agent's token: LP lp-01 on devnet.
pub fn agent_token() -> String {
    test_signer_token("lp-01", "devnet").unwrap()
}
/// Seeds of the next operational pair, the sample's, which the signers also hold.
pub const NEXT_OP_P384_SEED: u8 = sample::NEXT_OP_P384_SEED;
pub const NEXT_OP_MLDSA65_SEED: u8 = sample::NEXT_OP_MLDSA65_SEED;

/// The scalar of the next quote key, which the signers also hold.
pub fn next_quote_scalar() -> [u8; 32] {
    test_keys::k256::scalar("local_operational_signer.tests.next_quote")
}

/// The SPKI in hex of the next quote key.
pub fn next_quote_spki_hex() -> String {
    signing_gate::local::LocalKey::quote(&next_quote_scalar()).unwrap().spki_hex().unwrap()
}

/// The seed of the ledger service key that signs prepare responses and fee schedules.
pub fn ledger_seed() -> [u8; 32] {
    test_keys::seed32("local_operational_signer.tests.ledger_service")
}
/// When the test control logs begin: an hour before the signer's clock, read once.
pub static LOG_START: std::sync::LazyLock<i64> = std::sync::LazyLock::new(|| {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
    i64::try_from(now.as_secs()).unwrap() - 3600
});

const FIXTURES: [&str; 2] = [
    concat!(env!("CARGO_MANIFEST_DIR"), "/../tx-verifier/tests/fixtures/devnet-20261124"),
    concat!(env!("CARGO_MANIFEST_DIR"), "/../tx-verifier/tests/fixtures/devnet-20261217"),
];

pub fn now_micros() -> i64 {
    i64::try_from(SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_micros()).unwrap()
}

pub fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs()
}

pub fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
}

fn write_key(dir: &Path, key_ref: &str, kind: &str, secret: &[u8]) {
    let body = serde_json::json!({ "kind": kind, "secret_hex": hex::encode(secret) });
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.join(key_ref))
        .unwrap();
    file.write_all(body.to_string().as_bytes()).unwrap();
}

/// A reference signer serving its own folder of keys and records.
pub struct Signer {
    pub dir: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl Signer {
    /// Starts a signer holding the sample keys and the next ones, with `records` and the
    /// ticket thresholds `thresholds`.
    pub fn start(name: &str, records: &[&PartyRecord], thresholds: &str) -> Self {
        Self::start_holding(name, records, thresholds, true)
    }

    /// [`Signer::start`] with the sample operational pair lost: only the next pair is held.
    pub fn start_without_current_op_keys(name: &str, records: &[&PartyRecord]) -> Self {
        Self::start_holding(name, records, "", false)
    }

    fn start_holding(name: &str, records: &[&PartyRecord], thresholds: &str, current_op: bool) -> Self {
        let dir = std::env::temp_dir().join(format!("los-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("records")).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700)).unwrap();
        fs::set_permissions(dir.join("records"), fs::Permissions::from_mode(0o700)).unwrap();
        let keys = dir.join("keys");
        fs::DirBuilder::new().mode(0o700).create(&keys).unwrap();
        if current_op {
            write_key(&keys, "op-p384", "p384", &[sample::OP_P384_SEED; 48]);
            write_key(&keys, "op-mldsa65", "mldsa65", &[sample::OP_MLDSA65_SEED; 32]);
        }
        write_key(&keys, "quote", "secp256k1", &[sample::QUOTE_SEED; 32]);
        write_key(&keys, "op-p384-next", "p384", &[NEXT_OP_P384_SEED; 48]);
        write_key(&keys, "op-mldsa65-next", "mldsa65", &[NEXT_OP_MLDSA65_SEED; 32]);
        write_key(&keys, "quote-next", "secp256k1", &next_quote_scalar());
        let mut signer = Self {
            dir,
            stop: None,
            thread: None,
        };
        for record in records {
            signer.put(record);
        }
        let config = Config {
            socket: signer.socket(),
            records: signer.dir.join("records"),
            store: signer.dir.join("records"),
            keys,
            tokens: token_rules(),
            allow_uids: Vec::new(),
            allow_own_uid: true,
            thresholds: TicketThresholds::parse(thresholds).unwrap(),
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let thread = std::thread::Builder::new()
            .name(format!("signer-{name}"))
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(serve(config, async {
                    let _ = stopped.await;
                }))
                .unwrap();
            })
            .unwrap();
        signer.stop = Some(stop);
        signer.thread = Some(thread);
        for _ in 0..300 {
            if std::os::unix::net::UnixStream::connect(signer.socket()).is_ok() {
                return signer;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        panic!("the signer did not start");
    }

    pub fn socket(&self) -> PathBuf {
        self.dir.join("s.sock")
    }

    /// Writes `record` under its party's hint; the signer reads records on every call.
    pub fn put(&self, record: &PartyRecord) {
        let (hint, _) = record.party_id.split_once("::").unwrap();
        let json = serde_json::to_string_pretty(record).unwrap();
        let path = self.dir.join("records").join(format!("{hint}.json"));
        fs::write(&path, json).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    }

    pub fn raw(&self) -> Raw {
        Raw::connect(&self.socket())
    }

    pub fn agent(&self, record: &PartyRecord) -> Agent {
        Agent::connect(&self.socket(), record).unwrap()
    }
}

impl Drop for Signer {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _ = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
        let _ = fs::remove_dir_all(&self.dir);
    }
}

/// A client that sends whatever it is given with the agent's token, as a compromised agent could.
pub struct Raw {
    rt: tokio::runtime::Runtime,
    client: OperationalSignerClient<Channel>,
    token: Option<String>,
}

impl Raw {
    pub fn connect(socket: &Path) -> Self {
        Self::connect_with(socket, Some(agent_token()))
    }

    /// A client that sends `token`, or none.
    pub fn connect_with(socket: &Path, token: Option<String>) -> Self {
        let rt = runtime();
        let socket = socket.to_path_buf();
        let channel = rt
            .block_on(
                Endpoint::try_from("http://[::]:50051")
                    .unwrap()
                    .connect_with_connector(service_fn(move |_: Uri| {
                        let socket = socket.clone();
                        async move { Ok::<_, std::io::Error>(TokioIo::new(UnixStream::connect(socket).await?)) }
                    })),
            )
            .unwrap();
        let client = OperationalSignerClient::new(channel)
            .max_decoding_message_size(8 * 1024 * 1024)
            .max_encoding_message_size(8 * 1024 * 1024);
        Self { rt, client, token }
    }

    fn request<T>(&self, message: T) -> tonic::Request<T> {
        let mut request = tonic::Request::new(message);
        if let Some(token) = &self.token {
            request.metadata_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        }
        request
    }

    pub fn sign(&self, request: proto::SignRequest) -> proto::SignResponse {
        self.try_sign(request).unwrap()
    }

    pub fn try_sign(&self, request: proto::SignRequest) -> Result<proto::SignResponse, tonic::Status> {
        let mut client = self.client.clone();
        self.rt.block_on(client.sign(self.request(request))).map(tonic::Response::into_inner)
    }

    pub fn get_keys(&self, network: &str, party_id: &str) -> Result<proto::GetKeysResponse, tonic::Status> {
        let mut client = self.client.clone();
        let request = proto::GetKeysRequest {
            network: network.into(),
            party_id: party_id.into(),
        };
        self.rt.block_on(client.get_keys(self.request(request))).map(tonic::Response::into_inner)
    }
}

/// A request for `record`'s party on devnet.
pub fn request(record: &PartyRecord, id: u8, intent: sign_request::Intent) -> proto::SignRequest {
    proto::SignRequest {
        request_id: vec![id; 16],
        network: "devnet".into(),
        party_id: record.party_id.clone(),
        intent: Some(intent),
        root_signatures: Vec::new(),
    }
}

pub fn refused(response: &proto::SignResponse) -> Option<u32> {
    match &response.outcome {
        Some(sign_response::Outcome::Refused(refused)) => Some(refused.code),
        _ => None,
    }
}

pub fn signed(response: &proto::SignResponse) -> &proto::Signed {
    match &response.outcome {
        Some(sign_response::Outcome::Signed(signed)) => signed,
        other => panic!("not signed: {other:?}"),
    }
}

/// The signer's refusal code behind an agent-side error, if the signer refused.
pub fn code(error: &anyhow::Error) -> Option<u32> {
    error
        .downcast_ref::<agent_logic::signer::SignerRefusal>()
        .map(|refusal| refusal.code)
}

/// The agent's remote signer for one party.
pub struct Agent {
    pub signer: AgentSigner,
    pub remote: Arc<RemoteComposite>,
    rt: tokio::runtime::Runtime,
}

/// The agent's link to a signer on a Unix socket, with the test agent's token.
pub fn unix_link(socket: &Path) -> agent_logic::signer::SignerLink {
    unix_link_for(socket, "lp-01")
}

/// The link of LP `lp`'s agent, with its own token.
pub fn unix_link_for(socket: &Path, lp: &str) -> agent_logic::signer::SignerLink {
    let token = test_signer_token(lp, "devnet").unwrap();
    agent_logic::signer::SignerLink {
        endpoint: agent_logic::signer::SignerEndpoint::Unix(socket.to_path_buf()),
        token: Some(agent_logic::signer::SignerToken::new(&token).unwrap()),
    }
}

/// A raw client of LP `lp`, with its own token.
pub fn raw_as(socket: &Path, lp: &str) -> Raw {
    Raw::connect_with(socket, Some(test_signer_token(lp, "devnet").unwrap()))
}

/// `record` as LP `lp`'s own, with that LP's signer as its caller.
pub fn with_lp(mut record: PartyRecord, lp: &str) -> PartyRecord {
    record.lp_id = lp.into();
    record.caller = format!("{lp}-signer");
    record
}

impl Agent {
    pub fn connect(socket: &Path, record: &PartyRecord) -> anyhow::Result<Self> {
        Self::connect_as(socket, record, &record.lp_id)
    }

    /// The agent of `record`'s party, calling with LP `lp`'s token.
    pub fn connect_as(socket: &Path, record: &PartyRecord, lp: &str) -> anyhow::Result<Self> {
        let [root_p384, root_mldsa65] = record.root_keys.current.public_keys()?;
        let (PartyPublicKey::EcP384(root_p384), PartyPublicKey::MlDsa65(root_mldsa65)) = (root_p384, root_mldsa65) else {
            anyhow::bail!("not a composite root pair");
        };
        let remote =
            RemoteComposite::connect(&unix_link_for(socket, lp), Network::Devnet, &record.party_id, root_p384, root_mldsa65)?;
        let signer = agent_logic::signer::resolve_with(
            SealedPartyKey::RemoteCompositeP384MlDsa65(Arc::clone(&remote)),
            &ControlEnv::default(),
        )?;
        Ok(Self {
            signer,
            remote,
            rt: runtime(),
        })
    }

    pub fn authorization(&self) -> Authorization {
        self.rt.block_on(self.signer.authorize(&[])).unwrap()
    }

    pub fn block_on<F: std::future::Future>(&self, future: F) -> F::Output {
        self.rt.block_on(future)
    }
}

/// The operational keys a record names, P-384 first.
pub fn op_keys(record: &PartyRecord) -> [PartyPublicKey; 2] {
    record.op_keys.current.public_keys().unwrap()
}

/// Both halves verify over `message` under `keys`.
pub fn assert_signed_by(keys: &[PartyPublicKey; 2], message: &[u8], p384_der: &[u8], mldsa65: &[u8]) {
    signing_gate::bytes::verify_p384(&keys[0], message, p384_der).unwrap();
    signing_gate::bytes::verify_mldsa65(&keys[1], message, mldsa65).unwrap();
}

/// `record` with its rules edited.
pub fn with_rules(record: &mut PartyRecord, edit: impl FnOnce(&mut agent_control::Rules)) {
    let mut rules = record.rules().unwrap();
    edit(&mut rules);
    let bytes = rules.encode().unwrap();
    record.rules = String::from_utf8(bytes.clone())
        .unwrap()
        .lines()
        .map(str::to_owned)
        .collect();
    record.rules_sha256 = hex::encode(Sha256::digest(&bytes));
}

/// The record's party as the agent-control crate parses it.
pub fn party(record: &PartyRecord) -> PartyId {
    PartyId::parse(&record.party_id).unwrap()
}

/// A sample party `hint::<namespace>` whose op-cert chains up, with the ledger service key.
pub fn composite(hint: &str) -> PartyRecord {
    let mut record = sample::composite_record(hint).unwrap();
    record.caller = CALLER.into();
    record.ledger_service_key = hex::encode(ledger_public_key());
    record
}

pub fn ledger_public_key() -> [u8; 32] {
    let signed = message_signing::sign_canonical(&ledger_seed(), b"");
    URL_SAFE_NO_PAD
        .decode(signed.public_key_b64url)
        .unwrap()
        .try_into()
        .unwrap()
}

/// The ledger service's signature of `canonical`.
pub fn ledger_signature(canonical: &[u8]) -> Vec<u8> {
    STANDARD
        .decode(message_signing::sign_canonical(&ledger_seed(), canonical).signature_b64)
        .unwrap()
}

/// A fee schedule of one agent fee.
pub fn fees(amount: &str) -> String {
    format!(r#"[{{"type":"agent","desc":"Agent fee","amount":"{amount}"}}]"#)
}

/// What the ledger service's prepare response adds: its command id and signatures, base64.
pub struct Attested {
    pub command_id: String,
    pub prepare: String,
    pub fees: String,
}

/// One captured transaction as the agent hands it to its signer.
#[derive(Clone, Debug)]
pub struct Tx {
    pub id: String,
    pub party: String,
    pub path: String,
    pub scheme: String,
    pub prepared: Vec<u8>,
    pub request: Vec<u8>,
    pub expectation: serde_json::Value,
    pub fees_json: String,
    pub server_hash_b64: String,
    pub hash: [u8; 32],
}

fn text(line: &serde_json::Value, key: &str) -> String {
    line.get(key).and_then(serde_json::Value::as_str).unwrap_or_default().to_owned()
}

/// The platform pins the captures were made under.
pub fn pins() -> serde_json::Value {
    serde_json::from_str(&fs::read_to_string(format!("{}/pins.json", FIXTURES[0])).unwrap()).unwrap()
}

/// The fee fields of an atomic prepare request, read with their field numbers.
#[derive(Clone, PartialEq, prost::Message)]
struct AtomicRequest {
    #[prost(message, optional, tag = "10")]
    settle: Option<SettleParams>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct SettleParams {
    #[prost(message, repeated, tag = "18")]
    lp_fees: Vec<FeeSpec>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct FeeSpec {
    #[prost(string, tag = "1")]
    receiver: String,
    #[prost(string, tag = "2")]
    instrument_admin: String,
    #[prost(string, tag = "3")]
    instrument_id: String,
    #[prost(string, tag = "4")]
    amount: String,
}

/// The fees a settle's request signed, as the agent's expectation lists them.
fn settle_fees(request: &[u8]) -> serde_json::Value {
    use prost::Message as _;
    let fees = AtomicRequest::decode(request).unwrap().settle.unwrap().lp_fees;
    fees.into_iter()
        .map(|f| {
            serde_json::json!({
                "receiver": f.receiver,
                "instrument_admin": f.instrument_admin,
                "instrument_id": f.instrument_id,
                "amount": f.amount,
            })
        })
        .collect()
}

fn replace_all(haystack: &[u8], from: &[u8], to: &[u8]) -> (Vec<u8>, usize) {
    assert_eq!(from.len(), to.len(), "a swap keeps the length");
    let mut out = Vec::with_capacity(haystack.len());
    let mut count = 0;
    let mut rest = haystack;
    while !rest.is_empty() {
        if rest.starts_with(from) {
            out.extend_from_slice(to);
            rest = &rest[from.len()..];
            count += 1;
        } else {
            out.push(rest[0]);
            rest = &rest[1..];
        }
    }
    (out, count)
}

/// The files of `kind`'s captures that are here: in each fixture directory, then its `local/` folder.
fn capture_files(kind: &str) -> Vec<String> {
    let dirs = FIXTURES.iter().flat_map(|dir| [dir.to_string(), format!("{dir}/local")]);
    dirs.filter_map(|dir| {
        let path = format!("{dir}/{kind}.jsonl");
        match fs::read_to_string(&path) {
            Ok(body) => Some(body),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
            Err(e) => panic!("{path}: {e}"),
        }
    })
    .collect()
}

impl Tx {
    /// The capture `fixture_id` of `kind`, completed as the agent sends it: an Allocate with its
    /// recorded terms and operator, a settle with its request's signed fees and the fee pin.
    pub fn captured(kind: &str, fixture_id: &str) -> Self {
        for body in capture_files(kind) {
            for line in body.lines().filter(|l| !l.trim().is_empty()) {
                let line: serde_json::Value = serde_json::from_str(line).unwrap();
                if text(&line, "fixture_id") != fixture_id {
                    continue;
                }
                let server_hash_b64 = text(&line, "server_hash_base64");
                let hash: [u8; 32] = STANDARD.decode(&server_hash_b64).unwrap().try_into().unwrap();
                let mut expectation = line["expectation"].clone();
                let recorded = line.get("recorded_terms").filter(|t| !t.is_null());
                if let (Some(allocate), Some(terms)) = (expectation.get_mut("Allocate"), recorded) {
                    allocate["terms"] = terms.clone();
                    allocate["settlement_operator"] = pins()["settlement_operator"].clone();
                }
                let request = STANDARD.decode(text(&line, "request")).unwrap();
                if let Some(settle) = expectation.get_mut("AtomicDvpSettle") {
                    settle["expected_fees"] = settle_fees(&request);
                    settle["fee_party"] = pins()["party_fee"].clone();
                }
                return Self {
                    id: fixture_id.to_owned(),
                    party: text(&line, "party"),
                    path: text(&line, "path"),
                    scheme: text(&line, "hashing_scheme_version"),
                    prepared: STANDARD.decode(text(&line, "prepared_transaction")).unwrap(),
                    request,
                    expectation,
                    fees_json: text(&line, "fees_json"),
                    server_hash_b64,
                    hash,
                };
            }
        }
        panic!("no capture {fixture_id} of {kind}")
    }

    /// [`Tx::captured`] for a capture kept out of git: none, with a note, where its file is absent.
    pub fn local(kind: &str, fixture_id: &str) -> Option<Self> {
        if capture_files(kind).is_empty() {
            eprintln!("skipped: no local capture of {kind} here; local captures are kept out of git");
            return None;
        }
        Some(Self::captured(kind, fixture_id))
    }

    /// The same bytes with each pair of `swaps` replaced everywhere, keeping the hash.
    pub fn swapped(&self, swaps: &[(&str, &str)]) -> Self {
        let mut tx = self.clone();
        let mut expectation = serde_json::to_vec(&self.expectation).unwrap();
        for (from, to) in swaps {
            let (prepared, n) = replace_all(&tx.prepared, from.as_bytes(), to.as_bytes());
            assert!(n > 0, "{}: {from} is not in the transaction", self.id);
            tx.prepared = prepared;
            tx.request = replace_all(&tx.request, from.as_bytes(), to.as_bytes()).0;
            expectation = replace_all(&expectation, from.as_bytes(), to.as_bytes()).0;
        }
        tx.expectation = serde_json::from_slice(&expectation).unwrap();
        tx
    }

    /// The hash the ledger computes for these bytes.
    pub fn rehashed(mut self) -> Self {
        self.hash = tx_verifier::hasher::try_compute_hash(&self.prepared, &self.scheme).unwrap();
        self.server_hash_b64 = STANDARD.encode(self.hash);
        self
    }

    /// The transaction for `party` instead, which must carry the same hint, with `swaps` too.
    pub fn moved(&self, party: &str, swaps: &[(&str, &str)]) -> Self {
        let (hint, from) = self.party.split_once("::").unwrap();
        let (to_hint, to) = party.split_once("::").unwrap();
        assert_eq!(hint, to_hint, "{}: a moved transaction keeps its hint", self.id);
        let mut all = vec![(from, to)];
        all.extend_from_slice(swaps);
        let mut tx = self.swapped(&all).rehashed();
        tx.party = party.to_owned();
        tx
    }

    pub fn expectation_json(&self) -> String {
        serde_json::to_string(&self.expectation).unwrap()
    }

    /// The ledger service's prepare response for these bytes under `transaction_id`.
    pub fn attested(&self, transaction_id: &str) -> Attested {
        let command_id = format!("cmd-{}", self.id);
        let prepare = message_signing::canonical_prepare_response(
            transaction_id,
            &self.server_hash_b64,
            &command_id,
            &self.prepared,
            &self.scheme,
        );
        let fees = message_signing::canonical_tx_fees_authorization(&self.party, transaction_id, &self.fees_json);
        Attested {
            command_id,
            prepare: message_signing::sign_canonical(&ledger_seed(), &prepare).signature_b64,
            fees: message_signing::sign_canonical(&ledger_seed(), &fees).signature_b64,
        }
    }

    /// What the agent hands its signer; `expectation_json` and `attested` must outlive it.
    pub fn context<'a>(
        &'a self,
        expectation_json: &'a str,
        transaction_id: &'a str,
        attested: &'a Attested,
    ) -> TxContext<'a> {
        TxContext {
            prepared_transaction: &self.prepared,
            hashing_scheme_version: &self.scheme,
            server_hash_b64: &self.server_hash_b64,
            expectation_json,
            own_request: match self.path.as_str() {
                "ledger" => OwnRequestBytes::Ledger(&self.request),
                _ => OwnRequestBytes::Atomic(&self.request),
            },
            transaction_id,
            command_id: &attested.command_id,
            ledger_signatures: LedgerSignatures {
                prepare: &attested.prepare,
                fees: &attested.fees,
            },
        }
    }

    /// The intent a raw client sends, with the fee consent when `with_fees`.
    pub fn intent(&self, transaction_id: &str, with_fees: bool) -> sign_request::Intent {
        let attested = self.attested(transaction_id);
        sign_request::Intent::Transaction(proto::TransactionIntent {
            prepared_transaction: self.prepared.clone(),
            hashing_scheme_version: self.scheme.clone(),
            server_hash_b64: self.server_hash_b64.clone(),
            expectation_json: self.expectation_json(),
            own_request: Some(match self.path.as_str() {
                "ledger" => transaction_intent::OwnRequest::LedgerRequest(self.request.clone()),
                _ => transaction_intent::OwnRequest::AtomicRequest(self.request.clone()),
            }),
            transaction_id: transaction_id.to_owned(),
            fees_json: with_fees.then(|| self.fees_json.clone()),
            command_id: attested.command_id,
            prepare_signature: STANDARD.decode(attested.prepare).unwrap(),
            fees_signature: STANDARD.decode(attested.fees).unwrap(),
        })
    }

    /// The venue key the transaction asks for, for venue upkeep.
    pub fn venue_key(&self) -> String {
        let e = &self.expectation;
        let key = e["CreateAtomicDvpVenue"]["quote_public_key_spki_hex"]
            .as_str()
            .or_else(|| e["UpdateVenueKey"]["new_key_spki_hex"].as_str())
            .unwrap();
        key.to_owned()
    }
}

fn instrument(admin: &str, id: &str) -> Instrument {
    Instrument {
        admin: admin.to_owned(),
        id: id.to_owned(),
    }
}

/// A sample party with `txs`' hint whose markets, provider and pins are what `txs` trade.
pub fn trading_party(hint: &str, txs: &[&Tx]) -> PartyRecord {
    let mut record = composite(hint);
    let pins = pins();
    record.cc = instrument(&text(&pins, "dso"), "Amulet");
    record.platform = PlatformPins {
        fee: Some(text(&pins, "party_fee")),
        prepaid_traffic: Some(text(&pins, "party_prepaid_traffic")),
        traffic_fee: None,
    };
    let add = |record: &mut PartyRecord, base: Instrument, quote: Instrument, pair_name: String| {
        if record.markets.iter().any(|m| m.base == base && m.quote == quote) {
            return;
        }
        record.markets.push(Market {
            market_id: format!("{}-{}", base.id, quote.id),
            pair_name,
            base,
            quote,
        });
    };
    for tx in txs {
        let facts = tx_verifier::facts::extract_facts(&tx.prepared, &tx.party).unwrap();
        for venue in &facts.venues {
            let terms = &venue.terms;
            record.venue_provider = terms.provider.clone();
            add(
                &mut record,
                instrument(&terms.base.admin, &terms.base.id),
                instrument(&terms.quote.admin, &terms.quote.id),
                terms.pair_name.clone(),
            );
        }
        for dvp in &facts.dvp {
            let base = instrument(&dvp.delivery.instrument_admin, &dvp.delivery.instrument_id);
            let quote = instrument(&dvp.payment.instrument_admin, &dvp.payment.instrument_id);
            let pair_name = format!("{}/{}", base.id, quote.id);
            add(&mut record, base, quote, pair_name);
        }
    }
    record.check().unwrap();
    record
}

/// A v2 session certificate of `record`'s keys from `not_before`, valid `ttl` seconds.
pub fn session_cert(record: &PartyRecord, not_before: u64, ttl: u64) -> Vec<u8> {
    let (op_cert_canonical, op_cert_root_signature) = record.op_cert_bytes().unwrap();
    let [op_p384, op_mldsa65] = op_keys(record);
    let session = session_spki();
    CompositeSessionCert {
        network: record.network.clone(),
        party_id: record.party_id.clone(),
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial,
        op_p384_public_key: op_p384,
        op_mldsa65_public_key: op_mldsa65,
        op_cert_canonical,
        op_cert_root_signature,
        root_links: Vec::new(),
        session_public_key: PartyPublicKey::from_bytes(&session).unwrap(),
        scopes: SessionScopes::all(),
        not_before,
        expires_at: not_before + ttl,
        nonce: "0123456789abcdef0123456789abcdef".into(),
    }
    .canonical_bytes()
    .unwrap()
}

/// The DER SPKI of the test sessions' ML-DSA-65 key.
pub fn session_spki() -> Vec<u8> {
    let seed = test_keys::mldsa65::seed("local_operational_signer.tests.session");
    hex::decode(signing_gate::local::LocalKey::mldsa65(&seed).spki_hex().unwrap()).unwrap()
}

/// The sample roots' signature of `message`, for the hash `covered`.
pub fn root_signature(covered: &[u8], message: &[u8]) -> proto::RootSignature {
    let keys = sample::root_keys().unwrap();
    let mldsa65 = hex::decode(sample::mldsa65_spki_hex(sample::ROOT_MLDSA65_SEED).unwrap()).unwrap();
    let mldsa65 = PartyPublicKey::from_bytes(&mldsa65).unwrap();
    let rt = runtime();
    proto::RootSignature {
        hash: covered.to_vec(),
        p384_der: rt.block_on(keys.sign_p384("root-p384", message)).unwrap(),
        mldsa65: rt.block_on(keys.sign_mldsa65("root-mldsa65", &mldsa65, message)).unwrap(),
    }
}

/// A control entry signed with the roots: covered by its SHA-256, signed over its bytes.
pub fn root_signed_entry(bytes: &[u8]) -> proto::RootSignature {
    root_signature(&Sha256::digest(bytes), bytes)
}

pub fn at(secs: i64) -> UtcTime {
    UtcTime::from_unix_secs(secs).unwrap()
}

/// The public key of the controller `name` the test logs link.
pub fn controller_key(name: &str) -> [u8; 32] {
    let seed = test_keys::seed32(format!("local_operational_signer.tests.controller.{name}"));
    let signed = message_signing::sign_canonical(&seed, b"");
    URL_SAFE_NO_PAD
        .decode(signed.public_key_b64url)
        .unwrap()
        .try_into()
        .unwrap()
}

/// The first entry of `record`'s log, which links one controller, and the state after it.
pub fn genesis(record: &PartyRecord) -> (Vec<u8>, ControlState) {
    genesis_at(record, *LOG_START)
}

/// [`genesis`], made at `start`.
pub fn genesis_at(record: &PartyRecord, start: i64) -> (Vec<u8>, ControlState) {
    let party = party(record);
    let controller = ControllerDescriptor::new(
        ControllerKey::Ed25519(controller_key("controller")),
        Label::parse("Controller").unwrap(),
        CapabilitySet::of(&[Capability::Policy, Capability::Direct, Capability::Read]),
    )
    .unwrap();
    let descriptor = LinkDescriptor::new(
        Network::Devnet,
        LinkPurpose::Link,
        OwnerAccount::new(42).unwrap(),
        Some(party.clone()),
        Nonce16([0x31; 16]),
        at(start + 86_400),
        vec![controller],
    )
    .unwrap();
    let state = ControlState::empty(Network::Devnet, party, record.current_agent_key().unwrap());
    let pending = EntryBuilder::new(&state)
        .link(
            &descriptor.encode().unwrap(),
            &descriptor.commitment().unwrap(),
            &RpPolicy::for_network(Network::Devnet),
            false,
            at(start),
        )
        .unwrap();
    (pending.signable().bytes().to_vec(), pending.state_after().clone())
}

/// The second entry of a log, which adds a read-only controller.
pub fn second_entry(state: &ControlState) -> Vec<u8> {
    EntryBuilder::new(state)
        .add_ed25519(
            controller_key("reader"),
            Label::parse("Reader").unwrap(),
            CapabilitySet::of(&[Capability::Read]),
            at(*LOG_START + 60),
        )
        .unwrap()
        .signable()
        .bytes()
        .to_vec()
}

/// The second entry of a log, rotating the agent key to `key` at `serial`.
pub fn rotation_entry(state: &ControlState, key: AgentKey, serial: u64) -> Vec<u8> {
    rotation_entry_at(state, key, serial, *LOG_START + 60)
}

/// [`rotation_entry`], made at `when`.
pub fn rotation_entry_at(state: &ControlState, key: AgentKey, serial: u64, when: i64) -> Vec<u8> {
    EntryBuilder::new(state)
        .rotate_agent_key(key, serial, at(when))
        .unwrap()
        .signable()
        .bytes()
        .to_vec()
}
