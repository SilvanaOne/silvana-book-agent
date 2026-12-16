//! The burn command: USDCx withdrawn to an Ethereum address through the bridge of the agent's
//! network. The bridge's own terms are checked first, then one directed burn is bound to the
//! command before its only signature and recorded in the burn log the `usdcx` commands share.
//! The withdrawal's request id comes from the network, the agent and the command, so a retry
//! never makes a second burn. A burn whose outcome is open stays executing, with no receipt,
//! until the ledger or the bridge settles it.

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

use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_control::{
    Amount, BurnResult, Command, CommandError, CommandFailure, CommandOp, EthAddress, EvalContext,
    Hash32, InstrumentId, InstrumentRef, PartyId, ProofEnvelope, Token, Uuid7, burn_intent_of,
    burn_terms_ok, evaluate, verify_command,
};
use agent_logic::config::BaseConfig;
use agent_logic::control_store::{
    CommandAttempt, CommandEnd, CommandRecord, CommandStatus, CommandUsage, CommandVerdict,
};
use anyhow::{Result, anyhow, bail};
use orderbook_proto::ledger::prepare_transaction_request::Params;
use orderbook_proto::ledger::{
    ControllerCommand, ExecuteTransactionResponse, PrepareTransactionRequest, TransactionOperation,
    UsdcxBurnParams,
};
use rust_decimal::Decimal;
use tracing::{error, info, warn};
use tx_verifier::OperationExpectation;

use super::{
    Executor, Handled, LEDGER_END_TIMEOUT, Pending, RECOVERY_GRACE_SECS, Ready, ReceiptResult,
    Submitted, alert_for, alert_unknown, answer, canton_coin_of, classify, first_unknown_alert,
    locked_state, name_of, reconcile as reconcile_command, record_of, redeliver, refuse,
    scan_timeout, settle, usage_entries, usage_totals,
};
use crate::control::intent::{self, DirectedSignature, OwnRequest, Prepared, SignatureRefusal};
use crate::ledger_client::{CommandSearch, PreSign, PreSignContext, is_presign_refusal};
use crate::usdcx::acs::WithdrawalSeen;
use crate::usdcx::burn::{self as usdcx_burn, Settled};
use crate::usdcx::state::{BURNS_FILE, BurnEntry, BurnLog, BurnStatus, LogLock, Signature};
use crate::usdcx::{self, Ctx, Home};

/// The ledger service's answer to every USDCx operation when it runs without the bridge.
const USDCX_DISABLED: &str = "USDCx is not enabled on this ledger service";
/// The ledger service's marker of a withdrawal that committed.
const BURN_COMMITTED: &str = "USDCX_BURN_COMMITTED";
/// The ledger service's marker of a withdrawal that may still commit.
const BURN_PENDING: &str = "USDCX_BURN_PENDING";
/// Bound on one read of the bridge: the agreement, the holdings, an attestation.
const READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Bound on Circle's fee quote.
const FEE_TIMEOUT: Duration = Duration::from_secs(30);
/// Bound on settling the agent's other withdrawals before a burn.
const OTHERS_TIMEOUT: Duration = Duration::from_secs(90);
/// Bound on settling a withdrawal from the bridge past its deadline.
const SETTLE_TIMEOUT: Duration = Duration::from_secs(120);
/// Bound on the one submission: the bridge client's prepare, binding, signature and execute.
const SUBMIT_TIMEOUT: Duration = Duration::from_secs(360);
/// Bound on connecting the bridge client.
const CONNECT_TIMEOUT: Duration = Duration::from_secs(60);
/// Seconds after its last signature when a burn not on the ledger can no longer commit: the
/// bridge's window and a minute.
const SIGNATURE_WINDOW_SECS: i64 = 16 * 60;

/// The bridge a desk serves.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bridge {
    /// The bridge's network; a burn runs only where it is the control network.
    pub network: &'static str,
    /// USDCx as the bridge pins it.
    pub usdcx: InstrumentRef,
    /// The party's state folder, which holds the burn log.
    pub dir: PathBuf,
}

/// What a burn reads and submits through.
#[allow(clippy::double_must_use)]
#[async_trait::async_trait]
pub trait BurnDesk: Send {
    /// The bridge of the agent's network, read without the network; why there is none.
    fn bridge(&mut self) -> std::result::Result<Bridge, String>;
    /// The minimum burn of the agent's verified agreement; `None` without one.
    async fn min_burn(&mut self) -> Result<Option<Decimal>>;
    /// The agent's unlocked USDCx.
    async fn unlocked(&mut self) -> Result<Decimal>;
    /// Circle's fee for a burn of `amount` to `to`, taken from the amount.
    async fn fee_quote(&mut self, to: &str, amount: Decimal) -> Result<Decimal>;
    /// The latest Ethereum block, when it can be read at once.
    async fn eth_block(&mut self) -> Option<u64>;
    async fn ledger_end(&mut self) -> Result<i64>;
    /// What the ledger says of a signed withdrawal.
    async fn settle(&mut self, entry: &BurnEntry) -> Result<Settled>;
    /// The active withdrawal attestation of `request_id`.
    async fn attestation(&mut self, request_id: &str) -> Result<Option<String>>;
    /// One attempt of a directed burn; `bind` runs right before its signature.
    async fn submit_directed(
        &mut self,
        req: PrepareTransactionRequest,
        expectation: &OperationExpectation,
        command: &Command,
        bind: PreSign<'_>,
    ) -> Result<ExecuteTransactionResponse>;
    /// Drops the client, so the next call mints a new ledger token.
    fn remint(&mut self);
}

/// `work` within `limit`.
async fn bounded<T>(
    limit: Duration,
    what: &str,
    work: impl Future<Output = Result<T>>,
) -> Result<T> {
    tokio::time::timeout(limit, work)
        .await
        .map_err(|_| anyhow!("{what} did not answer within {limit:?}"))?
}

/// The bridge of the agent's synchronizer, read and connected on first use.
pub struct LiveBurnDesk {
    config: BaseConfig,
    home: Option<std::result::Result<Home, String>>,
    ctx: Option<Ctx>,
}

impl LiveBurnDesk {
    pub fn new(config: BaseConfig) -> Self {
        Self {
            config,
            home: None,
            ctx: None,
        }
    }

    fn home(&mut self) -> std::result::Result<&Home, String> {
        let config = &self.config;
        self.home
            .get_or_insert_with(|| usdcx::agent_home(config).map_err(|e| format!("{e:#}")))
            .as_ref()
            .map_err(Clone::clone)
    }

