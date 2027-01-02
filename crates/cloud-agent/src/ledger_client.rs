//! gRPC client for the DAppProviderService (CIP-0103)
//!
//! Provides query methods (balances, contracts, preapprovals, rates) and
//! two-phase transaction submission (prepare → sign → execute).
//!
//! Before signing, tx-verifier inspects the prepared transaction and recomputes its hash;
//! only that hash is signed, and only when it equals the server's.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use agent_logic::clock;
use agent_logic::secret::IntoSealedPartyKey;
#[cfg(test)]
use agent_logic::secret::Secret;
use agent_control::HeadRef;
use agent_logic::signer::{
    AgentSigner, Authorization, FeeConsent, JwtRequest, LedgerSignatures, OwnRequestBytes, Spend, TxContext,
    TxHash,
};
use agent_logic::transport::{self, ChannelOpts, StreamEnd};
use anyhow::{anyhow, bail, Context, Result};
use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use once_cell::sync::Lazy;
use std::sync::atomic::{AtomicU64, Ordering as AtomicOrdering};
use std::sync::{Arc, RwLock};
use tonic::transport::Channel;
use tonic::Request;
use std::time::Duration;
use tracing::{debug, info, warn};

/// Default for `MAX_RETRIES`.
pub const DEFAULT_MAX_RETRIES: u32 = 5;
const MAX_RETRIES_ENV: &str = "MAX_RETRIES";

/// Attempts per transaction; `crate::env::validate` rejects bad values at startup.
static MAX_RETRIES: Lazy<u32> = Lazy::new(|| match max_retries_from_env() {
    Ok(n) => n.max(1),
    Err(e) => {
        warn!("{e:#}; using {DEFAULT_MAX_RETRIES}");
        DEFAULT_MAX_RETRIES
    }
});

/// `MAX_RETRIES` from the environment: unset or blank gives the default,
/// anything else must be a whole number of at least 1.
pub fn max_retries_from_env() -> Result<u32> {
    match std::env::var(MAX_RETRIES_ENV) {
        Ok(raw) => parse_max_retries(Some(&raw)),
        Err(std::env::VarError::NotPresent) => parse_max_retries(None),
        Err(e) => bail!("{MAX_RETRIES_ENV}: {e}"),
    }
}

pub(crate) fn parse_max_retries(raw: Option<&str>) -> Result<u32> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(DEFAULT_MAX_RETRIES);
    };
    let n: u32 = raw
        .parse()
        .with_context(|| format!("{MAX_RETRIES_ENV}={raw:?} is not a whole number"))?;
    if n == 0 {
        bail!("{MAX_RETRIES_ENV}=0: at least one attempt is required");
    }
    Ok(n)
}

const BASE_DELAY_MS: u64 = 1000;
/// Longest retry delay before jitter.
const MAX_BACKOFF_MS: u64 = 30_000;
/// Wait before re-preparing after INACTIVE_CONTRACTS.
const INACTIVE_RETRY_DELAY: Duration = Duration::from_millis(2000);
/// Wait before scanning ledger updates for a command whose execute failed.
const RECOVERY_SCAN_DELAY: Duration = Duration::from_secs(5);
/// A submit starts no new attempt once this much time has passed.
pub const SUBMIT_BUDGET: Duration = Duration::from_secs(120);
/// Bound on local transaction verification.
const VERIFY_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound on reading a transaction's facts for the control survey.
const FACTS_TIMEOUT: Duration = Duration::from_secs(5);
const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 30;
const DEFAULT_REQUEST_TIMEOUT_SECS: u64 = 120;
/// Added to each call's client deadline so the channel's request timeout fires first.
const CALL_DEADLINE_SLACK: Duration = Duration::from_secs(5);
/// Added to the request timeout to bound collecting a whole stream.
const STREAM_TOTAL_SLACK: Duration = Duration::from_secs(30);
const MAX_DECODING_MESSAGE_SIZE: usize = 16 * 1024 * 1024;
/// Longest wait for one page of SyncHoldings; the ledger service answers within 50 seconds.
const SYNC_PAGE_DEADLINE: Duration = Duration::from_secs(60);

/// Retry delay for 0-based `attempt`: exponential, capped at 30s, plus up to 10% jitter.
fn backoff_ms(attempt: u32) -> u64 {
    let delay = BASE_DELAY_MS
        .saturating_mul(2u64.saturating_pow(attempt))
        .min(MAX_BACKOFF_MS);
    delay.saturating_add(clock::jitter_ms((delay / 10).saturating_add(1)))
}

/// Time limit for starting new attempts of one submit; a running attempt is never cut short.
#[derive(Clone, Copy, Debug)]
struct SubmitBudget {
    total: Duration,
    deadline: tokio::time::Instant,
}

impl SubmitBudget {
    fn new(total: Duration) -> Self {
        Self { total, deadline: clock::deadline_after(total) }
    }

    /// Whether attempt `attempt_no + 1` may start after `wait`, given the last one took `last`.
    fn allows_retry(
        &self,
        attempt_no: u32,
        max_retries: u32,
        wait: Duration,
        last: Duration,
        command_id: &str,
    ) -> bool {
        if attempt_no >= max_retries {
            return false;
        }
        if self.fits_at(tokio::time::Instant::now(), wait, last) {
            return true;
        }
        warn!(
            "Submit budget of {}s spent after {} attempt(s); not retrying [{}]",
            self.total.as_secs(),
            attempt_no,
            command_id
        );
        false
    }

    fn fits_at(&self, now: tokio::time::Instant, wait: Duration, last: Duration) -> bool {
        now < self.deadline && self.deadline.saturating_duration_since(now) >= wait.saturating_add(last)
    }
}

/// Seconds to pause background housekeeping (the DvpProposal GC) after SEQUENCER_BACKPRESSURE;
/// it has no deadline, so it is the last work to resume competing for sequencer slots.
static BACKGROUND_PAUSE_SECS: Lazy<u64> = Lazy::new(|| {
    std::env::var("BACKGROUND_PAUSE_SECS")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(60)
});

/// Epoch millis after which background housekeeping may resume.
static BACKGROUND_PAUSE_UNTIL_MS: AtomicU64 = AtomicU64::new(0);

/// Record a backpressure event: pauses background housekeeping for BACKGROUND_PAUSE_SECS.
pub fn signal_sequencer_backpressure() {
    let now_ms = clock::now_millis();
    let background_resume_at = resume_at_ms(now_ms, *BACKGROUND_PAUSE_SECS);
    BACKGROUND_PAUSE_UNTIL_MS.fetch_max(background_resume_at, AtomicOrdering::Relaxed);
}

fn resume_at_ms(now_ms: u64, pause_secs: u64) -> u64 {
    now_ms.saturating_add(pause_secs.saturating_mul(1000))
}

/// Whole seconds left until `resume_at`, rounded up; `None` once it has passed.
fn remaining_secs(resume_at: u64, now_ms: u64) -> Option<u64> {
    (now_ms < resume_at).then(|| resume_at.saturating_sub(now_ms).div_ceil(1000))
}

fn pause_remaining(until_ms: &AtomicU64) -> Option<u64> {
    let resume_at = until_ms.load(AtomicOrdering::Relaxed);
    if resume_at == 0 {
        return None;
    }
    remaining_secs(resume_at, clock::now_millis())
}

/// Check whether background housekeeping is currently paused due to sequencer
/// backpressure. Returns Some(remaining_secs) if paused, None if not.
pub fn background_pause_remaining() -> Option<u64> {
    pause_remaining(&BACKGROUND_PAUSE_UNTIL_MS)
}

use message_signing::{
    verify_canonical, parse_public_key,
    canonical_prepare_request, canonical_prepare_response,
    canonical_execute_request, canonical_execute_response,
    canonical_params_pay_fee, canonical_params_propose_dvp, canonical_params_accept_dvp,
    canonical_params_allocate, canonical_params_cancel_dvp_proposal,
    canonical_params_reject_dvp_proposal,
    canonical_params_transfer_cc, canonical_params_request_preapproval,
    canonical_params_request_recurring_prepaid, canonical_params_request_recurring_payasyougo,
    canonical_params_request_user_service, canonical_params_transfer_cip56_with_direct_only,
    canonical_params_accept_cip56, canonical_params_split_cc,
    canonical_params_execute_multicall,
    canonical_params_faucet, canonical_params_prepay_traffic,
    canonical_params_usdcx_request_agreement, canonical_params_usdcx_mint,
    canonical_params_usdcx_burn, canonical_params_usdcx_reclaim_holding,
    canonical_params_usdcx_update_pre_approval, canonical_params_usdcx_terminate_agreement,
};
use orderbook_proto::ledger::prepare_transaction_request::Params;
use tx_verifier::facts::TxFacts;
use tx_verifier::{HashCheck, OperationExpectation, VerifyMode};
use orderbook_proto::ledger::{
    d_app_provider_service_client::DAppProviderServiceClient,
    ActiveContractInfo, CantonSignature, DiscoveredContract, ExecuteKeyRotationRequest,
    ExecuteKeyRotationResponse, ExecutePayFeeRequest, ExecutePayFeeResponse,
    ExecuteTransactionRequest, ExecuteTransactionResponse, ExportHostingAcsRequest,
    ExportHostingAcsResponse, FaucetInstrument, FaucetRequest, FaucetResponse,
    GetActiveContractsRequest, GetBalancesRequest, GetDsoRatesRequest, GetDsoRatesResponse,
    GetLedgerEndRequest, GetPartyTopologyStateRequest, GetPartyTopologyStateResponse,
    GetPreapprovalsRequest, GetPrepaidTrafficBalanceRequest, GetSettlementContractsRequest,
    GetUpdatesRequest, GetUpdatesResponse, ListFaucetInstrumentsRequest, MessageSignature,
    PreapprovalInfo, PrepareHostingUpdateRequest, PrepareHostingUpdateResponse,
    PrepareKeyRotationRequest, PrepareKeyRotationResponse, PreparePayFeeRequest,
    PreparePayFeeResponse, PrepareTransactionRequest, PrepareTransactionResponse,
    SubmitHostingProposalRequest, SubmitHostingProposalResponse, SyncHoldingsRequest,
    SyncHoldingsResponse, TokenBalance, TransactionOperation, get_updates_response, ledger_event,
};

/// Whether an operation is background housekeeping — work with no deadline that
/// exists only to keep the ACS tidy.
///
/// Such a transaction must not be retried into a congested sequencer: the retries
/// are exactly the load we are trying to shed, and nothing is lost by giving up.
/// The contract stays active and the next scan re-queues it, by which time the
/// caller's pause gate has waited the congestion out.
///
/// Both variants here are emitted only by [`crate::dvp_gc_worker`]. Anything
/// added to this list must be similarly deadline-free — a transaction a user or
/// a settlement is waiting on does not belong here.
fn is_background_op(operation: i32) -> bool {
    operation == TransactionOperation::CancelDvpProposal as i32
        || operation == TransactionOperation::RejectDvpProposal as i32
}

/// Build canonical payload from a PrepareTransactionRequest for signing
fn build_canonical_from_prepare_request(req: &PrepareTransactionRequest) -> Result<Vec<u8>> {
    let params = req.params.as_ref().context("PrepareTransactionRequest missing params")?;
    let params_canonical = match params {
        Params::PayFee(p) => canonical_params_pay_fee(&p.proposal_id, &p.fee_type),
        Params::ProposeDvp(p) => canonical_params_propose_dvp(&p.proposal_id),
        Params::AcceptDvp(p) => canonical_params_accept_dvp(&p.proposal_id, &p.dvp_proposal_cid),
        Params::Allocate(p) => canonical_params_allocate(&p.proposal_id, &p.dvp_cid),
        Params::CancelDvpProposal(p) => canonical_params_cancel_dvp_proposal(&p.dvp_proposal_cid),
        Params::RejectDvpProposal(p) => canonical_params_reject_dvp_proposal(&p.dvp_proposal_cid, &p.reason),
        Params::TransferCc(p) => canonical_params_transfer_cc(
            &p.receiver_party, &p.amount, p.description.as_deref(),
            &p.command_id, p.settlement_proposal_id.as_deref(),
        ),
        Params::RequestPreapproval(p) => canonical_params_request_preapproval(&p.instrument_admin),
        Params::RequestRecurringPrepaid(p) => canonical_params_request_recurring_prepaid(
            &p.app_party, &p.amount, &p.locked_amount, p.lock_days,
            p.description.as_deref(), p.reference.as_deref(),
        ),
        Params::RequestRecurringPayasyougo(p) => canonical_params_request_recurring_payasyougo(
            &p.app_party, &p.amount, p.description.as_deref(), p.reference.as_deref(),
        ),
        Params::RequestUserService(p) => canonical_params_request_user_service(
            p.reference_id.as_deref(), p.party_name.as_deref(),
        ),
        Params::TransferCip56(p) => canonical_params_transfer_cip56_with_direct_only(
            &p.instrument_id, &p.instrument_admin, &p.receiver_party,
            &p.amount, p.reference.as_deref(), &p.input_holding_cids,
            p.max_input_holdings, p.direct_only,
        ),
        Params::AcceptCip56(p) => canonical_params_accept_cip56(&p.contract_id),
        Params::SplitCc(p) => canonical_params_split_cc(&p.output_amounts),
        Params::ExecuteMulticall(p) => canonical_params_execute_multicall(p.operations.len()),
        Params::PrepayTraffic(p) => canonical_params_prepay_traffic(
            &p.amount, p.description.as_deref(), &p.command_id,
        ),
        Params::UsdcxRequestAgreement(p) => {
            canonical_params_usdcx_request_agreement(p.pre_approval, &p.request_id)?
        }
        Params::UsdcxMint(p) => canonical_params_usdcx_mint(&p.deposit_attestation_cid)?,
        Params::UsdcxBurn(p) => canonical_params_usdcx_burn(
            &p.amount, &p.destination_recipient, &p.request_id,
            &p.input_holding_cids, p.max_input_holdings,
        )?,
        Params::UsdcxReclaimHolding(p) => {
            canonical_params_usdcx_reclaim_holding(&p.revoked_withdraw_attestation_cid)?
        }
        Params::UsdcxUpdatePreApproval(p) => canonical_params_usdcx_update_pre_approval(p.pre_approval)?,
        Params::UsdcxTerminateAgreement(p) => canonical_params_usdcx_terminate_agreement(&p.reason)?,
    };
    Ok(canonical_prepare_request(req.operation, &params_canonical))
}

/// Signing identity for the interceptor. Absent for the few queries the RPC
/// relays without authentication, which need no party and no key.
#[derive(Clone)]
struct AuthIdentity {
    token: Arc<RwLock<String>>,
    minted_iat: Arc<RwLock<u64>>,
    expires_at: Arc<RwLock<u64>>,
    /// The control head the token carries; a new head mints a new token.
    minted_head: Arc<RwLock<Option<HeadRef>>>,
    /// Active 1-hour ML-DSA-65 session ID when the current token was minted; a rotation mints immediately.
    minted_sid: Arc<RwLock<Option<String>>>,
    party_id: String,
    role: String,
    signer: AgentSigner,
    ttl_secs: u64,
    node_name: Option<String>,
}

/// Authentication interceptor for gRPC requests with automatic JWT refresh
#[derive(Clone)]
pub(crate) struct AuthInterceptor {
    identity: Option<AuthIdentity>,
}

impl AuthInterceptor {
    /// Interceptor for `party_id`, starting with a freshly minted token.
    #[cfg(test)]
    fn for_party(
        party_id: &str,
        role: &str,
        private_key: impl IntoSealedPartyKey,
        ttl_secs: u64,
        node_name: Option<&str>,
    ) -> Result<Self> {
        Self::with_signer(party_id, role, agent_logic::signer::resolve(private_key)?, ttl_secs, node_name)
    }

    /// [`Self::for_party`] signing with `signer`.
    fn with_signer(
        party_id: &str,
        role: &str,
        signer: AgentSigner,
        ttl_secs: u64,
        node_name: Option<&str>,
    ) -> Result<Self> {
        let (jwt, head) =
            signer.sign_jwt_with_head(&JwtRequest { sub: party_id, role, ttl_secs, node_name, venue_branch: None })?;
        let now = agent_logic::clock::now_secs();
        let initial_iat = agent_logic::auth::extract_iat_from_jwt(&jwt).unwrap_or(now);
        let initial_exp = agent_logic::auth::extract_exp_from_jwt(&jwt)
            .unwrap_or_else(|| now.saturating_add(ttl_secs));
        let initial_sid = agent_logic::signer::active_session_for(&signer.public_key())
            .map(|s| s.session_id().to_string());
        Ok(Self {
            identity: Some(AuthIdentity {
                token: Arc::new(RwLock::new(jwt)),
                minted_iat: Arc::new(RwLock::new(initial_iat)),
                expires_at: Arc::new(RwLock::new(initial_exp)),
                minted_head: Arc::new(RwLock::new(head)),
                minted_sid: Arc::new(RwLock::new(initial_sid)),
                party_id: party_id.to_string(),
                role: role.to_string(),
                signer,
                ttl_secs,
                node_name: node_name.map(|s| s.to_string()),
            }),
        })
    }
}

impl tonic::service::Interceptor for AuthInterceptor {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, tonic::Status> {
        let Some(identity) = self.identity.as_ref() else {
            return Ok(request);
        };
        let now = agent_logic::clock::now_secs();
        let minted_iat = *agent_logic::sync::read(&identity.minted_iat);
        let expires_at = *agent_logic::sync::read(&identity.expires_at);
        let head_changed = identity.signer.guard().head() != *agent_logic::sync::read(&identity.minted_head);
        let minted_sid_val = agent_logic::sync::read(&identity.minted_sid).clone();
        let current_sid = agent_logic::signer::active_session_for(&identity.signer.public_key())
            .map(|s| s.session_id().to_string());
        let sid_changed = current_sid != minted_sid_val;

        let actual_ttl = expires_at.saturating_sub(minted_iat);
        let refresh_margin = agent_logic::signer::refresh_margin_secs(actual_ttl);
        if head_changed || sid_changed || now.saturating_add(refresh_margin) >= expires_at {
            let refreshed = identity.signer.sign_jwt_with_head(&JwtRequest {
                sub: &identity.party_id,
                role: &identity.role,
                ttl_secs: identity.ttl_secs,
                node_name: identity.node_name.as_deref(),
                venue_branch: None,
            });
            match refreshed {
                Ok((new_jwt, head)) => {
                    let next_iat = agent_logic::auth::extract_iat_from_jwt(&new_jwt).unwrap_or(now);
                    let next_exp = agent_logic::auth::extract_exp_from_jwt(&new_jwt)
                        .unwrap_or_else(|| now.saturating_add(identity.ttl_secs));
                    debug!("JWT token refreshed (was expiring in {}s)", expires_at.saturating_sub(now));
                    *agent_logic::sync::write(&identity.token) = new_jwt;
                    *agent_logic::sync::write(&identity.minted_iat) = next_iat;
                    *agent_logic::sync::write(&identity.expires_at) = next_exp;
                    *agent_logic::sync::write(&identity.minted_head) = head;
                    *agent_logic::sync::write(&identity.minted_sid) = current_sid;
                }
                Err(e) => {
                    tracing::error!("Failed to refresh JWT: {}", e);
                    if sid_changed || (minted_sid_val.is_some() && now >= expires_at) {
                        return Err(tonic::Status::unauthenticated(format!(
                            "Failed to refresh agent session JWT: {e}"
                        )));
                    }
                }
            }
        }

        let token = agent_logic::sync::read(&identity.token).clone();
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", token)
                .parse()
                .map_err(|_| tonic::Status::internal("Failed to parse JWT token"))?,
        );
        Ok(request)
    }
}

/// Client-side time bounds of one ledger client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CallBounds {
    /// Deadline on one call or stream open, including the channel's reconnect wait.
    call: Duration,
    /// Longest wait for the next stream message.
    stream_idle: Duration,
    /// Bound on collecting one whole stream.
    stream_total: Duration,
}

impl CallBounds {
    fn for_request_timeout(request: Duration) -> Self {
        Self {
            call: request.saturating_add(CALL_DEADLINE_SLACK),
            stream_idle: transport::STREAM_IDLE_TIMEOUT,
            stream_total: request.saturating_add(STREAM_TOTAL_SLACK),
        }
    }

    fn for_request_secs(request_timeout_secs: Option<u64>) -> Self {
        let secs = request_timeout_secs.unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS);
        Self::for_request_timeout(Duration::from_secs(secs))
    }
}

fn channel_opts(connect_timeout_secs: Option<u64>, request_timeout_secs: Option<u64>) -> ChannelOpts {
    ChannelOpts {
        connect: Duration::from_secs(connect_timeout_secs.unwrap_or(DEFAULT_CONNECT_TIMEOUT_SECS)),
        tls: transport::TLS_HANDSHAKE_TIMEOUT,
        request: Some(Duration::from_secs(request_timeout_secs.unwrap_or(DEFAULT_REQUEST_TIMEOUT_SECS))),
        keepalive: true,
    }
}

/// Gap between a caller's outer wait and the client's own bound.
const OUTER_WAIT_SLACK: Duration = Duration::from_secs(5);

/// Outer wait for creating a client with these timeouts; above its own connect bound.
pub(crate) fn connect_wait(connect_timeout_secs: u64, request_timeout_secs: u64) -> Duration {
    channel_opts(Some(connect_timeout_secs), Some(request_timeout_secs))
        .connect_budget()
        .saturating_add(OUTER_WAIT_SLACK)
}

/// Outer wait for one call; above the client's own call deadline.
pub(crate) fn call_wait(request_timeout_secs: u64) -> Duration {
    CallBounds::for_request_secs(Some(request_timeout_secs)).call.saturating_add(OUTER_WAIT_SLACK)
}

/// Outer wait for a collected stream; above the open deadline plus the stream bound.
pub(crate) fn stream_wait(request_timeout_secs: u64) -> Duration {
    let bounds = CallBounds::for_request_secs(Some(request_timeout_secs));
    bounds.call.saturating_add(bounds.stream_total).saturating_add(OUTER_WAIT_SLACK)
}

/// A call that ended with a gRPC status: its code, for callers that act on it, and the text
/// these errors show.
#[derive(Debug)]
pub(crate) struct RpcStatus {
    pub(crate) code: tonic::Code,
    text: String,
}

impl std::fmt::Display for RpcStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

impl std::error::Error for RpcStatus {}

/// "<what> RPC failed (<code>): <message>", keeping the code.
pub(crate) fn status_error(what: &str, status: &tonic::Status) -> anyhow::Error {
    anyhow::Error::new(RpcStatus {
        code: status.code(),
        text: format!("{what} RPC failed ({}): {}", status.code(), status.message()),
    })
}

/// Run one gRPC call under `d`, recovering once from `4185` (`UnknownAgentSession`) by
/// idempotently re-registering the active session cert (0 party-key / KMS signatures).
/// Heap-boxed so callers' async state machines stay compact in unoptimized debug builds.
fn with_deadline_retry<'a, T, F, Fut>(
    d: Duration,
    what: &'static str,
    signer: &'a AgentSigner,
    mut make_call: F,
) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<T>> + Send + 'a>>
where
    T: Send + 'a,
    F: FnMut() -> Fut + Send + 'a,
    Fut: std::future::Future<Output = std::result::Result<tonic::Response<T>, tonic::Status>>
        + Send
        + 'a,
{
    Box::pin(async move {
        if let Err(e) = agent_logic::signer::SessionManager::ensure_active_or_reopen(signer).await {
            warn!("{what}: proactive ML-DSA-65 session reopen failed: {e}");
        }
        let mut retried = false;
        loop {
            match tokio::time::timeout(d, make_call()).await {
                Ok(Ok(response)) => return Ok(response.into_inner()),
                Ok(Err(status))
                    if !retried
                        && (agent_logic::signer::is_unknown_agent_session_status(&status)
                            || agent_logic::signer::is_local_expired_session_status(&status)) =>
                {
                    retried = true;
                    match agent_logic::signer::SessionManager::reopen_for_signer(signer).await {
                        Ok(true) => continue,
                        Ok(false) => return Err(status_error(what, &status)),
                        Err(e) => {
                            warn!("{what}: session recovery failed: {e}");
                            return Err(status_error(what, &status));
                        }
                    }
                }
                Ok(Err(s)) => return Err(status_error(what, &s)),
                Err(_) => {
                    return Err(anyhow!(
                        "{what} RPC failed (Unavailable): client deadline {d:?} exceeded"
                    ));
                }
            }
        }
    })
}

/// `work` bounded by `budget`; running out is an error naming `what`.
/// Only for work that commits nothing, as it is dropped on elapse.
pub(crate) async fn within<T>(
    what: &str,
    budget: Duration,
    work: impl std::future::Future<Output = Result<T>>,
) -> Result<T> {
    match tokio::time::timeout(budget, work).await {
        Ok(result) => result,
        Err(_) => Err(anyhow!("{what} did not finish within {budget:?}")),
    }
}

/// What a [`SubmitOptions::pre_sign`] hook sees: the verified prepared
/// transaction of one attempt, before it is signed.
pub struct PreSignContext<'a> {
    /// The command id of the prepared transaction (verified for strict operations).
    pub command_id: &'a str,
    pub transaction_id: &'a str,
    pub verification: &'a tx_verifier::VerificationResult,
    /// The facts read from the same bytes.
    pub facts: &'a Result<TxFacts, String>,
    /// The prepared transaction bytes the hash was computed over.
    pub prepared_transaction: &'a [u8],
}

/// What a ledger scan found for one Canton command id.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CommandSearch {
    /// Committed, in this update.
    Found(String),
    /// Not in the whole range scanned.
    NotFound,
    /// The scan did not cover the range: absence proves nothing.
    Unknown(String),
    /// Not in the range up to `scanned_to`, which is all the scan covered.
    Partial { scanned_to: i64, why: String },
}

/// A hook run before each signature; an error aborts that attempt unsigned.
pub type PreSign<'a> = &'a mut (dyn FnMut(&PreSignContext<'_>) -> Result<()> + Send);

/// Options of [`DAppProviderClient::submit_transaction_guarded`].
pub struct SubmitOptions<'a> {
    /// Attempts (prepare → sign → execute); at least one.
    pub max_retries: u32,
    pub pre_sign: Option<PreSign<'a>>,
}

/// The USDCx relay client: the channel and token of a [`DAppProviderClient`].
#[cfg(feature = "usdcx")]
pub(crate) type UsdcxRelayClient =
    orderbook_proto::orderbook::usdcx_relay_service_client::UsdcxRelayServiceClient<
        tonic::service::interceptor::InterceptedService<Channel, AuthInterceptor>,
    >;

#[cfg(feature = "usdcx")]
fn relay_client(channel: Channel, interceptor: AuthInterceptor) -> UsdcxRelayClient {
    orderbook_proto::orderbook::usdcx_relay_service_client::UsdcxRelayServiceClient::with_interceptor(
        channel,
        interceptor,
    )
    .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE)
}

/// Client for the DAppProviderService gRPC API (CIP-0103). Clones share the
/// channel and the token.
#[derive(Clone)]
pub struct DAppProviderClient {
    client: DAppProviderServiceClient<
        tonic::service::interceptor::InterceptedService<Channel, AuthInterceptor>,
    >,
    #[cfg(feature = "usdcx")]
    usdcx_relay: UsdcxRelayClient,
    bounds: CallBounds,
    /// The party id whose JWT this client carries. Used to bind fees
    /// authorization signatures to a specific party.
    party_id: String,
    signer: AgentSigner,
    /// Pre-configured ledger service public key for response signature verification
    ledger_service_public_key: [u8; 32],
    /// Optional auto-topup trigger. When set, every successful
    /// `submit_transaction` non-blockingly nudges the background topup
    /// runner (which owns its own DAppProviderClient and runs in a
    /// dedicated task — see [`crate::topup::TopupRunner::spawn`]).
    topup_trigger: Option<crate::topup::TopupTrigger>,
    /// `[verify]` and `[vetted_packages]` as installed when the client was made.
    signing: Arc<crate::control::SigningSettings>,
}

impl DAppProviderClient {
    /// Create a new DAppProviderClient (CIP-0103)
    /// Client that sends no authorization header, for the queries the RPC
    /// relays without authentication. Party-scoped calls will be rejected.
    pub async fn new_anonymous(
        grpc_url: &str,
        connection_timeout_secs: Option<u64>,
        request_timeout_secs: Option<u64>,
    ) -> Result<Self> {
        let channel =
            Self::create_channel(grpc_url, connection_timeout_secs, request_timeout_secs).await?;
        #[cfg(feature = "usdcx")]
        let usdcx_relay = relay_client(channel.clone(), AuthInterceptor { identity: None });
        let client =
            DAppProviderServiceClient::with_interceptor(channel, AuthInterceptor { identity: None })
                .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE);
        Ok(Self {
            client,
            #[cfg(feature = "usdcx")]
            usdcx_relay,
            bounds: CallBounds::for_request_secs(request_timeout_secs),
            party_id: String::new(),
            signer: AgentSigner::anonymous()?,
            ledger_service_public_key: [0u8; 32],
            topup_trigger: None,
            signing: crate::control::signing_settings(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        grpc_url: &str,
        party_id: &str,
        role: &str,
        private_key: impl IntoSealedPartyKey,
        ttl_secs: u64,
        node_name: Option<&str>,
        ledger_service_public_key: &[u8; 32],
        connection_timeout_secs: Option<u64>,
        request_timeout_secs: Option<u64>,
    ) -> Result<Self> {
        let signer = agent_logic::signer::resolve(private_key)?;
        Self::with_signer(
            grpc_url,
            party_id,
            role,
            signer,
            ttl_secs,
            node_name,
            ledger_service_public_key,
            connection_timeout_secs,
            request_timeout_secs,
        )
        .await
    }

    /// Build a `DAppProviderClient` from an already-resolved [`AgentSigner`].
    #[allow(clippy::too_many_arguments)]
    pub async fn with_signer(
        grpc_url: &str,
        party_id: &str,
        role: &str,
        signer: AgentSigner,
        ttl_secs: u64,
        node_name: Option<&str>,
        ledger_service_public_key: &[u8; 32],
        connection_timeout_secs: Option<u64>,
        request_timeout_secs: Option<u64>,
    ) -> Result<Self> {
        let sync_id = std::env::var("SYNCHRONIZER_ID").unwrap_or_default();
        let network = agent_logic::signer::slot_network(&signer.public_key()).unwrap_or_else(|| {
            agent_logic::config::infer_session_network(None, &sync_id, grpc_url).to_string()
        });
        Box::pin(agent_logic::signer::SessionManager::ensure_for_signer(
            &signer, grpc_url, &network, party_id, None, None,
        ))
        .await?;
        let channel = Self::create_channel(grpc_url, connection_timeout_secs, request_timeout_secs).await?;
        let interceptor = AuthInterceptor::with_signer(party_id, role, signer.clone(), ttl_secs, node_name)?;
        #[cfg(feature = "usdcx")]
        let usdcx_relay = relay_client(channel.clone(), interceptor.clone());
        let client = DAppProviderServiceClient::with_interceptor(channel, interceptor)
            .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE);
        Ok(Self {
            client,
            #[cfg(feature = "usdcx")]
            usdcx_relay,
            bounds: CallBounds::for_request_secs(request_timeout_secs),
            party_id: party_id.to_string(),
            signer,
            ledger_service_public_key: *ledger_service_public_key,
            topup_trigger: None,
            signing: crate::control::signing_settings(),
        })
    }

    /// Set call deadlines to match a channel built with this request timeout.
    pub fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.bounds = CallBounds::for_request_timeout(request_timeout);
        self
    }

    #[cfg(test)]
    fn with_bounds(mut self, bounds: CallBounds) -> Self {
        self.bounds = bounds;
        self
    }

    #[cfg(test)]
    fn with_signing(mut self, settings: crate::control::SigningSettings) -> Self {
        self.signing = Arc::new(settings);
        self
    }

    #[cfg(test)]
    pub(crate) fn call_deadline(&self) -> Duration {
        self.bounds.call
    }

    /// The USDCx relay of the rpc, on this client's channel and token.
    #[cfg(feature = "usdcx")]
    pub(crate) fn usdcx_relay(&self) -> UsdcxRelayClient {
        self.usdcx_relay.clone()
    }

    /// Attach an auto-topup trigger. After every successful submit, the
    /// trigger nudges the background topup runner (non-blocking). Call
    /// this only on the client used by the agent's main loop — never on
    /// the runner's own internal client.
    pub fn with_topup_trigger(mut self, trigger: crate::topup::TopupTrigger) -> Self {
        self.topup_trigger = Some(trigger);
        self
    }

