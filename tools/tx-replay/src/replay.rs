//! The checks of one record, as one JSON line.
//!
//! Each record runs `tx_verifier::verify_and_hash_with` twice, on the synchronizer of its
//! network ([`expected_synchronizer`]) and under the default package policy (the release
//! table, no trusted packages): with every check enforced (a linked agent), and in the default
//! mode of an agent that is not linked. Because the enforcing run stops at the first refusal,
//! the same checks also run one by one, as that function composes them: the hash, the
//! structural pass, the package pass, then the operation's inspector, whose failed field
//! checks are all listed. The two must agree; a record where they do not says so.

use std::collections::BTreeSet;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde::Serialize;
use serde_json::Value;
use time::format_description::well_known::Rfc3339;
use tx_verifier::packages::PackagePolicy;
use tx_verifier::{
    Coverage, OperationExpectation, RefusalKind, Synchronizer, VerifyMode, VerifySetting,
    WouldRefuse,
};

use crate::Network;
use crate::input::{BadRecord, Format, Record, RequestField, Source};
use crate::rebuild::{self, Context, Rebuilt};

/// What the replay is told besides the records.
#[derive(Clone, Copy, Debug, Default)]
pub struct Settings {
    /// The network of every record (`--network`); by default each record's own ([`network_of`]).
    pub network: Option<Network>,
}

/// How the self-computed hash compared with the server's.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum HashOutcome {
    Match,
    /// `server_hex` is empty when the server hash is not base64.
    Mismatch {
        server_hex: String,
        computed_hex: String,
    },
    Uncomputed {
        reason: String,
    },
}

/// The check that refused a transaction in every mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Stage {
    /// The structural pass (`tx_verifier::structure`).
    Structure,
    /// A package rule that refuses (no rule refuses in this release).
    Packages,
    /// A check of the operation's inspector that refuses in every mode.
    Inspection,
    /// An operation whose fields no inspector checks (PayFee), refused before any check.
    Unverified,
}

impl Stage {
    pub fn name(self) -> &'static str {
        match self {
            Self::Structure => "structure",
            Self::Packages => "packages",
            Self::Inspection => "inspection",
            Self::Unverified => "unverified",
        }
    }
}

/// The checks that refuse in every mode.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum StructureOutcome {
    Ok,
    Refused {
        stage: Stage,
        reason: String,
    },
    /// No check ran: the operation type is not one this release knows.
    NotRun {
        reason: String,
    },
}

/// The field checks: those that refuse only when the operation enforces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum FieldsOutcome {
    Ok,
    /// Every failed field check, in the inspector's order.
    WouldRefuse {
        reasons: Vec<String>,
    },
    /// No expectation, so no field check ran.
    NotRebuilt {
        reason: String,
    },
    /// A check before them refused the transaction.
    NotReached,
}

/// What the package pass found.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct PackagesOutcome {
    /// Whether the pass ran: it runs once the structure is accepted.
    pub checked: bool,
    pub findings: Vec<String>,
}

/// The verdict of one `verify_and_hash_with` run.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Verdict {
    /// How the operation's field checks acted in this run: `observe` or `enforce`.
    pub check_mode: &'static str,
    pub accepted: bool,
    /// `hash`, `structure`, `unverified` or `field`; `error` when the verification failed.
    pub refusal: Option<&'static str>,
    pub reason: Option<String>,
    /// What enforcing would have refused, where the field checks only observed.
    pub would_refuse: Vec<String>,
}

/// Where the expectation comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpectationSource {
    /// The agent's, as the record keeps it.
    Recorded,
    /// Rebuilt from the record's request ([`crate::rebuild`]).
    Rebuilt,
    /// None: the request lacks terms the agent's expectation needs.
    NotRebuilt,
}

/// A recorded expectation against the one rebuilt from the same record's request, as for a
/// ledger-service record: it shows where the rebuild differs from what the agent built.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum RebuildCheck {
    Same,
    Differs { fields: Vec<String> },
    NotRebuilt { reason: String },
}

/// The JSON line of one record.
#[derive(Clone, Debug, Serialize)]
pub struct Line {
    pub source: Source,
    pub format: &'static str,
    /// The operation type (`TransferCc`).
    pub operation: String,
    pub party: String,
    pub command_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    pub network: &'static str,
    /// The synchronizer the transaction must run on.
    pub synchronizer: String,
    pub expectation: ExpectationSource,
    /// What a rebuilt expectation leaves unset.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub notes: Vec<String>,
    pub hash: HashOutcome,
    pub structure: StructureOutcome,
    pub fields: FieldsOutcome,
    pub packages: PackagesOutcome,
    /// Every check enforced (a linked agent); `None` without an expectation.
    pub enforce: Option<Verdict>,
    /// An agent that is not linked, under `[verify] mode = "default"`; `None` without an
    /// expectation.
    pub default_mode: Option<Verdict>,
    /// How the type's field checks act for an agent that is not linked, by default.
    pub default_check_mode: Option<&'static str>,
    /// The inspector's warnings.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub warnings: Vec<String>,
    /// For a record with both an expectation and a request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rebuild_check: Option<RebuildCheck>,
    /// The enforcing run and the separate checks disagreeing (never expected).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inconsistency: Option<String>,
}

