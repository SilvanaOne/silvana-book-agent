//! The replay over the repository's own fixtures (tx-verifier's): every hash matches, the
//! default mode refuses nothing and the tally is right; the record formats are told apart; and
//! the expectations rebuilt from the fixtures' requests, as a ledger-service capture keeps them,
//! verify as the agent's own do. Nothing outside the repository is read.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use orderbook_proto::ledger::PrepareTransactionRequest;
use orderbook_proto::rfqv2::PrepareAtomicTransactionRequest;
use prost::Message as _;
use serde_json::{Map, Value, json};
use tx_replay::Network;
use tx_replay::input::{self, Entry, Format, FormatChoice, Record, Request, RequestField, Source};
use tx_replay::rebuild::{self, Context, Rebuilt};
use tx_replay::replay::{
    self, ExpectationSource, FieldsOutcome, HashOutcome, RebuildCheck, Settings, Stage,
    StructureOutcome,
};
use tx_replay::report::Summary;
use tx_verifier::OperationExpectation;

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../crates/tx-verifier/tests/fixtures")
}

/// Captures kept out of git, in a `local/` folder beside the others: folder, file, operation
/// and record count. The tests skip their records, with a note, where they are absent.
const LOCAL_CAPTURES: [(&str, &str, &str, usize); 3] = [
    ("devnet-20261124", "atomic_dvp_settle", "AtomicDvpSettle", 5),
    (
        "devnet-20261217",
        "create_atomic_dvp_venue",
        "CreateAtomicDvpVenue",
        1,
    ),
    ("devnet-20261217", "update_venue_key", "UpdateVenueKey", 2),
];

/// The operations and record counts of the local captures present here.
fn local_captures() -> Vec<(&'static str, usize)> {
    LOCAL_CAPTURES
        .into_iter()
        .filter(|(dir, file, _, _)| {
            let path = fixtures()
                .join(dir)
                .join("local")
                .join(format!("{file}.jsonl"));
            let present = path.is_file();
            if !present {
                eprintln!(
                    "skipped: no local capture of {file} here; local captures are kept out of git"
                );
            }
            present
        })
        .map(|(_, _, operation, records)| (operation, records))
        .collect()
}

/// The records of the local capture of `operation` present here, else 0.
fn local_records(local: &[(&str, usize)], operation: &str) -> usize {
    local
        .iter()
        .find(|(op, _)| *op == operation)
        .map_or(0, |(_, records)| *records)
}

/// Every record under the fixtures directory, and what the walk skipped.
fn fixture_records() -> (Vec<Record>, input::Walked) {
    let mut records = Vec::new();
    let walked = input::visit(&[fixtures()], FormatChoice::Auto, |entry| match entry {
        Entry::Record(record) => records.push(*record),
        Entry::Bad(bad) => panic!("{}: {}", bad.source, bad.reason),
    })
    .expect("the fixtures read");
    (records, walked)
}

/// Line `line` (from 1) of the fixture file `file`, as a JSON object.
fn fixture_line(file: &str, line: usize) -> Map<String, Value> {
    let path = fixtures().join(file);
    let text = std::fs::read_to_string(&path).expect("fixture file");
    let line = text
        .lines()
        .nth(line - 1)
        .unwrap_or_else(|| panic!("{file}:{line}"));
    object(serde_json::from_str(line).expect("fixture line"))
}

/// Every record of the captured fixtures (the ones with a request), as JSON objects.
fn captured_lines() -> Vec<(String, Map<String, Value>)> {
    let mut lines = Vec::new();
    let mut folders = Vec::new();
    for dir in ["devnet-20261124", "devnet-20261217"] {
        folders.push(fixtures().join(dir));
        let local = fixtures().join(dir).join("local");
        if local.is_dir() {
            folders.push(local);
        }
    }
    for folder in folders {
        let mut files: Vec<PathBuf> = std::fs::read_dir(&folder)
            .expect("fixture directory")
            .map(|e| e.expect("entry").path())
            .filter(|p| p.extension().is_some_and(|e| e == "jsonl"))
            .collect();
        files.sort();
        for file in files {
            let text = std::fs::read_to_string(&file).expect("fixture file");
            for (i, line) in text
                .lines()
                .enumerate()
                .filter(|(_, l)| !l.trim().is_empty())
            {
                let name = format!(
                    "{}:{}",
                    file.file_name().and_then(|n| n.to_str()).unwrap_or("?"),
                    i + 1
                );
                lines.push((
                    name,
                    object(serde_json::from_str(line).expect("fixture line")),
                ));
            }
        }
    }
    lines
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(object) => object,
        other => panic!("not an object: {other}"),
    }
}

