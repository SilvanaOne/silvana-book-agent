//! The agent's transaction hasher against canton-ledger's on the same bytes: Canton's own
//! vectors, the captured transactions in tx-verifier's fixtures, generated transactions
//! and mutated bytes. The two must answer alike every time: the same hash, or no hash.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing, clippy::string_slice)]

use std::path::{Path, PathBuf};
use std::process::Command;

use api::interactive as ipb;
use api::interactive::transaction::v1 as node;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use canton_ledger::proto as api;
use hash_oracle::{Answer, answers, generate, replay, vendored};
use prost::Message as _;

const FIXTURES: &str = concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/../../crates/tx-verifier/tests/fixtures"
);

/// The captured transactions in tx-verifier's fixtures: 21 DevNet records, 3 LocalNet
/// transfer offers and 2 LocalNet subscription requests.
const FIXTURE_RECORDS: usize = 26;

/// DevNet captures kept out of git, in a `local/` folder of their own, and their record counts.
/// Where one is absent its records are skipped, with a note.
const LOCAL_CAPTURES: [(&str, &str, usize); 3] = [
    ("devnet-20261124", "atomic_dvp_settle", 5),
    ("devnet-20261217", "create_atomic_dvp_venue", 1),
    ("devnet-20261217", "update_venue_key", 2),
];

// ---------------------------------------------------------------------------------------
// Canton's vectors (`protocol/hash` `NodeHashTest` and `MetadataHashTest`), built as the
// API protos a participant returns, as canton-ledger's own tests build them.
// ---------------------------------------------------------------------------------------

const CID: &str = "0007e7b5534931dfca8e1b485c105bae4e10808bd13ddc8e897f258015f9d921c5";
const CREATE_SEED: &str = "926bbb6f341bc0092ae65d06c6e284024907148cc29543ef6bff0930f5d52c19";
const EXERCISE_SEED: &str = "a867edafa1277f46f879ab92c373a15c2d75c5d86fec741705cee1eb01ef8c9e";
const KEY_HASH: &str = "4d1741d27564ab1f1e74873034760583a1a71edaa90dbad6be3a78c0bf3eec7c";
/// Canton's hash of the whole prepared transaction under V2 and under V3.
const V2_HASH: &str = "8c311c848db25d36b36fbd59f9483714a11688c2214e3c7cae3e028763520250";
const V3_HASH: &str = "db37e4e251b83196260900fd43aacf934e1893b7ac58db4c1bfa8ced432b3b84";

fn hash(text: &str) -> [u8; 32] {
    hex::decode(text).unwrap().try_into().unwrap()
}

fn identifier(package: &str, module: &str, name: &str) -> api::Identifier {
    api::Identifier {
        package_id: package.to_string(),
        module_name: module.to_string(),
        entity_name: name.to_string(),
    }
}

fn text(value: &str) -> api::Value {
    api::Value {
        sum: Some(api::value::Sum::Text(value.to_string())),
    }
}

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(ToString::to_string).collect()
}

fn create() -> node::Create {
    node::Create {
        lf_version: "2.1".to_string(),
        contract_id: CID.to_string(),
        package_name: "package-name-0".to_string(),
        template_id: Some(identifier("package", "module", "name")),
        argument: Some(text("hello")),
        signatories: strings(&["alice", "bob"]),
        stakeholders: strings(&["alice", "charlie"]),
        key: None,
    }
}

fn fetch() -> node::Fetch {
    node::Fetch {
        lf_version: "2.1".to_string(),
        contract_id: CID.to_string(),
        package_name: "package-name-0".to_string(),
        template_id: Some(identifier("package", "module", "name")),
        signatories: strings(&["alice"]),
        stakeholders: strings(&["charlie"]),
        acting_parties: strings(&["alice", "bob"]),
        interface_id: None,
        key: None,
        by_key: false,
    }
}

fn exercise(children: &[&str]) -> node::Exercise {
    node::Exercise {
        lf_version: "2.1".to_string(),
        contract_id: CID.to_string(),
        package_name: "package-name-0".to_string(),
        template_id: Some(identifier("package", "module", "name")),
        signatories: strings(&["alice"]),
        stakeholders: strings(&["charlie"]),
        acting_parties: strings(&["alice", "bob"]),
        interface_id: Some(identifier("package", "interface_module", "interface_name")),
        choice_id: "choice".to_string(),
        chosen_value: Some(api::Value {
            sum: Some(api::value::Sum::Int64(31380)),
        }),
        consuming: true,
        children: strings(children),
        exercise_result: Some(text("result")),
        choice_observers: strings(&["david"]),
        key: None,
        by_key: false,
    }
}

