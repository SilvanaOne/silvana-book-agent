//! A request as the signer receives it: decoded, bounded and typed.

use agent_control::head::MAX_HEAD_CLAIM_BYTES;
use agent_control::receipt::{MAX_RECEIPT_BYTES, MAX_RECEIPT_V2_BYTES, MAX_RECEIPT_V3_BYTES};
use agent_control::{MAX_ENTRY_BYTES, Network, PartyId};
use message_signing::agent_session::MAX_SESSION_CERT_V2_BYTES;
use message_signing::{MAX_P384_DER_SIGNATURE, ML_DSA_65_SIGNATURE_LEN};
use orderbook_proto::signer::{self as proto, sign_request, transaction_intent};
use prost::Message as _;
use sha2::{Digest, Sha384};

use crate::kind::FeeConsentKind;
use crate::refusal::{Refusal, RefusalCode};

/// Length of a request id.
pub const REQUEST_ID_LEN: usize = 16;
/// Largest encoded sign request.
pub const MAX_SIGN_REQUEST_BYTES: usize = 4 * 1024 * 1024;
/// Largest prepared transaction.
pub const MAX_PREPARED_TRANSACTION_BYTES: usize = 3 * 1024 * 1024;
/// Largest expectation JSON.
pub const MAX_EXPECTATION_JSON_BYTES: usize = 64 * 1024;
/// Largest encoded prepare request the agent built.
pub const MAX_OWN_REQUEST_BYTES: usize = 256 * 1024;
/// Largest fee schedule.
pub const MAX_FEES_JSON_BYTES: usize = 16 * 1024;
/// Largest id, name or amount field.
pub const MAX_FIELD_BYTES: usize = 512;
/// Largest onboarding request canonical.
pub const MAX_ONBOARDING_REQUEST_BYTES: usize = 64 * 1024;
/// Most topology transactions in one request.
pub const MAX_TOPOLOGY_TRANSACTIONS: usize = 8;
/// Largest topology transaction.
pub const MAX_TOPOLOGY_TRANSACTION_BYTES: usize = 64 * 1024;
/// Largest operational-key certificate.
pub const MAX_OP_CERT_BYTES: usize = 8 * 1024;
/// Most root signatures in one request.
pub const MAX_ROOT_SIGNATURES: usize = 16;
/// Largest hash a root signature covers.
pub const MAX_ROOT_SIGNED_HASH_BYTES: usize = 64;
/// Largest signature of the ledger service.
pub const MAX_SERVER_SIGNATURE_BYTES: usize = 4 * 1024;
/// Most fees one quote carries.
pub const MAX_LP_FEES: usize = 8;
/// Largest ceremony request or response document.
pub const MAX_CEREMONY_JSON_BYTES: usize = 1024 * 1024;

/// What one request asks to be signed.
#[derive(Clone, Debug)]
pub enum Intent {
    Transaction(proto::TransactionIntent),
    FeeConsent(FeeConsentKind, proto::FeeConsentIntent),
    SessionCert(Vec<u8>),
    ControlEntry(Vec<u8>),
    Receipt(Vec<u8>),
    HeadClaim(Vec<u8>),
    OnboardingRequest(Vec<u8>),
    Topology(proto::TopologyIntent),
    ControlGenesis(Vec<u8>),
    Quote(proto::QuoteIntent),
    RotationEntry(Vec<u8>),
}

/// An intent's kind, for logs, party states and counters.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum IntentKind {
    Transaction,
    FeeConsent,
    SessionCert,
    ControlEntry,
    Receipt,
    HeadClaim,
    OnboardingRequest,
    Topology,
    ControlGenesis,
    Quote,
    RotationEntry,
}

impl IntentKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Transaction => "transaction",
            Self::FeeConsent => "fee_consent",
            Self::SessionCert => "session_cert",
            Self::ControlEntry => "control_entry",
            Self::Receipt => "receipt",
            Self::HeadClaim => "head_claim",
            Self::OnboardingRequest => "onboarding_request",
            Self::Topology => "topology",
            Self::ControlGenesis => "control_genesis",
            Self::Quote => "quote",
            Self::RotationEntry => "rotation_entry",
        }
    }

    /// Intents that need the root's co-signatures and a ceremony the party record orders.
    pub fn is_ceremony(self) -> bool {
        matches!(self, Self::Topology | Self::ControlGenesis | Self::RotationEntry)
    }
}