fn source() -> Source {
    Source {
        file: "test".to_string(),
        line: Some(1),
    }
}

fn record(object: &Map<String, Value>, choice: FormatChoice) -> Record {
    match input::parse_object(object, source(), choice) {
        Entry::Record(record) => *record,
        Entry::Bad(bad) => panic!("bad record: {}", bad.reason),
    }
}

/// A captured fixture record as a ledger service's capture keeps it: the request without its
/// signature and controller command, no expectation, the network's label.
fn as_ledger_service(captured: &Map<String, Value>, label: &str) -> Map<String, Value> {
    let atomic = captured["path"] == "atomic";
    let bytes = BASE64
        .decode(captured["request"].as_str().expect("request"))
        .expect("base64");
    let request = if atomic {
        let mut r =
            PrepareAtomicTransactionRequest::decode(bytes.as_slice()).expect("atomic request");
        r.request_signature = None;
        r.controller_command = None;
        Request::Atomic(Box::new(r))
    } else {
        let mut r = PrepareTransactionRequest::decode(bytes.as_slice()).expect("ledger request");
        r.request_signature = None;
        r.controller_command = None;
        Request::Ledger(Box::new(r))
    };
    let encoded = match &request {
        Request::Ledger(r) => r.encode_to_vec(),
        Request::Atomic(r) => r.encode_to_vec(),
    };
    object(json!({
        "at": captured["at"],
        "rpc": if atomic { input::ATOMIC_RPC } else { input::LEDGER_RPC },
        "operation": rebuild::operation_label(&request),
        "request": BASE64.encode(encoded),
        "party": captured["party"],
        "command_id": captured["command_id"],
        "prepared_transaction": captured["prepared_transaction"],
        "prepared_transaction_hash": captured["server_hash_base64"],
        "hashing_scheme_version": captured["hashing_scheme_version"],
        "synchronizer_id": null,
        "label": label,
        "sdk_version": "0.0.0",
    }))
}

/// The record's expectation rebuilt from its request, on DevNet.
fn rebuilt(record: &Record) -> Rebuilt {
    let synchronizer = replay::expected_synchronizer(record, Network::Devnet);
    let party = record.party.clone().unwrap_or_default();
    let command_id = record.command_id.clone().unwrap_or_default();
    let ctx = Context {
        party: &party,
        command_id: &command_id,
        network: Network::Devnet,
        dso: synchronizer.dso(),
    };
    rebuild::rebuild(&record.request, record.operation_label.as_deref(), &ctx)
}