fn wrap(id: &str, node_type: node::node::NodeType) -> ipb::daml_transaction::Node {
    ipb::daml_transaction::Node {
        node_id: id.to_string(),
        versioned_node: Some(ipb::daml_transaction::node::VersionedNode::V1(node::Node {
            node_type: Some(node_type),
        })),
    }
}

/// Roots `create` and `rollback`, the rollback holding `fetch` and `exercise`, the
/// exercise holding `create` and `fetch` again.
fn transaction() -> ipb::DamlTransaction {
    ipb::DamlTransaction {
        version: "2.1".to_string(),
        roots: strings(&["0", "3"]),
        nodes: vec![
            wrap("0", node::node::NodeType::Create(create())),
            wrap("1", node::node::NodeType::Fetch(fetch())),
            wrap("2", node::node::NodeType::Exercise(exercise(&["0", "1"]))),
            wrap(
                "3",
                node::node::NodeType::Rollback(node::Rollback {
                    children: strings(&["1", "2"]),
                }),
            ),
        ],
        node_seeds: vec![
            ipb::daml_transaction::NodeSeed {
                node_id: 0,
                seed: hex::decode(CREATE_SEED).unwrap(),
            },
            ipb::daml_transaction::NodeSeed {
                node_id: 2,
                seed: hex::decode(EXERCISE_SEED).unwrap(),
            },
        ],
    }
}

fn disclosed(cid: &str, party: &str) -> node::Create {
    node::Create {
        lf_version: "2.1".to_string(),
        contract_id: cid.to_string(),
        package_name: "PkgName".to_string(),
        template_id: Some(identifier("-dummyPkg-", "DummyModule", "dummyName")),
        argument: Some(api::Value {
            sum: Some(api::value::Sum::ContractId(
                "0097a092402108f5593bac7fb3c909cd316910197dd98d603042a45ab85c81e0fd".to_string(),
            )),
        }),
        signatories: strings(&[party]),
        stakeholders: strings(&[party]),
        key: None,
    }
}

fn metadata() -> ipb::Metadata {
    ipb::Metadata {
        submitter_info: Some(ipb::metadata::SubmitterInfo {
            act_as: strings(&["alice", "bob"]),
            command_id: "command-id".to_string(),
        }),
        synchronizer_id: "synchronizer::id".to_string(),
        mediator_group: 0,
        transaction_uuid: "4c6471d3-4e09-49dd-addf-6cd90e19c583".to_string(),
        preparation_time: 0,
        input_contracts: vec![
            ipb::metadata::InputContract {
                contract: Some(ipb::metadata::input_contract::Contract::V1(disclosed(
                    CID, "alice",
                ))),
                created_at: 864_000_000_000,
                event_blob: Vec::new(),
            },
            ipb::metadata::InputContract {
                contract: Some(ipb::metadata::input_contract::Contract::V1(disclosed(
                    "0059b59ad7a6b6066e77b91ced54b8282f0e24e7089944685cb8f22f32fcbc4e1b",
                    "bob",
                ))),
                created_at: 1_728_000_000_000,
                event_blob: Vec::new(),
            },
        ],
        min_ledger_effective_time: Some(43690),
        max_ledger_effective_time: Some(48059),
        ..Default::default()
    }
}

fn global_key() -> ipb::GlobalKeyWithMaintainers {
    ipb::GlobalKeyWithMaintainers {
        key: Some(ipb::GlobalKey {
            template_id: Some(identifier("package", "module_key", "name")),
            package_name: "package_name_key".to_string(),
            key: Some(text("hello")),
            hash: hex::decode(KEY_HASH).unwrap(),
        }),
        maintainers: strings(&["david"]),
    }
}

