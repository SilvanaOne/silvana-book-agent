//! The party record a signer enforces and the ceremony documents its tools exchange.

use std::collections::BTreeMap;

use agent_control::{InstrumentId, MarketId, Network, PartyId};
use anyhow::{Context as _, Result, anyhow, bail, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use message_signing::agent_session::{
    CompositeSessionCert, OperationalKeyCert, RootRotationLink, SessionScopes, SignedRootRotationLink,
    encode_root_link_signatures,
};
use message_signing::{PartyKeySpec, PartyPublicKey};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::owner_keys::OwnerKeys;

/// Schema of a party record.
pub const PARTY_RECORD_SCHEMA: &str = "silvana.signing-policy.v1";
/// Schema of a ceremony request or response.
pub const CEREMONY_SCHEMA: &str = "silvana.ceremony.v1";

/// Where a party is in its life, which bounds what may be signed for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum PartyState {
    Provisioning,
    Active,
    RotatingOp,
    RotatingRoot,
    RotatingQuote,
    Retiring,
    Retired,
}

impl PartyState {
    pub const ALL: [Self; 7] = [
        Self::Provisioning,
        Self::Active,
        Self::RotatingOp,
        Self::RotatingRoot,
        Self::RotatingQuote,
        Self::Retiring,
        Self::Retired,
    ];

    /// The state `text` names, spelled as [`Self::as_str`] spells it.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|state| state.as_str() == text)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Provisioning => "PROVISIONING",
            Self::Active => "ACTIVE",
            Self::RotatingOp => "ROTATING_OP",
            Self::RotatingRoot => "ROTATING_ROOT",
            Self::RotatingQuote => "ROTATING_QUOTE",
            Self::Retiring => "RETIRING",
            Self::Retired => "RETIRED",
        }
    }

    /// States in which the party trades and keeps its sessions.
    pub fn is_operating(self) -> bool {
        matches!(
            self,
            Self::Active | Self::RotatingOp | Self::RotatingRoot | Self::RotatingQuote
        )
    }
}

/// A ceremony the record orders.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CeremonyKind {
    Onboarding,
    OpRotation,
    /// An op rotation the roots make alone: the old pair takes no part.
    OpRecovery,
    RootRotation,
    Genesis,
    HostingAdd,
    HostingRemove,
    HostingThreshold,
    /// The roots confirm the keys that may order payments; made offline.
    OwnerKeys,
}

impl CeremonyKind {
    /// Every kind, in the order the record documents them.
    pub const ALL: [Self; 9] = [
        Self::Onboarding,
        Self::OpRotation,
        Self::OpRecovery,
        Self::RootRotation,
        Self::Genesis,
        Self::HostingAdd,
        Self::HostingRemove,
        Self::HostingThreshold,
        Self::OwnerKeys,
    ];

    /// The kind `text` names, spelled as [`Self::as_str`] spells it.
    pub fn parse(text: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == text)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Onboarding => "onboarding",
            Self::OpRotation => "op_rotation",
            Self::OpRecovery => "op_recovery",
            Self::RootRotation => "root_rotation",
            Self::Genesis => "genesis",
            Self::HostingAdd => "hosting_add",
            Self::HostingRemove => "hosting_remove",
            Self::HostingThreshold => "hosting_threshold",
            Self::OwnerKeys => "owner_keys",
        }
    }

    /// The state a party must be in for this ceremony.
    pub fn required_state(self) -> PartyState {
        match self {
            Self::Onboarding => PartyState::Provisioning,
            Self::OpRotation | Self::OpRecovery => PartyState::RotatingOp,
            Self::RootRotation => PartyState::RotatingRoot,
            Self::Genesis
            | Self::HostingAdd
            | Self::HostingRemove
            | Self::HostingThreshold
            | Self::OwnerKeys => PartyState::Active,
        }
    }
}

/// Whether policy verdicts refuse or are only logged; invariants always refuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PolicyMode {
    Observe,
    Enforce,
}

/// An operational pair: the backend's reference to each key, empty for a lost pair, and its SPKI in hex.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpKeys {
    pub p384_ref: String,
    pub mldsa65_ref: String,
    pub p384_spki: String,
    pub mldsa65_spki: String,
}

impl OpKeys {
    /// The pair's public keys, P-384 first.
    pub fn public_keys(&self) -> Result<[PartyPublicKey; 2]> {
        Ok([
            spki(&self.p384_spki, PartyKeySpec::EcP384)?,
            spki(&self.mldsa65_spki, PartyKeySpec::MlDsa65)?,
        ])
    }
}

/// The quote key: the backend's reference and its SPKI in hex.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteKey {
    pub key_ref: String,
    pub spki: String,
}

/// The root pair's SPKIs in hex; its secrets are never online.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootKeys {
    pub p384_spki: String,
    pub mldsa65_spki: String,
}

impl RootKeys {
    /// The pair's public keys, P-384 first.
    pub fn public_keys(&self) -> Result<[PartyPublicKey; 2]> {
        Ok([
            spki(&self.p384_spki, PartyKeySpec::EcP384)?,
            spki(&self.mldsa65_spki, PartyKeySpec::MlDsa65)?,
        ])
    }
}

/// A key in use, the one replacing it, and the one it replaced.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct KeySlots<T> {
    pub current: T,
    pub pending: Option<T>,
    pub previous: Option<T>,
}

/// The operational-key certificate and the root signature over it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpCert {
    pub canonical_b64: String,
    pub root_signature_b64: String,
}

/// The statement of the keys that may order payments, and the root signature over it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SignedOwnerKeys {
    pub canonical_b64: String,
    pub root_signature_b64: String,
}

/// A root link decoded: the canonical bytes and the old and new roots' signatures.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootLinkBytes {
    pub canonical: Vec<u8>,
    pub old_root_signature: Vec<u8>,
    pub new_root_signature: Vec<u8>,
}

/// A root rotation link and the old and new roots' signatures.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RootLink {
    pub canonical_b64: String,
    pub old_root_signature_b64: String,
    pub new_root_signature_b64: String,
}

/// An instrument as the ledger names it.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Instrument {
    pub admin: String,
    pub id: String,
}

impl Instrument {
    /// The admin is a party and the id an instrument id.
    pub fn check(&self) -> Result<()> {
        PartyId::parse(&self.admin).map_err(|_| anyhow!("instrument {}: the admin is not a party id", self.id))?;
        InstrumentId::parse(&self.id).map_err(|_| anyhow!("instrument {} is not a well-formed id", self.id))?;
        Ok(())
    }
}