impl Intent {
    pub fn kind(&self) -> IntentKind {
        match self {
            Self::Transaction(_) => IntentKind::Transaction,
            Self::FeeConsent(..) => IntentKind::FeeConsent,
            Self::SessionCert(_) => IntentKind::SessionCert,
            Self::ControlEntry(_) => IntentKind::ControlEntry,
            Self::Receipt(_) => IntentKind::Receipt,
            Self::HeadClaim(_) => IntentKind::HeadClaim,
            Self::OnboardingRequest(_) => IntentKind::OnboardingRequest,
            Self::Topology(_) => IntentKind::Topology,
            Self::ControlGenesis(_) => IntentKind::ControlGenesis,
            Self::Quote(_) => IntentKind::Quote,
            Self::RotationEntry(_) => IntentKind::RotationEntry,
        }
    }
}

/// A decoded sign request whose fields are within their limits.
#[derive(Clone, Debug)]
pub struct ParsedRequest {
    pub request_id: [u8; REQUEST_ID_LEN],
    pub network: Network,
    pub party: PartyId,
    pub intent: Intent,
    pub root_signatures: Vec<proto::RootSignature>,
    /// SHA-384 of the encoded request, which idempotency and attestation bind to.
    pub body_sha384: [u8; 48],
}

fn malformed(reason: impl Into<String>) -> Refusal {
    Refusal::new(RefusalCode::Malformed, reason)
}

fn bounded(name: &str, len: usize, max: usize) -> Result<(), Refusal> {
    if len > max {
        return Err(malformed(format!("{name} is {len} bytes, above {max}")));
    }
    Ok(())
}

fn present(name: &str, len: usize, max: usize) -> Result<(), Refusal> {
    if len == 0 {
        return Err(malformed(format!("{name} is empty")));
    }
    bounded(name, len, max)
}

fn field(name: &str, value: &str) -> Result<(), Refusal> {
    bounded(name, value.len(), MAX_FIELD_BYTES)
}

/// The network and party a request names.
pub fn scope(network: &str, party_id: &str) -> Result<(Network, PartyId), Refusal> {
    field("network", network)?;
    field("party_id", party_id)?;
    let network = Network::parse(network).map_err(|_| malformed("unknown network"))?;
    let party = PartyId::parse(party_id).map_err(|_| malformed("not a party id"))?;
    Ok((network, party))
}

/// A 16-byte request id.
pub fn request_id(raw: &[u8]) -> Result<[u8; REQUEST_ID_LEN], Refusal> {
    raw.try_into()
        .map_err(|_| malformed(format!("request_id is {} bytes, not {REQUEST_ID_LEN}", raw.len())))
}

fn check_transaction(tx: &proto::TransactionIntent) -> Result<(), Refusal> {
    present(
        "prepared_transaction",
        tx.prepared_transaction.len(),
        MAX_PREPARED_TRANSACTION_BYTES,
    )?;
    field("hashing_scheme_version", &tx.hashing_scheme_version)?;
    field("server_hash_b64", &tx.server_hash_b64)?;
    present(
        "expectation_json",
        tx.expectation_json.len(),
        MAX_EXPECTATION_JSON_BYTES,
    )?;
    present("transaction_id", tx.transaction_id.len(), MAX_FIELD_BYTES)?;
    match &tx.own_request {
        Some(transaction_intent::OwnRequest::LedgerRequest(raw))
        | Some(transaction_intent::OwnRequest::AtomicRequest(raw)) => {
            present("own_request", raw.len(), MAX_OWN_REQUEST_BYTES)?;
        }
        None => return Err(malformed("own_request is missing")),
    }
    if let Some(fees) = &tx.fees_json {
        present("fees_json", fees.len(), MAX_FEES_JSON_BYTES)?;
    }
    field("command_id", &tx.command_id)?;
    present(
        "prepare_signature",
        tx.prepare_signature.len(),
        MAX_SERVER_SIGNATURE_BYTES,
    )?;
    bounded(
        "fees_signature",
        tx.fees_signature.len(),
        MAX_SERVER_SIGNATURE_BYTES,
    )?;
    Ok(())
}

