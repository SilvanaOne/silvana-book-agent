//! A party found by its root keys: what the venue's server answers, checked against the party's
//! namespace, and the file a recovery starts from.

use std::collections::BTreeSet;

use agent_control::{Network, PartyId};
use anyhow::{Context as _, Result, anyhow, ensure};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use message_signing::PartyKeySpec;
use message_signing::agent_session::MAX_ROOT_ROTATION_LINKS;
use orderbook_proto::orderbook::PartyByRootKeys;
use serde::{Deserialize, Serialize};

use crate::record::{Host, Hosting, RootKeys, RootLink, root_link_bytes, spki, verify_root_links};
use crate::topology::PARTICIPANT_PERMISSION_CONFIRMATION;

/// Schema of a found party.
pub const FOUND_PARTY_SCHEMA: &str = "silvana.found-party.v1";
/// Fewest characters of the namespace in the start of a party id.
pub const MIN_NAMESPACE_START: usize = 12;
/// Length of a namespace: `1220` and 64 hex digits.
const NAMESPACE_LEN: usize = 68;
/// Both keys of a pair sign for the party.
const PAIR_THRESHOLD: u32 = 2;

/// A party's keys, serials and hosts as its venue's server holds them; the keys are SPKIs in hex.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FoundParty {
    pub schema: String,
    pub network: String,
    pub party_id: String,
    pub dnd_serial: u32,
    pub root_keys: RootKeys,
    pub root_threshold: u32,
    /// The root rotations from serial 1 to `dnd_serial`.
    #[serde(default)]
    pub root_links: Vec<RootLink>,
    pub ptp_serial: u32,
    pub op_p384_spki: String,
    pub op_mldsa65_spki: String,
    pub op_threshold: u32,
    /// Its hosts are named as in a signer's record and in a transaction, without `PAR::`.
    pub hosting: Hosting,
}

impl FoundParty {
    /// One party of the server's answer, not checked yet.
    pub fn from_answer(network: &str, party: PartyByRootKeys) -> Self {
        let roots = party.root_keys.unwrap_or_default();
        let ops = party.operational_keys.unwrap_or_default();
        Self {
            schema: FOUND_PARTY_SCHEMA.into(),
            network: network.into(),
            party_id: party.party_id,
            dnd_serial: party.dnd_serial,
            root_keys: RootKeys {
                p384_spki: hex::encode(roots.p384_spki),
                mldsa65_spki: hex::encode(roots.mldsa65_spki),
            },
            root_threshold: party.root_threshold,
            root_links: party
                .root_links
                .into_iter()
                .map(|link| RootLink {
                    canonical_b64: STANDARD.encode(link.canonical),
                    old_root_signature_b64: STANDARD.encode(link.old_root_signature),
                    new_root_signature_b64: STANDARD.encode(link.new_root_signature),
                })
                .collect(),
            ptp_serial: party.ptp_serial,
            op_p384_spki: hex::encode(ops.p384_spki),
            op_mldsa65_spki: hex::encode(ops.mldsa65_spki),
            op_threshold: party.operational_threshold,
            hosting: Hosting {
                hosts: party
                    .hosts
                    .into_iter()
                    .map(|host| Host {
                        participant_uid: bare_uid(&host.participant_uid).to_owned(),
                        permission: host.permission,
                        onboarding: host.onboarding,
                    })
                    .collect(),
                confirmation_threshold: party.confirmation_threshold,
            },
        }
    }

    /// Reads and checks a found party's file.
    pub fn from_json(bytes: &[u8]) -> Result<Self> {
        let found: Self = serde_json::from_slice(bytes).map_err(|e| anyhow!("invalid found party: {e}"))?;
        found.check()?;
        Ok(found)
    }

