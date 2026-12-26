//! The signing pipeline over five seams: keys, store, caller check, approvals and clock.
//! Every backend call runs under its own timeout and the call's deadline; a refusal leaves only
//! as its code.

use std::collections::HashMap;
use std::future::Future;
use std::time::Duration;

use agent_control::{Network, PartyId};
use anyhow::Result;
use message_signing::PartyPublicKey;
use orderbook_proto::signer::{self as proto, sign_response, submit_ceremony_response};
use prost::Message as _;

use crate::bytes;
use crate::kind::FeeConsentKind;
use crate::order::PaymentOrder;
use crate::policy::tickets::TicketThresholds;
use crate::policy::{self, PolicyInput, Usage, UsageSnapshot, Verdict};
use crate::recompute::{self, Env, OpSlot, Recomputed, Subject};
use crate::record::{CeremonyKind, CeremonyRequest, OpKeys, PartyRecord, PartyState, document_sha256};
use crate::refusal::{Refusal, RefusalCode};
use crate::request::{self, ParsedRequest};

#[cfg(test)]
mod tests;

/// How long after its transaction a standalone fee consent is signed, in microseconds.
pub const FEE_CONSENT_WINDOW_MICROS: i64 = 1_800_000_000;
/// How often usage is read again after a concurrent request reserved first.
pub const RESERVE_ATTEMPTS: usize = 3;

/// How long each kind of backend call may take, and a whole call up to its answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Timeouts {
    pub key: Duration,
    pub store: Duration,
    pub approval: Duration,
    /// A release and an unclaim may follow it, each within `store`: a host's own limit must
    /// exceed `call` by both.
    pub call: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            key: Duration::from_secs(2),
            store: Duration::from_secs(1),
            approval: Duration::from_secs(1),
            call: Duration::from_secs(7),
        }
    }
}

/// When a call must have its answer.
#[derive(Clone, Copy, Debug)]
pub struct Deadline(tokio::time::Instant);

impl Deadline {
    /// `limit` from now; a limit past the clock's range leaves no time.
    pub fn after(limit: Duration) -> Self {
        let now = tokio::time::Instant::now();
        Self(now.checked_add(limit).unwrap_or(now))
    }

    /// `limit`, or less when the deadline comes first; `None` once it passed.
    fn cap(self, limit: Duration) -> Option<Duration> {
        let left = self.0.saturating_duration_since(tokio::time::Instant::now());
        (!left.is_zero()).then(|| limit.min(left))
    }
}

/// Signs with keys the backend holds; the gate checks every signature it returns.
pub trait KeyBackend: Send + Sync {
    /// A DER P-384 signature over `message`, hashed with SHA-384.
    fn sign_p384(&self, key_ref: &str, message: &[u8]) -> impl Future<Output = Result<Vec<u8>>> + Send;
    /// An ML-DSA-65 signature over `message` with an empty context; `public_key` is the key's.
    fn sign_mldsa65(
        &self,
        key_ref: &str,
        public_key: &PartyPublicKey,
        message: &[u8],
    ) -> impl Future<Output = Result<Vec<u8>>> + Send;
    /// A DER secp256k1 signature over the SHA-256 of `canonical`.
    fn sign_quote(&self, key_ref: &str, canonical: &str) -> impl Future<Output = Result<Vec<u8>>> + Send;
}

/// What a request id was claimed with before.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Claim {
    New,
    /// The same body: its stored response, or `None` while the first call runs.
    Same(Option<Vec<u8>>),
    /// Another body.
    Other,
}

/// Whether an order was used before.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrderClaim {
    New,
    /// By this very transaction.
    Same,
    /// By another transaction.
    Used,
}

/// Whether a reservation was made.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reserved {
    Done,
    /// The usage changed since it was read.
    Stale,
}