#[test]
fn every_fixture_replays_with_its_hash_and_no_default_refusal() {
    let local = local_captures();
    let (records, walked) = fixture_records();
    assert_eq!(walked.files, 13 + local.len(), "{walked:?}");
    // The pins file holds no transaction
    assert_eq!(walked.skipped.len(), 1, "{:?}", walked.skipped);
    assert!(
        walked.skipped[0].0.ends_with("pins.json"),
        "{:?}",
        walked.skipped
    );

    let mut summary = Summary::default();
    for r in &records {
        assert_eq!(r.format, Format::Fixture, "{}", r.source);
        let line = replay::replay(r, &Settings::default());
        assert_eq!(line.network, "devnet", "{}", line.source);
        assert_eq!(line.hash, HashOutcome::Match, "{}", line.source);
        assert_eq!(line.structure, StructureOutcome::Ok, "{}", line.source);
        assert!(
            line.packages.checked && line.packages.findings.is_empty(),
            "{}: {:?}",
            line.source,
            line.packages
        );
        assert_eq!(
            line.expectation,
            ExpectationSource::Recorded,
            "{}",
            line.source
        );
        let default = line.default_mode.as_ref().expect("a default run");
        assert!(default.accepted, "{}: {:?}", line.source, default.reason);
        assert_eq!(line.inconsistency, None, "{}", line.source);
        summary.add(&line, r.at);
    }

    // (records, field would-refuse) per type; every record's hash matches, and nothing is
    // refused for its structure, not rebuilt, or found by the package pass
    let mut expected = BTreeMap::from([
        ("AcceptDvp", (2, 0)),
        ("Allocate", (7, 0)),
        ("IssueTickets", (1, 0)),
        ("PrepayTraffic", (2, 0)),
        ("ProposeDvp", (2, 0)),
        ("RequestPreapproval", (1, 0)),
        ("RequestRecurringPayasyougo", (1, 0)),
        ("RequestRecurringPrepaid", (1, 0)),
        ("SplitCc", (1, 0)),
        ("SplitHoldings", (1, 0)),
        ("TransferCc", (2, 0)),
        ("TransferCip56", (5, 0)),
    ]);
    // Each fee of a settle fixture would be refused (see the next test)
    let settles = local_records(&local, "AtomicDvpSettle");
    for &(operation, records) in &local {
        let would_refuse = if operation == "AtomicDvpSettle" {
            records
        } else {
            0
        };
        expected.insert(operation, (records, would_refuse));
    }
    let got: BTreeMap<&str, (usize, usize)> = summary
        .rows
        .iter()
        .map(|(op, row)| (op.as_str(), (row.records, row.would_refuse)))
        .collect();
    assert_eq!(got, expected);
    for (op, row) in &summary.rows {
        let clean = (
            row.hash_match,
            row.structure_refused,
            row.not_rebuilt,
            row.package_findings,
            row.default_refused,
        );
        assert_eq!(clean, (row.records, 0, 0, 0, 0), "{op}");
    }
    let total = 26 + local.iter().map(|(_, records)| records).sum::<usize>();
    assert_eq!(summary.records(), total);
    assert!(summary.bad.is_empty());

    let markdown = summary.markdown();
    let mut rows = vec![
        "| AcceptDvp | enforce | 2 | 2 | 0 | 0 | 0 | 0 | 0 |".to_string(),
        "| TransferCip56 | observe | 5 | 5 | 0 | 0 | 0 | 0 | 0 |".to_string(),
        format!("| **Total** |  | {total} | {total} | 0 | {settles} | 0 | 0 | 0 |"),
    ];
    if settles > 0 {
        rows.push(format!(
            "| AtomicDvpSettle | observe | {settles} | {settles} | 0 | {settles} | 0 | 0 | 0 |"
        ));
    }
    for row in &rows {
        assert!(markdown.contains(row.as_str()), "{row}\n{markdown}");
    }
}

/// The settle fixtures were captured before the agent recorded a settle's signed fees, so their
/// recorded expectations name none, and each settle fee is one the field checks would refuse.
/// Rebuilt from the same records' requests, which carry the signed fees, they verify clean.
#[test]
fn the_settle_fixtures_expect_no_signed_fee_and_their_requests_carry_them() {
    let expected = local_records(&local_captures(), "AtomicDvpSettle");
    let (records, _) = fixture_records();
    let settles: Vec<&Record> = records
        .iter()
        .filter(|r| {
            r.expectation
                .as_ref()
                .is_some_and(|e| e.name() == "AtomicDvpSettle")
        })
        .collect();
    assert_eq!(settles.len(), expected);
    for r in settles {
        let Some(OperationExpectation::AtomicDvpSettle { expected_fees, .. }) = &r.expectation
        else {
            panic!("{}: not a settle", r.source)
        };
        assert!(expected_fees.is_empty(), "{}", r.source);
        let line = replay::replay(r, &Settings::default());
        let FieldsOutcome::WouldRefuse { reasons } = &line.fields else {
            panic!("{}: {:?}", r.source, line.fields)
        };
        assert!(
            reasons
                .iter()
                .all(|w| w.contains("is not a signed fee of the request")),
            "{}: {reasons:?}",
            r.source
        );
        assert_eq!(
            line.rebuild_check,
            Some(RebuildCheck::Differs {
                fields: vec!["expected_fees".to_string()]
            })
        );
        // Enforced, the first of them refuses; on default settings the settle observes
        let enforce = line.enforce.as_ref().expect("an enforcing run");
        assert_eq!(
            (enforce.accepted, enforce.refusal),
            (false, Some("field")),
            "{}",
            r.source
        );
        let default = line.default_mode.as_ref().expect("a default run");
        assert_eq!(
            (default.check_mode, default.would_refuse.len()),
            ("observe", reasons.len()),
            "{}",
            r.source
        );
    }
}

