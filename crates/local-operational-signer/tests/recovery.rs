//! A party that has only its root key left: found by it, recovered through both stages of an op
//! recovery, closed, and signing with the new pair. Its venue's server is a stand-in.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

mod common;

use std::collections::BTreeSet;
use std::convert::Infallible;
use std::ffi::OsString;
use std::fs;
use std::future::{Ready, ready};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};
use std::time::Duration;

use agent_control::{Network, SignedEntry};
use agent_logic::config::BaseConfig;
use agent_logic::control_store::{ControlEnv, ControlStore};
use agent_logic::secret::{SealedPartyKey, Zeroizing};
use agent_logic::signer::{FeeConsent, RemoteComposite, SessionManager, TxHash};
use anyhow::Result;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use cloud_agent::ceremony::airgap::{self, Clipboard, RootPub};
use cloud_agent::ceremony::find_party::{self, By};
use cloud_agent::ceremony::flow::{self, CeremonyCommands, Start};
use cloud_agent::ceremony::{entry, recovery};
use cloud_agent::control::prompt::{Prompter, Question};
use common::*;
use message_signing::agent_session::{CompositeSessionCert, parse_and_verify_session_cert};
use message_signing::{PartyKeySpec, PartyPublicKey};
use orderbook_proto::ledger::{
    ExecuteKeyRotationRequest, ExecuteKeyRotationResponse, GetPartyTopologyStateRequest, GetPartyTopologyStateResponse,
    GetServiceInfoRequest, GetServiceInfoResponse, HostingParticipantState, HostingPermission, HostingTarget,
    PartyKeySpec as ProtoKeySpec, PrepareKeyRotationRequest, PrepareKeyRotationResponse, PreparedTopologyTx,
    PublicKeyDescriptor, RotationTarget,
};
use orderbook_proto::orderbook::get_party_by_root_keys_request::By as Asked;
use orderbook_proto::orderbook::{
    AppendControlEntriesRequest, AppendControlEntriesResponse, ControlHead, ControlLogEntry, ControlVerification,
    GetAgentControlLogRequest, GetAgentControlLogResponse, GetPartyByRootKeysRequest, GetPartyByRootKeysResponse,
    OpenSessionRequest, OpenSessionResponse,
};
use signing_gate::ceremony;
use signing_gate::found::{self, FOUND_PARTY_SCHEMA, FoundParty};
use signing_gate::gate::KeyBackend as _;
use signing_gate::local::{LocalKey, LocalKeys, sample};
use signing_gate::record::{
    CeremonyKind, CeremonyRequest, CeremonyResponse, Host, Hosting, OpKeys, PartyRecord, PartyState, RootKeys,
    document_sha256,
};
use signing_gate::topology::{self, fixtures};
use tonic::codegen::{BoxFuture, http};
use tonic::{Response, Status};

/// The hint of the captured transaction's party.
const HINT: &str = "cdeb978c2afbb64e";
/// The participant that hosts the party, as a transaction names it.
const HOST: &str = "silvana::1220aaaa";
const SYNCHRONIZER: &str = "global-domain::1220be58";
/// The services of the stand-in.
const SERVICES: [&str; 3] = [
    "silvana.ledger.v1.DAppProviderService",
    "silvana.orderbook.v1.AgentSessionService",
    "silvana.orderbook.v1.AgentControlAgentService",
];

