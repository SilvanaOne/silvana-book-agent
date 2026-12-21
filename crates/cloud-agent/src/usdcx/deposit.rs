//! Deposits: Ethereum USDC → Canton USDCx.
//!
//! `--print-only` prints DA's deposit page and the two transactions to send
//! from a wallet. Otherwise the transactions are signed here with a key typed
//! at a hidden prompt (never stored): the deposit is recorded before anything
//! is sent, signed, persisted (hash, nonce and the signed bytes), and only
//! then broadcast, so it is never lost and never sent twice. On Canton, DA
//! either mints it directly (pre-approval) or creates a DepositAttestation
//! that the party mints.
//!
//! `usdcx track` also finds deposits to the party sent from elsewhere
//! (Digital Asset's deposit page or a wallet) on Ethereum, and follows each
//! one while nothing of it can be on Canton yet, or while its mint waits
//! there.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::time::Duration;

use agent_logic::clock;
use agent_logic::secret::Zeroizing;
use alloy_primitives::U256;
use anyhow::{Context, Result, anyhow, bail, ensure};
use orderbook_proto::ledger::{
    PrepareTransactionRequest, TransactionOperation, UsdcxMintParams,
    prepare_transaction_request::Params,
};
use rust_decimal::Decimal;
use tx_verifier::OperationExpectation;
use tx_verifier::usdcx::mint_command_id;

use super::acs::{self, Agreement, DepositAttestation};
use super::chain::{CANTON_DOMAIN, DEPOSIT_UI_URL};
use super::eth::{
    AlloyChain, EthChain, ObservedDeposit, RECEIPT_TIMEOUT, ReceiptInfo, SignedTx,
    approve_calldata, deposit_calldata, is_not_sent,
};
use super::ethaddr::{
    addr, hex0x, is_bytes32_hex, lower, parse_eth_address, party_hash, same_hex, units_to_decimal,
    usdc_units, wei_to_eth,
};
use super::progress::{self, Progress};
use super::relay::{RelayApi, RelayChain};
use super::state::{DEPOSITS_FILE, DepositEntry, DepositLog, DepositStatus, LogLock};
use super::{Ctx, burn, circle, in_doubt, pending};
use crate::ledger_client::SubmitOptions;

const CANTON_POLL: Duration = Duration::from_secs(30);

pub(crate) struct DepositArgs {
    pub amount: String,
    pub print_only: bool,
    pub from: Option<String>,
    pub no_mint: bool,
    pub timeout: Duration,
}

/// The Ethereum chain: the node `ETHEREUM_RPC_URL` names, else the rpc's relay.
pub(super) async fn chain(ctx: &Ctx) -> Result<Box<dyn EthChain>> {
    let configured = std::env::var(super::rpc::RPC_ENV).ok();
    match super::rpc::direct_endpoint(configured.as_deref()) {
        Some(url) => Ok(Box::new(AlloyChain::connect(ctx.eth, url).await?)),
        None => Ok(Box::new(
            RelayChain::connect(ctx.eth, &ctx.party, ctx.relay()).await?,
        )),
    }
}

/// Where deposits to the party go (also shown by `usdcx status`).
pub(crate) fn print_deposit_target(ctx: &Ctx, agreement: Option<&Agreement>) {
    agent_logic::out!("Deposits to {} ({}):", ctx.party, ctx.eth.eth_chain_name);
    agent_logic::out!("  DA's deposit page:  {DEPOSIT_UI_URL}");
    agent_logic::out!("  xReserve:           {}", ctx.eth.xreserve);
    agent_logic::out!("  USDC:               {}", ctx.eth.usdc);
    agent_logic::out!("  remoteDomain:       {CANTON_DOMAIN} (Canton)");
    agent_logic::out!("  remoteRecipient:    {}", party_hash(&ctx.party));
    if let Some(a) = agreement {
        agent_logic::out!(
            "  then:               {}",
            if a.pre_approval {
                "DA mints the USDCx directly (pre-approval)"
            } else {
                "mint the DepositAttestation with `usdcx mint`"
            }
        );
    }
}

/// `usdcx deposit`.
pub(crate) async fn deposit(
    ctx: &mut Ctx,
    args: DepositArgs,
    eth_key: Option<Zeroizing<String>>,
) -> Result<()> {
    let amount = burn::parse_amount(&args.amount)?;
    let value = usdc_units(amount)?;
    let eth = ctx.eth;
    let agreement = ctx.reader().require_agreement(eth).await?;
    if args.print_only {
        return print_instructions(ctx, &agreement, amount, args.from.as_deref()).await;
    }
    let party = ctx.party.clone();
    if ctx.dry_run {
        agent_logic::out!(
            "(dry run) would send {amount} USDC from Ethereum to {party}: approve if needed, then \
             depositToRemote; nothing is signed or sent"
        );
        return Ok(());
    }
    let key = eth_key.ok_or_else(|| anyhow!("no Ethereum key was typed for this deposit"))?;
    let chain = chain(ctx).await?;

    let lock = LogLock::acquire(&ctx.dir, DEPOSITS_FILE).await?;
    let mut log = DepositLog::load(&ctx.dir)?;
    // Never a second deposit while one this agent signed may still be mined.
    if let Some(open) = log.open_unmined().cloned() {
        advance_ethereum(ctx, chain.as_ref(), &mut log, &open.id).await?;
        if let Some(still) = log.open_unmined() {
            bail!(
                "deposit {} ({} USDC, tx {}) may still be mined: finish it with `usdcx track` \
                 before sending another",
                still.id,
                still.amount,
                still.tx_hash.as_deref().unwrap_or("not signed")
            );
        }
    }

    let signer = chain.signer(key.as_str()).await?;
    drop(key);
    let from = signer.from();
    for warning in chain.preflight(&party).await? {
        agent_logic::out!("⚠ {warning}");
    }
    let balance = chain.usdc_balance(from).await?;
    ensure!(
        balance >= value,
        "{} holds {} USDC; the deposit needs {amount}",
        lower(from),
        units_to_decimal(balance)?
    );
    let needs_approve = chain.usdc_allowance(from).await? < value;
    let quote = chain.max_gas_cost(needs_approve).await?;
    let (max_gas_wei, max_gas_eth) = (quote.wei, quote.eth());
    ensure!(
        chain.eth_balance(from).await? >= max_gas_wei,
        "{} may not have enough ETH for gas (needs up to ~{max_gas_eth} ETH)",
        lower(from)
    );
    let mint_after = !agreement.pre_approval && !args.no_mint;
    agent_logic::out!(
        "=== USDCx deposit: {amount} USDC -> Canton ({}) ===",
        ctx.net.name
    );
    agent_logic::out!("  From (Ethereum):   {}", lower(from));
    agent_logic::out!("  To (Canton party): {party}");
    agent_logic::out!("  remoteRecipient:   {}", party_hash(&party));
    agent_logic::out!(
        "  xReserve:          {} on {} (chain {})",
        ctx.eth.xreserve,
        ctx.eth.eth_chain_name,
        ctx.eth.eth_chain_id
    );
    agent_logic::out!(
        "  Transactions:      {}depositToRemote",
        if needs_approve { "approve + " } else { "" }
    );
    agent_logic::out!("  Max gas cost:      ~{max_gas_eth} ETH");
    agent_logic::out!(
        "  Fees per gas:      up to {} gwei, of which priority {} gwei",
        super::eth::gwei(quote.max_fee_per_gas),
        super::eth::gwei(quote.max_priority_fee_per_gas)
    );
    agent_logic::out!(
        "  Then:              {}",
        if agreement.pre_approval {
            "DA mints the USDCx directly after ~15-20 min of Ethereum finality"
        } else if mint_after {
            "wait ~15-20 min for the DepositAttestation, then mint it"
        } else {
            "mint later with `usdcx mint`"
        }
    );
    ctx.confirm(
        true,
        &format!("Send on {}", ctx.eth.eth_chain_name),
        &format!("{amount} USDC to {party}"),
    )
    .await?;

    // The entry comes first: its block and offset bound the later searches.
    let id = clock::uuid_v7()?.to_string();
    log.deposits.push(DepositEntry {
        id: id.clone(),
        amount: amount.to_string(),
        depositor: lower(from),
        signed_here: true,
        eth_block: chain.block_number().await?,
        ledger_offset: ctx.client.get_ledger_end().await?,
        approve_tx: None,
        tx_hash: None,
        tx_nonce: None,
        raw_tx: None,
        deposit_nonce: None,
        message_hash: None,
        attestation_cid: None,
        update_id: None,
        holding_cid: None,
        status: DepositStatus::Started,
        error: None,
        created_at: clock::now_utc(),
        mined_block: None,
        replaced_suspect_block: None,
    });
    log.save(&ctx.dir)?;
    agent_logic::out!("  Deposit:           {id}");

    signer.reuse_nonces(log.failed_nonces(&lower(from)));
    // One budget for both transactions: what the approval may cost is not the deposit's
    let mut gas_spent = U256::ZERO;
    if needs_approve {
        // No deposit is signed until the approval is mined: its errors are final.
        let signed = match signer
            .sign_call(addr(ctx.eth.usdc), approve_calldata(ctx.eth, value))
            .await
            .and_then(|s| within_gas_budget(s, max_gas_wei, gas_spent))
        {
            Ok(s) => s,
            Err(e) => return fail_unsent(ctx, &mut log, &id, "approve not signed", e),
        };
        let hash = signed.hash;
        gas_spent = signed.max_cost;
        if let Some(entry) = log.get_mut(&id) {
            entry.approve_tx = Some(hash.to_string());
        }
        log.save(&ctx.dir)?;
        agent_logic::out!("  approve:           {}{hash}", ctx.eth.explorer_tx);
        agent_logic::out!("{}", mining_line("approve"));
        let mined = match signer.broadcast(signed).await {
            Ok(()) => chain.wait_receipt(hash, RECEIPT_TIMEOUT).await,
            Err(e) => Err(e),
        };
        match mined {
            Ok(r) if r.success => {}
            Ok(_) => {
                return fail_unsent(
                    ctx,
                    &mut log,
                    &id,
                    "approve reverted",
                    anyhow!("approve {hash} reverted"),
                );
            }
            Err(e) => {
                return fail_unsent(
                    ctx,
                    &mut log,
                    &id,
                    "approve not confirmed; no deposit was signed",
                    e,
                );
            }
        }
    }

    // Sign, persist hash + nonce + signed bytes, THEN broadcast.
    let signed = match signer
        .sign_call(
            addr(ctx.eth.xreserve),
            deposit_calldata(ctx.eth, value, &party),
        )
        .await
        .and_then(|s| within_gas_budget(s, max_gas_wei, gas_spent))
    {
        Ok(s) => s,
        Err(e) => return fail_unsent(ctx, &mut log, &id, "deposit not signed; nothing sent", e),
    };
    let hash = signed.hash;
    if let Some(entry) = log.get_mut(&id) {
        entry.tx_hash = Some(hash.to_string());
        entry.tx_nonce = Some(signed.nonce);
        entry.raw_tx = Some(hex0x(signed.raw()));
        entry.status = DepositStatus::Sent;
    }
    log.save(&ctx.dir)
        .context("the deposit was signed but could not be recorded, so it was not broadcast")?;
    agent_logic::out!("  depositToRemote:   {}{hash}", ctx.eth.explorer_tx);
    agent_logic::out!("{}", mining_line("deposit"));
    let mined = match signer.broadcast(signed).await {
        Ok(()) => chain.wait_receipt(hash, RECEIPT_TIMEOUT).await,
        // The node refused it outright: it is in no pool and can never be mined.
        Err(e) if is_not_sent(&e) => {
            return fail_unsent(ctx, &mut log, &id, "deposit not broadcast", e);
        }
        Err(e) => Err(e),
    };
    let receipt = match mined {
        Ok(r) => r,
        Err(e) => {
            return Err(pending(format!(
                "deposit {id} ({hash}) may be on its way ({e:#}) — do NOT send it again; \
                 continue with `usdcx track --wait`"
            )));
        }
    };
    record_receipt(ctx, &mut log, &id, &receipt)?;
    drop(lock);
    let entry = log.deposits.iter().find(|d| d.id == id).cloned();
    match entry {
        Some(e) if e.status == DepositStatus::Failed => bail!(
            "deposit {hash} did not deposit to Canton: {}",
            e.error.unwrap_or_default()
        ),
        _ => {}
    }
    follow_to_canton(
        ctx,
        &id,
        !args.no_mint,
        agreement.pre_approval,
        args.timeout,
        Some(chain),
    )
    .await
}