    async fn ctx(&mut self) -> Result<&mut Ctx> {
        if self.ctx.is_none() {
            let home = self.home().map_err(|why| anyhow!(why))?.clone();
            let connect = Ctx::for_agent(&self.config, &home);
            let ctx = bounded(CONNECT_TIMEOUT, "the ledger-service", connect).await?;
            self.ctx = Some(ctx);
        }
        self.ctx
            .as_mut()
            .ok_or_else(|| anyhow!("the bridge client is not connected"))
    }
}

#[async_trait::async_trait]
impl BurnDesk for LiveBurnDesk {
    fn bridge(&mut self) -> std::result::Result<Bridge, String> {
        let home = self.home()?;
        let admin = PartyId::parse(home.net.admin)
            .map_err(|_| format!("the USDCx admin {} is not a party id", home.net.admin))?;
        let id = InstrumentId::parse(tx_verifier::usdcx::INSTRUMENT_ID)
            .map_err(|_| "the USDCx instrument id does not parse".to_string())?;
        Ok(Bridge {
            network: home.net.name,
            usdcx: InstrumentRef { admin, id },
            dir: home.dir.clone(),
        })
    }

    async fn min_burn(&mut self) -> Result<Option<Decimal>> {
        let ctx = self.ctx().await?;
        let (eth, party) = (ctx.eth, ctx.party.clone());
        let Some(agreement) = ctx.reader().agreement().await? else {
            return Ok(None);
        };
        if let Err(e) = agreement.verify(eth, &party) {
            warn!("agent control: the bridge agreement of {party} does not verify: {e:#}");
            return Ok(None);
        }
        Ok(Some(agreement.min_burn_value))
    }

    async fn unlocked(&mut self) -> Result<Decimal> {
        let holdings = self.ctx().await?.reader().holdings().await?;
        holdings
            .iter()
            .filter(|h| !h.locked)
            .try_fold(Decimal::ZERO, |sum, h| sum.checked_add(h.amount))
            .ok_or_else(|| anyhow!("the USDCx balance overflows"))
    }

    async fn fee_quote(&mut self, to: &str, amount: Decimal) -> Result<Decimal> {
        let ctx = self.ctx().await?;
        usdcx_burn::fee_quote(ctx, to, amount, false).await
    }

    async fn eth_block(&mut self) -> Option<u64> {
        let ctx = self.ctx().await.ok()?;
        usdcx_burn::latest_eth_block(ctx).await
    }

    async fn ledger_end(&mut self) -> Result<i64> {
        self.ctx().await?.client.get_ledger_end().await
    }

    async fn settle(&mut self, entry: &BurnEntry) -> Result<Settled> {
        usdcx_burn::settle(self.ctx().await?, entry).await
    }

    async fn attestation(&mut self, request_id: &str) -> Result<Option<String>> {
        let attestations = self.ctx().await?.reader().withdraw_attestations().await?;
        Ok(attestations
            .into_iter()
            .find(|w| w.request_id == request_id)
            .map(|w| w.cid))
    }

    async fn submit_directed(
        &mut self,
        req: PrepareTransactionRequest,
        expectation: &OperationExpectation,
        command: &Command,
        bind: PreSign<'_>,
    ) -> Result<ExecuteTransactionResponse> {
        self.ctx()
            .await?
            .client
            .submit_directed(req, expectation, command, bind)
            .await
    }

    fn remint(&mut self) {
        self.ctx = None;
    }
}

/// The desk of the executor's ledger.
fn desk_of<'e>(exec: &'e mut Executor<'_>) -> Option<&'e mut dyn BurnDesk> {
    exec.ledger.usdcx()
}

fn no_desk() -> anyhow::Error {
    anyhow!("this agent has no USDCx desk for burns")
}

/// The amount and destination of a burn command.
fn terms_of(command: &Command) -> Option<(Amount, EthAddress)> {
    match &command.op {
        CommandOp::UsdcxBurn {
            amount,
            destination,
        } => Some((*amount, *destination)),
        _ => None,
    }
}

/// A bounded read's value, or the answer to give now: nothing is signed, and it runs again.
fn read<T>(
    what: &str,
    limit: Duration,
    read: std::result::Result<Result<T>, tokio::time::error::Elapsed>,
) -> std::result::Result<T, Handled> {
    match read {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(e)) => Err(Handled::NotYet(format!("{what} could not be read: {e:#}"))),
        Err(_) => Err(Handled::NotYet(format!(
            "{what} was not read within {limit:?}"
        ))),
    }
}

/// Fails the command with a signed receipt before any signature, unless another run signed
/// or settled it meanwhile.
async fn fail_now(
    exec: &mut Executor<'_>,
    pending: &Pending,
    failure: CommandFailure,
    why: &str,
) -> Result<Handled> {
    info!(
        "agent control: burn {} fails before any signature: {} ({why})",
        pending.id,
        failure.code_name()
    );
    let (lock, state) = locked_state(exec.ctx).await?;
    answer(
        exec.answers(),
        lock,
        &state,
        pending,
        false,
        failure.code(),
        failure.code_name(),
    )
    .await
}

