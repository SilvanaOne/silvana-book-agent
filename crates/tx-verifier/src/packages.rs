//! Package pinning: the package ids a transaction names, checked against the ids this release
//! knows.
//!
//! A signed transaction names each node's template package and, for an exercise or fetch made
//! through an interface, the interface package, by id; an input contract names the package it was
//! created with. The id is the hash of the package, while its name and version are whatever the
//! package declares: only the id identifies a package. The inspectors and [`crate::facts`] match
//! templates by module and entity; this pass checks the ids behind those names.
//!
//! The effective table is the release table (`packages.toml`, generated into
//! [`release_table`]), the operator's trusted packages (agent.toml `[trusted_packages]`,
//! [`TrustedPackages`]) and the USDCx bridge packages ([`bridge_packages`]), whose ids are the
//! USDCx pins.
//!
//! The rules, checked right after the structural checks ([`crate::structure`]):
//! - R1, node known: each node's template id and interface id is in the effective table, the
//!   table's name for a template id is the node's `package_name`, the module belongs to that name
//!   ([`module_package`]), and the name is one the operation uses ([`crate::structure::Shape`]).
//!   A known id that fails one of these is `name-mismatch` or `unexpected-package`.
//! - R2, DSO anchor: an unknown template id whose node declares `splice-amulet`, in an operation
//!   that uses it, is `anchored` (information only) when the node is a Create or Exercise that the
//!   network's DSO signs, or a Fetch of a contract the DSO signs right below an exercise that
//!   passes R1 or is anchored. Such a node commits only if the DSO's confirmers vet its package.
//!   Never for interfaces or any other package; nothing is anchored when the agent's network
//!   pins no DSO and its synchronizer is not known ([`Synchronizer::dso`]).
//! - R3, inputs: a known input id must pass the name binding (`name-mismatch`); an unknown one is
//!   `input-unknown` when it declares a name the operation uses, else `input-foreign`.
//! - R4, revoked: a revoked id is `revoked`, even where R2 would anchor it.
//! - R5, everything else: an unknown template id is `unknown`, an unknown interface id
//!   `unknown-interface`.
//! - R6: the inspectors keep matching templates by module and entity, and the public
//!   `inspector::inspect*`, `facts::extract_facts`, `facts::package_ids` and
//!   `structure::template_packages` apply no pinning: [`crate::verify_and_hash_with`] runs this
//!   pass, and [`check`] runs it alone.
//!
//! In this release every rule only reports ([`RULE_MODES`]): its findings travel with the
//! verification ([`crate::VerificationResult::packages`]) for the agent to log, and the
//! transaction is signed as before. A rule set to [`RuleMode::Refuse`] refuses as
//! [`crate::RefusalKind::Structure`], in every mode and past any `--force`.

use std::collections::{HashMap, HashSet};
use std::fmt::{self, Write as _};
use std::sync::Arc;

use crate::decode::canton_proto::com::daml::ledger::api::v2 as proto_v2;
use crate::structure;
use crate::synchronizer::Synchronizer;
use crate::types::OperationExpectation;
use proto_v2::Identifier;
use proto_v2::interactive::PreparedTransaction;
use proto_v2::interactive::metadata::input_contract::Contract as InputContract;
use proto_v2::interactive::transaction::v1::node::NodeType;

mod release;

/// A package of the release table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Package {
    /// The name the package declares.
    pub name: &'static str,
    /// The version the package declares.
    pub version: &'static str,
    /// The package id: the SHA-256 of the package's payload, 64 lowercase hex characters.
    pub id: &'static str,
    /// The DAR file the id was taken from.
    pub source: &'static str,
    /// Every use of the id is reported, even where the DSO anchor applies (R4).
    pub revoked: bool,
}

/// The release table, generated from `packages.toml`.
pub fn release_table() -> &'static [Package] {
    release::RELEASE
}

/// The USDCx bridge package: no DAR of it is on hand, so it is not in `packages.toml`, and the
/// effective table takes its ids from the USDCx pins.
pub const BRIDGE_PACKAGE_NAME: &str = "utility-bridge-v0";

/// Where the bridge entries come from.
const BRIDGE_SOURCE: &str = "usdcx::BRIDGE_PACKAGE_IDS";

/// The USDCx pins ([`crate::usdcx::BRIDGE_PACKAGE_IDS`]) as table entries, in their order.
const BRIDGE: [Package; 2] = {
    let [v0_1_5, v0_1_6] = crate::usdcx::BRIDGE_PACKAGE_IDS;
    [
        Package {
            name: BRIDGE_PACKAGE_NAME,
            version: "0.1.5",
            id: v0_1_5,
            source: BRIDGE_SOURCE,
            revoked: false,
        },
        Package {
            name: BRIDGE_PACKAGE_NAME,
            version: "0.1.6",
            id: v0_1_6,
            source: BRIDGE_SOURCE,
            revoked: false,
        },
    ]
};

/// The entries the effective table holds besides the release table and the trusted packages:
/// the USDCx bridge packages.
pub fn bridge_packages() -> &'static [Package] {
    &BRIDGE
}

/// The module families of each package name the table knows. A module belongs to a name when it
/// is one of the name's families or lies below one (`<family>.<more>`); no family belongs to two
/// names. Families are whole module names, so `Splice.Amulet` takes `Splice.Amulet.CryptoHash`
/// but not `Splice.AmuletRules`.
const FAMILIES: &[(&str, &[&str])] = &[
    ("atomic-dvp-v2", &["AtomicDVP"]),
    ("multicall-v1", &["MultiCall"]),
    (
        "recurring-payment-v2",
        &[
            "Coupon",
            "RecurringPayment",
            "RecurringPaymentAppService",
            "RecurringPaymentOffer",
            "RecurringPaymentRequest",
        ],
    ),
    (
        "splice-amulet",
        &[
            "Splice.Amulet",
            "Splice.AmuletAllocation",
            "Splice.AmuletAllocationV2",
            "Splice.AmuletConfig",
            "Splice.AmuletEventLog",
            "Splice.AmuletRules",
            "Splice.AmuletTransferInstruction",
            "Splice.DecentralizedSynchronizer",
            "Splice.Expiry",
            "Splice.ExternalPartyAmuletRules",
            "Splice.ExternalPartyConfigState",
            "Splice.Fees",
            "Splice.GovernanceLock",
            "Splice.Issuance",
            "Splice.RelRound",
            "Splice.Round",
            "Splice.Schedule",
            "Splice.TextLimits",
            "Splice.Types",
            "Splice.ValidatorLicense",
        ],
    ),
    (
        "splice-api-featured-app-v1",
        &["Splice.Api.FeaturedAppRightV1"],
    ),
    (
        "splice-api-token-allocation-instruction-v1",
        &["Splice.Api.Token.AllocationInstructionV1"],
    ),
    (
        "splice-api-token-allocation-instruction-v2",
        &["Splice.Api.Token.AllocationInstructionV2"],
    ),
    (
        "splice-api-token-allocation-v1",
        &["Splice.Api.Token.AllocationV1"],
    ),
    (
        "splice-api-token-allocation-v2",
        &["Splice.Api.Token.AllocationV2"],
    ),
    (
        "splice-api-token-holding-v1",
        &["Splice.Api.Token.HoldingV1"],
    ),
    (
        "splice-api-token-holding-v2",
        &["Splice.Api.Token.HoldingV2"],
    ),
    (
        "splice-api-token-metadata-v1",
        &["Splice.Api.Token.MetadataV1"],
    ),
    (
        "splice-api-token-transfer-events-v2",
        &["Splice.Api.Token.TransferEventsV2"],
    ),
    (
        "splice-api-token-transfer-instruction-v1",
        &["Splice.Api.Token.TransferInstructionV1"],
    ),
    (
        "splice-api-token-transfer-instruction-v2",
        &["Splice.Api.Token.TransferInstructionV2"],
    ),
    (
        "splice-wallet",
        &[
            "Splice.Wallet.BuyTrafficRequest",
            "Splice.Wallet.Install",
            "Splice.Wallet.MintingDelegation",
            "Splice.Wallet.TopUpState",
            "Splice.Wallet.TransferOffer",
            "Splice.Wallet.TransferPreapproval",
            "Splice.Wallet.VettingDependencies",
        ],
    ),
    (BRIDGE_PACKAGE_NAME, &["Utility.Bridge.V0"]),
    ("utility-credential-v0", &["Utility.Credential.V0"]),
    ("utility-registry-app-v0", &["Utility.Registry.App.V0"]),
    (
        "utility-registry-holding-v0",
        &["Utility.Registry.Holding.V0"],
    ),
    ("utility-registry-v0", &["Utility.Registry.V0"]),
    ("utility-settlement-app-v1", &["Utility.Settlement.App.V1"]),
];

/// Whether `module` is `family` or lies below it.
fn in_family(module: &str, family: &str) -> bool {
    module
        .strip_prefix(family)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('.'))
}

/// The package name `module` belongs to ([`FAMILIES`]).
pub fn module_package(module: &str) -> Option<&'static str> {
    FAMILIES
        .iter()
        .find(|(_, families)| families.iter().any(|family| in_family(module, family)))
        .map(|(name, _)| *name)
}

/// Whether `name` is a package name the effective table knows: one of the release table's, or
/// the USDCx bridge's.
pub fn known_name(name: &str) -> bool {
    release_table().iter().any(|p| p.name == name) || name == BRIDGE_PACKAGE_NAME
}

fn is_package_id(id: &str) -> bool {
    id.len() == 64 && id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// Numbers separated by dots, as package versions are.
fn is_version(version: &str) -> bool {
    !version.is_empty()
        && version
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
}

// ============================================================================
// The operator's trusted packages
// ============================================================================

/// Most entries agent.toml `[trusted_packages]` takes.
pub const MAX_TRUSTED_PACKAGES: usize = 256;

/// An entry of agent.toml `[trusted_packages]`: a package id the operator trusts besides the
/// release table, with the name and version its DAR declares.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TrustedPackage {
    pub id: String,
    pub name: String,
    pub version: String,
}

/// The operator's trusted packages, checked against the release table ([`TrustedPackages::new`]).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedPackages(Arc<[TrustedPackage]>);