/// A market of the allowlist and the instrument pair it trades.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Market {
    pub market_id: String,
    /// The pair name the party's venue for this market carries.
    pub pair_name: String,
    pub base: Instrument,
    pub quote: Instrument,
}

/// Limits on quotes beyond the trading rules.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QuoteLimits {
    /// Longest validity a quote may carry, in seconds.
    pub max_validity_secs: u64,
    /// Most quotes in any minute.
    pub max_per_minute: u32,
}

/// Most session certificates a record may allow in an hour.
pub const MAX_SESSION_CERTS_PER_HOUR: u32 = 30;
/// Canton Coin's instrument id, which every record's `cc` names.
pub const CC_INSTRUMENT_ID: &str = "Amulet";
/// Bounds on the other limits, against a misplaced digit.
pub const MAX_QUOTE_VALIDITY_SECS: u64 = 3_600;
pub const MAX_QUOTES_PER_MINUTE: u32 = 6_000;
pub const MAX_COUNT_PER_DAY: u32 = 100_000;

/// Counts the evaluator does not cap.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CountCaps {
    pub issue_tickets_per_day: u32,
    pub split_holdings_per_day: u32,
    pub session_certs_per_hour: u32,
}

/// Platform parties pinned in the record, never taken from a request.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PlatformPins {
    #[serde(default)]
    pub fee: Option<String>,
    #[serde(default)]
    pub prepaid_traffic: Option<String>,
    #[serde(default)]
    pub traffic_fee: Option<String>,
}

impl PlatformPins {
    pub fn parties(&self) -> crate::content::PlatformParties {
        crate::content::PlatformParties {
            fee: self.fee.clone(),
            prepaid_traffic: self.prepaid_traffic.clone(),
            traffic_fee: self.traffic_fee.clone(),
        }
    }
}

/// A participant that hosts the party.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub participant_uid: String,
    /// `2` confirms, `3` observes.
    pub permission: i32,
    #[serde(default)]
    pub onboarding: bool,
}

/// How the party is hosted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Hosting {
    pub hosts: Vec<Host>,
    pub confirmation_threshold: u32,
}

impl Hosting {
    pub fn expected_hosts(&self) -> Vec<crate::topology::ExpectedHost> {
        self.hosts
            .iter()
            .map(|h| crate::topology::ExpectedHost {
                participant_uid: h.participant_uid.clone(),
                permission: h.permission,
                onboarding: h.onboarding,
            })
            .collect()
    }
}

/// A set of PCR values a caller's attestation must show, by PCR index.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PcrManifest {
    pub id: String,
    pub pcrs: BTreeMap<String, String>,
}

/// The length of one PCR value.
pub const PCR_LEN: usize = 48;

/// PCR values of one image: PCR4 and PCR12 always, PCR7 when the manifest sets it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PcrValues {
    pub pcr4: [u8; PCR_LEN],
    pub pcr12: [u8; PCR_LEN],
    pub pcr7: Option<[u8; PCR_LEN]>,
}

impl PcrManifest {
    /// The manifest's values; it may name only PCR4, PCR7 and PCR12.
    pub fn values(&self) -> Result<PcrValues> {
        ensure!(!self.id.is_empty(), "a PCR manifest has no id");
        for index in self.pcrs.keys() {
            ensure!(
                matches!(index.as_str(), "4" | "7" | "12"),
                "PCR manifest {} names PCR {index}",
                self.id
            );
        }
        let value = |index: &str| -> Result<Option<[u8; PCR_LEN]>> {
            self.pcrs
                .get(index)
                .map(|hex_value| {
                    hex::decode(hex_value)
                        .ok()
                        .and_then(|raw| <[u8; PCR_LEN]>::try_from(raw).ok())
                        .ok_or_else(|| anyhow!("PCR manifest {}: PCR {index} is not 48 hex bytes", self.id))
                })
                .transpose()
        };
        Ok(PcrValues {
            pcr4: value("4")?.ok_or_else(|| anyhow!("PCR manifest {} has no PCR 4", self.id))?,
            pcr12: value("12")?.ok_or_else(|| anyhow!("PCR manifest {} has no PCR 12", self.id))?,
            pcr7: value("7")?,
        })
    }
}

/// One party's record: its keys, state, rules and limits.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PartyRecord {
    pub schema: String,
    pub party_id: String,
    pub network: String,
    pub state: PartyState,
    #[serde(default)]
    pub ceremony_order: Option<CeremonyKind>,
    pub lp_id: String,
    /// The identity of the party's runtime; every other caller is refused.
    pub caller: String,
    #[serde(default)]
    pub caller_instances: Vec<String>,
    pub op_keys: KeySlots<OpKeys>,
    pub quote_key: KeySlots<QuoteKey>,
    pub root_keys: KeySlots<RootKeys>,
    /// None before the onboarding, and while the roots recover a party whose current pair is lost.
    #[serde(default)]
    pub op_cert: Option<OpCert>,
    #[serde(default)]
    pub root_links: Vec<RootLink>,
    pub dnd_serial: u32,
    pub ptp_serial: u32,
    /// The rules document, one line per entry, without line ends.
    pub rules: Vec<String>,
    /// SHA-256 of the rules document, in hex.
    pub rules_sha256: String,
    pub policy_mode: PolicyMode,
    pub paused: bool,
    pub quote_limits: QuoteLimits,
    pub count_caps: CountCaps,
    pub markets: Vec<Market>,
    /// The provider every venue of the party names.
    pub venue_provider: String,
    /// Canton Coin as the network's registry names it.
    pub cc: Instrument,
    pub platform: PlatformPins,
    /// The ledger service's Ed25519 key, in hex, which signs pay-fee schedules.
    pub ledger_service_key: String,
    pub hosting: Hosting,
    #[serde(default)]
    pub pcr_manifests: Vec<PcrManifest>,
    #[serde(default)]
    pub ceremony_response: Option<CeremonyResponse>,
    /// The keys that may order payments, confirmed by the current roots.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_keys: Option<SignedOwnerKeys>,
}

/// A public key from its SPKI in hex; it must be of `spec`.
pub fn spki(hex_spki: &str, spec: PartyKeySpec) -> Result<PartyPublicKey> {
    let raw = hex::decode(hex_spki).map_err(|_| anyhow!("SPKI is not hex"))?;
    let key = PartyPublicKey::from_bytes(&raw).map_err(|e| anyhow!("invalid SPKI: {e}"))?;
    ensure!(key.key_spec() == spec, "SPKI of another key type");
    Ok(key)
}