/// The process has one agent folder, so one recovery runs at a time.
static ONE_AGENT: Mutex<()> = Mutex::new(());

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What `look` finds, within 20 seconds.
async fn until<T>(what: &str, look: impl Fn() -> Option<T>) -> T {
    for _ in 0..200 {
        if let Some(found) = look() {
            return found;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("no {what} within 20 seconds");
}

/// Who sits at the offline machine; the password manager keeps the root key as text.
#[derive(Default)]
struct Person {
    saved: Mutex<String>,
    typed: Mutex<Vec<String>>,
    leaves: AtomicBool,
}

impl Clipboard for Person {
    fn put(&self, text: &str) -> Result<()> {
        if !text.is_empty() {
            *lock(&self.saved) = text.to_owned();
        }
        Ok(())
    }
}

#[async_trait::async_trait]
impl Prompter for Person {
    fn interactive(&self) -> bool {
        true
    }

    async fn line(&self, limit: Duration) -> Result<Option<String>> {
        if self.leaves.swap(false, Ordering::SeqCst) {
            return Ok(Some(String::new()));
        }
        tokio::time::sleep(limit.min(Duration::from_millis(100))).await;
        Ok(None)
    }

    async fn secret_line(
        &self,
        prompt: &str,
        _: &mut (dyn Write + Send),
        _: Duration,
    ) -> Result<Option<Zeroizing<String>>> {
        let typed = if prompt.starts_with("Paste") { lock(&self.saved).clone() } else { String::new() };
        Ok(Some(Zeroizing::new(typed)))
    }

    async fn answer(&self, question: Question<'_>) -> Result<Option<String>> {
        lock(&self.typed).push(question.phrase.to_owned());
        Ok(Some(question.phrase.to_owned()))
    }
}

/// The stick between the two machines.
struct Stick {
    dir: PathBuf,
    /// The signer's requests that went onto it.
    carried: BTreeSet<OsString>,
}

impl Stick {
    fn new(dir: PathBuf) -> Self {
        fs::create_dir(&dir).unwrap();
        Self { dir, carried: BTreeSet::new() }
    }

    /// The roots' answer to the request `json`.
    async fn signed(&self, name: &str, json: &[u8]) -> CeremonyResponse {
        let whole = self.dir.join("whole");
        fs::write(&whole, json).unwrap();
        fs::rename(whole, self.dir.join(format!("request-{name}.json"))).unwrap();
        let answer = self.dir.join(format!("response-{name}.json"));
        until("answer of the roots", || CeremonyResponse::from_json(&fs::read(&answer).ok()?).ok()).await
    }

    /// Carries the request the signer holds to the roots, and their answer into the signer's `record`.
    async fn carry(&mut self, signer: &Signer, record: &mut PartyRecord) -> Vec<u8> {
        let (name, json) = until("request at the signer", || {
            fs::read_dir(signer.dir.join("records/ceremonies")).ok()?.flatten().find_map(|file| {
                let json = fs::read(file.path()).ok()?;
                let new = !self.carried.contains(&file.file_name()) && CeremonyRequest::from_json(&json).is_ok();
                new.then(|| (file.file_name(), json))
            })
        })
        .await;
        self.carried.insert(name);
        let response = self.signed(&self.carried.len().to_string(), &json).await;
        record.ceremony_response = Some(response);
        signer.put(record);
        json
    }
}

/// `work` beside a session of the offline machine with `stick`, which ends after it.
async fn beside_a_session<T>(stick: &Path, new: Option<&str>, person: &Person, work: impl Future<Output = T>) -> T {
    let mut shown = Vec::new();
    let work = async {
        let done = work.await;
        person.leaves.store(true, Ordering::SeqCst);
        done
    };
    let (ended, done) = tokio::join!(airgap::session(stick, new, person, person, &mut shown), work);
    ended.unwrap();
    let key = lock(&person.saved).clone();
    assert!(!key.is_empty() && !String::from_utf8(shown).unwrap().contains(&key), "the key is never shown");
    done
}

/// An operational pair made for this run, and its secrets.
fn op_pair(label: &str) -> (OpKeys, LocalKeys) {
    let p384 = LocalKey::p384(&test_keys::p384::scalar(format!("recovery.{label}.p384"))).unwrap();
    let mldsa65 = LocalKey::mldsa65(&test_keys::mldsa65::seed(format!("recovery.{label}.mldsa65")));
    let public = OpKeys {
        p384_ref: "p384".into(),
        mldsa65_ref: "mldsa65".into(),
        p384_spki: p384.spki_hex().unwrap(),
        mldsa65_spki: mldsa65.spki_hex().unwrap(),
    };
    let mut secret = LocalKeys::default();
    secret.insert("p384", p384);
    secret.insert("mldsa65", mldsa65);
    (public, secret)
}

/// The pair the signer holds for the recovery.
fn new_pair() -> OpKeys {
    OpKeys {
        p384_ref: "op-p384-next".into(),
        mldsa65_ref: "op-mldsa65-next".into(),
        p384_spki: sample::p384_spki_hex(NEXT_OP_P384_SEED).unwrap(),
        mldsa65_spki: sample::mldsa65_spki_hex(NEXT_OP_MLDSA65_SEED).unwrap(),
    }
}

fn start<'a>(record: &'a PartyRecord, ops: &OpKeys) -> Start<'a> {
    Start {
        network: &record.network,
        party_id: &record.party_id,
        roots: &record.root_keys.current,
        ops: ops.public_keys().unwrap(),
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial,
        hosting: record.hosting.clone(),
        now_unix: i64::try_from(now_secs()).unwrap(),
    }
}