    /// Whether the party can be recovered from this: keys, serials and hosts are whole, and the
    /// roots own the party's namespace, by themselves at serial 1 and through the root links above it.
    pub fn check(&self) -> Result<()> {
        ensure!(self.schema == FOUND_PARTY_SCHEMA, "unknown schema of a found party");
        Network::parse(&self.network).map_err(|_| anyhow!("the found party's network is unknown"))?;
        let party = PartyId::parse(&self.party_id).map_err(|_| anyhow!("the found party's id is not a party id"))?;
        ensure!(self.dnd_serial >= 1 && self.ptp_serial >= 1, "serials start at 1");
        spki(&self.op_p384_spki, PartyKeySpec::EcP384).context("the operational P-384 key")?;
        spki(&self.op_mldsa65_spki, PartyKeySpec::MlDsa65).context("the operational ML-DSA-65 key")?;
        ensure!(
            self.root_threshold == PAIR_THRESHOLD && self.op_threshold == PAIR_THRESHOLD,
            "{party} does not need both keys of its root pair and of its operational pair"
        );
        self.check_hosting()?;
        self.check_roots()
    }

    /// Each host is a participant named once, and the threshold fits the confirming ones.
    fn check_hosting(&self) -> Result<()> {
        let Hosting { hosts, confirmation_threshold } = &self.hosting;
        let mut uids = BTreeSet::new();
        for host in hosts {
            let uid = host.participant_uid.as_str();
            let named = !uid.is_empty() && bare_uid(uid) == uid && uid.bytes().all(|b| b.is_ascii_graphic());
            ensure!(named, "a host of the found party is not a participant's uid");
            ensure!(uids.insert(&host.participant_uid), "the found party names host {} twice", host.participant_uid);
            ensure!(
                matches!(host.permission, 2 | 3),
                "host {} has permission {}, neither confirming nor observing",
                host.participant_uid,
                host.permission
            );
        }
        let confirming = hosts.iter().filter(|h| h.permission == PARTICIPANT_PERMISSION_CONFIRMATION).count();
        ensure!(
            *confirmation_threshold >= 1 && usize::try_from(*confirmation_threshold).is_ok_and(|t| t <= confirming),
            "the threshold {confirmation_threshold} does not fit {confirming} confirming hosts"
        );
        Ok(())
    }

    /// The roots own the party's namespace, through one root link per rotation.
    fn check_roots(&self) -> Result<()> {
        let rotations = usize::try_from(self.dnd_serial.saturating_sub(1)).map_err(|_| anyhow!("serial overflow"))?;
        ensure!(
            self.root_links.len() == rotations && rotations <= MAX_ROOT_ROTATION_LINKS,
            "{} is at namespace serial {}, which takes {rotations} root links, not {}",
            self.party_id,
            self.dnd_serial,
            self.root_links.len()
        );
        let links = root_link_bytes(&self.root_links)?;
        verify_root_links(&self.network, &self.party_id, self.dnd_serial, &self.root_keys, &links)
    }
}

/// The start of a party id that finds it: the whole hint, `::` and at least
/// [`MIN_NAMESPACE_START`] characters of the namespace.
pub fn check_party_start(start: &str) -> Result<()> {
    let given = start.split_once("::").map_or(0, |(_, namespace)| namespace.len());
    // Filled up to a whole id, so that the rule for party ids checks both parts.
    let whole = format!("{start}{}", "0".repeat(NAMESPACE_LEN.saturating_sub(given)));
    ensure!(
        given >= MIN_NAMESPACE_START && PartyId::parse(&whole).is_ok(),
        "the start of a party id is its whole name, '::' and at least {MIN_NAMESPACE_START} characters after it"
    );
    Ok(())
}

/// A participant's uid without the prefix a server puts before it.
fn bare_uid(uid: &str) -> &str {
    uid.strip_prefix("PAR::").unwrap_or(uid)
}

/// Found parties of the sample keys, for tests in any crate.
#[cfg(any(test, feature = "testkit"))]
pub mod sample {
    use super::*;
    use crate::local::sample as keys;

