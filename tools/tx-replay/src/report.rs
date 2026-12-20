//! The tally of a replay per operation type, and its markdown.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

use crate::input::{BadRecord, Source};
use crate::replay::{
    ExpectationSource, FieldsOutcome, HashOutcome, Line, RebuildCheck, StructureOutcome,
};

/// Most rows a section lists; the rest are counted.
pub const MAX_ROWS: usize = 60;

/// The tally of one operation type. Each count is of records.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Row {
    pub records: usize,
    /// How the type's field checks act for an agent that is not linked, by default.
    pub default_check_mode: Option<&'static str>,
    pub hash_match: usize,
    pub hash_mismatch: usize,
    pub hash_uncomputed: usize,
    /// Refused in every mode: the structural pass, a package rule, or the inspector.
    pub structure_refused: usize,
    /// With a field check that would refuse.
    pub would_refuse: usize,
    pub not_rebuilt: usize,
    pub rebuilt: usize,
    /// With at least one package finding.
    pub package_findings: usize,
    /// Refused by an agent that is not linked, on default settings.
    pub default_refused: usize,
    /// Refused with every check enforced.
    pub enforce_refused: usize,
}

impl Row {
    fn add(&mut self, other: &Row) {
        self.records += other.records;
        self.hash_match += other.hash_match;
        self.hash_mismatch += other.hash_mismatch;
        self.hash_uncomputed += other.hash_uncomputed;
        self.structure_refused += other.structure_refused;
        self.would_refuse += other.would_refuse;
        self.not_rebuilt += other.not_rebuilt;
        self.rebuilt += other.rebuilt;
        self.package_findings += other.package_findings;
        self.default_refused += other.default_refused;
        self.enforce_refused += other.enforce_refused;
    }
}

/// The rebuild check of one operation type.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RebuildRow {
    pub same: usize,
    pub differs: usize,
    pub not_rebuilt: usize,
    /// The differing fields, by records.
    pub fields: BTreeMap<String, usize>,
    /// Why some were not rebuilt, by records.
    pub reasons: BTreeMap<String, usize>,
}

/// A text and the operation type it belongs to, counted by records.
pub type Reasons = BTreeMap<(String, String), usize>;

/// The tally of a whole replay.
#[derive(Clone, Debug, Default)]
pub struct Summary {
    pub files: usize,
    pub skipped: Vec<(String, String)>,
    /// Records by format name.
    pub formats: BTreeMap<&'static str, usize>,
    /// By operation type.
    pub rows: BTreeMap<String, Row>,
    pub bad: Vec<BadRecord>,
    pub first_at: Option<OffsetDateTime>,
    pub last_at: Option<OffsetDateTime>,
    pub would_refuse_reasons: Reasons,
    /// `stage: reason`.
    pub structure_reasons: Reasons,
    /// Records whose hash did not match: where, the operation type, and how.
    pub hash_problems: Vec<(Source, String, String)>,
    pub package_findings: Reasons,
    pub not_rebuilt_reasons: Reasons,
    /// `refusal: reason` of the default mode.
    pub default_refusals: Reasons,
    pub rebuild_checks: BTreeMap<String, RebuildRow>,
    /// Records whose enforcing run disagrees with the separate checks.
    pub inconsistent: Vec<(Source, String)>,
}

fn count(reasons: &mut Reasons, operation: &str, text: &str) {
    *reasons
        .entry((operation.to_string(), text.to_string()))
        .or_default() += 1;
}