/// The first control entry of `record`'s party under the pair `ops`, signed by its roots and that pair.
async fn first_entry(record: &PartyRecord, (ops, secret): &(OpKeys, LocalKeys), stick: &Stick, name: &str) -> SignedEntry {
    let mut record = record.clone();
    record.op_keys.current = ops.clone();
    let (bytes, _) = genesis(&record);
    let request = flow::genesis_request(&start(&record, ops), &bytes).unwrap();
    let response = stick.signed(name, &flow::request_bytes(&request).unwrap()).await;
    let [_, mldsa65] = ops.public_keys().unwrap();
    let half = (
        secret.sign_p384("p384", &bytes).await.unwrap(),
        secret.sign_mldsa65("mldsa65", &mldsa65, &bytes).await.unwrap(),
    );
    entry::assemble(&response, &bytes, Some(half)).unwrap()
}

/// What the venue keeps of a party that onboarded with a root made here: the party, its first control
/// entry, and one that the pair named by the record does not follow.
async fn onboarded(stick: &Stick) -> (FoundParty, SignedEntry, SignedEntry) {
    let lost = op_pair("lost");
    let public = until("public file", || {
        serde_json::from_slice::<RootPub>(&fs::read(stick.dir.join("root-pub.json")).ok()?).ok()
    })
    .await;
    let mut record = composite(HINT);
    record.party_id = format!("{HINT}::{}", public.namespace);
    record.root_keys.current = RootKeys { p384_spki: public.p384_spki, mldsa65_spki: public.mldsa65_spki };
    record.op_keys.current = lost.0.clone();
    record.op_cert = None;
    record.hosting = Hosting {
        hosts: vec![Host { participant_uid: HOST.into(), permission: 2, onboarding: false }],
        confirmation_threshold: 1,
    };
    record.state = PartyState::Provisioning;
    record.ceremony_order = Some(CeremonyKind::Onboarding);
    (record.dnd_serial, record.ptp_serial) = (0, 0);
    let transactions = fixtures::onboarding(
        &record.party_id,
        &record.root_keys.current.public_keys().unwrap(),
        &lost.0.public_keys().unwrap(),
        &active_host(),
        1,
    );
    let request = flow::onboarding_request(&start(&record, &lost.0), &transactions).unwrap();
    let json = flow::request_bytes(&request).unwrap();
    let response = stick.signed("1", &json).await;
    let record = ceremony::close(&record, &json, &response).unwrap();
    let first = first_entry(&record, &lost, stick, "2").await;
    let foreign = first_entry(&record, &op_pair("foreign"), stick, "3").await;
    let party = FoundParty {
        schema: FOUND_PARTY_SCHEMA.into(),
        network: record.network,
        party_id: record.party_id,
        dnd_serial: record.dnd_serial,
        root_keys: record.root_keys.current,
        root_threshold: 2,
        root_links: record.root_links,
        ptp_serial: record.ptp_serial,
        op_p384_spki: lost.0.p384_spki,
        op_mldsa65_spki: lost.0.mldsa65_spki,
        op_threshold: 2,
        hosting: record.hosting,
    };
    (party, first, foreign)
}

fn active_host() -> Vec<(String, i32, i32)> {
    vec![(HOST.into(), 2, 4)]
}

/// The transaction that hosts `party` under the pair `ops` at its next serial.
fn moved_hosting(party: &FoundParty, ops: &[PartyPublicKey; 2]) -> Vec<u8> {
    fixtures::party_to_participant(&party.party_id, party.ptp_serial + 1, ops, &active_host(), 1)
}

/// The venue's server: the party on the ledger, and its control log.
struct Venue {
    party: Mutex<FoundParty>,
    /// A submitted change, which the ledger shows only from the second reading after it.
    submitted: Mutex<Option<(FoundParty, bool)>>,
    log: Mutex<Vec<SignedEntry>>,
    /// Rotations it still refuses before it submits one.
    refuses: Mutex<usize>,
}

type Answer<T> = Result<T, Status>;

fn denied(error: impl std::fmt::Display) -> Status {
    Status::permission_denied(error.to_string())
}

fn server_time() -> Option<prost_types::Timestamp> {
    Some(prost_types::Timestamp { seconds: i64::try_from(now_secs()).unwrap(), nanos: 0 })
}

