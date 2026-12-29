//! Canonical encoding and verification of agent control documents.

#![forbid(unsafe_code)]
#![cfg_attr(test, allow(clippy::string_slice, clippy::disallowed_methods, reason = "a test that fails only stops the test"))]
#![cfg_attr(
    not(test),
    allow(renamed_and_removed_lints),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::unchecked_duration_subtraction,
        clippy::arithmetic_side_effects,
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_methods
    ),
    warn(renamed_and_removed_lints)
)]

pub mod binding;
pub mod builder;
pub mod canon;
pub mod challenge;
pub mod command;
pub mod controller;
pub mod entry;
pub mod error;
#[cfg(any(feature = "facts", test))]
pub mod facts_map;
pub mod head;
pub mod json;
pub mod link;
pub mod log;
pub mod party;
pub mod policy;
pub mod proof;
pub mod read_session;
pub mod receipt;
pub mod sig;
pub mod signable;
pub mod state;

#[cfg(test)]
pub(crate) mod testkit;
#[cfg(test)]
mod vectors;

pub use binding::{
    BURN_CHOICE, BURN_TEMPLATE, BindingError, RootExercise, canton_coin, check_command_id,
    check_directed_roots,
};
pub use builder::{BuildError, EntryBuilder, PendingEntry};
pub use canon::codes::{format_invite_code, format_link_code, parse_link_code, split_invite_code};
pub use challenge::{
    CHALLENGE_CLOCK_SKEW_SECS, CheckedChallenge, ControllerChallenge, ExpectedChallenge,
    MAX_CHALLENGE_BYTES, MAX_CHALLENGE_SECS, check_challenge, verify_challenge_proof,
};
pub use command::{
    BURN_REQUEST_DOMAIN, CANTON_COMMAND_PREFIX, Command, CommandKind, CommandOp, SwapRequest,
    USDCX_MAX_DECIMALS, VerifiedCommand, burn_intent_of, burn_request_id, burn_request_matches,
    burn_terms_ok, check_swap_bounds, check_swap_lp, command_matches, swap_lp_allowed,
    swap_request_matches, verify_command,
};
#[cfg(feature = "facts")]
pub use facts_map::{
    BindingRefusal, DirectedTx, authorize_directed_swap, authorize_directed_transfer,
    authorize_directed_usdcx_burn, burn_intent, delivery_of, settle_terms, swap_intent,
    transfer_intent,
};
/// The facts reader the binding takes; name its types through here to get the same crate.
#[cfg(feature = "facts")]
pub use tx_verifier;
pub use head::HeadClaim;
pub use read_session::{
    READ_REQUEST_WINDOW_MS, ReadRequest, ReadSessionRequest, SessionId, VerifiedReadSession,
    verify_read_request, verify_read_session,
};
pub use receipt::{
    AnyReceipt, BurnReceipt, BurnResult, CodeSource, MAX_RECEIPT_V3_BYTES, Receipt, ReceiptOutcome,
    ReceiptSubject, SwapReceipt, SwapResult,
};
pub use canon::time::UtcTime;
pub use canon::values::{
    Amount, Commitment, EthAddress, Hash32, InstrumentId, InstrumentRef, Label, MarketId, Network,
    Nonce16, Origin, OwnerAccount, PackageId, RpId, Sig64, Text, Token, Uuid7,
};
pub use controller::{
    BackupPolicy, Capability, CapabilitySet, ControllerDescriptor, ControllerId, ControllerKey,
    ControllerType, WebAuthnKey, controller_id_for, fingerprint,
};
pub use entry::{EntryBody, EntryKind, LogEntry, RotateAgentKeyBody, SignedEntry};
pub use error::{
    CanonError, CanonErrorKind, ChallengeError, CodeError, CommandError, CommandFailure, LinkError,
    LogError, LogErrorKind, PolicyError, ProofError, ReadSessionError, ReplayError,
    ReplayErrorKind, SignatureError, SignedDocError, ValueError, ValueKind, WebAuthnError,
};
pub use link::{LinkDescriptor, LinkPurpose, RpPolicy, commitment_of, verify_link_descriptor};
pub use log::{
    ForkEvidence, HeadCheck, HeadRef, LogComparison, MAX_LOG_ENTRIES, VerifiedLog, check_head,
    compare_logs, decode_entries, is_root_signed, verify_extension, verify_log,
};
pub use party::{
    AgentKey, COMPOSITE_P384_MLDSA65_KEY_LEN, MAX_AGENT_SIGNATURE_BYTES,
    MAX_COMPOSITE_ROTATION_SIGNATURE_BYTES, MAX_COMPOSITE_SIGNATURE_BYTES,
    MIN_COMPOSITE_SIGNATURE_BYTES, PartyId, decentralized_namespace,
    encode_composite_rotation_signature, encode_composite_signature, namespace_for_key,
    verify_party_key,
};
pub use policy::eval::{
    Delivery, DirectedAuthorization, DirectedRefusal, Leg, SettleFee, SettleTerms,
    TRAFFIC_PURCHASE_MEMO_PREFIX, authorize_directed, class_of, is_traffic_purchase_memo,
};
pub use policy::widening::required_delay_secs;
pub use policy::{
    CommandScope, Coverage, DEFAULT_LINKED_RULES, Decision, EvalContext, Flow, Intent,
    MAX_PACKAGES, MAX_POLICY_BYTES, MAX_SCOPE_COMMANDS, MAX_SCOPE_LPS, MAX_SCOPE_PAIRS, MAX_SCOPES,
    OperationClass, OperationKind, PlatformParties, PolicyDocument, ReasonCode, Recipient, Rules,
    ScopePair, UsageBucket, UsageDelta, UsageRecord, UsageTotals, VerifiedPolicy, Widening,
    check_packages, class_is_limited, command_allowed, describe_rules, evaluate,
    expected_effective_at, precheck, precheck_intent, scope_of, scopes_widen,
    verify_policy_submission, widening,
};
pub use proof::{ControllerProof, ProofEnvelope, ProofOutcome, ProofType, verify_controller_proof};
pub use sig::ed25519::{parse_ed25519_public_key, verify_ed25519_strict};
pub use sig::mldsa65::{
    ML_DSA_65_RAW_PK_LEN, ML_DSA_65_SIGNATURE_LEN, ML_DSA_65_SPKI_LEN, ML_DSA_65_SPKI_PREFIX,
    MlDsa65PublicKey, parse_ml_dsa_65_spki, verify_ml_dsa_65,
};
pub use sig::p256::{P256PublicKey, parse_p256_spki, verify_p256_p1363};
pub use sig::p384::{
    MAX_P384_DER_SIGNATURE, MIN_P384_DER_SIGNATURE, P384_SPKI_LEN, P384_SPKI_PREFIX, P384PublicKey,
    parse_p384_spki, verify_p384_der,
};
pub use sig::webauthn::{
    AssertionInfo, WebAuthnAssertion, WebAuthnParams, check_sign_count, verify_assertion,
};
pub use signable::{
    AgentSignable, SignablePurpose, sign_agent, sign_agent_composite_p384_mldsa65,
    sign_agent_composite_rotation, sign_agent_ml_dsa_65, sign_agent_p384,
};
pub use state::{
    AcceptedPolicy, ControlState, ControllerChange, ControllerRecord, EffectiveRules,
    MAX_AGENT_CONTROLLERS, MinimumRuleOutcome, PendingChange, PendingTarget, PolicyDocuments,
    controller_change_delay_secs, force_confirmation_phrase, minimum_rule, replay,
};