    /// Create a DAppProviderClient from a pre-existing shared channel.
    ///
    /// Skips channel creation (no TCP+TLS handshake). Each client gets its own
    /// `AuthInterceptor` for JWT refresh, but shares the underlying HTTP/2 connection.
    /// Call deadlines assume the default request timeout; see [`Self::with_request_timeout`].
    pub fn from_channel(
        channel: Channel,
        party_id: &str,
        role: &str,
        private_key: impl IntoSealedPartyKey,
        ttl_secs: u64,
        node_name: Option<&str>,
        ledger_service_public_key: &[u8; 32],
    ) -> Result<Self> {
        let signer = agent_logic::signer::resolve(private_key)?;
        let interceptor = AuthInterceptor::with_signer(party_id, role, signer.clone(), ttl_secs, node_name)?;
        #[cfg(feature = "usdcx")]
        let usdcx_relay = relay_client(channel.clone(), interceptor.clone());
        let client = DAppProviderServiceClient::with_interceptor(channel, interceptor)
            .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE);
        Ok(Self {
            client,
            #[cfg(feature = "usdcx")]
            usdcx_relay,
            bounds: CallBounds::for_request_secs(None),
            party_id: party_id.to_string(),
            signer,
            ledger_service_public_key: *ledger_service_public_key,
            topup_trigger: None,
            signing: crate::control::signing_settings(),
        })
    }

    /// Create gRPC channel with optional TLS and timeouts
    ///
    /// The returned `Channel` is `Clone` and supports HTTP/2 multiplexing —
    /// it can be shared across multiple workers to avoid per-request TCP+TLS overhead.
    pub async fn create_channel(
        grpc_url: &str,
        connect_timeout_secs: Option<u64>,
        request_timeout_secs: Option<u64>,
    ) -> Result<Channel> {
        transport::connect_channel(grpc_url, channel_opts(connect_timeout_secs, request_timeout_secs))
            .await
            .context("Failed to connect to DAppProvider service")
    }

    // ========================================================================
    // Query RPCs
    // ========================================================================

    /// Get active contracts for the authenticated party (streaming RPC).
    ///
    /// A mid-stream error is a hard `Err`: a truncated snapshot must never
    /// masquerade as the full ACS — a partial list returned as `Ok` once drove
    /// the holdings cache to evict every live rung (the mainnet split storm).
    /// Callers that can use partial data ADDITIVELY should call
    /// [`Self::get_active_contracts_partial`] instead.
    pub async fn get_active_contracts(
        &mut self,
        template_filters: &[String],
    ) -> Result<Vec<ActiveContractInfo>> {
        let (contracts, complete) = self.get_active_contracts_partial(template_filters).await?;
        if !complete {
            return Err(anyhow!(
                "GetActiveContracts stream aborted mid-stream after {} contract(s) — snapshot incomplete",
                contracts.len()
            ));
        }
        Ok(contracts)
    }

    /// Streaming ACS fold that fails on an incomplete stream.
    ///
    /// Processes each `ActiveContractInfo` incrementally via `on_contract` without
    /// buffering the full `Vec<GetActiveContractsResponse>` in memory.
    pub async fn fold_active_contracts<Acc, F>(
        &mut self,
        template_filters: &[String],
        init: Acc,
        on_contract: F,
    ) -> Result<Acc>
    where
        F: FnMut(&mut Acc, ActiveContractInfo),
    {
        let (acc, seen, complete) = self
            .fold_active_contracts_counted(template_filters, init, on_contract)
            .await?;
        if !complete {
            return Err(anyhow!(
                "GetActiveContracts stream aborted mid-stream after {} contract(s) — snapshot incomplete",
                seen
            ));
        }
        Ok(acc)
    }

    /// Streaming ACS fold that reports completeness instead of failing on a
    /// mid-stream error. Processes each `ActiveContractInfo` incrementally so
    /// large snapshots never materialize the full protobuf stream in memory.
    pub async fn fold_active_contracts_partial<Acc, F>(
        &mut self,
        template_filters: &[String],
        init: Acc,
        on_contract: F,
    ) -> Result<(Acc, bool)>
    where
        F: FnMut(&mut Acc, ActiveContractInfo),
    {
        let (acc, _seen, complete) = self
            .fold_active_contracts_counted(template_filters, init, on_contract)
            .await?;
        Ok((acc, complete))
    }

    async fn fold_active_contracts_counted<Acc, F>(
        &mut self,
        template_filters: &[String],
        init: Acc,
        mut on_contract: F,
    ) -> Result<(Acc, usize, bool)>
    where
        F: FnMut(&mut Acc, ActiveContractInfo),
    {
        let req = GetActiveContractsRequest {
            template_filters: template_filters.to_vec(),
        };
        let client = self.client.clone();
        let stream = with_deadline_retry(self.bounds.call, "GetActiveContracts", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.get_active_contracts(r).await }
        })
        .await?;
        let ((acc, seen), end) = transport::fold_stream(
            stream,
            self.bounds.stream_idle,
            self.bounds.stream_total,
            (init, 0usize),
            |(acc, seen), response| {
                if let Some(contract) = response.contract {
                    *seen = seen.saturating_add(1);
                    on_contract(acc, contract);
                }
            },
        )
        .await;
        match &end {
            StreamEnd::Complete => {}
            StreamEnd::Error(e) => warn!(
                "GetActiveContracts stream error after {} contract(s): {}",
                seen,
                e
            ),
            incomplete => warn!(
                "GetActiveContracts stream incomplete after {} contract(s): {}",
                seen,
                incomplete
            ),
        }
        Ok((acc, seen, end.is_complete()))
    }

    /// Streaming ACS fetch that reports completeness instead of failing on a
    /// mid-stream error. `complete == false` means the stream broke partway:
    /// the returned contracts exist on the ledger and may be merged
    /// ADDITIVELY, but the list MUST NOT drive eviction/reconciliation.
    pub async fn get_active_contracts_partial(
        &mut self,
        template_filters: &[String],
    ) -> Result<(Vec<ActiveContractInfo>, bool)> {
        self.fold_active_contracts_partial(template_filters, Vec::new(), |contracts, contract| {
            contracts.push(contract);
        })
        .await
    }

    /// One page of the changes to the party's own unlocked holdings. An error with a gRPC
    /// status keeps its code ([`RpcStatus`]).
    pub(crate) async fn sync_holdings(&mut self, req: SyncHoldingsRequest) -> Result<SyncHoldingsResponse> {
        let client = self.client.clone();
        with_deadline_retry(self.bounds.call.min(SYNC_PAGE_DEADLINE), "SyncHoldings", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.sync_holdings(r).await }
        })
        .await
    }

    /// Get current ledger end offset
    pub async fn get_ledger_end(&mut self) -> Result<i64> {
        let client = self.client.clone();
        Ok(with_deadline_retry(self.bounds.call, "GetLedgerEnd", &self.signer, || {
            let mut c = client.clone();
            async move { c.get_ledger_end(GetLedgerEndRequest {}).await }
        })
        .await?
        .offset)
    }

    /// Ledger updates in an offset range (streaming RPC, collected into a Vec).
    /// `complete == false` means the stream ended early: the updates are only a prefix of the range.
    /// With `wait_secs` an answer may take that long when there is nothing new; the request
    /// timeout must be longer.
    pub async fn get_updates(
        &mut self,
        begin_exclusive: i64,
        end_inclusive: Option<i64>,
        template_filters: &[String],
        wait_secs: Option<u32>,
    ) -> Result<(Vec<GetUpdatesResponse>, bool)> {
        let req = GetUpdatesRequest {
            begin_exclusive,
            end_inclusive,
            template_filters: template_filters.to_vec(),
            wait_secs,
        };
        let client = self.client.clone();
        let stream = with_deadline_retry(self.bounds.call, "GetUpdates", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.get_updates(r).await }
        })
        .await?;
        let (updates, end) =
            transport::collect_stream(stream, self.bounds.stream_idle, self.bounds.stream_total).await;
        match &end {
            StreamEnd::Complete => {}
            StreamEnd::Error(e) => warn!("GetUpdates stream error: {}", e),
            incomplete => warn!(
                "GetUpdates stream incomplete after {} update(s): {}",
                updates.len(),
                incomplete
            ),
        }
        Ok((updates, end.is_complete()))
    }

    /// Get token balances
    pub async fn get_balances(&mut self) -> Result<Vec<TokenBalance>> {
        let client = self.client.clone();
        Ok(with_deadline_retry(self.bounds.call, "GetBalances", &self.signer, || {
            let mut c = client.clone();
            async move { c.get_balances(GetBalancesRequest {}).await }
        })
        .await?
        .balances)
    }

    /// Get off-chain prepaid traffic balance + credit limit for the
    /// authenticated party. Returns rust_decimal::Decimal values parsed at
    /// the boundary so callers don't have to handle decimal strings.
    pub async fn get_prepaid_traffic_balance(
        &mut self,
    ) -> Result<crate::PrepaidTrafficBalance> {
        let client = self.client.clone();
        let r = with_deadline_retry(self.bounds.call, "GetPrepaidTrafficBalance", &self.signer, || {
            let mut c = client.clone();
            async move { c.get_prepaid_traffic_balance(GetPrepaidTrafficBalanceRequest {}).await }
        })
        .await?;
        Ok(crate::PrepaidTrafficBalance {
            balance_cc: r.balance_cc.parse()
                .map_err(|e| anyhow!("invalid balance_cc '{}': {}", r.balance_cc, e))?,
            credit_limit_cc: r.credit_limit_cc.parse()
                .map_err(|e| anyhow!("invalid credit_limit_cc '{}': {}", r.credit_limit_cc, e))?,
            available_cc: r.available_cc.parse()
                .map_err(|e| anyhow!("invalid available_cc '{}': {}", r.available_cc, e))?,
            total_credited_cc: r.total_credited_cc.parse()
                .map_err(|e| anyhow!("invalid total_credited_cc '{}': {}", r.total_credited_cc, e))?,
            total_debited_cc: r.total_debited_cc.parse()
                .map_err(|e| anyhow!("invalid total_debited_cc '{}': {}", r.total_debited_cc, e))?,
            orderbook_fee_discount_pct: crate::parse_fee_discount_pct(&r.orderbook_fee_discount_pct),
        })
    }

    /// Fetch TransferPreapproval contracts
    pub async fn get_preapprovals(&mut self) -> Result<Vec<PreapprovalInfo>> {
        let client = self.client.clone();
        Ok(with_deadline_retry(self.bounds.call, "GetPreapprovals", &self.signer, || {
            let mut c = client.clone();
            async move { c.get_preapprovals(GetPreapprovalsRequest {}).await }
        })
        .await?
        .preapprovals)
    }

    /// Get DSO rates (CC/USD rate, current round)
    pub async fn get_dso_rates(&mut self) -> Result<GetDsoRatesResponse> {
        let client = self.client.clone();
        with_deadline_retry(self.bounds.call, "GetDsoRates", &self.signer, || {
            let mut c = client.clone();
            async move { c.get_dso_rates(GetDsoRatesRequest {}).await }
        })
        .await
    }

    /// Discover on-chain DvpProposal/Dvp contracts for active settlements
    pub async fn get_settlement_contracts(
        &mut self,
        settlement_ids: &[String],
    ) -> Result<Vec<DiscoveredContract>> {
        let req = GetSettlementContractsRequest {
            settlement_ids: settlement_ids.to_vec(),
        };
        let client = self.client.clone();
        Ok(with_deadline_retry(self.bounds.call, "GetSettlementContracts", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.get_settlement_contracts(r).await }
        })
        .await?
        .contracts)
    }

    /// Get unlocked amulets via the dedicated GetAmulets RPC
    pub async fn get_amulets(&mut self) -> Result<Vec<crate::acs_worker::AmuletInfo>> {
        use orderbook_proto::ledger::GetAmuletsRequest;

        let client = self.client.clone();
        let resp = with_deadline_retry(self.bounds.call, "GetAmulets", &self.signer, || {
            let mut c = client.clone();
            async move { c.get_amulets(GetAmuletsRequest {}).await }
        })
        .await?;

        Ok(resp
            .amulets
            .into_iter()
            .map(|a| crate::acs_worker::AmuletInfo {
                contract_id: a.contract_id,
                amount: a.amount.parse::<rust_decimal::Decimal>().unwrap_or(rust_decimal::Decimal::ZERO),
            })
            .collect())
    }

    /// Get amulets via GetActiveContracts with Amulet template filter (fallback)
    pub async fn get_amulets_via_acs(&mut self) -> Result<Vec<crate::acs_worker::AmuletInfo>> {
        let template = "#splice-amulet:Splice.Amulet:Amulet".to_string();
        let contracts = self.get_active_contracts(&[template]).await?;

        Ok(contracts
            .into_iter()
            .filter(|c| !c.template_id.contains("Locked"))
            .filter_map(|c| {
                let args = c.create_arguments?;
                let amount_str = args.fields.get("amount")
                    .and_then(|v| match &v.kind {
                        Some(prost_types::value::Kind::StructValue(s)) =>
                            s.fields.get("initialAmount"),
                        _ => None,
                    })
                    .and_then(|v| match &v.kind {
                        Some(prost_types::value::Kind::StringValue(s)) => Some(s.clone()),
                        _ => None,
                    })?;
                let amount = amount_str.parse::<rust_decimal::Decimal>().ok()?;
                Some(crate::acs_worker::AmuletInfo {
                    contract_id: c.contract_id,
                    amount,
                })
            })
            .collect())
    }

    // ========================================================================
    // Two-Phase Transaction RPCs
    // ========================================================================

    /// Prepare a transaction (Phase 1)
    ///
    /// Signs the request with our Ed25519 key and verifies the response signature
    /// from the ledger service.
    pub async fn prepare_transaction(
        &mut self,
        mut req: PrepareTransactionRequest,
    ) -> Result<PrepareTransactionResponse> {
        // Sign request
        let canonical = build_canonical_from_prepare_request(&req)?;
        let sig_data = self.signer.sign_request(&canonical)?;
        req.request_signature = Some(MessageSignature {
            signature: sig_data.signature_b64,
            public_key: sig_data.public_key_b64url,
            signing_scheme: sig_data.signing_scheme,
        });

        let client = self.client.clone();
        let response = with_deadline_retry(self.bounds.call, "PrepareTransaction", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.prepare_transaction(r).await }
        })
        .await?;

        // Verify response signature
        let resp_sig = response.response_signature.as_ref()
            .ok_or_else(|| anyhow!("Missing response_signature from ledger service"))?;

        self.verify_server_key(&resp_sig.public_key)?;

        let canonical_resp = canonical_prepare_response(
            &response.transaction_id,
            &response.prepared_transaction_hash,
            &response.command_id,
            &response.prepared_transaction,
            &response.hashing_scheme_version,
        );

        verify_canonical(&self.ledger_service_public_key, &canonical_resp, &resp_sig.signature, &resp_sig.signing_scheme)
            .context("PrepareTransaction response signature verification failed")?;

        // Independently verify the fees_signature, bound to (party,
        // transaction_id, fees_json). Out-of-band from the Canton-payload
        // signature so the multihash signature stays exactly what Canton
        // expects. The transaction_id binding makes the signature a
        // single-use token: the server's SessionStore consumes it on
        // execute, so any replay finds no session.
        let fees_sig = response.fees_signature.as_ref()
            .ok_or_else(|| anyhow!("Missing fees_signature from ledger service"))?;
        self.verify_server_key(&fees_sig.public_key)?;
        let fees_canonical = message_signing::canonical_tx_fees_authorization(
            &self.party_id,
            &response.transaction_id,
            &response.fees_json,
        );
        verify_canonical(&self.ledger_service_public_key, &fees_canonical, &fees_sig.signature, &fees_sig.signing_scheme)
            .context("PrepareTransaction fees_signature verification failed")?;

        Ok(response)
    }

    /// Execute a signed transaction (Phase 2)
    ///
    /// Signs the request with our Ed25519 key and verifies the response signature.
    /// `fees_json` MUST be the exact string echoed from the prepare response —
    /// the server tampering check will reject mismatches.
    pub async fn execute_transaction(
        &mut self,
        transaction_id: &str,
        signature: &str,
        fees_json: &str,
    ) -> Result<ExecuteTransactionResponse> {
        let authorization = self.signer.authorize(&[Spend::FeeConsent { key: transaction_id, fees_json }]).await?;
        self.execute_transaction_authorized(&authorization, transaction_id, signature, Vec::new(), fees_json).await
    }

    /// Build and locally sign an `ExecuteTransactionRequest` before transmitting over gRPC.
    ///
    /// Keeping local request/fee-consent signing separate from [`Self::send_signed_execute_request`]
    /// ensures pre-send signing failures fail fast without triggering post-send ledger recovery scans
    /// or `EXECUTE_OUTCOME_UNKNOWN`.
    fn build_signed_execute_request(
        &self,
        authorization: &Authorization,
        transaction_id: &str,
        signature: &str,
        party_signatures: Vec<CantonSignature>,
        fees_json: &str,
        fee_signatures: Option<Vec<message_signing::MessageSignatureData>>,
    ) -> Result<ExecuteTransactionRequest> {
        let canonical = if party_signatures.is_empty() {
            canonical_execute_request(transaction_id, signature)
        } else {
            let pairs: Vec<(String, String)> = party_signatures
                .iter()
                .map(|s| (s.signed_by.clone(), s.signature.clone()))
                .collect();
            message_signing::canonical_execute_request_v2(transaction_id, &pairs)
        };
        let sig_data = self.signer.sign_request(&canonical)?;

        // Q1: Off-chain fee debits are signed directly by the party key (2-of-2 operational for composite).
        let (fees_authorization, fees_authorizations) = if let Some(made) = fee_signatures {
            fee_fields(&self.signer, made, |d| MessageSignature {
                signature: d.signature_b64,
                public_key: d.public_key_b64url,
                signing_scheme: d.signing_scheme,
            })
        } else if needs_fee_consent(&self.signer, fees_json) {
            let consent = FeeConsent::Transaction {
                party_id: &self.party_id,
                transaction_id,
                fees_json,
            };
            if self.signer.is_composite() {
                let multi = self.signer.sign_fee_consent_multi(authorization, &consent)?;
                let protos = multi
                    .into_iter()
                    .map(|d| MessageSignature {
                        signature: d.signature_b64,
                        public_key: d.public_key_b64url,
                        signing_scheme: d.signing_scheme,
                    })
                    .collect();
                (None, protos)
            } else {
                let fees_auth_data = self.signer.sign_fee_consent(authorization, &consent)?;
                (
                    Some(MessageSignature {
                        signature: fees_auth_data.signature_b64,
                        public_key: fees_auth_data.public_key_b64url,
                        signing_scheme: fees_auth_data.signing_scheme,
                    }),
                    Vec::new(),
                )
            }
        } else {
            (None, Vec::new())
        };

        Ok(ExecuteTransactionRequest {
            transaction_id: transaction_id.to_string(),
            signature: signature.to_string(),
            fees_json: fees_json.to_string(),
            party_signatures,
            request_signature: Some(MessageSignature {
                signature: sig_data.signature_b64,
                public_key: sig_data.public_key_b64url,
                signing_scheme: sig_data.signing_scheme,
            }),
            fees_authorization,
            fees_authorizations,
        })
    }

    /// Transmit a pre-signed `ExecuteTransactionRequest` and verify the server's response signature.
    async fn send_signed_execute_request(
        &mut self,
        req: ExecuteTransactionRequest,
    ) -> Result<ExecuteTransactionResponse> {
        let client = self.client.clone();
        let response = with_deadline_retry(self.bounds.call, "ExecuteTransaction", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.execute_transaction(r).await }
        })
        .await?;

        // Verify response signature
        let resp_sig = response.response_signature.as_ref()
            .ok_or_else(|| anyhow!("Missing response_signature from ledger service"))?;

        self.verify_server_key(&resp_sig.public_key)?;

        let canonical_resp = canonical_execute_response(
            response.success,
            &response.update_id,
            response.contract_id.as_deref(),
            response.error_message.as_deref(),
            response.rewards_amount.as_deref(),
            response.rewards_round,
        );

        verify_canonical(&self.ledger_service_public_key, &canonical_resp, &resp_sig.signature, &resp_sig.signing_scheme)
            .context("ExecuteTransaction response signature verification failed")?;

        Ok(response)
    }

    /// [`Self::execute_transaction`] with the fee consent already authorized.
    async fn execute_transaction_authorized(
        &mut self,
        authorization: &Authorization,
        transaction_id: &str,
        signature: &str,
        party_signatures: Vec<CantonSignature>,
        fees_json: &str,
    ) -> Result<ExecuteTransactionResponse> {
        let req = self.build_signed_execute_request(
            authorization,
            transaction_id,
            signature,
            party_signatures,
            fees_json,
            None,
        )?;
        self.send_signed_execute_request(req).await
    }

    /// Verify the ledger service's response public key matches the configured key
    fn verify_server_key(&self, public_key_b64url: &str) -> Result<()> {
        let key = parse_public_key(public_key_b64url)
            .context("Failed to parse ledger service public key from response")?;

        if key != self.ledger_service_public_key {
            return Err(anyhow!(
                "Ledger service public key mismatch — response key does not match configured LEDGER_SERVICE_PUBLIC_KEY"
            ));
        }
        Ok(())
    }

    /// High-level: prepare, verify, sign, and execute a transaction
    ///
    /// Uses tx-verifier to inspect the PreparedTransaction and recompute its hash; only that
    /// hash, and only when it equals the server's, is signed.
    pub async fn submit_transaction(
        &mut self,
        req: PrepareTransactionRequest,
        expectation: &OperationExpectation,
        verbose: bool,
        dry_run: bool,
        force: bool,
    ) -> Result<ExecuteTransactionResponse> {
        self.submit_with_retries(req, expectation, verbose, dry_run, force, *MAX_RETRIES)
            .await
    }

    /// [`Self::submit_transaction`] with a chosen number of attempts and a
    /// hook that runs on every attempt after the prepared transaction passed
    /// verification and before it is signed. An error from the hook stops the
    /// submission with nothing signed for that attempt.
    pub async fn submit_transaction_guarded(
        &mut self,
        req: PrepareTransactionRequest,
        expectation: &OperationExpectation,
        verbose: bool,
        dry_run: bool,
        force: bool,
        opts: SubmitOptions<'_>,
    ) -> Result<ExecuteTransactionResponse> {
        let mut uncertain = None;
        let attempts = opts.max_retries.max(1);
        self.submit_attempts(req, expectation, verbose, dry_run, force, attempts, opts.pre_sign, None, &mut uncertain)
            .await
            .map_err(|e| mark_uncertain(e, uncertain.as_deref()))
    }

    /// As [`Self::submit_transaction`] for a payment, whose error is [`crate::Pending`] while it may
    /// be paid. A remote signer is asked for one transaction, since an order signs no second one.
    pub(crate) async fn submit_payment(
        &mut self,
        req: PrepareTransactionRequest,
        expectation: &OperationExpectation,
        verbose: bool,
        dry_run: bool,
        force: bool,
    ) -> Result<ExecuteTransactionResponse> {
        let max_retries = payment_tries(&self.signer, *MAX_RETRIES);
        let options = SubmitOptions { max_retries, pre_sign: None };
        let result = self
            .submit_transaction_guarded(req, expectation, verbose, dry_run, force, options)
            .await;
        payment_end(result, dry_run)
    }

    /// One attempt of a transaction `command` directs: the content check takes its
    /// command id, and `bind` runs right before the one signature.
    pub async fn submit_directed(
        &mut self,
        req: PrepareTransactionRequest,
        expectation: &OperationExpectation,
        command: &agent_control::Command,
        bind: PreSign<'_>,
    ) -> Result<ExecuteTransactionResponse> {
        let mut uncertain = None;
        self.submit_attempts(req, expectation, false, false, false, 1, Some(bind), Some(command), &mut uncertain)
            .await
            .map_err(|e| mark_uncertain(e, uncertain.as_deref()))
    }

    /// Scans the updates after `start_offset` for a transaction with `command_id`; a scan cut
    /// short says how far it got, so the next one resumes there.
    pub async fn find_command(&mut self, command_id: &str, start_offset: i64) -> CommandSearch {
        if start_offset <= 0 {
            return CommandSearch::Unknown("no ledger offset was recorded".into());
        }
        let current_end = match self.get_ledger_end().await {
            Ok(end) => end,
            Err(e) => return CommandSearch::Unknown(format!("ledger end unavailable: {e:#}")),
        };
        if current_end <= start_offset {
            return CommandSearch::NotFound;
        }
        let (updates, complete) = match self.get_updates(start_offset, Some(current_end), &[], None).await {
            Ok(scanned) => scanned,
            Err(e) => return CommandSearch::Unknown(format!("updates scan failed: {e:#}")),
        };
        match scan_updates(&updates, complete, command_id) {
            UpdateScan::Found(found) => CommandSearch::Found(found.update_id),
            UpdateScan::NotFound => CommandSearch::NotFound,
            UpdateScan::Unknown(why) => match last_offset(&updates).filter(|last| *last > start_offset) {
                Some(scanned_to) => CommandSearch::Partial { scanned_to, why },
                None => CommandSearch::Unknown(why),
            },
        }
    }

    async fn submit_with_retries(
        &mut self,
        req: PrepareTransactionRequest,
        expectation: &OperationExpectation,
        verbose: bool,
        dry_run: bool,
        force: bool,
        max_retries: u32,
    ) -> Result<ExecuteTransactionResponse> {
        let mut uncertain = None;
        self.submit_attempts(req, expectation, verbose, dry_run, force, max_retries, None, None, &mut uncertain)
            .await
            .map_err(|e| mark_uncertain(e, uncertain.as_deref()))
    }

    /// The attempt loop; `uncertain` names an execute that failed but may still commit.
    #[allow(clippy::too_many_arguments)]
    async fn submit_attempts(
        &mut self,
        req: PrepareTransactionRequest,
        expectation: &OperationExpectation,
        verbose: bool,
        dry_run: bool,
        force: bool,
        max_retries: u32,
        mut pre_sign: Option<PreSign<'_>>,
        directed: Option<&agent_control::Command>,
        uncertain: &mut Option<String>,
    ) -> Result<ExecuteTransactionResponse> {
        // A directed transaction is only ever signed by a linked agent, once, through its hook.
        if directed.is_some() && !(self.signer.strict() && !dry_run && !force && pre_sign.is_some()) {
            bail!("a directed transaction is signed only by a linked agent, once, through its binding");
        }
        // A linked agent hashes strictly, never forces, and checks the content first.
        let mut strict = self.signer.strict();
        if strict && force {
            bail!(FORCE_REFUSED_WHEN_LINKED);
        }
        let budget = SubmitBudget::new(SUBMIT_BUDGET);

        // Record ledger offset before attempting transaction (for update-based recovery)
        let start_offset = match self.get_ledger_end().await {
            Ok(offset) => {
                debug!("Recorded ledger offset before tx: {}", offset);
                offset
            }
            Err(e) => {
                warn!("Failed to get ledger offset, update-based recovery disabled: {}", e);
                0
            }
        };

        for attempt in 0..max_retries {
            let attempt_no = attempt.saturating_add(1);
            let attempt_started = tokio::time::Instant::now();
            // 1. Prepare (fresh contracts each attempt — contracts may become stale).
            //    A prepare failure propagates out of submit_transaction, so signal
            //    the ledger-health breaker here too — otherwise an outage that
            //    manifests at prepare (participant / ledger-service unreachable)
            //    would never trip it and the agent would keep quoting into it.
            let mut prepared = match self.prepare_transaction(req.clone()).await {
                Ok(p) => p,
                Err(e) => {
                    let msg = format!("{:#}", e);
                    let unreachable = agent_logic::ledger_health::is_sequencer_unreachable(&msg);
                    if unreachable {
                        agent_logic::ledger_health::record_submit_failure();
                    }
                    // Background archival ops routinely race the counterparty's
                    // archive; an archived-contract refusal there is expected.
                    let label = classify_submit_error(&msg);
                    let background_gone = is_background_op(req.operation)
                        && matches!(
                            label,
                            "CONTRACT_NOT_FOUND" | "INACTIVE_CONTRACTS" | "LOCKED_CONTRACTS"
                        );
                    report_submit_error(
                        if unreachable {
                            "CONNECTION_ERROR"
                        } else if background_gone {
                            label
                        } else {
                            "SERVER_ERROR"
                        },
                        if background_gone { "warning" } else { "error" },
                        "ledger_client.prepare",
                        &self.party_id,
                        None,
                        expectation,
                        req.operation,
                        attempt_no,
                        &msg,
                    );
                    return Err(e);
                }
            };

            // 2. Verify transaction and compute hash, reading its facts alongside
            //    (the bytes stay for the pre-sign hook)
            let prepared_bytes: Arc<[u8]> = std::mem::take(&mut prepared.prepared_transaction).into();
            let (verification, facts) = verify_with_facts(
                Arc::clone(&prepared_bytes),
                prepared.prepared_transaction_hash.clone(),
                prepared.hashing_scheme_version.clone(),
                expectation.clone(),
                self.signing.verify_mode(strict),
                verbose,
                self.party_id.clone(),
            )
            .await;
            log_prepared(
                &format!(
                    "Transaction prepared: id={}, command_id={}, traffic={}",
                    prepared.transaction_id,
                    prepared.command_id,
                    prepared
                        .traffic_estimate
                        .as_ref()
                        .map(|t| t.total_bytes)
                        .unwrap_or(0),
                ),
                verification.as_ref().ok().map(|v| &v.packages),
            );
            let mut verification = verification?;

            for w in &verification.warnings {
                warn!("TX verification: {}", w);
            }

            if dry_run {
                agent_logic::out!("--- DRY RUN ---");
                agent_logic::out!("Inspection: {}", if verification.accepted { "ACCEPTED" } else { "REJECTED" });
                agent_logic::out!("Summary: {}", verification.summary);
                if let Some(reason) = &verification.rejection_reason {
                    agent_logic::out!("Rejection: {}", reason);
                }
                for w in &verification.warnings {
                    agent_logic::out!("Warning: {}", w);
                }
                let hash_status = match &verification.hash_check {
                    HashCheck::Match => format!("MATCH ({})", hex::encode(verification.computed_hash)),
                    HashCheck::Mismatch { server_hex, computed_hex } => {
                        format!("MISMATCH (server={server_hex}, computed={computed_hex}); nothing would be signed")
                    }
                    HashCheck::Uncomputed { reason } => format!("NOT COMPUTED ({reason}); nothing would be signed"),
                };
                agent_logic::out!("Hash: {}", hash_status);
                let checks = dry_run_signing_checks(
                    self.signer.guard(),
                    self.signer.strict(),
                    &self.signing,
                    &self.party_id,
                    expectation,
                    crate::control::OwnRequest::Ledger(req.params.as_ref()),
                    &verification,
                    &facts,
                    &prepared_bytes,
                )
                .await;
                for line in checks {
                    agent_logic::out!("{line}");
                }
                agent_logic::out!("--- NOT SIGNED, NOT EXECUTED ---");
                return Ok(ExecuteTransactionResponse {
                    success: false,
                    update_id: String::new(),
                    contract_id: None,
                    error_message: Some("dry run — not executed".to_string()),
                    traffic: prepared.traffic_estimate,
                    rewards_amount: None,
                    rewards_round: None,
                    response_signature: None,
                    created_contracts: vec![],
                    transaction_status: 0,
                    provider_error: None,
                });
            }

            // Only a field check's refusal of an operation that is not strict may be forced, and
            // never by a linked agent: the transaction is verified again with that check only
            // observed, so its hash must still match. A hash or structural refusal always stands.
            let forceable = verification.refusal.is_some_and(|kind| kind.forceable(expectation));
            if !verification.accepted && force && !strict && forceable {
                warn!(
                    "Transaction verification REJECTED but --force is set, proceeding: {}",
                    verification.rejection_reason.as_deref().unwrap_or("unknown")
                );
                verification = verify_bounded(
                    Arc::clone(&prepared_bytes),
                    prepared.prepared_transaction_hash.clone(),
                    prepared.hashing_scheme_version.clone(),
                    expectation.clone(),
                    self.signing.forced_mode(),
                    verbose,
                )
                .await?;
            }
            // Read again: a link may have landed since the prepare, and the guard moves only forward.
            // A transaction verified as the agent was is verified again as it now is, before any
            // signature: a linked agent enforces every check.
            let verified_strict = strict;
            strict = self.signer.strict();
            if strict && force {
                bail!(FORCE_REFUSED_WHEN_LINKED);
            }
            if strict != verified_strict && verification.accepted {
                verification = verify_bounded(
                    Arc::clone(&prepared_bytes),
                    prepared.prepared_transaction_hash.clone(),
                    prepared.hashing_scheme_version.clone(),
                    expectation.clone(),
                    self.signing.verify_mode(strict),
                    verbose,
                )
                .await?;
            }
            if !verification.accepted {
                let reason = verification.rejection_reason.unwrap_or_default();
                // A local verifier rejection on the DVP (fund-moving) path
                // may indicate tampering — critical, mirroring the atomic
                // path.
                report_submit_error(
                    "VALIDATION_ERROR",
                    "critical",
                    "ledger_client.verify",
                    &self.party_id,
                    Some(&prepared.command_id),
                    expectation,
                    req.operation,
                    attempt_no,
                    &format!("{VERIFICATION_REJECTED}: {reason}"),
                );
                anyhow::bail!("{VERIFICATION_REJECTED}: {}", reason);
            }

            // 3. The only hash ever signed: computed here, and equal to the server's
            let hash_to_sign = select_hash_to_sign(&verification)?;
            if strict {
                check_linked_content(
                    &self.party_id,
                    expectation,
                    crate::control::OwnRequest::Ledger(req.params.as_ref()),
                    &verification,
                    &facts,
                    directed,
                    &prepared.command_id,
                    req.operation,
                    attempt_no,
                    "ledger_client.content",
                )?;
            } else if directed.is_some() {
                bail!("a directed transaction is signed only by a linked agent; nothing was signed");
            }
            let hash_check = &verification.hash_check;
            check_packages_before_signing(self.signer.guard(), &self.signing, &prepared_bytes, hash_check, &prepared.command_id)
                .await?;
            if let Some(hook) = pre_sign.as_mut() {
                hook(&PreSignContext {
                    command_id: &prepared.command_id,
                    transaction_id: &prepared.transaction_id,
                    verification: &verification,
                    facts: &facts,
                    prepared_transaction: &prepared_bytes,
                })
                .context("refused before signing")?;
            }

            crate::tx_capture::before_signing(crate::tx_capture::Signing {
                party: &self.party_id,
                expectation,
                request: crate::tx_capture::Request::Ledger(&req),
                prepared_transaction: &prepared_bytes,
                server_hash_base64: &prepared.prepared_transaction_hash,
                hashing_scheme_version: &prepared.hashing_scheme_version,
                command_id: &prepared.command_id,
                fees_json: &prepared.fees_json,
                verification: &verification,
            });

            let authorization = self
                .signer
                .authorize(&[
                    Spend::Transaction { transaction_id: &prepared.transaction_id },
                    Spend::FeeConsent { key: &prepared.transaction_id, fees_json: &prepared.fees_json },
                ])
                .await?;
            if self.signer.strict() != strict {
                self.signer.release(authorization).await;
                bail!("the control state changed before signing; nothing was signed: retry");
            }
            let (expectation_json, own_request) = remote_context(&self.signer, expectation, &req);
            let context = TxContext {
                prepared_transaction: &prepared_bytes,
                hashing_scheme_version: &prepared.hashing_scheme_version,
                server_hash_b64: &prepared.prepared_transaction_hash,
                expectation_json: &expectation_json,
                own_request: OwnRequestBytes::Ledger(&own_request),
                transaction_id: &prepared.transaction_id,
                command_id: &prepared.command_id,
                ledger_signatures: LedgerSignatures {
                    prepare: prepared.response_signature.as_ref().map_or("", |s| s.signature.as_str()),
                    fees: prepared.fees_signature.as_ref().map_or("", |s| s.signature.as_str()),
                },
            };
            let consent = FeeConsent::Transaction {
                party_id: &self.party_id,
                transaction_id: &prepared.transaction_id,
                fees_json: &prepared.fees_json,
            };
            let fee = needs_fee_consent(&self.signer, &prepared.fees_json).then_some(&consent);
            let signed = self
                .signer
                .sign_transaction_with_fees_async(&authorization, &hash_to_sign, &context, fee)
                .await?;
            let request = crate::control::OwnRequest::Ledger(req.params.as_ref());
            crate::control_survey::record_signed_observed(expectation, &self.party_id, request, &verification, &facts, strict, &prepared_bytes);

            // 4. Execute: sign request locally BEFORE sending so pre-send signing failures
            //    return immediately without post-send recovery scans or EXECUTE_OUTCOME_UNKNOWN.
            //    Echo back the server's fees_json verbatim — the server tampering check rejects
            //    substitutions.
            let exec_req = match self.build_signed_execute_request(
                &authorization,
                &prepared.transaction_id,
                &signed.signature,
                signed.party_signatures,
                &prepared.fees_json,
                signed.fee_signatures,
            ) {
                Ok(r) => r,
                Err(e) => {
                    self.signer.release(authorization).await;
                    return Err(e);
                }
            };
            let result = match self.send_signed_execute_request(exec_req).await {
                Ok(r) => r,
                Err(e) => {
                    // gRPC/network error — transaction may have succeeded
                    let recovery = self
                        .recover_after_execute_error(
                            e,
                            &prepared.command_id,
                            start_offset,
                            RECOVERY_SCAN_DELAY,
                            expectation,
                            req.operation,
                            attempt_no,
                        )
                        .await;
                    let e = match recovery {
                        ExecuteRecovery::Recovered(recovered) => return Ok(*recovered),
                        ExecuteRecovery::Stop(err) => return Err(err),
                        ExecuteRecovery::Retry(e) => {
                            self.signer.release(authorization).await;
                            e
                        }
                    };
                    // Not seen on the ledger yet is no proof it never commits
                    if uncertain.is_none() {
                        *uncertain = Some(prepared.command_id.clone());
                    }
                    let delay_ms = backoff_ms(attempt);
                    let wait = Duration::from_millis(delay_ms);
                    if budget.allows_retry(attempt_no, max_retries, wait, attempt_started.elapsed(), &prepared.command_id) {
                        warn!(
                            "Retrying after execute error (attempt {}/{}): {:#} — in {}ms [{}]",
                            attempt_no, max_retries, e, delay_ms, prepared.command_id
                        );
                        tokio::time::sleep(wait).await;
                        continue;
                    }
                    // Terminal failure for this submission (retries exhausted). Signal
                    // the ledger-health breaker once per submit_transaction call, only
                    // for true sequencer-unreachable errors (not business rejections).
                    let msg = format!("{:#}", e);
                    let unreachable = agent_logic::ledger_health::is_sequencer_unreachable(&msg);
                    if unreachable {
                        agent_logic::ledger_health::record_submit_failure();
                    }
                    report_submit_error(
                        if unreachable { "CONNECTION_ERROR" } else { "SERVER_ERROR" },
                        "error",
                        "ledger_client.execute",
                        &self.party_id,
                        Some(&prepared.command_id),
                        expectation,
                        req.operation,
                        attempt_no,
                        &msg,
                    );
                    return Err(e);
                }
            };

            if !result.success {
                let error_msg = result.error_message.as_deref().unwrap_or("unknown error");

                // SEQUENCER_BACKPRESSURE: pause background housekeeping regardless of retry outcome
                if error_msg.contains("SEQUENCER_BACKPRESSURE") {
                    warn!(
                        "SEQUENCER_BACKPRESSURE detected (attempt {}/{}), pausing background {}s [{}]",
                        attempt_no, max_retries, *BACKGROUND_PAUSE_SECS, prepared.command_id
                    );
                    signal_sequencer_backpressure();

                    // Background housekeeping gives up on the first push-back
                    // instead of spending MAX_RETRIES more prepare/execute
                    // round-trips on a sequencer that just said it is full. The
                    // error text (SEQUENCER_BACKPRESSURE) reaches the caller
                    // intact so it can classify this as "try later", not a fault.
                    if is_background_op(req.operation) {
                        report_submit_error(
                            "SEQUENCER_BACKPRESSURE",
                            "warning",
                            "ledger_client.execute",
                            &self.party_id,
                            Some(&prepared.command_id),
                            expectation,
                            req.operation,
                            attempt_no,
                            error_msg,
                        );
                        anyhow::bail!("Transaction failed: {}", error_msg);
                    }
                }

                // DUPLICATE_COMMAND: check ledger updates before giving up
                if error_msg.contains("DUPLICATE_COMMAND") {
                    if start_offset > 0 {
                        tokio::time::sleep(RECOVERY_SCAN_DELAY).await;
                        match self.find_transaction_in_updates(&prepared.command_id, start_offset).await {
                            UpdateScan::Found(recovered) => {
                                info!("DUPLICATE_COMMAND recovered via ledger updates: command_id={}, update_id={}",
                                    prepared.command_id, recovered.update_id);
                                agent_logic::ledger_health::record_submit_success();
                                return Ok(*recovered);
                            }
                            UpdateScan::NotFound => {}
                            UpdateScan::Unknown(why) => {
                                warn!("DUPLICATE_COMMAND: ledger scan incomplete ({why}) [{}]", prepared.command_id);
                            }
                        }
                    }
                    // The command was accepted by the ledger (duplicate) — ledger is up.
                    agent_logic::ledger_health::record_submit_success();
                    report_submit_error(
                        "DUPLICATE_COMMAND",
                        "warning",
                        "ledger_client.execute",
                        &self.party_id,
                        Some(&prepared.command_id),
                        expectation,
                        req.operation,
                        attempt_no,
                        error_msg,
                    );
                    anyhow::bail!("Command already submitted (DUPLICATE_COMMAND): {}", error_msg);
                }

                // INACTIVE_CONTRACTS: contract was consumed/archived between
                // prepare and execute. Re-prepare to get fresh CIDs from ACS.
                if error_msg.contains("INACTIVE_CONTRACTS") {
                    // Background archival ops pin their contract id, so a
                    // re-prepare cannot help — give up on the first failure.
                    if is_background_op(req.operation) {
                        report_submit_error(
                            "INACTIVE_CONTRACTS",
                            "warning",
                            "ledger_client.execute",
                            &self.party_id,
                            Some(&prepared.command_id),
                            expectation,
                            req.operation,
                            attempt_no,
                            error_msg,
                        );
                        anyhow::bail!("Transaction failed: {}", error_msg);
                    }
                    if budget.allows_retry(
                        attempt_no,
                        max_retries,
                        INACTIVE_RETRY_DELAY,
                        attempt_started.elapsed(),
                        &prepared.command_id,
                    ) {
                        warn!(
                            "INACTIVE_CONTRACTS (attempt {}/{}), re-preparing with fresh CIDs in 2s [{}]",
                            attempt_no, max_retries, prepared.command_id
                        );
                        tokio::time::sleep(INACTIVE_RETRY_DELAY).await;
                        continue;
                    }
                    report_submit_error(
                        "INACTIVE_CONTRACTS",
                        "error",
                        "ledger_client.execute",
                        &self.party_id,
                        Some(&prepared.command_id),
                        expectation,
                        req.operation,
                        attempt_no,
                        error_msg,
                    );
                    anyhow::bail!("INACTIVE_CONTRACTS after {} attempts: {}", attempt_no, error_msg);
                }

                // A locked contract is being consumed by a competing transaction;
                // background archival ops give up rather than re-contend.
                if error_msg.contains("LOCKED_CONTRACTS") && is_background_op(req.operation) {
                    report_submit_error(
                        "LOCKED_CONTRACTS",
                        "warning",
                        "ledger_client.execute",
                        &self.party_id,
                        Some(&prepared.command_id),
                        expectation,
                        req.operation,
                        attempt_no,
                        error_msg,
                    );
                    anyhow::bail!("Transaction failed: {}", error_msg);
                }

                // The participant may have taken it: look on the ledger before any retry
                if !server_failure_is_definite(error_msg) {
                    let recovery = self
                        .recover_after_execute_error(
                            anyhow!("{error_msg}"),
                            &prepared.command_id,
                            start_offset,
                            RECOVERY_SCAN_DELAY,
                            expectation,
                            req.operation,
                            attempt_no,
                        )
                        .await;
                    match recovery {
                        ExecuteRecovery::Recovered(recovered) => return Ok(*recovered),
                        ExecuteRecovery::Stop(err) => return Err(err),
                        ExecuteRecovery::Retry(_) if uncertain.is_none() => {
                            *uncertain = Some(prepared.command_id.clone());
                        }
                        ExecuteRecovery::Retry(_) => {}
                    }
                }

                let delay_ms = backoff_ms(attempt);
                let wait = Duration::from_millis(delay_ms);
                if budget.allows_retry(attempt_no, max_retries, wait, attempt_started.elapsed(), &prepared.command_id) {
                    warn!(
                        "Transaction error (attempt {}/{}): {} — retrying in {}ms [{}]",
                        attempt_no, max_retries, error_msg, delay_ms, prepared.command_id
                    );
                    tokio::time::sleep(wait).await;
                    continue;
                }
                // Terminal failure for this submission (retries exhausted). Signal the
                // ledger-health breaker once per call, only for sequencer-unreachable
                // errors (SEQUENCER_BACKPRESSURE already handled above via its own pause).
                let unreachable = agent_logic::ledger_health::is_sequencer_unreachable(error_msg);
                if unreachable {
                    agent_logic::ledger_health::record_submit_failure();
                }
                report_submit_error(
                    classify_submit_error(error_msg),
                    "error",
                    "ledger_client.execute",
                    &self.party_id,
                    Some(&prepared.command_id),
                    expectation,
                    req.operation,
                    attempt_no,
                    error_msg,
                );
                anyhow::bail!("Transaction failed: {}", error_msg);
            }

            // Successful submission — the ledger is reachable; clear the
            // ledger-health breaker so RFQ quoting resumes.
            agent_logic::ledger_health::record_submit_success();

            // Post-success: nudge the auto-topup runner. Non-blocking;
            // the runner has its own task and its own client, so this
            // never recurses or blocks the caller.
            if let Some(trigger) = self.topup_trigger.as_ref() {
                trigger.nudge();
            }

            return Ok(result);
        }

        Err(anyhow!("Transaction submit: retry loop exhausted after {max_retries} attempt(s)"))
    }

    /// After an execute RPC error, check the ledger (when recovery is on) for the command.
    #[allow(clippy::too_many_arguments)]
    async fn recover_after_execute_error(
        &mut self,
        e: anyhow::Error,
        command_id: &str,
        start_offset: i64,
        scan_delay: Duration,
        expectation: &OperationExpectation,
        operation: i32,
        attempt_no: u32,
    ) -> ExecuteRecovery {
        if start_offset <= 0 {
            return ExecuteRecovery::Retry(e);
        }
        warn!("Execute error: {:#} — checking ledger updates", e);
        tokio::time::sleep(scan_delay).await;
        match self.find_transaction_in_updates(command_id, start_offset).await {
            UpdateScan::Found(recovered) => {
                info!("Transaction recovered via ledger updates: command_id={}, update_id={}",
                    command_id, recovered.update_id);
                // The tx landed despite the gRPC error — ledger is reachable.
                agent_logic::ledger_health::record_submit_success();
                ExecuteRecovery::Recovered(recovered)
            }
            UpdateScan::NotFound => ExecuteRecovery::Retry(e),
            UpdateScan::Unknown(why) => {
                let msg = format!("{e:#}");
                let unreachable = agent_logic::ledger_health::is_sequencer_unreachable(&msg);
                if unreachable {
                    agent_logic::ledger_health::record_submit_failure();
                }
                let detail =
                    format!("{EXECUTE_OUTCOME_UNKNOWN}: ledger scan incomplete ({why}); not retried: {msg}");
                report_submit_error(
                    if unreachable { "CONNECTION_ERROR" } else { "SERVER_ERROR" },
                    "error",
                    "ledger_client.execute",
                    &self.party_id,
                    Some(command_id),
                    expectation,
                    operation,
                    attempt_no,
                    &detail,
                );
                ExecuteRecovery::Stop(anyhow!("{detail}"))
            }
        }
    }

    /// Search ledger updates for a transaction with the given command_id.
    /// Follows the pattern from dvp_settle.rs find_dvp_settle_update().
    async fn find_transaction_in_updates(
        &mut self,
        command_id: &str,
        start_offset: i64,
    ) -> UpdateScan {
        let current_end = match self.get_ledger_end().await {
            Ok(end) => end,
            Err(e) => return UpdateScan::Unknown(format!("ledger end unavailable: {e:#}")),
        };
        if current_end <= start_offset {
            return UpdateScan::NotFound;
        }

        match self.get_updates(start_offset, Some(current_end), &[], None).await {
            Ok((updates, complete)) => scan_updates(&updates, complete, command_id),
            Err(e) => UpdateScan::Unknown(format!("updates scan failed: {e:#}")),
        }
    }

    /// Request tokens from the faucet
    pub async fn request_faucet(&mut self, mut req: FaucetRequest) -> Result<FaucetResponse> {
        // Sign the request
        let canonical = canonical_params_faucet(
            &req.token_name, &req.token_admin, &req.ticket, req.dry_run,
        );
        let canonical_bytes = canonical_prepare_request(0, &canonical);
        let sig_data = self.signer.sign_request(&canonical_bytes)?;
        req.request_signature = Some(MessageSignature {
            signature: sig_data.signature_b64,
            public_key: sig_data.public_key_b64url,
            signing_scheme: sig_data.signing_scheme,
        });

        let client = self.client.clone();
        with_deadline_retry(self.bounds.call, "RequestFaucet", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.request_faucet(r).await }
        })
        .await
    }

    /// List instruments supported by the faucet (drives both faucet calls and
    /// CIP-56 preapproval creation on the agent side).
    pub async fn list_faucet_instruments(&mut self) -> Result<Vec<FaucetInstrument>> {
        let client = self.client.clone();
        Ok(with_deadline_retry(self.bounds.call, "ListFaucetInstruments", &self.signer, || {
            let mut c = client.clone();
            async move { c.list_faucet_instruments(ListFaucetInstrumentsRequest {}).await }
        })
        .await?
        .instruments)
    }

    /// Typed-status variant of [`Self::list_faucet_instruments`] so onboarding can retry transient gRPC statuses.
    pub async fn try_list_faucet_instruments(
        &mut self,
    ) -> std::result::Result<Vec<FaucetInstrument>, tonic::Status> {
        let mut client = self.client.clone();
        let signer = self.signer.clone();
        let deadline = self.bounds.call;
        Box::pin(async move {
            if let Err(e) =
                agent_logic::signer::SessionManager::ensure_active_or_reopen(&signer).await
            {
                warn!("ListFaucetInstruments: proactive ML-DSA-65 session reopen failed: {e}");
            }
            let mut retried = false;
            loop {
                let call = client.list_faucet_instruments(ListFaucetInstrumentsRequest {});
                match tokio::time::timeout(deadline, call).await {
                    Ok(Ok(resp)) => return Ok(resp.into_inner().instruments),
                    Ok(Err(status))
                        if !retried
                            && (agent_logic::signer::is_unknown_agent_session_status(&status)
                                || agent_logic::signer::is_local_expired_session_status(
                                    &status,
                                )) =>
                    {
                        retried = true;
                        if matches!(
                            agent_logic::signer::SessionManager::reopen_for_signer(&signer).await,
                            Ok(true)
                        ) {
                            continue;
                        }
                        return Err(status);
                    }
                    Ok(Err(status)) => return Err(status),
                    Err(_) => {
                        return Err(tonic::Status::deadline_exceeded(format!(
                            "ListFaucetInstruments client deadline {deadline:?} exceeded"
                        )));
                    }
                }
            }
        })
        .await
    }

    // ========================================================================
    // Off-chain processing-fee payment (DVP and allocation processing fees).
    //
    // Two-phase flow mirrors PrepareTransaction / ExecuteTransaction. Each
    // call pays exactly ONE fee (DVP or allocation). The two are independent —
    // settlement.rs invokes `pay_processing_fee("dvp", ...)` and
    // `pay_processing_fee("allocate", ...)` at separate steps, and the
    // allocate call only happens if the cloud-agent reaches the Allocate
    // step (i.e. the counterparty has allocated).
    // ========================================================================

    /// Phase 1: ask the server to compute the processing fee in CC and
    /// return a signed schedule + a single-use `session_id`. Verifies BOTH
    /// `response_signature` (full canonical including session_id) and
    /// `fees_signature` (context-bound canonical_pay_fee_authorization
    /// covering party + session_id + proposal_id + fee_type + fees_json).
    pub async fn prepare_pay_fee(
        &mut self,
        proposal_id: &str,
        fee_type: &str,
    ) -> Result<PreparePayFeeResponse> {
        // Sign the request canonical.
        let canonical = message_signing::canonical_prepare_pay_fee_request(proposal_id, fee_type);
        let sig_data = self.signer.sign_request(&canonical)?;

        let req = PreparePayFeeRequest {
            proposal_id: proposal_id.to_string(),
            fee_type: fee_type.to_string(),
            request_signature: Some(MessageSignature {
                signature: sig_data.signature_b64,
                public_key: sig_data.public_key_b64url,
                signing_scheme: sig_data.signing_scheme,
            }),
        };
        let client = self.client.clone();
        let response = with_deadline_retry(self.bounds.call, "PreparePayFee", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.prepare_pay_fee(r).await }
        })
        .await?;

        // Verify response_signature over the full canonical (includes session_id).
        let resp_sig = response
            .response_signature
            .as_ref()
            .ok_or_else(|| anyhow!("Missing response_signature from ledger service"))?;
        self.verify_server_key(&resp_sig.public_key)?;
        let canonical_resp = message_signing::canonical_prepare_pay_fee_response(
            &response.proposal_id,
            &response.fee_type,
            &response.fees_json,
            &response.session_id,
        );
        verify_canonical(
            &self.ledger_service_public_key,
            &canonical_resp,
            &resp_sig.signature,
            &resp_sig.signing_scheme,
        )
        .context("PreparePayFee response signature verification failed")?;

        // Independently verify fees_signature over the context-bound payload.
        // Bound to: party + session_id + proposal_id + fee_type + fees_json.
        let fees_sig = response
            .fees_signature
            .as_ref()
            .ok_or_else(|| anyhow!("Missing fees_signature from ledger service"))?;
        self.verify_server_key(&fees_sig.public_key)?;
        let fees_canonical = message_signing::canonical_pay_fee_authorization(
            &self.party_id,
            &response.session_id,
            &response.proposal_id,
            &response.fee_type,
            &response.fees_json,
        );
        verify_canonical(
            &self.ledger_service_public_key,
            &fees_canonical,
            &fees_sig.signature,
            &fees_sig.signing_scheme,
        )
        .context("PreparePayFee fees_signature verification failed")?;

        Ok(response)
    }

    /// Phase 2: echo the schedule back. Both signatures cover the full
    /// context (party + session_id + proposal_id + fee_type + fees_json),
    /// pinning the authorization to the single-use server-issued session.
    pub async fn execute_pay_fee(
        &mut self,
        proposal_id: &str,
        fee_type: &str,
        fees_json: &str,
        session_id: &str,
        fees_signature_b64: &str,
    ) -> Result<ExecutePayFeeResponse> {
        let canonical = message_signing::canonical_execute_pay_fee_request(
            proposal_id, fee_type, fees_json, session_id,
        );
        let sig_data = self.signer.sign_request(&canonical)?;

        let consent = FeeConsent::PayFee { party_id: &self.party_id, session_id, proposal_id, fee_type, fees_json };
        let authorization = self.signer.authorize(&[consent.spend()]).await?;
        let (fees_authorization, fees_authorizations) = if self.signer.is_composite() {
            let server_signature = BASE64
                .decode(fees_signature_b64)
                .context("the ledger service's fee signature is not base64")?;
            let multi = self
                .signer
                .sign_attested_fee_consent_multi(&authorization, &consent, &server_signature)?;
            let protos = multi
                .into_iter()
                .map(|d| MessageSignature {
                    signature: d.signature_b64,
                    public_key: d.public_key_b64url,
                    signing_scheme: d.signing_scheme,
                })
                .collect();
            (None, protos)
        } else {
            let fees_auth_data = self.signer.sign_fee_consent(&authorization, &consent)?;
            (
                Some(MessageSignature {
                    signature: fees_auth_data.signature_b64,
                    public_key: fees_auth_data.public_key_b64url,
                    signing_scheme: fees_auth_data.signing_scheme,
                }),
                Vec::new(),
            )
        };

        let req = ExecutePayFeeRequest {
            proposal_id: proposal_id.to_string(),
            fee_type: fee_type.to_string(),
            fees_json: fees_json.to_string(),
            session_id: session_id.to_string(),
            request_signature: Some(MessageSignature {
                signature: sig_data.signature_b64,
                public_key: sig_data.public_key_b64url,
                signing_scheme: sig_data.signing_scheme,
            }),
            fees_authorization,
            fees_authorizations,
        };
        let client = self.client.clone();
        let response = with_deadline_retry(self.bounds.call, "ExecutePayFee", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.execute_pay_fee(r).await }
        })
        .await?;

        // Verify response_signature.
        let resp_sig = response
            .response_signature
            .as_ref()
            .ok_or_else(|| anyhow!("Missing response_signature from ledger service"))?;
        self.verify_server_key(&resp_sig.public_key)?;
        let canonical_resp = message_signing::canonical_execute_pay_fee_response(
            response.success,
            response.error_message.as_deref(),
        );
        verify_canonical(
            &self.ledger_service_public_key,
            &canonical_resp,
            &resp_sig.signature,
            &resp_sig.signing_scheme,
        )
        .context("ExecutePayFee response signature verification failed")?;

        Ok(response)
    }

    /// Convenience wrapper: prepare → verify → authorize → execute.
    /// `fee_type` is "dvp" or "allocate"; returns the debit the server stated, when exact.
    pub async fn pay_processing_fee(
        &mut self,
        proposal_id: &str,
        fee_type: &str,
    ) -> Result<Option<rust_decimal::Decimal>> {
        let prep = self.prepare_pay_fee(proposal_id, fee_type).await?;
        let fees_signature_b64 = prep
            .fees_signature
            .as_ref()
            .map(|s| s.signature.clone())
            .unwrap_or_default();
        let exec = self
            .execute_pay_fee(proposal_id, fee_type, &prep.fees_json, &prep.session_id, &fees_signature_b64)
            .await?;
        if !exec.success {
            return Err(anyhow!(
                "ExecutePayFee returned failure for proposal {} fee_type {}: {}",
                proposal_id, fee_type,
                exec.error_message.unwrap_or_else(|| "<no error message>".to_string())
            ));
        }
        Ok(debited_cc(&prep))
    }

    /// Query live synchronizer topology state (`DND` + `PartyToParticipant` + pending proposals).
    pub async fn get_party_topology_state(&mut self) -> Result<GetPartyTopologyStateResponse> {
        let canonical = message_signing::canonical_get_party_topology_state(&self.party_id);
        let sig_data = self.signer.sign_request(&canonical)?;
        let req = GetPartyTopologyStateRequest {
            party_id: self.party_id.clone(),
            request_signature: Some(MessageSignature {
                signature: sig_data.signature_b64,
                public_key: sig_data.public_key_b64url,
                signing_scheme: sig_data.signing_scheme,
            }),
        };
        let client = self.client.clone();
        with_deadline_retry(self.bounds.call, "GetPartyTopologyState", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.get_party_topology_state(r).await }
        })
        .await
    }

    /// Prepare an operational (`PartyToParticipant`) or root (`NSD + DND`) key rotation.
    pub async fn prepare_key_rotation(
        &mut self,
        target: orderbook_proto::ledger::RotationTarget,
        new_keys: Vec<orderbook_proto::ledger::PublicKeyDescriptor>,
        new_threshold: u32,
    ) -> Result<PrepareKeyRotationResponse> {
        let fps: Vec<String> = new_keys.iter().map(|k| k.fingerprint.clone()).collect();
        let target_label = match target {
            orderbook_proto::ledger::RotationTarget::Operational => "operational",
            orderbook_proto::ledger::RotationTarget::Root => "root",
            orderbook_proto::ledger::RotationTarget::Unspecified => "unspecified",
        };
        let canonical = message_signing::canonical_prepare_key_rotation(
            &self.party_id,
            target_label,
            &fps,
            new_threshold,
        );
        let sig_data = self.signer.sign_request(&canonical)?;
        let req = PrepareKeyRotationRequest {
            party_id: self.party_id.clone(),
            target: target as i32,
            new_keys,
            new_threshold,
            request_signature: Some(MessageSignature {
                signature: sig_data.signature_b64,
                public_key: sig_data.public_key_b64url,
                signing_scheme: sig_data.signing_scheme,
            }),
        };
        let client = self.client.clone();
        with_deadline_retry(self.bounds.call, "PrepareKeyRotation", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.prepare_key_rotation(r).await }
        })
        .await
    }

    /// Submit signed topology transactions for operational or root key rotation.
    pub async fn execute_key_rotation(
        &mut self,
        target: orderbook_proto::ledger::RotationTarget,
        expected_serial: u32,
        new_keys: Vec<orderbook_proto::ledger::PublicKeyDescriptor>,
        new_threshold: u32,
        signed_transactions: Vec<orderbook_proto::ledger::SignedTopologyTx>,
    ) -> Result<ExecuteKeyRotationResponse> {
        let fps: Vec<String> = new_keys.iter().map(|k| k.fingerprint.clone()).collect();
        let target_label = match target {
            orderbook_proto::ledger::RotationTarget::Operational => "operational",
            orderbook_proto::ledger::RotationTarget::Root => "root",
            orderbook_proto::ledger::RotationTarget::Unspecified => "unspecified",
        };
        let canonical = message_signing::canonical_execute_key_rotation(
            &self.party_id,
            target_label,
            expected_serial,
            &fps,
            new_threshold,
        );
        let sig_data = self.signer.sign_request(&canonical)?;
        let req = ExecuteKeyRotationRequest {
            party_id: self.party_id.clone(),
            target: target as i32,
            expected_serial,
            new_keys,
            new_threshold,
            signed_transactions,
            request_signature: Some(MessageSignature {
                signature: sig_data.signature_b64,
                public_key: sig_data.public_key_b64url,
                signing_scheme: sig_data.signing_scheme,
            }),
        };
        let client = self.client.clone();
        with_deadline_retry(self.bounds.call, "ExecuteKeyRotation", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.execute_key_rotation(r).await }
        })
        .await
    }

    /// Prepare a hosting update (`ADD_HOST`, `REMOVE_HOST`, or `SET_THRESHOLD`).
    pub async fn prepare_hosting_update(
        &mut self,
        kind: orderbook_proto::ledger::HostingUpdateKind,
        target_host: Option<orderbook_proto::ledger::HostingTarget>,
        confirmation_threshold: u32,
        onboarding_flag: bool,
    ) -> Result<PrepareHostingUpdateResponse> {
        let kind_label = match kind {
            orderbook_proto::ledger::HostingUpdateKind::AddHost => "add_host",
            orderbook_proto::ledger::HostingUpdateKind::RemoveHost => "remove_host",
            orderbook_proto::ledger::HostingUpdateKind::SetThreshold => "set_threshold",
            orderbook_proto::ledger::HostingUpdateKind::Unspecified => "unspecified",
        };
        let perm_label = target_host.as_ref().map(|h| {
            match orderbook_proto::ledger::HostingPermission::try_from(h.permission) {
                Ok(orderbook_proto::ledger::HostingPermission::Confirmation) => "confirmation",
                Ok(orderbook_proto::ledger::HostingPermission::Observation) => "observation",
                _ => "unspecified",
            }
        });
        let canonical = message_signing::canonical_prepare_hosting_update(
            &self.party_id,
            kind_label,
            target_host.as_ref().map(|h| h.participant_uid.as_str()),
            perm_label,
            confirmation_threshold,
            onboarding_flag,
        );
        let sig_data = self.signer.sign_request(&canonical)?;
        let req = PrepareHostingUpdateRequest {
            party_id: self.party_id.clone(),
            kind: kind as i32,
            target_host,
            confirmation_threshold,
            onboarding_flag,
            request_signature: Some(MessageSignature {
                signature: sig_data.signature_b64,
                public_key: sig_data.public_key_b64url,
                signing_scheme: sig_data.signing_scheme,
            }),
        };
        let client = self.client.clone();
        with_deadline_retry(self.bounds.call, "PrepareHostingUpdate", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.prepare_hosting_update(r).await }
        })
        .await
    }

    /// Submit a root-signed hosting proposal (`ADD_HOST`) or unilateral commit (`REMOVE_HOST`/`SET_THRESHOLD`).
    pub async fn submit_hosting_proposal(
        &mut self,
        is_proposal: bool,
        expected_serial: u32,
        signed_transaction: orderbook_proto::ledger::SignedTopologyTx,
    ) -> Result<SubmitHostingProposalResponse> {
        use sha2::{Digest, Sha256};
        let tx_sha256_hex = hex::encode(Sha256::digest(&signed_transaction.serialized_tx));
        let canonical = message_signing::canonical_submit_hosting_proposal(
            &self.party_id,
            is_proposal,
            expected_serial,
            &tx_sha256_hex,
        );
        let sig_data = self.signer.sign_request(&canonical)?;
        let req = SubmitHostingProposalRequest {
            party_id: self.party_id.clone(),
            is_proposal,
            expected_serial,
            signed_transaction: Some(signed_transaction),
            request_signature: Some(MessageSignature {
                signature: sig_data.signature_b64,
                public_key: sig_data.public_key_b64url,
                signing_scheme: sig_data.signing_scheme,
            }),
        };
        let client = self.client.clone();
        with_deadline_retry(self.bounds.call, "SubmitHostingProposal", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.submit_hosting_proposal(r).await }
        })
        .await
    }

    /// Export gzipped ACS snapshot for post-onboarding `CONFIRMATION` catch-up on an external node.
    pub async fn export_hosting_acs(
        &mut self,
        target_participant_uid: &str,
        begin_offset_exclusive: i64,
    ) -> Result<ExportHostingAcsResponse> {
        let canonical = message_signing::canonical_export_hosting_acs(
            &self.party_id,
            target_participant_uid,
            begin_offset_exclusive,
        );
        let sig_data = self.signer.sign_request(&canonical)?;
        let req = ExportHostingAcsRequest {
            party_id: self.party_id.clone(),
            target_participant_uid: target_participant_uid.to_string(),
            begin_offset_exclusive,
            request_signature: Some(MessageSignature {
                signature: sig_data.signature_b64,
                public_key: sig_data.public_key_b64url,
                signing_scheme: sig_data.signing_scheme,
            }),
        };
        let client = self
            .client
            .clone()
            .max_decoding_message_size(68 * 1024 * 1024);
        with_deadline_retry(self.bounds.call, "ExportHostingAcs", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.export_hosting_acs(r).await }
        })
        .await
    }
}

