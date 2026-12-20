//! Replay of captured prepared transactions: each is hashed by both hashers and compared
//! with the hash the server returned, and the results are tallied per operation kind.
//!
//! A record is one JSON object per line of a `.jsonl` file:
//!
//! - `prepared_transaction`: the `PreparedTransaction` bytes, base64;
//! - `server_hash_base64` (or `server_hash_hex`, or `prepared_transaction_hash`, base64, as a
//!   participant's prepare response names it): the hash the server returned with it;
//! - `hashing_scheme_version`: the scheme the server named (`HASHING_SCHEME_VERSION_V2`);
//! - `operation` (or else `kind`): the operation kind the tally groups by.
//!
//! Other fields are ignored. The report names a record only by its file and line, never by
//! its contents.

use std::collections::BTreeMap;
use std::fmt;
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;

use crate::{Answer, answers};

/// One captured record.
#[derive(Debug, Clone)]
pub struct Record {
    pub operation: String,
    pub scheme: String,
    pub prepared: Vec<u8>,
    pub server_hash: Vec<u8>,
}

/// Where a record is: its file and its line, counted from 1.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    pub file: String,
    pub line: usize,
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.file, self.line)
    }
}

/// The record on `line`, or why it is not one.
pub fn parse(line: &str) -> Result<Record, String> {
    let json: serde_json::Value =
        serde_json::from_str(line).map_err(|_| "not a JSON object".to_string())?;
    let text = |key: &str| {
        json.get(key)
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
    };
    let prepared = text("prepared_transaction").ok_or("no prepared_transaction")?;
    let prepared = BASE64
        .decode(prepared)
        .map_err(|_| "prepared_transaction is not base64".to_string())?;
    let base64_hash = text("server_hash_base64")
        .map(|b64| ("server_hash_base64", b64))
        .or_else(|| {
            text("prepared_transaction_hash").map(|b64| ("prepared_transaction_hash", b64))
        });
    let server_hash = match (base64_hash, text("server_hash_hex")) {
        (Some((key, b64)), _) => BASE64
            .decode(b64)
            .map_err(|_| format!("{key} is not base64"))?,
        (None, Some(hex)) => {
            hex::decode(hex).map_err(|_| "server_hash_hex is not hex".to_string())?
        }
        (None, None) => return Err("no server hash".to_string()),
    };
    let scheme = text("hashing_scheme_version").ok_or("no hashing_scheme_version")?;
    let operation = text("operation")
        .or_else(|| text("kind"))
        .unwrap_or("(none)");
    Ok(Record {
        operation: operation.to_string(),
        scheme: scheme.to_string(),
        prepared,
        server_hash,
    })
}

/// Every line of `path` (a `.jsonl` file, or a folder whose `.jsonl` files are read in
/// name order), parsed. Blank lines are skipped.
pub fn read(path: &Path) -> std::io::Result<Vec<(Location, Result<Record, String>)>> {
    let files: Vec<PathBuf> = if path.is_dir() {
        let mut files = Vec::new();
        for entry in std::fs::read_dir(path)? {
            let file = entry?.path();
            if file.is_file() && file.extension().is_some_and(|e| e == "jsonl") {
                files.push(file);
            }
        }
        files.sort();
        files
    } else {
        vec![path.to_path_buf()]
    };
    let mut out = Vec::new();
    for file in files {
        let body = std::fs::read_to_string(&file)?;
        let name = file.file_name().map_or_else(
            || file.display().to_string(),
            |n| n.to_string_lossy().into_owned(),
        );
        for (i, line) in body.lines().enumerate() {
            if line.trim().is_empty() {
                continue;
            }
            out.push((
                Location {
                    file: name.clone(),
                    line: i + 1,
                },
                parse(line),
            ));
        }
    }
    Ok(out)
}

/// One hasher's results against the server's hash.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Tally {
    /// The hash equals the server's.
    pub matches: usize,
    /// A hash that differs from the server's.
    pub mismatches: usize,
    /// No hash computed.
    pub refused: usize,
    /// The bytes do not decode.
    pub undecodable: usize,
}

impl Tally {
    fn add(&mut self, answer: Answer, server_hash: &[u8]) {
        match answer {
            Answer::Hash(hash) if hash.as_slice() == server_hash => self.matches += 1,
            Answer::Hash(_) => self.mismatches += 1,
            Answer::Refused => self.refused += 1,
            Answer::Undecodable => self.undecodable += 1,
        }
    }

    fn merge(&mut self, other: &Tally) {
        self.matches += other.matches;
        self.mismatches += other.mismatches;
        self.refused += other.refused;
        self.undecodable += other.undecodable;
    }
}

/// The results for one operation kind.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KindReport {
    pub records: usize,
    pub agent: Tally,
    pub upstream: Tally,
    /// Records the two hashers answered differently.
    pub disagreements: usize,
}