    /// The devnet party `hint` of the sample roots and the sample operational pair at serials 1 and 1.
    pub fn found(hint: &str) -> Result<FoundParty> {
        let ops = keys::op_pair(keys::OP_P384_SEED, keys::OP_MLDSA65_SEED)?;
        Ok(FoundParty {
            schema: FOUND_PARTY_SCHEMA.into(),
            network: "devnet".into(),
            party_id: format!("{hint}::{}", keys::namespace()?),
            dnd_serial: 1,
            root_keys: keys::root_pair(keys::ROOT_P384_SEED, keys::ROOT_MLDSA65_SEED)?,
            root_threshold: PAIR_THRESHOLD,
            root_links: Vec::new(),
            ptp_serial: 1,
            op_p384_spki: ops.p384_spki,
            op_mldsa65_spki: ops.mldsa65_spki,
            op_threshold: PAIR_THRESHOLD,
            hosting: Hosting {
                hosts: vec![Host { participant_uid: "silvana::1220aaaa".into(), permission: 2, onboarding: false }],
                confirmation_threshold: 1,
            },
        })
    }

    /// [`found`] after a rotation to the next roots, with the link that both pairs signed.
    pub fn found_after_root_rotation(hint: &str) -> Result<FoundParty> {
        let closed = keys::rotated_record(hint)?;
        Ok(FoundParty {
            dnd_serial: closed.dnd_serial,
            root_keys: closed.root_keys.current,
            root_links: closed.root_links,
            ..found(hint)?
        })
    }