fn descriptor(key: &PartyPublicKey) -> PublicKeyDescriptor {
    let key_spec = match key.key_spec() {
        PartyKeySpec::EcP384 => ProtoKeySpec::EcP384,
        PartyKeySpec::MlDsa65 => ProtoKeySpec::MlDsa65,
        PartyKeySpec::Ed25519 => ProtoKeySpec::Ed25519,
    };
    PublicKeyDescriptor {
        key_spec: key_spec as i32,
        spki_der: key.as_bytes().to_vec(),
        fingerprint: key.canton_fingerprint(),
    }
}

impl Venue {
    fn service_info(&self, _: GetServiceInfoRequest) -> Answer<GetServiceInfoResponse> {
        Ok(GetServiceInfoResponse { synchronizer_id: SYNCHRONIZER.into(), ..Default::default() })
    }

    fn party_by_roots(&self, asked: GetPartyByRootKeysRequest) -> Answer<GetPartyByRootKeysResponse> {
        let party = found::sample::answer(&lock(&self.party)).map_err(denied)?;
        let Some(Asked::RootKeys(roots)) = asked.by else { return Err(Status::invalid_argument("no roots")) };
        let parties = if party.root_keys == Some(roots) { vec![party] } else { Vec::new() };
        Ok(GetPartyByRootKeysResponse { parties })
    }

    /// Takes only the new pair's sessions, at the serial after the ledger's and without orders.
    fn open_session(&self, request: OpenSessionRequest) -> Answer<OpenSessionResponse> {
        let sent = request.credential.ok_or_else(|| denied("no credential"))?;
        let verified = parse_and_verify_session_cert(
            &sent.cert_canonical,
            &sent.party_signature,
            &sent.signing_scheme,
            Some("devnet"),
            now_secs(),
        )
        .map_err(denied)?;
        let cert = CompositeSessionCert::parse_canonical(&sent.cert_canonical).map_err(denied)?;
        let pair = [cert.op_p384_public_key, cert.op_mldsa65_public_key];
        if cert.party_id != lock(&self.party).party_id
            || pair != new_pair().public_keys().map_err(denied)?
            || (cert.dnd_serial, cert.ptp_serial) != (1, 2)
            || cert.scopes != recovery::RECOVERY_SCOPES
        {
            return Err(denied("a session of another pair, serial or scope"));
        }
        Ok(OpenSessionResponse { session_id: verified.session_id, expires_at_unix: cert.expires_at })
    }

    fn topology(&self, _: GetPartyTopologyStateRequest) -> Answer<GetPartyTopologyStateResponse> {
        let submitted = lock(&self.submitted).take();
        match submitted {
            Some((changed, true)) => *lock(&self.party) = changed,
            Some((changed, false)) => *lock(&self.submitted) = Some((changed, true)),
            None => {}
        }
        let party = lock(&self.party).clone();
        let roots = party.root_keys.public_keys().map_err(denied)?;
        let ops = pair_of(&party).map_err(denied)?;
        let hosts = party.hosting.hosts.iter().map(|host| HostingTarget {
            participant_uid: format!("PAR::{}", host.participant_uid),
            permission: HostingPermission::Confirmation as i32,
            state: HostingParticipantState::Active as i32,
        });
        Ok(GetPartyTopologyStateResponse {
            synchronizer_id: SYNCHRONIZER.into(),
            dnd_serial: party.dnd_serial,
            root_owner_fingerprints: roots.iter().map(PartyPublicKey::canton_fingerprint).collect(),
            root_threshold: 2,
            ptp_serial: party.ptp_serial,
            confirmation_threshold: party.hosting.confirmation_threshold,
            hosts: hosts.collect(),
            operational_keys: ops.iter().map(descriptor).collect(),
            operational_threshold: 2,
            party_id: party.party_id,
            ..Default::default()
        })
    }

    fn prepare_rotation(&self, request: PrepareKeyRotationRequest) -> Answer<PrepareKeyRotationResponse> {
        let party = lock(&self.party).clone();
        let keys = request.new_keys.iter().map(|key| PartyPublicKey::from_bytes(&key.spki_der));
        let keys: Vec<PartyPublicKey> = keys.collect::<Result<_, _>>().map_err(denied)?;
        let keys: [PartyPublicKey; 2] = keys.try_into().map_err(|_| denied("not a pair"))?;
        let serialized_tx = moved_hosting(&party, &keys);
        Ok(PrepareKeyRotationResponse {
            current_serial: party.ptp_serial,
            next_serial: party.ptp_serial + 1,
            topology_transactions: vec![PreparedTopologyTx {
                tx_kind: "party_to_participant".into(),
                serial: party.ptp_serial + 1,
                tx_hash: topology::topology_transaction_hash(&serialized_tx).to_vec(),
                serialized_tx,
                required_signer_fingerprints: Vec::new(),
            }],
        })
    }

