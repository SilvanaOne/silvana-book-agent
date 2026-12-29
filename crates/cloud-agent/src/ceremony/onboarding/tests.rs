use std::fs;
use std::os::unix::fs::{OpenOptionsExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use agent_logic::control_store::ControlEnv;
use agent_logic::secret::SealedPartyKey;
use agent_logic::signer::remote_composite::{TEST_HOST_ROLE, TEST_TOKEN_RING, test_signer_token, test_token_seed};
use agent_logic::signer::{SignerEndpoint, SignerLink, SignerToken};
use agent_store::token::{Revocations, Ring};
use local_operational_signer::tokens::TokenRules;
use local_operational_signer::{Config, admin, serve};
use orderbook_proto::ledger::{OnboardingStatus, PreparedTopologyTx};
use signing_gate::local::{LocalKey, sample};
use signing_gate::policy::tickets::TicketThresholds;
use signing_gate::record::{PartyRecord, document_sha256};
use tokio::sync::oneshot;

use super::*;

/// The hosting participant as the server names it, and as its transactions carry it.
const HOST: &str = "PAR::silvana::1220aaaa";
const PARTICIPANT: &str = "silvana::1220aaaa";

/// Labels of the operational pair and the quote key the signer holds, made for each run.
const OP_P384: &str = "cloud_agent.ceremony.onboarding_op_p384";
const OP_MLDSA65: &str = "cloud_agent.ceremony.onboarding_op_mldsa65";
const QUOTE: &str = "cloud_agent.ceremony.onboarding_quote";

/// `record` naming this run's operational pair and quote key in place of the sample ones.
fn with_run_keys(mut record: PartyRecord) -> PartyRecord {
    let spki = |key: LocalKey| key.spki_hex().unwrap();
    record.op_keys.current.p384_spki = spki(LocalKey::p384(&test_keys::p384::scalar(OP_P384)).unwrap());
    record.op_keys.current.mldsa65_spki = spki(LocalKey::mldsa65(&test_keys::mldsa65::seed(OP_MLDSA65)));
    record.quote_key.current.spki = spki(LocalKey::quote(&test_keys::k256::scalar(QUOTE)).unwrap());
    record
}

/// A reference signer on a thread of its own, holding this run's keys and `record`.
struct Signer {
    dir: PathBuf,
    record: PathBuf,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

fn private_dir(path: &Path) {
    fs::create_dir_all(path).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn write_key(dir: &Path, key_ref: &str, kind: &str, secret: &[u8]) {
    let body = serde_json::json!({ "kind": kind, "secret_hex": hex::encode(secret) });
    let mut file = fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(dir.join(key_ref)).unwrap();
    file.write_all(body.to_string().as_bytes()).unwrap();
}

impl Signer {
    fn start(name: &str, record: &PartyRecord) -> Self {
        let dir = std::env::temp_dir().join(format!("ca-onboarding-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for folder in [dir.clone(), dir.join("records"), dir.join("records/ceremonies"), dir.join("keys"), dir.join("ceremonies")] {
            private_dir(&folder);
        }
        let (keys, op) = (dir.join("keys"), &record.op_keys.current);
        write_key(&keys, &op.p384_ref, "p384", &test_keys::p384::scalar(OP_P384));
        write_key(&keys, &op.mldsa65_ref, "mldsa65", &test_keys::mldsa65::seed(OP_MLDSA65));
        write_key(&keys, &record.quote_key.current.key_ref, "secp256k1", &test_keys::k256::scalar(QUOTE));
        let path = admin::write_new_record(&dir.join("records"), record).unwrap();
        let ring = Ring::parse(&agent_store::token::ring_entry(&test_token_seed(), TEST_TOKEN_RING).unwrap()).unwrap();
        let config = Config {
            socket: dir.join("s.sock"),
            records: dir.join("records"),
            store: dir.join("records"),
            keys: dir.join("keys"),
            tokens: TokenRules::new(ring, Revocations::default(), signing_gate::Network::Devnet, TEST_HOST_ROLE).unwrap(),
            allow_uids: Vec::new(),
            allow_own_uid: true,
            thresholds: TicketThresholds::parse("").unwrap(),
        };
        let (stop, stopped) = oneshot::channel::<()>();
        let thread = std::thread::Builder::new()
            .name(format!("signer-{name}"))
            .spawn(move || {
                let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
                rt.block_on(serve(config, async {
                    let _ = stopped.await;
                }))
                .unwrap();
            })
            .unwrap();
        for _ in 0..300 {
            if std::os::unix::net::UnixStream::connect(dir.join("s.sock")).is_ok() {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        Self { dir, record: path, stop: Some(stop), thread: Some(thread) }
    }

    fn remote(&self, record: &PartyRecord) -> Arc<RemoteComposite> {
        let link = SignerLink {
            endpoint: SignerEndpoint::Unix(self.dir.join("s.sock")),
            token: Some(SignerToken::new(&test_signer_token("lp-01", "devnet").unwrap()).unwrap()),
        };
        let [p384, mldsa65] = record.root_keys.current.public_keys().unwrap();
        let (PartyPublicKey::EcP384(p384), PartyPublicKey::MlDsa65(mldsa65)) = (p384, mldsa65) else {
            panic!("not a composite root pair");
        };
        RemoteComposite::connect(&link, agent_control::Network::Devnet, &record.party_id, p384, mldsa65).unwrap()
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

/// The ledger service as far as onboarding uses it: it answers with the four transactions and
/// keeps what is submitted.
struct Fake {
    party_id: String,
    transactions: Vec<Vec<u8>>,
    registered: usize,
    submitted: Vec<SubmitCompositeOnboardingSignaturesRequest>,
}

impl Ledger for Fake {
    async fn register(&mut self, request: RegisterCompositeAgentRequest) -> Result<RegisterCompositeAgentResponse, tonic::Status> {
        assert_eq!(request.registration_signatures.len(), 2, "the operational pair signs the registration");
        assert!(request.extra_hosts.is_empty() && request.confirmation_threshold == 1);
        self.registered = self.registered.saturating_add(1);
        Ok(RegisterCompositeAgentResponse {
            success: true,
            message: String::new(),
            waiting_list_id: 7,
            status: OnboardingStatus::SignatureRequired as i32,
            party_id: self.party_id.clone(),
            synchronizer_id: "global-domain::1220".into(),
            silvana_participant_uid: HOST.into(),
            topology_transactions: self
                .transactions
                .iter()
                .map(|tx| PreparedTopologyTx {
                    tx_kind: String::new(),
                    serial: 1,
                    serialized_tx: tx.clone(),
                    tx_hash: topology::topology_transaction_hash(tx).to_vec(),
                    required_signer_fingerprints: Vec::new(),
                })
                .collect(),
            multi_hash: None,
        })
    }

    async fn submit(
        &mut self,
        request: SubmitCompositeOnboardingSignaturesRequest,
    ) -> Result<SubmitCompositeOnboardingSignaturesResponse, tonic::Status> {
        let party_id = request.party_id.clone();
        self.submitted.push(request);
        Ok(SubmitCompositeOnboardingSignaturesResponse { success: true, party_id, ptp_serial: 1, ..Default::default() })
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_party_registers_waits_for_its_hosting_then_is_answered_submitted_and_closed() {
    let (record, _) = sample::verified_onboarding("lp-1").unwrap();
    let mut record = with_run_keys(record);
    record.hosting.hosts.clear();
    let hosting = Hosting {
        hosts: vec![signing_gate::record::Host { participant_uid: PARTICIPANT.into(), permission: 2, onboarding: false }],
        confirmation_threshold: 1,
    };
    let signer = Signer::start("flow", &record);
    let remote = signer.remote(&record);
    let agent = agent_logic::signer::resolve_with(SealedPartyKey::RemoteCompositeP384MlDsa65(Arc::clone(&remote)), &ControlEnv::default())
        .unwrap();
    assert_eq!(crate::ledger_client::payment_tries(&agent, 5), 1, "a remote signer is asked once for a payment");
    let roots = record.root_keys.current.public_keys().unwrap();
    let ops = record.op_keys.current.public_keys().unwrap();
    let transactions = topology::fixtures::onboarding(&record.party_id, &roots, &ops, &[(PARTICIPANT.into(), 2, 4)], 1);
    let mut ledger = Fake { party_id: record.party_id.clone(), transactions, registered: 0, submitted: Vec::new() };
    let flags = OnboardFlags { invite_code: Some("AGT-TESTINVITE1".into()), agent_name: Some("lp-1".into()), email: None };
    let folder = signer.dir.join("ceremonies");
    let mut out = Vec::new();

    let keys = remote.refresh().unwrap();
    assert!(applies(&keys, &folder, &record.party_id, &record.network).unwrap(), "the record orders the onboarding");
    let registered = register(&record.party_id, &agent, &remote, &keys, &flags, &mut ledger).await.unwrap();
    assert_eq!(registered.registration.hosting_participant, PARTICIPANT);
    assert_eq!(registered.invite_with_commitment, None, "this invite has no link part");
    let stop = request_for(&remote, &keys, &registered).unwrap_err().to_string();
    assert!(stop.contains("record hosting") && stop.contains(&format!("--host {PARTICIPANT}=confirmation")), "{stop}");
    let mut first = serde_json::to_vec_pretty(&registered.registration).unwrap();
    first.push(b'\n');
    flow::keep_replacing(&registration_path(&folder), &first).unwrap();

    admin::set_hosting(&signer.record, &[format!("{PARTICIPANT}=confirmation")], 1).unwrap();
    let keys = remote.refresh().unwrap();
    assert_eq!(keys.hosting, hosting);
    let again = OnboardFlags::default().or_kept(kept_registration(&folder).unwrap().as_ref(), &record.party_id);
    assert_eq!(again, flags, "a run again needs no flags");
    let registered = register(&record.party_id, &agent, &remote, &keys, &again, &mut ledger).await.unwrap();
    assert_eq!(ledger.registered, 2, "a run again registers again, as the server allows");
    let request = request_for(&remote, &keys, &registered).unwrap();
    let json = flow::request_bytes(&request).unwrap();
    let path = folder.join(format!("{}.json", document_sha256(&json)));
    flow::keep(&path, &json).unwrap();
    let mut kept = serde_json::to_vec_pretty(&registered.registration).unwrap();
    kept.push(b'\n');
    flow::keep_replacing(&registration_path(&folder), &kept).unwrap();
    assert_eq!(kept_request(&folder, &remote, &keys).unwrap().map(|(p, _, _)| p), Some(path.clone()), "a run again finds the kept request");
    // A hand-over cut short: kept here, unknown to the signer, so a run again hands it over
    let mut said = Vec::new();
    let fresh = fresh_kept_request(&folder, &remote, &keys, &mut said).unwrap().map(|(p, _, _)| p);
    assert_eq!(fresh, Some(path.clone()));
    let said = String::from_utf8(said).unwrap();
    assert!(said.contains("Handed the kept onboarding request to the signer again") && said.contains(&document_sha256(&json)), "{said}");
    assert!(flow::held_response(&remote, &json).unwrap().is_none(), "the roots have not answered");

    let (_, mut response) = sample::ceremony_response(&request).unwrap();
    response.request_sha256 = document_sha256(&json);
    let answer = signer.dir.join("response.json");
    fs::write(&answer, serde_json::to_vec(&response).unwrap()).unwrap();
    admin::import_response(&signer.record, &answer).unwrap();
    let held = flow::held_response(&remote, &json).unwrap().unwrap();
    assert_eq!(held, response);

    let registration = kept_registration(&folder).unwrap().unwrap();
    let answered = Answered { request: &request, json: &json, response: &held };
    submit(&agent, &remote, answered, &registration, &mut ledger, &mut out).await.unwrap();
    flow::keep(&flow::submitted_marker(&path), b"submitted\n").unwrap();
    let [submitted] = ledger.submitted.as_slice() else {
        panic!("one submission");
    };
    assert_eq!(submitted.waiting_list_id, 7);
    let counts: Vec<usize> = submitted.signed_transactions.iter().map(|tx| tx.signatures.len()).collect();
    assert_eq!(counts, vec![1, 1, 2, 4], "a delegation its own root; the namespace both; the hosting both roots and the pair");
    assert_eq!(submitted.request_signatures.len(), 2);

    admin::close_ceremony(&signer.record).unwrap();
    wait_for_close(&remote, Duration::from_secs(5), &mut out).await.unwrap();
    let ended = flow::wait_for_response(&remote, &json, Duration::from_secs(3_600), "late").await.unwrap_err();
    assert!(format!("{ended:#}").contains("no longer orders this onboarding ceremony"), "{ended:#}");
    let keys = remote.refresh().unwrap();
    assert_eq!((keys.party_state, keys.dnd_serial, keys.ptp_serial), (PartyState::Active, 1, 1));
    assert!(keys.op_cert.is_some());
    assert!(applies(&keys, &folder, &record.party_id, &record.network).unwrap(), "closed, with its ledger steps still to run");
    assert_eq!(closed_unsubmitted(&folder, &remote).unwrap(), None, "submitted before the close");
    flow::keep_replacing(&folder.join(DONE_FILE), done_text("other::1220ab", &record.network).as_bytes()).unwrap();
    assert!(applies(&keys, &folder, &record.party_id, &record.network).unwrap(), "another party's steps ran here");
    flow::keep_replacing(&folder.join(DONE_FILE), done_text(&record.party_id, &record.network).as_bytes()).unwrap();
    assert!(!applies(&keys, &folder, &record.party_id, &record.network).unwrap(), "nothing left once they ran");
    let told = |keys: &RemoteKeys, network: &str| {
        let mut out = Vec::new();
        tell_finished(keys, &folder, &record.party_id, network, &mut out).unwrap();
        String::from_utf8(out).unwrap()
    };
    assert_eq!(told(&keys, &record.network), format!("Onboarded {}.\n", record.party_id), "told again");
    assert_eq!(told(&keys, "testnet"), "", "the steps ran on another network");
    let mut ordered = RemoteKeys::clone(&keys);
    ordered.ceremony_order = Some(CeremonyKind::Genesis);
    assert_eq!(told(&ordered, &record.network), "", "a ceremony is ordered");
    flow::keep_replacing(&folder.join(DONE_FILE), b"done\n").unwrap();
    assert!(!applies(&keys, &folder, &record.party_id, &record.network).unwrap(), "an older marker of this folder's party");
    // Closed before the submission was marked: the run stops instead of waiting for an activation
    flow::kept_forget(&flow::submitted_marker(&path));
    assert_eq!(closed_unsubmitted(&folder, &remote).unwrap(), Some(path.clone()));
}

#[test]
fn hostings_are_the_same_in_any_order() {
    let host = |uid: &str, permission: i32| signing_gate::record::Host { participant_uid: uid.into(), permission, onboarding: false };
    let a = Hosting { hosts: vec![host("PAR::a", 2), host("PAR::b", 3)], confirmation_threshold: 1 };
    let b = Hosting { hosts: vec![host("PAR::b", 3), host("PAR::a", 2)], confirmation_threshold: 1 };
    assert!(same_hosting(&a, &b));
    assert!(!same_hosting(&a, &Hosting { confirmation_threshold: 2, ..b.clone() }));
    assert!(!same_hosting(&a, &Hosting { hosts: vec![host("PAR::a", 2)], confirmation_threshold: 1 }));
    assert_eq!(hosts_text(&Hosting { hosts: Vec::new(), confirmation_threshold: 1 }), "no hosts");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_evidence_is_kept_under_the_control_lease_in_the_agents_store() {
    use agent_logic::control_store::{ControlStore, PendingInviteLink};
    use agent_logic::store::{MemoryStore, Scope, StoreHandle};
    let seed = test_keys::seed32("cloud_agent.ceremony.evidence_party");
    let party = agent_logic::control_store::testing::party_for(seed, "agent-1").unwrap();
    let handle = StoreHandle::in_memory(Scope::new("devnet", party.as_str()).unwrap(), &MemoryStore::new()).unwrap();
    let store = ControlStore::in_store(handle, agent_control::Network::Devnet, &party);
    let evidence = RegisterEvidence {
        public_key_hex: "00".into(),
        invite_code: "AGT-x".into(),
        canonical_b64: "Y2Fu".into(),
        signature_b64: "c2ln".into(),
        recorded_at: 5,
    };
    assert!(store.write_evidence(&evidence).is_err(), "a write without the control lease is refused");
    keep_evidence_in(&store, &evidence, Some("AGT-x-y")).await.unwrap();
    assert_eq!(store.read_evidence().unwrap(), Some(evidence));
    let invite = PendingInviteLink { invite_with_commitment: "AGT-x-y".into() };
    assert_eq!(store.read_pending_invite_link().unwrap(), Some(invite));
}

#[test]
fn a_kept_registration_fills_the_flags_left_out_and_an_older_one_still_reads() {
    let older = br#"{"party_id":"p::1220aa","waiting_list_id":7,"hosting_participant":"h::1220bb","invite_code":"AGT-X"}"#;
    let kept: Registration = serde_json::from_slice(older).unwrap();
    assert_eq!((kept.agent_name.as_deref(), kept.email.as_deref()), (None, None));
    let filled = OnboardFlags::default().or_kept(Some(&kept), "p::1220aa");
    assert_eq!(filled, OnboardFlags { invite_code: Some("AGT-X".into()), agent_name: None, email: None });
    let given = OnboardFlags { invite_code: Some("AGT-Y".into()), agent_name: Some("a".into()), email: None };
    assert_eq!(given.clone().or_kept(Some(&kept), "p::1220aa"), given, "flags given win");
    assert_eq!(OnboardFlags::default().or_kept(Some(&kept), "q::1220cc"), OnboardFlags::default(), "another party's");
}