/// The CC a prepared fee debits; `None` unless an exact, non-negative decimal.
pub(crate) fn debited_cc(prep: &PreparePayFeeResponse) -> Option<rust_decimal::Decimal> {
    let amount = prep.fee.as_ref()?.amount_cc.trim();
    rust_decimal::Decimal::from_str_exact(amount)
        .ok()
        .filter(|cc| *cc >= rust_decimal::Decimal::ZERO)
}

/// Result of scanning ledger updates for one command.
#[derive(Debug)]
enum UpdateScan {
    Found(Box<ExecuteTransactionResponse>),
    NotFound,
    /// The scan did not cover the whole range, so absence proves nothing.
    Unknown(String),
}

/// What to do after an execute RPC error.
#[derive(Debug)]
enum ExecuteRecovery {
    Recovered(Box<ExecuteTransactionResponse>),
    /// The command is not on the ledger, or recovery is off; a retry is allowed.
    Retry(anyhow::Error),
    /// The outcome is unknown; a retry could execute the command twice.
    Stop(anyhow::Error),
}

/// The highest offset among `updates`: the stream is in offset order, so everything up to it
/// was delivered.
fn last_offset(updates: &[GetUpdatesResponse]) -> Option<i64> {
    updates
        .iter()
        .filter_map(|u| match &u.update {
            Some(get_updates_response::Update::Transaction(tx)) => Some(tx.offset),
            Some(get_updates_response::Update::OffsetCheckpoint(checkpoint)) => Some(checkpoint.offset),
            None => None,
        })
        .max()
}

/// Look for `command_id` in `updates`; a miss in an incomplete scan is `Unknown`.
fn scan_updates(updates: &[GetUpdatesResponse], complete: bool, command_id: &str) -> UpdateScan {
    for update_resp in updates {
        if let Some(get_updates_response::Update::Transaction(tx)) = &update_resp.update
            && tx.command_id == command_id
        {
            // Found the transaction — extract contract_id from created events
            let contract_id = tx.events.iter().find_map(|event| {
                if let Some(ledger_event::Event::Created(created)) = &event.event {
                    Some(created.contract_id.clone())
                } else {
                    None
                }
            });

            if contract_id.is_none() {
                warn!(
                    "Found tx by command_id={} but no created events: update_id={}, events={:?}",
                    command_id, tx.update_id, tx.events
                );
            }

            return UpdateScan::Found(Box::new(ExecuteTransactionResponse {
                success: true,
                update_id: tx.update_id.clone(),
                contract_id,
                error_message: None,
                traffic: None,
                rewards_amount: None,
                rewards_round: None,
                response_signature: None,
                created_contracts: vec![],
                transaction_status: 0,
                provider_error: None,
            }));
        }
    }

    if complete {
        UpdateScan::NotFound
    } else {
        UpdateScan::Unknown(format!("updates scan incomplete after {} update(s)", updates.len()))
    }
}

/// `tx_verifier::verify_and_hash_with` on the blocking pool, bounded by `VERIFY_TIMEOUT`.
async fn verify_bounded<B>(
    prepared_transaction: B,
    server_hash_base64: String,
    hashing_scheme_version: String,
    expectation: OperationExpectation,
    mode: VerifyMode,
    verbose: bool,
) -> Result<tx_verifier::VerificationResult>
where
    B: AsRef<[u8]> + Send + 'static,
{
    run_blocking_bounded(VERIFY_TIMEOUT, "Transaction verification", move || {
        tx_verifier::verify_and_hash_with(
            prepared_transaction.as_ref(),
            &server_hash_base64,
            &hashing_scheme_version,
            &expectation,
            mode,
            verbose,
        )
    })
    .await
}

/// `tx_verifier::facts::extract_facts` on the blocking pool, bounded by `FACTS_TIMEOUT`;
/// any failure is only a survey finding.
async fn facts_bounded<B>(prepared_transaction: B, party: String) -> Result<TxFacts, String>
where
    B: AsRef<[u8]> + Send + 'static,
{
    let read = run_blocking_bounded(FACTS_TIMEOUT, "Transaction facts", move || {
        Ok(tx_verifier::facts::extract_facts(prepared_transaction.as_ref(), &party).map_err(|e| e.to_string()))
    })
    .await;
    match read {
        Ok(facts) => facts,
        Err(e) => Err(format!("{e:#}")),
    }
}

/// [`verify_bounded`] and [`facts_bounded`] over the same bytes, run concurrently.
#[allow(clippy::too_many_arguments)]
async fn verify_with_facts(
    bytes: Arc<[u8]>,
    server_hash_base64: String,
    hashing_scheme_version: String,
    expectation: OperationExpectation,
    mode: VerifyMode,
    verbose: bool,
    party: String,
) -> (Result<tx_verifier::VerificationResult>, Result<TxFacts, String>) {
    tokio::join!(
        verify_bounded(Arc::clone(&bytes), server_hash_base64, hashing_scheme_version, expectation, mode, verbose),
        facts_bounded(bytes, party),
    )
}

/// Logs the line of a transaction just prepared and verified, `line` followed by what the
/// package pass found (`package_findings=`): a warning when it found more than anchored
/// packages, else information. `packages` is `None` when the verification failed.
fn log_prepared(line: &str, packages: Option<&tx_verifier::PackageReport>) {
    let text = prepared_line(line, packages);
    if packages.is_some_and(tx_verifier::PackageReport::needs_warning) {
        warn!("{text}");
    } else {
        info!("{text}");
    }
}

/// The text of [`log_prepared`]: `line, package_findings=<count and findings>`, or
/// `package_findings=unchecked` when the pass did not run.
fn prepared_line(line: &str, packages: Option<&tx_verifier::PackageReport>) -> String {
    match packages {
        Some(report) => format!("{line}, package_findings={report}"),
        None => format!("{line}, package_findings=unchecked"),
    }
}

/// The refusal of `--force` for a linked agent.
pub const FORCE_REFUSED_WHEN_LINKED: &str = "--force is refused for a linked agent";

/// The local verifier refused the prepared transaction; nothing was signed.
pub const VERIFICATION_REJECTED: &str = "Transaction verification REJECTED";

/// [`VERIFICATION_REJECTED`] on the atomic path.
pub const ATOMIC_VERIFICATION_REJECTED: &str = "Atomic transaction verification REJECTED";

/// Whether an execute request carries a fee consent: with fees, or without an active session.
fn needs_fee_consent(signer: &AgentSigner, fees_json: &str) -> bool {
    fees_json.trim() != "[]" || agent_logic::signer::active_session_for(&signer.public_key()).is_none()
}

/// The expectation and own request a remote signer rebuilds a transaction from; empty for local keys.
fn remote_context<M: prost::Message>(
    signer: &AgentSigner,
    expectation: &OperationExpectation,
    request: &M,
) -> (String, Vec<u8>) {
    if !signer.is_remote() {
        return (String::new(), Vec::new());
    }
    (serde_json::to_string(expectation).unwrap_or_default(), request.encode_to_vec())
}

/// Fee signatures in an execute request's fields: one for a single key, a list for a composite one.
fn fee_fields<T>(
    signer: &AgentSigner,
    made: Vec<message_signing::MessageSignatureData>,
    to_proto: impl Fn(message_signing::MessageSignatureData) -> T,
) -> (Option<T>, Vec<T>) {
    if signer.is_composite() {
        (None, made.into_iter().map(to_proto).collect())
    } else {
        (made.into_iter().next().map(to_proto), Vec::new())
    }
}

/// No hash computed locally matched the server's; nothing was signed.
pub const NO_HASH_TO_SIGN: &str = "Transaction verification gave no matching hash to sign";

/// The content check of a linked agent before a signature; a refusal is reported and returned.
#[allow(clippy::too_many_arguments)]
fn check_linked_content(
    party_id: &str,
    expectation: &OperationExpectation,
    request: crate::control::OwnRequest<'_>,
    verification: &tx_verifier::VerificationResult,
    facts: &Result<TxFacts, String>,
    directed: Option<&agent_control::Command>,
    command_id: &str,
    operation: i32,
    attempt_no: u32,
    source: &str,
) -> Result<()> {
    use crate::control::intent::{check_before_signing, check_before_signing_directed};
    let platform = crate::control::platform_parties()?;
    let checked = match directed {
        Some(command) => {
            check_before_signing_directed(party_id, &platform, expectation, request, verification, facts, command)
        }
        None => check_before_signing(party_id, &platform, expectation, request, verification, facts),
    };
    if let Err(refusal) = checked {
        report_submit_error(
            "CONTENT_REFUSED",
            "critical",
            source,
            party_id,
            Some(command_id),
            expectation,
            operation,
            attempt_no,
            &refusal.to_string(),
        );
        return Err(anyhow!(refusal));
    }
    Ok(())
}

/// The packages check of every signature: `[vetted_packages]` when it selects and, once
/// linked, the packages rule in force. A refusal is logged here and never sent anywhere.
async fn check_packages_before_signing(
    guard: &agent_logic::signer::ControlGuard,
    settings: &crate::control::SigningSettings,
    prepared_transaction: &[u8],
    hash_check: &HashCheck,
    command_id: &str,
) -> Result<()> {
    let Some(refusal) = package_refusal(guard, settings, prepared_transaction, hash_check)? else {
        return Ok(());
    };
    let label = match refusal.package() {
        Some(id) => crate::control_survey::refusal_label(&id.to_string(), settings.catalog.as_deref()).await,
        None => None,
    };
    let label = label.map(|label| format!(" ({label})")).unwrap_or_default();
    tracing::error!("{refusal}{label}; nothing was signed [{command_id}]");
    Err(anyhow::Error::new(refusal))
}

/// The refusal of [`check_packages_before_signing`], if any, read without awaiting.
fn package_refusal(
    guard: &agent_logic::signer::ControlGuard,
    settings: &crate::control::SigningSettings,
    prepared_transaction: &[u8],
    hash_check: &HashCheck,
) -> Result<Option<crate::control::intent::PackageRefusal>> {
    let view = guard.view();
    let rules = match view.as_deref() {
        None => None,
        Some(view) => {
            let now = agent_logic::clock::unix_now()
                .and_then(|d| i64::try_from(d.as_secs()).ok())
                .and_then(agent_control::UtcTime::from_unix_secs)
                .ok_or_else(|| anyhow!("package_not_allowed: the local clock is unreadable; nothing was signed"))?;
            Some(view.state().rules_at(now).rules())
        }
    };
    let checked = crate::control::intent::check_signature_packages(
        prepared_transaction,
        hash_check,
        &settings.vetted_packages,
        rules,
    );
    Ok(checked.err())
}

/// What the content check answers in a dry run.
#[derive(Debug)]
enum DryRunContent {
    /// The agent is not linked, so no content check applies.
    NotLinked,
    /// The pinned platform parties are unreadable, so the check did not run.
    Unchecked(String),
    Checked(std::result::Result<(), crate::control::intent::ContentRefusal>),
}

/// The checks a signature of this transaction would pass first, which a dry run shows and signs
/// nothing: the content check when `strict`, and the packages check. A dry run is never directed.
#[allow(clippy::too_many_arguments)]
async fn dry_run_signing_checks(
    guard: &agent_logic::signer::ControlGuard,
    strict: bool,
    settings: &crate::control::SigningSettings,
    party_id: &str,
    expectation: &OperationExpectation,
    request: crate::control::OwnRequest<'_>,
    verification: &tx_verifier::VerificationResult,
    facts: &Result<TxFacts, String>,
    prepared_transaction: &[u8],
) -> [String; 2] {
    let content = if strict {
        match crate::control::platform_parties() {
            Ok(platform) => DryRunContent::Checked(crate::control::intent::check_before_signing(
                party_id,
                &platform,
                expectation,
                request,
                verification,
                facts,
            )),
            Err(e) => DryRunContent::Unchecked(format!("{e:#}")),
        }
    } else {
        DryRunContent::NotLinked
    };
    let packages = match package_refusal(guard, settings, prepared_transaction, &verification.hash_check) {
        Ok(None) => Ok(None),
        Ok(Some(refusal)) => {
            let label = match refusal.package() {
                Some(id) => crate::control_survey::refusal_label(&id.to_string(), settings.catalog.as_deref()).await,
                None => None,
            };
            let label = label.map(|label| format!(" ({})", crate::control::intent::clean(&label))).unwrap_or_default();
            Ok(Some(format!("{refusal}{label}")))
        }
        Err(e) => Err(format!("{e:#}")),
    };
    dry_run_check_lines(&content, &packages)
}

