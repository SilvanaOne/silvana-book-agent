//! The expectation of a ledger-service record, rebuilt from the agent's request it carries.
//!
//! A ledger-service capture keeps the request, not what the agent expected. The agent builds
//! its expectation at each call site from its own intent, mostly from the same values it puts
//! in the request's params; this mirrors those call sites, one operation type at a time. The
//! network gives the DSO party (from the synchronizer) and the USDCx network name, as an agent
//! of that network has them.
//!
//! Where the agent's expectation needs terms the request does not carry (a settlement proposal
//! or recorded DvP terms fetched earlier, a party the agent pins in its configuration, the
//! controller command of a directed operation), nothing is guessed: the record is
//! [`Rebuilt::NotRebuilt`], and only its hash, structure and packages are checked.

use orderbook_proto::ledger::multi_call_op::Op as MultiCallOp;
use orderbook_proto::ledger::prepare_transaction_request::Params as LedgerParams;
use orderbook_proto::ledger::{
    ExecuteMultiCallParams, PrepareTransactionRequest, TransactionOperation,
};
use orderbook_proto::rfqv2::prepare_atomic_transaction_request::Params as AtomicParams;
use orderbook_proto::rfqv2::{AtomicDvpSettleParams, PrepareAtomicTransactionRequest};
use tx_verifier::usdcx::{
    burn_command_id, mint_command_id, onboard_command_id, reclaim_command_id,
};
use tx_verifier::{BatchPayTarget, ExpectedFee, OperationExpectation as E};

use crate::Network;
use crate::input::{Request, RequestField};

/// The Canton command id prefix of an operation a controller directs (agent-control's
/// `CANTON_COMMAND_PREFIX`).
pub const DIRECTED_PREFIX: &str = "ctl-";

/// What the rebuild knows besides the request.
#[derive(Clone, Debug)]
pub struct Context<'a> {
    /// The party the transaction was prepared for.
    pub party: &'a str,
    /// The record's Canton command id.
    pub command_id: &'a str,
    pub network: Network,
    /// The DSO party of the network's synchronizer.
    pub dso: Option<String>,
}

/// A rebuilt expectation, or why there is none.
#[derive(Clone, Debug)]
pub enum Rebuilt {
    Rebuilt {
        expectation: E,
        /// What the rebuilt expectation leaves unset that an agent may set.
        notes: Vec<String>,
    },
    NotRebuilt {
        /// The operation type (`AcceptDvp`), or the capture's own name when it names no type
        /// this release knows.
        operation: String,
        /// An expectation of the type with only its party set, for the structural and package
        /// checks, which read nothing else; `None` when the type is not known.
        shape: Option<E>,
        reason: String,
    },
}

/// Why the DvP types are not rebuilt.
const DVP_TERMS: &str = "its DvP terms come from the settlement proposal the agent fetched and recorded; \
     the request carries only the proposal id and contract ids";

/// Why a directed operation without its command id in the params is not rebuilt.
const DIRECTED: &str = "a controller directs it, and its expected command id comes from the controller \
     command, which the capture leaves out";

/// The expectation the agent builds for `request`; `label` is the capture's operation type,
/// used when the request is missing or unreadable.
pub fn rebuild(request: &RequestField, label: Option<&str>, ctx: &Context<'_>) -> Rebuilt {
    match request {
        RequestField::Decoded(Request::Ledger(request)) => ledger(request, ctx),
        RequestField::Decoded(Request::Atomic(request)) => atomic(request, ctx),
        RequestField::Absent => from_label(label, ctx.party, "the record carries no request"),
        RequestField::Unreadable(why) => from_label(label, ctx.party, why),
    }
}