/// Party records, request ids, usage, signed transactions and ceremony documents.
pub trait GateStore: Send + Sync {
    fn party_record(
        &self,
        network: Network,
        party: &PartyId,
    ) -> impl Future<Output = Result<Option<PartyRecord>>> + Send;
    fn claim(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        body_sha384: [u8; 48],
        now_micros: i64,
    ) -> impl Future<Output = Result<Claim>> + Send;
    /// Lets the same body run again after its call failed for a reason a retry may not meet;
    /// the id stays claimed by that body, so another body is still `Other`.
    fn unclaim(&self, party: &PartyId, request_id: [u8; 16]) -> impl Future<Output = Result<()>> + Send;
    /// Keeps the encoded response an identical retry gets.
    fn finish(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        response: &[u8],
    ) -> impl Future<Output = Result<()>> + Send;
    /// The usage inside each window at `now_micros`, and the version it was read at.
    fn usage(
        &self,
        party: &PartyId,
        now_micros: i64,
    ) -> impl Future<Output = Result<(UsageSnapshot, u64)>> + Send;
    /// Adds `usage` unless the party's usage changed since `version`.
    fn reserve(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        version: u64,
        usage: &Usage,
        now_micros: i64,
    ) -> impl Future<Output = Result<Reserved>> + Send;
    /// Takes back `usage`, reserved at `reserved_at_micros` for a request whose signatures
    /// were not made.
    fn release(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        usage: &Usage,
        reserved_at_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send;
    /// Marks the order as used by this transaction; `Used` when another one has it already.
    /// The mark is never taken back.
    fn claim_order(
        &self,
        party: &PartyId,
        order_id: [u8; 16],
        transaction_hash: &[u8],
        now_micros: i64,
    ) -> impl Future<Output = Result<OrderClaim>> + Send;
    /// Notes a transaction signed for the party, for its later fee consent.
    fn signed_transaction(
        &self,
        party: &PartyId,
        transaction_id: &str,
        now_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send;
    /// When the party's transaction was signed, if it was.
    fn transaction_signed_at(
        &self,
        party: &PartyId,
        transaction_id: &str,
    ) -> impl Future<Output = Result<Option<i64>>> + Send;
    /// Keeps a ceremony request for the offline half.
    fn put_ceremony(
        &self,
        party: &PartyId,
        request_sha256: &str,
        request_json: &[u8],
        now_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send;
}

impl<T: KeyBackend + ?Sized> KeyBackend for &T {
    fn sign_p384(&self, key_ref: &str, message: &[u8]) -> impl Future<Output = Result<Vec<u8>>> + Send {
        T::sign_p384(self, key_ref, message)
    }

    fn sign_mldsa65(
        &self,
        key_ref: &str,
        public_key: &PartyPublicKey,
        message: &[u8],
    ) -> impl Future<Output = Result<Vec<u8>>> + Send {
        T::sign_mldsa65(self, key_ref, public_key, message)
    }

    fn sign_quote(&self, key_ref: &str, canonical: &str) -> impl Future<Output = Result<Vec<u8>>> + Send {
        T::sign_quote(self, key_ref, canonical)
    }
}

impl<T: GateStore + ?Sized> GateStore for &T {
    fn party_record(
        &self,
        network: Network,
        party: &PartyId,
    ) -> impl Future<Output = Result<Option<PartyRecord>>> + Send {
        T::party_record(self, network, party)
    }

    fn claim(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        body_sha384: [u8; 48],
        now_micros: i64,
    ) -> impl Future<Output = Result<Claim>> + Send {
        T::claim(self, party, request_id, body_sha384, now_micros)
    }

    fn unclaim(&self, party: &PartyId, request_id: [u8; 16]) -> impl Future<Output = Result<()>> + Send {
        T::unclaim(self, party, request_id)
    }

    fn finish(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        response: &[u8],
    ) -> impl Future<Output = Result<()>> + Send {
        T::finish(self, party, request_id, response)
    }

    fn usage(
        &self,
        party: &PartyId,
        now_micros: i64,
    ) -> impl Future<Output = Result<(UsageSnapshot, u64)>> + Send {
        T::usage(self, party, now_micros)
    }

    fn reserve(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        version: u64,
        usage: &Usage,
        now_micros: i64,
    ) -> impl Future<Output = Result<Reserved>> + Send {
        T::reserve(self, party, request_id, version, usage, now_micros)
    }

    fn release(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        usage: &Usage,
        reserved_at_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send {
        T::release(self, party, request_id, usage, reserved_at_micros)
    }

    fn claim_order(
        &self,
        party: &PartyId,
        order_id: [u8; 16],
        transaction_hash: &[u8],
        now_micros: i64,
    ) -> impl Future<Output = Result<OrderClaim>> + Send {
        T::claim_order(self, party, order_id, transaction_hash, now_micros)
    }

    fn signed_transaction(
        &self,
        party: &PartyId,
        transaction_id: &str,
        now_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send {
        T::signed_transaction(self, party, transaction_id, now_micros)
    }

    fn transaction_signed_at(
        &self,
        party: &PartyId,
        transaction_id: &str,
    ) -> impl Future<Output = Result<Option<i64>>> + Send {
        T::transaction_signed_at(self, party, transaction_id)
    }

    fn put_ceremony(
        &self,
        party: &PartyId,
        request_sha256: &str,
        request_json: &[u8],
        now_micros: i64,
    ) -> impl Future<Output = Result<()>> + Send {
        T::put_ceremony(self, party, request_sha256, request_json, now_micros)
    }
}

/// Who called, as the transport authenticated it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Caller {
    pub principal: String,
    pub instance: Option<String>,
}

/// Whether a caller may use a party's keys.
pub trait CallerAuth: Send + Sync {
    fn allows(&self, caller: &Caller, record: &PartyRecord) -> bool;
}

/// The record names the caller, and one of its instances when it lists any.
#[derive(Clone, Copy, Debug, Default)]
pub struct RecordCaller;

impl CallerAuth for RecordCaller {
    fn allows(&self, caller: &Caller, record: &PartyRecord) -> bool {
        caller.principal == record.caller
            && (record.caller_instances.is_empty()
                || caller
                    .instance
                    .as_ref()
                    .is_some_and(|instance| record.caller_instances.contains(instance)))
    }
}

/// A person's decision on a request the rules refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Approval {
    Denied,
    Approved,
}

/// Approvals for requests the rules refused.
pub trait ApprovalSource: Send + Sync {
    fn approval(
        &self,
        party: &PartyId,
        request_id: [u8; 16],
        body_sha384: [u8; 48],
        refusal: &Refusal,
    ) -> impl Future<Output = Result<Approval>> + Send;
}

/// Approves nothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoApprovals;

impl ApprovalSource for NoApprovals {
    fn approval(
        &self,
        _party: &PartyId,
        _request_id: [u8; 16],
        _body_sha384: [u8; 48],
        _refusal: &Refusal,
    ) -> impl Future<Output = Result<Approval>> + Send {
        std::future::ready(Ok(Approval::Denied))
    }
}

/// Microseconds since the epoch; `None` when the clock cannot say.
pub trait Clock: Send + Sync {
    fn now_micros(&self) -> Option<i64>;
}

impl<T: Clock + ?Sized> Clock for &T {
    fn now_micros(&self) -> Option<i64> {
        T::now_micros(self)
    }
}

/// The system clock.
#[derive(Clone, Copy, Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_micros(&self) -> Option<i64> {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .ok()
            .and_then(|elapsed| i64::try_from(elapsed.as_micros()).ok())
    }
}

/// What one call did, for the caller's log; reasons never go back to the agent.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Trace {
    pub party: Option<String>,
    pub request_id: Option<String>,
    pub intent: Option<&'static str>,
    pub ceremony: bool,
    /// The transaction is the ordered payment.
    pub ordered: bool,
    pub rules_sha256: Option<String>,
    pub refusal: Option<Refusal>,
    /// A rules refusal observe mode signed past.
    pub observed: Option<Refusal>,
    pub approved: bool,
    pub replayed: bool,
    /// A store write after signing that failed; the response still went out.
    pub store_error: Option<String>,
    /// What the verifier's package pass found in the transaction to sign; `None` for any other
    /// request, and for a transaction refused before its verification answered.
    pub packages: Option<tx_verifier::PackageReport>,
}