/// The network of `record`: `--network`; else a ledger-service record's label, when it names a
/// network; else the network whose pinned synchronizer the record (or its transaction) names,
/// MainNet's or TestNet's; else LocalNet for an end-to-end record and DevNet for the others.
pub fn network_of(record: &Record, settings: &Settings) -> Network {
    if let Some(network) = settings.network {
        return network;
    }
    if let Some(network) = record.label.as_deref().and_then(Network::from_name) {
        return network;
    }
    let named = named_synchronizer(record);
    for network in [Network::Mainnet, Network::Testnet] {
        let pinned = Synchronizer::pinned(network.name()).map(Synchronizer::expected);
        if !named.trim().is_empty() && pinned == Some(Synchronizer::expected(named)) {
            return network;
        }
    }
    match record.format {
        Format::E2e => Network::Local,
        Format::Agent | Format::LedgerService | Format::Fixture => Network::Devnet,
    }
}

/// The synchronizer the record names, else the one its transaction names.
fn named_synchronizer(record: &Record) -> &str {
    record
        .synchronizer_id
        .as_deref()
        .filter(|id| !id.trim().is_empty())
        .unwrap_or_else(|| record.transaction_synchronizer())
}

/// The synchronizer the transaction must run on: the one `network` pins (MainNet, TestNet);
/// on another network the one the record names, else the one its transaction names, as an
/// agent configured with its network's synchronizer has it.
pub fn expected_synchronizer(record: &Record, network: Network) -> Synchronizer {
    match Synchronizer::pinned(network.name()) {
        Some(pin) => Synchronizer::expected(pin),
        None => Synchronizer::expected(named_synchronizer(record)),
    }
}

/// The self-computed hash of `prepared` under `scheme` against the server's.
pub fn hash_outcome(prepared: &[u8], scheme: &str, server_hash_base64: &str) -> HashOutcome {
    let server = BASE64.decode(server_hash_base64).ok();
    match tx_verifier::hasher::try_compute_hash(prepared, scheme) {
        Ok(hash) if server.as_deref() == Some(hash.as_slice()) => HashOutcome::Match,
        Ok(hash) => HashOutcome::Mismatch {
            server_hex: server.map(hex::encode).unwrap_or_default(),
            computed_hex: hex::encode(hash),
        },
        Err(e) => HashOutcome::Uncomputed {
            reason: format!("{e:#}"),
        },
    }
}

/// The checks that refuse in every mode, the package findings, and the failed field checks
/// when the inspector ran.
struct Checked {
    structure: StructureOutcome,
    /// The failed field checks; `None` when the inspector did not run or refused.
    observed: Option<Vec<String>>,
    packages: PackagesOutcome,
    warnings: Vec<String>,
}

/// The checks of `verify_and_hash_with` before its hash, one by one: `shape` gives the
/// operation type and party the structural and package passes read, `expectation` the fields
/// the inspector checks.
fn check(
    record: &Record,
    shape: &OperationExpectation,
    expectation: Option<&OperationExpectation>,
    synchronizer: &Synchronizer,
    policy: &PackagePolicy,
) -> Checked {
    let mut checked = Checked {
        structure: StructureOutcome::Ok,
        observed: None,
        packages: PackagesOutcome::default(),
        warnings: Vec::new(),
    };
    let refused = |stage: Stage, reason: String| StructureOutcome::Refused { stage, reason };
    if shape.coverage() == Coverage::Unverified {
        let reason = format!(
            "{} is not verified: no inspector checks its fields",
            shape.name()
        );
        checked.structure = refused(Stage::Unverified, reason);
        return checked;
    }
    if let Err(reason) = tx_verifier::structure::check(&record.transaction, shape, synchronizer) {
        checked.structure = refused(Stage::Structure, reason);
        return checked;
    }
    let report = tx_verifier::packages::check(&record.transaction, shape, synchronizer, policy);
    checked.packages = PackagesOutcome {
        checked: report.checked,
        findings: report.findings.iter().map(ToString::to_string).collect(),
    };
    if let Some(reason) = policy.refusal(&report) {
        checked.structure = refused(Stage::Packages, reason);
        return checked;
    }
    let Some(expectation) = expectation else {
        return checked;
    };
    match tx_verifier::inspector::inspect_observing(&record.prepared, expectation, false) {
        Ok((result, observed)) => {
            checked.warnings = result.warnings;
            if result.accepted {
                checked.observed = Some(observed);
            } else {
                checked.structure = refused(
                    Stage::Inspection,
                    result.rejection_reason.unwrap_or(result.summary),
                );
            }
        }
        Err(e) => {
            checked.structure = refused(Stage::Inspection, format!("the inspection failed: {e:#}"))
        }
    }
    checked
}