/// The operation type a capture's operation name gives (`TRANSFER_CC`, with or without its
/// `TRANSACTION_OPERATION_` prefix, or an atomic request's params case such as `RETIRE_VENUE`).
/// A multicall is `ExecuteMulticall`, whose checks cover a batch payment's packages and nodes.
pub fn type_of_label(label: &str) -> Option<&'static str> {
    let label = label.trim();
    let label = label
        .strip_prefix("TRANSACTION_OPERATION_")
        .unwrap_or(label);
    Some(match label {
        "PAY_DVP_FEE" | "PAY_ALLOC_FEE" => "PayFee",
        "PROPOSE_DVP" => "ProposeDvp",
        "ACCEPT_DVP" => "AcceptDvp",
        "ALLOCATE" => "Allocate",
        "TRANSFER_CC" => "TransferCc",
        "REQUEST_PREAPPROVAL" => "RequestPreapproval",
        "REQUEST_RECURRING_PREPAID" => "RequestRecurringPrepaid",
        "REQUEST_RECURRING_PAYASYOUGO" => "RequestRecurringPayasyougo",
        "REQUEST_USER_SERVICE" => "RequestUserService",
        "TRANSFER_CIP56" => "TransferCip56",
        "ACCEPT_CIP56" => "AcceptCip56",
        "SPLIT_CC" => "SplitCc",
        "EXECUTE_MULTICALL" => "ExecuteMulticall",
        "PREPAY_TRAFFIC" => "PrepayTraffic",
        "CANCEL_DVP_PROPOSAL" => "CancelDvpProposal",
        "REJECT_DVP_PROPOSAL" => "RejectDvpProposal",
        "USDCX_REQUEST_AGREEMENT" => "UsdcxRequestAgreement",
        "USDCX_MINT" => "UsdcxMint",
        "USDCX_BURN" => "UsdcxBurn",
        "USDCX_RECLAIM_HOLDING" => "UsdcxReclaimHolding",
        "USDCX_UPDATE_PRE_APPROVAL" => "UsdcxUpdatePreApproval",
        "USDCX_TERMINATE_AGREEMENT" => "UsdcxTerminateAgreement",
        "ATOMIC_DVP_SETTLE" => "AtomicDvpSettle",
        "ISSUE_TICKETS" => "IssueTickets",
        "SPLIT_HOLDINGS" => "SplitHoldings",
        "CREATE_ATOMIC_DVP_VENUE" => "CreateAtomicDvpVenue",
        "UPDATE_VENUE_KEY" => "UpdateVenueKey",
        "RETIRE_VENUE" => "RetireVenue",
        "CANCEL_TICKETS" => "CancelTickets",
        _ => return None,
    })
}

/// The operation type name a ledger service gives `request` in its capture: the
/// `TransactionOperation` name without its prefix, or the atomic params case.
pub fn operation_label(request: &Request) -> Option<String> {
    match request {
        Request::Ledger(r) => TransactionOperation::try_from(r.operation).ok().map(|op| {
            let name = op.as_str_name();
            name.strip_prefix("TRANSACTION_OPERATION_")
                .unwrap_or(name)
                .to_string()
        }),
        Request::Atomic(r) => r.params.as_ref().map(|p| {
            match p {
                AtomicParams::AtomicDvpSettle(_) => "ATOMIC_DVP_SETTLE",
                AtomicParams::IssueTickets(_) => "ISSUE_TICKETS",
                AtomicParams::SplitHoldings(_) => "SPLIT_HOLDINGS",
                AtomicParams::CreateAtomicDvpVenue(_) => "CREATE_ATOMIC_DVP_VENUE",
                AtomicParams::UpdateVenueKey(_) => "UPDATE_VENUE_KEY",
                AtomicParams::RetireVenue(_) => "RETIRE_VENUE",
                AtomicParams::CancelTickets(_) => "CANCEL_TICKETS",
            }
            .to_string()
        }),
    }
}

