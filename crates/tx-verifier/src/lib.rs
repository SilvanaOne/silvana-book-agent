//! Transaction verification for Canton interactive submissions
//!
//! Verifies `PreparedTransaction` content and recomputes its hash before signing.
//!
//! - [`structure`] checks the shape every transaction must have, whatever the operation: each
//!   node reached once, only the operation's node kinds and number of roots, the agent alone
//!   in `act_as`, the agent's synchronizer ([`RefusalKind::Structure`])
//! - [`packages`] checks the package ids the transaction names against the ids this release
//!   knows (package pinning); in this release its rules only report what they find, in
//!   [`VerificationResult::packages`]
//! - The inspector checks the operation's fields against the expectation; an operation it
//!   does not check is refused ([`Coverage::Unverified`], [`RefusalKind::Unverified`]): only
//!   PayFee, which no server builds any more
//! - Hasher computes the full 3-layer SHA-256 hash, and [`HashCheck`] records how it
//!   compared with the server hash
//! - A mismatched or uncomputed hash refuses every operation in every mode: only the
//!   self-computed hash, equal to the server's, is ever signed ([`RefusalKind::Hash`])
//!
//! USDCx bridge operations and AcceptDvp are always strict: they are inspected fail-closed, and
//! their checks enforce whatever the setting ([`OperationExpectation::is_strict`]).
//! [`facts`] reads the value flows of a whole transaction.

#![cfg_attr(test, allow(clippy::string_slice, reason = "a test that fails only stops the test"))]
#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

pub mod canton_hashing;
mod decimal;
pub mod decode;
pub mod facts;
pub mod hasher;
pub mod inspector;
pub mod packages;
pub mod recurring;
pub mod structure;
pub mod synchronizer;
#[cfg(test)]
mod test_support;
mod text;
pub mod types;
pub mod usdcx;
mod usdcx_inspect;

pub use packages::{PackageFinding, PackagePolicy, PackageReport, TrustedPackage, TrustedPackages};
pub use synchronizer::Synchronizer;
pub use types::{
    BatchPayTarget, CheckMode, Coverage, ExpectedDvpTerms, ExpectedFee, ExpectedQuantity, HashCheck,
    InspectionResult, MulticallCall, OperationExpectation, RefusalKind,
    VerificationResult, VerifySetting, WouldRefuse,
};

use anyhow::Result;
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use tracing::{debug, error, warn};

/// How strictly the checks are enforced, the synchronizer the transaction must run on, and the
/// packages it may use. The hash check does not depend on it: a hash that does not match refuses
/// in every mode.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct VerifyMode {
    /// Every operation is strict and enforces every check (a linked agent).
    pub strict_all: bool,
    /// `[verify] mode` of an agent that is not linked.
    pub setting: VerifySetting,
    /// The agent's synchronizer. The default knows none, so it refuses every transaction.
    pub synchronizer: Synchronizer,
    /// The package pass: the release table and the operator's trusted packages
    /// (`[trusted_packages]`); the default trusts none besides the table.
    pub packages: PackagePolicy,
}

impl VerifyMode {
    /// The verification `--force` signs after a [`RefusalKind::forceable`] refusal: an agent
    /// that is not linked, its field checks only observed, on the same synchronizer. The hash
    /// must still match.
    pub fn forced(&self) -> VerifyMode {
        VerifyMode {
            strict_all: false,
            setting: VerifySetting::Observe,
            synchronizer: self.synchronizer.clone(),
            packages: self.packages.clone(),
        }
    }

    /// How `expectation`'s newer checks act: `strict_all` and a strict operation enforce
    /// whatever the setting; otherwise the setting decides.
    pub fn check_mode(&self, expectation: &OperationExpectation) -> CheckMode {
        if self.strict_all || expectation.is_strict() {
            return CheckMode::Enforce;
        }
        match self.setting {
            VerifySetting::Default => expectation.default_check_mode(),
            VerifySetting::Observe => CheckMode::Observe,
            VerifySetting::Enforce => CheckMode::Enforce,
        }
    }
}

/// Verify a prepared transaction and compute its hash, under [`VerifyMode::default`].
///
/// That mode knows no synchronizer, so the structural check refuses every transaction: an
/// agent verifies with [`verify_and_hash_with`] and its own synchronizer.
///
/// # Arguments
/// - `prepared_transaction_bytes`: Raw `PreparedTransaction` protobuf from server
/// - `server_hash_base64`: Server-provided hash (for comparison only, NEVER trusted)
/// - `hashing_scheme_version`: the scheme the server named, `"HASHING_SCHEME_VERSION_V2"` or
///   `"HASHING_SCHEME_VERSION_V3"` (or short, `"V2"` or `"V3"`); any other name computes no hash
/// - `expectation`: What the agent expects this transaction to do
///
/// # Returns
/// `VerificationResult` with the self-computed hash to sign; an error when the bytes do not decode.
///
/// # Behavior
/// - The structural checks and the inspector check the transaction against `expectation`
///   and refuse a mismatch
/// - Hasher computes the full 3-layer SHA-256 hash
/// - On hash match: returns computed hash (caller signs it — identical to server hash)
/// - On hash mismatch, or when no hash is computed: refuses ([`RefusalKind::Hash`]) for every
///   operation in every mode; `computed_hash` is then all zero and nothing may be signed
#[deprecated(
    note = "it knows no synchronizer, so it refuses every transaction: call `verify_and_hash_with` \
            with a `VerifyMode` that carries the agent's synchronizer"
)]
pub fn verify_and_hash(
    prepared_transaction_bytes: &[u8],
    server_hash_base64: &str,
    hashing_scheme_version: &str,
    expectation: &OperationExpectation,
    verbose: bool,
) -> Result<VerificationResult> {
    verify_and_hash_with(
        prepared_transaction_bytes,
        server_hash_base64,
        hashing_scheme_version,
        expectation,
        VerifyMode::default(),
        verbose,
    )
}

