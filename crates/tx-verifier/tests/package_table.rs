//! The release table of package pinning: `packages.toml` and the Rust table generated from it
//! (`src/packages/release.rs`) hold the same entries.
//!
//! After a change to `packages.toml`, regenerate the Rust table and review its diff:
//! `UPDATE_PACKAGE_TABLE=1 cargo test -p tx-verifier --test package_table`.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::collections::BTreeSet;
use std::fmt::Write as _;

use serde::Deserialize;

const TOML: &str = include_str!("../packages.toml");
const GENERATED: &str = include_str!("../src/packages/release.rs");
const GENERATED_PATH: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/src/packages/release.rs");
const REGENERATE: &str = "UPDATE_PACKAGE_TABLE=1 cargo test -p tx-verifier --test package_table";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct File {
    package: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Entry {
    name: String,
    version: String,
    id: String,
    source: String,
    #[serde(default)]
    revoked: bool,
}

fn entries() -> Vec<Entry> {
    toml::from_str::<File>(TOML)
        .expect("packages.toml parses")
        .package
}

/// The Rust table of `entries`, as `src/packages/release.rs` holds it.
fn render(entries: &[Entry]) -> String {
    let mut out = String::new();
    out.push_str(
        "// Generated from packages.toml by tests/package_table.rs: do not edit by hand. After a change to\n\
         // packages.toml, regenerate it with\n",
    );
    let _ = writeln!(out, "//   {REGENERATE}");
    out.push_str(
        "\nuse super::Package;\n\n\
         /// The release table, entry by entry as `packages.toml` lists it.\n\
         pub(super) const RELEASE: &[Package] = &[\n",
    );
    for e in entries {
        let _ = write!(
            out,
            "    Package {{\n        name: {:?},\n        version: {:?},\n        id: {:?},\n        \
             source: {:?},\n        revoked: {},\n    }},\n",
            e.name, e.version, e.id, e.source, e.revoked
        );
    }
    out.push_str("];\n");
    out
}

#[test]
fn the_generated_table_is_rendered_from_packages_toml() {
    let rendered = render(&entries());
    if rendered == GENERATED {
        return;
    }
    if std::env::var_os("UPDATE_PACKAGE_TABLE").is_some() {
        std::fs::write(GENERATED_PATH, rendered).expect("src/packages/release.rs is written");
        return;
    }
    panic!("src/packages/release.rs is not the table packages.toml lists: run {REGENERATE}");
}

#[test]
fn the_compiled_table_holds_the_entries_of_packages_toml() {
    let table = tx_verifier::packages::release_table();
    let entries = entries();
    assert_eq!(table.len(), entries.len());
    for (compiled, listed) in table.iter().zip(&entries) {
        assert_eq!(
            (
                compiled.name,
                compiled.version,
                compiled.id,
                compiled.source,
                compiled.revoked
            ),
            (
                listed.name.as_str(),
                listed.version.as_str(),
                listed.id.as_str(),
                listed.source.as_str(),
                listed.revoked
            )
        );
    }
}

#[test]
fn packages_toml_lists_each_id_once_in_lowercase_hex() {
    let entries = entries();
    let mut ids = BTreeSet::new();
    let mut versions = BTreeSet::new();
    for e in &entries {
        assert!(
            e.id.len() == 64 && e.id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')),
            "{e:?}"
        );
        assert!(ids.insert(e.id.as_str()), "{} is listed twice", e.id);
        assert!(
            versions.insert((e.name.as_str(), e.version.as_str())),
            "{e:?}"
        );
        assert!(!e.name.is_empty() && !e.version.is_empty(), "{e:?}");
        assert!(e.source.ends_with(".dar"), "{e:?}");
        // The DAR file name, prefixed by its bundle folder for a utility bundle only
        let dar = match e.source.split_once('/') {
            Some((bundle, dar)) => {
                assert!(bundle.starts_with("canton-network-utility-dars-"), "{e:?}");
                dar
            }
            None => e.source.as_str(),
        };
        assert_eq!(dar, format!("{}-{}.dar", e.name, e.version), "{e:?}");
    }
    // The USDCx bridge package has no DAR on hand: the effective table takes it from the pins
    assert!(!entries.iter().any(|e| e.name == "utility-bridge-v0"));
}