/// The dry-run lines of [`dry_run_signing_checks`]: the content check, then the packages check.
fn dry_run_check_lines(content: &DryRunContent, packages: &std::result::Result<Option<String>, String>) -> [String; 2] {
    let content = match content {
        DryRunContent::NotLinked => "Content check: not applied (agent not linked)".to_string(),
        DryRunContent::Unchecked(reason) => format!("Content check: UNCHECKED: {reason}"),
        DryRunContent::Checked(Ok(())) => "Content check: PASSED".to_string(),
        DryRunContent::Checked(Err(refusal)) => {
            let text = refusal.to_string();
            let prefix = format!("{}: ", crate::control::intent::CONTENT_REFUSED);
            format!("Content check: REFUSED: {}", text.strip_prefix(prefix.as_str()).unwrap_or(&text))
        }
    };
    let packages = match packages {
        Ok(None) => "Packages: ALLOWED".to_string(),
        Ok(Some(refusal)) => format!("Packages: REFUSED: {refusal}"),
        Err(reason) => format!("Packages: UNCHECKED: {reason}"),
    };
    [content, packages]
}

/// The hash to sign: the one computed locally, only when the verification accepted the
/// transaction and the hash matched the server's (32 non-zero bytes). The server's own hash is
/// never signed.
fn select_hash_to_sign(verification: &tx_verifier::VerificationResult) -> Result<TxHash> {
    TxHash::from_verification(verification).context(NO_HASH_TO_SIGN)
}

/// Run CPU-bound `work` off the async workers; a panic or overrun becomes an error.
async fn run_blocking_bounded<T, F>(limit: Duration, what: &str, work: F) -> Result<T>
where
    T: Send + 'static,
    F: FnOnce() -> Result<T> + Send + 'static,
{
    let runtime = tokio::runtime::Handle::try_current()
        .map_err(|e| anyhow!("{what} needs a tokio runtime: {e}"))?;
    match tokio::time::timeout(limit, runtime.spawn_blocking(work)).await {
        Ok(Ok(result)) => result,
        Ok(Err(join)) => Err(anyhow!("{what} failed: {join}")),
        Err(_) => Err(anyhow!("{what} timed out after {limit:?}")),
    }
}

/// Wall-clock micros for deadline checks; an unreadable clock reads as the far future.
fn now_micros_fail_closed() -> i64 {
    micros_or_max(clock::unix_now())
}

fn micros_or_max(since_epoch: Option<Duration>) -> i64 {
    since_epoch
        .and_then(|d| i64::try_from(d.as_micros()).ok())
        .unwrap_or(i64::MAX)
}

// ============================================================================
// RFQ V2 (AtomicDVP) — AtomicDvpProviderService client
// ============================================================================

use orderbook_proto::rfqv2::{
    atomic_dvp_provider_service_client::AtomicDvpProviderServiceClient,
    prepare_atomic_transaction_request::Params as AtomicParams,
    AtomicMessageSignature, ExecuteAtomicTransactionResponse as AtomicExecuteResponse,
    ExecuteAtomicTransactionRequest, GetAtomicContractsRequest, GetAtomicContractsResponse,
    PrepareAtomicTransactionRequest, PrepareAtomicTransactionResponse,
};

/// Marker prefix for ambiguous execute failures (the settle MAY have landed on
/// ledger despite the error). Callers MUST reconcile via ledger state before
/// re-quoting — see [`is_ambiguous_execute_error`].
pub const ATOMIC_EXECUTE_AMBIGUOUS: &str = "ATOMIC_EXECUTE_AMBIGUOUS";

/// Marker for a [`DAppProviderClient::submit_transaction`] execute whose outcome
/// the ledger scan could not settle; such a submit is not retried.
pub const EXECUTE_OUTCOME_UNKNOWN: &str = "EXECUTE_OUTCOME_UNKNOWN";

/// True when an error from [`AtomicProviderClient::submit_atomic_transaction`]
/// means the transaction may have committed (recovery scan unavailable) — the
/// caller must reconcile before retrying with different inputs.
/// Also true for [`EXECUTE_OUTCOME_UNKNOWN`] errors, never for a typed refusal made before
/// signing, whatever its text; a marker is raised as a fresh error, as in [`mark_uncertain`].
pub fn is_ambiguous_execute_error(err: &anyhow::Error) -> bool {
    if is_presign_refusal(err) {
        return false;
    }
    let text = format!("{err:#}");
    text.contains(ATOMIC_EXECUTE_AMBIGUOUS) || text.contains(EXECUTE_OUTCOME_UNKNOWN)
}

/// Attempts of a payment, of the `configured` ones.
pub(crate) fn payment_tries(signer: &AgentSigner, configured: u32) -> u32 {
    if signer.is_remote() { 1 } else { configured }
}

/// The end of a payment: paid with its update id, [`crate::Pending`] while it may be paid, any
/// other error when nothing was.
fn payment_end(result: Result<ExecuteTransactionResponse>, dry_run: bool) -> Result<ExecuteTransactionResponse> {
    match result {
        Ok(done) if dry_run || !done.update_id.is_empty() => Ok(done),
        Ok(_) => {
            agent_logic::out!("The ledger service reported success and named no update: the transfer may be on the ledger.");
            Err(crate::pending("the transfer has no update id"))
        }
        Err(e) if order_was_used(&e) || crate::accept_settle::outcome_unknown(&e) => Err(crate::pending(format!("{e:#}"))),
        Err(e) => Err(e),
    }
}

/// Whether the signer refused because the order, or the request id, signed before.
fn order_was_used(err: &anyhow::Error) -> bool {
    use agent_logic::signer::SignerRefusal;
    let used = |refusal: &SignerRefusal| refusal.kind() == Some(signing_gate::refusal::RefusalCode::Replay);
    err.chain().filter_map(|link| link.downcast_ref::<SignerRefusal>()).any(used)
}

/// Whether the chain of `err` holds a typed refusal made before any signature.
pub(crate) fn is_presign_refusal(err: &anyhow::Error) -> bool {
    use crate::control::intent::{ContentRefusal, PackageRefusal, SignatureRefusal};
    let typed = |link: &(dyn std::error::Error + 'static)| {
        link.is::<PackageRefusal>() || link.is::<ContentRefusal>() || link.is::<SignatureRefusal>()
    };
    err.downcast_ref::<PackageRefusal>().is_some()
        || err.downcast_ref::<ContentRefusal>().is_some()
        || err.downcast_ref::<SignatureRefusal>().is_some()
        || err.chain().any(typed)
}

/// Whether an execute failure the ledger service reported proves nothing was
/// submitted or committed; unknown text may have reached the participant.
fn server_failure_is_definite(msg: &str) -> bool {
    // An in-flight duplicate may still commit
    if msg.contains("SUBMISSION_ALREADY_IN_FLIGHT") {
        return false;
    }
    const PRE_SUBMIT: [&str; 5] = [
        "Transaction session ",
        "fees_json mismatch",
        "Invalid party ID format",
        "Missing offset in ledger-end response",
        // The ledger service refused a USDCx operation before submitting it.
        "USDCX_NOT_SUBMITTED",
    ];
    if msg.starts_with("Transaction failed:")
        || PRE_SUBMIT.iter().any(|p| msg.starts_with(p))
        || msg.contains("/state/ledger-end")
    {
        return true;
    }
    match msg.strip_prefix("Execute submission failed (HTTP ") {
        // A timeout status says nothing about the submission, and the ledger service marks the
        // other refusals that say nothing about it
        Some(rest) if rest.starts_with('4') => !rest.starts_with("408") && !rest.contains("[ambiguous_in_flight]"),
        Some(rest) if rest.starts_with('5') => {
            ["BACKPRESSURE", "INACTIVE_CONTRACTS", "LOCKED_CONTRACTS"].iter().any(|code| rest.contains(code))
        }
        _ => false,
    }
}

/// A submit failure after an earlier execute `prior` that may still commit is
/// itself of unknown outcome.
pub(crate) fn mark_uncertain(e: anyhow::Error, prior: Option<&str>) -> anyhow::Error {
    match prior {
        Some(cmd) if !is_ambiguous_execute_error(&e) => {
            anyhow!("{EXECUTE_OUTCOME_UNKNOWN}: earlier execute {cmd} may still commit: {e:#}")
        }
        _ => e,
    }
}

/// Marker for "the signed quote window closed before we could retry". NOT
/// ambiguous: the execute was rejected, so nothing committed and the caller can
/// re-quote immediately. Distinct from a bare deadline-exceeded DAML_FAILURE,
/// which is what we get if we re-submit into a dead window instead of stopping.
pub const QUOTE_WINDOW_CLOSED: &str = "QUOTE_WINDOW_CLOSED";

/// The settlement proposal an operation belongs to, if any — context for
/// error reports.
fn expectation_proposal_id(e: &OperationExpectation) -> Option<&str> {
    match e {
        OperationExpectation::PayFee { proposal_id, .. }
        | OperationExpectation::ProposeDvp { proposal_id, .. }
        | OperationExpectation::AcceptDvp { proposal_id, .. }
        | OperationExpectation::Allocate { proposal_id, .. } => Some(proposal_id),
        _ => None,
    }
}

/// The RFQ quote id for atomic settles — the only business correlator an
/// AtomicDVP carries (no settlement_proposal_id). Used as `order_id`.
fn expectation_quote_id(e: &OperationExpectation) -> Option<&str> {
    match e {
        OperationExpectation::AtomicDvpSettle { quote_id, .. } => Some(quote_id),
        _ => None,
    }
}

/// Classify a terminal error message against the shared vocabulary (the same
/// labels the rpc side whitelists in ERROR_TYPE_VOCAB). Substring match, most
/// specific first; falls back to UNKNOWN. Replaces the binary
/// unreachable/UNKNOWN choice so congestion/timeout/precondition failures are
/// not all logged as UNKNOWN.
fn classify_submit_error(msg: &str) -> &'static str {
    const PATTERNS: &[(&str, &str)] = &[
        ("SEQUENCER_NOT_ENOUGH_TRAFFIC_CREDIT", "TRAFFIC_CREDIT_EXHAUSTED"),
        ("SEQUENCER_BACKPRESSURE", "SEQUENCER_BACKPRESSURE"),
        ("LOCAL_VERDICT_INACTIVE_CONTRACTS", "INACTIVE_CONTRACTS"),
        ("INACTIVE_CONTRACTS", "INACTIVE_CONTRACTS"),
        ("LOCAL_VERDICT_LOCKED_CONTRACTS", "LOCKED_CONTRACTS"),
        ("LOCKED_CONTRACTS", "LOCKED_CONTRACTS"),
        ("DUPLICATE_COMMAND", "DUPLICATE_COMMAND"),
        ("MEDIATOR_SAYS_TX_TIMED_OUT", "MEDIATOR_TX_TIMED_OUT"),
        ("SUBMISSION_ALREADY_IN_FLIGHT", "ALREADY_IN_FLIGHT"),
        ("CONTRACT_NOT_FOUND", "CONTRACT_NOT_FOUND"),
        ("UNKNOWN_CONTRACT_SYNCHRONIZERS", "CONTRACT_NOT_FOUND"),
        ("LOCAL_VERDICT_MALFORMED", "MALFORMED_TRANSACTION"),
        ("SEQUENCER_REQUEST_REFUSED", "SEQUENCER_REQUEST_REFUSED"),
        ("SEQUENCER_REQUEST_FAILED", "SEQUENCER_REQUEST_FAILED"),
        ("PreconditionFailed", "PRECONDITION_FAILED"),
        ("COMPLETION_TIMEOUT", "COMPLETION_TIMEOUT"),
    ];
    for (needle, label) in PATTERNS {
        if msg.contains(needle) {
            return label;
        }
    }
    if agent_logic::ledger_health::is_sequencer_unreachable(msg) {
        "SEQUENCER_REQUEST_FAILED"
    } else {
        "UNKNOWN"
    }
}

/// Best-effort structured error report for a terminal submission failure
/// (ReportErrors -> orderbook-rpc via the global `error_reporter`). Sync
/// try_send; never affects the calling flow; no-op if the reporter was never
/// initialized. `attempts` is the number of submission attempts made (1-based
/// at a terminal arm); the operation enum + attempts land in metadata for the
/// §11 retry-exhaustion queries.
#[allow(clippy::too_many_arguments)]
fn report_submit_error(
    error_type: &str,
    severity: &str,
    module: &str,
    party_id: &str,
    command_id: Option<&str>,
    expectation: &OperationExpectation,
    operation: i32,
    attempts: u32,
    message: &str,
) {
    let mut b = agent_logic::error_reporter::ErrorEventBuilder::new(error_type, message)
        .severity(severity)
        .module(module)
        .party(party_id)
        .metadata(serde_json::json!({
            "operation": operation,
            "attempts": attempts,
        }));
    if let Some(cid) = command_id {
        b = b.command_id(cid);
    }
    if let Some(pid) = expectation_proposal_id(expectation) {
        b = b.settlement_proposal_id(pid);
    }
    if let Some(qid) = expectation_quote_id(expectation) {
        b = b.order_id(qid);
    }
    b.send();
}

/// The signed deadline an operation must settle within, if it has one. Only an
/// AtomicDVP settle carries one — every other operation is deadline-free, so
/// `None` leaves the retry loop's behavior unchanged.
fn quote_deadline_of(expectation: &OperationExpectation) -> Option<i64> {
    match expectation {
        OperationExpectation::AtomicDvpSettle {
            valid_until_micros, ..
        } => Some(*valid_until_micros),
        _ => None,
    }
}

/// Whether re-preparing is pointless because the signed window no longer has
/// room for a full prepare→sign→execute round. Reuses the taker-side pre-check
/// margin so the two agree on what "enough time left" means.
fn quote_window_closed(deadline_micros: Option<i64>, now_micros: i64) -> bool {
    match deadline_micros {
        Some(valid_until) => {
            now_micros.saturating_add(crate::atomic_swap::PRECHECK_VALIDITY_MARGIN_MICROS) >= valid_until
        }
        None => false,
    }
}

/// Build the canonical payload for a PrepareAtomicTransactionRequest.
/// V2 operation identity = the params oneof arm (no operation int); field
/// order per arm matches the message-signing canonical builders exactly —
/// the ledger-service verify arms must use the same builders.
pub fn build_canonical_from_prepare_atomic_request(
    req: &PrepareAtomicTransactionRequest,
) -> Result<Vec<u8>> {
    let params = req
        .params
        .as_ref()
        .context("PrepareAtomicTransactionRequest missing params")?;
    let params_canonical = match params {
        AtomicParams::AtomicDvpSettle(p) => {
            let quote = p
                .quote
                .as_ref()
                .context("AtomicDvpSettleParams missing quote")?;
            let lp_fees: Vec<message_signing::AtomicLpFee<'_>> = p
                .lp_fees
                .iter()
                .map(|f| message_signing::AtomicLpFee {
                    receiver: &f.receiver,
                    instrument_admin: &f.instrument_admin,
                    instrument_id: &f.instrument_id,
                    amount: &f.amount,
                })
                .collect();
            message_signing::canonical_params_atomic_dvp_settle(
                &p.venue_cid,
                &quote.quote_id,
                &quote.ticket_id,
                &quote.user,
                &quote.side,
                &quote.base_amount,
                &quote.quote_amount,
                quote.created_at_micros,
                quote.valid_until_micros,
                &p.quote_signature_der_hex,
                p.ticket_cid.as_deref(),
                &p.lp_input_holding_cids,
                &p.user_input_holding_cids,
                &lp_fees,
            )
        }
        AtomicParams::IssueTickets(p) => {
            message_signing::canonical_params_issue_tickets(&p.ticket_ids)
        }
        AtomicParams::SplitHoldings(p) => {
            let splits: Vec<(String, u32)> =
                p.splits.iter().map(|s| (s.amount.clone(), s.count)).collect();
            message_signing::canonical_params_split_holdings(
                &p.instrument_id,
                &p.instrument_admin,
                &splits,
                &p.input_holding_cids,
            )
        }
        AtomicParams::CreateAtomicDvpVenue(p) => {
            message_signing::canonical_params_create_atomic_dvp_venue(
                &p.pair_name,
                &p.base_instrument_id,
                &p.base_instrument_admin,
                &p.quote_instrument_id,
                &p.quote_instrument_admin,
                &p.quote_public_key_spki_hex,
            )
        }
        AtomicParams::UpdateVenueKey(p) => message_signing::canonical_params_update_venue_key(
            &p.venue_cid,
            &p.new_quote_public_key_spki_hex,
        ),
        AtomicParams::RetireVenue(p) => {
            message_signing::canonical_params_retire_venue(&p.venue_cid)
        }
        AtomicParams::CancelTickets(p) => {
            message_signing::canonical_params_cancel_tickets(&p.ticket_cids)
        }
    };
    Ok(message_signing::canonical_prepare_atomic_request(&params_canonical))
}

/// A message signature in the atomic service's type.
fn atomic_signature(sig_data: message_signing::MessageSignatureData) -> AtomicMessageSignature {
    AtomicMessageSignature {
        signature: sig_data.signature_b64,
        public_key: sig_data.public_key_b64url,
        signing_scheme: sig_data.signing_scheme,
    }
}

/// Client for the AtomicDvpProviderService gRPC API (RFQ V2 / AtomicDVP).
/// Twin of [`DAppProviderClient`] — same auth, signing, and verification
/// machinery over the V2-isolated service.
pub struct AtomicProviderClient {
    client: AtomicDvpProviderServiceClient<
        tonic::service::interceptor::InterceptedService<Channel, AuthInterceptor>,
    >,
    bounds: CallBounds,
    party_id: String,
    signer: AgentSigner,
    ledger_service_public_key: [u8; 32],
    /// `[verify]` and `[vetted_packages]` as installed when the client was made.
    signing: Arc<crate::control::SigningSettings>,
}

impl AtomicProviderClient {
    /// Create a new AtomicProviderClient (same 9-arg shape as DAppProviderClient::new)
    #[allow(clippy::too_many_arguments)]
    pub async fn new(
        grpc_url: &str,
        party_id: &str,
        role: &str,
        private_key: impl IntoSealedPartyKey,
        ttl_secs: u64,
        node_name: Option<&str>,
        ledger_service_public_key: &[u8; 32],
        connection_timeout_secs: Option<u64>,
        request_timeout_secs: Option<u64>,
    ) -> Result<Self> {
        let signer = agent_logic::signer::resolve(private_key)?;
        let sync_id = std::env::var("SYNCHRONIZER_ID").unwrap_or_default();
        let network = agent_logic::signer::slot_network(&signer.public_key()).unwrap_or_else(|| {
            agent_logic::config::infer_session_network(None, &sync_id, grpc_url).to_string()
        });
        Box::pin(agent_logic::signer::SessionManager::ensure_for_signer(
            &signer, grpc_url, &network, party_id, None, None,
        ))
        .await?;
        let channel = DAppProviderClient::create_channel(
            grpc_url,
            connection_timeout_secs,
            request_timeout_secs,
        )
        .await?;
        Self::with_signer_channel(
            channel,
            party_id,
            role,
            signer,
            ttl_secs,
            node_name,
            ledger_service_public_key,
            CallBounds::for_request_secs(request_timeout_secs),
        )
    }

    /// Create an AtomicProviderClient from a pre-existing shared channel.
    ///
    /// Skips TCP+TLS handshake; callers should ensure a session exists via
    /// `SessionManager::ensure_for_config` / `ensure_for_signer` before use.
    #[allow(clippy::too_many_arguments)]
    pub fn from_channel(
        channel: Channel,
        party_id: &str,
        role: &str,
        private_key: impl IntoSealedPartyKey,
        ttl_secs: u64,
        node_name: Option<&str>,
        ledger_service_public_key: &[u8; 32],
    ) -> Result<Self> {
        let signer = agent_logic::signer::resolve(private_key)?;
        Self::with_signer_channel(
            channel,
            party_id,
            role,
            signer,
            ttl_secs,
            node_name,
            ledger_service_public_key,
            CallBounds::for_request_secs(None),
        )
    }

    /// Set call deadlines to match a channel built with this request timeout.
    pub fn with_request_timeout(mut self, request_timeout: Duration) -> Self {
        self.bounds = CallBounds::for_request_timeout(request_timeout);
        self
    }

    #[cfg(test)]
    #[allow(clippy::too_many_arguments)]
    fn with_channel(
        channel: Channel,
        party_id: &str,
        role: &str,
        private_key: impl IntoSealedPartyKey,
        ttl_secs: u64,
        node_name: Option<&str>,
        ledger_service_public_key: &[u8; 32],
        bounds: CallBounds,
    ) -> Result<Self> {
        let signer = agent_logic::signer::resolve(private_key)?;
        Self::with_signer_channel(
            channel,
            party_id,
            role,
            signer,
            ttl_secs,
            node_name,
            ledger_service_public_key,
            bounds,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn with_signer_channel(
        channel: Channel,
        party_id: &str,
        role: &str,
        signer: AgentSigner,
        ttl_secs: u64,
        node_name: Option<&str>,
        ledger_service_public_key: &[u8; 32],
        bounds: CallBounds,
    ) -> Result<Self> {
        let interceptor = AuthInterceptor::with_signer(party_id, role, signer.clone(), ttl_secs, node_name)?;
        let client = AtomicDvpProviderServiceClient::with_interceptor(channel, interceptor)
            .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE);
        Ok(Self {
            client,
            bounds,
            party_id: party_id.to_string(),
            signer,
            ledger_service_public_key: *ledger_service_public_key,
            signing: crate::control::signing_settings(),
        })
    }

    #[cfg(test)]
    fn with_signing(mut self, settings: crate::control::SigningSettings) -> Self {
        self.signing = Arc::new(settings);
        self
    }

    /// A client of `party_id` on `channel` with short bounds, for a fake ledger-service.
    #[cfg(test)]
    pub(crate) fn for_tests(channel: Channel, party_id: &str, private_key: impl IntoSealedPartyKey, ledger_service_public_key: &[u8; 32]) -> Result<Self> {
        let bounds = CallBounds::for_request_secs(Some(5));
        Self::with_channel(channel, party_id, "agent", private_key, 3600, None, ledger_service_public_key, bounds)
    }

    fn verify_server_key(&self, public_key_b64url: &str) -> Result<()> {
        let key = parse_public_key(public_key_b64url)
            .context("Failed to parse ledger service public key from response")?;
        if key != self.ledger_service_public_key {
            return Err(anyhow!(
                "Ledger service public key mismatch — response key does not match configured LEDGER_SERVICE_PUBLIC_KEY"
            ));
        }
        Ok(())
    }

    fn sign_as_atomic(&self, canonical: &[u8]) -> Result<AtomicMessageSignature> {
        Ok(atomic_signature(self.signer.sign_request(canonical)?))
    }

    /// Prepare an atomic transaction (Phase 1): sign the request, verify the
    /// response + fees signatures.
    pub async fn prepare_atomic(
        &mut self,
        mut req: PrepareAtomicTransactionRequest,
    ) -> Result<PrepareAtomicTransactionResponse> {
        let canonical = build_canonical_from_prepare_atomic_request(&req)?;
        req.request_signature = Some(self.sign_as_atomic(&canonical)?);

        let client = self.client.clone();
        let response = with_deadline_retry(
            self.bounds.call,
            "PrepareAtomicTransaction",
            &self.signer,
            || {
                let mut c = client.clone();
                let r = req.clone();
                async move { c.prepare_atomic_transaction(r).await }
            },
        )
        .await?;

        let resp_sig = response
            .response_signature
            .as_ref()
            .ok_or_else(|| anyhow!("Missing response_signature from ledger service"))?;
        self.verify_server_key(&resp_sig.public_key)?;
        let canonical_resp = canonical_prepare_response(
            &response.transaction_id,
            &response.prepared_transaction_hash,
            &response.command_id,
            &response.prepared_transaction,
            &response.hashing_scheme_version,
        );
        verify_canonical(
            &self.ledger_service_public_key,
            &canonical_resp,
            &resp_sig.signature,
            &resp_sig.signing_scheme,
        )
        .context("PrepareAtomicTransaction response signature verification failed")?;

        let fees_sig = response
            .fees_signature
            .as_ref()
            .ok_or_else(|| anyhow!("Missing fees_signature from ledger service"))?;
        self.verify_server_key(&fees_sig.public_key)?;
        let fees_canonical = message_signing::canonical_tx_fees_authorization(
            &self.party_id,
            &response.transaction_id,
            &response.fees_json,
        );
        verify_canonical(
            &self.ledger_service_public_key,
            &fees_canonical,
            &fees_sig.signature,
            &fees_sig.signing_scheme,
        )
        .context("PrepareAtomicTransaction fees_signature verification failed")?;

        Ok(response)
    }

    /// Execute a signed atomic transaction (Phase 2). `fees_json` MUST be the
    /// exact string echoed from the prepare response.
    pub async fn execute_atomic(
        &mut self,
        transaction_id: &str,
        signature: &str,
        fees_json: &str,
    ) -> Result<AtomicExecuteResponse> {
        let authorization = self.signer.authorize(&[Spend::FeeConsent { key: transaction_id, fees_json }]).await?;
        self.execute_atomic_authorized(&authorization, transaction_id, signature, Vec::new(), fees_json).await
    }

    /// Build and locally sign an `ExecuteAtomicTransactionRequest` before transmitting over gRPC.
    ///
    /// Keeping local request/fee-consent signing separate from [`Self::send_signed_atomic_execute_request`]
    /// ensures pre-send signing failures return immediately without emitting `ATOMIC_EXECUTE_AMBIGUOUS`.
    fn build_signed_atomic_execute_request(
        &self,
        authorization: &Authorization,
        transaction_id: &str,
        signature: &str,
        party_signatures: Vec<CantonSignature>,
        fees_json: &str,
        fee_signatures: Option<Vec<message_signing::MessageSignatureData>>,
    ) -> Result<ExecuteAtomicTransactionRequest> {
        let canonical = if party_signatures.is_empty() {
            canonical_execute_request(transaction_id, signature)
        } else {
            let pairs: Vec<(String, String)> = party_signatures
                .iter()
                .map(|s| (s.signed_by.clone(), s.signature.clone()))
                .collect();
            message_signing::canonical_execute_request_v2(transaction_id, &pairs)
        };
        let request_signature = Some(self.sign_as_atomic(&canonical)?);

        // Q1: Only omit TxFeesAuthorization on empty fees ("[]") when a 1-hour session
        // is active (0.4.4+ server); in legacy mode keep signing for 0.4.3 compatibility.
        let (fees_authorization, fees_authorizations) = if let Some(made) = fee_signatures {
            fee_fields(&self.signer, made, atomic_signature)
        } else if needs_fee_consent(&self.signer, fees_json) {
            let consent = FeeConsent::Transaction {
                party_id: &self.party_id,
                transaction_id,
                fees_json,
            };
            if self.signer.is_composite() {
                let multi = self.signer.sign_fee_consent_multi(authorization, &consent)?;
                (None, multi.into_iter().map(atomic_signature).collect())
            } else {
                (
                    Some(atomic_signature(
                        self.signer.sign_fee_consent(authorization, &consent)?,
                    )),
                    Vec::new(),
                )
            }
        } else {
            (None, Vec::new())
        };

        Ok(ExecuteAtomicTransactionRequest {
            transaction_id: transaction_id.to_string(),
            signature: signature.to_string(),
            fees_json: fees_json.to_string(),
            party_signatures,
            request_signature,
            fees_authorization,
            fees_authorizations,
        })
    }

    /// Transmit a pre-signed `ExecuteAtomicTransactionRequest` and verify the response signature.
    async fn send_signed_atomic_execute_request(
        &mut self,
        req: ExecuteAtomicTransactionRequest,
    ) -> Result<AtomicExecuteResponse> {
        let client = self.client.clone();
        let response = with_deadline_retry(
            self.bounds.call,
            "ExecuteAtomicTransaction",
            &self.signer,
            || {
                let mut c = client.clone();
                let r = req.clone();
                async move { c.execute_atomic_transaction(r).await }
            },
        )
        .await?;

        // Response canonical: the ExecuteAtomicTransactionResponse's `message`
        // field maps to the v1 canonical's error_message slot (empty = None);
        // contract_id / rewards do not exist on the atomic response.
        let resp_sig = response
            .response_signature
            .as_ref()
            .ok_or_else(|| anyhow!("Missing response_signature from ledger service"))?;
        self.verify_server_key(&resp_sig.public_key)?;
        let msg_opt = (!response.message.is_empty()).then_some(response.message.as_str());
        let canonical_resp = canonical_execute_response(
            response.success,
            &response.update_id,
            None,
            msg_opt,
            None,
            None,
        );
        verify_canonical(
            &self.ledger_service_public_key,
            &canonical_resp,
            &resp_sig.signature,
            &resp_sig.signing_scheme,
        )
        .context("ExecuteAtomicTransaction response signature verification failed")?;

        Ok(response)
    }

    /// [`Self::execute_atomic`] with the fee consent already authorized.
    async fn execute_atomic_authorized(
        &mut self,
        authorization: &Authorization,
        transaction_id: &str,
        signature: &str,
        party_signatures: Vec<CantonSignature>,
        fees_json: &str,
    ) -> Result<AtomicExecuteResponse> {
        let req = self.build_signed_atomic_execute_request(
            authorization,
            transaction_id,
            signature,
            party_signatures,
            fees_json,
            None,
        )?;
        self.send_signed_atomic_execute_request(req).await
    }

    /// Discovery + targeted blob backfill for the atomic-dvp templates.
    pub async fn get_atomic_contracts(
        &mut self,
        template_ids: &[String],
        contract_ids: &[String],
    ) -> Result<GetAtomicContractsResponse> {
        let req = GetAtomicContractsRequest {
            template_ids: template_ids.to_vec(),
            contract_ids: contract_ids.to_vec(),
        };
        let client = self.client.clone();
        with_deadline_retry(self.bounds.call, "GetAtomicContracts", &self.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.get_atomic_contracts(r).await }
        })
        .await
    }

    /// High-level: prepare → tx-verify → sign → execute, mirroring
    /// [`DAppProviderClient::submit_transaction`]. No update-scan recovery here
    /// (the atomic service exposes no GetUpdates): an execute failure whose
    /// commit status is unknowable is returned as a distinct
    /// [`ATOMIC_EXECUTE_AMBIGUOUS`] error so callers can reconcile via ledger
    /// state before re-quoting (double-fill guard).
    pub async fn submit_atomic_transaction(
        &mut self,
        req: PrepareAtomicTransactionRequest,
        expectation: &OperationExpectation,
        verbose: bool,
        dry_run: bool,
        force: bool,
    ) -> Result<AtomicExecuteResponse> {
        self.submit_atomic_with_retries(req, expectation, verbose, dry_run, force, *MAX_RETRIES)
            .await
    }

    /// One attempt of an atomic transaction `command` directs: the content check takes
    /// its command id, and `bind` runs right before the one signature.
    pub async fn submit_atomic_directed(
        &mut self,
        req: PrepareAtomicTransactionRequest,
        expectation: &OperationExpectation,
        command: &agent_control::Command,
        bind: PreSign<'_>,
    ) -> Result<AtomicExecuteResponse> {
        self.submit_atomic_attempts(req, expectation, false, false, false, 1, Some(bind), Some(command))
            .await
    }

    async fn submit_atomic_with_retries(
        &mut self,
        req: PrepareAtomicTransactionRequest,
        expectation: &OperationExpectation,
        verbose: bool,
        dry_run: bool,
        force: bool,
        max_retries: u32,
    ) -> Result<AtomicExecuteResponse> {
        self.submit_atomic_attempts(req, expectation, verbose, dry_run, force, max_retries, None, None)
            .await
    }

    /// The atomic attempt loop; a directed one runs its hook right before the signature.
    #[allow(clippy::too_many_arguments)]
    async fn submit_atomic_attempts(
        &mut self,
        req: PrepareAtomicTransactionRequest,
        expectation: &OperationExpectation,
        verbose: bool,
        dry_run: bool,
        force: bool,
        max_retries: u32,
        mut pre_sign: Option<PreSign<'_>>,
        directed: Option<&agent_control::Command>,
    ) -> Result<AtomicExecuteResponse> {
        // A directed transaction is only ever signed by a linked agent, once, through its hook.
        if directed.is_some() && !(self.signer.strict() && !dry_run && !force && pre_sign.is_some()) {
            bail!("a directed transaction is signed only by a linked agent, once, through its binding");
        }
        // A linked agent hashes strictly, never forces, and checks the content first.
        let mut strict = self.signer.strict();
        if strict && force {
            bail!(FORCE_REFUSED_WHEN_LINKED);
        }
        let budget = SubmitBudget::new(SUBMIT_BUDGET);

        // An AtomicDVP settle carries a SIGNED deadline: the on-ledger choice
        // aborts with `deadline-exceeded` once ledger time passes it. Every
        // `continue` below re-prepares from scratch, so without this a slow
        // failure (notably MEDIATOR_SAYS_TX_TIMED_OUT, which can surface later
        // than the whole validity window) burns its retries re-submitting into
        // a window that has already closed — turning a clean re-quote into a
        // DAML_FAILURE. `None` for every other operation: they have no
        // deadline and keep the previous behavior exactly.
        let quote_deadline_micros = quote_deadline_of(expectation);
        // The clock is read only for an operation that has a deadline
        let window_closed = || match quote_deadline_micros {
            Some(valid_until) => quote_window_closed(Some(valid_until), now_micros_fail_closed()),
            None => false,
        };

        for attempt in 0..max_retries {
            let attempt_no = attempt.saturating_add(1);
            let attempt_started = tokio::time::Instant::now();
            // Re-check after the backoff sleep, not just before it: the delay
            // grows as 1000 * 2^attempt ms, so a late retry can outlive the
            // window it was cleared against.
            if attempt > 0 && window_closed() {
                report_submit_error(
                    "quote_window_closed",
                    "warning", // clean re-quote, not a fault
                    "ledger_client.atomic_execute",
                    &self.party_id,
                    None,
                    expectation,
                    0,
                    attempt_no,
                    "window closed during retry backoff",
                );
                anyhow::bail!("{QUOTE_WINDOW_CLOSED}: window closed during retry backoff");
            }

            // 1. Prepare (fresh contracts each attempt — contracts may become stale)
            let mut prepared = match self.prepare_atomic(req.clone()).await {
                Ok(p) => p,
                Err(e) => {
                    let msg = format!("{:#}", e);
                    let unreachable = agent_logic::ledger_health::is_sequencer_unreachable(&msg);
                    if unreachable {
                        agent_logic::ledger_health::record_submit_failure();
                    }
                    report_submit_error(
                        if unreachable { "CONNECTION_ERROR" } else { "SERVER_ERROR" },
                        "error",
                        "ledger_client.atomic_prepare",
                        &self.party_id,
                        None,
                        expectation,
                        0,
                        attempt_no,
                        &msg,
                    );
                    return Err(e);
                }
            };

            // 2. Verify transaction and compute hash, reading its facts alongside
            //    (the bytes stay for the pre-sign hook)
            let prepared_bytes: Arc<[u8]> = std::mem::take(&mut prepared.prepared_transaction).into();
            let (verification, facts) = verify_with_facts(
                Arc::clone(&prepared_bytes),
                prepared.prepared_transaction_hash.clone(),
                prepared.hashing_scheme_version.clone(),
                expectation.clone(),
                self.signing.verify_mode(strict),
                verbose,
                self.party_id.clone(),
            )
            .await;
            log_prepared(
                &format!(
                    "Atomic transaction prepared: id={}, command_id={}",
                    prepared.transaction_id, prepared.command_id
                ),
                verification.as_ref().ok().map(|v| &v.packages),
            );
            let mut verification = verification?;

            for w in &verification.warnings {
                warn!("TX verification: {}", w);
            }

            if dry_run {
                agent_logic::out!("--- DRY RUN (atomic) ---");
                agent_logic::out!("Inspection: {}", if verification.accepted { "ACCEPTED" } else { "REJECTED" });
                agent_logic::out!("Summary: {}", verification.summary);
                if let Some(reason) = &verification.rejection_reason {
                    agent_logic::out!("Rejection: {}", reason);
                }
                let checks = dry_run_signing_checks(
                    self.signer.guard(),
                    self.signer.strict(),
                    &self.signing,
                    &self.party_id,
                    expectation,
                    crate::control::OwnRequest::Atomic(req.params.as_ref()),
                    &verification,
                    &facts,
                    &prepared_bytes,
                )
                .await;
                for line in checks {
                    agent_logic::out!("{line}");
                }
                agent_logic::out!("--- NOT SIGNED, NOT EXECUTED ---");
                return Ok(AtomicExecuteResponse {
                    success: false,
                    update_id: String::new(),
                    message: "dry run — not executed".to_string(),
                    created_contracts_json: String::new(),
                    response_signature: None,
                });
            }

            // Only a field check's refusal of an operation that is not strict may be forced, and
            // never by a linked agent: the transaction is verified again with that check only
            // observed, so its hash must still match. A hash or structural refusal always stands.
            let forceable = verification.refusal.is_some_and(|kind| kind.forceable(expectation));
            if !verification.accepted && force && !strict && forceable {
                warn!(
                    "Atomic transaction verification REJECTED but --force is set, proceeding: {}",
                    verification.rejection_reason.as_deref().unwrap_or("unknown")
                );
                verification = verify_bounded(
                    Arc::clone(&prepared_bytes),
                    prepared.prepared_transaction_hash.clone(),
                    prepared.hashing_scheme_version.clone(),
                    expectation.clone(),
                    self.signing.forced_mode(),
                    verbose,
                )
                .await?;
            }
            // Read again: a link may have landed since the prepare, and the guard moves only forward.
            // A transaction verified as the agent was is verified again as it now is, before any
            // signature: a linked agent enforces every check.
            let verified_strict = strict;
            strict = self.signer.strict();
            if strict && force {
                bail!(FORCE_REFUSED_WHEN_LINKED);
            }
            if strict != verified_strict && verification.accepted {
                verification = verify_bounded(
                    Arc::clone(&prepared_bytes),
                    prepared.prepared_transaction_hash.clone(),
                    prepared.hashing_scheme_version.clone(),
                    expectation.clone(),
                    self.signing.verify_mode(strict),
                    verbose,
                )
                .await?;
            }
            if !verification.accepted {
                let reason = verification.rejection_reason.unwrap_or_default();
                report_submit_error(
                    "VALIDATION_ERROR",
                    "critical", // a local verifier rejection may indicate tampering
                    "ledger_client.atomic_verify",
                    &self.party_id,
                    Some(&prepared.command_id),
                    expectation,
                    0,
                    attempt_no,
                    &format!("{ATOMIC_VERIFICATION_REJECTED}: {reason}"),
                );
                anyhow::bail!("{ATOMIC_VERIFICATION_REJECTED}: {}", reason);
            }

            // 3. The only hash ever signed: computed here, and equal to the server's
            let hash_to_sign = select_hash_to_sign(&verification)?;
            if strict {
                check_linked_content(
                    &self.party_id,
                    expectation,
                    crate::control::OwnRequest::Atomic(req.params.as_ref()),
                    &verification,
                    &facts,
                    directed,
                    &prepared.command_id,
                    0,
                    attempt_no,
                    "ledger_client.atomic_content",
                )?;
            } else if directed.is_some() {
                bail!("a directed transaction is signed only by a linked agent; nothing was signed");
            }
            let hash_check = &verification.hash_check;
            check_packages_before_signing(self.signer.guard(), &self.signing, &prepared_bytes, hash_check, &prepared.command_id)
                .await?;
            if let Some(hook) = pre_sign.as_mut() {
                hook(&PreSignContext {
                    command_id: &prepared.command_id,
                    transaction_id: &prepared.transaction_id,
                    verification: &verification,
                    facts: &facts,
                    prepared_transaction: &prepared_bytes,
                })
                .context("refused before signing")?;
            }

            crate::tx_capture::before_signing(crate::tx_capture::Signing {
                party: &self.party_id,
                expectation,
                request: crate::tx_capture::Request::Atomic(&req),
                prepared_transaction: &prepared_bytes,
                server_hash_base64: &prepared.prepared_transaction_hash,
                hashing_scheme_version: &prepared.hashing_scheme_version,
                command_id: &prepared.command_id,
                fees_json: &prepared.fees_json,
                verification: &verification,
            });

            let authorization = self
                .signer
                .authorize(&[
                    Spend::Transaction { transaction_id: &prepared.transaction_id },
                    Spend::FeeConsent { key: &prepared.transaction_id, fees_json: &prepared.fees_json },
                ])
                .await?;
            if self.signer.strict() != strict {
                self.signer.release(authorization).await;
                bail!("the control state changed before signing; nothing was signed: retry");
            }
            let (expectation_json, own_request) = remote_context(&self.signer, expectation, &req);
            let context = TxContext {
                prepared_transaction: &prepared_bytes,
                hashing_scheme_version: &prepared.hashing_scheme_version,
                server_hash_b64: &prepared.prepared_transaction_hash,
                expectation_json: &expectation_json,
                own_request: OwnRequestBytes::Atomic(&own_request),
                transaction_id: &prepared.transaction_id,
                command_id: &prepared.command_id,
                ledger_signatures: LedgerSignatures {
                    prepare: prepared.response_signature.as_ref().map_or("", |s| s.signature.as_str()),
                    fees: prepared.fees_signature.as_ref().map_or("", |s| s.signature.as_str()),
                },
            };
            let consent = FeeConsent::Transaction {
                party_id: &self.party_id,
                transaction_id: &prepared.transaction_id,
                fees_json: &prepared.fees_json,
            };
            let fee = needs_fee_consent(&self.signer, &prepared.fees_json).then_some(&consent);
            let signed = self
                .signer
                .sign_transaction_with_fees_async(&authorization, &hash_to_sign, &context, fee)
                .await?;
            let request = crate::control::OwnRequest::Atomic(req.params.as_ref());
            crate::control_survey::record_signed_observed(expectation, &self.party_id, request, &verification, &facts, strict, &prepared_bytes);

            // 4. Execute — sign locally before sending so pre-send errors fail fast
            //    without emitting ATOMIC_EXECUTE_AMBIGUOUS; echo fees_json verbatim.
            let exec_req = match self.build_signed_atomic_execute_request(
                &authorization,
                &prepared.transaction_id,
                &signed.signature,
                signed.party_signatures,
                &prepared.fees_json,
                signed.fee_signatures,
            ) {
                Ok(r) => r,
                Err(e) => {
                    self.signer.release(authorization).await;
                    return Err(e);
                }
            };
            let result = match self.send_signed_atomic_execute_request(exec_req).await {
                Ok(r) => r,
                Err(e) => {
                    // Transport error after the execute was sent: the tx may
                    // have landed. Do NOT blind-retry with a fresh prepare —
                    // surface a distinct error kind for caller reconciliation.
                    let msg = format!("{:#}", e);
                    if agent_logic::ledger_health::is_sequencer_unreachable(&msg) {
                        agent_logic::ledger_health::record_submit_failure();
                    }
                    report_submit_error(
                        "atomic_execute_ambiguous",
                        "warning", // needs reconciliation, not a failure
                        "ledger_client.atomic_execute",
                        &self.party_id,
                        Some(&prepared.command_id),
                        expectation,
                        0,
                        attempt_no,
                        &msg,
                    );
                    return Err(anyhow!(
                        "{}: execute failed with transport error (tx may have committed): {:#}",
                        ATOMIC_EXECUTE_AMBIGUOUS,
                        e
                    ));
                }
            };

            if !result.success {
                let error_msg = result.message.as_str();

                if error_msg.contains("SEQUENCER_BACKPRESSURE") {
                    warn!(
                        "SEQUENCER_BACKPRESSURE on atomic tx (attempt {}/{}) [{}]",
                        attempt_no, max_retries, prepared.command_id
                    );
                    signal_sequencer_backpressure();
                }

                // DUPLICATE_COMMAND: the command was accepted earlier — commit
                // status unknown without an update scan.
                if error_msg.contains("DUPLICATE_COMMAND") {
                    agent_logic::ledger_health::record_submit_success();
                    report_submit_error(
                        "atomic_execute_ambiguous",
                        "warning",
                        "ledger_client.atomic_execute",
                        &self.party_id,
                        Some(&prepared.command_id),
                        expectation,
                        0,
                        attempt_no,
                        error_msg,
                    );
                    return Err(anyhow!(
                        "{}: DUPLICATE_COMMAND (an earlier submission likely committed): {}",
                        ATOMIC_EXECUTE_AMBIGUOUS,
                        error_msg
                    ));
                }

                // Checked before any retry or window bail: a fresh prepare could settle twice
                if !server_failure_is_definite(error_msg) {
                    if agent_logic::ledger_health::is_sequencer_unreachable(error_msg) {
                        agent_logic::ledger_health::record_submit_failure();
                    }
                    report_submit_error(
                        "atomic_execute_ambiguous",
                        "warning",
                        "ledger_client.atomic_execute",
                        &self.party_id,
                        Some(&prepared.command_id),
                        expectation,
                        0,
                        attempt_no,
                        error_msg,
                    );
                    return Err(anyhow!(
                        "{ATOMIC_EXECUTE_AMBIGUOUS}: execute reported a failure after submission (tx may have committed): {error_msg}"
                    ));
                }

                // INACTIVE_CONTRACTS: safe to re-prepare (nothing committed)
                if error_msg.contains("INACTIVE_CONTRACTS") {
                    if !window_closed()
                        && budget.allows_retry(
                            attempt_no,
                            max_retries,
                            INACTIVE_RETRY_DELAY,
                            attempt_started.elapsed(),
                            &prepared.command_id,
                        )
                    {
                        warn!(
                            "INACTIVE_CONTRACTS on atomic tx (attempt {}/{}), re-preparing in 2s [{}]",
                            attempt_no, max_retries, prepared.command_id
                        );
                        tokio::time::sleep(INACTIVE_RETRY_DELAY).await;
                        continue;
                    }
                    if window_closed() {
                        report_submit_error(
                            "quote_window_closed",
                            "warning",
                            "ledger_client.atomic_execute",
                            &self.party_id,
                            Some(&prepared.command_id),
                            expectation,
                            0,
                            attempt_no,
                            error_msg,
                        );
                        anyhow::bail!("{QUOTE_WINDOW_CLOSED}: {error_msg}");
                    }
                    report_submit_error(
                        "INACTIVE_CONTRACTS",
                        "error",
                        "ledger_client.atomic_execute",
                        &self.party_id,
                        Some(&prepared.command_id),
                        expectation,
                        0,
                        attempt_no,
                        error_msg,
                    );
                    anyhow::bail!("INACTIVE_CONTRACTS after {} attempts: {}", attempt_no, error_msg);
                }

                if window_closed() {
                    // Nothing committed (the execute was rejected), so this is a
                    // clean re-quote — not an ambiguous outcome.
                    report_submit_error(
                        "quote_window_closed",
                        "warning",
                        "ledger_client.atomic_execute",
                        &self.party_id,
                        Some(&prepared.command_id),
                        expectation,
                        0,
                        attempt_no,
                        error_msg,
                    );
                    anyhow::bail!("{QUOTE_WINDOW_CLOSED}: {error_msg}");
                }

                let delay_ms = backoff_ms(attempt);
                let wait = Duration::from_millis(delay_ms);
                if budget.allows_retry(attempt_no, max_retries, wait, attempt_started.elapsed(), &prepared.command_id) {
                    warn!(
                        "Atomic transaction error (attempt {}/{}): {} — retrying in {}ms [{}]",
                        attempt_no, max_retries, error_msg, delay_ms, prepared.command_id
                    );
                    tokio::time::sleep(wait).await;
                    continue;
                }
                let unreachable = agent_logic::ledger_health::is_sequencer_unreachable(error_msg);
                if unreachable {
                    agent_logic::ledger_health::record_submit_failure();
                }
                report_submit_error(
                    classify_submit_error(error_msg),
                    "error",
                    "ledger_client.atomic_execute",
                    &self.party_id,
                    Some(&prepared.command_id),
                    expectation,
                    0,
                    attempt_no,
                    error_msg,
                );
                anyhow::bail!("Atomic transaction failed: {}", error_msg);
            }

            agent_logic::ledger_health::record_submit_success();
            return Ok(result);
        }

        Err(anyhow!("Atomic transaction submit: retry loop exhausted after {max_retries} attempt(s)"))
    }
}