impl Trace {
    /// What the package pass found, for the log line: the count and the findings, or `-` when
    /// there was no transaction verified.
    pub fn packages_text(&self) -> String {
        self.packages
            .as_ref()
            .map_or_else(|| "-".to_string(), ToString::to_string)
    }

    /// Whether the package pass found more than anchored packages: the log line is then a
    /// warning, even for a request that was signed.
    pub fn packages_need_warning(&self) -> bool {
        self.packages
            .as_ref()
            .is_some_and(tx_verifier::PackageReport::needs_warning)
    }
}

fn refused(code: RefusalCode) -> proto::SignResponse {
    proto::SignResponse {
        outcome: Some(sign_response::Outcome::Refused(proto::Refused {
            code: code.as_u32(),
        })),
    }
}

fn internal(reason: impl Into<String>) -> Refusal {
    Refusal::new(RefusalCode::Internal, reason)
}

/// Runs `call` within `limit`; a failure or a timeout is `Unavailable`.
async fn bounded<T>(limit: Duration, what: &str, call: impl Future<Output = Result<T>>) -> Result<T, Refusal> {
    match tokio::time::timeout(limit, call).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(Refusal::new(RefusalCode::Unavailable, format!("{what}: {e:#}"))),
        Err(_) => Err(Refusal::new(RefusalCode::Unavailable, format!("{what}: timed out"))),
    }
}

/// As [`bounded`], and never past `deadline`.
async fn before<T>(
    deadline: Deadline,
    limit: Duration,
    what: &str,
    call: impl Future<Output = Result<T>>,
) -> Result<T, Refusal> {
    match deadline.cap(limit) {
        Some(limit) => bounded(limit, what, call).await,
        None => Err(Refusal::new(RefusalCode::Unavailable, format!("{what}: the call's deadline passed"))),
    }
}