/// The roots own the party's namespace: at serial 1 they founded it, above it one link per serial,
/// signed by the roots on both of its sides, leads from the founding roots to them.
pub fn verify_root_links(
    network: &str,
    party_id: &str,
    dnd_serial: u32,
    current: &RootKeys,
    links: &[RootLinkBytes],
) -> Result<()> {
    let (_, namespace) = party_id
        .split_once("::")
        .ok_or_else(|| anyhow!("the party id names no namespace"))?;
    let mut roots = current.public_keys().context("the root keys")?;
    let mut serial = dnd_serial;
    for link in links.iter().rev() {
        let parsed = RootRotationLink::parse_canonical(&link.canonical)?;
        ensure!(
            parsed.network == network && parsed.party_id == party_id,
            "a root link names another party or network"
        );
        let new = [parsed.new_root_p384_public_key, parsed.new_root_mldsa65_public_key];
        ensure!(parsed.to_dnd_serial == serial && new == roots, "the root links do not lead to the current roots");
        let old = [parsed.old_root_p384_public_key, parsed.old_root_mldsa65_public_key];
        for ([p384, mldsa65], signature) in [(&old, &link.old_root_signature), (&new, &link.new_root_signature)] {
            message_signing::verify_composite_p384_mldsa65_canonical(p384, mldsa65, &link.canonical, signature)
                .context("a root link lacks a signature of its roots")?;
        }
        roots = old;
        serial = parsed.from_dnd_serial;
    }
    ensure!(serial == 1, "no root link leads to namespace serial {serial}");
    let [p384, mldsa65] = &roots;
    let owned = message_signing::compute_decentralized_namespace(&[
        &p384.canton_fingerprint(),
        &mldsa65.canton_fingerprint(),
    ])?;
    ensure!(owned == namespace, "the roots do not own the party's namespace");
    Ok(())
}

/// Each root link's canonical bytes and the old and new roots' signatures.
pub(crate) fn root_link_bytes(links: &[RootLink]) -> Result<Vec<RootLinkBytes>> {
    links
        .iter()
        .map(|link| {
            Ok(RootLinkBytes {
                canonical: b64("canonical_b64", &link.canonical_b64)?,
                old_root_signature: b64("old_root_signature_b64", &link.old_root_signature_b64)?,
                new_root_signature: b64("new_root_signature_b64", &link.new_root_signature_b64)?,
            })
        })
        .collect()
}

fn b64(field: &str, value: &str) -> Result<Vec<u8>> {
    STANDARD
        .decode(value)
        .map_err(|_| anyhow!("{field} is not base64"))
}

impl PartyRecord {
    /// Parses a record and checks it is coherent.
    pub fn from_json(json: &str) -> Result<Self> {
        let record: Self =
            serde_json::from_str(json).map_err(|e| anyhow!("invalid party record: {e}"))?;
        record.check()?;
        Ok(record)
    }

    /// The record's own consistency: schema, ids, keys, serials and the rules digest.
    pub fn check(&self) -> Result<()> {
        ensure!(self.schema == PARTY_RECORD_SCHEMA, "unknown record schema");
        PartyId::parse(&self.party_id).map_err(|_| anyhow!("record party_id is not a party id"))?;
        Network::parse(&self.network).map_err(|_| anyhow!("record network is unknown"))?;
        ensure!(!self.caller.is_empty(), "record names no caller");
        ensure!(self.caller == format!("{}-signer", self.lp_id), "the record's caller is not its LP's signer");
        let mut uids = std::collections::HashSet::new();
        ensure!(
            self.hosting.hosts.iter().all(|h| uids.insert(h.participant_uid.as_str())),
            "the record names a host twice"
        );
        for slot in [Some(&self.op_keys.current), self.op_keys.pending.as_ref(), self.op_keys.previous.as_ref()]
            .into_iter()
            .flatten()
        {
            slot.public_keys()?;
        }
        for slot in [Some(&self.root_keys.current), self.root_keys.pending.as_ref(), self.root_keys.previous.as_ref()]
            .into_iter()
            .flatten()
        {
            slot.public_keys()?;
        }
        for slot in [Some(&self.quote_key.current), self.quote_key.pending.as_ref(), self.quote_key.previous.as_ref()]
            .into_iter()
            .flatten()
        {
            atomic_quote::point_from_spki(&slot.spki).map_err(|_| anyhow!("invalid quote SPKI"))?;
        }
        self.check_pending_keys_differ()?;
        self.check_key_refs()?;
        ensure!(
            self.root_links.len() <= message_signing::agent_session::MAX_ROOT_ROTATION_LINKS,
            "more than {} root links",
            message_signing::agent_session::MAX_ROOT_ROTATION_LINKS
        );
        let digest = hex::encode(Sha256::digest(self.rules_bytes()));
        ensure!(
            digest.eq_ignore_ascii_case(&self.rules_sha256),
            "rules_sha256 does not match the rules"
        );
        self.rules()?;
        if self.state != PartyState::Provisioning {
            ensure!(self.op_cert.is_some() || self.op_pair_lost(), "an onboarded party needs its op-cert");
            ensure!(self.dnd_serial >= 1 && self.ptp_serial >= 1, "serials start at 1");
        }
        if let Some(order) = self.ceremony_order {
            ensure!(
                self.state == order.required_state(),
                "{} needs state {}",
                order.as_str(),
                order.required_state().as_str()
            );
        }
        match self.state {
            PartyState::RotatingOp => ensure!(self.op_keys.pending.is_some(), "ROTATING_OP needs a pending pair"),
            PartyState::RotatingRoot => ensure!(self.root_keys.pending.is_some(), "ROTATING_ROOT needs pending roots"),
            PartyState::RotatingQuote => ensure!(self.quote_key.pending.is_some(), "ROTATING_QUOTE needs a pending quote key"),
            _ => {}
        }
        let mut ids = std::collections::BTreeSet::new();
        let mut pairs = std::collections::BTreeSet::new();
        for market in &self.markets {
            ensure!(ids.insert(&market.market_id), "market {} is listed twice", market.market_id);
            ensure!(
                pairs.insert((&market.base, &market.quote)),
                "the instruments of market {} are listed twice",
                market.market_id
            );
            MarketId::parse(&market.market_id).map_err(|_| anyhow!("market id {} is malformed", market.market_id))?;
            ensure!(!market.pair_name.is_empty(), "market {} has no pair name", market.market_id);
            ensure!(market.base != market.quote, "market {} trades an instrument against itself", market.market_id);
            market.base.check()?;
            market.quote.check()?;
        }
        PartyId::parse(&self.venue_provider).map_err(|_| anyhow!("venue_provider is not a party id"))?;
        self.cc.check()?;
        ensure!(self.cc.id == CC_INSTRUMENT_ID, "cc names instrument {}, not {CC_INSTRUMENT_ID}", self.cc.id);
        for (name, pin) in [
            ("fee", &self.platform.fee),
            ("prepaid_traffic", &self.platform.prepaid_traffic),
            ("traffic_fee", &self.platform.traffic_fee),
        ] {
            if let Some(party) = pin {
                PartyId::parse(party).map_err(|_| anyhow!("platform pin {name} is not a party id"))?;
            }
        }
        self.check_limits()?;
        let mut manifest_ids = std::collections::BTreeSet::new();
        for manifest in &self.pcr_manifests {
            manifest.values()?;
            ensure!(manifest_ids.insert(&manifest.id), "PCR manifest {} is listed twice", manifest.id);
        }
        hex::decode(&self.ledger_service_key)
            .ok()
            .filter(|k| k.len() == 32)
            .ok_or_else(|| anyhow!("ledger_service_key is not a 32-byte hex key"))?;
        Ok(())
    }