#[test]
fn formats_are_told_apart_by_their_fields() {
    let captured = fixture_line("devnet-20261124/transfer_cc.jsonl", 2);
    let offer = fixture_line("offers/transfer_offers.jsonl", 1);
    assert_eq!(input::detect(&captured), Some(Format::Fixture));
    assert_eq!(input::detect(&offer), Some(Format::Fixture));

    // The agent's capture: a format version and a request type, no fixture id
    let mut agent = captured.clone();
    for key in ["fixture_id", "source", "note"] {
        agent.remove(key);
    }
    agent.insert("v".to_string(), json!(input::AGENT_FORMAT_VERSION));
    agent.insert(
        "request_type".to_string(),
        json!(input::LEDGER_REQUEST_TYPE),
    );
    assert_eq!(input::detect(&agent), Some(Format::Agent));

    // An end-to-end artefact: the harness's verdicts next to the expectation
    let e2e = object(json!({
        "operation": "TransferCc",
        "label": "named-coins",
        "prepared_transaction": captured["prepared_transaction"],
        "prepared_transaction_hash": captured["server_hash_base64"],
        "hashing_scheme_version": captured["hashing_scheme_version"],
        "synchronizer": Value::Null,
        "expectation": captured["expectation"],
        "default_mode": {},
        "enforce_mode": {},
        "linked_mode": {},
    }));
    assert_eq!(input::detect(&e2e), Some(Format::E2e));

    // A ledger-service record: an rpc and no expectation
    let ledger = as_ledger_service(&captured, "devnet");
    assert_eq!(input::detect(&ledger), Some(Format::LedgerService));

    for unknown in [
        json!({ "prepared_transaction": "AA==" }),
        json!({ "party_fee": "p" }),
        json!({}),
    ] {
        assert_eq!(input::detect(&object(unknown.clone())), None, "{unknown}");
    }

    // Each reads as its format, with the request where the format keeps one, and replays with
    // the record's own hash
    for (object, format, request) in [
        (&captured, Format::Fixture, true),
        (&offer, Format::Fixture, false),
        (&agent, Format::Agent, true),
        (&e2e, Format::E2e, false),
        (&ledger, Format::LedgerService, true),
    ] {
        let r = record(object, FormatChoice::Auto);
        assert_eq!(r.format, format);
        assert_eq!(
            matches!(r.request, RequestField::Decoded(_)),
            request,
            "{format:?}"
        );
        assert_eq!(r.expectation.is_some(), format != Format::LedgerService);
        let line = replay::replay(&r, &Settings::default());
        assert_eq!(line.hash, HashOutcome::Match, "{format:?}");
        assert_eq!(
            line.operation,
            if format == Format::Fixture && !request {
                "TransferCip56"
            } else {
                "TransferCc"
            }
        );
    }
    // An end-to-end record without a synchronizer of its own is LocalNet's, on the one its
    // transaction names
    let e2e_line = replay::replay(&record(&e2e, FormatChoice::Auto), &Settings::default());
    assert_eq!(
        (e2e_line.network, &e2e_line.structure),
        ("local", &StructureOutcome::Ok)
    );

    // A named format reads every record as that format
    match input::parse_object(
        &captured,
        source(),
        FormatChoice::Only(Format::LedgerService),
    ) {
        Entry::Bad(bad) => {
            assert_eq!(bad.format, Some(Format::LedgerService));
            assert_eq!(bad.reason, "no prepared_transaction_hash");
        }
        Entry::Record(_) => panic!("a fixture read as a ledger-service record"),
    }
    assert_eq!(
        record(&captured, FormatChoice::Only(Format::Fixture)).format,
        Format::Fixture
    );

    // Another agent capture version, and a retired operation, are bad records
    let mut v2 = agent.clone();
    v2.insert("v".to_string(), json!(2));
    let mut retired = captured.clone();
    retired.insert(
        "expectation".to_string(),
        json!({ "ResizeLock": { "party": "p", "new_amount": "5" } }),
    );
    for (object, needle) in [
        (&v2, "format version 2"),
        (&retired, "unknown variant `ResizeLock`"),
    ] {
        match input::parse_object(object, source(), FormatChoice::Auto) {
            Entry::Bad(bad) => assert!(bad.reason.contains(needle), "{}", bad.reason),
            Entry::Record(r) => panic!("read as a record: {}", r.source),
        }
    }

    // JSON lines: a blank line is skipped, a line that is no record is a bad record, and the
    // lines after it are still read
    let good = serde_json::to_string(&captured).expect("json");
    let text = format!("{good}\n\nnot json\n[1]\n{good}");
    let mut seen = Vec::new();
    input::read_lines(text.as_bytes(), "mem", FormatChoice::Auto, &mut |entry| {
        seen.push(match entry {
            Entry::Record(r) => (r.source.line, "record".to_string()),
            Entry::Bad(bad) => (bad.source.line, bad.reason),
        })
    })
    .expect("read from memory");
    let expected = [
        (Some(1), "record".to_string()),
        (Some(3), "not JSON".to_string()),
        (Some(4), "not a JSON object".to_string()),
        (Some(5), "record".to_string()),
    ];
    assert_eq!(seen, expected);
}