/// Every operation type name, as `OperationExpectation::name` gives it.
pub const OPERATION_TYPES: [&str; 30] = [
    "PayFee",
    "ProposeDvp",
    "AcceptDvp",
    "Allocate",
    "CancelDvpProposal",
    "RejectDvpProposal",
    "TransferCc",
    "PrepayTraffic",
    "RequestPreapproval",
    "RequestRecurringPrepaid",
    "RequestRecurringPayasyougo",
    "RequestUserService",
    "TransferCip56",
    "AcceptCip56",
    "SplitCc",
    "ExecuteMulticall",
    "BatchPayCc",
    "AtomicDvpSettle",
    "IssueTickets",
    "SplitHoldings",
    "CreateAtomicDvpVenue",
    "UpdateVenueKey",
    "RetireVenue",
    "CancelTickets",
    "UsdcxRequestAgreement",
    "UsdcxMint",
    "UsdcxBurn",
    "UsdcxReclaimHolding",
    "UsdcxUpdatePreApproval",
    "UsdcxTerminateAgreement",
];

/// An expectation of operation type `name` with only its submitting `party` set: what the
/// structural checks and the package pass read (the type and its party), and nothing more.
/// Never used for the field checks.
pub fn shape_of(name: &str, party: &str) -> Option<E> {
    let p = || party.to_string();
    let s = String::new;
    Some(match name {
        "PayFee" => E::PayFee {
            sender_party: p(),
            fee_party: s(),
            proposal_id: s(),
            fee_type: s(),
        },
        "ProposeDvp" => E::ProposeDvp {
            proposer: p(),
            counterparty: s(),
            proposal_id: s(),
            synchronizer_id: s(),
            terms: None,
        },
        "AcceptDvp" => E::AcceptDvp {
            acceptor: p(),
            proposal_id: s(),
            dvp_proposal_cid: s(),
            expected_delivery_amount: s(),
            expected_payment_amount: s(),
            expected_delivery_instrument_id: s(),
            expected_delivery_instrument_admin: s(),
            expected_payment_instrument_id: s(),
            expected_payment_instrument_admin: s(),
            terms: None,
        },
        "Allocate" => E::Allocate {
            party: p(),
            proposal_id: s(),
            dvp_cid: s(),
            terms: None,
            settlement_operator: None,
        },
        "CancelDvpProposal" => E::CancelDvpProposal {
            party: p(),
            dvp_proposal_cid: s(),
        },
        "RejectDvpProposal" => E::RejectDvpProposal {
            party: p(),
            dvp_proposal_cid: s(),
        },
        "TransferCc" => E::TransferCc {
            sender_party: p(),
            receiver_party: s(),
            amount: s(),
            command_id: s(),
            dso_party: None,
        },
        "PrepayTraffic" => E::PrepayTraffic {
            sender_party: p(),
            amount: s(),
            command_id: s(),
            receiver_party: None,
            dso_party: None,
        },
        "RequestPreapproval" => E::RequestPreapproval {
            party: p(),
            operator: None,
            instrument_admin: None,
        },
        "RequestRecurringPrepaid" => E::RequestRecurringPrepaid {
            party: p(),
            app_party: s(),
            amount: s(),
            limit: None,
            locked_amount: None,
            lock_days: None,
        },
        "RequestRecurringPayasyougo" => E::RequestRecurringPayasyougo {
            party: p(),
            app_party: s(),
            amount: s(),
        },
        "RequestUserService" => E::RequestUserService { party: p() },
        "TransferCip56" => E::TransferCip56 {
            sender_party: p(),
            receiver_party: s(),
            instrument_id: s(),
            instrument_admin: s(),
            amount: s(),
            command_id: None,
            input_holding_cids: Vec::new(),
        },
        "AcceptCip56" => E::AcceptCip56 {
            receiver_party: p(),
            contract_id: s(),
        },
        "SplitCc" => E::SplitCc {
            party: p(),
            output_amounts: Vec::new(),
            amulet_cids: Vec::new(),
            dso_party: None,
        },
        "ExecuteMulticall" => E::ExecuteMulticall {
            party: p(),
            op_count: 0,
            terms: None,
            calls: Vec::new(),
            holding_cids: Vec::new(),
            settlement_operator: None,
        },
        "BatchPayCc" => E::BatchPayCc {
            party: p(),
            targets: Vec::new(),
            holding_cids: Vec::new(),
            dso_party: None,
        },
        "AtomicDvpSettle" => E::AtomicDvpSettle {
            user_party: p(),
            venue_cid: s(),
            template_id: s(),
            quote_id: s(),
            ticket_id: s(),
            ticket_cid: None,
            side: s(),
            base_amount: s(),
            quote_amount: s(),
            lp_party: s(),
            base_instrument_id: s(),
            base_instrument_admin: s(),
            quote_instrument_id: s(),
            quote_instrument_admin: s(),
            valid_until_micros: 0,
            lp_input_holding_cids: Vec::new(),
            user_input_holding_cids: Vec::new(),
            expected_fees: Vec::new(),
            fee_party: None,
        },
        "IssueTickets" => E::IssueTickets {
            lp_party: p(),
            ticket_count: 0,
        },
        "SplitHoldings" => E::SplitHoldings {
            lp_party: p(),
            instrument_id: s(),
            split_count: 0,
            input_cids: Vec::new(),
        },
        "CreateAtomicDvpVenue" => E::CreateAtomicDvpVenue {
            lp_party: p(),
            pair_name: s(),
            quote_public_key_spki_hex: s(),
        },
        "UpdateVenueKey" => E::UpdateVenueKey {
            lp_party: p(),
            venue_cid: s(),
            new_key_spki_hex: s(),
        },
        "RetireVenue" => E::RetireVenue {
            lp_party: p(),
            venue_cid: s(),
        },
        "CancelTickets" => E::CancelTickets {
            lp_party: p(),
            ticket_count: 0,
        },
        "UsdcxRequestAgreement" => E::UsdcxRequestAgreement {
            party: p(),
            network: s(),
            pre_approval: false,
            command_id: s(),
        },
        "UsdcxMint" => E::UsdcxMint {
            party: p(),
            network: s(),
            deposit_attestation_cid: s(),
            command_id: s(),
        },
        "UsdcxBurn" => E::UsdcxBurn {
            party: p(),
            network: s(),
            amount: s(),
            destination_recipient: s(),
            request_id: s(),
            command_id: s(),
        },
        "UsdcxReclaimHolding" => E::UsdcxReclaimHolding {
            party: p(),
            network: s(),
            revoked_withdraw_attestation_cid: s(),
            command_id: s(),
        },
        "UsdcxUpdatePreApproval" => E::UsdcxUpdatePreApproval {
            party: p(),
            network: s(),
            pre_approval: false,
        },
        "UsdcxTerminateAgreement" => E::UsdcxTerminateAgreement {
            party: p(),
            network: s(),
            reason: s(),
        },
        _ => return None,
    })
}

