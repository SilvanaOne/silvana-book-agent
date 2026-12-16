//! The party's bridge agreement: onboarding, pre-approval, offboarding and
//! the status overview.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::time::Duration;

use agent_logic::clock;
use anyhow::{Result, anyhow, bail, ensure};
use orderbook_proto::ledger::{
    PrepareTransactionRequest, TransactionOperation, UsdcxRequestAgreementParams,
    UsdcxTerminateAgreementParams, UsdcxUpdatePreApprovalParams,
    prepare_transaction_request::Params,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use tx_verifier::OperationExpectation;
use tx_verifier::usdcx::onboard_command_id;

use super::acs::Agreement;
use super::state::{self, BurnLog, BurnStatus, DepositLog};
use super::{Ctx, burn, deposit, in_doubt, pending, progress};
use crate::ledger_client::SubmitOptions;

const ONBOARD_POLL: Duration = Duration::from_secs(5);
/// The onboarding request id of the party, kept so that a re-run reuses it.
const ONBOARD_FILE: &str = "onboard.json";

#[derive(Debug, Default, Serialize, Deserialize)]
struct OnboardRecord {
    #[serde(default)]
    request_id: Option<String>,
}

fn print_agreement(a: &Agreement) {
    agent_logic::out!("  Agreement:          {}", a.cid);
    agent_logic::out!("    preApproval:      {}", a.pre_approval);
    agent_logic::out!("    minBurnValue:     {} USDCx", a.min_burn_value);
    agent_logic::out!("    withdrawalAttester: {}", a.withdrawal_attester);
}

/// The command that continues an onboarding asked with `pre_approval`.
pub(crate) fn onboard_command(pre_approval: bool) -> &'static str {
    if pre_approval {
        "usdcx onboard --pre-approval"
    } else {
        "usdcx onboard"
    }
}

/// How to switch the agreement's pre-approval when it is not the one asked for.
fn pre_approval_note(current: bool, asked: bool) -> Option<&'static str> {
    match (current, asked) {
        (false, true) => Some(
            "Pre-approval is off, not on as asked: `usdcx pre-approval --enable` lets DA mint \
             deposits directly",
        ),
        (true, false) => Some(
            "Pre-approval is on, not off as asked: `usdcx pre-approval --disable` switches it off",
        ),
        _ => None,
    }
}

/// The agreement onboarding found or DA created, with a note when its
/// pre-approval is not the one asked for.
fn print_onboarded(a: &Agreement, pre_approval: bool) {
    print_agreement(a);
    if let Some(note) = pre_approval_note(a.pre_approval, pre_approval) {
        agent_logic::out!("  {note}");
    }
}

/// Outcome of submitting (or checking) the USDCx bridge agreement request before waiting on DA.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OnboardRequestStep {
    AlreadyOnboarded,
    DryRun,
    WaitingForDa { rejected_before: Vec<String> },
}

