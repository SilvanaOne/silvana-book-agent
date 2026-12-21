//! A differential oracle for the agent's transaction hasher.
//!
//! The agent recomputes the hash of a prepared transaction with `tx-verifier`
//! (`tx_verifier::hasher`, over the hasher it vendors from canton-rust-sdk) before it
//! signs. This crate runs the same bytes through `canton-ledger` from crates.io as well,
//! and compares the two answers: the same hash, or both refusing.
//!
//! - [`answers`]: both hashers on one prepared transaction;
//! - [`generate`]: deterministic prepared transactions, valid and not;
//! - [`replay`]: captured records, hashed by both and compared with the server's hash,
//!   tallied per operation kind (`hash-oracle replay <dir>`).

use canton_ledger::proto::interactive::{
    HashingSchemeVersion, PreparedTransaction as UpstreamPrepared,
};
use prost::Message as _;
use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::PreparedTransaction as AgentPrepared;

pub mod generate;
pub mod replay;

/// One hasher's answer for one prepared transaction.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// The hash it computed.
    Hash([u8; 32]),
    /// It computed none: a scheme it does not implement, or a transaction the scheme does
    /// not cover or that is not self-consistent.
    Refused,
    /// The bytes are not a prepared transaction.
    Undecodable,
}

/// Both hashers' answers for the same bytes and scheme.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Answers {
    /// `tx_verifier::hasher`, as the agent calls it.
    pub agent: Answer,
    /// `canton_ledger::hashing`, from crates.io.
    pub upstream: Answer,
    /// The agent refuses the transaction's tree before hashing it.
    pub agent_tree_refused: bool,
}

impl Answers {
    /// The same hash, or the same refusal; or the agent refusing a tree that upstream hashes,
    /// since the agent checks the tree before it hashes.
    pub fn agree(&self) -> bool {
        self.agent == self.upstream || (self.agent == Answer::Refused && self.agent_tree_refused)
    }
}

/// The scheme `name` names, as the Ledger API spells it (`HASHING_SCHEME_VERSION_V2`) or
/// short (`V2`); `None` for any other name.
pub fn scheme(name: &str) -> Option<HashingSchemeVersion> {
    HashingSchemeVersion::from_str_name(name)
        .or_else(|| HashingSchemeVersion::from_str_name(&format!("HASHING_SCHEME_VERSION_{name}")))
}

/// The agent's answer: `tx_verifier::hasher::try_compute_hash`.
pub fn agent(bytes: &[u8], scheme_name: &str) -> Answer {
    if AgentPrepared::decode(bytes).is_err() {
        return Answer::Undecodable;
    }
    match tx_verifier::hasher::try_compute_hash(bytes, scheme_name) {
        Ok(hash) => Answer::Hash(hash),
        Err(_) => Answer::Refused,
    }
}

/// The vendored hasher on its own, without the agent's tree check: Canton's hashing vectors
/// put nodes under two parents, which no transaction does.
pub fn vendored(bytes: &[u8], scheme_name: &str) -> Answer {
    use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2::interactive::HashingSchemeVersion as Version;
    let Ok(prepared) = AgentPrepared::decode(bytes) else {
        return Answer::Undecodable;
    };
    let version = match scheme(scheme_name) {
        Some(HashingSchemeVersion::V2) => Version::V2,
        Some(HashingSchemeVersion::V3) => Version::V3,
        _ => return Answer::Refused,
    };
    match tx_verifier::canton_hashing::hash_prepared_transaction(&prepared, version) {
        Ok(hash) => Answer::Hash(hash),
        Err(_) => Answer::Refused,
    }
}

/// canton-ledger's answer: `canton_ledger::hashing::hash_prepared_transaction`.
pub fn upstream(bytes: &[u8], scheme_name: &str) -> Answer {
    let Ok(prepared) = UpstreamPrepared::decode(bytes) else {
        return Answer::Undecodable;
    };
    let Some(version) = scheme(scheme_name) else {
        return Answer::Refused;
    };
    match canton_ledger::hashing::hash_prepared_transaction(&prepared, version) {
        Ok(hash) => Answer::Hash(hash),
        Err(_) => Answer::Refused,
    }
}

/// Both answers for `bytes` under the scheme named `scheme_name`.
pub fn answers(bytes: &[u8], scheme_name: &str) -> Answers {
    Answers {
        agent: agent(bytes, scheme_name),
        upstream: upstream(bytes, scheme_name),
        agent_tree_refused: tx_verifier::hasher::tree_refusal(bytes).is_some(),
    }
}