fn from_label(label: Option<&str>, party: &str, why: &str) -> Rebuilt {
    let name = label.and_then(type_of_label);
    Rebuilt::NotRebuilt {
        operation: name.or(label).unwrap_or("(unknown)").to_string(),
        shape: name.and_then(|name| shape_of(name, party)),
        reason: why.to_string(),
    }
}

fn not_rebuilt(name: &'static str, ctx: &Context<'_>, reason: impl Into<String>) -> Rebuilt {
    Rebuilt::NotRebuilt {
        operation: name.to_string(),
        shape: shape_of(name, ctx.party),
        reason: reason.into(),
    }
}

fn rebuilt(expectation: E) -> Rebuilt {
    Rebuilt::Rebuilt {
        expectation,
        notes: Vec::new(),
    }
}

/// A party as the agent names it in an expectation: `None` when blank.
fn named(party: &str) -> Option<String> {
    let party = party.trim();
    (!party.is_empty()).then(|| party.to_string())
}

fn directed(ctx: &Context<'_>) -> bool {
    ctx.command_id.starts_with(DIRECTED_PREFIX)
}

/// The USDCx network name of `ctx`: only MainNet and TestNet have one.
fn usdcx(name: &'static str, ctx: &Context<'_>, build: impl FnOnce(String) -> E) -> Rebuilt {
    match ctx.network {
        Network::Mainnet | Network::Testnet => rebuilt(build(ctx.network.name().to_string())),
        Network::Devnet | Network::Local => not_rebuilt(
            name,
            ctx,
            format!(
                "USDCx runs on mainnet and testnet only, and this record's network is {}",
                ctx.network.name()
            ),
        ),
    }
}