impl TrustedPackages {
    /// `entries`, checked: at most [`MAX_TRUSTED_PACKAGES`]; each id 64 lowercase hex characters
    /// and listed once; each version numbers separated by dots; each name one the table knows
    /// ([`known_name`]). An id the release table or the USDCx pins already hold must carry the
    /// same name and version (an entry may not rename it), and a revoked id is refused.
    pub fn new(entries: Vec<TrustedPackage>) -> Result<Self, String> {
        check_trusted(&entries, release_table())?;
        Ok(Self(entries.into()))
    }

    pub fn entries(&self) -> &[TrustedPackage] {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The entries for a log line: `none`, or their count and each `name version id`.
    pub fn describe(&self) -> String {
        if self.0.is_empty() {
            return "none".to_string();
        }
        let listed: Vec<String> = self
            .0
            .iter()
            .map(|p| format!("{} {} {}", p.name, p.version, p.id))
            .collect();
        format!("{}: {}", self.0.len(), listed.join(", "))
    }
}

/// The checks of [`TrustedPackages::new`] against `release`.
fn check_trusted(entries: &[TrustedPackage], release: &[Package]) -> Result<(), String> {
    if entries.len() > MAX_TRUSTED_PACKAGES {
        return Err(format!(
            "{} packages are listed; at most {MAX_TRUSTED_PACKAGES}",
            entries.len()
        ));
    }
    let mut listed = HashSet::with_capacity(entries.len());
    for (i, entry) in entries.iter().enumerate() {
        let TrustedPackage { id, name, version } = entry;
        if !is_package_id(id) {
            return Err(format!(
                "packages[{i}]: id {id:?} is not a package id (64 lowercase hex characters)"
            ));
        }
        if !listed.insert(id.as_str()) {
            return Err(format!("packages[{i}]: id {id} is listed twice"));
        }
        if !is_version(version) {
            return Err(format!(
                "packages[{i}]: version {version:?} is not numbers separated by dots"
            ));
        }
        if let Some(known) = release
            .iter()
            .chain(BRIDGE.iter())
            .find(|p| p.id == id.as_str())
        {
            if known.revoked {
                return Err(format!(
                    "packages[{i}]: id {id} is {} {}, which the release table revokes",
                    known.name, known.version
                ));
            }
            if known.name != name.as_str() || known.version != version.as_str() {
                return Err(format!(
                    "packages[{i}]: id {id} is {} {} in the release table, not {name} {version}: \
                     an entry may not rename it",
                    known.name, known.version
                ));
            }
        }
        if !release.iter().any(|p| p.name == name.as_str()) && name.as_str() != BRIDGE_PACKAGE_NAME
        {
            return Err(format!(
                "packages[{i}]: {name:?} is not a package name the release table knows"
            ));
        }
    }
    Ok(())
}

// ============================================================================
// Rules and their modes
// ============================================================================

/// A rule of the package pass.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Rule {
    /// R1, node known: a known id under another name or module, or of a name the operation does
    /// not use.
    NodeKnown,
    /// R2, DSO anchor: an unknown `splice-amulet` id the network's DSO signs.
    DsoAnchor,
    /// R3, inputs: an input contract's package.
    Inputs,
    /// R4, revoked: a revoked id.
    Revoked,
    /// R5, everything else: an unknown template or interface id.
    Unknown,
}

impl Rule {
    /// `R1` to `R5`.
    pub fn code(self) -> &'static str {
        match self {
            Self::NodeKnown => "R1",
            Self::DsoAnchor => "R2",
            Self::Inputs => "R3",
            Self::Revoked => "R4",
            Self::Unknown => "R5",
        }
    }
}

/// What a rule does with what it finds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleMode {
    /// The finding goes with the verification, to be logged; the transaction is signed as before.
    Warn,
    /// The transaction is refused ([`crate::RefusalKind::Structure`]).
    Refuse,
}

/// The mode of each rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RuleModes {
    /// R1: `name-mismatch` and `unexpected-package` of a node.
    pub node_known: RuleMode,
    /// R2: `anchored`. Refusing here stops trusting the anchor: an unknown `splice-amulet` id is
    /// then refused like any other.
    pub dso_anchor: RuleMode,
    /// R3: `input-unknown`, `input-foreign` and an input's `name-mismatch`.
    pub inputs: RuleMode,
    /// R4: `revoked`.
    pub revoked: RuleMode,
    /// R5: `unknown` and `unknown-interface`.
    pub unknown: RuleMode,
}

impl RuleModes {
    /// The mode of `rule`.
    pub fn of(&self, rule: Rule) -> RuleMode {
        match rule {
            Rule::NodeKnown => self.node_known,
            Rule::DsoAnchor => self.dso_anchor,
            Rule::Inputs => self.inputs,
            Rule::Revoked => self.revoked,
            Rule::Unknown => self.unknown,
        }
    }
}

/// The mode of every rule, and the one place a rule is made strict: in this release every rule
/// only warns, so the agents' logs show what each would refuse before any does.
pub const RULE_MODES: RuleModes = RuleModes {
    node_known: RuleMode::Warn,
    dso_anchor: RuleMode::Warn,
    inputs: RuleMode::Warn,
    revoked: RuleMode::Warn,
    unknown: RuleMode::Warn,
};

/// How the package pass runs: the operator's trusted packages, under [`RULE_MODES`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackagePolicy {
    trusted: TrustedPackages,
    modes: RuleModes,
    /// Release ids the tests treat as revoked.
    #[cfg(test)]
    revoked: &'static [&'static str],
}

impl Default for PackagePolicy {
    fn default() -> Self {
        Self::new(TrustedPackages::default())
    }
}

impl PackagePolicy {
    /// The release table and the USDCx pins, with `trusted`, under [`RULE_MODES`].
    pub fn new(trusted: TrustedPackages) -> Self {
        Self {
            trusted,
            modes: RULE_MODES,
            #[cfg(test)]
            revoked: &[],
        }
    }

    pub fn trusted(&self) -> &TrustedPackages {
        &self.trusted
    }

    pub fn modes(&self) -> RuleModes {
        self.modes
    }

    /// A policy under other modes, with `revoked` treated as revoked: only tests run the rules in
    /// another mode.
    #[cfg(test)]
    pub(crate) fn with_modes(
        trusted: TrustedPackages,
        modes: RuleModes,
        revoked: &'static [&'static str],
    ) -> Self {
        Self {
            trusted,
            modes,
            revoked,
        }
    }

    /// The refusal of `report` under this policy: its first finding whose rule refuses.
    pub fn refusal(&self, report: &PackageReport) -> Option<String> {
        report
            .findings
            .iter()
            .find(|f| self.modes.of(f.rule) == RuleMode::Refuse)
            .map(|f| format!("package pinning: {f}"))
    }

    fn table(&self) -> Table<'_> {
        Table {
            trusted: self.trusted.entries(),
            #[cfg(test)]
            revoked: self.revoked,
        }
    }
}

// ============================================================================
// Findings
// ============================================================================

/// What a finding says of an id.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FindingKind {
    /// R2: an unknown `splice-amulet` id the network's DSO signs.
    Anchored,
    /// R3: an unknown input id of a name the operation uses.
    InputUnknown,
    /// R3: any other unknown input id.
    InputForeign,
    /// R4: a revoked id.
    Revoked,
    /// R5: an unknown template id.
    Unknown,
    /// R5: an unknown interface id.
    UnknownInterface,
    /// R1 (R3 on an input): the table's name for the id differs from the node's `package_name`,
    /// or the module does not belong to it.
    NameMismatch,
    /// R1: the table's name for the id is not one the operation uses.
    UnexpectedPackage,
}

impl FindingKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Anchored => "anchored",
            Self::InputUnknown => "input-unknown",
            Self::InputForeign => "input-foreign",
            Self::Revoked => "revoked",
            Self::Unknown => "unknown",
            Self::UnknownInterface => "unknown-interface",
            Self::NameMismatch => "name-mismatch",
            Self::UnexpectedPackage => "unexpected-package",
        }
    }

    /// The rule a finding of this kind belongs to, on a node or on an input contract.
    fn rule(self, input: bool) -> Rule {
        match self {
            Self::Anchored => Rule::DsoAnchor,
            Self::InputUnknown | Self::InputForeign => Rule::Inputs,
            Self::NameMismatch if input => Rule::Inputs,
            Self::Revoked => Rule::Revoked,
            Self::NameMismatch | Self::UnexpectedPackage => Rule::NodeKnown,
            Self::Unknown | Self::UnknownInterface => Rule::Unknown,
        }
    }
}

/// Where a finding is: a node, by its id, or an input contract.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Location {
    Node(String),
    Input,
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Node(id) => write!(f, "node {}", Shown(id)),
            Self::Input => f.write_str("input"),
        }
    }
}

/// Most characters of a name or an id from the transaction that a finding's text shows.
const MAX_TEXT_CHARS: usize = 160;

/// Text from the transaction as a log line may show it: a control character, a line separator
/// or a bidi mark (the agents' rule for log text) shows as `?`, and past [`MAX_TEXT_CHARS`]
/// characters `...` stands for the rest.
struct Shown<'a>(&'a str);

impl fmt::Display for Shown<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        for (i, c) in self.0.chars().enumerate() {
            if i >= MAX_TEXT_CHARS {
                return f.write_str("...");
            }
            let hidden = c.is_control()
                || matches!(
                    c,
                    '\u{2028}' | '\u{2029}' | '\u{061C}' | '\u{200E}' | '\u{200F}'
                )
                || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}');
            f.write_char(if hidden { '?' } else { c })?;
        }
        Ok(())
    }
}

/// One finding of the package pass.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PackageFinding {
    pub rule: Rule,
    pub at: Location,
    pub kind: FindingKind,
    /// `module:entity` of the template or interface.
    pub template: String,
    pub package_id: String,
    /// The `package_name` the node or input contract declares for its template; `None` for an
    /// interface, whose package the node does not name.
    pub package_name: Option<String>,
    /// The name and version the effective table gives the id, when it knows the id.
    pub known_as: Option<(String, String)>,
}