/// The rule every hash refusal states.
const HASH_RULE: &str = "only a self-computed hash equal to the server's is signed";

/// Why a transaction under hashing scheme V3 is not signed: no V3 transaction has been
/// captured to check the hasher against, only Canton's vectors.
const V3_NOT_SIGNED: &str = "hashing scheme V3 is not verified on a captured transaction yet";

/// [`verify_and_hash`] with an explicit [`VerifyMode`], which decides how the field checks act;
/// a mismatched or uncomputed hash refuses in every mode.
pub fn verify_and_hash_with(
    prepared_transaction_bytes: &[u8],
    server_hash_base64: &str,
    hashing_scheme_version: &str,
    expectation: &OperationExpectation,
    mode: VerifyMode,
    verbose: bool,
) -> Result<VerificationResult> {
    let coverage = expectation.coverage();
    let check = mode.check_mode(expectation);
    let mut warnings = Vec::new();
    let mut would_refuse = Vec::new();
    // A refused transaction is not hashed, so a refusal never leaves a hash to sign
    let refused_unhashed = || HashCheck::Uncomputed {
        reason: "the inspection refused the transaction".to_string(),
    };

    // Step 0: an operation whose fields no inspector checks is refused in every mode
    if coverage == Coverage::Unverified {
        return Ok(unverified_refusal(expectation));
    }

    // Step 1: the structure every transaction must have (a decode failure is an error)
    let prepared = inspector::decode_prepared(prepared_transaction_bytes)?;
    if let Err(reason) = structure::check(&prepared, expectation, &mode.synchronizer) {
        return Ok(VerificationResult {
            accepted: false,
            computed_hash: [0u8; 32],
            summary: format!("{} REJECTED: the transaction's structure is refused", expectation.name()),
            warnings: Vec::new(),
            rejection_reason: Some(reason),
            refusal: Some(RefusalKind::Structure),
            burn_holding_cids: Vec::new(),
            hash_check: HashCheck::Uncomputed { reason: "the structural checks refused the transaction".to_string() },
            coverage,
            would_refuse,
            packages: PackageReport::default(),
        });
    }

    // Step 1b: the package ids against the ids this release knows; in this release every rule
    // only reports ([`packages::RULE_MODES`]), and a rule that refuses refuses in every mode
    let packages = packages::check(&prepared, expectation, &mode.synchronizer, &mode.packages);
    if let Some(reason) = mode.packages.refusal(&packages) {
        return Ok(VerificationResult {
            accepted: false,
            computed_hash: [0u8; 32],
            summary: format!(
                "{} REJECTED: a package the transaction uses is refused",
                expectation.name()
            ),
            warnings: Vec::new(),
            rejection_reason: Some(reason),
            refusal: Some(RefusalKind::Structure),
            burn_holding_cids: Vec::new(),
            hash_check: HashCheck::Uncomputed {
                reason: "the package checks refused the transaction".to_string(),
            },
            coverage,
            would_refuse,
            packages,
        });
    }

    // Step 2: Inspect transaction fields against expectation
    let (inspection, observed, burn_holding_cids) =
        match usdcx_inspect::inspect(prepared_transaction_bytes, expectation)? {
            Some(usdcx) => {
                if verbose {
                    inspector::log_verbose(prepared_transaction_bytes, expectation);
                }
                (usdcx.result, Vec::new(), usdcx.burn_holding_cids)
            }
            None => {
                let (result, observed) =
                    inspector::inspect_observing(prepared_transaction_bytes, expectation, verbose)?;
                (result, observed, Vec::new())
            }
        };
    // A check that refuses in every mode
    if !inspection.accepted {
        return Ok(VerificationResult {
            accepted: false,
            computed_hash: [0u8; 32],
            summary: inspection.summary,
            warnings: inspection.warnings,
            rejection_reason: inspection.rejection_reason,
            refusal: Some(RefusalKind::Structure),
            burn_holding_cids: Vec::new(),
            hash_check: refused_unhashed(),
            coverage,
            would_refuse,
            packages,
        });
    }
    warnings.extend(inspection.warnings);
    // A failed check that refuses only under enforce; `--force` may pass it by verifying
    // again with the check observed ([`VerifyMode::forced`]), where the hash must still match
    if let Some(first) = observed.first() {
        if check == CheckMode::Enforce {
            return Ok(VerificationResult {
                accepted: false,
                computed_hash: [0u8; 32],
                summary: inspection.summary,
                warnings,
                rejection_reason: Some(first.clone()),
                refusal: Some(RefusalKind::Field),
                burn_holding_cids: Vec::new(),
                hash_check: refused_unhashed(),
                coverage,
                would_refuse,
                packages,
            });
        }
        for reason in observed {
            warn!("TX verification (observe): enforce would refuse: {reason}");
            would_refuse.push(WouldRefuse::Inspector(reason));
        }
    }

    // Step 3: Compute hash from PreparedTransaction (a decode failure is an error); V3 is
    // checked only against Canton's vectors so far, so nothing hashed under it is signed
    let computed = if matches!(hashing_scheme_version, "V3" | "HASHING_SCHEME_VERSION_V3") {
        Err(V3_NOT_SIGNED.to_string())
    } else {
        match hasher::decode_and_hash(prepared_transaction_bytes, hashing_scheme_version)? {
            Ok(hash) if hash != [0u8; 32] => Ok(hash),
            Ok(_) => Err("the computed hash is all zero".to_string()),
            Err(e) => {
                error!("TX HASH computation failed: {:#}", e);
                Err(format!("{e:#}"))
            }
        }
    };

    // Step 4: Compare with the server hash, which must be exactly 32 bytes of base64. The one
    // accepting return is here, with the computed hash equal to the server's.
    let server_hash_bytes = BASE64.decode(server_hash_base64).ok();
    let (hash_check, status, reason) = match computed {
        Ok(hash) if server_hash_bytes.as_deref() == Some(hash.as_slice()) => {
            debug!("TX HASH MATCH: {}", hex::encode(hash));
            return Ok(VerificationResult {
                accepted: true,
                computed_hash: hash,
                summary: format!("{}\nHash verified — MATCH.", inspection.summary),
                warnings,
                rejection_reason: None,
                refusal: None,
                burn_holding_cids,
                hash_check: HashCheck::Match,
                coverage,
                would_refuse,
                packages,
            });
        }
        Ok(hash) => {
            let server_hex = server_hash_bytes.as_deref().map(hex::encode).unwrap_or_default();
            let computed_hex = hex::encode(hash);
            let shown = if server_hash_bytes.is_some() { server_hex.as_str() } else { "(not base64)" };
            let why = format!("Hash mismatch: server={shown}, computed={computed_hex}");
            (HashCheck::Mismatch { server_hex, computed_hex }, "Hash MISMATCH.", why)
        }
        Err(reason) => {
            let why = format!("The transaction hash could not be computed: {reason}");
            (HashCheck::Uncomputed { reason }, "Hash computation failed.", why)
        }
    };
    Ok(VerificationResult {
        accepted: false,
        computed_hash: [0u8; 32],
        summary: format!("{}\n{status}", inspection.summary),
        warnings,
        rejection_reason: Some(format!("{reason}; {HASH_RULE}")),
        refusal: Some(RefusalKind::Hash),
        burn_holding_cids: Vec::new(),
        hash_check,
        coverage,
        would_refuse,
        packages,
    })
}