/// What a deposit waits for while its transaction is mined.
fn mining_line(what: &str) -> String {
    format!(
        "  Waiting for the {what} transaction to be mined (usually under a minute, up to {}) …",
        progress::duration_text(RECEIPT_TIMEOUT)
    )
}

/// Marks a deposit that certainly sent nothing to xReserve as failed.
/// How many times the gas cost confirmed before signing a signed transaction may reach.
const GAS_BUDGET_FACTOR: u64 = 3;

/// `signed`, unless its gas and the `spent` of the deposit's earlier transaction could cost
/// more than [`GAS_BUDGET_FACTOR`] times `confirmed`, which covers them both.
fn within_gas_budget(signed: SignedTx, confirmed: U256, spent: U256) -> Result<SignedTx> {
    let budget = confirmed.saturating_mul(U256::from(GAS_BUDGET_FACTOR));
    let total = spent.saturating_add(signed.max_cost);
    ensure!(
        total <= budget,
        "its gas could cost up to {} ETH with the approval's, above {GAS_BUDGET_FACTOR}x the {} ETH \
         shown before signing (gas prices rose or the fee estimate is off): run the deposit again",
        wei_to_eth(total),
        wei_to_eth(confirmed)
    );
    Ok(signed)
}

fn fail_unsent(
    ctx: &Ctx,
    log: &mut DepositLog,
    id: &str,
    why: &str,
    e: anyhow::Error,
) -> Result<()> {
    if let Some(entry) = log.get_mut(id) {
        entry.status = DepositStatus::Failed;
        entry.error = Some(format!("{why}: {e:#}"));
    }
    log.save(&ctx.dir)?;
    Err(e.context(why.to_string()))
}

/// Records a mined deposit: its event must name the party and the amount.
fn record_receipt(ctx: &Ctx, log: &mut DepositLog, id: &str, receipt: &ReceiptInfo) -> Result<()> {
    // A transaction can make several deposits: this entry's is the one to
    // the party with its nonce, else one with its amount whose nonce no
    // other entry of the transaction holds. With none free, the entry is
    // left as it is.
    let tx = receipt.tx_hash.to_string();
    let taken: Vec<String> = log
        .deposits
        .iter()
        .filter(|d| d.id != id && d.tx_hash.as_deref().is_some_and(|t| same_hex(t, &tx)))
        .filter_map(|d| d.deposit_nonce.clone())
        .collect();
    let Some(entry) = log.get_mut(id) else {
        return Ok(());
    };
    let picked = entry
        .amount
        .parse::<Decimal>()
        .map_err(|e| anyhow!("recorded amount: {e}"))
        .and_then(usdc_units)
        .and_then(|units| {
            let observed =
                receipt.deposit_for(&ctx.party, entry.deposit_nonce.as_deref(), units, &taken)?;
            Ok(observed.map(|observed| (observed, units)))
        });
    match picked {
        Ok(None) => return Ok(()),
        Ok(Some((observed, units))) => {
            let checked = observed
                .intent
                .verify_for(ctx.eth, &ctx.party)
                .and_then(|()| {
                    ensure!(
                        observed.intent.amount == units,
                        "the deposited value differs from the deposit"
                    );
                    Ok(())
                });
            match checked {
                Ok(()) => {
                    let nonce = observed.intent.nonce.to_string();
                    // Said once, and again only when a reorg moves it.
                    let news = entry.status != DepositStatus::Confirmed
                        || entry.deposit_nonce.as_deref() != Some(nonce.as_str());
                    entry.status = DepositStatus::Confirmed;
                    entry.deposit_nonce = Some(nonce);
                    entry.message_hash = Some(observed.intent.message_hash().to_string());
                    entry.mined_block = Some(observed.block_number);
                    entry.replaced_suspect_block = None;
                    if news {
                        agent_logic::out!(
                            "✓ Mined in block {} (deposit nonce {})",
                            observed.block_number,
                            observed.intent.nonce
                        );
                    }
                }
                Err(e) => {
                    entry.status = DepositStatus::Failed;
                    entry.error = Some(format!("{e:#}"));
                }
            }
        }
        Err(e) => {
            entry.status = DepositStatus::Failed;
            entry.error = Some(format!("{e:#}"));
        }
    }
    log.save(&ctx.dir)
}

/// Moves a sent deposit on from what Ethereum says: mined, still pending,
/// replaced, or unknown to the node (then rebroadcast from the signed bytes).
async fn advance_ethereum(
    ctx: &Ctx,
    chain: &dyn EthChain,
    log: &mut DepositLog,
    id: &str,
) -> Result<()> {
    let Some(entry) = log.deposits.iter().find(|d| d.id == id).cloned() else {
        return Ok(());
    };
    match entry.status {
        DepositStatus::Started => {
            // Recorded but never signed (an approve may have been sent).
            if let Some(e) = log.get_mut(id) {
                e.status = DepositStatus::Failed;
                e.error = Some("no deposit transaction was signed".to_string());
            }
            log.save(&ctx.dir)?;
        }
        DepositStatus::Sent | DepositStatus::Confirmed => {
            let Some(hash) = entry.tx_hash.as_deref() else {
                return Ok(());
            };
            let hash: alloy_primitives::B256 = hash.parse().context("recorded tx hash")?;
            match chain.receipt(hash).await? {
                Some(receipt) => {
                    let before = entry.deposit_nonce.clone();
                    record_receipt(ctx, log, id, &receipt)?;
                    let after = log
                        .deposits
                        .iter()
                        .find(|d| d.id == id)
                        .and_then(|d| d.deposit_nonce.clone());
                    if before.is_some() && before != after {
                        agent_logic::out!(
                            "  The deposit's receipt changed (reorg): nonce {after:?}"
                        );
                    }
                }
                // Seen mined: a node behind its block has not seen the receipt yet (a
                // public endpoint spreads requests over several nodes), which never means
                // the deposit was dropped or replaced. Canton's side settles it.
                None if entry.status == DepositStatus::Confirmed => {}
                None => {
                    if !chain.tx_known(hash).await? {
                        let owner = parse_eth_address(&entry.depositor)?;
                        let mined = chain.mined_nonce(owner).await?;
                        match entry.tx_nonce {
                            Some(n) if mined > n => {
                                // A used nonce means "replaced" only when xReserve did not
                                // log the deposit and it still looks so some blocks later:
                                // a node behind the others can show this for a moment.
                                let head = chain.block_number().await?;
                                let logged = tokio::time::timeout(
                                    SCAN_TIMEOUT,
                                    deposit_logged(ctx, chain, &entry, hash),
                                )
                                .await
                                .ok()
                                .and_then(|found| found.ok());
                                match unseen_verdict(logged, entry.replaced_suspect_block, head) {
                                    Unseen::Logged | Unseen::Undecided => {}
                                    Unseen::Suspect(at) => {
                                        if let Some(e) = log.get_mut(id) {
                                            e.replaced_suspect_block = Some(at);
                                        }
                                        log.save(&ctx.dir)?;
                                    }
                                    Unseen::Replaced => {
                                        // Its nonce was used by another transaction.
                                        if let Some(e) = log.get_mut(id) {
                                            e.status = DepositStatus::Failed;
                                            e.error = Some(format!(
                                                "nonce {n} was used by another transaction: this deposit was replaced and sent nothing"
                                            ));
                                        }
                                        log.save(&ctx.dir)?;
                                    }
                                }
                            }
                            _ => match entry.raw_tx.as_deref() {
                                Some(raw) => {
                                    agent_logic::out!(
                                        "  The node does not know {hash}: rebroadcasting it"
                                    );
                                    chain.broadcast_raw(raw).await?;
                                }
                                None => agent_logic::out!("  The node does not know {hash} yet"),
                            },
                        }
                    }
                }
            }
        }
        _ => {}
    }
    Ok(())
}

/// Whether xReserve logged the deposit `hash` (a `DepositedToRemote` from its
/// depositor to the party since the deposit was recorded).
async fn deposit_logged(
    ctx: &Ctx,
    chain: &dyn EthChain,
    entry: &DepositEntry,
    hash: alloy_primitives::B256,
) -> Result<bool> {
    let depositor = parse_eth_address(&entry.depositor)?;
    Ok(chain
        .find_deposits(Some(depositor), &ctx.party, entry.eth_block)
        .await?
        .1
        .iter()
        .any(|d| d.tx_hash == hash))
}

/// The log entry a DepositAttestation belongs to: the one that claimed it,
/// else an open one, not holding another attestation, whose deposit nonce is
/// its reference. Minting through `usdcx mint` finds it this way before any
/// pass of `usdcx track` has claimed the attestation.
fn entry_of_attestation<'a>(
    log: &'a mut DepositLog,
    att: &DepositAttestation,
) -> Option<&'a mut DepositEntry> {
    let claimed = log
        .deposits
        .iter()
        .position(|d| d.attestation_cid.as_deref() == Some(att.cid.as_str()));
    let index = claimed.or_else(|| {
        log.deposits.iter().position(|d| {
            !d.status.is_terminal()
                && d.attestation_cid.is_none()
                && d.deposit_nonce
                    .as_deref()
                    .is_some_and(|n| same_hex(n, &att.reference))
        })
    })?;
    log.deposits.get_mut(index)
}

/// The DepositAttestation of a deposit: exactly the one whose reference is
/// its deposit nonce; else one of its amount from its depositor whose
/// reference is not another deposit's nonce.
fn attestation_for<'a>(
    entry: &DepositEntry,
    attestations: &'a [DepositAttestation],
    claimed: &[String],
) -> Option<&'a DepositAttestation> {
    let unclaimed = || attestations.iter().filter(|a| !claimed.contains(&a.cid));
    if let Some(nonce) = entry.deposit_nonce.as_deref()
        && let Some(a) = unclaimed().find(|a| same_hex(&a.reference, nonce))
    {
        return Some(a);
    }
    let amount = entry.amount.parse::<Decimal>().ok()?;
    let mut candidates = unclaimed().filter(|a| {
        a.amount == amount
            && a.depositor
                .as_deref()
                .is_some_and(|d| same_hex(d, &entry.depositor))
            && !is_bytes32_hex(&a.reference)
    });
    let first = candidates.next()?;
    candidates.next().is_none().then_some(first)
}