impl Summary {
    /// Adds a record's line; `at` is when it was captured.
    pub fn add(&mut self, line: &Line, at: Option<OffsetDateTime>) {
        *self.formats.entry(line.format).or_default() += 1;
        if let Some(at) = at {
            self.first_at = Some(self.first_at.map_or(at, |first| first.min(at)));
            self.last_at = Some(self.last_at.map_or(at, |last| last.max(at)));
        }
        let op = line.operation.as_str();
        let row = self.rows.entry(line.operation.clone()).or_default();
        row.records += 1;
        if row.default_check_mode.is_none() {
            row.default_check_mode = line.default_check_mode;
        }
        match &line.hash {
            HashOutcome::Match => row.hash_match += 1,
            HashOutcome::Mismatch {
                server_hex,
                computed_hex,
            } => {
                row.hash_mismatch += 1;
                let text = format!("mismatch: server {server_hex}, computed {computed_hex}");
                self.hash_problems
                    .push((line.source.clone(), line.operation.clone(), text));
            }
            HashOutcome::Uncomputed { reason } => {
                row.hash_uncomputed += 1;
                self.hash_problems.push((
                    line.source.clone(),
                    line.operation.clone(),
                    format!("uncomputed: {reason}"),
                ));
            }
        }
        match &line.structure {
            StructureOutcome::Ok => {}
            StructureOutcome::Refused { stage, reason } => {
                row.structure_refused += 1;
                count(
                    &mut self.structure_reasons,
                    op,
                    &format!("{}: {reason}", stage.name()),
                );
            }
            StructureOutcome::NotRun { reason } => count(
                &mut self.structure_reasons,
                op,
                &format!("not run: {reason}"),
            ),
        }
        match &line.fields {
            FieldsOutcome::WouldRefuse { reasons } => {
                row.would_refuse += 1;
                for reason in reasons {
                    count(&mut self.would_refuse_reasons, op, reason);
                }
            }
            FieldsOutcome::NotRebuilt { reason } => {
                count(&mut self.not_rebuilt_reasons, op, reason)
            }
            FieldsOutcome::Ok | FieldsOutcome::NotReached => {}
        }
        match line.expectation {
            ExpectationSource::NotRebuilt => row.not_rebuilt += 1,
            ExpectationSource::Rebuilt => row.rebuilt += 1,
            ExpectationSource::Recorded => {}
        }
        if !line.packages.findings.is_empty() {
            row.package_findings += 1;
            for finding in &line.packages.findings {
                count(&mut self.package_findings, op, finding);
            }
        }
        if let Some(verdict) = line.default_mode.as_ref().filter(|v| !v.accepted) {
            row.default_refused += 1;
            let text = format!(
                "{}: {}",
                verdict.refusal.unwrap_or("?"),
                verdict.reason.as_deref().unwrap_or("")
            );
            count(&mut self.default_refusals, op, &text);
        }
        if line.enforce.as_ref().is_some_and(|v| !v.accepted) {
            row.enforce_refused += 1;
        }
        if let Some(check) = &line.rebuild_check {
            let rebuild = self
                .rebuild_checks
                .entry(line.operation.clone())
                .or_default();
            match check {
                RebuildCheck::Same => rebuild.same += 1,
                RebuildCheck::Differs { fields } => {
                    rebuild.differs += 1;
                    for field in fields {
                        *rebuild.fields.entry(field.clone()).or_default() += 1;
                    }
                }
                RebuildCheck::NotRebuilt { reason } => {
                    rebuild.not_rebuilt += 1;
                    *rebuild.reasons.entry(reason.clone()).or_default() += 1;
                }
            }
        }
        if let Some(why) = &line.inconsistency {
            self.inconsistent.push((line.source.clone(), why.clone()));
        }
    }

    /// Adds a line or file that is not a record.
    pub fn add_bad(&mut self, bad: BadRecord) {
        self.bad.push(bad);
    }

    /// Every type's counts added up.
    pub fn total(&self) -> Row {
        let mut total = Row::default();
        for row in self.rows.values() {
            total.add(row);
        }
        total
    }

    /// The records replayed.
    pub fn records(&self) -> usize {
        self.total().records
    }

    /// The operation types whose field checks ran on at least one record and would refuse
    /// none, each with its records and the records its field checks ran on.
    pub fn without_would_refuse(&self) -> Vec<(&str, usize, usize)> {
        self.rows
            .iter()
            .filter(|(_, row)| row.would_refuse == 0)
            .filter_map(|(op, row)| {
                let checked = row
                    .records
                    .saturating_sub(row.not_rebuilt)
                    .saturating_sub(row.structure_refused);
                (checked > 0).then_some((op.as_str(), row.records, checked))
            })
            .collect()
    }

