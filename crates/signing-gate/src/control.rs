//! Checks on the control objects a party key signs: session certificates, log entries,
//! receipts and head claims.

use agent_control::{
    AgentKey, AnyReceipt, HeadClaim, HeadRef, LogEntry, Network, PartyId, SCHEME_CONTROL,
    SCHEME_HEAD, SCHEME_RECEIPT, SCHEME_RECEIPT_V2, SCHEME_RECEIPT_V3,
};
use anyhow::{Result, anyhow, bail, ensure};
use message_signing::PartyPublicKey;
use message_signing::agent_session::{
    CompositeSessionCert, SESSION_CLOCK_SKEW_SECS, SessionCert,
};

/// Most seconds a session certificate's `not_before` may lie ahead of the signer's clock.
pub const SESSION_NOT_BEFORE_LEAD_SECS: u64 = 60;

/// The party and network a control object must name.
#[derive(Clone, Copy, Debug)]
pub struct Scope<'a> {
    pub party: &'a PartyId,
    pub network: Network,
}

/// The party, network and accepted control head of a linked agent.
#[derive(Clone, Copy, Debug)]
pub struct Linked<'a> {
    pub party: &'a PartyId,
    pub network: Network,
    pub head: HeadRef,
}

impl Linked<'_> {
    pub fn scope(&self) -> Scope<'_> {
        Scope {
            party: self.party,
            network: self.network,
        }
    }
}

fn has_scheme(bytes: &[u8], scheme: &str) -> bool {
    bytes.starts_with(format!("scheme={scheme}\n").as_bytes())
}

/// A session certificate for `key` (`v1`, or `v2` for a composite key) whose `not_before`
/// lies within the clock skew of `now_secs`; with a scope, it names that party and network.
pub fn check_session_cert(
    canonical: &[u8],
    key: &AgentKey,
    scope: Option<Scope<'_>>,
    now_secs: u64,
) -> Result<()> {
    let (network, party_id, not_before) =
        if canonical.starts_with(b"scheme=silvana.agent-session.v2\n") {
            let cert = CompositeSessionCert::parse_canonical(canonical).map_err(|e| {
                anyhow!("signing refused: invalid composite session certificate: {e}")
            })?;
            let Some((_, _, op_p384, op_mldsa)) = key.composite_parts() else {
                bail!(
                    "signing refused: v2 composite session certificate requires a composite party key"
                );
            };
            let expected_op_p384 = PartyPublicKey::from_bytes(op_p384)
                .map_err(|e| anyhow!("signing refused: invalid composite P-384 key: {e}"))?;
            let expected_op_mldsa = PartyPublicKey::from_bytes(op_mldsa)
                .map_err(|e| anyhow!("signing refused: invalid composite ML-DSA-65 key: {e}"))?;
            ensure!(
                cert.op_p384_public_key == expected_op_p384
                    && cert.op_mldsa65_public_key == expected_op_mldsa,
                "signing refused: composite session certificate operational keys do not match this agent"
            );
            (cert.network, cert.party_id, cert.not_before)
        } else {
            let cert = SessionCert::parse_canonical(canonical)
                .map_err(|e| anyhow!("signing refused: invalid session certificate: {e}"))?;
            let expected_pk = match *key {
                AgentKey::Ed25519(raw) => PartyPublicKey::Ed25519(raw),
                AgentKey::EcP384(spki) => PartyPublicKey::EcP384(spki),
                AgentKey::MlDsa65(spki) => PartyPublicKey::MlDsa65(spki),
                AgentKey::CompositeP384MlDsa65(_) => {
                    bail!(
                        "signing refused: composite party key requires silvana.agent-session.v2"
                    );
                }
            };
            ensure!(
                cert.party_public_key == expected_pk,
                "signing refused: session certificate is for another party key"
            );
            (cert.network, cert.party_id, cert.not_before)
        };
    if let Some(scope) = scope {
        ensure!(
            network == scope.network.as_str() && party_id == scope.party.as_str(),
            "signing refused: session certificate is for another party or network"
        );
    }
    ensure!(
        not_before >= now_secs.saturating_sub(SESSION_CLOCK_SKEW_SECS)
            && not_before <= now_secs.saturating_add(SESSION_NOT_BEFORE_LEAD_SECS),
        "signing refused: session certificate not_before is outside allowed clock skew"
    );
    Ok(())
}