fn check_fee_consent(consent: &proto::FeeConsentIntent) -> Result<FeeConsentKind, Refusal> {
    let kind = FeeConsentKind::parse(&consent.kind).ok_or_else(|| malformed("unknown fee consent"))?;
    for (name, value) in [
        ("transaction_id", &consent.transaction_id),
        ("session_id", &consent.session_id),
        ("proposal_id", &consent.proposal_id),
        ("fee_type", &consent.fee_type),
    ] {
        field(name, value)?;
    }
    present("fees_json", consent.fees_json.len(), MAX_FEES_JSON_BYTES)?;
    present(
        "server_signature",
        consent.server_signature.len(),
        MAX_SERVER_SIGNATURE_BYTES,
    )?;
    match kind {
        FeeConsentKind::Transaction => {
            present("transaction_id", consent.transaction_id.len(), MAX_FIELD_BYTES)?;
        }
        FeeConsentKind::PayFee => {
            present("session_id", consent.session_id.len(), MAX_FIELD_BYTES)?;
            present("proposal_id", consent.proposal_id.len(), MAX_FIELD_BYTES)?;
            present("fee_type", consent.fee_type.len(), MAX_FIELD_BYTES)?;
        }
    }
    Ok(kind)
}

fn check_topology(topology: &proto::TopologyIntent) -> Result<(), Refusal> {
    present(
        "transactions",
        topology.transactions.len(),
        MAX_TOPOLOGY_TRANSACTIONS,
    )?;
    for tx in &topology.transactions {
        present("topology transaction", tx.len(), MAX_TOPOLOGY_TRANSACTION_BYTES)?;
    }
    bounded(
        "op_cert_canonical",
        topology.op_cert_canonical.len(),
        MAX_OP_CERT_BYTES,
    )
}

fn check_quote(quote: &proto::QuoteIntent) -> Result<(), Refusal> {
    for (name, value) in [
        ("lp", &quote.lp),
        ("provider", &quote.provider),
        ("pair", &quote.pair),
        ("base_admin", &quote.base_admin),
        ("base_id", &quote.base_id),
        ("quote_admin", &quote.quote_admin),
        ("quote_instr_id", &quote.quote_instr_id),
        ("user", &quote.user),
        ("side", &quote.side),
        ("base_amount", &quote.base_amount),
        ("quote_amount", &quote.quote_amount),
        ("quote_nonce", &quote.quote_nonce),
        ("ticket_id", &quote.ticket_id),
    ] {
        field(name, value)?;
    }
    bounded("lp_fees", quote.lp_fees.len(), MAX_LP_FEES)?;
    for fee in &quote.lp_fees {
        for (name, value) in [
            ("fee receiver", &fee.receiver),
            ("fee admin", &fee.admin),
            ("fee id", &fee.id),
            ("fee amount", &fee.amount),
        ] {
            field(name, value)?;
        }
    }
    Ok(())
}

fn check_root_signatures(signatures: &[proto::RootSignature]) -> Result<(), Refusal> {
    bounded("root_signatures", signatures.len(), MAX_ROOT_SIGNATURES)?;
    for signature in signatures {
        present("root signed hash", signature.hash.len(), MAX_ROOT_SIGNED_HASH_BYTES)?;
        present("root P-384 signature", signature.p384_der.len(), MAX_P384_DER_SIGNATURE)?;
        if signature.mldsa65.len() != ML_DSA_65_SIGNATURE_LEN {
            return Err(malformed("root ML-DSA-65 signature length"));
        }
    }
    Ok(())
}

fn canonical(name: &str, canonical: proto::Canonical, max: usize) -> Result<Vec<u8>, Refusal> {
    present(name, canonical.bytes.len(), max)?;
    Ok(canonical.bytes)
}