/// Submits the party's USDCx bridge agreement request unless an agreement or pending request
/// already exists, without waiting for Digital Asset's confirmation yet.
pub(crate) async fn submit_onboard_request(
    ctx: &mut Ctx,
    pre_approval: bool,
    request_id: Option<String>,
) -> Result<OnboardRequestStep> {
    agent_logic::out!("=== USDCx onboarding ({}) ===", ctx.net.name);
    agent_logic::out!("  Party:            {}", ctx.party);
    agent_logic::out!("  USDCx admin:      {}", ctx.net.admin);
    agent_logic::out!("  Bridge operator:  {}", ctx.net.bridge_operator);
    if let Some(a) = ctx.reader().agreement().await? {
        a.verify(ctx.eth, &ctx.party)?;
        agent_logic::out!("✓ Already onboarded");
        print_onboarded(&a, pre_approval);
        return Ok(OnboardRequestStep::AlreadyOnboarded);
    }
    let rejected_before: Vec<String> = ctx
        .reader()
        .rejected_requests()
        .await?
        .into_iter()
        .map(|(cid, _)| cid)
        .collect();
    let pending_requests = ctx.reader().pending_requests().await?;
    if let Some(cid) = pending_requests.first() {
        agent_logic::out!("  Request {cid} is waiting for DA");
    } else {
        // An interrupted onboarding is continued under its request id: the
        // command id is keyed on it, so the ledger refuses a second request.
        let record_path = ctx.dir.join(ONBOARD_FILE);
        let record: OnboardRecord = state::load(&record_path)?;
        let request_id = match (request_id, record.request_id) {
            (Some(given), _) => given,
            (None, Some(previous)) => {
                agent_logic::out!("  Continuing the earlier onboarding request {previous}");
                previous
            }
            (None, None) => clock::uuid_v4()?.to_string(),
        };
        let parsed = uuid::Uuid::parse_str(&request_id)
            .map_err(|e| anyhow!("request id {request_id}: {e}"))?;
        ensure!(
            parsed.get_version_num() == 4,
            "request id {request_id} is not a UUID v4"
        );
        agent_logic::out!("  Request id:       {request_id}");
        agent_logic::out!("  preApproval:      {pre_approval}");
        ctx.confirm(false, "Request a USDCx bridge agreement", &ctx.party)
            .await?;
        if !ctx.dry_run {
            state::save(
                &record_path,
                &OnboardRecord {
                    request_id: Some(request_id.clone()),
                },
            )?;
        }
        let expectation = OperationExpectation::UsdcxRequestAgreement {
            party: ctx.party.clone(),
            network: ctx.net.name.to_string(),
            pre_approval,
            command_id: onboard_command_id(&ctx.party, &request_id),
        };
        let request = PrepareTransactionRequest {
            operation: TransactionOperation::UsdcxRequestAgreement as i32,
            params: Some(Params::UsdcxRequestAgreement(UsdcxRequestAgreementParams {
                pre_approval,
                request_id: request_id.clone(),
            })),
            request_signature: None,
            controller_command: None,
        };
        let opts = SubmitOptions {
            max_retries: 3,
            pre_sign: None,
        };
        let result = ctx
            .client
            .submit_transaction_guarded(
                request,
                &expectation,
                ctx.verbose,
                ctx.dry_run,
                false,
                opts,
            )
            .await;
        if ctx.dry_run {
            return result.map(|_| {
                agent_logic::out!("(dry run — nothing was signed or submitted)");
                OnboardRequestStep::DryRun
            });
        }
        match result {
            Ok(r) => agent_logic::out!(
                "  Request {} submitted (update {})",
                r.contract_id.as_deref().unwrap_or("-"),
                r.update_id
            ),
            Err(e) if in_doubt(&e) => {
                return Err(pending(format!(
                    "the onboarding request may have been submitted ({e:#}); run `{}` again: it \
                     continues request {request_id}",
                    onboard_command(pre_approval)
                )));
            }
            Err(e) => return Err(e),
        }
    }
    Ok(OnboardRequestStep::WaitingForDa { rejected_before })
}

/// Polls the ledger until Digital Asset accepts or rejects the USDCx bridge agreement request,
/// or until `timeout` elapses.
pub(crate) async fn wait_onboard_confirmation(
    ctx: &mut Ctx,
    pre_approval: bool,
    rejected_before: &[String],
    timeout: Duration,
    show_heartbeat: bool,
) -> Result<()> {
    let deadline = clock::deadline_after(timeout);
    let mut prog = show_heartbeat.then(|| progress::Progress::new(timeout));
    loop {
        if let Some(a) = ctx.reader().agreement().await? {
            a.verify(ctx.eth, &ctx.party)?;
            agent_logic::out!("✓ Onboarded: DA accepted the request");
            print_onboarded(&a, pre_approval);
            let _ = std::fs::remove_file(ctx.dir.join(ONBOARD_FILE));
            return Ok(());
        }
        if let Some((cid, reason)) = ctx
            .reader()
            .rejected_requests()
            .await?
            .into_iter()
            .find(|(cid, _)| !rejected_before.iter().any(|prev| prev == cid))
        {
            let _ = std::fs::remove_file(ctx.dir.join(ONBOARD_FILE));
            bail!("DA rejected the onboarding request ({reason}; {cid})");
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(pending(format!(
                "DA has not answered the onboarding request yet; run `{}` again to keep waiting",
                onboard_command(pre_approval)
            )));
        }
        if let Some(p) = prog.as_mut() {
            p.update("waiting for Digital Asset to confirm the USDCx bridge agreement");
        }
        tokio::time::sleep(ONBOARD_POLL).await;
    }
}

/// `usdcx onboard`: requests the agreement unless one or a request exists,
/// then waits for DA's answer.
pub(crate) async fn onboard(
    ctx: &mut Ctx,
    pre_approval: bool,
    request_id: Option<String>,
    timeout: Duration,
) -> Result<()> {
    match submit_onboard_request(ctx, pre_approval, request_id).await? {
        OnboardRequestStep::AlreadyOnboarded | OnboardRequestStep::DryRun => Ok(()),
        OnboardRequestStep::WaitingForDa { rejected_before } => {
            wait_onboard_confirmation(ctx, pre_approval, &rejected_before, timeout, false).await
        }
    }
}