#[test]
fn the_network_decides_the_synchronizer() {
    let captured = fixture_line("devnet-20261124/transfer_cc.jsonl", 2);
    // A label naming MainNet pins MainNet's synchronizer, which this DevNet transaction is not on
    let mainnet = record(&as_ledger_service(&captured, "mainnet"), FormatChoice::Auto);
    let line = replay::replay(&mainnet, &Settings::default());
    assert_eq!(line.network, "mainnet");
    let StructureOutcome::Refused {
        stage: Stage::Structure,
        reason,
    } = &line.structure
    else {
        panic!("{:?}", line.structure)
    };
    assert!(reason.contains("not the agent's"), "{reason}");
    assert_eq!(line.fields, FieldsOutcome::NotReached);
    assert_eq!(line.hash, HashOutcome::Match);
    // `--network` overrides the label; a label naming no network leaves the synchronizer to decide
    let line = replay::replay(
        &mainnet,
        &Settings {
            network: Some(Network::Devnet),
        },
    );
    assert_eq!(
        (line.network, &line.structure, &line.fields),
        ("devnet", &StructureOutcome::Ok, &FieldsOutcome::Ok)
    );
    let unlabelled = record(
        &as_ledger_service(&captured, "capture-1"),
        FormatChoice::Auto,
    );
    assert_eq!(
        replay::replay(&unlabelled, &Settings::default()).network,
        "devnet"
    );
}

#[test]
fn ledger_service_records_rebuild_from_the_fixture_requests() {
    let mut rebuilt_types: BTreeMap<String, usize> = BTreeMap::new();
    let mut not_rebuilt_types: BTreeMap<String, usize> = BTreeMap::new();
    for (name, captured) in captured_lines() {
        let recorded = record(&captured, FormatChoice::Auto);
        let r = record(&as_ledger_service(&captured, "devnet"), FormatChoice::Auto);
        assert_eq!(r.format, Format::LedgerService, "{name}");
        let line = replay::replay(&r, &Settings::default());
        assert_eq!(line.hash, HashOutcome::Match, "{name}");
        assert_eq!(line.structure, StructureOutcome::Ok, "{name}");
        assert!(
            line.packages.checked && line.packages.findings.is_empty(),
            "{name}"
        );
        assert_eq!(line.inconsistency, None, "{name}");
        let operation = recorded
            .expectation
            .as_ref()
            .map(|e| e.name())
            .unwrap_or_default();
        assert_eq!(line.operation, operation, "{name}");
        match (rebuilt(&r), line.expectation) {
            (Rebuilt::Rebuilt { expectation, notes }, ExpectationSource::Rebuilt) => {
                // Rebuilt, the fields verify clean, every check enforced
                assert_eq!(line.fields, FieldsOutcome::Ok, "{name}");
                assert!(
                    line.enforce.as_ref().is_some_and(|v| v.accepted),
                    "{name}: {:?}",
                    line.enforce
                );
                let differs = replay::differing_fields(
                    recorded.expectation.as_ref().expect("recorded"),
                    &expectation,
                );
                check_rebuilt(&name, &recorded, &expectation, &differs, &notes);
                *rebuilt_types.entry(operation.to_string()).or_default() += 1;
            }
            (
                Rebuilt::NotRebuilt {
                    operation: rebuilt_op,
                    shape,
                    reason,
                },
                ExpectationSource::NotRebuilt,
            ) => {
                // Only the hash, the structure and the packages are checked
                assert_eq!(rebuilt_op, operation, "{name}");
                assert_eq!(shape.map(|s| s.name()), Some(operation), "{name}");
                assert_eq!(line.fields, FieldsOutcome::NotRebuilt { reason }, "{name}");
                assert!(
                    line.enforce.is_none() && line.default_mode.is_none(),
                    "{name}"
                );
                *not_rebuilt_types.entry(operation.to_string()).or_default() += 1;
            }
            (rebuilt, source) => panic!("{name}: {rebuilt:?} but {source:?}"),
        }
    }
    let mut rebuilt_expected = BTreeMap::from([
        ("IssueTickets".to_string(), 1),
        ("RequestPreapproval".to_string(), 1),
        ("SplitCc".to_string(), 1),
        ("SplitHoldings".to_string(), 1),
        ("TransferCc".to_string(), 2),
        ("TransferCip56".to_string(), 1),
    ]);
    // Every local capture's records rebuild
    for (operation, records) in local_captures() {
        rebuilt_expected.insert(operation.to_string(), records);
    }
    // A directed token transfer's expected command id is in its controller command alone
    let not_rebuilt_expected = BTreeMap::from([
        ("AcceptDvp".to_string(), 2),
        ("Allocate".to_string(), 7),
        ("PrepayTraffic".to_string(), 2),
        ("ProposeDvp".to_string(), 2),
        ("TransferCip56".to_string(), 1),
    ]);
    assert_eq!(
        (rebuilt_types, not_rebuilt_types),
        (rebuilt_expected, not_rebuilt_expected)
    );
}