impl fmt::Display for PackageFinding {
    /// `rule location kind module:entity package-id`, then the declared name and the table's
    /// version, or the table's name and version where they differ.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} {} {} {} {}",
            self.rule.code(),
            self.at,
            self.kind.as_str(),
            Shown(&self.template),
            Shown(&self.package_id)
        )?;
        match (&self.package_name, &self.known_as) {
            (Some(declared), Some((name, version))) if declared == name => {
                write!(f, " {} {}", Shown(declared), Shown(version))
            }
            (Some(declared), Some((name, version))) => write!(
                f,
                " {} (table: {} {})",
                Shown(declared),
                Shown(name),
                Shown(version)
            ),
            (Some(declared), None) => write!(f, " {}", Shown(declared)),
            (None, Some((name, version))) => write!(f, " {} {}", Shown(name), Shown(version)),
            (None, None) => Ok(()),
        }
    }
}

/// Most findings [`PackageReport`]'s text shows; the rest are counted.
pub const MAX_SHOWN_FINDINGS: usize = 16;

/// What the package pass found in one transaction.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackageReport {
    /// Whether the pass ran: it runs once the structural checks accept the transaction.
    pub checked: bool,
    /// In node order, then the input contracts (each distinct finding once).
    pub findings: Vec<PackageFinding>,
}

impl PackageReport {
    /// Whether a finding other than `anchored` is there: a log line that shows it is a warning.
    pub fn needs_warning(&self) -> bool {
        self.findings
            .iter()
            .any(|f| f.kind != FindingKind::Anchored)
    }

    /// The findings of `kind`.
    pub fn count(&self, kind: FindingKind) -> usize {
        self.findings.iter().filter(|f| f.kind == kind).count()
    }
}

impl fmt::Display for PackageReport {
    /// `unchecked`, `0`, or the count and the first [`MAX_SHOWN_FINDINGS`] findings:
    /// `2 [R2 node 4 anchored ...; R3 input input-unknown ...]`, `+N more` past them.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.checked {
            return f.write_str("unchecked");
        }
        write!(f, "{}", self.findings.len())?;
        if self.findings.is_empty() {
            return Ok(());
        }
        f.write_str(" [")?;
        for (i, finding) in self.findings.iter().take(MAX_SHOWN_FINDINGS).enumerate() {
            if i > 0 {
                f.write_str("; ")?;
            }
            write!(f, "{finding}")?;
        }
        let hidden = self.findings.len().saturating_sub(MAX_SHOWN_FINDINGS);
        if hidden > 0 {
            write!(f, "; +{hidden} more")?;
        }
        f.write_str("]")
    }
}

// ============================================================================
// The pass
// ============================================================================

/// The package of CC, the one package the DSO anchor applies to.
const SPLICE_AMULET: &str = "splice-amulet";

/// What the effective table says of an id.
struct Known<'a> {
    name: &'a str,
    version: &'a str,
    revoked: bool,
}

/// The effective table: the release table, the USDCx pins and the trusted packages.
struct Table<'a> {
    trusted: &'a [TrustedPackage],
    #[cfg(test)]
    revoked: &'a [&'a str],
}

impl Table<'_> {
    fn lookup(&self, id: &str) -> Option<Known<'_>> {
        let known = release_table()
            .iter()
            .chain(BRIDGE.iter())
            .find(|p| p.id == id)
            .map(|p| Known {
                name: p.name,
                version: p.version,
                revoked: p.revoked,
            })
            .or_else(|| {
                self.trusted.iter().find(|p| p.id == id).map(|p| Known {
                    name: &p.name,
                    version: &p.version,
                    revoked: false,
                })
            });
        #[cfg(test)]
        let known = known.map(|k| Known {
            revoked: k.revoked || self.revoked.iter().any(|r| *r == id),
            ..k
        });
        known
    }
}

/// What the pass made of a node's template, for the fetches right below it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// It passes R1, or is anchored.
    Trusted,
    Other,
}

/// The finding on a template or interface `id`, if any, with what the table knows of it.
struct Judged<'a> {
    kind: Option<FindingKind>,
    known: Option<Known<'a>>,
}

/// Whether `name` is one of the operation's package names.
fn uses(names: &[&str], name: &str) -> bool {
    names.contains(&name)
}

/// R1, R2, R4 and R5 on a node's template `id`, declared as `declared`; `anchor` tells whether
/// the DSO anchor's signature condition holds.
fn judge_template<'a>(
    table: &'a Table<'_>,
    id: &Identifier,
    declared: &str,
    names: &[&str],
    anchor: bool,
) -> Judged<'a> {
    let known = table.lookup(&id.package_id);
    let kind = match &known {
        Some(k) if k.revoked => Some(FindingKind::Revoked),
        Some(k) if k.name != declared || module_package(&id.module_name) != Some(k.name) => {
            Some(FindingKind::NameMismatch)
        }
        Some(k) if !uses(names, k.name) => Some(FindingKind::UnexpectedPackage),
        Some(_) => None,
        None if anchor && declared == SPLICE_AMULET && uses(names, SPLICE_AMULET) => {
            Some(FindingKind::Anchored)
        }
        None => Some(FindingKind::Unknown),
    };
    Judged { kind, known }
}

/// R1, R4 and R5 on a node's interface `id`.
fn judge_interface<'a>(table: &'a Table<'_>, id: &Identifier, names: &[&str]) -> Judged<'a> {
    let known = table.lookup(&id.package_id);
    let kind = match &known {
        Some(k) if k.revoked => Some(FindingKind::Revoked),
        Some(k) if module_package(&id.module_name) != Some(k.name) => {
            Some(FindingKind::NameMismatch)
        }
        Some(k) if !uses(names, k.name) => Some(FindingKind::UnexpectedPackage),
        Some(_) => None,
        None => Some(FindingKind::UnknownInterface),
    };
    Judged { kind, known }
}

/// R3 and R4 on an input contract's template `id`, declared as `declared`.
fn judge_input<'a>(
    table: &'a Table<'_>,
    id: &Identifier,
    declared: &str,
    names: &[&str],
) -> Judged<'a> {
    let known = table.lookup(&id.package_id);
    let kind = match &known {
        Some(k) if k.revoked => Some(FindingKind::Revoked),
        Some(k) if k.name != declared || module_package(&id.module_name) != Some(k.name) => {
            Some(FindingKind::NameMismatch)
        }
        Some(_) => None,
        None if uses(names, declared) => Some(FindingKind::InputUnknown),
        None => Some(FindingKind::InputForeign),
    };
    Judged { kind, known }
}

fn finding(
    kind: FindingKind,
    at: Location,
    id: &Identifier,
    declared: Option<&str>,
    known: Option<&Known<'_>>,
) -> PackageFinding {
    let input = at == Location::Input;
    PackageFinding {
        rule: kind.rule(input),
        at,
        kind,
        template: format!("{}:{}", id.module_name, id.entity_name),
        package_id: id.package_id.clone(),
        package_name: declared.map(str::to_string),
        known_as: known.map(|k| (k.name.to_string(), k.version.to_string())),
    }
}