/// The one attempt of a verified burn: the bridge's terms, the rules in force, the burn log,
/// the agent's agreement, holdings and Circle's fee, then one directed submission bound to the
/// command and recorded in the burn log before its signature.
pub(super) async fn attempt(exec: &mut Executor<'_>, ready: Ready) -> Result<Handled> {
    let ctx = exec.ctx;
    let rpc = exec.rpc;
    let Ready {
        pending, command, ..
    } = ready;
    let id = pending.id.as_str().to_string();
    let (amount, destination) = terms_of(&command).ok_or_else(|| anyhow!("{id} is not a burn"))?;
    // 1. The bridge and the burn's own terms, before any lock.
    let Some(bridge) = desk_of(exec).map(|desk| desk.bridge()) else {
        return Ok(Handled::NotYet(no_desk().to_string()));
    };
    if !burn_terms_ok(&command.op) {
        let why = "more than 6 decimals, or the zero address";
        return fail_now(exec, &pending, CommandFailure::InvalidBurnTerms, why).await;
    }
    let bridge = match bridge {
        Ok(bridge) if bridge.network == ctx.network.as_str() => bridge,
        Ok(bridge) => {
            let why = format!(
                "the agent's bridge runs on {}, not on {}",
                bridge.network, ctx.network
            );
            return fail_now(exec, &pending, CommandFailure::BridgeUnavailable, &why).await;
        }
        Err(why) => {
            return fail_now(exec, &pending, CommandFailure::BridgeUnavailable, &why).await;
        }
    };
    // 2. The rules in force judge the burn before anything is read: the switches, the
    //    destination and the caps.
    let cc = canton_coin_of(&ctx.config)?;
    let envelope = ProofEnvelope::decode(&pending.proof)
        .map_err(|e| anyhow!("the proof does not decode ({})", e.code_name()))?;
    let platform = ctx.platform();
    let pinned = platform.pinned().map_err(|e| anyhow!(e))?;
    let intent =
        burn_intent_of(&command, &bridge.usdcx).ok_or_else(|| anyhow!("{id} is not a burn"))?;
    let uses = {
        let (lock, state) = locked_state(ctx).await?;
        let now = rpc.checked_now()?;
        let verified = match verify_command(&state, &pending.bytes, &envelope, now, Some(&cc)) {
            Ok(verified) => verified,
            Err(CommandError::IssuedInFuture) => {
                return Ok(Handled::NotYet(
                    "the command is issued later than this clock allows".into(),
                ));
            }
            Err(e) => {
                let (code, name) = (e.code(), e.code_name());
                return refuse(exec.answers(), lock, &state, &pending, code, name).await;
            }
        };
        let usage = match usage_totals(&ctx.store, now).await {
            Ok(usage) => usage,
            Err(e) => {
                return Ok(Handled::NotYet(format!(
                    "the spend counters could not be read: {e:#}"
                )));
            }
        };
        let eval = EvalContext {
            agent_party: &ctx.party,
            cc: &cc,
            platform: &pinned,
            now,
            usage: &usage,
        };
        let decision = evaluate(state.rules_at(now).rules(), &eval, &intent, Some(&verified));
        if !decision.allowed {
            let reason = decision.reason;
            let (code, name) = (reason.as_u16(), reason.code_name());
            return refuse(exec.answers(), lock, &state, &pending, code, name).await;
        }
        usage_entries(&decision.usage)
    };
    // 3. The burn log, held to the end: this command's own withdrawal is only ever continued,
    //    and no other withdrawal of the agent may still commit.
    let request_id = command.usdcx_request_id();
    let burns = match LogLock::acquire(&bridge.dir, BURNS_FILE).await {
        Ok(lock) => lock,
        Err(e) => return Ok(Handled::NotYet(format!("{e:#}"))),
    };
    let mut log = match BurnLog::load(&bridge.dir) {
        Ok(log) => log,
        Err(e) => {
            return Ok(Handled::NotYet(format!(
                "the burn log cannot be read: {e:#}"
            )));
        }
    };
    if let Some(entry) = log.get(&request_id).cloned() {
        drop(burns);
        return continued(exec, &pending, &command, &entry, uses).await;
    }
    let others: Vec<BurnEntry> = log.unsettled().cloned().collect();
    match settle_others(exec, &bridge.dir, &mut log, others).await {
        Ok(None) => {}
        Ok(Some(open)) => {
            drop(burns);
            return fail_now(exec, &pending, CommandFailure::WithdrawalOpen, &open).await;
        }
        Err(e) => return Ok(Handled::NotYet(format!("{e:#}"))),
    }
    // 4. The bridge's terms for this agent: its agreement, its unlocked USDCx, Circle's fee.
    let wanted = amount.as_decimal();
    let to = destination.to_string();
    let min = tokio::time::timeout(READ_TIMEOUT, desk_of(exec).ok_or_else(no_desk)?.min_burn());
    let min = match read("the bridge agreement", READ_TIMEOUT, min.await) {
        Ok(Some(min)) => min,
        Ok(None) => {
            drop(burns);
            let why = "the agent has no verified bridge agreement";
            return fail_now(exec, &pending, CommandFailure::BridgeUnavailable, why).await;
        }
        Err(handled) => return Ok(handled),
    };
    if wanted < min {
        drop(burns);
        let why = format!("{amount} USDCx is below the bridge minimum {min}");
        return fail_now(exec, &pending, CommandFailure::BelowBridgeMinimum, &why).await;
    }
    let unlocked =
        tokio::time::timeout(READ_TIMEOUT, desk_of(exec).ok_or_else(no_desk)?.unlocked());
    let unlocked = match read("the USDCx holdings", READ_TIMEOUT, unlocked.await) {
        Ok(unlocked) => unlocked,
        Err(handled) => return Ok(handled),
    };
    if unlocked < wanted {
        drop(burns);
        let why = format!("the agent holds {unlocked} unlocked USDCx");
        return fail_now(exec, &pending, CommandFailure::InsufficientHoldings, &why).await;
    }
    let quote = desk_of(exec).ok_or_else(no_desk)?.fee_quote(&to, wanted);
    let fee = match tokio::time::timeout(FEE_TIMEOUT, quote).await {
        Ok(Ok(fee)) => Some(fee),
        Ok(Err(e)) => {
            info!("agent control: burn {id}: Circle's fee quote is unavailable ({e:#})");
            None
        }
        Err(_) => {
            info!(
                "agent control: burn {id}: Circle's fee quote did not arrive within {FEE_TIMEOUT:?}"
            );
            None
        }
    };
    if let Some(fee) = fee.filter(|fee| *fee >= wanted) {
        drop(burns);
        let why = format!("Circle's fee of {fee} USDC is not below {amount}");
        return fail_now(exec, &pending, CommandFailure::FeeNotCovered, &why).await;
    }
    let expected = fee
        .and_then(|fee| wanted.checked_sub(fee))
        .filter(|left| *left > Decimal::ZERO)
        .map(|left| left.normalize().to_string());
    // 5. Where the payout is looked for and the scan starts; the attempt is begun under the
    //    control lock, which the submission holds.
    let eth_block = match desk_of(exec) {
        Some(desk) => desk.eth_block().await,
        None => None,
    };
    let end = tokio::time::timeout(
        LEDGER_END_TIMEOUT,
        desk_of(exec).ok_or_else(no_desk)?.ledger_end(),
    );
    let offset = match read("the ledger end", LEDGER_END_TIMEOUT, end.await) {
        Ok(offset) if offset > 0 => offset,
        Ok(_) => return Ok(Handled::NotYet("the ledger end is unknown".into())),
        Err(handled) => return Ok(handled),
    };
    let (lock, state) = locked_state(ctx).await?;
    match record_of(&ctx.store, &lock, &id)? {
        Some(record) if record.status.is_final() => {
            drop(lock);
            return Ok(redeliver(exec.answers(), &record).await);
        }
        Some(record) if record.status == CommandStatus::Executing => {
            drop(lock);
            drop(burns);
            return reconcile_command(exec, &id).await;
        }
        Some(_) => {}
        None => bail!("command {id} is not recorded"),
    }
    let now = rpc.checked_now()?;
    match verify_command(&state, &pending.bytes, &envelope, now, Some(&cc)) {
        Ok(_) => {}
        Err(CommandError::IssuedInFuture) => {
            return Ok(Handled::NotYet(
                "the command is issued later than this clock allows".into(),
            ));
        }
        Err(e) => {
            let (code, name) = (e.code(), e.code_name());
            return refuse(exec.answers(), lock, &state, &pending, code, name).await;
        }
    }
    let at = now.unix_secs();
    let started = CommandAttempt {
        canton_command_id: command.canton_command_id(),
        ledger_offset: offset,
        started_at: at,
        signing: false,
        usage: Vec::new(),
        verdict: None,
        swap: None,
    };
    ctx.store
        .update_commands(&lock, at, |book| book.begin(&id, started, at))?;
    let usage = match usage_totals(&ctx.store, now).await {
        Ok(usage) => usage,
        Err(e) => {
            ctx.store
                .update_commands(&lock, at, |book| book.release(&id, at))?;
            return Ok(Handled::NotYet(format!(
                "the spend counters could not be read: {e:#}"
            )));
        }
    };
    // 6. The one submission: bound to the command, recorded in the burn log, then signed.
    let amount_text = amount.to_string();
    let ctl = command.canton_command_id();
    let req = PrepareTransactionRequest {
        operation: TransactionOperation::UsdcxBurn as i32,
        params: Some(Params::UsdcxBurn(UsdcxBurnParams {
            amount: amount_text.clone(),
            destination_recipient: to.clone(),
            request_id: request_id.clone(),
            input_holding_cids: Vec::new(),
            max_input_holdings: None,
        })),
        request_signature: None,
        controller_command: Some(ControllerCommand {
            canonical: pending.bytes.clone(),
            controller_id: envelope.controller_id().to_string(),
            proof: pending.proof.clone(),
        }),
    };
    let expectation = OperationExpectation::UsdcxBurn {
        party: ctx.config.party_id.clone(),
        network: bridge.network.to_string(),
        amount: amount_text.clone(),
        destination_recipient: to.clone(),
        request_id: request_id.clone(),
        command_id: ctl.clone(),
    };
    let mut refusal: Option<SignatureRefusal> = None;
    let mut signed = false;
    let result = {
        let (state, lock, envelope, dir) = (&state, &lock, &envelope, bridge.dir.as_path());
        let (party, agent, id) = (&ctx.party, ctx.config.party_id.as_str(), id.as_str());
        let params = req.params.clone();
        let (request_id, expectation, ctl) = (request_id.as_str(), &expectation, ctl.as_str());
        let mut bind = |pc: &PreSignContext<'_>| -> Result<()> {
            let now = rpc.checked_now()?;
            let eval = EvalContext {
                agent_party: party,
                cc: &cc,
                platform: &pinned,
                now,
                usage: &usage,
            };
            let directed = DirectedSignature {
                state,
                now,
                command: &pending.bytes,
                envelope,
                ctx: &eval,
            };
            let prepared = Prepared {
                expectation,
                request: OwnRequest::Ledger(params.as_ref()),
                verification: pc.verification,
                facts: pc.facts,
                prepared_transaction: pc.prepared_transaction,
            };
            let checked = intent::check_directed_usdcx_burn(
                agent,
                &platform,
                &prepared,
                &directed,
                &bridge.usdcx,
            );
            let authorization = match checked {
                Ok(authorization) => authorization,
                Err(refused) => {
                    let text = refused.to_string();
                    refusal = Some(refused);
                    bail!("{text}")
                }
            };
            // A signature the burn log has not recorded is never made. It records the command
            // id the binding found in the transaction, not the one the server reported.
            let mut next = BurnLog::load(dir)?;
            next.record_signature(&Signature {
                request_id,
                amount: &amount_text,
                destination: &to,
                holdings: &pc.verification.burn_holding_cids,
                command_id: ctl,
                ledger_offset: offset,
                at: agent_logic::clock::now_utc(),
                eth_block,
                expected_usdc: expected.as_deref(),
                control_command_id: Some(id),
            })?;
            next.save(dir)?;
            let uses = usage_entries(&authorization.decision.usage);
            let at = now.unix_secs();
            ctx.store
                .update_commands(lock, at, |book| book.mark_signing(id, uses, at))?;
            signed = true;
            Ok(())
        };
        let desk = desk_of(exec).ok_or_else(no_desk)?;
        tokio::time::timeout(
            SUBMIT_TIMEOUT,
            desk.submit_directed(req, expectation, &command, &mut bind),
        )
        .await
    };
    // 7. What the submission came to.
    let returned = match &result {
        Ok(Ok(response)) => response.contract_id.clone().filter(|c| !c.is_empty()),
        _ => None,
    };
    let refusal_text = refusal.as_ref().map(ToString::to_string);
    let submitted = classify_burn(result, signed, refusal, &request_id);
    if let BurnSubmitted::Common(submitted) = &submitted {
        alert_for(ctx, &id, submitted, refusal_text.as_deref());
    }
    let at = rpc.checked_now().map_or(at, |now| now.unix_secs());
    match submitted {
        BurnSubmitted::Common(Submitted::Executed(update_id)) => {
            drop(lock);
            info!("agent control: burn {id} executed: update {update_id} (request {request_id})");
            // The attestation is looked up without the control lock, then kept in the burn log.
            let attestation = match returned {
                Some(cid) => Some(cid),
                None => look_up_attestation(exec, &request_id).await,
            };
            let seen = WithdrawalSeen {
                burn_update: Some(update_id.clone()),
                attestation_cid: attestation.clone(),
                ..Default::default()
            };
            record_committed(&bridge.dir, &request_id, seen);
            drop(burns);
            let result = burn_result(
                &command,
                request_id,
                attestation.as_deref(),
                expected.as_deref(),
            )?;
            settle_executed(exec, &pending.id, pending.hash, update_id, result).await
        }
        BurnSubmitted::Common(Submitted::Answered {
            refused,
            code,
            name,
            from_ledger,
        }) => {
            warn!(
                "agent control: burn {id} {} before its signature: {name} (code {code})",
                if refused { "refused" } else { "failed" }
            );
            let end = if refused {
                CommandEnd::Refused { code }
            } else {
                CommandEnd::Failed { code }
            };
            let (uuid, hash) = (&pending.id, pending.hash);
            let delivered = settle(
                exec.answers(),
                lock,
                &state,
                uuid,
                hash,
                end,
                from_ledger,
                None,
            )
            .await?;
            Ok(if refused {
                Handled::Refused {
                    code,
                    name,
                    delivered,
                }
            } else {
                Handled::Failed {
                    code,
                    name,
                    delivered,
                }
            })
        }
        BurnSubmitted::Common(Submitted::Again(why)) => {
            ctx.store
                .update_commands(&lock, at, |book| book.release(&id, at))?;
            Ok(Handled::NotYet(why))
        }
        BurnSubmitted::Failed(failure, why) => {
            warn!(
                "agent control: burn {id} failed before its signature: {} ({why})",
                failure.code_name()
            );
            let (code, name) = (failure.code(), failure.code_name());
            answer(exec.answers(), lock, &state, &pending, false, code, name).await
        }
        BurnSubmitted::Ours(why) => {
            warn!(
                "agent control: burn {id}: the bridge holds its withdrawal {request_id} already ({why}); it is reconciled, never signed"
            );
            ctx.store
                .update_commands(&lock, at, |book| book.mark_signing(&id, uses, at))?;
            drop(lock);
            drop(burns);
            reconcile_command(exec, &id).await
        }
        BurnSubmitted::Common(Submitted::Open { verdict, why }) => {
            warn!(
                "agent control: burn {id} was signed and its outcome is not known yet ({why}); it is reconciled, never signed again"
            );
            if let Some(verdict) = verdict {
                ctx.store
                    .update_commands(&lock, at, |book| book.set_verdict(&id, verdict, at))?;
            }
            drop(lock);
            drop(burns);
            reconcile_command(exec, &id).await
        }
    }
}