    /// A pending key is another key than the current one it replaces.
    fn check_pending_keys_differ(&self) -> Result<()> {
        if let Some(pending) = &self.op_keys.pending {
            let current = &self.op_keys.current;
            ensure!(
                !pending.p384_spki.eq_ignore_ascii_case(&current.p384_spki)
                    && !pending.mldsa65_spki.eq_ignore_ascii_case(&current.mldsa65_spki),
                "the pending operational pair repeats a current key"
            );
        }
        if let Some(pending) = &self.root_keys.pending {
            let current = &self.root_keys.current;
            ensure!(
                !pending.p384_spki.eq_ignore_ascii_case(&current.p384_spki)
                    && !pending.mldsa65_spki.eq_ignore_ascii_case(&current.mldsa65_spki),
                "the pending roots repeat a current root"
            );
        }
        if let Some(pending) = &self.quote_key.pending {
            ensure!(
                !pending.spki.eq_ignore_ascii_case(&self.quote_key.current.spki),
                "the pending quote key is the current one"
            );
        }
        Ok(())
    }

    /// Whether the current operational pair is lost: the roots recover the party without its op-cert,
    /// and the pair stands there by its public keys alone.
    pub fn op_pair_lost(&self) -> bool {
        self.op_cert.is_none()
            && self.state == PartyState::RotatingOp
            && self.ceremony_order == Some(CeremonyKind::OpRecovery)
    }

    /// The backend's reference to every key the record holds, current, pending and previous; a lost
    /// pair has none.
    pub fn key_refs(&self) -> Vec<&str> {
        let (op, quote) = (&self.op_keys, &self.quote_key);
        let current = (!self.op_pair_lost()).then_some(&op.current);
        let pairs = [current, op.pending.as_ref(), op.previous.as_ref()].into_iter().flatten();
        let quotes = [Some(&quote.current), quote.pending.as_ref(), quote.previous.as_ref()].into_iter().flatten();
        pairs
            .flat_map(|pair| [pair.p384_ref.as_str(), pair.mldsa65_ref.as_str()])
            .chain(quotes.map(|key| key.key_ref.as_str()))
            .collect()
    }

    /// Every key has its reference, but for a lost pair, which has none.
    fn check_key_refs(&self) -> Result<()> {
        let current = &self.op_keys.current;
        ensure!(
            !self.op_pair_lost() || (current.p384_ref.is_empty() && current.mldsa65_ref.is_empty()),
            "a lost operational pair has no key references"
        );
        ensure!(self.key_refs().iter().all(|key_ref| !key_ref.is_empty()), "a key has no reference");
        Ok(())
    }

    /// The quote limits and count caps within their bounds.
    fn check_limits(&self) -> Result<()> {
        let quotes = &self.quote_limits;
        ensure!(
            (1..=MAX_QUOTE_VALIDITY_SECS).contains(&quotes.max_validity_secs),
            "max_validity_secs is outside 1..={MAX_QUOTE_VALIDITY_SECS}"
        );
        ensure!(
            quotes.max_per_minute <= MAX_QUOTES_PER_MINUTE,
            "max_per_minute is above {MAX_QUOTES_PER_MINUTE}"
        );
        let caps = &self.count_caps;
        ensure!(
            caps.issue_tickets_per_day <= MAX_COUNT_PER_DAY && caps.split_holdings_per_day <= MAX_COUNT_PER_DAY,
            "a daily count cap is above {MAX_COUNT_PER_DAY}"
        );
        ensure!(
            caps.session_certs_per_hour <= MAX_SESSION_CERTS_PER_HOUR,
            "session_certs_per_hour is above {MAX_SESSION_CERTS_PER_HOUR}"
        );
        Ok(())
    }

    pub fn party(&self) -> Result<PartyId> {
        PartyId::parse(&self.party_id).map_err(|_| anyhow!("record party_id is not a party id"))
    }

    pub fn network(&self) -> Result<Network> {
        Network::parse(&self.network).map_err(|_| anyhow!("record network is unknown"))
    }

    /// The rules document's bytes.
    pub fn rules_bytes(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        for line in &self.rules {
            bytes.extend_from_slice(line.as_bytes());
            bytes.push(b'\n');
        }
        bytes
    }

    pub fn rules(&self) -> Result<agent_control::Rules> {
        agent_control::Rules::decode(&self.rules_bytes())
            .map_err(|e| anyhow!("rules do not parse: {}", e.code_name()))
    }

    /// The op-cert's canonical bytes and its root signature.
    pub fn op_cert_bytes(&self) -> Result<(Vec<u8>, Vec<u8>)> {
        let cert = self
            .op_cert
            .as_ref()
            .ok_or_else(|| anyhow!("the record holds no op-cert"))?;
        Ok((
            b64("op_cert.canonical_b64", &cert.canonical_b64)?,
            b64("op_cert.root_signature_b64", &cert.root_signature_b64)?,
        ))
    }