/// The results of a replay.
#[derive(Debug, Clone, Default)]
pub struct Report {
    pub kinds: BTreeMap<String, KindReport>,
    /// Lines that are not records, and why.
    pub unreadable: Vec<(Location, String)>,
    /// Records the two hashers answered differently.
    pub disagreements: Vec<Location>,
    /// Records whose hash from the agent's hasher is not the server's.
    pub agent_not_matching: Vec<Location>,
}

impl Report {
    pub fn total(&self) -> KindReport {
        let mut total = KindReport::default();
        for kind in self.kinds.values() {
            total.records += kind.records;
            total.agent.merge(&kind.agent);
            total.upstream.merge(&kind.upstream);
            total.disagreements += kind.disagreements;
        }
        total
    }

    /// Every line was a record and the hashers agreed on every record.
    pub fn clean(&self) -> bool {
        self.unreadable.is_empty() && self.disagreements.is_empty()
    }
}

/// Both hashers on every record, against the server's hash.
pub fn replay(records: Vec<(Location, Result<Record, String>)>) -> Report {
    let mut report = Report::default();
    for (at, record) in records {
        let record = match record {
            Ok(record) => record,
            Err(why) => {
                report.unreadable.push((at, why));
                continue;
            }
        };
        let both = answers(&record.prepared, &record.scheme);
        let kind = report.kinds.entry(record.operation).or_default();
        kind.records += 1;
        kind.agent.add(both.agent, &record.server_hash);
        kind.upstream.add(both.upstream, &record.server_hash);
        if !both.agree() {
            kind.disagreements += 1;
            report.disagreements.push(at.clone());
        }
        if !matches!(both.agent, Answer::Hash(hash) if hash.as_slice() == record.server_hash) {
            report.agent_not_matching.push(at);
        }
    }
    report
}

/// The most locations listed under each heading.
const LISTED: usize = 20;

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let width = self
            .kinds
            .keys()
            .map(String::len)
            .chain([9])
            .max()
            .unwrap_or(9);
        writeln!(
            f,
            "{:width$}  {:>7}  {:>27}  {:>27}  {:>8}",
            "", "", "agent (tx-verifier)", "canton-ledger 0.3.4", ""
        )?;
        writeln!(
            f,
            "{:width$}  {:>7}  {:>6} {:>6} {:>6} {:>6}  {:>6} {:>6} {:>6} {:>6}  {:>8}",
            "operation",
            "records",
            "match",
            "differ",
            "refuse",
            "undec",
            "match",
            "differ",
            "refuse",
            "undec",
            "disagree"
        )?;
        let row = |f: &mut fmt::Formatter<'_>, name: &str, k: &KindReport| {
            writeln!(
                f,
                "{:width$}  {:>7}  {:>6} {:>6} {:>6} {:>6}  {:>6} {:>6} {:>6} {:>6}  {:>8}",
                name,
                k.records,
                k.agent.matches,
                k.agent.mismatches,
                k.agent.refused,
                k.agent.undecodable,
                k.upstream.matches,
                k.upstream.mismatches,
                k.upstream.refused,
                k.upstream.undecodable,
                k.disagreements
            )
        };
        for (name, kind) in &self.kinds {
            row(f, name, kind)?;
        }
        row(f, "total", &self.total())?;
        writeln!(f)?;
        writeln!(
            f,
            "match: the hash is the server's; differ: a hash that is not the server's; refuse: no hash computed; undec: the bytes do not decode; disagree: the two hashers answered differently."
        )?;
        let list = |f: &mut fmt::Formatter<'_>, title: &str, items: &[Location]| -> fmt::Result {
            if items.is_empty() {
                return Ok(());
            }
            writeln!(f, "{title} ({}):", items.len())?;
            for at in items.iter().take(LISTED) {
                writeln!(f, "  {at}")?;
            }
            if items.len() > LISTED {
                writeln!(f, "  ... and {} more", items.len() - LISTED)?;
            }
            Ok(())
        };
        list(
            f,
            "Records the hashers answered differently",
            &self.disagreements,
        )?;
        list(
            f,
            "Records whose agent hash is not the server's",
            &self.agent_not_matching,
        )?;
        if !self.unreadable.is_empty() {
            writeln!(f, "Lines that are not records ({}):", self.unreadable.len())?;
            for (at, why) in self.unreadable.iter().take(LISTED) {
                writeln!(f, "  {at}: {why}")?;
            }
            if self.unreadable.len() > LISTED {
                writeln!(f, "  ... and {} more", self.unreadable.len() - LISTED)?;
            }
        }
        let total = self.total();
        if self.clean() {
            writeln!(
                f,
                "The two hashers agree on all {} record(s); the agent's hash is the server's for {} of them.",
                total.records, total.agent.matches
            )
        } else {
            writeln!(
                f,
                "NOT CLEAN: {} disagreement(s) between the hashers, {} line(s) that are not records.",
                self.disagreements.len(),
                self.unreadable.len()
            )
        }
    }
}