/// This command's withdrawal is in the burn log already. Another withdrawal's request, or one
/// that did not commit, fails the command; one that may have burned is recorded as signing and
/// only ever reconciled.
async fn continued(
    exec: &mut Executor<'_>,
    pending: &Pending,
    command: &Command,
    entry: &BurnEntry,
    uses: Vec<CommandUsage>,
) -> Result<Handled> {
    let id = pending.id.as_str();
    let failure = CommandFailure::SubmitFailed;
    if entry.control_command_id.as_deref() != Some(id) {
        let why = format!(
            "its request {} is another withdrawal's in the burn log",
            entry.request_id
        );
        return fail_now(exec, pending, failure, &why).await;
    }
    if entry.status == BurnStatus::Failed {
        let why = "its withdrawal is in the burn log as not burned";
        return fail_now(exec, pending, failure, why).await;
    }
    let ctx = exec.ctx;
    let (lock, _state) = locked_state(ctx).await?;
    match record_of(&ctx.store, &lock, id)? {
        Some(record) if record.status.is_final() => {
            drop(lock);
            return Ok(redeliver(exec.answers(), &record).await);
        }
        Some(record) if record.status == CommandStatus::Executing => {
            drop(lock);
            return reconcile_command(exec, id).await;
        }
        Some(_) => {}
        None => bail!("command {id} is not recorded"),
    }
    warn!(
        "agent control: burn {id}: its withdrawal {} is in the burn log ({}); it is reconciled, never signed",
        entry.request_id,
        entry.status.describe()
    );
    let at = exec.rpc.checked_now()?.unix_secs();
    let started = CommandAttempt {
        canton_command_id: command.canton_command_id(),
        ledger_offset: entry.ledger_offset,
        started_at: at,
        signing: false,
        usage: Vec::new(),
        verdict: None,
        swap: None,
    };
    ctx.store.update_commands(&lock, at, |book| {
        book.begin(id, started, at)?;
        book.mark_signing(id, uses, at)
    })?;
    drop(lock);
    reconcile_command(exec, id).await
}

