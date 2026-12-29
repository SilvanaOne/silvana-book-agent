//! The operator's commands on the reference signer's files: a new record for an onboarding, its
//! hosting and order, a ceremony's answer and close, and an agent's config in the store.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::fs;
use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
use std::path::{Path, PathBuf};

use agent_store::{ConfigSource as _, Scope};
use local_operational_signer::admin::{self, NewRecord};
use local_operational_signer::keys::{self, KeyKind};
use signing_gate::local::sample;
use signing_gate::record::{CeremonyKind, PartyState, RootKeys, document_sha256};

struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("los-admin-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("records/ceremonies")).unwrap();
        for path in [dir.clone(), dir.join("records"), dir.join("records/ceremonies")] {
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        Self(dir)
    }

    fn records(&self) -> PathBuf {
        self.0.join("records")
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn party(tag: char) -> String {
    format!("{tag}{tag}::1220{}", tag.to_string().repeat(64))
}

fn server_env(dir: &Path, extra: &str) -> PathBuf {
    let path = dir.join(format!("server-{}.env", extra.len()));
    let ledger = bs58::encode(test_keys::dummy::<32>("admin.ledger_key")).into_string();
    let dso = format!("DSO::1220{}", "c".repeat(64));
    let text = format!(
        "DSO={}\nPARTY_FEE={}\nPARTY_PREPAID_TRAFFIC={}\nPARTY_TRAFFIC_FEE={}\nPARTY_SETTLEMENT_OPERATOR={}\nLEDGER_SERVICE_PUBLIC_KEY={ledger}\nORDERBOOK_GRPC_URL=https://orderbook-devnet.example:443\n{extra}",
        dso,
        party('f'),
        party('b'),
        party('e'),
        party('d'),
    );
    fs::write(&path, text).unwrap();
    path
}

fn root_pub(dir: &Path, namespace: Option<&str>) -> PathBuf {
    let roots = RootKeys {
        p384_spki: sample::p384_spki_hex(sample::ROOT_P384_SEED).unwrap(),
        mldsa65_spki: sample::mldsa65_spki_hex(sample::ROOT_MLDSA65_SEED).unwrap(),
    };
    let [p384, mldsa65] = roots.public_keys().unwrap();
    let json = serde_json::json!({
        "p384_spki": roots.p384_spki,
        "mldsa65_spki": roots.mldsa65_spki,
        "p384_fingerprint": p384.canton_fingerprint(),
        "mldsa65_fingerprint": mldsa65.canton_fingerprint(),
        "namespace": namespace.map_or_else(|| sample::namespace().unwrap(), str::to_owned),
    });
    let path = dir.join(format!("root-pub-{}.json", namespace.is_some()));
    fs::write(&path, json.to_string()).unwrap();
    path
}

#[test]
fn a_new_record_provisions_an_onboarding_from_the_roots_keys_and_server() {
    let d = Dir::new("new");
    let keys = d.0.join("keys");
    for (name, kind) in [("op-p384", KeyKind::P384), ("op-mldsa65", KeyKind::Mldsa65), ("quote", KeyKind::Secp256k1)] {
        keys::generate(&keys, name, kind).unwrap();
    }
    let markets = vec![format!("CC-USDC,DSO::1220{},Amulet,{},USDC", "c".repeat(64), party('a'))];
    fn new_args<'a>(root_pub: &'a Path, server_env: &'a Path, keys: &'a Path, markets: &'a [String]) -> NewRecord<'a> {
        NewRecord {
            root_pub,
            hint: "drill",
            lp: "lp-08",
            network: "devnet",
            keys,
            op_p384: "op-p384",
            op_mldsa65: "op-mldsa65",
            quote: "quote",
            server_env,
            markets,
            observe: false,
        }
    }
    let args = |root_pub, server_env| new_args(root_pub, server_env, &keys, &markets);
    let (good_roots, good_env) = (root_pub(&d.0, None), server_env(&d.0, ""));
    let record = admin::new_record(&args(&good_roots, &good_env)).unwrap();
    assert_eq!(record.policy_mode, signing_gate::record::PolicyMode::Enforce, "a new record enforces its rules");
    assert_eq!(record.party_id, format!("drill::{}", sample::namespace().unwrap()));
    assert_eq!((record.state, record.ceremony_order), (PartyState::Provisioning, Some(CeremonyKind::Onboarding)));
    assert_eq!((record.caller.as_str(), record.lp_id.as_str()), ("lp-08-signer", "lp-08"));
    assert!(record.op_cert.is_none() && record.hosting.hosts.is_empty());
    assert_eq!(record.markets.len(), 1);
    let path = admin::write_new_record(&d.records(), &record).unwrap();
    assert_eq!(fs::metadata(&path).unwrap().mode() & 0o777, 0o600);
    assert!(admin::write_new_record(&d.records(), &record).is_err(), "never replaced");
    assert_eq!(admin::read_record(&path).unwrap(), record);

    let wrong_namespace = root_pub(&d.0, Some("1220ffff"));
    assert!(admin::new_record(&args(&wrong_namespace, &good_env)).is_err(), "a namespace that is not the keys'");
    let thin_env = d.0.join("thin.env");
    fs::write(&thin_env, "DSO=x\n").unwrap();
    assert!(admin::new_record(&args(&good_roots, &thin_env)).is_err(), "a server env without the pins");
    let no_lp = NewRecord { lp: "drill-8", ..args(&good_roots, &good_env) };
    assert!(admin::new_record(&no_lp).is_err(), "an LP is lp-NN");
}

#[test]
fn an_onboarding_is_hosted_answered_closed_and_then_ordered_a_genesis() {
    let d = Dir::new("ceremony");
    let (mut record, request) = sample::verified_onboarding("lp-1").unwrap();
    let hosting = record.hosting.clone();
    record.hosting.hosts.clear();
    let path = admin::write_new_record(&d.records(), &record).unwrap();

    let silvana = format!("{}=confirmation", hosting.hosts.first().unwrap().participant_uid);
    assert!(admin::set_hosting(&path, std::slice::from_ref(&silvana), 2).is_err(), "more than its confirming hosts");
    assert!(admin::set_hosting(&path, &["PAR::x".to_string()], 1).is_err());
    assert!(admin::set_hosting(&path, &[silvana.clone(), silvana.clone()], 1).is_err(), "a host named twice");
    let hosted = admin::set_hosting(&path, &[silvana], 1).unwrap();
    assert_eq!(hosted.hosting, hosting);

    let (json, response) = sample::ceremony_response(&request).unwrap();
    let answer = d.0.join("response.json");
    fs::write(&answer, serde_json::to_vec(&response).unwrap()).unwrap();
    assert!(admin::import_response(&path, &answer).is_err(), "the signer kept no such request");
    fs::write(d.records().join("ceremonies").join(format!("{}.json", document_sha256(&json))), &json).unwrap();
    let (_, rotation) = sample::verified_op_rotation("lp-1").unwrap();
    let (other_json, other) = sample::ceremony_response(&rotation).unwrap();
    fs::write(d.records().join("ceremonies").join(format!("{}.json", document_sha256(&other_json))), &other_json).unwrap();
    let other_answer = d.0.join("other.json");
    fs::write(&other_answer, serde_json::to_vec(&other).unwrap()).unwrap();
    assert!(admin::import_response(&path, &other_answer).is_err(), "an answer to another ceremony");
    assert!(admin::close_ceremony(&path).is_err(), "nothing imported yet");

    let answered = admin::import_response(&path, &answer).unwrap();
    assert_eq!(answered.ceremony_response.as_ref(), Some(&response));
    assert!(admin::set_order(&path, CeremonyKind::Genesis).is_err(), "an answer is held");
    let closed = admin::close_ceremony(&path).unwrap();
    assert_eq!((closed.state, closed.dnd_serial, closed.ptp_serial), (PartyState::Active, 1, 1));
    assert!(closed.op_cert.is_some() && closed.ceremony_response.is_none());
    assert!(admin::set_hosting(&path, &[format!("{}=confirmation", hosting.hosts.first().unwrap().participant_uid)], 1).is_err(), "a live party's hosting changes by ceremony");

    let ordered = admin::set_order(&path, CeremonyKind::Genesis).unwrap();
    assert_eq!((ordered.state, ordered.ceremony_order), (PartyState::Active, Some(CeremonyKind::Genesis)));
    assert_eq!(admin::read_record(&path).unwrap(), ordered);
}

#[tokio::test]
async fn the_agents_config_holds_the_servers_values_and_the_records_party_but_no_key() {
    let d = Dir::new("config");
    let (record, _) = sample::verified_onboarding("lp-1").unwrap();
    let path = admin::write_new_record(&d.records(), &record).unwrap();
    for refused in ["PARTY_AGENT_OP_P384_PRIVATE_KEY=x\n", "AGENT_CONTROL_HEAD=1:ab\n", "SIGNER_JWT=x\n"] {
        assert!(admin::put_config(&path, &server_env(&d.0, refused), None, None).is_err(), "{refused}");
    }
    let toml = d.0.join("agent.toml");
    fs::write(&toml, "role = \"trader\"\n").unwrap();
    let env = server_env(&d.0, "CANTON_CHAIN=mainnet\n");
    let dir = admin::put_config(&path, &env, Some(&toml), None).unwrap();
    assert_eq!(fs::metadata(dir.join("env")).unwrap().mode() & 0o777, 0o600);
    let apart = d.0.join("store");
    let in_store = admin::put_config(&path, &env, Some(&toml), Some(&apart)).unwrap();
    assert!(in_store.starts_with(&apart) && in_store.join("env").is_file(), "the store folder serve names");

    let store = agent_store::dir::DirStore::open(d.records()).unwrap();
    let config = store.config(&Scope::new("devnet", &record.party_id).unwrap()).await.unwrap();
    let value = |name: &str| config.env.iter().find(|(n, _)| n == name).map(|(_, v)| v.as_str());
    assert_eq!(value("CANTON_CHAIN"), Some("devnet"), "the record's network wins");
    assert_eq!(value("PARTY_AGENT"), Some(record.party_id.as_str()));
    assert_eq!(value("PARTY_AGENT_ROOT_P384_PUBLIC_KEY"), Some(record.root_keys.current.p384_spki.as_str()));
    assert_eq!(value("ORDERBOOK_GRPC_URL"), Some("https://orderbook-devnet.example:443"));
    assert_eq!(config.agent_toml.as_deref(), Some("role = \"trader\"\n"));
}

/// Writes `record` over its file, as an operator's edit would.
fn rewrite(path: &Path, record: &signing_gate::record::PartyRecord) {
    fs::write(path, serde_json::to_vec_pretty(record).unwrap()).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o600)).unwrap();
}