fn ledger(request: &PrepareTransactionRequest, ctx: &Context<'_>) -> Rebuilt {
    use LedgerParams as P;
    let Some(params) = request.params.as_ref() else {
        let label = TransactionOperation::try_from(request.operation)
            .ok()
            .map(|op| op.as_str_name());
        return from_label(label, ctx.party, "the request has no params");
    };
    let party = ctx.party.to_string();
    match params {
        P::PayFee(_) => not_rebuilt(
            "PayFee",
            ctx,
            "no server builds PayFee transactions any more (the verifier refuses them unverified), and its fee \
             party is the agent's own setting",
        ),
        P::ProposeDvp(_) => not_rebuilt(
            "ProposeDvp",
            ctx,
            "its counterparty and DvP terms come from the settlement proposal the agent fetched; the request \
             carries only the proposal id",
        ),
        P::AcceptDvp(_) => not_rebuilt("AcceptDvp", ctx, DVP_TERMS),
        P::Allocate(_) => not_rebuilt(
            "Allocate",
            ctx,
            "its DvP terms come from the proposal the agent recorded, and its settlement operator from the \
             agent's configuration; the request carries only the proposal id and contract id",
        ),
        P::TransferCc(p) => rebuilt(E::TransferCc {
            sender_party: party,
            receiver_party: p.receiver_party.clone(),
            amount: p.amount.clone(),
            command_id: p.command_id.clone(),
            dso_party: ctx.dso.clone(),
        }),
        P::RequestPreapproval(p) => rebuilt(E::RequestPreapproval {
            party,
            operator: named(&p.operator),
            instrument_admin: named(&p.instrument_admin),
        }),
        P::RequestRecurringPrepaid(p) => rebuilt(E::RequestRecurringPrepaid {
            party,
            app_party: p.app_party.clone(),
            amount: p.amount.clone(),
            limit: Some(p.limit.clone()),
            locked_amount: Some(p.locked_amount.clone()),
            lock_days: Some(p.lock_days),
        }),
        P::RequestRecurringPayasyougo(p) => rebuilt(E::RequestRecurringPayasyougo {
            party,
            app_party: p.app_party.clone(),
            amount: p.amount.clone(),
        }),
        P::RequestUserService(_) => rebuilt(E::RequestUserService { party }),
        P::TransferCip56(_) if directed(ctx) => not_rebuilt("TransferCip56", ctx, DIRECTED),
        P::TransferCip56(p) => rebuilt(E::TransferCip56 {
            sender_party: party,
            receiver_party: p.receiver_party.clone(),
            instrument_id: p.instrument_id.clone(),
            instrument_admin: p.instrument_admin.clone(),
            amount: p.amount.clone(),
            command_id: None,
            input_holding_cids: p.input_holding_cids.clone(),
        }),
        P::AcceptCip56(p) => rebuilt(E::AcceptCip56 {
            receiver_party: party,
            contract_id: p.contract_id.clone(),
        }),
        P::SplitCc(p) => rebuilt(E::SplitCc {
            party,
            output_amounts: p.output_amounts.clone(),
            amulet_cids: p.amulet_cids.clone(),
            dso_party: ctx.dso.clone(),
        }),
        P::ExecuteMulticall(p) => multicall(p, ctx),
        P::PrepayTraffic(_) => not_rebuilt(
            "PrepayTraffic",
            ctx,
            "its receiver is the agent's prepaid-traffic party (PARTY_PREPAID_TRAFFIC), which the request does \
             not carry",
        ),
        P::CancelDvpProposal(p) => rebuilt(E::CancelDvpProposal {
            party,
            dvp_proposal_cid: p.dvp_proposal_cid.clone(),
        }),
        P::RejectDvpProposal(p) => rebuilt(E::RejectDvpProposal {
            party,
            dvp_proposal_cid: p.dvp_proposal_cid.clone(),
        }),
        P::UsdcxRequestAgreement(p) => usdcx("UsdcxRequestAgreement", ctx, |network| {
            E::UsdcxRequestAgreement {
                party,
                network,
                pre_approval: p.pre_approval,
                command_id: onboard_command_id(ctx.party, &p.request_id),
            }
        }),
        P::UsdcxMint(p) => usdcx("UsdcxMint", ctx, |network| E::UsdcxMint {
            party,
            network,
            deposit_attestation_cid: p.deposit_attestation_cid.clone(),
            command_id: mint_command_id(&p.deposit_attestation_cid),
        }),
        P::UsdcxBurn(_) if directed(ctx) => not_rebuilt("UsdcxBurn", ctx, DIRECTED),
        P::UsdcxBurn(p) => usdcx("UsdcxBurn", ctx, |network| E::UsdcxBurn {
            party,
            network,
            amount: p.amount.clone(),
            destination_recipient: p.destination_recipient.clone(),
            request_id: p.request_id.clone(),
            command_id: burn_command_id(&p.request_id),
        }),
        P::UsdcxReclaimHolding(p) => usdcx("UsdcxReclaimHolding", ctx, |network| {
            E::UsdcxReclaimHolding {
                party,
                network,
                revoked_withdraw_attestation_cid: p.revoked_withdraw_attestation_cid.clone(),
                command_id: reclaim_command_id(&p.revoked_withdraw_attestation_cid),
            }
        }),
        P::UsdcxUpdatePreApproval(p) => usdcx("UsdcxUpdatePreApproval", ctx, |network| {
            E::UsdcxUpdatePreApproval {
                party,
                network,
                pre_approval: p.pre_approval,
            }
        }),
        P::UsdcxTerminateAgreement(p) => usdcx("UsdcxTerminateAgreement", ctx, |network| {
            E::UsdcxTerminateAgreement {
                party,
                network,
                reason: p.reason.clone(),
            }
        }),
    }
}