/// `usdcx pre-approval`: switches DA's direct minting of deposits.
pub(crate) async fn pre_approval(ctx: &mut Ctx, enable: bool) -> Result<()> {
    let eth = ctx.eth;
    let a = ctx.reader().require_agreement(eth).await?;
    let word = if enable { "on" } else { "off" };
    if a.pre_approval == enable {
        agent_logic::out!("Pre-approval is already {word} (agreement {})", a.cid);
        return Ok(());
    }
    ctx.confirm(
        false,
        "Change USDCx pre-approval",
        &format!("pre-approval {word}"),
    )
    .await?;
    let expectation = OperationExpectation::UsdcxUpdatePreApproval {
        party: ctx.party.clone(),
        network: ctx.net.name.to_string(),
        pre_approval: enable,
    };
    let request = PrepareTransactionRequest {
        operation: TransactionOperation::UsdcxUpdatePreApproval as i32,
        params: Some(Params::UsdcxUpdatePreApproval(
            UsdcxUpdatePreApprovalParams {
                pre_approval: enable,
            },
        )),
        request_signature: None,
        controller_command: None,
    };
    // Its choice consumes the agreement: one attempt, then check the ledger.
    let opts = SubmitOptions {
        max_retries: 1,
        pre_sign: None,
    };
    let result = ctx
        .client
        .submit_transaction_guarded(request, &expectation, ctx.verbose, ctx.dry_run, false, opts)
        .await;
    if ctx.dry_run {
        return result.map(|_| agent_logic::out!("(dry run — nothing was signed or submitted)"));
    }
    match result {
        Ok(r) => {
            agent_logic::out!(
                "✓ Pre-approval {word} (agreement {}, update {})",
                r.contract_id.as_deref().unwrap_or("-"),
                r.update_id
            );
            Ok(())
        }
        Err(e) if in_doubt(&e) => Err(pending(format!(
            "the change may have committed ({e:#}); check `usdcx status` and run it again only if \
             pre-approval is still {}",
            if enable { "off" } else { "on" }
        ))),
        Err(e) => Err(e),
    }
}

/// `usdcx offboard`: terminates the party's agreement.
pub(crate) async fn offboard(ctx: &mut Ctx, reason: &str) -> Result<()> {
    let eth = ctx.eth;
    let a = ctx.reader().require_agreement(eth).await?;
    let holdings = ctx.reader().holdings().await?;
    let total = holdings
        .iter()
        .try_fold(Decimal::ZERO, |sum, h| sum.checked_add(h.amount))
        .ok_or_else(|| anyhow!("balance overflow"))?;
    agent_logic::out!("Terminating agreement {} of {}", a.cid, ctx.party);
    if total > Decimal::ZERO {
        agent_logic::out!(
            "  ⚠ The party holds {total} USDCx: without an agreement it can no longer burn them"
        );
    }
    ctx.confirm(true, "Terminate the USDCx bridge agreement", &a.cid)
        .await?;
    let expectation = OperationExpectation::UsdcxTerminateAgreement {
        party: ctx.party.clone(),
        network: ctx.net.name.to_string(),
        reason: reason.to_string(),
    };
    let request = PrepareTransactionRequest {
        operation: TransactionOperation::UsdcxTerminateAgreement as i32,
        params: Some(Params::UsdcxTerminateAgreement(
            UsdcxTerminateAgreementParams {
                reason: reason.to_string(),
            },
        )),
        request_signature: None,
        controller_command: None,
    };
    let opts = SubmitOptions {
        max_retries: 1,
        pre_sign: None,
    };
    let result = ctx
        .client
        .submit_transaction_guarded(request, &expectation, ctx.verbose, ctx.dry_run, false, opts)
        .await;
    if ctx.dry_run {
        return result.map(|_| agent_logic::out!("(dry run — nothing was signed or submitted)"));
    }
    match result {
        Ok(r) => {
            agent_logic::out!("✓ Agreement terminated (update {})", r.update_id);
            Ok(())
        }
        Err(e) if in_doubt(&e) => Err(pending(format!(
            "the termination may have committed ({e:#}); check `usdcx status` before running it \
             again"
        ))),
        Err(e) => Err(e),
    }
}