/// Settles the agent's other withdrawals that may still commit, within [`OTHERS_TIMEOUT`];
/// the first one still open is named. The caller holds the burn log's lock.
async fn settle_others(
    exec: &mut Executor<'_>,
    dir: &Path,
    log: &mut BurnLog,
    others: Vec<BurnEntry>,
) -> Result<Option<String>> {
    let deadline = tokio::time::Instant::now().checked_add(OTHERS_TIMEOUT);
    for other in others {
        let left = deadline.map_or(Duration::ZERO, |d| {
            d.saturating_duration_since(tokio::time::Instant::now())
        });
        let desk = desk_of(exec).ok_or_else(no_desk)?;
        let settled = tokio::time::timeout(left, desk.settle(&other))
            .await
            .map_err(|_| {
                anyhow!("the agent's other withdrawals were not settled within {OTHERS_TIMEOUT:?}")
            })?
            .map_err(|e| {
                anyhow!(
                    "withdrawal {} could not be settled: {e:#}",
                    other.request_id
                )
            })?;
        usdcx_burn::apply(log, &other.request_id, &settled);
        log.save(dir)?;
        if let Settled::Unsettled(why) = settled {
            return Ok(Some(format!(
                "withdrawal {}{} may still commit ({why})",
                other.request_id,
                usdcx_burn::directed_note(&other)
            )));
        }
    }
    Ok(None)
}

/// How a burn's one submission ended.
#[derive(Clone, Debug, PartialEq, Eq)]
enum BurnSubmitted {
    /// As every directed submission ends.
    Common(Submitted),
    /// Nothing was signed, and the bridge already holds this command's withdrawal.
    Ours(String),
    /// Nothing was signed, and the bridge cannot take the burn now: a failed receipt.
    Failed(CommandFailure, String),
}

/// True when a marker in `text` names the withdrawal `request_id`.
fn names_own(text: &str, request_id: &str) -> bool {
    [BURN_COMMITTED, BURN_PENDING].iter().any(|marker| {
        usdcx_burn::marker_fields(text, marker)
            .and_then(|fields| usdcx_burn::field(&fields, "request_id"))
            .is_some_and(|named| named == request_id)
    })
}

/// [`classify`] with the bridge's markers. Before the signature a marker of this command's own
/// withdrawal means it may have burned; another's open withdrawal fails it with 1412, and a
/// ledger service without the bridge with 1415. After the signature a marker only sets the
/// verdict given if the burn is never found.
fn classify_burn(
    result: std::result::Result<Result<ExecuteTransactionResponse>, tokio::time::error::Elapsed>,
    signed: bool,
    refusal: Option<SignatureRefusal>,
    request_id: &str,
) -> BurnSubmitted {
    let marked = match &result {
        Ok(Err(e)) if refusal.is_none() && !is_presign_refusal(e) => Some(format!("{e:#}")),
        _ => None,
    };
    if let Some(text) = marked
        .as_deref()
        .filter(|t| !signed && names_own(t, request_id))
    {
        return BurnSubmitted::Ours(text.to_string());
    }
    let failure_of = |text: &str| {
        if text.contains(BURN_PENDING) && !names_own(text, request_id) {
            Some(CommandFailure::WithdrawalOpen)
        } else if text.contains(USDCX_DISABLED) {
            Some(CommandFailure::BridgeUnavailable)
        } else {
            None
        }
    };
    match classify(result, signed, refusal) {
        Submitted::Again(why) => match failure_of(&why) {
            Some(failure) => BurnSubmitted::Failed(failure, why),
            None => BurnSubmitted::Common(Submitted::Again(why)),
        },
        Submitted::Open { verdict: None, why } => {
            let verdict = marked
                .as_deref()
                .and_then(failure_of)
                .map(|failure| CommandVerdict {
                    status: CommandStatus::Failed,
                    code: failure.code(),
                    from_ledger: false,
                });
            BurnSubmitted::Common(Submitted::Open { verdict, why })
        }
        other => BurnSubmitted::Common(other),
    }
}