/// Refuses an order by a key that is not among those the party's roots confirmed.
fn check_order_key(record: &PartyRecord, order: &PaymentOrder) -> Result<(), Refusal> {
    let deny = |reason: String| Refusal::new(RefusalCode::Policy, reason);
    let statement = record
        .confirmed_owner_keys()
        .map_err(|e| deny(format!("the owner's keys: {e:#}")))?
        .ok_or_else(|| deny("the roots confirmed no key that may order payments".into()))?;
    if statement.keys.contains(&order.signer_sha256) {
        Ok(())
    } else {
        Err(deny("the order's key is not among those the roots confirmed".into()))
    }
}

fn spki(name: &str, hex_spki: &str) -> Result<Vec<u8>, Refusal> {
    hex::decode(hex_spki).map_err(|_| internal(format!("the record's {name} is not hex")))
}

/// The signing pipeline for every party a store holds.
pub struct Gate<K, S, A, P, C> {
    pub keys: K,
    pub store: S,
    pub auth: A,
    pub approvals: P,
    pub clock: C,
    pub timeouts: Timeouts,
    /// The signer's own ticket thresholds.
    pub thresholds: TicketThresholds,
}

impl<K, S, A, P, C> Gate<K, S, A, P, C>
where
    K: KeyBackend,
    S: GateStore,
    A: CallerAuth,
    P: ApprovalSource,
    C: Clock,
{
    fn now(&self) -> Result<i64, Refusal> {
        self.clock
            .now_micros()
            .ok_or_else(|| internal("the clock cannot say the time"))
    }

    /// The party's record, when the caller may use the party's keys.
    async fn record(
        &self,
        caller: &Caller,
        network: Network,
        party: &PartyId,
        deadline: Deadline,
    ) -> Result<PartyRecord, Refusal> {
        let deny = |reason: &str| Refusal::new(RefusalCode::Caller, reason.to_owned());
        let record = before(
            deadline,
            self.timeouts.store,
            "party record",
            self.store.party_record(network, party),
        )
        .await?
        .ok_or_else(|| deny("no record for the party"))?;
        record
            .check()
            .and_then(|()| record.check_chain())
            .map_err(|e| internal(format!("party record: {e:#}")))?;
        if record.party().ok().as_ref() != Some(party) || record.network().ok() != Some(network) {
            return Err(deny("the record is another party's"));
        }
        if !self.auth.allows(caller, &record) {
            return Err(deny("the caller may not use the party's keys"));
        }
        if record.state == PartyState::Retired {
            return Err(Refusal::new(RefusalCode::PartyState, "the party is retired"));
        }
        Ok(record)
    }

    /// Signs what one encoded `SignRequest` asks for, or refuses it.
    pub async fn sign(&self, caller: &Caller, body: &[u8]) -> (proto::SignResponse, Trace) {
        self.sign_ordered(caller, body, None).await
    }

    /// As [`Self::sign`], with the payment its caller verified an order for: a transaction is then
    /// signed only if it is exactly that payment.
    pub async fn sign_ordered(
        &self,
        caller: &Caller,
        body: &[u8],
        order: Option<&PaymentOrder>,
    ) -> (proto::SignResponse, Trace) {
        let mut trace = Trace::default();
        let response = match self.sign_checked(caller, body, order, &mut trace).await {
            Ok(response) => response,
            Err(refusal) => {
                let response = refused(refusal.code);
                trace.refusal = Some(refusal);
                response
            }
        };
        (response, trace)
    }

    async fn sign_checked(
        &self,
        caller: &Caller,
        body: &[u8],
        order: Option<&PaymentOrder>,
        trace: &mut Trace,
    ) -> Result<proto::SignResponse, Refusal> {
        let deadline = Deadline::after(self.timeouts.call);
        let now = self.now()?;
        let parsed = request::parse_sign_request(body)?;
        trace.party = Some(parsed.party.as_str().to_owned());
        trace.request_id = Some(hex::encode(parsed.request_id));
        trace.intent = Some(parsed.intent.kind().as_str());
        trace.ceremony = parsed.intent.kind().is_ceremony();
        let record = self.record(caller, parsed.network, &parsed.party, deadline).await?;
        trace.rules_sha256 = Some(record.rules_sha256.clone());
        if let Some(order) = order {
            check_order_key(&record, order)?;
        }
        let claim = before(
            deadline,
            self.timeouts.store,
            "claim",
            self.store
                .claim(&parsed.party, parsed.request_id, parsed.body_sha384, now),
        )
        .await?;
        match claim {
            Claim::New => {}
            Claim::Same(Some(stored)) => {
                trace.replayed = true;
                return proto::SignResponse::decode(stored.as_slice())
                    .map_err(|_| internal("a stored response does not decode"));
            }
            Claim::Same(None) => {
                return Err(Refusal::new(
                    RefusalCode::Unavailable,
                    "the first call with this id has not finished",
                ));
            }
            Claim::Other => {
                return Err(Refusal::new(
                    RefusalCode::Replay,
                    "the request id was used for another body",
                ));
            }
        }
        match self.claimed(&parsed, &record, order, now, deadline, trace).await {
            Ok(response) => {
                self.keep(&parsed, &response, trace).await;
                Ok(response)
            }
            Err(refusal) if refusal.code == RefusalCode::Unavailable => {
                if let Err(e) = bounded(
                    self.timeouts.store,
                    "unclaim",
                    self.store.unclaim(&parsed.party, parsed.request_id),
                )
                .await
                {
                    trace.store_error = Some(e.reason);
                }
                Err(refusal)
            }
            Err(refusal) => {
                self.keep(&parsed, &refused(refusal.code), trace).await;
                Err(refusal)
            }
        }
    }

    async fn keep(&self, parsed: &ParsedRequest, response: &proto::SignResponse, trace: &mut Trace) {
        let encoded = response.encode_to_vec();
        if let Err(e) = bounded(
            self.timeouts.store,
            "finish",
            self.store.finish(&parsed.party, parsed.request_id, &encoded),
        )
        .await
        {
            trace.store_error = Some(e.reason);
        }
    }

    async fn claimed(
        &self,
        parsed: &ParsedRequest,
        record: &PartyRecord,
        order: Option<&PaymentOrder>,
        now: i64,
        deadline: Deadline,
        trace: &mut Trace,
    ) -> Result<proto::SignResponse, Refusal> {
        let env = Env {
            record,
            party: &parsed.party,
            network: parsed.network,
            now_micros: now,
        };
        let recomputed = recompute::recompute(&env, parsed)?;
        if let Subject::Transaction(tx) = &recomputed.subject {
            trace.packages = Some(tx.verification.packages.clone());
        }
        if let Subject::FeeConsent {
            kind: FeeConsentKind::Transaction,
            transaction_id,
            ..
        } = &recomputed.subject
        {
            self.signed_lately(&parsed.party, transaction_id, now, deadline).await?;
        }
        let rules = record
            .rules()
            .map_err(|e| internal(format!("rules: {e:#}")))?;
        let reserved = self.reserve(parsed, record, &rules, &recomputed, order, now, deadline, trace).await?;
        trace.ordered = order.is_some() && matches!(recomputed.subject, Subject::Transaction(_));
        let signed = match self.claim_order(parsed, &recomputed, order, now, deadline).await {
            Ok(()) => self.signatures(record, &recomputed, deadline).await,
            Err(refusal) => Err(refusal),
        };
        match signed {
            Ok(signed) => {
                if let Subject::Transaction(tx) = &recomputed.subject
                    && let Err(e) = bounded(
                        self.timeouts.store,
                        "signed transaction",
                        self.store
                            .signed_transaction(&parsed.party, &tx.transaction_id, now),
                    )
                    .await
                {
                    trace.store_error = Some(e.reason);
                }
                Ok(proto::SignResponse {
                    outcome: Some(sign_response::Outcome::Signed(signed)),
                })
            }
            Err(refusal) => {
                if let Some(usage) = &reserved
                    && let Err(e) = bounded(
                        self.timeouts.store,
                        "release",
                        self.store.release(&parsed.party, parsed.request_id, usage, now),
                    )
                    .await
                {
                    trace.store_error = Some(e.reason);
                }
                Err(refusal)
            }
        }
    }

    /// Marks the order as used by the request's transaction; anything else uses no order.
    async fn claim_order(
        &self,
        parsed: &ParsedRequest,
        recomputed: &Recomputed,
        order: Option<&PaymentOrder>,
        now: i64,
        deadline: Deadline,
    ) -> Result<(), Refusal> {
        let (Some(order), Subject::Transaction(tx)) = (order, &recomputed.subject) else {
            return Ok(());
        };
        let hash = &tx.verification.computed_hash;
        let claim = before(
            deadline,
            self.timeouts.store,
            "order",
            self.store.claim_order(&parsed.party, order.id, hash, now),
        )
        .await?;
        match claim {
            OrderClaim::New | OrderClaim::Same => Ok(()),
            OrderClaim::Used => Err(Refusal::new(RefusalCode::Replay, "the order has signed another transaction")),
        }
    }

    /// A standalone transaction fee consent follows a transaction signed here lately.
    async fn signed_lately(
        &self,
        party: &PartyId,
        transaction_id: &str,
        now: i64,
        deadline: Deadline,
    ) -> Result<(), Refusal> {
        let since = now
            .checked_sub(FEE_CONSENT_WINDOW_MICROS)
            .ok_or_else(|| internal("the clock is out of range"))?;
        let signed_at = before(
            deadline,
            self.timeouts.store,
            "transaction lookup",
            self.store.transaction_signed_at(party, transaction_id),
        )
        .await?;
        if signed_at.is_some_and(|at| at >= since) {
            Ok(())
        } else {
            Err(Refusal::new(
                RefusalCode::Content,
                "the fee consent names no transaction signed here lately",
            ))
        }
    }

    /// Decides under the usage the store holds and reserves the usage the signature adds;
    /// returns the usage reserved, if any.
    #[allow(clippy::too_many_arguments)]
    async fn reserve(
        &self,
        parsed: &ParsedRequest,
        record: &PartyRecord,
        rules: &agent_control::Rules,
        recomputed: &Recomputed,
        order: Option<&PaymentOrder>,
        now: i64,
        deadline: Deadline,
        trace: &mut Trace,
    ) -> Result<Option<Usage>, Refusal> {
        for _ in 0..RESERVE_ATTEMPTS {
            let (snapshot, version) = before(
                deadline,
                self.timeouts.store,
                "usage",
                self.store.usage(&parsed.party, now),
            )
            .await?;
            let input = PolicyInput {
                record,
                rules,
                party: &parsed.party,
                now_micros: now,
                usage: &snapshot,
                thresholds: &self.thresholds,
            };
            let usage = match policy::decide_ordered(&input, recomputed, order) {
                Verdict::Sign { usage, observed } => {
                    trace.observed = observed;
                    usage
                }
                Verdict::Refuse(refusal) => return Err(refusal),
                Verdict::RulesRefuse { refusal, usage } => {
                    let approval = before(
                        deadline,
                        self.timeouts.approval,
                        "approval",
                        self.approvals.approval(
                            &parsed.party,
                            parsed.request_id,
                            parsed.body_sha384,
                            &refusal,
                        ),
                    )
                    .await;
                    match approval {
                        Ok(Approval::Approved) => {
                            trace.approved = true;
                            trace.observed = Some(refusal);
                            usage
                        }
                        Ok(Approval::Denied) | Err(_) => return Err(refusal),
                    }
                }
            };
            if usage.amounts.is_empty() && usage.counts.is_empty() {
                return Ok(None);
            }
            let reserved = before(
                deadline,
                self.timeouts.store,
                "reserve",
                self.store
                    .reserve(&parsed.party, parsed.request_id, version, &usage, now),
            )
            .await?;
            if reserved == Reserved::Done {
                return Ok(Some(usage));
            }
        }
        Err(Refusal::new(
            RefusalCode::Unavailable,
            "the usage kept changing while it was reserved",
        ))
    }

    /// Every signature the request needs, each checked before it is returned; the operational
    /// and fee pairs are signed together.
    async fn signatures(
        &self,
        record: &PartyRecord,
        recomputed: &Recomputed,
        deadline: Deadline,
    ) -> Result<proto::Signed, Refusal> {
        let mut signed = proto::Signed::default();
        let op = match &recomputed.op {
            Some(op) => {
                let (keys, serial) = match op.slot {
                    OpSlot::Current => (&record.op_keys.current, Some(record.ptp_serial)),
                    OpSlot::Pending => (
                        record
                            .op_keys
                            .pending
                            .as_ref()
                            .ok_or_else(|| internal("no pending operational pair"))?,
                        record.ptp_serial.checked_add(1),
                    ),
                };
                let serial = serial.ok_or_else(|| internal("the topology serial overflows"))?;
                Some((keys, serial, op.message.as_slice()))
            }
            None => None,
        };
        let (op_pair, fee_pair) = tokio::join!(
            async {
                match op {
                    Some((keys, serial, message)) => Some(self.sign_pair(keys, message, deadline).await.map(|pair| (pair, serial))),
                    None => None,
                }
            },
            async {
                match &recomputed.fee {
                    Some(message) => Some(self.sign_pair(&record.op_keys.current, message, deadline).await),
                    None => None,
                }
            },
        );
        if let Some(op_pair) = op_pair {
            let ((p384, mldsa65), serial) = op_pair?;
            signed.p384_der = p384;
            signed.mldsa65 = mldsa65;
            signed.ptp_serial = serial;
        }
        if let Some(fee_pair) = fee_pair {
            let (p384, mldsa65) = fee_pair?;
            signed.fee_p384_der = p384;
            signed.fee_mldsa65 = mldsa65;
        }
        if let Some(canonical) = &recomputed.quote {
            let key = quote_signing_key(record);
            let der = before(
                deadline,
                self.timeouts.key,
                "quote key",
                self.keys.sign_quote(&key.key_ref, canonical),
            )
            .await?;
            let der = bytes::quote_low_s(&der).map_err(|e| internal(format!("quote signature: {e:#}")))?;
            bytes::verify_quote(&key.spki, canonical, &der)
                .map_err(|e| internal(format!("quote signature: {e:#}")))?;
            signed.secp256k1_der = der;
        }
        Ok(signed)
    }

    /// Both halves of an operational signature, made together and checked.
    async fn sign_pair(
        &self,
        keys: &OpKeys,
        message: &[u8],
        deadline: Deadline,
    ) -> Result<(Vec<u8>, Vec<u8>), Refusal> {
        let [p384_key, mldsa65_key] = keys
            .public_keys()
            .map_err(|e| internal(format!("operational keys: {e:#}")))?;
        let (p384, mldsa65) = tokio::join!(
            before(
                deadline,
                self.timeouts.key,
                "p384 key",
                self.keys.sign_p384(&keys.p384_ref, message)
            ),
            before(
                deadline,
                self.timeouts.key,
                "mldsa65 key",
                self.keys.sign_mldsa65(&keys.mldsa65_ref, &mldsa65_key, message)
            ),
        );
        let (p384, mldsa65) = (p384?, mldsa65?);
        bytes::verify_p384(&p384_key, message, &p384)
            .map_err(|e| internal(format!("p384 signature: {e:#}")))?;
        bytes::verify_mldsa65(&mldsa65_key, message, &mldsa65)
            .map_err(|e| internal(format!("mldsa65 signature: {e:#}")))?;
        Ok((p384, mldsa65))
    }

    /// No approval issues tickets, so every status request is refused.
    pub fn sign_status(&self, _request: &proto::GetSignStatusRequest) -> proto::SignResponse {
        refused(RefusalCode::Malformed)
    }

    /// The party's public keys, certificates, state and the signer's ticket thresholds.
    pub async fn get_keys(&self, caller: &Caller, request: &proto::GetKeysRequest) -> Result<proto::GetKeysResponse, Refusal> {
        let (network, party) = request::scope(&request.network, &request.party_id)?;
        let record = self.record(caller, network, &party, Deadline::after(self.timeouts.call)).await?;
        keys_response(&record, &self.thresholds)
    }

    /// Keeps the online half of the ceremony the record orders; returns its SHA-256.
    pub async fn submit_ceremony(
        &self,
        caller: &Caller,
        request: &proto::CeremonyRequest,
    ) -> (proto::SubmitCeremonyResponse, Trace) {
        let mut trace = Trace {
            ceremony: true,
            ..Trace::default()
        };
        let outcome = match self.submit_checked(caller, request, &mut trace).await {
            Ok(sha256) => submit_ceremony_response::Outcome::RequestSha256(sha256),
            Err(refusal) => {
                let code = refusal.code.as_u32();
                trace.refusal = Some(refusal);
                submit_ceremony_response::Outcome::Refused(proto::Refused { code })
            }
        };
        (
            proto::SubmitCeremonyResponse {
                outcome: Some(outcome),
            },
            trace,
        )
    }

    async fn submit_checked(
        &self,
        caller: &Caller,
        request: &proto::CeremonyRequest,
        trace: &mut Trace,
    ) -> Result<Vec<u8>, Refusal> {
        let deadline = Deadline::after(self.timeouts.call);
        let now = self.now()?;
        let (request_id, network, party) = request::parse_ceremony_request(request)?;
        trace.party = Some(party.as_str().to_owned());
        trace.request_id = Some(hex::encode(request_id));
        let record = self.record(caller, network, &party, deadline).await?;
        let document = CeremonyRequest::from_json(&request.request_json)
            .map_err(|e| Refusal::new(RefusalCode::Malformed, format!("{e:#}")))?;
        let ordered = record.ceremony_order == Some(document.kind)
            && document.kind.required_state() == record.state
            && document.party_id == party.as_str()
            && document.network == record.network;
        if !ordered {
            return Err(Refusal::new(
                RefusalCode::Ceremony,
                "the record orders no such ceremony for this party",
            ));
        }
        if document.kind == CeremonyKind::OwnerKeys {
            return Err(Refusal::new(
                RefusalCode::Ceremony,
                "an owner_keys ceremony is made from the record, not from an agent's request",
            ));
        }
        crate::ceremony::verify_request(&document)
            .and_then(|()| crate::ceremony::check_against_record(&document, &record))
            .and_then(|()| crate::ceremony::check_fresh(&document, now.div_euclid(1_000_000)))
            .map_err(|e| Refusal::new(RefusalCode::Ceremony, format!("{e:#}")))?;
        let sha256 = document_sha256(&request.request_json);
        before(
            deadline,
            self.timeouts.store,
            "ceremony",
            self.store
                .put_ceremony(&party, &sha256, &request.request_json, now),
        )
        .await?;
        hex::decode(&sha256).map_err(|_| internal("a digest is not hex"))
    }

    /// The offline half, once the record carries it.
    pub async fn get_ceremony(
        &self,
        caller: &Caller,
        request: &proto::GetCeremonyRequest,
    ) -> Result<proto::GetCeremonyResponse, Refusal> {
        let (network, party) = request::scope(&request.network, &request.party_id)?;
        let record = self.record(caller, network, &party, Deadline::after(self.timeouts.call)).await?;
        let wanted = hex::encode(&request.request_sha256);
        let response_json = match &record.ceremony_response {
            Some(response) if response.request_sha256 == wanted => serde_json::to_vec(response)
                .map_err(|e| internal(format!("ceremony response: {e}")))?,
            _ => Vec::new(),
        };
        Ok(proto::GetCeremonyResponse { response_json })
    }
}