/// The same nodes at serialization version `2`, each with a contract key (and, on the
/// fetch and the exercise, the by-key flag).
fn transaction_v3() -> ipb::DamlTransaction {
    let mut tx = transaction();
    tx.version = "2".to_string();
    tx.nodes = vec![
        wrap(
            "0",
            node::node::NodeType::Create(node::Create {
                lf_version: "2".to_string(),
                key: Some(global_key()),
                ..create()
            }),
        ),
        wrap(
            "1",
            node::node::NodeType::Fetch(node::Fetch {
                lf_version: "2".to_string(),
                key: Some(global_key()),
                by_key: true,
                ..fetch()
            }),
        ),
        wrap(
            "2",
            node::node::NodeType::Exercise(node::Exercise {
                lf_version: "2".to_string(),
                key: Some(global_key()),
                by_key: true,
                ..exercise(&["0", "1"])
            }),
        ),
        wrap(
            "3",
            node::node::NodeType::Rollback(node::Rollback {
                children: strings(&["1", "2"]),
            }),
        ),
    ];
    tx
}

fn metadata_v3() -> ipb::Metadata {
    let mut metadata = metadata();
    for input in &mut metadata.input_contracts {
        if let Some(ipb::metadata::input_contract::Contract::V1(create)) = &mut input.contract {
            create.lf_version = "2".to_string();
        }
    }
    metadata.max_record_time = Some(2_592_000_000_000);
    metadata
}

fn vectors() -> [(Vec<u8>, &'static str, &'static str); 2] {
    let v2 = ipb::PreparedTransaction {
        transaction: Some(transaction()),
        metadata: Some(metadata()),
    };
    let v3 = ipb::PreparedTransaction {
        transaction: Some(transaction_v3()),
        metadata: Some(metadata_v3()),
    };
    [
        (v2.encode_to_vec(), "V2", V2_HASH),
        (v3.encode_to_vec(), "V3", V3_HASH),
    ]
}

#[test]
fn canton_vectors_hash_the_same_and_as_canton_does() {
    let [(v2, _, _), (v3, _, _)] = vectors();
    // The vectors put nodes under two parents: the agent refuses them as no tree, and its
    // vendored hasher alone hashes them as Canton does
    for (bytes, names, expected) in [
        (&v2, ["V2", "HASHING_SCHEME_VERSION_V2"], V2_HASH),
        (&v3, ["V3", "HASHING_SCHEME_VERSION_V3"], V3_HASH),
    ] {
        for name in names {
            let both = answers(bytes, name);
            assert!(both.agree() && both.agent_tree_refused, "{name}: {both:?}");
            assert_eq!(both.upstream, Answer::Hash(hash(expected)), "{name}");
            assert_eq!(vendored(bytes, name), Answer::Hash(hash(expected)), "{name}");
        }
    }
    // V3 hashes the keyless transaction too, and not as V2 does; V2 refuses the one with
    // keys and a max record time.
    let both = answers(&v2, "V3");
    assert!(both.agree(), "{both:?}");
    assert!(
        matches!(vendored(&v2, "V3"), Answer::Hash(h) if h != hash(V2_HASH)),
        "{both:?}"
    );
    let both = answers(&v3, "V2");
    assert!(both.agree(), "{both:?}");
    assert_eq!(both.agent, Answer::Refused);
    // and neither computes a hash under a scheme it does not implement
    for name in ["V4", "HASHING_SCHEME_VERSION_UNSPECIFIED", "", "2"] {
        let both = answers(&v2, name);
        assert_eq!(
            (both.agent, both.upstream),
            (Answer::Refused, Answer::Refused),
            "{name:?}"
        );
    }
}

// ---------------------------------------------------------------------------------------
// Captured transactions
// ---------------------------------------------------------------------------------------

/// Every captured record of the fixtures, named by folder, file and line.
fn fixture_records() -> Vec<(String, replay::Record)> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(FIXTURES)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_dir())
        .collect();
    dirs.sort();
    let mut out = Vec::new();
    for dir in dirs {
        let name = dir.file_name().unwrap().to_string_lossy().into_owned();
        let local = dir.join("local");
        let folders = [(name.clone(), dir)]
            .into_iter()
            .chain(local.is_dir().then(|| (format!("{name}/local"), local)));
        for (folder, dir) in folders {
            for (at, record) in replay::read(&dir).unwrap() {
                let record = record.unwrap_or_else(|why| panic!("{folder}/{at}: {why}"));
                out.push((format!("{folder}/{at}"), record));
            }
        }
    }
    out
}