    /// [`root_link_bytes`] of the record's links.
    pub fn root_link_bytes(&self) -> Result<Vec<RootLinkBytes>> {
        root_link_bytes(&self.root_links)
    }

    /// The root links as a session certificate carries them.
    pub(crate) fn signed_root_links(&self) -> Result<Vec<SignedRootRotationLink>> {
        self.root_link_bytes()?
            .into_iter()
            .map(|link| {
                Ok(SignedRootRotationLink {
                    signatures_4of4: encode_root_link_signatures(&link.old_root_signature, &link.new_root_signature)?,
                    link_canonical: link.canonical,
                })
            })
            .collect()
    }

    /// The keys the current roots confirmed for ordering payments, verified; `None` without a
    /// statement, or with one of another namespace serial.
    pub fn confirmed_owner_keys(&self) -> Result<Option<OwnerKeys>> {
        let Some(signed) = &self.owner_keys else {
            return Ok(None);
        };
        let canonical = b64("owner_keys.canonical_b64", &signed.canonical_b64)?;
        let statement = OwnerKeys::parse(&canonical)?;
        ensure!(
            statement.network.as_str() == self.network && statement.party.as_str() == self.party_id,
            "the statement of the owner's keys names another party or network"
        );
        if statement.dnd_serial != self.dnd_serial {
            return Ok(None);
        }
        let [p384, mldsa65] = self.root_keys.current.public_keys()?;
        let signature = b64("owner_keys.root_signature_b64", &signed.root_signature_b64)?;
        message_signing::verify_composite_p384_mldsa65_canonical(&p384, &mldsa65, &canonical, &signature)
            .context("the current roots did not sign the statement of the owner's keys")?;
        Ok(Some(statement))
    }

    /// The ledger service's pay-fee key.
    pub fn ledger_service_key(&self) -> Result<[u8; 32]> {
        hex::decode(&self.ledger_service_key)
            .ok()
            .and_then(|k| k.try_into().ok())
            .ok_or_else(|| anyhow!("ledger_service_key is not a 32-byte hex key"))
    }

    /// The market a pair of instruments trades in, if the record lists one.
    pub fn market_of(&self, base: &Instrument, quote: &Instrument) -> Option<&Market> {
        self.markets
            .iter()
            .find(|m| m.base == *base && m.quote == *quote)
    }

    /// The composite key of a root pair and an operational pair.
    pub fn agent_key(root: &RootKeys, op: &OpKeys) -> Result<agent_control::AgentKey> {
        let [root_p384, root_mldsa65] = root.public_keys()?;
        let [op_p384, op_mldsa65] = op.public_keys()?;
        let (
            PartyPublicKey::EcP384(root_p384),
            PartyPublicKey::MlDsa65(root_mldsa65),
            PartyPublicKey::EcP384(op_p384),
            PartyPublicKey::MlDsa65(op_mldsa65),
        ) = (root_p384, root_mldsa65, op_p384, op_mldsa65)
        else {
            bail!("composite key parts of another type");
        };
        agent_control::AgentKey::composite_p384_mldsa65(&root_p384, &root_mldsa65, &op_p384, &op_mldsa65)
            .map_err(|e| anyhow!("invalid composite key: {}", e.code_name()))
    }

    /// The roots own the party's namespace through the root links, and the op-cert binds the
    /// current pair and serials under them; without an op-cert, only the roots are checked.
    pub fn check_chain(&self) -> Result<()> {
        let roots = &self.root_keys.current;
        if self.state == PartyState::Provisioning && self.op_cert.is_none() {
            ensure!(self.root_links.is_empty(), "a party before onboarding has no root links");
            return verify_root_links(&self.network, &self.party_id, 1, roots, &[]);
        }
        if self.op_pair_lost() {
            return verify_root_links(&self.network, &self.party_id, self.dnd_serial, roots, &self.root_link_bytes()?);
        }
        let (op_cert_canonical, op_cert_root_signature) = self.op_cert_bytes()?;
        let [op_p384, op_mldsa65] = self.op_keys.current.public_keys()?;
        let chain = CompositeSessionCert {
            network: self.network.clone(),
            party_id: self.party_id.clone(),
            dnd_serial: self.dnd_serial,
            ptp_serial: self.ptp_serial,
            op_p384_public_key: op_p384,
            op_mldsa65_public_key: op_mldsa65.clone(),
            op_cert_canonical,
            op_cert_root_signature,
            root_links: self.signed_root_links()?,
            session_public_key: op_mldsa65,
            scopes: SessionScopes::empty(),
            not_before: 0,
            expires_at: 0,
            nonce: String::new(),
        };
        let cert = chain.verify_delegation_chain()?;
        let [root_p384, root_mldsa65] = roots.public_keys()?;
        ensure!(
            cert.root_p384_public_key == root_p384 && cert.root_mldsa65_public_key == root_mldsa65,
            "the op-cert names other roots than the record's current ones"
        );
        Ok(())
    }

    /// An op-cert and its root links on their own: the chain from the party's namespace to the
    /// roots that signed the op-cert must verify. Returns the op-cert.
    pub fn verify_op_cert_chain(
        op_cert_canonical: Vec<u8>,
        op_cert_root_signature: Vec<u8>,
        root_links: Vec<SignedRootRotationLink>,
    ) -> Result<OperationalKeyCert> {
        let cert = OperationalKeyCert::parse_canonical(&op_cert_canonical)?;
        let chain = CompositeSessionCert {
            network: cert.network.clone(),
            party_id: cert.party_id.clone(),
            dnd_serial: cert.dnd_serial,
            ptp_serial: cert.ptp_serial,
            op_p384_public_key: cert.op_p384_public_key.clone(),
            op_mldsa65_public_key: cert.op_mldsa65_public_key.clone(),
            op_cert_canonical,
            op_cert_root_signature,
            root_links,
            session_public_key: cert.op_mldsa65_public_key.clone(),
            scopes: SessionScopes::empty(),
            not_before: 0,
            expires_at: 0,
            nonce: String::new(),
        };
        chain.verify_delegation_chain()
    }

    /// The party's composite key now: current roots and current operational pair.
    pub fn current_agent_key(&self) -> Result<agent_control::AgentKey> {
        Self::agent_key(&self.root_keys.current, &self.op_keys.current)
    }