/// Follows a confirmed deposit on Canton: DA's direct mint, or its
/// DepositAttestation and (unless `mint` is false) the mint. It says what
/// happens next and shows where the deposit stands while it waits; a ledger
/// read that fails is shown and tried again.
async fn follow_to_canton(
    ctx: &mut Ctx,
    id: &str,
    mint: bool,
    pre_approval: bool,
    timeout: Duration,
    chain: Option<Box<dyn EthChain>>,
) -> Result<()> {
    let deadline = clock::deadline_after(timeout);
    let mut progress = Progress::new(timeout);
    let mut link = EthLink {
        chain,
        ..Default::default()
    };
    let mut watch = DepositWatch::default();
    let mut announced = false;
    loop {
        let read_error = match canton_pass(ctx, id, mint, Some(pre_approval)).await {
            Ok(true) => return Ok(()),
            Ok(false) => None,
            Err(e) if is_ledger_read(&e) => Some(e.to_string()),
            Err(e) => return Err(e),
        };
        if !announced {
            for line in deposit_next_lines(mint, pre_approval, timeout) {
                agent_logic::out!("{line}");
            }
            announced = true;
        }
        if let Some(entry) = DepositLog::load(&ctx.dir)?
            .deposits
            .into_iter()
            .find(|d| d.id == id)
        {
            link.connect(ctx).await;
            watch.look(ctx, link.chain.as_deref(), &entry).await;
            let mut text = deposit_state_text(&entry, &watch, Some(pre_approval), true);
            if let Some(note) = link.note() {
                text.push_str(" · ");
                text.push_str(&note);
                text.push_str("; retrying");
            }
            if let Some(error) = &read_error {
                text.push_str(" · ");
                text.push_str(error);
                text.push_str("; retrying");
            }
            progress.update(&text);
        }
        if tokio::time::Instant::now() >= deadline {
            let next = if mint {
                "continue with `usdcx track --wait`"
            } else {
                "`usdcx mint --wait` mints it once it is mintable"
            };
            return Err(pending(format!(
                "deposit {id} is on Ethereum; it has not reached Canton within {} — {next}",
                progress::duration_text(timeout)
            )));
        }
        tokio::time::sleep(CANTON_POLL).await;
    }
}

/// Blocks until an Ethereum block is final: 64 to 95, by where it sits in
/// its epoch; Circle confirms a deposit once it is.
const FINAL_AFTER_BLOCKS: (u64, u64) = (64, 95);
/// Longest wait for one look at Circle's confirmation of a deposit.
const CIRCLE_TIMEOUT: Duration = Duration::from_secs(40);
/// Longest log scan made while deciding whether a deposit was replaced.
const SCAN_TIMEOUT: Duration = Duration::from_secs(110);
/// Blocks a deposit must keep looking replaced before it is called so.
const REPLACED_AFTER_BLOCKS: u64 = 12;
/// How far back `usdcx track` looks on Ethereum for deposits to the party
/// that this agent did not send: 7,200 blocks, about a day.
const OUTSIDE_LOOKBACK_BLOCKS: u64 = 7_200;
/// Up to this depth (about an hour) a deposit that is not followed is
/// still mentioned.
const OUTSIDE_MENTION_BLOCKS: u64 = 300;
/// Longest Ethereum read made while looking for those deposits.
const OUTSIDE_SCAN_TIMEOUT: Duration = Duration::from_secs(110);
/// Longest time one run spends asking Circle about those deposits.
const CIRCLE_BUDGET: Duration = Duration::from_secs(60);

/// What a mined deposit waits for, printed once.
fn deposit_next_lines(mint: bool, pre_approval: bool, timeout: Duration) -> Vec<String> {
    let (canton, resume) = if pre_approval {
        (
            "Digital Asset then mints the USDCx to the party directly (pre-approval).",
            "Ctrl-C is safe: `usdcx track --wait` picks it up again.",
        )
    } else if mint {
        (
            "Digital Asset then makes the deposit mintable on Canton, and this command mints it.",
            "Ctrl-C is safe: `usdcx track --wait` picks it up again.",
        )
    } else {
        (
            "Digital Asset then makes the deposit mintable on Canton: mint it with `usdcx mint`.",
            "Ctrl-C is safe: `usdcx status` shows it, and `usdcx mint --wait` mints it once it is \
             mintable.",
        )
    };
    let (first, last) = FINAL_AFTER_BLOCKS;
    vec![
        "What happens next:".to_string(),
        format!(
            "  1. Ethereum finality ({first}-{last} blocks, about 13-19 min); then Circle confirms the deposit."
        ),
        format!("  2. {canton}"),
        format!(
            "     (checking every {}, for up to {}; --timeout-mins). {resume}",
            progress::duration_text(CANTON_POLL),
            progress::duration_text(timeout)
        ),
    ]
}

/// The Ethereum connection of a deposit wait: made on first use, and tried
/// again at most once a minute after a failure.
#[derive(Default)]
struct EthLink {
    chain: Option<Box<dyn EthChain>>,
    next_try: Option<tokio::time::Instant>,
    /// Why the last attempt failed.
    error: Option<String>,
}

impl EthLink {
    /// Connects when there is no connection and an attempt is due.
    async fn connect(&mut self, ctx: &Ctx) {
        if self.chain.is_some() {
            return;
        }
        let now = tokio::time::Instant::now();
        if self.next_try.is_some_and(|at| now < at) {
            return;
        }
        self.next_try = now.checked_add(progress::HEARTBEAT);
        match chain(ctx).await {
            Ok(connected) => {
                self.chain = Some(connected);
                self.error = None;
            }
            Err(e) => self.error = Some(progress::short_error(&e)),
        }
    }

    /// Why Ethereum is not being read, while there is no connection.
    fn note(&self) -> Option<String> {
        self.chain.is_none().then(|| {
            format!(
                "Ethereum: not connected ({})",
                self.error.as_deref().unwrap_or("not tried yet")
            )
        })
    }
}

/// Ethereum and Circle as a deposit's wait sees them: read at most once a
/// minute, for information only.
#[derive(Default)]
struct DepositWatch {
    next_look: Option<tokio::time::Instant>,
    /// Blocks on top of the deposit's block.
    depth: Option<u64>,
    circle_confirmed: bool,
    /// What could not be read at the last look.
    note: Option<String>,
}

impl DepositWatch {
    async fn look(&mut self, ctx: &Ctx, chain: Option<&dyn EthChain>, entry: &DepositEntry) {
        let now = tokio::time::Instant::now();
        if self.next_look.is_some_and(|at| now < at) {
            return;
        }
        self.next_look = now.checked_add(progress::HEARTBEAT);
        let mut notes = Vec::new();
        if let (Some(mined), Some(chain)) = (entry.mined_block, chain) {
            match chain.block_number().await {
                Ok(head) => self.depth = Some(head.saturating_sub(mined)),
                Err(e) => notes.push(format!(
                    "Ethereum: could not read ({})",
                    progress::short_error(&e)
                )),
            }
        }
        if !self.circle_confirmed
            && entry.mined_block.is_some()
            && let Some(tx) = &entry.tx_hash
        {
            match circle_confirmed(ctx, tx).await {
                Ok(yes) => self.circle_confirmed = yes,
                Err(e) => notes.push(format!(
                    "Circle: could not read ({})",
                    progress::short_error(&e)
                )),
            }
        }
        self.note = (!notes.is_empty()).then(|| notes.join(" · "));
    }
}

/// Whether Circle has confirmed (attested) the deposit `tx`.
async fn circle_confirmed(ctx: &Ctx, tx: &str) -> Result<bool> {
    let relay = ctx.relay();
    let read = circle::attestations_by_tx(relay.as_ref(), ctx.eth.name, tx);
    let attestations = tokio::time::timeout(CIRCLE_TIMEOUT, read)
        .await
        .map_err(|_| anyhow!("Circle did not answer within {}s", CIRCLE_TIMEOUT.as_secs()))??;
    Ok(!attestations.is_empty())
}

/// Where an open deposit stands: Ethereum, Circle and Canton. `waiting` is
/// false for a single look, which retries nothing.
fn deposit_state_text(
    entry: &DepositEntry,
    watch: &DepositWatch,
    pre_approval: Option<bool>,
    waiting: bool,
) -> String {
    let (first, last) = FINAL_AFTER_BLOCKS;
    let ethereum = match (entry.status, watch.depth, entry.mined_block) {
        (DepositStatus::Started | DepositStatus::Sent, _, _) => {
            "Ethereum: waiting for the deposit transaction to be mined".to_string()
        }
        (_, Some(n), _) if n >= last => "Ethereum: final".to_string(),
        (_, Some(n), _) => format!("Ethereum: {n} blocks deep (final after {first}-{last})"),
        (_, None, Some(block)) => format!("Ethereum: mined in block {block}"),
        (_, None, None) => "Ethereum: mined".to_string(),
    };
    let circle = if watch.circle_confirmed {
        "Circle: confirmed the deposit"
    } else {
        "Circle: not confirmed yet"
    };
    let canton = match (entry.status, pre_approval) {
        (DepositStatus::Attested, _) => "Canton: ready to mint",
        (_, Some(true)) => "Canton: waiting for Digital Asset to mint it",
        (_, Some(false)) => "Canton: waiting for Digital Asset to make it mintable",
        (_, None) => "Canton: waiting for Digital Asset",
    };
    let mut text = format!("{ethereum} · {circle} · {canton}");
    if let Some(note) = &watch.note {
        text.push_str(" · ");
        text.push_str(note);
        if waiting {
            text.push_str("; retrying");
        }
    }
    text
}

/// A ledger read of a deposit's Canton side that failed: its wait shows it
/// and tries again instead of ending.
#[derive(Debug)]
struct LedgerRead(String);

impl std::fmt::Display for LedgerRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "could not read the ledger ({})", self.0)
    }
}

impl std::error::Error for LedgerRead {}

fn ledger_read(e: anyhow::Error) -> anyhow::Error {
    anyhow::Error::new(LedgerRead(progress::short_error(&e)))
}

fn is_ledger_read(e: &anyhow::Error) -> bool {
    e.downcast_ref::<LedgerRead>().is_some()
}

/// What a deposit the node does not know, while its nonce is used, is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Unseen {
    /// xReserve logged it: it was mined, and its receipt shows later.
    Logged,
    /// It looks replaced for the first time, at this block.
    Suspect(u64),
    /// It still looks replaced `REPLACED_AFTER_BLOCKS` blocks later.
    Replaced,
    /// It looks so again too soon to tell.
    Undecided,
}

/// `logged`: whether xReserve's logs show the deposit (none when they could
/// not be read, which decides nothing). A node behind the others can show a
/// used nonce and no transaction for a moment; a replaced deposit shows that for good.
fn unseen_verdict(logged: Option<bool>, suspect_since: Option<u64>, head: u64) -> Unseen {
    match logged {
        Some(true) => return Unseen::Logged,
        None => return Unseen::Undecided,
        Some(false) => {}
    }
    match suspect_since {
        None => Unseen::Suspect(head),
        Some(first) if head >= first.saturating_add(REPLACED_AFTER_BLOCKS) => Unseen::Replaced,
        Some(_) => Unseen::Undecided,
    }
}