/// Records a committed burn in the burn log; the caller holds its lock. A failure is only
/// logged: the follower and `usdcx track` settle the entry from the ledger.
fn record_committed(dir: &Path, request_id: &str, seen: WithdrawalSeen) {
    let saved = BurnLog::load(dir).and_then(|mut log| {
        usdcx_burn::apply(&mut log, request_id, &Settled::Committed(seen));
        log.save(dir)
    });
    if let Err(e) = saved {
        warn!(
            "agent control: withdrawal {request_id} burned but the burn log was not updated: {e:#}"
        );
    }
}

/// The active withdrawal attestation of `request_id`; none when it cannot be read.
async fn look_up_attestation(exec: &mut Executor<'_>, request_id: &str) -> Option<String> {
    let desk = desk_of(exec)?;
    match tokio::time::timeout(READ_TIMEOUT, desk.attestation(request_id)).await {
        Ok(Ok(found)) => found,
        Ok(Err(e)) => {
            info!(
                "agent control: the attestation of withdrawal {request_id} could not be read: {e:#}"
            );
            None
        }
        Err(_) => {
            info!(
                "agent control: the attestation of withdrawal {request_id} was not read within {READ_TIMEOUT:?}"
            );
            None
        }
    }
}

/// The receipt result of an executed burn: the command's own terms, the derived request id,
/// and what the bridge and the fee quote said when they are known.
fn burn_result(
    command: &Command,
    request_id: String,
    attestation: Option<&str>,
    expected: Option<&str>,
) -> Result<BurnResult> {
    let (burned, destination) =
        terms_of(command).ok_or_else(|| anyhow!("command {} is not a burn", command.command_id))?;
    let expected_received = expected
        .and_then(|x| Decimal::from_str_exact(x.trim()).ok())
        .and_then(|x| Amount::from_decimal(x).ok())
        .filter(|x| !x.is_zero());
    Ok(BurnResult {
        request_id,
        attestation_cid: attestation.and_then(|cid| Token::parse(cid).ok()),
        burned,
        destination,
        expected_received,
    })
}

/// Settles an executed burn with its v3 receipt, under the control lock taken now.
async fn settle_executed(
    exec: &mut Executor<'_>,
    id: &Uuid7,
    hash: Hash32,
    update_id: String,
    result: BurnResult,
) -> Result<Handled> {
    let ctx = exec.ctx;
    let (lock, state) = locked_state(ctx).await?;
    match record_of(&ctx.store, &lock, id.as_str())? {
        Some(record) if record.status == CommandStatus::Executing && record.may_be_signed() => {}
        Some(record) => {
            drop(lock);
            return Ok(Handled::Settled {
                status: record.status,
                delivered: record.receipt_posted,
            });
        }
        None => bail!("command {id} is not recorded"),
    }
    let end = CommandEnd::Executed {
        update_id: update_id.clone(),
    };
    let result = Some(ReceiptResult::Burn(result));
    let delivered = settle(exec.answers(), lock, &state, id, hash, end, false, result).await?;
    Ok(Handled::Executed {
        update_id,
        delivered,
    })
}

/// Fails or refuses a signed burn that never committed, under the control lock taken now.
async fn settle_unburned(
    exec: &mut Executor<'_>,
    id: &Uuid7,
    hash: Hash32,
    verdict: Option<&CommandVerdict>,
) -> Result<Handled> {
    let ctx = exec.ctx;
    let (lock, state) = locked_state(ctx).await?;
    match record_of(&ctx.store, &lock, id.as_str())? {
        Some(record) if record.status == CommandStatus::Executing => {}
        Some(record) => {
            drop(lock);
            return Ok(Handled::Settled {
                status: record.status,
                delivered: record.receipt_posted,
            });
        }
        None => bail!("command {id} is not recorded"),
    }
    let (refused, code, from_ledger) = match verdict {
        Some(v) => (v.status == CommandStatus::Refused, v.code, v.from_ledger),
        None => (false, CommandFailure::SubmitFailed.code(), false),
    };
    let end = if refused {
        CommandEnd::Refused { code }
    } else {
        CommandEnd::Failed { code }
    };
    let delivered = settle(
        exec.answers(),
        lock,
        &state,
        id,
        hash,
        end,
        from_ledger,
        None,
    )
    .await?;
    let name = name_of(code, from_ledger);
    Ok(if refused {
        Handled::Refused {
            code,
            name,
            delivered,
        }
    } else {
        Handled::Failed {
            code,
            name,
            delivered,
        }
    })
}

/// When a signed burn absent from the ledger is settled from the bridge: the later of the
/// command's expiry with the recovery grace and its last signature with the bridge's window.
fn deadline_of(record: &CommandRecord, attempt: &CommandAttempt, entry: Option<&BurnEntry>) -> i64 {
    let signed = entry.map_or(attempt.started_at, |e| e.last_signed_at.unix_timestamp());
    record
        .expires_at
        .saturating_add(RECOVERY_GRACE_SECS)
        .max(signed.saturating_add(SIGNATURE_WINDOW_SECS))
}

/// The burn log's view of a signed burn it lacks, from the command's attempt.
fn entry_of(request_id: &str, command: &Command, attempt: &CommandAttempt) -> BurnEntry {
    let at = time::OffsetDateTime::from_unix_timestamp(attempt.started_at)
        .unwrap_or(time::OffsetDateTime::UNIX_EPOCH);
    let (amount, destination) = terms_of(command)
        .map_or((String::new(), String::new()), |(a, d)| {
            (a.to_string(), d.to_string())
        });
    BurnEntry {
        request_id: request_id.to_string(),
        amount,
        destination,
        shared_holdings: Vec::new(),
        command_ids: vec![attempt.canton_command_id.clone()],
        ledger_offset: attempt.ledger_offset,
        first_signed_at: at,
        last_signed_at: at,
        status: BurnStatus::Signed,
        update_id: None,
        attestation_cid: None,
        detail: None,
        revoked_cid: None,
        eth_block: None,
        expected_usdc: None,
        payout: None,
        payout_missing: None,
        control_command_id: Some(command.command_id.to_string()),
    }
}