/// A multicall: the agent builds one batch payment, or accepts and allocates DvP proposals.
fn multicall(params: &ExecuteMultiCallParams, ctx: &Context<'_>) -> Rebuilt {
    let ops: Vec<Option<&MultiCallOp>> = params.operations.iter().map(|o| o.op.as_ref()).collect();
    match ops.as_slice() {
        [Some(MultiCallOp::BatchPay(pay))] => rebuilt(E::BatchPayCc {
            party: ctx.party.to_string(),
            targets: pay
                .targets
                .iter()
                .map(|t| BatchPayTarget {
                    receiver: t.receiver.clone(),
                    amount: t.amount.clone(),
                })
                .collect(),
            holding_cids: params.holding_cids.clone(),
            dso_party: ctx.dso.clone(),
        }),
        ops if !ops.is_empty()
            && ops
                .iter()
                .all(|op| matches!(op, Some(MultiCallOp::AcceptDvpAndAllocate(_)))) =>
        {
            not_rebuilt("ExecuteMulticall", ctx, DVP_TERMS)
        }
        ops => {
            let kinds: Vec<&str> = ops.iter().map(|op| op.map_or("(empty)", op_name)).collect();
            not_rebuilt(
                "ExecuteMulticall",
                ctx,
                format!(
                    "no agent call site builds a multicall of [{}]",
                    kinds.join(", ")
                ),
            )
        }
    }
}

fn op_name(op: &MultiCallOp) -> &'static str {
    match op {
        MultiCallOp::BatchTransfer(_) => "batch_transfer",
        MultiCallOp::Transfer(_) => "transfer",
        MultiCallOp::AcceptTransferInstruction(_) => "accept_transfer_instruction",
        MultiCallOp::Allocate(_) => "allocate",
        MultiCallOp::WithdrawAllocation(_) => "withdraw_allocation",
        MultiCallOp::ProposeDvp(_) => "propose_dvp",
        MultiCallOp::AcceptDvp(_) => "accept_dvp",
        MultiCallOp::AcceptDvpAndAllocate(_) => "accept_dvp_and_allocate",
        MultiCallOp::CreateTransferPreapproval(_) => "create_transfer_preapproval",
        MultiCallOp::CreateUserServiceRequest(_) => "create_user_service_request",
        MultiCallOp::BatchPay(_) => "batch_pay",
    }
}