fn intent(raw: sign_request::Intent) -> Result<Intent, Refusal> {
    use sign_request::Intent as P;
    let max_receipt = MAX_RECEIPT_BYTES
        .max(MAX_RECEIPT_V2_BYTES)
        .max(MAX_RECEIPT_V3_BYTES);
    Ok(match raw {
        P::Transaction(tx) => {
            check_transaction(&tx)?;
            Intent::Transaction(tx)
        }
        P::FeeConsent(consent) => {
            let kind = check_fee_consent(&consent)?;
            Intent::FeeConsent(kind, consent)
        }
        P::SessionCert(c) => {
            Intent::SessionCert(canonical("session_cert", c, MAX_SESSION_CERT_V2_BYTES)?)
        }
        P::ControlEntry(c) => Intent::ControlEntry(canonical("control_entry", c, MAX_ENTRY_BYTES)?),
        P::Receipt(c) => Intent::Receipt(canonical("receipt", c, max_receipt)?),
        P::HeadClaim(c) => Intent::HeadClaim(canonical("head_claim", c, MAX_HEAD_CLAIM_BYTES)?),
        P::OnboardingRequest(c) => Intent::OnboardingRequest(canonical(
            "onboarding_request",
            c,
            MAX_ONBOARDING_REQUEST_BYTES,
        )?),
        P::Topology(topology) => {
            check_topology(&topology)?;
            Intent::Topology(topology)
        }
        P::ControlGenesis(c) => {
            Intent::ControlGenesis(canonical("control_genesis", c, MAX_ENTRY_BYTES)?)
        }
        P::Quote(quote) => {
            check_quote(&quote)?;
            Intent::Quote(quote)
        }
        P::RotationEntry(c) => {
            Intent::RotationEntry(canonical("rotation_entry", c, MAX_ENTRY_BYTES)?)
        }
    })
}

/// Decodes an encoded `SignRequest` and checks every field against its limit.
pub fn parse_sign_request(body: &[u8]) -> Result<ParsedRequest, Refusal> {
    present("sign request", body.len(), MAX_SIGN_REQUEST_BYTES)?;
    let body_sha384: [u8; 48] = Sha384::digest(body).into();
    let request = proto::SignRequest::decode(body).map_err(|_| malformed("not a sign request"))?;
    let request_id = request_id(&request.request_id)?;
    let (network, party) = scope(&request.network, &request.party_id)?;
    let intent = intent(request.intent.ok_or_else(|| malformed("no intent"))?)?;
    check_root_signatures(&request.root_signatures)?;
    if !intent.kind().is_ceremony() && !request.root_signatures.is_empty() {
        return Err(malformed("root signatures on an intent that takes none"));
    }
    Ok(ParsedRequest {
        request_id,
        network,
        party,
        intent,
        root_signatures: request.root_signatures,
        body_sha384,
    })
}