/// What a rebuilt expectation holds, against the one the fixture recorded: equal, except where
/// the fixture's agent recorded less than an agent records now, or the request lacks a pin.
fn check_rebuilt(
    name: &str,
    recorded: &Record,
    rebuilt: &OperationExpectation,
    differs: &[String],
    notes: &[String],
) {
    let dso = tx_verifier::synchronizer::dso_of(recorded.transaction_synchronizer());
    match (recorded.expectation.as_ref().expect("recorded"), rebuilt) {
        (
            OperationExpectation::TransferCc {
                receiver_party,
                amount,
                command_id,
                ..
            },
            OperationExpectation::TransferCc {
                receiver_party: r_receiver,
                amount: r_amount,
                command_id: r_command,
                dso_party,
                ..
            },
        ) => {
            assert_eq!(
                (receiver_party, amount, command_id),
                (r_receiver, r_amount, r_command),
                "{name}"
            );
            assert_eq!(dso_party, &dso, "{name}");
            assert_eq!(
                differs,
                ["dso_party"],
                "{name}: the fixture's agent recorded no DSO"
            );
        }
        (
            _,
            OperationExpectation::AtomicDvpSettle {
                expected_fees,
                fee_party,
                ..
            },
        ) => {
            assert!(!expected_fees.is_empty() && fee_party.is_none(), "{name}");
            assert_eq!(
                differs,
                ["expected_fees"],
                "{name}: the fixture's agent recorded no signed fee"
            );
            assert!(
                notes.iter().any(|n| n.contains("PARTY_FEE")),
                "{name}: {notes:?}"
            );
        }
        (
            _,
            OperationExpectation::RequestPreapproval {
                operator,
                instrument_admin,
                ..
            },
        ) => {
            assert!(operator.is_some() && instrument_admin.is_some(), "{name}");
            assert_eq!(
                differs,
                ["instrument_admin", "operator"],
                "{name}: the fixture's agent recorded neither"
            );
        }
        (
            _,
            OperationExpectation::SplitCc {
                amulet_cids,
                dso_party,
                ..
            },
        ) => {
            assert!(!amulet_cids.is_empty(), "{name}");
            assert_eq!(dso_party, &dso, "{name}");
            assert_eq!(
                differs,
                ["amulet_cids", "dso_party"],
                "{name}: the fixture's agent recorded neither"
            );
        }
        _ => assert!(
            differs.is_empty() && notes.is_empty(),
            "{name}: {differs:?} {notes:?}"
        ),
    }
}