// An order set the state it needed from any state, so a retired party could come back
#[test]
fn orders_come_only_from_the_states_they_follow() {
    let d = Dir::new("orders");
    let (record, _) = sample::verified_onboarding("lp-1").unwrap();
    let path = admin::write_new_record(&d.records(), &record).unwrap();
    assert!(admin::set_order(&path, CeremonyKind::Onboarding).is_ok(), "a fresh record");
    assert!(admin::set_order(&path, CeremonyKind::Genesis).is_err(), "nothing but onboarding before it closes");

    let mut active = admin::read_record(&path).unwrap();
    active.state = PartyState::Active;
    active.ceremony_order = None;
    (active.dnd_serial, active.ptp_serial) = (1, 1);
    active.op_cert = Some(sample::op_cert(&active).unwrap());
    rewrite(&path, &active);
    assert!(admin::set_order(&path, CeremonyKind::Onboarding).is_err(), "an onboarded party");
    let owners = admin::set_order(&path, CeremonyKind::OwnerKeys).unwrap_err().to_string();
    assert!(owners.contains("takes no payment orders"), "{owners}");
    assert!(admin::set_order(&path, CeremonyKind::Genesis).is_ok());
    assert!(admin::set_order(&path, CeremonyKind::Genesis).is_ok(), "the same order again");

    let (rotating, _) = sample::verified_op_rotation("lp-1").unwrap();
    rewrite(&path, &rotating);
    assert!(admin::set_order(&path, CeremonyKind::OpRotation).is_ok(), "the rotation under way, ordered again");
    assert!(admin::set_order(&path, CeremonyKind::Genesis).is_err(), "another order mid-rotation");

    for state in [PartyState::Retiring, PartyState::Retired] {
        let mut ending = admin::read_record(&path).unwrap();
        (ending.state, ending.ceremony_order) = (state, None);
        rewrite(&path, &ending);
        for kind in CeremonyKind::ALL {
            assert!(admin::set_order(&path, kind).is_err(), "{state:?} {kind:?}");
        }
    }
}