/// A ceremony request's id, scope and document, within their limits.
pub fn parse_ceremony_request(
    request: &proto::CeremonyRequest,
) -> Result<([u8; REQUEST_ID_LEN], Network, PartyId), Refusal> {
    let id = request_id(&request.request_id)?;
    let (network, party) = scope(&request.network, &request.party_id)?;
    present(
        "request_json",
        request.request_json.len(),
        MAX_CEREMONY_JSON_BYTES,
    )?;
    Ok((id, network, party))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn party() -> String {
        format!("agent-1::1220{}", "a".repeat(64))
    }

    fn request(intent: sign_request::Intent) -> proto::SignRequest {
        proto::SignRequest {
            request_id: vec![7u8; REQUEST_ID_LEN],
            network: "devnet".into(),
            party_id: party(),
            intent: Some(intent),
            root_signatures: Vec::new(),
        }
    }

    fn head_claim() -> sign_request::Intent {
        sign_request::Intent::HeadClaim(proto::Canonical {
            bytes: b"scheme=silvana.agent.head.v1\n".to_vec(),
        })
    }

    #[test]
    fn a_well_formed_request_parses_with_its_body_hash() {
        let body = request(head_claim()).encode_to_vec();
        let parsed = parse_sign_request(&body).unwrap();
        assert_eq!(parsed.intent.kind(), IntentKind::HeadClaim);
        assert_eq!(parsed.network, Network::Devnet);
        assert_eq!(parsed.party.as_str(), party());
        let expected: [u8; 48] = Sha384::digest(&body).into();
        assert_eq!(parsed.body_sha384, expected);
    }

    #[test]
    fn ids_scopes_and_sizes_are_enforced() {
        let mut short_id = request(head_claim());
        short_id.request_id = vec![1u8; 15];
        let mut network = request(head_claim());
        network.network = "testnet".into();
        let mut party = request(head_claim());
        party.party_id = "no-namespace".into();
        let mut none = request(head_claim());
        none.intent = None;
        let oversized = request(sign_request::Intent::HeadClaim(proto::Canonical {
            bytes: vec![b'a'; MAX_HEAD_CLAIM_BYTES + 1],
        }));
        let empty = request(sign_request::Intent::ControlEntry(proto::Canonical { bytes: Vec::new() }));
        for bad in [short_id, network, party, none, oversized, empty] {
            let refusal = parse_sign_request(&bad.encode_to_vec()).unwrap_err();
            assert_eq!(refusal.code, RefusalCode::Malformed);
        }
        assert_eq!(
            parse_sign_request(b"\xff\xff\xff").unwrap_err().code,
            RefusalCode::Malformed
        );
    }

    #[test]
    fn root_signatures_come_only_with_ceremony_intents() {
        let signature = proto::RootSignature {
            hash: vec![1u8; 34],
            p384_der: vec![2u8; 100],
            mldsa65: vec![3u8; ML_DSA_65_SIGNATURE_LEN],
        };
        let mut on_claim = request(head_claim());
        on_claim.root_signatures = vec![signature.clone()];
        assert!(parse_sign_request(&on_claim.encode_to_vec()).is_err());
        let mut on_genesis = request(sign_request::Intent::ControlGenesis(proto::Canonical {
            bytes: b"scheme=silvana.agent.control.v1\nseq=1\n".to_vec(),
        }));
        on_genesis.root_signatures = vec![signature.clone()];
        assert!(parse_sign_request(&on_genesis.encode_to_vec()).is_ok());
        let mut short = signature;
        short.mldsa65.pop();
        on_genesis.root_signatures = vec![short];
        assert!(parse_sign_request(&on_genesis.encode_to_vec()).is_err());
    }

    #[test]
    fn transactions_need_their_own_request_and_fee_consents_a_known_kind() {
        let tx = proto::TransactionIntent {
            prepared_transaction: vec![1u8; 10],
            hashing_scheme_version: "HASHING_SCHEME_VERSION_V2".into(),
            server_hash_b64: String::new(),
            expectation_json: "{}".into(),
            own_request: None,
            transaction_id: "tx-1".into(),
            fees_json: None,
            command_id: "cmd-1".into(),
            prepare_signature: vec![1u8; 64],
            fees_signature: Vec::new(),
        };
        assert!(parse_sign_request(&request(sign_request::Intent::Transaction(tx.clone())).encode_to_vec()).is_err());
        let with_request = proto::TransactionIntent {
            own_request: Some(transaction_intent::OwnRequest::LedgerRequest(vec![8u8])),
            ..tx
        };
        assert!(parse_sign_request(&request(sign_request::Intent::Transaction(with_request.clone())).encode_to_vec()).is_ok());
        let unsigned = proto::TransactionIntent {
            prepare_signature: Vec::new(),
            ..with_request
        };
        assert!(parse_sign_request(&request(sign_request::Intent::Transaction(unsigned)).encode_to_vec()).is_err());

        let consent = proto::FeeConsentIntent {
            kind: "PayFeeAuthorization".into(),
            transaction_id: String::new(),
            session_id: "s".into(),
            proposal_id: "p".into(),
            fee_type: "f".into(),
            fees_json: "[]".into(),
            server_signature: Vec::new(),
        };
        assert!(parse_sign_request(&request(sign_request::Intent::FeeConsent(consent.clone())).encode_to_vec()).is_err());
        let signed = proto::FeeConsentIntent {
            server_signature: vec![1u8; 64],
            ..consent.clone()
        };
        let parsed = parse_sign_request(&request(sign_request::Intent::FeeConsent(signed)).encode_to_vec()).unwrap();
        assert!(matches!(parsed.intent, Intent::FeeConsent(FeeConsentKind::PayFee, _)));
        let unsigned_transaction_consent = proto::FeeConsentIntent {
            kind: "TxFeesAuthorization".into(),
            transaction_id: "tx-1".into(),
            ..consent.clone()
        };
        assert!(
            parse_sign_request(&request(sign_request::Intent::FeeConsent(unsigned_transaction_consent)).encode_to_vec())
                .is_err()
        );
        let unknown = proto::FeeConsentIntent {
            kind: "OffChainAuthorization".into(),
            ..consent
        };
        assert!(parse_sign_request(&request(sign_request::Intent::FeeConsent(unknown)).encode_to_vec()).is_err());
    }
}