/// The records of the local captures present here; a note names each one that is not.
fn local_records() -> usize {
    let mut records = 0;
    for (dir, file, count) in LOCAL_CAPTURES {
        let path = Path::new(FIXTURES)
            .join(dir)
            .join("local")
            .join(format!("{file}.jsonl"));
        if path.is_file() {
            records += count;
        } else {
            eprintln!(
                "skipped: no local capture of {file} here; local captures are kept out of git"
            );
        }
    }
    records
}

#[test]
fn every_captured_transaction_hashes_the_same_and_as_the_server_did() {
    let records = fixture_records();
    assert_eq!(records.len(), FIXTURE_RECORDS + local_records());
    for (at, record) in &records {
        let both = answers(&record.prepared, &record.scheme);
        assert!(both.agree(), "{at}: {both:?}");
        assert!(
            matches!(both.agent, Answer::Hash(h) if h.as_slice() == record.server_hash),
            "{at}: {both:?}"
        );
    }
}

// ---------------------------------------------------------------------------------------
// Generated and mutated transactions
// ---------------------------------------------------------------------------------------

#[test]
fn generated_transactions_hash_the_same() {
    const CASES: u64 = 20_000;
    let (mut hashed, mut hashed_v3, mut refused, mut undecodable) = (0u64, 0u64, 0u64, 0u64);
    for seed in 0..CASES {
        let case = generate::case(seed);
        let both = answers(&case.bytes, case.scheme);
        assert!(
            both.agree(),
            "seed {seed} under {:?}: {both:?}",
            case.scheme
        );
        match both.agent {
            Answer::Hash(_) => {
                hashed += 1;
                if case.scheme.ends_with("V3") {
                    hashed_v3 += 1;
                }
            }
            Answer::Refused => refused += 1,
            Answer::Undecodable => undecodable += 1,
        }
    }
    println!(
        "{CASES} generated: {hashed} hashed ({hashed_v3} under V3), {refused} refused, {undecodable} undecodable"
    );
    // Both answers come up often enough to compare, under both schemes.
    assert!(hashed > CASES / 5, "only {hashed} of {CASES} hashed");
    assert!(
        hashed_v3 > CASES / 20,
        "only {hashed_v3} of {CASES} hashed under V3"
    );
    assert!(refused > CASES / 20, "only {refused} of {CASES} refused");
}

#[test]
fn mutated_transactions_hash_the_same() {
    const ROUNDS: usize = 3_000;
    let mut inputs: Vec<(Vec<u8>, String)> = vectors()
        .into_iter()
        .map(|(bytes, scheme, _)| (bytes, scheme.to_string()))
        .collect();
    inputs.extend(
        fixture_records()
            .into_iter()
            .map(|(_, r)| (r.prepared, r.scheme)),
    );
    let mut rng = generate::Rng::new(0x5eed);
    let (mut hashed, mut decoded) = (0usize, 0usize);
    for round in 0..ROUNDS {
        let (bytes, scheme) = &inputs[round % inputs.len()];
        let mutated = generate::mutate(&mut rng, bytes);
        for name in [scheme.as_str(), "V3"] {
            let both = answers(&mutated, name);
            assert!(both.agree(), "round {round} under {name}: {both:?}");
            decoded += usize::from(both.agent != Answer::Undecodable);
            hashed += usize::from(matches!(both.agent, Answer::Hash(_)));
        }
    }
    println!("{ROUNDS} mutated: {decoded} decoded, {hashed} hashed (two schemes each)");
    assert!(decoded > ROUNDS / 4, "only {decoded} mutations decoded");
    assert!(hashed > ROUNDS / 20, "only {hashed} mutations hashed");
}

// ---------------------------------------------------------------------------------------
// Replay
// ---------------------------------------------------------------------------------------

fn line(operation: &str, scheme: &str, prepared: &[u8], server_hash: &[u8]) -> String {
    serde_json::json!({
        "operation": operation,
        "hashing_scheme_version": scheme,
        "prepared_transaction": BASE64.encode(prepared),
        "server_hash_base64": BASE64.encode(server_hash),
    })
    .to_string()
}