#[cfg(test)]
mod direct_only_canonical_tests {
    use super::*;
    use orderbook_proto::ledger::TransferCip56Params;

    fn transfer(direct_only: bool) -> PrepareTransactionRequest {
        PrepareTransactionRequest {
            operation: TransactionOperation::TransferCip56 as i32,
            params: Some(Params::TransferCip56(TransferCip56Params {
                instrument_id: "tusdt-wire".into(),
                instrument_admin: "registry::1220aa".into(),
                receiver_party: "traffic-fee::1220bb".into(),
                amount: "13.125".into(),
                reference: Some("agent-traffic:p1".into()),
                input_holding_cids: Vec::new(),
                max_input_holdings: None,
                direct_only,
            })),
            request_signature: None,
            controller_command: None,
        }
    }

    // The ledger service verifies the flag inside the signed request
    #[test]
    fn a_direct_only_transfer_signs_the_flag() {
        let direct = String::from_utf8(build_canonical_from_prepare_request(&transfer(true)).unwrap()).unwrap();
        let plain = String::from_utf8(build_canonical_from_prepare_request(&transfer(false)).unwrap()).unwrap();
        assert!(direct.contains("direct_only=true\n"), "{direct}");
        assert!(!plain.contains("direct_only"), "an ordinary transfer keeps today's bytes: {plain}");
    }
}

#[cfg(test)]
mod quote_window_tests {
    use super::*;
    use crate::atomic_swap::PRECHECK_VALIDITY_MARGIN_MICROS as MARGIN;

    pub(super) fn atomic_settle(valid_until_micros: i64) -> OperationExpectation {
        OperationExpectation::AtomicDvpSettle {
            user_party: "user::1220aa".into(),
            venue_cid: "00be".into(),
            template_id: "#atomic-dvp-v2:AtomicDVP:AtomicDVP".into(),
            quote_id: "q-1".into(),
            ticket_id: String::new(),
            ticket_cid: None,
            side: "Buy".into(),
            base_amount: "5.0".into(),
            quote_amount: "25.0".into(),
            lp_party: "lp::1220bb".into(),
            base_instrument_id: "EDELx".into(),
            base_instrument_admin: "admin::1220cc".into(),
            quote_instrument_id: "cETH".into(),
            quote_instrument_admin: "admin::1220dd".into(),
            valid_until_micros,
            lp_input_holding_cids: vec!["00lp1".into()],
            user_input_holding_cids: vec!["00u1".into()],
            expected_fees: vec![],
            fee_party: None,
        }
    }

    #[test]
    fn only_atomic_settle_carries_a_deadline() {
        assert_eq!(quote_deadline_of(&atomic_settle(1_234)), Some(1_234));
        // Every other operation stays deadline-free, so the retry loop is
        // unchanged for it.
        assert_eq!(
            quote_deadline_of(&OperationExpectation::IssueTickets {
                lp_party: "lp::1220bb".into(),
                ticket_count: 4,
            }),
            None
        );
    }

    #[test]
    fn deadline_free_operations_never_stop_retrying() {
        assert!(!quote_window_closed(None, i64::MAX));
    }

    #[test]
    fn window_closes_once_less_than_the_margin_remains() {
        let now = 1_000_000_000;
        // Comfortably open: a full margin plus a second to spare.
        assert!(!quote_window_closed(Some(now + MARGIN + 1_000_000), now));
        // Exactly the margin left is NOT enough — prepare+sign+execute needs it.
        assert!(quote_window_closed(Some(now + MARGIN), now));
        // Already expired (the W10 case: the mediator timeout surfaced ~5 s
        // after the quote died, and the old code re-prepared 1 s later).
        assert!(quote_window_closed(Some(now - 5_000_000), now));
    }

    #[test]
    fn guard_agrees_with_the_taker_side_precheck_margin() {
        // Both sides must call the same window "closed" — otherwise the retry
        // loop re-prepares something settle_envelope would have rejected.
        let now = 1_000_000_000;
        let valid_until = now + MARGIN;
        assert!(quote_window_closed(Some(valid_until), now));
        assert!(now + MARGIN >= valid_until, "pre_submit_check bails here too");
    }
}

#[cfg(test)]
mod backpressure_pause_tests {
    use super::*;

    #[test]
    fn only_deadline_free_housekeeping_counts_as_background() {
        // These two are emitted solely by the DvpProposal GC, and skipping one
        // costs nothing — the contract stays active and the next scan re-queues
        // it.
        assert!(is_background_op(TransactionOperation::CancelDvpProposal as i32));
        assert!(is_background_op(TransactionOperation::RejectDvpProposal as i32));

        // Everything a user, a counterparty or a settlement is waiting on must
        // keep its retries: giving up on these turns congestion into a failed
        // trade rather than a deferred cleanup.
        assert!(!is_background_op(TransactionOperation::Allocate as i32));
        assert!(!is_background_op(TransactionOperation::PayDvpFee as i32));
        assert!(!is_background_op(TransactionOperation::PayAllocFee as i32));
        assert!(!is_background_op(TransactionOperation::ProposeDvp as i32));
        assert!(!is_background_op(TransactionOperation::AcceptDvp as i32));
        assert!(!is_background_op(TransactionOperation::Unspecified as i32));
    }

    /// One test, not several: the deadline is process-global, so separate tests
    /// would race each other through `signal_sequencer_backpressure`.
    #[tokio::test]
    async fn backpressure_arms_the_background_pause() {
        assert_eq!(
            background_pause_remaining(),
            None,
            "nothing should be paused before the first backpressure event",
        );
        // Merges wait for an overload forecast too
        {
            let _overload = crate::test_util::OVERLOAD_LOCK.lock().await;
            agent_logic::forecast::update_forecast(0, Some("0.45".into()));
            let overloaded = crate::merge_worker::network_asks_for_pause();
            agent_logic::forecast::update_forecast(0, None);
            assert_eq!((overloaded, crate::merge_worker::network_asks_for_pause()), (true, false));
        }

        signal_sequencer_backpressure();

        let background = background_pause_remaining().expect("background pause armed");
        assert!(background > 0 && background <= *BACKGROUND_PAUSE_SECS, "{background}s");
        assert!(crate::merge_worker::network_asks_for_pause());

        // The off-chain fee spends no ledger traffic, so the pause does not hold it back
        let fake = crate::test_util::FakeLedger::start(crate::test_util::Fake::Answer).await;
        let mut config = agent_logic::config::BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = fake.url.clone();
        let shutdown = agent_logic::shutdown::Shutdown::new();
        let queue = crate::payment_queue::PaymentQueue::new(
            config,
            false,
            false,
            false,
            false,
            agent_logic::confirm::new_confirm_lock(),
            crate::holdings_cache::HoldingsCache::new(false).cc(),
            shutdown.clone(),
        )
        .unwrap();
        let paid = tokio::time::timeout(Duration::from_secs(5), queue.submit_pay_fee("p1", "dvp")).await;
        shutdown.signal();
        let prepared = fake.calls("PreparePayFee");
        fake.stop().await;
        assert!(paid.is_ok(), "the fee is not held back by backpressure");
        assert_eq!(prepared, 1);
    }
}

#[cfg(test)]
mod auth_tests {
    use super::*;
    use tonic::service::Interceptor;

    fn sent_token(i: &mut AuthInterceptor) -> String {
        let request = i.call(Request::new(())).unwrap();
        request.metadata().get("authorization").unwrap().to_str().unwrap().to_string()
    }

    // A key that cannot be opened keeps the previous token instead of panicking
    #[test]
    fn interceptor_keeps_the_previous_token_when_the_key_cannot_be_opened() {
        let key = Secret::seal(&mut test_keys::seed32("cloud_agent.ledger_client.interceptor_party")).unwrap();
        let mut good = AuthInterceptor::for_party("party", "agent", &key, 3600, None).unwrap();
        let first = sent_token(&mut good);
        let identity = good.identity.as_mut().unwrap();
        identity.signer = AgentSigner::corrupt_for_tests();
        *agent_logic::sync::write(&identity.expires_at) = 0;
        assert_eq!(sent_token(&mut good), first);
        assert_eq!(*agent_logic::sync::read(&good.identity.as_ref().unwrap().expires_at), 0);
    }

    #[test]
    fn a_client_identity_needs_a_key_that_opens() {
        let err = AuthInterceptor::for_party("party", "agent", Secret::corrupt_for_tests(), 3600, None).err().unwrap();
        assert_eq!(err.to_string(), "sealed secret is corrupt");
        let mut anonymous = AuthInterceptor { identity: None };
        assert!(anonymous.call(Request::new(())).unwrap().metadata().get("authorization").is_none());
    }
}


#[cfg(test)]
mod bounded_io_tests {
    use super::*;
    use ed25519_dalek::SigningKey;
    use message_signing::sign_canonical;
    use crate::test_util::{refused_url, Fake, FakeLedger, RawCodec};
    use orderbook_proto::ledger::{
        prepare_transaction_request, FaucetRequest, GetUpdatesResponse, LedgerCreatedEvent,
        LedgerEvent, LedgerTransaction, RequestPreapprovalParams,
    };
    use orderbook_proto::rfqv2::IssueTicketsParams;
    use std::convert::Infallible;
    use std::future::Future;
    use std::sync::atomic::AtomicU32;
    use std::task::{Context as TaskContext, Poll};
    use tonic::codegen::http;
    use tonic::{Response, Status};

    fn key() -> Secret<32> {
        Secret::seal(&mut test_keys::seed32("cloud_agent.ledger_client.bounded_io_party")).unwrap()
    }

    fn short_bounds() -> CallBounds {
        CallBounds {
            call: Duration::from_millis(250),
            stream_idle: Duration::from_millis(250),
            stream_total: Duration::from_secs(3),
        }
    }

    /// A channel with no request timeout of its own, so only the client deadline bounds a call.
    fn lazy_channel(url: &str) -> Channel {
        let opts = ChannelOpts { request: None, keepalive: false, ..ChannelOpts::default() };
        transport::endpoint(url, opts).unwrap().connect_lazy()
    }

    fn dapp_client(channel: Channel, bounds: CallBounds) -> DAppProviderClient {
        DAppProviderClient::from_channel(channel, "party", "agent", key(), 3600, None, &[0u8; 32])
            .unwrap()
            .with_bounds(bounds)
    }

    fn atomic_client(channel: Channel, bounds: CallBounds) -> AtomicProviderClient {
        AtomicProviderClient::with_channel(channel, "party", "agent", key(), 3600, None, &[0u8; 32], bounds)
            .unwrap()
    }

    async fn expect_deadline<T>(what: &str, call: impl Future<Output = Result<T>>) {
        let result = tokio::time::timeout(Duration::from_secs(5), call)
            .await
            .unwrap_or_else(|_| panic!("{what}: the client deadline should end the call"));
        let Err(err) = result else { panic!("{what}: a silent peer cannot answer") };
        let text = format!("{err:#}");
        assert!(
            text.contains(&format!("{what} RPC failed (Unavailable): client deadline")),
            "{what}: {text}"
        );
    }