    /// The tally as markdown.
    pub fn markdown(&self) -> String {
        let mut out = String::new();
        let total = self.total();
        let _ = writeln!(out, "# Transaction replay\n");
        let formats: Vec<String> = self
            .formats
            .iter()
            .map(|(f, n)| format!("{f} {n}"))
            .collect();
        let _ = writeln!(
            out,
            "{} records from {} files ({}); {} bad records; {} files skipped.",
            total.records,
            self.files,
            if formats.is_empty() {
                "none".to_string()
            } else {
                formats.join(", ")
            },
            self.bad.len(),
            self.skipped.len()
        );
        if let (Some(first), Some(last)) = (self.first_at, self.last_at) {
            let show = |t: OffsetDateTime| t.format(&Rfc3339).unwrap_or_default();
            let _ = writeln!(
                out,
                "Capture times, where records carry one: {} to {}.",
                show(first),
                show(last)
            );
        }
        let _ = writeln!(
            out,
            "\nEach record is verified with every check enforced (a linked agent) on its network's \
             synchronizer, under the default package policy, and again as an agent that is not linked on \
             default settings. \"Default mode\" is how the type's field checks act for such an agent; \
             \"Default refused\" counts what it refuses. Counts are of records.\n"
        );
        let _ = writeln!(out, "## Per operation type\n");
        let _ = writeln!(
            out,
            "| Operation | Default mode | Records | Hash match | Structure refused | Field would-refuse | Not rebuilt | Package findings | Default refused |"
        );
        let _ = writeln!(out, "|---|---|---:|---:|---:|---:|---:|---:|---:|");
        let row_line = |name: &str, mode: &str, r: &Row| {
            format!(
                "| {name} | {mode} | {} | {} | {} | {} | {} | {} | {} |",
                r.records,
                r.hash_match,
                r.structure_refused,
                r.would_refuse,
                r.not_rebuilt,
                r.package_findings,
                r.default_refused
            )
        };
        for (op, row) in &self.rows {
            let _ = writeln!(
                out,
                "{}",
                row_line(op, row.default_check_mode.unwrap_or("?"), row)
            );
        }
        let _ = writeln!(out, "{}", row_line("**Total**", "", &total));

        let without = self.without_would_refuse();
        let _ = writeln!(out, "\n## Types with no field check that would refuse\n");
        if without.is_empty() {
            let _ = writeln!(out, "None.");
        }
        for (op, records, checked) in without {
            let _ = writeln!(
                out,
                "- {op}: {records} records, field checks run on {checked}"
            );
        }

        reasons_section(
            &mut out,
            "Field checks that would refuse",
            "Reason",
            &self.would_refuse_reasons,
        );
        reasons_section(
            &mut out,
            "Refused in every mode",
            "Check: reason",
            &self.structure_reasons,
        );
        if !self.hash_problems.is_empty() {
            let _ = writeln!(out, "\n## Hashes that did not match\n");
            let _ = writeln!(out, "| Where | Operation | Hash |\n|---|---|---|");
            for (source, op, text) in self.hash_problems.iter().take(MAX_ROWS) {
                let _ = writeln!(
                    out,
                    "| {} | {op} | {} |",
                    cell(&source.to_string()),
                    cell(text)
                );
            }
            more(&mut out, self.hash_problems.len());
        }
        reasons_section(
            &mut out,
            "Package findings",
            "Finding",
            &self.package_findings,
        );
        reasons_section(
            &mut out,
            "Default-mode refusals",
            "Refusal",
            &self.default_refusals,
        );
        reasons_section(&mut out, "Not rebuilt", "Why", &self.not_rebuilt_reasons);
        if !self.rebuild_checks.is_empty() {
            let _ = writeln!(
                out,
                "\n## Rebuild check\n\nRecords with both an expectation and a request: the expectation rebuilt from \
                 the request, as for a ledger-service record, against the recorded one.\n"
            );
            let _ = writeln!(
                out,
                "| Operation | Same | Differs | Not rebuilt | Differing fields |\n|---|---:|---:|---:|---|"
            );
            for (op, r) in &self.rebuild_checks {
                let fields: Vec<String> =
                    r.fields.iter().map(|(f, n)| format!("{f} ({n})")).collect();
                let _ = writeln!(
                    out,
                    "| {op} | {} | {} | {} | {} |",
                    r.same,
                    r.differs,
                    r.not_rebuilt,
                    cell(&fields.join(", "))
                );
            }
        }
        if !self.inconsistent.is_empty() {
            let _ = writeln!(out, "\n## Inconsistencies\n\n| Where | What |\n|---|---|");
            for (source, why) in self.inconsistent.iter().take(MAX_ROWS) {
                let _ = writeln!(out, "| {} | {} |", cell(&source.to_string()), cell(why));
            }
            more(&mut out, self.inconsistent.len());
        }
        if !self.bad.is_empty() {
            let mut by_reason: BTreeMap<&str, usize> = BTreeMap::new();
            for bad in &self.bad {
                *by_reason.entry(bad.reason.as_str()).or_default() += 1;
            }
            let _ = writeln!(out, "\n## Bad records\n\n| Records | Reason |\n|---:|---|");
            for (reason, n) in &by_reason {
                let _ = writeln!(out, "| {n} | {} |", cell(reason));
            }
            let _ = writeln!(out, "\n| Where | Format | Reason |\n|---|---|---|");
            for bad in self.bad.iter().take(MAX_ROWS) {
                let format = bad.format.map_or("?", |f| f.name());
                let _ = writeln!(
                    out,
                    "| {} | {format} | {} |",
                    cell(&bad.source.to_string()),
                    cell(&bad.reason)
                );
            }
            more(&mut out, self.bad.len());
        }
        if !self.skipped.is_empty() {
            let _ = writeln!(out, "\n## Skipped files\n");
            for (file, why) in &self.skipped {
                let _ = writeln!(out, "- {file}: {why}");
            }
        }
        out
    }
}

/// A section of texts per operation type, most frequent first.
fn reasons_section(out: &mut String, title: &str, header: &str, reasons: &Reasons) {
    if reasons.is_empty() {
        return;
    }
    let mut rows: Vec<(&(String, String), &usize)> = reasons.iter().collect();
    rows.sort_by(|(a, n), (b, m)| a.0.cmp(&b.0).then(m.cmp(n)).then(a.1.cmp(&b.1)));
    let _ = writeln!(
        out,
        "\n## {title}\n\n| Operation | Records | {header} |\n|---|---:|---|"
    );
    for ((op, text), n) in rows.iter().take(MAX_ROWS) {
        let _ = writeln!(out, "| {op} | {n} | {} |", cell(text));
    }
    more(out, rows.len());
}

fn more(out: &mut String, len: usize) {
    if len > MAX_ROWS {
        let _ = writeln!(
            out,
            "\n{} more not shown; the JSON lines have every one.",
            len - MAX_ROWS
        );
    }
}

/// `text` as one markdown table cell.
fn cell(text: &str) -> String {
    text.replace('|', "\\|").replace(['\n', '\r'], " ")
}