/// One look at Canton for a deposit; true when it needs nothing more.
/// `pre_approval`, when known: with it off, Digital Asset cannot mint
/// directly, so no holding from elsewhere is taken for the deposit's mint.
async fn canton_pass(
    ctx: &mut Ctx,
    id: &str,
    mint: bool,
    pre_approval: Option<bool>,
) -> Result<bool> {
    let log = DepositLog::load(&ctx.dir)?;
    let Some(entry) = log.deposits.iter().find(|d| d.id == id).cloned() else {
        return Ok(true);
    };
    if entry.status.is_terminal() {
        return Ok(true);
    }
    if !matches!(
        entry.status,
        DepositStatus::Confirmed | DepositStatus::Attested
    ) {
        return Ok(false);
    }
    let claimed: Vec<String> = log
        .deposits
        .iter()
        .filter(|d| d.id != id)
        .filter_map(|d| d.attestation_cid.clone())
        .collect();
    let used_updates: Vec<String> = log
        .deposits
        .iter()
        .filter(|d| d.id != id)
        .filter_map(|d| d.update_id.clone())
        .collect();
    let attestations = ctx
        .reader()
        .deposit_attestations()
        .await
        .map_err(ledger_read)?;
    if let Some(att) = attestation_for(&entry, &attestations, &claimed).cloned() {
        update(ctx, id, |d| {
            d.status = DepositStatus::Attested;
            d.attestation_cid = Some(att.cid.clone());
        })
        .await?;
        if !mint {
            agent_logic::out!(
                "✓ DepositAttestation {} is ready: mint it with `usdcx mint --attestation-cid {}`",
                att.cid,
                att.cid
            );
            return Ok(true);
        }
        // Gone already: the next pass looks for its mint on the ledger, or
        // for an attestation issued again for the deposit.
        return Ok(mint_one(ctx, &att).await? == MintOutcome::Done);
    }
    // Its mint since the entry was recorded: Digital Asset's direct one
    // (pre-approval, no attestation), or this agent's own mint of its
    // attestation that the log missed (made by another run, or with an
    // unclear outcome): the attestation the entry holds, else the one
    // created for its nonce.
    let amount = entry
        .amount
        .parse::<Decimal>()
        .map_err(|e| anyhow!("recorded amount: {e}"))?;
    let scan = acs::scan(
        &mut ctx.client,
        entry.ledger_offset,
        &acs::deposit_filters(),
    )
    .await
    .map_err(ledger_read)?;
    let attestation = entry.attestation_cid.clone().or_else(|| {
        entry.deposit_nonce.as_deref().and_then(|nonce| {
            acs::find_attestation_created(&scan.transactions, ctx.net, &ctx.party, nonce)
        })
    });
    let own_mint = attestation.as_deref().map(mint_command_id);
    if let Some((update_id, holding, minter)) = acs::find_mint(
        &scan.transactions,
        ctx.net,
        &ctx.party,
        amount,
        &used_updates,
        |command| {
            (command.is_empty() && pre_approval != Some(false))
                || own_mint.as_deref() == Some(command)
        },
    ) {
        update(ctx, id, |d| {
            d.status = DepositStatus::Minted;
            d.update_id = Some(update_id.clone());
            d.holding_cid = Some(holding.clone());
            if d.attestation_cid.is_none() && minter == acs::Minter::ThisAgent {
                d.attestation_cid = attestation.clone();
            }
        })
        .await?;
        match minter {
            acs::Minter::DigitalAsset => agent_logic::out!(
                "✓ DA minted {amount} USDCx directly (update {update_id}, holding {holding})"
            ),
            acs::Minter::ThisAgent => agent_logic::out!(
                "✓ Minted {amount} USDCx earlier (update {update_id}, holding {holding})"
            ),
        }
        return Ok(true);
    }
    Ok(false)
}

/// Applies `change` to one deposit entry under the log's lock.
async fn update(ctx: &Ctx, id: &str, change: impl FnOnce(&mut DepositEntry)) -> Result<()> {
    let _lock = LogLock::acquire(&ctx.dir, DEPOSITS_FILE).await?;
    let mut log = DepositLog::load(&ctx.dir)?;
    if let Some(entry) = log.get_mut(id) {
        change(entry);
        log.save(&ctx.dir)?;
    }
    Ok(())
}

/// What became of a mint.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MintOutcome {
    /// Minted (in a dry run: shown, nothing signed).
    Done,
    /// The attestation was gone already: minted by another run or an earlier
    /// attempt whose outcome was unclear, or withdrawn by Digital Asset. The
    /// deposit's next pass looks for its mint on the ledger.
    Gone,
}

