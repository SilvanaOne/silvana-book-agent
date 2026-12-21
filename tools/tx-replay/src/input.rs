//! The record formats the replay reads, and how files and directories become records.
//!
//! Four formats, told apart by their fields ([`detect`]) unless one is named:
//!
//! | Format | What writes it | Fields read |
//! |---|---|---|
//! | `agent` | the cloud agent's capture (`SILVANA_CAPTURE_DIR`), format `v` 1, one JSON object per line | `at`, `party`, `command_id`, `expectation`, `request_type`, `request`, `prepared_transaction`, `server_hash_base64`, `hashing_scheme_version` |
//! | `ledger-service` | a ledger service's prepare capture, once decrypted, one JSON object per line | `at`, `rpc`, `operation`, `request`, `party`, `command_id`, `prepared_transaction`, `prepared_transaction_hash`, `hashing_scheme_version`, `synchronizer_id`, `label` |
//! | `fixture` | tx-verifier's test fixtures, one JSON object per line | `expectation`, `prepared_transaction`, `server_hash_base64` (or `prepared_transaction_hash`), `hashing_scheme_version`; where present `at`, `party`, `command_id`, `path`, `request` |
//! | `e2e` | the end-to-end harness, one JSON object per `.json` file | `expectation`, `prepared_transaction`, `prepared_transaction_hash`, `hashing_scheme_version`, `synchronizer` |
//!
//! A `.json` file is one record (read as JSON lines when it is not one JSON value); any other
//! file is read as JSON lines. A line or file that is not a record is a [`BadRecord`]: it is
//! counted and reported, and the walk goes on. A `.json` file without a prepared transaction
//! (a fixture's pin list, say) is skipped.

use std::fmt;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use orderbook_proto::ledger::PrepareTransactionRequest;
use orderbook_proto::rfqv2::PrepareAtomicTransactionRequest;
use prost::Message as _;
use serde_json::{Map, Value};
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;
use tx_verifier::OperationExpectation;
use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::PreparedTransaction;

/// The agent capture's format version this reads.
pub const AGENT_FORMAT_VERSION: u64 = 1;

/// The agent capture's `request_type` of a v1 prepare request.
pub const LEDGER_REQUEST_TYPE: &str = "silvana.ledger.v1.PrepareTransactionRequest";
/// The agent capture's `request_type` of an atomic prepare request.
pub const ATOMIC_REQUEST_TYPE: &str = "silvana.rfqv2.v1.PrepareAtomicTransactionRequest";
/// The ledger-service capture's `rpc` of a v1 prepare.
pub const LEDGER_RPC: &str = "PrepareTransaction";
/// The ledger-service capture's `rpc` of an atomic prepare.
pub const ATOMIC_RPC: &str = "PrepareAtomicTransaction";

/// A record format.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Format {
    Agent,
    LedgerService,
    Fixture,
    E2e,
}

impl Format {
    pub const ALL: [Format; 4] = [Self::Agent, Self::LedgerService, Self::Fixture, Self::E2e];

    pub fn name(self) -> &'static str {
        match self {
            Self::Agent => "agent",
            Self::LedgerService => "ledger-service",
            Self::Fixture => "fixture",
            Self::E2e => "e2e",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|f| f.name() == name.trim())
    }
}

/// How the format of each record is decided.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FormatChoice {
    /// From its fields ([`detect`]).
    #[default]
    Auto,
    /// This format, whatever its fields.
    Only(Format),
}

/// Where a record is: its file, and its line in a file of JSON lines.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize)]
pub struct Source {
    pub file: String,
    /// Counted from 1; `None` for a file that is one record.
    pub line: Option<usize>,
}

impl fmt::Display for Source {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.line {
            Some(line) => write!(f, "{}:{line}", self.file),
            None => f.write_str(&self.file),
        }
    }
}

/// A prepare request, as the agent sent it.
#[derive(Clone, Debug, PartialEq)]
pub enum Request {
    Ledger(Box<PrepareTransactionRequest>),
    Atomic(Box<PrepareAtomicTransactionRequest>),
}

/// The request a record carries.
#[derive(Clone, Debug, PartialEq)]
pub enum RequestField {
    Absent,
    Decoded(Request),
    /// Present, and why it is not read.
    Unreadable(String),
}

