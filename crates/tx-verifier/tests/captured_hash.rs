//! Captured devnet records of every kind: each is signed only with its own matching hash.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing, clippy::string_slice)]

mod common;

use std::collections::BTreeSet;

use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
use common::Captured;
use tx_verifier::{HashCheck, RefusalKind, VerifyMode, VerifySetting};

/// Every kind with captured records: one `<kind>.jsonl` per folder of records.
fn kinds() -> BTreeSet<String> {
    let entries = common::record_dirs()
        .into_iter()
        .flat_map(|dir| std::fs::read_dir(dir).expect("fixtures directory"));
    entries
        .map(|entry| entry.expect("fixture entry").path())
        .filter(|path| path.extension().is_some_and(|e| e == "jsonl"))
        .map(|path| {
            path.file_stem()
                .and_then(|s| s.to_str())
                .expect("file name")
                .to_string()
        })
        .collect()
}

/// Every captured record; a local capture that is absent here is named in a note.
fn records() -> Vec<Captured> {
    let mut all = kinds();
    all.extend(common::LOCAL_CAPTURES.iter().map(|(kind, _)| kind.to_string()));
    let records: Vec<Captured> = all
        .iter()
        .flat_map(|kind| common::load(kind))
        .map(|mut c| {
            // An allocation is verified with the terms the agent recorded for it
            if let tx_verifier::OperationExpectation::Allocate { terms, .. } = &mut c.expectation
                && terms.is_none()
            {
                terms.clone_from(&c.recorded_terms);
            }
            c
        })
        .collect();
    let local = common::local_captures_present();
    let least = local.iter().fold(21, |n, (_, count)| n + count);
    assert!(records.len() >= least, "{} records", records.len());
    records
}

/// An agent that is not linked under each setting, and a linked one under each.
fn every_mode() -> Vec<VerifyMode> {
    let settings = [
        VerifySetting::Default,
        VerifySetting::Observe,
        VerifySetting::Enforce,
    ];
    [false, true]
        .into_iter()
        .flat_map(|strict_all| settings.map(|setting| common::mode(strict_all, setting)))
        .collect()
}

/// An agent that is not linked under `[verify] mode = "default"`, and its `--force` verification.
fn default_and_forced() -> [VerifyMode; 2] {
    let default = common::mode(false, VerifySetting::Default);
    let forced = default.forced();
    [default, forced]
}

#[test]
fn every_captured_record_is_signed_with_its_own_hash() {
    let least = 10 + common::local_captures_present().len();
    assert!(kinds().len() >= least, "{:?}", kinds());
    for c in records() {
        // As a default agent verifies it, and as `--force` would after a field check's refusal
        for mode in default_and_forced() {
            let v = common::verify(&c, mode.clone());
            assert!(
                v.accepted && v.refusal.is_none(),
                "{} ({}) {mode:?}: {:?}",
                c.fixture_id,
                c.kind,
                v.rejection_reason
            );
            assert_eq!(v.hash_check, HashCheck::Match, "{}", c.fixture_id);
            assert_eq!(
                hex::encode(v.computed_hash),
                c.server_hash_hex,
                "{}",
                c.fixture_id
            );
        }
        // In every mode it is signed with its own hash, or refused by a field check with nothing to sign
        for mode in every_mode() {
            let v = common::verify(&c, mode.clone());
            match v.refusal {
                None => assert_eq!(
                    hex::encode(v.computed_hash),
                    c.server_hash_hex,
                    "{} {mode:?}",
                    c.fixture_id
                ),
                Some(RefusalKind::Field) => {
                    assert_eq!(v.computed_hash, [0u8; 32], "{} {mode:?}", c.fixture_id)
                }
                other => panic!(
                    "{} {mode:?}: {other:?} {:?}",
                    c.fixture_id, v.rejection_reason
                ),
            }
        }
    }
}

#[test]
fn a_captured_record_with_any_other_server_hash_or_scheme_is_refused_in_every_mode() {
    for c in records() {
        let mut flipped = BASE64.decode(&c.server_hash_base64).expect("server hash");
        flipped[31] ^= 1;
        let flipped = BASE64.encode(&flipped);
        let cases = [
            (flipped.as_str(), c.hashing_scheme_version.as_str()),
            (
                c.server_hash_hex.as_str(),
                c.hashing_scheme_version.as_str(),
            ),
            ("", c.hashing_scheme_version.as_str()),
            (c.server_hash_base64.as_str(), "HASHING_SCHEME_VERSION_V3"),
            (c.server_hash_base64.as_str(), "HASHING_SCHEME_VERSION_V4"),
            (c.server_hash_base64.as_str(), ""),
        ];
        for mode in every_mode().into_iter().chain(default_and_forced()) {
            for (server, scheme) in cases {
                let v = tx_verifier::verify_and_hash_with(
                    &c.prepared,
                    server,
                    scheme,
                    &c.expectation,
                    mode.clone(),
                    false,
                )
                .unwrap_or_else(|e| panic!("{}: {e:#}", c.fixture_id));
                let what = format!("{} {mode:?} {server} {scheme}", c.fixture_id);
                assert!(!v.accepted && v.computed_hash == [0u8; 32], "{what}");
                assert_ne!(v.hash_check, HashCheck::Match, "{what}");
                // A field check that enforces may refuse first; with the checks observed, the hash refuses
                let observed = default_and_forced().contains(&mode);
                let expected: &[RefusalKind] = if observed {
                    &[RefusalKind::Hash]
                } else {
                    &[RefusalKind::Hash, RefusalKind::Field]
                };
                assert!(
                    v.refusal.is_some_and(|kind| expected.contains(&kind)),
                    "{what}: {:?}",
                    v.refusal
                );
            }
        }
    }
}