    /// Quote SPKIs a venue may carry now: the current one, and the pending one while it rotates.
    pub fn venue_quote_keys(&self) -> Vec<String> {
        let mut keys = vec![self.quote_key.current.spki.to_ascii_lowercase()];
        if self.state == PartyState::RotatingQuote
            && let Some(pending) = &self.quote_key.pending
        {
            keys.push(pending.spki.to_ascii_lowercase());
        }
        keys
    }
}

/// Which root pair made a ceremony signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RootSlot {
    Current,
    Pending,
}

/// What a ceremony signature covers.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CeremonySubject {
    /// One topology transaction's hash.
    TopologyHash,
    OpCert,
    RootLink,
    ControlEntry,
    OwnerKeys,
}

/// The public keys a ceremony involves.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CeremonyKeys {
    pub root: RootKeys,
    #[serde(default)]
    pub new_root: Option<RootKeys>,
    pub op_p384_spki: String,
    pub op_mldsa65_spki: String,
    #[serde(default)]
    pub new_op_p384_spki: Option<String>,
    #[serde(default)]
    pub new_op_mldsa65_spki: Option<String>,
}

/// The online half of a ceremony, prepared on the party's runtime for the offline roots.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CeremonyRequest {
    pub schema: String,
    pub network: String,
    pub party_id: String,
    pub kind: CeremonyKind,
    pub dnd_serial: u32,
    pub ptp_serial: u32,
    #[serde(default)]
    pub new_dnd_serial: Option<u32>,
    #[serde(default)]
    pub new_ptp_serial: Option<u32>,
    /// The full topology transactions, base64; the roots sign each one's hash.
    #[serde(default)]
    pub topology_transactions_b64: Vec<String>,
    #[serde(default)]
    pub op_cert_canonical_b64: Option<String>,
    #[serde(default)]
    pub root_link_canonical_b64: Option<String>,
    #[serde(default)]
    pub control_entry_b64: Option<String>,
    pub keys: CeremonyKeys,
    pub hosting: Hosting,
    /// A hosting change's hosts before it, as the record names them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hosting_before: Option<Hosting>,
    /// The statement of the keys that may order payments.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_keys_canonical_b64: Option<String>,
    pub created_at_unix: i64,
}

/// One root signature of a ceremony response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CeremonySignature {
    pub subject: CeremonySubject,
    pub signer: RootSlot,
    /// The topology hash, or the SHA-256 of the signed bytes, in hex.
    pub covers: String,
    pub p384_der_b64: String,
    pub mldsa65_b64: String,
}

/// The offline half of a ceremony: the roots' signatures over a request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CeremonyResponse {
    pub schema: String,
    /// SHA-256 of the request document, in hex.
    pub request_sha256: String,
    pub signatures: Vec<CeremonySignature>,
}

impl CeremonyRequest {
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let request: Self =
            serde_json::from_slice(bytes).map_err(|e| anyhow!("invalid ceremony request: {e}"))?;
        ensure!(request.schema == CEREMONY_SCHEMA, "unknown ceremony schema");
        Ok(request)
    }

    /// The topology transactions, decoded.
    pub fn topology_transactions(&self) -> Result<Vec<Vec<u8>>> {
        self.topology_transactions_b64
            .iter()
            .map(|tx| b64("topology transaction", tx))
            .collect()
    }
}

impl CeremonyResponse {
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let response: Self =
            serde_json::from_slice(bytes).map_err(|e| anyhow!("invalid ceremony response: {e}"))?;
        ensure!(response.schema == CEREMONY_SCHEMA, "unknown ceremony schema");
        if response.request_sha256.len() != 64 || hex::decode(&response.request_sha256).is_err() {
            bail!("request_sha256 is not a SHA-256 in hex");
        }
        Ok(response)
    }
}

/// SHA-256 of a ceremony document's bytes, in hex.
pub fn document_sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

#[cfg(test)]
pub(crate) mod tests {
    #[test]
    fn states_and_kinds_parse_as_they_are_spelled_and_nothing_else() {
        for state in super::PartyState::ALL {
            assert_eq!(super::PartyState::parse(state.as_str()), Some(state));
        }
        for kind in super::CeremonyKind::ALL {
            assert_eq!(super::CeremonyKind::parse(kind.as_str()), Some(kind));
        }
        for text in ["", "active", "ACTIVE ", "rotation", "OP_ROTATION", "\u{1b}[2J"] {
            assert_eq!(super::PartyState::parse(text), None, "{text}");
            assert_eq!(super::CeremonyKind::parse(text), None, "{text}");
        }
    }

    use super::*;

    /// The ML-DSA-65 SPKI in hex of the key of `name`, made for this run.
    pub(crate) fn mldsa65_spki_hex(name: &str) -> String {
        let seed = test_keys::mldsa65::seed(format!("signing_gate.record.{name}"));
        crate::local::LocalKey::mldsa65(&seed).spki_hex().unwrap()
    }

    pub(crate) fn sample_record() -> PartyRecord {
        crate::local::sample::record().unwrap()
    }

    #[test]
    fn a_record_round_trips_and_checks() {
        let record = sample_record();
        let json = serde_json::to_string(&record).unwrap();
        assert_eq!(PartyRecord::from_json(&json).unwrap(), record);
    }

    #[test]
    fn a_record_without_the_owner_s_keys_keeps_its_bytes() {
        let record = crate::local::sample::composite_record("lp-1").unwrap();
        let json = serde_json::to_string(&record).unwrap();
        assert!(!json.contains("owner_keys"), "{json}");
        assert_eq!(serde_json::to_string(&PartyRecord::from_json(&json).unwrap()).unwrap(), json);
        assert_eq!(record.confirmed_owner_keys().unwrap(), None);
        let request = crate::local::sample::ceremony_request(&record, CeremonyKind::OpRotation);
        assert!(!serde_json::to_string(&request).unwrap().contains("owner_keys"));
    }