/// One record.
#[derive(Clone, Debug)]
pub struct Record {
    pub source: Source,
    pub format: Format,
    /// When it was captured, where the record says.
    pub at: Option<OffsetDateTime>,
    /// The party, as the record names it.
    pub party: Option<String>,
    /// The Canton command id, as the record names it.
    pub command_id: Option<String>,
    /// The `PreparedTransaction` bytes.
    pub prepared: Vec<u8>,
    /// The same, decoded.
    pub transaction: PreparedTransaction,
    /// The hash the server returned with it, base64.
    pub server_hash_base64: String,
    pub hashing_scheme_version: String,
    /// The synchronizer the record names (end-to-end and ledger-service records).
    pub synchronizer_id: Option<String>,
    /// The capture's label (ledger-service records).
    pub label: Option<String>,
    /// The capture's operation type (ledger-service records: `TRANSFER_CC`, `RETIRE_VENUE`).
    pub operation_label: Option<String>,
    /// What the agent expected, as recorded (every format but ledger-service).
    pub expectation: Option<OperationExpectation>,
    pub request: RequestField,
}

impl Record {
    /// The command id the transaction's submitter info names, when it names one.
    pub fn transaction_command_id(&self) -> Option<&str> {
        self.transaction
            .metadata
            .as_ref()
            .and_then(|m| m.submitter_info.as_ref())
            .map(|s| s.command_id.as_str())
            .filter(|id| !id.is_empty())
    }

    /// The synchronizer the transaction names; empty when it names none.
    pub fn transaction_synchronizer(&self) -> &str {
        self.transaction
            .metadata
            .as_ref()
            .map_or("", |m| m.synchronizer_id.as_str())
    }

    /// The first party the transaction acts as, when it names one.
    pub fn transaction_party(&self) -> Option<&str> {
        self.transaction
            .metadata
            .as_ref()
            .and_then(|m| m.submitter_info.as_ref())
            .and_then(|s| s.act_as.first())
            .map(String::as_str)
    }
}

/// A line or file that is not a record, and why.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BadRecord {
    pub source: Source,
    /// The format it was read as, when one was decided.
    pub format: Option<Format>,
    pub reason: String,
}

/// What one line or file holds.
#[derive(Clone, Debug)]
pub enum Entry {
    Record(Box<Record>),
    Bad(BadRecord),
}

/// What a walk read besides the records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Walked {
    /// The files read.
    pub files: usize,
    /// The files skipped, and why.
    pub skipped: Vec<(String, String)>,
}

/// The files under `paths`: a file as given; a directory's `.jsonl` and `.json` files, in its
/// subdirectories too, in path order.
pub fn files_of(paths: &[PathBuf]) -> std::io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for path in paths {
        if path.is_dir() {
            walk(path, &mut files)?;
        } else if path.is_file() {
            files.push(path.clone());
        } else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{} is no file or directory", path.display()),
            ));
        }
    }
    Ok(files)
}

fn walk(dir: &Path, files: &mut Vec<PathBuf>) -> std::io::Result<()> {
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        entries.push(entry?.path());
    }
    entries.sort();
    for path in entries {
        if path.is_dir() {
            walk(&path, files)?;
        } else if path.is_file()
            && path
                .extension()
                .is_some_and(|e| e == "jsonl" || e == "json")
        {
            files.push(path);
        }
    }
    Ok(())
}

/// Every record of the files under `paths`, handed to `visit` one at a time.
pub fn visit(
    paths: &[PathBuf],
    choice: FormatChoice,
    mut visit: impl FnMut(Entry),
) -> std::io::Result<Walked> {
    let mut walked = Walked::default();
    for file in files_of(paths)? {
        let name = file.display().to_string();
        walked.files += 1;
        if file.extension().is_some_and(|e| e == "json") {
            let bytes = std::fs::read(&file)?;
            if let Some(why) = read_whole(&bytes, &name, choice, &mut visit) {
                walked.skipped.push((name, why));
            }
        } else {
            read_lines(
                BufReader::new(File::open(&file)?),
                &name,
                choice,
                &mut visit,
            )?;
        }
    }
    Ok(walked)
}