/// A sample in the replay format: the first captured record of each operation kind, and
/// records made to differ from the server's hash, to name no scheme the hashers
/// implement, and not to decode.
fn write_sample(dir: &Path, with_unreadable: bool) -> usize {
    let _ = std::fs::remove_dir_all(dir);
    std::fs::create_dir_all(dir).unwrap();
    let mut seen = std::collections::BTreeSet::new();
    let mut captured = Vec::new();
    for (_, r) in fixture_records() {
        if seen.insert(r.operation.clone()) {
            captured.push(line(&r.operation, &r.scheme, &r.prepared, &r.server_hash));
        }
    }
    let (_, r) = fixture_records().swap_remove(0);
    let mut other_hash = r.server_hash.clone();
    other_hash[0] ^= 1;
    let mut edge = vec![
        line(
            "edge_other_server_hash",
            &r.scheme,
            &r.prepared,
            &other_hash,
        ),
        line(
            "edge_unknown_scheme",
            "HASHING_SCHEME_VERSION_V9",
            &r.prepared,
            &r.server_hash,
        ),
        line(
            "edge_undecodable",
            &r.scheme,
            &[0xff, 0xff, 0xff],
            &r.server_hash,
        ),
        serde_json::json!({
            "kind": "edge_hex_server_hash",
            "hashing_scheme_version": r.scheme,
            "prepared_transaction": BASE64.encode(&r.prepared),
            "server_hash_hex": hex::encode(&r.server_hash),
        })
        .to_string(),
    ];
    if with_unreadable {
        edge.push("not a record".to_string());
    }
    std::fs::write(dir.join("a-captured.jsonl"), captured.join("\n") + "\n").unwrap();
    std::fs::write(dir.join("b-edge.jsonl"), edge.join("\n\n") + "\n").unwrap();
    std::fs::write(dir.join("notes.txt"), "not read\n").unwrap();
    captured.len()
}

#[test]
fn replay_tallies_a_sample_made_from_the_fixtures() {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join("replay-sample");
    let kinds = write_sample(&dir, true);
    let report = replay::replay(replay::read(&dir).unwrap());

    assert_eq!(report.unreadable.len(), 1);
    assert_eq!(report.unreadable[0].0.file, "b-edge.jsonl");
    assert!(
        report.disagreements.is_empty(),
        "{:?}",
        report.disagreements
    );
    assert!(!report.clean(), "an unreadable line is not clean");
    let total = report.total();
    assert_eq!(total.records, kinds + 4);
    assert_eq!(total.disagreements, 0);
    for (name, kind) in &report.kinds {
        assert_eq!(kind.agent, kind.upstream, "{name}");
        let expected = match name.as_str() {
            "edge_other_server_hash" => (0, 1, 0, 0),
            "edge_unknown_scheme" => (0, 0, 1, 0),
            "edge_undecodable" => (0, 0, 0, 1),
            _ => (kind.records, 0, 0, 0),
        };
        let tally = (
            kind.agent.matches,
            kind.agent.mismatches,
            kind.agent.refused,
            kind.agent.undecodable,
        );
        assert_eq!(tally, expected, "{name}");
    }
    assert_eq!(report.agent_not_matching.len(), 3);
    let shown = report.to_string();
    assert!(
        shown.contains("total") && shown.contains("NOT CLEAN"),
        "{shown}"
    );

    // The binary: 1 with the unreadable line, 0 without it.
    let run = |dir: &Path| {
        Command::new(env!("CARGO_BIN_EXE_hash-oracle"))
            .arg("replay")
            .arg(dir)
            .output()
            .unwrap()
    };
    let out = run(&dir);
    assert_eq!(
        out.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    write_sample(&dir, false);
    let out = run(&dir);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(0), "{stdout}");
    assert!(stdout.contains("The two hashers agree on all"), "{stdout}");
    // A record is named by file and line, never by what it holds.
    let (_, r) = fixture_records().swap_remove(0);
    assert!(
        !stdout.contains(&BASE64.encode(&r.prepared)[..40]),
        "{stdout}"
    );
    assert!(!stdout.contains(&hex::encode(&r.server_hash)), "{stdout}");
    let usage = Command::new(env!("CARGO_BIN_EXE_hash-oracle"))
        .output()
        .unwrap();
    assert_eq!(usage.status.code(), Some(2));
}