    #[test]
    fn a_statement_counts_only_for_its_record_and_stops_no_trade() {
        use crate::local::sample;
        let lp = sample::composite_record("lp-1").unwrap();
        let held = sample::with_owner_keys(&lp, &["alice"]).unwrap();
        let json = serde_json::to_string(&held).unwrap();
        assert_eq!(PartyRecord::from_json(&json).unwrap(), held);
        assert!(held.confirmed_owner_keys().unwrap().is_some());

        let mut elsewhere = sample::composite_record("lp-2").unwrap();
        elsewhere.owner_keys = held.owner_keys.clone();
        let mut mainnet = held.clone();
        mainnet.network = "mainnet".into();
        let mut other_roots = held.clone();
        other_roots.root_keys.current = sample::root_pair(sample::NEXT_ROOT_P384_SEED, sample::NEXT_ROOT_MLDSA65_SEED).unwrap();
        let mut unsigned = held.clone();
        unsigned.owner_keys.as_mut().unwrap().root_signature_b64 = lp.op_cert.unwrap().root_signature_b64;
        let mut altered = held.clone();
        altered.owner_keys.as_mut().unwrap().canonical_b64 = STANDARD.encode("scheme=none");
        for (what, record) in [
            ("another party's", &elsewhere),
            ("another network's", &mainnet),
            ("one by other roots", &other_roots),
            ("one signed for something else", &unsigned),
            ("one that does not parse", &altered),
        ] {
            assert!(record.confirmed_owner_keys().is_err(), "{what}");
        }
        for record in [&elsewhere, &unsigned, &altered] {
            record.check().unwrap();
            record.check_chain().unwrap();
        }
    }

    #[test]
    fn unknown_fields_and_incoherent_records_are_refused() {
        let mut value = serde_json::to_value(sample_record()).unwrap();
        value["extra"] = serde_json::json!(1);
        assert!(PartyRecord::from_json(&value.to_string()).is_err());

        let mut wrong_digest = sample_record();
        wrong_digest.rules_sha256 = hex::encode([0u8; 32]);
        assert!(wrong_digest.check().is_err());

        let mut no_pending = sample_record();
        no_pending.state = PartyState::RotatingOp;
        assert!(no_pending.check().is_err());

        let mut order = sample_record();
        order.ceremony_order = Some(CeremonyKind::OpRotation);
        assert!(order.check().is_err());

        let mut swapped = sample_record();
        swapped.op_keys.current.p384_spki = mldsa65_spki_hex("swapped");
        assert!(swapped.check().is_err());
    }

    /// The recovery of a lost pair, at namespace serial 1 and, after a root rotation, at 2.
    fn lost_pairs() -> [PartyRecord; 2] {
        [false, true].map(|rotated| crate::local::sample::lost_pair_recovery("lp-1", rotated).unwrap().0)
    }

    #[test]
    fn only_the_recovery_of_a_lost_pair_goes_without_its_op_cert() {
        for record in lost_pairs() {
            assert!(record.op_pair_lost());
            let json = serde_json::to_string(&record).unwrap();
            assert_eq!(PartyRecord::from_json(&json).unwrap(), record);
        }
        let [lost, _] = lost_pairs();
        for (state, order) in [
            (PartyState::RotatingOp, Some(CeremonyKind::OpRotation)),
            (PartyState::RotatingOp, None),
            (PartyState::Active, None),
            (PartyState::Active, Some(CeremonyKind::Genesis)),
            (PartyState::Retiring, None),
        ] {
            let mut other = lost.clone();
            (other.state, other.ceremony_order) = (state, order);
            assert!(!other.op_pair_lost());
            assert!(other.check().is_err(), "{state:?} {order:?}");
            (other.op_keys.current.p384_ref, other.op_keys.current.mldsa65_ref) = ("op-p384".into(), "op-mldsa65".into());
            let refused = other.check().unwrap_err().to_string();
            assert!(refused.contains("needs its op-cert"), "{state:?} {order:?}: {refused}");
        }
        let mut onboarding = lost.clone();
        onboarding.ceremony_order = Some(CeremonyKind::Onboarding);
        assert!(onboarding.check().is_err(), "an onboarding while it rotates");
        onboarding.state = PartyState::Provisioning;
        assert!(onboarding.check().is_err(), "an onboarding of a pair without references");
        let mut alone = lost;
        alone.op_keys.pending = None;
        assert!(alone.check().is_err(), "no pending pair");
    }

    #[test]
    fn every_key_but_a_lost_pair_s_has_its_reference() {
        let [lost, _] = lost_pairs();
        assert_eq!(lost.key_refs(), ["p384-31", "mldsa65-32", "quote"]);
        let mut held = crate::local::sample::op_recovery("lp-1").unwrap().0;
        held.op_keys.previous = Some(crate::local::sample::op_pair(51, 52).unwrap());
        held.quote_key.previous = Some(held.quote_key.current.clone());
        held.check().unwrap();
        assert_eq!(
            held.key_refs(),
            ["op-p384", "op-mldsa65", "p384-31", "mldsa65-32", "p384-51", "mldsa65-52", "quote", "quote"]
        );

        type Edit = fn(&mut PartyRecord);
        let new_keys: [(&str, Edit); 3] = [
            ("the pending P-384 key", |r| r.op_keys.pending.as_mut().unwrap().p384_ref.clear()),
            ("the pending ML-DSA-65 key", |r| r.op_keys.pending.as_mut().unwrap().mldsa65_ref.clear()),
            ("the quote key", |r| r.quote_key.current.key_ref.clear()),
        ];
        let old_keys: [(&str, Edit); 4] = [
            ("the current P-384 key", |r| r.op_keys.current.p384_ref.clear()),
            ("the current ML-DSA-65 key", |r| r.op_keys.current.mldsa65_ref.clear()),
            ("the previous pair", |r| r.op_keys.previous.as_mut().unwrap().p384_ref.clear()),
            ("the previous quote key", |r| r.quote_key.previous.as_mut().unwrap().key_ref.clear()),
        ];
        let refused = |record: &PartyRecord, what: &str, edit: Edit| {
            let mut other = record.clone();
            edit(&mut other);
            let refused = other.check().unwrap_err().to_string();
            assert!(refused.contains("a key has no reference"), "{what}: {refused}");
        };
        for (what, edit) in new_keys {
            refused(&lost, what, edit);
            refused(&held, what, edit);
        }
        for (what, edit) in old_keys {
            refused(&held, what, edit);
        }
        for half in [|pair: &mut OpKeys| pair.p384_ref = "op".into(), |pair: &mut OpKeys| pair.mldsa65_ref = "op".into()] {
            let mut named = lost.clone();
            half(&mut named.op_keys.current);
            assert!(named.check().is_err(), "a lost pair with a reference");
        }
    }