/// One critical alert per run for a burn the bridge shows committed while the ledger shows no
/// transaction of its command.
fn alert_committed_unfound(exec: &Executor<'_>, id: &str, request_id: &str, ctl: &str) {
    if !first_unknown_alert(&format!("{id}:committed")) {
        return;
    }
    let text = format!(
        "the bridge shows withdrawal {request_id} committed, but no transaction {ctl} is on the ledger; it stays executing and is never signed again"
    );
    error!("agent control: CRITICAL: command {id}: {text}");
    agent_logic::error_reporter::ErrorEventBuilder::new("CONTROL_COMMAND_CRITICAL", text)
        .severity("critical")
        .module("control.commands")
        .party(exec.ctx.party.as_str())
        .command_id(ctl)
        .send();
}

/// Settles a signed burn: its transaction found by the command's Canton id executes it; past
/// its deadline the bridge settles the withdrawal by its request id, and fails it only from the
/// burn log's entry. Nothing is signed again.
pub(super) async fn reconcile(
    exec: &mut Executor<'_>,
    record: &CommandRecord,
    attempt: &CommandAttempt,
    hash: Hash32,
    command: &Command,
) -> Result<Handled> {
    let ctx = exec.ctx;
    let id = record.command_id.as_str();
    let uuid = Uuid7::parse(id).map_err(|_| anyhow!("command id {id:?} is not a uuid7"))?;
    let request_id = command.usdcx_request_id();
    let ctl = attempt.canton_command_id.as_str();
    let bridge = desk_of(exec).map(|desk| desk.bridge());
    let dir = match &bridge {
        Some(Ok(bridge)) => Some(bridge.dir.clone()),
        _ => None,
    };
    // Saves are atomic, so the log reads whole without its lock.
    let entry = dir
        .as_deref()
        .and_then(|dir| BurnLog::load(dir).ok())
        .and_then(|log| log.get(&request_id).cloned());
    let bound = scan_timeout(&ctx.config);
    let search = tokio::time::timeout(bound, exec.ledger.find_command(ctl, attempt.ledger_offset))
        .await
        .unwrap_or_else(|_| {
            CommandSearch::Unknown(format!("the ledger scan did not finish within {bound:?}"))
        });
    let now = exec.rpc.checked_now()?.unix_secs();
    let deadline = deadline_of(record, attempt, entry.as_ref());
    match search {
        CommandSearch::Found(update_id) => {
            let found = Found {
                request_id: &request_id,
                update_id,
                attestation: None,
            };
            return executed(
                exec,
                &uuid,
                hash,
                command,
                found,
                dir.as_deref(),
                entry.as_ref(),
            )
            .await;
        }
        CommandSearch::Partial { scanned_to, why } => {
            // The next scan starts past what this one covered.
            let advanced = async {
                let lock = ctx.store.lock().await?;
                ctx.store
                    .update_commands(&lock, now, |book| book.advance_scan(id, scanned_to, now))
            }
            .await;
            if let Err(e) = advanced {
                warn!("agent control: burn {id}: the scan progress was not kept: {e:#}");
            }
            return Ok(Handled::Unsettled(format!(
                "{why}; {ctl} is not up to offset {scanned_to}, and the next scan resumes there"
            )));
        }
        CommandSearch::Unknown(why) => {
            if now > deadline {
                alert_unknown(ctx, id, attempt, &why);
            }
            return Ok(Handled::Unsettled(why));
        }
        CommandSearch::NotFound if now <= deadline => {
            return Ok(Handled::Unsettled(format!(
                "{ctl} is not on the ledger yet; it is settled once found, or from the bridge after {}",
                agent_control::UtcTime::from_unix_secs(deadline)
                    .map_or_else(|| "its deadline".to_string(), |at| at.to_string())
            )));
        }
        CommandSearch::NotFound => {}
    }
    // Past the deadline no signature of it can commit: the bridge settles it by request id.
    // Without the burn log's entry, the offset and time it is settled from are guesses: a burn
    // found is taken, but not seeing one never fails the command.
    let logged = entry.is_some();
    let entry = entry.unwrap_or_else(|| entry_of(&request_id, command, attempt));
    let settled = match desk_of(exec) {
        Some(desk) => tokio::time::timeout(SETTLE_TIMEOUT, desk.settle(&entry))
            .await
            .unwrap_or_else(|_| {
                Err(anyhow!(
                    "the bridge did not answer within {SETTLE_TIMEOUT:?}"
                ))
            }),
        None => Err(no_desk()),
    };
    match settled {
        Ok(Settled::NotCommitted(why)) if !logged => {
            let why = format!(
                "the burn log has no entry for withdrawal {request_id}, so the bridge not seeing it ({why}) does not fail it"
            );
            alert_unknown(ctx, id, attempt, &why);
            Ok(Handled::Unsettled(why))
        }
        Ok(Settled::NotCommitted(why)) => {
            info!("agent control: burn {id} did not commit ({why}); nothing was burned");
            if let Some(dir) = dir.as_deref() {
                match LogLock::acquire(dir, BURNS_FILE).await {
                    Ok(_held) => {
                        let saved = BurnLog::load(dir).and_then(|mut log| {
                            usdcx_burn::apply(&mut log, &request_id, &Settled::NotCommitted(why));
                            log.save(dir)
                        });
                        if let Err(e) = saved {
                            warn!("agent control: burn {id}: the burn log was not updated: {e:#}");
                        }
                    }
                    Err(e) => {
                        warn!("agent control: burn {id}: the burn log was not updated: {e:#}")
                    }
                }
            }
            settle_unburned(exec, &uuid, hash, attempt.verdict.as_ref()).await
        }
        Ok(Settled::Committed(seen)) => match seen.burn_update.clone() {
            Some(update_id) => {
                let found = Found {
                    request_id: &request_id,
                    update_id,
                    attestation: seen.attestation_cid.clone(),
                };
                executed(
                    exec,
                    &uuid,
                    hash,
                    command,
                    found,
                    dir.as_deref(),
                    Some(&entry),
                )
                .await
            }
            None => {
                alert_committed_unfound(exec, id, &request_id, ctl);
                Ok(Handled::Unsettled(format!(
                    "withdrawal {request_id} committed, but its transaction is not found"
                )))
            }
        },
        Ok(Settled::Unsettled(why)) => {
            alert_unknown(ctx, id, attempt, &why);
            Ok(Handled::Unsettled(why))
        }
        Err(e) => {
            let why = format!("the bridge could not settle withdrawal {request_id}: {e:#}");
            alert_unknown(ctx, id, attempt, &why);
            Ok(Handled::Unsettled(why))
        }
    }
}

/// A burn's transaction on the ledger.
struct Found<'a> {
    request_id: &'a str,
    update_id: String,
    attestation: Option<String>,
}