    // A peer that accepts TCP but never answers would hang these calls without a client deadline
    #[tokio::test]
    async fn every_ledger_call_is_bounded_by_the_client_deadline() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let mut c = dapp_client(lazy_channel(&url), short_bounds());
        let prepare = PrepareTransactionRequest {
            params: Some(prepare_transaction_request::Params::RequestPreapproval(
                RequestPreapprovalParams { instrument_admin: "admin".into(), ..Default::default() },
            )),
            ..Default::default()
        };
        expect_deadline("GetActiveContracts", c.get_active_contracts_partial(&[])).await;
        expect_deadline("GetLedgerEnd", c.get_ledger_end()).await;
        expect_deadline("GetUpdates", c.get_updates(0, None, &[], None)).await;
        expect_deadline("GetBalances", c.get_balances()).await;
        expect_deadline("GetPrepaidTrafficBalance", c.get_prepaid_traffic_balance()).await;
        expect_deadline("GetPreapprovals", c.get_preapprovals()).await;
        expect_deadline("GetDsoRates", c.get_dso_rates()).await;
        expect_deadline("GetSettlementContracts", c.get_settlement_contracts(&[])).await;
        expect_deadline("GetAmulets", c.get_amulets()).await;
        expect_deadline("SyncHoldings", c.sync_holdings(SyncHoldingsRequest::default())).await;
        expect_deadline("PrepareTransaction", c.prepare_transaction(prepare)).await;
        expect_deadline("ExecuteTransaction", c.execute_transaction("tx", "sig", "{}")).await;
        expect_deadline("RequestFaucet", c.request_faucet(FaucetRequest::default())).await;
        expect_deadline("ListFaucetInstruments", c.list_faucet_instruments()).await;
        expect_deadline("PreparePayFee", c.prepare_pay_fee("p1", "dvp")).await;
        expect_deadline("ExecutePayFee", c.execute_pay_fee("p1", "dvp", "{}", "s1", "")).await;
        drop(silent);
    }

    #[tokio::test]
    async fn every_atomic_call_is_bounded_by_the_client_deadline() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", silent.local_addr().unwrap());
        let mut c = atomic_client(lazy_channel(&url), short_bounds());
        let prepare = PrepareAtomicTransactionRequest {
            params: Some(AtomicParams::IssueTickets(IssueTicketsParams { ticket_ids: vec!["t1".into()] })),
            ..Default::default()
        };
        expect_deadline("PrepareAtomicTransaction", c.prepare_atomic(prepare)).await;
        expect_deadline("ExecuteAtomicTransaction", c.execute_atomic("tx", "sig", "{}")).await;
        expect_deadline("GetAtomicContracts", c.get_atomic_contracts(&[], &[])).await;
        drop(silent);
    }

    // ---- a fake ledger whose streams send two empty messages, then stall, end or fail ----

    /// A client of a fake ledger whose unary calls answer and whose streams follow `mode`.
    async fn fake_ledger(mode: Fake) -> DAppProviderClient {
        let fake = FakeLedger::start(mode).await;
        dapp_client(lazy_channel(&fake.url), short_bounds())
    }

    // A stream that stalls after headers used to hang the caller forever
    #[tokio::test]
    async fn a_stalled_updates_stream_returns_its_prefix_as_incomplete() {
        let mut c = fake_ledger(Fake::StreamStall).await;
        let (updates, complete) = tokio::time::timeout(Duration::from_secs(5), c.get_updates(0, None, &[], None))
            .await
            .expect("the idle bound should end the stream")
            .unwrap();
        assert_eq!(updates.len(), 2, "messages before the stall are kept");
        assert!(!complete);
    }

    #[tokio::test]
    async fn updates_streams_report_whether_they_completed() {
        let (updates, complete) = fake_ledger(Fake::Answer).await.get_updates(0, None, &[], None).await.unwrap();
        assert_eq!((updates.len(), complete), (2, true));
        let (updates, complete) = fake_ledger(Fake::StreamFail).await.get_updates(0, None, &[], None).await.unwrap();
        assert_eq!((updates.len(), complete), (2, false));
    }

    #[tokio::test]
    async fn a_stalled_acs_stream_is_bounded_and_never_passes_as_complete() {
        let mut c = fake_ledger(Fake::StreamStall).await;
        let (_, complete) = tokio::time::timeout(Duration::from_secs(5), c.get_active_contracts_partial(&[]))
            .await
            .expect("the idle bound should end the stream")
            .unwrap();
        assert!(!complete);
        let strict = tokio::time::timeout(Duration::from_secs(5), c.get_active_contracts(&[])).await.unwrap();
        assert!(strict.unwrap_err().to_string().contains("snapshot incomplete"));
        let (_, complete) = fake_ledger(Fake::Answer).await.get_active_contracts_partial(&[]).await.unwrap();
        assert!(complete);
    }

    #[tokio::test]
    async fn the_total_bound_ends_a_stream_that_keeps_trickling() {
        let mut c = fake_ledger(Fake::StreamStall).await;
        c.bounds = CallBounds { stream_idle: Duration::from_secs(30), stream_total: Duration::from_millis(300), ..short_bounds() };
        let (updates, complete) = tokio::time::timeout(Duration::from_secs(5), c.get_updates(0, None, &[], None))
            .await
            .expect("the total bound should end the stream")
            .unwrap();
        assert_eq!((updates.len(), complete), (2, false));
    }

    // ---- update scans ----

    fn tx_update(command_id: &str, update_id: &str) -> GetUpdatesResponse {
        GetUpdatesResponse {
            update: Some(get_updates_response::Update::Transaction(LedgerTransaction {
                command_id: command_id.into(),
                update_id: update_id.into(),
                events: vec![LedgerEvent {
                    event: Some(ledger_event::Event::Created(LedgerCreatedEvent {
                        contract_id: "00cid".into(),
                        ..Default::default()
                    })),
                }],
                ..Default::default()
            })),
        }
    }

    // A miss in a truncated scan must not read as "never executed"
    #[test]
    fn a_miss_in_an_incomplete_scan_is_unknown() {
        let updates = vec![tx_update("other", "u0")];
        assert!(matches!(scan_updates(&updates, true, "cmd"), UpdateScan::NotFound));
        let UpdateScan::Unknown(why) = scan_updates(&updates, false, "cmd") else {
            panic!("an incomplete scan without the command is unknown");
        };
        assert!(why.contains("incomplete after 1 update(s)"), "{why}");
        assert!(matches!(scan_updates(&[], false, "cmd"), UpdateScan::Unknown(_)));
    }

    #[test]
    fn a_cut_scan_reaches_the_highest_offset_it_was_given() {
        let at = |offset: i64| GetUpdatesResponse {
            update: Some(get_updates_response::Update::Transaction(LedgerTransaction {
                offset,
                ..Default::default()
            })),
        };
        let checkpoint = GetUpdatesResponse {
            update: Some(get_updates_response::Update::OffsetCheckpoint(
                orderbook_proto::ledger::LedgerOffsetCheckpoint { offset: 90 },
            )),
        };
        assert_eq!(last_offset(&[at(41), at(57), checkpoint.clone()]), Some(90));
        assert_eq!(last_offset(&[at(41), at(57)]), Some(57));
        assert_eq!(last_offset(&[GetUpdatesResponse { update: None }]), None);
        assert_eq!(last_offset(&[]), None);
    }

    #[test]
    fn a_hit_counts_even_in_an_incomplete_scan() {
        let updates = vec![tx_update("other", "u0"), tx_update("cmd", "u1")];
        for complete in [true, false] {
            let UpdateScan::Found(found) = scan_updates(&updates, complete, "cmd") else {
                panic!("the command is in the scanned prefix");
            };
            assert!(found.success);
            assert_eq!(found.update_id, "u1");
            assert_eq!(found.contract_id.as_deref(), Some("00cid"));
        }
    }

    // The fake ledger ends at offset 0, so a start of -1 makes it scan its update stream
    #[tokio::test]
    async fn a_scan_over_a_stalled_stream_is_unknown() {
        let mut c = fake_ledger(Fake::StreamStall).await;
        let scan = tokio::time::timeout(Duration::from_secs(5), c.find_transaction_in_updates("cmd", -1))
            .await
            .expect("the idle bound should end the scan");
        let UpdateScan::Unknown(why) = scan else { panic!("expected Unknown, got {scan:?}") };
        assert!(why.contains("incomplete after 2 update(s)"), "{why}");
        let scan = fake_ledger(Fake::StreamFail).await.find_transaction_in_updates("cmd", -1).await;
        assert!(matches!(scan, UpdateScan::Unknown(_)), "{scan:?}");
        let scan = fake_ledger(Fake::StreamRefuse).await.find_transaction_in_updates("cmd", -1).await;
        let UpdateScan::Unknown(why) = scan else { panic!("expected Unknown, got {scan:?}") };
        assert!(why.starts_with("updates scan failed"), "{why}");
        let scan = fake_ledger(Fake::Answer).await.find_transaction_in_updates("cmd", -1).await;
        assert!(matches!(scan, UpdateScan::NotFound), "{scan:?}");
        let scan = fake_ledger(Fake::StreamStall).await.find_transaction_in_updates("cmd", 0).await;
        assert!(matches!(scan, UpdateScan::NotFound), "nothing new since the start: {scan:?}");
    }

    // An inconclusive scan used to count as "not found", so the command was executed again
    #[tokio::test]
    async fn an_execute_error_with_an_inconclusive_scan_is_not_retried() {
        let expectation = OperationExpectation::IssueTickets { lp_party: "lp".into(), ticket_count: 1 };
        let mut c = dapp_client(lazy_channel(&refused_url()), short_bounds());
        let failed = || anyhow!("ExecuteTransaction RPC failed (Internal): boom");
        let recovery = c
            .recover_after_execute_error(failed(), "cmd", 7, Duration::ZERO, &expectation, 0, 1)
            .await;
        let ExecuteRecovery::Stop(err) = recovery else { panic!("expected Stop, got {recovery:?}") };
        assert!(is_ambiguous_execute_error(&err));
        let text = format!("{err:#}");
        assert!(text.contains("ledger end unavailable") && text.ends_with("boom"), "{text}");

        // Recovery off (no start offset): retried as before
        let recovery = c.recover_after_execute_error(failed(), "cmd", 0, Duration::ZERO, &expectation, 0, 1).await;
        assert!(matches!(recovery, ExecuteRecovery::Retry(_)), "{recovery:?}");
        // Not on the ledger yet: a re-prepare is allowed, but a later failure is still marked unknown
        let mut quiet = fake_ledger(Fake::Answer).await;
        let recovery = quiet.recover_after_execute_error(failed(), "cmd", 7, Duration::ZERO, &expectation, 0, 1).await;
        assert!(matches!(recovery, ExecuteRecovery::Retry(_)), "{recovery:?}");
    }

    // ---- a fake ledger that signs a prepare, then fails every execute ----

    /// The seed the fake ledger service signs with.
    fn server_seed() -> [u8; 32] {
        test_keys::seed32("cloud_agent.ledger_client.fake_ledger_service")
    }

    fn put_varint(mut v: u64, out: &mut Vec<u8>) {
        while v >= 0x80 {
            out.push((v as u8) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }

    fn put_bytes(field: u64, data: &[u8], out: &mut Vec<u8>) {
        put_varint((field << 3) | 2, out);
        put_varint(data.len() as u64, out);
        out.extend_from_slice(data);
    }

    fn signature_field(field: u64, canonical: &[u8], out: &mut Vec<u8>) {
        let sig = sign_canonical(&server_seed(), canonical);
        let mut m = Vec::new();
        put_bytes(1, sig.signature_b64.as_bytes(), &mut m);
        put_bytes(2, sig.public_key_b64url.as_bytes(), &mut m);
        put_bytes(3, sig.signing_scheme.as_bytes(), &mut m);
        put_bytes(field, &m, out);
    }

    /// An IssueTickets transaction of "lp" that issues no ticket ([`crate::test_util::tickets_transaction`]).
    /// It hashes; the checks of an operation that observes them pass it, and those of a strict
    /// operation refuse it.
    static EMPTY_TX: std::sync::LazyLock<Vec<u8>> = std::sync::LazyLock::new(|| crate::test_util::tickets_transaction("lp"));

    /// A PrepareTransactionResponse for command "cmd-1" carrying [`EMPTY_TX`] and its own hash,
    /// signed by `server_seed`.
    fn signed_prepare(party: &str) -> Vec<u8> {
        signed_prepare_carrying(party, &EMPTY_TX)
    }

    struct Fixed(Result<Vec<u8>, Status>);

    impl tonic::server::UnaryService<()> for Fixed {
        type Response = Vec<u8>;
        type Future = tonic::codegen::BoxFuture<Response<Vec<u8>>, Status>;
        fn call(&mut self, _: tonic::Request<()>) -> Self::Future {
            let reply = self.0.clone();
            Box::pin(async move { reply.map(Response::new) })
        }
    }

    /// An execute response reporting `error` in field `error_field`, signed by `server_seed`.
    fn signed_failure(error: &str, error_field: u64) -> Vec<u8> {
        let mut m = Vec::new();
        put_bytes(error_field, error.as_bytes(), &mut m);
        signature_field(30, &canonical_execute_response(false, "", None, Some(error), None, None), &mut m);
        m
    }

    /// Ledger end 7, a signed prepare, and `execute` as the answer to every other call.
    #[derive(Clone)]
    struct SigningLedger {
        prepare: Vec<u8>,
        execute: Result<Vec<u8>, Status>,
    }

    impl SigningLedger {
        /// Its execute times out.
        fn timing_out() -> Self {
            Self { prepare: signed_prepare("party"), execute: Err(Status::deadline_exceeded("Timeout expired")) }
        }

        /// Its execute reports `error`, in the response field `error_field`.
        fn failing(error: &str, error_field: u64) -> Self {
            Self { prepare: signed_prepare("party"), execute: Ok(signed_failure(error, error_field)) }
        }
    }

    impl tonic::server::NamedService for SigningLedger {
        const NAME: &'static str = "silvana.ledger.v1.DAppProviderService";
    }

    impl<B> tonic::codegen::Service<http::Request<B>> for SigningLedger
    where
        B: tonic::codegen::Body + Send + 'static,
        B::Error: Into<tonic::codegen::StdError> + Send + 'static,
    {
        type Response = http::Response<tonic::body::Body>;
        type Error = Infallible;
        type Future = tonic::codegen::BoxFuture<Self::Response, Infallible>;

        fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: http::Request<B>) -> Self::Future {
            let path = req.uri().path().to_string();
            let reply = if path.ends_with("/GetLedgerEnd") {
                Ok(vec![0x08, 7])
            } else if path.ends_with("/PrepareTransaction") || path.ends_with("/PrepareAtomicTransaction") {
                Ok(self.prepare.clone())
            } else {
                self.execute.clone()
            };
            let (parts, _) = req.into_parts();
            let req = http::Request::from_parts(parts, tonic::body::Body::new(String::from("\0\0\0\0\0")));
            Box::pin(async move { Ok(tonic::server::Grpc::new(RawCodec).unary(Fixed(reply), req).await) })
        }
    }

    /// [`SigningLedger`] served as the atomic service.
    #[derive(Clone)]
    struct AtomicSigningLedger(SigningLedger);

    impl tonic::server::NamedService for AtomicSigningLedger {
        const NAME: &'static str = "silvana.rfqv2.v1.AtomicDvpProviderService";
    }

    impl<B> tonic::codegen::Service<http::Request<B>> for AtomicSigningLedger
    where
        B: tonic::codegen::Body + Send + 'static,
        B::Error: Into<tonic::codegen::StdError> + Send + 'static,
    {
        type Response = http::Response<tonic::body::Body>;
        type Error = Infallible;
        type Future = tonic::codegen::BoxFuture<Self::Response, Infallible>;

        fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
            Poll::Ready(Ok(()))
        }

        fn call(&mut self, req: http::Request<B>) -> Self::Future {
            tonic::codegen::Service::call(&mut self.0, req)
        }
    }

    /// Serve `routes` on a free port; returns its URL and the server task.
    async fn serve(routes: tonic::service::Routes) -> (String, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
        let server = tokio::spawn(async move {
            let _ = tonic::transport::Server::builder().add_routes(routes).serve_with_incoming(incoming).await;
        });
        (url, server)
    }

    fn server_key() -> [u8; 32] {
        SigningKey::from_bytes(&server_seed()).verifying_key().to_bytes()
    }

    fn preapproval_request() -> PrepareTransactionRequest {
        PrepareTransactionRequest {
            params: Some(prepare_transaction_request::Params::RequestPreapproval(
                RequestPreapprovalParams { instrument_admin: "admin".into(), ..Default::default() },
            )),
            ..Default::default()
        }
    }

    /// One V1 submit attempt against `ledger`; returns its error.
    async fn submit_once(ledger: SigningLedger) -> anyhow::Error {
        let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
        let mut c = DAppProviderClient::from_channel(lazy_channel(&url), "party", "agent", key(), 3600, None, &server_key())
            .unwrap()
            .with_bounds(short_bounds());
        // An expectation the inspector does not check, so the empty fake transaction passes
        let expectation = OperationExpectation::IssueTickets { lp_party: "lp".into(), ticket_count: 1 };
        let submit = c.submit_with_retries(preapproval_request(), &expectation, false, false, false, 1);
        let err = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded").unwrap_err();
        server.abort();
        err
    }

    // An execute that timed out and was not yet on the ledger used to end as a plain failure
    #[tokio::test]
    async fn a_failure_after_an_unconfirmed_execute_is_outcome_unknown() {
        let err = submit_once(SigningLedger::timing_out()).await;
        let text = format!("{err:#}");
        assert!(is_ambiguous_execute_error(&err), "{text}");
        assert!(text.contains("earlier execute cmd-1 may still commit") && text.contains("Timeout expired"), "{text}");
    }

    const COMPLETIONS_ERROR: &str = "error sending request for url (http://participant/v2/commands/completions)";

    // A failure the server reports after the participant took the submission may still commit
    #[tokio::test]
    async fn a_server_reported_failure_after_submission_is_outcome_unknown() {
        let err = submit_once(SigningLedger::failing(COMPLETIONS_ERROR, 4)).await;
        let text = format!("{err:#}");
        assert!(is_ambiguous_execute_error(&err), "{text}");
        assert!(text.contains("earlier execute cmd-1 may still commit") && text.ends_with(COMPLETIONS_ERROR), "{text}");

        let err = submit_once(SigningLedger::failing("Transaction failed: rejected", 4)).await;
        assert!(!is_ambiguous_execute_error(&err), "a completion rejection is definite: {err:#}");
    }

    /// An execute response reporting success under `update_id`, signed by `server_seed`.
    fn signed_success(update_id: &str) -> Vec<u8> {
        let mut m = vec![0x08, 1];
        if !update_id.is_empty() {
            put_bytes(2, update_id.as_bytes(), &mut m);
        }
        signature_field(30, &canonical_execute_response(true, update_id, None, None, None, None), &mut m);
        m
    }

    /// A payment sent to `ledger`, through the whole client.
    async fn pay(ledger: SigningLedger) -> Result<ExecuteTransactionResponse> {
        let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
        let mut c = DAppProviderClient::from_channel(lazy_channel(&url), "party", "agent", key(), 3600, None, &server_key())
            .unwrap()
            .with_bounds(short_bounds());
        let expectation = OperationExpectation::IssueTickets { lp_party: "lp".into(), ticket_count: 1 };
        let submit = c.submit_payment(preapproval_request(), &expectation, false, false, false);
        let end = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded");
        server.abort();
        end
    }

    #[tokio::test]
    async fn a_payment_is_done_only_with_its_update_id() {
        let answering = |update_id: &str| SigningLedger { prepare: signed_prepare("party"), execute: Ok(signed_success(update_id)) };
        assert_eq!(pay(answering("update-1")).await.unwrap().update_id, "update-1");
        let open = pay(answering("")).await.unwrap_err();
        assert!(crate::is_pending(&open), "{open:#}");
        let dry = ExecuteTransactionResponse::default();
        assert!(payment_end(Ok(dry), true).is_ok(), "a dry run sends nothing");
    }

    #[tokio::test]
    async fn a_payment_that_failed_is_open_only_while_it_may_be_paid() {
        let duplicate = "Execute submission failed (HTTP 409): DUPLICATE_COMMAND";
        let end = pay(SigningLedger::failing(duplicate, 4)).await.unwrap_err();
        let text = format!("{end:#}");
        assert!(crate::is_pending(&end) && text.contains("Command already submitted (DUPLICATE_COMMAND)"), "{text}");
        for (open, ledger) in [
            (true, SigningLedger::timing_out()),
            (true, SigningLedger::failing(COMPLETIONS_ERROR, 4)),
            (true, SigningLedger::failing("Execute submission failed (HTTP 409): SUBMISSION_ALREADY_IN_FLIGHT", 4)),
            (true, SigningLedger::failing("Execute submission failed (HTTP 503): unavailable", 4)),
            (false, SigningLedger::failing("Execute submission failed (HTTP 409): INACTIVE_CONTRACTS", 4)),
            (false, SigningLedger::failing("Transaction failed: rejected", 4)),
            (false, SigningLedger { prepare: Vec::new(), ..SigningLedger::timing_out() }),
        ] {
            let made = submit_once(ledger).await;
            let made_text = format!("{made:#}");
            let end = payment_end(Err(made), false).unwrap_err();
            assert_eq!(crate::is_pending(&end), open, "{made_text}");
            assert!(format!("{end:#}").contains(&made_text), "the reason is kept: {end:#}");
        }
    }

    #[test]
    fn a_payment_the_signer_refused_is_open_only_if_its_order_signed_before() {
        use signing_gate::refusal::RefusalCode;
        for code in RefusalCode::ALL {
            let refused = || anyhow::Error::new(agent_logic::signer::SignerRefusal { code: code.as_u32() });
            for err in [refused(), refused().context("sign the transaction")] {
                let end = payment_end(Err(err), false).unwrap_err();
                assert_eq!(crate::is_pending(&end), code == RefusalCode::Replay, "{end:#}");
                assert!(format!("{end:#}").contains(&format!("(code {})", code.as_u32())), "{end:#}");
            }
        }
        let presign = anyhow::Error::new(crate::control::intent::ContentRefusal::Unmodelled(vec!["Foo:Bar".into()]));
        assert!(!crate::is_pending(&payment_end(Err(presign), false).unwrap_err()));
    }

    #[tokio::test]
    async fn a_payment_of_a_local_signer_keeps_its_tries() {
        let signer = agent_logic::signer::resolve(key()).unwrap();
        for configured in [1, 5] {
            assert_eq!(payment_tries(&signer, configured), configured);
        }
        let gone = "Execute submission failed (HTTP 409): INACTIVE_CONTRACTS";
        let end = pay(SigningLedger::failing(gone, 4)).await.unwrap_err();
        assert!(format!("{end:#}").contains(&format!("after {} attempts", *MAX_RETRIES)), "{end:#}");
        assert!(!crate::is_pending(&end));
    }

    /// One atomic submit attempt for `expectation` against `ledger`; returns its error.
    async fn submit_atomic_once(ledger: SigningLedger, expectation: OperationExpectation) -> anyhow::Error {
        let (url, server) = serve(tonic::service::Routes::new(AtomicSigningLedger(ledger))).await;
        let mut c = AtomicProviderClient::with_channel(
            lazy_channel(&url), "party", "agent", key(), 3600, None, &server_key(), short_bounds(),
        )
        .unwrap();
        let req = PrepareAtomicTransactionRequest {
            params: Some(AtomicParams::IssueTickets(IssueTicketsParams { ticket_ids: vec!["t1".into()] })),
            ..Default::default()
        };
        // Forced: a field check's refusal of the empty fake transaction is passed, nothing else
        let submit = c.submit_atomic_with_retries(req, &expectation, false, false, true, 1);
        let err = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded").unwrap_err();
        server.abort();
        err
    }

    // A re-prepare or a closed-window requote after such a failure could settle a second time
    #[tokio::test]
    async fn an_atomic_failure_reported_after_submission_is_ambiguous() {
        let tickets = OperationExpectation::IssueTickets { lp_party: "lp".into(), ticket_count: 1 };
        let err = submit_atomic_once(SigningLedger::failing(COMPLETIONS_ERROR, 3), tickets.clone()).await;
        assert!(format!("{err:#}").contains(ATOMIC_EXECUTE_AMBIGUOUS), "{err:#}");

        let closed = super::quote_window_tests::atomic_settle(0);
        let settle = |error: &str| SigningLedger {
            prepare: signed_prepare_carrying("party", &crate::test_util::settle_transaction("user::1220aa", "00be")),
            ..SigningLedger::failing(error, 3)
        };
        let err = submit_atomic_once(settle(COMPLETIONS_ERROR), closed.clone()).await;
        assert!(format!("{err:#}").contains(ATOMIC_EXECUTE_AMBIGUOUS), "checked before the window: {err:#}");

        let err = submit_atomic_once(settle("Transaction failed: rejected"), closed).await;
        assert!(format!("{err:#}").starts_with(QUOTE_WINDOW_CLOSED), "{err:#}");
        let err = submit_atomic_once(SigningLedger::failing("Transaction failed: rejected", 3), tickets).await;
        assert!(!is_ambiguous_execute_error(&err), "{err:#}");
    }

    #[tokio::test]
    async fn both_submit_paths_survey_what_they_sign() {
        let counts = || {
            crate::control_survey::SURVEY
                .snapshot()
                .into_iter()
                .find(|(kind, _)| *kind == "issue_tickets")
                .map(|(_, c)| (c.signed, c.hash_match, c.facts_error))
                .unwrap_or_default()
        };
        // The fake ticket batch is signed with its own matching hash
        let before = counts();
        let _ = submit_once(SigningLedger::failing("Transaction failed: rejected", 4)).await;
        let after = counts();
        assert!(after.0 > before.0 && after.1 > before.1, "{before:?} -> {after:?}");

        let tickets = OperationExpectation::IssueTickets { lp_party: "lp".into(), ticket_count: 1 };
        let before = counts();
        let _ = submit_atomic_once(SigningLedger::failing("Transaction failed: rejected", 3), tickets).await;
        let after = counts();
        assert!(after.0 > before.0 && after.1 > before.1, "{before:?} -> {after:?}");
    }

    /// [`signed_prepare`] carrying `prepared` as its transaction, with its own hash.
    fn signed_prepare_carrying(party: &str, prepared: &[u8]) -> Vec<u8> {
        let computed = tx_verifier::hasher::try_compute_hash(prepared, "V2").expect("the transaction hashes");
        signed_prepare_hashed(party, prepared, computed)
    }

    /// A signed prepare carrying `prepared` and `server_hash`, whatever `prepared` hashes to.
    fn signed_prepare_hashed(party: &str, prepared: &[u8], server_hash: [u8; 32]) -> Vec<u8> {
        let hash = BASE64.encode(server_hash);
        let (txid, cmd, version, fees) = ("tx-1", "cmd-1", "V2", "[]");
        let mut m = Vec::new();
        put_bytes(1, txid.as_bytes(), &mut m);
        put_bytes(2, hash.as_bytes(), &mut m);
        put_bytes(3, cmd.as_bytes(), &mut m);
        put_bytes(5, prepared, &mut m);
        put_bytes(6, version.as_bytes(), &mut m);
        put_bytes(8, fees.as_bytes(), &mut m);
        signature_field(30, &message_signing::canonical_prepare_response(txid, &hash, cmd, prepared, version), &mut m);
        signature_field(31, &message_signing::canonical_tx_fees_authorization(party, txid, fees), &mut m);
        m
    }

    #[tokio::test]
    async fn both_submit_paths_capture_the_servers_bytes_right_before_signing() {
        use crate::tx_capture::test_sink;
        let prepared = EMPTY_TX.to_vec();
        let computed = tx_verifier::hasher::try_compute_hash(&prepared, "V2").unwrap();
        let ledger = |error_field: u64| SigningLedger {
            prepare: signed_prepare_carrying("party", &prepared),
            execute: Ok(signed_failure("Transaction failed: rejected", error_field)),
        };
        let tickets = OperationExpectation::IssueTickets { lp_party: "lp".into(), ticket_count: 1 };
        let (_, ledger_lines) = test_sink::collect(submit_once(ledger(4))).await;
        let (_, atomic_lines) = test_sink::collect(submit_atomic_once(ledger(3), tickets.clone())).await;
        for (lines, path) in [(&ledger_lines, "ledger"), (&atomic_lines, "atomic")] {
            assert_eq!(lines.len(), 1, "one record per signature: {lines:?}");
            let line = &lines[0];
            assert_eq!((line["kind"].as_str(), line["path"].as_str()), (Some("issue_tickets"), Some(path)));
            assert_eq!((line["command_id"].as_str(), line["hashing_scheme_version"].as_str()), (Some("cmd-1"), Some("V2")));
            assert_eq!(line["server_hash_hex"], hex::encode(computed));
            assert_eq!((line["computed_hash_hex"].as_str(), line["hash_check"].as_str()), (Some(hex::encode(computed).as_str()), Some("match")));
            let captured = BASE64.decode(line["prepared_transaction"].as_str().unwrap()).unwrap();
            assert_eq!(captured, prepared, "the bytes the server sent");
        }
        // A dry run signs nothing and captures nothing
        let (url, server) = serve(tonic::service::Routes::new(ledger(4))).await;
        let mut c = DAppProviderClient::from_channel(lazy_channel(&url), "party", "agent", key(), 3600, None, &server_key())
            .unwrap()
            .with_bounds(short_bounds());
        let dry = c.submit_with_retries(preapproval_request(), &tickets, false, true, false, 1);
        let (dry, lines) = test_sink::collect(tokio::time::timeout(Duration::from_secs(30), dry)).await;
        server.abort();
        assert!(matches!(dry, Ok(Ok(_))) && lines.is_empty(), "{lines:?}");
    }

    #[test]
    fn server_failures_are_definite_only_with_proof() {
        for definite in [
            "Transaction failed: INACTIVE_CONTRACTS",
            "Transaction session not found: tx-1 (expired or invalid)",
            "fees_json mismatch: cloud-agent echoed a different schedule",
            "Invalid party ID format: expected 'namespace::fingerprint', got 'x'",
            "error sending request for url (http://participant/v2/state/ledger-end)",
            "Missing offset in ledger-end response",
            "Execute submission failed (HTTP 400 Bad Request): {}",
            "Execute submission failed (HTTP 503 Service Unavailable): SEQUENCER_BACKPRESSURE",
            "USDCX_NOT_SUBMITTED: the burn record could not be written",
        ] {
            assert!(server_failure_is_definite(definite), "{definite}");
        }
        for ambiguous in [
            COMPLETIONS_ERROR,
            "error sending request for url (http://participant/v2/interactive-submission/execute)",
            "Timeout waiting for transaction completion (submission_id: s)",
            "Execute submission failed (HTTP 502 Bad Gateway): upstream",
            "Execute submission failed (HTTP 408 Request Timeout): {}",
            "Execute submission failed (HTTP 409 Conflict) [ambiguous_in_flight] (submission_id: s): SEQUENCER_REQUEST_FAILED",
            "Execute submission failed (HTTP 429 Too Many Requests) [ambiguous_in_flight] (submission_id: s): busy",
            "Transaction failed: SUBMISSION_ALREADY_IN_FLIGHT",
            "error decoding response body",
            "USDCX_OUTCOME_UNKNOWN command_id=usdcx-burn-ab: Execute submission failed (HTTP 400 Bad Request): {}",
            "",
        ] {
            assert!(!server_failure_is_definite(ambiguous), "{ambiguous}");
        }
    }

    /// One guarded submit attempt against `ledger`; returns its error.
    async fn submit_guarded_once(
        ledger: SigningLedger,
        expectation: &OperationExpectation,
        force: bool,
        hook: &mut (dyn FnMut(&PreSignContext<'_>) -> Result<()> + Send),
    ) -> anyhow::Error {
        let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
        let mut c = DAppProviderClient::from_channel(lazy_channel(&url), "party", "agent", key(), 3600, None, &server_key())
            .unwrap()
            .with_bounds(short_bounds());
        let opts = SubmitOptions { max_retries: 1, pre_sign: Some(hook) };
        let submit = c.submit_transaction_guarded(preapproval_request(), expectation, false, false, force, opts);
        let err = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded").unwrap_err();
        server.abort();
        err
    }

    #[tokio::test]
    async fn the_pre_sign_hook_runs_before_signing_and_can_stop_it() {
        // An expectation the inspector does not check, so the empty fake transaction passes
        let expectation = OperationExpectation::IssueTickets { lp_party: "lp".into(), ticket_count: 1 };
        let mut seen = Vec::new();
        let mut refuse = |ctx: &PreSignContext<'_>| -> Result<()> {
            seen.push(ctx.command_id.to_string());
            anyhow::bail!("guard says no")
        };
        let err = submit_guarded_once(
            SigningLedger::failing("Transaction failed: rejected", 4), &expectation, false, &mut refuse,
        )
        .await;
        let text = format!("{err:#}");
        assert!(text.contains("refused before signing") && text.contains("guard says no"), "{text}");
        assert!(!is_ambiguous_execute_error(&err), "nothing was signed or executed: {text}");
        assert_eq!(seen, vec!["cmd-1".to_string()]);

        // An accepting hook lets the attempt sign and execute.
        let mut calls = 0;
        let mut allow = |_: &PreSignContext<'_>| -> Result<()> {
            calls += 1;
            Ok(())
        };
        let err = submit_guarded_once(
            SigningLedger::failing("Transaction failed: rejected", 4), &expectation, false, &mut allow,
        )
        .await;
        assert!(format!("{err:#}").contains("Transaction failed: rejected"), "{err:#}");
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn force_never_signs_a_rejected_strict_operation() {
        // The fake prepared transaction is empty: the USDCx and AcceptDvp inspectors reject it.
        let usdcx = OperationExpectation::UsdcxUpdatePreApproval {
            party: "party".into(),
            network: "mainnet".into(),
            pre_approval: true,
        };
        let accept_dvp = OperationExpectation::AcceptDvp {
            acceptor: "party".into(),
            proposal_id: "p1".into(),
            dvp_proposal_cid: "00ab".into(),
            expected_delivery_amount: "1".into(),
            expected_payment_amount: "2".into(),
            expected_delivery_instrument_id: "BASE".into(),
            expected_delivery_instrument_admin: "admin".into(),
            expected_payment_instrument_id: "QUOTE".into(),
            expected_payment_instrument_admin: "admin".into(),
            terms: None,
        };
        for expectation in [usdcx, accept_dvp] {
            assert!(expectation.is_strict());
            let mut hook_ran = false;
            let mut hook = |_: &PreSignContext<'_>| -> Result<()> {
                hook_ran = true;
                Ok(())
            };
            let err = submit_guarded_once(
                SigningLedger::failing("Transaction failed: rejected", 4), &expectation, true, &mut hook,
            )
            .await;
            let text = format!("{err:#}");
            assert!(text.contains("Transaction verification REJECTED"), "{text}");
            assert!(!hook_ran, "nothing may be signed");
        }
    }

    #[tokio::test]
    async fn force_never_signs_an_atomic_operation_that_requires_a_hash_match() {
        use crate::tx_capture::test_sink;
        let usdcx = OperationExpectation::UsdcxUpdatePreApproval {
            party: "party".into(),
            network: "mainnet".into(),
            pre_approval: true,
        };
        let accept_dvp = OperationExpectation::AcceptDvp {
            acceptor: "party".into(),
            proposal_id: "p1".into(),
            dvp_proposal_cid: "00ab".into(),
            expected_delivery_amount: "1".into(),
            expected_payment_amount: "2".into(),
            expected_delivery_instrument_id: "BASE".into(),
            expected_delivery_instrument_admin: "admin".into(),
            expected_payment_instrument_id: "QUOTE".into(),
            expected_payment_instrument_admin: "admin".into(),
            terms: None,
        };
        // The empty transaction, under a server hash its local hash differs from, and under its own
        let local = tx_verifier::hasher::try_compute_hash(&EMPTY_TX, "V2");
        assert!(matches!(local, Ok(hash) if hash != [1u8; 32]), "{local:?}");
        for expectation in [usdcx, accept_dvp] {
            assert!(expectation.is_strict());
            for prepare in [signed_prepare_hashed("party", &EMPTY_TX, [1u8; 32]), signed_prepare("party")] {
                let ledger = SigningLedger { prepare, execute: Ok(signed_failure("Transaction failed: rejected", 3)) };
                let (err, lines) = test_sink::collect(submit_atomic_once(ledger, expectation.clone())).await;
                let text = format!("{err:#}");
                assert!(text.starts_with(ATOMIC_VERIFICATION_REJECTED), "{text}");
                assert!(lines.is_empty(), "nothing may be signed: {lines:?}");
            }
        }
    }

    #[tokio::test]
    async fn an_unreachable_ledger_end_makes_the_scan_unknown() {
        let mut c = dapp_client(lazy_channel(&refused_url()), short_bounds());
        let scan = tokio::time::timeout(Duration::from_secs(5), c.find_transaction_in_updates("cmd", 7))
            .await
            .unwrap();
        let UpdateScan::Unknown(why) = scan else { panic!("expected Unknown, got {scan:?}") };
        assert!(why.starts_with("ledger end unavailable"), "{why}");
    }

    #[test]
    fn a_failure_after_an_uncertain_execute_is_marked_unknown() {
        let plain = mark_uncertain(anyhow!("Transaction failed: INACTIVE_CONTRACTS"), None);
        assert!(!is_ambiguous_execute_error(&plain));
        let marked = mark_uncertain(anyhow!("Transaction failed: INACTIVE_CONTRACTS"), Some("cmd-1"));
        assert!(is_ambiguous_execute_error(&marked));
        let text = marked.to_string();
        assert!(text.contains("earlier execute cmd-1 may still commit") && text.ends_with("INACTIVE_CONTRACTS"), "{text}");
        let already = anyhow!("{EXECUTE_OUTCOME_UNKNOWN}: ledger scan incomplete");
        assert_eq!(mark_uncertain(already, Some("cmd-1")).to_string(), format!("{EXECUTE_OUTCOME_UNKNOWN}: ledger scan incomplete"));
    }

    #[test]
    fn outcome_unknown_errors_count_as_ambiguous() {
        let err = anyhow!("{EXECUTE_OUTCOME_UNKNOWN}: ledger scan incomplete (x); not retried: y");
        assert!(is_ambiguous_execute_error(&err));
        assert!(is_ambiguous_execute_error(&anyhow!("{ATOMIC_EXECUTE_AMBIGUOUS}: z")));
        assert!(!is_ambiguous_execute_error(&anyhow!("Transaction failed: INACTIVE_CONTRACTS")));
    }

    #[test]
    fn a_dry_run_names_what_each_check_before_a_signature_answers() {
        use crate::control::intent::ContentRefusal;
        let allowed: std::result::Result<Option<String>, String> = Ok(None);
        assert_eq!(
            dry_run_check_lines(&DryRunContent::NotLinked, &allowed),
            ["Content check: not applied (agent not linked)".to_string(), "Packages: ALLOWED".to_string()]
        );
        let [passed, _] = dry_run_check_lines(&DryRunContent::Checked(Ok(())), &allowed);
        assert_eq!(passed, "Content check: PASSED");
        let unmodelled = DryRunContent::Checked(Err(ContentRefusal::Unmodelled(vec!["Foo.Bar:Baz".into()])));
        let [refused, _] = dry_run_check_lines(&unmodelled, &allowed);
        assert_eq!(refused, "Content check: REFUSED: templates outside the model: Foo.Bar:Baz");
        let [unchecked, _] = dry_run_check_lines(&DryRunContent::Unchecked("PARTY_FEE=x is not a party id".into()), &allowed);
        assert_eq!(unchecked, "Content check: UNCHECKED: PARTY_FEE=x is not a party id");
        let outside = Ok(Some("package_not_allowed: package ab is outside [vetted_packages] (name 1.0.0)".to_string()));
        let [_, refused] = dry_run_check_lines(&DryRunContent::NotLinked, &outside);
        assert_eq!(refused, "Packages: REFUSED: package_not_allowed: package ab is outside [vetted_packages] (name 1.0.0)");
        let clock = Err("package_not_allowed: the local clock is unreadable; nothing was signed".to_string());
        let [_, unchecked] = dry_run_check_lines(&DryRunContent::NotLinked, &clock);
        assert_eq!(unchecked, "Packages: UNCHECKED: package_not_allowed: the local clock is unreadable; nothing was signed");
    }

    #[test]
    fn the_prepared_line_carries_the_package_findings() {
        use tx_verifier::packages::{FindingKind, Location, PackageFinding, PackageReport, Rule};
        let line = "Transaction prepared: id=t1, command_id=c1, traffic=0";
        assert_eq!(
            prepared_line(line, None),
            format!("{line}, package_findings=unchecked")
        );
        let mut report = PackageReport {
            checked: true,
            findings: Vec::new(),
        };
        assert_eq!(
            prepared_line(line, Some(&report)),
            format!("{line}, package_findings=0")
        );
        let id = "ab".repeat(32);
        let anchored = PackageFinding {
            rule: Rule::DsoAnchor,
            at: Location::Node("4".into()),
            kind: FindingKind::Anchored,
            template: "Splice.Amulet:Amulet".into(),
            package_id: id.clone(),
            package_name: Some("splice-amulet".into()),
            known_as: None,
        };
        report.findings.push(anchored.clone());
        assert!(
            !report.needs_warning(),
            "an anchored package alone is information"
        );
        assert_eq!(
            prepared_line(line, Some(&report)),
            format!(
                "{line}, package_findings=1 [R2 node 4 anchored Splice.Amulet:Amulet {id} splice-amulet]"
            )
        );
        report.findings.push(PackageFinding {
            rule: Rule::Inputs,
            at: Location::Input,
            kind: FindingKind::InputUnknown,
            ..anchored
        });
        assert!(report.needs_warning());
        assert!(prepared_line(line, Some(&report)).ends_with(&format!(
            "; R3 input input-unknown Splice.Amulet:Amulet {id} splice-amulet]"
        )));
    }

    #[test]
    fn a_refusal_before_signing_is_never_ambiguous_whatever_its_text() {
        use crate::control::intent::{ContentRefusal, PackageRefusal, SignatureRefusal, UnmatchedHash};
        let text = format!("{ATOMIC_EXECUTE_AMBIGUOUS} {EXECUTE_OUTCOME_UNKNOWN}");
        let refusals = [
            anyhow::Error::new(PackageRefusal::Unreadable(text.clone())),
            anyhow::Error::new(PackageRefusal::HashUnmatched(UnmatchedHash::Uncomputed(text.clone()))),
            anyhow!(ContentRefusal::BadRequest(text.clone())),
            anyhow::Error::new(SignatureRefusal::Packages(text.clone())),
            anyhow::Error::new(SignatureRefusal::Content(ContentRefusal::Unreadable(text.clone())))
                .context("refused before signing"),
        ];
        for err in refusals {
            let shown = format!("{err:#}");
            assert!(shown.contains(ATOMIC_EXECUTE_AMBIGUOUS) && shown.contains(EXECUTE_OUTCOME_UNKNOWN), "{shown}");
            assert!(!is_ambiguous_execute_error(&err), "nothing was signed: {shown}");
            // After an earlier execute that may still commit, the outcome is unknown again
            assert!(is_ambiguous_execute_error(&mark_uncertain(err, Some("cmd-1"))), "{shown}");
        }
        let marked = anyhow!("Transaction failed: x").context(format!("{ATOMIC_EXECUTE_AMBIGUOUS}: transport"));
        assert!(is_ambiguous_execute_error(&marked));
        assert!(is_ambiguous_execute_error(&anyhow!("{EXECUTE_OUTCOME_UNKNOWN}: ledger scan incomplete")));
    }

    // ---- retry policy ----

    #[test]
    fn max_retries_parsing() {
        assert_eq!(parse_max_retries(None).unwrap(), DEFAULT_MAX_RETRIES);
        assert_eq!(parse_max_retries(Some("")).unwrap(), DEFAULT_MAX_RETRIES);
        assert_eq!(parse_max_retries(Some(" 3 ")).unwrap(), 3);
        assert_eq!(parse_max_retries(Some("4294967295")).unwrap(), u32::MAX);
        let zero = parse_max_retries(Some("0")).unwrap_err().to_string();
        assert!(zero.contains("MAX_RETRIES=0"), "{zero}");
        for bad in ["abc", "-1", "1.5", "4294967296"] {
            let err = parse_max_retries(Some(bad)).unwrap_err().to_string();
            assert!(err.contains("MAX_RETRIES"), "{bad}: {err}");
        }
    }

    // 2^attempt used to overflow and the delay grew without limit
    #[test]
    fn backoff_is_exponential_capped_and_never_panics() {
        for _ in 0..50 {
            assert!((1000..=1100).contains(&backoff_ms(0)));
            assert!((8000..=8800).contains(&backoff_ms(3)));
            for attempt in [5, 6, 31, 63, 64, 65, u32::MAX] {
                assert!((30_000..=33_000).contains(&backoff_ms(attempt)), "{attempt}");
            }
        }
    }

    #[test]
    fn the_budget_admits_a_retry_only_while_one_more_attempt_fits() {
        let now = tokio::time::Instant::now();
        let budget = SubmitBudget { total: Duration::from_secs(10), deadline: now + Duration::from_secs(10) };
        let s = Duration::from_secs;
        assert!(budget.fits_at(now, s(1), s(9)));
        assert!(!budget.fits_at(now, s(1), s(10)));
        assert!(!budget.fits_at(now + s(9), s(2), Duration::ZERO));
        assert!(!budget.fits_at(now + s(60), Duration::ZERO, Duration::ZERO), "past the deadline");
        assert!(!budget.fits_at(now, Duration::MAX, Duration::MAX), "huge waits must not panic");
        assert!(budget.fits_at(now, Duration::ZERO, Duration::ZERO));
    }

    #[test]
    fn the_retry_gate_checks_attempts_before_the_budget() {
        let fresh = SubmitBudget::new(Duration::from_secs(60));
        assert!(fresh.allows_retry(1, 5, Duration::from_secs(1), Duration::from_secs(1), "c"));
        assert!(!fresh.allows_retry(5, 5, Duration::ZERO, Duration::ZERO, "c"), "attempts exhausted");
        let spent = SubmitBudget::new(Duration::ZERO);
        assert!(!spent.allows_retry(1, 5, Duration::from_millis(1), Duration::ZERO, "c"), "budget spent");
    }

    // MAX_RETRIES=0 used to reach unreachable!() and panic
    #[tokio::test]
    async fn an_empty_retry_loop_is_an_error() {
        let expectation = OperationExpectation::IssueTickets { lp_party: "lp".into(), ticket_count: 1 };
        let mut v1 = dapp_client(lazy_channel(&refused_url()), short_bounds());
        let err = v1
            .submit_with_retries(PrepareTransactionRequest::default(), &expectation, false, false, false, 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("retry loop exhausted after 0 attempt(s)"), "{err}");
        let mut atomic = atomic_client(lazy_channel(&refused_url()), short_bounds());
        let err = atomic
            .submit_atomic_with_retries(PrepareAtomicTransactionRequest::default(), &expectation, false, false, false, 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("retry loop exhausted after 0 attempt(s)"), "{err}");
    }

    // ---- clocks and pauses ----

    // now + margin used to overflow for a far-future clock reading
    #[test]
    fn an_unreadable_clock_closes_the_quote_window() {
        assert!(quote_window_closed(Some(i64::MAX), i64::MAX));
        assert!(quote_window_closed(Some(0), i64::MAX));
        assert!(!quote_window_closed(None, i64::MAX));
        assert!(now_micros_fail_closed() > 1_577_836_800_000_000);
        assert_eq!(micros_or_max(None), i64::MAX, "a clock before 1970 counts as the far future");
        assert_eq!(micros_or_max(Some(Duration::MAX)), i64::MAX);
        assert_eq!(micros_or_max(Some(Duration::from_secs(2))), 2_000_000);
    }

    #[test]
    fn pause_arithmetic_saturates_and_rounds_up() {
        assert_eq!(resume_at_ms(1_000, 10), 11_000);
        assert_eq!(resume_at_ms(u64::MAX - 5, 10), u64::MAX);
        assert_eq!(resume_at_ms(5, u64::MAX), u64::MAX);
        assert_eq!(remaining_secs(11_000, 1_000), Some(10));
        assert_eq!(remaining_secs(11_000, 10_999), Some(1));
        assert_eq!(remaining_secs(11_001, 1_000), Some(11));
        assert_eq!(remaining_secs(11_000, 11_000), None);
        assert_eq!(remaining_secs(u64::MAX, 0), Some(u64::MAX.div_ceil(1000)));
    }

    // ---- channel and bounds ----

    #[tokio::test]
    async fn bounds_follow_the_request_timeout() {
        let b = CallBounds::for_request_secs(None);
        assert_eq!(b.call, Duration::from_secs(125));
        assert_eq!(b.stream_total, Duration::from_secs(150));
        assert_eq!(b.stream_idle, transport::STREAM_IDLE_TIMEOUT);
        let b = CallBounds::for_request_secs(Some(u64::MAX));
        assert_eq!(b.call, Duration::MAX, "saturates instead of panicking");
        let c = dapp_client(lazy_channel(&refused_url()), short_bounds())
            .with_request_timeout(Duration::from_secs(300));
        assert_eq!(c.bounds, CallBounds::for_request_timeout(Duration::from_secs(300)));
        let opts = channel_opts(None, Some(300));
        assert_eq!(opts.connect, Duration::from_secs(30));
        assert_eq!(opts.tls, transport::TLS_HANDSHAKE_TIMEOUT);
        assert_eq!(opts.request, Some(Duration::from_secs(300)));
        assert!(opts.keepalive);
    }

    // An outer wait at or below the client's own bound would cut calls that are still within it
    #[test]
    fn outer_waits_sit_above_the_client_bounds() {
        for (connect, request) in [(1, 1), (30, 120), (300, 3600)] {
            let b = CallBounds::for_request_secs(Some(request));
            assert!(connect_wait(connect, request) > channel_opts(Some(connect), Some(request)).connect_budget());
            assert!(call_wait(request) > b.call);
            assert!(stream_wait(request) > b.call.saturating_add(b.stream_total));
        }
        assert_eq!(stream_wait(u64::MAX), Duration::MAX, "saturates instead of panicking");
    }

    #[tokio::test]
    async fn within_turns_an_elapsed_budget_into_an_error() {
        let probe = within("probe", Duration::from_millis(20), std::future::pending::<Result<()>>());
        let err = tokio::time::timeout(Duration::from_secs(5), probe).await.expect("bounded").unwrap_err();
        assert_eq!(err.to_string(), "probe did not finish within 20ms");
        assert_eq!(within("probe", Duration::from_secs(1), async { Ok(7) }).await.unwrap(), 7);
    }

    // A peer that accepts TCP but never answers TLS used to hang channel creation
    #[tokio::test]
    async fn a_stalled_tls_handshake_fails_channel_creation() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let limit = transport::TLS_HANDSHAKE_TIMEOUT.saturating_add(Duration::from_secs(5));
        let result = tokio::time::timeout(limit, DAppProviderClient::create_channel(&url, Some(1), Some(1))).await;
        let err = result.expect("the handshake bound should end the connect").unwrap_err();
        assert!(format!("{err:#}").starts_with("Failed to connect to DAppProvider service"), "{err:#}");
        drop(listener);
    }

    // ---- blocking verification ----

    #[tokio::test(flavor = "current_thread")]
    async fn blocking_work_leaves_the_runtime_thread_free() {
        let ticks = Arc::new(AtomicU32::new(0));
        let counter = ticks.clone();
        let ticker = tokio::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                counter.fetch_add(1, AtomicOrdering::Relaxed);
            }
        });
        let out = run_blocking_bounded(Duration::from_secs(5), "work", || {
            std::thread::sleep(Duration::from_millis(400));
            Ok(7u8)
        })
        .await
        .unwrap();
        ticker.abort();
        assert_eq!(out, 7);
        assert!(ticks.load(AtomicOrdering::Relaxed) >= 5, "the runtime kept running during the work");
    }

    #[tokio::test]
    async fn slow_or_panicking_work_becomes_an_error() {
        let started = std::time::Instant::now();
        let slow = run_blocking_bounded(Duration::from_millis(100), "work", || {
            std::thread::sleep(Duration::from_secs(2));
            Ok(())
        })
        .await
        .unwrap_err()
        .to_string();
        assert!(slow.starts_with("work timed out after"), "{slow}");
        assert!(started.elapsed() < Duration::from_secs(1));
        let panicked = run_blocking_bounded(Duration::from_secs(5), "work", || -> Result<()> { panic!("boom") })
            .await
            .unwrap_err()
            .to_string();
        assert!(panicked.starts_with("work failed:"), "{panicked}");
    }

    #[tokio::test]
    async fn bounded_verification_matches_a_direct_call() {
        let expectation = OperationExpectation::IssueTickets { lp_party: "lp".into(), ticket_count: 1 };
        let direct = tx_verifier::verify_and_hash_with(&[], "", "", &expectation, VerifyMode::default(), false);
        let bounded = verify_bounded(Vec::new(), String::new(), String::new(), expectation, VerifyMode::default(), false).await;
        match (direct, bounded) {
            (Ok(d), Ok(b)) => {
                assert_eq!((d.accepted, d.computed_hash, d.summary), (b.accepted, b.computed_hash, b.summary));
            }
            (Err(d), Err(b)) => assert_eq!(d.to_string(), b.to_string()),
            (d, b) => panic!("results differ: {d:?} vs {b:?}"),
        }
    }

    #[tokio::test]
    async fn reading_facts_leaves_the_verification_unchanged() {
        let expectation = OperationExpectation::IssueTickets { lp_party: "lp".into(), ticket_count: 1 };
        let direct = tx_verifier::verify_and_hash_with(&[], "", "", &expectation, VerifyMode::default(), false);
        let (with_facts, facts) =
            verify_with_facts(Vec::new().into(), String::new(), String::new(), expectation, VerifyMode::default(), false, "party".into()).await;
        match (direct, with_facts) {
            (Ok(d), Ok(b)) => assert_eq!(
                (d.accepted, d.computed_hash, d.summary, d.hash_check),
                (b.accepted, b.computed_hash, b.summary, b.hash_check)
            ),
            (Err(d), Err(b)) => assert_eq!(d.to_string(), b.to_string()),
            (d, b) => panic!("results differ: {d:?} vs {b:?}"),
        }
        // An empty transaction has no facts; that is a survey finding only
        assert!(facts.is_err(), "{facts:?}");
    }

    /// A verification with `hash_check`, refused for its hash unless it matched.
    fn verification(computed_hash: [u8; 32], hash_check: HashCheck) -> tx_verifier::VerificationResult {
        let refusal = (hash_check != HashCheck::Match).then_some(tx_verifier::RefusalKind::Hash);
        tx_verifier::VerificationResult {
            accepted: refusal.is_none(),
            computed_hash,
            summary: String::new(),
            warnings: Vec::new(),
            rejection_reason: None,
            refusal,
            burn_holding_cids: Vec::new(),
            hash_check,
            coverage: tx_verifier::Coverage::Fields,
            would_refuse: Vec::new(),
            packages: Default::default(),
        }
    }

    #[test]
    fn only_a_matching_self_computed_hash_is_signed() {
        let computed = [7u8; 32];
        let matched = select_hash_to_sign(&verification(computed, HashCheck::Match)).unwrap();
        assert_eq!(matched.bytes(), &computed);
        let mismatch = HashCheck::Mismatch { server_hex: hex::encode([9u8; 32]), computed_hex: hex::encode(computed) };
        let uncomputed = HashCheck::Uncomputed { reason: "no transaction".into() };
        // Whatever else the verification holds, no hash but a matching non-zero one is signed
        for v in [
            verification([0u8; 32], mismatch.clone()),
            verification(computed, mismatch),
            verification([0u8; 32], uncomputed.clone()),
            verification(computed, uncomputed),
            verification([0u8; 32], HashCheck::Match),
            // A matching hash of a refused transaction is not signed either
            tx_verifier::VerificationResult { accepted: false, refusal: Some(tx_verifier::RefusalKind::Field), ..verification(computed, HashCheck::Match) },
        ] {
            let err = select_hash_to_sign(&v).unwrap_err();
            assert!(format!("{err:#}").contains(NO_HASH_TO_SIGN), "{v:?}: {err:#}");
        }
    }

    // ---- a linked agent on the fake ledger: the content check runs before any signature ----

    mod linked {
        use super::*;
        use agent_control::Network;
        use agent_logic::control_store::testing::{party_for, TestChain};
        use agent_logic::control_store::ControlStore;
        use agent_logic::signer::ControlGuard;
        use orderbook_proto::ledger::{
            PrepayTrafficParams, SplitCcParams, TransferCcParams, TransferCip56Params,
        };
        use prost::Message;
        use tx_verifier::decode::canton_proto::com::daml::ledger::api::v2 as v2;
        use v2::interactive::metadata::SubmitterInfo;
        use v2::interactive::transaction::v1::{node::NodeType, Create, Exercise, Node as V1Node};
        use v2::interactive::{daml_transaction, DamlTransaction, Metadata, PreparedTransaction};
        use v2::value::Sum;
        use v2::{Identifier, Record, RecordField, Value};

        const DSO: &str = "dso::1220dd";
        const EVE: &str = "eve::1220ee";

        fn ident(module: &str, entity: &str) -> Identifier {
            Identifier { package_id: "pkg".into(), module_name: module.into(), entity_name: entity.into() }
        }

        fn val(sum: Sum) -> Value {
            Value { sum: Some(sum) }
        }

        fn party(s: &str) -> Value {
            val(Sum::Party(s.into()))
        }

        fn numeric(s: &str) -> Value {
            val(Sum::Numeric(s.into()))
        }

        fn record(fields: Vec<(&str, Value)>) -> Value {
            val(Sum::Record(Record {
                record_id: None,
                fields: fields
                    .into_iter()
                    .map(|(label, value)| RecordField { label: label.into(), value: Some(value) })
                    .collect(),
            }))
        }

        fn exercise(template: (&str, &str), choice: &str, acting: &str, chosen: Value, children: &[&str]) -> Exercise {
            Exercise {
                lf_version: "2.1".into(),
                contract_id: "00".into(),
                package_name: "pkg".into(),
                template_id: Some(ident(template.0, template.1)),
                acting_parties: vec![acting.to_string()],
                choice_id: choice.into(),
                chosen_value: Some(chosen),
                consuming: false,
                children: children.iter().map(|c| c.to_string()).collect(),
                ..Default::default()
            }
        }

        fn create(template: (&str, &str), cid: &str, argument: Value, signatory: &str) -> Create {
            Create {
                lf_version: "2.1".into(),
                contract_id: cid.into(),
                package_name: "pkg".into(),
                template_id: Some(ident(template.0, template.1)),
                argument: Some(argument),
                signatories: vec![signatory.to_string()],
                ..Default::default()
            }
        }

        fn amulet(cid: &str, owner: &str, amount: &str) -> Create {
            let arg = record(vec![
                ("dso", party(DSO)),
                ("owner", party(owner)),
                ("amount", record(vec![("initialAmount", numeric(amount))])),
            ]);
            create(("Splice.Amulet", "Amulet"), cid, arg, DSO)
        }

        #[allow(clippy::large_enum_variant, reason = "a few nodes in a test")]
        enum N {
            Ex(Exercise),
            Cr(Create),
        }

        /// A prepared transaction of numbered nodes, each seeded so its hash computes.
        fn prepared(roots: &[&str], nodes: Vec<(&str, N)>, act_as: &[&str]) -> Vec<u8> {
            let mut seeds = Vec::new();
            let nodes = nodes
                .into_iter()
                .map(|(id, n)| {
                    seeds.push(daml_transaction::NodeSeed { node_id: id.parse().unwrap(), seed: vec![7u8; 32] });
                    let node_type = match n {
                        N::Ex(e) => NodeType::Exercise(e),
                        N::Cr(c) => NodeType::Create(c),
                    };
                    daml_transaction::Node {
                        node_id: id.into(),
                        versioned_node: Some(daml_transaction::node::VersionedNode::V1(V1Node {
                            node_type: Some(node_type),
                        })),
                    }
                })
                .collect();
            PreparedTransaction {
                transaction: Some(DamlTransaction {
                    version: "2.1".into(),
                    roots: roots.iter().map(|r| r.to_string()).collect(),
                    nodes,
                    node_seeds: seeds,
                }),
                metadata: Some(Metadata {
                    submitter_info: Some(SubmitterInfo {
                        act_as: act_as.iter().map(|p| p.to_string()).collect(),
                        command_id: "cmd-1".into(),
                    }),
                    synchronizer_id: crate::test_util::SYNCHRONIZER.into(),
                    ..Default::default()
                }),
            }
            .encode_to_vec()
        }

        /// A signed prepare carrying `prepared` and, unless `wrong_hash`, its own hash.
        fn signed_prepare_of(party: &str, prepared: &[u8], wrong_hash: bool) -> Vec<u8> {
            let computed = tx_verifier::hasher::try_compute_hash(prepared, "V2").expect("the fixture hashes");
            signed_prepare_hashed(party, prepared, if wrong_hash { [3u8; 32] } else { computed })
        }

        /// [`SigningLedger`] that counts the executes, which carry the signature.
        #[derive(Clone)]
        struct Counting {
            inner: SigningLedger,
            executes: Arc<AtomicU32>,
        }

        impl tonic::server::NamedService for Counting {
            const NAME: &'static str = "silvana.ledger.v1.DAppProviderService";
        }

        impl<B> tonic::codegen::Service<http::Request<B>> for Counting
        where
            B: tonic::codegen::Body + Send + 'static,
            B::Error: Into<tonic::codegen::StdError> + Send + 'static,
        {
            type Response = http::Response<tonic::body::Body>;
            type Error = Infallible;
            type Future = tonic::codegen::BoxFuture<Self::Response, Infallible>;

            fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, req: http::Request<B>) -> Self::Future {
                if req.uri().path().contains("Execute") {
                    self.executes.fetch_add(1, AtomicOrdering::SeqCst);
                }
                tonic::codegen::Service::call(&mut self.inner, req)
            }
        }

        /// The atomic service name over the same counting ledger.
        #[derive(Clone)]
        struct AtomicCounting(Counting);

        impl tonic::server::NamedService for AtomicCounting {
            const NAME: &'static str = "silvana.rfqv2.v1.AtomicDvpProviderService";
        }

        impl<B> tonic::codegen::Service<http::Request<B>> for AtomicCounting
        where
            B: tonic::codegen::Body + Send + 'static,
            B::Error: Into<tonic::codegen::StdError> + Send + 'static,
        {
            type Response = http::Response<tonic::body::Body>;
            type Error = Infallible;
            type Future = tonic::codegen::BoxFuture<Self::Response, Infallible>;

            fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, req: http::Request<B>) -> Self::Future {
                tonic::codegen::Service::call(&mut self.0, req)
            }
        }

        /// The key of `seed`, linked through a one-entry control log, and its party.
        async fn link(seed: [u8; 32]) -> (Secret<32>, String) {
            let party = party_for(seed, "agent-1").unwrap();
            let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
            let base = std::env::temp_dir().join(format!("linked-ledger-{}-{}", hex::encode(&public[..8]), std::process::id()));
            let store = ControlStore::open(&base, Network::Devnet, &party);
            if store.snapshot().ok().flatten().is_none() {
                let chain = TestChain::build(seed, &party, Network::Devnet, 1).unwrap();
                let lock = store.lock().await.unwrap();
                store.append(&lock, &chain.entries, &[]).unwrap();
            }
            if agent_logic::signer::installed(public).is_none() {
                let guard = Arc::new(ControlGuard::load(store, public, None).unwrap());
                let _ = agent_logic::signer::install(guard);
            }
            (Secret::seal(&mut { seed }).unwrap(), party.to_string())
        }

        struct Outcome {
            err: anyhow::Error,
            executes: u32,
        }

        async fn submit_linked(
            seed: [u8; 32],
            req: PrepareTransactionRequest,
            expectation: OperationExpectation,
            body: impl FnOnce(&str) -> Vec<u8>,
            wrong_hash: bool,
            force: bool,
        ) -> Outcome {
            let (key, party) = link(seed).await;
            let executes = Arc::new(AtomicU32::new(0));
            let ledger = Counting {
                inner: SigningLedger {
                    prepare: signed_prepare_of(&party, &body(&party), wrong_hash),
                    execute: Ok(signed_failure("Transaction failed: rejected", 4)),
                },
                executes: Arc::clone(&executes),
            };
            let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
            let mut c = DAppProviderClient::from_channel(lazy_channel(&url), &party, "agent", &key, 3600, None, &server_key())
                .unwrap()
                .with_bounds(short_bounds());
            assert!(c.signer.guard().is_linked() && c.signer.guard().strict());
            let submit = c.submit_with_retries(req, &expectation, false, false, force, 1);
            let err = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded").unwrap_err();
            server.abort();
            Outcome { err, executes: executes.load(AtomicOrdering::SeqCst) }
        }

        fn refused_before_signing(outcome: &Outcome, expected: &str) {
            let text = format!("{:#}", outcome.err);
            assert!(text.contains(expected), "{text}");
            assert_eq!(outcome.executes, 0, "nothing may be signed or executed: {text}");
            assert!(!is_ambiguous_execute_error(&outcome.err), "{text}");
        }

        fn split_request() -> PrepareTransactionRequest {
            PrepareTransactionRequest {
                params: Some(Params::SplitCc(SplitCcParams { output_amounts: vec!["1".into()], ..Default::default() })),
                ..Default::default()
            }
        }

        /// One root that creates holdings: `(cid, owner, amount)` each.
        fn root_creating(agent: &str, holdings: &[(&str, &str, &str)]) -> Vec<u8> {
            let ids: Vec<String> = (1..=holdings.len()).map(|i| i.to_string()).collect();
            let children: Vec<&str> = ids.iter().map(String::as_str).collect();
            let root = exercise(("Splice.AmuletRules", "AmuletRules"), "AmuletRules_Transfer", agent, record(vec![]), &children);
            let mut nodes = vec![("0", N::Ex(root))];
            for (id, (cid, owner, amount)) in children.iter().zip(holdings) {
                nodes.push((id, N::Cr(amulet(cid, owner, amount))));
            }
            prepared(&["0"], nodes, &[agent])
        }

        /// The checks a dry run shows for `body`, read as a matched hash.
        async fn dry_run_lines(guard: &ControlGuard, strict: bool, me: &str, expectation: &OperationExpectation, body: &[u8]) -> [String; 2] {
            let matched = tx_verifier::VerificationResult {
                accepted: true,
                computed_hash: [7u8; 32],
                summary: String::new(),
                warnings: Vec::new(),
                rejection_reason: None,
                refusal: None,
                burn_holding_cids: Vec::new(),
                hash_check: HashCheck::Match,
                coverage: tx_verifier::Coverage::Fields,
                would_refuse: Vec::new(),
                packages: Default::default(),
            };
            let facts = tx_verifier::facts::extract_facts(body, me).map_err(|e| e.to_string());
            let settings = crate::test_util::signing_settings();
            let request = crate::control::OwnRequest::Ledger(None);
            dry_run_signing_checks(guard, strict, &settings, me, expectation, request, &matched, &facts, body).await
        }

        #[tokio::test]
        async fn a_dry_run_shows_the_checks_a_linked_signature_would_pass_and_signs_nothing() {
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.dry_run");
            let (key, me) = link(seed).await;
            let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
            let guard = agent_logic::signer::installed(public).expect("linked");
            assert!(guard.strict());
            let split = OperationExpectation::SplitCc { party: me.clone(), output_amounts: vec!["1".into()], amulet_cids: vec![], dso_party: None };
            // A root outside the model is refused, as its signature would be.
            let unknown = prepared(&["0"], vec![("0", N::Ex(exercise(("Foo.Bar", "Baz"), "Baz_Run", &me, record(vec![]), &[])))], &[&me]);
            assert_eq!(
                dry_run_lines(&guard, true, &me, &split, &unknown).await,
                ["Content check: REFUSED: templates outside the model: Foo.Bar:Baz".to_string(), "Packages: ALLOWED".to_string()]
            );
            // The agent's own output passes; an unlinked agent has no content check.
            let own = root_creating(&me, &[("0a", &me, "1.0")]);
            let [passed, _] = dry_run_lines(&guard, true, &me, &split, &own).await;
            assert_eq!(passed, "Content check: PASSED");
            let [unlinked, _] = dry_run_lines(&ControlGuard::unlinked(public), false, &me, &split, &unknown).await;
            assert_eq!(unlinked, "Content check: not applied (agent not linked)");
            // With a remote signer the check applies, linked or not, as it does to a real signature.
            let [remote, _] = dry_run_lines(&ControlGuard::unlinked(public), true, &me, &split, &unknown).await;
            assert_eq!(remote, "Content check: REFUSED: templates outside the model: Foo.Bar:Baz");

            // The dry run itself still answers without signing or executing anything.
            let executes = Arc::new(AtomicU32::new(0));
            let ledger = Counting {
                inner: SigningLedger {
                    prepare: signed_prepare_of(&me, &unknown, false),
                    execute: Ok(signed_failure("Transaction failed: rejected", 4)),
                },
                executes: Arc::clone(&executes),
            };
            let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
            let mut c = DAppProviderClient::from_channel(lazy_channel(&url), &me, "agent", &key, 3600, None, &server_key())
                .unwrap()
                .with_bounds(short_bounds());
            let dry = c.submit_with_retries(split_request(), &split, false, true, false, 1);
            let dry = tokio::time::timeout(Duration::from_secs(30), dry).await.expect("bounded");
            server.abort();
            assert!(dry.is_ok_and(|r| !r.success), "a dry run executes nothing");
            assert_eq!(executes.load(AtomicOrdering::SeqCst), 0);
        }

        #[tokio::test]
        async fn drill_substituted_split_merge_and_traffic_content() {
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.substituted_content");
            let (_, me) = link(seed).await;
            let rejected = |reason: String| format!("{VERIFICATION_REJECTED}: {reason}");
            // A split whose content pays another party.
            let split = OperationExpectation::SplitCc { party: me.clone(), output_amounts: vec!["1".into()], amulet_cids: vec![], dso_party: None };
            let body = |me: &str| {
                fixture::rewritten(&fixture::cc_split(me, &["1"], "10", "9", "cmd-1"), |p| {
                    fixture::exercise_mut(p, "0").unwrap().children.push("11".into());
                    p.transaction.as_mut().unwrap().nodes.push(fixture::node("11", NodeType::Create(fixture::amulet("00e9", EVE, "5.0"))));
                })
            };
            let o = submit_linked(seed, split_request(), split, body, false, false).await;
            refused_before_signing(&o, &rejected(format!("the split creates an Amulet for {EVE}")));
            // A merge (a CIP-56 transfer to self) whose content pays another party.
            let token = "USDCx";
            let merge_req = PrepareTransactionRequest {
                params: Some(Params::TransferCip56(TransferCip56Params {
                    instrument_id: token.into(),
                    instrument_admin: fixture::registry(),
                    receiver_party: me.clone(),
                    amount: "5".into(),
                    ..Default::default()
                })),
                ..Default::default()
            };
            let merge = OperationExpectation::TransferCip56 {
                sender_party: me.clone(),
                receiver_party: me.clone(),
                instrument_id: token.into(),
                instrument_admin: fixture::registry(),
                amount: "5".into(),
                command_id: None,
                input_holding_cids: vec![],
            };
            let body = |me: &str| fixture::token_transfer(&shape(me, EVE, me, "5", "5", "cmd-1"), token);
            let o = submit_linked(seed, merge_req, merge, body, false, false).await;
            refused_before_signing(&o, &rejected(format!("the self-transfer's result names a holding of {EVE}, not the sender's")));
            // A traffic top-up whose content pays a party other than the pinned one.
            let traffic_req = PrepayTrafficParams { amount: "20".into(), command_id: "c".into(), ..Default::default() };
            let traffic_req = PrepareTransactionRequest { params: Some(Params::PrepayTraffic(traffic_req)), ..Default::default() };
            let pinned = fixture::party("traffic", 0x7f);
            let traffic = OperationExpectation::PrepayTraffic {
                sender_party: me.clone(),
                amount: "20".into(),
                command_id: "c".into(),
                receiver_party: Some(pinned.clone()),
                dso_party: None,
            };
            let body = |me: &str| fixture::cc_transfer(&shape(me, EVE, EVE, "20", "100", "c"));
            let o = submit_linked(seed, traffic_req, traffic, body, false, false).await;
            refused_before_signing(&o, &rejected(format!("the transfer receiver {EVE} is not {pinned}")));
        }

        /// A transfer of `amount` from `me`'s holding of `input`, declared to `declared` and paid to `paid`.
        fn shape(me: &str, paid: &str, declared: &str, amount: &str, input: &str, command_id: &str) -> fixture::Shape {
            let change = (rust_decimal::Decimal::from_str_exact(input).unwrap() - rust_decimal::Decimal::from_str_exact(amount).unwrap()).normalize();
            fixture::Shape {
                agent: me.into(),
                paid: paid.into(),
                declared: declared.into(),
                amount: amount.into(),
                input: input.into(),
                change: change.to_string(),
                extra: None,
                second_root: false,
                command_id: command_id.into(),
            }
        }

        fn transfer_request() -> PrepareTransactionRequest {
            PrepareTransactionRequest {
                params: Some(Params::TransferCc(TransferCcParams {
                    receiver_party: fixture::bob(),
                    amount: "10".into(),
                    command_id: "cmd-1".into(),
                    ..Default::default()
                })),
                ..Default::default()
            }
        }

        fn transfer_expectation(me: &str) -> OperationExpectation {
            OperationExpectation::TransferCc {
                sender_party: me.into(),
                receiver_party: fixture::bob(),
                amount: "10".into(),
                command_id: "cmd-1".into(),
                dso_party: None,
            }
        }

        /// The SDK's 10 CC transfer to bob, as [`transfer_bytes`], rewritten by `change`.
        fn transfer_with(me: &str, change: impl FnOnce(&mut PreparedTransaction)) -> Vec<u8> {
            fixture::rewritten(&transfer_bytes(me, "cmd-1"), change)
        }

        #[tokio::test]
        async fn drill_second_root_extra_act_as_and_unmodelled_templates() {
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.second_root");
            let (_, me) = link(seed).await;
            let rejected = |reason: &str| format!("{VERIFICATION_REJECTED}: {reason}");
            // A second root on a TransferCc.
            let body = |me: &str| {
                transfer_with(me, |p| {
                    let second = exercise(("Splice.AmuletRules", "AmuletRules"), "AmuletRules_Transfer", me, record(vec![]), &["12"]);
                    let tx = p.transaction.as_mut().unwrap();
                    tx.nodes.push(fixture::node("11", NodeType::Exercise(second)));
                    tx.nodes.push(fixture::node("12", NodeType::Create(amulet("1b", EVE, "3.25"))));
                    tx.roots.push("11".into());
                })
            };
            let o = submit_linked(seed, transfer_request(), transfer_expectation(&me), body, false, false).await;
            refused_before_signing(&o, &rejected("the transaction has 2 root node(s); TransferCc transactions have 1"));
            // act_as with an extra party.
            let body = |me: &str| {
                transfer_with(me, |p| p.metadata.as_mut().unwrap().submitter_info.as_mut().unwrap().act_as.push(EVE.into()))
            };
            let o = submit_linked(seed, transfer_request(), transfer_expectation(&me), body, false, false).await;
            refused_before_signing(&o, &rejected(&format!("act_as is [{me}, {EVE}], not only {me}")));
            // A template outside the model.
            let body = |me: &str| {
                transfer_with(me, |p| {
                    fixture::exercise_mut(p, "0").unwrap().children.push("11".into());
                    let foreign = create(("Foo.Bar", "Baz"), "1c", record(vec![]), me);
                    p.transaction.as_mut().unwrap().nodes.push(fixture::node("11", NodeType::Create(foreign)));
                })
            };
            let o = submit_linked(seed, transfer_request(), transfer_expectation(&me), body, false, false).await;
            refused_before_signing(&o, &rejected("node 11: unexpected Create of Foo.Bar.Baz in the transfer"));
            // A mismatched hash is refused for every operation once linked.
            let body = |me: &str| transfer_bytes(me, "cmd-1");
            let o = submit_linked(seed, transfer_request(), transfer_expectation(&me), body, true, false).await;
            refused_before_signing(&o, "Transaction verification REJECTED");
            // The clean transfer passes the check and reaches the execute.
            let body = |me: &str| transfer_bytes(me, "cmd-1");
            let o = submit_linked(seed, transfer_request(), transfer_expectation(&me), body, false, false).await;
            assert!(format!("{:#}", o.err).contains("Transaction failed: rejected"), "{:#}", o.err);
            assert_eq!(o.executes, 1);
        }

        #[tokio::test]
        async fn force_is_refused_on_both_paths_when_linked() {
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.force_refused");
            let (key, me) = link(seed).await;
            let body = |me: &str| transfer_bytes(me, "cmd-1");
            let o = submit_linked(seed, transfer_request(), transfer_expectation(&me), body, false, true).await;
            refused_before_signing(&o, FORCE_REFUSED_WHEN_LINKED);

            let executes = Arc::new(AtomicU32::new(0));
            let ledger = AtomicCounting(Counting {
                inner: SigningLedger {
                    prepare: signed_prepare_of(&me, &root_creating(&me, &[("2a", EVE, "1")]), false),
                    execute: Ok(signed_failure("Transaction failed: rejected", 3)),
                },
                executes: Arc::clone(&executes),
            });
            let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
            let mut c = AtomicProviderClient::with_channel(lazy_channel(&url), &me, "agent", &key, 3600, None, &server_key(), short_bounds())
                .unwrap();
            let req = PrepareAtomicTransactionRequest {
                params: Some(AtomicParams::IssueTickets(IssueTicketsParams { ticket_ids: vec!["t1".into()] })),
                ..Default::default()
            };
            let tickets = OperationExpectation::IssueTickets { lp_party: me.clone(), ticket_count: 1 };
            for force in [true, false] {
                let submit = c.submit_atomic_with_retries(req.clone(), &tickets, false, false, force, 1);
                let err = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded").unwrap_err();
                let text = format!("{err:#}");
                // Unforced, the ticket batch's field checks refuse the foreign transaction
                let expected = if force { FORCE_REFUSED_WHEN_LINKED } else { ATOMIC_VERIFICATION_REJECTED };
                assert!(text.contains(expected), "{text}");
            }
            server.abort();
            assert_eq!(executes.load(AtomicOrdering::SeqCst), 0, "nothing signed on the atomic path");
        }

        /// [`Counting`] that links `guard` from `store` as the prepare arrives: a link
        /// landing between the start of a transaction and its signature.
        #[derive(Clone)]
        struct LinkingOnPrepare {
            inner: Counting,
            guard: Arc<ControlGuard>,
            store: ControlStore,
        }

        impl tonic::server::NamedService for LinkingOnPrepare {
            const NAME: &'static str = "silvana.ledger.v1.DAppProviderService";
        }

        impl<B> tonic::codegen::Service<http::Request<B>> for LinkingOnPrepare
        where
            B: tonic::codegen::Body + Send + 'static,
            B::Error: Into<tonic::codegen::StdError> + Send + 'static,
        {
            type Response = http::Response<tonic::body::Body>;
            type Error = Infallible;
            type Future = tonic::codegen::BoxFuture<Self::Response, Infallible>;

            fn poll_ready(&mut self, _: &mut TaskContext<'_>) -> Poll<Result<(), Infallible>> {
                Poll::Ready(Ok(()))
            }

            fn call(&mut self, req: http::Request<B>) -> Self::Future {
                let mut inner = self.inner.clone();
                let (guard, store) = (Arc::clone(&self.guard), self.store.clone());
                let prepare = req.uri().path().contains("Prepare");
                Box::pin(async move {
                    if prepare {
                        guard.reload_from(&store, None).await.unwrap();
                    }
                    tonic::codegen::Service::call(&mut inner, req).await
                })
            }
        }

        #[tokio::test]
        async fn a_link_landing_mid_transaction_is_content_checked_before_the_signature() {
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.midway_content");
            let party = party_for(seed, "agent-1").unwrap();
            let base = std::env::temp_dir().join(format!("linked-midway-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let store = ControlStore::open(&base, Network::Devnet, &party);
            let chain = TestChain::build(seed, &party, Network::Devnet, 1).unwrap();
            {
                let lock = store.lock().await.unwrap();
                store.append(&lock, &chain.entries, &[]).unwrap();
            }
            let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
            let guard = Arc::new(ControlGuard::unlinked(public));
            agent_logic::signer::install(Arc::clone(&guard)).unwrap();
            let me = party.to_string();
            let executes = Arc::new(AtomicU32::new(0));
            // A top-up whose receiver the expectation does not pin: the verifier accepts it,
            // linked too, and only the content check knows the platform's traffic party
            let body = fixture::cc_transfer(&shape(&me, EVE, EVE, "20", "100", "c"));
            let ledger = LinkingOnPrepare {
                inner: Counting {
                    inner: SigningLedger {
                        prepare: signed_prepare_of(&me, &body, false),
                        execute: Ok(signed_failure("Transaction failed: rejected", 4)),
                    },
                    executes: Arc::clone(&executes),
                },
                guard: Arc::clone(&guard),
                store,
            };
            let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
            let key = Secret::seal(&mut { seed }).unwrap();
            let mut c = DAppProviderClient::from_channel(lazy_channel(&url), &me, "agent", &key, 3600, None, &server_key())
                .unwrap()
                .with_bounds(short_bounds());
            assert!(!c.signer.guard().strict(), "unlinked when the transaction starts");
            let traffic_req = PrepayTrafficParams { amount: "20".into(), command_id: "c".into(), ..Default::default() };
            let traffic_req = PrepareTransactionRequest { params: Some(Params::PrepayTraffic(traffic_req)), ..Default::default() };
            let traffic = OperationExpectation::PrepayTraffic {
                sender_party: me.clone(),
                amount: "20".into(),
                command_id: "c".into(),
                receiver_party: None,
                dso_party: None,
            };
            let submit = c.submit_with_retries(traffic_req, &traffic, false, false, false, 1);
            let err = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded").unwrap_err();
            server.abort();
            assert!(c.signer.guard().strict(), "linked by the time it would sign");
            let outcome = Outcome { err, executes: executes.load(AtomicOrdering::SeqCst) };
            refused_before_signing(&outcome, "content check refused before signing");
            let _ = std::fs::remove_dir_all(&base);
        }

        #[tokio::test]
        async fn a_link_landing_mid_transaction_verifies_it_again_as_linked() {
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.midway_reverify");
            let party = party_for(seed, "agent-1").unwrap();
            let base = std::env::temp_dir().join(format!("linked-reverify-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let store = ControlStore::open(&base, Network::Devnet, &party);
            let chain = TestChain::build(seed, &party, Network::Devnet, 1).unwrap();
            {
                let lock = store.lock().await.unwrap();
                store.append(&lock, &chain.entries, &[]).unwrap();
            }
            let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
            let guard = Arc::new(ControlGuard::unlinked(public));
            agent_logic::signer::install(Arc::clone(&guard)).unwrap();
            let me = party.to_string();
            let executes = Arc::new(AtomicU32::new(0));
            // Under another command id than the requested one: a field check that an unlinked
            // agent's default settings observe and a linked agent enforces
            let ledger = LinkingOnPrepare {
                inner: Counting {
                    inner: SigningLedger {
                        prepare: signed_prepare_of(&me, &transfer_bytes(&me, "cmd-2"), false),
                        execute: Ok(signed_failure("Transaction failed: rejected", 4)),
                    },
                    executes: Arc::clone(&executes),
                },
                guard: Arc::clone(&guard),
                store,
            };
            let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
            let key = Secret::seal(&mut { seed }).unwrap();
            let mut c = DAppProviderClient::from_channel(lazy_channel(&url), &me, "agent", &key, 3600, None, &server_key())
                .unwrap()
                .with_bounds(short_bounds())
                .with_signing(crate::test_util::signing_settings());
            assert!(!c.signer.guard().strict(), "unlinked when the transaction starts");
            let expectation = transfer_expectation(&me);
            let submit = c.submit_with_retries(transfer_request(), &expectation, false, false, false, 1);
            let err = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded").unwrap_err();
            server.abort();
            assert!(c.signer.guard().strict(), "linked by the time it would sign");
            let outcome = Outcome { err, executes: executes.load(AtomicOrdering::SeqCst) };
            // Verified again as linked, before the content check and any signature
            refused_before_signing(&outcome, &format!("{VERIFICATION_REJECTED}: command id cmd-2 is not the requested cmd-1"));
            let _ = std::fs::remove_dir_all(&base);
        }

        #[tokio::test]
        async fn a_new_control_head_mints_a_new_token() {
            use tonic::service::Interceptor;
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.new_control_head");
            let party = party_for(seed, "agent-1").unwrap();
            let base = std::env::temp_dir().join(format!("linked-token-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            let store = ControlStore::open(&base, Network::Devnet, &party);
            let mut chain = TestChain::build(seed, &party, Network::Devnet, 1).unwrap();
            {
                let lock = store.lock().await.unwrap();
                store.append(&lock, &chain.entries, &[]).unwrap();
            }
            let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
            let guard = Arc::new(ControlGuard::load(store.clone(), public, None).unwrap());
            agent_logic::signer::install(Arc::clone(&guard)).unwrap();
            let key = Secret::seal(&mut { seed }).unwrap();
            let mut interceptor = AuthInterceptor::for_party(party.as_str(), "agent", &key, 3600, None).unwrap();
            let claims = |i: &mut AuthInterceptor| -> serde_json::Value {
                let request = i.call(Request::new(())).unwrap();
                let bearer = request.metadata().get("authorization").unwrap().to_str().unwrap().to_string();
                let body = bearer.trim_start_matches("Bearer ").split('.').nth(1).unwrap().to_string();
                serde_json::from_slice(&base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(body).unwrap()).unwrap()
            };
            let first = claims(&mut interceptor);
            assert_eq!(first["ctl_seq"].as_u64(), Some(1));
            assert_eq!(claims(&mut interceptor), first, "unchanged head, same token");
            let add = chain.add_pending(0x95).unwrap();
            let signed = chain.push(&add).unwrap();
            {
                let lock = store.lock().await.unwrap();
                store.append(&lock, std::slice::from_ref(&signed), &[]).unwrap();
            }
            guard.reload().await.unwrap();
            let second = claims(&mut interceptor);
            assert_eq!(second["ctl_seq"].as_u64(), Some(2));
            assert_eq!(second["ctl_head"].as_str(), Some(signed.hash().to_string().as_str()));
            let _ = std::fs::remove_dir_all(&base);
        }

        // ---- directed transactions: the command's own id, and the binding before the signature ----

        use crate::control::commands::tests::{fixture, signed_command};

        /// A signed 10 CC transfer command for `party`, its request and its expectation.
        fn directed_transfer(party: &str) -> (agent_control::Command, PrepareTransactionRequest, OperationExpectation) {
            let party_id = agent_control::PartyId::parse(party).unwrap();
            let op = agent_control::CommandOp::TransferCc {
                receiver: agent_control::PartyId::parse(&fixture::bob()).unwrap(),
                amount: agent_control::Amount::parse("10").unwrap(),
                description: None,
                settlement_proposal_id: None,
            };
            let now = agent_control::UtcTime::from_unix_secs(clock::now_secs_i64()).unwrap();
            let head = HeadRef { seq: 1, hash: agent_control::Hash32([1; 32]) };
            let item = signed_command(&party_id, op, now, 600, head);
            let command = agent_control::Command::decode(&item.command).unwrap();
            let canton_id = command.canton_command_id();
            let req = PrepareTransactionRequest {
                operation: 0,
                params: Some(Params::TransferCc(TransferCcParams {
                    receiver_party: fixture::bob(),
                    amount: "10".into(),
                    command_id: canton_id.clone(),
                    ..Default::default()
                })),
                ..Default::default()
            };
            let expectation = OperationExpectation::TransferCc {
                sender_party: party.into(),
                receiver_party: fixture::bob(),
                amount: "10".into(),
                command_id: canton_id,
                dso_party: None,
            };
            (command, req, expectation)
        }

        /// A ticket batch of `party` that issues no ticket, of package `package_id`.
        fn tickets_bytes(party: &str, package_id: &str) -> Vec<u8> {
            crate::test_util::tickets_transaction_in(party, package_id)
        }

        fn transfer_bytes(party: &str, command_id: &str) -> Vec<u8> {
            fixture::cc_transfer(&fixture::Shape {
                agent: party.into(),
                paid: fixture::bob(),
                declared: fixture::bob(),
                amount: "10".into(),
                input: "100".into(),
                change: "90".into(),
                extra: None,
                second_root: false,
                command_id: command_id.into(),
            })
        }

        /// One directed submission on the counting ledger; `bind` answers for the signature.
        async fn submit_directed_once(seed: [u8; 32], bytes_for: impl FnOnce(&str, &str) -> Vec<u8>, refuse: bool) -> (Result<ExecuteTransactionResponse>, u32, Vec<String>) {
            let (key, party) = link(seed).await;
            let (command, req, expectation) = directed_transfer(&party);
            let body = bytes_for(&party, &command.canton_command_id());
            let executes = Arc::new(AtomicU32::new(0));
            let ledger = Counting {
                inner: SigningLedger {
                    prepare: signed_prepare_of(&party, &body, false),
                    execute: Ok(signed_failure("Transaction failed: rejected", 4)),
                },
                executes: Arc::clone(&executes),
            };
            let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
            let mut c = DAppProviderClient::from_channel(lazy_channel(&url), &party, "agent", &key, 3600, None, &server_key())
                .unwrap()
                .with_bounds(short_bounds());
            let mut seen = Vec::new();
            let mut bind = |pc: &PreSignContext<'_>| -> Result<()> {
                let facts = pc.facts.as_ref().map_err(|e| anyhow!("{e}"))?;
                seen.push(facts.command_id.clone());
                assert!(!pc.prepared_transaction.is_empty());
                if refuse {
                    bail!("the binding refused");
                }
                Ok(())
            };
            let submit = c.submit_directed(req, &expectation, &command, &mut bind);
            let result = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded");
            server.abort();
            (result, executes.load(AtomicOrdering::SeqCst), seen)
        }

        #[tokio::test]
        async fn a_directed_submission_signs_once_after_its_binding_saw_the_hashed_bytes() {
            let (result, executes, seen) = submit_directed_once(test_keys::seed32("cloud_agent.ledger_client.linked.directed_signs"), transfer_bytes, false).await;
            let text = format!("{:#}", result.unwrap_err());
            assert!(text.contains("Transaction failed: rejected"), "{text}");
            assert_eq!(executes, 1, "signed and executed once: {text}");
            assert_eq!(seen.len(), 1);
            assert!(seen.first().is_some_and(|id| id.starts_with("ctl-")), "{seen:?}");
            // A refusing binding stops it unsigned.
            let (result, executes, seen) = submit_directed_once(test_keys::seed32("cloud_agent.ledger_client.linked.directed_refused"), transfer_bytes, true).await;
            let text = format!("{:#}", result.unwrap_err());
            assert!(text.contains("the binding refused"), "{text}");
            assert_eq!((executes, seen.len()), (0, 1), "{text}");
        }

        #[tokio::test]
        async fn drill_a_directed_command_id_is_exact_and_never_on_an_undirected_transaction() {
            // Directed, but the ledger-service chose another command id: refused before the binding.
            let (result, executes, seen) = submit_directed_once(test_keys::seed32("cloud_agent.ledger_client.linked.directed_command_id"), |party, _| transfer_bytes(party, "send-transfer-1"), false).await;
            let text = format!("{:#}", result.unwrap_err());
            assert!(text.contains("command id send-transfer-1 is not the requested ctl-"), "{text}");
            assert_eq!((executes, seen.len()), (0, 0), "{text}");
            // Undirected, with a directed id the request itself names: the content check refuses it.
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.undirected_command_id");
            let (_, me) = link(seed).await;
            let directed_id = "ctl-01890a5d-ac96-774b-bcce-b302099a8057";
            let (_, mut req, mut expectation) = directed_transfer(&me);
            if let Some(Params::TransferCc(params)) = req.params.as_mut() {
                params.command_id = directed_id.into();
            }
            if let OperationExpectation::TransferCc { command_id, .. } = &mut expectation {
                *command_id = directed_id.into();
            }
            let o = submit_linked(seed, req, expectation, |party| transfer_bytes(party, directed_id), false, false).await;
            refused_before_signing(&o, "reserved_command_id");
        }

        // ---- packages: [vetted_packages] and the rule in force, before every signature ----

        const OFF_LIST: &str = "00000000000000000000000000000000000000000000000000000000000000aa";

        fn vetted(ids: &[&str]) -> crate::control::SigningSettings {
            let ids = ids.iter().map(|id| agent_control::PackageId::parse(id).unwrap()).collect();
            crate::control::SigningSettings {
                vetted_packages: agent_logic::config::VettedPackages::Selected(ids),
                ..crate::test_util::signing_settings()
            }
        }

        /// An undirected transfer of 10 CC to bob on the V1 path, under `settings`.
        async fn transfer_under(seed: [u8; 32], settings: crate::control::SigningSettings) -> Outcome {
            let prepare = |party: &str| signed_prepare_of(party, &transfer_bytes(party, "cmd-1"), false);
            transfer_prepared(seed, settings, prepare, false).await
        }

        /// [`transfer_under`] with the signed prepare `prepare` makes for the party, and `force`.
        async fn transfer_prepared(
            seed: [u8; 32],
            settings: crate::control::SigningSettings,
            prepare: impl FnOnce(&str) -> Vec<u8>,
            force: bool,
        ) -> Outcome {
            let party = party_for(seed, "agent-1").unwrap().to_string();
            let key = Secret::seal(&mut { seed }).unwrap();
            let executes = Arc::new(AtomicU32::new(0));
            let ledger = Counting {
                inner: SigningLedger {
                    prepare: prepare(&party),
                    execute: Ok(signed_failure("Transaction failed: rejected", 4)),
                },
                executes: Arc::clone(&executes),
            };
            let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
            let mut c = DAppProviderClient::from_channel(lazy_channel(&url), &party, "agent", &key, 3600, None, &server_key())
                .unwrap()
                .with_bounds(short_bounds())
                .with_signing(settings);
            let req = PrepareTransactionRequest {
                params: Some(Params::TransferCc(TransferCcParams {
                    receiver_party: fixture::bob(),
                    amount: "10".into(),
                    command_id: "cmd-1".into(),
                    ..Default::default()
                })),
                ..Default::default()
            };
            let expectation = OperationExpectation::TransferCc {
                sender_party: party.clone(),
                receiver_party: fixture::bob(),
                amount: "10".into(),
                command_id: "cmd-1".into(),
                dso_party: None,
            };
            let submit = c.submit_with_retries(req, &expectation, false, false, force, 1);
            let err = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded").unwrap_err();
            server.abort();
            Outcome { err, executes: executes.load(AtomicOrdering::SeqCst) }
        }

        /// Ticket issuance of an unlinked agent on the atomic path, under `settings`; the
        /// transaction is a ticket batch of [`fixture::PKG`] unless `body` gives one.
        async fn tickets_under(seed: [u8; 32], settings: crate::control::SigningSettings, body: Option<Vec<u8>>) -> Outcome {
            let prepare = |party: &str| {
                let body = body.unwrap_or_else(|| tickets_bytes(party, fixture::PKG));
                signed_prepare_of(party, &body, false)
            };
            tickets_prepared(seed, settings, prepare).await
        }

        /// [`tickets_under`] with the signed prepare `prepare` makes for the party.
        async fn tickets_prepared(
            seed: [u8; 32],
            settings: crate::control::SigningSettings,
            prepare: impl FnOnce(&str) -> Vec<u8>,
        ) -> Outcome {
            tickets_forced(seed, settings, prepare, false).await
        }

        /// [`tickets_prepared`] with `force`.
        async fn tickets_forced(
            seed: [u8; 32],
            settings: crate::control::SigningSettings,
            prepare: impl FnOnce(&str) -> Vec<u8>,
            force: bool,
        ) -> Outcome {
            let party = party_for(seed, "agent-1").unwrap().to_string();
            let key = Secret::seal(&mut { seed }).unwrap();
            let executes = Arc::new(AtomicU32::new(0));
            let ledger = AtomicCounting(Counting {
                inner: SigningLedger {
                    prepare: prepare(&party),
                    execute: Ok(signed_failure("Transaction failed: rejected", 3)),
                },
                executes: Arc::clone(&executes),
            });
            let (url, server) = serve(tonic::service::Routes::new(ledger)).await;
            let mut c = AtomicProviderClient::with_channel(lazy_channel(&url), &party, "agent", &key, 3600, None, &server_key(), short_bounds())
                .unwrap()
                .with_signing(settings);
            assert!(!c.signer.guard().strict());
            let req = PrepareAtomicTransactionRequest {
                params: Some(AtomicParams::IssueTickets(IssueTicketsParams { ticket_ids: vec!["t1".into()] })),
                ..Default::default()
            };
            let tickets = OperationExpectation::IssueTickets { lp_party: party.clone(), ticket_count: 1 };
            let submit = c.submit_atomic_with_retries(req, &tickets, false, false, force, 1);
            let err = tokio::time::timeout(Duration::from_secs(30), submit).await.expect("bounded").unwrap_err();
            server.abort();
            Outcome { err, executes: executes.load(AtomicOrdering::SeqCst) }
        }

        fn reached_the_execute(outcome: &Outcome) {
            let text = format!("{:#}", outcome.err);
            assert!(text.contains("Transaction failed: rejected"), "{text}");
            assert_eq!(outcome.executes, 1, "signed and executed once: {text}");
        }

        #[tokio::test]
        async fn a_package_outside_vetted_packages_is_refused_on_both_paths_before_signing() {
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.vetted_packages");
            let refused = format!("package_not_allowed: package {} is outside [vetted_packages]", fixture::PKG);
            for o in [
                transfer_under(seed, vetted(&[OFF_LIST])).await,
                tickets_under(seed, vetted(&[OFF_LIST]), None).await,
            ] {
                refused_before_signing(&o, &refused);
                // Typed, so a direct command's receipt answers it as its binding would
                let typed = o.err.downcast_ref::<crate::control::intent::PackageRefusal>();
                assert!(matches!(typed, Some(crate::control::intent::PackageRefusal::Local(_))), "{:#}", o.err);
            }
            // A selection that lists every package the transaction uses signs as before.
            reached_the_execute(&transfer_under(seed, vetted(&[OFF_LIST, fixture::PKG])).await);
            reached_the_execute(&tickets_under(seed, vetted(&[fixture::PKG]), None).await);
            // `all`, the default, checks nothing, not even package ids it could not read.
            let unreadable = || Some(crate::test_util::tickets_transaction(&party_for(seed, "agent-1").unwrap().to_string()));
            reached_the_execute(&transfer_under(seed, crate::test_util::signing_settings()).await);
            reached_the_execute(&tickets_under(seed, crate::test_util::signing_settings(), None).await);
            reached_the_execute(&tickets_under(seed, crate::test_util::signing_settings(), unreadable()).await);
            // A selection refuses a transaction whose package ids cannot be read.
            let o = tickets_under(seed, vetted(&[fixture::PKG]), unreadable()).await;
            refused_before_signing(&o, "package_not_allowed: the transaction's packages are unreadable");
        }

        #[tokio::test]
        async fn the_package_rule_in_force_judges_undirected_signatures_of_a_linked_agent() {
            use agent_control::policy::Allowlist;
            use agent_control::{DEFAULT_LINKED_RULES, PackageId, Rules};
            let selecting = |id: &str| Rules {
                packages: Allowlist { any: false, items: vec![PackageId::parse(id).unwrap()] },
                ..DEFAULT_LINKED_RULES
            };
            let cases = [
                (OFF_LIST, &[][..], Some("outside the packages rule of the policy in force")),
                (fixture::PKG, &[][..], None),
                (fixture::PKG, &[fixture::PKG][..], None),
                (fixture::PKG, &[OFF_LIST][..], Some("outside [vetted_packages]")),
                (OFF_LIST, &[fixture::PKG][..], Some("outside the packages rule of the policy in force")),
            ];
            for (case, (rule, local, refused)) in cases.into_iter().enumerate() {
                let seed = test_keys::seed32(format!("cloud_agent.ledger_client.linked.package_rule.{case}"));
                let party = party_for(seed, "agent-1").unwrap();
                let base = std::env::temp_dir().join(format!("linked-packages-{case}-{}", std::process::id()));
                let _ = std::fs::remove_dir_all(&base);
                let store = ControlStore::open(&base, Network::Devnet, &party);
                let (chain, document) = crate::control::commands::tests::accepting(seed, &party, selecting(rule));
                {
                    let lock = store.lock().await.unwrap();
                    store.append(&lock, &chain.entries, &[document]).unwrap();
                }
                let public = SigningKey::from_bytes(&seed).verifying_key().to_bytes();
                agent_logic::signer::install(Arc::new(ControlGuard::load(store, public, None).unwrap())).unwrap();
                let settings = if local.is_empty() { crate::test_util::signing_settings() } else { vetted(local) };
                let o = transfer_under(seed, settings).await;
                match refused {
                    Some(expected) => {
                        refused_before_signing(&o, &format!("package_not_allowed: package {} is {expected}", fixture::PKG));
                    }
                    None => reached_the_execute(&o),
                }
                let _ = std::fs::remove_dir_all(&base);
            }
        }

        /// `bytes` with its node seeds dropped, so no hash can be computed locally.
        fn unseeded(bytes: &[u8]) -> Vec<u8> {
            let mut tx = PreparedTransaction::decode(bytes).unwrap();
            tx.transaction.as_mut().unwrap().node_seeds.clear();
            tx.encode_to_vec()
        }

        #[tokio::test]
        async fn a_hash_the_agent_did_not_compute_and_match_is_refused_before_any_package_check() {
            use crate::control::intent::PackageRefusal;
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.hash_refusal");
            let mismatched = |party: &str| signed_prepare_of(party, &transfer_bytes(party, "cmd-1"), true);
            let uncomputed = |party: &str| signed_prepare_hashed(party, &unseeded(&transfer_bytes(party, "cmd-1")), [3u8; 32]);
            let tickets_mismatched = |party: &str| signed_prepare_of(party, &tickets_bytes(party, fixture::PKG), true);
            let tickets_uncomputed =
                |party: &str| signed_prepare_hashed(party, &unseeded(&tickets_bytes(party, fixture::PKG)), [3u8; 32]);
            assert!(tx_verifier::hasher::try_compute_hash(&unseeded(&transfer_bytes("p", "cmd-1")), "V2").is_err());
            // With a package selection or without one (`all`, the default), on both paths
            for selected in [true, false] {
                let settings = || if selected { vetted(&[fixture::PKG]) } else { crate::test_util::signing_settings() };
                for (o, rejected) in [
                    (transfer_prepared(seed, settings(), mismatched, false).await, VERIFICATION_REJECTED),
                    (tickets_prepared(seed, settings(), tickets_mismatched).await, ATOMIC_VERIFICATION_REJECTED),
                ] {
                    refused_before_signing(&o, &format!("{rejected}: Hash mismatch: server={}", hex::encode([3u8; 32])));
                    assert!(o.err.downcast_ref::<PackageRefusal>().is_none(), "{:#}", o.err);
                }
                for (o, rejected) in [
                    (transfer_prepared(seed, settings(), uncomputed, false).await, VERIFICATION_REJECTED),
                    (tickets_prepared(seed, settings(), tickets_uncomputed).await, ATOMIC_VERIFICATION_REJECTED),
                ] {
                    refused_before_signing(&o, &format!("{rejected}: The transaction hash could not be computed: "));
                    assert!(o.err.downcast_ref::<PackageRefusal>().is_none(), "{:#}", o.err);
                }
            }
        }

        #[tokio::test]
        async fn force_never_passes_a_hash_refusal() {
            use crate::control::SigningSettings;
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.force_hash_refusal");
            let mismatched = |party: &str| signed_prepare_of(party, &transfer_bytes(party, "cmd-1"), true);
            let uncomputed = |party: &str| signed_prepare_hashed(party, &unseeded(&transfer_bytes(party, "cmd-1")), [3u8; 32]);
            let enforce = |vetted_packages| SigningSettings {
                verify: tx_verifier::VerifySetting::Enforce,
                vetted_packages,
                ..crate::test_util::signing_settings()
            };
            let listed = || enforce(vetted(&[fixture::PKG]).vetted_packages);
            let all = || enforce(agent_logic::config::VettedPackages::All);
            for force in [false, true] {
                for settings in [listed(), all(), crate::test_util::signing_settings()] {
                    let o = transfer_prepared(seed, settings.clone(), mismatched, force).await;
                    refused_before_signing(&o, &format!("{VERIFICATION_REJECTED}: Hash mismatch"));
                    let o = transfer_prepared(seed, settings, uncomputed, force).await;
                    refused_before_signing(&o, &format!("{VERIFICATION_REJECTED}: The transaction hash could not be computed"));
                }
            }
        }

        #[tokio::test]
        async fn force_on_the_atomic_path_passes_only_a_field_refusal() {
            use crate::control::SigningSettings;
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.force_atomic_field");
            let enforce = || SigningSettings { verify: tx_verifier::VerifySetting::Enforce, ..crate::test_util::signing_settings() };
            // A batch that issues no ticket: the ticket-count check, a field check, refuses it, enforced here
            let empty = |party: &str| signed_prepare_of(party, &tickets_bytes(party, fixture::PKG), false);
            let o = tickets_forced(seed, enforce(), empty, false).await;
            refused_before_signing(&o, &format!("{ATOMIC_VERIFICATION_REJECTED}: IssueTickets"));
            reached_the_execute(&tickets_forced(seed, enforce(), empty, true).await);
            // A CC transfer is no ticket batch: its structure is refused, and never forced
            let transfer = |party: &str| signed_prepare_of(party, &transfer_bytes(party, "cmd-1"), false);
            for force in [false, true] {
                let o = tickets_forced(seed, enforce(), transfer, force).await;
                refused_before_signing(&o, &format!("{ATOMIC_VERIFICATION_REJECTED}: node 1 is a Fetch, which IssueTickets transactions do not contain"));
            }
            // A hash that does not match, or that cannot be computed, is never forced
            let mismatched = |party: &str| signed_prepare_of(party, &tickets_bytes(party, fixture::PKG), true);
            let uncomputed = |party: &str| signed_prepare_hashed(party, &unseeded(&tickets_bytes(party, fixture::PKG)), [3u8; 32]);
            for settings in [enforce(), crate::test_util::signing_settings()] {
                let o = tickets_forced(seed, settings.clone(), mismatched, true).await;
                refused_before_signing(&o, &format!("{ATOMIC_VERIFICATION_REJECTED}: Hash mismatch"));
                let o = tickets_forced(seed, settings, uncomputed, true).await;
                refused_before_signing(&o, &format!("{ATOMIC_VERIFICATION_REJECTED}: The transaction hash could not be computed"));
            }
        }

        #[tokio::test]
        async fn force_passes_only_a_field_refusal_and_signs_the_matching_hash() {
            use crate::control::SigningSettings;
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.force_field");
            let enforce = || SigningSettings { verify: tx_verifier::VerifySetting::Enforce, ..crate::test_util::signing_settings() };
            // A transaction under another command id than the requested one: a field check, enforced here
            let other_id = |party: &str| signed_prepare_of(party, &transfer_bytes(party, "cmd-2"), false);
            let o = transfer_prepared(seed, enforce(), other_id, false).await;
            refused_before_signing(&o, &format!("{VERIFICATION_REJECTED}: command id cmd-2 is not the requested cmd-1"));
            reached_the_execute(&transfer_prepared(seed, enforce(), other_id, true).await);
            // Observed by default, the same check refuses nothing, forced or not
            reached_the_execute(&transfer_prepared(seed, crate::test_util::signing_settings(), other_id, false).await);
            // A structural refusal is never forced: the transfer pays another receiver than requested
            let elsewhere =
                |party: &str| signed_prepare_of(party, &fixture::cc_transfer(&shape(party, EVE, EVE, "10", "100", "cmd-1")), false);
            for force in [false, true] {
                for settings in [enforce(), crate::test_util::signing_settings()] {
                    let o = transfer_prepared(seed, settings, elsewhere, force).await;
                    refused_before_signing(&o, VERIFICATION_REJECTED);
                }
            }
            // Nor is a field refusal whose hash does not match
            let both = |party: &str| signed_prepare_of(party, &transfer_bytes(party, "cmd-2"), true);
            let o = transfer_prepared(seed, enforce(), both, true).await;
            refused_before_signing(&o, &format!("{VERIFICATION_REJECTED}: Hash mismatch"));
        }

        /// `bytes` with every use of [`fixture::PKG`] replaced by `id`, of the same length.
        fn with_package(bytes: &[u8], id: &str) -> Vec<u8> {
            let (from, to) = (fixture::PKG.as_bytes(), id.as_bytes());
            assert_eq!(from.len(), to.len());
            let (mut out, mut rest) = (Vec::with_capacity(bytes.len()), bytes);
            while !rest.is_empty() {
                if rest.starts_with(from) {
                    out.extend_from_slice(to);
                    rest = &rest[from.len()..];
                } else {
                    out.push(rest[0]);
                    rest = &rest[1..];
                }
            }
            out
        }

        #[tokio::test]
        async fn a_refused_package_is_named_by_one_bounded_lookup_and_a_signature_looks_nothing_up() {
            use crate::control::test_support::{FakeRpc, TestAgent};
            use crate::control::SigningSettings;
            use crate::control_survey::{PackageCatalog, RpcCatalog};
            use orderbook_proto::orderbook::{ListNodePackagesResponse, NodePackage};
            let seed = test_keys::seed32("cloud_agent.ledger_client.linked.refusal_lookup");
            // Ids no other test names, so nothing is known of them yet
            let (on_v1, on_atomic, unmapped) = ("1b".repeat(32), "2c".repeat(32), "3d".repeat(32));
            let rpc = FakeRpc::start().await;
            let agent = TestAgent::temp(&rpc, "refusal-names");
            let catalog: Arc<dyn PackageCatalog> = Arc::new(RpcCatalog::for_config(&agent.config).unwrap());
            let with = |settings: SigningSettings| SigningSettings { catalog: Some(Arc::clone(&catalog)), ..settings };
            let v1 = |id: &str| {
                let id = id.to_string();
                move |party: &str| signed_prepare_of(party, &with_package(&transfer_bytes(party, "cmd-1"), &id), false)
            };
            let atomic = |id: &str| {
                let id = id.to_string();
                move |party: &str| signed_prepare_of(party, &tickets_bytes(party, &id), false)
            };
            let listing = |packages: &[(&str, &str)]| ListNodePackagesResponse {
                network: "devnet".into(),
                packages: packages
                    .iter()
                    .map(|(id, name)| NodePackage {
                        package_id: id.to_string(),
                        package_name: name.to_string(),
                        package_version: "0.1.17".into(),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            };
            let calls = || rpc.state().node_package_calls.len();
            let logs = crate::test_util::LogBuf::default();
            let _capture = logs.capture(tracing::Level::ERROR);
            let refusal = |id: &str| format!("package_not_allowed: package {id} is outside [vetted_packages]");
            let line = |id: &str, label: &str| format!("{}{label}; nothing was signed [cmd-1]", refusal(id));
            let (on_v1, on_atomic, unmapped) = (on_v1.as_str(), on_atomic.as_str(), unmapped.as_str());

            // The rpc fails: the refusal stands, logged with the id alone
            let o = transfer_prepared(seed, with(vetted(&[OFF_LIST])), v1(on_v1), false).await;
            refused_before_signing(&o, &refusal(on_v1));
            assert_eq!((calls(), logs.count(&line(on_v1, ""))), (1, 1));
            // Within the backoff the next refusal asks nothing
            let o = transfer_prepared(seed, with(vetted(&[OFF_LIST])), v1(on_v1), false).await;
            refused_before_signing(&o, &refusal(on_v1));
            assert_eq!((calls(), logs.count(&line(on_v1, ""))), (1, 2));
            // It answers: one lookup names the package, which is kept for the next refusal
            rpc.state().node_packages = Some(listing(&[(on_v1, "splice-amulet")]));
            crate::control_survey::SURVEY.end_refusal_backoff();
            for seen in 1..=2 {
                let o = transfer_prepared(seed, with(vetted(&[OFF_LIST])), v1(on_v1), false).await;
                refused_before_signing(&o, &refusal(on_v1));
                assert_eq!((calls(), logs.count(&line(on_v1, " (splice-amulet 0.1.17)"))), (2, seen));
            }
            rpc.state().node_packages = Some(listing(&[(on_v1, "splice-amulet"), (on_atomic, "splice-wallet")]));
            crate::control_survey::SURVEY.end_refusal_backoff();
            let o = tickets_prepared(seed, with(vetted(&[OFF_LIST])), atomic(on_atomic)).await;
            refused_before_signing(&o, &refusal(on_atomic));
            assert_eq!((calls(), logs.count(&line(on_atomic, " (splice-wallet 0.1.17)"))), (3, 1));

            // A signature makes no lookup, with a selection or without
            reached_the_execute(&transfer_prepared(seed, with(vetted(&[unmapped])), v1(unmapped), false).await);
            reached_the_execute(&tickets_prepared(seed, with(vetted(&[unmapped])), atomic(unmapped)).await);
            reached_the_execute(&transfer_prepared(seed, with(crate::test_util::signing_settings()), v1(unmapped), false).await);
            assert_eq!(calls(), 3);

            // Off a control network there is no catalog, so no lookup
            assert!(SigningSettings::from_config(&agent.config).catalog.is_some());
            let mut config = agent.config.clone();
            config.canton_chain = Some("testnet".into());
            config.agent_network = Some("testnet".into());
            let off_list = agent_control::PackageId::parse(OFF_LIST).unwrap();
            config.vetted_packages = agent_logic::config::VettedPackages::Selected([off_list].into());
            let settings = SigningSettings::from_config(&config);
            assert!(settings.catalog.is_none());
            // On TestNet the agent's synchronizer is TestNet's: the test transaction runs on another
            assert!(matches!(settings.synchronizer, tx_verifier::Synchronizer::NotConfigured(_)), "{:?}", settings.synchronizer);
            let settings = SigningSettings { synchronizer: crate::test_util::signing_settings().synchronizer, ..settings };
            let o = transfer_prepared(seed, settings, v1(unmapped), false).await;
            refused_before_signing(&o, &refusal(unmapped));
            assert_eq!((calls(), logs.count(&line(unmapped, ""))), (3, 1));
        }
    }
}

#[cfg(test)]
mod pay_fee_amount_tests {
    use super::debited_cc;
    use orderbook_proto::ledger::{Fee, PreparePayFeeResponse};
    use rust_decimal::Decimal;

    fn prep(amount: &str) -> PreparePayFeeResponse {
        PreparePayFeeResponse {
            fee: Some(Fee { amount_cc: amount.to_string(), ..Default::default() }),
            ..Default::default()
        }
    }

    #[test]
    fn the_debited_amount_is_read_exactly_or_not_at_all() {
        assert_eq!(debited_cc(&prep("13.4000000000")), Some(Decimal::new(134, 1)));
        assert_eq!(debited_cc(&prep("0")), Some(Decimal::ZERO));
        for unusable in ["1e3", "-1", "", "x"] {
            assert_eq!(debited_cc(&prep(unusable)), None, "{unusable:?}");
        }
        assert_eq!(debited_cc(&PreparePayFeeResponse::default()), None);
    }
}

#[cfg(test)]
mod rpc_status_tests {
    use super::*;

    async fn failed_call(status: tonic::Status) -> anyhow::Error {
        let signer = AgentSigner::anonymous().unwrap();
        let mut status = Some(status);
        let result: Result<()> = with_deadline_retry(Duration::from_secs(5), "ExecuteKeyRotation", &signer, || {
            let next = status.take().unwrap_or_else(|| tonic::Status::internal("called twice"));
            async move { Err(next) }
        })
        .await;
        result.unwrap_err()
    }

    // Callers act on the code, and the text stays what these errors always showed.
    #[tokio::test]
    async fn a_status_error_keeps_its_code_and_text() {
        let err = failed_call(tonic::Status::invalid_argument("x")).await;
        let status = err.downcast_ref::<RpcStatus>().unwrap();
        assert_eq!(status.code, tonic::Code::InvalidArgument);
        assert_eq!(
            err.to_string(),
            format!("ExecuteKeyRotation RPC failed ({}): x", tonic::Code::InvalidArgument)
        );
        let err = failed_call(tonic::Status::unauthenticated("unknown agent session (code 4185)")).await;
        assert_eq!(err.downcast_ref::<RpcStatus>().unwrap().code, tonic::Code::Unauthenticated);
    }
}

#[cfg(test)]
mod composite_execute_v2_tests {
    use super::*;
    use agent_logic::config::{decode_party_private_key, derive_party_public_key};
    use agent_logic::secret::{CompositeSealedKey, SealedPartyKey};
    use message_signing::{PartyKeySpec, PartyPublicKey};

    fn composite_key_and_party() -> (SealedPartyKey, String, PartyPublicKey, PartyPublicKey) {
        let (root_p384_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (root_mldsa_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (op_p384_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (op_mldsa_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();

        let root_p384_sealed = match decode_party_private_key(root_p384_priv.as_str()).unwrap() {
            SealedPartyKey::EcP384(s) => s,
            _ => panic!("expected P-384 root"),
        };
        let root_mldsa_sealed = decode_party_private_key(root_mldsa_priv.as_str()).unwrap();
        let op_p384_sealed = match decode_party_private_key(op_p384_priv.as_str()).unwrap() {
            SealedPartyKey::EcP384(s) => s,
            _ => panic!("expected P-384 op"),
        };
        let op_mldsa_sealed = decode_party_private_key(op_mldsa_priv.as_str()).unwrap();

        let PartyPublicKey::EcP384(root_p384_spki) =
            derive_party_public_key(&SealedPartyKey::EcP384(root_p384_sealed.clone())).unwrap()
        else {
            panic!("expected P-384 root spki");
        };
        let PartyPublicKey::MlDsa65(root_mldsa_spki) =
            derive_party_public_key(&root_mldsa_sealed).unwrap()
        else {
            panic!("expected ML-DSA-65 root spki");
        };
        let op_p384_pk =
            derive_party_public_key(&SealedPartyKey::EcP384(op_p384_sealed.clone())).unwrap();
        let op_mldsa_pk = derive_party_public_key(&op_mldsa_sealed).unwrap();

        let sealed = SealedPartyKey::from_composite(CompositeSealedKey {
            op_p384: op_p384_sealed,
            op_mldsa65: Box::new(op_mldsa_sealed),
            root_p384_spki,
            root_mldsa65_spki: root_mldsa_spki,
            root_p384: Some(root_p384_sealed),
            root_mldsa65: Some(Box::new(root_mldsa_sealed)),
        });
        let signer = agent_logic::signer::resolve(&sealed).unwrap();
        let party_id = format!("comp-exec::{}", signer.public_key().namespace());
        (sealed, party_id, op_p384_pk, op_mldsa_pk)
    }

    fn test_composite_clients(
        key: &SealedPartyKey,
        party_id: &str,
    ) -> (DAppProviderClient, AtomicProviderClient) {
        let channel = Channel::from_static("http://127.0.0.1:1").connect_lazy();
        let signer = agent_logic::signer::resolve(key).unwrap();
        let dapp = DAppProviderClient {
            client: DAppProviderServiceClient::with_interceptor(
                channel.clone(),
                AuthInterceptor { identity: None },
            ),
            #[cfg(feature = "usdcx")]
            usdcx_relay: relay_client(channel.clone(), AuthInterceptor { identity: None }),
            bounds: CallBounds::for_request_secs(None),
            party_id: party_id.to_string(),
            signer: signer.clone(),
            ledger_service_public_key: [0u8; 32],
            topup_trigger: None,
            signing: crate::control::signing_settings(),
        };
        let atomic = AtomicProviderClient {
            client: AtomicDvpProviderServiceClient::with_interceptor(
                channel,
                AuthInterceptor { identity: None },
            ),
            bounds: CallBounds::for_request_secs(None),
            party_id: party_id.to_string(),
            signer,
            ledger_service_public_key: [0u8; 32],
            signing: crate::control::signing_settings(),
        };
        (dapp, atomic)
    }

    #[tokio::test]
    async fn composite_build_signed_execute_and_atomic_requests_sign_v2_canonical() {
        let (key, party_id, op_p384_pk, op_mldsa_pk) = composite_key_and_party();
        let (dapp, atomic) = test_composite_clients(&key, &party_id);

        let auth = dapp
            .signer
            .authorize(&[Spend::FeeConsent { key: "tx-comp-v2", fees_json: "[]" }])
            .await
            .unwrap();
        let party_sigs = vec![
            CantonSignature {
                signed_by: op_p384_pk.canton_fingerprint(),
                signature: "cDM4NA==".to_string(),
                key_spec: orderbook_proto::ledger::PartyKeySpec::EcP384 as i32,
            },
            CantonSignature {
                signed_by: op_mldsa_pk.canton_fingerprint(),
                signature: "bWxkc2E=".to_string(),
                key_spec: orderbook_proto::ledger::PartyKeySpec::MlDsa65 as i32,
            },
        ];

        let exec_req = dapp
            .build_signed_execute_request(&auth, "tx-comp-v2", "", party_sigs.clone(), "[]", None)
            .unwrap();
        let req_sig = exec_req.request_signature.as_ref().unwrap();
        assert_eq!(
            req_sig.signing_scheme,
            message_signing::SIGNING_SCHEME_COMPOSITE_P384_MLDSA65
        );
        assert_eq!(exec_req.fees_authorizations.len(), 2);

        let pairs: Vec<(String, String)> = party_sigs
            .iter()
            .map(|s| (s.signed_by.clone(), s.signature.clone()))
            .collect();
        let canonical = message_signing::canonical_execute_request_v2("tx-comp-v2", &pairs);
        let raw_sig = base64::engine::general_purpose::STANDARD
            .decode(&req_sig.signature)
            .unwrap();
        message_signing::verify_composite_p384_mldsa65_canonical(
            &op_p384_pk,
            &op_mldsa_pk,
            &canonical,
            &raw_sig,
        )
        .unwrap();

        let atomic_auth = atomic
            .signer
            .authorize(&[Spend::FeeConsent { key: "tx-comp-v2", fees_json: "[]" }])
            .await
            .unwrap();
        let atomic_req = atomic
            .build_signed_atomic_execute_request(&atomic_auth, "tx-comp-v2", "", party_sigs, "[]", None)
            .unwrap();
        let atomic_sig = atomic_req.request_signature.as_ref().unwrap();
        assert_eq!(
            atomic_sig.signing_scheme,
            message_signing::SIGNING_SCHEME_COMPOSITE_P384_MLDSA65
        );
        assert_eq!(atomic_req.fees_authorizations.len(), 2);
    }

    #[tokio::test]
    async fn pre_send_fee_consent_mismatch_fails_fast_without_uncertain_marker() {
        let (key, party_id, op_p384_pk, op_mldsa_pk) = composite_key_and_party();
        let (dapp, atomic) = test_composite_clients(&key, &party_id);

        let party_sigs = vec![
            CantonSignature {
                signed_by: op_p384_pk.canton_fingerprint(),
                signature: "cDM4NA==".to_string(),
                key_spec: orderbook_proto::ledger::PartyKeySpec::EcP384 as i32,
            },
            CantonSignature {
                signed_by: op_mldsa_pk.canton_fingerprint(),
                signature: "bWxkc2E=".to_string(),
                key_spec: orderbook_proto::ledger::PartyKeySpec::MlDsa65 as i32,
            },
        ];

        // Use an authorization minted for a different key so pre-send fee-consent signing
        // refuses locally before any RPC is transmitted.
        let (other_key, other_party_id, _, _) = composite_key_and_party();
        let (other_dapp, _) = test_composite_clients(&other_key, &other_party_id);
        let wrong_auth = other_dapp
            .signer
            .authorize(&[Spend::FeeConsent { key: "tx-mismatch", fees_json: "[]" }])
            .await
            .unwrap();
        let err = dapp
            .build_signed_execute_request(&wrong_auth, "tx-mismatch", "", party_sigs.clone(), "[]", None)
            .unwrap_err();
        let msg = format!("{err:#}");
        assert!(!msg.contains(EXECUTE_OUTCOME_UNKNOWN), "{msg}");

        let atomic_err = atomic
            .build_signed_atomic_execute_request(
                &wrong_auth,
                "tx-mismatch",
                "",
                party_sigs,
                "[]",
                None,
            )
            .unwrap_err();
        let atomic_msg = format!("{atomic_err:#}");
        assert!(!atomic_msg.contains(ATOMIC_EXECUTE_AMBIGUOUS), "{atomic_msg}");
    }
}