/// The key quotes are signed with: the pending one while it rotates in, which is the key the
/// party's venues move to first.
pub fn quote_signing_key(record: &PartyRecord) -> &crate::record::QuoteKey {
    match (&record.state, &record.quote_key.pending) {
        (PartyState::RotatingQuote, Some(pending)) => pending,
        _ => &record.quote_key.current,
    }
}

/// What `GetKeys` returns for a record.
pub fn keys_response(record: &PartyRecord, thresholds: &TicketThresholds) -> Result<proto::GetKeysResponse, Refusal> {
    let op = &record.op_keys.current;
    let (op_cert_canonical, op_cert_root_signature) = match &record.op_cert {
        Some(_) => record
            .op_cert_bytes()
            .map_err(|e| internal(format!("op-cert: {e:#}")))?,
        None => (Vec::new(), Vec::new()),
    };
    let root_links = record
        .root_link_bytes()
        .map_err(|e| internal(format!("root links: {e:#}")))?
        .into_iter()
        .map(|link| proto::RootLink {
            canonical: link.canonical,
            old_root_signature: link.old_root_signature,
            new_root_signature: link.new_root_signature,
        })
        .collect();
    let quote_spki_pending = match (&record.state, &record.quote_key.pending) {
        (PartyState::RotatingQuote, Some(pending)) => spki("pending quote key", &pending.spki)?,
        _ => Vec::new(),
    };
    let (op_p384_spki_pending, op_mldsa65_spki_pending) = match (&record.state, &record.op_keys.pending) {
        (PartyState::RotatingOp, Some(pending)) => (
            spki("pending P-384 key", &pending.p384_spki)?,
            spki("pending ML-DSA-65 key", &pending.mldsa65_spki)?,
        ),
        _ => (Vec::new(), Vec::new()),
    };
    let (root_p384_spki_pending, root_mldsa65_spki_pending) = match (&record.state, &record.root_keys.pending) {
        (PartyState::RotatingRoot, Some(pending)) => (
            spki("pending root P-384 key", &pending.p384_spki)?,
            spki("pending root ML-DSA-65 key", &pending.mldsa65_spki)?,
        ),
        _ => (Vec::new(), Vec::new()),
    };
    let ticket_threshold_amounts: HashMap<String, String> = thresholds.to_map().into_iter().collect();
    Ok(proto::GetKeysResponse {
        op_p384_spki: spki("P-384 key", &op.p384_spki)?,
        op_mldsa65_spki: spki("ML-DSA-65 key", &op.mldsa65_spki)?,
        quote_spki: spki("quote key", &record.quote_key.current.spki)?,
        op_cert_canonical,
        op_cert_root_signature,
        root_links,
        dnd_serial: record.dnd_serial,
        ptp_serial: record.ptp_serial,
        quote_spki_pending,
        party_state: record.state.as_str().to_owned(),
        ceremony_order: record
            .ceremony_order
            .map(|kind| kind.as_str().to_owned())
            .unwrap_or_default(),
        ticket_threshold_amounts,
        root_p384_spki: spki("root P-384 key", &record.root_keys.current.p384_spki)?,
        root_mldsa65_spki: spki("root ML-DSA-65 key", &record.root_keys.current.mldsa65_spki)?,
        op_p384_spki_pending,
        op_mldsa65_spki_pending,
        root_p384_spki_pending,
        root_mldsa65_spki_pending,
        hosts: record
            .hosting
            .hosts
            .iter()
            .map(|host| proto::RecordHost {
                participant_uid: host.participant_uid.clone(),
                permission: host.permission,
                onboarding: host.onboarding,
            })
            .collect(),
        confirmation_threshold: record.hosting.confirmation_threshold,
    })
}