/// A control log entry, by its scheme.
pub fn check_control_entry(bytes: &[u8]) -> Result<()> {
    ensure!(
        has_scheme(bytes, SCHEME_CONTROL),
        "signing refused: not a control log entry"
    );
    Ok(())
}

/// A control log entry of `key` in `scope`, strictly decoded.
pub fn decode_control_entry(bytes: &[u8], key: &AgentKey, scope: Scope<'_>) -> Result<LogEntry> {
    check_control_entry(bytes)?;
    let entry = LogEntry::decode(bytes)
        .map_err(|e| anyhow!("signing refused: not a control log entry: {}", e.code_name()))?;
    ensure!(
        entry.network() == scope.network && entry.agent_party() == scope.party,
        "signing refused: the entry is for another party or network"
    );
    ensure!(
        entry.agent_key() == key,
        "signing refused: the entry is for another key"
    );
    Ok(entry)
}

fn decode_receipt(bytes: &[u8]) -> Result<AnyReceipt> {
    ensure!(
        [SCHEME_RECEIPT, SCHEME_RECEIPT_V2, SCHEME_RECEIPT_V3]
            .iter()
            .any(|scheme| has_scheme(bytes, scheme)),
        "signing refused: not a receipt"
    );
    AnyReceipt::decode(bytes).map_err(|_| anyhow!("signing refused: not a receipt"))
}

fn receipt_in_scope(any: &AnyReceipt, key: &AgentKey, scope: Scope<'_>) -> Result<u64> {
    let receipt = any.receipt();
    ensure!(
        receipt.agent_key == *key
            && receipt.agent_party == *scope.party
            && receipt.network == scope.network,
        "signing refused: the receipt is for another agent"
    );
    Ok(receipt.log_seq)
}

/// A receipt of a linked agent, for its own party, network and key and at most its head:
/// v1, or v2 or v3, which only an executed command carries.
pub fn check_receipt(bytes: &[u8], key: &AgentKey, linked: Option<&Linked<'_>>) -> Result<()> {
    let any = decode_receipt(bytes)?;
    let linked =
        linked.ok_or_else(|| anyhow!("signing refused: only a linked agent signs receipts"))?;
    let log_seq = receipt_in_scope(&any, key, linked.scope())?;
    ensure!(
        log_seq <= linked.head.seq,
        "signing refused: the receipt names a seq beyond the accepted head"
    );
    Ok(())
}

/// [`check_receipt`] for a signer that does not hold the log: everything but the head.
pub fn check_receipt_scope(bytes: &[u8], key: &AgentKey, scope: Scope<'_>) -> Result<()> {
    let any = decode_receipt(bytes)?;
    receipt_in_scope(&any, key, scope).map(|_| ())
}

fn decode_head_claim(bytes: &[u8], key: &AgentKey) -> Result<HeadClaim> {
    ensure!(
        has_scheme(bytes, SCHEME_HEAD),
        "signing refused: not a head claim"
    );
    let claim =
        HeadClaim::decode(bytes).map_err(|_| anyhow!("signing refused: not a head claim"))?;
    ensure!(
        claim.agent_key == *key,
        "signing refused: the head claim is for another key"
    );
    Ok(claim)
}

/// A claim of exactly the accepted head (an empty log while unlinked), for this key.
pub fn check_head_claim(bytes: &[u8], key: &AgentKey, linked: Option<&Linked<'_>>) -> Result<()> {
    let claim = decode_head_claim(bytes, key)?;
    match linked {
        None => ensure!(
            claim.head.is_none(),
            "signing refused: an unlinked agent claims only an empty log"
        ),
        Some(linked) => ensure!(
            claim.agent_party == *linked.party
                && claim.network == linked.network
                && claim.head == Some(linked.head),
            "signing refused: the head claim is not the accepted head"
        ),
    }
    Ok(())
}

/// [`check_head_claim`] for a signer that does not hold the log: everything but the head.
pub fn check_head_claim_scope(bytes: &[u8], key: &AgentKey, scope: Scope<'_>) -> Result<()> {
    let claim = decode_head_claim(bytes, key)?;
    ensure!(
        claim.agent_party == *scope.party && claim.network == scope.network,
        "signing refused: the head claim is for another party or network"
    );
    Ok(())
}