    #[test]
    fn the_roots_of_a_lost_pair_s_party_own_its_namespace_through_the_links() {
        let [founded, rotated] = lost_pairs();
        assert_eq!((founded.dnd_serial, founded.root_links.len()), (1, 0));
        assert_eq!((rotated.dnd_serial, rotated.root_links.len()), (2, 1));
        founded.check_chain().unwrap();
        rotated.check_chain().unwrap();

        let elsewhere = crate::local::sample::lost_pair_recovery("lp-2", true).unwrap().0;
        type Edit<'a> = Box<dyn Fn(&mut PartyRecord) + 'a>;
        let edits: [(&str, &PartyRecord, Edit<'_>); 10] = [
            ("foreign roots", &founded, Box::new(|r| r.root_keys.current = rotated.root_keys.current.clone())),
            ("serial 2 without a link", &founded, Box::new(|r| r.dnd_serial = 2)),
            ("a link at serial 1", &founded, Box::new(|r| r.root_links = rotated.root_links.clone())),
            ("rotated roots without their link", &rotated, Box::new(|r| r.root_links.clear())),
            ("rotated roots at serial 1", &rotated, Box::new(|r| r.dnd_serial = 1)),
            ("a link too few", &rotated, Box::new(|r| r.dnd_serial = 3)),
            ("a link twice", &rotated, Box::new(|r| r.root_links.push(rotated.root_links[0].clone()))),
            ("the founding roots after the link", &rotated, Box::new(|r| r.root_keys.current = founded.root_keys.current.clone())),
            ("another party's link", &rotated, Box::new(|r| r.root_links = elsewhere.root_links.clone())),
            ("another network's link", &rotated, Box::new(|r| r.network = "mainnet".into())),
        ];
        for (what, record, edit) in edits {
            let mut other = record.clone();
            edit(&mut other);
            assert!(other.check_chain().is_err(), "{what}");
        }
        let link = &rotated.root_links[0];
        for (old, new) in [
            (&link.old_root_signature_b64, &link.old_root_signature_b64),
            (&link.new_root_signature_b64, &link.new_root_signature_b64),
        ] {
            let mut other = rotated.clone();
            other.root_links[0].old_root_signature_b64 = old.clone();
            other.root_links[0].new_root_signature_b64 = new.clone();
            let refused = format!("{:#}", other.check_chain().unwrap_err());
            assert!(refused.contains("lacks a signature of its roots"), "{refused}");
        }
    }

    #[test]
    fn records_name_cc_as_amulet_and_keep_their_limits_in_bounds() {
        let record = crate::local::sample::record_with_market().unwrap();
        record.check().unwrap();
        let refused = |edit: &dyn Fn(&mut PartyRecord)| {
            let mut other = record.clone();
            edit(&mut other);
            other.check().is_err()
        };
        assert!(refused(&|r| r.cc.id = "CC".into()), "CC under another id");
        assert!(refused(&|r| r.cc.admin = "DSO".into()), "an admin that is not a party");
        assert!(refused(&|r| r.markets[0].market_id = " ".into()), "a malformed market id");
        assert!(refused(&|r| r.markets[0].pair_name.clear()), "no pair name");
        assert!(refused(&|r| r.markets[0].quote.admin = "registry".into()), "a malformed instrument");
        assert!(refused(&|r| r.markets[0].quote = r.markets[0].base.clone()), "an instrument against itself");
        assert!(refused(&|r| r.platform.fee = Some("fee".into())), "a pin that is not a party");
        assert!(refused(&|r| r.quote_limits.max_validity_secs = 0), "no quote validity");
        assert!(refused(&|r| r.quote_limits.max_validity_secs = MAX_QUOTE_VALIDITY_SECS + 1), "a long validity");
        assert!(refused(&|r| r.quote_limits.max_per_minute = MAX_QUOTES_PER_MINUTE + 1), "too many quotes");
        assert!(refused(&|r| r.count_caps.issue_tickets_per_day = MAX_COUNT_PER_DAY + 1), "too many tickets");
        assert!(
            refused(&|r| r.count_caps.session_certs_per_hour = MAX_SESSION_CERTS_PER_HOUR + 1),
            "too many sessions"
        );
        let mut most = record.clone();
        most.count_caps.session_certs_per_hour = MAX_SESSION_CERTS_PER_HOUR;
        most.platform.fee = Some(most.venue_provider.clone());
        most.check().unwrap();
        assert_eq!(sample_record().count_caps.session_certs_per_hour, 12);
    }

    #[test]
    fn venue_keys_include_the_pending_key_only_while_it_rotates() {
        let mut record = sample_record();
        let pending = QuoteKey {
            key_ref: "quote-2".into(),
            spki: atomic_quote::keyfile_from_scalar(&hex::encode(test_keys::k256::scalar("signing_gate.record.pending_quote")))
                .unwrap()
                .pub_spki_hex,
        };
        record.quote_key.pending = Some(pending.clone());
        assert_eq!(record.venue_quote_keys().len(), 1);
        record.state = PartyState::RotatingQuote;
        assert_eq!(
            record.venue_quote_keys(),
            vec![record.quote_key.current.spki.clone(), pending.spki]
        );
    }

    #[test]
    fn pcr_manifests_name_pcr_4_and_12_and_maybe_7() {
        let manifest = |pcrs: &[(&str, String)]| PcrManifest {
            id: "image-1".into(),
            pcrs: pcrs.iter().map(|(k, v)| ((*k).to_owned(), v.clone())).collect(),
        };
        let value = |byte: u8| hex::encode([byte; PCR_LEN]);
        let both = manifest(&[("4", value(4)), ("12", value(12))]);
        assert_eq!(
            both.values().unwrap(),
            PcrValues { pcr4: [4; PCR_LEN], pcr12: [12; PCR_LEN], pcr7: None }
        );
        let with_7 = manifest(&[("4", value(4)), ("7", value(7)), ("12", value(12))]);
        assert_eq!(with_7.values().unwrap().pcr7, Some([7; PCR_LEN]));
        assert!(manifest(&[("4", value(4))]).values().is_err());
        assert!(manifest(&[("4", value(4)), ("12", value(12)), ("8", value(8))]).values().is_err());
        assert!(manifest(&[("4", value(4)), ("12", hex::encode([12u8; 32]))]).values().is_err());

        let mut record = sample_record();
        record.pcr_manifests = vec![both.clone()];
        record.check().unwrap();
        record.pcr_manifests = vec![both.clone(), both];
        assert!(record.check().is_err(), "an id listed twice");
        record.pcr_manifests = vec![manifest(&[("12", value(12))])];
        assert!(record.check().is_err(), "no PCR 4");
    }
}