/// A file that is one record; read as JSON lines when it is not one JSON value. Returns why it
/// is skipped, when it is.
fn read_whole(
    bytes: &[u8],
    file: &str,
    choice: FormatChoice,
    visit: &mut impl FnMut(Entry),
) -> Option<String> {
    let source = Source {
        file: file.to_string(),
        line: None,
    };
    let Ok(text) = std::str::from_utf8(bytes) else {
        visit(bad(source, None, "the file is not UTF-8"));
        return None;
    };
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(object)) if !object.contains_key("prepared_transaction") => {
            Some("no prepared_transaction: not a record".to_string())
        }
        Ok(Value::Object(object)) => {
            visit(parse_object(&object, source, choice));
            None
        }
        Ok(_) => Some("not a JSON object: not a record".to_string()),
        Err(_) => {
            // Read as JSON lines; reading memory cannot fail
            let _ = read_lines(bytes, file, choice, visit);
            None
        }
    }
}

/// Each non-blank line of `reader` as a record.
pub fn read_lines(
    mut reader: impl BufRead,
    file: &str,
    choice: FormatChoice,
    visit: &mut impl FnMut(Entry),
) -> std::io::Result<()> {
    let mut raw = Vec::new();
    let mut number = 0usize;
    loop {
        raw.clear();
        if reader.read_until(b'\n', &mut raw)? == 0 {
            return Ok(());
        }
        number += 1;
        let source = Source {
            file: file.to_string(),
            line: Some(number),
        };
        match std::str::from_utf8(&raw) {
            Ok(line) if line.trim().is_empty() => {}
            Ok(line) => visit(parse_text(line, source, choice)),
            Err(_) => visit(bad(source, None, "the line is not UTF-8")),
        }
    }
}

/// The record `text` holds: one JSON object.
pub fn parse_text(text: &str, source: Source, choice: FormatChoice) -> Entry {
    match serde_json::from_str::<Value>(text) {
        Ok(Value::Object(object)) => parse_object(&object, source, choice),
        Ok(_) => bad(source, None, "not a JSON object"),
        Err(_) => bad(source, None, "not JSON"),
    }
}

/// The format `object`'s fields show, if any:
/// - `ledger-service`: an `rpc` and no `expectation`;
/// - `e2e`: an `expectation` and the harness's verdicts (`default_mode`, `enforce_mode`,
///   `linked_mode`);
/// - `fixture`: an `expectation` and a `fixture_id`;
/// - `agent`: an `expectation`, a format version `v` and a `request_type`.
///
/// Every format has a `prepared_transaction`.
pub fn detect(object: &Map<String, Value>) -> Option<Format> {
    let has = |key: &str| object.contains_key(key);
    if !has("prepared_transaction") {
        return None;
    }
    if has("rpc") && !has("expectation") {
        return Some(Format::LedgerService);
    }
    if !has("expectation") {
        return None;
    }
    if has("default_mode") || has("enforce_mode") || has("linked_mode") {
        return Some(Format::E2e);
    }
    if has("fixture_id") {
        return Some(Format::Fixture);
    }
    if has("v") && has("request_type") {
        return Some(Format::Agent);
    }
    None
}

/// The record `object` is, read as `choice` decides.
pub fn parse_object(object: &Map<String, Value>, source: Source, choice: FormatChoice) -> Entry {
    let format = match choice {
        FormatChoice::Only(format) => format,
        FormatChoice::Auto => match detect(object) {
            Some(format) => format,
            None => {
                return bad(
                    source,
                    None,
                    "no known record format (agent, ledger-service, fixture or e2e)",
                );
            }
        },
    };
    match build(object, format, &source) {
        Ok(record) => Entry::Record(Box::new(record)),
        Err(reason) => bad(source, Some(format), reason),
    }
}

fn bad(source: Source, format: Option<Format>, reason: impl Into<String>) -> Entry {
    Entry::Bad(BadRecord {
        source,
        format,
        reason: reason.into(),
    })
}