    /// Submits what both roots and both new keys signed.
    fn execute_rotation(&self, request: ExecuteKeyRotationRequest) -> Answer<ExecuteKeyRotationResponse> {
        let mut refuses = lock(&self.refuses);
        if let Some(left) = refuses.checked_sub(1) {
            *refuses = left;
            return Err(Status::invalid_argument("not now"));
        }
        let mut party = lock(&self.party).clone();
        let [signed] = request.signed_transactions.as_slice() else { return Err(denied("not one transaction")) };
        let ops = new_pair();
        let new = ops.public_keys().map_err(denied)?;
        if signed.serialized_tx != moved_hosting(&party, &new) || request.target != RotationTarget::Operational as i32 {
            return Err(denied("another transaction than the one prepared"));
        }
        let hash = topology::topology_transaction_hash(&signed.serialized_tx);
        for key in party.root_keys.public_keys().map_err(denied)?.iter().chain(&new) {
            let by = key.canton_fingerprint();
            let signature = signed.signatures.iter().find(|s| s.signed_by == by).ok_or_else(|| denied("a signature is missing"))?;
            let signature = STANDARD.decode(&signature.signature).map_err(denied)?;
            match key.key_spec() {
                PartyKeySpec::EcP384 => signing_gate::bytes::verify_p384(key, &hash, &signature),
                _ => signing_gate::bytes::verify_mldsa65(key, &hash, &signature),
            }
            .map_err(denied)?;
        }
        party.ptp_serial += 1;
        (party.op_p384_spki, party.op_mldsa65_spki) = (ops.p384_spki, ops.mldsa65_spki);
        let answer = ExecuteKeyRotationResponse {
            success: true,
            active_dnd_serial: party.dnd_serial,
            active_ptp_serial: party.ptp_serial,
            message: String::new(),
        };
        *lock(&self.submitted) = Some((party, false));
        Ok(answer)
    }

    fn control_log(&self, _: GetAgentControlLogRequest) -> Answer<GetAgentControlLogResponse> {
        let log = lock(&self.log);
        let verification = if log.is_empty() { ControlVerification::Unlinked } else { ControlVerification::Verified };
        Ok(GetAgentControlLogResponse {
            entries: log
                .iter()
                .map(|entry| ControlLogEntry {
                    seq: entry.seq(),
                    canonical: entry.bytes().to_vec(),
                    signature: entry.signature().to_vec(),
                    entry_hash: entry.hash().to_string(),
                })
                .collect(),
            stored_head: Some(head(&log)),
            verification: verification as i32,
            server_time: server_time(),
            ..Default::default()
        })
    }

    fn append(&self, request: AppendControlEntriesRequest) -> Answer<AppendControlEntriesResponse> {
        let mut log = lock(&self.log);
        let mut next = log.clone();
        for entry in request.entries {
            let entry = SignedEntry::new(entry.canonical, entry.signature).map_err(|e| denied(e.code_name()))?;
            if !next.iter().any(|held| held.hash() == entry.hash()) {
                next.push(entry);
            }
        }
        let party = agent_control::PartyId::parse(&lock(&self.party).party_id).map_err(|_| denied("the party"))?;
        agent_control::verify_log(Network::Devnet, &party, &next).map_err(|e| denied(e.code_name()))?;
        *log = next;
        Ok(AppendControlEntriesResponse { head: Some(head(&log)), server_time: server_time(), ..Default::default() })
    }
}

fn head(log: &[SignedEntry]) -> ControlHead {
    log.last().map_or_else(ControlHead::default, |entry| ControlHead { seq: entry.seq(), hash: entry.hash().to_string() })
}

fn pair_of(party: &FoundParty) -> Result<[PartyPublicKey; 2]> {
    RootKeys { p384_spki: party.op_p384_spki.clone(), mldsa65_spki: party.op_mldsa65_spki.clone() }.public_keys()
}

/// One of [`SERVICES`], answered by the venue.
#[derive(Clone)]
struct Rpc<const SERVICE: usize>(Arc<Venue>);