/// Every check enforced, as a linked agent verifies.
fn enforcing(synchronizer: &Synchronizer, policy: &PackagePolicy) -> VerifyMode {
    VerifyMode {
        strict_all: true,
        setting: VerifySetting::Enforce,
        synchronizer: synchronizer.clone(),
        packages: policy.clone(),
    }
}

/// An agent that is not linked, under `[verify] mode = "default"`.
fn default_mode(synchronizer: &Synchronizer, policy: &PackagePolicy) -> VerifyMode {
    VerifyMode {
        strict_all: false,
        setting: VerifySetting::Default,
        synchronizer: synchronizer.clone(),
        packages: policy.clone(),
    }
}

fn refusal_name(kind: RefusalKind) -> &'static str {
    match kind {
        RefusalKind::Hash => "hash",
        RefusalKind::Structure => "structure",
        RefusalKind::Unverified => "unverified",
        RefusalKind::Field => "field",
    }
}

/// `verify_and_hash_with` on the record under `mode`.
fn verify(record: &Record, expectation: &OperationExpectation, mode: &VerifyMode) -> Verdict {
    let check_mode = mode.check_mode(expectation).as_str();
    match tx_verifier::verify_and_hash_with(
        &record.prepared,
        &record.server_hash_base64,
        &record.hashing_scheme_version,
        expectation,
        mode.clone(),
        false,
    ) {
        Ok(r) => Verdict {
            check_mode,
            accepted: r.accepted,
            refusal: r.refusal.map(refusal_name),
            reason: r.rejection_reason,
            would_refuse: r
                .would_refuse
                .into_iter()
                .map(|w| match w {
                    WouldRefuse::Inspector(reason) => reason,
                })
                .collect(),
        },
        Err(e) => Verdict {
            check_mode,
            accepted: false,
            refusal: Some("error"),
            reason: Some(format!("{e:#}")),
            would_refuse: Vec::new(),
        },
    }
}

/// Where the enforcing run disagrees with the separate checks, if it does.
fn inconsistency(
    enforce: &Verdict,
    structure: &StructureOutcome,
    fields: &FieldsOutcome,
    hash: &HashOutcome,
) -> Option<String> {
    let expected = match (structure, fields, hash) {
        (StructureOutcome::NotRun { .. }, _, _) => return None,
        (
            StructureOutcome::Refused {
                stage: Stage::Unverified,
                ..
            },
            _,
            _,
        ) => Some("unverified"),
        (StructureOutcome::Refused { .. }, _, _) => Some("structure"),
        (StructureOutcome::Ok, FieldsOutcome::WouldRefuse { .. }, _) => Some("field"),
        (StructureOutcome::Ok, _, HashOutcome::Match) => None,
        (StructureOutcome::Ok, _, _) => Some("hash"),
    };
    if enforce.refusal != expected {
        return Some(format!(
            "the enforcing verification refused for {:?}, the separate checks for {expected:?}",
            enforce.refusal
        ));
    }
    match fields {
        FieldsOutcome::WouldRefuse { reasons } if reasons.first() != enforce.reason.as_ref() => {
            Some(format!(
                "the enforcing verification refused with {:?}, the first failed field check is {:?}",
                enforce.reason,
                reasons.first()
            ))
        }
        _ => None,
    }
}

/// The fields in which `rebuilt` differs from `recorded`.
pub fn differing_fields(
    recorded: &OperationExpectation,
    rebuilt: &OperationExpectation,
) -> Vec<String> {
    let (Ok(Value::Object(a)), Ok(Value::Object(b))) = (
        serde_json::to_value(recorded),
        serde_json::to_value(rebuilt),
    ) else {
        return vec!["(not comparable)".to_string()];
    };
    let (Some((name_a, Value::Object(a))), Some((name_b, Value::Object(b)))) =
        (a.iter().next(), b.iter().next())
    else {
        return vec!["(not comparable)".to_string()];
    };
    if name_a != name_b {
        return vec![format!("the operation ({name_b}, not {name_a})")];
    }
    let mut keys: BTreeSet<&String> = a.keys().collect();
    keys.extend(b.keys());
    keys.into_iter()
        .filter(|key| a.get(*key) != b.get(*key))
        .cloned()
        .collect()
}