/// Mints one attestation (the command id is keyed on it, so retries cannot
/// mint twice) and records it on the deposit that claimed it.
async fn mint_one(ctx: &mut Ctx, att: &DepositAttestation) -> Result<MintOutcome> {
    let expectation = OperationExpectation::UsdcxMint {
        party: ctx.party.clone(),
        network: ctx.net.name.to_string(),
        deposit_attestation_cid: att.cid.clone(),
        command_id: mint_command_id(&att.cid),
    };
    let request = PrepareTransactionRequest {
        operation: TransactionOperation::UsdcxMint as i32,
        params: Some(Params::UsdcxMint(UsdcxMintParams {
            deposit_attestation_cid: att.cid.clone(),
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
        .submit_transaction_guarded(request, &expectation, ctx.verbose, ctx.dry_run, false, opts)
        .await;
    if ctx.dry_run {
        return result.map(|_| {
            agent_logic::out!("(dry run — nothing was signed or submitted)");
            MintOutcome::Done
        });
    }
    match result {
        Ok(r) => {
            let holding = r.contract_id.clone().unwrap_or_default();
            agent_logic::out!(
                "✓ Minted {} USDCx (update {}, holding {})",
                att.amount,
                r.update_id,
                if holding.is_empty() { "-" } else { &holding }
            );
            let _lock = LogLock::acquire(&ctx.dir, DEPOSITS_FILE).await?;
            let mut log = DepositLog::load(&ctx.dir)?;
            if let Some(d) = entry_of_attestation(&mut log, att) {
                d.status = DepositStatus::Minted;
                d.attestation_cid = Some(att.cid.clone());
                d.update_id = Some(r.update_id.clone());
                d.holding_cid = Some(holding).filter(|h| !h.is_empty());
                log.save(&ctx.dir)?;
            }
            Ok(MintOutcome::Done)
        }
        Err(e) if in_doubt(&e) => Err(pending(format!(
            "the mint of {} may have committed ({e:#}); run `usdcx mint --attestation-cid {}` \
             again: it cannot mint twice",
            att.cid, att.cid
        ))),
        Err(e) => {
            let text = format!("{e:#}");
            if text.contains("INACTIVE_CONTRACTS") || text.contains("CONTRACT_NOT_FOUND") {
                let still_there = ctx
                    .reader()
                    .deposit_attestations()
                    .await?
                    .iter()
                    .any(|a| a.cid == att.cid);
                if !still_there {
                    agent_logic::out!(
                        "  {} is no longer active: it was minted already, or Digital Asset \
                         withdrew it",
                        att.cid
                    );
                    return Ok(MintOutcome::Gone);
                }
            }
            Err(e)
        }
    }
}

/// `usdcx mint`.
pub(crate) async fn mint(
    ctx: &mut Ctx,
    attestation_cid: Option<String>,
    wait: bool,
    timeout: Duration,
) -> Result<()> {
    let eth = ctx.eth;
    let agreement = ctx.reader().require_agreement(eth).await?;
    let deadline = clock::deadline_after(timeout);
    let mut progress = Progress::new(timeout);
    loop {
        let attestations = ctx.reader().deposit_attestations().await?;
        let chosen = match attestation_cid.as_deref() {
            Some(cid) => attestations.iter().find(|a| a.cid == cid),
            None if attestations.len() > 1 => bail!(
                "{} DepositAttestations are pending; choose one with --attestation-cid: {}",
                attestations.len(),
                attestations
                    .iter()
                    .map(|a| a.cid.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
            None => attestations.first(),
        };
        if let Some(att) = chosen.cloned() {
            agent_logic::out!(
                "Minting {} USDCx from DepositAttestation {}",
                att.amount,
                att.cid
            );
            ctx.confirm(false, "Mint USDCx", &att.cid).await?;
            return mint_one(ctx, &att).await.map(|_| ());
        }
        if !wait {
            if agreement.pre_approval {
                bail!("nothing to mint: pre-approval is on, so DA mints deposits directly");
            }
            bail!(
                "no DepositAttestation to mint{}",
                match attestation_cid {
                    Some(cid) => format!(
                        " ({cid} is not pending for {}: it was minted already, or Digital Asset \
                         withdrew it; `usdcx status` shows the USDCx balance)",
                        ctx.party
                    ),
                    None => String::new(),
                }
            );
        }
        progress.update(&mint_wait_text(agreement.pre_approval));
        if tokio::time::Instant::now() >= deadline {
            bail!(
                "nothing became mintable within {} — `usdcx status` shows where deposits stand",
                progress::duration_text(timeout)
            );
        }
        tokio::time::sleep(CANTON_POLL).await;
    }
}

/// What `mint --wait` waits for.
fn mint_wait_text(pre_approval: bool) -> String {
    let text = "nothing to mint yet (Circle confirms a deposit ~15-20 min after it is sent; Digital \
                Asset then makes it mintable)";
    if pre_approval {
        format!(
            "{text} · pre-approval is on: Digital Asset mints deposits directly, so usually \
             nothing appears here"
        )
    } else {
        text.to_string()
    }
}

/// `usdcx track` for deposits, after [`look_outside`] (whose findings come
/// in `looked`): moves each open deposit on from Ethereum and Canton and
/// says where it stands. Ethereum or a ledger read failing is shown and
/// tried again; it never ends the run.
pub(crate) async fn track(
    ctx: &mut Ctx,
    wait: bool,
    timeout: Duration,
    looked: Looked,
) -> Result<()> {
    let Looked {
        agreement,
        listed,
        mut link,
    } = looked;
    let open: Vec<DepositEntry> = DepositLog::load(&ctx.dir)?.open().cloned().collect();
    if open.is_empty() {
        if listed {
            agent_logic::out!("No deposits to follow: this run does not follow those listed above");
        } else {
            agent_logic::out!("No open deposits");
        }
        return Ok(());
    }
    let pre_approval = agreement.pre_approval();
    let deadline = clock::deadline_after(if wait { timeout } else { Duration::ZERO });
    // Each deposit's header once, and its own progress.
    let mut followed: Vec<(String, Progress, DepositWatch)> = Vec::new();
    loop {
        let mut still_open = 0usize;
        let entries: Vec<DepositEntry> = DepositLog::load(&ctx.dir)?.open().cloned().collect();
        let several = entries.len() > 1;
        for entry in entries {
            if !followed.iter().any(|(id, _, _)| *id == entry.id) {
                agent_logic::out!(
                    "--- deposit {} ({} USDC from {}): {}",
                    entry.id,
                    entry.amount,
                    entry.depositor,
                    entry.status.describe()
                );
                followed.push((
                    entry.id.clone(),
                    Progress::new(timeout),
                    DepositWatch::default(),
                ));
            }
            let mut notes: Vec<String> = Vec::new();
            if matches!(
                entry.status,
                DepositStatus::Started | DepositStatus::Sent | DepositStatus::Confirmed
            ) {
                link.connect(ctx).await;
                match link.chain.as_deref() {
                    Some(c) => {
                        let _lock = LogLock::acquire(&ctx.dir, DEPOSITS_FILE).await?;
                        let mut log = DepositLog::load(&ctx.dir)?;
                        if let Err(e) = advance_ethereum(ctx, c, &mut log, &entry.id).await {
                            notes.push(format!(
                                "Ethereum: could not read ({})",
                                progress::short_error(&e)
                            ));
                        }
                    }
                    None => notes.extend(link.note()),
                }
            }
            match canton_pass(ctx, &entry.id, true, pre_approval).await {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) if is_ledger_read(&e) => notes.push(e.to_string()),
                Err(e) => return Err(e),
            }
            still_open = still_open.saturating_add(1);
            let current = DepositLog::load(&ctx.dir)?
                .deposits
                .into_iter()
                .find(|d| d.id == entry.id);
            if let Some(current) = current
                && let Some((_, progress, watch)) =
                    followed.iter_mut().find(|(id, _, _)| *id == entry.id)
            {
                watch.look(ctx, link.chain.as_deref(), &current).await;
                let mut text = deposit_state_text(&current, watch, pre_approval, wait);
                for note in &notes {
                    text.push_str(" · ");
                    text.push_str(note);
                    if wait {
                        text.push_str("; retrying");
                    }
                }
                if several {
                    text = format!("deposit {} ({} USDC): {text}", current.id, current.amount);
                }
                if wait {
                    progress.update(&text);
                } else {
                    agent_logic::out!("  {text}");
                }
            }
        }
        if still_open == 0 {
            return Ok(());
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(pending(format!("{still_open} deposit(s) still open")));
        }
        tokio::time::sleep(CANTON_POLL).await;
    }
}

/// `usdcx track --eth-tx`: records a deposit sent from a wallet or from
/// Digital Asset's deposit page, by its Ethereum deposit transaction. Like a
/// deposit `usdcx track` finds by itself, it is recorded only while that is
/// safe (see [`outside_verdict`]). Otherwise this says why and records
/// nothing, also when the transaction makes several deposits to the party
/// and one of them cannot be recorded. A dry run records nothing either.
pub(crate) async fn register_wallet_deposit(ctx: &mut Ctx, tx_hash: &str) -> Result<()> {
    let chain = chain(ctx).await?;
    let hash: alloy_primitives::B256 = tx_hash
        .trim()
        .parse()
        .context("--eth-tx is not a transaction hash")?;
    let agreement = AgreementView::read(ctx).await;
    // The ledger end before Ethereum and Circle: see `outside_verdict`.
    let ledger_offset = ctx.client.get_ledger_end().await?;
    let receipt = chain
        .receipt(hash)
        .await?
        .ok_or_else(|| anyhow!("Ethereum tx {hash} is not mined yet; run this again once it is"))?;
    receipt.deposit()?;
    let ours = receipt.deposits_to(&ctx.party);
    ensure!(
        !ours.is_empty(),
        "Ethereum tx {hash} is a deposit to another Canton party, not to {}",
        ctx.party
    );
    // A node behind the deposit's block cannot tell how old it is.
    let head = chain.block_number().await?;
    let block = receipt.block_number.unwrap_or_default();
    ensure!(
        block <= head.saturating_add(2),
        "the Ethereum node's latest block ({head}) is behind this deposit's block ({block}); \
         run this again in a minute"
    );
    let depth = head.saturating_sub(block);
    let tx_nonces: Vec<String> = ours.iter().map(|d| d.intent.nonce.to_string()).collect();
    let tx_link = progress::tx_link(ctx.eth, &hash.to_string());
    let mut waiting = Waiting::default();
    let mut circle = CircleReads::new(ctx);
    // Every deposit of the transaction is decided before any is recorded.
    let mut to_record = Vec::new();
    for observed in ours {
        observed.intent.verify_for(ctx.eth, &ctx.party)?;
        let amount = units_to_decimal(observed.intent.amount)?;
        if let Some(entry) = logged(&DepositLog::load(&ctx.dir)?, observed, &tx_nonces) {
            agent_logic::out!(
                "Ethereum deposit transaction {tx_link} is already in this agent's log \
                 (deposit {}: {})",
                entry.id,
                entry.status.describe()
            );
            continue;
        }
        let (facts, attestation) = outside_facts(
            ctx,
            &agreement,
            observed,
            depth,
            &mut waiting,
            &mut circle,
            true,
        )
        .await;
        match outside_verdict(facts) {
            Outside::Follow => to_record.push((observed, amount, attestation)),
            Outside::NotFollowed { why, .. } => bail!(
                "Ethereum deposit transaction {tx_link} ({amount} USDC, sent {}) is not \
                 recorded: {}",
                ago_text(depth),
                not_followed_text(why, &agreement)
            ),
        }
    }
    for (observed, amount, attestation) in to_record {
        if ctx.dry_run {
            agent_logic::out!(
                "(dry run) would track {amount} USDC from Ethereum deposit transaction \
                 {tx_link}; nothing is recorded"
            );
            continue;
        }
        let recorded =
            record_outside(ctx, observed, &tx_nonces, ledger_offset, attestation).await?;
        if let Some(id) = recorded {
            agent_logic::out!(
                "✓ Tracking deposit {id}: {amount} USDC from Ethereum address {}",
                depositor_of(observed)
            );
            agent_logic::out!("  Ethereum deposit transaction: {tx_link}");
        }
    }
    Ok(())
}

/// A mined deposit this agent did not send, as its log keeps it. Its
/// Canton side is looked for from `ledger_offset` on.
fn outside_entry(observed: &ObservedDeposit, ledger_offset: i64) -> Result<DepositEntry> {
    Ok(DepositEntry {
        id: clock::uuid_v7()?.to_string(),
        amount: units_to_decimal(observed.intent.amount)?.to_string(),
        depositor: depositor_of(observed),
        signed_here: false,
        eth_block: observed.block_number.saturating_sub(1),
        ledger_offset,
        approve_tx: None,
        tx_hash: Some(observed.tx_hash.to_string()),
        tx_nonce: None,
        raw_tx: None,
        deposit_nonce: Some(observed.intent.nonce.to_string()),
        message_hash: Some(observed.intent.message_hash().to_string()),
        attestation_cid: None,
        update_id: None,
        holding_cid: None,
        status: DepositStatus::Confirmed,
        error: None,
        created_at: clock::now_utc(),
        mined_block: Some(observed.block_number),
        replaced_suspect_block: None,
    })
}

/// The Ethereum address a deposit came from, in lowercase 0x form.
fn depositor_of(observed: &ObservedDeposit) -> String {
    observed
        .intent
        .local_depositor_address()
        .map(lower)
        .unwrap_or_default()
}

/// The log entry that is `observed`, if any. An entry of the same
/// transaction is it unless the entry's nonce belongs to another deposit of
/// that transaction (`tx_nonces`: the nonces of its deposits to the party);
/// a nonce matching none of them is this deposit's from before a reorg.
fn logged<'a>(
    log: &'a DepositLog,
    observed: &ObservedDeposit,
    tx_nonces: &[String],
) -> Option<&'a DepositEntry> {
    let hash = observed.tx_hash.to_string();
    let nonce = observed.intent.nonce.to_string();
    log.deposits.iter().find(|d| {
        d.tx_hash.as_deref().is_some_and(|t| same_hex(t, &hash))
            && d.deposit_nonce.as_deref().is_none_or(|n| {
                same_hex(n, &nonce) || !tx_nonces.iter().any(|other| same_hex(other, n))
            })
    })
}

/// Records `observed` as a deposit to follow, unless the log has it by now,
/// and returns the new entry's id. Its mint is looked for from
/// `ledger_offset` on. `attestation` is its DepositAttestation when one was
/// waiting to be minted, so that a mint of it made elsewhere is found too.
async fn record_outside(
    ctx: &Ctx,
    observed: &ObservedDeposit,
    tx_nonces: &[String],
    ledger_offset: i64,
    attestation: Option<String>,
) -> Result<Option<String>> {
    let _lock = LogLock::acquire(&ctx.dir, DEPOSITS_FILE).await?;
    let mut log = DepositLog::load(&ctx.dir)?;
    if logged(&log, observed, tx_nonces).is_some() {
        return Ok(None);
    }
    let mut entry = outside_entry(observed, ledger_offset)?;
    entry.attestation_cid = attestation;
    let id = entry.id.clone();
    log.deposits.push(entry);
    log.save(&ctx.dir)?;
    Ok(Some(id))
}

/// The party's bridge agreement, as `usdcx track` read it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum AgreementView {
    /// There is one, with pre-approval on or off.
    Present { pre_approval: bool },
    /// There is none.
    Absent,
    /// It could not be read (why, in short).
    Unread(String),
}

impl AgreementView {
    async fn read(ctx: &mut Ctx) -> Self {
        match ctx.reader().agreement().await {
            Ok(Some(agreement)) => Self::Present {
                pre_approval: agreement.pre_approval,
            },
            Ok(None) => Self::Absent,
            Err(e) => Self::Unread(progress::short_error(&e)),
        }
    }

    fn pre_approval(&self) -> Option<bool> {
        match self {
            Self::Present { pre_approval } => Some(*pre_approval),
            Self::Absent | Self::Unread(_) => None,
        }
    }
}

/// The DepositAttestations waiting to be minted, read at most once per run.
#[derive(Default)]
enum Waiting {
    #[default]
    NotRead,
    Unreadable,
    Read(Vec<DepositAttestation>),
}

/// Circle's answers in one run: one client, one answer per transaction, and
/// [`CIRCLE_BUDGET`] for all of them.
struct CircleReads {
    relay: std::sync::Arc<dyn RelayApi>,
    network: &'static str,
    deadline: tokio::time::Instant,
    answers: Vec<(String, Option<bool>)>,
}

impl CircleReads {
    fn new(ctx: &Ctx) -> Self {
        Self {
            relay: ctx.relay(),
            network: ctx.eth.name,
            deadline: clock::deadline_after(CIRCLE_BUDGET),
            answers: Vec::new(),
        }
    }

    /// Whether Circle has confirmed deposit tx `tx`; none when it could not
    /// be read, or this run's time for Circle is spent.
    async fn confirmed(&mut self, tx: &str) -> Option<bool> {
        if let Some((_, answer)) = self.answers.iter().find(|(seen, _)| same_hex(seen, tx)) {
            return *answer;
        }
        let left = self
            .deadline
            .saturating_duration_since(tokio::time::Instant::now());
        let answer = if left.is_zero() {
            None
        } else {
            let read = circle::tx_attested(self.relay.as_ref(), self.network, tx);
            tokio::time::timeout(left.min(CIRCLE_TIMEOUT), read)
                .await
                .ok()
                .and_then(Result::ok)
        };
        self.answers.push((tx.to_string(), answer));
        answer
    }
}

/// Why a deposit this agent did not send is not followed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NotFollowed {
    /// The party has no bridge agreement, or it could not be read.
    Agreement,
    /// Circle could not be read, so whether Canton has it is not known.
    CircleUnread,
    /// Circle has confirmed it, and whether its mint waits on Canton could
    /// not be read.
    PendingUnread,
    /// Circle has confirmed it, so Canton may have it already, and no mint
    /// waits for it there.
    MaybeOnCanton,
    /// Circle has not confirmed it although it was sent over an hour ago:
    /// too unusual an answer to follow it on.
    Overdue,
}

/// What `usdcx track` does with a deposit to the party that this agent did
/// not send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Outside {
    /// Recorded and followed like the agent's own deposits.
    Follow,
    /// Not followed, for `why`; listed while it is under an hour old.
    NotFollowed { why: NotFollowed, listed: bool },
}

/// What is known of one deposit this agent did not send.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct OutsideFacts {
    /// Blocks on top of it, at the newest head seen after the ledger end
    /// was read.
    depth: u64,
    /// Whether the party has a bridge agreement.
    agreement: bool,
    /// Whether a DepositAttestation with its nonce waits to be minted; none
    /// when that could not be read.
    pending: Option<bool>,
    /// Whether Circle has confirmed it, read after the ledger end; none when
    /// Circle could not be read or was not asked.
    circle: Option<bool>,
}