impl<const SERVICE: usize> tonic::server::NamedService for Rpc<SERVICE> {
    const NAME: &'static str = SERVICES[SERVICE];
}

struct Call<Q, R>(Arc<Venue>, fn(&Venue, Q) -> Answer<R>);

impl<Q: Send + 'static, R: Send + 'static> tonic::server::UnaryService<Q> for Call<Q, R> {
    type Response = R;
    type Future = Ready<Answer<Response<R>>>;
    fn call(&mut self, request: tonic::Request<Q>) -> Self::Future {
        ready((self.1)(&self.0, request.into_inner()).map(Response::new))
    }
}

impl<B, const SERVICE: usize> tonic::codegen::Service<http::Request<B>> for Rpc<SERVICE>
where
    B: tonic::codegen::Body + Send + 'static,
    B::Error: Into<tonic::codegen::StdError> + Send + 'static,
{
    type Response = http::Response<tonic::body::Body>;
    type Error = Infallible;
    type Future = BoxFuture<Self::Response, Infallible>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), Infallible>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, request: http::Request<B>) -> Self::Future {
        let venue = Arc::clone(&self.0);
        Box::pin(async move {
            macro_rules! answer {
                ($by:path) => {
                    tonic::server::Grpc::new(tonic_prost::ProstCodec::default()).unary(Call(venue, $by), request).await
                };
            }
            Ok(match request.uri().path().rsplit('/').next() {
                Some("GetServiceInfo") => answer!(Venue::service_info),
                Some("GetPartyByRootKeys") => answer!(Venue::party_by_roots),
                Some("OpenSession") => answer!(Venue::open_session),
                Some("GetPartyTopologyState") => answer!(Venue::topology),
                Some("PrepareKeyRotation") => answer!(Venue::prepare_rotation),
                Some("ExecuteKeyRotation") => answer!(Venue::execute_rotation),
                Some("GetControlLog") => answer!(Venue::control_log),
                Some("AppendControlEntries") => answer!(Venue::append),
                _ => Status::unimplemented("another call").into_http(),
            })
        })
    }
}

/// Serves the venue on this host until the runtime ends; its URL.
#[expect(clippy::disallowed_methods, reason = "a test that runs inside its runtime")]
async fn serve(venue: &Arc<Venue>) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(Rpc::<0>(Arc::clone(venue)))
            .add_service(Rpc::<1>(Arc::clone(venue)))
            .add_service(Rpc::<2>(Arc::clone(venue)))
            .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
    );
    url
}

/// The signer's record for the recovery, from the found party alone: no op-cert, and a current pair
/// that nothing holds.
fn recovery_record(found: &FoundParty, tx: &Tx) -> PartyRecord {
    let mut record = trading_party(HINT, &[tx]);
    record.party_id = found.party_id.clone();
    (record.dnd_serial, record.ptp_serial) = (found.dnd_serial, found.ptp_serial);
    record.root_keys.current = found.root_keys.clone();
    record.root_links = found.root_links.clone();
    record.op_keys.current = OpKeys {
        p384_ref: String::new(),
        mldsa65_ref: String::new(),
        p384_spki: found.op_p384_spki.clone(),
        mldsa65_spki: found.op_mldsa65_spki.clone(),
    };
    record.op_keys.pending = Some(new_pair());
    record.op_cert = None;
    record.hosting = found.hosting.clone();
    record.state = PartyState::RotatingOp;
    record.ceremony_order = Some(CeremonyKind::OpRecovery);
    record.check().unwrap();
    record
}

/// A new agent of the party: its folder, its env file and the signer it calls.
struct NewAgent {
    folder: PathBuf,
    socket: PathBuf,
    rpc: String,
    party: FoundParty,
}

impl NewAgent {
    fn config(&self) -> (BaseConfig, Arc<RemoteComposite>) {
        let [PartyPublicKey::EcP384(p384), PartyPublicKey::MlDsa65(mldsa65)] = self.party.root_keys.public_keys().unwrap()
        else {
            panic!("not a composite root pair");
        };
        let link = unix_link(&self.socket);
        let remote = RemoteComposite::connect(&link, Network::Devnet, &self.party.party_id, p384, mldsa65).unwrap();
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = self.rpc.clone();
        config.party_id = self.party.party_id.clone();
        config.canton_chain = Some("devnet".into());
        config.private_key = SealedPartyKey::RemoteCompositeP384MlDsa65(Arc::clone(&remote));
        (config, remote)
    }