/// Records an executed burn in the burn log, then settles it with its v3 receipt.
async fn executed(
    exec: &mut Executor<'_>,
    uuid: &Uuid7,
    hash: Hash32,
    command: &Command,
    found: Found<'_>,
    dir: Option<&Path>,
    entry: Option<&BurnEntry>,
) -> Result<Handled> {
    let Found {
        request_id,
        update_id,
        attestation,
    } = found;
    info!("agent control: burn {uuid} executed: update {update_id} (request {request_id})");
    let known = attestation.or_else(|| entry.and_then(|e| e.attestation_cid.clone()));
    let attestation = match known {
        Some(cid) => Some(cid),
        None => look_up_attestation(exec, request_id).await,
    };
    if let Some(dir) = dir {
        let seen = WithdrawalSeen {
            burn_update: Some(update_id.clone()),
            attestation_cid: attestation.clone(),
            ..Default::default()
        };
        match LogLock::acquire(dir, BURNS_FILE).await {
            Ok(_held) => record_committed(dir, request_id, seen),
            Err(e) => warn!("agent control: burn {uuid}: the burn log was not updated: {e:#}"),
        }
    }
    let expected = entry.and_then(|e| e.expected_usdc.as_deref());
    let result = burn_result(
        command,
        request_id.to_string(),
        attestation.as_deref(),
        expected,
    )?;
    settle_executed(exec, uuid, hash, update_id, result).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn burn_command(amount: &str) -> Command {
        Command {
            network: agent_control::Network::Devnet,
            agent_party: PartyId::parse(&format!("agent-1::1220{}", "11".repeat(32))).unwrap(),
            command_id: Uuid7::parse("01890a5d-ac96-774b-bcce-b302099a8057").unwrap(),
            log_seq: 1,
            log_head: Hash32([1; 32]),
            issued_at: agent_control::UtcTime::from_unix_secs(1_795_000_000).unwrap(),
            expires_at: agent_control::UtcTime::from_unix_secs(1_795_000_600).unwrap(),
            op: CommandOp::UsdcxBurn {
                amount: Amount::parse(amount).unwrap(),
                destination: EthAddress([0x11; 20]),
            },
            summary: agent_control::Text::parse("burn").unwrap(),
        }
    }

    fn failed(text: &str, signed: bool, request_id: &str) -> BurnSubmitted {
        classify_burn(Ok(Err(anyhow!("{text}"))), signed, None, request_id)
    }

    #[test]
    fn the_bridges_markers_answer_a_burn_before_its_signature_and_only_set_the_verdict_after() {
        let own = "d0d71138-d7ad-4966-a439-7f83d23355b5";
        let committed = format!(
            "PrepareTransaction failed: USDCX_BURN_COMMITTED request_id={own} update_id=- attestation_cid=00w status=burned"
        );
        assert!(matches!(
            failed(&committed, false, own),
            BurnSubmitted::Ours(_)
        ));
        let own_pending = format!("x: USDCX_BURN_PENDING request_id={own} command_id=ctl-1");
        assert!(matches!(
            failed(&own_pending, false, own),
            BurnSubmitted::Ours(_)
        ));
        let other = "USDCX_NOT_SUBMITTED: another burn of the party is open: USDCX_BURN_PENDING request_id=r9 command_id=c9";
        assert!(matches!(
            failed(other, false, own),
            BurnSubmitted::Failed(CommandFailure::WithdrawalOpen, _)
        ));
        let disabled = "PrepareTransaction failed: USDCx is not enabled on this ledger service";
        assert!(matches!(
            failed(disabled, false, own),
            BurnSubmitted::Failed(CommandFailure::BridgeUnavailable, _)
        ));
        assert!(matches!(
            failed("connection reset", false, own),
            BurnSubmitted::Common(Submitted::Again(_))
        ));
        // A ledger refusal code is answered as every directed command answers it.
        assert!(matches!(
            failed("request refused (code 4123)", false, own),
            BurnSubmitted::Common(Submitted::Answered {
                code: 4123,
                from_ledger: true,
                ..
            })
        ));
        // After the signature, a marker never settles the burn: it only sets the verdict.
        for (text, code) in [
            (other, Some(1412)),
            (disabled, Some(1415)),
            (committed.as_str(), None),
        ] {
            match failed(text, true, own) {
                BurnSubmitted::Common(Submitted::Open { verdict, .. }) => {
                    assert_eq!(verdict.map(|v| v.code), code, "{text}");
                }
                other => panic!("{text}: {other:?}"),
            }
        }
        // The agent's own refusal before signing counts no marker its text quotes.
        let typed = anyhow::Error::new(intent::ContentRefusal::BadRequest(committed.clone()));
        assert!(matches!(
            classify_burn(Ok(Err(typed)), false, None, own),
            BurnSubmitted::Common(Submitted::Answered { refused: false, .. })
        ));
    }

    #[test]
    fn an_executed_burns_result_is_the_commands_burn_and_what_the_bridge_said() {
        let command = burn_command("10.5");
        let id = command.usdcx_request_id();
        let result = burn_result(&command, id.clone(), Some("00w1"), Some("8.500000")).unwrap();
        assert_eq!(result.request_id, id);
        assert_eq!(result.burned, Amount::parse("10.5").unwrap());
        assert_eq!(result.destination, EthAddress([0x11; 20]));
        assert_eq!(
            result.attestation_cid.as_ref().map(Token::as_str),
            Some("00w1")
        );
        assert_eq!(
            result.expected_received,
            Some(Amount::parse("8.5").unwrap())
        );
        // What cannot be carried is left out, never guessed.
        let bare = burn_result(&command, id, Some("not a token!"), Some("0")).unwrap();
        assert_eq!((bare.attestation_cid, bare.expected_received), (None, None));
    }

    #[test]
    fn a_signed_burn_is_settled_from_the_bridge_after_its_expiry_and_its_window() {
        let at = 1_795_000_000;
        let record = CommandRecord {
            command_id: "01890a5d-ac96-774b-bcce-b302099a8057".into(),
            status: CommandStatus::Executing,
            expires_at: at + 600,
            updated_at: at,
            canonical_b64: String::new(),
            attempt: None,
            update_id: None,
            reason_code: None,
            receipt: None,
            receipt_posted: false,
        };
        let attempt = CommandAttempt {
            canton_command_id: "ctl-x".into(),
            ledger_offset: 7,
            started_at: at,
            signing: true,
            usage: Vec::new(),
            verdict: None,
            swap: None,
        };
        assert_eq!(deadline_of(&record, &attempt, None), at + 1200);
        let mut entry = entry_of("r1", &burn_command("1"), &attempt);
        assert_eq!(entry.command_ids, vec!["ctl-x".to_string()]);
        entry.last_signed_at = time::OffsetDateTime::from_unix_timestamp(at + 900).unwrap();
        assert_eq!(deadline_of(&record, &attempt, Some(&entry)), at + 900 + 960);
    }
}