/// First-line scheme of a control log entry.
pub const SCHEME_CONTROL: &str = "silvana.agent.control.v1";
/// First-line scheme of a link descriptor.
pub const SCHEME_LINK: &str = "silvana.agent.link.v1";
/// First-line scheme of a policy document.
pub const SCHEME_POLICY: &str = "silvana.agent.policy.v1";
/// First-line scheme of a rules document: a policy's rules alone.
pub const SCHEME_RULES: &str = "silvana.agent.rules.v1";
/// First-line scheme of a command.
pub const SCHEME_COMMAND: &str = "silvana.agent.command.v1";
/// First-line scheme of a read-session request.
pub const SCHEME_READ_SESSION: &str = "silvana.agent.read-session.v1";
/// First-line scheme of a signed read request.
pub const SCHEME_READ_REQUEST: &str = "silvana.agent.read-request.v1";
/// First-line scheme of a receipt.
pub const SCHEME_RECEIPT: &str = "silvana.agent.receipt.v1";
/// First-line scheme of the receipt of an executed swap: v1 plus its result.
pub const SCHEME_RECEIPT_V2: &str = "silvana.agent.receipt.v2";
/// First-line scheme of the receipt of an executed burn: v1 plus its result.
pub const SCHEME_RECEIPT_V3: &str = "silvana.agent.receipt.v3";
/// First-line scheme of a head claim.
pub const SCHEME_HEAD: &str = "silvana.agent.control-head.v1";
/// First-line scheme of a controller proof envelope.
pub const SCHEME_PROOF: &str = "silvana.agent.proof.v1";
/// First-line scheme of a controller sign-in challenge.
pub const SCHEME_CONTROLLER_CHALLENGE: &str = "silvana.agent.controller-challenge.v1";
/// Domain prefix hashed in front of a controller's type and key.
pub const CONTROLLER_ID_DOMAIN: &str = "silvana.agent.controller-id.v1\n";

/// Smallest encoded document, in bytes.
pub const MIN_DOCUMENT_BYTES: usize = 64;
/// Largest link descriptor, in bytes.
pub const MAX_LINK_BYTES: usize = 3584;
/// Largest invite link descriptor, in bytes: fixed at 3392 for backward compatibility
/// (historically `4096` minus P-384 `link` entry overhead `449` and longest party id `255`);
/// fits every supported key spec including ML-DSA-65 and composite keys under `MAX_ENTRY_BYTES` (24576).
pub const MAX_INVITE_DESCRIPTOR_BYTES: usize = 3392;
/// Largest proof envelope, in bytes.
pub const MAX_PROOF_BYTES: usize = 4096;
/// Largest control log entry, in bytes (fits 8376-hex composite P-384+ML-DSA-65 `agent_key` + `new_agent_key` or `MAX_PROOF_BYTES`).
pub const MAX_ENTRY_BYTES: usize = 24_576;

/// Most log entries in one upload request.
pub const MAX_APPEND_ENTRIES: usize = 64;
/// Most policy documents in one upload request.
pub const MAX_APPEND_DOCUMENTS: usize = 16;
/// JWT audience prefix of control-service tokens; the network name follows.
pub const CONTROL_TOKEN_AUDIENCE_PREFIX: &str = "silvana.agent.control.";
/// Control-service refusal codes the server repeats for the same upload bytes.
pub const DEFINITE_UPLOAD_REFUSALS: [u16; 6] = [4084, 4085, 4089, 4090, 4091, 4092];
/// How old an [`is_root_signed`] entry may be when the control service receives it.
pub const ROOT_SIGNED_ENTRY_MAX_AGE_SECS: u64 = 86_400;