/// Whether to follow a deposit this agent did not send. Following records
/// it with the ledger end read before Circle, and looks for its mint only
/// after that offset, so it is safe only while nothing of the deposit can
/// be on Canton yet, or while its mint waits there. Digital Asset mints
/// only after Circle confirms a deposit, so while Circle says it has not,
/// Canton cannot have it. That answer is trusted for a deposit under an
/// hour old (Circle confirms within about 20 minutes); without one, a
/// deposit is not followed.
fn outside_verdict(facts: OutsideFacts) -> Outside {
    let recent = facts.depth < OUTSIDE_MENTION_BLOCKS;
    let not_followed = |why| Outside::NotFollowed {
        why,
        listed: recent,
    };
    if !facts.agreement {
        return not_followed(NotFollowed::Agreement);
    }
    if facts.pending == Some(true) {
        return Outside::Follow;
    }
    match (facts.circle, facts.pending) {
        (Some(false), _) if recent => Outside::Follow,
        (Some(false), _) => not_followed(NotFollowed::Overdue),
        (None, _) => not_followed(NotFollowed::CircleUnread),
        (Some(true), None) => not_followed(NotFollowed::PendingUnread),
        (Some(true), Some(_)) => not_followed(NotFollowed::MaybeOnCanton),
    }
}

/// What [`outside_verdict`] decides on, for one deposit: whether its mint
/// waits on Canton (with that DepositAttestation's id), and, unless that
/// settles it or `ask_circle` is false, whether Circle has confirmed it.
/// Both are read after the ledger end.
async fn outside_facts(
    ctx: &mut Ctx,
    agreement: &AgreementView,
    observed: &ObservedDeposit,
    depth: u64,
    waiting: &mut Waiting,
    circle: &mut CircleReads,
    ask_circle: bool,
) -> (OutsideFacts, Option<String>) {
    let mut facts = OutsideFacts {
        depth,
        agreement: matches!(agreement, AgreementView::Present { .. }),
        pending: None,
        circle: None,
    };
    if !facts.agreement {
        return (facts, None);
    }
    if matches!(waiting, Waiting::NotRead) {
        *waiting = match ctx.reader().deposit_attestations().await {
            Ok(list) => Waiting::Read(list),
            Err(e) => {
                agent_logic::out!(
                    "Could not read the deposits waiting to be minted on Canton ({})",
                    progress::short_error(&e)
                );
                Waiting::Unreadable
            }
        };
    }
    let nonce = observed.intent.nonce.to_string();
    let attestation = match waiting {
        Waiting::Read(list) => {
            let found = list
                .iter()
                .find(|a| same_hex(&a.reference, &nonce))
                .map(|a| a.cid.clone());
            facts.pending = Some(found.is_some());
            found
        }
        Waiting::NotRead | Waiting::Unreadable => None,
    };
    if facts.pending != Some(true) && ask_circle {
        facts.circle = circle
            .confirmed(&observed.tx_hash.to_string())
            .await;
    }
    (facts, attestation)
}

/// Why a deposit this agent did not send is not followed, and what to do:
/// a clause that reads after "not followed:".
fn not_followed_text(why: NotFollowed, agreement: &AgreementView) -> String {
    match why {
        NotFollowed::Agreement => match agreement {
            AgreementView::Unread(e) => format!(
                "the party's bridge agreement could not be read ({e}), and following a deposit \
                 needs it: run `usdcx track` again"
            ),
            AgreementView::Absent | AgreementView::Present { .. } => {
                "this party has no bridge agreement with Digital Asset, which minting a deposit \
                 needs: `usdcx status` shows it, and `usdcx onboard` requests one"
                    .to_string()
            }
        },
        NotFollowed::CircleUnread => "Circle could not be read, so whether Canton has it already \
                                      is not known: run `usdcx track` again; the USDCx balance \
                                      in `usdcx status` shows it once minted"
            .to_string(),
        NotFollowed::PendingUnread => "Circle has confirmed it, and whether its mint waits on \
                                       Canton could not be read: `usdcx status` shows the USDCx \
                                       balance and any deposit waiting to be minted"
            .to_string(),
        NotFollowed::MaybeOnCanton => {
            let next = if agreement.pre_approval() == Some(true) {
                "Digital Asset mints it directly (pre-approval is on), usually within minutes of \
                 Circle; the USDCx balance in `usdcx status` shows it"
            } else {
                "once Digital Asset makes it mintable, usually within minutes of Circle, `usdcx \
                 mint --wait` mints it; the USDCx balance in `usdcx status` shows it once minted"
            };
            format!("Circle has confirmed it, so Canton may have it already: {next}")
        }
        NotFollowed::Overdue => "Circle has not confirmed it, though it was sent over an hour \
                                 ago: the USDCx balance in `usdcx status` shows it once Digital \
                                 Asset mints it"
            .to_string(),
    }
}