/// The checks of `record`, as its JSON line.
pub fn replay(record: &Record, settings: &Settings) -> Line {
    let network = network_of(record, settings);
    let synchronizer = expected_synchronizer(record, network);
    let policy = PackagePolicy::default();
    let party = record
        .party
        .clone()
        .or_else(|| record.expectation.as_ref().map(|e| e.party().to_string()))
        .or_else(|| record.transaction_party().map(str::to_string))
        .unwrap_or_default();
    let command_id = record
        .command_id
        .clone()
        .or_else(|| record.transaction_command_id().map(str::to_string))
        .unwrap_or_default();
    let ctx = Context {
        party: &party,
        command_id: &command_id,
        network,
        dso: synchronizer.dso(),
    };

    // The expectation: recorded, or rebuilt from the request
    let (source, expectation, shape, operation, notes, not_rebuilt) = match &record.expectation {
        Some(recorded) => (
            ExpectationSource::Recorded,
            Some(recorded.clone()),
            None,
            recorded.name().to_string(),
            Vec::new(),
            None,
        ),
        None => match rebuild::rebuild(&record.request, record.operation_label.as_deref(), &ctx) {
            Rebuilt::Rebuilt { expectation, notes } => {
                let name = expectation.name().to_string();
                (
                    ExpectationSource::Rebuilt,
                    Some(expectation),
                    None,
                    name,
                    notes,
                    None,
                )
            }
            Rebuilt::NotRebuilt {
                operation,
                shape,
                reason,
            } => (
                ExpectationSource::NotRebuilt,
                None,
                shape,
                operation,
                Vec::new(),
                Some(reason),
            ),
        },
    };
    let shape = expectation.as_ref().or(shape.as_ref());

    let hash = hash_outcome(
        &record.prepared,
        &record.hashing_scheme_version,
        &record.server_hash_base64,
    );
    let checked = match shape {
        Some(shape) => check(record, shape, expectation.as_ref(), &synchronizer, &policy),
        None => Checked {
            structure: StructureOutcome::NotRun {
                reason: format!("the operation type {operation:?} is not known"),
            },
            observed: None,
            packages: PackagesOutcome::default(),
            warnings: Vec::new(),
        },
    };
    let fields = match (not_rebuilt, &checked.structure, checked.observed) {
        (Some(reason), _, _) => FieldsOutcome::NotRebuilt { reason },
        (None, StructureOutcome::Ok, Some(observed)) if observed.is_empty() => FieldsOutcome::Ok,
        (None, StructureOutcome::Ok, Some(reasons)) => FieldsOutcome::WouldRefuse { reasons },
        (None, _, _) => FieldsOutcome::NotReached,
    };
    let (enforce, default, inconsistent) = match expectation.as_ref() {
        Some(e) => {
            let enforce = verify(record, e, &enforcing(&synchronizer, &policy));
            let default = verify(record, e, &default_mode(&synchronizer, &policy));
            let inconsistent = inconsistency(&enforce, &checked.structure, &fields, &hash);
            (Some(enforce), Some(default), inconsistent)
        }
        None => (None, None, None),
    };
    let default_check_mode = shape.map(|s| VerifyMode::default().check_mode(s).as_str());

    // A recorded expectation with a request: what a rebuild from that request gives
    let rebuild_check = match (&record.expectation, &record.request) {
        (Some(recorded), RequestField::Decoded(_)) => {
            Some(match rebuild::rebuild(&record.request, None, &ctx) {
                Rebuilt::Rebuilt { expectation, .. } => {
                    let fields = differing_fields(recorded, &expectation);
                    if fields.is_empty() {
                        RebuildCheck::Same
                    } else {
                        RebuildCheck::Differs { fields }
                    }
                }
                Rebuilt::NotRebuilt { reason, .. } => RebuildCheck::NotRebuilt { reason },
            })
        }
        _ => None,
    };

    Line {
        source: record.source.clone(),
        format: record.format.name(),
        operation,
        party,
        command_id,
        at: record.at.and_then(|at| at.format(&Rfc3339).ok()),
        network: network.name(),
        synchronizer: match &synchronizer {
            Synchronizer::Expected(id) => id.to_string(),
            Synchronizer::Unknown
            | Synchronizer::CheckedByAgent
            | Synchronizer::NotConfigured(_) => String::new(),
        },
        expectation: source,
        notes,
        hash,
        structure: checked.structure,
        fields,
        packages: checked.packages,
        enforce,
        default_mode: default,
        default_check_mode,
        warnings: checked.warnings,
        rebuild_check,
        inconsistency: inconsistent,
    }
}

/// The JSON line of a line or file that is not a record.
pub fn bad_line(bad: &BadRecord) -> Value {
    serde_json::json!({
        "source": bad.source,
        "format": bad.format.map(Format::name),
        "bad_record": bad.reason,
    })
}