/// The package pass over `prepared` as a transaction of `expectation`, on `synchronizer` (whose
/// network decides the DSO), under `policy`. It reads the nodes the roots reach and the input
/// contracts; a transaction without a readable tree is reported unchecked.
pub fn check(
    prepared: &PreparedTransaction,
    expectation: &OperationExpectation,
    synchronizer: &Synchronizer,
    policy: &PackagePolicy,
) -> PackageReport {
    let Some(tx) = prepared.transaction.as_ref() else {
        return PackageReport::default();
    };
    let Ok(visits) = structure::walk(tx) else {
        return PackageReport::default();
    };
    let table = policy.table();
    let names = structure::shape(expectation).packages;
    let dso = synchronizer.dso();
    let dso_signs = |signatories: &[String]| {
        dso.as_deref()
            .is_some_and(|dso| signatories.iter().any(|s| s == dso))
    };
    let mut parents: HashMap<&str, &str> = HashMap::new();
    for &(id, node) in &visits {
        if let NodeType::Exercise(e) = node {
            for child in &e.children {
                parents.insert(child.as_str(), id);
            }
        }
    }
    let mut standing: HashMap<&str, Standing> = HashMap::with_capacity(visits.len());
    let mut findings = Vec::new();
    for &(id, node) in &visits {
        let (template, interface, declared, anchor) = match node {
            NodeType::Create(c) => (
                c.template_id.as_ref(),
                None,
                c.package_name.as_str(),
                dso_signs(&c.signatories),
            ),
            NodeType::Exercise(e) => (
                e.template_id.as_ref(),
                e.interface_id.as_ref(),
                e.package_name.as_str(),
                dso_signs(&e.signatories),
            ),
            NodeType::Fetch(f) => {
                let below_trusted = parents
                    .get(id)
                    .is_some_and(|parent| standing.get(parent) == Some(&Standing::Trusted));
                (
                    f.template_id.as_ref(),
                    f.interface_id.as_ref(),
                    f.package_name.as_str(),
                    below_trusted && dso_signs(&f.signatories),
                )
            }
            NodeType::QueryByKey(q) => {
                (q.template_id.as_ref(), None, q.package_name.as_str(), false)
            }
            NodeType::Rollback(_) => (None, None, "", false),
        };
        if let Some(template) = template {
            let judged = judge_template(&table, template, declared, names, anchor);
            let trusted = matches!(judged.kind, None | Some(FindingKind::Anchored));
            standing.insert(
                id,
                if trusted {
                    Standing::Trusted
                } else {
                    Standing::Other
                },
            );
            if let Some(kind) = judged.kind {
                let at = Location::Node(id.to_string());
                findings.push(finding(
                    kind,
                    at,
                    template,
                    Some(declared),
                    judged.known.as_ref(),
                ));
            }
        }
        if let Some(interface) = interface {
            let judged = judge_interface(&table, interface, names);
            if let Some(kind) = judged.kind {
                let at = Location::Node(id.to_string());
                findings.push(finding(kind, at, interface, None, judged.known.as_ref()));
            }
        }
    }
    let mut seen = HashSet::new();
    for input in prepared.metadata.iter().flat_map(|m| &m.input_contracts) {
        let Some(InputContract::V1(c)) = &input.contract else {
            continue;
        };
        let Some(template) = c.template_id.as_ref() else {
            continue;
        };
        let judged = judge_input(&table, template, &c.package_name, names);
        if let Some(kind) = judged.kind {
            let found = finding(
                kind,
                Location::Input,
                template,
                Some(&c.package_name),
                judged.known.as_ref(),
            );
            if seen.insert(found.clone()) {
                findings.push(found);
            }
        }
    }
    PackageReport {
        checked: true,
        findings,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{
        AGENT, create, create_node, encode, exercise, exercise_node, fetch, fetch_node, record,
        tx_of, with_input_contract,
    };
    use crate::{RefusalKind, VerifyMode, VerifySetting};
    use base64::{Engine, engine::general_purpose::STANDARD as BASE64};
    use proto_v2::interactive::daml_transaction::node::VersionedNode;
    use std::collections::{BTreeMap, BTreeSet};

    /// DevNet's logical synchronizer, of the captured records.
    const DEVNET: &str =
        "global-domain::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7aac881bb471a";
    /// DevNet's DSO party: `DSO::` and the namespace of its synchronizer.
    const DEVNET_DSO: &str =
        "DSO::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7aac881bb471a";
    /// An id no table holds.
    const UNKNOWN: &str = "abababababababababababababababababababababababababababababababab";
    /// A package that declares splice-amulet 0.1.20 under another id than the official one: a
    /// verified DALF from a development folder.
    const LOOKALIKE_AMULET: &str =
        "691a627f97ca3dac8795bfac9e922a044fe48de3f5c9a3baa9f4a2cfe41ae3d5";
    /// Release ids, by name and version.
    const AMULET_0_1_25: &str = "c5203dee918350373a993328e345872113bd5f8c8f0f51967014d813e583ae66";
    const AMULET_0_1_9: &str = "a5b055492fb8f08b2e7bc0fc94da6da50c39c2e1d7f24cd5ea8db12fc87c1332";
    const WALLET_0_1_26: &str = "5838793a7f11fbc16159065094823fb662120184ede48922dff092958dae6857";
    const HOLDING_API_1_0_0: &str =
        "718a0f77e505a8de22f188bd4c87fe74101274e9d4cb1bfac7d09aec7158d35b";
    const SETTLEMENT_1_2_0: &str =
        "f169e1d84c476cb1321eff8ac2aebc9ce1c6b20790db5e788ee4ca87256a0639";
    const REGISTRY_APP_0_10_0: &str =
        "15cf1eaaf35b3736d95bc5c260d3da5507cbd1edc5680f2d55d98de04e34d545";

    fn devnet() -> Synchronizer {
        Synchronizer::expected(DEVNET)
    }

    fn all(mode: RuleMode) -> RuleModes {
        RuleModes {
            node_known: mode,
            dso_anchor: mode,
            inputs: mode,
            revoked: mode,
            unknown: mode,
        }
    }

    /// Every rule warns but `rule`, which refuses.
    fn only_refusing(rule: Rule) -> RuleModes {
        let mut modes = all(RuleMode::Warn);
        match rule {
            Rule::NodeKnown => modes.node_known = RuleMode::Refuse,
            Rule::DsoAnchor => modes.dso_anchor = RuleMode::Refuse,
            Rule::Inputs => modes.inputs = RuleMode::Refuse,
            Rule::Revoked => modes.revoked = RuleMode::Refuse,
            Rule::Unknown => modes.unknown = RuleMode::Refuse,
        }
        modes
    }

    const RULES: [Rule; 5] = [
        Rule::NodeKnown,
        Rule::DsoAnchor,
        Rule::Inputs,
        Rule::Revoked,
        Rule::Unknown,
    ];

    fn records(body: &str) -> Vec<serde_json::Value> {
        body.lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| serde_json::from_str(l).unwrap())
            .collect()
    }

    fn decoded(raw: &serde_json::Value) -> (PreparedTransaction, OperationExpectation) {
        use prost::Message;
        let bytes = BASE64
            .decode(raw["prepared_transaction"].as_str().unwrap())
            .unwrap();
        (
            PreparedTransaction::decode(bytes.as_slice()).unwrap(),
            serde_json::from_value(raw["expectation"].clone()).unwrap(),
        )
    }

    /// Every captured record of the fixtures; the offers were moved onto DevNet's parties and
    /// synchronizer when they were captured.
    fn fixtures() -> Vec<(String, PreparedTransaction, OperationExpectation)> {
        let files = [
            (
                "accept_dvp",
                include_str!("../tests/fixtures/devnet-20261124/accept_dvp.jsonl"),
            ),
            (
                "allocate",
                include_str!("../tests/fixtures/devnet-20261124/allocate.jsonl"),
            ),
            (
                "atomic_dvp_settle",
                include_str!("../tests/fixtures/devnet-20261124/atomic_dvp_settle.jsonl"),
            ),
            (
                "prepay_traffic",
                include_str!("../tests/fixtures/devnet-20261124/prepay_traffic.jsonl"),
            ),
            (
                "propose_dvp",
                include_str!("../tests/fixtures/devnet-20261124/propose_dvp.jsonl"),
            ),
            (
                "request_preapproval",
                include_str!("../tests/fixtures/devnet-20261124/request_preapproval.jsonl"),
            ),
            (
                "split_cc",
                include_str!("../tests/fixtures/devnet-20261124/split_cc.jsonl"),
            ),
            (
                "transfer_cc",
                include_str!("../tests/fixtures/devnet-20261124/transfer_cc.jsonl"),
            ),
            (
                "transfer_cip56",
                include_str!("../tests/fixtures/devnet-20261124/transfer_cip56.jsonl"),
            ),
            (
                "create_atomic_dvp_venue",
                include_str!("../tests/fixtures/devnet-20261217/create_atomic_dvp_venue.jsonl"),
            ),
            (
                "issue_tickets",
                include_str!("../tests/fixtures/devnet-20261217/issue_tickets.jsonl"),
            ),
            (
                "split_holdings",
                include_str!("../tests/fixtures/devnet-20261217/split_holdings.jsonl"),
            ),
            (
                "update_venue_key",
                include_str!("../tests/fixtures/devnet-20261217/update_venue_key.jsonl"),
            ),
            (
                "transfer_offers",
                include_str!("../tests/fixtures/offers/transfer_offers.jsonl"),
            ),
        ];
        let mut all = Vec::new();
        for (name, body) in files {
            for (i, raw) in records(body).iter().enumerate() {
                let (p, exp) = decoded(raw);
                all.push((format!("{name}[{i}]"), p, exp));
            }
        }
        all
    }

    /// The captured CLI transfer of 1 CC on DevNet: a node tree of splice-amulet only, every
    /// node signed by DevNet's DSO, and inputs of three splice-amulet versions.
    fn transfer_cc() -> (PreparedTransaction, OperationExpectation) {
        let body = include_str!("../tests/fixtures/devnet-20261124/transfer_cc.jsonl");
        decoded(&records(body)[1])
    }

    fn node_mut<'a>(p: &'a mut PreparedTransaction, id: &str) -> &'a mut NodeType {
        p.transaction
            .as_mut()
            .unwrap()
            .nodes
            .iter_mut()
            .find(|n| n.node_id == id)
            .and_then(|n| match n.versioned_node.as_mut() {
                Some(VersionedNode::V1(v1)) => v1.node_type.as_mut(),
                None => None,
            })
            .unwrap()
    }

    fn template_mut<'a>(p: &'a mut PreparedTransaction, id: &str) -> &'a mut Identifier {
        match node_mut(p, id) {
            NodeType::Create(c) => c.template_id.as_mut().unwrap(),
            NodeType::Exercise(e) => e.template_id.as_mut().unwrap(),
            NodeType::Fetch(f) => f.template_id.as_mut().unwrap(),
            _ => panic!("node {id} has no template"),
        }
    }

    fn package_name_mut<'a>(p: &'a mut PreparedTransaction, id: &str) -> &'a mut String {
        match node_mut(p, id) {
            NodeType::Create(c) => &mut c.package_name,
            NodeType::Exercise(e) => &mut e.package_name,
            NodeType::Fetch(f) => &mut f.package_name,
            _ => panic!("node {id} has no package name"),
        }
    }

    fn signatories_mut<'a>(p: &'a mut PreparedTransaction, id: &str) -> &'a mut Vec<String> {
        match node_mut(p, id) {
            NodeType::Create(c) => &mut c.signatories,
            NodeType::Exercise(e) => &mut e.signatories,
            NodeType::Fetch(f) => &mut f.signatories,
            _ => panic!("node {id} has no signatories"),
        }
    }

    /// The input contract of template `module:entity`.
    fn input_mut<'a>(
        p: &'a mut PreparedTransaction,
        template: &str,
    ) -> &'a mut proto_v2::interactive::transaction::v1::Create {
        p.metadata
            .as_mut()
            .unwrap()
            .input_contracts
            .iter_mut()
            .find_map(|input| match input.contract.as_mut() {
                Some(InputContract::V1(c))
                    if c.template_id.as_ref().is_some_and(|t| {
                        format!("{}:{}", t.module_name, t.entity_name) == template
                    }) =>
                {
                    Some(c)
                }
                _ => None,
            })
            .unwrap()
    }

    /// `p` verified with its own hash on DevNet by an agent that is not linked, under `policy`.
    fn verified(
        p: &PreparedTransaction,
        exp: &OperationExpectation,
        policy: PackagePolicy,
    ) -> crate::VerificationResult {
        let bytes = encode(p);
        let hash = crate::hasher::try_compute_hash(&bytes, "V2").unwrap();
        let mode = VerifyMode {
            strict_all: false,
            setting: VerifySetting::Default,
            synchronizer: devnet(),
            packages: policy,
        };
        crate::verify_and_hash_with(&bytes, &BASE64.encode(hash), "V2", exp, mode, false).unwrap()
    }

    fn kinds(report: &PackageReport) -> Vec<(Rule, FindingKind)> {
        report.findings.iter().map(|f| (f.rule, f.kind)).collect()
    }

    // ---- the table ----

    #[test]
    fn the_release_table_holds_unique_lowercase_ids_and_one_entry_per_version() {
        let table = release_table();
        assert_eq!(table.len(), 128);
        let mut ids = BTreeSet::new();
        let mut versions = BTreeSet::new();
        for p in table.iter().chain(BRIDGE.iter()) {
            assert!(is_package_id(p.id), "{p:?}");
            assert!(ids.insert(p.id), "{} is listed twice", p.id);
            assert!(versions.insert((p.name, p.version)), "{p:?}");
            assert!(is_version(p.version), "{p:?}");
            assert!(
                module_package_names().contains(p.name),
                "{} has no module family",
                p.name
            );
        }
        for p in table {
            assert!(p.source.ends_with(".dar"), "{p:?}");
            match p.source.split_once('/') {
                None => {}
                Some((bundle, dar)) => {
                    assert!(
                        bundle.starts_with("canton-network-utility-dars-") && !dar.contains('/'),
                        "{p:?}"
                    );
                }
            }
            assert!(!p.revoked, "this release revokes nothing: {p:?}");
        }
        // Neither the lock packages nor a rebuild of one
        assert!(!table.iter().any(|p| p.name.contains("lock")));
        assert!(
            table
                .iter()
                .any(|p| p.name == "atomic-dvp-v2" && p.version == "0.1.2")
        );
    }

    fn module_package_names() -> BTreeSet<&'static str> {
        FAMILIES.iter().map(|(name, _)| *name).collect()
    }

    #[test]
    fn each_module_family_belongs_to_one_package_name() {
        let mut owners: BTreeMap<&str, &str> = BTreeMap::new();
        for (name, families) in FAMILIES {
            assert!(known_name(name), "{name} is not in the table");
            assert!(!families.is_empty(), "{name}");
            for family in *families {
                assert_eq!(
                    owners.insert(family, name),
                    None,
                    "{family} is listed twice"
                );
            }
        }
        // No family lies below another name's
        for (a, owner_a) in &owners {
            for (b, owner_b) in &owners {
                if a != b && in_family(b, a) {
                    assert_eq!(owner_a, owner_b, "{b} lies below {a}");
                }
            }
        }
        // Every name of the table has its families
        for p in release_table() {
            assert!(module_package_names().contains(p.name), "{}", p.name);
        }
        assert_eq!(module_package("Splice.Amulet"), Some(SPLICE_AMULET));
        assert_eq!(
            module_package("Splice.Amulet.CryptoHash"),
            Some(SPLICE_AMULET)
        );
        assert_eq!(module_package("Splice.AmuletRules"), Some(SPLICE_AMULET));
        assert_eq!(module_package("Splice.Wallet.Payment"), None);
        assert_eq!(module_package("Splice.Util"), None);
        assert_eq!(module_package("Splice.Amuletx"), None);
        assert_eq!(
            module_package("Utility.Registry.V0.Holding.Transfer"),
            Some("utility-registry-v0")
        );
        assert_eq!(
            module_package("Utility.Registry.App.V0.Model.Transfer"),
            Some("utility-registry-app-v0")
        );
        assert_eq!(module_package("Lock"), None);
    }

    /// The modules each name's packages in the table define, read from their DARs.
    const DAR_MODULES: &[(&str, &[&str])] = &[
        (
            "atomic-dvp-v2",
            &["AtomicDVP", "AtomicDVP.Ed25519", "AtomicDVP.Ed25519Fiat"],
        ),
        ("multicall-v1", &["MultiCall"]),
        (
            "recurring-payment-v2",
            &[
                "Coupon",
                "RecurringPayment",
                "RecurringPaymentAppService",
                "RecurringPaymentOffer",
                "RecurringPaymentRequest",
            ],
        ),
        (
            "splice-amulet",
            &[
                "Splice.Amulet",
                "Splice.Amulet.CryptoHash",
                "Splice.Amulet.DedicatedSynchronizer",
                "Splice.Amulet.RewardAccountingV2",
                "Splice.Amulet.TokenApiUtils",
                "Splice.Amulet.TwoStepTransfer",
                "Splice.AmuletAllocation",
                "Splice.AmuletAllocationV2",
                "Splice.AmuletConfig",
                "Splice.AmuletEventLog",
                "Splice.AmuletRules",
                "Splice.AmuletTransferInstruction",
                "Splice.DecentralizedSynchronizer",
                "Splice.Expiry",
                "Splice.ExternalPartyAmuletRules",
                "Splice.ExternalPartyConfigState",
                "Splice.Fees",
                "Splice.GovernanceLock",
                "Splice.GovernanceLock.Request",
                "Splice.GovernanceLock.Substitution",
                "Splice.GovernanceLock.Transfer",
                "Splice.Issuance",
                "Splice.RelRound",
                "Splice.Round",
                "Splice.Schedule",
                "Splice.TextLimits",
                "Splice.Types",
                "Splice.ValidatorLicense",
            ],
        ),
        (
            "splice-api-featured-app-v1",
            &["Splice.Api.FeaturedAppRightV1"],
        ),
        (
            "splice-api-token-allocation-instruction-v1",
            &["Splice.Api.Token.AllocationInstructionV1"],
        ),
        (
            "splice-api-token-allocation-instruction-v2",
            &["Splice.Api.Token.AllocationInstructionV2"],
        ),
        (
            "splice-api-token-allocation-v1",
            &["Splice.Api.Token.AllocationV1"],
        ),
        (
            "splice-api-token-allocation-v2",
            &["Splice.Api.Token.AllocationV2"],
        ),
        (
            "splice-api-token-holding-v1",
            &["Splice.Api.Token.HoldingV1"],
        ),
        (
            "splice-api-token-holding-v2",
            &["Splice.Api.Token.HoldingV2"],
        ),
        (
            "splice-api-token-metadata-v1",
            &["Splice.Api.Token.MetadataV1"],
        ),
        (
            "splice-api-token-transfer-events-v2",
            &["Splice.Api.Token.TransferEventsV2"],
        ),
        (
            "splice-api-token-transfer-instruction-v1",
            &["Splice.Api.Token.TransferInstructionV1"],
        ),
        (
            "splice-api-token-transfer-instruction-v2",
            &["Splice.Api.Token.TransferInstructionV2"],
        ),
        (
            "splice-wallet",
            &[
                "Splice.Wallet.BuyTrafficRequest",
                "Splice.Wallet.Install",
                "Splice.Wallet.MintingDelegation",
                "Splice.Wallet.TopUpState",
                "Splice.Wallet.TransferOffer",
                "Splice.Wallet.TransferPreapproval",
                "Splice.Wallet.VettingDependencies",
            ],
        ),
        (
            "utility-credential-v0",
            &["Utility.Credential.V0.Credential"],
        ),
        (
            "utility-registry-app-v0",
            &[
                "Utility.Registry.App.V0.Configuration.Operator",
                "Utility.Registry.App.V0.Configuration.Provider",
                "Utility.Registry.App.V0.Configuration.Registrar",
                "Utility.Registry.App.V0.Model.Burn",
                "Utility.Registry.App.V0.Model.Mint",
                "Utility.Registry.App.V0.Model.Transfer",
                "Utility.Registry.App.V0.Model.TransferPreapproval",
                "Utility.Registry.App.V0.Service.AllocationFactory",
                "Utility.Registry.App.V0.Service.Enforcement",
                "Utility.Registry.App.V0.Service.Holder",
                "Utility.Registry.App.V0.Service.Provider",
                "Utility.Registry.App.V0.Service.Registrar",
            ],
        ),
        (
            "utility-registry-holding-v0",
            &[
                "Utility.Registry.Holding.V0.ForceTransfer",
                "Utility.Registry.Holding.V0.Holding",
                "Utility.Registry.Holding.V0.TokenApiUtils",
                "Utility.Registry.Holding.V0.TokenApiUtilsV2",
                "Utility.Registry.Holding.V0.Types",
                "Utility.Registry.Holding.V0.Util",
                "Utility.Registry.Holding.V0.V2TxHistory",
            ],
        ),
        (
            "utility-registry-v0",
            &[
                "Utility.Registry.V0.Configuration.AppReward",
                "Utility.Registry.V0.Configuration.Instrument",
                "Utility.Registry.V0.Holding.Allocation",
                "Utility.Registry.V0.Holding.AllocationV2",
                "Utility.Registry.V0.Holding.Burn",
                "Utility.Registry.V0.Holding.ForceTransfer",
                "Utility.Registry.V0.Holding.Lock",
                "Utility.Registry.V0.Holding.Mint",
                "Utility.Registry.V0.Holding.TokenApiUtils",
                "Utility.Registry.V0.Holding.TokenApiUtilsV2",
                "Utility.Registry.V0.Holding.Transfer",
                "Utility.Registry.V0.Holding.Unlock",
                "Utility.Registry.V0.Rule.BlockList",
                "Utility.Registry.V0.Rule.Transfer",
                "Utility.Registry.V0.Types",
                "Utility.Registry.V0.Util",
            ],
        ),
        (
            "utility-settlement-app-v1",
            &[
                "Utility.Settlement.App.V1.ApiUtils",
                "Utility.Settlement.App.V1.Model.Configuration.Operator",
                "Utility.Settlement.App.V1.Model.Dvp",
                "Utility.Settlement.App.V1.Service.User",
                "Utility.Settlement.App.V1.Types",
            ],
        ),
    ];

    #[test]
    fn every_module_of_the_tables_dars_belongs_to_its_package_name() {
        let names: BTreeSet<&str> = release_table().iter().map(|p| p.name).collect();
        let listed: BTreeSet<&str> = DAR_MODULES.iter().map(|(name, _)| *name).collect();
        assert_eq!(names, listed);
        for (name, modules) in DAR_MODULES {
            for module in *modules {
                assert_eq!(module_package(module), Some(*name), "{module}");
            }
        }
        // The other packages of the same DAR folders take none of these families
        for module in [
            "Splice.Ans",
            "Splice.DsoRules",
            "Splice.DSO.AmuletPrice",
            "Splice.Util.FeaturedApp.BatchedMarkersProxy",
            "Splice.Wallet.Payment",
            "Splice.Wallet.Subscriptions",
            "Splice.ValidatorOnboarding",
            "Splice.Api.FeaturedAppRightV2",
            "Utility.Credential.App.V0.Model.Billing",
            "Utility.Commercials.V0.Model.Offer",
        ] {
            assert_eq!(module_package(module), None, "{module}");
        }
    }

    #[test]
    fn every_template_the_inspectors_name_belongs_to_a_package_of_the_table() {
        let mut modules: Vec<(&str, &str)> = crate::inspector::named_modules()
            .into_iter()
            .map(|m| ("inspector", m))
            .collect();
        modules.extend(
            crate::facts::model_modules()
                .into_iter()
                .map(|m| ("facts", m)),
        );
        for template in [crate::facts::VENUE_TEMPLATE, crate::facts::SERVICE_TEMPLATE] {
            let (module, _) = template.split_once(':').unwrap();
            modules.push(("facts", module));
        }
        use crate::usdcx::*;
        for (module, _) in [
            T_AGREEMENT_REQUEST,
            T_AGREEMENT,
            T_DEPOSIT_ATTESTATION,
            T_WITHDRAW_ATTESTATION,
            T_ACCEPTED_WITHDRAW,
            T_REVOKED_WITHDRAW,
            T_HOLDING,
            T_ALLOCATION_FACTORY,
            T_INSTRUMENT_CONFIGURATION,
        ] {
            modules.push(("usdcx", module));
        }
        assert!(modules.len() > 60, "{}", modules.len());
        for (source, module) in modules {
            let name = module_package(module)
                .unwrap_or_else(|| panic!("{source}: {module} belongs to no package"));
            assert!(known_name(name), "{source}: {module} belongs to {name}");
        }
    }

    #[test]
    fn every_name_an_operation_uses_is_known() {
        for exp in crate::tests::every_expectation() {
            let names = structure::shape(&exp).packages;
            assert!(!names.is_empty(), "{exp:?}");
            for name in names {
                assert!(known_name(name), "{}: {name}", exp.name());
            }
        }
    }

    #[test]
    fn the_usdcx_bridge_pins_are_the_tables_utility_bridge_v0_entries() {
        let bridge: Vec<&str> = bridge_packages().iter().map(|p| p.id).collect();
        assert_eq!(bridge, crate::usdcx::BRIDGE_PACKAGE_IDS);
        for p in bridge_packages() {
            assert_eq!(p.name, BRIDGE_PACKAGE_NAME);
            assert!(!p.revoked);
        }
        // No DAR of it is on hand, so packages.toml does not list it
        assert!(
            !release_table()
                .iter()
                .any(|p| p.name == BRIDGE_PACKAGE_NAME)
        );
        assert!(known_name(BRIDGE_PACKAGE_NAME));
        assert_eq!(
            module_package(crate::usdcx::T_AGREEMENT.0),
            Some(BRIDGE_PACKAGE_NAME)
        );
        // A bridge pin is a known template id of a USDCx operation, under its own name only
        let policy = PackagePolicy::default();
        let table = policy.table();
        for id in crate::usdcx::BRIDGE_PACKAGE_IDS {
            let known = table.lookup(id).unwrap();
            assert_eq!((known.name, known.revoked), (BRIDGE_PACKAGE_NAME, false));
        }
    }

    // ---- the pass over honest transactions ----

    #[test]
    fn every_captured_fixture_passes_with_no_finding() {
        let all = fixtures();
        assert_eq!(all.len(), 32);
        for (name, p, exp) in &all {
            let report = check(p, exp, &devnet(), &PackagePolicy::default());
            assert!(report.checked, "{name}");
            assert_eq!(report.findings, vec![], "{name}: {report}");
            assert_eq!(report.to_string(), "0");
        }
    }

    #[test]
    fn the_verification_carries_the_report_and_signs_as_before() {
        let (p, exp) = transfer_cc();
        let r = verified(&p, &exp, PackagePolicy::default());
        assert!(r.accepted, "{:?}", r.rejection_reason);
        assert!(r.packages.checked && r.packages.findings.is_empty());
        // A structural refusal leaves the pass unrun
        let mut elsewhere = p.clone();
        elsewhere.metadata.as_mut().unwrap().synchronizer_id = "global-domain::1220ff".into();
        let r = verified(&elsewhere, &exp, PackagePolicy::default());
        assert_eq!(r.refusal, Some(RefusalKind::Structure));
        assert_eq!(r.packages, PackageReport::default());
        assert_eq!(r.packages.to_string(), "unchecked");
    }

    // ---- each rule: warns and signs; refuses as Structure when it refuses ----

    /// The captured transfer with one change, the finding it gives, and whether the change is on
    /// an input.
    fn each_rules_case() -> Vec<(&'static str, PreparedTransaction, (Rule, FindingKind))> {
        let (base, _) = transfer_cc();
        let mut cases = Vec::new();
        // R1: a known id under another package_name
        let mut p = base.clone();
        *package_name_mut(&mut p, "12") = "splice-wallet".into();
        cases.push(("renamed", p, (Rule::NodeKnown, FindingKind::NameMismatch)));
        // R1: a known interface id under another module
        let mut p = base.clone();
        if let NodeType::Exercise(e) = node_mut(&mut p, "0") {
            e.interface_id.as_mut().unwrap().package_id = HOLDING_API_1_0_0.into();
        }
        cases.push(("interface", p, (Rule::NodeKnown, FindingKind::NameMismatch)));
        // R1: a fetch of a package a CC transfer does not use
        let mut p = base.clone();
        *template_mut(&mut p, "7") = Identifier {
            package_id: SETTLEMENT_1_2_0.into(),
            module_name: "Utility.Settlement.App.V1.Model.Dvp".into(),
            entity_name: "Dvp".into(),
        };
        *package_name_mut(&mut p, "7") = "utility-settlement-app-v1".into();
        cases.push((
            "unused",
            p,
            (Rule::NodeKnown, FindingKind::UnexpectedPackage),
        ));
        // R2: an unknown splice-amulet version of a create the DSO signs
        let mut p = base.clone();
        template_mut(&mut p, "10").package_id = UNKNOWN.into();
        cases.push(("anchored", p, (Rule::DsoAnchor, FindingKind::Anchored)));
        // R3: an unknown input version of splice-amulet, and an input of another name
        let mut p = base.clone();
        input_mut(&mut p, "Splice.Amulet:Amulet")
            .template_id
            .as_mut()
            .unwrap()
            .package_id = UNKNOWN.into();
        cases.push(("input", p, (Rule::Inputs, FindingKind::InputUnknown)));
        let mut p = base.clone();
        let right = input_mut(&mut p, "Splice.Amulet:FeaturedAppRight");
        right.template_id.as_mut().unwrap().package_id = UNKNOWN.into();
        right.package_name = "some-other-package".into();
        cases.push(("foreign", p, (Rule::Inputs, FindingKind::InputForeign)));
        let mut p = base.clone();
        input_mut(
            &mut p,
            "Splice.ExternalPartyConfigState:ExternalPartyConfigState",
        )
        .package_name = "splice-wallet".into();
        cases.push((
            "input renamed",
            p,
            (Rule::Inputs, FindingKind::NameMismatch),
        ));
        // R5: an unknown id the DSO does not sign, and an unknown interface id
        let mut p = base.clone();
        template_mut(&mut p, "12").package_id = UNKNOWN.into();
        signatories_mut(&mut p, "12").retain(|s| s != DEVNET_DSO);
        cases.push(("unknown", p, (Rule::Unknown, FindingKind::Unknown)));
        let mut p = base.clone();
        if let NodeType::Exercise(e) = node_mut(&mut p, "13") {
            e.interface_id.as_mut().unwrap().package_id = UNKNOWN.into();
        }
        cases.push((
            "unknown interface",
            p,
            (Rule::Unknown, FindingKind::UnknownInterface),
        ));
        cases
    }

    #[test]
    fn each_rule_warns_and_the_transaction_is_signed() {
        let (_, exp) = transfer_cc();
        for (case, p, expected) in each_rules_case() {
            let r = verified(&p, &exp, PackagePolicy::default());
            assert!(r.accepted, "{case}: {:?}", r.rejection_reason);
            assert_eq!(kinds(&r.packages), vec![expected], "{case}: {}", r.packages);
            assert_eq!(
                r.packages.needs_warning(),
                expected.1 != FindingKind::Anchored,
                "{case}"
            );
            // The same report as the pass alone
            assert_eq!(
                r.packages,
                check(&p, &exp, &devnet(), &PackagePolicy::default()),
                "{case}"
            );
        }
    }

    #[test]
    fn each_rule_refuses_as_structure_when_it_refuses_and_only_then() {
        let (_, exp) = transfer_cc();
        for (case, p, (rule, kind)) in each_rules_case() {
            for refusing in RULES {
                let policy = PackagePolicy::with_modes(
                    TrustedPackages::default(),
                    only_refusing(refusing),
                    &[],
                );
                let r = verified(&p, &exp, policy);
                if refusing == rule {
                    assert!(!r.accepted, "{case} under {refusing:?}");
                    assert_eq!(r.refusal, Some(RefusalKind::Structure), "{case}");
                    assert_eq!(r.computed_hash, [0u8; 32], "{case}");
                    let reason = r.rejection_reason.unwrap();
                    assert!(
                        reason.starts_with(&format!("package pinning: {}", rule.code()))
                            && reason.contains(kind.as_str()),
                        "{case}: {reason}"
                    );
                    assert!(!RefusalKind::Structure.forceable(&exp));
                    assert_eq!(kinds(&r.packages), vec![(rule, kind)], "{case}");
                } else {
                    assert!(
                        r.accepted,
                        "{case} under {refusing:?}: {:?}",
                        r.rejection_reason
                    );
                }
            }
            // Every mode and the forced verification refuse it
            let policy =
                PackagePolicy::with_modes(TrustedPackages::default(), all(RuleMode::Refuse), &[]);
            for strict_all in [false, true] {
                for setting in [
                    VerifySetting::Default,
                    VerifySetting::Observe,
                    VerifySetting::Enforce,
                ] {
                    let mode = VerifyMode {
                        strict_all,
                        setting,
                        synchronizer: devnet(),
                        packages: policy.clone(),
                    };
                    for mode in [mode.clone(), mode.forced()] {
                        assert_eq!(mode.packages, policy, "forced keeps the policy");
                        let bytes = encode(&p);
                        let hash = crate::hasher::try_compute_hash(&bytes, "V2").unwrap();
                        let r = crate::verify_and_hash_with(
                            &bytes,
                            &BASE64.encode(hash),
                            "V2",
                            &exp,
                            mode,
                            false,
                        )
                        .unwrap();
                        assert_eq!(
                            (r.accepted, r.refusal),
                            (false, Some(RefusalKind::Structure))
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn the_shipped_modes_all_warn() {
        assert_eq!(RULE_MODES, all(RuleMode::Warn));
        assert_eq!(PackagePolicy::default().modes(), RULE_MODES);
        let (_, exp) = transfer_cc();
        for (case, p, _) in each_rules_case() {
            let report = check(&p, &exp, &devnet(), &PackagePolicy::default());
            assert_eq!(PackagePolicy::default().refusal(&report), None, "{case}");
        }
    }

    // ---- look-alikes ----

    #[test]
    fn a_look_alike_of_an_official_package_is_unknown() {
        let (base, exp) = transfer_cc();
        // splice-amulet 0.1.20 by name and version, another id, on a coin the DSO does not sign
        let mut p = base.clone();
        template_mut(&mut p, "12").package_id = LOOKALIKE_AMULET.into();
        signatories_mut(&mut p, "12").retain(|s| s != DEVNET_DSO);
        let report = check(&p, &exp, &devnet(), &PackagePolicy::default());
        assert_eq!(kinds(&report), vec![(Rule::Unknown, FindingKind::Unknown)]);
        assert_eq!(
            report.findings[0].to_string(),
            format!("R5 node 12 unknown Splice.Amulet:Amulet {LOOKALIKE_AMULET} splice-amulet")
        );
        // On a coin the DSO signs, the DSO's confirmers decide: it commits only where they vet it
        let mut p = base.clone();
        template_mut(&mut p, "12").package_id = LOOKALIKE_AMULET.into();
        let report = check(&p, &exp, &devnet(), &PackagePolicy::default());
        assert_eq!(
            kinds(&report),
            vec![(Rule::DsoAnchor, FindingKind::Anchored)]
        );
        // A splice-wallet proposal under a look-alike id, even signed by the DSO
        let preapproval = OperationExpectation::RequestPreapproval {
            party: AGENT.into(),
            operator: None,
            instrument_admin: None,
        };
        for signatories in [&[AGENT][..], &[AGENT, DEVNET_DSO]] {
            let mut proposal = create(
                ident(
                    UNKNOWN,
                    "Splice.Wallet.TransferPreapproval",
                    "TransferPreapprovalProposal",
                ),
                record(vec![]),
                signatories,
            );
            proposal.package_name = "splice-wallet".into();
            let p = tx_of(vec![create_node("0", proposal)]);
            let report = check(&p, &preapproval, &devnet(), &PackagePolicy::default());
            assert_eq!(kinds(&report), vec![(Rule::Unknown, FindingKind::Unknown)]);
        }
    }

    fn ident(package_id: &str, module: &str, entity: &str) -> Identifier {
        Identifier {
            package_id: package_id.into(),
            module_name: module.into(),
            entity_name: entity.into(),
        }
    }

    // ---- the DSO anchor ----

    /// A CC split of the agent: an AmuletRules_Transfer the DSO signs over a fetch of a coin the
    /// DSO signs, and a new coin; `root`, `read` and `coin` are their package ids.
    fn split(root: &str, read: &str, coin: &str) -> PreparedTransaction {
        let mut transfer = exercise(
            "AmuletRules_Transfer",
            &[AGENT],
            vec!["1".into(), "2".into()],
        );
        transfer.template_id = Some(ident(root, "Splice.AmuletRules", "AmuletRules"));
        transfer.package_name = SPLICE_AMULET.into();
        transfer.signatories = vec![DEVNET_DSO.into()];
        transfer.consuming = false;
        let mut fetched = fetch(ident(read, "Splice.Amulet", "Amulet"), "00a1", &[AGENT]);
        fetched.package_name = SPLICE_AMULET.into();
        fetched.signatories = vec![DEVNET_DSO.into(), AGENT.into()];
        let mut created = create(
            ident(coin, "Splice.Amulet", "Amulet"),
            record(vec![]),
            &[DEVNET_DSO, AGENT],
        );
        created.package_name = SPLICE_AMULET.into();
        tx_of(vec![
            exercise_node("0", transfer),
            fetch_node("1", fetched),
            create_node("2", created),
        ])
    }

    fn split_cc() -> OperationExpectation {
        OperationExpectation::SplitCc {
            party: AGENT.into(),
            output_amounts: vec!["1".into()],
            amulet_cids: vec![],
            dso_party: None,
        }
    }

    fn anchor_kinds(p: &PreparedTransaction, sync: &Synchronizer) -> Vec<(String, FindingKind)> {
        check(p, &split_cc(), sync, &PackagePolicy::default())
            .findings
            .into_iter()
            .map(|f| (f.at.to_string(), f.kind))
            .collect()
    }

    #[test]
    fn the_dso_anchor_takes_an_unknown_splice_amulet_version_the_dso_signs() {
        let known = AMULET_0_1_25;
        assert_eq!(anchor_kinds(&split(known, known, known), &devnet()), vec![]);
        // A create and an exercise the DSO signs
        let anchored = FindingKind::Anchored;
        assert_eq!(
            anchor_kinds(&split(known, known, UNKNOWN), &devnet()),
            vec![("node 2".into(), anchored)]
        );
        assert_eq!(
            anchor_kinds(&split(UNKNOWN, known, known), &devnet()),
            vec![("node 0".into(), anchored)]
        );
        // A fetch of a contract the DSO signs, below a known or an anchored exercise
        assert_eq!(
            anchor_kinds(&split(known, UNKNOWN, known), &devnet()),
            vec![("node 1".into(), anchored)]
        );
        assert_eq!(
            anchor_kinds(&split(UNKNOWN, UNKNOWN, known), &devnet()),
            vec![("node 0".into(), anchored), ("node 1".into(), anchored)]
        );
        // The anchored finding is information only
        let report = check(
            &split(UNKNOWN, UNKNOWN, UNKNOWN),
            &split_cc(),
            &devnet(),
            &PackagePolicy::default(),
        );
        assert_eq!(report.count(FindingKind::Anchored), 3);
        assert!(!report.needs_warning(), "{report}");
    }

    #[test]
    fn the_dso_anchor_needs_the_dsos_signature_and_a_trusted_parent() {
        let known = AMULET_0_1_25;
        // The DSO does not sign the coin
        let mut p = split(known, known, UNKNOWN);
        signatories_mut(&mut p, "2").retain(|s| s != DEVNET_DSO);
        assert_eq!(
            anchor_kinds(&p, &devnet()),
            vec![("node 2".into(), FindingKind::Unknown)]
        );
        // Below an exercise that is neither known nor anchored, a fetch is not anchored
        let mut p = split(UNKNOWN, UNKNOWN, known);
        signatories_mut(&mut p, "0").clear();
        assert_eq!(
            anchor_kinds(&p, &devnet()),
            vec![
                ("node 0".into(), FindingKind::Unknown),
                ("node 1".into(), FindingKind::Unknown)
            ]
        );
        // Below an exercise under another name, neither
        let mut p = split(WALLET_0_1_26, UNKNOWN, known);
        *package_name_mut(&mut p, "0") = "splice-wallet".into();
        let found = anchor_kinds(&p, &devnet());
        assert_eq!(
            found.get(1),
            Some(&("node 1".into(), FindingKind::Unknown)),
            "{found:?}"
        );
        // Another network's DSO is not this one's
        let mainnet = Synchronizer::expected(crate::synchronizer::MAINNET_SYNCHRONIZER);
        assert_eq!(
            anchor_kinds(&split(known, known, UNKNOWN), &mainnet),
            vec![("node 2".into(), FindingKind::Unknown)]
        );
    }

    #[test]
    fn nothing_is_anchored_without_a_known_network() {
        let p = split(AMULET_0_1_25, AMULET_0_1_25, UNKNOWN);
        for unknown in [
            Synchronizer::Unknown,
            Synchronizer::CheckedByAgent,
            Synchronizer::NotConfigured("the agent's network is not set".into()),
        ] {
            assert_eq!(unknown.dso(), None);
            assert_eq!(
                anchor_kinds(&p, &unknown),
                vec![("node 2".into(), FindingKind::Unknown)],
                "{unknown:?}"
            );
        }
    }

    #[test]
    fn the_dso_anchor_never_takes_an_interface_another_package_or_another_operation() {
        let known = AMULET_0_1_25;
        // An interface the DSO's contract is exercised through
        let mut p = split(known, known, known);
        if let NodeType::Exercise(e) = node_mut(&mut p, "0") {
            e.interface_id = Some(ident(
                UNKNOWN,
                "Splice.Api.Token.TransferInstructionV1",
                "TransferFactory",
            ));
        }
        assert_eq!(
            anchor_kinds(&p, &devnet()),
            vec![("node 0".into(), FindingKind::UnknownInterface)]
        );
        // Another package name, though the DSO signs
        let mut p = split(known, known, UNKNOWN);
        *package_name_mut(&mut p, "2") = "splice-wallet".into();
        assert_eq!(
            anchor_kinds(&p, &devnet()),
            vec![("node 2".into(), FindingKind::Unknown)]
        );
        // An operation that uses no splice-amulet
        let service = OperationExpectation::RequestUserService {
            party: AGENT.into(),
        };
        let mut request = create(
            ident(UNKNOWN, "Splice.Amulet", "Amulet"),
            record(vec![]),
            &[DEVNET_DSO],
        );
        request.package_name = SPLICE_AMULET.into();
        let p = tx_of(vec![create_node("0", request)]);
        let report = check(&p, &service, &devnet(), &PackagePolicy::default());
        assert_eq!(kinds(&report), vec![(Rule::Unknown, FindingKind::Unknown)]);
    }

    // ---- revoked entries ----

    #[test]
    fn a_revoked_id_is_reported_even_where_the_anchor_applies() {
        let revoked: &'static [&'static str] = &[AMULET_0_1_25, AMULET_0_1_9];
        let warn = PackagePolicy::with_modes(TrustedPackages::default(), RULE_MODES, revoked);
        // Nodes the DSO signs, and inputs
        let (base, exp) = transfer_cc();
        let report = check(&base, &exp, &devnet(), &warn);
        let nodes = report
            .findings
            .iter()
            .filter(|f| matches!(f.at, Location::Node(_)))
            .count();
        assert!(nodes >= 15, "{report}");
        assert!(
            report
                .findings
                .iter()
                .all(|f| (f.rule, f.kind) == (Rule::Revoked, FindingKind::Revoked))
        );
        let inputs: BTreeSet<String> = report
            .findings
            .iter()
            .filter(|f| f.at == Location::Input)
            .map(|f| f.package_id.clone())
            .collect();
        assert_eq!(
            inputs,
            BTreeSet::from([AMULET_0_1_25.to_string(), AMULET_0_1_9.to_string()])
        );
        // Warned and signed, refused when R4 refuses
        assert!(verified(&base, &exp, warn).accepted);
        let refusing = PackagePolicy::with_modes(
            TrustedPackages::default(),
            only_refusing(Rule::Revoked),
            revoked,
        );
        let r = verified(&base, &exp, refusing);
        assert_eq!(
            (r.accepted, r.refusal),
            (false, Some(RefusalKind::Structure))
        );
        // The anchor takes no revoked id: a split with it on a create the DSO signs
        let revoked_coin =
            PackagePolicy::with_modes(TrustedPackages::default(), RULE_MODES, revoked);
        let p = split(AMULET_0_1_25, AMULET_0_1_25, AMULET_0_1_25);
        let report = check(&p, &split_cc(), &devnet(), &revoked_coin);
        assert_eq!(report.count(FindingKind::Revoked), 3);
        assert_eq!(report.count(FindingKind::Anchored), 0);
    }

    #[test]
    fn a_trusted_package_cannot_restore_a_revoked_id() {
        let revoked = Package {
            revoked: true,
            ..release_table()[0]
        };
        let entry = TrustedPackage {
            id: revoked.id.into(),
            name: revoked.name.into(),
            version: revoked.version.into(),
        };
        let refused = check_trusted(&[entry], &[revoked]).unwrap_err();
        assert!(refused.contains("revokes"), "{refused}");
    }

    // ---- trusted packages ----

    fn trusted(id: &str, name: &str, version: &str) -> TrustedPackage {
        TrustedPackage {
            id: id.into(),
            name: name.into(),
            version: version.into(),
        }
    }

    #[test]
    fn trusted_packages_add_ids_under_names_the_table_knows() {
        let entry = trusted(UNKNOWN, "utility-registry-app-v0", "0.11.0");
        let packages = TrustedPackages::new(vec![entry.clone()]).unwrap();
        assert_eq!(packages.entries(), &[entry]);
        assert_eq!(
            packages.describe(),
            format!("1: utility-registry-app-v0 0.11.0 {UNKNOWN}")
        );
        assert_eq!(TrustedPackages::default().describe(), "none");
        // An exact copy of a release entry is accepted, so a release that adds an id never
        // breaks an agent that trusted it before
        let copy = trusted(REGISTRY_APP_0_10_0, "utility-registry-app-v0", "0.10.0");
        assert!(TrustedPackages::new(vec![copy]).is_ok());
        let bridge = bridge_packages()[0];
        assert!(
            TrustedPackages::new(vec![trusted(bridge.id, bridge.name, bridge.version)]).is_ok()
        );
        // The trusted id is known to the pass
        let (mut p, exp) = transfer_cc();
        template_mut(&mut p, "12").package_id = UNKNOWN.into();
        signatories_mut(&mut p, "12").retain(|s| s != DEVNET_DSO);
        let amulet = TrustedPackages::new(vec![trusted(UNKNOWN, SPLICE_AMULET, "0.1.27")]).unwrap();
        let report = check(&p, &exp, &devnet(), &PackagePolicy::new(amulet.clone()));
        assert_eq!(report.findings, vec![]);
        // ... under the name it was trusted with only
        *package_name_mut(&mut p, "12") = "splice-wallet".into();
        let report = check(&p, &exp, &devnet(), &PackagePolicy::new(amulet));
        assert_eq!(
            kinds(&report),
            vec![(Rule::NodeKnown, FindingKind::NameMismatch)]
        );
        assert_eq!(
            report.findings[0].to_string(),
            format!(
                "R1 node 12 name-mismatch Splice.Amulet:Amulet {UNKNOWN} splice-wallet \
                 (table: splice-amulet 0.1.27)"
            )
        );
    }

    #[test]
    fn a_trusted_entry_may_not_rename_an_id_or_bring_an_unknown_name() {
        let refused = |entries: Vec<TrustedPackage>| TrustedPackages::new(entries).unwrap_err();
        let renamed = refused(vec![trusted(AMULET_0_1_25, "splice-wallet", "0.1.25")]);
        assert!(
            renamed.contains("is splice-amulet 0.1.25 in the release table")
                && renamed.contains("may not rename"),
            "{renamed}"
        );
        let other_version = refused(vec![trusted(AMULET_0_1_25, SPLICE_AMULET, "0.1.99")]);
        assert!(other_version.contains("may not rename"), "{other_version}");
        let bridge = bridge_packages()[1];
        assert!(
            refused(vec![trusted(bridge.id, SPLICE_AMULET, "0.1.6")]).contains("may not rename")
        );
        let unknown_name = refused(vec![trusted(UNKNOWN, "unlisted-package", "0.1.1")]);
        assert!(
            unknown_name.contains("not a package name the release table knows"),
            "{unknown_name}"
        );
        for (entry, expected) in [
            (trusted("ABAB", SPLICE_AMULET, "0.1.27"), "not a package id"),
            (
                trusted(&UNKNOWN.to_uppercase(), SPLICE_AMULET, "0.1.27"),
                "not a package id",
            ),
            (
                trusted(UNKNOWN, SPLICE_AMULET, ""),
                "not numbers separated by dots",
            ),
            (
                trusted(UNKNOWN, SPLICE_AMULET, "1.x"),
                "not numbers separated by dots",
            ),
            (
                trusted(UNKNOWN, SPLICE_AMULET, "1..2"),
                "not numbers separated by dots",
            ),
        ] {
            let text = refused(vec![entry]);
            assert!(
                text.starts_with("packages[0]: ") && text.contains(expected),
                "{text}"
            );
        }
        let twice = refused(vec![
            trusted(UNKNOWN, SPLICE_AMULET, "0.1.27"),
            trusted(UNKNOWN, SPLICE_AMULET, "0.1.27"),
        ]);
        assert!(
            twice.starts_with("packages[1]: ") && twice.contains("listed twice"),
            "{twice}"
        );
        let id = |i: usize| format!("{i:064x}");
        let most: Vec<_> = (0..MAX_TRUSTED_PACKAGES)
            .map(|i| trusted(&id(i), SPLICE_AMULET, "9.9.9"))
            .collect();
        assert!(TrustedPackages::new(most).is_ok());
        let many: Vec<_> = (0..=MAX_TRUSTED_PACKAGES)
            .map(|i| trusted(&id(i), SPLICE_AMULET, "9.9.9"))
            .collect();
        assert!(refused(many).contains("at most 256"));
    }

    // ---- the report's text ----

    #[test]
    fn the_report_shows_at_most_16_findings_then_a_count() {
        let finding = |i: usize| PackageFinding {
            rule: Rule::Unknown,
            at: Location::Node(i.to_string()),
            kind: FindingKind::Unknown,
            template: "Splice.Amulet:Amulet".into(),
            package_id: UNKNOWN.into(),
            package_name: Some(SPLICE_AMULET.into()),
            known_as: None,
        };
        let report = PackageReport {
            checked: true,
            findings: (0..20).map(finding).collect(),
        };
        let text = report.to_string();
        assert!(text.starts_with(&format!("20 [{}; ", finding(0))), "{text}");
        assert!(
            text.ends_with(&format!("{}; +4 more]", finding(15))),
            "{text}"
        );
        assert!(!text.contains(&finding(16).to_string()), "{text}");
        let one = PackageReport {
            checked: true,
            findings: vec![PackageFinding {
                rule: Rule::Inputs,
                at: Location::Input,
                kind: FindingKind::InputUnknown,
                ..finding(0)
            }],
        };
        assert_eq!(
            one.to_string(),
            format!("1 [R3 input input-unknown Splice.Amulet:Amulet {UNKNOWN} splice-amulet]")
        );
        let interface = PackageFinding {
            rule: Rule::NodeKnown,
            kind: FindingKind::UnexpectedPackage,
            template: "Splice.Api.Token.HoldingV1:Holding".into(),
            package_id: HOLDING_API_1_0_0.into(),
            package_name: None,
            known_as: Some(("splice-api-token-holding-v1".into(), "1.0.0".into())),
            ..finding(3)
        };
        assert_eq!(
            interface.to_string(),
            format!(
                "R1 node 3 unexpected-package Splice.Api.Token.HoldingV1:Holding \
                 {HOLDING_API_1_0_0} splice-api-token-holding-v1 1.0.0"
            )
        );
        assert_eq!(PackageReport::default().to_string(), "unchecked");
    }

    #[test]
    fn a_findings_text_hides_control_characters_and_cuts_long_names() {
        let finding = PackageFinding {
            rule: Rule::Unknown,
            at: Location::Node("4\n".into()),
            kind: FindingKind::Unknown,
            template: "Splice.Amulet\u{202E}:Amulet\r\n2026 fake line".into(),
            package_id: "x".repeat(400),
            package_name: Some("splice-amulet\u{1b}[31m".into()),
            known_as: None,
        };
        let text = finding.to_string();
        assert!(
            !text.chars().any(|c| c.is_control() || c == '\u{202E}'),
            "{text:?}"
        );
        assert!(text.starts_with("R5 node 4? unknown Splice.Amulet?:Amulet??2026 fake line "));
        assert!(
            text.contains(&format!(" {}... ", "x".repeat(MAX_TEXT_CHARS))),
            "{text}"
        );
        assert!(text.ends_with(" splice-amulet?[31m"), "{text}");
    }

    #[test]
    fn input_findings_are_listed_once_each() {
        let mut coin = create(
            ident(UNKNOWN, "Splice.Amulet", "Amulet"),
            record(vec![]),
            &[DEVNET_DSO, AGENT],
        );
        coin.package_name = SPLICE_AMULET.into();
        let p = split(AMULET_0_1_25, AMULET_0_1_25, AMULET_0_1_25);
        let p = with_input_contract(with_input_contract(p, coin.clone()), coin);
        let report = check(&p, &split_cc(), &devnet(), &PackagePolicy::default());
        assert_eq!(
            kinds(&report),
            vec![(Rule::Inputs, FindingKind::InputUnknown)]
        );
    }
}