fn atomic(request: &PrepareAtomicTransactionRequest, ctx: &Context<'_>) -> Rebuilt {
    use AtomicParams as P;
    let Some(params) = request.params.as_ref() else {
        return from_label(None, ctx.party, "the request has no params");
    };
    let lp_party = ctx.party.to_string();
    match params {
        P::AtomicDvpSettle(p) => settle(p, ctx),
        P::IssueTickets(p) => rebuilt(E::IssueTickets {
            lp_party,
            ticket_count: p.ticket_ids.len(),
        }),
        P::SplitHoldings(p) => rebuilt(E::SplitHoldings {
            lp_party,
            instrument_id: p.instrument_id.clone(),
            split_count: p.splits.len(),
            input_cids: p.input_holding_cids.clone(),
        }),
        P::CreateAtomicDvpVenue(p) => rebuilt(E::CreateAtomicDvpVenue {
            lp_party,
            pair_name: p.pair_name.clone(),
            quote_public_key_spki_hex: p.quote_public_key_spki_hex.clone(),
        }),
        P::UpdateVenueKey(p) => rebuilt(E::UpdateVenueKey {
            lp_party,
            venue_cid: p.venue_cid.clone(),
            new_key_spki_hex: p.new_quote_public_key_spki_hex.clone(),
        }),
        P::RetireVenue(p) => rebuilt(E::RetireVenue {
            lp_party,
            venue_cid: p.venue_cid.clone(),
        }),
        P::CancelTickets(p) => rebuilt(E::CancelTickets {
            lp_party,
            ticket_count: p.ticket_cids.len(),
        }),
    }
}