    fn env_file(&self) -> PathBuf {
        self.folder.join(".env")
    }

    fn command() -> CeremonyCommands {
        CeremonyCommands::Run {
            remove_host: None,
            threshold: None,
            code: None,
            allow_unlinked_root_rotation: false,
            wait_hours: 1,
            invite_code: None,
            agent_name: None,
            email: None,
        }
    }

    /// `ceremony run`, to its end: what it said, or why it failed.
    async fn run(&self) -> Result<String, String> {
        let (config, remote) = self.config();
        let mut said = Vec::new();
        let ended = recovery::run_command(config, Some(self.env_file()), remote, Self::command(), &mut said).await;
        let said = String::from_utf8(said).unwrap();
        match ended {
            Ok(()) => Ok(said),
            Err(e) => Err(format!("{said}{e:#}")),
        }
    }

    /// `ceremony run`, stopped once the roots' answer to its request is in `record`.
    async fn run_until_answered(&self, signer: &Signer, stick: &mut Stick, record: &mut PartyRecord) -> Vec<u8> {
        tokio::select! {
            ended = self.run() => panic!("ended without an answer: {ended:?}"),
            json = stick.carry(signer, record) => json,
        }
    }

    /// Loses the kept request `json`.
    fn lose(&self, json: &[u8]) {
        fs::remove_file(self.folder.join(format!("ceremonies/{}.json", document_sha256(json)))).unwrap();
    }

    fn store(&self) -> ControlStore {
        let env = ControlEnv { agent_dir: Some(self.folder.clone()), ..Default::default() };
        let party = agent_control::PartyId::parse(&self.party.party_id).unwrap();
        ControlStore::locate(&env, Network::Devnet, &party).unwrap()
    }
}