// Signing tied a token to the record's caller and the store to its LP, with nothing tying them
#[test]
fn a_record_names_its_lps_signer_and_no_two_records_share_a_party() {
    let d = Dir::new("unique");
    let (record, _) = sample::verified_onboarding("lp-1").unwrap();
    let mut stray = record.clone();
    stray.caller = "lp-02-signer".into();
    assert!(stray.check().is_err(), "a caller that is not its LP's signer");
    admin::write_new_record(&d.records(), &record).unwrap();
    let mut same_party = record.clone();
    same_party.lp_id = "lp-02".into();
    same_party.caller = "lp-02-signer".into();
    assert!(admin::write_new_record(&d.records(), &same_party).is_err(), "another LP for the same party");
}

// The temporary file had one fixed name and the no-replace check ran before the rename
#[test]
fn records_are_written_whole_under_a_private_lock_with_no_temporary_file_left() {
    let d = Dir::new("writes");
    let (record, _) = sample::verified_onboarding("lp-1").unwrap();
    let path = admin::write_new_record(&d.records(), &record).unwrap();
    assert!(admin::write_new_record(&d.records(), &record).is_err(), "an existing record is not replaced");
    admin::set_order(&path, CeremonyKind::Onboarding).unwrap();
    let left: Vec<String> = fs::read_dir(d.records())
        .unwrap()
        .filter_map(|e| e.ok().map(|e| e.file_name().to_string_lossy().into_owned()))
        .filter(|n| n.ends_with(".tmp"))
        .collect();
    assert!(left.is_empty(), "{left:?}");
    let lock = fs::metadata(d.records().join(".admin.lock")).unwrap();
    assert_eq!(lock.permissions().mode() & 0o777, 0o600);
}

// The ring was opened by path after a separate check, and the seed that mints every token not checked
#[test]
fn private_files_are_read_only_as_checked_through_the_open_file() {
    use std::os::unix::fs::MetadataExt as _;
    let d = Dir::new("private");
    let owner = fs::metadata(&d.0).unwrap().uid();
    let file = d.0.join("seed");
    fs::write(&file, "secret\n").unwrap();
    fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
    let read = |path: &Path, secret: bool| local_operational_signer::read_private(path, owner, "seed file", 1024, secret);
    assert_eq!(read(&file, true).unwrap().as_str(), "secret\n");
    let link = d.0.join("link");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    assert!(read(&link, false).is_err(), "a link");
    fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(read(&file, true).is_err(), "a secret others may read");
    assert!(read(&file, false).is_ok(), "a public file nobody else may write");
    fs::set_permissions(&d.0, fs::Permissions::from_mode(0o777)).unwrap();
    assert!(read(&file, false).is_err(), "in a folder others may write");
    fs::set_permissions(&d.0, fs::Permissions::from_mode(0o700)).unwrap();
}