/// A settle: the request carries the quote the agent accepted, its signed fees, the venue and
/// both legs' holdings.
fn settle(p: &AtomicDvpSettleParams, ctx: &Context<'_>) -> Rebuilt {
    let Some(quote) = p.quote.as_ref() else {
        return not_rebuilt("AtomicDvpSettle", ctx, "the request carries no quote");
    };
    let mut notes = vec![
        "fee_party: the agent's fee party (PARTY_FEE) is not in the request and is left unset, as for an agent \
         without it: each settle fee is checked against the request's signed fees only"
            .to_string(),
    ];
    let template_id = p
        .envelope_disclosures
        .iter()
        .find(|d| d.contract_id == p.venue_cid)
        .map(|d| d.template_id.clone())
        .unwrap_or_default();
    if template_id.is_empty() {
        notes.push("template_id: the venue is not among the request's disclosures; the verifier does not read it".to_string());
    }
    let expectation = E::AtomicDvpSettle {
        user_party: ctx.party.to_string(),
        venue_cid: p.venue_cid.clone(),
        template_id,
        quote_id: quote.quote_id.clone(),
        ticket_id: quote.ticket_id.clone(),
        ticket_cid: p.ticket_cid.clone(),
        side: quote.side.clone(),
        base_amount: quote.base_amount.clone(),
        quote_amount: quote.quote_amount.clone(),
        lp_party: p.lp_party.clone(),
        base_instrument_id: p.base_instrument_id.clone(),
        base_instrument_admin: p.base_instrument_admin.clone(),
        quote_instrument_id: p.quote_instrument_id.clone(),
        quote_instrument_admin: p.quote_instrument_admin.clone(),
        valid_until_micros: quote.valid_until_micros,
        lp_input_holding_cids: p.lp_input_holding_cids.clone(),
        user_input_holding_cids: p.user_input_holding_cids.clone(),
        expected_fees: p
            .lp_fees
            .iter()
            .map(|f| ExpectedFee {
                receiver: f.receiver.clone(),
                instrument_admin: f.instrument_admin.clone(),
                instrument_id: f.instrument_id.clone(),
                amount: f.amount.clone(),
            })
            .collect(),
        fee_party: None,
    };
    Rebuilt::Rebuilt { expectation, notes }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_operation_type_has_a_shape_of_its_own_name() {
        for name in OPERATION_TYPES {
            let shape = shape_of(name, "p").unwrap_or_else(|| panic!("no shape for {name}"));
            assert_eq!((shape.name(), shape.party()), (name, "p"));
        }
        assert!(shape_of("LockHoldings", "p").is_none());
    }

    #[test]
    fn capture_labels_name_their_types() {
        assert_eq!(type_of_label("TRANSFER_CC"), Some("TransferCc"));
        assert_eq!(
            type_of_label("TRANSACTION_OPERATION_TRANSFER_CC"),
            Some("TransferCc")
        );
        assert_eq!(type_of_label("RETIRE_VENUE"), Some("RetireVenue"));
        assert_eq!(type_of_label("PAY_ALLOC_FEE"), Some("PayFee"));
        assert_eq!(type_of_label("LOCK_HOLDINGS"), None);
        // Every other type by its name in upper snake case; a batch payment is a multicall
        for name in OPERATION_TYPES
            .into_iter()
            .filter(|n| !matches!(*n, "PayFee" | "BatchPayCc"))
        {
            let label = upper_snake(name);
            assert_eq!(type_of_label(&label), Some(name), "{label}");
        }
    }

    /// `TransferCip56` as `TRANSFER_CIP56`.
    fn upper_snake(name: &str) -> String {
        let mut out = String::new();
        for (i, c) in name.chars().enumerate() {
            if c.is_ascii_uppercase() && i > 0 {
                out.push('_');
            }
            out.push(c.to_ascii_uppercase());
        }
        out
    }

    #[test]
    fn usdcx_is_rebuilt_on_mainnet_and_testnet_only() {
        use orderbook_proto::ledger::UsdcxUpdatePreApprovalParams;
        let request = RequestField::Decoded(Request::Ledger(Box::new(PrepareTransactionRequest {
            operation: TransactionOperation::UsdcxUpdatePreApproval as i32,
            params: Some(LedgerParams::UsdcxUpdatePreApproval(
                UsdcxUpdatePreApprovalParams { pre_approval: true },
            )),
            request_signature: None,
            controller_command: None,
        })));
        for network in Network::ALL {
            let ctx = Context {
                party: "p",
                command_id: "c",
                network,
                dso: None,
            };
            match (network, rebuild(&request, None, &ctx)) {
                (Network::Mainnet | Network::Testnet, Rebuilt::Rebuilt { expectation, .. }) => {
                    let E::UsdcxUpdatePreApproval {
                        network: named,
                        pre_approval: true,
                        ..
                    } = expectation
                    else {
                        panic!("{expectation:?}")
                    };
                    assert_eq!(named, network.name());
                }
                (
                    Network::Devnet | Network::Local,
                    Rebuilt::NotRebuilt {
                        operation,
                        shape: Some(_),
                        reason,
                    },
                ) => {
                    assert_eq!(operation, "UsdcxUpdatePreApproval");
                    assert!(reason.contains("mainnet and testnet only"), "{reason}");
                }
                (network, other) => panic!("{network:?}: {other:?}"),
            }
        }
    }

    #[test]
    fn a_missing_request_keeps_the_type_its_label_names() {
        let ctx = Context {
            party: "p",
            command_id: "c",
            network: Network::Devnet,
            dso: None,
        };
        let Rebuilt::NotRebuilt {
            operation,
            shape,
            reason,
        } = rebuild(&RequestField::Absent, Some("SPLIT_CC"), &ctx)
        else {
            panic!("rebuilt without a request")
        };
        assert_eq!(
            (operation.as_str(), reason.as_str()),
            ("SplitCc", "the record carries no request")
        );
        assert_eq!(shape.map(|s| s.name()), Some("SplitCc"));
        let Rebuilt::NotRebuilt {
            operation,
            shape: None,
            ..
        } = rebuild(&RequestField::Absent, Some("NEW_THING"), &ctx)
        else {
            panic!("a shape for an unknown type")
        };
        assert_eq!(operation, "NEW_THING");
    }
}