    /// `party` as the server answers it.
    pub fn answer(party: &FoundParty) -> Result<PartyByRootKeys> {
        use orderbook_proto::orderbook::{CompositePublicKeys, PartyHost, SignedRootLink};
        let bytes = |text: &str| hex::decode(text).map_err(|_| anyhow!("a key is not hex"));
        let links = root_link_bytes(&party.root_links)?.into_iter().map(|link| SignedRootLink {
            canonical: link.canonical,
            old_root_signature: link.old_root_signature,
            new_root_signature: link.new_root_signature,
        });
        Ok(PartyByRootKeys {
            party_id: party.party_id.clone(),
            dnd_serial: party.dnd_serial,
            root_keys: Some(CompositePublicKeys {
                p384_spki: bytes(&party.root_keys.p384_spki)?,
                mldsa65_spki: bytes(&party.root_keys.mldsa65_spki)?,
            }),
            root_threshold: party.root_threshold,
            ptp_serial: party.ptp_serial,
            operational_keys: Some(CompositePublicKeys {
                p384_spki: bytes(&party.op_p384_spki)?,
                mldsa65_spki: bytes(&party.op_mldsa65_spki)?,
            }),
            operational_threshold: party.op_threshold,
            hosts: party
                .hosting
                .hosts
                .iter()
                .map(|host| PartyHost {
                    participant_uid: format!("PAR::{}", host.participant_uid),
                    permission: host.permission,
                    onboarding: host.onboarding,
                })
                .collect(),
            confirmation_threshold: party.hosting.confirmation_threshold,
            root_links: links.collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::local::sample as keys;

    fn refused(change: impl FnOnce(&mut FoundParty), why: &str) {
        let mut found = sample::found("lp-1").unwrap();
        change(&mut found);
        let error = format!("{:#}", found.check().unwrap_err());
        assert!(error.contains(why), "{error}");
    }

    #[test]
    fn a_party_whose_roots_own_its_namespace_passes_and_travels_whole() {
        let found = sample::found("lp-1").unwrap();
        found.check().unwrap();
        assert_eq!(FoundParty::from_answer("devnet", sample::answer(&found).unwrap()), found);
        assert_eq!(FoundParty::from_json(&serde_json::to_vec(&found).unwrap()).unwrap(), found);

        let mut with_more = serde_json::to_value(&found).unwrap();
        with_more["email"] = "x".into();
        assert!(FoundParty::from_json(&serde_json::to_vec(&with_more).unwrap()).is_err());
    }

    #[test]
    fn foreign_roots_and_unfit_fields_are_refused() {
        refused(
            |f| f.root_keys = keys::root_pair(keys::NEXT_ROOT_P384_SEED, keys::NEXT_ROOT_MLDSA65_SEED).unwrap(),
            "the roots do not own the party's namespace",
        );
        refused(|f| f.party_id = format!("lp-1::1220{}", "b".repeat(64)), "the roots do not own the party's namespace");
        refused(|f| f.schema = "silvana.found-party.v2".into(), "unknown schema");
        refused(|f| f.network = "elsewhere".into(), "network is unknown");
        refused(|f| f.party_id = "lp-1".into(), "not a party id");
        refused(|f| f.ptp_serial = 0, "serials start at 1");
        refused(|f| f.root_threshold = 1, "does not need both keys");
        refused(|f| f.op_threshold = 1, "does not need both keys");
        refused(|f| f.op_mldsa65_spki = f.op_p384_spki.clone(), "the operational ML-DSA-65 key");
        refused(|f| f.root_keys.p384_spki.clear(), "the root keys");
    }

    #[test]
    fn hosts_that_cannot_confirm_for_the_party_are_refused() {
        refused(|f| f.hosting.hosts.clear(), "does not fit 0 confirming hosts");
        refused(|f| f.hosting.confirmation_threshold = 2, "does not fit 1 confirming hosts");
        refused(|f| f.hosting.confirmation_threshold = 0, "does not fit");
        refused(|f| f.hosting.hosts.extend(f.hosting.hosts.clone()), "twice");
        refused(|f| f.hosting.hosts[0].permission = 1, "neither confirming nor observing");
        for uid in ["", "a\u{1b}[2J", "PAR::silvana::1220aaaa"] {
            refused(|f| f.hosting.hosts[0].participant_uid = uid.into(), "not a participant's uid");
        }
    }

    #[test]
    fn rotated_roots_pass_only_with_the_links_that_lead_to_them() {
        let rotated = sample::found_after_root_rotation("lp-1").unwrap();
        assert_eq!(rotated.dnd_serial, 2);
        rotated.check().unwrap();
        let refused = |change: &dyn Fn(&mut FoundParty), why: &str| {
            let mut found = rotated.clone();
            change(&mut found);
            let error = format!("{:#}", found.check().unwrap_err());
            assert!(error.contains(why), "{error}");
        };
        refused(&|f| f.root_links.clear(), "serial 2, which takes 1 root links, not 0");
        refused(&|f| f.dnd_serial = 1, "serial 1, which takes 0 root links, not 1");
        refused(&|f| f.root_links.extend(f.root_links.clone()), "serial 2, which takes 1 root links, not 2");
        refused(&|f| f.root_links[0].new_root_signature_b64 = f.root_links[0].old_root_signature_b64.clone(), "a root link lacks a signature");
        refused(
            &|f| f.root_keys = keys::root_pair(keys::ROOT_P384_SEED, keys::ROOT_MLDSA65_SEED).unwrap(),
            "do not lead to the current roots",
        );
        refused(
            &|f| {
                f.dnd_serial = 3;
                f.root_links.extend(f.root_links.clone());
            },
            "do not lead to the current roots",
        );
        refused(&|f| f.network = "mainnet".into(), "a root link names another party or network");
        let other = sample::found_after_root_rotation("lp-2").unwrap();
        refused(&|f| f.root_links = other.root_links.clone(), "a root link names another party or network");
    }

    #[test]
    fn the_start_of_a_party_id_needs_its_whole_name_and_12_characters() {
        let party = sample::found("lp-devnet_1").unwrap().party_id;
        for start in [&party[.."lp-devnet_1::".len() + 12], &party] {
            check_party_start(start).unwrap();
        }
        let longer = format!("{party}0");
        for start in ["", "lp-1", "lp-1::", "lp-1::1220abcdef0", "::1220abcdef01", "lp-1::1221abcdef01", "lp-1::1220ABCDEF01", "lp%::1220abcdef01", &longer] {
            assert!(check_party_start(start).is_err(), "{start}");
        }
    }
}