fn recover(name: &str, linked: bool) {
    let _one = lock(&ONE_AGENT);
    let folder = std::env::temp_dir().join(format!("los-recovery-{}", std::process::id()));
    let _ = fs::remove_dir_all(&folder);
    fs::create_dir(&folder).unwrap();
    agent_logic::agent_dir::set(folder.clone()).unwrap();
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let person = Person::default();

    let stick = Stick::new(folder.join("onboarding"));
    let (party, first, foreign) =
        runtime.block_on(beside_a_session(&stick.dir, Some(HINT), &person, onboarded(&stick)));
    fs::remove_dir_all(&stick.dir).unwrap();
    let lost = pair_of(&party).unwrap();
    let venue = Arc::new(Venue {
        party: Mutex::new(party),
        submitted: Mutex::default(),
        log: Mutex::default(),
        refuses: Mutex::default(),
    });

    // From here on the venue and the text in the password manager are all there is.
    let person = Person { saved: Mutex::new(lock(&person.saved).clone()), ..Default::default() };
    let mut stick = Stick::new(folder.join("stick"));
    let rpc = runtime.block_on(serve(&venue));
    let file = folder.join("party.json");
    let found = runtime.block_on(async {
        airgap::root_pub(&stick.dir, None, &person, &person, &mut Vec::new()).await.unwrap();
        let by = By::new(Some(&stick.dir.join("root-pub.json")), None).unwrap();
        assert!(find_party::find(&rpc, "devnet", &by, &file, &mut Vec::new()).await.unwrap());
        FoundParty::from_json(&fs::read(&file).unwrap()).unwrap()
    });
    let tx = Tx::captured("propose_dvp", "propose_dvp-1").moved(&found.party_id, &[]);
    let mut record = recovery_record(&found, &tx);
    let signer = Signer::start_without_current_op_keys(name, &[&record]);
    let agent = NewAgent { folder: folder.clone(), socket: signer.socket(), rpc, party: found };

    let json = runtime.block_on(beside_a_session(&stick.dir.clone(), None, &person, async {
        let started = agent_logic::signer::resolve_with(&agent.config().0.private_key, &ControlEnv::default())
            .and_then(|signer| SessionManager::load_op_cert(&signer));
        assert!(started.unwrap_err().to_string().contains("run `cloud-agent ceremony run`"));
        agent.run_until_answered(&signer, &mut stick, &mut record).await;
        if linked {
            *lock(&venue.log) = vec![foreign];
            let refused = agent.run().await.unwrap_err();
            assert!(refused.contains("ends at seq 1 under another key"), "{refused}");
            assert!(agent.store().snapshot().unwrap().is_none(), "a foreign log is not taken");
            *lock(&venue.log) = vec![first];
        }
        if linked {
            // While the venue shows no log, the change is asked for without an entry.
            let log = std::mem::take(&mut *lock(&venue.log));
            let json = agent.run_until_answered(&signer, &mut stick, &mut record).await;
            assert!(CeremonyRequest::from_json(&json).unwrap().control_entry_b64.is_none());
            *lock(&venue.log) = log;
        }
        let mut json = agent.run_until_answered(&signer, &mut stick, &mut record).await;
        assert_eq!(CeremonyRequest::from_json(&json).unwrap().control_entry_b64.is_some(), linked);
        if linked {
            *lock(&venue.refuses) = 3;
            let refused = agent.run().await.unwrap_err();
            assert!(refused.contains("nothing was submitted") && !refused.contains("active"), "{refused}");
            // The entry has landed: the log is under the new pair before the ledger is.
            let again = flow::run_command(agent.config().0, Some(agent.env_file()), NewAgent::command()).await;
            assert!(format!("{:#}", again.unwrap_err()).contains("nothing was submitted"));
            fs::remove_dir_all(agent.store().dir()).unwrap();
            assert!(agent.run().await.unwrap_err().contains("nothing was submitted"));
            // Once the kept request is lost too, the next one carries no entry.
            fs::remove_dir_all(agent.store().dir()).unwrap();
            agent.lose(&json);
            json = agent.run_until_answered(&signer, &mut stick, &mut record).await;
            assert!(CeremonyRequest::from_json(&json).unwrap().control_entry_b64.is_none());
        }
        assert_eq!(pair_of(&lock(&venue.party)).unwrap(), lost, "nothing changed on the ledger yet");
        let said = agent.run().await.unwrap();
        assert!(said.contains("The ledger shows the op_recovery: the new keys are active."), "{said}");
        assert_eq!(pair_of(&lock(&venue.party)).unwrap(), new_pair().public_keys().unwrap(), "said once the ledger shows it");
        agent.lose(&json);
        let refused = agent.run().await.unwrap_err();
        assert!(refused.contains("close the ceremony in the signer's record"), "{refused}");
        json
    }));
    assert_eq!(*lock(&person.typed), vec!["sign serial 2"; if linked { 4 } else { 2 }]);

    let keys = new_pair().public_keys().unwrap();
    let kept = agent.store().snapshot().unwrap();
    if linked {
        let new_key = PartyRecord::agent_key(&record.root_keys.current, &new_pair()).unwrap();
        assert_eq!(*kept.unwrap().log.agent_key(), new_key);
        assert_eq!(lock(&venue.log).len(), 2);
    } else {
        assert!(kept.is_none() && lock(&venue.log).is_empty());
    }

    let closed = ceremony::close(&record, &json, record.ceremony_response.as_ref().unwrap()).unwrap();
    assert!(closed.op_keys.previous.is_none() && closed.op_cert.is_some());
    signer.put(&closed);
    let agent = signer.agent(&closed);
    let (expectation, attested) = (tx.expectation_json(), tx.attested("tx-recovered"));
    let consent = FeeConsent::Transaction {
        party_id: &closed.party_id,
        transaction_id: "tx-recovered",
        fees_json: &tx.fees_json,
    };
    let signed = agent
        .signer
        .sign_transaction_with_fees(
            &agent.authorization(),
            &TxHash::for_tests(tx.hash).unwrap(),
            &tx.context(&expectation, "tx-recovered", &attested),
            Some(&consent),
        )
        .unwrap();
    assert_eq!(signed.party_signatures.len(), 2);
    for (signature, key) in signed.party_signatures.iter().zip(&keys) {
        message_signing::verify_canton_hash_signature(key, &tx.hash, &signature.signature).unwrap();
    }
    drop(runtime);
    fs::remove_dir_all(&folder).unwrap();
}

/// [`recover`] on the stack a program's main thread has.
fn recover_as_a_program(name: &'static str, linked: bool) {
    let run = std::thread::Builder::new().stack_size(8 * 1024 * 1024).spawn(move || recover(name, linked));
    run.unwrap().join().unwrap();
}

#[test]
fn an_unlinked_party_comes_back_from_its_root_key_alone() {
    recover_as_a_program("unlinked", false);
}

#[test]
fn a_linked_party_comes_back_from_its_root_key_alone_with_its_control_log() {
    recover_as_a_program("linked", true);
}