fn build(o: &Map<String, Value>, format: Format, source: &Source) -> Result<Record, String> {
    let text = |key: &str| {
        o.get(key)
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    };
    let required = |key: &str| text(key).ok_or_else(|| format!("no {key}"));
    if format == Format::Agent {
        match o.get("v").and_then(Value::as_u64) {
            Some(AGENT_FORMAT_VERSION) => {}
            Some(v) => {
                return Err(format!(
                    "agent capture format version {v}; this reads version {AGENT_FORMAT_VERSION}"
                ));
            }
            None => return Err("no format version (v)".to_string()),
        }
    }
    let prepared = BASE64
        .decode(required("prepared_transaction")?)
        .map_err(|_| "prepared_transaction is not base64".to_string())?;
    let transaction = PreparedTransaction::decode(prepared.as_slice())
        .map_err(|e| format!("the prepared transaction does not decode: {e}"))?;
    let server_hash_base64 = match format {
        Format::Agent => required("server_hash_base64")?,
        Format::Fixture => text("server_hash_base64")
            .or_else(|| text("prepared_transaction_hash"))
            .ok_or("no server hash (server_hash_base64 or prepared_transaction_hash)")?,
        Format::LedgerService | Format::E2e => required("prepared_transaction_hash")?,
    };
    let hashing_scheme_version = required("hashing_scheme_version")?;
    let expectation = match format {
        Format::LedgerService => None,
        Format::Agent | Format::Fixture | Format::E2e => {
            let mut expectation = expectation_of(o.get("expectation"))?;
            with_recorded_terms(&mut expectation, o.get("recorded_terms"))?;
            Some(expectation)
        }
    };
    let request = match format {
        Format::Agent => request_of(
            text("request"),
            text("request_type").or_else(|| text("path")).as_deref(),
        ),
        Format::Fixture => request_of(text("request"), text("path").as_deref()),
        Format::LedgerService => request_of(text("request"), Some(required("rpc")?.as_str())),
        Format::E2e => RequestField::Absent,
    };
    let (synchronizer_id, label, operation_label) = match format {
        Format::LedgerService => (text("synchronizer_id"), text("label"), text("operation")),
        Format::E2e => (text("synchronizer"), None, None),
        Format::Agent | Format::Fixture => (None, None, None),
    };
    Ok(Record {
        source: source.clone(),
        format,
        at: text("at").and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok()),
        party: text("party"),
        command_id: text("command_id"),
        prepared,
        transaction,
        server_hash_base64,
        hashing_scheme_version,
        synchronizer_id,
        label,
        operation_label,
        expectation,
        request,
    })
}

/// An allocation's expectation with the terms its record keeps beside it, as the agent sends
/// them.
fn with_recorded_terms(expectation: &mut OperationExpectation, recorded: Option<&Value>) -> Result<(), String> {
    let OperationExpectation::Allocate { terms, .. } = expectation else {
        return Ok(());
    };
    match recorded.filter(|v| !v.is_null()) {
        Some(recorded) if terms.is_none() => {
            let parsed = serde_json::from_value(recorded.clone())
                .map_err(|e| format!("the recorded terms do not parse: {e}"))?;
            *terms = Some(parsed);
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The recorded expectation; an operation this release does not know (a retired one, say)
/// does not parse.
fn expectation_of(value: Option<&Value>) -> Result<OperationExpectation, String> {
    let value = value.filter(|v| !v.is_null()).ok_or("no expectation")?;
    serde_json::from_value(value.clone()).map_err(|e| {
        let text = e.to_string();
        let first = text.split(", expected").next().unwrap_or(&text);
        format!("the expectation does not parse: {first}")
    })
}

/// The request in `request` (base64), of the type `kind` names: an agent capture's
/// `request_type`, a fixture's `path` or a ledger-service capture's `rpc`.
fn request_of(request: Option<String>, kind: Option<&str>) -> RequestField {
    let Some(request) = request else {
        return RequestField::Absent;
    };
    let atomic = match kind {
        Some(LEDGER_REQUEST_TYPE | LEDGER_RPC | "ledger") => false,
        Some(ATOMIC_REQUEST_TYPE | ATOMIC_RPC | "atomic") => true,
        Some(other) => {
            return RequestField::Unreadable(format!("the request type {other:?} is not known"));
        }
        None => return RequestField::Unreadable("the request type is not named".to_string()),
    };
    let Ok(bytes) = BASE64.decode(request) else {
        return RequestField::Unreadable("the request is not base64".to_string());
    };
    let decoded = if atomic {
        PrepareAtomicTransactionRequest::decode(bytes.as_slice())
            .map(|r| Request::Atomic(Box::new(r)))
    } else {
        PrepareTransactionRequest::decode(bytes.as_slice()).map(|r| Request::Ledger(Box::new(r)))
    };
    match decoded {
        Ok(request) => RequestField::Decoded(request),
        Err(e) => RequestField::Unreadable(format!("the request does not decode: {e}")),
    }
}