/// `text` as a sentence: its first letter in capitals, a full stop at the end.
fn sentence(text: &str) -> String {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => format!("{}{}.", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

/// What `usdcx track` prints about one deposit this agent did not send;
/// `summary` gives its amount, sender and age.
fn outside_lines(
    verdict: Outside,
    agreement: &AgreementView,
    dry_run: bool,
    summary: &str,
    tx_link: &str,
) -> Vec<String> {
    let tx_line = format!("  Ethereum deposit transaction: {tx_link}");
    match verdict {
        Outside::Follow if dry_run => vec![
            format!(
                "(dry run) would follow a deposit to this party that this agent did not send \
                 (from Digital Asset's deposit page or a wallet): {summary}; nothing is recorded"
            ),
            tx_line,
        ],
        Outside::Follow => vec![
            format!(
                "Found a deposit to this party that this agent did not send (from Digital \
                 Asset's deposit page or a wallet): {summary}; following it"
            ),
            tx_line,
        ],
        Outside::NotFollowed { listed: false, .. } => Vec::new(),
        Outside::NotFollowed { why, listed: true } => vec![
            format!(
                "Found a deposit to this party that this agent did not send: {summary}; not \
                 followed"
            ),
            tx_line,
            format!("  {}", sentence(&not_followed_text(why, agreement))),
        ],
    }
}

/// When a block `depth` blocks deep was made, roughly: `about 47 min ago`.
fn ago_text(depth: u64) -> String {
    let minutes = depth
        .saturating_mul(burn::ETH_BLOCK_SECS)
        .saturating_add(30)
        .checked_div(60)
        .unwrap_or(0);
    match minutes {
        0 => "less than a minute ago".to_string(),
        m if m < 90 => format!("about {m} min ago"),
        m => format!(
            "about {} h ago",
            m.saturating_add(30).checked_div(60).unwrap_or(0)
        ),
    }
}

/// What `usdcx track` learned while looking for deposits sent from
/// elsewhere, for following the open ones afterwards.
pub(crate) struct Looked {
    agreement: AgreementView,
    /// Deposits were listed that this run does not follow.
    listed: bool,
    link: EthLink,
}

/// `usdcx track`, first step: deposits to the party that this agent did not
/// send (from Digital Asset's deposit page or a wallet), found on Ethereum
/// over the last day; `skip_tx`, handled by `--eth-tx`, is left out. Each is
/// recorded and followed like the agent's own when [`outside_verdict`]
/// allows, and otherwise listed while under an hour old; lines are printed
/// as they come. An Ethereum, Circle or ledger read that fails is said and
/// ends nothing (this run does not try it again); a deposit-log error ends
/// the run.
pub(crate) async fn look_outside(ctx: &mut Ctx, skip_tx: Option<&str>) -> Result<Looked> {
    const NOT_LOOKED: &str = "so this run did not look for deposits to this party sent from \
                              elsewhere (such as Digital Asset's deposit page); run `usdcx \
                              track` again to look for them";
    let mut looked = Looked {
        agreement: AgreementView::read(ctx).await,
        listed: false,
        link: EthLink::default(),
    };
    // The ledger end before Ethereum and Circle: see `outside_verdict`.
    let ledger_offset = match ctx.client.get_ledger_end().await {
        Ok(offset) => offset,
        Err(e) => {
            agent_logic::out!(
                "Could not read the ledger ({}), {NOT_LOOKED}",
                progress::short_error(&e)
            );
            return Ok(looked);
        }
    };
    let party = ctx.party.clone();
    let link = &mut looked.link;
    let scan = tokio::time::timeout(OUTSIDE_SCAN_TIMEOUT, async {
        link.connect(ctx).await;
        let Some(chain) = link.chain.as_deref() else {
            return anyhow::Ok(None);
        };
        let head = chain.block_number().await?;
        let from = head.saturating_sub(OUTSIDE_LOOKBACK_BLOCKS);
        let (latest, found) = chain.find_deposits(None, &party, from).await?;
        Ok(Some((head.max(latest), found)))
    })
    .await;
    let (head, found) = match scan {
        Ok(Ok(Some(seen))) => seen,
        Ok(Ok(None)) => {
            let note = looked
                .link
                .note()
                .unwrap_or_else(|| "Ethereum: not connected".to_string());
            agent_logic::out!("{note}, {NOT_LOOKED}");
            return Ok(looked);
        }
        Ok(Err(e)) => {
            agent_logic::out!(
                "Ethereum: could not read ({}), {NOT_LOOKED}",
                progress::short_error(&e)
            );
            return Ok(looked);
        }
        Err(_) => {
            let waited = progress::duration_text(OUTSIDE_SCAN_TIMEOUT);
            if looked.link.chain.is_none() {
                looked.link.error = Some(format!("no answer within {waited}"));
            }
            agent_logic::out!("Ethereum: no answer within {waited}, {NOT_LOOKED}");
            return Ok(looked);
        }
    };
    let known = DepositLog::load(&ctx.dir)?;
    let nonces_of = |tx: alloy_primitives::B256| -> Vec<String> {
        found
            .iter()
            .filter(|d| d.tx_hash == tx)
            .map(|d| d.intent.nonce.to_string())
            .collect()
    };
    let mut waiting = Waiting::default();
    let mut circle = CircleReads::new(ctx);
    for observed in &found {
        let hash = observed.tx_hash.to_string();
        if skip_tx.is_some_and(|skip| same_hex(skip, &hash)) {
            continue;
        }
        let tx_nonces = nonces_of(observed.tx_hash);
        if logged(&known, observed, &tx_nonces).is_some() {
            continue;
        }
        let depth = head.saturating_sub(observed.block_number);
        let recent = depth < OUTSIDE_MENTION_BLOCKS;
        let tx_link = progress::tx_link(ctx.eth, &hash);
        let amount = units_to_decimal(observed.intent.amount)
            .map_or_else(|_| observed.intent.amount.to_string(), |a| a.to_string());
        let summary = format!(
            "{amount} USDC from Ethereum address {}, sent {}",
            depositor_of(observed),
            ago_text(depth)
        );
        if let Err(e) = observed.intent.verify_for(ctx.eth, &ctx.party) {
            if recent {
                agent_logic::out!(
                    "⚠ Found a deposit to this party that this agent did not send, not in the \
                     form this agent checks for ({}): {summary}; not followed. The USDCx balance \
                     in `usdcx status` shows whether it arrives.",
                    progress::short_error(&e)
                );
                agent_logic::out!("  Ethereum deposit transaction: {tx_link}");
                looked.listed = true;
            }
            continue;
        }
        let (facts, attestation) = outside_facts(
            ctx,
            &looked.agreement,
            observed,
            depth,
            &mut waiting,
            &mut circle,
            recent,
        )
        .await;
        let verdict = outside_verdict(facts);
        if verdict == Outside::Follow && !ctx.dry_run {
            match record_outside(ctx, observed, &tx_nonces, ledger_offset, attestation).await {
                Ok(Some(_)) => {}
                // Another run recorded it meanwhile.
                Ok(None) => continue,
                Err(e) => {
                    agent_logic::out!(
                        "Found a deposit to this party that this agent did not send: {summary}; \
                         it could not be recorded ({}), so run `usdcx track` again",
                        progress::short_error(&e)
                    );
                    agent_logic::out!("  Ethereum deposit transaction: {tx_link}");
                    looked.listed = true;
                    continue;
                }
            }
        }
        for line in outside_lines(verdict, &looked.agreement, ctx.dry_run, &summary, &tx_link) {
            agent_logic::out!("{line}");
        }
        if matches!(verdict, Outside::NotFollowed { listed: true, .. })
            || (verdict == Outside::Follow && ctx.dry_run)
        {
            looked.listed = true;
        }
    }
    Ok(looked)
}

/// `usdcx deposit --print-only`.
async fn print_instructions(
    ctx: &Ctx,
    agreement: &Agreement,
    amount: Decimal,
    from: Option<&str>,
) -> Result<()> {
    let party = ctx.party.as_str();
    let value = usdc_units(amount)?;
    let mut approve_needed = true;
    let skipped = if from.is_some() {
        "the xReserve checks and --from's balance and allowance are skipped"
    } else {
        "the xReserve checks are skipped"
    };
    match chain(ctx).await {
        Ok(chain) => {
            for warning in chain.preflight(party).await? {
                agent_logic::out!("⚠ {warning}");
            }
            if let Some(from) = from {
                let owner = parse_eth_address(from)?;
                let balance = chain.usdc_balance(owner).await?;
                ensure!(
                    balance >= value,
                    "{from} holds {} USDC; the deposit needs {amount}",
                    units_to_decimal(balance)?
                );
                approve_needed = chain.usdc_allowance(owner).await? < value;
            }
        }
        Err(e) => agent_logic::out!(
            "⚠ Ethereum could not be read ({}): {skipped}",
            progress::short_error(&e)
        ),
    }
    agent_logic::out!(
        "=== Deposit {amount} USDC from your own wallet to Canton ({}) ===",
        ctx.net.name
    );
    agent_logic::out!("  Canton party:  {party}");
    agent_logic::out!(
        "  Onboarded:     {} (preApproval {})",
        agreement.cid,
        agreement.pre_approval
    );
    agent_logic::out!(
        "  Deposit page:  {DEPOSIT_UI_URL} (connect your wallet, enter the party above)"
    );
    agent_logic::out!();
    agent_logic::out!(
        "  ⚠ Send ONLY on {} (chain id {}). The same xReserve address exists on other chains.",
        ctx.eth.eth_chain_name,
        ctx.eth.eth_chain_id
    );
    agent_logic::out!(
        "  ⚠ Do NOT transfer USDC directly to the xReserve address: a plain transfer carries no"
    );
    agent_logic::out!(
        "    Canton recipient and does not reach Canton. Use the contract calls below."
    );
    agent_logic::out!();
    let mut step = 1u8;
    if approve_needed {
        agent_logic::out!("  Step {step}: approve USDC (exact amount)");
        agent_logic::out!("    to:     {} (USDC)", ctx.eth.usdc);
        agent_logic::out!("    value:  0");
        agent_logic::out!("    data:   {}", hex0x(&approve_calldata(ctx.eth, value)));
        agent_logic::out!(
            "    = approve(spender={}, amount={value})",
            ctx.eth.xreserve
        );
        agent_logic::out!();
        step = step.saturating_add(1);
    }
    agent_logic::out!("  Step {step}: deposit into xReserve");
    agent_logic::out!("    to:     {} (xReserve)", ctx.eth.xreserve);
    agent_logic::out!("    value:  0");
    agent_logic::out!(
        "    data:   {}",
        hex0x(&deposit_calldata(ctx.eth, value, party))
    );
    agent_logic::out!(
        "    = depositToRemote(value={value}, remoteDomain={CANTON_DOMAIN}, remoteRecipient={}, \
         localToken={}, maxFee=0, hookData=<the party id as bytes>)",
        party_hash(party),
        ctx.eth.usdc
    );
    agent_logic::out!();
    agent_logic::out!(
        "  Then, once the deposit transaction is mined and before Circle confirms it (usually \
         15-20 min after sending), run `usdcx track --wait`: it finds the deposit on Ethereum \
         and follows it{}",
        if agreement.pre_approval {
            " until Digital Asset mints it directly"
        } else {
            ", then mints it"
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(amount: &str, depositor: &str, nonce: Option<&str>) -> DepositEntry {
        DepositEntry {
            id: "d1".into(),
            amount: amount.into(),
            depositor: depositor.into(),
            signed_here: true,
            eth_block: 1,
            ledger_offset: 1,
            approve_tx: None,
            tx_hash: None,
            tx_nonce: None,
            raw_tx: None,
            deposit_nonce: nonce.map(str::to_string),
            message_hash: None,
            attestation_cid: None,
            update_id: None,
            holding_cid: None,
            status: DepositStatus::Confirmed,
            error: None,
            created_at: clock::now_utc(),
            mined_block: None,
            replaced_suspect_block: None,
        }
    }

    fn att(cid: &str, amount: &str, depositor: &str, reference: &str) -> DepositAttestation {
        DepositAttestation {
            cid: cid.into(),
            amount: amount.parse().unwrap(),
            depositor: Some(depositor.into()),
            reference: reference.into(),
        }
    }

    const ME: &str = "0x1111111111111111111111111111111111111111";
    const NONCE: &str = "0xaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const OTHER_NONCE: &str = "0xbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const PARTY: &str =
        "tester::12205e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e5e";

    /// A 10 USDC deposit from `ME` to `PARTY`, the `log_index`th log of tx `tx`.
    fn observed(tx: u8, log_index: u64) -> ObservedDeposit {
        use super::super::chain::MAINNET;
        use super::super::ethaddr::{DepositIntent, b256, deposit_nonce};
        use alloy_primitives::{Address, B256, Bytes, U256};
        let tx_hash = B256::repeat_byte(tx);
        ObservedDeposit {
            tx_hash,
            block_number: 1_000_000,
            log_index,
            intent: DepositIntent {
                amount: U256::from(10_000_000u64),
                remote_domain: CANTON_DOMAIN,
                remote_token: b256(MAINNET.canton_remote_token),
                remote_recipient: party_hash(PARTY),
                local_token: addr(MAINNET.usdc),
                local_depositor: Address::repeat_byte(0x11),
                max_fee: U256::ZERO,
                nonce: deposit_nonce(tx_hash, log_index),
                hook_data: Bytes::copy_from_slice(PARTY.as_bytes()),
            },
        }
    }

    fn facts(depth: u64, pending: Option<bool>, circle: Option<bool>) -> OutsideFacts {
        OutsideFacts {
            depth,
            agreement: true,
            pending,
            circle,
        }
    }

    #[test]
    fn outside_deposits_are_followed_while_canton_cannot_have_them_or_their_mint_waits() {
        let follow = Outside::Follow;
        let not = |why, listed| Outside::NotFollowed { why, listed };
        // Circle has not confirmed it: Canton cannot have it. Trusted for a
        // deposit under an hour old.
        assert_eq!(outside_verdict(facts(0, Some(false), Some(false))), follow);
        assert_eq!(outside_verdict(facts(299, None, Some(false))), follow);
        assert_eq!(
            outside_verdict(facts(300, Some(false), Some(false))),
            not(NotFollowed::Overdue, false)
        );
        // Circle has: Canton may have it, unless its mint waits there.
        assert_eq!(
            outside_verdict(facts(80, Some(false), Some(true))),
            not(NotFollowed::MaybeOnCanton, true)
        );
        assert_eq!(
            outside_verdict(facts(80, None, Some(true))),
            not(NotFollowed::PendingUnread, true)
        );
        // A mint waiting on Canton is followed at any age, whatever Circle says.
        assert_eq!(outside_verdict(facts(80, Some(true), Some(true))), follow);
        assert_eq!(outside_verdict(facts(7_000, Some(true), None)), follow);
        // Without Circle's answer, never followed, however fresh.
        assert_eq!(
            outside_verdict(facts(0, Some(false), None)),
            not(NotFollowed::CircleUnread, true)
        );
        // Listed only while under an hour old.
        assert_eq!(
            outside_verdict(facts(299, Some(false), Some(true))),
            not(NotFollowed::MaybeOnCanton, true)
        );
        assert_eq!(
            outside_verdict(facts(300, Some(false), Some(true))),
            not(NotFollowed::MaybeOnCanton, false)
        );
        // Without a bridge agreement, never followed.
        let no_agreement = OutsideFacts {
            agreement: false,
            ..facts(0, Some(true), Some(false))
        };
        assert_eq!(
            outside_verdict(no_agreement),
            not(NotFollowed::Agreement, true)
        );
    }

    #[test]
    fn listed_deposits_say_why_they_are_not_followed_and_what_to_do() {
        let on = AgreementView::Present { pre_approval: true };
        let off = AgreementView::Present {
            pre_approval: false,
        };
        let absent = AgreementView::Absent;
        let unread = AgreementView::Unread("timeout".into());
        let summary = "10 USDC from Ethereum address 0x1111, sent about 15 min ago";
        let link = "https://etherscan.io/tx/0xabc";
        let lines = |verdict: Outside, agreement: &AgreementView, dry: bool| {
            outside_lines(verdict, agreement, dry, summary, link)
        };
        let follow = lines(Outside::Follow, &on, false);
        assert!(follow[0].contains(summary), "{follow:?}");
        assert!(follow[0].ends_with("; following it"), "{follow:?}");
        assert_eq!(follow[1], format!("  Ethereum deposit transaction: {link}"));
        let dry = lines(Outside::Follow, &on, true);
        assert!(dry[0].starts_with("(dry run) would follow"), "{dry:?}");
        assert!(dry[0].ends_with("nothing is recorded"), "{dry:?}");
        let hidden = Outside::NotFollowed {
            why: NotFollowed::MaybeOnCanton,
            listed: false,
        };
        assert!(lines(hidden, &on, false).is_empty());
        // A listed one never says this run follows or mints it, nor promises
        // that a later run will.
        for (why, agreement) in [
            (NotFollowed::MaybeOnCanton, &on),
            (NotFollowed::MaybeOnCanton, &off),
            (NotFollowed::CircleUnread, &on),
            (NotFollowed::PendingUnread, &off),
            (NotFollowed::Overdue, &off),
            (NotFollowed::Agreement, &absent),
            (NotFollowed::Agreement, &unread),
        ] {
            let listed = Outside::NotFollowed { why, listed: true };
            let text = lines(listed, agreement, false);
            assert_eq!(text.len(), 3, "{text:?}");
            assert!(text[0].ends_with("; not followed"), "{text:?}");
            assert!(
                text[2].starts_with("  ") && text[2].ends_with('.'),
                "{text:?}"
            );
            assert!(!text[2].contains("following it"), "{text:?}");
            assert!(!text[2].contains("to follow it"), "{text:?}");
        }
        let text = not_followed_text;
        let on_text = text(NotFollowed::MaybeOnCanton, &on);
        assert!(on_text.starts_with("Circle has confirmed it"), "{on_text}");
        assert!(
            on_text.contains("mints it directly (pre-approval is on)"),
            "{on_text}"
        );
        let off_text = text(NotFollowed::MaybeOnCanton, &off);
        assert!(
            off_text.contains("`usdcx mint --wait` mints it"),
            "{off_text}"
        );
        assert!(text(NotFollowed::CircleUnread, &on).starts_with("Circle could not be read"));
        assert!(text(NotFollowed::Overdue, &off).starts_with("Circle has not confirmed it"));
        // An unread attestation list never claims that nothing waits.
        let unread_pending = text(NotFollowed::PendingUnread, &off);
        assert!(
            unread_pending.contains("whether its mint waits on Canton could not be read"),
            "{unread_pending}"
        );
        assert!(text(NotFollowed::Agreement, &absent).contains("no bridge agreement"));
        assert!(text(NotFollowed::Agreement, &unread).contains("could not be read (timeout)"));
        assert_eq!(sentence("whether it waits"), "Whether it waits.");
        assert_eq!(sentence(""), "");
    }

    #[test]
    fn ago_reads_in_minutes_then_hours() {
        assert_eq!(ago_text(0), "less than a minute ago");
        assert_eq!(ago_text(2), "less than a minute ago");
        assert_eq!(ago_text(3), "about 1 min ago");
        assert_eq!(ago_text(235), "about 47 min ago");
        assert_eq!(ago_text(445), "about 89 min ago");
        assert_eq!(ago_text(450), "about 2 h ago");
        assert_eq!(ago_text(7_200), "about 24 h ago");
        assert!(ago_text(u64::MAX).starts_with("about "));
    }

    #[test]
    fn an_outside_deposit_is_recorded_as_mined_and_not_signed_here() {
        let seen = observed(0x9d, 2);
        let e = outside_entry(&seen, 7).unwrap();
        assert_eq!(e.amount, "10");
        assert_eq!(e.depositor, ME);
        assert!(!e.signed_here);
        assert_eq!(e.status, DepositStatus::Confirmed);
        assert_eq!(e.ledger_offset, 7);
        assert_eq!(e.mined_block, Some(1_000_000));
        assert_eq!(e.eth_block, 999_999);
        assert_eq!(e.tx_hash, Some(seen.tx_hash.to_string()));
        assert_eq!(e.deposit_nonce, Some(seen.intent.nonce.to_string()));
        assert!(e.raw_tx.is_none() && e.tx_nonce.is_none() && e.approve_tx.is_none());
    }

    #[test]
    fn a_deposit_is_known_by_its_transaction_and_nonce() {
        let nonces = |list: &[&ObservedDeposit]| -> Vec<String> {
            list.iter().map(|d| d.intent.nonce.to_string()).collect()
        };
        let seen = observed(0x9d, 2);
        let mut log = DepositLog::default();
        assert!(logged(&log, &seen, &nonces(&[&seen])).is_none());
        log.deposits.push(outside_entry(&seen, 7).unwrap());
        assert!(logged(&log, &seen, &nonces(&[&seen])).is_some());
        // Another deposit of the same transaction is not that entry.
        let other = observed(0x9d, 3);
        assert!(logged(&log, &other, &nonces(&[&seen, &other])).is_none());
        let elsewhere = observed(0x9e, 2);
        assert!(logged(&log, &elsewhere, &nonces(&[&elsewhere])).is_none());
        // A reorg moved it to another log index, so another nonce: the entry
        // with the old one is still this deposit.
        let moved = observed(0x9d, 5);
        assert!(logged(&log, &moved, &nonces(&[&moved])).is_some());
        // The agent's own deposit before its receipt is read has no nonce:
        // its transaction alone decides, in any case.
        let mut own = entry("10", ME, None);
        own.tx_hash = Some(format!("0x{}", "AB".repeat(32)));
        log.deposits.push(own);
        let mine = observed(0xab, 0);
        assert!(logged(&log, &mine, &nonces(&[&mine])).is_some());
    }

    #[test]
    fn a_mint_finds_its_deposit_by_claim_then_by_nonce() {
        let named = |id: &str, nonce: &str, status: DepositStatus, cid: Option<&str>| {
            let mut e = entry("10", ME, Some(nonce));
            e.id = id.into();
            e.status = status;
            e.attestation_cid = cid.map(str::to_string);
            e
        };
        let mut log = DepositLog {
            deposits: vec![
                named("done", NONCE, DepositStatus::Minted, None),
                named("claimed", OTHER_NONCE, DepositStatus::Attested, Some("c1")),
                named("by-nonce", NONCE, DepositStatus::Confirmed, None),
            ],
        };
        let found = |log: &mut DepositLog, cid: &str, reference: &str| {
            entry_of_attestation(log, &att(cid, "10", ME, reference)).map(|e| e.id.clone())
        };
        assert_eq!(found(&mut log, "c1", NONCE).as_deref(), Some("claimed"));
        // Minted with `usdcx mint` before a `usdcx track` pass claimed it: the
        // open entry whose nonce is its reference, never a finished one.
        assert_eq!(found(&mut log, "c2", NONCE).as_deref(), Some("by-nonce"));
        assert_eq!(found(&mut log, "c3", "0xcc"), None);
    }

    #[test]
    fn an_attestation_is_matched_by_nonce_first() {
        let e = entry("10", ME, Some(NONCE));
        let list = vec![att("c1", "10", ME, OTHER_NONCE), att("c2", "10", ME, NONCE)];
        assert_eq!(attestation_for(&e, &list, &[]).unwrap().cid, "c2");
        // Claimed by another deposit: never ours.
        assert!(attestation_for(&e, &list, &["c2".into()]).is_none());
    }

    #[test]
    fn without_a_nonce_match_only_one_unambiguous_candidate_counts() {
        let e = entry("10", ME, None);
        // Another deposit's nonce in the reference: never ours.
        assert!(attestation_for(&e, &[att("c1", "10", ME, OTHER_NONCE)], &[]).is_none());
        assert_eq!(
            attestation_for(&e, &[att("c1", "10", ME, "")], &[])
                .unwrap()
                .cid,
            "c1"
        );
        // Two candidates: ambiguous.
        assert!(
            attestation_for(&e, &[att("c1", "10", ME, ""), att("c2", "10", ME, "")], &[]).is_none()
        );
        // Wrong amount or depositor.
        assert!(attestation_for(&e, &[att("c1", "11", ME, "")], &[]).is_none());
        assert!(
            attestation_for(
                &e,
                &[att(
                    "c1",
                    "10",
                    "0x2222222222222222222222222222222222222222",
                    ""
                )],
                &[]
            )
            .is_none()
        );
    }

    #[test]
    fn a_mined_deposit_says_what_happens_next_in_each_mode() {
        let limit = Duration::from_secs(45 * 60);
        let mint = deposit_next_lines(true, false, limit);
        assert_eq!(mint.first().unwrap(), "What happens next:");
        assert!(
            mint.iter()
                .any(|l| l.contains("64-95 blocks, about 13-19 min"))
        );
        assert!(mint.iter().any(|l| l.contains("this command mints it")));
        assert!(
            mint.iter()
                .any(|l| l.contains("checking every 30s, for up to 45m"))
        );
        assert!(
            mint.iter()
                .any(|l| l.contains("`usdcx track --wait` picks it up again"))
        );
        // --no-mint: resuming must not mint it.
        let later = deposit_next_lines(false, false, limit);
        assert!(
            later
                .iter()
                .any(|l| l.contains("mint it with `usdcx mint`"))
        );
        assert!(later.iter().all(|l| !l.contains("track --wait")));
        assert!(
            later
                .iter()
                .any(|l| l.contains("`usdcx mint --wait` mints it once it is mintable"))
        );
        let direct = deposit_next_lines(true, true, limit);
        assert!(
            direct
                .iter()
                .any(|l| l.contains("mints the USDCx to the party directly"))
        );
        assert_eq!(
            mining_line("approve"),
            "  Waiting for the approve transaction to be mined (usually under a minute, up to 10m) …"
        );
    }

    #[test]
    fn a_deposits_state_reads_ethereum_circle_and_canton() {
        let mut e = entry("10", ME, Some(NONCE));
        e.mined_block = Some(1_000);
        let mut w = DepositWatch::default();
        assert_eq!(
            deposit_state_text(&e, &w, Some(false), true),
            "Ethereum: mined in block 1000 · Circle: not confirmed yet · Canton: waiting for Digital Asset to make it mintable"
        );
        w.depth = Some(31);
        assert!(
            deposit_state_text(&e, &w, Some(true), true)
                .starts_with("Ethereum: 31 blocks deep (final after 64-95)")
        );
        assert!(
            deposit_state_text(&e, &w, Some(true), true)
                .ends_with("Canton: waiting for Digital Asset to mint it")
        );
        // Not "final" before 95 blocks: a block can need up to 95 to be final.
        w.depth = Some(70);
        assert!(deposit_state_text(&e, &w, None, true).starts_with("Ethereum: 70 blocks deep"));
        w.depth = Some(95);
        w.circle_confirmed = true;
        w.note = Some("Circle: could not read (x)".into());
        assert_eq!(
            deposit_state_text(&e, &w, None, true),
            "Ethereum: final · Circle: confirmed the deposit · Canton: waiting for Digital Asset · Circle: could not read (x); retrying"
        );
        // A single look promises no retry.
        assert!(!deposit_state_text(&e, &w, None, false).contains("retrying"));
        e.status = DepositStatus::Sent;
        assert!(
            deposit_state_text(&e, &DepositWatch::default(), None, true)
                .starts_with("Ethereum: waiting for the deposit transaction to be mined")
        );
        assert!(mint_wait_text(true).contains("pre-approval is on"));
        assert!(!mint_wait_text(false).contains("pre-approval"));
    }

    #[test]
    fn a_deposit_is_called_replaced_only_when_it_stays_so() {
        // xReserve logged it: mined, whatever the node says.
        assert_eq!(unseen_verdict(Some(true), Some(100), 500), Unseen::Logged);
        // First look: only suspected, at this block.
        assert_eq!(unseen_verdict(Some(false), None, 100), Unseen::Suspect(100));
        // Logs that could not be read decide nothing.
        assert_eq!(unseen_verdict(None, None, 100), Unseen::Undecided);
        // Too soon to tell, then replaced.
        assert_eq!(
            unseen_verdict(Some(false), Some(100), 111),
            Unseen::Undecided
        );
        assert_eq!(
            unseen_verdict(Some(false), Some(100), 112),
            Unseen::Replaced
        );
        assert_eq!(unseen_verdict(None, Some(100), 112), Unseen::Undecided);
    }

    #[test]
    fn a_failed_canton_read_is_told_apart_from_other_errors() {
        let read = ledger_read(anyhow!("unavailable"));
        assert!(is_ledger_read(&read));
        assert_eq!(read.to_string(), "could not read the ledger (unavailable)");
        assert!(!is_ledger_read(&anyhow!("mint refused")));
        assert!(!is_ledger_read(&pending("x")));
    }

    #[test]
    fn a_signed_deposit_stays_within_the_gas_shown() {
        use super::super::eth::{FeeCaps, parse_private_key, sign_checked};
        let key = parse_private_key(&hex::encode(alloy_primitives::keccak256(b"gas budget"))).unwrap();
        let caps = FeeCaps { max_fee: 1_000, priority: 1_000 };
        let signed = |max_fee: u128| {
            let tx = alloy_consensus::TxEip1559 {
                chain_id: 1,
                gas_limit: 100_000,
                max_fee_per_gas: max_fee,
                to: alloy_primitives::Address::repeat_byte(0x33).into(),
                ..Default::default()
            };
            sign_checked(&key, tx, &caps).unwrap()
        };
        let shown = U256::from(100_000u64 * 10);
        assert!(within_gas_budget(signed(30), shown, U256::ZERO).is_ok());
        let err = within_gas_budget(signed(31), shown, U256::ZERO).unwrap_err();
        assert!(format!("{err:#}").contains("above 3x"), "{err:#}");
        assert!(within_gas_budget(signed(1), U256::ZERO, U256::ZERO).is_err());
        // The approval's gas counts against the same budget as the deposit's
        let approve = signed(20).max_cost;
        assert!(within_gas_budget(signed(10), shown, approve).is_ok());
        assert!(within_gas_budget(signed(11), shown, approve).is_err());
    }
}