/// `usdcx status`.
pub(crate) async fn status(ctx: &mut Ctx) -> Result<()> {
    agent_logic::out!("=== USDCx status ({}) ===", ctx.net.name);
    agent_logic::out!("  Party:            {}", ctx.party);
    agent_logic::out!("  USDCx admin:      {}", ctx.net.admin);
    agent_logic::out!("  Bridge operator:  {}", ctx.net.bridge_operator);
    let agreement = ctx.reader().agreement().await?;
    match &agreement {
        Some(a) => {
            match a.verify(ctx.eth, &ctx.party) {
                Ok(()) => agent_logic::out!("✓ Onboarded"),
                Err(e) => agent_logic::out!("✗ The agreement does not verify: {e:#}"),
            }
            print_agreement(a);
        }
        None => {
            let pending_requests = ctx.reader().pending_requests().await?;
            match pending_requests.first() {
                Some(cid) => agent_logic::out!("  Onboarding request {cid} is waiting for DA"),
                None => agent_logic::out!("  Not onboarded — next: `usdcx onboard`"),
            }
            for (cid, reason) in ctx.reader().rejected_requests().await? {
                agent_logic::out!("  Rejected request {cid}: {reason}");
            }
        }
    }

    let holdings = ctx.reader().holdings().await?;
    let (mut unlocked, mut locked) = (Decimal::ZERO, Decimal::ZERO);
    for h in &holdings {
        let slot = if h.locked { &mut locked } else { &mut unlocked };
        *slot = slot
            .checked_add(h.amount)
            .ok_or_else(|| anyhow!("balance overflow"))?;
    }
    agent_logic::out!(
        "  USDCx:            {unlocked} unlocked, {locked} locked ({} holdings)",
        holdings.len()
    );

    let attestations = ctx.reader().deposit_attestations().await?;
    for a in &attestations {
        agent_logic::out!(
            "  Deposit to mint:  {} USDCx from {} ({}) — `usdcx mint --attestation-cid {}`",
            a.amount,
            a.depositor.as_deref().unwrap_or("?"),
            a.cid,
            a.cid
        );
    }
    let burns = BurnLog::load(&ctx.dir)?;
    for w in ctx.reader().withdraw_attestations().await? {
        agent_logic::out!(
            "  Withdrawal:       {} USDCx to {} — waiting for Digital Asset's confirmation (request {})",
            w.amount,
            w.destination,
            w.request_id
        );
    }
    for w in ctx.reader().accepted_withdrawals().await? {
        let paid = burns
            .get(&w.request_id)
            .and_then(|b| burn::payout_summary(ctx.eth, b))
            .unwrap_or_else(|| burn::payout_reference(ctx.eth, w.detail.as_deref()));
        agent_logic::out!(
            "  Withdrawal:       {} USDCx to {} — paid (request {}): {paid}",
            w.amount,
            w.destination,
            w.request_id
        );
    }
    for w in ctx.reader().revoked_withdrawals().await? {
        agent_logic::out!(
            "  Cancelled:        {} USDCx by Digital Asset (request {}: {}) — get it back with `usdcx reclaim --revoked-cid {}`",
            w.amount,
            w.request_id,
            w.detail.as_deref().unwrap_or("no reason given"),
            w.cid
        );
    }

    for b in burns.burns.iter().filter(|b| {
        matches!(
            b.status,
            BurnStatus::Signed | BurnStatus::Committed | BurnStatus::Revoked
        )
    }) {
        let paid = burn::payout_summary(ctx.eth, b)
            .map(|p| format!("; {p}"))
            .unwrap_or_default();
        agent_logic::out!(
            "  Local withdrawal: {}{} {} USDCx to {} — {}{paid}",
            b.request_id,
            burn::directed_note(b),
            b.amount,
            b.destination,
            b.status.describe()
        );
    }
    let deposits = DepositLog::load(&ctx.dir)?;
    for d in deposits.open() {
        let tx = d
            .tx_hash
            .as_deref()
            .map(|h| {
                format!(
                    " (Ethereum deposit transaction: {})",
                    progress::tx_link(ctx.eth, h)
                )
            })
            .unwrap_or_default();
        agent_logic::out!(
            "  Local deposit:    {} {} USDC from {} — {}{tx}",
            d.id,
            d.amount,
            d.depositor,
            d.status.describe()
        );
    }
    agent_logic::out!("  State directory:  {}", ctx.dir.display());
    agent_logic::out!();
    deposit::print_deposit_target(ctx, agreement.as_ref());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_continue_hint_keeps_the_pre_approval_asked_for() {
        assert_eq!(onboard_command(true), "usdcx onboard --pre-approval");
        assert_eq!(onboard_command(false), "usdcx onboard");
    }

    #[test]
    fn an_agreement_without_the_pre_approval_asked_for_says_how_to_switch_it() {
        assert_eq!(pre_approval_note(true, true), None);
        assert_eq!(pre_approval_note(false, false), None);
        let on = pre_approval_note(false, true).unwrap();
        assert!(
            on.starts_with("Pre-approval is off") && on.contains("`usdcx pre-approval --enable`"),
            "{on}"
        );
        let off = pre_approval_note(true, false).unwrap();
        assert!(
            off.starts_with("Pre-approval is on") && off.contains("`usdcx pre-approval --disable`"),
            "{off}"
        );
    }
}