/// The refusal of an operation whose fields no inspector checks ([`Coverage::Unverified`]): in
/// every mode, before anything is read or hashed, and never forceable.
fn unverified_refusal(expectation: &OperationExpectation) -> VerificationResult {
    let reason = format!(
        "{} is not verified: no inspector checks its fields, so it is never signed",
        expectation.name()
    );
    VerificationResult {
        accepted: false,
        computed_hash: [0u8; 32],
        summary: format!("{} REJECTED: unverified operation", expectation.name()),
        warnings: Vec::new(),
        rejection_reason: Some(reason),
        refusal: Some(RefusalKind::Unverified),
        burn_holding_cids: Vec::new(),
        hash_check: HashCheck::Uncomputed { reason: "the operation is not verified".to_string() },
        coverage: Coverage::Unverified,
        would_refuse: Vec::new(),
        packages: PackageReport::default(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::decode::canton_proto::com::daml::ledger::api::v2::interactive::PreparedTransaction;
    use crate::test_support::*;
    use std::collections::BTreeSet;

    const P: &str = "alice::1220aa";
    const Q: &str = "bob::1220bb";
    const SETTINGS: [VerifySetting; 3] = [VerifySetting::Default, VerifySetting::Observe, VerifySetting::Enforce];

    fn unlinked(setting: VerifySetting) -> VerifyMode {
        mode(false, setting)
    }

    /// A linked agent.
    fn strict() -> VerifyMode {
        mode(true, VerifySetting::Default)
    }

    /// A captured CLI transfer, moved onto the fixtures' synchronizer: an operation whose
    /// fields are checked, and observed first.
    fn transfer_cc() -> (PreparedTransaction, OperationExpectation) {
        use prost::Message;
        let line = include_str!("../tests/fixtures/devnet-20261124/transfer_cc.jsonl").lines().nth(1).unwrap();
        let raw: serde_json::Value = serde_json::from_str(line).unwrap();
        let bytes = BASE64.decode(raw["prepared_transaction"].as_str().unwrap()).unwrap();
        let exp = serde_json::from_value(raw["expectation"].clone()).unwrap();
        let mut p = PreparedTransaction::decode(bytes.as_slice()).unwrap();
        p.metadata.as_mut().unwrap().synchronizer_id = SYNC.into();
        (p, exp)
    }

    /// A proposal archive: an operation whose checks all refuse in every mode.
    fn archive() -> (PreparedTransaction, OperationExpectation) {
        let mut ex = exercise("DvpProposal_Cancel", &[P], vec![]);
        ex.template_id = Some(ident("Utility.Settlement.App.V1.Model.Dvp", "DvpProposal"));
        ex.contract_id = "00cd".into();
        let p = prepared(&["0"], vec![exercise_node("0", ex)], vec![seed(0, 1)], &[P]);
        (p, OperationExpectation::CancelDvpProposal { party: P.into(), dvp_proposal_cid: "00cd".into() })
    }

    fn unseeded(mut p: PreparedTransaction) -> PreparedTransaction {
        p.transaction.as_mut().unwrap().node_seeds.clear();
        p
    }

    fn verify(bytes: &[u8], server: &[u8], exp: &OperationExpectation, mode: VerifyMode) -> VerificationResult {
        verify_and_hash_with(bytes, &BASE64.encode(server), "V2", exp, mode, false).unwrap()
    }

    fn mismatch(server: &[u8], computed: [u8; 32]) -> HashCheck {
        HashCheck::Mismatch { server_hex: hex::encode(server), computed_hex: hex::encode(computed) }
    }

    /// An agent that is not linked under each setting, and a linked one under each.
    fn every_mode() -> Vec<VerifyMode> {
        [false, true].into_iter().flat_map(|strict_all| SETTINGS.map(|setting| mode(strict_all, setting))).collect()
    }

    /// Refused for its hash, with nothing to sign.
    #[track_caller]
    fn assert_hash_refused(r: &VerificationResult, what: &str) {
        assert!(!r.accepted, "{what}: {r:?}");
        assert_eq!(r.refusal, Some(RefusalKind::Hash), "{what}: {r:?}");
        assert_eq!(r.computed_hash, [0u8; 32], "{what}");
        let reason = r.rejection_reason.as_deref().unwrap_or_default();
        assert!(reason.ends_with(HASH_RULE), "{what}: {reason}");
    }

    // The server picks the scheme; a V3 hash has only Canton's vectors behind it
    #[test]
    fn a_transaction_hashed_under_v3_is_not_signed_even_with_its_own_hash() {
        let (p, exp) = transfer_cc();
        let bytes = encode(&p);
        let v3 = hasher::try_compute_hash(&bytes, "V3").unwrap();
        for scheme in ["V3", "HASHING_SCHEME_VERSION_V3"] {
            for mode in every_mode() {
                let r = verify_and_hash_with(&bytes, &BASE64.encode(v3), scheme, &exp, mode.clone(), false).unwrap();
                assert_hash_refused(&r, scheme);
                assert!(r.rejection_reason.as_deref().unwrap_or_default().contains(V3_NOT_SIGNED), "{r:?}");
            }
        }
    }

    #[test]
    fn every_mode_signs_a_matching_hash() {
        for (p, exp) in [transfer_cc(), archive()] {
            let bytes = encode(&p);
            let h = hasher::try_compute_hash(&bytes, "V2").unwrap();
            for mode in every_mode() {
                let r = verify(&bytes, &h, &exp, mode.clone());
                assert!(r.accepted && r.refusal.is_none(), "{mode:?}: {r:?}");
                assert_eq!((r.computed_hash, r.hash_check), (h, HashCheck::Match));
                assert!(r.summary.ends_with("Hash verified — MATCH."), "{}", r.summary);
            }
        }
    }

    #[test]
    fn the_default_mode_knows_no_synchronizer_and_signs_nothing() {
        assert_eq!(VerifyMode::default().synchronizer, Synchronizer::Unknown);
        for (p, exp) in [transfer_cc(), archive()] {
            let bytes = encode(&p);
            let h = hasher::try_compute_hash(&bytes, "V2").unwrap();
            #[allow(deprecated)]
            let r = verify_and_hash(&bytes, &BASE64.encode(h), "V2", &exp, false).unwrap();
            assert!(!r.accepted && r.refusal == Some(RefusalKind::Structure), "{r:?}");
            assert_eq!(r.computed_hash, [0u8; 32]);
            assert!(r.rejection_reason.unwrap().contains("the agent's synchronizer is not known"));
        }
    }

    #[test]
    fn every_mode_refuses_a_mismatched_hash() {
        for (p, exp) in [transfer_cc(), archive()] {
            assert!(!exp.is_strict());
            let bytes = encode(&p);
            let h = hasher::try_compute_hash(&bytes, "V2").unwrap();
            for mode in every_mode() {
                let r = verify(&bytes, &[7u8; 32], &exp, mode.clone());
                assert_hash_refused(&r, &format!("{mode:?} {exp:?}"));
                assert_eq!(r.hash_check, mismatch(&[7u8; 32], h));
                let reason = r.rejection_reason.as_deref().unwrap_or_default();
                assert!(reason.starts_with(&format!("Hash mismatch: server={}, computed={}", hex::encode([7u8; 32]), hex::encode(h))), "{reason}");
                assert!(r.summary.ends_with("Hash MISMATCH."), "{}", r.summary);
                assert!(r.would_refuse.is_empty() && r.burn_holding_cids.is_empty(), "{r:?}");
            }
        }
    }

    #[test]
    fn every_mode_refuses_an_uncomputed_hash() {
        for (p, exp) in [transfer_cc(), archive()] {
            let bytes = encode(&p);
            let h = hasher::try_compute_hash(&bytes, "V2").unwrap();
            let unseeded = encode(&unseeded(p));
            assert!(hasher::try_compute_hash(&unseeded, "V2").is_err());
            for mode in every_mode() {
                // The server's hash of the original bytes is no hash of these
                let r = verify(&unseeded, &h, &exp, mode.clone());
                assert_hash_refused(&r, &format!("{mode:?} {exp:?}"));
                assert!(matches!(r.hash_check, HashCheck::Uncomputed { .. }), "{:?}", r.hash_check);
                let reason = r.rejection_reason.unwrap();
                assert!(reason.starts_with("The transaction hash could not be computed: "), "{reason}");
                assert!(r.summary.ends_with("Hash computation failed."), "{}", r.summary);
                // A scheme the verifier does not recompute refuses even the hash the bytes have
                for scheme in ["HASHING_SCHEME_VERSION_V4", "HASHING_SCHEME_VERSION_UNSPECIFIED", "", "2", "v2", "V1"] {
                    let r = verify_and_hash_with(&bytes, &BASE64.encode(h), scheme, &exp, mode.clone(), false).unwrap();
                    assert_hash_refused(&r, scheme);
                    assert!(
                        matches!(&r.hash_check, HashCheck::Uncomputed { reason } if reason.contains("is not one the verifier recomputes")),
                        "{scheme}: {:?}",
                        r.hash_check
                    );
                }
            }
        }
    }

    #[test]
    fn bytes_without_a_transaction_to_hash_are_never_signed() {
        let (_, archived) = archive();
        let (_, transferred) = transfer_cc();
        for mode in every_mode() {
            for exp in [&archived, &transferred] {
                // Not a PreparedTransaction: an error, so nothing is signed
                let r = verify_and_hash_with(&[0xff, 0xff, 0xff], &BASE64.encode([7u8; 32]), "V2", exp, mode.clone(), false);
                assert!(r.is_err(), "{mode:?}: {r:?}");
                // An empty PreparedTransaction decodes, but has no transaction: its structure is refused
                let r = verify_and_hash_with(&[], &BASE64.encode([7u8; 32]), "V2", exp, mode.clone(), false).unwrap();
                assert!(!r.accepted && r.refusal == Some(RefusalKind::Structure), "{mode:?}: {r:?}");
                assert_eq!(r.computed_hash, [0u8; 32]);
                assert_eq!(r.rejection_reason.as_deref(), Some("the prepared transaction has no transaction"));
            }
        }
    }

    #[test]
    fn a_server_hash_that_is_not_32_bytes_of_base64_is_refused_in_every_mode() {
        use base64::engine::general_purpose::URL_SAFE_NO_PAD;
        let (p, exp) = transfer_cc();
        let bytes = encode(&p);
        let h = hasher::try_compute_hash(&bytes, "V2").unwrap();
        let short = BASE64.encode(&h[..31]);
        let long = BASE64.encode([h.as_slice(), &[0u8]].concat());
        let (as_hex, unpadded) = (hex::encode(h), URL_SAFE_NO_PAD.encode(h));
        let servers: [&str; 6] = [&short, &long, "", "not base64!", &as_hex, &unpadded];
        for mode in every_mode() {
            for server in servers {
                let r = verify_and_hash_with(&bytes, server, "V2", &exp, mode.clone(), false).unwrap();
                assert_hash_refused(&r, server);
                assert!(matches!(r.hash_check, HashCheck::Mismatch { .. }), "{server}: {:?}", r.hash_check);
            }
            let r = verify_and_hash_with(&bytes, "not base64!", "V2", &exp, mode.clone(), false).unwrap();
            assert!(matches!(&r.hash_check, HashCheck::Mismatch { server_hex, .. } if server_hex.is_empty()), "{:?}", r.hash_check);
            assert!(r.rejection_reason.unwrap().contains("server=(not base64)"));
            assert_eq!(verify_and_hash_with(&bytes, &short, "V2", &exp, mode, false).unwrap().hash_check, mismatch(&h[..31], h));
        }
    }

    #[test]
    fn an_inspection_refusal_records_no_hash() {
        let (p, _) = transfer_cc();
        let wrong = OperationExpectation::TransferCc {
            sender_party: P.into(),
            receiver_party: Q.into(),
            amount: "2".into(),
            command_id: "cmd".into(),
            dso_party: None,
        };
        let r = verify(&encode(&p), &[7u8; 32], &wrong, unlinked(VerifySetting::Default));
        assert!(!r.accepted);
        assert_eq!(r.refusal, Some(RefusalKind::Structure));
        assert_eq!(r.computed_hash, [0u8; 32]);
        assert!(matches!(r.hash_check, HashCheck::Uncomputed { .. }));
        assert_eq!(r.coverage, Coverage::Fields);
    }

    /// One index per variant; the match is exhaustive, so a new variant needs a new entry.
    fn variant(e: &OperationExpectation) -> usize {
        use OperationExpectation::*;
        match e {
            PayFee { .. } => 0,
            ProposeDvp { .. } => 1,
            AcceptDvp { .. } => 2,
            Allocate { .. } => 3,
            CancelDvpProposal { .. } => 4,
            RejectDvpProposal { .. } => 5,
            TransferCc { .. } => 6,
            PrepayTraffic { .. } => 7,
            RequestPreapproval { .. } => 8,
            RequestRecurringPrepaid { .. } => 9,
            RequestRecurringPayasyougo { .. } => 10,
            RequestUserService { .. } => 11,
            TransferCip56 { .. } => 12,
            AcceptCip56 { .. } => 13,
            SplitCc { .. } => 14,
            ExecuteMulticall { .. } => 15,
            AtomicDvpSettle { .. } => 16,
            IssueTickets { .. } => 17,
            SplitHoldings { .. } => 18,
            CreateAtomicDvpVenue { .. } => 19,
            UpdateVenueKey { .. } => 20,
            RetireVenue { .. } => 21,
            CancelTickets { .. } => 22,
            UsdcxRequestAgreement { .. } => 23,
            UsdcxMint { .. } => 24,
            UsdcxBurn { .. } => 25,
            UsdcxReclaimHolding { .. } => 26,
            UsdcxUpdatePreApproval { .. } => 27,
            UsdcxTerminateAgreement { .. } => 28,
            BatchPayCc { .. } => 29,
        }
    }
    const VARIANTS: usize = 30;

    /// One expectation of every operation.
    pub(crate) fn every_expectation() -> Vec<OperationExpectation> {
        use OperationExpectation::*;
        let s = || String::from("x");
        let net = || String::from("mainnet");
        vec![
            PayFee { sender_party: P.into(), fee_party: Q.into(), proposal_id: s(), fee_type: "dvp".into() },
            ProposeDvp { proposer: P.into(), counterparty: Q.into(), proposal_id: s(), synchronizer_id: s(), terms: None },
            AcceptDvp {
                acceptor: P.into(),
                proposal_id: s(),
                dvp_proposal_cid: s(),
                expected_delivery_amount: "1".into(),
                expected_payment_amount: "1".into(),
                expected_delivery_instrument_id: s(),
                expected_delivery_instrument_admin: s(),
                expected_payment_instrument_id: s(),
                expected_payment_instrument_admin: s(),
                terms: None,
            },
            Allocate { party: P.into(), proposal_id: s(), dvp_cid: s(), terms: None, settlement_operator: None },
            CancelDvpProposal { party: P.into(), dvp_proposal_cid: s() },
            RejectDvpProposal { party: P.into(), dvp_proposal_cid: s() },
            TransferCc { sender_party: P.into(), receiver_party: Q.into(), amount: "1".into(), command_id: s(), dso_party: None },
            PrepayTraffic { sender_party: P.into(), amount: "1".into(), command_id: s(), receiver_party: None, dso_party: None },
            RequestPreapproval { party: P.into(), operator: None, instrument_admin: None },
            RequestRecurringPrepaid { party: P.into(), app_party: Q.into(), amount: "1".into(), limit: None, locked_amount: None, lock_days: None },
            RequestRecurringPayasyougo { party: P.into(), app_party: Q.into(), amount: "1".into() },
            RequestUserService { party: P.into() },
            TransferCip56 {
                sender_party: P.into(),
                receiver_party: Q.into(),
                instrument_id: s(),
                instrument_admin: s(),
                amount: "1".into(),
                command_id: None,
                input_holding_cids: vec![],
            },
            AcceptCip56 { receiver_party: P.into(), contract_id: s() },
            SplitCc { party: P.into(), output_amounts: vec!["1".into()], amulet_cids: vec![], dso_party: None },
            ExecuteMulticall { party: P.into(), op_count: 1, terms: None, calls: vec![], holding_cids: vec![], settlement_operator: None },
            BatchPayCc {
                party: P.into(),
                targets: vec![BatchPayTarget { receiver: Q.into(), amount: "1".into() }],
                holding_cids: vec![],
                dso_party: None,
            },
            AtomicDvpSettle {
                user_party: P.into(),
                venue_cid: s(),
                template_id: s(),
                quote_id: s(),
                ticket_id: s(),
                ticket_cid: None,
                side: "Buy".into(),
                base_amount: "1".into(),
                quote_amount: "1".into(),
                lp_party: Q.into(),
                base_instrument_id: s(),
                base_instrument_admin: s(),
                quote_instrument_id: s(),
                quote_instrument_admin: s(),
                valid_until_micros: 0,
                lp_input_holding_cids: vec![],
                user_input_holding_cids: vec![],
                expected_fees: vec![],
                fee_party: None,
            },
            IssueTickets { lp_party: P.into(), ticket_count: 1 },
            SplitHoldings { lp_party: P.into(), instrument_id: s(), split_count: 1, input_cids: vec![] },
            CreateAtomicDvpVenue { lp_party: P.into(), pair_name: s(), quote_public_key_spki_hex: s() },
            UpdateVenueKey { lp_party: P.into(), venue_cid: s(), new_key_spki_hex: s() },
            RetireVenue { lp_party: P.into(), venue_cid: s() },
            CancelTickets { lp_party: P.into(), ticket_count: 1 },
            UsdcxRequestAgreement { party: P.into(), network: net(), pre_approval: false, command_id: s() },
            UsdcxMint { party: P.into(), network: net(), deposit_attestation_cid: s(), command_id: s() },
            UsdcxBurn {
                party: P.into(),
                network: net(),
                amount: "1".into(),
                destination_recipient: s(),
                request_id: s(),
                command_id: s(),
            },
            UsdcxReclaimHolding { party: P.into(), network: net(), revoked_withdraw_attestation_cid: s(), command_id: s() },
            UsdcxUpdatePreApproval { party: P.into(), network: net(), pre_approval: true },
            UsdcxTerminateAgreement { party: P.into(), network: net(), reason: s() },
        ]
    }

    #[test]
    fn the_default_table_enforces_only_the_strict_operations() {
        use OperationExpectation::*;
        for exp in every_expectation() {
            let expected = if exp.is_strict() { CheckMode::Enforce } else { CheckMode::Observe };
            assert_eq!(exp.default_check_mode(), expected, "{exp:?}");
            let strict_today = matches!(exp, AcceptDvp { .. }) || exp.is_usdcx();
            assert_eq!(exp.default_check_mode() == CheckMode::Enforce, strict_today, "{exp:?}");
        }
        let (_, transfer) = transfer_cc();
        assert_eq!(transfer.default_check_mode(), CheckMode::Observe, "a newly checked operation observes first");
    }

    #[test]
    fn the_setting_picks_the_check_mode_and_a_linked_agent_always_enforces() {
        for exp in every_expectation() {
            let strict = exp.is_strict();
            let pick = |setting| unlinked(setting).check_mode(&exp);
            assert_eq!(pick(VerifySetting::Default), exp.default_check_mode(), "{exp:?}");
            let observe = if strict { CheckMode::Enforce } else { CheckMode::Observe };
            assert_eq!(pick(VerifySetting::Observe), observe, "observe never weakens {exp:?}");
            assert_eq!(pick(VerifySetting::Enforce), CheckMode::Enforce, "{exp:?}");
            for setting in SETTINGS {
                assert_eq!(mode(true, setting).check_mode(&exp), CheckMode::Enforce, "{setting:?} {exp:?}");
            }
        }
        let default = VerifyMode::default();
        assert!(!default.strict_all && default.setting == VerifySetting::Default, "{default:?}");
    }

    /// The captured transfer, expected under another command id: a field check that observes first.
    fn transfer_cc_under_another_command_id() -> (Vec<u8>, OperationExpectation) {
        let (p, mut exp) = transfer_cc();
        if let OperationExpectation::TransferCc { command_id, .. } = &mut exp {
            command_id.push_str("-other");
        }
        (encode(&p), exp)
    }

    #[test]
    fn an_enforced_field_check_refuses_unhashed_and_a_forced_verification_still_needs_the_hash() {
        let (bytes, exp) = transfer_cc_under_another_command_id();
        assert_eq!(exp.coverage(), Coverage::Fields);
        let h = hasher::try_compute_hash(&bytes, "V2").unwrap();
        for mode in [unlinked(VerifySetting::Enforce), strict()] {
            let r = verify(&bytes, &h, &exp, mode.clone());
            assert!(!r.accepted && r.refusal == Some(RefusalKind::Field), "{mode:?}: {r:?}");
            assert!(r.rejection_reason.as_deref().is_some_and(|w| w.starts_with("command id ")), "{r:?}");
            // A refusal leaves nothing to sign
            assert_eq!(r.computed_hash, [0u8; 32]);
            assert!(matches!(r.hash_check, HashCheck::Uncomputed { .. }), "{:?}", r.hash_check);
            assert!(r.would_refuse.is_empty() && r.burn_holding_cids.is_empty(), "{r:?}");
        }
        // What `--force` signs: the transaction verified again with the check observed, its hash matched
        let forced_mode = unlinked(VerifySetting::Enforce).forced();
        assert_eq!(
            forced_mode,
            VerifyMode {
                strict_all: false,
                setting: VerifySetting::Observe,
                synchronizer: sync(),
                packages: PackagePolicy::default()
            }
        );
        assert_eq!(forced_mode.check_mode(&exp), CheckMode::Observe);
        let forced = verify(&bytes, &h, &exp, forced_mode.clone());
        assert!(forced.accepted && forced.refusal.is_none(), "{forced:?}");
        assert_eq!((forced.computed_hash, &forced.hash_check), (h, &HashCheck::Match));
        assert!(
            matches!(forced.would_refuse.as_slice(), [WouldRefuse::Inspector(text)] if text.starts_with("command id ")),
            "{:?}",
            forced.would_refuse
        );
        assert_hash_refused(&verify(&bytes, &[7u8; 32], &exp, forced_mode.clone()), "forced, mismatched");
        assert_hash_refused(&verify(&encode(&unseeded(transfer_cc().0)), &h, &exp, forced_mode.clone()), "forced, unseeded");
        // A strict operation's checks enforce even then
        for exp in every_expectation().iter().filter(|e| e.is_strict()) {
            assert_eq!(forced_mode.check_mode(exp), CheckMode::Enforce, "{exp:?}");
        }
    }

    #[test]
    fn an_observed_field_check_signs_only_a_matching_hash() {
        let (bytes, exp) = transfer_cc_under_another_command_id();
        let h = hasher::try_compute_hash(&bytes, "V2").unwrap();
        for setting in [VerifySetting::Default, VerifySetting::Observe] {
            let r = verify(&bytes, &h, &exp, unlinked(setting));
            assert!(r.accepted && r.refusal.is_none() && r.rejection_reason.is_none(), "{setting:?}: {r:?}");
            assert_eq!((r.computed_hash, r.hash_check), (h, HashCheck::Match));
            assert!(
                matches!(r.would_refuse.as_slice(), [WouldRefuse::Inspector(text)] if text.starts_with("command id ")),
                "{setting:?}: {:?}",
                r.would_refuse
            );
            // Observing a field check never extends to the hash
            let r = verify(&bytes, &[7u8; 32], &exp, unlinked(setting));
            assert_hash_refused(&r, &format!("{setting:?}"));
            assert_eq!(r.hash_check, mismatch(&[7u8; 32], h));
            assert!(matches!(r.would_refuse.as_slice(), [WouldRefuse::Inspector(_)]), "{:?}", r.would_refuse);
            let r = verify(&encode(&unseeded(transfer_cc().0)), &h, &exp, unlinked(setting));
            assert_hash_refused(&r, &format!("{setting:?} unseeded"));
        }
    }

    #[test]
    fn an_unverified_operation_is_refused_in_every_mode_and_never_forced() {
        // PayFee alone is unverified: no server builds it any more
        let unverified: Vec<_> = every_expectation().into_iter().filter(|e| e.coverage() == Coverage::Unverified).collect();
        assert!(matches!(unverified.as_slice(), [OperationExpectation::PayFee { .. }]), "{unverified:?}");
        // Refused before anything is read, whatever the transaction and its hash
        let (p, _) = archive();
        let bytes = encode(&p);
        let h = hasher::try_compute_hash(&bytes, "V2").unwrap();
        for exp in &unverified {
            for mode in every_mode().into_iter().chain([unlinked(VerifySetting::Default).forced()]) {
                for (body, server) in [(bytes.as_slice(), h), (&[0xffu8, 0xff][..], [7u8; 32])] {
                    let r = verify_and_hash_with(body, &BASE64.encode(server), "V2", exp, mode.clone(), false).unwrap();
                    assert!(!r.accepted && r.computed_hash == [0u8; 32], "{mode:?}: {r:?}");
                    assert_eq!((r.refusal, r.coverage), (Some(RefusalKind::Unverified), Coverage::Unverified), "{mode:?}");
                    assert_eq!(r.rejection_reason.as_deref(), Some("PayFee is not verified: no inspector checks its fields, so it is never signed"));
                }
            }
        }
        for exp in every_expectation() {
            let r = unverified_refusal(&exp);
            assert!(!r.accepted && r.computed_hash == [0u8; 32], "{exp:?}");
            assert_eq!((r.refusal, r.coverage), (Some(RefusalKind::Unverified), Coverage::Unverified));
            assert!(matches!(r.hash_check, HashCheck::Uncomputed { .. }), "{:?}", r.hash_check);
            assert!(r.rejection_reason.unwrap().contains("is not verified"));
            assert!(!RefusalKind::Unverified.forceable(&exp), "{exp:?}");
        }
    }

    #[test]
    fn a_linked_agent_refuses_an_unmatched_hash_whatever_the_setting() {
        for (p, exp) in [transfer_cc(), archive()] {
            let bytes = encode(&p);
            for setting in SETTINGS {
                let r = verify(&bytes, &[7u8; 32], &exp, mode(true, setting));
                assert_hash_refused(&r, &format!("{setting:?} {exp:?}"));
                assert!(r.would_refuse.is_empty(), "{setting:?} {exp:?}");
                let r = verify(&encode(&unseeded(p.clone())), &[7u8; 32], &exp, mode(true, setting));
                assert_hash_refused(&r, &format!("{setting:?} {exp:?} unseeded"));
            }
        }
    }

    #[test]
    fn an_inspection_refusal_refuses_in_every_setting() {
        let (p, _) = transfer_cc();
        let wrong = OperationExpectation::TransferCc {
            sender_party: P.into(),
            receiver_party: Q.into(),
            amount: "2".into(),
            command_id: "cmd".into(),
            dso_party: None,
        };
        let bytes = encode(&p);
        let h = hasher::try_compute_hash(&bytes, "V2").unwrap();
        for mode in every_mode() {
            let r = verify(&bytes, &h, &wrong, mode.clone());
            assert!(!r.accepted && r.rejection_reason.is_some(), "{mode:?}");
            assert_eq!((r.refusal, r.computed_hash), (Some(RefusalKind::Structure), [0u8; 32]), "{mode:?}");
            assert!(r.would_refuse.is_empty());
        }
    }

    #[test]
    fn no_operation_signs_a_hash_that_does_not_match_in_any_mode() {
        let all = every_expectation();
        assert_eq!(all.len(), VARIANTS);
        let (p, archived) = archive();
        let bytes = encode(&p);
        let h = hasher::try_compute_hash(&bytes, "V2").unwrap();
        let unseeded = encode(&unseeded(p));
        let mut hashed = BTreeSet::new();
        for exp in all.iter().chain([&archived]) {
            for mode in every_mode().into_iter().chain([unlinked(VerifySetting::Default).forced()]) {
                // With its own hash, this transaction is accepted, refused by a check, or an error
                let matched = verify_and_hash_with(&bytes, &BASE64.encode(h), "V2", exp, mode.clone(), false);
                let accepted = matches!(&matched, Ok(r) if r.accepted);
                if accepted && mode == unlinked(VerifySetting::Default) {
                    hashed.insert(variant(exp));
                }
                for (body, server, what) in [(&bytes, [7u8; 32], "mismatch"), (&unseeded, h, "uncomputed")] {
                    let what = format!("{what} {mode:?} {exp:?}");
                    match verify_and_hash_with(body, &BASE64.encode(server), "V2", exp, mode.clone(), false) {
                        Err(e) => assert!(!accepted, "{what}: {e:#}"),
                        Ok(r) if accepted => assert_hash_refused(&r, &what),
                        Ok(r) => {
                            assert!(!r.accepted && r.computed_hash == [0u8; 32], "{what}: {r:?}");
                            assert!(r.refusal.is_some(), "{what}: {r:?}");
                        }
                    }
                }
            }
        }
        // Only the archive's own expectation takes this transaction to the hash comparison: every
        // other one refuses its structure or fields. `structure::tests` takes every kind there
        // with a transaction of its own.
        assert_eq!(hashed, BTreeSet::from([variant(&archived)]));
    }

    #[test]
    fn only_a_field_refusal_of_an_operation_that_is_not_strict_may_be_forced() {
        use RefusalKind::*;
        for exp in every_expectation() {
            for kind in [Hash, Structure, Unverified] {
                assert!(!kind.forceable(&exp), "{kind:?} {exp:?}");
            }
            assert_eq!(Field.forceable(&exp), !exp.is_strict(), "{exp:?}");
        }
        let strict: Vec<_> = every_expectation().into_iter().filter(OperationExpectation::is_strict).collect();
        assert_eq!(strict.len(), 7, "AcceptDvp and the six USDCx operations: {strict:?}");
    }

    #[test]
    fn every_operation_but_the_retired_pay_fee_has_an_inspector() {
        let all = every_expectation();
        let indices: BTreeSet<usize> = all.iter().map(variant).collect();
        assert_eq!((all.len(), indices.len()), (VARIANTS, VARIANTS), "one expectation per variant");
        let (p, _) = archive();
        let bytes = encode(&p);
        for exp in all.iter().filter(|e| !matches!(e, OperationExpectation::PayFee { .. })) {
            assert_eq!(exp.coverage(), Coverage::Fields, "{exp:?}");
            if let Ok(r) = inspector::inspect(&bytes, exp, false) {
                assert!(!r.summary.contains("[STUB]") && !r.summary.contains("not verified"), "{exp:?}: {}", r.summary);
            }
            let r = verify_and_hash_with(&bytes, "", "V2", exp, unlinked(VerifySetting::Default), false);
            if let Ok(r) = r {
                assert_eq!(r.coverage, Coverage::Fields, "{exp:?}");
            }
        }
    }
}
