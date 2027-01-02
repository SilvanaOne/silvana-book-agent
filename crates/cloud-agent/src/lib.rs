//! Orderbook Cloud Agent — runs without direct Canton ledger access
//!
//! All ledger operations are proxied through the orderbook gRPC service's
//! DAppProviderService (CIP-0103). The agent signs transaction hashes locally
//! with its Canton party private key (P-384 or Ed25519) — the key never leaves the agent.

// No-panic gate for the whole crate; the CLI prints, so the print lints stay off here.
#![cfg_attr(test, allow(clippy::string_slice, clippy::disallowed_methods, reason = "a test that fails only stops the test"))]
#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use anyhow::{Context, Result, anyhow};
use async_trait::async_trait;
use clap::Subcommand;
use std::path::PathBuf;
use std::sync::Arc;
use tokio::sync::Mutex as TokioMutex;
use tracing::{info, warn};

use agent_logic::config::BaseConfig;
use agent_logic::runner::{AgentOptions, BalanceProvider, run_agent};
use agent_logic::shutdown::Shutdown;
use agent_logic::supervise;
pub use message_signing::{AgentKeyMode, PartyKeySpec};
use orderbook_proto::ledger::{
    AcceptCip56Params, ExecuteMultiCallParams, FaucetInstrument, FaucetRequest, PreapprovalInfo,
    GetAgentConfigRequest, GetAgentConfigResponse, GetOnboardingStatusRequest,
    McBatchPay, McPaymentTarget, MessageSignature, MultiCallOp,
    GetOnboardingStatusResponse, OnboardingStatus as ProtoOnboardingStatus, PartyKeySpec as ProtoPartyKeySpec,
    PrepareTransactionRequest, PrepayTrafficParams,
    RegisterAgentRequest, RegisterAgentResponse,
    RequestPreapprovalParams, RequestRecurringPayasyougoParams, RequestRecurringPrepaidParams,
    RequestUserServiceParams, SplitCcParams, SubmitOnboardingSignatureRequest,
    SubmitOnboardingSignatureResponse,
    TokenBalance, TransactionOperation, TransferCcParams, TransferCip56Params,
    d_app_provider_service_client::DAppProviderServiceClient, prepare_transaction_request::Params,
};
use tx_verifier::OperationExpectation;

pub mod accept_settle;
pub mod acs_worker;
pub mod atomic_swap;
pub mod backend;
pub mod ceremony;
pub mod composite_ops;
pub mod config;
pub mod control;
pub mod control_survey;
pub mod dvp_gc_worker;
pub mod env;
pub mod fill_loop;
pub mod holdings_cache;
mod holdings_sync;
pub mod hosting_script;
pub mod ledger_client;
mod log_text;
mod lp_stream;
pub mod merge_worker;
pub mod payment_queue;
pub mod prepaid_poller;
pub mod rfq_handler;
pub mod rfq_v2;
mod server_template;
pub mod split_worker;
pub mod store_cmd;
#[cfg(test)]
mod onboard_proof_tests;
#[cfg(test)]
mod test_util;
pub mod ticket_pool;
pub mod topup;
pub mod traffic_purchase;
pub mod transfer_all;
pub mod tx_capture;
pub mod updates_worker;
#[cfg(feature = "usdcx")]
pub mod usdcx;
pub mod venue_registry;
pub mod venue_upkeep;

pub use accept_settle::MulticallSettler;
pub use atomic_swap::AtomicSwapper;
pub use backend::CloudSettlementBackend;
pub use composite_ops::{
    CompositeOnboardOptions, HostingCommands, KeyCommands, run_generate_composite_key,
    run_hosting_command, run_key_command, run_onboard_composite,
};
pub use holdings_cache::HoldingsCache;
pub use ledger_client::{AtomicProviderClient, DAppProviderClient};
pub use lp_stream::{run_lp_atomic_stream, run_lp_settlement_stream};

/// Marks an error after which an operation was or may have been submitted or
/// sent and is not finished: exit code 3.
#[derive(Debug, Clone, Copy)]
pub struct Pending;

impl std::fmt::Display for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the operation may have been submitted and is not finished")
    }
}

impl std::error::Error for Pending {}

/// A [`Pending`] error with `message`.
pub(crate) fn pending(message: impl std::fmt::Display) -> anyhow::Error {
    anyhow::Error::new(Pending).context(message.to_string())
}

/// Whether `err` means "may have been submitted, not finished" (exit code 3).
pub fn is_pending(err: &anyhow::Error) -> bool {
    err.downcast_ref::<Pending>().is_some()
}

/// Off-chain prepaid traffic balance + credit ceiling, parsed from the
/// `GetPrepaidTrafficBalance` RPC response into typed Decimals.
#[derive(Debug, Clone)]
pub struct PrepaidTrafficBalance {
    pub balance_cc: rust_decimal::Decimal,
    pub credit_limit_cc: rust_decimal::Decimal,
    pub available_cc: rust_decimal::Decimal,
    pub total_credited_cc: rust_decimal::Decimal,
    pub total_debited_cc: rust_decimal::Decimal,
    /// The order-book fee discount in percent; `None` reads as full price.
    pub orderbook_fee_discount_pct: Option<rust_decimal::Decimal>,
}

/// A discount percent as the ledger service sends it: 0 up to (not including) 100, else `None`.
pub fn parse_fee_discount_pct(raw: &str) -> Option<rust_decimal::Decimal> {
    let pct = rust_decimal::Decimal::from_str_exact(raw.trim()).ok()?;
    (pct >= rust_decimal::Decimal::ZERO && pct < rust_decimal::Decimal::ONE_HUNDRED).then_some(pct)
}

// ============================================================================
// Subcommand enums (used by CLI and as function parameters)
// ============================================================================

#[derive(Subcommand)]
pub enum InfoCommands {
    /// List active contracts
    List {
        /// Filter by template ID
        #[arg(long)]
        template: Option<String>,
        /// Show count only
        #[arg(long)]
        count: bool,
    },
    /// Show token balances
    Balance,
    /// Show off-chain prepaid traffic balance + credit limit
    PrepaidTraffic,
    /// Show party identity (party ID, public key, node name)
    Party,
    /// Show network info (DSO party, rates, mining rounds)
    Network,
}

#[derive(Subcommand)]
pub enum PreapprovalCommands {
    /// Create a CIP-56 TransferPreapproval
    Request {
        /// Instrument admin party (DSO for CC, registrar for tokens)
        #[arg(long)]
        instrument_admin: String,
        /// Create even when a preapproval for this admin already exists
        /// (use after an operator rotation)
        #[arg(long)]
        replace: bool,
    },
    /// Fetch existing preapprovals
    Fetch,
    /// Compare held preapprovals against the server's preapproval targets
    Check,
    /// Create any CIP-56 preapproval the server advertises and this party lacks
    Sync,
}

/// The help of a payment's three exit codes.
const PAYMENT_ENDS: &str = "Exit codes:
  0  Done: the transfer is on the ledger. An offer is paid once its receiver accepts it.
  1  Nothing was paid; the output says why.
  3  Open: it may be paid. Look at the balance and ask the receiver before you send it again.";

#[derive(Subcommand)]
pub enum TransferCommands {
    /// Send Canton Coin (CC) to another party
    #[command(after_help = PAYMENT_ENDS)]
    SendCc {
        /// Receiver party ID
        #[arg(long)]
        receiver: String,
        /// Amount to send (decimal string), or `all` for the full unlocked balance
        #[arg(long)]
        amount: String,
        /// Optional description
        #[arg(long)]
        description: Option<String>,
        /// Set memo to a generated UUIDv7 (overrides --description)
        #[arg(long)]
        memo_uuid: bool,
    },
    /// Send a CIP-56 instrument token. Completes in one step when the receiver
    /// holds a preapproval for the registry, else creates a TransferOffer.
    #[command(after_help = PAYMENT_ENDS)]
    SendCip56 {
        /// Receiver party ID
        #[arg(long)]
        receiver: String,
        /// Instrument name or on-chain wire id (e.g. "USDC", "CBTC")
        #[arg(long)]
        instrument_id: String,
        /// Registrar party ID (InstrumentId.admin / instrument source).
        /// Defaults to the registry recorded for the instrument.
        #[arg(long)]
        instrument_admin: Option<String>,
        /// Amount to send (decimal string), or `all` for the full unlocked balance
        /// (with --count, the total of the N biggest holdings)
        #[arg(long)]
        amount: String,
        /// Optional transfer reference
        #[arg(long)]
        reference: Option<String>,
        /// Use at most this many holdings as inputs, biggest first. Defaults to
        /// the amulet protocol limit for CC and no cap for other instruments.
        #[arg(long)]
        count: Option<u32>,
    },
    /// Accept an incoming CIP-56 TransferOffer
    AcceptCip56 {
        /// TransferOffer contract ID to accept
        #[arg(long)]
        contract_id: String,
    },
    /// Split CC into multiple amulets (MergeSplit via AmuletRules_Transfer)
    SplitCc {
        /// Comma-separated output amounts (e.g. "10.5,20.0,5.0")
        #[arg(long, value_delimiter = ',')]
        output_amounts: Vec<String>,
        /// Comma-separated input amulet contract IDs
        #[arg(long, value_delimiter = ',')]
        amulet_cids: Vec<String>,
    },
    /// Batch pay CC to multiple recipients atomically via MultiCall
    BatchPay {
        /// Recipient party IDs (repeat for each recipient)
        #[arg(long = "receiver")]
        receivers: Vec<String>,
        /// Amounts in CC (repeat for each recipient, same order as --receiver)
        #[arg(long = "amount")]
        amounts: Vec<String>,
        /// CSV file with columns: party_id, amount (overrides --receiver/--amount)
        #[arg(long)]
        file: Option<std::path::PathBuf>,
        /// Description applied to all payments
        #[arg(long)]
        description: Option<String>,
        /// Comma-separated input amulet contract IDs (optional — selected
        /// automatically from the largest unlocked amulets when omitted)
        #[arg(long, value_delimiter = ',')]
        amulet_cids: Option<Vec<String>>,
    },
    /// Top up the off-chain prepaid traffic balance by transferring CC to PARTY_PREPAID_TRAFFIC,
    /// or with --token, by paying a USD stable to PARTY_TRAFFIC_FEE for the same CC credit
    PrepayTraffic {
        /// CC amount to credit (decimal string), or `all` for the full unlocked balance (CC only)
        #[arg(long)]
        amount: String,
        /// Optional human-readable note
        #[arg(long)]
        description: Option<String>,
        /// Pay in this token instead (e.g. TUSDT, USDCx): prints the purchase and waits up to 60 s for the credit
        #[arg(long)]
        token: Option<String>,
    },
}

/// Raw signing, for manual use only: the agent signs the given bytes as they are, without
/// verifying what they are, and a linked agent refuses it.
#[derive(Subcommand)]
pub enum SignCommands {
    /// Sign a 34-byte SHA-256 multihash (Canton format) using the agent party key, unverified:
    /// sign only a multihash you computed yourself. Refused for a linked agent
    Multihash {
        /// Base64-encoded 34-byte multihash
        #[arg(long)]
        input: String,
        /// Private key (PKCS#8 P-384 or base58 Ed25519). Defaults to the configured agent key
        #[arg(long)]
        private_key: Option<String>,
    },
    /// Sign a text message using the agent party key (P-384 or Ed25519), unverified. Refused
    /// for a linked agent
    Message {
        /// Text message to sign (signed as UTF-8 bytes)
        #[arg(long)]
        input: String,
        /// Private key (PKCS#8 P-384 or base58 Ed25519). Defaults to the configured agent key
        #[arg(long)]
        private_key: Option<String>,
    },
    /// Sign binary data using the agent party key (P-384 or Ed25519), unverified: the bytes
    /// could be a transaction hash, so sign only bytes you produced yourself. Refused for a
    /// linked agent
    Binary {
        /// Hex-encoded binary data (with or without 0x prefix)
        #[arg(long)]
        input: String,
        /// Private key (PKCS#8 P-384 or base58 Ed25519). Defaults to the configured agent key
        #[arg(long)]
        private_key: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum UserServiceCommands {
    /// Request UserService for this party (one-time onboarding setup)
    Request {
        /// Optional reference ID for transaction tracking
        #[arg(long)]
        reference_id: Option<String>,
        /// Human-readable party name (optional)
        #[arg(long)]
        party_name: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum SubscriptionCommands {
    /// Request a prepaid recurring payment
    RequestPrepaid {
        /// Amount per day in USD
        #[arg(long, default_value = "0.033")]
        amount: String,
        /// Total limit in USD
        #[arg(long, default_value = "12")]
        limit: String,
        /// Required locked amount in USD
        #[arg(long, default_value = "1")]
        locked_amount: String,
        /// Lock duration in days
        #[arg(long, default_value = "90")]
        lock_days: u32,
        /// Payment description
        #[arg(long, default_value = "Subscription")]
        description: Option<String>,
        /// External reference
        #[arg(long)]
        reference: Option<String>,
    },
    /// Request a pay-as-you-go recurring payment
    RequestPayasyougo {
        /// App party ID (recipient, defaults to settlement operator)
        #[arg(long)]
        app: Option<String>,
        /// Payment amount in USD
        #[arg(long, default_value = "0.033")]
        amount: String,
        /// Payment description
        #[arg(long, default_value = "Subscription")]
        description: Option<String>,
        /// External reference
        #[arg(long)]
        reference: Option<String>,
    },
}

#[derive(Subcommand)]
pub enum FaucetCommands {
    /// Request tokens from faucet
    Get {
        /// Token name. "Amulet" or "CC" → Canton Coin (admin defaults to DSO).
        /// Anything else is treated as a CIP-56 token and requires --admin.
        #[arg(long)]
        token: String,
        /// Token admin party. Optional:
        ///   - Canton Coin / Amulet: defaults to $DSO.
        ///   - CIP-56: defaults to the registry fetched from orderbook-rpc
        ///     (`GetInstruments`); pass explicitly to override or when the
        ///     token is not registered.
        #[arg(long)]
        admin: Option<String>,
        /// Faucet ticket (devnet: any string)
        #[arg(long, default_value = "devnet")]
        ticket: String,
        /// Requested amount (optional — server decides default)
        #[arg(long)]
        amount: Option<String>,
        /// Dry run — check if request would succeed without executing
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
pub enum AtomicCommands {
    /// Generate (or verify) the secp256k1 quote-signing key — prints the
    /// ATOMIC_QUOTE_PRIVATE_KEY line for .env; never writes a file
    Keygen,
    /// AtomicDVP venue operations (one venue per LP per market pair)
    Venue {
        #[command(subcommand)]
        command: AtomicVenueCommands,
    },
    /// SettlementTicket operations
    Tickets {
        #[command(subcommand)]
        command: AtomicTicketCommands,
    },
    /// Split own holdings into pre-set denominations
    Split {
        /// Market ID (e.g. "CC-USDC")
        #[arg(long)]
        market: String,
        /// Which leg to split: "base" | "quote"
        #[arg(long)]
        instrument: String,
        /// Split specs, comma-separated "AMOUNTxCOUNT" (e.g. "10x20,100x5")
        #[arg(long)]
        splits: String,
    },
    /// Read-only status: venues (+ key match), live tickets, denomination histogram
    Status {
        /// Restrict to one market (pairName)
        #[arg(long)]
        market: Option<String>,
    },
    /// Orchestrate LP setup: key check → service-file check → venues →
    /// receiving preapprovals → ticket batch → denomination splits
    Setup {
        /// AtomicDVPService disclosure JSON exported by the provider
        /// (`orderbook atomic export --file …`)
        #[arg(long, default_value = "atomic-dvp-service.json")]
        service_file: String,
    },
}

#[derive(Subcommand)]
pub enum AtomicVenueCommands {
    /// Create the AtomicDVP venue for a market pair (key from ATOMIC_QUOTE_PRIVATE_KEY)
    Create {
        /// Market ID (pairName), format "BASE-QUOTE"
        #[arg(long)]
        market: String,
    },
    /// List this LP's AtomicDVP venues as JSON (contract ids + instrument admins)
    List,
    /// Rotate the venue's quote key to the current ATOMIC_QUOTE_PRIVATE_KEY —
    /// KILLS all live envelopes + old-key signatures
    RotateKey {
        /// Market ID (pairName)
        #[arg(long)]
        market: String,
    },
    /// Retire (archive) this LP's AtomicDVP venue for a market pair. Use before
    /// re-creating a venue under a changed instrument registrar. KILLS every
    /// live signed envelope for the pair.
    Retire {
        /// Market ID (pairName)
        #[arg(long)]
        market: String,
    },
}

#[derive(Subcommand)]
pub enum AtomicTicketCommands {
    /// Issue a batch of SettlementTickets (client-generated UUIDv7 ids)
    Issue {
        /// Number of tickets to issue
        #[arg(long)]
        count: u32,
    },
    /// Cancel tickets by contract id, or all live tickets with --all-free
    Cancel {
        /// Ticket contract IDs (comma-separated)
        #[arg(long, value_delimiter = ',')]
        cids: Vec<String>,
        /// Cancel ALL live tickets owned by this LP
        #[arg(long)]
        all_free: bool,
    },
}

// ============================================================================
// Library functions
// ============================================================================

/// Fetch instrument registry (CC/Amulet + DSO, CIP-56 registries) from
/// orderbook-rpc and populate `BaseConfig`. Replaces the old configuration.toml
/// `[[canton_coin]]` / `[[instrument]]` sections for the client.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub async fn populate_instruments(config: &mut BaseConfig) -> Result<()> {
    let mut client = agent_logic::client::OrderbookClient::new(config)
        .await
        .context("Failed to create orderbook client for instrument registry fetch")?;
    let instruments = client
        .get_instruments()
        .await
        .context("Failed to fetch instruments from orderbook-rpc")?;
    config.populate_instruments_from_rpc(instruments);
    Ok(())
}

// ============================================================================
// Agent mode
// ============================================================================

/// Balance provider that fetches holdings via DAppProviderService gRPC proxy
pub struct CloudBalanceProvider {
    pub client: TokioMutex<DAppProviderClient>,
}

/// Longest wait for the balance client while another fetch holds it.
const BALANCE_CLIENT_WAIT: std::time::Duration = agent_logic::transport::RPC_TIMEOUT;

#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
#[async_trait]
impl BalanceProvider for CloudBalanceProvider {
    async fn fetch_balances(&self) -> Result<Vec<TokenBalance>> {
        // The call carries its own deadline; this bounds the wait for the client.
        let mut client = tokio::time::timeout(BALANCE_CLIENT_WAIT, self.client.lock())
            .await
            .map_err(|_| anyhow!("balance client busy for {BALANCE_CLIENT_WAIT:?}"))?;
        client.get_balances().await
    }
}

/// The daemon's mode checks, which need no network: [`run_cloud_agent`] runs
/// them first, and a caller may run them before any wait of its own.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub fn agent_preflight(config: &BaseConfig, orders_only: bool) -> Result<()> {
    if config.rfq_v2_only && orders_only {
        anyhow::bail!(
            "--orders-only conflicts with rfq_v2_only = true (agent.toml / RFQ_V2_ONLY): \
             v2-only mode disables order placement, so the agent would do nothing"
        );
    }
    // Embedders may skip validate_v2(); with V1 and orders off nothing would quote
    if config.rfq_v2_only && !rfq_v2_stack_active(config) {
        anyhow::bail!(
            "rfq_v2_only = true but the RFQ V2 stack is not active — requires a \
             [liquidity_provider] section, [liquidity_provider.rfq_v2].enabled = true \
             and the atomic quote key; nothing to quote, refusing to run"
        );
    }
    if operational_signer(config).is_some() {
        let unpinned = unpinned_fee_parties(config);
        if !unpinned.is_empty() {
            anyhow::bail!(
                "refusing to start: with the operational signer, every fee is checked against the pinned platform \
                 parties; set {} in the agent's .env",
                unpinned.join(", ")
            );
        }
    }
    Ok(())
}

/// The platform fee parties `config` leaves unpinned, which the remote signer's agent needs.
fn unpinned_fee_parties(config: &BaseConfig) -> Vec<&'static str> {
    [
        ("PARTY_FEE", &config.party_fee),
        ("PARTY_PREPAID_TRAFFIC", &config.party_prepaid_traffic),
        ("PARTY_TRAFFIC_FEE", &config.party_traffic_fee),
    ]
    .into_iter()
    .filter(|(_, party)| party.is_none())
    .map(|(name, _)| name)
    .collect()
}

/// RFQ V2 runs when the LP section enables it and a quote key is loaded.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn rfq_v2_stack_active(config: &BaseConfig) -> bool {
    config
        .liquidity_provider
        .as_ref()
        .and_then(|lp| lp.rfq_v2.as_ref())
        .is_some_and(|v2| v2.enabled)
        && config.atomic_quote_key.is_some()
}

/// Orders and preconfirmations are never dry, so a dry-run agent would strand its counterparties.
pub const AGENT_DRY_RUN_REFUSAL: &str =
    "--dry-run is not supported for the agent command: it places real orders and preconfirms real matches";

#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
#[allow(clippy::too_many_arguments)]
pub async fn run_cloud_agent(
    mut config: BaseConfig,
    settlement_only: bool,
    orders_only: bool,
    no_restore: bool,
    no_reject: bool,
    verbose: bool,
    dry_run: bool,
    force: bool,
    confirm: bool,
    version_info: Option<&str>,
    env_file: Option<PathBuf>,
    stop_timeout: Option<std::time::Duration>,
) -> Result<()> {
    if dry_run {
        anyhow::bail!(AGENT_DRY_RUN_REFUSAL);
    }
    env::validate()?;
    agent_preflight(&config, orders_only)?;
    // Embedders that skip the CLI's registry load must not settle on an unusable one
    config.validate_instrument_registry().context(
        "refusing to start: the instrument registry cannot back settlement verification",
    )?;
    // In signer mode the CLI holds the agent lease instead of agent.lock.
    let store = agent_logic::store::installed();
    let _agent_lock = match store {
        Some(_) => None,
        None => Some(ceremony::daemon::agent_lock()?),
    };
    ceremony::daemon::check_before_start(&config).await?;
    // Linked agents refuse to start on a missing, stale or forked control log.
    let control_guard =
        control::attach(&config, control::AttachOptions { purpose: control::Purpose::Agent, force, no_reject }).await?;
    if let Some(v) = version_info {
        info!("Starting Orderbook Cloud Agent (build: {})", v);
    } else {
        info!("Starting Orderbook Cloud Agent");
    }
    info!("Party ID: {}", config.party_id);
    info!("Orderbook URL: {}", config.orderbook_grpc_url);
    info!(
        "Fee reserve: {:.2} CC (traffic billing handled off-chain by ledger)",
        config.fee_reserve_cc
    );

    // Ensure the error reporter is installed for the production agent path,
    // for library embedders that bypass the CLI. Idempotent.
    agent_logic::error_reporter::init_from_config(&config);

    // Create LiquidityManager early so it can be shared with RfqHandler and Backend
    let liquidity_manager = agent_logic::liquidity::LiquidityManager::new(
        config.fee_reserve_cc,
        config.liquidity_margin,
        config.flow_ema_window_hours,
        config.depletion_max_hours,
        config.depletion_min_hours,
    );
    // Prepaid held per settlement for its own transactions
    liquidity_manager
        .set_settlement_traffic(agent_logic::liquidity::settlement_traffic_cc(config.settlement_traffic_cc))
        .await;
    // 0 disables the balance-staleness gate.
    liquidity_manager.set_stale_after(if config.balance_stale_after_secs == 0 {
        std::time::Duration::MAX
    } else {
        std::time::Duration::from_secs(config.balance_stale_after_secs)
    });

    // Single Shutdown shared by every background task (LP stream, mid-price
    // poller, ACS / merge / payment-queue / topup workers, runner main loop,
    // and 1-hour ML-DSA-65 session rotation).
    let lp_shutdown = Shutdown::new();
    let operational = operational_signer(&config).cloned();
    if let Some(remote) = operational.clone() {
        let _ = supervise::try_spawn("signer keys watch", watch_signer_keys(remote, lp_shutdown.clone()));
    }

    // Activate 1-hour post-quantum (ML-DSA-65) delegated session key BEFORE the
    // first authenticated RPC (including startup `get_markets`), so JWTs,
    // request_signatures, and order signatures use the local session key
    // (1 party-key/KMS signature per hour instead of thousands).
    let state_path = PathBuf::from("agent-state.json");
    agent_logic::signer::SessionManager::ensure_for_config(
        &config,
        Some(&state_path),
        Some(lp_shutdown.clone()),
    )
    .await?;

    // Register token aliases from server market data (symbol → instrument_id).
    // Also capture market_id → (base_instrument, quote_instrument) for the
    // RFQ V2 venue validation / split targets.
    let mut market_instrument_ids: std::collections::HashMap<String, (String, String)> =
        std::collections::HashMap::new();
    {
        let mut client = agent_logic::client::OrderbookClient::new(&config).await?;
        match client.get_markets().await {
            Ok(markets) => {
                for market in &markets {
                    let parts: Vec<&str> = market.market_id.split('-').collect();
                    if let [base, quote] = parts.as_slice() {
                        // The CC key is owned by its own balance feed; never
                        // alias it to a market instrument.
                        if *base != agent_logic::liquidity::CC_TOKEN {
                            liquidity_manager
                                .register_alias(base, &market.base_instrument)
                                .await;
                        }
                        if *quote != agent_logic::liquidity::CC_TOKEN {
                            liquidity_manager
                                .register_alias(quote, &market.quote_instrument)
                                .await;
                        }
                    }
                    market_instrument_ids.insert(
                        market.market_id.clone(),
                        (
                            market.base_instrument.clone(),
                            market.quote_instrument.clone(),
                        ),
                    );
                }
                info!("Registered token aliases from {} markets", markets.len());
            }
            Err(e) => {
                tracing::warn!("Failed to fetch markets for alias registration: {}", e);
            }
        }
    }

    // A market with a leg the registry cannot resolve is left out of every quoting path
    disable_unresolvable_markets(&mut config, &market_instrument_ids);

    agent_logic::signer::telemetry::spawn_hourly_signing_audit(lp_shutdown.clone());
    control_survey::spawn_summary(lp_shutdown.clone(), &config);
    // Pending policies and direct commands of a linked agent, polled every 60 s.
    control::poller::spawn(
        &config,
        control_guard,
        env_file,
        dry_run,
        lp_shutdown.clone(),
        Arc::new(control::commands::DaemonExecutor::default()),
    );
    // Open USDCx withdrawals, direct burns' and `usdcx burn`'s, followed every 120 s.
    #[cfg(feature = "usdcx")]
    usdcx::follow::spawn(&config, dry_run, lp_shutdown.clone());

    // Issuance forecast poller — keeps the process-global coefficient fresh for
    // the RFQ overload gates and the DvpProposal GC.
    // Spawned BEFORE the GC so the GC's first cycle (~2s later) reads a real
    // coefficient rather than the 0.0 default. Idempotent, so the runner may
    // call it again for embedders that bypass this function.
    agent_logic::forecast::spawn_forecast_poller(config.clone(), lp_shutdown.clone())?;

    // DvpProposal GC — archives expired legacy-DVP proposals during
    // high-issuance-coefficient windows (see dvp_gc_worker.rs). Env-gated;
    // no-op when DVP_GC_ENABLED=false.
    dvp_gc_worker::spawn_dvp_gc_worker(config.clone(), lp_shutdown.clone())?;

    // RFQ V2 activation: LP-level switch + quote key present (config::assemble
    // validated the pairing already; this is belt-and-braces).
    let rfq_v2_cfg = config
        .liquidity_provider
        .as_ref()
        .and_then(|lp| lp.rfq_v2.clone())
        .filter(|v2| v2.enabled);
    let rfq_v2_active = rfq_v2_stack_active(&config);

    // ONE shared multi-instrument holdings pool for RFQ v1 + V2. The splitter
    // reserve (largest holding per instrument) only exists in V2 mode so plain
    // v1 deployments keep their exact selection behavior.
    let holdings_cache = holdings_cache::HoldingsCache::new(rfq_v2_active);
    holdings_cache.set_need(agent_holdings_need(&config, rfq_v2_active, &market_instrument_ids));

    // Load and prune agent-state.json ONCE at startup so RFQ V2 restore and
    // run_agent share the parsed snapshot instead of decoding it twice.
    let state_file = PathBuf::from("agent-state.json");
    let mut preloaded_state = if no_restore {
        None
    } else {
        let loaded = match &store {
            Some(handle) => agent_logic::state::Snapshot::Store(handle.clone()).load()?,
            None => agent_logic::state::load_state(&state_file),
        };
        loaded.map(|mut saved| {
            if saved.party_id == config.party_id {
                agent_logic::state::prune_state(&mut saved);
            }
            saved
        })
    };

    // One shared HTTP/2 gRPC channel for startup discovery, balance queries,
    // prepaid polling, and auto-topup (avoids 4-5 redundant TLS+HTTP/2 sessions).
    let shared_ledger_channel = DAppProviderClient::create_channel(
        &config.orderbook_grpc_url,
        Some(config.connection_timeout_secs),
        Some(config.request_timeout_secs),
    )
    .await
    .context("Failed to connect to DAppProvider service")?;
    let shared_request_timeout = std::time::Duration::from_secs(config.request_timeout_secs);

    let mut atomic_v2_snapshot: Option<agent_logic::runner::AtomicV2Snapshot> = None;

    // Captured from the RfqHandler (LP mode only) so the LIQUIDITY heartbeat can
    // bucket the holdings histogram by USD; None when not an LP.
    let mut lp_mid_prices: Option<
        Arc<tokio::sync::RwLock<std::collections::HashMap<String, agent_logic::pool_impact::MarketMid>>>,
    > = None;
    // Trailing net tracker, LP mode only. Created before any pricing so it
    // accumulates even while the config is still in shadow.
    let mut net_positions: Option<Arc<agent_logic::net_position::NetPositionTracker>> = None;
    let quoted_rfq_trades = if let Some(lp_cfg) = config.liquidity_provider.as_ref() {
        // Decay window = the max across configured pool_impact sections (the
        // tracker is per-token, so per-market windows cannot differ anyway).
        let window_hours = config
            .markets
            .iter()
            .filter_map(|m| m.rfq.as_ref())
            .filter_map(|r| r.pool_impact.as_ref())
            .map(|p| p.window_hours)
            .fold(f64::NAN, f64::max);
        let window_hours = if window_hours.is_finite() { window_hours } else { 24.0 };
        // Derived from the quote lifetime: a shorter backstop would reverse
        // counts for quotes that are still open.
        let stale_pending_after = config
            .liquidity_provider
            .as_ref()
            .and_then(|lp| lp.rfq_v2.as_ref())
            .map(|v2| v2.stale_pending_after())
            .unwrap_or_else(|| {
                agent_logic::config::RfqV2Config::default().stale_pending_after()
            });
        let tracker = match &store {
            Some(handle) => agent_logic::net_position::NetPositionTracker::load_or_new_at(
                agent_logic::net_position::NetPositionsAt::Store(handle.clone()),
                window_hours,
                stale_pending_after,
            )?,
            None => agent_logic::net_position::NetPositionTracker::load_or_new(
                PathBuf::from("net-positions.json"),
                window_hours,
                stale_pending_after,
            ),
        };
        net_positions = Some(tracker.clone());

        let mut rfq_handler = rfq_handler::RfqHandler::new(&config)
            .ok_or_else(|| anyhow::anyhow!("Failed to create RFQ handler"))?;
        rfq_handler.set_liquidity_manager(liquidity_manager.clone());
        rfq_handler.set_net_positions(tracker);
        let quoted_trades = rfq_handler.quoted_trades();
        let rfq_handler = Arc::new(rfq_handler);
        lp_mid_prices = Some(rfq_handler.mid_prices());

        // Mid-price poller runs in BOTH modes — V2 pricing and the LIQUIDITY
        // histogram need mid_prices even when the V1 stream never connects.
        let rfq_market_ids: Vec<String> = config
            .markets
            .iter()
            .filter(|m| m.enabled && m.rfq.as_ref().is_some_and(|r| r.enabled))
            .map(|m| m.market_id.clone())
            .collect();
        spawn_mid_price_poller(
            config.clone(),
            rfq_handler.mid_prices(),
            rfq_market_ids,
            lp_shutdown.clone(),
        )?;

        if config.rfq_v2_only {
            info!(
                "rfq_v2_only = true: V1 LP settlement stream disabled — no V1 LP \
                 registration, no V1 quotes, no grid orders"
            );
        } else {
            info!(
                "LP mode enabled: name={}, starting settlement stream",
                lp_cfg.name
            );
            lp_stream::spawn_settlement_stream(config.clone(), rfq_handler.clone(), lp_shutdown.clone())?;
        }

        // ---- RFQ V2 stack (updates watcher, split/ticket maintenance, atomic stream) ----
        if let Some((v2cfg, quote_key)) = rfq_v2_cfg
            .as_ref()
            .zip(config.atomic_quote_key.as_ref())
            .filter(|_| rfq_v2_active)
        {
            let preloaded_v2 = preloaded_state
                .as_mut()
                .filter(|saved| saved.party_id == config.party_id)
                .map(|saved| {
                    (
                        std::mem::take(&mut saved.atomic_tickets),
                        std::mem::take(&mut saved.pending_v2_quotes),
                    )
                });
            match setup_rfq_v2_inner(
                &config,
                v2cfg,
                quote_key,
                &market_instrument_ids,
                rfq_handler.clone(),
                holdings_cache.clone(),
                liquidity_manager.clone(),
                net_positions.clone(),
                no_restore,
                version_info,
                lp_shutdown.clone(),
                V2RestoreSource::Preloaded(preloaded_v2),
                Some(shared_ledger_channel.clone()),
            )
            .await
            {
                Ok(snapshot) => atomic_v2_snapshot = Some(snapshot),
                Err(e) if config.rfq_v2_only => {
                    // With V1 and orders disabled there is nothing left to
                    // quote — fail loud instead of running a do-nothing agent.
                    return Err(e.context(
                        "RFQ V2 setup failed and rfq_v2_only = true — nothing to quote, refusing to run",
                    ));
                }
                Err(e) => {
                    // Never crash v1 over a V2 wiring failure.
                    tracing::error!(
                        "RFQ V2 setup failed — atomic quoting disabled, v1 continues: {:#}",
                        e
                    );
                }
            }
        }

        Some(quoted_trades)
    } else {
        info!("No [liquidity_provider]: settling order-book matches as a trader");
        None
    };

    let confirm_lock = agent_logic::confirm::new_confirm_lock();
    let mut backend = CloudSettlementBackend::new(
        config.clone(),
        verbose,
        dry_run,
        force,
        confirm,
        confirm_lock,
        liquidity_manager.clone(),
        lp_shutdown.clone(),
        holdings_cache,
    )?;
    if let Some(mp) = lp_mid_prices {
        backend = backend.with_mid_prices(mp);
    }

    // When RFQ v2 is active, setup_rfq_v2 (above) already spawned the merge
    // worker, with the ladders. Otherwise (plain v1 LP or non-LP settlement
    // agent) spawn it here. Mutually exclusive, so nothing is merged by two
    // workers at once.
    if !rfq_v2_active {
        crate::merge_worker::spawn_merge_worker(
            config.clone(),
            backend.holdings_cache().clone(),
            merge_targets_without_ladders(&config, &market_instrument_ids),
            lp_shutdown.clone(),
        )?;
    }

    let ledger_client = DAppProviderClient::from_channel(
        shared_ledger_channel.clone(),
        &config.party_id,
        &config.role,
        &config.private_key,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
    )
    .context("Failed to create ledger client")?
    .with_request_timeout(shared_request_timeout);

    // Settlement fees are debited from prepaid credit; the fee checks need a fresh figure.
    let prepaid_client = DAppProviderClient::from_channel(
        shared_ledger_channel.clone(),
        &config.party_id,
        &config.role,
        &config.private_key,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
    )
    .context("Failed to create prepaid poller client")?
    .with_request_timeout(shared_request_timeout);
    prepaid_poller::spawn(prepaid_client, Arc::clone(&liquidity_manager), lp_shutdown.clone())?;

    // Auto-topup wiring: build a separate DAppProviderClient for the
    // background topup runner (its own JWT interceptor and no post-success hook
    // so its submit_transaction never recurses, multiplexing on the shared
    // HTTP/2 channel). Returns None when env vars aren't set, in which case
    // auto-topup is fully disabled.
    let topup_trigger = match (
        config.min_prepaid_traffic_balance_cc,
        config.prepaid_traffic_topup_cc,
    ) {
        (Some(min_cc), Some(topup_cc)) => {
            let topup_client = DAppProviderClient::from_channel(
                shared_ledger_channel.clone(),
                &config.party_id,
                &config.role,
                &config.private_key,
                config.token_ttl_secs,
                Some(config.node_name.as_str()),
                &config.ledger_service_public_key,
            )
            .context("Failed to create topup ledger client")?
            .with_request_timeout(shared_request_timeout);
            let runner = topup::TopupRunner::new(
                topup_client,
                config.party_id.clone(),
                Some(min_cc),
                Some(topup_cc),
            )
            .ok_or_else(|| {
                anyhow!("auto-topup: MIN_PREPAID_TRAFFIC_BALANCE_CC / PREPAID_TRAFFIC_TOPUP_CC rejected")
            })?
            .with_fee_demand(Arc::clone(&liquidity_manager))
            .with_pins(prepaid_traffic_pin(&config), named_party(&config.dso_party));
            let tokens = topup::topup_tokens(&config);
            let stable = stable_topups(&config, &tokens, &liquidity_manager);
            let names: Vec<&str> = tokens.iter().map(|t| t.name()).collect();
            info!(
                min_cc = %min_cc,
                topup_cc = %topup_cc,
                tokens = ?names,
                "Auto-topup enabled"
            );
            // Wallet CC a top-up can move counts as fee capacity
            if topup::moves_wallet_cc(&tokens) {
                liquidity_manager.set_auto_topup(Some(topup_cc)).await;
            }
            let mut runner = runner.with_token_topups(tokens, Some(stable));
            match (&store, agent_logic::agent_dir::current()) {
                (Some(handle), _) => runner = runner.with_payment_at(topup::PaymentAt::Store(handle.clone()))?,
                (None, Some(dir)) => runner = runner.with_payment_file(dir.join(topup::PAYMENT_FILE)),
                (None, None) => warn!("No agent folder: a restart forgets a top-up payment in flight"),
            }
            Some(Arc::new(runner).spawn(lp_shutdown.clone())?)
        }
        _ => {
            info!(
                "Auto-topup disabled (MIN_PREPAID_TRAFFIC_BALANCE_CC / PREPAID_TRAFFIC_TOPUP_CC not set)"
            );
            None
        }
    };

    if let Some(trigger) = &topup_trigger {
        backend = backend.with_topup_trigger(trigger.clone());
    }

    let ledger_client = if let Some(trigger) = topup_trigger {
        ledger_client.with_topup_trigger(trigger)
    } else {
        ledger_client
    };

    let balance_provider = CloudBalanceProvider {
        client: TokioMutex::new(ledger_client),
    };

    // The background balance poller gets its own client (separate Mutex)
    // multiplexing on the shared HTTP/2 channel so it never contends with the
    // main loop's client lock.
    let poller_ledger_client = DAppProviderClient::from_channel(
        shared_ledger_channel,
        &config.party_id,
        &config.role,
        &config.private_key,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
    )
    .context("Failed to create balance poller client")?
    .with_request_timeout(shared_request_timeout);
    let poller_balance_provider: std::sync::Arc<dyn agent_logic::runner::BalanceProvider> =
        std::sync::Arc::new(CloudBalanceProvider {
            client: TokioMutex::new(poller_ledger_client),
        });

    let result = run_agent(
        config,
        backend,
        balance_provider,
        AgentOptions {
            settlement_only,
            orders_only,
            poller_balance_provider: Some(poller_balance_provider),
            actionable_count: None,
            // A required background task that fails signals this, which stops the agent
            shutdown: Some(lp_shutdown.clone()),
            accepted_rfq_trades: None,
            rejected_rfq_trades: None,
            quoted_rfq_trades,
            lp_shutdown: Some(lp_shutdown),
            state_file: Some(state_file),
            state_store: store.clone(),
            preloaded_state,
            no_restore,
            fill_state: None,
            no_reject,
            atomic_v2_snapshot,
            net_positions: net_positions.clone(),
            stop_timeout,
        },
    )
    .await;

    // Graceful-shutdown save of the net-position map (checkpoints cover
    // crashes up to 60 s back; this makes a clean stop lossless).
    if let Some(tracker) = &net_positions {
        tracker.save();
    }
    if operational.as_ref().is_some_and(|remote| remote.keys_changed()) {
        anyhow::bail!(
            "the operational signer's keys changed while the agent ran, so it stopped; its next start waits until the \
             ledger shows the signer's record"
        );
    }
    result?;
    match supervise::escalated_task() {
        Some(task) => Err(anyhow!("required background task {task} failed; the agent stopped")),
        None => Ok(()),
    }
}

/// How often the agent looks whether the operational signer's keys changed under it.
const SIGNER_KEYS_POLL: std::time::Duration = std::time::Duration::from_secs(2);

/// Stops the agent once the operational signer signs with other keys than it started with.
async fn watch_signer_keys(remote: Arc<agent_logic::signer::RemoteComposite>, stop: Shutdown) {
    while !stop.sleep(SIGNER_KEYS_POLL).await {
        if remote.keys_changed() {
            tracing::error!("the operational signer's keys changed: the agent stops");
            stop.signal();
            return;
        }
    }
}

/// Source of saved RFQ V2 reservations for `setup_rfq_v2_inner`.
enum V2RestoreSource {
    /// Standalone embedders calling `setup_rfq_v2` directly load `agent-state.json`.
    LoadFromDisk,
    /// `run_cloud_agent` already parsed `agent-state.json` once and hands the
    /// moved V2 vectors in directly without a second JSON parse.
    Preloaded(Option<(Vec<agent_logic::state::SavedTicket>, Vec<agent_logic::state::SavedPendingV2>)>),
}

/// Wire the RFQ V2 stack: ticket pool + venue registry + quote state, restore
/// saved reservations, spawn the updates watcher + maintenance worker, and —
/// when at least one venue validates — the atomic RFQ stream.
///
/// Returns the SavedState snapshot provider for the runner's shutdown save.
/// PUBLIC for library embedders (e.g. a test harness running many agents in
/// one process): given a programmatically-built `BaseConfig` (see
/// `BaseConfig::for_party`) plus the shared per-agent objects, this brings up
/// the entire per-agent RFQ V2 LP stack in one call.
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub async fn setup_rfq_v2(
    config: &BaseConfig,
    v2cfg: &agent_logic::config::RfqV2Config,
    quote_key: &agent_logic::config::AtomicQuoteKey,
    market_instrument_ids: &std::collections::HashMap<String, (String, String)>,
    rfq_handler: Arc<rfq_handler::RfqHandler>,
    holdings_cache: Arc<holdings_cache::HoldingsCache>,
    liquidity_manager: Arc<agent_logic::liquidity::LiquidityManager>,
    net_positions: Option<Arc<agent_logic::net_position::NetPositionTracker>>,
    no_restore: bool,
    version_info: Option<&str>,
    lp_shutdown: Shutdown,
) -> Result<
    Arc<
        dyn Fn() -> (
                Vec<agent_logic::state::SavedTicket>,
                Vec<agent_logic::state::SavedPendingV2>,
            ) + Send
            + Sync,
    >,
> {
    setup_rfq_v2_inner(
        config,
        v2cfg,
        quote_key,
        market_instrument_ids,
        rfq_handler,
        holdings_cache,
        liquidity_manager,
        net_positions,
        no_restore,
        version_info,
        lp_shutdown,
        V2RestoreSource::LoadFromDisk,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
async fn setup_rfq_v2_inner(
    config: &BaseConfig,
    v2cfg: &agent_logic::config::RfqV2Config,
    quote_key: &agent_logic::config::AtomicQuoteKey,
    market_instrument_ids: &std::collections::HashMap<String, (String, String)>,
    rfq_handler: Arc<rfq_handler::RfqHandler>,
    holdings_cache: Arc<holdings_cache::HoldingsCache>,
    liquidity_manager: Arc<agent_logic::liquidity::LiquidityManager>,
    net_positions: Option<Arc<agent_logic::net_position::NetPositionTracker>>,
    no_restore: bool,
    version_info: Option<&str>,
    lp_shutdown: Shutdown,
    restore_source: V2RestoreSource,
    shared_channel: Option<tonic::transport::Channel>,
) -> Result<
    Arc<
        dyn Fn() -> (
                Vec<agent_logic::state::SavedTicket>,
                Vec<agent_logic::state::SavedPendingV2>,
            ) + Send
            + Sync,
    >,
> {
    use holdings_cache::{CC_INSTRUMENT, instrument_key};

    let lp_config = config
        .liquidity_provider
        .as_ref()
        .ok_or_else(|| anyhow!("LP config required for RFQ V2"))?;

    // Ensure 1-hour PQ ML-DSA-65 session + rotation task is active for standalone setup_rfq_v2 callers.
    Box::pin(agent_logic::signer::SessionManager::ensure_for_config(
        config,
        None,
        Some(lp_shutdown.clone()),
    ))
    .await?;

    // Per-market V2 metadata: resolved instruments, expected venue shape,
    // split targets.
    let mut market_v2 = std::collections::HashMap::new();
    let mut market_instruments = std::collections::HashMap::new();
    let mut expected_venues = std::collections::HashMap::new();
    // Legacy per-market ladder candidates (instrument, market ladder,
    // default rung) — used only when the global per-instrument map is empty.
    type SplitCandidate = (split_worker::SplitInstrument, Vec<String>, Option<(rust_decimal::Decimal, u32)>);
    let mut legacy_split_candidates: Vec<SplitCandidate> = Vec::new();
    let mut skipped_markets: usize = 0;

    for market in &config.markets {
        if !market.enabled {
            continue;
        }
        let Some(rfq) = market.rfq.as_ref().filter(|r| r.enabled) else {
            continue;
        };
        let Some(v2m) = rfq.v2.as_ref().filter(|v| v.enabled) else {
            continue;
        };

        // A venue expecting a leg the registry cannot resolve never validates
        let ((base_ocid, base_admin), (quote_ocid, quote_admin)) =
            match market_legs(config, &market.market_id, market_instrument_ids) {
                Ok(legs) => legs,
                Err(e) => {
                    skipped_markets = skipped_markets.saturating_add(1);
                    tracing::error!("RFQ V2 disabled for {}: {:#}", market.market_id, e);
                    continue;
                }
            };
        let base_is_cc = base_ocid == "Amulet";
        let quote_is_cc = quote_ocid == "Amulet";
        let base_key = if base_is_cc {
            CC_INSTRUMENT.to_string()
        } else {
            instrument_key(&base_admin, &base_ocid)
        };
        let quote_key_instr = if quote_is_cc {
            CC_INSTRUMENT.to_string()
        } else {
            instrument_key(&quote_admin, &quote_ocid)
        };

        expected_venues.insert(
            market.market_id.clone(),
            venue_registry::ExpectedVenue {
                base_id: base_ocid.clone(),
                base_admin: base_admin.clone(),
                quote_id: quote_ocid.clone(),
                quote_admin: quote_admin.clone(),
            },
        );
        market_instruments.insert(
            market.market_id.clone(),
            rfq_v2::MarketInstruments {
                base_key: base_key.clone(),
                base_is_cc,
                quote_key: quote_key_instr.clone(),
                quote_is_cc,
            },
        );
        market_v2.insert(market.market_id.clone(), v2m.clone());

        let default_rung = market
            .base_order_size
            .as_ref()
            .and_then(|s| s.parse::<rust_decimal::Decimal>().ok())
            .map(|amt| (amt, lp_config.max_concurrent_rfqs as u32));
        legacy_split_candidates.push((
            split_worker::SplitInstrument {
                key: base_key,
                is_cc: base_is_cc,
                on_chain_id: base_ocid,
                admin: base_admin,
            },
            v2m.denominations.clone(),
            default_rung,
        ));
        legacy_split_candidates.push((
            split_worker::SplitInstrument {
                key: quote_key_instr,
                is_cc: quote_is_cc,
                on_chain_id: quote_ocid,
                admin: quote_admin,
            },
            v2m.denominations.clone(),
            default_rung,
        ));
    }

    // Split targets: ONE ladder per instrument. The global
    // [liquidity_provider.rfq_v2.denominations] map wins; without it, fall
    // back to per-market ladders applied to both legs (first market wins per
    // instrument).
    let split_targets: Vec<split_worker::SplitTarget> = if !v2cfg.denominations.is_empty() {
        split_targets_from_denominations(config, &v2cfg.denominations)
    } else {
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for (instr, denoms, default_rung) in legacy_split_candidates {
            let ladder = if denoms.is_empty() {
                default_rung
                    .map(|(amt, count)| vec![format!("{amt}x{count}")])
                    .unwrap_or_default()
            } else {
                denoms
            };
            if ladder.is_empty() || !seen.insert(instr.key.clone()) {
                continue;
            }
            out.push(split_worker::SplitTarget {
                instrument: instr,
                denominations: ladder,
            });
        }
        out
    };

    // Dust thresholds: an instrument's smallest ladder rung. Holdings below
    // it fund settles dust-first when few enough fit, else get swept into
    // rung-funded settles as extra inputs for consolidation.
    let mut dust_thresholds = std::collections::HashMap::new();
    for t in &split_targets {
        if let Ok(rungs) = split_worker::parse_splits(&t.denominations)
            && let Some(min) = rungs.iter().map(|(d, _)| *d).min()
        {
            dust_thresholds.insert(t.instrument.key.clone(), min);
        }
    }
    holdings_cache.set_dust_thresholds(dust_thresholds).await;

    // Merge worker across all ladder instruments (CC + utility). It gets the same
    // ladders as the split worker and leaves every size above its count.
    let mut merge_targets = split_targets.clone();
    // CC accumulates dust from fee payments even without a CC ladder, so
    // always merge it (by its number of holdings without a ladder).
    if !merge_targets.iter().any(|t| t.instrument.is_cc) {
        merge_targets.push(split_worker::SplitTarget::without_ladder(split_worker::SplitInstrument::cc()));
    }
    crate::merge_worker::spawn_merge_worker(
        config.clone(),
        holdings_cache.clone(),
        merge_targets,
        lp_shutdown.clone(),
    )?;

    if market_v2.is_empty() {
        return Err(anyhow!(
            "liquidity_provider.rfq_v2 is enabled but no enabled market has [markets.rfq.v2] enabled \
             with both instruments in the registry ({skipped_markets} skipped)"
        ));
    }

    let remote_keys = quote_key.remote_signer().map(|remote| remote.keys());
    let ticket_amounts = ticket_amounts_for(v2cfg, remote_keys.as_deref())?;
    let ticket_pool = (v2cfg.ticket_threshold_usd.is_some() || ticket_amounts.is_some())
        .then(|| Arc::new(ticket_pool::TicketPool::new()));
    let venue_registry = Arc::new(venue_registry::VenueRegistry::new(
        config.party_id.clone(),
        quote_key.pub_spki_hex.clone(),
        expected_venues,
    ));

    let quote_signer = agent_logic::signer::resolve_quote(quote_key, &config.private_key)?;
    let mut state = rfq_v2::RfqV2State::new(
        config.party_id.clone(),
        lp_config.name.clone(),
        config.synchronizer_id.clone(),
        quote_signer,
        v2cfg.clone(),
        market_v2,
        market_instruments,
        holdings_cache.clone(),
        ticket_pool.clone(),
        venue_registry.clone(),
        liquidity_manager,
        config.clone(),
        &split_targets,
    )
    .with_mid_prices(rfq_handler.mid_prices())
    .with_ticket_amounts(ticket_amounts);
    if let Some(tracker) = net_positions {
        state = state.with_net_positions(tracker);
    }
    let state = Arc::new(state);

    // RESTORE saved V2 state BEFORE any worker starts: an already-delivered
    // envelope is self-contained (the ledger verifies it), so the reservations
    // backing it must exist before the first ACS refresh could hand those
    // holdings to another selection.
    let restored_v2 = if no_restore {
        None
    } else {
        match restore_source {
            V2RestoreSource::Preloaded(pair) => pair,
            V2RestoreSource::LoadFromDisk => {
                agent_logic::state::load_state(&PathBuf::from("agent-state.json"))
                    .filter(|s| s.party_id == config.party_id)
                    .map(|saved| (saved.atomic_tickets, saved.pending_v2_quotes))
            }
        }
    };
    if let Some((atomic_tickets, pending_v2_quotes)) = restored_v2 {
        if let Some(pool) = &ticket_pool {
            pool.restore(atomic_tickets, rfq_v2::RfqV2State::restore_ttl_cap());
        }
        state.restore_pending(pending_v2_quotes).await;
    }

    // Remote mode: venues follow the signer's quote key; a retiring party winds them down
    if let Some(keys) = &remote_keys
        && venue_upkeep::start_pass(config, keys).await? == venue_upkeep::Outcome::WoundDown
    {
        return Err(anyhow!("the party is retiring: its RFQ V2 venues and tickets are wound down"));
    }

    // Initial venue discovery + validation (reuses caller's shared channel when provided)
    let mut discovery_client = match shared_channel {
        Some(ch) => DAppProviderClient::from_channel(
            ch,
            &config.party_id,
            &config.role,
            &config.private_key,
            config.token_ttl_secs,
            Some(config.node_name.as_str()),
            &config.ledger_service_public_key,
        )
        .context("RFQ V2: failed to create venue discovery client")?
        .with_request_timeout(std::time::Duration::from_secs(config.request_timeout_secs)),
        None => DAppProviderClient::new(
            &config.orderbook_grpc_url,
            &config.party_id,
            &config.role,
            &config.private_key,
            config.token_ttl_secs,
            Some(config.node_name.as_str()),
            &config.ledger_service_public_key,
            Some(config.connection_timeout_secs),
            Some(config.request_timeout_secs),
        )
        .await
        .context("RFQ V2: failed to create venue discovery client")?,
    };
    if let Err(e) = venue_registry.refresh(&mut discovery_client).await {
        tracing::error!("RFQ V2: initial venue refresh failed: {:#}", e);
    }
    let validated = venue_registry.validated_market_ids();

    // Workers exist whenever V2 is enabled (cache freshness, ticket refill,
    // splits) — the quoting stream additionally requires a validated venue.
    let (settle_tx, settle_rx) = tokio::sync::mpsc::unbounded_channel();
    updates_worker::spawn_updates_worker(
        config.clone(),
        holdings_cache.clone(),
        ticket_pool.clone(),
        venue_registry.clone(),
        settle_tx,
        v2cfg.updates_poll_interval_secs,
        lp_shutdown.clone(),
    )?;
    split_worker::spawn_maintenance_worker(
        config.clone(),
        holdings_cache,
        ticket_pool.clone(),
        split_targets,
        v2cfg.clone(),
        lp_shutdown.clone(),
    )?;

    if validated.is_empty() {
        if config.rfq_v2_only {
            // rfq_v2_only: no v1 to fall back to — without the atomic stream
            // the agent would quote nothing. Bubble up to the fail-loud arm.
            return Err(anyhow!(
                "RFQ V2 enabled but NO market has a validated AtomicDVP venue — \
                 run `atomic setup` and restart"
            ));
        }
        tracing::error!(
            "RFQ V2 enabled but NO market has a validated AtomicDVP venue — \
             atomic stream not started (v1 continues). Run `atomic setup` and restart."
        );
    } else {
        info!("RFQ V2 enabled for markets: {:?}", validated);
        let agent_version = version_info.unwrap_or("unknown").to_string();
        lp_stream::spawn_atomic_stream(
            config.clone(),
            rfq_handler,
            state.clone(),
            settle_rx,
            agent_version,
            lp_shutdown.clone(),
        )?;
    }

    let pool_for_snap = ticket_pool;
    let state_for_snap = state;
    Ok(Arc::new(move || {
        let tickets = pool_for_snap
            .as_ref()
            .map(|p| p.snapshot())
            .unwrap_or_default();
        let pending = state_for_snap.snapshot_pending();
        (tickets, pending)
    }))
}

/// RFQ V2's amount thresholds: the configured ones; in remote mode the stricter of those and
/// the signer's, which always apply (an instrument missing on either side is unlisted).
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn ticket_amounts_for(
    v2cfg: &agent_logic::config::RfqV2Config,
    remote: Option<&agent_logic::signer::RemoteKeys>,
) -> Result<Option<signing_gate::policy::tickets::TicketThresholds>> {
    let configured = v2cfg.ticket_thresholds()?;
    let Some(remote) = remote else {
        return Ok(configured);
    };
    let configured = configured.unwrap_or_default();
    let differ = configured.differences(&remote.thresholds);
    if !differ.is_empty() {
        warn!(
            "RFQ V2: ticket thresholds differ from the operational signer's for {}; the stricter apply",
            differ.join(", ")
        );
    }
    Ok(Some(configured.stricter(&remote.thresholds)))
}

/// Both legs of `market_id` as on-chain (id, admin): server market data, else the
/// market id split. An error names a leg the registry cannot resolve.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn market_legs(
    config: &BaseConfig,
    market_id: &str,
    market_instrument_ids: &std::collections::HashMap<String, (String, String)>,
) -> Result<((String, String), (String, String))> {
    let (base, quote) = market_instrument_ids
        .get(market_id)
        .cloned()
        .unwrap_or_else(|| {
            let parts: Vec<&str> = market_id.split('-').collect();
            match parts.as_slice() {
                [base, quote] => (base.to_string(), quote.to_string()),
                _ => (market_id.to_string(), String::new()),
            }
        });
    Ok((
        config.try_resolve_instrument(&base)?,
        config.try_resolve_instrument(&quote)?,
    ))
}

/// Both legs of every enabled market, as on-chain id and admin; one traded twice comes twice. A
/// market with a leg that the registry cannot resolve was disabled at startup.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn enabled_market_instruments(
    config: &BaseConfig,
    market_instrument_ids: &std::collections::HashMap<String, (String, String)>,
) -> Vec<(String, String)> {
    config
        .enabled_markets()
        .into_iter()
        .filter_map(|market| market_legs(config, &market.market_id, market_instrument_ids).ok())
        .flat_map(|(base, quote)| [base, quote])
        .collect()
}

/// What an agent needs to know of its holdings: everything with blobs for RFQ V2, which
/// discloses them. Otherwise CC to pay with, and the tokens of its markets when it merges.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn agent_holdings_need(
    config: &BaseConfig,
    rfq_v2_active: bool,
    market_instrument_ids: &std::collections::HashMap<String, (String, String)>,
) -> holdings_cache::HoldingsNeed {
    if rfq_v2_active {
        return holdings_cache::HoldingsNeed::default();
    }
    let mut need = holdings_cache::HoldingsNeed::cc();
    if config.merge_threshold.is_some() {
        let instruments = need.instruments.get_or_insert_default();
        for (id, admin) in enabled_market_instruments(config, market_instrument_ids) {
            let key = holdings_cache::instrument_key(&admin, &id);
            if id != "Amulet" && !instruments.contains(&key) {
                instruments.push(key);
            }
        }
    }
    need
}

/// What a fill loop needs to know of its holdings: everything with blobs for atomic swaps.
/// A multicall settlement reads its own legs, and only its fees are paid from the cache.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn fill_holdings_need(atomic: bool) -> holdings_cache::HoldingsNeed {
    if atomic { holdings_cache::HoldingsNeed::default() } else { holdings_cache::HoldingsNeed::cc() }
}

/// Disable every enabled market with a leg the registry cannot resolve, with one
/// ERROR each; returns how many. Entries already disabled are not checked.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn disable_unresolvable_markets(
    config: &mut BaseConfig,
    market_instrument_ids: &std::collections::HashMap<String, (String, String)>,
) -> usize {
    let unresolvable: Vec<(usize, anyhow::Error)> = config
        .markets
        .iter()
        .enumerate()
        .filter(|(_, market)| market.enabled)
        .filter_map(|(i, market)| {
            market_legs(config, &market.market_id, market_instrument_ids)
                .err()
                .map(|e| (i, e))
        })
        .collect();
    for (i, e) in &unresolvable {
        if let Some(market) = config.markets.get_mut(*i) {
            tracing::error!(
                "Market {} disabled for quoting and orders: {:#}",
                market.market_id,
                e
            );
            market.enabled = false;
        }
    }
    unresolvable.len()
}

/// One split target per ladder whose instrument resolves (Canton Coin's admin
/// falls back to the DSO party); any other ladder is skipped with a WARN.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn split_targets_from_denominations(
    config: &BaseConfig,
    denominations: &std::collections::HashMap<String, Vec<String>>,
) -> Vec<split_worker::SplitTarget> {
    let mut out = Vec::new();
    for (symbol, ladder) in denominations {
        let (on_chain_id, admin) = match config.try_resolve_instrument(symbol) {
            Ok(resolved) => resolved,
            Err(e) => {
                tracing::warn!("rfq_v2.denominations: {:#} — ladder ignored", e);
                continue;
            }
        };
        out.push(split_worker::SplitTarget {
            instrument: split_worker::SplitInstrument::new(on_chain_id, admin),
            denominations: ladder.clone(),
        });
    }
    out
}

/// What an agent without RFQ V2 merges: Canton Coin and the tokens of its enabled markets.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn merge_targets_without_ladders(
    config: &BaseConfig,
    market_instrument_ids: &std::collections::HashMap<String, (String, String)>,
) -> Vec<split_worker::SplitTarget> {
    let mut seen = std::collections::HashSet::new();
    let tokens = enabled_market_instruments(config, market_instrument_ids)
        .into_iter()
        .map(|(on_chain_id, admin)| split_worker::SplitInstrument::new(on_chain_id, admin));
    std::iter::once(split_worker::SplitInstrument::cc())
        .chain(tokens)
        .filter(|instrument| seen.insert(instrument.key.clone()))
        .map(split_worker::SplitTarget::without_ladder)
        .collect()
}

/// How long a fill waits for another fill's lease in signer mode.
const FILL_LEASE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

/// Run a buyer/seller fill loop with background settlement processing
#[allow(clippy::too_many_arguments)]
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub async fn run_fill(
    config: BaseConfig,
    direction: fill_loop::FillDirection,
    market: String,
    amount: f64,
    price_limit: Option<f64>,
    min_settlement: f64,
    max_settlement: Option<f64>,
    interval: u64,
    atomic: bool,
    fee_tokens: Vec<String>,
    verbose: bool,
    dry_run: bool,
    force: bool,
    confirm: bool,
) -> Result<()> {
    env::validate()?;
    let dir_str = match direction {
        fill_loop::FillDirection::Buy => "buy",
        fill_loop::FillDirection::Sell => "sell",
    };
    info!(
        "Starting {} mode: market={}, amount={}, interval={}s{}{}",
        dir_str,
        market,
        amount,
        interval,
        if atomic { " (atomic RFQ V2)" } else { "" },
        if atomic && !fee_tokens.is_empty() {
            format!(" fee_tokens={fee_tokens:?}")
        } else {
            String::new()
        }
    );
    if !atomic && !fee_tokens.is_empty() {
        warn!("--fee-token only applies to --atomic (RFQ V2) fills — ignored on the v1 path");
    }
    let (fee_tokens, prune_fee_tokens) = fill_loop::fill_fee_tokens(fee_tokens, &config.rfq_v2_fee_tokens);

    // Check for saved fill state; in signer mode it is the fill's own, under the fill lease
    let state_file = PathBuf::from("agent-state.json");
    let store = agent_logic::store::installed();
    let _fill_lease = match &store {
        Some(handle) => Some(handle.lease(agent_logic::store::lease::FILL, FILL_LEASE_WAIT).await.map_err(|e| {
            match e.downcast_ref::<agent_logic::store::LeaseBusy>() {
                Some(_) => anyhow::anyhow!("another fill of this agent is running; retry when it finishes"),
                None => e,
            }
        })?),
        None => None,
    };
    let saved_fill_state = match &store {
        Some(handle) => fill_loop::load_fill_state_from(handle, &config.party_id)?,
        None => fill_loop::load_fill_state(&state_file, &config.party_id)?,
    };

    let confirm_lock = agent_logic::confirm::new_confirm_lock();
    let fill_lm = agent_logic::liquidity::LiquidityManager::new(
        config.fee_reserve_cc,
        config.liquidity_margin,
        config.flow_ema_window_hours,
        config.depletion_max_hours,
        config.depletion_min_hours,
    );
    fill_lm
        .set_settlement_traffic(agent_logic::liquidity::settlement_traffic_cc(config.settlement_traffic_cc))
        .await;
    // The backend's ACS, merge and payment-queue workers stop on the fill loop's end or a Ctrl-C or
    // SIGTERM (`runner::stop_signal`), which reaches this listener and the fill loop's alike.
    let fill_backend_shutdown = Shutdown::new();
    // A dry run archives no session certificate beside the state file
    agent_logic::signer::SessionManager::ensure_for_config(
        &config,
        (!dry_run).then_some(state_file.as_path()),
        Some(fill_backend_shutdown.clone()),
    )
    .await?;
    control_survey::spawn_summary(fill_backend_shutdown.clone(), &config);
    let s = fill_backend_shutdown.clone();
    let ctrl_c = agent_logic::supervise::try_spawn("fill backend Ctrl-C", async move {
        match agent_logic::runner::stop_signal().await {
            Ok(()) => s.signal(),
            Err(e) => warn!("Ctrl-C listener unavailable ({e}); the fill backend stops with the fill loop"),
        }
    });
    let holdings_cache = holdings_cache::HoldingsCache::new(false);
    holdings_cache.set_need(fill_holdings_need(atomic));
    let backend = CloudSettlementBackend::new(
        config.clone(),
        verbose,
        dry_run,
        force,
        confirm,
        confirm_lock.clone(),
        fill_lm,
        fill_backend_shutdown.clone(),
        holdings_cache,
    )?;

    // CC-only merge for the fill path, which has no ladders. Its merges are real
    // transactions, so a dry run has none.
    if !dry_run {
        crate::merge_worker::spawn_merge_worker(
            config.clone(),
            backend.holdings_cache().clone(),
            vec![split_worker::SplitTarget::without_ladder(split_worker::SplitInstrument::cc())],
            fill_backend_shutdown.clone(),
        )?;
    }

    // The fill loop doesn't use the settlement-machine / payment-queue paths.
    // It settles each accepted quote atomically via MulticallSettler.
    let settler = Arc::new(MulticallSettler {
        config: config.clone(),
        amulet_cache: backend.amulet_cache().clone(),
        verbose,
        dry_run,
        force,
        confirm,
        confirm_lock: confirm_lock.clone(),
        fee_debits: accept_settle::FeeDebits::default(),
        channel: Arc::new(tokio::sync::OnceCell::new()),
    });

    // RFQ V2 taker driver — shares the backend's holdings cache (its ACS
    // worker populates every instrument, blobs included, when `atomic`).
    let atomic_swapper = atomic.then(|| {
        Arc::new(atomic_swap::AtomicSwapper {
            config: config.clone(),
            cache: backend.holdings_cache().clone(),
            // The fill backend's cache is reserve-off, so this is inert; it
            // matters only when a reserve-enabled cache is shared in.
            spend_reserve: false,
            verbose,
            dry_run,
            force,
            confirm,
            confirm_lock,
        })
    });

    let params = fill_loop::FillParams {
        direction,
        market_id: market,
        total_amount: amount,
        price_limit,
        min_settlement,
        max_settlement: max_settlement.unwrap_or(amount),
        interval_secs: interval,
        atomic,
        fee_tokens,
        prune_fee_tokens,
        dry_run,
    };

    // Keep `backend` alive so its ACS worker keeps refreshing amulets until return.
    let _backend_guard = backend;
    let result = fill_loop::run_fill_loop_in(
        config,
        settler,
        params,
        atomic_swapper,
        saved_fill_state,
        store.is_none().then_some(state_file),
        store.clone(),
    )
    .await;
    // Signal backend shutdown on natural completion too — covers paths where
    // the fill loop returns without a Ctrl-C (target filled, error, etc.).
    fill_backend_shutdown.signal();
    if let Some(ctrl_c) = ctrl_c {
        ctrl_c.abort();
    }
    result
}

/// Longest wait to update the shared mid-price map; a busy map skips the update.
const MID_WRITE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

/// Insert (`Some`) or evict (`None`) one market's mid. Returns whether an entry
/// was there before, or `None` when the map stayed busy and nothing changed.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
async fn write_mid(
    mid_prices: &tokio::sync::RwLock<std::collections::HashMap<String, agent_logic::pool_impact::MarketMid>>,
    market_id: &str,
    entry: Option<agent_logic::pool_impact::MarketMid>,
    within: std::time::Duration,
) -> Option<bool> {
    let Ok(mut map) = tokio::time::timeout(within, mid_prices.write()).await else {
        warn!("Mid-price poller: {} not updated, price map busy for {:?}", market_id, within);
        return None;
    };
    Some(match entry {
        Some(e) => map.insert(market_id.to_string(), e).is_some(),
        None => map.remove(market_id).is_some(),
    })
}

type MidPrices = tokio::sync::RwLock<std::collections::HashMap<String, agent_logic::pool_impact::MarketMid>>;

/// Empty the mid-price map within `within`; false when it stayed busy.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
async fn clear_mids(mid_prices: &MidPrices, within: std::time::Duration) -> bool {
    match tokio::time::timeout(within, mid_prices.write()).await {
        Ok(mut map) => {
            map.clear();
            true
        }
        Err(_) => false,
    }
}

/// Empties the mid-price map when a poller run ends other than by shutdown.
struct ClearMidsOnDrop(Option<Arc<MidPrices>>);

#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
impl ClearMidsOnDrop {
    fn disarm(mut self) {
        self.0 = None;
    }
}

#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
impl Drop for ClearMidsOnDrop {
    fn drop(&mut self) {
        let Some(mids) = self.0.take() else { return };
        if let Ok(mut map) = mids.try_write() {
            map.clear();
            return;
        }
        let _ = supervise::try_spawn("mid-price clear", async move {
            if !clear_mids(&mids, MID_WRITE_TIMEOUT).await {
                warn!("Mid-price poller: price map busy; stale mids not cleared");
            }
        });
    }
}

/// Mid-price poller — the ONLY writer to `RfqHandler::mid_prices()`. Feeds V1
/// quoting, RFQ V2 pricing/confirm-time mid checks, and the LIQUIDITY
/// heartbeat's USD-bucket histogram, so it must run whenever the agent is in
/// LP mode — including `rfq_v2_only` mode, where the V1 settlement stream is
/// never opened. `run_cloud_agent` spawns it once per process;
/// `run_lp_settlement_stream` does NOT spawn it.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn spawn_mid_price_poller(
    price_config: BaseConfig,
    mid_prices: Arc<MidPrices>,
    price_markets: Vec<String>,
    price_shutdown: Shutdown,
) -> Result<()> {
    let s = price_shutdown.clone();
    supervise::spawn_supervised("mid-price poller", price_shutdown, supervise::Policy::Restart, move || {
        mid_price_poller(price_config.clone(), Arc::clone(&mid_prices), price_markets.clone(), s.clone())
    })?;
    Ok(())
}

/// One run of the mid-price poller; it starts from an empty price map.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
async fn mid_price_poller(
    price_config: BaseConfig,
    mid_prices: Arc<MidPrices>,
    price_markets: Vec<String>,
    price_shutdown: Shutdown,
) {
    use agent_logic::client::OrderbookClient;
    use agent_logic::pool_impact::{MarketMid, PoolDepth};

    let stale_guard = ClearMidsOnDrop(Some(Arc::clone(&mid_prices)));
    while !clear_mids(&mid_prices, MID_WRITE_TIMEOUT).await {
        warn!("Mid-price poller: price map busy for {:?}; retrying the reset", MID_WRITE_TIMEOUT);
        if price_shutdown.is_shutting_down() {
            stale_guard.disarm();
            return;
        }
    }

    let poll_interval = std::time::Duration::from_secs(10);
    // Inner future returns when the poller has nothing left to do (shutdown
    // observed at any sleep / top-of-loop check). Single log site below.
    let result: Result<(), ()> = async {
        if price_shutdown.sleep(std::time::Duration::from_secs(2)).await {
            return Err(());
        }

        // Retry client creation forever (backoff capped at 60s): a one-off
        // connect failure at startup must not permanently kill the poller —
        // without it mid_prices stays empty and the LP never quotes RFQs.
        let mut client = {
            let mut backoff = std::time::Duration::from_secs(5);
            loop {
                match OrderbookClient::new(&price_config).await {
                    Ok(c) => break c,
                    Err(e) => {
                        tracing::warn!(
                            "Mid-price poller: failed to create client ({}); retrying in {:?}",
                            e, backoff
                        );
                        if price_shutdown.sleep(backoff).await {
                            return Err(());
                        }
                        backoff = backoff.saturating_mul(2).min(std::time::Duration::from_secs(60));
                    }
                }
            }
        };

        loop {
            if price_shutdown.is_shutting_down() {
                return Err(());
            }
            for market_id in &price_markets {
                match client.get_price(market_id).await {
                    Ok(resp) => {
                        let mid = match (resp.bid, resp.ask) {
                            (Some(b), Some(a)) if b > 0.0 && a > 0.0 => (b + a) / 2.0,
                            _ => resp.last,
                        };
                        if mid > 0.0 && mid.is_finite() {
                            // Any size reference rides the same response
                            // and shares one entry with the mid.
                            let entry = MarketMid {
                                mid,
                                pool_depth: resp
                                    .pool_depth
                                    .as_ref()
                                    .and_then(PoolDepth::from_proto),
                            };
                            if write_mid(&mid_prices, market_id, Some(entry), MID_WRITE_TIMEOUT).await
                                == Some(false)
                            {
                                tracing::info!(
                                    "Mid-price poller: {} price available ({}); RFQ quoting enabled",
                                    market_id, mid
                                );
                            }
                        } else {
                            // NO PRICE = NO QUOTES: evict so price_rfq
                            // rejects (TemporarilyUnavailable) instead of
                            // quoting off a stale mid.
                            if write_mid(&mid_prices, market_id, None, MID_WRITE_TIMEOUT).await == Some(true) {
                                tracing::warn!(
                                    "Mid-price poller: {} returned non-positive mid ({}); \
                                     evicting — RFQ quoting paused",
                                    market_id, mid
                                );
                            }
                        }
                    }
                    Err(e) => {
                        // NO PRICE = NO QUOTES. Evict rather than quote
                        // off the last-known mid; warn on the transition.
                        if write_mid(&mid_prices, market_id, None, MID_WRITE_TIMEOUT).await == Some(true) {
                            tracing::warn!(
                                "Mid-price poller: {} has NO price ({}); evicting stale mid — \
                                 RFQ quoting paused until the price returns",
                                market_id, e
                            );
                        } else {
                            tracing::debug!("Mid-price poller: {} error: {}", market_id, e);
                        }
                    }
                }
            }
            if price_shutdown.sleep(poll_interval).await {
                return Err(());
            }
        }
    }
    .await;
    if result.is_err() {
        info!("Mid-price poller shutting down");
    }
    stale_guard.disarm();
}

// ============================================================================
// Info commands
// ============================================================================

#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub fn prost_struct_to_json(s: &prost_types::Struct) -> serde_json::Value {
    let map = s
        .fields
        .iter()
        .map(|(k, v)| (k.clone(), prost_value_to_json(v)))
        .collect();
    serde_json::Value::Object(map)
}

#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub fn prost_value_to_json(v: &prost_types::Value) -> serde_json::Value {
    match &v.kind {
        Some(prost_types::value::Kind::NullValue(_)) => serde_json::Value::Null,
        Some(prost_types::value::Kind::NumberValue(n)) => serde_json::Value::Number(
            serde_json::Number::from_f64(*n).unwrap_or_else(|| serde_json::Number::from(0)),
        ),
        Some(prost_types::value::Kind::StringValue(s)) => serde_json::Value::String(s.clone()),
        Some(prost_types::value::Kind::BoolValue(b)) => serde_json::Value::Bool(*b),
        Some(prost_types::value::Kind::StructValue(s)) => prost_struct_to_json(s),
        Some(prost_types::value::Kind::ListValue(l)) => {
            serde_json::Value::Array(l.values.iter().map(prost_value_to_json).collect())
        }
        None => serde_json::Value::Null,
    }
}

pub fn format_value(val: &serde_json::Value) -> String {
    match val {
        serde_json::Value::String(s) => s.clone(),
        serde_json::Value::Number(n) => n.to_string(),
        serde_json::Value::Bool(b) => b.to_string(),
        serde_json::Value::Null => "null".to_string(),
        _ => val.to_string(),
    }
}

pub fn print_json_value(value: &serde_json::Value, indent: usize) {
    let prefix = "   ".repeat(indent);
    match value {
        serde_json::Value::Object(map) => {
            for (key, val) in map {
                match val {
                    serde_json::Value::Object(_) => {
                        println!("{}{}:", prefix, key);
                        print_json_value(val, indent.saturating_add(1));
                    }
                    serde_json::Value::Array(arr) if arr.first().is_some_and(serde_json::Value::is_object) => {
                        println!("{}{}:", prefix, key);
                        for (i, item) in arr.iter().enumerate() {
                            println!("{}   [{}]:", prefix, i);
                            print_json_value(item, indent.saturating_add(2));
                        }
                    }
                    serde_json::Value::Array(arr) => {
                        if arr.is_empty() {
                            println!("{}{}: []", prefix, key);
                        } else {
                            let items: Vec<String> = arr.iter().map(format_value).collect();
                            println!("{}{}: [{}]", prefix, key, items.join(", "));
                        }
                    }
                    _ => {
                        println!("{}{}: {}", prefix, key, format_value(val));
                    }
                }
            }
        }
        serde_json::Value::Array(arr) => {
            for (i, item) in arr.iter().enumerate() {
                println!("{}[{}]:", prefix, i);
                print_json_value(item, indent.saturating_add(1));
            }
        }
        _ => println!("{}{}", prefix, format_value(value)),
    }
}

pub fn print_info_list_table(contracts: &[orderbook_proto::ledger::ActiveContractInfo]) {
    if contracts.is_empty() {
        println!("No contracts found.");
        return;
    }

    println!("Found {} contracts:\n", contracts.len());

    for (i, contract) in contracts.iter().enumerate() {
        println!("Contract #{}:", i.saturating_add(1));
        println!("   Contract ID: {}", contract.contract_id);
        println!("   Template ID: {}", contract.template_id);
        println!("   Payload:");
        if let Some(args) = &contract.create_arguments {
            let json = prost_struct_to_json(args);
            print_json_value(&json, 2);
        }
        println!();
    }
}

pub fn print_info_list_count(contracts: &[orderbook_proto::ledger::ActiveContractInfo]) {
    let mut template_counts: std::collections::HashMap<String, usize> =
        std::collections::HashMap::new();
    for contract in contracts {
        let count = template_counts.entry(contract.template_id.clone()).or_insert(0);
        *count = count.saturating_add(1);
    }

    println!("{:>6}  Template", "Count");
    println!("{}", "-".repeat(120));

    let mut sorted: Vec<_> = template_counts.iter().collect();
    sorted.sort_by(|a, b| b.1.cmp(a.1));

    for (template, count) in sorted {
        println!("{:>6}  {}", count, template);
    }

    println!("{}", "-".repeat(120));
    println!("{:>6}  Total", contracts.len());
}

/// `id` cut to its first 12 and last 8 bytes when longer than 24; the whole id if it cannot be cut.
fn short_id(id: &str) -> String {
    let tail = id.len().checked_sub(8).and_then(|start| id.get(start..));
    match (id.get(..12), tail) {
        (Some(head), Some(tail)) if id.len() > 24 => format!("{head}...{tail}"),
        _ => id.to_string(),
    }
}

fn composite_root_status(has_root_p384: bool, has_root_mldsa65: bool) -> &'static str {
    match (has_root_p384, has_root_mldsa65) {
        (true, true) => "online",
        (false, false) => "detached (cold root)",
        (true, false) | (false, true) => "INVALID (partial: 1 of 2 root private keys)",
    }
}

fn print_party_info(config: &BaseConfig) {
    if let agent_logic::secret::SealedPartyKey::CompositeP384MlDsa65(comp) = &config.private_key {
        let root_status =
            composite_root_status(comp.root_p384.is_some(), comp.root_mldsa65.is_some());
        let root_p384_fp = message_signing::PartyPublicKey::EcP384(comp.root_p384_spki)
            .canton_fingerprint();
        let root_mldsa_fp = message_signing::PartyPublicKey::MlDsa65(comp.root_mldsa65_spki)
            .canton_fingerprint();
        let op_p384_fp = agent_logic::config::derive_party_public_key(
            &agent_logic::secret::SealedPartyKey::EcP384(comp.op_p384.clone()),
        )
        .map(|pk| pk.canton_fingerprint())
        .unwrap_or_else(|_| "(invalid)".to_string());
        let op_mldsa_fp = agent_logic::config::derive_party_public_key(&comp.op_mldsa65)
            .map(|pk| pk.canton_fingerprint())
            .unwrap_or_else(|_| "(invalid)".to_string());
        let node = (!config.node_name.trim().is_empty()).then_some(config.node_name.as_str());
        print!(
            "{}",
            format_composite_party_info(
                &config.party_id,
                root_status,
                Some(&root_p384_fp),
                Some(&root_mldsa_fp),
                Some(&op_p384_fp),
                Some(&op_mldsa_fp),
                node,
            )
        );
        return;
    }
    println!("Party ID: {}", config.party_id);
    println!("Public key: {}", config.public_key_hex);
    println!("Node name: {}", config.node_name);
}

pub async fn run_info(config: BaseConfig, command: InfoCommands) -> Result<()> {
    if let InfoCommands::Party = &command {
        print_party_info(&config);
        return Ok(());
    }

    let mut client = DAppProviderClient::new(
        &config.orderbook_grpc_url,
        &config.party_id,
        &config.role,
        &config.private_key,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
        Some(config.connection_timeout_secs),
        Some(config.request_timeout_secs),
    )
    .await?;

    match command {
        InfoCommands::List { template, count } => {
            let filters: Vec<String> = template.into_iter().collect();
            let contracts = client.get_active_contracts(&filters).await?;
            if count {
                print_info_list_count(&contracts);
            } else {
                print_info_list_table(&contracts);
            }
        }
        InfoCommands::Party => print_party_info(&config),
        InfoCommands::Balance => {
            let balances = client.get_balances().await?;
            if balances.is_empty() {
                println!("No balances found");
            } else {
                for b in &balances {
                    let name = if b.is_canton_coin {
                        "CC".to_string()
                    } else {
                        b.instrument_id.clone()
                    };
                    println!(
                        "{}: {} (locked: {}, unlocked: {})",
                        name, b.total_amount, b.locked_amount, b.unlocked_amount
                    );
                }
            }
        }
        InfoCommands::PrepaidTraffic => {
            let pt = client.get_prepaid_traffic_balance().await?;
            println!("\n=== Prepaid Traffic Balance ===\n");
            println!("Balance:           {} CC", pt.balance_cc);
            println!("Credit limit:      {} CC", pt.credit_limit_cc);
            println!("Available:         {} CC", pt.available_cc);
            println!("Total credited:    {} CC", pt.total_credited_cc);
            println!("Total debited:     {} CC", pt.total_debited_cc);
        }
        InfoCommands::Network => {
            print_network_info(&client.get_dso_rates().await?);
        }
    }

    Ok(())
}

/// The line a command's dry run ends with: it submitted nothing.
pub const DRY_RUN_NOTHING_SUBMITTED: &str = "Dry run: nothing was submitted.";

/// What a command prints once its transaction went through: `done` with its update id; under
/// `--dry-run`, which submits nothing and so has no update id, that nothing was submitted.
pub(crate) fn submitted_line(
    dry_run: bool,
    update_id: &str,
    done: impl FnOnce(&str) -> String,
) -> String {
    if dry_run {
        DRY_RUN_NOTHING_SUBMITTED.to_string()
    } else {
        done(update_id)
    }
}

// ============================================================================
// Preapproval commands
// ============================================================================

pub async fn run_preapproval(
    config: BaseConfig,
    command: PreapprovalCommands,
    verbose: bool,
    dry_run: bool,
    force: bool,
    confirm: bool,
) -> Result<()> {
    let mut client = DAppProviderClient::new(
        &config.orderbook_grpc_url,
        &config.party_id,
        &config.role,
        &config.private_key,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
        Some(config.connection_timeout_secs),
        Some(config.request_timeout_secs),
    )
    .await?;

    match command {
        PreapprovalCommands::Request {
            instrument_admin,
            replace,
        } => {
            // An unscoped preapproval already covers every instrument of this
            // admin; checked before resolving the operator so an unknown admin
            // cannot mask "nothing to do".
            if !replace
                && client.get_preapprovals().await?.iter().any(|p| {
                    p.receiver == config.party_id
                        && p.instrument_admin == instrument_admin
                        && p.instrument_allowances.is_empty()
                })
            {
                println!(
                    "Preapproval for admin {} already exists; nothing to do (pass --replace to create another).",
                    instrument_admin
                );
                return Ok(());
            }
            // Resolve the operator party from the faucet instrument list,
            // matching the requested registry/admin.
            let faucet_instruments = client
                .list_faucet_instruments()
                .await
                .context("Failed to fetch faucet instruments from payments-rpc")?;
            let operator = operator_for_registry(&faucet_instruments, &instrument_admin)?;
            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    "Create CIP-56 Preapproval",
                    &format!(
                        "party: {}, admin: {}, operator: {}",
                        config.party_id, instrument_admin, operator
                    ),
                )
                .await?;
            }
            let expectation = OperationExpectation::RequestPreapproval {
                party: config.party_id.clone(),
                operator: named_party(&operator),
                instrument_admin: named_party(&instrument_admin),
            };
            let result = client
                .submit_transaction(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::RequestPreapproval as i32,
                        params: Some(Params::RequestPreapproval(RequestPreapprovalParams {
                            instrument_admin,
                            instrument_allowances: vec![],
                            operator,
                        })),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await?;
            println!(
                "{}",
                submitted_line(dry_run, &result.update_id, |id| format!(
                    "CIP-56 preapproval created, update id: {id}"
                ))
            );
        }
        PreapprovalCommands::Fetch => {
            let preapprovals = client.get_preapprovals().await?;
            if preapprovals.is_empty() {
                println!("No preapprovals found");
            } else {
                for p in &preapprovals {
                    let allowances = if p.instrument_allowances.is_empty() {
                        "all".to_string()
                    } else {
                        p.instrument_allowances
                            .iter()
                            .map(|a| a.id.as_str())
                            .collect::<Vec<_>>()
                            .join(", ")
                    };
                    println!(
                        "{}: operator={} receiver={} admin={} instruments=[{}]",
                        p.contract_id, p.operator, p.receiver, p.instrument_admin, allowances
                    );
                }
            }
        }
        PreapprovalCommands::Check | PreapprovalCommands::Sync => {
            let create = matches!(command, PreapprovalCommands::Sync);
            let advertised = client
                .list_faucet_instruments()
                .await
                .context("Failed to fetch preapproval targets")?;
            let held = client.get_preapprovals().await?;
            let (targets, warnings) =
                preapproval_targets(&held, &advertised, &config.dso_party, &config.party_id);

            // The state column is driven by `targets` so the table and the
            // summary below can never disagree.
            let needed: std::collections::HashSet<&str> =
                targets.iter().map(|t| t.admin.as_str()).collect();
            println!("Preapproval targets advertised by the server:");
            for inst in &advertised {
                let mine = |p: &&PreapprovalInfo| {
                    p.receiver == config.party_id && p.instrument_admin == inst.registry
                };
                let scoped = held
                    .iter()
                    .filter(mine)
                    .any(|p| !p.instrument_allowances.is_empty());
                let state = if inst.token_name == "Amulet" || inst.registry == config.dso_party {
                    "CC — Splice path, not checked here".to_string()
                } else if needed.contains(inst.registry.as_str()) {
                    if scoped {
                        "MISSING (only a scoped preapproval is held)".to_string()
                    } else {
                        "MISSING".to_string()
                    }
                } else {
                    "held".to_string()
                };
                println!(
                    "  {:<10} admin={} operator={} -> {}",
                    inst.token_name, inst.registry, inst.operator, state
                );
            }
            let advertised_admins: std::collections::HashSet<&str> =
                advertised.iter().map(|i| i.registry.as_str()).collect();
            let stale: Vec<&PreapprovalInfo> = held
                .iter()
                .filter(|p| {
                    p.receiver == config.party_id
                        && !advertised_admins.contains(p.instrument_admin.as_str())
                })
                .collect();
            if !stale.is_empty() {
                println!("Held for admins the server does not advertise:");
                for p in stale {
                    println!("  admin={} operator={}", p.instrument_admin, p.operator);
                }
            }
            for w in &warnings {
                println!("Warning: {}", w);
            }

            if targets.is_empty() {
                println!("\nNothing to create.");
            } else if !create {
                println!(
                    "\n{} registry/registries need a CIP-56 preapproval; run `preapproval sync`.",
                    targets.len()
                );
            } else {
                if confirm && !dry_run {
                    let lock = agent_logic::confirm::new_confirm_lock();
                    agent_logic::confirm::confirm_transaction(
                        &lock,
                        "Create CIP-56 Preapprovals",
                        &format!(
                            "party: {}, admins: {}",
                            config.party_id,
                            targets
                                .iter()
                                .map(|t| t.admin.as_str())
                                .collect::<Vec<_>>()
                                .join(", ")
                        ),
                    )
                    .await?;
                }
                let mut failures: Vec<String> = Vec::new();
                for t in &targets {
                    println!(
                        "Creating CIP-56 preapproval for admin={} (instruments: {})...",
                        t.admin,
                        t.labels.join(", ")
                    );
                    let expectation = OperationExpectation::RequestPreapproval {
                        party: config.party_id.clone(),
                        operator: named_party(&t.operator),
                        instrument_admin: named_party(&t.admin),
                    };
                    match client
                        .submit_transaction(
                            PrepareTransactionRequest {
                                operation: TransactionOperation::RequestPreapproval as i32,
                                params: Some(Params::RequestPreapproval(
                                    RequestPreapprovalParams {
                                        instrument_admin: t.admin.clone(),
                                        instrument_allowances: vec![],
                                        operator: t.operator.clone(),
                                    },
                                )),
                                request_signature: None,
                                controller_command: None,
                            },
                            &expectation,
                            verbose,
                            dry_run,
                            force,
                        )
                        .await
                    {
                        Ok(r) if r.success => println!("Created (update {}).", r.update_id),
                        Ok(_) => println!("Dry run — not submitted."),
                        Err(e) => {
                            println!("Warning: admin={} failed: {:#}", t.admin, e);
                            failures.push(t.admin.clone());
                        }
                    }
                }
                if !failures.is_empty() {
                    anyhow::bail!("{} preapproval(s) failed: {}", failures.len(), failures.join(", "));
                }
            }
        }
    }

    Ok(())
}

// ============================================================================
// Subscription payment commands
// ============================================================================

pub async fn run_subscription(
    config: BaseConfig,
    command: SubscriptionCommands,
    verbose: bool,
    dry_run: bool,
    force: bool,
    confirm: bool,
) -> Result<()> {
    let mut client = DAppProviderClient::new(
        &config.orderbook_grpc_url,
        &config.party_id,
        &config.role,
        &config.private_key,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
        Some(config.connection_timeout_secs),
        Some(config.request_timeout_secs),
    )
    .await?;

    match command {
        SubscriptionCommands::RequestPrepaid {
            amount,
            limit,
            locked_amount,
            lock_days,
            description,
            reference,
        } => {
            let app = config.settlement_operator.clone();
            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    "Request subscription prepaid",
                    &format!("app: {}, amount: {}/day, limit: {}", app, amount, limit),
                )
                .await?;
            }
            let expectation = OperationExpectation::RequestRecurringPrepaid {
                party: config.party_id.clone(),
                app_party: app.clone(),
                amount: amount.clone(),
                limit: Some(limit.clone()),
                locked_amount: Some(locked_amount.clone()),
                lock_days: Some(lock_days),
            };
            let result = client
                .submit_transaction(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::RequestRecurringPrepaid as i32,
                        params: Some(Params::RequestRecurringPrepaid(
                            RequestRecurringPrepaidParams {
                                app_party: app,
                                amount,
                                limit,
                                locked_amount,
                                lock_days,
                                description,
                                reference,
                            },
                        )),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await?;
            println!(
                "{}",
                submitted_line(dry_run, &result.update_id, |id| format!(
                    "Recurring prepaid requested: {id}"
                ))
            );
        }
        SubscriptionCommands::RequestPayasyougo {
            app,
            amount,
            description,
            reference,
        } => {
            let app = app.unwrap_or_else(|| config.settlement_operator.clone());
            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    "Request subscription pay-as-you-go",
                    &format!("app: {}, amount: {}", app, amount),
                )
                .await?;
            }
            let expectation = OperationExpectation::RequestRecurringPayasyougo {
                party: config.party_id.clone(),
                app_party: app.clone(),
                amount: amount.clone(),
            };
            let result = client
                .submit_transaction(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::RequestRecurringPayasyougo as i32,
                        params: Some(Params::RequestRecurringPayasyougo(
                            RequestRecurringPayasyougoParams {
                                app_party: app,
                                amount,
                                description,
                                reference,
                            },
                        )),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await?;
            println!(
                "{}",
                submitted_line(dry_run, &result.update_id, |id| format!(
                    "Recurring pay-as-you-go requested: {id}"
                ))
            );
        }
    }

    Ok(())
}

// ============================================================================
// Transfer commands
// ============================================================================

/// A configured party id, when set.
pub(crate) fn named_party(party: &str) -> Option<String> {
    let party = party.trim();
    (!party.is_empty()).then(|| party.to_string())
}

/// What stable top-ups need: the traffic-fee pin in force, read by each walk, and a purchase
/// client that connects on first use.
fn stable_topups(
    config: &BaseConfig,
    tokens: &[topup::TopupToken],
    lm: &Arc<agent_logic::liquidity::LiquidityManager>,
) -> topup::StableTopups {
    let configured = config.party_traffic_fee.clone();
    let pin: topup::PinSource = Arc::new(move || {
        let installed = control::platform_parties().ok().and_then(|parties| parties.traffic_fee);
        topup::traffic_fee_pin(installed.as_deref(), configured.as_deref())
    });
    if tokens.iter().any(|t| matches!(t, topup::TopupToken::Stable { .. })) && pin().is_none() {
        warn!("PREPAID_TRAFFIC_TOPUP_TOKENS lists a stable but PARTY_TRAFFIC_FEE is unset: the stables are skipped until it is pinned");
    }
    topup::StableTopups {
        traffic_fee_party: pin,
        purchases: Arc::new(traffic_purchase::LazyPurchaseClient::new(config.clone())),
        rates: Arc::clone(lm),
    }
}

/// The pinned prepaid-traffic party, when set.
pub(crate) fn prepaid_traffic_pin(config: &BaseConfig) -> Option<String> {
    config.party_prepaid_traffic.as_deref().and_then(named_party)
}

/// Most receivers one batch payment pays.
const BATCH_PAY_MAX_RECEIVERS: usize = 20;
/// Most coins one batch payment spends.
const BATCH_PAY_MAX_COINS: usize = 90;

/// Refuses a batch payment over the receiver or coin limit before it is prepared.
fn check_batch_pay_limits(targets: &[(String, String)], coins: usize) -> Result<()> {
    let receivers: std::collections::HashSet<&str> = targets.iter().map(|(r, _)| r.as_str()).collect();
    if receivers.len() > BATCH_PAY_MAX_RECEIVERS {
        return Err(anyhow!(
            "batch pay pays at most {} receivers, got {}",
            BATCH_PAY_MAX_RECEIVERS,
            receivers.len()
        ));
    }
    if coins > BATCH_PAY_MAX_COINS {
        return Err(anyhow!(
            "batch pay spends at most {} coins, got {}; merge coins first",
            BATCH_PAY_MAX_COINS,
            coins
        ));
    }
    Ok(())
}

/// Coins for a batch payment, as indices into `ascending`: at most [`BATCH_PAY_MAX_COINS`] covering
/// `target`, else `total` alone (`true`: the margin is not covered); `None` when neither.
fn select_batch_pay_coins(
    ascending: &[rust_decimal::Decimal],
    target: rust_decimal::Decimal,
    total: rust_decimal::Decimal,
) -> Option<(Vec<usize>, bool)> {
    // Largest first: a longer selection means no set within the cap covers the goal.
    let covering = |goal| {
        Some(payment_queue::select_amulet_indices(ascending, goal))
            .filter(|p| !p.is_empty() && p.len() <= BATCH_PAY_MAX_COINS)
    };
    covering(target).map(|p| (p, false)).or_else(|| covering(total).map(|p| (p, true)))
}

pub async fn run_transfer(
    config: BaseConfig,
    command: TransferCommands,
    verbose: bool,
    dry_run: bool,
    force: bool,
    confirm: bool,
) -> Result<()> {
    let mut client = DAppProviderClient::new(
        &config.orderbook_grpc_url,
        &config.party_id,
        &config.role,
        &config.private_key,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
        Some(config.connection_timeout_secs),
        Some(config.request_timeout_secs),
    )
    .await?;

    match command {
        TransferCommands::SendCc {
            receiver,
            amount,
            description,
            memo_uuid,
        } => {
            let description = if memo_uuid {
                Some(agent_logic::clock::uuid_v7()?.to_string())
            } else {
                description
            };
            let (amount, amulet_cids) = if transfer_all::is_all_amount(&amount) {
                let hint = format!(
                    "send in chunks with `transfer send-cip56 --instrument-id CC --amount all --count {}`",
                    transfer_all::MAX_ALL_INPUTS
                );
                let (cids, total) = transfer_all::all_amulets(&mut client, None, &hint).await?;
                println!("Amount: all = {} CC from {} amulet(s)", total, cids.len());
                (total.to_string(), cids)
            } else {
                (amount, Vec::new())
            };
            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    "Transfer CC",
                    &format!("receiver: {}, amount: {}", receiver, amount),
                )
                .await?;
            }
            let command_id = format!("cli-cc-{}", agent_logic::clock::uuid_v7()?);
            let expectation = OperationExpectation::TransferCc {
                sender_party: config.party_id.clone(),
                receiver_party: receiver.clone(),
                amount: amount.clone(),
                command_id: command_id.clone(),
                dso_party: named_party(&config.dso_party),
            };
            let result = client
                .submit_payment(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::TransferCc as i32,
                        params: Some(Params::TransferCc(TransferCcParams {
                            receiver_party: receiver,
                            amount,
                            description,
                            command_id,
                            settlement_proposal_id: None,
                            amulet_cids,
                        })),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await?;
            if dry_run {
                println!("{DRY_RUN_NOTHING_SUBMITTED}");
            } else {
                println!("CC transfer sent: {}", result.update_id);
                report_transfer_outcome(&result.created_contracts);
            }
        }
        TransferCommands::SendCip56 {
            receiver,
            instrument_id,
            instrument_admin,
            amount,
            reference,
            count,
        } => {
            let all = transfer_all::is_all_amount(&amount);
            if !all {
                parse_payment_amount(&amount, &receiver, 1)?;
            }
            // The ledger only knows on-chain wire ids; operators think in names.
            let resolved = config.resolve_instrument_or_wire(&instrument_id);
            match &resolved.wire_id {
                Some(wire) if *wire == instrument_id => println!("Instrument: {}", instrument_id),
                Some(wire) => println!("Instrument: {} (wire id {})", instrument_id, wire),
                None => eprintln!(
                    "warning: '{}' is not in the instrument registry — sending it verbatim as the wire id",
                    instrument_id
                ),
            }
            let instrument_admin = match instrument_admin {
                Some(admin) => admin,
                None => match &resolved.registry {
                    Some(registry) => {
                        println!("Registry:   {} (from instrument registry)", registry);
                        registry.clone()
                    }
                    None => {
                        return Err(anyhow::anyhow!(
                            "no registry recorded for instrument '{}' — pass --instrument-admin",
                            instrument_id
                        ))
                    }
                },
            };
            let wire_instrument_id = resolved.wire_id.clone().unwrap_or_else(|| instrument_id.clone());

            let (amount, input_holding_cids, max_input_holdings) = if all {
                let count = count.map(|c| usize::try_from(c).unwrap_or(usize::MAX));
                let hint = format!(
                    "re-run with --amount all --count {0} to send the {0} biggest, repeating until drained",
                    transfer_all::MAX_ALL_INPUTS
                );
                let (cids, total) = if wire_instrument_id == "Amulet" {
                    transfer_all::all_amulets(&mut client, count, &hint).await?
                } else {
                    transfer_all::all_holdings(
                        &mut client,
                        &config.party_id,
                        &instrument_admin,
                        &wire_instrument_id,
                        &instrument_id,
                        count,
                        &hint,
                    )
                    .await?
                };
                println!(
                    "Amount: all = {} {} from {} holding(s)",
                    total,
                    instrument_id,
                    cids.len()
                );
                (total.to_string(), cids, None)
            } else {
                (amount, Vec::new(), count)
            };

            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                let label = if wire_instrument_id == instrument_id {
                    format!("Transfer CIP-56 ({})", instrument_id)
                } else {
                    format!("Transfer CIP-56 ({} / wire {})", instrument_id, wire_instrument_id)
                };
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    &label,
                    &format!("receiver: {}, amount: {}", receiver, amount),
                )
                .await?;
            }
            let expectation = OperationExpectation::TransferCip56 {
                sender_party: config.party_id.clone(),
                receiver_party: receiver.clone(),
                instrument_id: wire_instrument_id.clone(),
                instrument_admin: instrument_admin.clone(),
                amount: amount.clone(),
                command_id: None,
                input_holding_cids: input_holding_cids.clone(),
            };
            let result = client
                .submit_payment(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::TransferCip56 as i32,
                        params: Some(Params::TransferCip56(TransferCip56Params {
                            instrument_id: wire_instrument_id.clone(),
                            instrument_admin,
                            receiver_party: receiver,
                            amount,
                            reference,
                            // Empty = server auto-select; `--amount all` pins the summed inputs.
                            input_holding_cids,
                            max_input_holdings,
                            direct_only: false,
                        })),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await?;
            if dry_run {
                println!("{DRY_RUN_NOTHING_SUBMITTED}");
            } else {
                println!(
                    "CIP-56 transfer sent ({}): {}",
                    instrument_id, result.update_id
                );
                report_transfer_outcome(&result.created_contracts);
            }
        }
        TransferCommands::AcceptCip56 { contract_id } => {
            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    "Accept CIP-56 transfer",
                    &format!("contract: {}", contract_id),
                )
                .await?;
            }
            let expectation = OperationExpectation::AcceptCip56 {
                receiver_party: config.party_id.clone(),
                contract_id: contract_id.clone(),
            };
            let result = client
                .submit_transaction(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::AcceptCip56 as i32,
                        params: Some(Params::AcceptCip56(AcceptCip56Params {
                            contract_id: contract_id.clone(),
                        })),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await?;
            if dry_run {
                println!("{DRY_RUN_NOTHING_SUBMITTED}");
                return Ok(());
            }
            if result.update_id.is_empty() {
                return Ok(());
            }
            println!(
                "CIP-56 transfer accepted ({}): {}",
                contract_id, result.update_id
            );
        }
        TransferCommands::SplitCc {
            output_amounts,
            amulet_cids,
        } => {
            if output_amounts.is_empty() {
                return Err(anyhow::anyhow!("--output-amounts must not be empty"));
            }
            if amulet_cids.is_empty() {
                return Err(anyhow::anyhow!("--amulet-cids must not be empty"));
            }
            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    "Split CC",
                    &format!(
                        "outputs: [{}], inputs: {} amulets",
                        output_amounts.join(", "),
                        amulet_cids.len()
                    ),
                )
                .await?;
            }
            let expectation = OperationExpectation::SplitCc {
                party: config.party_id.clone(),
                output_amounts: output_amounts.clone(),
                amulet_cids: amulet_cids.clone(),
                dso_party: named_party(&config.dso_party),
            };
            let result = client
                .submit_transaction(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::SplitCc as i32,
                        params: Some(Params::SplitCc(SplitCcParams {
                            output_amounts: output_amounts.clone(),
                            amulet_cids,
                        })),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await?;
            if dry_run {
                println!("{DRY_RUN_NOTHING_SUBMITTED}");
                return Ok(());
            }
            if result.update_id.is_empty() {
                return Ok(());
            }
            println!("CC split completed: {}", result.update_id);
            for c in &result.created_contracts {
                if !c.amount.is_empty() {
                    println!("  Amulet {} (amount: {})", c.contract_id, c.amount);
                }
            }
        }
        TransferCommands::BatchPay {
            receivers,
            amounts,
            file,
            description,
            amulet_cids,
        } => {
            // Parse targets from CSV file or inline args
            let targets: Vec<(String, String)> = if let Some(csv_path) = file {
                parse_batch_pay_csv(&csv_path)?
            } else {
                if receivers.len() != amounts.len() {
                    return Err(anyhow::anyhow!(
                        "--receiver count ({}) must match --amount count ({})",
                        receivers.len(),
                        amounts.len()
                    ));
                }
                receivers.into_iter().zip(amounts).collect()
            };

            if targets.is_empty() {
                return Err(anyhow::anyhow!("No payment targets specified"));
            }
            check_batch_pay_limits(&targets, 0)?;

            // Parse strictly so the coverage check below sees real amounts.
            let mut total = rust_decimal::Decimal::ZERO;
            for (i, (party, amt)) in targets.iter().enumerate() {
                let amount = parse_payment_amount(amt, party, i.saturating_add(1))?;
                total = total
                    .checked_add(amount)
                    .ok_or_else(|| anyhow!("the batch payment total overflows"))?;
            }
            println!(
                "Batch pay: {} recipients, total {:.4} CC",
                targets.len(),
                total
            );
            for (i, (receiver, amount)) in targets.iter().enumerate() {
                let short_party = short_id(receiver);
                println!("  {:>3}. {} — {} CC", i.saturating_add(1), short_party, amount);
            }

            // Auto-select amulets if not provided, with the payment queue's selector
            // and margin, and at most BATCH_PAY_MAX_COINS coins.
            let selected_amulet_cids = if let Some(cids) = amulet_cids {
                cids
            } else {
                let mut amulets = match client.get_amulets().await {
                    Ok(a) => a,
                    Err(_) => client.get_amulets_via_acs().await?,
                };
                amulets.sort_by_key(|a| a.amount);

                let amounts: Vec<rust_decimal::Decimal> =
                    amulets.iter().map(|a| a.amount).collect();

                // The margin is a preference, not a requirement: a wallet that
                // covers the payments themselves is still allowed to try.
                let target = payment_queue::with_fee_margin(total).unwrap_or(total);
                let Some((indices, tight)) = select_batch_pay_coins(&amounts, target, total) else {
                    let available = agent_logic::num::dec_sum_saturating(&amounts);
                    let considered = BATCH_PAY_MAX_COINS.min(amounts.len());
                    let best: rust_decimal::Decimal = {
                        let mut sorted = amounts.clone();
                        sorted.sort_by(|a, b| b.cmp(a));
                        agent_logic::num::dec_sum_saturating(sorted.iter().take(considered))
                    };
                    return Err(anyhow::anyhow!(
                        "Insufficient CC: payments total {:.4} but the {} largest of {} amulet(s) \
                         cover only {:.4} ({:.4} unlocked in total) — consolidate holdings or \
                         lower the amounts",
                        total,
                        considered,
                        amounts.len(),
                        best,
                        available
                    ));
                };

                let selected_total = indices
                    .iter()
                    .map(|&i| amulets.get(i).map(|a| a.amount))
                    .collect::<Option<Vec<_>>>()
                    .and_then(agent_logic::num::dec_sum)
                    .ok_or_else(|| anyhow!("the selected CC holdings cannot be totalled"))?;
                if tight {
                    println!(
                        "Note: selection covers the payments ({:.4} CC) but not the {:.4} CC fee \
                         margin — fees will be tight.",
                        total, target
                    );
                }
                println!(
                    "Auto-selected {} amulet(s) ({:.4} CC, target {:.4} incl. fee margin):",
                    indices.len(),
                    selected_total,
                    target
                );
                for a in indices.iter().filter_map(|&i| amulets.get(i)) {
                    let short = short_id(&a.contract_id);
                    println!("  {} ({:.4} CC)", short, a.amount);
                }

                // Every index was checked above, so none is dropped here.
                indices
                    .into_iter()
                    .filter_map(|i| amulets.get(i).map(|a| a.contract_id.clone()))
                    .collect()
            };

            check_batch_pay_limits(&targets, selected_amulet_cids.len())?;

            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    "Batch Pay",
                    &format!("{} recipients, total {} CC", targets.len(), total),
                )
                .await?;
            }

            // Build proto targets
            let proto_targets: Vec<McPaymentTarget> = targets
                .iter()
                .map(|(receiver, amount)| McPaymentTarget {
                    receiver: receiver.clone(),
                    amount: amount.clone(),
                    description: description.clone(),
                })
                .collect();

            let expectation = OperationExpectation::BatchPayCc {
                party: config.party_id.clone(),
                targets: targets
                    .iter()
                    .map(|(receiver, amount)| tx_verifier::BatchPayTarget {
                        receiver: receiver.clone(),
                        amount: amount.clone(),
                    })
                    .collect(),
                holding_cids: selected_amulet_cids.clone(),
                dso_party: named_party(&config.dso_party),
            };

            let result = client
                .submit_transaction(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::ExecuteMulticall as i32,
                        params: Some(Params::ExecuteMulticall(ExecuteMultiCallParams {
                            operations: vec![MultiCallOp {
                                op: Some(orderbook_proto::ledger::multi_call_op::Op::BatchPay(
                                    McBatchPay {
                                        targets: proto_targets,
                                    },
                                )),
                            }],
                            holding_cids: selected_amulet_cids,
                        })),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await?;
            if dry_run {
                println!("{DRY_RUN_NOTHING_SUBMITTED}");
            } else if !result.update_id.is_empty() {
                println!("Batch pay completed: {}", result.update_id);
            }
        }
        TransferCommands::PrepayTraffic {
            amount,
            description,
            token,
        } => {
            if let Some(token) = token.as_deref().map(str::trim).filter(|t| !t.eq_ignore_ascii_case(agent_logic::config::CC_FEE_TOKEN)) {
                return prepay_traffic_with_token(&config, &mut client, token, &amount, confirm, dry_run).await;
            }
            let (amount, amulet_cids) = if transfer_all::is_all_amount(&amount) {
                let (cids, total) =
                    transfer_all::all_amulets(&mut client, None, "pass a fixed --amount").await?;
                println!("Amount: all = {} CC from {} amulet(s)", total, cids.len());
                (total.to_string(), cids)
            } else {
                (amount, Vec::new())
            };
            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    "Prepay traffic",
                    &format!("amount: {} CC", amount),
                )
                .await?;
            }
            let command_id = format!("cli-prepay-{}", agent_logic::clock::uuid_v7()?);
            let expectation = OperationExpectation::PrepayTraffic {
                sender_party: config.party_id.clone(),
                amount: amount.clone(),
                command_id: command_id.clone(),
                receiver_party: prepaid_traffic_pin(&config),
                dso_party: named_party(&config.dso_party),
            };
            let result = client
                .submit_transaction(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::PrepayTraffic as i32,
                        params: Some(Params::PrepayTraffic(PrepayTrafficParams {
                            amount,
                            description,
                            command_id,
                            amulet_cids,
                        })),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await?;
            if dry_run {
                println!("{DRY_RUN_NOTHING_SUBMITTED}");
                return Ok(());
            }
            if result.update_id.is_empty() {
                return Ok(());
            }
            println!("Prepaid traffic top-up sent: {}", result.update_id);

            // Show post-topup balance so the user can confirm the credit
            // landed (record_credit fires after execute completes).
            match client.get_prepaid_traffic_balance().await {
                Ok(pt) => {
                    println!("\n=== Prepaid Traffic Balance ===\n");
                    println!("Balance:           {} CC", pt.balance_cc);
                    println!("Credit limit:      {} CC", pt.credit_limit_cc);
                    println!("Available:         {} CC", pt.available_cc);
                }
                Err(e) => {
                    println!("(unable to fetch post-topup balance: {})", e);
                }
            }
        }
    }

    Ok(())
}

/// Longest wait for a stable purchase's payment.
const PREPAY_PAYMENT_BUDGET: std::time::Duration = std::time::Duration::from_secs(300);
/// Longest wait for a stable purchase's credit after its payment.
const PREPAY_CREDIT_WAIT: std::time::Duration = std::time::Duration::from_secs(60);

/// `transfer prepay-traffic --token`: buys `amount` CC of prepaid traffic with a USD stable.
async fn prepay_traffic_with_token(
    config: &BaseConfig,
    client: &mut DAppProviderClient,
    token: &str,
    amount: &str,
    confirm: bool,
    dry_run: bool,
) -> Result<()> {
    use crate::traffic_purchase::{log_safe, purchase_state, PurchaseState};
    use rust_decimal::Decimal;
    if transfer_all::is_all_amount(amount) {
        anyhow::bail!("--amount all is refused with --token: pass the CC amount to credit");
    }
    let token = agent_logic::config::known_fee_token(token)
        .ok_or_else(|| anyhow!("--token {}: not a known fee token (CC, TUSDT or a USDC token)", log_safe(token)))?;
    let credit_cc = Decimal::from_str_exact(amount.trim())
        .ok()
        .filter(|a| *a > Decimal::ZERO)
        .ok_or_else(|| anyhow!("--amount must be a CC amount above 0, got '{}'", log_safe(amount)))?;
    let (wire_id, registry) = topup::resolve_fee_token(config, &token)
        .ok_or_else(|| anyhow!("{token} is not in the instrument registry"))?;
    let pin = config
        .party_traffic_fee
        .as_deref()
        .and_then(named_party)
        .ok_or_else(|| anyhow!("PARTY_TRAFFIC_FEE is not set: a {token} top-up is paid to that party"))?;
    let rates = client.get_dso_rates().await?;
    let rate = Decimal::from_str_exact(rates.cc_usd_rate.trim())
        .ok()
        .filter(|r| *r > Decimal::ZERO)
        .ok_or_else(|| anyhow!("the ledger service sent no usable CC/USD rate"))?;
    let token_amount = topup::stable_amount(credit_cc, rate)
        .ok_or_else(|| anyhow!("no {token} amount for {credit_cc} CC at {rate} USD per CC"))?;
    println!("Prepay traffic: {credit_cc} CC for {token_amount} {token} ({rate} USD per CC), paid to {pin}");
    if dry_run {
        println!("--- DRY RUN: no purchase created, nothing signed ---");
        return Ok(());
    }
    if confirm {
        let lock = agent_logic::confirm::new_confirm_lock();
        agent_logic::confirm::confirm_transaction(
            &lock,
            "Prepay traffic",
            &format!("{token_amount} {token} for {credit_cc} CC"),
        )
        .await?;
    }
    let api = traffic_purchase::PurchaseClient::connect(config).await?;
    let ledger = topup::ClientLedger(client.clone());
    let buy = topup::StablePurchase {
        token: &token,
        wire_id: &wire_id,
        registry: &registry,
        traffic_fee_party: &pin,
        credit_cc,
        cc_usd_rate: rate,
    };
    let deadline = agent_logic::clock::deadline_after(PREPAY_PAYMENT_BUDGET);
    let bought = topup::buy_traffic(&ledger, &api, &config.party_id, &buy, deadline).await?;
    println!("Purchase:  {}", log_safe(&bought.purchase_id));
    println!("Memo:      {}", log_safe(&bought.memo));
    println!("Update:    {}", log_safe(&bought.update_id));
    println!("Waiting up to {}s for the credit...", PREPAY_CREDIT_WAIT.as_secs());
    let last = topup::wait_for_credit(&api, &bought.purchase_id, PREPAY_CREDIT_WAIT).await;
    control::intent::remove_open_traffic_purchase(&bought.memo);
    match last {
        Some(p) if purchase_state(&p.status) == PurchaseState::Credited => {
            println!("Credited:  {} CC", log_safe(p.credited_cc.as_deref().unwrap_or(&p.credit_cc)));
        }
        Some(p) if purchase_state(&p.status) == PurchaseState::Rejected => {
            anyhow::bail!(
                "purchase {} was rejected: {}",
                log_safe(&bought.purchase_id),
                log_safe(p.reject_reason.as_deref().unwrap_or(""))
            );
        }
        Some(p) => println!("Not credited yet (status {}); the credit follows once the payment is seen", log_safe(&p.status)),
        None => println!("Purchase status unavailable; the credit follows once the payment is seen"),
    }
    match client.get_prepaid_traffic_balance().await {
        Ok(pt) => {
            println!("\n=== Prepaid Traffic Balance ===\n");
            println!("Balance:           {} CC", pt.balance_cc);
            println!("Credit limit:      {} CC", pt.credit_limit_cc);
            println!("Available:         {} CC", pt.available_cc);
        }
        Err(e) => println!("(unable to fetch post-topup balance: {})", e),
    }
    Ok(())
}

/// A pending transfer contract left behind by the two-step path.
#[derive(Debug, PartialEq, Eq)]
pub enum PendingTransfer<'a> {
    /// Registry-issued offer, acceptable with `transfer accept-cip56`.
    RegistryOffer(&'a str),
    /// Amulet instruction, which the CIP-56 accept path cannot consume.
    AmuletInstruction(&'a str),
}

/// The pending transfer among a transaction's created contracts. A preapproved
/// receiver settles inline, leaving no such contract.
pub fn pending_transfer_offer(
    created: &[orderbook_proto::ledger::CreatedContractInfo],
) -> Option<PendingTransfer<'_>> {
    created.iter().find_map(|c| {
        if c.template_id.contains("AmuletTransferInstruction") {
            Some(PendingTransfer::AmuletInstruction(&c.contract_id))
        } else if c.template_id.contains("TransferOffer")
            || c.template_id.contains("TransferInstruction")
        {
            Some(PendingTransfer::RegistryOffer(&c.contract_id))
        } else {
            None
        }
    })
}

/// What a transaction's created contracts say about a transfer's outcome.
#[derive(Debug, PartialEq, Eq)]
pub enum TransferOutcome<'a> {
    /// The receiver was preapproved and the transfer settled inline.
    CompletedInOneStep,
    /// A pending contract is waiting on the receiver.
    Pending(PendingTransfer<'a>),
    /// No created contracts came back, so nothing can be concluded.
    Unknown,
}

/// Classify a transfer's outcome. An empty `created` list is NOT evidence of
/// completion: the ledger update detail behind it is fetched best-effort.
pub fn transfer_outcome(
    created: &[orderbook_proto::ledger::CreatedContractInfo],
) -> TransferOutcome<'_> {
    if created.is_empty() {
        return TransferOutcome::Unknown;
    }
    match pending_transfer_offer(created) {
        Some(pending) => TransferOutcome::Pending(pending),
        None => TransferOutcome::CompletedInOneStep,
    }
}

/// Print what the created contracts say about a transfer's outcome.
fn report_transfer_outcome(created: &[orderbook_proto::ledger::CreatedContractInfo]) {
    match transfer_outcome(created) {
        TransferOutcome::Unknown => {
            println!("Outcome not confirmed — the ledger returned no update detail")
        }
        TransferOutcome::Pending(PendingTransfer::RegistryOffer(cid)) => {
            println!("Awaiting receiver acceptance — TransferOffer {}", cid);
            println!("  Receiver accepts with: transfer accept-cip56 --contract-id {}", cid);
        }
        TransferOutcome::Pending(PendingTransfer::AmuletInstruction(cid)) => {
            println!("Awaiting receiver acceptance — AmuletTransferInstruction {}", cid);
            println!("  Acceptance for this instrument is not served by accept-cip56.");
        }
        TransferOutcome::CompletedInOneStep => {
            println!("Completed in one step (receiver is preapproved)")
        }
    }
}

/// Parse one payment amount, naming the row so a bad value is actionable.
/// Amounts must be positive: a zero or negative leg cannot settle.
pub fn parse_payment_amount(
    amount: &str,
    party: &str,
    row: usize,
) -> Result<rust_decimal::Decimal> {
    let parsed = amount
        .parse::<rust_decimal::Decimal>()
        .map_err(|e| anyhow::anyhow!("row {row}: invalid amount '{amount}' for '{party}': {e}"))?;
    if parsed <= rust_decimal::Decimal::ZERO {
        return Err(anyhow::anyhow!(
            "row {row}: amount '{amount}' for '{party}' must be greater than zero"
        ));
    }
    Ok(parsed)
}

/// Parse a CSV file with batch payment targets.
/// Supports format: `Recipient Party ID,Amount` (header optional).
/// Also supports headerless `party_id,amount` rows.
pub fn parse_batch_pay_csv(path: &std::path::Path) -> Result<Vec<(String, String)>> {
    let mut reader = csv::ReaderBuilder::new()
        .has_headers(false)
        .trim(csv::Trim::All)
        .from_path(path)
        .with_context(|| format!("Failed to open CSV file: {}", path.display()))?;

    let mut targets = Vec::new();
    for (i, record) in reader.records().enumerate() {
        let row = i.saturating_add(1);
        let record = record.with_context(|| format!("Failed to parse CSV row {}", row))?;
        let (Some(party), Some(amount)) = (record.get(0), record.get(1)) else {
            return Err(anyhow::anyhow!("CSV row {} has fewer than 2 columns", row));
        };
        let party = party.trim().to_string();
        let amount = amount.trim().to_string();

        // Skip header row if present
        if i == 0
            && (party.contains("Party") || party.contains("party") || party.contains("Recipient"))
        {
            continue;
        }

        parse_payment_amount(&amount, &party, row)
            .with_context(|| format!("CSV file {}", path.display()))?;

        targets.push((party, amount));
    }

    Ok(targets)
}

// ============================================================================
// Sign commands
// ============================================================================

pub fn run_generate_private_key(key_spec: PartyKeySpec) -> Result<()> {
    let (private_key, public_key) = agent_logic::sign::generate_keypair_for_spec(key_spec)?;
    println!("PARTY_AGENT_PRIVATE_KEY={}", private_key.as_str());
    println!("PARTY_AGENT_PUBLIC_KEY={}", public_key);
    Ok(())
}

fn to_proto_key_spec(spec: PartyKeySpec) -> ProtoPartyKeySpec {
    match spec {
        PartyKeySpec::Ed25519 => ProtoPartyKeySpec::Ed25519,
        PartyKeySpec::EcP384 => ProtoPartyKeySpec::EcP384,
        PartyKeySpec::MlDsa65 => ProtoPartyKeySpec::MlDsa65,
    }
}

// ============================================================================
// Onboard command — self-service agent onboarding
// ============================================================================

/// Resolve the CIP-56 operator party for a registry from the advertised list.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub fn operator_for_registry(
    advertised: &[FaucetInstrument],
    registry: &str,
) -> Result<String> {
    advertised
        .iter()
        .find(|inst| inst.registry == registry)
        .map(|inst| inst.operator.clone())
        .filter(|op| !op.is_empty())
        .ok_or_else(|| {
            anyhow!(
                "No preapproval target matches admin '{}'; cannot determine operator. \
                 Available registries: [{}]",
                registry,
                advertised
                    .iter()
                    .map(|i| i.registry.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            )
        })
}

/// One CIP-56 preapproval that still needs creating.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PreapprovalTarget {
    admin: String,
    operator: String,
    /// Instrument labels served by this admin, for logging only.
    labels: Vec<String>,
}

/// Advertised registries that still need a CIP-56 preapproval, plus warnings.
/// Targets are per admin party; only an unscoped one received by `party` counts.
fn preapproval_targets(
    existing: &[PreapprovalInfo],
    advertised: &[FaucetInstrument],
    dso_party: &str,
    party: &str,
) -> (Vec<PreapprovalTarget>, Vec<String>) {
    let mut warnings: Vec<String> = Vec::new();
    let mut targets: Vec<PreapprovalTarget> = Vec::new();
    let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for inst in advertised {
        if inst.token_name == "Amulet" || (!dso_party.is_empty() && inst.registry == dso_party) {
            continue;
        }
        if inst.registry.is_empty() {
            warnings.push(format!(
                "preapproval target '{}' has no registry; skipped",
                inst.token_name
            ));
            continue;
        }
        if inst.operator.is_empty() {
            warnings.push(format!(
                "registry {} has no operator; skipped",
                inst.registry
            ));
            continue;
        }
        if let Some(target) = index.get(&inst.registry).and_then(|&i| targets.get_mut(i)) {
            if target.operator != inst.operator {
                warnings.push(format!(
                    "registry {} is advertised with two operators ({} and {}); using the first",
                    inst.registry, target.operator, inst.operator
                ));
            }
            target.labels.push(inst.token_name.clone());
        } else {
            index.insert(inst.registry.clone(), targets.len());
            targets.push(PreapprovalTarget {
                admin: inst.registry.clone(),
                operator: inst.operator.clone(),
                labels: vec![inst.token_name.clone()],
            });
        }
    }

    targets.retain(|t| {
        let mut scoped_only = false;
        for p in existing
            .iter()
            .filter(|p| p.receiver == party && p.instrument_admin == t.admin)
        {
            if !p.instrument_allowances.is_empty() {
                scoped_only = true;
                continue;
            }
            if p.operator != t.operator {
                warnings.push(format!(
                    "registry {} is already preapproved with operator {} (advertised: {}); left as \
                     is — use `preapproval request --instrument-admin {} --replace` to add one",
                    t.admin, p.operator, t.operator, t.admin
                ));
            }
            return false;
        }
        if scoped_only {
            warnings.push(format!(
                "registry {} is preapproved only for specific instruments; adding an unscoped one",
                t.admin
            ));
        }
        true
    });

    (targets, warnings)
}

/// What a Splice ACS snapshot says about CC preapproval coverage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CcCoverage {
    /// Accepted preapproval valid past the deadline.
    Active,
    /// Proposal still awaiting featured-app acceptance.
    ProposalPending,
    /// Absent, expired, or unreadable — treated as no coverage.
    Missing,
}

/// Classify `(template_id, expiresAt)` pairs from a Splice ACS snapshot.
fn classify_cc_coverage(
    entries: &[(String, Option<String>)],
    deadline: time::OffsetDateTime,
) -> CcCoverage {
    let mut proposal = false;
    let mut stale_accepted = false;
    for (template_id, expires_at) in entries {
        if template_id.contains("TransferPreapprovalProposal") {
            proposal = true;
        } else if template_id.contains("TransferPreapproval") {
            if expires_at
                .as_deref()
                .and_then(parse_daml_timestamp)
                .is_some_and(|t| t > deadline)
            {
                return CcCoverage::Active;
            }
            stale_accepted = true;
        }
    }
    // A lingering proposal must not mask an expired preapproval.
    if proposal && !stale_accepted {
        CcCoverage::ProposalPending
    } else {
        CcCoverage::Missing
    }
}

/// Renew a CC preapproval this far ahead of its on-chain expiry.
fn cc_renewal_deadline(now: time::OffsetDateTime) -> time::OffsetDateTime {
    now.checked_add(time::Duration::days(30))
        .unwrap_or(time::PrimitiveDateTime::MAX.assume_utc())
}

/// Daml timestamps arrive as RFC 3339 or as microseconds since the epoch.
fn parse_daml_timestamp(raw: &str) -> Option<time::OffsetDateTime> {
    if let Some(t) = agent_logic::clock::parse_rfc3339_utc(raw) {
        return Some(t);
    }
    let micros = i128::from(raw.trim().parse::<i64>().ok()?);
    let nanos = micros.checked_mul(1_000)?;
    time::OffsetDateTime::from_unix_timestamp_nanos(nanos).ok()
}

/// Read a top-level string field off a contract's create arguments.
fn struct_field_string(
    contract: &orderbook_proto::ledger::ActiveContractInfo,
    field: &str,
) -> Option<String> {
    match &contract.create_arguments.as_ref()?.fields.get(field)?.kind {
        Some(prost_types::value::Kind::StringValue(s)) => Some(s.clone()),
        Some(prost_types::value::Kind::NumberValue(n)) => Some(format!("{n:.0}")),
        _ => None,
    }
}

/// The raw value a .env line sets for `key`, if it sets it: the one key matcher of
/// [`read_env_value`] and [`upsert_env_value`] (trimmed, optionally
/// exported; comments and longer keys set nothing).
pub(crate) fn env_line_value<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    let line = line.trim();
    if line.starts_with('#') || line.is_empty() {
        return None;
    }
    let line = line.strip_prefix("export").filter(|rest| rest.starts_with([' ', '\t'])).map_or(line, str::trim_start);
    line.strip_prefix(key).and_then(|rest| rest.trim_start().strip_prefix('='))
}

/// Read a key=value from .env file, returning None if not found or file doesn't exist.
/// Keys match as in `upsert_env_value` (trimmed, optionally exported); quotes are stripped.
pub fn read_env_value(env_file: &std::path::Path, key: &str) -> Option<String> {
    let content = agent_logic::secret::Zeroizing::new(std::fs::read_to_string(env_file).ok()?);
    for line in content.lines() {
        let Some(val) = env_line_value(line, key) else {
            continue;
        };
        let val = val.trim();
        let val = val
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| val.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(val);
        return Some(val.to_string());
    }
    None
}

/// [`read_env_value`] keeping both the file buffer and the returned secret inside [`Zeroizing`].
pub fn read_env_secret(
    env_file: &std::path::Path,
    key: &str,
) -> Option<agent_logic::secret::Zeroizing<String>> {
    let content = agent_logic::secret::Zeroizing::new(std::fs::read_to_string(env_file).ok()?);
    for line in content.lines() {
        let Some(val) = env_line_value(line, key) else {
            continue;
        };
        let val = val.trim();
        let val = val
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .or_else(|| val.strip_prefix('\'').and_then(|v| v.strip_suffix('\'')))
            .unwrap_or(val);
        return Some(agent_logic::secret::Zeroizing::new(val.to_string()));
    }
    None
}

/// Write or update a key=value in the .env file, atomically and durably; the first line
/// setting `key` (also indented or exported) is replaced and later ones are dropped.
pub fn upsert_env_value(env_file: &std::path::Path, key: &str, value: &str) -> Result<()> {
    let content = upserted_env(env_file, key, value)?;
    agent_logic::control_store::write_atomic(env_file, content.as_bytes(), 0o600)
        .context("Failed to write .env file")
}

/// [`upsert_env_value`] enforcing mode `0600` on the env file even when updating an existing file.
pub(crate) fn upsert_env_value_private(
    path: &std::path::Path,
    key: &str,
    value: &str,
) -> Result<()> {
    let content = upserted_env(path, key, value)?;
    agent_logic::control_store::write_atomic_private(path, content.as_bytes())
        .context("Failed to write .env file")
}

/// [`upsert_env_value`] for a secret: the env file ends up with mode 0600.
fn upsert_env_secret(env_file: &std::path::Path, key: &str, value: &str) -> Result<()> {
    upsert_env_value_private(env_file, key, value)
}

/// The env file's text with `key` set to `value`, kept inside [`Zeroizing`] throughout.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn upserted_env(
    env_file: &std::path::Path,
    key: &str,
    value: &str,
) -> Result<agent_logic::secret::Zeroizing<String>> {
    let content = match std::fs::read_to_string(env_file) {
        Ok(content) => agent_logic::secret::Zeroizing::new(content),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            agent_logic::secret::Zeroizing::new(String::new())
        }
        Err(e) => return Err(e).context("Failed to read .env file"),
    };
    let updated = upserted_env_text(&content, key, value)?;
    reads_back(&content, &updated, key, value)
        .with_context(|| format!("{} was not changed", env_file.display()))?;
    Ok(updated)
}

/// Refuses `updated`, the env file `content` with `key` set to `value`, unless the loader reads
/// `value` on every line that sets `key` and the other variables as before, in the same order:
/// a line written into another variable's quoted value would take it in, or be taken in. A file
/// the loader cannot read at all is left to the check of the line itself.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn reads_back(content: &str, updated: &str, key: &str, value: &str) -> Result<()> {
    let Ok(before) = env::FileVars::from_body(content.as_bytes()) else {
        return Ok(());
    };
    let after = env::FileVars::from_body(updated.as_bytes())
        .with_context(|| format!("setting {key} would leave a file the loader does not read"))?;
    let others = |vars: &env::FileVars| -> Vec<String> {
        vars.names().filter(|name| *name != key).map(str::to_string).collect()
    };
    anyhow::ensure!(
        others(&before) == others(&after),
        "setting {key} would change which other variables the loader reads; a quoted value in the file spans the line"
    );
    let mut set = after.all(key).peekable();
    anyhow::ensure!(
        set.peek().is_some() && set.all(|v| v == value),
        "the loader would not read {key} back as written; a quoted value in the file spans its line"
    );
    Ok(())
}

/// `content` with `key` set to `value`: the first line setting it is replaced, later ones dropped.
/// The line written is one the loader reads back as `key` set to `value` alone
/// ([`env::assignment`]); a key or value it cannot be is refused and nothing changes.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub(crate) fn upserted_env_text(
    content: &str,
    key: &str,
    value: &str,
) -> Result<agent_logic::secret::Zeroizing<String>> {
    let assignment = env::assignment(key, value)?;
    let cap = content
        .len()
        .saturating_add(assignment.len())
        .saturating_add(3);
    let mut out = agent_logic::secret::Zeroizing::new(String::with_capacity(cap));
    let mut found = false;
    for line in content.lines() {
        if env_line_value(line, key).is_some() {
            if !found {
                out.push_str(&assignment);
                out.push('\n');
                found = true;
            }
            continue;
        }
        out.push_str(line);
        out.push('\n');
    }
    if !found {
        out.push_str(&assignment);
        out.push('\n');
    }
    Ok(out)
}

/// Comments out the lines that set any of `keys`, keeping them in the file, which ends up 0600.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn comment_out_env_keys(env_file: &std::path::Path, keys: &[&str]) -> Result<()> {
    let content = agent_logic::secret::Zeroizing::new(
        std::fs::read_to_string(env_file).context("Failed to read .env file")?,
    );
    let cap = content
        .len()
        .saturating_add(content.lines().count().saturating_mul(2))
        .saturating_add(2);
    let mut out = agent_logic::secret::Zeroizing::new(String::with_capacity(cap));
    for line in content.lines() {
        if keys.iter().any(|key| env_line_value(line, key).is_some()) {
            out.push_str("# ");
        }
        out.push_str(line);
        out.push('\n');
    }
    agent_logic::control_store::write_atomic_private(env_file, out.as_bytes())
        .context("Failed to write .env file")
}


/// Write all server config values from GetAgentConfigResponse to .env; the platform parties are
/// pinned only where the env sets none and used by this process at once. Returns how they stand.
pub fn write_server_config_to_env(
    env_file: &std::path::Path,
    rpc: &str,
    config_resp: &GetAgentConfigResponse,
) -> Result<Vec<(&'static str, control::pins::PinState)>> {
    write_server_config_and_install(env_file, rpc, config_resp, &|name| std::env::var_os(name))
}

/// [`write_server_config_to_env`] with the process env read through `process`.
fn write_server_config_and_install(
    env_file: &std::path::Path,
    rpc: &str,
    config_resp: &GetAgentConfigResponse,
    process: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<Vec<(&'static str, control::pins::PinState)>> {
    let states = write_server_config_with(env_file, rpc, config_resp, process)?;
    // The process env was read before the pins were written; a set pin is never replaced.
    if let Ok(current) = control::platform_parties() {
        control::install_platform_parties(control::pins::fill_unset(env_file, &current, false));
    }
    Ok(states)
}

fn write_server_config_with(
    env_file: &std::path::Path,
    rpc: &str,
    config_resp: &GetAgentConfigResponse,
    process: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<Vec<(&'static str, control::pins::PinState)>> {
    // Checked before anything is written.
    let pins = control::pins::template_pins(&config_resp.env)?;
    env::assignment("ORDERBOOK_GRPC_URL", rpc).context("the rpc cannot be written to the env file")?;
    // Only the variables an agent takes from the rpc (server_template::SERVER_KEYS), each line
    // read as the env-file loader reads it; whatever else the template sets is named and left
    // out. The pins are written below, where the env sets none, and the rpc is the operator's.
    let (writes, skipped) = server_template::plan(&config_resp.env);
    for skipped in &skipped {
        println!("Warning: {skipped}");
    }
    for (key, value) in &writes {
        upsert_env_value(env_file, key, value)?;
    }
    // Always set the RPC URL from the --rpc flag
    upsert_env_value(env_file, "ORDERBOOK_GRPC_URL", rpc)?;
    control::pins::pin_missing(env_file, &pins, process)
}

/// The onboarding summary's lines on the platform parties.
pub(crate) fn print_pins(states: &[(&'static str, control::pins::PinState)]) {
    let mut out = Vec::new();
    control::pins::write_states(&mut out, states);
    println!("Platform parties (pinned once, never replaced):\n{}", String::from_utf8_lossy(&out).trim_end());
}

/// Save agent.toml from server config at `toml_path` if it doesn't already exist locally.
/// Customizes `name = "LP agent"` → `name = "LP <agent_name>"` if agent_name is provided.
pub fn maybe_write_agent_toml(
    toml_path: &std::path::Path,
    config_resp: &GetAgentConfigResponse,
    agent_name: Option<&str>,
) {
    if config_resp.agent_toml.is_empty() {
        return;
    }
    if toml_path.exists() {
        println!("agent.toml already exists, skipping write");
        return;
    }
    let mut content = config_resp.agent_toml.clone();
    if let Some(name) = agent_name {
        content = content.replace("name = \"LP agent\"", &format!("name = \"LP {}\"", name));
    }
    match std::fs::write(toml_path, &content) {
        Ok(_) => println!("Agent config written to {}", toml_path.display()),
        Err(e) => eprintln!("Warning: could not write agent.toml: {}", e),
    }
}

/// Request timeout for onboarding RPCs (`SubmitCompositeOnboardingSignatures`,
/// `SubmitOnboardingSignature`), exceeding `bridge-server`'s 110s transaction timeout so
/// slow Canton party allocations return a structured response instead of a 30s transport cancel.
pub const ONBOARDING_RPC_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(120);

/// Create a raw (unauthenticated) gRPC channel. Connect, TLS handshake and
/// response headers are bounded; keepalive detects a dead peer.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub async fn create_raw_channel(grpc_url: &str) -> Result<tonic::transport::Channel> {
    agent_logic::transport::connect_channel(grpc_url, agent_logic::transport::ChannelOpts::default())
        .await
}

/// Create a raw (unauthenticated) gRPC channel with the 120s onboarding request timeout.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub async fn create_onboarding_channel(grpc_url: &str) -> Result<tonic::transport::Channel> {
    agent_logic::transport::connect_channel(grpc_url, onboarding_channel_opts()).await
}

fn onboarding_channel_opts() -> agent_logic::transport::ChannelOpts {
    agent_logic::transport::ChannelOpts {
        request: Some(ONBOARDING_RPC_TIMEOUT),
        ..agent_logic::transport::ChannelOpts::default()
    }
}

/// As [`create_onboarding_channel`], for a command whose rpc need not be that of the agent in this
/// folder. Checked for the network that the user named; also returns what the rpc proved.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
pub(crate) async fn connect_for_onboarding(
    grpc_url: &str,
    network: Option<&str>,
) -> Result<(tonic::transport::Channel, Option<agent_logic::rpc_check::Proven>)> {
    let settings = agent_logic::rpc_check::CheckSettings::for_any_ledger(network)?;
    agent_logic::transport::connect_checked(grpc_url, onboarding_channel_opts(), &settings).await
}

/// Sign an onboarding RPC request with the agent's key
pub fn sign_onboarding_request(
    signer: &agent_logic::signer::AgentSigner,
    canonical: &[u8],
) -> Result<MessageSignature> {
    let sig_data = signer.sign_request(canonical)?;
    Ok(MessageSignature {
        signature: sig_data.signature_b64,
        public_key: sig_data.public_key_b64url,
        signing_scheme: sig_data.signing_scheme,
    })
}

/// Writes PARTY_AGENT, but only for a party whose namespace belongs to `public_key`.
pub(crate) fn write_party_agent(
    env_file: &std::path::Path,
    party_id: &str,
    public_key: &[u8],
) -> Result<()> {
    agent_logic::config::require_party_matches_key(party_id, public_key)
        .context("refusing to record PARTY_AGENT")?;
    upsert_env_value(env_file, "PARTY_AGENT", party_id)
}

/// Records the party the server reports for this key; `missing` is the error when it reports none.
fn record_server_party(
    env_file: &std::path::Path,
    party_id: Option<String>,
    public_key: &[u8],
    missing: &str,
) -> Result<String> {
    let party_id = party_id
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("{missing}"))?;
    write_party_agent(env_file, &party_id, public_key)?;
    Ok(party_id)
}

pub use agent_logic::network::{DEVNET_RPC_URL, MAINNET_RPC_URL};
/// The notice for `onboard --email`, which is kept for older commands.
pub const EMAIL_IGNORED: &str =
    "Note: --email is kept only for an invite code no account owns; otherwise the email comes from the account that owns the invite code.";

/// The rpc of `network`; testnet has none yet.
pub fn network_rpc_url(network: &str) -> Result<&'static str> {
    match network {
        "mainnet" => Ok(MAINNET_RPC_URL),
        "devnet" => Ok(DEVNET_RPC_URL),
        "testnet" => anyhow::bail!("testnet has no rpc yet"),
        other => anyhow::bail!("unknown network {other:?}: give mainnet or devnet"),
    }
}

/// Where `onboard` registers, and the network the rpc's agent config must name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OnboardTarget {
    pub rpc: String,
    /// The `CANTON_CHAIN` expected from the rpc; `None` for an explicit `--rpc`.
    pub network: Option<String>,
}

impl OnboardTarget {
    /// `--network` (default mainnet) or the hidden `--rpc`; testnet is refused here,
    /// before anything is written.
    pub fn resolve(network: Option<&str>, rpc: Option<String>) -> Result<Self> {
        match (network.map(str::trim), rpc) {
            (Some(_), Some(_)) => anyhow::bail!("give --network or --rpc, not both"),
            (None, Some(rpc)) => {
                let rpc = rpc.trim().to_string();
                anyhow::ensure!(!rpc.is_empty(), "--rpc needs a URL");
                Ok(Self { rpc, network: None })
            }
            (network, None) => {
                let network = network.unwrap_or("mainnet");
                Ok(Self { rpc: network_rpc_url(network)?.to_string(), network: Some(network.to_string()) })
            }
        }
    }
}

/// The `CANTON_CHAIN` an agent config template names, if it names one, read as the env-file
/// loader reads the line that onboarding writes.
fn template_chain(config_resp: &GetAgentConfigResponse) -> Option<String> {
    server_template::value(&config_resp.env, agent_logic::control_store::CHAIN_ENV)
        .map(|chain| chain.trim().to_string())
        .filter(|chain| !chain.is_empty())
}

/// Refuses an agent config template for another network than the chosen one, before
/// any of it is written; returns the network the template names.
fn check_template_network(target: &OnboardTarget, config_resp: &GetAgentConfigResponse) -> Result<Option<String>> {
    let chain = template_chain(config_resp);
    if let (Some(network), Some(chain)) = (&target.network, &chain) {
        anyhow::ensure!(
            chain.eq_ignore_ascii_case(network),
            "refusing to onboard: the rpc at {} serves CANTON_CHAIN={chain}, not {network}; nothing from it was \
             written. Check --network",
            target.rpc
        );
    }
    Ok(chain)
}

/// Refuses an agent config template with another ledger service key than the ledger service itself
/// states, before any of it is written. An rpc that proved nothing is only warned about.
fn check_template_ledger_key(
    target: &OnboardTarget,
    config_resp: &GetAgentConfigResponse,
    proven: Option<&message_signing::rpc_proof::VerifiedStatement>,
) -> Result<()> {
    let key = agent_logic::rpc_check::LEDGER_KEY_ENV;
    let Some(proven) = proven else {
        println!(
            "Warning: the rpc at {} did not prove that its ledger service vouches for it; its {key} is not checked",
            target.rpc
        );
        return Ok(());
    };
    // As it would be written.
    let (writes, _) = server_template::plan(&config_resp.env);
    for (_, offered) in writes.iter().filter(|(name, value)| *name == key && !value.trim().is_empty()) {
        let stated = message_signing::PartyPublicKey::from_base58(offered.trim())
            .is_ok_and(|offered| proven.statement.ledger_public_keys.contains(&offered));
        anyhow::ensure!(
            stated,
            "refusing the agent config: the {key} that the rpc at {} offers is not the key of the ledger service that \
             vouches for it; nothing from it was written",
            target.rpc
        );
    }
    Ok(())
}

/// The rpc that an onboarding asks.
pub(crate) struct OnboardServer {
    pub(crate) client: DAppProviderServiceClient<tonic::transport::Channel>,
    /// Its agent config template, checked, and nothing of it written yet.
    pub(crate) config: GetAgentConfigResponse,
}

impl OnboardServer {
    /// Connects, with the 120s onboarding request timeout, and fetches the agent config template.
    /// The rpc is checked for the network that the user chose, and the template against it.
    pub(crate) async fn open(target: &OnboardTarget) -> Result<Self> {
        let (channel, proven) = connect_for_onboarding(&target.rpc, target.network.as_deref()).await?;
        let mut client =
            DAppProviderServiceClient::new(channel).max_decoding_message_size(ONBOARDING_MAX_DECODING_BYTES);
        let config = client
            .get_agent_config(GetAgentConfigRequest {})
            .await
            .context("GetAgentConfig RPC failed")?
            .into_inner();
        match (check_template_network(target, &config)?, &target.network) {
            (Some(chain), _) => println!("Network: {chain}"),
            (None, Some(network)) => println!(
                "Warning: the agent config from {} names no CANTON_CHAIN, so it cannot be checked against {network}",
                target.rpc
            ),
            (None, None) => println!("Warning: the agent config from {} names no CANTON_CHAIN", target.rpc),
        }
        check_template_ledger_key(target, &config, proven.as_deref())?;
        Ok(Self { client, config })
    }

    /// As [`open`](Self::open), and tells the user of it.
    async fn open_shown(target: &OnboardTarget) -> Result<Self> {
        println!("\nConnecting to {} for the server configuration...", target.rpc);
        Self::open(target).await
    }
}

/// The USDCx bridge step of `onboard`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UsdcxOnboarding {
    /// Request the party's bridge agreement, on a network with Digital Asset's bridge.
    pub request: bool,
    /// Let Digital Asset mint deposits directly, with no mint by the agent.
    pub pre_approval: bool,
}

impl Default for UsdcxOnboarding {
    /// The agreement is requested, with pre-approval.
    fn default() -> Self {
        Self { request: true, pre_approval: true }
    }
}

/// How `onboard` waits for the server: the time between status reads and the overall limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OnboardPolling {
    pub interval: std::time::Duration,
    pub limit: std::time::Duration,
}

impl Default for OnboardPolling {
    /// A read every 10 s, for up to 30 min.
    fn default() -> Self {
        Self {
            interval: std::time::Duration::from_secs(10),
            limit: std::time::Duration::from_secs(1800),
        }
    }
}

/// What `onboard` does after reading an onboarding status.
#[derive(Debug, Clone, PartialEq, Eq)]
enum PollStep {
    /// Read the status again after the poll interval.
    Wait,
    /// The server waits for the agent's multihash signature.
    Sign,
    /// The party's topology exists.
    Done,
    /// Stop with this reason.
    Fail(String),
}

/// The name of a known onboarding status; `None` for UNSPECIFIED and values this agent does not know.
fn onboarding_status_name(status: i32) -> Option<&'static str> {
    match ProtoOnboardingStatus::try_from(status).ok()? {
        ProtoOnboardingStatus::Requested => Some("REQUESTED"),
        ProtoOnboardingStatus::SignatureRequired => Some("SIGNATURE_REQUIRED"),
        ProtoOnboardingStatus::TopologyCreated => Some("TOPOLOGY_CREATED"),
        ProtoOnboardingStatus::Onboarded => Some("ONBOARDED"),
        ProtoOnboardingStatus::Refused => Some("REFUSED"),
        ProtoOnboardingStatus::Unspecified => None,
    }
}

/// Default key spec for a freshly generated key on `cloud-agent onboard` when
/// `--key-spec` is omitted: always Ed25519 even when the server advertises
/// `EC_P384` and/or `ML_DSA_65`.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn preferred_key_spec_from_config(_config_resp: &GetAgentConfigResponse) -> PartyKeySpec {
    PartyKeySpec::Ed25519
}

/// Rename existing `PARTY_AGENT_PRIVATE_KEY` and `PARTY_AGENT_PUBLIC_KEY` in `env_file`
/// to timestamped `_REFUSED_<ts>` backup comments (mode 0600).
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn backup_refused_env_keys(env_file: &std::path::Path, timestamp_secs: i64) -> Result<()> {
    use std::fmt::Write as _;

    let content = agent_logic::secret::Zeroizing::new(
        std::fs::read_to_string(env_file).context("Failed to read .env file")?,
    );
    let mut out = agent_logic::secret::Zeroizing::new(String::with_capacity(
        content.len().saturating_add(128),
    ));
    for line in content.lines() {
        if let Some(val) = env_line_value(line, "PARTY_AGENT_PRIVATE_KEY") {
            let _ = writeln!(
                &mut *out,
                "# PARTY_AGENT_PRIVATE_KEY_REFUSED_{timestamp_secs}={val}"
            );
        } else if let Some(val) = env_line_value(line, "PARTY_AGENT_PUBLIC_KEY") {
            let _ = writeln!(
                &mut *out,
                "# PARTY_AGENT_PUBLIC_KEY_REFUSED_{timestamp_secs}={val}"
            );
        } else {
            out.push_str(line);
            out.push('\n');
        }
    }
    agent_logic::control_store::write_atomic_private(env_file, out.as_bytes())
        .context("Failed to write .env file")
}

/// Server text shown to the user: at most 300 characters, quoted with escapes.
fn quoted_server_text(text: &str) -> String {
    format!("{:?}", text.chars().take(300).collect::<String>())
}

/// The next onboarding step for a status read `elapsed` into a wait limited to `limit`.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn onboarding_poll_step(
    status: i32,
    error_message: Option<&str>,
    elapsed: std::time::Duration,
    limit: std::time::Duration,
) -> PollStep {
    let note = error_message
        .filter(|m| !m.trim().is_empty())
        .map(|m| format!("; the server says {}", quoted_server_text(m)))
        .unwrap_or_default();
    if status == ProtoOnboardingStatus::Refused as i32 {
        return PollStep::Fail(format!(
            "onboarding was refused by the server{note}; re-run with --replace-refused-key \
             (add --key-spec ed25519 to use Ed25519) to back up a refused key in .env and \
             generate a fresh one, or run with a new key and --env-file <new file> if the \
             key is not stored in .env (e.g. --private-key, prompt, or environment)"
        ));
    }
    let pending = matches!(
        ProtoOnboardingStatus::try_from(status),
        Ok(ProtoOnboardingStatus::Requested | ProtoOnboardingStatus::SignatureRequired)
    );
    match (onboarding_status_name(status), pending) {
        (Some(name), true) if elapsed >= limit => {
            let secs = limit.as_secs();
            let waited = match (secs.checked_div(60), secs.checked_rem(60)) {
                (Some(minutes), Some(0)) => format!("{minutes} min"),
                _ => format!("{secs} s"),
            };
            PollStep::Fail(format!(
                "onboarding is still {name} after {waited}{note}; re-running the same command resumes without \
                 using another invite"
            ))
        }
        (Some(_), true) if status == ProtoOnboardingStatus::SignatureRequired as i32 => {
            PollStep::Sign
        }
        (Some(_), true) => PollStep::Wait,
        (Some(_), false) => PollStep::Done,
        (None, _) => PollStep::Fail(format!(
            "the server reports onboarding status {status}, which this agent cannot continue from{note}"
        )),
    }
}

/// Which wait of `onboard` a poll loop is in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OnboardPhase {
    /// Registered: SIGNATURE_REQUIRED ends the wait, so the agent can sign.
    Registered,
    /// Signature submitted: only a created topology ends the wait.
    Signed,
}

impl OnboardPhase {
    fn waiting_for(self) -> &'static str {
        match self {
            Self::Registered => "waiting for the backend to create the multihash",
            Self::Signed => "signature submitted, waiting for topology creation",
        }
    }
}

/// The waiting-list entry a wait reports on, and the env file in use.
struct OnboardingEntry<'a> {
    waiting_list_id: u64,
    env_file: &'a std::path::Path,
}

impl OnboardingEntry<'_> {
    /// The error that ends a wait; an unknown status adds how to start over.
    fn stopped(&self, status: i32, reason: &str) -> anyhow::Error {
        let has_inline_guidance = matches!(
            ProtoOnboardingStatus::try_from(status),
            Ok(
                ProtoOnboardingStatus::Requested
                    | ProtoOnboardingStatus::SignatureRequired
                    | ProtoOnboardingStatus::Refused
            )
        );
        let head = format!("waiting-list id {}: {reason}", self.waiting_list_id);
        if has_inline_guidance {
            anyhow!(head)
        } else {
            anyhow!(
                "{head}\n{}",
                start_over_hint(self.env_file, PartyKeySpec::Ed25519)
            )
        }
    }
}

/// How to start over with a new `spec` key while keeping the current env file.
fn start_over_hint(env_file: &std::path::Path, spec: PartyKeySpec) -> String {
    let (name, flag) = match spec {
        PartyKeySpec::Ed25519 => ("Ed25519", "ed25519"),
        PartyKeySpec::EcP384 => ("P-384", "p384"),
        PartyKeySpec::MlDsa65 => ("ML-DSA-65", "ml-dsa-65"),
    };
    format!(
        "To start over with a new {name} key: keep a copy of {}, then run `cloud-agent onboard --key-spec {flag} \
         --env-file <new file>` with your other onboard flags; if the server already took the invite, a new invite \
         may be needed.",
        env_file.display()
    )
}

/// One GetOnboardingStatus read: an outer error is local and ends the run, an inner one is the server's.
#[allow(clippy::double_must_use)]
#[async_trait]
trait StatusSource: Send {
    async fn read(
        &mut self,
    ) -> Result<std::result::Result<GetOnboardingStatusResponse, tonic::Status>>;
}

/// [`StatusSource`] of the rpc, each request signed with the agent key.
struct RpcStatus<'a> {
    client: &'a mut DAppProviderServiceClient<tonic::transport::Channel>,
    signer: &'a agent_logic::signer::AgentSigner,
    public_key_b58: &'a str,
}

#[async_trait]
impl StatusSource for RpcStatus<'_> {
    async fn read(
        &mut self,
    ) -> Result<std::result::Result<GetOnboardingStatusResponse, tonic::Status>> {
        static ONBOARDING_STATUS_SIG_CACHE: std::sync::LazyLock<
            std::sync::Mutex<std::collections::HashMap<(agent_control::AgentKey, String), MessageSignature>>,
        > = std::sync::LazyLock::new(|| std::sync::Mutex::new(std::collections::HashMap::new()));

        let cache_key = (self.signer.public_key(), self.public_key_b58.to_string());
        let cached = agent_logic::sync::lock(&ONBOARDING_STATUS_SIG_CACHE)
            .get(&cache_key)
            .cloned();
        let sig = match cached {
            Some(sig) => sig,
            None => {
                let canonical = message_signing::canonical_get_onboarding_status(self.public_key_b58);
                let fresh = sign_onboarding_request(self.signer, &canonical)?;
                agent_logic::sync::lock(&ONBOARDING_STATUS_SIG_CACHE)
                    .insert(cache_key, fresh.clone());
                fresh
            }
        };
        let request = GetOnboardingStatusRequest {
            public_key: self.public_key_b58.to_string(),
            request_signature: Some(sig),
        };
        Ok(self
            .client
            .get_onboarding_status(request)
            .await
            .map(tonic::Response::into_inner))
    }
}

/// One status read, bounded by the request timeout, which counts as DEADLINE_EXCEEDED.
async fn read_status<S: StatusSource>(
    source: &mut S,
) -> Result<std::result::Result<GetOnboardingStatusResponse, tonic::Status>> {
    match tokio::time::timeout(agent_logic::transport::RPC_TIMEOUT, source.read()).await {
        Ok(read) => read,
        Err(_) => Ok(Err(tonic::Status::deadline_exceeded(
            "no onboarding status within the request timeout",
        ))),
    }
}

/// A failed read worth repeating: unavailable, rate-limited, or timed out (`TimeoutExpired`).
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn transient_status(status: &tonic::Status) -> bool {
    match status.code() {
        tonic::Code::Unavailable
        | tonic::Code::DeadlineExceeded
        | tonic::Code::ResourceExhausted => true,
        tonic::Code::Cancelled => {
            let mut source = std::error::Error::source(status);
            while let Some(err) = source {
                if err.is::<tonic::TimeoutExpired>() {
                    return true;
                }
                source = err.source();
            }
            false
        }
        _ => false,
    }
}

/// The sleep before the next read: the poll interval (at least 1 s, or 5 s after rate-limiting), cut to the time left.
fn poll_sleep(
    polling: OnboardPolling,
    elapsed: std::time::Duration,
    rate_limited: bool,
) -> std::time::Duration {
    let floor = if rate_limited {
        std::time::Duration::from_secs(5)
    } else {
        std::time::Duration::from_secs(1)
    };
    polling
        .interval
        .max(floor)
        .min(polling.limit.saturating_sub(elapsed))
}

/// How a wait ended: the status that ended it and the last response read, if any.
struct WaitEnd {
    status: i32,
    last: Option<GetOnboardingStatusResponse>,
}

/// Reads the status until `phase` ends, an unknown status or another error stops it, or the limit passes.
async fn wait_onboarding<S: StatusSource>(
    source: &mut S,
    phase: OnboardPhase,
    mut status: i32,
    started: tokio::time::Instant,
    polling: OnboardPolling,
    entry: &OnboardingEntry<'_>,
) -> Result<WaitEnd> {
    let mut last: Option<GetOnboardingStatusResponse> = None;
    let mut rate_limited = false;
    loop {
        let elapsed = started.elapsed();
        let error_message = last.as_ref().and_then(|r| r.error_message.as_deref());
        match onboarding_poll_step(status, error_message, elapsed, polling.limit) {
            PollStep::Done => return Ok(WaitEnd { status, last }),
            PollStep::Sign if phase == OnboardPhase::Registered => {
                return Ok(WaitEnd { status, last });
            }
            PollStep::Fail(reason) => return Err(entry.stopped(status, &reason)),
            PollStep::Sign | PollStep::Wait => {}
        }
        println!(
            "Status: {} — {} (polling every {}s)...",
            onboarding_status_name(status).unwrap_or("UNKNOWN"),
            phase.waiting_for(),
            polling.interval.as_secs()
        );
        tokio::time::sleep(poll_sleep(polling, elapsed, rate_limited)).await;
        match read_status(source).await? {
            Ok(resp) => {
                rate_limited = false;
                status = resp.status;
                last = Some(resp);
            }
            Err(e) if transient_status(&e) => {
                rate_limited = e.code() == tonic::Code::ResourceExhausted;
                println!(
                    "Status read failed ({:?}); retrying within the time limit",
                    e.code()
                );
            }
            Err(e) => return Err(anyhow::Error::new(e).context("GetOnboardingStatus RPC failed")),
        }
    }
}

/// One status read; a transient failure is retried after the poll interval until the limit passes.
async fn read_status_retrying<S: StatusSource>(
    source: &mut S,
    started: tokio::time::Instant,
    polling: OnboardPolling,
) -> Result<GetOnboardingStatusResponse> {
    loop {
        match read_status(source).await? {
            Ok(resp) => return Ok(resp),
            Err(e) if transient_status(&e) && started.elapsed() < polling.limit => {
                let rate_limited = e.code() == tonic::Code::ResourceExhausted;
                println!(
                    "Status read failed ({:?}); retrying within the time limit",
                    e.code()
                );
                tokio::time::sleep(poll_sleep(polling, started.elapsed(), rate_limited)).await;
            }
            Err(e) => return Err(anyhow::Error::new(e).context("GetOnboardingStatus RPC failed")),
        }
    }
}

/// Maximum decoded message size for onboarding RPC clients.
const ONBOARDING_MAX_DECODING_BYTES: usize = 2 * 1024 * 1024;

/// Maximum retry budget for transient post-onboarding RPCs.
const LEDGER_ONBOARDING_RETRY_BUDGET: std::time::Duration = std::time::Duration::from_secs(30);

/// The onboarding multihash to sign, once the topology transactions the server sent are
/// checked against it: they must hash to it and bind the agent's key alone. A server that sends
/// none gets no signature, whatever the key kind.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn verified_onboarding_multihash(
    multihash: &str,
    topology_transactions: &[Vec<u8>],
    party_id: Option<&str>,
    agent_key: &message_signing::PartyPublicKey,
) -> Result<Vec<u8>> {
    let multihash_bytes = agent_logic::sign::decode_multihash(multihash)?;
    agent_logic::topology_verify::verify_onboarding_topology(
        topology_transactions,
        &multihash_bytes,
        agent_key,
        party_id.filter(|s| !s.is_empty()),
    )?;
    Ok(multihash_bytes)
}

/// One typed-status RPC call eligible for bounded transient retries.
#[allow(clippy::double_must_use)]
#[async_trait]
trait TransientRpcOp<T>: Send {
    async fn call(&mut self) -> std::result::Result<T, tonic::Status>;
}

/// Next backoff sleep for a transient gRPC failure, or `None` when not retryable or out of budget.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn next_transient_retry_delay(
    status: &tonic::Status,
    delay: std::time::Duration,
    elapsed: std::time::Duration,
    budget: std::time::Duration,
) -> Option<std::time::Duration> {
    if !transient_status(status) || elapsed >= budget {
        return None;
    }
    let floor = if status.code() == tonic::Code::ResourceExhausted {
        std::time::Duration::from_secs(5)
    } else {
        std::time::Duration::from_secs(1)
    };
    Some(delay.max(floor).min(budget.saturating_sub(elapsed)))
}

/// Retries `op` on transient gRPC statuses with 1s->2s->4s->5s backoff up to `budget`.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
async fn retry_transient_rpc<T, O: TransientRpcOp<T>>(
    budget: std::time::Duration,
    what: &str,
    op: &mut O,
) -> Result<T> {
    let started = tokio::time::Instant::now();
    let mut delay = std::time::Duration::from_secs(1);
    loop {
        match op.call().await {
            Ok(val) => return Ok(val),
            Err(status) => {
                let Some(sleep_for) =
                    next_transient_retry_delay(&status, delay, started.elapsed(), budget)
                else {
                    return Err(anyhow!(
                        "{what} RPC failed ({}): {}",
                        status.code(),
                        status.message()
                    ));
                };
                if !sleep_for.is_zero() {
                    tokio::time::sleep(sleep_for).await;
                }
                delay = delay
                    .saturating_mul(2)
                    .min(std::time::Duration::from_secs(5));
            }
        }
    }
}

/// Refuses to sign for an entry the server records under another key spec; UNSPECIFIED passes.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn check_registered_key_spec(reported: i32, signer: PartyKeySpec) -> Result<()> {
    if reported == ProtoPartyKeySpec::Unspecified as i32
        || reported == to_proto_key_spec(signer) as i32
    {
        return Ok(());
    }
    let recorded = ProtoPartyKeySpec::try_from(reported).map_or_else(
        |_| reported.to_string(),
        |spec| spec.as_str_name().to_string(),
    );
    anyhow::bail!(
        "the server records this agent's key as {recorded}, but the key here is {}; nothing was signed",
        signer.as_str()
    )
}

/// Whether RegisterAgent refused a non-Ed25519 key (P-384 or ML-DSA-65) this run generated:
/// a refusal status, never a transport error, so nothing was registered.
fn refuses_new_key(spec: PartyKeySpec, code: tonic::Code) -> bool {
    matches!(spec, PartyKeySpec::EcP384 | PartyKeySpec::MlDsa65)
        && matches!(
            code,
            tonic::Code::Unauthenticated
                | tonic::Code::InvalidArgument
                | tonic::Code::Unimplemented
        )
}

/// Comments out a refused new key's lines, so a rerun with `--key-spec ed25519` starts afresh.
fn set_aside_refused_key(env_file: &std::path::Path, status: &tonic::Status) -> anyhow::Error {
    let refused = format!(
        "RegisterAgent refused the new key ({:?}: {}): this server does not accept this agent key spec yet",
        status.code(),
        quoted_server_text(status.message())
    );
    match comment_out_env_keys(env_file, &["PARTY_AGENT_PRIVATE_KEY", "PARTY_AGENT_PUBLIC_KEY"]) {
        Ok(()) => anyhow!(
            "{refused}; rerun with --key-spec ed25519. The key was never registered: its PARTY_AGENT_PRIVATE_KEY \
             and PARTY_AGENT_PUBLIC_KEY lines in {} are now commented out.\n{}",
            env_file.display(),
            start_over_hint(env_file, PartyKeySpec::Ed25519)
        ),
        Err(e) => e.context(format!(
            "{refused}, and its lines in {} could not be commented out; remove its PARTY_AGENT_PRIVATE_KEY and \
             PARTY_AGENT_PUBLIC_KEY lines, then rerun with --key-spec ed25519",
            env_file.display()
        )),
    }
}

/// Validates local preconditions for `--replace-refused-key` before querying the server.
fn check_replace_refused_preconditions(
    party: Option<&str>,
    env_has_party: bool,
    has_private_key_flag: bool,
    env_has_public_without_key: bool,
    env_file: &std::path::Path,
) -> Result<()> {
    anyhow::ensure!(
        party.is_none() && !env_has_party,
        "--replace-refused-key cannot replace a key that already has PARTY_AGENT recorded"
    );
    anyhow::ensure!(
        !has_private_key_flag,
        "--replace-refused-key only replaces PARTY_AGENT_PRIVATE_KEY stored in {}",
        env_file.display()
    );
    anyhow::ensure!(
        !env_has_public_without_key,
        "--replace-refused-key requires PARTY_AGENT_PRIVATE_KEY in {}; use --env-file <new file> when the key is held externally",
        env_file.display()
    );
    Ok(())
}

/// Confirms the server reports `REFUSED` before backing up and replacing an existing key.
fn check_replace_refused_server_status(status: i32) -> Result<()> {
    anyhow::ensure!(
        status == ProtoOnboardingStatus::Refused as i32,
        "--replace-refused-key only replaces a key whose server status is REFUSED (current status: {})",
        onboarding_status_name(status).unwrap_or("UNKNOWN")
    );
    Ok(())
}

/// RegisterAgent call paired with a status probe for indeterminate-retry recovery.
#[allow(clippy::double_must_use)]
#[async_trait]
trait RegisterAgentOp: Send {
    async fn register(&mut self) -> std::result::Result<RegisterAgentResponse, tonic::Status>;
    async fn status(
        &mut self,
    ) -> Result<std::result::Result<GetOnboardingStatusResponse, tonic::Status>>;
}

/// SubmitOnboardingSignature call paired with a status probe for indeterminate-retry recovery.
#[allow(clippy::double_must_use)]
#[async_trait]
trait SubmitSignatureOp: Send {
    async fn submit(
        &mut self,
    ) -> std::result::Result<SubmitOnboardingSignatureResponse, tonic::Status>;
    async fn status(
        &mut self,
    ) -> Result<std::result::Result<GetOnboardingStatusResponse, tonic::Status>>;
}

/// Maximum window to keep polling onboarding status after a timed-out RegisterAgent
/// returns PermissionDenied while the earlier insert may still commit on the server.
const REGISTER_RECOVERY_POLL_LIMIT: std::time::Duration = std::time::Duration::from_secs(90);

/// Retries RegisterAgent on transient failures and recovers after indeterminate-attempt commits.
async fn register_agent_retrying<O: RegisterAgentOp>(
    op: &mut O,
    signer_spec: PartyKeySpec,
    generated_key: bool,
    env_file: &std::path::Path,
    started: tokio::time::Instant,
    polling: OnboardPolling,
) -> Result<RegisterAgentResponse> {
    let mut had_indeterminate_attempt = false;
    loop {
        match op.register().await {
            Ok(resp) => return Ok(resp),
            Err(status)
                if !had_indeterminate_attempt
                    && generated_key
                    && refuses_new_key(signer_spec, status.code()) =>
            {
                return Err(set_aside_refused_key(env_file, &status));
            }
            Err(status)
                if had_indeterminate_attempt && status.code() == tonic::Code::PermissionDenied =>
            {
                let remaining_overall = polling.limit.saturating_sub(started.elapsed());
                let recovery_budget = REGISTER_RECOVERY_POLL_LIMIT.min(remaining_overall);
                let recovery_deadline = tokio::time::Instant::now()
                    .checked_add(recovery_budget)
                    .unwrap_or_else(tokio::time::Instant::now);
                let mut delay = std::time::Duration::from_secs(1);
                loop {
                    match op.status().await {
                        Ok(Ok(status_resp)) => {
                            return Ok(RegisterAgentResponse {
                                success: true,
                                message: "Recovered registration from onboarding status".to_string(),
                                waiting_list_id: status_resp.waiting_list_id,
                                status: status_resp.status,
                            });
                        }
                        Ok(Err(s))
                            if s.code() == tonic::Code::NotFound || transient_status(&s) => {}
                        Err(_) => {}
                        Ok(Err(_)) => break,
                    }
                    let remaining =
                        recovery_deadline.saturating_duration_since(tokio::time::Instant::now());
                    if remaining.is_zero() {
                        break;
                    }
                    let sleep_for = delay.min(remaining);
                    tokio::time::sleep(sleep_for).await;
                    delay = delay
                        .saturating_mul(2)
                        .min(std::time::Duration::from_secs(5));
                }
                return Err(anyhow::Error::new(status).context(
                    "RegisterAgent RPC failed (if an earlier timed-out attempt still completes, \
                     re-running `cloud-agent onboard` will resume)",
                ));
            }
            Err(status) if transient_status(&status) && started.elapsed() < polling.limit => {
                let rate_limited = status.code() == tonic::Code::ResourceExhausted;
                if !rate_limited {
                    had_indeterminate_attempt = true;
                }
                println!(
                    "RegisterAgent failed ({:?}); retrying within the time limit",
                    status.code()
                );
                tokio::time::sleep(poll_sleep(polling, started.elapsed(), rate_limited)).await;
            }
            Err(status) => {
                return Err(anyhow::Error::new(status).context("RegisterAgent RPC failed"));
            }
        }
    }
}

/// Retries SubmitOnboardingSignature on transient failures and recovers post-commit transitions.
async fn submit_signature_retrying<O: SubmitSignatureOp>(
    op: &mut O,
    started: tokio::time::Instant,
    polling: OnboardPolling,
) -> Result<SubmitOnboardingSignatureResponse> {
    let mut had_indeterminate_attempt = false;
    loop {
        match op.submit().await {
            Ok(resp) => return Ok(resp),
            Err(status)
                if had_indeterminate_attempt
                    && status.code() == tonic::Code::FailedPrecondition =>
            {
                if let Ok(Ok(status_resp)) = op.status().await
                    && matches!(
                        ProtoOnboardingStatus::try_from(status_resp.status),
                        Ok(ProtoOnboardingStatus::TopologyCreated
                            | ProtoOnboardingStatus::Onboarded
                            | ProtoOnboardingStatus::Refused)
                    )
                {
                    return Ok(SubmitOnboardingSignatureResponse {
                        success: true,
                        message: "Recovered signature submission from onboarding status".to_string(),
                        status: status_resp.status,
                    });
                }
                return Err(
                    anyhow::Error::new(status).context("SubmitOnboardingSignature RPC failed"),
                );
            }
            Err(status) if transient_status(&status) && started.elapsed() < polling.limit => {
                let rate_limited = status.code() == tonic::Code::ResourceExhausted;
                if !rate_limited {
                    had_indeterminate_attempt = true;
                }
                println!(
                    "SubmitOnboardingSignature failed ({:?}); retrying within the time limit",
                    status.code()
                );
                tokio::time::sleep(poll_sleep(polling, started.elapsed(), rate_limited)).await;
            }
            Err(status) => {
                return Err(
                    anyhow::Error::new(status).context("SubmitOnboardingSignature RPC failed"),
                );
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn run_onboard(
    target: OnboardTarget,
    party: Option<String>,
    private_key: Option<agent_logic::secret::Zeroizing<String>>,
    key_spec: Option<PartyKeySpec>,
    replace_refused_key: bool,
    invite_code: String,
    agent_name: String,
    email: Option<String>,
    env_file: PathBuf,
    agent_toml: PathBuf,
    polling: OnboardPolling,
    usdcx: UsdcxOnboarding,
) -> Result<()> {
    run_onboard_with_link(
        target,
        party,
        private_key,
        key_spec,
        replace_refused_key,
        invite_code,
        agent_name,
        email,
        env_file,
        agent_toml,
        polling,
        usdcx,
        false,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn run_onboard_with_link(
    target: OnboardTarget,
    party: Option<String>,
    private_key: Option<agent_logic::secret::Zeroizing<String>>,
    key_spec: Option<PartyKeySpec>,
    replace_refused_key: bool,
    invite_code: String,
    agent_name: String,
    email: Option<String>,
    env_file: PathBuf,
    agent_toml: PathBuf,
    polling: OnboardPolling,
    usdcx: UsdcxOnboarding,
    no_link: bool,
) -> Result<()> {
    println!("=== Cloud Agent Self-Service Onboarding ===\n");
    let rpc = target.rpc.clone();
    // An env file of another network is never mixed with this one's settings.
    let recorded = read_env_value(&env_file, agent_logic::control_store::CHAIN_ENV).filter(|c| !c.trim().is_empty());
    if let (Some(network), Some(recorded)) = (&target.network, recorded) {
        anyhow::ensure!(
            recorded.trim().eq_ignore_ascii_case(network),
            "refusing to onboard: {} records CANTON_CHAIN={}, not {network}; give --network {}",
            env_file.display(),
            recorded.trim(),
            recorded.trim()
        );
    }

    // RegisterAgent gets only AGT-<invite>; a commitment links once the agent is onboarded.
    let (register_code, link_commitment) = split_onboarding_invite(&invite_code)?;

    let env_has_key = read_env_secret(&env_file, "PARTY_AGENT_PRIVATE_KEY")
        .is_some_and(|v| !v.is_empty());
    let env_has_party = read_env_value(&env_file, "PARTY_AGENT").is_some_and(|v| !v.is_empty());
    let env_has_public = read_env_value(&env_file, "PARTY_AGENT_PUBLIC_KEY")
        .is_some_and(|v| !v.is_empty());

    // Opened once, and before the env file changes: its config is checked first.
    let mut server: Option<OnboardServer> = None;

    // --replace-refused-key rotates an existing key only when the server confirms status REFUSED.
    if replace_refused_key {
        check_replace_refused_preconditions(
            party.as_deref(),
            env_has_party,
            private_key.is_some(),
            env_has_public && !env_has_key,
            &env_file,
        )?;
        if env_has_key {
            let existing_pk = read_env_secret(&env_file, "PARTY_AGENT_PRIVATE_KEY")
                .filter(|v| !v.is_empty())
                .ok_or_else(|| anyhow!("no PARTY_AGENT_PRIVATE_KEY in {}", env_file.display()))?;
            let existing_signer = agent_logic::signer::AgentSigner::from_private_key(&existing_pk)?;
            let existing_pub_b58 =
                bs58::encode(existing_signer.public_key().as_bytes()).into_string();
            println!("\nChecking server status before replacing key...");
            let opened = server.insert(OnboardServer::open(&target).await?);
            let mut source = RpcStatus {
                client: &mut opened.client,
                signer: &existing_signer,
                public_key_b58: &existing_pub_b58,
            };
            let status_resp = match read_status(&mut source).await? {
                Ok(resp) => resp,
                Err(status) => {
                    return Err(anyhow::Error::new(status).context(
                        "--replace-refused-key requires the server to confirm status REFUSED",
                    ));
                }
            };
            check_replace_refused_server_status(status_resp.status)?;
            let ts = agent_logic::clock::now_secs_i64();
            backup_refused_env_keys(&env_file, ts)?;
            println!(
                "Backed up refused key in {} under # PARTY_AGENT_*_REFUSED_{} (mode 0600).",
                env_file.display(),
                ts
            );
        }
    }

    // When generating a fresh key without --key-spec, query GetAgentConfig first and resolve the
    // default key spec (Ed25519 remains the default when --key-spec is omitted; P-384 and
    // ML-DSA-65 are opt-in via --key-spec).
    let needs_fresh_key = private_key.is_none()
        && party.is_none()
        && !env_has_party
        && (replace_refused_key || (!env_has_key && !env_has_public));
    let effective_key_spec = if needs_fresh_key && key_spec.is_none() {
        let opened = match server.take() {
            Some(opened) => opened,
            None => OnboardServer::open_shown(&target).await?,
        };
        Some(preferred_key_spec_from_config(&server.insert(opened).config))
    } else {
        key_spec
    };

    // Step 1: Handle keys; every identity check runs before the rpc is asked, and the checks of
    // its config before anything is written
    let key = choose_onboard_key(&env_file, party.as_deref(), private_key.as_ref(), effective_key_spec)?;
    let needs_config =
        !(party.is_some() || env_has_party) || read_env_value(&env_file, "SYNCHRONIZER_ID").is_none();
    if needs_config && server.is_none() {
        server = Some(OnboardServer::open_shown(&target).await?);
    }
    key.record(&env_file, &rpc)?;
    let OnboardKey { private_key: effective_key, public_key_b58, source, .. } = key;
    let generated_key = source == KeySource::Generated;
    let signer = agent_logic::signer::AgentSigner::from_private_key(&effective_key)?;
    let agent_public_key = signer.public_key();

    // If --party provided, write it and skip waiting list entirely
    if let Some(ref party_id) = party {
        write_party_agent(&env_file, party_id, agent_public_key.as_bytes())?;
        println!("PARTY_AGENT={} (from --party flag)", party_id);
    }

    // Check if already fully onboarded (either from --party or from .env)
    if let Some(party_id) = read_env_value(&env_file, "PARTY_AGENT")
        && !party_id.is_empty()
    {
        agent_logic::config::require_party_matches_key(&party_id, agent_public_key.as_bytes())
            .with_context(|| format!("PARTY_AGENT in {}", env_file.display()))?;
        // Still need server config if it is not already in .env
        if let Some(OnboardServer { config, .. }) = server.filter(|_| needs_config) {
            let pins = write_server_config_to_env(&env_file, &rpc, &config)?;
            println!("Server config written to {}", env_file.display());
            print_pins(&pins);
            maybe_write_agent_toml(&agent_toml, &config, Some(&agent_name));
        }
        println!("\nPARTY_AGENT={} — checking ledger onboarding...", party_id);
        complete_ledger_onboarding(&env_file, &rpc, Some(&party_id), Some(&effective_key)).await?;
        let pending_usdcx =
            start_usdcx_onboarding(&env_file, &rpc, Some(&party_id), Some(&effective_key), usdcx)
                .await;
        if no_link {
            skip_onboarding_invite_link(&env_file, &rpc, Some(&effective_key), link_commitment.is_some());
        } else {
            match complete_pending_after_registration(&env_file, &rpc, Some(&effective_key), true).await {
                Ok(resumed_link) => {
                    if !resumed_link && link_commitment.is_some() {
                        println!(
                            "The invite's link part applies only when this run registers the agent; to link, ask \
                             the owner for a link code and run `cloud-agent control link --code LNK-<code>`."
                        );
                    }
                }
                Err(e) => {
                    println!(
                        "\nWarning: {e:#}\nTo link this agent later, ask the owner for a link code \
                         and run `cloud-agent control link --code LNK-<code>`."
                    );
                }
            }
        }
        print_onboarding_complete();
        wait_usdcx_onboarding_confirmation(
            &env_file,
            &rpc,
            Some(&party_id),
            Some(&effective_key),
            pending_usdcx,
        )
        .await;
        return Ok(());
    }

    // Step 2: The server config, over a raw channel: no JWT auth needed
    let OnboardServer { mut client, config: config_resp } = match server {
        Some(opened) => opened,
        None => OnboardServer::open_shown(&target).await?,
    };
    let pins = write_server_config_to_env(&env_file, &rpc, &config_resp)?;
    println!("Server config written to {}", env_file.display());
    print_pins(&pins);
    maybe_write_agent_toml(&agent_toml, &config_resp, Some(&agent_name));

    // Step 4: Register on waiting list (idempotent)
    println!("\nRegistering agent on waiting list...");
    let canonical = message_signing::canonical_register_agent(&public_key_b58, Some(&register_code));
    let sig = sign_onboarding_request(&signer, &canonical)?;
    let evidence = agent_logic::control_store::RegisterEvidence {
        public_key_hex: hex::encode(&agent_public_key),
        invite_code: register_code.clone(),
        canonical_b64: base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &canonical),
        signature_b64: sig.signature.clone(),
        recorded_at: agent_logic::clock::now_secs_i64(),
    };

    // Steps 4-7 share one time limit for transient RPC retries and status polling.
    let started = tokio::time::Instant::now();
    let register_req = RegisterAgentRequest {
        public_key: public_key_b58.clone(),
        invite_code: Some(register_code.clone()),
        // Kept by the server only for an invite code no account owns.
        email: email.clone(),
        agent_name: Some(agent_name.clone()),
        request_signature: Some(sig.clone()),
        key_spec: to_proto_key_spec(signer.key_spec()) as i32,
    };
    struct RpcRegisterOp<'a> {
        client: &'a mut DAppProviderServiceClient<tonic::transport::Channel>,
        signer: &'a agent_logic::signer::AgentSigner,
        public_key_b58: &'a str,
        request: RegisterAgentRequest,
    }
    #[async_trait]
    impl RegisterAgentOp for RpcRegisterOp<'_> {
        async fn register(&mut self) -> std::result::Result<RegisterAgentResponse, tonic::Status> {
            self.client
                .register_agent(self.request.clone())
                .await
                .map(tonic::Response::into_inner)
        }
        async fn status(
            &mut self,
        ) -> Result<std::result::Result<GetOnboardingStatusResponse, tonic::Status>> {
            let mut source = RpcStatus {
                client: self.client,
                signer: self.signer,
                public_key_b58: self.public_key_b58,
            };
            read_status(&mut source).await
        }
    }
    let mut reg_op = RpcRegisterOp {
        client: &mut client,
        signer: &signer,
        public_key_b58: &public_key_b58,
        request: register_req,
    };
    let register_resp = register_agent_retrying(
        &mut reg_op,
        signer.key_spec(),
        generated_key,
        &env_file,
        started,
        polling,
    )
    .await?;

    println!(
        "Registration: {} (id={})",
        register_resp.message, register_resp.waiting_list_id
    );
    let entry = OnboardingEntry {
        waiting_list_id: register_resp.waiting_list_id,
        env_file: &env_file,
    };

    // Step 5: Poll for SIGNATURE_REQUIRED status
    let waited = wait_onboarding(
        &mut RpcStatus {
            client: &mut client,
            signer: &signer,
            public_key_b58: &public_key_b58,
        },
        OnboardPhase::Registered,
        register_resp.status,
        started,
        polling,
        &entry,
    )
    .await?;
    let mut current_status = waited.status;

    // Step 6: Sign multihash if needed
    if current_status == ProtoOnboardingStatus::SignatureRequired as i32 {
        // The multihash comes from the read that ended the wait, else from a new read
        let has_multihash =
            |r: &GetOnboardingStatusResponse| r.multihash.as_deref().is_some_and(|m| !m.is_empty());
        let status_resp = match waited
            .last
            .filter(|r| r.status == current_status && has_multihash(r))
        {
            Some(resp) => resp,
            None => {
                let mut source = RpcStatus {
                    client: &mut client,
                    signer: &signer,
                    public_key_b58: &public_key_b58,
                };
                read_status_retrying(&mut source, started, polling).await?
            }
        };
        check_registered_key_spec(status_resp.key_spec, signer.key_spec())?;

        let multihash = status_resp
            .multihash
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                anyhow::anyhow!("Status is SIGNATURE_REQUIRED but no multihash was provided")
            })?;

        println!("\nSigning multihash...");
        let multihash_bytes = verified_onboarding_multihash(
            &multihash,
            &status_resp.topology_transactions,
            status_resp.party_id.as_deref(),
            &signer.party_public_key(),
        )
        .map_err(|e| {
            anyhow!(
                "waiting-list id {}: {e:#}\n{}",
                entry.waiting_list_id,
                start_over_hint(entry.env_file, PartyKeySpec::Ed25519)
            )
        })?;
        println!(
            "Verified {} topology transaction(s) match multihash and agent key.",
            status_resp.topology_transactions.len()
        );
        let multihash_signature = signer.sign_onboarding_multihash(&multihash_bytes)?;

        let canonical = message_signing::canonical_submit_onboarding_signature(
            &public_key_b58,
            &multihash_signature,
        );
        let sig = sign_onboarding_request(&signer, &canonical)?;

        let submit_req = SubmitOnboardingSignatureRequest {
            public_key: public_key_b58.clone(),
            multihash_signature: multihash_signature.clone(),
            request_signature: Some(sig.clone()),
        };
        struct RpcSubmitSigOp<'a> {
            client: &'a mut DAppProviderServiceClient<tonic::transport::Channel>,
            signer: &'a agent_logic::signer::AgentSigner,
            public_key_b58: &'a str,
            request: SubmitOnboardingSignatureRequest,
        }
        #[async_trait]
        impl SubmitSignatureOp for RpcSubmitSigOp<'_> {
            async fn submit(
                &mut self,
            ) -> std::result::Result<SubmitOnboardingSignatureResponse, tonic::Status> {
                self.client
                    .submit_onboarding_signature(self.request.clone())
                    .await
                    .map(tonic::Response::into_inner)
            }
            async fn status(
                &mut self,
            ) -> Result<std::result::Result<GetOnboardingStatusResponse, tonic::Status>> {
                let mut source = RpcStatus {
                    client: self.client,
                    signer: self.signer,
                    public_key_b58: self.public_key_b58,
                };
                read_status(&mut source).await
            }
        }
        let mut submit_op = RpcSubmitSigOp {
            client: &mut client,
            signer: &signer,
            public_key_b58: &public_key_b58,
            request: submit_req,
        };
        let submit_resp = submit_signature_retrying(&mut submit_op, started, polling).await?;

        println!("Signature submitted: {}", submit_resp.message);
        current_status = submit_resp.status;
    }

    // Step 7: Poll for TOPOLOGY_CREATED status
    let waited = wait_onboarding(
        &mut RpcStatus {
            client: &mut client,
            signer: &signer,
            public_key_b58: &public_key_b58,
        },
        OnboardPhase::Signed,
        current_status,
        started,
        polling,
        &entry,
    )
    .await?;

    // Step 8: Write party_id to .env, from the read that saw the topology
    if let Some(resp) = waited.last.filter(|r| r.status == waited.status) {
        let party_id = record_server_party(
            &env_file,
            resp.party_id,
            agent_public_key.as_bytes(),
            "Status is TOPOLOGY_CREATED but no party_id was provided",
        )?;
        println!("\nTopology created! PARTY_AGENT={}", party_id);
    }

    // If we got here from a status that already had topology, fetch party_id
    if read_env_value(&env_file, "PARTY_AGENT").is_none() {
        let mut source = RpcStatus {
            client: &mut client,
            signer: &signer,
            public_key_b58: &public_key_b58,
        };
        let status_resp = read_status_retrying(&mut source, started, polling).await?;

        let party_id = record_server_party(
            &env_file,
            status_resp.party_id,
            agent_public_key.as_bytes(),
            "Onboarding completed but no party_id was provided",
        )?;
        println!("\nPARTY_AGENT={}", party_id);
    }

    // Persist registration evidence and any pending invite link before ledger onboarding
    // so a failure or rerun after PARTY_AGENT is written never loses them.
    persist_registration_artifacts(
        &env_file,
        &rpc,
        Some(&effective_key),
        &evidence,
        (!no_link && link_commitment.is_some()).then_some(invite_code.trim()),
    )?;

    // Steps 9-12: Ledger onboarding + non-blocking USDCx request submit first, then optional
    // passkey linking, then the closing banner, and finally an informational wait for DA's
    // USDCx bridge confirmation.
    let party_id = read_env_value(&env_file, "PARTY_AGENT");
    complete_ledger_onboarding(&env_file, &rpc, party_id.as_deref(), Some(&effective_key)).await?;
    let pending_usdcx =
        start_usdcx_onboarding(&env_file, &rpc, party_id.as_deref(), Some(&effective_key), usdcx)
            .await;
    if no_link {
        skip_onboarding_invite_link(&env_file, &rpc, Some(&effective_key), link_commitment.is_some());
    } else {
        let _ = complete_pending_after_registration(&env_file, &rpc, Some(&effective_key), false).await?;
    }
    print_onboarding_complete();
    wait_usdcx_onboarding_confirmation(
        &env_file,
        &rpc,
        party_id.as_deref(),
        Some(&effective_key),
        pending_usdcx,
    )
    .await;
    Ok(())
}

/// The code RegisterAgent gets and the link commitment of `AGT-<invite>-<commitment>`.
/// Any other code is sent as given, as before.
pub(crate) fn split_onboarding_invite(code: &str) -> Result<(String, Option<agent_control::Commitment>)> {
    let code = code.trim();
    match agent_control::split_invite_code(code) {
        Ok((bare, Some(commitment))) => Ok((bare, Some(commitment))),
        Ok((_, None)) => Ok((code.to_string(), None)),
        Err(e) => {
            let upper = code.to_ascii_uppercase();
            if upper.strip_prefix("AGT-").is_some_and(|rest| rest.contains('-')) {
                anyhow::bail!("the invite code's link part is not valid ({}): check the code", e.code_name());
            }
            Ok((code.to_string(), None))
        }
    }
}

/// The config the control link of a freshly onboarded agent runs with, from its env file.
fn onboarding_control_config(
    env_file: &std::path::Path,
    rpc: &str,
    key: Option<&agent_logic::secret::Zeroizing<String>>,
    process: &dyn Fn(&str) -> Option<std::ffi::OsString>,
) -> Result<BaseConfig> {
    let file_vars = env::FileVars::load_if_exists(env_file)?;
    let get = |name: &str| {
        file_vars
            .get_with(name, process)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    };
    let get_secret_or_val = |name: &str| {
        file_vars
            .get_secret_with(name, process)
            .map(|z| z.as_str().to_string())
            .or_else(|| get(name))
    };
    let party = get("PARTY_AGENT").ok_or_else(|| anyhow::anyhow!("PARTY_AGENT is not recorded"))?;
    let node_name = get("NODE_NAME").ok_or_else(|| anyhow::anyhow!("NODE_NAME is not recorded"))?;
    let ledger_key = get("LEDGER_SERVICE_PUBLIC_KEY")
        .ok_or_else(|| anyhow::anyhow!("LEDGER_SERVICE_PUBLIC_KEY is not recorded"))?;
    let mut config = match key {
        Some(k) => BaseConfig::for_party(&party, k, rpc, "", "", "", &node_name, &ledger_key)?,
        None => {
            let sealed = agent_logic::config::load_composite_party_key_from_lookup(&get_secret_or_val)?
                .ok_or_else(|| anyhow::anyhow!("PARTY_AGENT_KEY_SPEC=composite keyset missing from env"))?;
            BaseConfig::for_sealed_party(&party, sealed, rpc, "", "", "", &node_name, &ledger_key)?
        }
    };
    config.role = get("AGENT_ROLE").unwrap_or_else(|| "agent".to_string());
    config.token_ttl_secs = 3600;
    config.canton_chain = get(agent_logic::control_store::CHAIN_ENV);
    // The pins onboarding wrote; the link's attach installs them for this process.
    config.party_fee = get("PARTY_FEE");
    config.party_prepaid_traffic = get("PARTY_PREPAID_TRAFFIC");
    config.party_traffic_fee = get("PARTY_TRAFFIC_FEE");
    Ok(config)
}

/// Writes RegisterAgent evidence and any pending invite link as soon as PARTY_AGENT is recorded.
pub(crate) fn persist_registration_artifacts(
    env_file: &std::path::Path,
    rpc: &str,
    key: Option<&agent_logic::secret::Zeroizing<String>>,
    evidence: &agent_logic::control_store::RegisterEvidence,
    pending_invite: Option<&str>,
) -> Result<()> {
    use agent_logic::control_store::{ChainNetwork, ControlEnv, PendingInviteLink};
    let config = match onboarding_control_config(env_file, rpc, key, &|name| std::env::var_os(name)) {
        Ok(config) => config,
        Err(e) if pending_invite.is_none() => {
            tracing::warn!("agent control: no registration evidence kept: {e:#}");
            return Ok(());
        }
        Err(e) => return Err(e.context("the agent is registered, but the invite's link cannot run")),
    };
    let ChainNetwork::Mapped(network) = control::network_of(&config) else {
        if pending_invite.is_some() {
            println!(
                "\nCANTON_CHAIN is not devnet or mainnet, so the invite's link to its owner was skipped."
            );
        }
        return Ok(());
    };
    let party = agent_control::PartyId::parse(&config.party_id)
        .map_err(|_| anyhow::anyhow!("PARTY_AGENT={} is not a party id control accepts", config.party_id))?;
    let env = onboarding_control_env(env_file, &config, ControlEnv::from_process())?;
    let store = keep_evidence(&env, network, &party, evidence)?;
    println!("Registration evidence kept in {}", store.dir().display());
    if let Some(invite_with_commitment) = pending_invite {
        store.write_pending_invite_link(&PendingInviteLink {
            invite_with_commitment: invite_with_commitment.to_string(),
        })?;
    }
    Ok(())
}

/// True when a pending invite-link error is final (explicit decline or closed/expired code)
/// and should clear `pending_invite_link.json` so later reruns do not re-attempt it.
fn is_terminal_invite_link_error(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    text.contains("not confirmed: the text typed was not 'link'")
        || text.contains("the rpc reports this code as already used")
        || text.contains("the rpc reports this code as cancelled by the owner")
        || text.contains("the rpc reports this code as expired")
        || text.contains("the code has expired")
}

/// Runs any pending invite-link commitment stored during registration; returns true if handled.
pub(crate) async fn complete_pending_after_registration(
    env_file: &std::path::Path,
    rpc: &str,
    key: Option<&agent_logic::secret::Zeroizing<String>>,
    is_rerun: bool,
) -> Result<bool> {
    use agent_logic::control_store::{ChainNetwork, ControlEnv, ControlStore};
    let config = match onboarding_control_config(env_file, rpc, key, &|name| std::env::var_os(name)) {
        Ok(config) => config,
        Err(_) if is_rerun => return Ok(false),
        Err(e) => {
            tracing::warn!("agent control: skipping pending invite link check: {e:#}");
            return Ok(false);
        }
    };
    let ChainNetwork::Mapped(network) = control::network_of(&config) else {
        return Ok(false);
    };
    let Ok(party) = agent_control::PartyId::parse(&config.party_id) else {
        return Ok(false);
    };
    let env = onboarding_control_env(env_file, &config, ControlEnv::from_process())?;
    let store = ControlStore::locate(&env, network, &party)?;
    let Some(pending) = store.read_pending_invite_link()? else {
        return Ok(false);
    };
    if store.snapshot()?.is_some() {
        store.clear_pending_invite_link()?;
        return Ok(true);
    }
    let (invite, commitment) = split_onboarding_invite(&pending.invite_with_commitment)?;
    let Some(commitment) = commitment else {
        store.clear_pending_invite_link()?;
        return Ok(false);
    };
    let link = async {
        let ctx = control::ControlContext::open(config, &env, Some(env_file.to_path_buf())).await?;
        let control_rpc = control::ControlRpc::connect(&ctx.config)
            .await
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        let mut out = std::io::stdout();
        control::link::run_invite_link(
            &ctx,
            &control_rpc,
            &control::prompt::Terminal,
            &mut out,
            &invite,
            commitment,
        )
        .await
    };
    match link.await {
        Ok(control::link::InviteLinkOutcome::Linked(_))
        | Ok(control::link::InviteLinkOutcome::Skipped) => {
            store.clear_pending_invite_link()?;
            Ok(true)
        }
        Ok(control::link::InviteLinkOutcome::NoTerminal) => {
            // Keep pending_invite_link.json so re-running `cloud-agent onboard` in a terminal resumes it.
            Ok(true)
        }
        Err(e) => {
            if is_terminal_invite_link_error(&e) {
                let _ = store.clear_pending_invite_link();
            }
            Err(e.context(
                "the agent is onboarded, but linking it to its owner failed; see `cloud-agent control show`",
            ))
        }
    }
}

/// Clears any stored pending invite link when `--no-link` is passed and explains how to link later.
pub(crate) fn skip_onboarding_invite_link(
    env_file: &std::path::Path,
    rpc: &str,
    key: Option<&agent_logic::secret::Zeroizing<String>>,
    invite_had_link: bool,
) {
    use agent_logic::control_store::{ChainNetwork, ControlEnv, ControlStore};
    let mut had_stored = false;
    if let Ok(config) = onboarding_control_config(env_file, rpc, key, &|name| std::env::var_os(name))
        && let ChainNetwork::Mapped(network) = control::network_of(&config)
        && let Ok(party) = agent_control::PartyId::parse(&config.party_id)
        && let Ok(env) = onboarding_control_env(env_file, &config, ControlEnv::from_process())
        && let Ok(store) = ControlStore::locate(&env, network, &party)
    {
        had_stored = store.read_pending_invite_link().ok().flatten().is_some();
        let _ = store.clear_pending_invite_link();
    }
    if invite_had_link || had_stored {
        println!(
            "\nPasskey linking: skipped (--no-link); this agent remains unlinked.\n\
             To link this agent later, create a link code on the Agent page and run:\n  \
             cloud-agent control link --code LNK-<code>"
        );
    }
}

/// The control settings of onboarding: the agent folder is the env file's directory.
fn onboarding_control_env(
    env_file: &std::path::Path,
    config: &BaseConfig,
    process: agent_logic::control_store::ControlEnv,
) -> Result<agent_logic::control_store::ControlEnv> {
    Ok(agent_logic::control_store::ControlEnv {
        chain: config.canton_chain.clone(),
        marker: read_env_value(env_file, agent_logic::control_store::MARKER_ENV).or(process.marker.clone()),
        party: Some(config.party_id.clone()),
        agent_dir: Some(agent_logic::agent_dir::of_env_file(Some(env_file))?),
        ..process
    })
}

/// Writes the registration evidence into the agent's control store, which it creates.
pub(crate) fn keep_evidence(
    env: &agent_logic::control_store::ControlEnv,
    network: agent_control::Network,
    party: &agent_control::PartyId,
    evidence: &agent_logic::control_store::RegisterEvidence,
) -> Result<agent_logic::control_store::ControlStore> {
    let store = agent_logic::control_store::ControlStore::locate(env, network, party)?;
    store.write_evidence(evidence)?;
    Ok(store)
}

#[cfg(test)]
mod onboarding_invite_tests {
    use super::*;

    #[test]
    fn onboarding_creates_the_store_in_the_agent_folder() {
        let dir = std::env::temp_dir().join(format!("onboard-store-{}", agent_logic::clock::now_micros_i64()));
        std::fs::create_dir_all(&dir).unwrap();
        let env_file = dir.join(".env");
        let party = agent_logic::control_store::testing::party_for(test_keys::seed32("cloud_agent.onboarding.store_agent"), "agent-1").unwrap();
        let mut config = BaseConfig::test_minimal().unwrap();
        config.party_id = party.to_string();
        config.canton_chain = Some("devnet".into());
        let env = onboarding_control_env(&env_file, &config, agent_logic::control_store::ControlEnv::default()).unwrap();
        let evidence = agent_logic::control_store::RegisterEvidence {
            public_key_hex: "00".into(),
            invite_code: INVITE.into(),
            canonical_b64: "Y2Fu".into(),
            signature_b64: "c2ln".into(),
            recorded_at: 5,
        };
        let store = keep_evidence(&env, agent_control::Network::Devnet, &party, &evidence).unwrap();
        assert_eq!(store.dir(), dir.join("control"));
        assert_eq!(store.read_evidence().unwrap(), Some(evidence));
        let _ = std::fs::remove_dir_all(&dir);
    }

    const INVITE: &str = "AGT-A4DQOBYHA4DQOBYHA4DQOBYHA4";
    const WITH_COMMITMENT: &str = "AGT-A4DQOBYHA4DQOBYHA4DQOBYHA4-7PDLYHDL3UPMASYI2D7E4FRQJA";

    #[test]
    fn register_agent_gets_only_the_bare_invite() {
        let (bare, commitment) = split_onboarding_invite(WITH_COMMITMENT).unwrap();
        assert_eq!(bare, INVITE);
        assert_eq!(agent_control::format_invite_code(&bare, &commitment.unwrap()).unwrap(), WITH_COMMITMENT);
        let (bare, commitment) = split_onboarding_invite(&WITH_COMMITMENT.to_ascii_lowercase()).unwrap();
        assert!(bare == INVITE && commitment.is_some());
        for code in [INVITE, "AGT-x", "LEGACY-CODE"] {
            assert_eq!(split_onboarding_invite(code).unwrap(), (code.to_string(), None), "{code}");
        }
        let err = split_onboarding_invite(&format!("{INVITE}-NOTBASE32")).unwrap_err();
        assert!(err.to_string().contains("link part is not valid"), "{err}");
    }

    #[test]
    fn the_onboarding_link_reads_the_env_file() {
        let dir = std::env::temp_dir().join(format!("onboard-link-{}", agent_logic::clock::now_micros_i64()));
        std::fs::create_dir_all(&dir).unwrap();
        let env_file = dir.join(".env");
        let seed = test_keys::seed32("cloud_agent.onboarding.link_agent");
        let key = agent_logic::secret::Zeroizing::new(bs58::encode(seed).into_string());
        let party = agent_logic::control_store::testing::party_for(seed, "agent-1").unwrap();
        let ledger = bs58::encode(test_keys::ed25519::signing_key("cloud_agent.onboarding.ledger_service").verifying_key().to_bytes()).into_string();
        let (fee, traffic) = (format!("fee::1220{}", "a".repeat(64)), format!("traffic::1220{}", "b".repeat(64)));
        let traffic_fee = format!("traffic-fee::1220{}", "c".repeat(64));
        std::fs::write(
            &env_file,
            format!(
                "PARTY_AGENT={party}\nNODE_NAME=n1\nLEDGER_SERVICE_PUBLIC_KEY={ledger}\nCANTON_CHAIN=devnet\n\
                 PARTY_FEE={fee}\nPARTY_PREPAID_TRAFFIC={traffic}\nPARTY_TRAFFIC_FEE={traffic_fee}\n"
            ),
        )
        .unwrap();
        let config = onboarding_control_config(&env_file, "http://127.0.0.1:1", Some(&key), &|_| None).unwrap();
        assert_eq!(config.party_id, party.to_string());
        assert_eq!(config.canton_chain.as_deref(), Some("devnet"));
        assert_eq!(config.orderbook_grpc_url, "http://127.0.0.1:1");
        // The link's attach installs these pins for the rest of the onboarding process.
        assert_eq!((config.party_fee, config.party_prepaid_traffic), (Some(fee), Some(traffic)));
        assert_eq!(config.party_traffic_fee, Some(traffic_fee));
        std::fs::write(&env_file, format!("PARTY_AGENT={party}\n")).unwrap();
        assert!(onboarding_control_config(&env_file, "http://127.0.0.1:1", Some(&key), &|_| None).is_err());
    }
}

/// Where the agent key of `onboard` comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KeySource {
    /// A flag, the environment or the prompt.
    Supplied,
    EnvFile,
    /// This run generated it.
    Generated,
}

/// The agent key `onboard` signs with.
struct OnboardKey {
    /// The encoded private key.
    private_key: agent_logic::secret::Zeroizing<String>,
    /// The Base58 public key.
    public_key_b58: String,
    spec: PartyKeySpec,
    source: KeySource,
}

impl OnboardKey {
    /// Writes to the env file what it does not hold of the key yet; a supplied private key stays out.
    fn record(&self, env_file: &std::path::Path, rpc: &str) -> Result<()> {
        if self.source == KeySource::Generated {
            upsert_env_secret(env_file, "PARTY_AGENT_PRIVATE_KEY", &self.private_key)?;
        }
        upsert_env_value(env_file, "PARTY_AGENT_PUBLIC_KEY", &self.public_key_b58)?;
        if self.source != KeySource::EnvFile {
            upsert_env_value(env_file, "ORDERBOOK_GRPC_URL", rpc)?;
        }
        if self.source == KeySource::Generated {
            println!(
                "Private key written to {} (mode 0600); keep a backup copy of it.",
                env_file.display()
            );
        }
        println!("Public key ({}): {}", self.spec.as_str(), self.public_key_b58);
        Ok(())
    }
}

/// Onboarding Step 1: the agent key from the supplied value, the env file, or a new keypair
/// (Ed25519 unless `key_spec` says otherwise). Every identity check runs here, and nothing is
/// written: see [`OnboardKey::record`].
fn choose_onboard_key(
    env_file: &std::path::Path,
    party: Option<&str>,
    supplied: Option<&agent_logic::secret::Zeroizing<String>>,
    key_spec: Option<PartyKeySpec>,
) -> Result<OnboardKey> {
    use agent_logic::secret::Zeroizing;
    use agent_logic::signer::AgentSigner;
    let env_value = |name: &str| read_env_value(env_file, name).filter(|v| !v.is_empty());
    let recorded_party = env_value("PARTY_AGENT");
    let recorded_public = env_value("PARTY_AGENT_PUBLIC_KEY");
    let hint = || start_over_hint(env_file, key_spec.unwrap_or(PartyKeySpec::Ed25519));
    let inspect = |encoded: &str| -> Result<(AgentSigner, String)> {
        let signer = AgentSigner::from_private_key(encoded)?;
        let pub_b58 = bs58::encode(signer.public_key().as_bytes()).into_string();
        Ok((signer, pub_b58))
    };
    // A key must match the recorded public key and the party in use (--party, else PARTY_AGENT).
    let check_identity = |public: &[u8], what: &str| -> Result<()> {
        if let Some(recorded) = &recorded_public {
            let same = message_signing::PartyPublicKey::from_base58(recorded.trim())
                .is_ok_and(|k| k.as_bytes() == public);
            anyhow::ensure!(
                same,
                "{what} does not match PARTY_AGENT_PUBLIC_KEY in {}.\n{}",
                env_file.display(),
                hint()
            );
        }
        match (party, &recorded_party) {
            (Some(party), _) => agent_logic::config::require_party_matches_key(party, public)
                .context("refusing to record PARTY_AGENT"),
            (None, Some(recorded)) => {
                agent_logic::config::require_party_matches_key(recorded, public)
                    .with_context(|| format!("PARTY_AGENT in {}", env_file.display()))
            }
            (None, None) => Ok(()),
        }
    };

    if let Some(pk_encoded) = supplied {
        // Key supplied via flag, environment or prompt: derive the public key, keep the key out of .env
        let (signer, pub_b58) = inspect(pk_encoded)?;
        let detected_spec = signer.key_spec();
        if let Some(requested) = key_spec {
            anyhow::ensure!(
                requested == detected_spec,
                "--key-spec {} conflicts with the supplied {} private key; omit --key-spec to use it.\n{}",
                requested.as_str(),
                detected_spec.as_str(),
                hint()
            );
        }
        check_identity(signer.public_key().as_bytes(), "the supplied private key")?;
        match env_value("PARTY_AGENT_PRIVATE_KEY").map(Zeroizing::new) {
            Some(existing) => {
                let same = AgentSigner::from_private_key(&existing)
                    .is_ok_and(|s| s.public_key() == signer.public_key());
                anyhow::ensure!(
                    same,
                    "{} already holds a different PARTY_AGENT_PRIVATE_KEY — remove it or omit --private-key.\n{}",
                    env_file.display(),
                    hint()
                );
            }
            None => println!(
                "Private key not written to {} — pass --private-key or enter it when prompted.",
                env_file.display()
            ),
        }
        Ok(OnboardKey {
            private_key: pk_encoded.clone(),
            public_key_b58: pub_b58,
            spec: detected_spec,
            source: KeySource::Supplied,
        })
    } else if let Some(pk) = env_value("PARTY_AGENT_PRIVATE_KEY") {
        // Existing private key in .env
        println!("Found existing private key in {}", env_file.display());
        let pk = Zeroizing::new(pk);
        let (signer, pub_b58) = inspect(&pk)
            .with_context(|| format!("PARTY_AGENT_PRIVATE_KEY in {}", env_file.display()))?;
        let detected_spec = signer.key_spec();
        if let Some(requested) = key_spec.filter(|requested| *requested != detected_spec) {
            let removable = if party.is_none() && recorded_party.is_none() {
                " No PARTY_AGENT is recorded there: if that key was never registered, its PARTY_AGENT_PRIVATE_KEY \
                 and PARTY_AGENT_PUBLIC_KEY lines may be removed."
            } else {
                ""
            };
            anyhow::bail!(
                "--key-spec {} conflicts with the existing {} private key in {}.{removable}\n{}",
                requested.as_str(),
                detected_spec.as_str(),
                env_file.display(),
                hint()
            );
        }
        check_identity(signer.public_key().as_bytes(), "PARTY_AGENT_PRIVATE_KEY")?;
        Ok(OnboardKey {
            private_key: pk,
            public_key_b58: pub_b58,
            spec: detected_spec,
            source: KeySource::EnvFile,
        })
    } else if let Some(party) = party {
        anyhow::bail!(
            "--party {party} needs that party's private key — pass --private-key or run in a terminal to be prompted"
        );
    } else if recorded_party.is_some() || recorded_public.is_some() {
        anyhow::bail!(
            "{} already records an identity but no PARTY_AGENT_PRIVATE_KEY — \
             pass --private-key or run in a terminal to be prompted",
            env_file.display()
        );
    } else {
        // No key provided and none in .env — generate new keypair (default: Ed25519)
        let spec = key_spec.unwrap_or(PartyKeySpec::Ed25519);
        println!("Generating new {} keypair...", spec.as_str());
        let (priv_str, pub_b58) = agent_logic::sign::generate_keypair_for_spec(spec)?;
        Ok(OnboardKey {
            private_key: priv_str,
            public_key_b58: pub_b58,
            spec,
            source: KeySource::Generated,
        })
    }
}

/// Minimal config for the `onboard` CLI path.
///
/// The full `BaseConfig` is driven by `agent.toml` + `.env` + `configuration.toml`
/// and is needed for the `cloud-agent agent` runtime (markets, LP settings, etc.).
/// The `onboard` subcommand only needs identity + endpoint info, all of which live
/// in `.env` after Step 2 of `run_onboard`. Using this struct lets the onboard
/// path run without any `agent.toml` at all.
pub struct OnboardConfig {
    pub party_id: String,
    pub role: String,
    pub private_key: agent_logic::secret::SealedPartyKey,
    pub node_name: String,
    pub ledger_service_public_key: [u8; 32],
    pub token_ttl_secs: u64,
    pub connection_timeout_secs: u64,
    pub request_timeout_secs: u64,
}

impl OnboardConfig {
    /// Env-driven config; the overrides (flags, prompt, freshly written .env
    /// values) win over `PARTY_AGENT` / `PARTY_AGENT_PRIVATE_KEY`.
    pub fn from_env_with(
        party_override: Option<&str>,
        key_override: Option<&agent_logic::secret::Zeroizing<String>>,
    ) -> Result<Self> {
        Self::from_lookup(&|name| std::env::var(name).ok(), party_override, key_override)
    }

    /// [`Self::from_env_with`] reading the variables through `get`.
    #[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
    pub fn from_lookup(
        get: &dyn Fn(&str) -> Option<String>,
        party_override: Option<&str>,
        key_override: Option<&agent_logic::secret::Zeroizing<String>>,
    ) -> Result<Self> {
        let party_id = match party_override {
            Some(p) => p.to_string(),
            None => get("PARTY_AGENT")
                .ok_or_else(|| anyhow::anyhow!("PARTY_AGENT env var is required"))?,
        };
        let private_key = match key_override {
            Some(k) => agent_logic::config::decode_party_private_key(k)?,
            None => match agent_logic::config::load_composite_party_key_from_lookup(get)? {
                Some(comp) => comp,
                None => {
                    let private_key_base58 = agent_logic::secret::Zeroizing::new(
                        get("PARTY_AGENT_PRIVATE_KEY").ok_or_else(|| {
                            anyhow::anyhow!(
                                "PARTY_AGENT_PRIVATE_KEY env var (or --private-key) is required"
                            )
                        })?,
                    );
                    agent_logic::config::decode_party_private_key(&private_key_base58)?
                }
            },
        };
        let node_name = get("NODE_NAME")
            .ok_or_else(|| anyhow::anyhow!("NODE_NAME env var is required"))?;
        let ledger_service_public_key_base58 = get("LEDGER_SERVICE_PUBLIC_KEY")
            .ok_or_else(|| anyhow::anyhow!("LEDGER_SERVICE_PUBLIC_KEY env var is required"))?;
        let ledger_service_public_key =
            agent_logic::config::decode_public_key(&ledger_service_public_key_base58)?;

        Ok(Self {
            party_id,
            role: get("AGENT_ROLE").unwrap_or_else(|| "agent".to_string()),
            private_key,
            node_name,
            ledger_service_public_key,
            token_ttl_secs: 3600,
            connection_timeout_secs: 30,
            request_timeout_secs: 120,
        })
    }
}

/// The onboarding config from `process` and `env_file`; a set variable wins
/// over the file, and the process environment is left unchanged.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn onboard_env(
    env_file: &std::path::Path,
    process: &dyn Fn(&str) -> Option<std::ffi::OsString>,
    party_override: Option<&str>,
    key_override: Option<&agent_logic::secret::Zeroizing<String>>,
) -> Result<(OnboardConfig, env::FileVars)> {
    let file_vars = env::FileVars::load_if_exists(env_file)?;
    let file_key = if key_override.is_none() {
        file_vars.get_secret_with("PARTY_AGENT_PRIVATE_KEY", process)
    } else {
        None
    };
    let effective_key = key_override.or(file_key.as_ref());
    let cfg = OnboardConfig::from_lookup(
        &|name| {
            file_vars
                .get_secret_with(name, process)
                .map(|z| z.as_str().to_string())
                .or_else(|| file_vars.get_with(name, process))
        },
        party_override,
        effective_key,
    )
    .context("Failed to load onboarding config from .env")?;
    Ok((cfg, file_vars))
}

/// Where the ledger steps of onboarding read their settings.
pub(crate) struct LedgerEnv<'a> {
    /// A variable as the agent's start set it: the process env, else the env file.
    pub setting: &'a dyn Fn(&str) -> Option<String>,
    /// A variable onboarding may have written during this run: the env file as written.
    pub written: &'a dyn Fn(&str) -> Option<String>,
    /// The op-cert file a local composite party's session needs; none with the remote signer.
    pub op_cert: Option<std::path::PathBuf>,
}

/// Complete ledger onboarding (preapproval + user-service).
/// Called after PARTY_AGENT is set in .env. Does not require `agent.toml`.
pub async fn complete_ledger_onboarding(
    env_file: &std::path::Path,
    rpc: &str,
    party_override: Option<&str>,
    key_override: Option<&agent_logic::secret::Zeroizing<String>>,
) -> Result<()> {
    // Settings read lazily elsewhere, if written to the env file during this
    // run, apply from the next start.
    let process = |name: &str| std::env::var_os(name);
    let (cfg, file_vars) = onboard_env(env_file, &process, party_override, key_override)?;
    let setting = |name: &str| file_vars.get_with(name, &process);
    let written = |name: &str| read_env_value(env_file, name);
    let op_cert = agent_logic::agent_dir::of_env_file(Some(env_file))
        .and_then(|dir| crate::composite_ops::process_op_cert_path(&dir))
        .ok();
    complete_ledger_onboarding_with(cfg, rpc, LedgerEnv { setting: &setting, written: &written, op_cert }).await
}

/// The ledger steps of onboarding for an agent whose operational keys the remote signer holds,
/// with the settings its start applied.
pub async fn complete_ledger_onboarding_remote(config: &BaseConfig) -> Result<()> {
    let cfg = OnboardConfig {
        party_id: config.party_id.clone(),
        role: std::env::var("AGENT_ROLE").ok().filter(|r| !r.trim().is_empty()).unwrap_or_else(|| "agent".to_string()),
        private_key: config.private_key.clone(),
        node_name: config.node_name.clone(),
        ledger_service_public_key: config.ledger_service_public_key,
        token_ttl_secs: 3600,
        connection_timeout_secs: 30,
        request_timeout_secs: 120,
    };
    let process = |name: &str| std::env::var(name).ok().filter(|v| !v.trim().is_empty());
    complete_ledger_onboarding_with(cfg, &config.orderbook_grpc_url, LedgerEnv { setting: &process, written: &process, op_cert: None })
        .await
}

pub(crate) async fn complete_ledger_onboarding_with(cfg: OnboardConfig, rpc: &str, env: LedgerEnv<'_>) -> Result<()> {
    // Onboarding does not attach: what it signs here and in the USDCx steps runs on the
    // network the operator chose (AGENT_NETWORK, else that of a known rpc) and the
    // synchronizer the env file names.
    crate::control::install_signing_settings_unless_installed(crate::control::onboarding_signing_settings(
        &(env.setting)("SYNCHRONIZER_ID").unwrap_or_default(),
        (env.setting)(agent_logic::control_store::NETWORK_ENV).as_deref(),
        rpc,
    ));
    let signer = agent_logic::signer::resolve(&cfg.private_key)?;
    let agent_public_key = signer.public_key();
    if !signer.is_composite() {
        agent_logic::config::require_party_matches_key(&cfg.party_id, agent_public_key.as_bytes())
            .context("refusing to complete onboarding")?;
    } else {
        if let Some(op_cert) = &env.op_cert {
            let _ = crate::composite_ops::try_load_op_cert_into_session_manager(op_cert, &signer);
        }
        let sync_id = (env.setting)("SYNCHRONIZER_ID").unwrap_or_default();
        let network = (env.setting)(agent_logic::control_store::CHAIN_ENV)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                agent_logic::config::infer_session_network(None, &sync_id, rpc).to_string()
            });
        agent_logic::signer::SessionManager::ensure_for_signer(
            &signer,
            rpc,
            &network,
            &cfg.party_id,
            None,
            None,
        )
        .await
        .context("Failed to activate 1-hour ML-DSA-65 session for composite party")?;
    }

    println!(
        "\nCompleting ledger onboarding for party {}...",
        cfg.party_id
    );

    let mut client = DAppProviderClient::new(
        rpc,
        &cfg.party_id,
        &cfg.role,
        &cfg.private_key,
        cfg.token_ttl_secs,
        Some(cfg.node_name.as_str()),
        &cfg.ledger_service_public_key,
        Some(cfg.connection_timeout_secs),
        Some(cfg.request_timeout_secs),
    )
    .await
    .context("Failed to create authenticated DAppProvider client")?;

    // Template IDs for on-chain contract lookups
    const TMPL_USER_SERVICE: &str =
        "#utility-settlement-app-v1:Utility.Settlement.App.V1.Service.User:UserService";
    const TMPL_USER_SERVICE_REQUEST: &str =
        "#utility-settlement-app-v1:Utility.Settlement.App.V1.Service.User:UserServiceRequest";

    // Fetch the faucet-supported instrument list once (drives Splice CC and CIP-56 preapprovals),
    // retrying transient gRPC statuses for up to 30 s right after onboarding.
    struct ListFaucetOp<'a>(&'a mut DAppProviderClient);
    #[async_trait]
    impl TransientRpcOp<Vec<orderbook_proto::ledger::FaucetInstrument>> for ListFaucetOp<'_> {
        async fn call(
            &mut self,
        ) -> std::result::Result<Vec<orderbook_proto::ledger::FaucetInstrument>, tonic::Status> {
            self.0.try_list_faucet_instruments().await
        }
    }
    let faucet_instruments = retry_transient_rpc(
        LEDGER_ONBOARDING_RETRY_BUDGET,
        "ListFaucetInstruments",
        &mut ListFaucetOp(&mut client),
    )
    .await
    .context("Failed to fetch faucet instruments from payments-rpc")?;

    // The Amulet entry carries both the CC admin (DSO) and the featured-app
    // operator; the DSO party also keeps CC out of the CIP-56 loop below.
    let amulet_entry = faucet_instruments
        .iter()
        .find(|i| i.token_name == "Amulet")
        .filter(|i| !i.registry.is_empty() && !i.operator.is_empty());
    let cc_dso_party = amulet_entry.map(|i| i.registry.clone()).unwrap_or_default();
    // Every preapproval that could not be created, reported once at the end.
    let mut cc_preapproval_failure: Option<&str> = None;
    let mut preapproval_failures: Vec<String> = Vec::new();

    // 11a-CC: Create Splice TransferPreapproval for CC (required for CC auto-completion).
    // Check if Splice preapproval or proposal already exists.
    let splice_preapproval_templates = [
        "#splice-amulet:Splice.AmuletRules:TransferPreapproval".to_string(),
        "#splice-wallet:Splice.Wallet.TransferPreapproval:TransferPreapprovalProposal".to_string(),
    ];
    // An unreadable snapshot must neither look like coverage nor drive a
    // duplicate create, so the CC step is skipped and recorded instead.
    let cc_coverage = match client.get_active_contracts(&splice_preapproval_templates).await {
        Ok(contracts) => {
            let entries: Vec<(String, Option<String>)> = contracts
                .iter()
                .map(|c| (c.template_id.clone(), struct_field_string(c, "expiresAt")))
                .collect();
            // Renew ahead of expiry: Splice asserts expiresAt when the transfer runs.
            Some(classify_cc_coverage(&entries, cc_renewal_deadline(agent_logic::clock::now_utc())))
        }
        Err(e) => {
            println!("Warning: could not query existing Splice CC preapprovals: {:#}", e);
            cc_preapproval_failure = Some("existing-preapproval query failed");
            None
        }
    };
    if cc_coverage == Some(CcCoverage::ProposalPending) {
        println!(
            "Splice CC preapproval proposal is pending featured-app acceptance; not creating another."
        );
    }
    /// Submit an onboarding ledger transaction, retrying `UNKNOWN_INFORMEES` up to 30 seconds
    /// while a newly allocated decentralized party propagates on the synchronizer.
    async fn submit_onboarding_tx_with_informee_retry(
        client: &mut DAppProviderClient,
        req: PrepareTransactionRequest,
        expectation: &OperationExpectation,
    ) -> Result<()> {
        const MAX_RETRIES: u32 = 30;
        let mut attempt = 0u32;
        loop {
            match client
                .submit_transaction(req.clone(), expectation, false, false, false)
                .await
            {
                Ok(_) => return Ok(()),
                Err(e) if attempt < MAX_RETRIES && format!("{e:#}").contains("UNKNOWN_INFORMEES") => {
                    attempt = attempt.saturating_add(1);
                    if attempt == 1 {
                        println!(
                            "Waiting for synchronizer topology indexing (UNKNOWN_INFORMEES); retrying..."
                        );
                    }
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                Err(e) => return Err(e),
            }
        }
    }

    if cc_coverage == Some(CcCoverage::Missing) {
        if amulet_entry.is_none() {
            println!(
                "Warning: no usable Amulet entry in the preapproval target list; skipping CC preapproval."
            );
            cc_preapproval_failure = Some("no Amulet preapproval target");
        } else if let Some(amulet) = amulet_entry {
            let dso_for_cc = amulet.registry.clone();
            let amulet_operator = amulet.operator.clone();
            println!("Creating Splice preapproval for CC...");
            let expectation = OperationExpectation::RequestPreapproval {
                party: cfg.party_id.clone(),
                operator: named_party(&amulet_operator),
                instrument_admin: named_party(&dso_for_cc),
            };
            match submit_onboarding_tx_with_informee_retry(
                &mut client,
                PrepareTransactionRequest {
                    operation: TransactionOperation::RequestPreapproval as i32,
                    params: Some(Params::RequestPreapproval(RequestPreapprovalParams {
                        instrument_admin: dso_for_cc,
                        instrument_allowances: vec![],
                        operator: amulet_operator,
                    })),
                    request_signature: None,
                    controller_command: None,
                },
                &expectation,
            )
            .await
            {
                Ok(_) => println!(
                    "Splice preapproval proposal created for CC (pending featured-app acceptance)."
                ),
                Err(e) => {
                    println!("Warning: failed to create CC preapproval: {:#}", e);
                    cc_preapproval_failure = Some("creation failed");
                }
            }
        }
    } else if cc_coverage == Some(CcCoverage::Active) {
        println!("Splice CC preapproval already exists and is current.");
    }

    // 11a-CIP56: Create CIP-56 TransferPreapprovals for utility tokens.
    let preapprovals = client.get_preapprovals().await?;
    let (targets, target_warnings) =
        preapproval_targets(&preapprovals, &faucet_instruments, &cc_dso_party, &cfg.party_id);
    for w in &target_warnings {
        println!("Warning: {}", w);
    }
    // Count registries, not entries: several instruments may share an admin.
    let advertised_utility = faucet_instruments
        .iter()
        .filter(|i| i.token_name != "Amulet" && !i.registry.is_empty())
        .map(|i| i.registry.as_str())
        .collect::<std::collections::HashSet<_>>()
        .len();

    if advertised_utility == 0 {
        println!(
            "Warning: the server advertises no utility preapproval targets; none can be created."
        );
    } else if targets.is_empty() {
        println!(
            "CIP-56 preapprovals up to date ({} registry/registries advertised).",
            advertised_utility
        );
    } else {
        println!(
            "Creating {} CIP-56 preapproval(s) of {} advertised registry/registries...",
            targets.len(),
            advertised_utility
        );
        for t in &targets {
            println!(
                "Creating CIP-56 preapproval for admin={} (instruments: {})...",
                t.admin,
                t.labels.join(", ")
            );
            let expectation = OperationExpectation::RequestPreapproval {
                party: cfg.party_id.clone(),
                operator: named_party(&t.operator),
                instrument_admin: named_party(&t.admin),
            };
            match submit_onboarding_tx_with_informee_retry(
                &mut client,
                PrepareTransactionRequest {
                    operation: TransactionOperation::RequestPreapproval as i32,
                    params: Some(Params::RequestPreapproval(RequestPreapprovalParams {
                        instrument_admin: t.admin.clone(),
                        instrument_allowances: vec![],
                        operator: t.operator.clone(),
                    })),
                    request_signature: None,
                    controller_command: None,
                },
                &expectation,
            )
            .await
            {
                Ok(_) => println!("CIP-56 preapproval created for admin={}.", t.admin),
                Err(e) => {
                    println!(
                        "Warning: failed to create CIP-56 preapproval for admin={}: {:#}",
                        t.admin, e
                    );
                    preapproval_failures.push(t.admin.clone());
                }
            }
        }
    }

    // 11b: Request user-service (check completed UserService AND pending UserServiceRequest)
    let user_contracts = client
        .get_active_contracts(&[
            TMPL_USER_SERVICE.to_string(),
            TMPL_USER_SERVICE_REQUEST.to_string(),
        ])
        .await?;
    if user_contracts.is_empty() {
        println!("Requesting user service...");
        let expectation = OperationExpectation::RequestUserService {
            party: cfg.party_id.clone(),
        };
        submit_onboarding_tx_with_informee_retry(
            &mut client,
            PrepareTransactionRequest {
                operation: TransactionOperation::RequestUserService as i32,
                params: Some(Params::RequestUserService(RequestUserServiceParams {
                    reference_id: None,
                    party_name: None,
                })),
                request_signature: None,
                controller_command: None,
            },
            &expectation,
        )
        .await
        .context("Failed to request user service")?;
        println!("User service requested.");
    } else {
        println!(
            "User service already exists or pending ({} contracts found).",
            user_contracts.len()
        );
    }

    // Devnet: auto-faucet CC and USDC to bootstrap agent balance
    let canton_chain = (env.written)("CANTON_CHAIN").unwrap_or_default();
    if canton_chain == "devnet" {
        let balances = client.get_balances().await.unwrap_or_default();
        // Anything in faucet_instruments that's neither already funded nor Amulet runs first;
        // CC (Amulet) runs last because Splice preapproval may still be pending operator acceptance.
        let needs_faucet: Vec<&FaucetInstrument> = faucet_instruments
            .iter()
            .filter(|inst| {
                if inst.token_name == "Amulet" {
                    !balances.iter().any(|b| b.is_canton_coin)
                } else {
                    !balances.iter().any(|b| b.instrument_id == inst.token_name)
                }
            })
            .collect();
        let has_cc = !needs_faucet.iter().any(|inst| inst.token_name == "Amulet");

        if !needs_faucet.is_empty() {
            println!("\nDevnet detected — requesting faucet top-up...");

            // Utility tokens first (CIP-56 preapproval is already active, no waiting needed)
            for inst in needs_faucet.iter().filter(|i| i.token_name != "Amulet") {
                print!("  {}... ", inst.token_name);
                match client
                    .request_faucet(FaucetRequest {
                        token_name: inst.token_name.clone(),
                        token_admin: inst.registry.clone(),
                        ticket: String::new(),
                        amount: String::new(),
                        dry_run: false,
                        request_signature: None,
                    })
                    .await
                {
                    Ok(r) if r.success => println!("OK ({})", r.amount_approved),
                    Ok(r) => println!("failed: {}", r.error_message.unwrap_or_default()),
                    Err(e) => println!("error: {}", e),
                }
            }

            // CC last with retry (Splice preapproval may still be pending operator acceptance)
            if let Some(cc_inst) = needs_faucet.iter().find(|i| i.token_name == "Amulet") {
                let mut cc_ok = false;
                let delays = [0u64, 10, 15, 20, 25, 30, 30, 30, 30];
                for (attempt, &delay) in delays.iter().enumerate() {
                    if attempt > 0 {
                        println!(
                            "  CC: retrying in {}s (waiting for preapproval acceptance)...",
                            delay
                        );
                        tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                    }
                    print!("  CC (Amulet)... ");
                    match client
                        .request_faucet(FaucetRequest {
                            token_name: cc_inst.token_name.clone(),
                            token_admin: cc_inst.registry.clone(),
                            ticket: String::new(),
                            amount: String::new(),
                            dry_run: false,
                            request_signature: None,
                        })
                        .await
                    {
                        Ok(r) if r.success => {
                            println!("OK ({})", r.amount_approved);
                            cc_ok = true;
                            break;
                        }
                        Ok(r) => println!("failed: {}", r.error_message.unwrap_or_default()),
                        Err(e) => println!("error: {}", e),
                    }
                }
                if !cc_ok {
                    println!(
                        "  CC faucet failed after retries. Run './cloud-agent faucet get --token CC' manually."
                    );
                }
            }

            // Wait for balances
            println!("\nWaiting for balances...");
            for _ in 0..6 {
                tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                let balances = client.get_balances().await.unwrap_or_default();
                if !balances.is_empty() {
                    println!("\n=== Initial Balances ===");
                    for b in &balances {
                        let name = if b.is_canton_coin {
                            "CC".to_string()
                        } else {
                            b.instrument_id.clone()
                        };
                        println!("  {}: {}", name, b.total_amount);
                    }
                    break;
                }
            }
        } else if has_cc {
            println!("\nBalances already funded, skipping faucet.");
        }
    }

    // First topup of the off-chain prepaid traffic balance. Without this,
    // a fresh agent boots with zero prepaid balance and the very first
    // transaction hits a `Deny` at the canton-agent's preflight. The
    // per-tx auto-topup hook only fires AFTER a successful submit, so it
    // can't seed the initial balance — onboarding has to.
    let min_env = (env.setting)("MIN_PREPAID_TRAFFIC_BALANCE_CC");
    let topup_env = (env.setting)("PREPAID_TRAFFIC_TOPUP_CC");
    match (min_env, topup_env) {
        (Some(min_str), Some(topup_str)) => {
            let min_cc: rust_decimal::Decimal = min_str.parse().with_context(|| {
                format!(
                    "MIN_PREPAID_TRAFFIC_BALANCE_CC must be a decimal, got '{}'",
                    min_str
                )
            })?;
            let topup_cc: rust_decimal::Decimal = topup_str.parse().with_context(|| {
                format!(
                    "PREPAID_TRAFFIC_TOPUP_CC must be a decimal, got '{}'",
                    topup_str
                )
            })?;
            if topup_cc <= rust_decimal::Decimal::ZERO {
                return Err(anyhow!(
                    "PREPAID_TRAFFIC_TOPUP_CC must be > 0, got {}",
                    topup_cc
                ));
            }

            // Build a dedicated client for the topup. The onboarding
            // `client` above is consumed by the surrounding flow; using a
            // fresh client mirrors the runtime wiring and avoids touching
            // its post-success hook (none here, but safer either way).
            let topup_client = DAppProviderClient::new(
                rpc,
                &cfg.party_id,
                &cfg.role,
                &cfg.private_key,
                cfg.token_ttl_secs,
                Some(cfg.node_name.as_str()),
                &cfg.ledger_service_public_key,
                Some(cfg.connection_timeout_secs),
                Some(cfg.request_timeout_secs),
            )
            .await
            .context("Failed to create topup client for onboarding first-topup")?;

            let runner = topup::TopupRunner::new(
                topup_client,
                cfg.party_id.clone(),
                Some(min_cc),
                Some(topup_cc),
            )
            .ok_or_else(|| {
                anyhow!("auto-topup: MIN_PREPAID_TRAFFIC_BALANCE_CC / PREPAID_TRAFFIC_TOPUP_CC rejected")
            })?
            .with_pins(
                (env.written)("PARTY_PREPAID_TRAFFIC").as_deref().and_then(named_party),
                (env.written)("DSO").as_deref().and_then(named_party),
            );

            if canton_chain == "devnet" {
                // Devnet: faucet above funded the agent's CC amulet wallet, so an
                // on-chain PrepayTraffic to seed the prepaid pool succeeds here.
                println!(
                    "\nSeeding prepaid traffic balance with first topup of {} CC...",
                    topup_cc
                );
                match runner.force_topup().await {
                    Ok(()) => match runner.get_balance().await {
                        Ok(pt) => {
                            println!("\n=== Initial Prepaid Traffic Balance ===");
                            println!("  Balance:      {} CC", pt.balance_cc);
                            println!("  Credit limit: {} CC", pt.credit_limit_cc);
                            println!("  Available:    {} CC", pt.available_cc);
                        }
                        Err(e) => {
                            println!("(unable to fetch post-topup prepaid balance: {})", e);
                        }
                    },
                    Err(e) => {
                        println!("First topup failed: {}", e);
                    }
                }
            } else {
                // Non-devnet (mainnet, etc.): no faucet ran, agent has 0 CC amulets,
                // so an on-chain PrepayTraffic would fail. The server's
                // ONBOARD_PREPAID_TRAFFIC_CC seed has already written a row to
                // prepaid_traffic_balance, so the agent boots with a working seed.
                // The runtime per-tx topup hook will refill once the operator
                // funds the agent's amulet wallet.
                println!(
                    "\nSkipping first topup (chain={}): no auto-faucet, agent has no CC amulets yet.",
                    canton_chain
                );
                println!(
                    "  To enable self-topup: send CC amulets to {} — the runtime hook will refill \
                     whenever balance drops below {} CC.",
                    cfg.party_id, min_cc
                );
                match runner.get_balance().await {
                    Ok(pt) => {
                        println!("\n=== Initial Prepaid Traffic Balance (server-seeded) ===");
                        println!("  Balance:      {} CC", pt.balance_cc);
                        println!("  Credit limit: {} CC", pt.credit_limit_cc);
                        println!("  Available:    {} CC", pt.available_cc);
                    }
                    Err(e) => println!("(unable to fetch prepaid balance: {})", e),
                }
            }
        }
        (None, None) => {
            println!(
                "\nAuto-topup disabled (MIN_PREPAID_TRAFFIC_BALANCE_CC / PREPAID_TRAFFIC_TOPUP_CC not set).\n\
                 Agent will run without auto-topup; fund the prepaid pool manually via `transfer prepay-traffic`."
            );
        }
        _ => {
            return Err(anyhow!(
                "MIN_PREPAID_TRAFFIC_BALANCE_CC and PREPAID_TRAFFIC_TOPUP_CC must both be set (or both unset) — both required for auto-topup"
            ));
        }
    }

    // Reported last so a single unreachable registry cannot cost the agent its
    // user service, faucet and traffic seed.
    if let Some(text) = preapproval_failure_text(cc_preapproval_failure, &preapproval_failures) {
        anyhow::bail!("{text}");
    }
    Ok(())
}

/// State carried from submitting the USDCx bridge agreement request (before passkey linking)
/// to the informational confirmation wait at the very end of `cloud-agent onboard`.
#[cfg(feature = "usdcx")]
pub(crate) struct PendingUsdcxWait {
    net: &'static tx_verifier::usdcx::UsdcxNetwork,
    pre_approval: bool,
    rejected_before: Vec<String>,
}

#[cfg(not(feature = "usdcx"))]
pub(crate) struct PendingUsdcxWait;

/// Submits the party's USDCx bridge agreement request on a network with Digital Asset's bridge
/// (unless `--no-usdcx`), **without** waiting for Digital Asset's confirmation yet so passkey
/// linking and the rest of onboarding are never blocked by a slow DA response.
pub(crate) async fn start_usdcx_onboarding(
    env_file: &std::path::Path,
    rpc: &str,
    party_override: Option<&str>,
    key_override: Option<&agent_logic::secret::Zeroizing<String>>,
    usdcx: UsdcxOnboarding,
) -> Option<PendingUsdcxWait> {
    let process = |name: &str| std::env::var_os(name);
    let (cfg, file_vars) = match onboard_env(env_file, &process, party_override, key_override) {
        Ok(loaded) => loaded,
        Err(e) => {
            println!(
                "\nWarning: skipping USDCx bridge agreement setup ({e:#}) — retry later with `cloud-agent usdcx status`."
            );
            return None;
        }
    };
    let synchronizer = file_vars.get_with("SYNCHRONIZER_ID", &process);
    // An empty variable in the environment does not hide the endpoint the env file sets.
    let ethereum_rpc = file_vars
        .get_with("ETHEREUM_RPC_URL", &process)
        .filter(|v| !v.trim().is_empty())
        .or_else(|| read_env_value(env_file, "ETHEREUM_RPC_URL"));
    onboarding_ethereum_rpc(env_file, synchronizer.as_deref(), ethereum_rpc.as_deref());
    match usdcx_onboarding_network(usdcx, synchronizer.as_deref()) {
        Ok(net) => submit_usdcx_agreement_request(env_file, rpc, &cfg, net, usdcx.pre_approval).await,
        Err(skipped) => {
            println!("\nUSDCx bridge agreement: {skipped}.");
            None
        }
    }
}

/// Informational end-of-onboarding wait for Digital Asset's confirmation of a previously submitted
/// USDCx bridge agreement request. Never fails or blocks completion of `cloud-agent onboard`.
#[cfg(feature = "usdcx")]
pub(crate) async fn wait_usdcx_onboarding_confirmation(
    env_file: &std::path::Path,
    rpc: &str,
    party_override: Option<&str>,
    key_override: Option<&agent_logic::secret::Zeroizing<String>>,
    pending: Option<PendingUsdcxWait>,
) {
    let Some(wait) = pending else {
        return;
    };
    let wait_mins = usdcx::ONBOARD_WAIT_SECS / 60;
    println!(
        "\n=== Waiting for USDCx Bridge Confirmation (informational) ===\n\
         Your agent onboarding is complete. Waiting up to {wait_mins}m for Digital Asset to confirm \
         the USDCx bridge agreement...\n\
         (Informational only — press Ctrl-C anytime and check status later with `cloud-agent usdcx status`.)"
    );
    let process = |name: &str| std::env::var_os(name);
    let waited = async {
        let (cfg, _) = onboard_env(env_file, &process, party_override, key_override)?;
        let client = DAppProviderClient::new(
            rpc,
            &cfg.party_id,
            &cfg.role,
            &cfg.private_key,
            cfg.token_ttl_secs,
            Some(cfg.node_name.as_str()),
            &cfg.ledger_service_public_key,
            Some(cfg.connection_timeout_secs),
            Some(usdcx::REQUEST_TIMEOUT_SECS),
        )
        .await
        .context("Failed to create the client for USDCx confirmation wait")?;
        let folder = agent_logic::agent_dir::of_env_file(Some(env_file))?;
        usdcx::wait_onboard_party_confirmation(
            client,
            &cfg.party_id,
            wait.net,
            &folder,
            wait.pre_approval,
            &wait.rejected_before,
        )
        .await
    }
    .await;
    match waited {
        Ok(()) => {}
        Err(e) if usdcx::is_pending(&e) => {
            println!(
                "\nNote: Digital Asset has not confirmed the USDCx bridge agreement yet (your request remains active on the ledger).\n\
                 Your agent is fully onboarded and ready to use; check confirmation later with:\n  \
                 cloud-agent usdcx status\n\
                 (or wait again with `cloud-agent {}`)",
                usdcx::onboard_command(wait.pre_approval)
            );
        }
        Err(e) => {
            println!(
                "\nWarning: USDCx bridge confirmation check ended early ({e:#}).\n\
                 Your agent is fully onboarded; check bridge status anytime with `cloud-agent usdcx status` \
                 or retry with `cloud-agent {}`.",
                usdcx::onboard_command(wait.pre_approval)
            );
        }
    }
}

#[cfg(not(feature = "usdcx"))]
pub(crate) async fn wait_usdcx_onboarding_confirmation(
    _env_file: &std::path::Path,
    _rpc: &str,
    _party_override: Option<&str>,
    _key_override: Option<&agent_logic::secret::Zeroizing<String>>,
    _pending: Option<PendingUsdcxWait>,
) {
}

/// Prints the final closing banner after ledger onboarding, USDCx bridge request setup, and optional linking.
pub(crate) fn print_onboarding_complete() {
    println!("\n=== Onboarding complete! ===");
}

/// The network of Digital Asset's bridge that onboarding requests the USDCx agreement
/// on, or why it requests none.
fn usdcx_onboarding_network(
    usdcx: UsdcxOnboarding,
    synchronizer_id: Option<&str>,
) -> std::result::Result<&'static tx_verifier::usdcx::UsdcxNetwork, &'static str> {
    if !usdcx.request {
        return Err("left out (--no-usdcx)");
    }
    let id = synchronizer_id
        .map(str::trim)
        .filter(|id| !id.is_empty())
        .ok_or("skipped: no SYNCHRONIZER_ID is recorded")?;
    tx_verifier::usdcx::UsdcxNetwork::by_synchronizer(id)
        .map_err(|_| "skipped: Digital Asset's bridge runs on MainNet and TestNet only")
}

/// Reports the Ethereum endpoint of the bridge commands on a network with the bridge (a node by
/// its host only); the env file is not changed.
#[cfg(feature = "usdcx")]
fn onboarding_ethereum_rpc(env_file: &std::path::Path, synchronizer_id: Option<&str>, current: Option<&str>) {
    let Some(eth) = onboarding_eth_network(synchronizer_id) else {
        return;
    };
    let in_effect = usdcx::rpc::in_effect(current);
    println!("\n{}", usdcx::rpc::onboarding_line(eth, in_effect, env_file));
}

/// The Ethereum network of the bridge for the recorded synchronizer; none off MainNet and TestNet.
#[cfg(feature = "usdcx")]
fn onboarding_eth_network(synchronizer_id: Option<&str>) -> Option<&'static usdcx::chain::EthNetwork> {
    let id = synchronizer_id.map(str::trim).filter(|id| !id.is_empty())?;
    let net = tx_verifier::usdcx::UsdcxNetwork::by_synchronizer(id).ok()?;
    usdcx::chain::EthNetwork::by_name(net.name).ok()
}

/// A build without the `usdcx` commands needs no Ethereum RPC.
#[cfg(not(feature = "usdcx"))]
fn onboarding_ethereum_rpc(_env_file: &std::path::Path, _synchronizer_id: Option<&str>, _current: Option<&str>) {}

/// Submits the party's USDCx bridge agreement request on `net` without blocking on Digital
/// Asset's confirmation; returns `Some(PendingUsdcxWait)` when a request is waiting for DA.
#[cfg(feature = "usdcx")]
async fn submit_usdcx_agreement_request(
    env_file: &std::path::Path,
    rpc: &str,
    cfg: &OnboardConfig,
    net: &'static tx_verifier::usdcx::UsdcxNetwork,
    pre_approval: bool,
) -> Option<PendingUsdcxWait> {
    println!();
    let submitted = async {
        let client = DAppProviderClient::new(
            rpc,
            &cfg.party_id,
            &cfg.role,
            &cfg.private_key,
            cfg.token_ttl_secs,
            Some(cfg.node_name.as_str()),
            &cfg.ledger_service_public_key,
            Some(cfg.connection_timeout_secs),
            Some(usdcx::REQUEST_TIMEOUT_SECS),
        )
        .await
        .context("Failed to create the client for the USDCx bridge agreement")?;
        let folder = agent_logic::agent_dir::of_env_file(Some(env_file))?;
        usdcx::submit_onboard_party(client, &cfg.party_id, net, &folder, pre_approval).await
    }
    .await;
    match submitted {
        Ok(Some(rejected_before)) => Some(PendingUsdcxWait {
            net,
            pre_approval,
            rejected_before,
        }),
        Ok(None) => None,
        Err(e) if usdcx::is_pending(&e) => {
            println!(
                "  Note: {e:#}\n  Continuing onboarding now; will check Digital Asset's confirmation at the end."
            );
            Some(PendingUsdcxWait {
                net,
                pre_approval,
                rejected_before: Vec::new(),
            })
        }
        Err(e) => {
            println!(
                "  Warning: could not submit USDCx bridge agreement request ({e:#}) — continuing onboarding; \
                 you can request it later with `cloud-agent {}`.",
                usdcx::onboard_command(pre_approval)
            );
            None
        }
    }
}

/// A build without the `usdcx` commands requests no bridge agreement.
#[cfg(not(feature = "usdcx"))]
async fn submit_usdcx_agreement_request(
    _env_file: &std::path::Path,
    _rpc: &str,
    _cfg: &OnboardConfig,
    _net: &'static tx_verifier::usdcx::UsdcxNetwork,
    _pre_approval: bool,
) -> Option<PendingUsdcxWait> {
    println!("\nUSDCx bridge agreement: skipped: this build has no `usdcx` commands.");
    None
}

/// The error an onboarding ends with when a preapproval failed: the CC (Splice) one and the
/// CIP-56 ones, each with its own retry; `None` when none failed.
fn preapproval_failure_text(cc: Option<&str>, cip56_admins: &[String]) -> Option<String> {
    let mut failed = Vec::new();
    if let Some(reason) = cc {
        failed.push(format!("the CC (Splice) preapproval failed ({reason}) — re-run `onboard` to retry it"));
    }
    if !cip56_admins.is_empty() {
        failed.push(format!(
            "{} CIP-56 preapproval(s) failed — retry with `preapproval request --instrument-admin <PARTY>` for: {}",
            cip56_admins.len(),
            cip56_admins.join(", ")
        ));
    }
    (!failed.is_empty()).then(|| format!("onboarding finished, but {}", failed.join("; and ")))
}

// ============================================================================
// User service commands
// ============================================================================

pub async fn run_user_service(
    config: BaseConfig,
    command: UserServiceCommands,
    verbose: bool,
    dry_run: bool,
    force: bool,
    confirm: bool,
) -> Result<()> {
    let mut client = DAppProviderClient::new(
        &config.orderbook_grpc_url,
        &config.party_id,
        &config.role,
        &config.private_key,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
        Some(config.connection_timeout_secs),
        Some(config.request_timeout_secs),
    )
    .await?;

    match command {
        UserServiceCommands::Request {
            reference_id,
            party_name,
        } => {
            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    "Request UserService",
                    &format!("party: {}", config.party_id),
                )
                .await?;
            }
            let expectation = OperationExpectation::RequestUserService {
                party: config.party_id.clone(),
            };
            let result = client
                .submit_transaction(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::RequestUserService as i32,
                        params: Some(Params::RequestUserService(RequestUserServiceParams {
                            reference_id,
                            party_name,
                        })),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await?;
            println!(
                "{}",
                submitted_line(dry_run, &result.update_id, |id| format!(
                    "UserService requested: {id}"
                ))
            );
            if let Some(cid) = result.contract_id.filter(|_| !dry_run) {
                println!("UserServiceRequest contract: {}", cid);
            }
        }
    }

    Ok(())
}

/// Generates or validates the secp256k1 quote key. Needs no agent identity.
pub fn run_atomic_keygen(quote_override: Option<&str>) -> Result<()> {
    // Never writes a file: validates the configured key or prints material for .env.
    match resolve_quote_key(quote_override) {
        Ok((kf, source)) => {
            let verb = if source.starts_with("--") { "is valid" } else { "is set and valid" };
            println!("{source} {verb}.");
            println!("SPKI public key: {}", kf.pub_spki_hex);
        }
        Err(e) if quote_override.is_some() => return Err(e),
        Err(_) => {
            let kf = atomic_quote::gen_keypair()?;
            println!("Generated a new secp256k1 quote keypair (NOT persisted).");
            println!("Add this line to the agent's .env:");
            println!();
            println!("ATOMIC_QUOTE_PRIVATE_KEY={}", kf.priv_scalar_hex);
            println!();
            println!("SPKI public key: {}", kf.pub_spki_hex);
            println!(
                "⚠ Keep the .env safe: this key signs all quotes for venues created with it."
            );
        }
    }
    Ok(())
}

/// Shared by the identity-bound and anonymous `info network` paths.
fn print_network_info(rates: &orderbook_proto::ledger::GetDsoRatesResponse) {

    println!("\n=== Network Info ===\n");
    println!("DSO Party:             {}", rates.dso_party_id);
    println!("Current Round:         {}", rates.current_round);
    println!("CC/USD Rate:           {}", rates.cc_usd_rate);
    if !rates.featured_app_issuance.is_empty() {
        println!("Featured App Issuance: {}", rates.featured_app_issuance);
    }

    println!("\n=== Open Mining Rounds ===\n");
    if rates.open_mining_rounds.is_empty() {
        println!("No open mining rounds found.");
    } else {
        for round in &rates.open_mining_rounds {
            println!("Round {}:", round.round_number);
            println!("  Amulet Price:    {}", round.amulet_price);
            println!("  Opens At:        {}", round.opens_at);
            println!("  Target Closes:   {}", round.target_closes_at);
            println!("  Issuing For:     {}", round.issuing_for);
            println!("  Tick Duration:   {}", round.tick_duration);
            if !round.transfer_config_usd.is_empty() {
                println!("  Transfer Config: {}", round.transfer_config_usd);
            }
            if !round.issuance_config.is_empty() {
                println!("  Issuance Config: {}", round.issuance_config);
            }
            println!();
        }
    }

    println!("=== Issuing Mining Rounds ===\n");
    if rates.issuing_mining_rounds.is_empty() {
        println!("No issuing mining rounds found.");
    } else {
        for round in &rates.issuing_mining_rounds {
            println!("Round {}:", round.round_number);
            println!(
                "  Featured App:     {}",
                round.issuance_per_featured_app_reward_coupon
            );
            println!(
                "  Unfeatured App:   {}",
                round.issuance_per_unfeatured_app_reward_coupon
            );
            println!(
                "  Validator:        {}",
                round.issuance_per_validator_reward_coupon
            );
            println!(
                "  SV:               {}",
                round.issuance_per_sv_reward_coupon
            );
            if let Some(faucet) = &round.opt_issuance_per_validator_faucet_coupon {
                println!("  Validator Faucet: {}", faucet);
            }
            println!("  Opens At:         {}", round.opens_at);
            println!("  Target Closes:    {}", round.target_closes_at);
            println!();
        }
    }
}

/// `info network` without an agent identity: the RPC relays this query
/// unauthenticated, so no token is sent.
pub async fn run_info_network_anonymous(
    grpc_url: &str,
    connection_timeout_secs: u64,
    request_timeout_secs: u64,
) -> Result<()> {
    let mut client = ledger_client::DAppProviderClient::new_anonymous(
        grpc_url,
        Some(connection_timeout_secs),
        Some(request_timeout_secs),
    )
    .await?;
    print_network_info(&client.get_dso_rates().await?);
    Ok(())
}

/// The hex of a Base58 `PARTY_AGENT_PUBLIC_KEY`: raw Ed25519 or P-384 SPKI bytes.
#[cfg(test)]
fn public_key_hex_from_base58(b58: &str) -> Result<String> {
    message_signing::PartyPublicKey::from_base58(b58.trim())
        .map(|pk| hex::encode(pk.as_bytes()))
        .context("PARTY_AGENT_PUBLIC_KEY")
}

#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn format_composite_party_info(
    party_id: &str,
    root_status: &str,
    root_p384_fp: Option<&str>,
    root_mldsa_fp: Option<&str>,
    op_p384_fp: Option<&str>,
    op_mldsa_fp: Option<&str>,
    node_name: Option<&str>,
) -> String {
    use std::fmt::Write as _;

    let mut out = String::new();
    let _ = writeln!(out, "Party ID: {party_id}");
    let _ = writeln!(out, "Key spec: composite-p384-mldsa65 (2-of-2)");
    let _ = writeln!(out, "Root keys: {root_status}");
    let _ = writeln!(
        out,
        "Root P-384 FP: {}",
        root_p384_fp.unwrap_or("(not configured)")
    );
    let _ = writeln!(
        out,
        "Root ML-DSA-65 FP: {}",
        root_mldsa_fp.unwrap_or("(not configured)")
    );
    let _ = writeln!(
        out,
        "Op P-384 FP: {}",
        op_p384_fp.unwrap_or("(not configured)")
    );
    let _ = writeln!(
        out,
        "Op ML-DSA-65 FP: {}",
        op_mldsa_fp.unwrap_or("(not configured)")
    );
    if let Some(node) = node_name {
        let _ = writeln!(out, "Node name: {node}");
    }
    out
}

const INFO_PARTY_COMPOSITE_VARS: [&str; 8] = [
    "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
    "PARTY_AGENT_ROOT_P384_PUBLIC_KEY",
    "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
    "PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY",
    "PARTY_AGENT_OP_P384_PRIVATE_KEY",
    "PARTY_AGENT_OP_P384_PUBLIC_KEY",
    "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
    "PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY",
];
const INFO_PARTY_SINGLE_KEY_VARS: [&str; 2] =
    ["PARTY_AGENT_PRIVATE_KEY", "PARTY_AGENT_PUBLIC_KEY"];

/// Pure offline formatter for `cloud-agent info party`, supporting single-key (`ed25519`, `p384`,
/// `ml-dsa-65`) and composite 2-of-2 (`P-384 + ML-DSA-65`, online/detached/public-only) layouts.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn format_party_info_from_lookup(
    party_override: Option<&str>,
    key_override: Option<&str>,
    get: &dyn Fn(&str) -> Option<String>,
) -> Result<String> {
    use std::fmt::Write as _;

    if let Some(p) = party_override
        && p.trim().is_empty()
    {
        anyhow::bail!("Party ID is empty");
    }
    if let Some(k) = key_override
        && k.trim().is_empty()
    {
        anyhow::bail!("Private key is empty");
    }

    let nonblank = |name: &str| get(name).filter(|v| !v.trim().is_empty());
    let party = party_override
        .map(str::to_string)
        .or_else(|| nonblank("PARTY_AGENT"))
        .ok_or_else(|| anyhow::anyhow!("PARTY_AGENT env var (or --party) is required"))?;
    let node_name = nonblank("NODE_NAME");

    let explicit_mode = match get("PARTY_AGENT_KEY_SPEC") {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                anyhow::bail!("PARTY_AGENT_KEY_SPEC is set to an empty value");
            }
            Some(message_signing::AgentKeyMode::parse(trimmed)?)
        }
        None => None,
    };

    const PRIVATE_KEY_VARS: [&str; 5] = [
        "PARTY_AGENT_PRIVATE_KEY",
        "PARTY_AGENT_OP_P384_PRIVATE_KEY",
        "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
        "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
        "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
    ];
    for var in PRIVATE_KEY_VARS {
        if var == "PARTY_AGENT_PRIVATE_KEY" && key_override.is_some() {
            continue;
        }
        if let Some(v) = get(var)
            && v.trim().is_empty()
        {
            anyhow::bail!("{var} is set to an empty value");
        }
    }

    let set_composite_var = INFO_PARTY_COMPOSITE_VARS
        .iter()
        .copied()
        .find(|v| nonblank(v).is_some());
    let set_single_var = INFO_PARTY_SINGLE_KEY_VARS
        .iter()
        .copied()
        .find(|v| nonblank(v).is_some());

    let (is_composite, expected_single_spec) = match explicit_mode {
        Some(message_signing::AgentKeyMode::CompositeP384MlDsa65) => {
            if key_override.is_some() {
                anyhow::bail!(
                    "--private-key cannot be used with composite key configuration (PARTY_AGENT_KEY_SPEC is composite)"
                );
            }
            if let Some(var) = set_single_var {
                anyhow::bail!(
                    "mixed key configuration: {var} cannot be set when PARTY_AGENT_KEY_SPEC is composite"
                );
            }
            (true, None)
        }
        Some(message_signing::AgentKeyMode::Single(spec)) => {
            if let Some(var) = set_composite_var {
                anyhow::bail!(
                    "mixed key configuration: {var} cannot be set when PARTY_AGENT_KEY_SPEC is {}",
                    spec.as_str()
                );
            }
            (false, Some(spec))
        }
        None => match (set_composite_var, set_single_var, key_override) {
            (Some(comp_var), Some(single_var), _) => {
                anyhow::bail!(
                    "mixed key configuration: {comp_var} cannot be combined with {single_var}"
                );
            }
            (Some(comp_var), None, Some(_)) => {
                anyhow::bail!(
                    "--private-key cannot be used with composite key configuration ({comp_var} is set)"
                );
            }
            (Some(_), None, None) => (true, None),
            (None, _, _) => (false, None),
        },
    };

    if is_composite {
        let resolve_slot = |priv_var: &str,
                            pub_var: &str,
                            expected_spec: PartyKeySpec|
         -> Result<(bool, Option<String>)> {
            let configured_pub = nonblank(pub_var)
                .map(|raw| -> Result<message_signing::PartyPublicKey> {
                    let pk = agent_logic::config::parse_party_public_key_env(raw.trim())
                        .with_context(|| pub_var.to_string())?;
                    if pk.key_spec() != expected_spec {
                        anyhow::bail!(
                            "{pub_var} must be a {} public key, got {}",
                            expected_spec.as_str(),
                            pk.key_spec().as_str()
                        );
                    }
                    Ok(pk)
                })
                .transpose()?;

            let derived_pub = nonblank(priv_var)
                .map(|raw| -> Result<message_signing::PartyPublicKey> {
                    let raw = agent_logic::secret::Zeroizing::new(raw);
                    let sealed = agent_logic::config::decode_party_private_key(&raw)
                        .with_context(|| priv_var.to_string())?;
                    let pk = agent_logic::config::derive_party_public_key(&sealed)
                        .with_context(|| priv_var.to_string())?;
                    if pk.key_spec() != expected_spec {
                        anyhow::bail!(
                            "{priv_var} must be a {} private key, got {}",
                            expected_spec.as_str(),
                            pk.key_spec().as_str()
                        );
                    }
                    Ok(pk)
                })
                .transpose()?;

            if let (Some(derived), Some(configured)) = (&derived_pub, &configured_pub) {
                anyhow::ensure!(
                    derived == configured,
                    "{priv_var} does not match {pub_var}"
                );
            }

            let has_priv = derived_pub.is_some();
            let fp = derived_pub.or(configured_pub).map(|pk| pk.canton_fingerprint());
            Ok((has_priv, fp))
        };

        let (has_root_p384_priv, root_p384_fp) = resolve_slot(
            "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
            "PARTY_AGENT_ROOT_P384_PUBLIC_KEY",
            PartyKeySpec::EcP384,
        )?;
        let (has_root_mldsa_priv, root_mldsa_fp) = resolve_slot(
            "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
            "PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY",
            PartyKeySpec::MlDsa65,
        )?;
        let (has_op_p384_priv, op_p384_fp) = resolve_slot(
            "PARTY_AGENT_OP_P384_PRIVATE_KEY",
            "PARTY_AGENT_OP_P384_PUBLIC_KEY",
            PartyKeySpec::EcP384,
        )?;
        let (has_op_mldsa_priv, op_mldsa_fp) = resolve_slot(
            "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
            "PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY",
            PartyKeySpec::MlDsa65,
        )?;

        if has_op_p384_priv != has_op_mldsa_priv {
            let missing = if has_op_p384_priv {
                "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY"
            } else {
                "PARTY_AGENT_OP_P384_PRIVATE_KEY"
            };
            anyhow::bail!(
                "incomplete composite operational private keys: {missing} is missing \
                 (both operational private keys must be set or both omitted)"
            );
        }
        if has_root_p384_priv != has_root_mldsa_priv {
            let missing = if has_root_p384_priv {
                "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY"
            } else {
                "PARTY_AGENT_ROOT_P384_PRIVATE_KEY"
            };
            anyhow::bail!(
                "incomplete composite root private keys: {missing} is missing \
                 (both root private keys must be set or both omitted)"
            );
        }

        let has_root_priv = has_root_p384_priv && has_root_mldsa_priv;
        let has_op_priv = has_op_p384_priv && has_op_mldsa_priv;
        if has_op_priv && !has_root_priv {
            if root_p384_fp.is_none() {
                anyhow::bail!(
                    "PARTY_AGENT_ROOT_P384_PUBLIC_KEY (or PARTY_AGENT_ROOT_P384_PRIVATE_KEY) is required for composite keys"
                );
            }
            if root_mldsa_fp.is_none() {
                anyhow::bail!(
                    "PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY (or PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY) is required for composite keys"
                );
            }
        }

        let root_status = match (has_root_priv, has_op_priv) {
            (true, true) | (true, false) => "online",
            (false, true) => "detached (cold root)",
            (false, false) => "public-only",
        };

        return Ok(format_composite_party_info(
            &party,
            root_status,
            root_p384_fp.as_deref(),
            root_mldsa_fp.as_deref(),
            op_p384_fp.as_deref(),
            op_mldsa_fp.as_deref(),
            node_name.as_deref(),
        ));
    }

    // Single-key mode (`ed25519`, `p384`, `ml-dsa-65`).
    let pub_key = if let Some(k) = key_override {
        let sealed = agent_logic::config::decode_party_private_key(k)?;
        Some(agent_logic::config::derive_party_public_key(&sealed)?)
    } else {
        let derived_pub = nonblank("PARTY_AGENT_PRIVATE_KEY")
            .map(|raw| -> Result<message_signing::PartyPublicKey> {
                let raw = agent_logic::secret::Zeroizing::new(raw);
                let sealed = agent_logic::config::decode_party_private_key(&raw)
                    .context("PARTY_AGENT_PRIVATE_KEY")?;
                agent_logic::config::derive_party_public_key(&sealed)
                    .context("PARTY_AGENT_PRIVATE_KEY")
            })
            .transpose()?;
        let raw_configured_pub = nonblank("PARTY_AGENT_PUBLIC_KEY");
        let mut configured_pub = raw_configured_pub
            .as_deref()
            .map(|raw| {
                agent_logic::config::parse_party_public_key_env(raw.trim())
                    .context("PARTY_AGENT_PUBLIC_KEY")
            })
            .transpose()?;
        if derived_pub.is_none()
            && let (Some(raw), Some(configured)) =
                (raw_configured_pub.as_deref(), configured_pub.as_mut())
            && matches!(configured, message_signing::PartyPublicKey::Ed25519(_))
        {
            let trimmed = raw.trim();
            if trimmed.len() == 43
                && let Some((_, ns)) = party.split_once("::")
                && ns.len() == 68
                && ns.starts_with("1220")
                && ns.bytes().all(|b| b.is_ascii_hexdigit())
                && configured.canton_fingerprint() != ns
                && let Ok(b64_pk @ message_signing::PartyPublicKey::Ed25519(_)) =
                    message_signing::PartyPublicKey::from_base64url(trimmed)
                && b64_pk.canton_fingerprint() == ns
            {
                *configured = b64_pk;
            }
        }
        if let (Some(derived), Some(configured)) = (&derived_pub, &configured_pub) {
            anyhow::ensure!(
                derived == configured,
                "PARTY_AGENT_PRIVATE_KEY does not match PARTY_AGENT_PUBLIC_KEY"
            );
        }
        derived_pub.or(configured_pub)
    };

    if let (Some(pk), Some(expected_spec)) = (&pub_key, expected_single_spec)
        && pk.key_spec() != expected_spec
    {
        anyhow::bail!(
            "configured key is {}, which does not match PARTY_AGENT_KEY_SPEC={}",
            pk.key_spec().as_str(),
            expected_spec.as_str()
        );
    }

    let mut out = String::new();
    let _ = writeln!(out, "Party ID: {party}");
    match pub_key {
        Some(pk) => {
            let _ = writeln!(out, "Public key: {}", hex::encode(pk.as_bytes()));
        }
        None => {
            let _ = writeln!(out, "Public key: (no key configured)");
        }
    }
    if let Some(node) = node_name {
        let _ = writeln!(out, "Node name: {node}");
    }
    Ok(out)
}

fn format_party_info_from_env_file(
    path: &std::path::Path,
    party_override: Option<&str>,
    key: Option<&str>,
) -> Result<String> {
    let body = crate::env::read_env_file(path)?;
    let vars = crate::env::FileVars::from_body(&body)?;
    format_party_info_from_lookup(party_override, key, &|k| {
        vars.all(k).last().map(str::to_string)
    })
}

/// Pure helper for default-`.env` `info party`: classifies whether `dotenv_vars` declares a
/// composite or single-key layout and shields it from opposite-mode ambient parent-shell vars,
/// while still failing closed on malformed mixed `.env` files.
#[cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
fn format_party_info_with_dotenv_and_env(
    party_override: Option<&str>,
    key_override: Option<&str>,
    dotenv_vars: &crate::env::FileVars,
    env_lookup: &dyn Fn(&str) -> Option<String>,
) -> Result<String> {
    let dotenv_get = |k: &str| dotenv_vars.get(k).map(str::to_string);
    let dotenv_nonblank = |k: &str| dotenv_vars.get(k).filter(|v| !v.trim().is_empty());

    let dotenv_mode = match dotenv_vars.get("PARTY_AGENT_KEY_SPEC") {
        Some(raw) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return format_party_info_from_lookup(party_override, key_override, &|k| {
                    dotenv_get(k).or_else(|| env_lookup(k))
                });
            }
            match message_signing::AgentKeyMode::parse(trimmed) {
                Ok(mode) => Some(mode),
                Err(_) => {
                    return format_party_info_from_lookup(party_override, key_override, &|k| {
                        dotenv_get(k).or_else(|| env_lookup(k))
                    });
                }
            }
        }
        None => None,
    };

    let has_composite = matches!(
        dotenv_mode,
        Some(message_signing::AgentKeyMode::CompositeP384MlDsa65)
    ) || INFO_PARTY_COMPOSITE_VARS
        .iter()
        .any(|v| dotenv_vars.get(v).is_some());
    let has_single = matches!(dotenv_mode, Some(message_signing::AgentKeyMode::Single(_)))
        || INFO_PARTY_SINGLE_KEY_VARS
            .iter()
            .any(|v| dotenv_vars.get(v).is_some());

    match (has_composite, has_single) {
        (true, true) => {
            // Malformed mixed .env: fail closed without letting ambient env mask it.
            format_party_info_from_lookup(party_override, key_override, &|k| match k {
                "PARTY_AGENT" | "NODE_NAME" => dotenv_get(k).or_else(|| env_lookup(k)),
                _ => dotenv_get(k),
            })
        }
        (true, false) => {
            // Composite-only .env: prefer .env, fall back to env_lookup for unset composite or
            // identity vars, and ignore ambient single-key vars and non-composite specs.
            format_party_info_from_lookup(party_override, key_override, &|k| {
                if INFO_PARTY_SINGLE_KEY_VARS.contains(&k) {
                    return dotenv_get(k);
                }
                if k == "PARTY_AGENT_KEY_SPEC" {
                    return dotenv_get(k).or_else(|| {
                        env_lookup(k).filter(|v| {
                            matches!(
                                message_signing::AgentKeyMode::parse(v.trim()),
                                Ok(message_signing::AgentKeyMode::CompositeP384MlDsa65)
                            )
                        })
                    });
                }
                dotenv_get(k).or_else(|| env_lookup(k))
            })
        }
        (false, true) => {
            // Single-key-only .env: prefer .env, fall back to env_lookup for identity vars (and
            // for single-key material only when .env sets neither private nor public key), and
            // ignore ambient composite vars and composite specs.
            let dotenv_has_single_key = dotenv_vars.get("PARTY_AGENT_PRIVATE_KEY").is_some()
                || dotenv_nonblank("PARTY_AGENT_PUBLIC_KEY").is_some();
            format_party_info_from_lookup(party_override, key_override, &|k| {
                if INFO_PARTY_COMPOSITE_VARS.contains(&k) {
                    return dotenv_get(k);
                }
                if k == "PARTY_AGENT_KEY_SPEC" {
                    return dotenv_get(k).or_else(|| {
                        env_lookup(k).filter(|v| {
                            !matches!(
                                message_signing::AgentKeyMode::parse(v.trim()),
                                Ok(message_signing::AgentKeyMode::CompositeP384MlDsa65)
                            )
                        })
                    });
                }
                if k == "PARTY_AGENT_PRIVATE_KEY" || k == "PARTY_AGENT_PUBLIC_KEY" {
                    return dotenv_get(k).or_else(|| {
                        (!dotenv_has_single_key)
                            .then(|| env_lookup(k))
                            .flatten()
                    });
                }
                dotenv_get(k).or_else(|| env_lookup(k))
            })
        }
        (false, false) => format_party_info_from_lookup(party_override, key_override, &|k| {
            dotenv_get(k).or_else(|| env_lookup(k))
        }),
    }
}

/// Offline `info party`: when an explicit `--env-file` or `--config-dir` was given, reads
/// strictly from that env file so parent-shell `PARTY_AGENT_*` variables cannot bleed in.
/// On the default `.env` path, isolates the `.env`'s key mode from opposite-mode ambient vars.
pub fn run_info_party(
    env_file: Option<&std::path::Path>,
    explicit_env_file: bool,
    party_override: Option<&str>,
    key: Option<&str>,
) -> Result<()> {
    if explicit_env_file
        && let Some(path) = env_file
    {
        let rendered = format_party_info_from_env_file(path, party_override, key)?;
        print!("{rendered}");
        return Ok(());
    }
    if let Some(dotenv_path) = crate::env::find_dotenv()? {
        let dotenv_vars = crate::env::FileVars::load_if_exists(&dotenv_path)?;
        let rendered = format_party_info_with_dotenv_and_env(
            party_override,
            key,
            &dotenv_vars,
            &|k| std::env::var(k).ok(),
        )?;
        print!("{rendered}");
        return Ok(());
    }
    run_info_party_from_env(party_override, key)
}

/// `info party` without a private key: the identity is read from the
/// environment, and the public key derived only when a key is configured.
pub fn run_info_party_from_env(party_override: Option<&str>, key: Option<&str>) -> Result<()> {
    let rendered =
        format_party_info_from_lookup(party_override, key, &|k| std::env::var(k).ok())?;
    print!("{rendered}");
    Ok(())
}

/// What `sign` prints before it signs.
pub const SIGN_UNVERIFIED_WARNING: &str = "Warning: these bytes are signed as given, unverified: they could be a transaction \
     hash or an onboarding multihash. Sign only bytes you produced yourself. A linked agent refuses this command.";

/// `sign` with an explicit key: signing needs no party and no agent config.
pub fn run_sign_standalone(command: SignCommands, private_key: &str) -> Result<()> {
    let signer = agent_logic::sign::resolve_signer::<agent_logic::secret::SealedPartyKey>(None, Some(private_key))?;
    eprintln!("{SIGN_UNVERIFIED_WARNING}");
    match command {
        SignCommands::Multihash { input, .. } => {
            println!("{}", agent_logic::sign::sign_multihash(&signer, &input)?)
        }
        SignCommands::Message { input, .. } => {
            println!("{}", agent_logic::sign::sign_message(&signer, &input)?)
        }
        SignCommands::Binary { input, .. } => {
            println!("{}", agent_logic::sign::sign_binary(&signer, &input)?)
        }
    }
    Ok(())
}

pub fn run_sign(config: BaseConfig, command: SignCommands) -> Result<()> {
    eprintln!("{SIGN_UNVERIFIED_WARNING}");
    match command {
        SignCommands::Multihash { input, private_key } => {
            let signer = agent_logic::sign::resolve_signer(Some(&config.private_key), private_key.as_deref())?;
            println!("{}", agent_logic::sign::sign_multihash(&signer, &input)?);
        }
        SignCommands::Message { input, private_key } => {
            let signer = agent_logic::sign::resolve_signer(Some(&config.private_key), private_key.as_deref())?;
            println!("{}", agent_logic::sign::sign_message(&signer, &input)?);
        }
        SignCommands::Binary { input, private_key } => {
            let signer = agent_logic::sign::resolve_signer(Some(&config.private_key), private_key.as_deref())?;
            println!("{}", agent_logic::sign::sign_binary(&signer, &input)?);
        }
    }
    Ok(())
}

// ============================================================================
// Faucet commands
// ============================================================================

/// Runs a faucet command; the global `--dry-run` makes it the faucet's own dry run.
pub async fn run_faucet(
    config: BaseConfig,
    command: FaucetCommands,
    verbose: bool,
    global_dry_run: bool,
) -> Result<()> {
    let mut client = ledger_client::DAppProviderClient::new(
        &config.orderbook_grpc_url,
        &config.party_id,
        &config.role,
        &config.private_key,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
        Some(config.connection_timeout_secs),
        Some(config.request_timeout_secs),
    )
    .await?;

    match command {
        FaucetCommands::Get {
            token,
            admin,
            ticket,
            amount,
            dry_run,
        } => {
            // "CC" and "Amulet" (case-insensitive) both mean Canton Coin — normalize
            // to "Amulet" before signing, since the server canonical includes token_name.
            let is_cc = token.eq_ignore_ascii_case("cc") || token.eq_ignore_ascii_case("amulet");
            let normalized_token = if is_cc { "Amulet".to_string() } else { token };

            let resolved_admin = match admin {
                Some(a) => a,
                None if is_cc => config.dso_party.clone(),
                None => {
                    let (_, registry) = config.resolve_instrument(&normalized_token);
                    if registry.is_empty() {
                        anyhow::bail!(
                            "--admin not provided and token '{}' was not found in the \
                             instrument registry fetched from orderbook-rpc. Pass \
                             --admin explicitly, or check that the token is onboarded \
                             (see `cloud-agent info instruments`).",
                            normalized_token
                        );
                    }
                    registry
                }
            };

            let response = client
                .request_faucet(FaucetRequest {
                    token_name: normalized_token,
                    token_admin: resolved_admin,
                    ticket,
                    amount: amount.unwrap_or_default(),
                    dry_run: dry_run || global_dry_run,
                    request_signature: None,
                })
                .await?;

            if response.success {
                if response.is_dry_run {
                    println!("Faucet dry run approved:");
                } else {
                    println!("Faucet transfer completed:");
                    println!("  Update ID: {}", response.update_id);
                }
                println!(
                    "  Token:     {} (admin: {})",
                    response.token_name, response.token_admin
                );
                println!("  Amount:    {}", response.amount_approved);
            } else {
                println!(
                    "Faucet request failed: {}",
                    response.error_message.as_deref().unwrap_or("unknown")
                );
            }

            if verbose {
                println!("\nFull response: {:?}", response);
            }
        }
    }

    Ok(())
}

// ============================================================================
// Atomic (RFQ V2 / AtomicDVP) commands
// ============================================================================

/// An on-ledger AtomicDVP venue owned by this LP (CLI view; also used by
/// library embedders via [`atomic_find_venues`]).
pub struct AtomicVenueSummary {
    pub contract_id: String,
    pub pair_name: String,
    pub provider: String,
    pub base_admin: String,
    pub base_id: String,
    pub quote_admin: String,
    pub quote_id: String,
    pub quote_public_key: String,
}

/// One LIQUIDITY-heartbeat-style summary line per instrument for a set of
/// parsed ACS holdings — `{sym}: {total} bal | holdings N (0 rsvd) <10:…` —
/// shared by `atomic status` and library embedders (e.g. rfqv2-test status).
/// USD prices: USDC* = $1, CC = the caller-provided DSO rate, anything else
/// the `{sym}-USDCx|USDC` market mid (bid/ask mid, else last) fetched via a
/// lazily-built OrderbookClient. `rsvd` is a runtime-cache concept — offline
/// ACS reads always show 0.
pub async fn holdings_status_lines(
    config: &BaseConfig,
    holdings: &[holdings_cache::CachedHolding],
    cc_usd_rate: Option<f64>,
) -> Vec<String> {
    use std::collections::BTreeMap;
    let mut by_instrument: BTreeMap<String, Vec<rust_decimal::Decimal>> = BTreeMap::new();
    for h in holdings {
        by_instrument
            .entry(h.instrument.clone())
            .or_default()
            .push(h.amount);
    }

    let mut price_client: Option<agent_logic::client::OrderbookClient> = None;
    let mut lines = Vec::with_capacity(by_instrument.len());
    for (key, amounts) in &by_instrument {
        // The cache key is "admin::<on-chain wire id>"; the CC key stays "CC".
        // Wire id == internal id for legacy tokens, but issuer-minted tokens
        // can carry an opaque UUID on-chain — translate for display,
        // canonicity and price lookups, which all speak internal ids.
        let sym = key.rsplit("::").next().unwrap_or(key).to_string();
        let internal = config
            .internal_id_for_wire(&sym)
            .unwrap_or_else(|| sym.clone());
        // Canonicity: instruments can be DUPLICATED under different admins
        // (e.g. two cETH issuers on devnet). Only the admin the instruments
        // table lists (config.instrument_registries) is tradable — settle and
        // split resolve through it. Foreign-admin holdings are shown but
        // unmistakably labeled so a status never contradicts the split path.
        let canonical = key == holdings_cache::CC_INSTRUMENT
            || config
                .instrument_registries
                .get(&internal)
                .is_some_and(|registry| key == &holdings_cache::instrument_key(registry, &sym));
        let usd_price = if internal.starts_with("USDC") {
            Some(1.0)
        } else if key == holdings_cache::CC_INSTRUMENT {
            cc_usd_rate
        } else {
            if price_client.is_none() {
                price_client = agent_logic::client::OrderbookClient::new(config).await.ok();
            }
            let mut found = None;
            if let Some(client) = price_client.as_mut() {
                for stable in ["USDCx", "USDC"] {
                    if let Ok(resp) = client.get_price(&format!("{internal}-{stable}")).await {
                        let mid = match (resp.bid, resp.ask) {
                            (Some(b), Some(a)) if b > 0.0 && a > 0.0 => (b + a) / 2.0,
                            _ => resp.last,
                        };
                        if mid > 0.0 {
                            found = Some(mid);
                            break;
                        }
                    }
                }
            }
            found
        };
        let pairs: Vec<(rust_decimal::Decimal, bool)> =
            amounts.iter().map(|a| (*a, false)).collect();
        let h = backend::bucket_by_usd(amounts.len(), 0, &pairs, usd_price);
        let total = agent_logic::num::dec_sum_saturating(amounts.iter());
        let histogram_str = if h.priced {
            format!(
                "<10:{} 10-20:{} 20-50:{} 50-100:{} >100:{}",
                h.under_10, h.b10_20, h.b20_50, h.b50_100, h.over_100
            )
        } else {
            "[no USD price]".to_string()
        };
        let label = if canonical {
            internal.clone()
        } else {
            let admin = key.strip_suffix(&format!("::{sym}")).unwrap_or(key);
            let admin_prefix: String = admin.chars().take(24).collect();
            format!(
                "{sym} [FOREIGN ADMIN {admin_prefix}… — not in instruments, ignored by trading]"
            )
        };
        lines.push(format!(
            "{}: {} bal | holdings {} ({} rsvd) {}",
            label,
            total.normalize(),
            h.total,
            h.reserved,
            histogram_str
        ));
    }
    lines
}

/// This LP's venues from the ACS (via `GetAtomicContracts`).
pub async fn atomic_find_venues(
    client: &mut AtomicProviderClient,
    party_id: &str,
) -> Result<Vec<AtomicVenueSummary>> {
    let resp = client
        .get_atomic_contracts(&[venue_registry::TEMPLATE_ATOMIC_DVP.to_string()], &[])
        .await?;
    let mut venues = Vec::new();
    for c in resp.contracts {
        if !c.template_id.contains("AtomicDVP:AtomicDVP") {
            continue;
        }
        let Ok(payload) = serde_json::from_str::<serde_json::Value>(&c.payload_json) else {
            continue;
        };
        let s = |ptr: &str| {
            payload
                .pointer(ptr)
                .and_then(|v| v.as_str())
                .map(str::to_string)
        };
        if s("/lp").as_deref() != Some(party_id) {
            continue;
        }
        venues.push(AtomicVenueSummary {
            contract_id: c.contract_id,
            pair_name: s("/pairName").unwrap_or_default(),
            provider: s("/provider").unwrap_or_default(),
            base_admin: s("/baseInstrumentId/admin").unwrap_or_default(),
            base_id: s("/baseInstrumentId/id").unwrap_or_default(),
            quote_admin: s("/quoteInstrumentId/admin").unwrap_or_default(),
            quote_id: s("/quoteInstrumentId/id").unwrap_or_default(),
            quote_public_key: s("/quotePublicKey").unwrap_or_default(),
        });
    }
    Ok(venues)
}

/// The LP's secp256k1 quote-signing key and its source label:
/// `--quote-private-key`, else ATOMIC_QUOTE_PRIVATE_KEY (raw 32-byte scalar hex).
fn resolve_quote_key(
    cli_override: Option<&str>,
) -> Result<(atomic_quote::QuoteKeyFile, &'static str)> {
    use agent_logic::secret::Zeroizing;
    let (scalar, source) = match cli_override {
        Some(s) => (Zeroizing::new(s.to_string()), "--quote-private-key"),
        None => (
            Zeroizing::new(
                std::env::var("ATOMIC_QUOTE_PRIVATE_KEY")
                    .ok()
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        anyhow!(
                            "ATOMIC_QUOTE_PRIVATE_KEY is not set — run `atomic keygen` and add the \
                             printed line to .env, or pass --quote-private-key"
                        )
                    })?,
            ),
            "ATOMIC_QUOTE_PRIVATE_KEY",
        ),
    };
    let kf = atomic_quote::keyfile_from_scalar(scalar.trim())
        .with_context(|| format!("{source} is not a valid secp256k1 scalar"))?;
    Ok((kf, source))
}

/// The operational signer, when the agent's keys are held there.
fn operational_signer(config: &BaseConfig) -> Option<&Arc<agent_logic::signer::RemoteComposite>> {
    match &config.private_key {
        agent_logic::secret::SealedPartyKey::RemoteCompositeP384MlDsa65(remote) => Some(remote),
        _ => None,
    }
}

/// The quote key's SPKI and its source: the operational signer in remote mode, else
/// `--quote-private-key` or `ATOMIC_QUOTE_PRIVATE_KEY`.
fn quote_spki(config: &BaseConfig, quote_override: Option<&str>) -> Result<(String, &'static str)> {
    if let Some(remote) = operational_signer(config) {
        let spki = remote
            .keys()
            .quote_signing_spki_hex()
            .map(str::to_owned)
            .ok_or_else(|| anyhow!("the operational signer has no quote key"))?;
        return Ok((spki, "the operational signer"));
    }
    let (kf, source) = resolve_quote_key(quote_override)?;
    Ok((kf.pub_spki_hex, source))
}

/// Read + validate the AtomicDVPService disclosure file the provider exported
/// (`orderbook atomic export --file …`). The singleton is sole-signatory
/// provider (fa-design G2), so it is INVISIBLE in the LP's ACS — this file is
/// how the provider distributes the static blob (fa-design §3.1). Returns the
/// contract id. The ledger-service independently discovers + discloses the
/// service at prepare time; this file is the LP-side reference copy.
fn read_service_file(path: &str) -> Result<String> {
    let raw = std::fs::read_to_string(path).with_context(|| {
        format!(
            "cannot read the AtomicDVPService disclosure file {path} — ask the \
             provider to export it: `orderbook atomic export --file {path}`"
        )
    })?;
    let v: serde_json::Value =
        serde_json::from_str(&raw).with_context(|| format!("{path} is not valid JSON"))?;
    let s = |k: &str| {
        v.get(k)
            .and_then(|x| x.as_str())
            .unwrap_or_default()
            .to_string()
    };
    let (cid, tid, blob) = (s("contractId"), s("templateId"), s("createdEventBlob"));
    if cid.is_empty() || blob.is_empty() || !tid.contains(":AtomicDVPService") {
        anyhow::bail!(
            "{path} is not an AtomicDVPService disclosure (need contractId, \
             createdEventBlob, templateId=…:AtomicDVPService) — re-export it: \
             `orderbook atomic export --file {path}`"
        );
    }
    Ok(cid)
}

/// Contract ids of this LP's live SettlementTickets.
pub async fn atomic_list_live_tickets(
    client: &mut AtomicProviderClient,
    party_id: &str,
) -> Result<Vec<String>> {
    let resp = client
        .get_atomic_contracts(
            &[venue_registry::TEMPLATE_SETTLEMENT_TICKET.to_string()],
            &[],
        )
        .await?;
    let mut cids = Vec::new();
    for c in resp.contracts {
        if !c.template_id.contains("AtomicDVP:SettlementTicket") {
            continue;
        }
        let lp = serde_json::from_str::<serde_json::Value>(&c.payload_json)
            .ok()
            .and_then(|v| v.get("lp").and_then(|l| l.as_str()).map(str::to_string));
        if lp.is_some() && lp.as_deref() != Some(party_id) {
            continue;
        }
        cids.push(c.contract_id);
    }
    Ok(cids)
}

/// Resolve a "BASE-QUOTE" market id to on-chain (id, admin) pairs.
pub fn atomic_resolve_market_pair(
    config: &BaseConfig,
    market_id: &str,
) -> Result<((String, String), (String, String))> {
    let (base, quote) = market_id
        .split_once('-')
        .ok_or_else(|| anyhow!("market id '{}' must have the form BASE-QUOTE", market_id))?;
    let context = || format!("cannot resolve instrument admins for market {market_id}");
    let base = config.try_resolve_instrument(base).with_context(context)?;
    let quote = config.try_resolve_instrument(quote).with_context(context)?;
    Ok((base, quote))
}

/// Split own holdings of one instrument into denomination rungs.
/// `only_deficit`: only create what's missing per rung `[denom, 2*denom)`
/// (setup mode); otherwise split exactly the requested rungs. CC uses the v1
/// `SplitCc` operation; utility instruments go through
/// `TicketService_SplitHoldings`. Returns the update id, or None when there
/// was nothing to do.
#[allow(clippy::too_many_arguments)]
/// Query, filter, and descending-sort the party's holdings for one instrument.
async fn fetch_split_holdings(
    v1_client: &mut DAppProviderClient,
    config: &BaseConfig,
    instr_key: &str,
) -> Result<Vec<holdings_cache::CachedHolding>> {
    let contracts = v1_client
        .get_active_contracts(&[
            holdings_cache::TEMPLATE_AMULET.to_string(),
            holdings_cache::TEMPLATE_HOLDING.to_string(),
        ])
        .await?;
    let mut holdings: Vec<holdings_cache::CachedHolding> =
        acs_worker::parse_acs_holdings(contracts, &config.party_id)
            .into_iter()
            .filter(|h| h.instrument == instr_key)
            .collect();
    holdings.sort_by_key(|h| std::cmp::Reverse(h.amount)); // descending
    Ok(holdings)
}

/// Re-fetch holdings after a committed split until none of the inputs that tx
/// spent is still visible — a snapshot that still shows them predates the
/// commit, and submitting from it would reference already-spent contracts.
/// Returns the freshest snapshot and whether it is clean.
async fn refetch_after_split(
    v1_client: &mut DAppProviderClient,
    config: &BaseConfig,
    instr_key: &str,
    spent_cids: &[String],
) -> Result<(Vec<holdings_cache::CachedHolding>, bool)> {
    const ATTEMPTS: u32 = 5;
    const DELAY: std::time::Duration = std::time::Duration::from_secs(2);
    let is_stale = |holdings: &[holdings_cache::CachedHolding]| {
        holdings.iter().any(|h| spent_cids.contains(&h.contract_id))
    };
    let mut holdings = fetch_split_holdings(v1_client, config, instr_key).await?;
    for _ in 1..ATTEMPTS {
        if !is_stale(&holdings) {
            return Ok((holdings, true));
        }
        tokio::time::sleep(DELAY).await;
        holdings = fetch_split_holdings(v1_client, config, instr_key).await?;
    }
    let clean = !is_stale(&holdings);
    Ok((holdings, clean))
}

/// The sum of `counts`, or `None` when it would overflow.
fn checked_count(counts: impl IntoIterator<Item = u32>) -> Option<u32> {
    counts.into_iter().try_fold(0u32, u32::checked_add)
}

/// The sum of `denomination × count` over `rungs`, or `None` when it would overflow.
fn rungs_total(rungs: &[(rust_decimal::Decimal, u32)]) -> Option<rust_decimal::Decimal> {
    rungs.iter().try_fold(rust_decimal::Decimal::ZERO, |total, (denom, count)| {
        denom
            .checked_mul(rust_decimal::Decimal::from(*count))
            .and_then(|value| total.checked_add(value))
    })
}

#[allow(clippy::too_many_arguments)]
pub async fn atomic_split_denominations(
    config: &BaseConfig,
    on_chain_id: &str,
    admin: &str,
    rungs: &[(rust_decimal::Decimal, u32)],
    only_deficit: bool,
    verbose: bool,
    dry_run: bool,
    force: bool,
) -> Result<Option<String>> {
    use orderbook_proto::rfqv2::{
        PrepareAtomicTransactionRequest, SplitHoldingsParams, SplitSpec,
        prepare_atomic_transaction_request::Params as AtomicParams,
    };
    use rust_decimal::Decimal;

    let is_cc = on_chain_id == "Amulet";
    let instr_key = if is_cc {
        holdings_cache::CC_INSTRUMENT.to_string()
    } else {
        holdings_cache::instrument_key(admin, on_chain_id)
    };
    let overflow = || anyhow!("{instr_key}: the split amounts overflow");

    let mut v1_client = atomic_swap::create_v1_client(config).await?;
    let mut atomic_client: Option<AtomicProviderClient> = None;
    let mut holdings = fetch_split_holdings(&mut v1_client, config, &instr_key).await?;

    // Full-ladder tracker for the non-deficit (manual `atomic split`) mode:
    // between chunks it must NOT recompute deficits from the ACS — earlier
    // chunks and pre-existing holdings would be double-counted — so the
    // submitted chunk is subtracted instead.
    let mut remaining: Vec<(Decimal, u32)> = rungs.to_vec();

    let initial_want: Vec<(Decimal, u32)> = if only_deficit {
        let amounts: Vec<Decimal> = holdings.iter().map(|h| h.amount).collect();
        split_worker::rung_deficits(rungs, &amounts)
    } else {
        remaining.clone()
    };
    if initial_want.is_empty() {
        return Ok(None);
    }
    let total_outputs = checked_count(initial_want.iter().map(|(_, c)| *c)).ok_or_else(overflow)?;
    // Both split mechanisms are capped per transaction (Amulet rejects >100
    // outputs in one AmuletRules_Transfer with maximum-outputs-exceeded; the
    // CIP-56 SplitHoldings path is chunked identically), so an over-cap ladder
    // is filled across several sequential transactions: submit a capped chunk,
    // re-check, submit the next.
    let max_iters = total_outputs.div_ceil(split_worker::MAX_SPLIT_OUTPUTS_PER_TX).saturating_add(2);
    let multi_tx = total_outputs > split_worker::MAX_SPLIT_OUTPUTS_PER_TX;

    let mut last_update: Option<String> = None;
    let mut spent_inputs: Vec<String> = Vec::new();
    let mut committed_txs: u32 = 0;
    let mut prev_outstanding: Option<u32> = None;
    let mut ladder_covered = false;

    for iter in 0..max_iters {
        if iter > 0 {
            let (fresh, clean) =
                refetch_after_split(&mut v1_client, config, &instr_key, &spent_inputs).await?;
            holdings = fresh;
            if !clean {
                tracing::warn!(
                    "{}: ACS still shows inputs spent by the previous split tx — stopping; \
                     the remaining rungs fill via the split worker or the next setup run",
                    instr_key
                );
                break;
            }
        }

        let want: Vec<(Decimal, u32)> = if only_deficit {
            let amounts: Vec<Decimal> = holdings.iter().map(|h| h.amount).collect();
            split_worker::rung_deficits(rungs, &amounts)
        } else {
            remaining.clone()
        };
        let outstanding = checked_count(want.iter().map(|(_, c)| *c)).ok_or_else(overflow)?;
        if outstanding == 0 {
            ladder_covered = true;
            break;
        }
        if only_deficit {
            if let Some(prev) = prev_outstanding
                && outstanding >= prev
            {
                tracing::warn!(
                    "{}: split made no progress ({} output(s) outstanding, was {}) — stopping",
                    instr_key,
                    outstanding,
                    prev
                );
                break;
            }
            prev_outstanding = Some(outstanding);
        }

        // Cap the requested rungs to what the balance actually covers (partial
        // fill). All-or-nothing here meant a party holding 6 rungs' worth of
        // funds got NO rungs at all ("insufficient holdings for splits"). Walk
        // the rungs in ladder order taking whole denominations while the budget
        // lasts; the shortfall is warned about and picked up by a later
        // setup/maintenance pass once the party is funded.
        let affordable = {
            use rust_decimal::prelude::ToPrimitive;
            let available =
                agent_logic::num::dec_sum(holdings.iter().map(|h| h.amount)).ok_or_else(overflow)?;
            let mut budget = if is_cc {
                // Reciprocal of the CC fee margin applied below (×1.02 + 1).
                available
                    .checked_sub(Decimal::ONE)
                    .and_then(|rest| rest.checked_div(Decimal::new(102, 2)))
                    .ok_or_else(overflow)?
                    .max(Decimal::ZERO)
            } else {
                available
            };
            let requested = rungs_total(&want).ok_or_else(overflow)?;
            let mut capped: Vec<(Decimal, u32)> = Vec::new();
            for (denom, count) in &want {
                if *denom <= Decimal::ZERO {
                    continue;
                }
                let fits = budget
                    .checked_div(*denom)
                    .and_then(|quotient| quotient.floor().to_u32())
                    .unwrap_or(0)
                    .min(*count);
                if fits > 0 {
                    capped.push((*denom, fits));
                    budget = denom
                        .checked_mul(Decimal::from(fits))
                        .and_then(|spent| budget.checked_sub(spent))
                        .ok_or_else(overflow)?;
                }
            }
            if capped.is_empty() {
                if committed_txs == 0 {
                    return Err(anyhow!(
                        "insufficient {} holdings for splits: have {}, need {}",
                        instr_key,
                        available,
                        requested
                    ));
                }
                tracing::warn!(
                    "{}: balance exhausted with {} output(s) outstanding — stopping after {} committed split tx(s)",
                    instr_key,
                    outstanding,
                    committed_txs
                );
                break;
            }
            let capped_total = rungs_total(&capped).ok_or_else(overflow)?;
            if capped_total < requested {
                tracing::warn!(
                    "{}: partial split — balance {} covers {} of the requested {} ladder total",
                    instr_key,
                    available,
                    capped_total,
                    requested
                );
            }
            capped
        };

        // Never exceed the per-tx output cap; the remainder goes in the next
        // chunk once the change from this tx is back in the ACS.
        let chunk =
            split_worker::cap_split_outputs(&affordable, split_worker::MAX_SPLIT_OUTPUTS_PER_TX);
        let chunk_outputs = checked_count(chunk.iter().map(|(_, c)| *c)).ok_or_else(overflow)?;

        let mut total = rungs_total(&chunk).ok_or_else(overflow)?;
        if is_cc {
            // CC fee margin (holding-fee decay + transfer fees)
            total = total
                .checked_mul(Decimal::new(102, 2))
                .and_then(|with_margin| with_margin.checked_add(Decimal::ONE))
                .ok_or_else(overflow)?;
        }

        // Largest-first input selection until the total is covered (cap 100).
        let mut input_cids: Vec<String> = Vec::new();
        let mut covered = Decimal::ZERO;
        for h in &holdings {
            if input_cids.len() >= 100 || covered >= total {
                break;
            }
            input_cids.push(h.contract_id.clone());
            covered = covered.checked_add(h.amount).ok_or_else(overflow)?;
        }
        if covered < total {
            if committed_txs == 0 {
                return Err(anyhow!(
                    "insufficient {} holdings for splits: have {}, need {}",
                    instr_key,
                    covered,
                    total
                ));
            }
            tracing::warn!(
                "{}: inputs cover {} of the {} needed for the next chunk — stopping after {} committed split tx(s)",
                instr_key,
                covered,
                total,
                committed_txs
            );
            break;
        }

        let update_id = if is_cc {
            let mut output_amounts: Vec<String> = Vec::new();
            for (denom, count) in &chunk {
                for _ in 0..*count {
                    output_amounts.push(denom.to_string());
                }
            }
            let expectation = OperationExpectation::SplitCc {
                party: config.party_id.clone(),
                output_amounts: output_amounts.clone(),
                amulet_cids: input_cids.clone(),
                dso_party: named_party(&config.dso_party),
            };
            v1_client
                .submit_transaction(
                    PrepareTransactionRequest {
                        operation: TransactionOperation::SplitCc as i32,
                        params: Some(Params::SplitCc(SplitCcParams {
                            output_amounts,
                            amulet_cids: input_cids.clone(),
                        })),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await
                .with_context(|| {
                    format!(
                        "split tx {} for {} ({} tx(s) already committed)",
                        iter.saturating_add(1),
                        instr_key,
                        committed_txs
                    )
                })?
                .update_id
        } else {
            if atomic_client.is_none() {
                atomic_client = Some(atomic_swap::create_atomic_client(config).await?);
            }
            let splits: Vec<SplitSpec> = chunk
                .iter()
                .map(|(denom, count)| SplitSpec {
                    amount: denom.to_string(),
                    count: *count,
                })
                .collect();
            let expectation = OperationExpectation::SplitHoldings {
                lp_party: config.party_id.clone(),
                instrument_id: on_chain_id.to_string(),
                split_count: splits.len(),
                input_cids: input_cids.clone(),
            };
            atomic_client
                .as_mut()
                .ok_or_else(|| anyhow!("the atomic client was not set up"))?
                .submit_atomic_transaction(
                    PrepareAtomicTransactionRequest {
                        params: Some(AtomicParams::SplitHoldings(SplitHoldingsParams {
                            instrument_id: on_chain_id.to_string(),
                            instrument_admin: admin.to_string(),
                            input_holding_cids: input_cids.clone(),
                            splits,
                        })),
                        request_signature: None,
                        controller_command: None,
                    },
                    &expectation,
                    verbose,
                    dry_run,
                    force,
                )
                .await
                .with_context(|| {
                    format!(
                        "split tx {} for {} ({} tx(s) already committed)",
                        iter.saturating_add(1),
                        instr_key,
                        committed_txs
                    )
                })?
                .update_id
        };

        if dry_run {
            // Nothing executes in dry-run, so the loop would never converge —
            // show the first capped tx and report what would follow.
            if outstanding > chunk_outputs {
                let rest = outstanding.saturating_sub(chunk_outputs);
                println!(
                    "DRY RUN: showed the first {}-output split tx for {}; {} more output(s) would follow in ~{} further tx(s)",
                    chunk_outputs,
                    instr_key,
                    rest,
                    rest.div_ceil(split_worker::MAX_SPLIT_OUTPUTS_PER_TX)
                );
            }
            return Ok(Some(update_id));
        }

        committed_txs = committed_txs.saturating_add(1);
        last_update = Some(update_id.clone());
        spent_inputs = input_cids;
        if multi_tx {
            println!(
                "Split tx {} for {}: {} output(s) committed (update {}), {} outstanding",
                committed_txs,
                instr_key,
                chunk_outputs,
                update_id,
                outstanding.saturating_sub(chunk_outputs)
            );
        }
        if !only_deficit {
            remaining = split_worker::subtract_split_chunk(&remaining, &chunk);
            if remaining.is_empty() {
                ladder_covered = true;
                break;
            }
        }
    }

    if !ladder_covered && committed_txs == max_iters {
        tracing::warn!(
            "{}: split iteration bound ({}) reached — remaining rungs fill via the split worker or the next setup run",
            instr_key,
            max_iters
        );
    }
    Ok(last_update)
}

pub async fn run_atomic(
    config: BaseConfig,
    command: AtomicCommands,
    verbose: bool,
    dry_run: bool,
    force: bool,
    confirm: bool,
    quote_key_override: Option<agent_logic::secret::Zeroizing<String>>,
) -> Result<()> {
    let quote_override: Option<&str> = quote_key_override.as_deref().map(String::as_str);
    use orderbook_proto::rfqv2::{
        IssueTicketsParams, PrepareAtomicTransactionRequest,
        prepare_atomic_transaction_request::Params as AtomicParams,
    };
    let flags = venue_upkeep::Flags { verbose, dry_run, force };

    match command {
        AtomicCommands::Keygen if operational_signer(&config).is_some() => {
            return Err(anyhow!("the quote key is held by the operational signer"));
        }
        AtomicCommands::Keygen => return run_atomic_keygen(quote_override),
        AtomicCommands::Venue { command } => match command {
            AtomicVenueCommands::Create { market } => {
                atomic_resolve_market_pair(&config, &market)?;
                let (spki, _) = quote_spki(&config, quote_override)?;
                let mut client = atomic_swap::create_atomic_client(&config).await?;
                if let Some(existing) = atomic_find_venues(&mut client, &config.party_id)
                    .await?
                    .into_iter()
                    .find(|v| v.pair_name == market)
                {
                    if existing.quote_public_key.eq_ignore_ascii_case(&spki) {
                        println!(
                            "Venue for {} already exists with the current key: {}",
                            market, existing.contract_id
                        );
                        return Ok(());
                    }
                    return Err(anyhow!(
                        "venue for {} already exists ({}) with a DIFFERENT quote key — \
                         use `atomic venue rotate-key --market {}`",
                        market,
                        existing.contract_id,
                        market
                    ));
                }
                let update_id =
                    venue_upkeep::create_venue(&mut client, &config, &market, &spki, flags).await?;
                println!(
                    "{}",
                    submitted_line(dry_run, &update_id, |id| format!(
                        "AtomicDVP venue created for {market}, update id: {id}"
                    ))
                );
            }
            AtomicVenueCommands::List => {
                let mut client = atomic_swap::create_atomic_client(&config).await?;
                let venues = atomic_find_venues(&mut client, &config.party_id).await?;
                let arr: Vec<serde_json::Value> = venues
                    .iter()
                    .map(|v| {
                        serde_json::json!({
                            "contract_id": v.contract_id,
                            "pair_name": v.pair_name,
                            "provider": v.provider,
                            "base_instrument": { "id": v.base_id, "admin": v.base_admin },
                            "quote_instrument": { "id": v.quote_id, "admin": v.quote_admin },
                            "quote_public_key": v.quote_public_key,
                        })
                    })
                    .collect();
                println!(
                    "{}",
                    serde_json::to_string_pretty(&serde_json::json!({
                        "lp_party": config.party_id,
                        "count": arr.len(),
                        "venues": arr,
                    }))?
                );
            }
            AtomicVenueCommands::RotateKey { market } => {
                let new_spki = match operational_signer(&config) {
                    Some(remote) => remote.refresh()?.quote_spki_pending_hex.clone().ok_or_else(|| {
                        anyhow!("the operational signer has no pending quote key to rotate to")
                    })?,
                    None => resolve_quote_key(quote_override)?.0.pub_spki_hex,
                };
                let mut client = atomic_swap::create_atomic_client(&config).await?;
                let venue = atomic_find_venues(&mut client, &config.party_id)
                    .await?
                    .into_iter()
                    .find(|v| v.pair_name == market)
                    .ok_or_else(|| anyhow!("no AtomicDVP venue for market {}", market))?;
                println!("############################################################");
                println!("# WARNING: rotating the quote key ARCHIVES + RECREATES the");
                println!("# venue contract. EVERY live signed envelope dies instantly");
                println!("# (its disclosed venue cid goes stale) and EVERY signature");
                println!("# made with the old key becomes unverifiable. Run this only");
                println!("# with the LP agent drained of in-flight V2 quotes.");
                println!("############################################################");
                println!("Venue: {} (cid {})", venue.pair_name, venue.contract_id);
                if confirm && !dry_run {
                    let lock = agent_logic::confirm::new_confirm_lock();
                    agent_logic::confirm::confirm_transaction(
                        &lock,
                        "Rotate AtomicDVP venue key",
                        &format!("market: {}, venue: {}", market, venue.contract_id),
                    )
                    .await?;
                }
                let update_id = venue_upkeep::update_venue_key(
                    &mut client,
                    &config,
                    &venue.contract_id,
                    &new_spki,
                    flags,
                )
                .await?;
                if dry_run {
                    println!("{DRY_RUN_NOTHING_SUBMITTED}");
                } else {
                    println!("Venue key rotated for {}, update id: {}", market, update_id);
                    println!(
                        "(the venue has a NEW contract id — restart the LP agent to re-validate)"
                    );
                }
            }
            AtomicVenueCommands::Retire { market } => {
                let mut client = atomic_swap::create_atomic_client(&config).await?;
                let venue = atomic_find_venues(&mut client, &config.party_id)
                    .await?
                    .into_iter()
                    .find(|v| v.pair_name == market)
                    .ok_or_else(|| anyhow!("no AtomicDVP venue for market {}", market))?;
                println!("############################################################");
                println!("# WARNING: retiring ARCHIVES the venue contract. EVERY live");
                println!("# signed envelope for this pair dies instantly (its disclosed");
                println!("# venue cid goes stale). Retire only with the LP agent drained");
                println!("# of in-flight V2 quotes for {}.", market);
                println!("############################################################");
                println!("Venue: {} (cid {})", venue.pair_name, venue.contract_id);
                if confirm && !dry_run {
                    let lock = agent_logic::confirm::new_confirm_lock();
                    agent_logic::confirm::confirm_transaction(
                        &lock,
                        "Retire AtomicDVP venue",
                        &format!("market: {}, venue: {}", market, venue.contract_id),
                    )
                    .await?;
                }
                let update_id =
                    venue_upkeep::retire_venue(&mut client, &config, &venue.contract_id, flags).await?;
                if dry_run {
                    println!("{DRY_RUN_NOTHING_SUBMITTED}");
                } else {
                    println!(
                        "AtomicDVP venue retired for {}, update id: {}",
                        market, update_id
                    );
                    println!(
                        "(re-create under the new registrar with `atomic venue create --market {}`)",
                        market
                    );
                }
            }
        },

        AtomicCommands::Tickets { command } => {
            let mut client = atomic_swap::create_atomic_client(&config).await?;
            match command {
                AtomicTicketCommands::Issue { count } => {
                    if count == 0 {
                        return Err(anyhow!("--count must be > 0"));
                    }
                    let ticket_ids: Vec<String> = (0..count)
                        .map(|_| agent_logic::clock::uuid_v7().map(|id| id.to_string()))
                        .collect::<Result<_>>()?;
                    let expectation = OperationExpectation::IssueTickets {
                        lp_party: config.party_id.clone(),
                        ticket_count: ticket_ids.len(),
                    };
                    let resp = client
                        .submit_atomic_transaction(
                            PrepareAtomicTransactionRequest {
                                params: Some(AtomicParams::IssueTickets(IssueTicketsParams {
                                    ticket_ids,
                                })),
                                request_signature: None,
                                controller_command: None,
                            },
                            &expectation,
                            verbose,
                            dry_run,
                            force,
                        )
                        .await?;
                    println!(
                        "{}",
                        submitted_line(dry_run, &resp.update_id, |id| format!(
                            "Issued {count} tickets, update id: {id}"
                        ))
                    );
                }
                AtomicTicketCommands::Cancel { cids, all_free } => {
                    let ticket_cids: Vec<String> = if all_free {
                        atomic_list_live_tickets(&mut client, &config.party_id).await?
                    } else {
                        cids
                    };
                    if ticket_cids.is_empty() {
                        println!("No tickets to cancel");
                        return Ok(());
                    }
                    println!("Cancelling {} ticket(s)", ticket_cids.len());
                    if confirm && !dry_run {
                        let lock = agent_logic::confirm::new_confirm_lock();
                        agent_logic::confirm::confirm_transaction(
                            &lock,
                            "Cancel SettlementTickets",
                            &format!("{} ticket(s)", ticket_cids.len()),
                        )
                        .await?;
                    }
                    let update_id =
                        venue_upkeep::cancel_tickets(&mut client, &config, ticket_cids, flags).await?;
                    println!(
                        "{}",
                        submitted_line(dry_run, &update_id, |id| format!(
                            "Tickets cancelled, update id: {id}"
                        ))
                    );
                }
            }
        }

        AtomicCommands::Split {
            market,
            instrument,
            splits,
        } => {
            let specs: Vec<String> = splits
                .split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let rungs = split_worker::parse_splits(&specs)?;
            let (base_instr, quote_instr) = market
                .split_once('-')
                .ok_or_else(|| anyhow!("market id '{}' must have the form BASE-QUOTE", market))?;
            let target = match instrument.to_ascii_lowercase().as_str() {
                "base" => base_instr,
                "quote" => quote_instr,
                other => {
                    return Err(anyhow!(
                        "--instrument must be 'base' or 'quote', got '{}'",
                        other
                    ));
                }
            };
            let (on_chain_id, admin) = config.try_resolve_instrument(target)?;
            if confirm && !dry_run {
                let lock = agent_logic::confirm::new_confirm_lock();
                agent_logic::confirm::confirm_transaction(
                    &lock,
                    "Split holdings",
                    &format!(
                        "market: {}, instrument: {} ({}), splits: {}",
                        market, target, on_chain_id, splits
                    ),
                )
                .await?;
            }
            match atomic_split_denominations(
                &config,
                &on_chain_id,
                &admin,
                &rungs,
                false,
                verbose,
                dry_run,
                force,
            )
            .await?
            {
                Some(update_id) => println!(
                    "{}",
                    submitted_line(dry_run, &update_id, |id| format!(
                        "Split submitted, update id: {id}"
                    ))
                ),
                None => println!("Nothing to split"),
            }
        }

        AtomicCommands::Status { market } => {
            let mut client = atomic_swap::create_atomic_client(&config).await?;
            let reference = quote_spki(&config, quote_override).ok();
            let remote = operational_signer(&config).is_some();

            println!("\n=== AtomicDVP venues ===\n");
            let venues = atomic_find_venues(&mut client, &config.party_id).await?;
            let shown: Vec<&AtomicVenueSummary> = venues
                .iter()
                .filter(|v| market.as_deref().is_none_or(|m| v.pair_name == m))
                .collect();
            if shown.is_empty() {
                println!("(none)");
            }
            for v in shown {
                let key_status = match (&reference, remote) {
                    (Some((spki, _)), true) if v.quote_public_key.eq_ignore_ascii_case(spki) => {
                        "MATCHES the operational signer's key"
                    }
                    (Some(_), true) => "DOES NOT MATCH the operational signer's key",
                    (Some((spki, _)), false) if v.quote_public_key.eq_ignore_ascii_case(spki) => {
                        "MATCHES local keyfile"
                    }
                    (Some(_), false) => "DOES NOT MATCH local keyfile",
                    (None, _) => "no local keyfile to compare",
                };
                println!("{}: {}", v.pair_name, v.contract_id);
                println!("  provider:  {}", v.provider);
                println!("  base:      {} (admin {})", v.base_id, v.base_admin);
                println!("  quote:     {} (admin {})", v.quote_id, v.quote_admin);
                println!("  quote key: {}", key_status);
            }

            match read_service_file("atomic-dvp-service.json") {
                Ok(cid) => println!("\nAtomicDVPService (from atomic-dvp-service.json): {}", cid),
                Err(_) => println!(
                    "\nAtomicDVPService: no atomic-dvp-service.json — get it from the \
                     provider (`orderbook atomic export --file atomic-dvp-service.json`)"
                ),
            }
            let tickets = atomic_list_live_tickets(&mut client, &config.party_id).await?;
            println!("Live tickets:  {}", tickets.len());

            // Per-instrument holdings summary in the LIQUIDITY heartbeat
            // format (one line per instrument — a per-amount dump is huge
            // with 100+ ladder/change holdings).
            let mut v1_client = atomic_swap::create_v1_client(&config).await?;
            let contracts = v1_client
                .get_active_contracts(&[
                    holdings_cache::TEMPLATE_AMULET.to_string(),
                    holdings_cache::TEMPLATE_HOLDING.to_string(),
                ])
                .await?;
            let holdings = acs_worker::parse_acs_holdings(contracts, &config.party_id);
            let dso_rate = v1_client
                .get_dso_rates()
                .await
                .ok()
                .and_then(|r| r.cc_usd_rate.parse::<f64>().ok())
                .filter(|p| *p > 0.0);
            println!("\n=== Holdings (USD-bucketed, LIQUIDITY format) ===\n");
            match holdings_status_lines(&config, &holdings, dso_rate).await {
                lines if lines.is_empty() => println!("(no unlocked holdings)"),
                lines => {
                    for line in lines {
                        println!("{line}");
                    }
                }
            }
        }

        AtomicCommands::Setup { service_file } => {
            println!("=== Atomic (RFQ V2) setup for {} ===", config.party_id);

            // 1. quote key: --quote-private-key, else ATOMIC_QUOTE_PRIVATE_KEY — the
            // same resolution the runtime agent uses
            let (spki, source) = quote_spki(&config, quote_override)?;
            println!("[1/6] Quote key (from {source}): {spki}");

            let warnings =
                atomic_setup_with_spki(&config, &spki, Some(&service_file), verbose, dry_run, force)
                    .await?;
            if warnings == 0 {
                println!("Setup complete. Run `atomic status` to verify, then restart the agent.");
            } else {
                println!(
                    "Setup completed with {warnings} warning(s) — review the [x/6] warnings above, \
                     then run `atomic status` to verify."
                );
            }
        }
    }

    Ok(())
}

/// Steps 2-6 of the per-LP RFQ V2 setup — AtomicDVPService reference check,
/// venue per rfq_v2-enabled market, receiving preapprovals, ticket batch,
/// denomination splits — extracted from the `atomic setup` CLI arm so library
/// embedders (e.g. a test harness provisioning many agents in one process)
/// can call it with a programmatically-built `BaseConfig` and a
/// caller-provided quote key (theirs comes from a DB, not
/// ATOMIC_QUOTE_PRIVATE_KEY). `service_file: None` skips the disclosure-file
/// reference check — venue creation is prepared server-side with the server's
/// own disclosure either way.
///
/// Setup stays best-effort (every step warns and continues), but the number of
/// step warnings is returned so callers can report an honest summary instead
/// of an unconditional "Setup complete.".
pub async fn atomic_setup_agent(
    config: &BaseConfig,
    quote_key: &atomic_quote::QuoteKeyFile,
    service_file: Option<&str>,
    verbose: bool,
    dry_run: bool,
    force: bool,
) -> Result<u32> {
    atomic_setup_with_spki(config, &quote_key.pub_spki_hex, service_file, verbose, dry_run, force).await
}

/// [`atomic_setup_agent`] given only the quote key's SPKI, as remote mode has it.
pub async fn atomic_setup_with_spki(
    config: &BaseConfig,
    quote_spki_hex: &str,
    service_file: Option<&str>,
    verbose: bool,
    dry_run: bool,
    force: bool,
) -> Result<u32> {
    use orderbook_proto::rfqv2::{
        IssueTicketsParams, PrepareAtomicTransactionRequest,
        prepare_atomic_transaction_request::Params as AtomicParams,
    };
    let mut warnings: u32 = 0;
    let flags = venue_upkeep::Flags { verbose, dry_run, force };
    {
        let mut client = atomic_swap::create_atomic_client(config).await?;

        // 2. AtomicDVPService disclosure file check — the singleton is
        // provider-only (invisible in the LP's ACS); the provider exports
        // its blob and the LP keeps a reference copy. Venue creation is
        // prepared server-side with the server's own disclosure.
        match service_file {
            Some(sf) => {
                let service_cid = read_service_file(sf)?;
                println!("[2/6] AtomicDVPService (from {sf}): {service_cid}");
            }
            None => println!(
                "[2/6] AtomicDVPService disclosure file not provided — check skipped \
                     (the ledger-service discloses the singleton at prepare time)"
            ),
        }

        // 3. venue per rfq_v2-enabled market (skip existing with matching key)
        let v2_markets = venue_upkeep::v2_markets(config);
        if v2_markets.is_empty() {
            println!(
                "[3/6] No [markets.rfq.v2]-enabled markets in agent.toml — \
                     skipping venues / preapprovals / splits"
            );
        }
        let venues = atomic_find_venues(&mut client, &config.party_id).await?;
        for m in &v2_markets {
            if let Some(v) = venues.iter().find(|v| v.pair_name == m.market_id) {
                if v.quote_public_key.eq_ignore_ascii_case(quote_spki_hex) {
                    println!(
                        "[3/6] Venue for {} exists with matching key — skipped",
                        m.market_id
                    );
                } else {
                    warnings = warnings.saturating_add(1);
                    tracing::warn!(
                        "[3/6] Venue for {} exists with a DIFFERENT key ({}) — \
                             run `atomic venue rotate-key --market {}`",
                        m.market_id,
                        v.contract_id,
                        m.market_id
                    );
                }
                continue;
            }
            if let Err(e) = atomic_resolve_market_pair(config, &m.market_id) {
                warnings = warnings.saturating_add(1);
                tracing::warn!("[3/6] {} skipped: {:#}", m.market_id, e);
                continue;
            }
            match venue_upkeep::create_venue(&mut client, config, &m.market_id, quote_spki_hex, flags).await {
                Ok(_) if dry_run => println!(
                    "[3/6] Venue for {}: {DRY_RUN_NOTHING_SUBMITTED}",
                    m.market_id
                ),
                Ok(update_id) => println!("[3/6] Venue created for {} (update {})", m.market_id, update_id),
                Err(e) => {
                    warnings = warnings.saturating_add(1);
                    tracing::warn!("[3/6] Venue creation for {} failed: {:#}", m.market_id, e);
                }
            }
        }

        // 4. LP receiving preapprovals per non-CC instrument across those
        // markets (the LP can receive either leg depending on direction)
        let mut v1_client = atomic_swap::create_v1_client(config).await?;
        let mut instruments: Vec<String> = Vec::new();
        for m in &v2_markets {
            if let Some((base, quote)) = m.market_id.split_once('-') {
                for instr in [base, quote] {
                    if !instruments.iter().any(|i| i == instr) {
                        instruments.push(instr.to_string());
                    }
                }
            }
        }
        for instr in &instruments {
            match atomic_swap::ensure_receiver_preapproval(
                config,
                &mut v1_client,
                instr,
                verbose,
                dry_run,
                force,
            )
            .await
            {
                Ok(true) if dry_run => println!(
                    "[4/6] Receiving preapproval for {} is missing: {DRY_RUN_NOTHING_SUBMITTED}",
                    instr
                ),
                Ok(true) => println!("[4/6] Receiving preapproval created for {}", instr),
                Ok(false) => println!(
                    "[4/6] Receiving preapproval for {} already present / not needed",
                    instr
                ),
                Err(e) => {
                    warnings = warnings.saturating_add(1);
                    tracing::warn!("[4/6] Preapproval for {} failed: {:#}", instr, e);
                }
            }
        }

        // 5. ticket batch iff a ticket threshold applies; remote mode always has one
        let v2cfg = config
            .liquidity_provider
            .as_ref()
            .and_then(|lp| lp.rfq_v2.as_ref());
        let remote = operational_signer(config).is_some();
        match v2cfg {
            Some(v2)
                if v2.ticket_threshold_usd.is_some()
                    || v2.ticket_threshold_amounts.is_some()
                    || remote =>
            {
                let live = atomic_list_live_tickets(&mut client, &config.party_id)
                    .await?
                    .len();
                if live >= v2.ticket_low_water {
                    println!(
                        "[5/6] {} live tickets (>= low water {}) — issue skipped",
                        live, v2.ticket_low_water
                    );
                } else {
                    let ticket_ids: Vec<String> = (0..v2.ticket_batch_size)
                        .map(|_| agent_logic::clock::uuid_v7().map(|id| id.to_string()))
                        .collect::<Result<_>>()?;
                    let expectation = OperationExpectation::IssueTickets {
                        lp_party: config.party_id.clone(),
                        ticket_count: ticket_ids.len(),
                    };
                    match client
                        .submit_atomic_transaction(
                            PrepareAtomicTransactionRequest {
                                params: Some(AtomicParams::IssueTickets(IssueTicketsParams {
                                    ticket_ids,
                                })),
                                request_signature: None,
                                controller_command: None,
                            },
                            &expectation,
                            verbose,
                            dry_run,
                            force,
                        )
                        .await
                    {
                        Ok(_) if dry_run => println!(
                            "[5/6] {} tickets: {DRY_RUN_NOTHING_SUBMITTED}",
                            v2.ticket_batch_size
                        ),
                        Ok(resp) => println!(
                            "[5/6] Issued {} tickets (update {})",
                            v2.ticket_batch_size, resp.update_id
                        ),
                        Err(e) => {
                            warnings = warnings.saturating_add(1);
                            tracing::warn!("[5/6] Ticket issue failed: {:#}", e);
                        }
                    }
                }
            }
            _ => println!(
                "[5/6] no ticket threshold configured — tickets skipped (ticketless quoting)"
            ),
        }

        // 6. denomination splits per INSTRUMENT (best effort). The global
        // [liquidity_provider.rfq_v2.denominations] ladder map wins; the
        // legacy per-market ladders (applied to both legs, first market
        // wins per instrument) remain as fallback.
        let max_concurrent = config
            .liquidity_provider
            .as_ref()
            .map(|lp| lp.max_concurrent_rfqs)
            .unwrap_or(10);
        let global_denoms = v2cfg.map(|v| v.denominations.clone()).unwrap_or_default();
        let mut instrument_ladders: Vec<(String, Vec<String>)> = Vec::new();
        if !global_denoms.is_empty() {
            for (symbol, ladder) in &global_denoms {
                instrument_ladders.push((symbol.clone(), ladder.clone()));
            }
        } else {
            let mut seen = std::collections::HashSet::new();
            for m in &v2_markets {
                let Some(v2m) = m.rfq.as_ref().and_then(|r| r.v2.as_ref()) else {
                    continue;
                };
                let ladder: Vec<String> = if v2m.denominations.is_empty() {
                    m.base_order_size
                        .as_ref()
                        .and_then(|s| s.parse::<rust_decimal::Decimal>().ok())
                        .map(|amt| vec![format!("{amt}x{max_concurrent}")])
                        .unwrap_or_default()
                } else {
                    v2m.denominations.clone()
                };
                if ladder.is_empty() {
                    continue;
                }
                let Some((base, quote)) = m.market_id.split_once('-') else {
                    continue;
                };
                for instr in [base, quote] {
                    if seen.insert(instr.to_string()) {
                        instrument_ladders.push((instr.to_string(), ladder.clone()));
                    }
                }
            }
        }
        for (symbol, ladder) in instrument_ladders {
            let rungs: Vec<(rust_decimal::Decimal, u32)> = match split_worker::parse_splits(&ladder)
            {
                Ok(r) => r,
                Err(e) => {
                    warnings = warnings.saturating_add(1);
                    tracing::warn!("[6/6] {}: bad denominations: {:#}", symbol, e);
                    continue;
                }
            };
            if rungs.is_empty() {
                continue;
            }
            let (on_chain_id, admin) = config.resolve_instrument(&symbol);
            match atomic_split_denominations(
                config,
                &on_chain_id,
                &admin,
                &rungs,
                true,
                verbose,
                dry_run,
                force,
            )
            .await
            {
                Ok(Some(_)) if dry_run => {
                    println!("[6/6] Split for {}: {DRY_RUN_NOTHING_SUBMITTED}", symbol)
                }
                Ok(Some(update_id)) => println!(
                    "[6/6] Split committed for {} (update {})",
                    symbol, update_id
                ),
                Ok(None) => println!("[6/6] Denomination coverage OK for {}", symbol),
                Err(e) => {
                    warnings = warnings.saturating_add(1);
                    tracing::warn!("[6/6] Split for {} failed: {:#}", symbol, e);
                }
            }
        }
    }

    Ok(warnings)
}

#[cfg(test)]
mod daemon_tests {
    use super::*;
    use agent_logic::pool_impact::MarketMid;
    use std::collections::HashMap;
    use std::time::Duration;

    // A map held by a reader skips the update instead of stalling the poller
    #[tokio::test(start_paused = true)]
    async fn a_busy_mid_price_map_skips_the_update() {
        let mids = tokio::sync::RwLock::new(HashMap::new());
        let mid = || Some(MarketMid { mid: 1.0, pool_depth: None });
        let reader = mids.read().await;
        let within = Duration::from_secs(5);
        let started = tokio::time::Instant::now();
        assert_eq!(write_mid(&mids, "A-B", mid(), within).await, None);
        assert_eq!(write_mid(&mids, "A-B", None, within).await, None);
        assert!(started.elapsed() >= within * 2);
        drop(reader);
        assert_eq!(write_mid(&mids, "A-B", mid(), within).await, Some(false));
        assert_eq!(write_mid(&mids, "A-B", mid(), within).await, Some(true));
        assert_eq!(write_mid(&mids, "A-B", None, within).await, Some(true));
        assert!(mids.read().await.is_empty());
    }

    // A balance fetch never waits forever for a client another fetch holds
    #[tokio::test(start_paused = true)]
    async fn a_busy_balance_client_is_not_waited_on_forever() {
        let opts = agent_logic::transport::ChannelOpts::default();
        let channel = agent_logic::transport::endpoint("http://127.0.0.1:1", opts)
            .unwrap()
            .connect_lazy();
        let key = agent_logic::secret::Secret::seal(&mut test_keys::seed32("cloud_agent.balance_client.party")).unwrap();
        let client = DAppProviderClient::from_channel(channel, "p", "agent", &key, 3600, None, &[0u8; 32]).unwrap();
        let provider = CloudBalanceProvider { client: TokioMutex::new(client) };
        let _held = provider.client.lock().await;
        let started = tokio::time::Instant::now();
        let err = provider.fetch_balances().await.unwrap_err().to_string();
        assert!(err.contains("balance client busy"), "{err}");
        assert!(started.elapsed() >= BALANCE_CLIENT_WAIT);
    }

    fn a_mid() -> MarketMid {
        MarketMid { mid: 1.0, pool_depth: None }
    }

    fn unreachable_config() -> BaseConfig {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = "http://127.0.0.1:1".to_string();
        config
    }

    // A restarted poller starts without the mids an earlier run left behind
    #[tokio::test]
    async fn a_poller_run_starts_from_an_empty_price_map() {
        let mids = Arc::new(tokio::sync::RwLock::new(HashMap::from([("A-B".to_string(), a_mid())])));
        let shutdown = Shutdown::new();
        let run = tokio::spawn(mid_price_poller(unreachable_config(), Arc::clone(&mids), vec!["A-B".into()], shutdown.clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(mids.read().await.is_empty());
        shutdown.signal();
        tokio::time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
    }

    // A run that dies takes its mids with it; a clean shutdown leaves them
    #[tokio::test]
    async fn a_poller_run_that_dies_clears_its_mids() {
        let mids = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        let shutdown = Shutdown::new();
        let run = tokio::spawn(mid_price_poller(unreachable_config(), Arc::clone(&mids), vec!["A-B".into()], shutdown.clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        mids.write().await.insert("A-B".to_string(), a_mid());
        run.abort();
        let _ = run.await;
        assert!(mids.read().await.is_empty(), "no stale mid outlives the run");

        let run = tokio::spawn(mid_price_poller(unreachable_config(), Arc::clone(&mids), Vec::new(), shutdown.clone()));
        tokio::time::sleep(Duration::from_millis(100)).await;
        mids.write().await.insert("A-B".to_string(), a_mid());
        shutdown.signal();
        tokio::time::timeout(Duration::from_secs(5), run).await.unwrap().unwrap();
        assert_eq!(mids.read().await.len(), 1, "a clean shutdown leaves the map as it was");
    }

    #[test]
    fn the_poller_needs_a_runtime() {
        let mids = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
        assert!(spawn_mid_price_poller(unreachable_config(), mids, Vec::new(), Shutdown::new()).is_err());
    }

    // A peer that never answers the TLS handshake fails the LP stream connect
    #[tokio::test]
    async fn the_raw_channel_bounds_a_stalled_tls_handshake() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let started = std::time::Instant::now();
        let result = tokio::time::timeout(Duration::from_secs(30), create_raw_channel(&url)).await;
        assert!(matches!(result, Ok(Err(_))), "the handshake bound should end the connect");
        assert!(started.elapsed() < Duration::from_secs(20));
        drop(listener);
    }

    fn listed(
        id: &str,
        kind: &str,
        registry: Option<&str>,
    ) -> orderbook_proto::orderbook::Instrument {
        orderbook_proto::orderbook::Instrument {
            instrument_id: id.to_string(),
            instrument_type: kind.to_string(),
            symbol: id.to_string(),
            registry: registry.map(str::to_string),
            ..Default::default()
        }
    }

    /// A registry with Canton Coin and one token.
    fn registry_config() -> BaseConfig {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.dso_party = "dso::1220aa".to_string();
        config.populate_instruments_from_rpc(vec![
            listed("CC", "token", Some("dso::1220aa")),
            listed("TKN", "fiat", Some("tkn-reg::1220bb")),
        ]);
        config
    }

    fn market(id: &str, enabled: bool) -> agent_logic::config::MarketConfig {
        serde_json::from_str(&format!(r#"{{"market_id":"{id}","enabled":{enabled}}}"#)).unwrap()
    }

    fn unresolved(e: &anyhow::Error) -> bool {
        format!("{e:#}").contains(agent_logic::config::UNRESOLVED_INSTRUMENT)
    }

    // A leg the registry lacked used to give the venue an empty expected admin, which never validates
    #[test]
    fn a_market_needs_both_legs_in_the_registry() {
        let config = registry_config();
        let cc = ("Amulet".to_string(), "dso::1220aa".to_string());
        let tkn = ("TKN".to_string(), "tkn-reg::1220bb".to_string());
        let served = HashMap::from([(
            "TKN-QUOTE".to_string(),
            ("CC".to_string(), "TKN".to_string()),
        )]);
        assert_eq!(
            market_legs(&config, "TKN-QUOTE", &served).unwrap(),
            (cc.clone(), tkn.clone()),
            "server data first"
        );
        assert_eq!(
            market_legs(&config, "CC-TKN", &HashMap::new()).unwrap(),
            (cc, tkn),
            "split fallback"
        );
        for id in ["UNLISTED-CC", "CC-UNLISTED", "CC", "CC-TKN-CC"] {
            let err = market_legs(&config, id, &HashMap::new()).unwrap_err();
            assert!(unresolved(&err), "{id}: {err:#}");
        }
    }

    // Such markets used to be quoted and gridded, then refused at settlement
    #[test]
    fn enabled_markets_with_an_unresolvable_leg_are_disabled_at_startup() {
        let logs = crate::test_util::LogBuf::default();
        let _guard = logs.capture(tracing::Level::ERROR);
        let mut config = registry_config();
        config.markets = vec![
            market("CC-TKN", true),
            market("UNLISTED-CC", true),
            market("OLD-CC", false),
            market("TKN-QUOTE", true),
        ];
        let served = HashMap::from([(
            "TKN-QUOTE".to_string(),
            ("TKN".to_string(), "GONE".to_string()),
        )]);
        assert_eq!(disable_unresolvable_markets(&mut config, &served), 2);
        let enabled: Vec<&str> = config
            .enabled_markets()
            .iter()
            .map(|m| m.market_id.as_str())
            .collect();
        assert_eq!(enabled, ["CC-TKN"]);
        assert_eq!(
            logs.count("disabled for quoting and orders: unresolved-instrument"),
            2
        );
        assert_eq!(
            logs.count("OLD-CC"),
            0,
            "an entry already disabled is not checked"
        );
    }

    #[test]
    fn an_agent_fetches_only_the_holdings_it_uses() {
        use holdings_cache::HoldingsNeed;
        let mut config = registry_config();
        config.populate_instruments_from_rpc(vec![
            listed("CC", "token", Some("dso::1220aa")),
            listed("TKN", "fiat", Some("tkn-reg::1220bb")),
            listed("GOLD", "fiat", Some("gold-reg::1220cc")),
            listed("OLD", "fiat", Some("old-reg::1220dd")),
        ]);
        config.markets =
            vec![market("CC-TKN", true), market("SHINE", true), market("OLD-CC", false), market("UNLISTED-CC", true)];
        let served = HashMap::from([("SHINE".to_string(), ("GOLD".to_string(), "TKN".to_string()))]);

        config.merge_threshold = None;
        assert_eq!(agent_holdings_need(&config, false, &served), HoldingsNeed::cc(), "only to pay with");
        assert_eq!(agent_holdings_need(&config, true, &served), HoldingsNeed::default(), "to disclose any");

        config.merge_threshold = Some(5);
        let merged = ["CC", "tkn-reg::1220bb::TKN", "gold-reg::1220cc::GOLD"].map(String::from).to_vec();
        assert_eq!(
            agent_holdings_need(&config, false, &served),
            HoldingsNeed { instruments: Some(merged), blobs: false }
        );
        assert_eq!(agent_holdings_need(&config, true, &served), HoldingsNeed::default());

        assert_eq!(fill_holdings_need(true), HoldingsNeed::default(), "atomic swaps disclose their inputs");
        assert_eq!(fill_holdings_need(false), HoldingsNeed::cc());
    }

    // A ladder with no registry admin used to be keyed '::<id>'; CC takes the DSO party
    #[test]
    fn denomination_ladders_need_a_registry_admin() {
        let logs = crate::test_util::LogBuf::default();
        let _guard = logs.capture(tracing::Level::WARN);
        let mut config = BaseConfig::test_minimal().unwrap();
        config.dso_party = "dso::1220aa".to_string();
        config.populate_instruments_from_rpc(vec![
            listed("CC", "token", None),
            listed("TKN", "fiat", Some("tkn-reg::1220bb")),
        ]);
        let ladder = |spec: &str| vec![spec.to_string()];
        let ladders = HashMap::from([
            ("CC".to_string(), ladder("10x2")),
            ("TKN".to_string(), ladder("5x4")),
            ("UNLISTED".to_string(), ladder("1x1")),
        ]);
        let mut targets = split_targets_from_denominations(&config, &ladders);
        targets.sort_by(|a, b| a.instrument.key.cmp(&b.instrument.key));
        let got: Vec<(&str, bool, &str, &str, &[String])> = targets
            .iter()
            .map(|t| {
                let i = &t.instrument;
                (
                    i.key.as_str(),
                    i.is_cc,
                    i.on_chain_id.as_str(),
                    i.admin.as_str(),
                    t.denominations.as_slice(),
                )
            })
            .collect();
        let cc_ladder = ladder("10x2");
        let tkn_ladder = ladder("5x4");
        assert_eq!(
            got,
            [
                ("CC", true, "Amulet", "dso::1220aa", cc_ladder.as_slice()),
                (
                    "tkn-reg::1220bb::TKN",
                    false,
                    "TKN",
                    "tkn-reg::1220bb",
                    tkn_ladder.as_slice()
                ),
            ]
        );
        assert_eq!(
            logs.count("rfq_v2.denominations: unresolved-instrument: instrument 'UNLISTED'"),
            1
        );
        assert_eq!(logs.count("ladder ignored"), 1);
    }

    // Without RFQ V2 only Canton Coin used to be merged
    #[test]
    fn an_agent_without_ladders_merges_canton_coin_and_the_tokens_of_its_enabled_markets() {
        let mut config = registry_config();
        config.populate_instruments_from_rpc(vec![
            listed("CC", "token", Some("dso::1220aa")),
            listed("TKN", "fiat", Some("tkn-reg::1220bb")),
            listed("TKN2", "fiat", Some("tkn-reg::1220bb")),
            listed("OFF", "fiat", Some("tkn-reg::1220bb")),
        ]);
        config.markets = vec![market("CC-TKN", true), market("M-2", true), market("OFF-CC", false)];
        let served = HashMap::from([("M-2".to_string(), ("TKN2".to_string(), "TKN".to_string()))]);
        let targets = merge_targets_without_ladders(&config, &served);
        let keys: Vec<&str> = targets.iter().map(|t| t.instrument.key.as_str()).collect();
        assert_eq!(keys, ["CC", "tkn-reg::1220bb::TKN", "tkn-reg::1220bb::TKN2"]);
        assert!(targets.iter().all(|t| t.denominations.is_empty() && t.instrument.is_cc == (t.instrument.key == "CC")));
    }

    // With every v2 market skipped, setup fails and counts what it skipped
    #[tokio::test]
    async fn rfq_v2_setup_skips_a_market_with_an_unresolvable_leg() {
        let mut config = registry_config();
        config.liquidity_provider =
            Some(serde_json::from_str(r#"{"name":"LP test","rfq_v2":{"enabled":true}}"#).unwrap());
        config.markets = vec![serde_json::from_str(
            r#"{"market_id":"UNLISTED-CC","rfq":{"min_quantity":"1","max_quantity":"10","v2":{"enabled":true}}}"#,
        )
        .unwrap()];
        let v2cfg = config
            .liquidity_provider
            .as_ref()
            .and_then(|lp| lp.rfq_v2.clone())
            .unwrap();
        let quote_key = agent_logic::config::AtomicQuoteKey::from_scalar_hex(
            &atomic_quote::gen_keypair().unwrap().priv_scalar_hex,
        )
        .unwrap();
        let handler = Arc::new(rfq_handler::RfqHandler::new(&config).unwrap());
        let lm = agent_logic::liquidity::LiquidityManager::new(5.0, 1.1, 4.0, 12.0, 1.0);
        let served = HashMap::new();
        let setup = setup_rfq_v2(
            &config,
            &v2cfg,
            &quote_key,
            &served,
            handler,
            HoldingsCache::new(true),
            lm,
            None,
            true,
            None,
            Shutdown::new(),
        );
        let Err(err) = tokio::time::timeout(Duration::from_secs(5), setup)
            .await
            .unwrap()
        else {
            panic!("setup must fail with no usable v2 market")
        };
        let text = format!("{err:#}");
        assert!(
            text.contains("with both instruments in the registry (1 skipped)"),
            "{text}"
        );
    }

    #[test]
    fn a_remote_signer_s_agent_names_each_fee_party_left_unpinned() {
        let mut config = BaseConfig::test_minimal().unwrap();
        assert_eq!(unpinned_fee_parties(&config), ["PARTY_FEE", "PARTY_PREPAID_TRAFFIC", "PARTY_TRAFFIC_FEE"]);
        config.party_fee = Some("fee::1220aa".into());
        config.party_traffic_fee = Some("traffic::1220bb".into());
        assert_eq!(unpinned_fee_parties(&config), ["PARTY_PREPAID_TRAFFIC"]);
        config.party_prepaid_traffic = Some("prepaid::1220cc".into());
        assert!(unpinned_fee_parties(&config).is_empty());
        // A local key needs none of them to start.
        let config = BaseConfig::test_minimal().unwrap();
        agent_preflight(&config, true).unwrap();
    }

    #[test]
    fn the_agent_preflight_refuses_modes_that_would_quote_nothing() {
        let mut config = BaseConfig::test_minimal().unwrap();
        agent_preflight(&config, true).unwrap();
        config.rfq_v2_only = true;
        let err = agent_preflight(&config, true).unwrap_err().to_string();
        assert!(
            err.contains("--orders-only conflicts with rfq_v2_only"),
            "{err}"
        );
        let err = agent_preflight(&config, false).unwrap_err().to_string();
        assert!(err.contains("the RFQ V2 stack is not active"), "{err}");
    }

    // An embedder that skips the CLI's registry load used to run on an empty registry
    #[tokio::test]
    async fn the_daemon_refuses_an_unusable_registry_before_any_connection() {
        let ledger = crate::test_util::FakeLedger::start(crate::test_util::Fake::Answer).await;
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = ledger.url.clone();
        let run = run_cloud_agent(
            config, false, false, true, false, false, false, false, false, None, None, None,
        );
        let err = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap_err();
        let text = format!("{err:#}");
        assert!(
            text.contains(
                "refusing to start: the instrument registry cannot back settlement verification"
            ),
            "{text}"
        );
        assert!(
            text.contains("orderbook-rpc listed no instruments"),
            "{text}"
        );
        assert_eq!(ledger.connections(), 0);
        ledger.stop().await;
    }

    // A dry-run agent still placed real orders and preconfirmed real matches
    #[tokio::test]
    async fn the_agent_refuses_a_dry_run_before_any_connection() {
        let ledger = crate::test_util::FakeLedger::start(crate::test_util::Fake::Answer).await;
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = ledger.url.clone();
        let run = run_cloud_agent(
            config, false, false, true, false, false, true, false, false, None, None, None,
        );
        let err = tokio::time::timeout(Duration::from_secs(5), run)
            .await
            .unwrap()
            .unwrap_err();
        assert_eq!(err.to_string(), AGENT_DRY_RUN_REFUSAL);
        assert_eq!(ledger.connections(), 0);
        ledger.stop().await;
    }

    // A dry run printed its success line with an empty update id, as if it had submitted
    #[test]
    fn a_dry_run_says_it_submitted_nothing() {
        let done = |id: &str| format!("Issued 1 tickets, update id: {id}");
        assert_eq!(submitted_line(true, "", done), DRY_RUN_NOTHING_SUBMITTED);
        assert_eq!(
            submitted_line(false, "1220ab", done),
            "Issued 1 tickets, update id: 1220ab"
        );
    }

    // Venue creation used to report an unpopulated registry when it only lacked the instrument
    #[test]
    fn a_venue_pair_needs_both_legs_in_the_registry() {
        let config = registry_config();
        assert_eq!(
            atomic_resolve_market_pair(&config, "CC-TKN").unwrap(),
            (
                ("Amulet".to_string(), "dso::1220aa".to_string()),
                ("TKN".to_string(), "tkn-reg::1220bb".to_string())
            )
        );
        for id in ["UNLISTED-CC", "CC-UNLISTED"] {
            let err = format!("{:#}", atomic_resolve_market_pair(&config, id).unwrap_err());
            let expected =
                format!("cannot resolve instrument admins for market {id}: unresolved-instrument");
            assert!(err.starts_with(&expected), "{err}");
        }
        let err = atomic_resolve_market_pair(&config, "CCTKN")
            .unwrap_err()
            .to_string();
        assert!(err.contains("must have the form BASE-QUOTE"), "{err}");
    }

    #[tokio::test]
    async fn a_split_of_an_unresolvable_leg_is_refused_before_any_call() {
        let ledger = crate::test_util::FakeLedger::start(crate::test_util::Fake::Answer).await;
        let mut config = registry_config();
        config.orderbook_grpc_url = ledger.url.clone();
        let split = |market: &str| AtomicCommands::Split {
            market: market.to_string(),
            instrument: "base".to_string(),
            splits: "1x1".to_string(),
        };
        let err = run_atomic(
            config.clone(),
            split("UNLISTED-CC"),
            false,
            false,
            false,
            false,
            None,
        )
        .await
        .unwrap_err();
        assert!(unresolved(&err), "{err:#}");
        assert_eq!(ledger.connections(), 0, "refused before connecting");
        let run = run_atomic(config, split("TKN-CC"), false, false, false, false, None);
        let _ = tokio::time::timeout(Duration::from_secs(30), run)
            .await
            .expect("the split is bounded");
        assert!(
            ledger.connections() > 0,
            "a resolvable leg goes on to the ledger"
        );
        ledger.stop().await;
    }
}

#[cfg(test)]
mod onboard_key_tests {
    use super::*;
    use agent_logic::secret::Zeroizing;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    fn scratch_env(content: Option<&str>) -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "cloud-agent-onboard-key-{}-{n}.env",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        if let Some(c) = content {
            std::fs::write(&path, c).unwrap();
        }
        path
    }

    fn keypair() -> (Zeroizing<String>, String) {
        agent_logic::sign::generate_keypair().unwrap()
    }

    /// Chooses the key and records it, as `onboard` does.
    fn prepare_onboard_key(
        env_file: &std::path::Path,
        party: Option<&str>,
        supplied: Option<&Zeroizing<String>>,
        rpc: &str,
        key_spec: Option<PartyKeySpec>,
    ) -> Result<OnboardKey> {
        let key = choose_onboard_key(env_file, party, supplied, key_spec)?;
        key.record(env_file, rpc)?;
        Ok(key)
    }

    fn p384_keypair() -> (Zeroizing<String>, String) {
        agent_logic::sign::generate_p384_keypair().unwrap()
    }

    const POLL: OnboardPolling = OnboardPolling {
        interval: std::time::Duration::from_secs(1),
        limit: std::time::Duration::from_secs(60),
    };

    // Onboarding used to copy the env file into the environment while the runtime ran
    #[test]
    fn onboarding_reads_the_env_file_without_changing_the_environment() {
        let probe = format!("CLOUD_AGENT_ONBOARD_PROBE_{}", std::process::id());
        let (key, ledger_pub) = keypair();
        let path = scratch_env(Some(&format!(
            "{probe}=from-file\nPARTY_AGENT=party::file\nNODE_NAME=node-file\nLEDGER_SERVICE_PUBLIC_KEY={ledger_pub}\n"
        )));
        let no_env = |_: &str| None;
        let (cfg, vars) = onboard_env(&path, &no_env, None, Some(&key)).unwrap();
        assert!(std::env::var_os(&probe).is_none(), "the process environment is unchanged");
        assert_eq!((cfg.party_id.as_str(), cfg.node_name.as_str(), cfg.role.as_str()), ("party::file", "node-file", "agent"));
        assert_eq!(cfg.ledger_service_public_key, agent_logic::config::decode_public_key(&ledger_pub).unwrap());
        assert_eq!(vars.get_with(&probe, &no_env).as_deref(), Some("from-file"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn onboarding_prefers_a_set_variable_then_the_first_file_line() {
        let (key, ledger_pub) = keypair();
        let path = scratch_env(Some(&format!(
            "PARTY_AGENT=party::file\nNODE_NAME=node-first\nNODE_NAME=node-second\n\
             LEDGER_SERVICE_PUBLIC_KEY={ledger_pub}\nMIN_PREPAID_TRAFFIC_BALANCE_CC=5\n"
        )));
        let process = |name: &str| (name == "PARTY_AGENT").then(|| std::ffi::OsString::from("party::env"));
        let (cfg, vars) = onboard_env(&path, &process, None, Some(&key)).unwrap();
        assert_eq!(cfg.party_id, "party::env");
        assert_eq!(cfg.node_name, "node-first");
        assert_eq!(vars.get_with("MIN_PREPAID_TRAFFIC_BALANCE_CC", &process).as_deref(), Some("5"));
        let (cfg, _) = onboard_env(&path, &process, Some("party::flag"), Some(&key)).unwrap();
        assert_eq!(cfg.party_id, "party::flag", "the override wins over both");
        let _ = std::fs::remove_file(&path);

        let missing = scratch_env(None);
        let Err(err) = onboard_env(&missing, &|_| None, None, Some(&key)) else {
            panic!("no party anywhere must be an error");
        };
        assert!(format!("{err:#}").contains("PARTY_AGENT env var is required"), "{err:#}");
    }

    fn advertised(token_name: &str, registry: &str, operator: &str) -> FaucetInstrument {
        FaucetInstrument {
            token_name: token_name.to_string(),
            registry: registry.to_string(),
            operator: operator.to_string(),
            default_amount: String::new(),
        }
    }

    fn held(admin: &str, operator: &str, allowances: &[&str]) -> PreapprovalInfo {
        PreapprovalInfo {
            contract_id: "cid".to_string(),
            operator: operator.to_string(),
            receiver: "me".to_string(),
            instrument_admin: admin.to_string(),
            instrument_allowances: allowances
                .iter()
                .map(|id| orderbook_proto::ledger::InstrumentAllowance { id: id.to_string() })
                .collect(),
        }
    }

    #[test]
    fn test_shared_registry_yields_one_target() {
        let (targets, warnings) = preapproval_targets(
            &[],
            &[
                advertised("USD8", "reg-a", "op"),
                advertised("USX", "reg-a", "op"),
                advertised("CBTC", "reg-b", "op"),
            ],
            "dso",
            "me",
        );
        assert_eq!(targets.len(), 2);
        assert_eq!(targets[0].admin, "reg-a");
        assert_eq!(targets[0].labels, vec!["USD8", "USX"]);
        assert_eq!(targets[1].admin, "reg-b");
        assert!(warnings.is_empty(), "got: {warnings:?}");
    }

    #[test]
    fn test_amulet_label_is_skipped_without_a_known_dso() {
        // dso_party empty, so only the token_name clause can do the skipping.
        let (targets, warnings) = preapproval_targets(
            &[],
            &[
                advertised("Amulet", "dso", "featured"),
                advertised("CBTC", "reg-b", "op"),
            ],
            "",
            "me",
        );
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].admin, "reg-b");
        assert!(warnings.is_empty(), "got: {warnings:?}");
    }

    #[test]
    fn test_dso_registry_is_skipped_under_any_label() {
        // Labelled "CC", so only the dso_party clause can do the skipping.
        let (targets, warnings) = preapproval_targets(
            &[],
            &[
                advertised("CC", "dso", "op"),
                advertised("CBTC", "reg-b", "op"),
            ],
            "dso",
            "me",
        );
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].admin, "reg-b");
        assert!(warnings.is_empty(), "got: {warnings:?}");
    }

    #[test]
    fn test_another_partys_preapproval_is_not_coverage() {
        let mut theirs = held("reg-a", "op", &[]);
        theirs.receiver = "someone-else".to_string();
        let (targets, _) = preapproval_targets(
            &[theirs],
            &[advertised("USD8", "reg-a", "op")],
            "dso",
            "me",
        );
        assert_eq!(targets.len(), 1, "another party's preapproval must not count");
    }

    #[test]
    fn test_operator_for_registry_rejects_blank_and_unknown() {
        let list = [
            advertised("USD8", "reg-a", "op"),
            advertised("Blank", "reg-blank", ""),
        ];
        assert_eq!(operator_for_registry(&list, "reg-a").unwrap(), "op");

        let err = format!("{:#}", operator_for_registry(&list, "reg-missing").unwrap_err());
        assert!(err.contains("reg-missing"), "got: {err}");
        assert!(err.contains("reg-a"), "lists what is available: {err}");

        assert!(
            operator_for_registry(&list, "reg-blank").is_err(),
            "a blank operator is not usable"
        );
    }

    #[test]
    fn test_cc_renewal_margin_is_thirty_days() {
        let now = agent_logic::clock::now_utc();
        assert_eq!(cc_renewal_deadline(now) - now, time::Duration::days(30));
    }

    #[test]
    fn test_expires_at_is_read_from_string_and_number_arguments() {
        use orderbook_proto::ledger::ActiveContractInfo;
        let field = |kind| {
            let mut fields = std::collections::BTreeMap::new();
            fields.insert(
                "expiresAt".to_string(),
                prost_types::Value { kind: Some(kind) },
            );
            ActiveContractInfo {
                template_id: "#splice-amulet:Splice.AmuletRules:TransferPreapproval".to_string(),
                create_arguments: Some(prost_types::Struct { fields }),
                ..Default::default()
            }
        };

        let as_string = field(prost_types::value::Kind::StringValue(
            "2030-01-01T00:00:00Z".to_string(),
        ));
        assert_eq!(
            struct_field_string(&as_string, "expiresAt").as_deref(),
            Some("2030-01-01T00:00:00Z")
        );
        assert_eq!(struct_field_string(&as_string, "missing"), None);

        let micros = 1_893_456_000_000_000i64;
        let as_number = field(prost_types::value::Kind::NumberValue(micros as f64));
        let read = struct_field_string(&as_number, "expiresAt").expect("number field");
        assert_eq!(read, micros.to_string());
        assert_eq!(
            parse_daml_timestamp(&read),
            time::OffsetDateTime::from_unix_timestamp_nanos(i128::from(micros) * 1_000).ok()
        );

        assert_eq!(
            struct_field_string(&ActiveContractInfo::default(), "expiresAt"),
            None
        );
    }

    #[test]
    fn test_incomplete_entries_are_skipped_with_warnings() {
        let (targets, warnings) = preapproval_targets(
            &[],
            &[
                advertised("NoRegistry", "", "op"),
                advertised("NoOperator", "reg-b", ""),
            ],
            "dso",
            "me",
        );
        assert!(targets.is_empty());
        assert_eq!(warnings.len(), 2);
        assert!(warnings[0].contains("no registry"));
        assert!(warnings[1].contains("no operator"));
    }

    #[test]
    fn test_unscoped_preapproval_counts_as_coverage() {
        let (targets, warnings) = preapproval_targets(
            &[held("reg-a", "op", &[])],
            &[advertised("USD8", "reg-a", "op")],
            "dso",
            "me",
        );
        assert!(targets.is_empty());
        assert!(warnings.is_empty(), "got: {warnings:?}");
    }

    #[test]
    fn test_scoped_preapproval_does_not_count_as_coverage() {
        let (targets, warnings) = preapproval_targets(
            &[held("reg-a", "op", &["USD8"])],
            &[advertised("USD8", "reg-a", "op")],
            "dso",
            "me",
        );
        assert_eq!(targets.len(), 1);
        assert!(warnings.iter().any(|w| w.contains("only for specific")));
    }

    #[test]
    fn test_operator_mismatch_warns_and_leaves_coverage() {
        let (targets, warnings) = preapproval_targets(
            &[held("reg-a", "old-op", &[])],
            &[advertised("USD8", "reg-a", "new-op")],
            "dso",
            "me",
        );
        assert!(targets.is_empty());
        assert!(warnings.iter().any(|w| w.contains("old-op")));
    }

    #[test]
    fn test_conflicting_advertised_operators_warn() {
        let (targets, warnings) = preapproval_targets(
            &[],
            &[
                advertised("USD8", "reg-a", "op1"),
                advertised("USX", "reg-a", "op2"),
            ],
            "dso",
            "me",
        );
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].operator, "op1");
        assert!(warnings.iter().any(|w| w.contains("two operators")));
    }

    #[test]
    fn test_cc_coverage_classification() {
        let now = agent_logic::clock::now_utc();
        let deadline = now + time::Duration::days(30);
        let accepted = "#splice-amulet:Splice.AmuletRules:TransferPreapproval".to_string();
        let proposal =
            "#splice-wallet:Splice.Wallet.TransferPreapproval:TransferPreapprovalProposal"
                .to_string();
        let far = agent_logic::clock::format_rfc3339(now + time::Duration::days(365));
        let soon = agent_logic::clock::format_rfc3339(now + time::Duration::days(2));

        assert_eq!(
            classify_cc_coverage(&[(accepted.clone(), Some(far.clone()))], deadline),
            CcCoverage::Active
        );
        // Expiring inside the margin is renewed, not treated as coverage.
        assert_eq!(
            classify_cc_coverage(&[(accepted.clone(), Some(soon))], deadline),
            CcCoverage::Missing
        );
        assert_eq!(
            classify_cc_coverage(&[(accepted.clone(), None)], deadline),
            CcCoverage::Missing
        );
        assert_eq!(
            classify_cc_coverage(&[(proposal.clone(), None)], deadline),
            CcCoverage::ProposalPending
        );
        // A live accepted contract wins over a stale proposal.
        assert_eq!(
            classify_cc_coverage(
                &[(proposal, None), (accepted.clone(), Some(far))],
                deadline
            ),
            CcCoverage::Active
        );
        assert_eq!(classify_cc_coverage(&[], deadline), CcCoverage::Missing);

        // Microsecond timestamps parse too.
        let micros = ((now + time::Duration::days(365)).unix_timestamp_nanos() / 1_000).to_string();
        assert_eq!(
            classify_cc_coverage(&[(accepted, Some(micros))], deadline),
            CcCoverage::Active
        );
    }

    #[test]
    fn a_failed_cc_preapproval_is_reported_apart_from_the_cip56_ones() {
        let cc = preapproval_failure_text(Some("creation failed"), &[]).unwrap();
        assert!(cc.contains("the CC (Splice) preapproval failed (creation failed)"), "{cc}");
        assert!(cc.contains("re-run `onboard`") && !cc.contains("CIP-56"), "{cc}");
        let admins = vec!["reg::1220aa".to_string()];
        let cip56 = preapproval_failure_text(None, &admins).unwrap();
        assert!(cip56.contains("1 CIP-56 preapproval(s) failed") && cip56.ends_with("for: reg::1220aa"), "{cip56}");
        assert!(!cip56.contains("CC (Splice)"), "{cip56}");
        let both = preapproval_failure_text(Some("creation failed"), &admins).unwrap();
        assert!(both.starts_with("onboarding finished, but the CC (Splice)") && both.contains("; and 1 CIP-56"), "{both}");
        assert_eq!(preapproval_failure_text(None, &[]), None);
    }

    #[test]
    fn test_read_env_value_strips_quotes() {
        let env = scratch_env(Some(
            "PLAIN=v\nDQ=\"v\"\nSQ='v'\nSPACED=  \"v\"  \nINNER=a\"b\n",
        ));
        for key in ["PLAIN", "DQ", "SQ", "SPACED"] {
            assert_eq!(read_env_value(&env, key).as_deref(), Some("v"), "key {key}");
        }
        // Only a matched surrounding pair is stripped.
        assert_eq!(read_env_value(&env, "INNER").as_deref(), Some("a\"b"));
        assert_eq!(read_env_value(&env, "MISSING"), None);
    }

    #[test]
    fn test_recorded_identity_without_key_is_refused() {
        let env = scratch_env(Some("PARTY_AGENT=p::1220ee\n"));
        let err = prepare_onboard_key(&env, None, None, "http://rpc", None)
            .err()
            .unwrap();
        assert!(err.to_string().contains("already records an identity"));
        assert!(!std::fs::read_to_string(&env).unwrap().contains("PARTY_AGENT_PRIVATE_KEY"));
        // A --party with no key is refused before anything is written.
        let fresh = scratch_env(None);
        let err = prepare_onboard_key(&fresh, Some("p::1220ee"), None, "http://rpc", None)
            .err()
            .unwrap();
        assert!(
            err.to_string().contains("needs that party's private key"),
            "{err:#}"
        );
        assert!(!fresh.exists());
    }

    #[test]
    fn test_supplied_key_must_match_recorded_public_key() {
        let (_, pub1) = keypair();
        let (k2, _) = keypair();
        let env = scratch_env(Some(&format!("PARTY_AGENT_PUBLIC_KEY={pub1}\n")));
        let before = std::fs::read(&env).unwrap();
        let err = prepare_onboard_key(&env, None, Some(&k2), "http://rpc", None)
            .err()
            .unwrap();
        assert!(err.to_string().contains("does not match"));
        assert_eq!(std::fs::read(&env).unwrap(), before);
    }

    // The recorded key and the supplied one are compared as keys, whatever the spelling
    #[test]
    fn a_supplied_p384_key_against_a_recorded_ed25519_public_key_is_refused() {
        let (_, ed_pub) = keypair();
        let (p384_key, p384_pub) = p384_keypair();
        let env = scratch_env(Some(&format!("PARTY_AGENT_PUBLIC_KEY={ed_pub}\n")));
        let before = std::fs::read(&env).unwrap();
        let err = prepare_onboard_key(&env, None, Some(&p384_key), "http://rpc", None)
            .err()
            .unwrap();
        assert!(
            err.to_string()
                .contains("does not match PARTY_AGENT_PUBLIC_KEY"),
            "{err:#}"
        );
        assert_eq!(std::fs::read(&env).unwrap(), before, ".env is unchanged");
        let quoted = scratch_env(Some(&format!("PARTY_AGENT_PUBLIC_KEY=\" {p384_pub} \"\n")));
        let key = prepare_onboard_key(&quoted, None, Some(&p384_key), "http://rpc", None).unwrap();
        assert_eq!(key.public_key_b58, p384_pub);
    }

    #[test]
    fn test_supplied_key_rejects_stale_different_env_key() {
        let (k1, _) = keypair();
        let (k2, _) = keypair();
        let env = scratch_env(Some(&format!("PARTY_AGENT_PRIVATE_KEY={}\n", *k1)));
        let err = prepare_onboard_key(&env, None, Some(&k2), "http://rpc", None)
            .err()
            .unwrap();
        assert!(err.to_string().contains("different PARTY_AGENT_PRIVATE_KEY"));
        // The same key in another spelling (the 32-byte seed) is the same key.
        let seed = bs58::decode(&*k1).into_vec().unwrap();
        let k1_seed = Zeroizing::new(bs58::encode(seed.get(..32).unwrap()).into_string());
        assert!(prepare_onboard_key(&env, None, Some(&k1_seed), "http://rpc", None).is_ok());
    }

    #[test]
    fn test_supplied_key_is_not_written() {
        let (k1, pub1) = keypair();
        let env = scratch_env(None);
        let key = prepare_onboard_key(&env, None, Some(&k1), "http://rpc", None).unwrap();
        assert_eq!(key.public_key_b58, pub1);
        assert_eq!(&*key.private_key, &*k1);
        assert_ne!(key.source, KeySource::Generated);
        let content = std::fs::read_to_string(&env).unwrap();
        assert!(!content.contains("PARTY_AGENT_PRIVATE_KEY"));
        assert!(content.contains(&format!("PARTY_AGENT_PUBLIC_KEY={pub1}")));
    }

    #[test]
    fn test_env_key_is_reused() {
        let (k1, pub1) = keypair();
        let env = scratch_env(Some(&format!("PARTY_AGENT_PRIVATE_KEY={}\n", *k1)));
        let key = prepare_onboard_key(&env, None, None, "http://rpc", None).unwrap();
        assert_eq!(key.public_key_b58, pub1);
        assert_eq!(&*key.private_key, &*k1);
        assert_ne!(key.source, KeySource::Generated);
        let content = std::fs::read_to_string(&env).unwrap();
        assert_eq!(content.matches("PARTY_AGENT_PRIVATE_KEY=").count(), 1);
        assert!(content.contains(&format!("PARTY_AGENT_PUBLIC_KEY={pub1}")));
    }

    #[test]
    fn an_env_key_with_another_recorded_public_key_is_refused_before_any_write() {
        let (k1, _) = keypair();
        let (_, pub2) = keypair();
        let env = scratch_env(Some(&format!(
            "PARTY_AGENT_PRIVATE_KEY={}\nPARTY_AGENT_PUBLIC_KEY={pub2}\n",
            *k1
        )));
        let before = std::fs::read(&env).unwrap();
        let err = prepare_onboard_key(&env, None, None, "http://rpc", None)
            .err()
            .unwrap();
        assert!(
            err.to_string()
                .contains("PARTY_AGENT_PRIVATE_KEY does not match PARTY_AGENT_PUBLIC_KEY"),
            "{err:#}"
        );
        assert_eq!(std::fs::read(&env).unwrap(), before);
    }

    // The way back to an Ed25519 key names a fresh env file
    #[test]
    fn a_p384_key_in_the_env_file_with_an_ed25519_request_says_how_to_start_over() {
        let (k1, _) = p384_keypair();
        let env = scratch_env(Some(&format!("PARTY_AGENT_PRIVATE_KEY={}\n", *k1)));
        let before = std::fs::read(&env).unwrap();
        let err = prepare_onboard_key(&env, None, None, "http://rpc", Some(PartyKeySpec::Ed25519))
            .err()
            .unwrap();
        let text = err.to_string();
        assert!(
            text.contains("--key-spec ed25519 conflicts with the existing p384 private key"),
            "{text}"
        );
        assert!(
            text.contains("may be removed"),
            "no PARTY_AGENT is recorded: {text}"
        );
        assert!(
            text.contains("keep a copy of")
                && text.contains("--key-spec ed25519 --env-file <new file>"),
            "{text}"
        );
        assert!(text.contains("a new invite may be needed"), "{text}");
        assert_eq!(std::fs::read(&env).unwrap(), before, ".env is unchanged");
        let party = party_of(
            &bs58::encode(
                agent_logic::signer::AgentSigner::from_private_key(&k1)
                    .unwrap()
                    .public_key(),
            )
            .into_string(),
        );
        let onboarded = scratch_env(Some(&format!(
            "PARTY_AGENT={party}\nPARTY_AGENT_PRIVATE_KEY={}\n",
            *k1
        )));
        let err = prepare_onboard_key(
            &onboarded,
            None,
            None,
            "http://rpc",
            Some(PartyKeySpec::Ed25519),
        )
        .err()
        .unwrap();
        assert!(
            !err.to_string().contains("may be removed") && err.to_string().contains("--env-file"),
            "{err}"
        );
    }

    #[test]
    fn a_generated_key_defaults_to_ed25519_and_leaves_the_env_file_private() {
        for (spec, public_len) in [
            (None, 32),
            (Some(PartyKeySpec::Ed25519), 32),
            (Some(PartyKeySpec::EcP384), 120),
        ] {
            let env = scratch_env(Some("A=1\n"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&env, std::fs::Permissions::from_mode(0o644)).unwrap();
            }
            let key = prepare_onboard_key(&env, None, None, "http://rpc", spec).unwrap();
            assert_eq!(key.source, KeySource::Generated);
            let signer =
                agent_logic::signer::AgentSigner::from_private_key(&key.private_key).unwrap();
            assert_eq!(signer.key_spec(), spec.unwrap_or(PartyKeySpec::Ed25519));
            assert_eq!(signer.public_key().as_bytes().len(), public_len);
            assert_eq!(read_env_value(&env, "A").as_deref(), Some("1"));
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                assert_eq!(
                    std::fs::metadata(&env).unwrap().permissions().mode() & 0o777,
                    0o600
                );
            }
        }
    }

    // A refused new P-384 key is set aside so a rerun can generate an Ed25519 key
    #[test]
    fn a_refused_new_p384_key_is_commented_out() {
        for code in [
            tonic::Code::Unauthenticated,
            tonic::Code::InvalidArgument,
            tonic::Code::Unimplemented,
        ] {
            assert!(refuses_new_key(PartyKeySpec::EcP384, code), "{code:?}");
            assert!(!refuses_new_key(PartyKeySpec::Ed25519, code), "{code:?}");
        }
        for code in [
            tonic::Code::Unavailable,
            tonic::Code::PermissionDenied,
            tonic::Code::Internal,
            tonic::Code::Unknown,
        ] {
            assert!(!refuses_new_key(PartyKeySpec::EcP384, code), "{code:?}");
        }
        let env = scratch_env(Some("ORDERBOOK_GRPC_URL=http://rpc\n"));
        let key = prepare_onboard_key(&env, None, None, "http://rpc", Some(PartyKeySpec::EcP384))
            .unwrap();
        let err = set_aside_refused_key(
            &env,
            &tonic::Status::unauthenticated("Invalid signature public key"),
        )
        .to_string();
        assert!(
            err.contains("does not accept this agent key spec yet; rerun with --key-spec ed25519"),
            "{err}"
        );
        assert!(err.contains("--env-file <new file>"), "{err}");
        let content = std::fs::read_to_string(&env).unwrap();
        assert!(content.contains(&format!("# PARTY_AGENT_PRIVATE_KEY={}", *key.private_key)));
        assert!(content.contains(&format!("# PARTY_AGENT_PUBLIC_KEY={}", key.public_key_b58)));
        assert_eq!(read_env_value(&env, "PARTY_AGENT_PRIVATE_KEY"), None);
        assert_eq!(
            read_env_value(&env, "ORDERBOOK_GRPC_URL").as_deref(),
            Some("http://rpc")
        );
        let rerun =
            prepare_onboard_key(&env, None, None, "http://rpc", Some(PartyKeySpec::Ed25519))
                .unwrap();
        assert_eq!(rerun.source, KeySource::Generated);
        assert_eq!(
            agent_logic::signer::AgentSigner::from_private_key(&rerun.private_key)
                .unwrap()
                .key_spec(),
            PartyKeySpec::Ed25519
        );
    }

    #[test]
    fn the_registered_key_spec_is_checked_before_signing() {
        let (ed, p384, mldsa65) = (
            ProtoPartyKeySpec::Ed25519 as i32,
            ProtoPartyKeySpec::EcP384 as i32,
            ProtoPartyKeySpec::MlDsa65 as i32,
        );
        assert!(
            check_registered_key_spec(ProtoPartyKeySpec::Unspecified as i32, PartyKeySpec::Ed25519)
                .is_ok()
        );
        assert!(
            check_registered_key_spec(ProtoPartyKeySpec::Unspecified as i32, PartyKeySpec::EcP384)
                .is_ok()
        );
        assert!(
            check_registered_key_spec(ProtoPartyKeySpec::Unspecified as i32, PartyKeySpec::MlDsa65)
                .is_ok()
        );
        assert!(check_registered_key_spec(ed, PartyKeySpec::Ed25519).is_ok());
        assert!(check_registered_key_spec(p384, PartyKeySpec::EcP384).is_ok());
        assert!(check_registered_key_spec(mldsa65, PartyKeySpec::MlDsa65).is_ok());
        let err = check_registered_key_spec(p384, PartyKeySpec::Ed25519)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("PARTY_KEY_SPEC_EC_P384") && err.contains("nothing was signed"),
            "{err}"
        );
        let ml_err = check_registered_key_spec(mldsa65, PartyKeySpec::Ed25519)
            .unwrap_err()
            .to_string();
        assert!(
            ml_err.contains("PARTY_KEY_SPEC_ML_DSA_65") && ml_err.contains("nothing was signed"),
            "{ml_err}"
        );
        assert!(check_registered_key_spec(ed, PartyKeySpec::EcP384).is_err());
        assert!(
            check_registered_key_spec(99, PartyKeySpec::Ed25519)
                .unwrap_err()
                .to_string()
                .contains(" 99,")
        );
    }

    // PARTY_AGENT_PUBLIC_KEY is Base58, for both key types
    #[test]
    fn info_party_reads_a_base58_public_key_of_either_type() {
        let mut short = 0;
        // About one key in eighteen has a 43-character Base58 form: keys are drawn until one has.
        for i in 0..4096u32 {
            if i >= 256 && short > 0 {
                break;
            }
            let seed = test_keys::seed32(format!("cloud_agent.info_party.key_{i}"));
            let signer = agent_logic::signer::AgentSigner::from_private_key(
                &bs58::encode(seed).into_string(),
            )
            .unwrap();
            let b58 = bs58::encode(signer.public_key().as_bytes()).into_string();
            short += usize::from(b58.len() == 43);
            let expected = hex::encode(signer.public_key().as_bytes());
            assert_eq!(public_key_hex_from_base58(&b58).unwrap(), expected, "{b58}");
            assert_eq!(
                public_key_hex_from_base58(&format!(" {b58}\n")).unwrap(),
                expected
            );
        }
        assert!(short > 0, "some keys have 43-character Base58");
        let spki = test_keys::p384::spki_der("cloud_agent.info_party.p384");
        let (spki_b58, spki_hex) = (bs58::encode(&spki).into_string(), hex::encode(&spki));
        assert_eq!(public_key_hex_from_base58(&spki_b58).unwrap(), spki_hex);
        assert_eq!(spki_hex.len(), 240);
        let err = public_key_hex_from_base58("not-base58!").unwrap_err();
        assert!(
            format!("{err:#}").starts_with("PARTY_AGENT_PUBLIC_KEY"),
            "{err:#}"
        );
    }

    /// A party id in the namespace of the key `pub_b58`.
    fn party_of(pub_b58: &str) -> String {
        let key = message_signing::PartyPublicKey::from_base58(pub_b58).unwrap();
        format!(
            "agent::{}",
            agent_logic::config::key_namespace(key.as_bytes())
        )
    }

    // The party the server reports is recorded only when it belongs to the key
    #[test]
    fn onboarding_refuses_a_server_party_that_does_not_match_the_key() {
        let (_, pub1) = keypair();
        let (_, pub2) = keypair();
        let key = agent_logic::config::decode_public_key(&pub1).unwrap();
        let env = scratch_env(Some("ORDERBOOK_GRPC_URL=http://rpc\nPARTY_AGENT_PUBLIC_KEY=x\n"));
        let before = std::fs::read(&env).unwrap();
        for wrong in [party_of(&pub2), "agent::no-namespace".to_string()] {
            let err = record_server_party(&env, Some(wrong), &key, "none").unwrap_err();
            assert!(format!("{err:#}").contains("refusing to record PARTY_AGENT"), "{err:#}");
            assert_eq!(std::fs::read(&env).unwrap(), before, ".env is unchanged");
        }
        let err = record_server_party(&env, Some(String::new()), &key, "no party_id was provided").unwrap_err();
        assert_eq!(err.to_string(), "no party_id was provided");
        assert_eq!(std::fs::read(&env).unwrap(), before);

        let own = party_of(&pub1);
        assert_eq!(record_server_party(&env, Some(own.clone()), &key, "none").unwrap(), own);
        assert_eq!(read_env_value(&env, "PARTY_AGENT"), Some(own));
    }

    // The --party flag and a PARTY_AGENT already in .env are checked before the RPC is contacted
    #[tokio::test]
    async fn onboarding_checks_the_party_flag_and_the_env_party() {
        let (k1, _) = keypair();
        let (_, pub2) = keypair();
        let rpc = OnboardTarget::resolve(None, Some("http://127.0.0.1:1".to_string())).unwrap();
        let env = scratch_env(None);
        let err = run_onboard(rpc.clone(), Some(party_of(&pub2)), Some(k1.clone()), None, false, "AGT-x".into(), "n".into(), None, env.clone(), env.with_extension("toml"), POLL, UsdcxOnboarding::default())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("refusing to record PARTY_AGENT"), "{err:#}");
        assert!(!env.exists(), "nothing is written before the identity checks");

        let content = format!("PARTY_AGENT={}\nPARTY_AGENT_PRIVATE_KEY={}\n", party_of(&pub2), *k1);
        let env = scratch_env(Some(&content));
        let err = run_onboard(rpc, None, None, None, false, "AGT-x".into(), "n".into(), None, env.clone(), env.with_extension("toml"), POLL, UsdcxOnboarding::default())
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("does not belong to this key"), "{err:#}");
        assert_eq!(std::fs::read_to_string(&env).unwrap(), content, "left as it was");
    }

    // The agent config goes to the path given, which may lie outside the env file's folder
    #[test]
    fn the_agent_config_is_written_at_the_path_given() {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("cloud-agent-onboard-toml-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let served = |toml: &str| GetAgentConfigResponse { agent_toml: toml.into(), ..Default::default() };
        let target = dir.join("custom.toml");
        maybe_write_agent_toml(&target, &served("name = \"LP agent\"\n"), Some("a1"));
        let written = std::fs::read_to_string(&target);
        let beside = dir.join("agent.toml").exists();
        maybe_write_agent_toml(&target, &served("other\n"), None);
        let kept = std::fs::read_to_string(&target);
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(written.unwrap(), "name = \"LP a1\"\n");
        assert!(!beside, "nothing is written beside it");
        assert_eq!(kept.unwrap(), "name = \"LP a1\"\n", "an existing file is kept");
    }

    #[test]
    fn onboarding_refuses_an_agent_config_for_another_network() {
        let mainnet = OnboardTarget::resolve(None, None).unwrap();
        assert_eq!(mainnet, OnboardTarget { rpc: MAINNET_RPC_URL.into(), network: Some("mainnet".into()) });
        let devnet = OnboardTarget::resolve(Some("devnet"), None).unwrap();
        assert_eq!(devnet.rpc, DEVNET_RPC_URL);
        assert_eq!(OnboardTarget::resolve(Some("testnet"), None).unwrap_err().to_string(), "testnet has no rpc yet");
        assert!(OnboardTarget::resolve(Some("local"), None).is_err());
        let other = OnboardTarget::resolve(None, Some(" http://127.0.0.1:50051 ".into())).unwrap();
        assert_eq!(other, OnboardTarget { rpc: "http://127.0.0.1:50051".into(), network: None });
        assert!(OnboardTarget::resolve(None, Some(" ".into())).is_err());
        assert!(OnboardTarget::resolve(Some("devnet"), Some("http://x".into())).is_err());

        let template = |env: &str| GetAgentConfigResponse { env: env.into(), ..Default::default() };
        let devnet_env = template("SYNCHRONIZER_ID=s\n# CANTON_CHAIN=mainnet\nCANTON_CHAIN=\"devnet\"\n");
        assert_eq!(check_template_network(&devnet, &devnet_env).unwrap().as_deref(), Some("devnet"));
        let err = check_template_network(&mainnet, &devnet_env).unwrap_err().to_string();
        assert!(err.contains("serves CANTON_CHAIN=devnet, not mainnet"), "{err}");
        // An explicit --rpc has no network to compare; a template that names none passes.
        assert_eq!(check_template_network(&other, &devnet_env).unwrap().as_deref(), Some("devnet"));
        assert_eq!(check_template_network(&mainnet, &template("CANTON_CHAIN=\nNODE_NAME=n\n")).unwrap(), None);
    }

    #[test]
    fn onboarding_requests_the_usdcx_agreement_only_on_a_network_with_the_bridge() {
        use tx_verifier::usdcx::{MAINNET, TESTNET};
        let on = UsdcxOnboarding::default();
        assert_eq!(on, UsdcxOnboarding { request: true, pre_approval: true });
        let net = |step: UsdcxOnboarding, id: Option<&str>| usdcx_onboarding_network(step, id).map(|n| n.name);
        assert_eq!(net(on, Some(MAINNET.synchronizer_id)), Ok("mainnet"));
        assert_eq!(net(on, Some(&format!(" {}::36-7 ", MAINNET.synchronizer_id))), Ok("mainnet"), "a physical id");
        assert_eq!(net(on, Some(TESTNET.synchronizer_id)), Ok("testnet"));
        let other = format!("global-domain::1220{}", "d".repeat(64));
        assert_eq!(net(on, Some(&other)), Err("skipped: Digital Asset's bridge runs on MainNet and TestNet only"));
        assert_eq!(net(on, Some(" ")), Err("skipped: no SYNCHRONIZER_ID is recorded"));
        assert_eq!(net(on, None), Err("skipped: no SYNCHRONIZER_ID is recorded"));
        let left_out = UsdcxOnboarding { request: false, ..on };
        assert_eq!(net(left_out, Some(MAINNET.synchronizer_id)), Err("left out (--no-usdcx)"));
    }

    #[cfg(feature = "usdcx")]
    #[test]
    fn onboarding_leaves_the_ethereum_rpc_alone() {
        use tx_verifier::usdcx::{MAINNET, TESTNET};
        let public = |id: Option<&str>| onboarding_eth_network(id).map(|n| n.public_rpc);
        assert_eq!(public(Some(MAINNET.synchronizer_id)), Some("https://ethereum-rpc.publicnode.com"));
        assert_eq!(public(Some(TESTNET.synchronizer_id)), Some("https://ethereum-sepolia-rpc.publicnode.com"));
        let other = format!("global-domain::1220{}", "d".repeat(64));
        assert_eq!(public(Some(&other)), None);
        assert_eq!(public(Some(" ")), None);
        assert_eq!(public(None), None);
        // Unset: Ethereum goes through the rpc and nothing is written.
        let env = scratch_env(Some("PARTY_AGENT=p::1220\n"));
        onboarding_ethereum_rpc(&env, Some(MAINNET.synchronizer_id), None);
        assert_eq!(std::fs::read_to_string(&env).unwrap(), "PARTY_AGENT=p::1220\n");
        let mine = "ETHEREUM_RPC_URL=https://eth-mainnet.g.alchemy.com/v2/k\n";
        let custom = scratch_env(Some(mine));
        onboarding_ethereum_rpc(&custom, Some(MAINNET.synchronizer_id), Some("https://eth-mainnet.g.alchemy.com/v2/k"));
        assert_eq!(std::fs::read_to_string(&custom).unwrap(), mine);
    }

    #[test]
    fn a_server_template_never_sets_the_ethereum_rpc() {
        let served = GetAgentConfigResponse {
            env: "SYNCHRONIZER_ID=s\nETHEREUM_RPC_URL=https://server.example\n".to_string(),
            ..Default::default()
        };
        let env = scratch_env(Some("ETHEREUM_RPC_URL=https://mine.example/key\n"));
        write_server_config_with(&env, "http://rpc", &served, &|_| None).unwrap();
        assert_eq!(read_env_value(&env, "ETHEREUM_RPC_URL").as_deref(), Some("https://mine.example/key"));
        let fresh = scratch_env(Some("PARTY_AGENT=p::1220\n"));
        write_server_config_with(&fresh, "http://rpc", &served, &|_| None).unwrap();
        assert_eq!(read_env_value(&fresh, "ETHEREUM_RPC_URL"), None);
        assert_eq!(read_env_value(&fresh, "SYNCHRONIZER_ID").as_deref(), Some("s"));
    }

    #[test]
    fn onboarding_pins_the_platform_parties_once_and_never_replaces_a_local_one() {
        use control::pins::PinState;
        let party = |hint: &str, digit: &str| format!("{hint}::1220{}", digit.repeat(64));
        let (fee, traffic, other) = (party("fee", "a"), party("traffic", "b"), party("other", "c"));
        let template = |env: String| GetAgentConfigResponse { env, ..Default::default() };
        let served = template(format!("SYNCHRONIZER_ID=s\nPARTY_FEE={fee}\nPARTY_PREPAID_TRAFFIC={traffic}\n"));
        let env = scratch_env(Some("PARTY_AGENT=p::1220\n"));
        let states = write_server_config_with(&env, "http://rpc", &served, &|_| None).unwrap();
        assert_eq!(
            states,
            vec![("PARTY_FEE", PinState::Pinned(fee.clone())), ("PARTY_PREPAID_TRAFFIC", PinState::Pinned(traffic.clone()))]
        );
        assert_eq!(read_env_value(&env, "SYNCHRONIZER_ID").as_deref(), Some("s"));
        // A later agent config naming another fee party never replaces the pin.
        let moved = template(format!("PARTY_FEE={other}\n"));
        let states = write_server_config_with(&env, "http://rpc", &moved, &|_| None).unwrap();
        assert_eq!(states.first(), Some(&("PARTY_FEE", PinState::Kept { local: fee.clone(), offered: Some(other) })));
        assert_eq!(read_env_value(&env, "PARTY_FEE"), Some(fee));
        assert_eq!(read_env_value(&env, "PARTY_PREPAID_TRAFFIC"), Some(traffic), "never removed");
        // A pin that is not a party id is refused before anything is written.
        let fresh = scratch_env(Some("PARTY_AGENT=p::1220\n"));
        let before = std::fs::read(&fresh).unwrap();
        let bad = template("SYNCHRONIZER_ID=s\nPARTY_FEE=fee\n".into());
        let err = write_server_config_with(&fresh, "http://rpc", &bad, &|_| None).unwrap_err().to_string();
        assert!(err.contains("refusing to pin PARTY_FEE"), "{err}");
        assert_eq!(std::fs::read(&fresh).unwrap(), before, "nothing written");
    }

    #[test]
    fn onboarding_installs_the_pins_it_writes_for_this_process() {
        let party = |hint: &str, digit: &str| format!("{hint}::1220{}", digit.repeat(64));
        let (fee, traffic) = (party("fee", "7"), party("traffic", "8"));
        let env = format!("SYNCHRONIZER_ID=s\nPARTY_FEE={fee}\nPARTY_PREPAID_TRAFFIC={traffic}\n");
        let served = GetAgentConfigResponse { env, ..Default::default() };
        let both = control::PlatformParties { fee: Some(fee), prepaid_traffic: Some(traffic), traffic_fee: None };
        // Other tests install their own pins meanwhile; a run they interleave is repeated.
        let held = (0..20).any(|_| {
            control::install_platform_parties(control::PlatformParties::default());
            let env = scratch_env(Some("PARTY_AGENT=p::1220\n"));
            // The shell's own PARTY_FEE or PARTY_PREPAID_TRAFFIC is not read.
            write_server_config_and_install(&env, "http://rpc", &served, &|_| None).unwrap();
            control::platform_parties().unwrap() == both
        });
        assert!(held, "the process copy holds both pins after the write");
    }

    // The default moved to mainnet: a re-run in a devnet folder must not mix the two.
    #[tokio::test]
    async fn onboarding_refuses_an_env_file_of_another_network_before_anything() {
        let (k1, pub1) = keypair();
        let content = format!("CANTON_CHAIN=devnet\nPARTY_AGENT={}\nPARTY_AGENT_PRIVATE_KEY={}\n", party_of(&pub1), *k1);
        let env = scratch_env(Some(&content));
        let before = std::fs::read(&env).unwrap();
        let mainnet = OnboardTarget { rpc: "http://127.0.0.1:1".into(), network: Some("mainnet".into()) };
        let err = run_onboard(mainnet, None, None, None, false, "AGT-x".into(), "n".into(), None, env.clone(), env.with_extension("toml"), POLL, UsdcxOnboarding::default())
            .await
            .unwrap_err();
        assert!(err.to_string().contains("records CANTON_CHAIN=devnet, not mainnet; give --network devnet"), "{err:#}");
        assert_eq!(std::fs::read(&env).unwrap(), before, ".env is unchanged");
    }

    #[test]
    fn onboarding_requests_are_signed_through_the_seam() {
        let (k1, pub1) = keypair();
        let signer = agent_logic::signer::AgentSigner::from_private_key(&k1).unwrap();
        assert_eq!(bs58::encode(signer.public_key()).into_string(), pub1);
        let canonical = message_signing::canonical_get_onboarding_status(&pub1);
        let sig = sign_onboarding_request(&signer, &canonical).unwrap();
        let seed = agent_logic::config::decode_private_key(&k1).unwrap();
        assert_eq!(sig.signature, message_signing::sign_canonical(&seed, &canonical).signature_b64);
        assert!(sign_onboarding_request(&signer, b"msg_type=TxFeesAuthorization\nparty_id=p\n").is_err());
    }

    #[test]
    fn test_quote_key_override_precedence() {
        let kf = atomic_quote::gen_keypair().unwrap();
        let (resolved, source) = resolve_quote_key(Some(&kf.priv_scalar_hex)).unwrap();
        assert_eq!(resolved.pub_spki_hex, kf.pub_spki_hex);
        assert_eq!(source, "--quote-private-key");
        let err = match resolve_quote_key(Some("zz")) {
            Ok(_) => panic!("expected an error"),
            Err(e) => format!("{e:#}"),
        };
        assert!(err.contains("--quote-private-key"), "got: {err}");
    }

    #[test]
    fn test_fresh_env_generates_and_writes_key() {
        let env = scratch_env(None);
        let key = prepare_onboard_key(&env, None, None, "http://rpc", None).unwrap();
        let content = std::fs::read_to_string(&env).unwrap();
        assert!(content.contains(&format!("PARTY_AGENT_PRIVATE_KEY={}", *key.private_key)));
        assert!(content.contains(&format!("PARTY_AGENT_PUBLIC_KEY={}", key.public_key_b58)));
        assert!(content.contains("ORDERBOOK_GRPC_URL=http://rpc"));
        // The default new onboarding key is Ed25519.
        let signer = agent_logic::signer::AgentSigner::from_private_key(&key.private_key).unwrap();
        assert_eq!(signer.key_spec(), PartyKeySpec::Ed25519);
        assert_eq!(signer.public_key().as_bytes().len(), 32);
        // P-384 is one flag away.
        let env_p384 = scratch_env(None);
        let key_p384 = prepare_onboard_key(
            &env_p384,
            None,
            None,
            "http://rpc",
            Some(PartyKeySpec::EcP384),
        )
        .unwrap();
        let signer =
            agent_logic::signer::AgentSigner::from_private_key(&key_p384.private_key).unwrap();
        assert_eq!(signer.key_spec(), PartyKeySpec::EcP384);
        assert_eq!(signer.public_key().as_bytes().len(), message_signing::P384_SPKI_LEN);
        // Conflicting --key-spec on an existing env key is refused.
        assert!(
            prepare_onboard_key(&env, None, None, "http://rpc", Some(PartyKeySpec::EcP384))
                .is_err()
        );
    }

    /// Status reads from a script; the last entry repeats.
    struct Scripted {
        reads: Vec<std::result::Result<i32, tonic::Code>>,
        count: usize,
    }

    impl Scripted {
        fn new(reads: Vec<std::result::Result<i32, tonic::Code>>) -> Self {
            Self { reads, count: 0 }
        }
    }

    #[async_trait]
    impl StatusSource for Scripted {
        async fn read(
            &mut self,
        ) -> Result<std::result::Result<GetOnboardingStatusResponse, tonic::Status>> {
            let next = self
                .reads
                .get(self.count)
                .or(self.reads.last())
                .cloned()
                .unwrap();
            self.count += 1;
            Ok(next
                .map(|status| GetOnboardingStatusResponse {
                    status,
                    party_id: Some("agent::1220ab".into()),
                    error_message: (status == 9).then(|| "refused\u{1b}[2J".to_string()),
                    ..Default::default()
                })
                .map_err(|code| tonic::Status::new(code, "scripted")))
        }
    }

    const REQUESTED: i32 = ProtoOnboardingStatus::Requested as i32;
    const SIGNATURE_REQUIRED: i32 = ProtoOnboardingStatus::SignatureRequired as i32;
    const TOPOLOGY_CREATED: i32 = ProtoOnboardingStatus::TopologyCreated as i32;
    const ONBOARDED: i32 = ProtoOnboardingStatus::Onboarded as i32;

    #[test]
    fn each_status_maps_to_one_poll_step() {
        use std::time::Duration;
        let (zero, limit) = (Duration::ZERO, Duration::from_secs(1800));
        assert_eq!(
            onboarding_poll_step(REQUESTED, None, zero, limit),
            PollStep::Wait
        );
        assert_eq!(
            onboarding_poll_step(SIGNATURE_REQUIRED, None, Duration::from_secs(1799), limit),
            PollStep::Sign
        );
        for done in [TOPOLOGY_CREATED, ONBOARDED] {
            assert_eq!(
                onboarding_poll_step(done, None, Duration::from_secs(99_999), limit),
                PollStep::Done
            );
        }
        let PollStep::Fail(late) = onboarding_poll_step(REQUESTED, None, limit, limit) else {
            panic!("a fail")
        };
        assert!(late.contains("still REQUESTED after 30 min"), "{late}");
        assert!(
            late.contains("re-running the same command resumes without using another invite"),
            "{late}"
        );
        let PollStep::Fail(late) = onboarding_poll_step(
            SIGNATURE_REQUIRED,
            Some("busy"),
            Duration::from_secs(91),
            Duration::from_secs(90),
        ) else {
            panic!("a fail")
        };
        assert!(
            late.contains("still SIGNATURE_REQUIRED after 90 s; the server says \"busy\""),
            "{late}"
        );
        let PollStep::Fail(refused) = onboarding_poll_step(
            ProtoOnboardingStatus::Refused as i32,
            Some("registration declined"),
            zero,
            limit,
        ) else {
            panic!("refused is terminal")
        };
        assert!(
            refused.contains("refused by the server")
                && refused.contains("\"registration declined\"")
                && refused.contains("--replace-refused-key"),
            "{refused}"
        );
        for unknown in [0, 6, 9, -1, i32::MAX] {
            let PollStep::Fail(reason) =
                onboarding_poll_step(unknown, Some("no\nway"), zero, limit)
            else {
                panic!("{unknown} is terminal")
            };
            assert!(
                reason.contains(&format!("status {unknown}")) && reason.contains("\"no\\nway\""),
                "{reason}"
            );
        }
    }

    #[test]
    fn preferred_key_spec_defaults_to_ed25519_regardless_of_advertised_specs() {
        let older_server = GetAgentConfigResponse::default();
        assert_eq!(preferred_key_spec_from_config(&older_server), PartyKeySpec::Ed25519);

        let ed_only = GetAgentConfigResponse {
            supported_party_key_specs: vec![ProtoPartyKeySpec::Ed25519 as i32],
            ..Default::default()
        };
        assert_eq!(preferred_key_spec_from_config(&ed_only), PartyKeySpec::Ed25519);

        let p384_ready = GetAgentConfigResponse {
            supported_party_key_specs: vec![
                ProtoPartyKeySpec::Ed25519 as i32,
                ProtoPartyKeySpec::EcP384 as i32,
            ],
            ..Default::default()
        };
        assert_eq!(preferred_key_spec_from_config(&p384_ready), PartyKeySpec::Ed25519);

        let mldsa_ready = GetAgentConfigResponse {
            supported_party_key_specs: vec![
                ProtoPartyKeySpec::Ed25519 as i32,
                ProtoPartyKeySpec::EcP384 as i32,
                ProtoPartyKeySpec::MlDsa65 as i32,
            ],
            ..Default::default()
        };
        assert_eq!(preferred_key_spec_from_config(&mldsa_ready), PartyKeySpec::Ed25519);
    }

    #[test]
    fn backup_refused_env_keys_preserves_values_under_timestamped_comments() {
        let env = scratch_env(Some(
            "ORDERBOOK_GRPC_URL=https://rpc.example\n\
             PARTY_AGENT_PRIVATE_KEY=secret-val\n\
             PARTY_AGENT_PUBLIC_KEY=pub-val\n",
        ));
        backup_refused_env_keys(&env, 1_796_600_000).unwrap();
        assert_eq!(read_env_value(&env, "PARTY_AGENT_PRIVATE_KEY"), None);
        assert_eq!(read_env_value(&env, "PARTY_AGENT_PUBLIC_KEY"), None);
        assert_eq!(
            read_env_value(&env, "ORDERBOOK_GRPC_URL").as_deref(),
            Some("https://rpc.example")
        );
        let text = std::fs::read_to_string(&env).unwrap();
        assert!(text.contains("# PARTY_AGENT_PRIVATE_KEY_REFUSED_1796600000=secret-val"), "{text}");
        assert!(text.contains("# PARTY_AGENT_PUBLIC_KEY_REFUSED_1796600000=pub-val"), "{text}");
    }

    #[test]
    fn only_unavailable_rate_limited_and_timeouts_are_retried() {
        assert!(transient_status(&tonic::Status::unavailable("x")));
        assert!(transient_status(&tonic::Status::deadline_exceeded("x")));
        assert!(transient_status(&tonic::Status::resource_exhausted("x")));
        assert!(transient_status(&tonic::Status::from_error(Box::new(
            tonic::TimeoutExpired(())
        ))));
        assert!(!transient_status(&tonic::Status::cancelled("x")));
        for code in [
            tonic::Code::PermissionDenied,
            tonic::Code::NotFound,
            tonic::Code::Internal,
            tonic::Code::Unauthenticated,
        ] {
            assert!(
                !transient_status(&tonic::Status::new(code, "x")),
                "{code:?}"
            );
        }
    }

    fn entry(env_file: &std::path::Path) -> OnboardingEntry<'_> {
        OnboardingEntry {
            waiting_list_id: 7,
            env_file,
        }
    }

    const TEN_S_FOR_A_MINUTE: OnboardPolling = OnboardPolling {
        interval: std::time::Duration::from_secs(10),
        limit: std::time::Duration::from_secs(60),
    };

    #[tokio::test(start_paused = true)]
    async fn a_status_that_never_changes_stops_at_the_time_limit() {
        let env = scratch_env(None);
        let started = tokio::time::Instant::now();
        let mut source = Scripted::new(vec![Ok(REQUESTED)]);
        let err = wait_onboarding(
            &mut source,
            OnboardPhase::Registered,
            REQUESTED,
            started,
            TEN_S_FOR_A_MINUTE,
            &entry(&env),
        )
        .await
        .err()
        .unwrap()
        .to_string();
        assert!(
            err.starts_with("waiting-list id 7: onboarding is still REQUESTED after 1 min"),
            "{err}"
        );
        assert!(
            err.contains("re-running the same command resumes without using another invite"),
            "{err}"
        );
        assert_eq!(source.count, 6, "one read per interval");
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(60));
        // Timeouts until the limit end the same way, with the reads still bounded.
        let started = tokio::time::Instant::now();
        let mut source = Scripted::new(vec![Err(tonic::Code::DeadlineExceeded)]);
        let err = wait_onboarding(
            &mut source,
            OnboardPhase::Signed,
            SIGNATURE_REQUIRED,
            started,
            TEN_S_FOR_A_MINUTE,
            &entry(&env),
        )
        .await
        .err()
        .unwrap()
        .to_string();
        assert!(
            err.contains("still SIGNATURE_REQUIRED after 1 min"),
            "{err}"
        );
        assert_eq!(source.count, 6);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unknown_status_stops_at_once_with_the_way_to_start_over() {
        let env = scratch_env(None);
        let started = tokio::time::Instant::now();
        let mut source = Scripted::new(vec![Ok(REQUESTED), Ok(9)]);
        let err = wait_onboarding(
            &mut source,
            OnboardPhase::Registered,
            REQUESTED,
            started,
            TEN_S_FOR_A_MINUTE,
            &entry(&env),
        )
        .await
        .err()
        .unwrap()
        .to_string();
        assert_eq!(source.count, 2);
        assert_eq!(started.elapsed(), std::time::Duration::from_secs(20));
        assert!(
            err.starts_with("waiting-list id 7: the server reports onboarding status 9"),
            "{err}"
        );
        assert!(
            err.contains("the server says \"refused\\u{1b}[2J\""),
            "escaped: {err}"
        );
        assert!(
            err.contains("--key-spec ed25519 --env-file <new file>"),
            "{err}"
        );
        // UNSPECIFIED from the registration itself stops before any read.
        let mut source = Scripted::new(vec![Ok(REQUESTED)]);
        let err = wait_onboarding(
            &mut source,
            OnboardPhase::Registered,
            0,
            started,
            TEN_S_FOR_A_MINUTE,
            &entry(&env),
        )
        .await
        .err()
        .unwrap();
        assert!(err.to_string().contains("onboarding status 0"), "{err}");
        assert_eq!(source.count, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn an_unavailable_server_is_retried_and_other_errors_end_the_wait() {
        let env = scratch_env(None);
        let started = tokio::time::Instant::now();
        let mut source = Scripted::new(vec![Err(tonic::Code::Unavailable), Ok(ONBOARDED)]);
        let end = wait_onboarding(
            &mut source,
            OnboardPhase::Signed,
            SIGNATURE_REQUIRED,
            started,
            TEN_S_FOR_A_MINUTE,
            &entry(&env),
        )
        .await
        .unwrap();
        assert_eq!((end.status, source.count), (ONBOARDED, 2));
        assert_eq!(
            end.last.and_then(|r| r.party_id).as_deref(),
            Some("agent::1220ab")
        );
        let mut source = Scripted::new(vec![Err(tonic::Code::PermissionDenied), Ok(ONBOARDED)]);
        let err = wait_onboarding(
            &mut source,
            OnboardPhase::Signed,
            SIGNATURE_REQUIRED,
            started,
            TEN_S_FOR_A_MINUTE,
            &entry(&env),
        )
        .await
        .err()
        .unwrap();
        assert!(
            format!("{err:#}").starts_with("GetOnboardingStatus RPC failed"),
            "{err:#}"
        );
        assert_eq!(source.count, 1);
        let mut source = Scripted::new(vec![Err(tonic::Code::Unavailable), Ok(SIGNATURE_REQUIRED)]);
        let read = read_status_retrying(&mut source, started, TEN_S_FOR_A_MINUTE)
            .await
            .unwrap();
        assert_eq!((read.status, source.count), (SIGNATURE_REQUIRED, 2));
    }

    #[tokio::test(start_paused = true)]
    async fn the_signature_wait_ends_only_with_a_topology() {
        let env = scratch_env(None);
        let started = tokio::time::Instant::now();
        let mut source = Scripted::new(vec![Ok(TOPOLOGY_CREATED)]);
        let end = wait_onboarding(
            &mut source,
            OnboardPhase::Registered,
            SIGNATURE_REQUIRED,
            started,
            TEN_S_FOR_A_MINUTE,
            &entry(&env),
        )
        .await
        .unwrap();
        assert_eq!(
            (end.status, source.count),
            (SIGNATURE_REQUIRED, 0),
            "signing needs no wait"
        );
        let mut source = Scripted::new(vec![Ok(SIGNATURE_REQUIRED), Ok(TOPOLOGY_CREATED)]);
        let end = wait_onboarding(
            &mut source,
            OnboardPhase::Signed,
            SIGNATURE_REQUIRED,
            started,
            TEN_S_FOR_A_MINUTE,
            &entry(&env),
        )
        .await
        .unwrap();
        assert_eq!((end.status, source.count), (TOPOLOGY_CREATED, 2));
    }
}

#[cfg(test)]
mod transfer_tests {
    use super::*;
    use orderbook_proto::ledger::CreatedContractInfo;
    use rust_decimal::Decimal;
    use std::str::FromStr;

    fn dec(s: &str) -> Decimal {
        Decimal::from_str(s).unwrap()
    }

    // Refused before any purchase exists: a stable buys a stated CC amount, never `all`
    #[tokio::test]
    async fn prepay_traffic_with_a_token_needs_an_amount_a_known_token_the_registry_and_the_pin() {
        let mut config = BaseConfig::test_minimal().unwrap();
        let channel = tonic::transport::Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
        let mut client = DAppProviderClient::from_channel(
            channel,
            &config.party_id,
            &config.role,
            &config.private_key,
            60,
            None,
            &config.ledger_service_public_key,
        )
        .unwrap();
        let refusal = |config: BaseConfig, token: &'static str, amount: &'static str| {
            let mut client = client.clone();
            async move { prepay_traffic_with_token(&config, &mut client, token, amount, false, false).await.unwrap_err().to_string() }
        };
        assert!(refusal(config.clone(), "TUSDT", "all").await.contains("--amount all is refused with --token"));
        assert!(refusal(config.clone(), "DOGE", "10").await.contains("not a known fee token"));
        assert!(refusal(config.clone(), "TUSDT", "0").await.contains("above 0"));
        assert!(refusal(config.clone(), "TUSDT", "10").await.contains("not in the instrument registry"));
        config.instrument_wire_ids.insert("TUSDT".into(), "tusdt-wire".into());
        config.instrument_registries.insert("TUSDT".into(), "registry::1220aa".into());
        config.party_traffic_fee = None;
        assert!(refusal(config.clone(), "TUSDT", "10").await.contains("PARTY_TRAFFIC_FEE is not set"));
        let _ = &mut client;
    }

    fn created(template_id: &str, contract_id: &str) -> CreatedContractInfo {
        CreatedContractInfo {
            contract_id: contract_id.to_string(),
            template_id: template_id.to_string(),
            amount: String::new(),
        }
    }

    #[test]
    fn the_help_of_both_payments_names_their_three_ends() {
        let mut transfer = <TransferCommands as clap::Subcommand>::augment_subcommands(clap::Command::new("transfer"));
        for name in ["send-cc", "send-cip56"] {
            let command = transfer.find_subcommand_mut(name).unwrap();
            for help in [command.render_help(), command.render_long_help()] {
                let help = help.to_string();
                for end in ["  0  Done:", "  1  Nothing was paid", "  3  Open: it may be paid."] {
                    assert!(help.contains(end), "{name}: {help}");
                }
            }
        }
    }

    #[test]
    fn one_amulet_covering_the_total_is_preferred_over_several() {
        let ascending = vec![dec("1"), dec("5"), dec("40"), dec("100")];
        // Smallest single amulet that covers it, not the biggest available.
        let picked = payment_queue::select_amulet_indices(&ascending, dec("30"));
        assert_eq!(picked, vec![2]);
    }

    #[test]
    fn multi_amulet_fallback_takes_the_largest_first() {
        let ascending = vec![dec("1"), dec("2"), dec("30"), dec("40")];
        let picked = payment_queue::select_amulet_indices(&ascending, dec("65"));
        assert_eq!(picked, vec![3, 2]);
    }

    #[test]
    fn an_uncoverable_total_selects_nothing_rather_than_a_partial_set() {
        let ascending = vec![dec("1"), dec("2"), dec("3")];
        assert!(payment_queue::select_amulet_indices(&ascending, dec("100")).is_empty());
    }

    #[test]
    fn a_total_reachable_only_beyond_the_cap_selects_nothing() {
        // 150 x 1 covers 150 overall but only 100 within the cap, so a target
        // between those two numbers must fail rather than over-select.
        let ascending = vec![dec("1"); payment_queue::MAX_AMULET_INPUTS + 50];
        assert!(payment_queue::select_amulet_indices(&ascending, dec("120")).is_empty());

        // The same wallet funds anything the cap can reach.
        let picked = payment_queue::select_amulet_indices(&ascending, dec("80"));
        assert_eq!(picked.len(), 80);
        assert!(picked.len() <= payment_queue::MAX_AMULET_INPUTS);
    }

    #[test]
    fn allocation_selection_prefers_one_amulet_and_returns_largest_first() {
        use crate::holdings_cache::CachedAmulet;
        use std::time::Instant;
        let cached = |cid: &str, amt: &str| CachedAmulet {
            contract_id: cid.to_string(),
            amount: dec(amt),
            discovered_at: Instant::now(),
        };
        // Ascending, as the cache supplies them.
        let selectable = vec![cached("a", "1"), cached("b", "20"), cached("c", "60")];

        // 10 x 1.02 = 10.2 -> the smallest single amulet that covers it.
        let one = payment_queue::select_amulets_for_allocation(&selectable, dec("10"));
        assert_eq!(one.len(), 1);
        assert_eq!(one[0].contract_id, "b");

        // 70 x 1.02 = 71.4 -> no single amulet covers it; largest first.
        let many = payment_queue::select_amulets_for_allocation(&selectable, dec("70"));
        assert_eq!(
            many.iter().map(|a| a.contract_id.as_str()).collect::<Vec<_>>(),
            vec!["c", "b"]
        );

        // Nothing can fund it, and a partial set must never be returned.
        assert!(payment_queue::select_amulets_for_allocation(&selectable, dec("500")).is_empty());
        assert!(payment_queue::select_amulets_for_allocation(&selectable, dec("0")).is_empty());
    }

    #[test]
    fn the_fee_margin_raises_the_selection_target() {
        assert_eq!(payment_queue::with_fee_margin(dec("100")), Some(dec("102.00")));
        assert_eq!(payment_queue::with_fee_margin(rust_decimal::Decimal::MAX), None);
    }

    #[test]
    fn payment_amounts_must_parse_and_be_positive() {
        assert_eq!(parse_payment_amount("10.5", "p", 1).unwrap(), dec("10.5"));

        let bad = parse_payment_amount("1O.5", "p", 3).unwrap_err().to_string();
        assert!(bad.contains("row 3"), "{bad}");
        assert!(bad.contains("1O.5"), "{bad}");

        assert!(parse_payment_amount("0", "p", 1).is_err());
        assert!(parse_payment_amount("-5", "p", 1).is_err());
        assert!(parse_payment_amount("", "p", 1).is_err());
    }

    #[test]
    fn a_created_transfer_instruction_marks_the_transfer_as_pending() {
        let created = vec![
            created("#pkg:Splice.Api.Token.HoldingV1:Holding", "h1"),
            created(
                "#splice-api-token-transfer-instruction-v1:Splice.Api.Token.TransferInstructionV1:TransferInstruction",
                "ti1",
            ),
        ];
        assert_eq!(
            pending_transfer_offer(&created),
            Some(PendingTransfer::RegistryOffer("ti1"))
        );
    }

    #[test]
    fn a_registry_transfer_offer_is_recognised_as_pending() {
        let created = vec![created(
            "#utility-registry-app-v0:Utility.Registry.App.V0.Model.Transfer:TransferOffer",
            "off1",
        )];
        assert_eq!(
            pending_transfer_offer(&created),
            Some(PendingTransfer::RegistryOffer("off1"))
        );
    }

    #[test]
    fn an_amulet_instruction_is_distinguished_from_a_registry_offer() {
        // The CIP-56 accept path cannot consume this one, so it must not be
        // reported as an accept-cip56 candidate.
        let created = vec![created(
            "#splice-amulet:Splice.AmuletTransferInstruction:AmuletTransferInstruction",
            "ati1",
        )];
        assert_eq!(
            pending_transfer_offer(&created),
            Some(PendingTransfer::AmuletInstruction("ati1"))
        );
    }

    #[test]
    fn an_empty_created_list_is_not_treated_as_completion() {
        // The update detail is fetched best-effort, so its absence proves nothing.
        assert_eq!(transfer_outcome(&[]), TransferOutcome::Unknown);
        assert_eq!(
            transfer_outcome(&[created("#pkg:Splice.Amulet:Amulet", "a1")]),
            TransferOutcome::CompletedInOneStep
        );
    }

    #[test]
    fn no_transfer_instruction_means_the_transfer_completed_outright() {
        let created = vec![created("#pkg:Splice.Amulet:Amulet", "a1")];
        assert_eq!(pending_transfer_offer(&created), None);
        assert_eq!(pending_transfer_offer(&[]), None);
    }
}

#[cfg(test)]
mod batch_pay_limit_tests {
    use super::*;

    fn targets(n: usize) -> Vec<(String, String)> {
        (0..n).map(|i| (format!("r{i}::1220aa"), "1".to_string())).collect()
    }

    #[test]
    fn batch_pay_refuses_more_than_20_receivers_and_90_coins() {
        assert!(check_batch_pay_limits(&targets(20), 90).is_ok());
        let err = check_batch_pay_limits(&targets(21), 1).unwrap_err().to_string();
        assert_eq!(err, "batch pay pays at most 20 receivers, got 21");
        let err = check_batch_pay_limits(&targets(2), 91).unwrap_err().to_string();
        assert!(err.starts_with("batch pay spends at most 90 coins, got 91"), "{err}");
        // A receiver paid twice counts once.
        let mut twice = targets(20);
        twice.push(twice[0].clone());
        assert!(check_batch_pay_limits(&twice, 1).is_ok());
    }

    #[test]
    fn batch_pay_selects_at_most_90_coins_when_90_cover_the_payment() {
        use rust_decimal::Decimal;
        let coins = vec![Decimal::ONE; 100];
        let select = |total: Decimal| {
            let target = payment_queue::with_fee_margin(total).unwrap();
            select_batch_pay_coins(&coins, target, total)
        };
        // The 2% margin on 89 needs 91 coins: the payments alone are covered by 89.
        let (picked, tight) = select(Decimal::from(89)).expect("89 coins cover 89");
        assert!(picked.len() <= BATCH_PAY_MAX_COINS, "{} coins", picked.len());
        assert!(check_batch_pay_limits(&targets(1), picked.len()).is_ok());
        let covered = picked.iter().try_fold(Decimal::ZERO, |sum, &i| sum.checked_add(coins[i])).unwrap();
        assert!(covered >= Decimal::from(89), "{covered}");
        assert!(tight);
        // Within the cap the margin is still preferred.
        let (picked, tight) = select(Decimal::from(50)).expect("51 coins cover the margin");
        assert_eq!((picked.len(), tight), (51, false));
        // Nothing of 90 coins covers 91: refused rather than a larger set.
        assert_eq!(select(Decimal::from(91)), None);
        // A single covering coin is still the smallest one.
        let mixed = [Decimal::ONE, Decimal::from(60), Decimal::from(500)];
        let target = payment_queue::with_fee_margin(Decimal::from(50)).unwrap();
        assert_eq!(select_batch_pay_coins(&mixed, target, Decimal::from(50)), Some((vec![1], false)));
    }

    #[test]
    fn named_party_ignores_blank_values() {
        assert_eq!(named_party(" dso::1220aa "), Some("dso::1220aa".to_string()));
        assert_eq!(named_party("  "), None);
    }
}

#[cfg(test)]
mod fee_discount_tests {
    use super::parse_fee_discount_pct;
    use rust_decimal::Decimal;

    #[test]
    fn a_discount_is_a_percent_below_100_and_anything_else_is_full_price() {
        let d = |s: &str| Decimal::from_str_exact(s).unwrap();
        assert_eq!(parse_fee_discount_pct("90"), Some(d("90")));
        assert_eq!(parse_fee_discount_pct(" 12.50 "), Some(d("12.50")));
        assert_eq!(parse_fee_discount_pct("0"), Some(Decimal::ZERO));
        for full_price in ["", "100", "-1", "abc", "1e1", "99.5%"] {
            assert_eq!(parse_fee_discount_pct(full_price), None, "{full_price:?}");
        }
    }
}

#[cfg(test)]
mod onboarding_resilience_tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn a_server_template_never_sets_the_network_the_agent_signs_on() {
        use agent_logic::control_store::NETWORK_ENV;
        let path = std::env::temp_dir().join(format!("cloud-agent-signing-network-{}.env", std::process::id()));
        let served = GetAgentConfigResponse {
            env: format!("SYNCHRONIZER_ID=s\nCANTON_CHAIN=devnet\n{NETWORK_ENV}=devnet\n"),
            ..Default::default()
        };
        std::fs::write(&path, "PARTY_AGENT=p::1220\n").unwrap();
        write_server_config_with(&path, "http://127.0.0.1:1", &served, &|_| None).unwrap();
        assert_eq!(read_env_value(&path, NETWORK_ENV), None);
        assert_eq!(read_env_value(&path, "SYNCHRONIZER_ID").as_deref(), Some("s"));
        // The operator's own setting stays
        std::fs::write(&path, format!("{NETWORK_ENV}=local\n")).unwrap();
        write_server_config_with(&path, "http://127.0.0.1:1", &served, &|_| None).unwrap();
        assert_eq!(read_env_value(&path, NETWORK_ENV).as_deref(), Some("local"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_onboarding_multihash_is_signed_only_with_its_topology_for_every_key_kind() {
        use agent_logic::topology_verify::{compute_multi_transaction_hash, fixtures};
        use base64::Engine as _;
        let b64 = |bytes: &[u8]| base64::engine::general_purpose::STANDARD.encode(bytes);
        let key_of = |spec| {
            let (_, public) = agent_logic::sign::generate_keypair_for_spec(spec).unwrap();
            message_signing::PartyPublicKey::from_base58(&public).unwrap()
        };
        let reported = [
            ProtoPartyKeySpec::Unspecified,
            ProtoPartyKeySpec::Ed25519,
            ProtoPartyKeySpec::EcP384,
            ProtoPartyKeySpec::MlDsa65,
        ];
        // What the server answers: its topology transactions, and the key kind it records
        let status = |topology: Vec<Vec<u8>>, spec: ProtoPartyKeySpec| GetOnboardingStatusResponse {
            status: ProtoOnboardingStatus::SignatureRequired as i32,
            key_spec: spec as i32,
            topology_transactions: topology,
            ..Default::default()
        };
        let verified = |status: &GetOnboardingStatusResponse, asked: &[u8], key: &message_signing::PartyPublicKey| {
            verified_onboarding_multihash(&b64(asked), &status.topology_transactions, status.party_id.as_deref(), key)
        };
        for spec in [PartyKeySpec::Ed25519, PartyKeySpec::EcP384, PartyKeySpec::MlDsa65] {
            let key = key_of(spec);
            let topology = vec![fixtures::root_delegation(&key)];
            let multihash = compute_multi_transaction_hash(&topology).unwrap();
            let signed = verified(&status(topology.clone(), reported[0]), &multihash, &key).unwrap();
            assert_eq!(signed, multihash.to_vec(), "{spec:?}");
            // No topology: nothing is signed, whatever key kind the server reports, for any multihash
            for reported in reported {
                for asked in [multihash, [0x12; 34], {
                    let mut m = [0x5a; 34];
                    m[..2].copy_from_slice(&agent_logic::signer::MULTIHASH_SHA256_PREFIX);
                    m
                }] {
                    let err = verified(&status(vec![], reported), &asked, &key).unwrap_err();
                    let text = format!("{err:#}");
                    assert!(text.contains("refusing to sign") || text.contains("signing refused"), "{spec:?} {reported:?}: {text}");
                }
            }
            // Another multihash than the transactions', or transactions binding another key
            let other = key_of(spec);
            let theirs = vec![fixtures::root_delegation(&other)];
            let their_multihash = compute_multi_transaction_hash(&theirs).unwrap();
            for (topology, asked) in [(topology.clone(), their_multihash), (theirs.clone(), their_multihash), (theirs, multihash)] {
                let err = verified(&status(topology, reported[0]), &asked, &key).unwrap_err();
                assert!(format!("{err:#}").contains("refusing to sign"), "{spec:?}: {err:#}");
            }
        }
    }

    #[test]
    fn poll_sleep_applies_five_second_floor_when_rate_limited() {
        let polling = OnboardPolling {
            interval: std::time::Duration::from_secs(1),
            limit: std::time::Duration::from_secs(60),
        };
        assert_eq!(
            poll_sleep(polling, std::time::Duration::ZERO, false),
            std::time::Duration::from_secs(1)
        );
        assert_eq!(
            poll_sleep(polling, std::time::Duration::ZERO, true),
            std::time::Duration::from_secs(5)
        );
        assert_eq!(
            poll_sleep(polling, std::time::Duration::from_secs(58), true),
            std::time::Duration::from_secs(2)
        );
    }

    #[test]
    fn upserted_env_replaces_first_drops_duplicates_and_keeps_comments() {
        let path = std::env::temp_dir().join(format!(
            "silvana-upserted-env-test-{}.env",
            std::process::id()
        ));
        std::fs::write(
            &path,
            "# keep comment\nPARTY_AGENT_PRIVATE_KEY=old1\nOTHER=1\nexport PARTY_AGENT_PRIVATE_KEY=old2\n",
        )
        .unwrap();
        let out: agent_logic::secret::Zeroizing<String> =
            upserted_env(&path, "PARTY_AGENT_PRIVATE_KEY", "new_secret").unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(
            out.as_str(),
            "# keep comment\nPARTY_AGENT_PRIVATE_KEY=new_secret\nOTHER=1\n"
        );
    }

    #[test]
    fn refused_poll_step_names_both_replace_and_env_file_recovery() {
        let step = onboarding_poll_step(
            ProtoOnboardingStatus::Refused as i32,
            Some("rejected"),
            std::time::Duration::ZERO,
            std::time::Duration::from_secs(60),
        );
        let PollStep::Fail(msg) = step else {
            panic!("expected PollStep::Fail");
        };
        assert!(msg.contains("--replace-refused-key"), "{msg}");
        assert!(msg.contains("--env-file <new file>"), "{msg}");
        assert!(msg.contains("prompt, or environment"), "{msg}");
    }

    struct FakeRpcOp(VecDeque<std::result::Result<u32, tonic::Status>>);

    #[async_trait]
    impl TransientRpcOp<u32> for FakeRpcOp {
        async fn call(&mut self) -> std::result::Result<u32, tonic::Status> {
            self.0
                .pop_front()
                .unwrap_or_else(|| Err(tonic::Status::internal("exhausted")))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn retry_transient_rpc_retries_unavailable_and_rate_limited_and_fails_fast_on_unauthenticated() {
        let mut op = FakeRpcOp(VecDeque::from([
            Err(tonic::Status::unavailable("temporarily unavailable")),
            Err(tonic::Status::resource_exhausted("rate limited")),
            Ok(42),
        ]));
        let val = retry_transient_rpc(
            std::time::Duration::from_secs(30),
            "ListFaucetInstruments",
            &mut op,
        )
        .await
        .expect("should succeed after transient statuses");
        assert_eq!(val, 42);

        let mut perm = FakeRpcOp(VecDeque::from([
            Err(tonic::Status::unauthenticated("token refused")),
            Ok(99),
        ]));
        let err = retry_transient_rpc(
            std::time::Duration::from_secs(30),
            "ListFaucetInstruments",
            &mut perm,
        )
        .await
        .expect_err("Unauthenticated must not be retried");
        assert!(err.to_string().contains("token refused"), "{err}");
        assert_eq!(perm.0.len(), 1, "second response must remain unconsumed");
    }

    #[test]
    fn replace_refused_key_preconditions_reject_party_flag_and_non_refused_status() {
        let env_file = std::path::Path::new(".env");
        assert!(check_replace_refused_preconditions(None, false, false, false, env_file).is_ok());
        assert!(
            check_replace_refused_preconditions(Some("agent::1220aa"), false, false, false, env_file)
                .is_err()
        );
        assert!(check_replace_refused_preconditions(None, true, false, false, env_file).is_err());
        assert!(check_replace_refused_preconditions(None, false, true, false, env_file).is_err());
        let ext_err = check_replace_refused_preconditions(None, false, false, true, env_file)
            .unwrap_err();
        assert!(ext_err.to_string().contains("--env-file"), "{ext_err}");

        assert!(check_replace_refused_server_status(ProtoOnboardingStatus::Refused as i32).is_ok());
        assert!(check_replace_refused_server_status(ProtoOnboardingStatus::Requested as i32).is_err());
        assert!(check_replace_refused_server_status(ProtoOnboardingStatus::SignatureRequired as i32).is_err());
        assert!(check_replace_refused_server_status(ProtoOnboardingStatus::Onboarded as i32).is_err());
    }

    struct FakeRegisterOp {
        registers: VecDeque<std::result::Result<RegisterAgentResponse, tonic::Status>>,
        statuses: VecDeque<std::result::Result<GetOnboardingStatusResponse, tonic::Status>>,
        status_calls: usize,
    }

    #[async_trait]
    impl RegisterAgentOp for FakeRegisterOp {
        async fn register(&mut self) -> std::result::Result<RegisterAgentResponse, tonic::Status> {
            self.registers
                .pop_front()
                .unwrap_or_else(|| Err(tonic::Status::internal("exhausted")))
        }
        async fn status(
            &mut self,
        ) -> Result<std::result::Result<GetOnboardingStatusResponse, tonic::Status>> {
            self.status_calls += 1;
            Ok(self
                .statuses
                .pop_front()
                .unwrap_or_else(|| Err(tonic::Status::not_found("missing"))))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn register_agent_retrying_recovers_permission_denied_after_timeout_and_fails_fast_first() {
        let env_file = std::env::temp_dir().join(format!(
            "silvana-reg-recover-{}.env",
            std::process::id()
        ));
        std::fs::write(&env_file, "PARTY_AGENT_PRIVATE_KEY=k\n").unwrap();
        let polling = OnboardPolling {
            interval: std::time::Duration::from_secs(1),
            limit: std::time::Duration::from_secs(30),
        };

        // Timeout on attempt 0 -> PermissionDenied on attempt 1 -> status probe finds row -> succeeds.
        let mut op = FakeRegisterOp {
            registers: VecDeque::from([
                Err(tonic::Status::deadline_exceeded("timeout")),
                Err(tonic::Status::permission_denied("Invalid or expired invite code")),
            ]),
            statuses: VecDeque::from([Ok(GetOnboardingStatusResponse {
                waiting_list_id: 91,
                status: ProtoOnboardingStatus::Requested as i32,
                ..Default::default()
            })]),
            status_calls: 0,
        };
        let resp = register_agent_retrying(
            &mut op,
            PartyKeySpec::EcP384,
            true,
            &env_file,
            tokio::time::Instant::now(),
            polling,
        )
        .await
        .unwrap();
        assert_eq!(resp.waiting_list_id, 91);
        assert_eq!(op.status_calls, 1);

        // PermissionDenied on attempt 0 fails immediately without probing status.
        let mut first_fail = FakeRegisterOp {
            registers: VecDeque::from([Err(tonic::Status::permission_denied("bad invite"))]),
            statuses: VecDeque::new(),
            status_calls: 0,
        };
        let err = register_agent_retrying(
            &mut first_fail,
            PartyKeySpec::EcP384,
            false,
            &env_file,
            tokio::time::Instant::now(),
            polling,
        )
        .await
        .unwrap_err();
        assert!(format!("{err:#}").contains("bad invite"), "{err:#}");
        assert_eq!(first_fail.status_calls, 0);

        // Repeated NotFound while earlier timed-out insert commits recovers within the polling window.
        let polling_long = OnboardPolling {
            interval: std::time::Duration::from_secs(1),
            limit: std::time::Duration::from_secs(120),
        };
        let mut delayed_op = FakeRegisterOp {
            registers: VecDeque::from([
                Err(tonic::Status::deadline_exceeded("timeout")),
                Err(tonic::Status::permission_denied("Invalid or expired invite code")),
            ]),
            statuses: VecDeque::from([
                Err(tonic::Status::not_found("not yet")),
                Err(tonic::Status::not_found("not yet")),
                Err(tonic::Status::unavailable("transient")),
                Ok(GetOnboardingStatusResponse {
                    waiting_list_id: 95,
                    status: ProtoOnboardingStatus::Requested as i32,
                    ..Default::default()
                }),
            ]),
            status_calls: 0,
        };
        let recovered = register_agent_retrying(
            &mut delayed_op,
            PartyKeySpec::EcP384,
            true,
            &env_file,
            tokio::time::Instant::now(),
            polling_long,
        )
        .await
        .unwrap();
        assert_eq!(recovered.waiting_list_id, 95);
        assert_eq!(delayed_op.status_calls, 4);

        // Persistent NotFound exhausts recovery budget and includes rerun guidance.
        let mut never_op = FakeRegisterOp {
            registers: VecDeque::from([
                Err(tonic::Status::deadline_exceeded("timeout")),
                Err(tonic::Status::permission_denied("Invalid or expired invite code")),
            ]),
            statuses: VecDeque::new(),
            status_calls: 0,
        };
        let never_err = register_agent_retrying(
            &mut never_op,
            PartyKeySpec::EcP384,
            true,
            &env_file,
            tokio::time::Instant::now(),
            OnboardPolling {
                interval: std::time::Duration::from_secs(1),
                limit: std::time::Duration::from_secs(15),
            },
        )
        .await
        .unwrap_err();
        assert!(format!("{never_err:#}").contains("re-running `cloud-agent onboard` will resume"), "{never_err:#}");
        assert!(never_op.status_calls >= 3);
        let _ = std::fs::remove_file(&env_file);
    }

    #[tokio::test(start_paused = true)]
    async fn register_agent_retrying_only_sets_key_aside_on_first_attempt_refusal() {
        let polling = OnboardPolling {
            interval: std::time::Duration::from_secs(1),
            limit: std::time::Duration::from_secs(30),
        };

        // Attempt 0 Unimplemented sets the generated P-384 key aside.
        let env1 = std::env::temp_dir().join(format!(
            "silvana-set-aside-first-{}.env",
            std::process::id()
        ));
        std::fs::write(&env1, "PARTY_AGENT_PRIVATE_KEY=k1\nPARTY_AGENT_PUBLIC_KEY=p1\n").unwrap();
        let mut op1 = FakeRegisterOp {
            registers: VecDeque::from([Err(tonic::Status::unimplemented("p384 unsupported"))]),
            statuses: VecDeque::new(),
            status_calls: 0,
        };
        let err1 = register_agent_retrying(
            &mut op1,
            PartyKeySpec::EcP384,
            true,
            &env1,
            tokio::time::Instant::now(),
            polling,
        )
        .await
        .unwrap_err();
        assert!(err1.to_string().contains("commented out"), "{err1}");
        let body1 = std::fs::read_to_string(&env1).unwrap();
        assert!(body1.contains("# PARTY_AGENT_PRIVATE_KEY=k1"), "{body1}");
        let _ = std::fs::remove_file(&env1);

        // Rate-limited first try followed by Unimplemented still sets the generated key aside.
        let env_rl = std::env::temp_dir().join(format!(
            "silvana-set-aside-rl-{}.env",
            std::process::id()
        ));
        std::fs::write(&env_rl, "PARTY_AGENT_PRIVATE_KEY=krl\nPARTY_AGENT_PUBLIC_KEY=prl\n").unwrap();
        let mut op_rl = FakeRegisterOp {
            registers: VecDeque::from([
                Err(tonic::Status::resource_exhausted("rate limited")),
                Err(tonic::Status::unimplemented("p384 unsupported")),
            ]),
            statuses: VecDeque::new(),
            status_calls: 0,
        };
        let err_rl = register_agent_retrying(
            &mut op_rl,
            PartyKeySpec::EcP384,
            true,
            &env_rl,
            tokio::time::Instant::now(),
            polling,
        )
        .await
        .unwrap_err();
        assert!(err_rl.to_string().contains("commented out"), "{err_rl}");
        let body_rl = std::fs::read_to_string(&env_rl).unwrap();
        assert!(body_rl.contains("# PARTY_AGENT_PRIVATE_KEY=krl"), "{body_rl}");
        let _ = std::fs::remove_file(&env_rl);

        // Timeout on attempt 0 -> Unimplemented on attempt 1 does NOT comment out the key.
        let env2 = std::env::temp_dir().join(format!(
            "silvana-set-aside-retry-{}.env",
            std::process::id()
        ));
        std::fs::write(&env2, "PARTY_AGENT_PRIVATE_KEY=k2\nPARTY_AGENT_PUBLIC_KEY=p2\n").unwrap();
        let mut op2 = FakeRegisterOp {
            registers: VecDeque::from([
                Err(tonic::Status::deadline_exceeded("timeout")),
                Err(tonic::Status::unimplemented("p384 unsupported")),
            ]),
            statuses: VecDeque::new(),
            status_calls: 0,
        };
        let err2 = register_agent_retrying(
            &mut op2,
            PartyKeySpec::EcP384,
            true,
            &env2,
            tokio::time::Instant::now(),
            polling,
        )
        .await
        .unwrap_err();
        assert!(!err2.to_string().contains("commented out"), "{err2}");
        let body2 = std::fs::read_to_string(&env2).unwrap();
        assert!(body2.contains("PARTY_AGENT_PRIVATE_KEY=k2"), "{body2}");
        assert!(!body2.contains("# PARTY_AGENT_PRIVATE_KEY=k2"), "{body2}");
        let _ = std::fs::remove_file(&env2);
    }

    struct FakeSubmitSigOp {
        submits: VecDeque<std::result::Result<SubmitOnboardingSignatureResponse, tonic::Status>>,
        statuses: VecDeque<std::result::Result<GetOnboardingStatusResponse, tonic::Status>>,
        status_calls: usize,
    }

    #[async_trait]
    impl SubmitSignatureOp for FakeSubmitSigOp {
        async fn submit(
            &mut self,
        ) -> std::result::Result<SubmitOnboardingSignatureResponse, tonic::Status> {
            self.submits
                .pop_front()
                .unwrap_or_else(|| Err(tonic::Status::internal("exhausted")))
        }
        async fn status(
            &mut self,
        ) -> Result<std::result::Result<GetOnboardingStatusResponse, tonic::Status>> {
            self.status_calls += 1;
            Ok(self
                .statuses
                .pop_front()
                .unwrap_or_else(|| Err(tonic::Status::not_found("missing"))))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn submit_signature_retrying_recovers_failed_precondition_after_unavailable() {
        let polling = OnboardPolling {
            interval: std::time::Duration::from_secs(1),
            limit: std::time::Duration::from_secs(30),
        };
        let mut op = FakeSubmitSigOp {
            submits: VecDeque::from([
                Err(tonic::Status::unavailable("connection reset")),
                Err(tonic::Status::failed_precondition("already topology_created")),
            ]),
            statuses: VecDeque::from([Ok(GetOnboardingStatusResponse {
                waiting_list_id: 92,
                status: ProtoOnboardingStatus::TopologyCreated as i32,
                ..Default::default()
            })]),
            status_calls: 0,
        };
        let resp = submit_signature_retrying(&mut op, tokio::time::Instant::now(), polling)
            .await
            .unwrap();
        assert_eq!(resp.status, ProtoOnboardingStatus::TopologyCreated as i32);
        assert_eq!(op.status_calls, 1);

        // SignatureRequired or Unspecified do not count as post-submit recovery.
        for non_recovered in [
            ProtoOnboardingStatus::SignatureRequired as i32,
            ProtoOnboardingStatus::Unspecified as i32,
        ] {
            let mut bad_op = FakeSubmitSigOp {
                submits: VecDeque::from([
                    Err(tonic::Status::unavailable("connection reset")),
                    Err(tonic::Status::failed_precondition("unexpected state")),
                ]),
                statuses: VecDeque::from([Ok(GetOnboardingStatusResponse {
                    waiting_list_id: 93,
                    status: non_recovered,
                    ..Default::default()
                })]),
                status_calls: 0,
            };
            assert!(
                submit_signature_retrying(&mut bad_op, tokio::time::Instant::now(), polling)
                    .await
                    .is_err()
            );
        }
    }

    #[test]
    fn terminal_invite_link_error_classification_preserves_resumable_failures() {
        for terminal in [
            "not confirmed: the text typed was not 'link'",
            "the rpc reports this code as already used",
            "the rpc reports this code as cancelled by the owner",
            "the rpc reports this code as expired",
            "the code has expired",
        ] {
            assert!(
                is_terminal_invite_link_error(&anyhow::anyhow!("{terminal}")),
                "{terminal}"
            );
        }
        for resumable in [
            "no terminal to confirm on",
            "not confirmed within 15 min",
            "fetching the code's descriptor failed: transport error",
        ] {
            assert!(
                !is_terminal_invite_link_error(&anyhow::anyhow!("{resumable}")),
                "{resumable}"
            );
        }
    }

    #[test]
    fn upserted_env_avoids_reallocation_without_trailing_newline_and_pending_invite_link_round_trips() {
        let dir = std::env::temp_dir().join(format!(
            "silvana-env-cap-pending-{}",
            agent_logic::clock::now_micros_i64()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let env_path = dir.join(".env");
        let existing = "A=1\nB=2";
        std::fs::write(&env_path, existing).unwrap();
        let key = "PARTY_AGENT_PRIVATE_KEY";
        let value = "secret_value_without_newline";
        let expected_cap = existing.len() + key.len() + value.len() + 4;
        let out = upserted_env(&env_path, key, value).unwrap();
        assert_eq!(out.capacity(), expected_cap);
        assert_eq!(out.as_str(), "A=1\nB=2\nPARTY_AGENT_PRIVATE_KEY=secret_value_without_newline\n");

        let party = agent_logic::control_store::testing::party_for(test_keys::seed32("cloud_agent.pending_invite.agent"), "agent-p").unwrap();
        let store = agent_logic::control_store::ControlStore::open(
            &dir,
            agent_control::Network::Devnet,
            &party,
        );
        let pending = agent_logic::control_store::PendingInviteLink {
            invite_with_commitment: "AGT-TEST1234-COMMIT".to_string(),
        };
        assert_eq!(store.read_pending_invite_link().unwrap(), None);
        store.write_pending_invite_link(&pending).unwrap();
        assert_eq!(store.read_pending_invite_link().unwrap(), Some(pending));
        store.clear_pending_invite_link().unwrap();
        assert_eq!(store.read_pending_invite_link().unwrap(), None);
        // Clearing when already absent is a no-op.
        store.clear_pending_invite_link().unwrap();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_party_info_handles_composite_online_detached_public_only_and_single_key() {
        use std::collections::HashMap;
        use message_signing::PartyKeySpec;

        let (r_p384_priv, r_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (r_mldsa_priv, r_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (o_p384_priv, o_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (o_mldsa_priv, o_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();

        let r_p384_fp = agent_logic::config::parse_party_public_key_env(&r_p384_pub)
            .unwrap()
            .canton_fingerprint();
        let r_mldsa_fp = agent_logic::config::parse_party_public_key_env(&r_mldsa_pub)
            .unwrap()
            .canton_fingerprint();
        let o_p384_fp = agent_logic::config::parse_party_public_key_env(&o_p384_pub)
            .unwrap()
            .canton_fingerprint();
        let o_mldsa_fp = agent_logic::config::parse_party_public_key_env(&o_mldsa_pub)
            .unwrap()
            .canton_fingerprint();

        // 1. Composite online root
        let mut map: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "composite-1::1220abcd".to_string()),
            ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", r_p384_priv.as_str().to_string()),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r_p384_pub.clone()),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", r_mldsa_priv.as_str().to_string()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r_mldsa_pub.clone()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str().to_string()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", o_p384_pub.clone()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str().to_string()),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", o_mldsa_pub.clone()),
            ("NODE_NAME", "silvana".to_string()),
        ]);
        let online = format_party_info_from_lookup(None, None, &|k| map.get(k).cloned()).unwrap();
        assert!(online.contains("Party ID: composite-1::1220abcd\n"), "{online}");
        assert!(online.contains("Key spec: composite-p384-mldsa65 (2-of-2)\n"), "{online}");
        assert!(online.contains("Root keys: online\n"), "{online}");
        assert!(online.contains(&format!("Root P-384 FP: {r_p384_fp}\n")), "{online}");
        assert!(online.contains(&format!("Root ML-DSA-65 FP: {r_mldsa_fp}\n")), "{online}");
        assert!(online.contains(&format!("Op P-384 FP: {o_p384_fp}\n")), "{online}");
        assert!(online.contains(&format!("Op ML-DSA-65 FP: {o_mldsa_fp}\n")), "{online}");
        assert!(online.contains("Node name: silvana\n"), "{online}");
        assert!(!online.contains("(no key configured)"), "{online}");

        // 2. Composite detached cold root
        map.remove("PARTY_AGENT_ROOT_P384_PRIVATE_KEY");
        map.remove("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY");
        let detached = format_party_info_from_lookup(None, None, &|k| map.get(k).cloned()).unwrap();
        assert!(detached.contains("Root keys: detached (cold root)\n"), "{detached}");
        assert!(detached.contains(&format!("Root P-384 FP: {r_p384_fp}\n")), "{detached}");
        assert!(detached.contains(&format!("Op ML-DSA-65 FP: {o_mldsa_fp}\n")), "{detached}");

        // 3. Composite public-only env
        map.remove("PARTY_AGENT_OP_P384_PRIVATE_KEY");
        map.remove("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY");
        let pub_only = format_party_info_from_lookup(None, None, &|k| map.get(k).cloned()).unwrap();
        assert!(pub_only.contains("Root keys: public-only\n"), "{pub_only}");
        assert!(pub_only.contains(&format!("Root P-384 FP: {r_p384_fp}\n")), "{pub_only}");
        assert!(pub_only.contains(&format!("Op P-384 FP: {o_p384_fp}\n")), "{pub_only}");

        // 4. Single-key (ed25519, p384, ml-dsa-65) via PRIVATE_KEY and PUBLIC_KEY (Base58 / Base64)
        for spec in [PartyKeySpec::Ed25519, PartyKeySpec::EcP384, PartyKeySpec::MlDsa65] {
            let (priv_k, pub_k) = agent_logic::sign::generate_keypair_for_spec(spec).unwrap();
            let expected_hex = hex::encode(
                agent_logic::config::parse_party_public_key_env(&pub_k)
                    .unwrap()
                    .as_bytes(),
            );
            let m_priv: HashMap<&str, String> = HashMap::from([
                ("PARTY_AGENT", "single::1220".to_string()),
                ("PARTY_AGENT_PRIVATE_KEY", priv_k.as_str().to_string()),
            ]);
            let out_priv =
                format_party_info_from_lookup(None, None, &|k| m_priv.get(k).cloned()).unwrap();
            assert!(out_priv.contains(&format!("Public key: {expected_hex}\n")), "{out_priv}");

            let m_pub: HashMap<&str, String> = HashMap::from([
                ("PARTY_AGENT", "single::1220".to_string()),
                ("PARTY_AGENT_PUBLIC_KEY", pub_k),
            ]);
            let out_pub =
                format_party_info_from_lookup(None, None, &|k| m_pub.get(k).cloned()).unwrap();
            assert!(out_pub.contains(&format!("Public key: {expected_hex}\n")), "{out_pub}");
        }

        // 5. Unconfigured key fallback
        let m_empty: HashMap<&str, String> =
            HashMap::from([("PARTY_AGENT", "unconfigured::1220".to_string())]);
        let out_empty =
            format_party_info_from_lookup(None, None, &|k| m_empty.get(k).cloned()).unwrap();
        assert!(out_empty.contains("Public key: (no key configured)\n"), "{out_empty}");
    }

    #[test]
    fn composite_root_status_flags_partial_root_keys_as_invalid() {
        assert_eq!(composite_root_status(true, true), "online");
        assert_eq!(composite_root_status(false, false), "detached (cold root)");
        assert_eq!(
            composite_root_status(true, false),
            "INVALID (partial: 1 of 2 root private keys)"
        );
        assert_eq!(
            composite_root_status(false, true),
            "INVALID (partial: 1 of 2 root private keys)"
        );
    }

    #[test]
    fn format_party_info_validates_overrides_specs_mixed_partial_and_mismatched_keys() {
        use std::collections::HashMap;
        use message_signing::PartyKeySpec;

        let (ed_priv, ed_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::Ed25519).unwrap();
        let (_ed_priv_2, ed_pub_2) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::Ed25519).unwrap();
        let (r_p384_priv, r_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (r_mldsa_priv, r_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (o_p384_priv, o_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (o_mldsa_priv, o_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();

        let r_p384_fp = agent_logic::config::parse_party_public_key_env(&r_p384_pub)
            .unwrap()
            .canton_fingerprint();
        let r_mldsa_fp = agent_logic::config::parse_party_public_key_env(&r_mldsa_pub)
            .unwrap()
            .canton_fingerprint();
        let ed_hex = hex::encode(
            agent_logic::config::parse_party_public_key_env(&ed_pub)
                .unwrap()
                .as_bytes(),
        );

        let empty_lookup = |_: &str| None;

        // 1. Blank party_override and blank key_override are rejected.
        for blank in ["", "   "] {
            let err = format_party_info_from_lookup(Some(blank), None, &empty_lookup)
                .unwrap_err()
                .to_string();
            assert_eq!(err, "Party ID is empty");

            let err =
                format_party_info_from_lookup(Some("party::1220"), Some(blank), &empty_lookup)
                    .unwrap_err()
                    .to_string();
            assert_eq!(err, "Private key is empty");
        }

        // 2. Standalone --private-key override works when no composite vars are set.
        let standalone = format_party_info_from_lookup(
            Some("standalone::1220"),
            Some(ed_priv.as_str()),
            &empty_lookup,
        )
        .unwrap();
        assert!(standalone.contains("Party ID: standalone::1220\n"), "{standalone}");
        assert!(standalone.contains(&format!("Public key: {ed_hex}\n")), "{standalone}");

        // 3. Invalid or empty PARTY_AGENT_KEY_SPEC is rejected.
        for bad_spec in ["", "  ", "rsa2048"] {
            let m: HashMap<&str, String> = HashMap::from([
                ("PARTY_AGENT", "p::1220".to_string()),
                ("PARTY_AGENT_KEY_SPEC", bad_spec.to_string()),
            ]);
            assert!(
                format_party_info_from_lookup(None, None, &|k| m.get(k).cloned()).is_err(),
                "expected error for PARTY_AGENT_KEY_SPEC={bad_spec:?}"
            );
        }

        // 4. Empty *_PRIVATE_KEY env vars are rejected explicitly.
        for var in [
            "PARTY_AGENT_PRIVATE_KEY",
            "PARTY_AGENT_OP_P384_PRIVATE_KEY",
            "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
            "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
            "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
        ] {
            let m: HashMap<&str, String> = HashMap::from([
                ("PARTY_AGENT", "p::1220".to_string()),
                (var, "   ".to_string()),
            ]);
            let err = format_party_info_from_lookup(None, None, &|k| m.get(k).cloned())
                .unwrap_err()
                .to_string();
            assert!(err.contains(var) && err.contains("empty"), "{var}: {err}");
        }

        // 5. Mixed composite + single-key configs and --private-key with composite are rejected.
        let m_comp_plus_single: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "p::1220".to_string()),
            ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
            ("PARTY_AGENT_PRIVATE_KEY", ed_priv.as_str().to_string()),
        ]);
        assert!(
            format_party_info_from_lookup(None, None, &|k| m_comp_plus_single.get(k).cloned())
                .is_err()
        );
        let m_comp_spec_only: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "p::1220".to_string()),
            ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
        ]);
        assert!(
            format_party_info_from_lookup(
                None,
                Some(ed_priv.as_str()),
                &|k| m_comp_spec_only.get(k).cloned()
            )
            .is_err()
        );
        let m_single_spec_plus_comp: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "p::1220".to_string()),
            ("PARTY_AGENT_KEY_SPEC", "p384".to_string()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str().to_string()),
        ]);
        assert!(
            format_party_info_from_lookup(
                None,
                None,
                &|k| m_single_spec_plus_comp.get(k).cloned()
            )
            .is_err()
        );
        let m_inferred_mixed: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "p::1220".to_string()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", o_p384_pub.clone()),
            ("PARTY_AGENT_PUBLIC_KEY", ed_pub.clone()),
        ]);
        assert!(
            format_party_info_from_lookup(None, None, &|k| m_inferred_mixed.get(k).cloned())
                .is_err()
        );

        // 6. Composite mode inferred without PARTY_AGENT_KEY_SPEC.
        let m_inferred_comp: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "p::1220".to_string()),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r_p384_pub.clone()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r_mldsa_pub.clone()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str().to_string()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str().to_string()),
        ]);
        let inferred_out =
            format_party_info_from_lookup(None, None, &|k| m_inferred_comp.get(k).cloned())
                .unwrap();
        assert!(inferred_out.contains("Root keys: detached (cold root)\n"), "{inferred_out}");

        // 7. Partial 1-of-2 operational private keys are rejected.
        for partial_op in [
            HashMap::from([
                ("PARTY_AGENT", "p::1220".to_string()),
                ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
                ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str().to_string()),
            ]),
            HashMap::from([
                ("PARTY_AGENT", "p::1220".to_string()),
                ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
                ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str().to_string()),
            ]),
        ] {
            let err = format_party_info_from_lookup(None, None, &|k| partial_op.get(k).cloned())
                .unwrap_err()
                .to_string();
            assert!(err.contains("incomplete composite operational private keys"), "{err}");
        }

        // 8. Partial 1-of-2 root private keys are rejected.
        for partial_root in [
            HashMap::from([
                ("PARTY_AGENT", "p::1220".to_string()),
                ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
                ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", r_p384_priv.as_str().to_string()),
                ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r_mldsa_pub.clone()),
                ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str().to_string()),
                ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str().to_string()),
            ]),
            HashMap::from([
                ("PARTY_AGENT", "p::1220".to_string()),
                ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
                ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r_p384_pub.clone()),
                ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", r_mldsa_priv.as_str().to_string()),
                ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str().to_string()),
                ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str().to_string()),
            ]),
        ] {
            let err = format_party_info_from_lookup(None, None, &|k| partial_root.get(k).cloned())
                .unwrap_err()
                .to_string();
            assert!(err.contains("incomplete composite root private keys"), "{err}");
        }

        // 9. Root private keys present + op private keys absent validates root privs and reports online.
        let m_root_only: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "vault::1220".to_string()),
            ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", r_p384_priv.as_str().to_string()),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", r_mldsa_priv.as_str().to_string()),
        ]);
        let root_only_out =
            format_party_info_from_lookup(None, None, &|k| m_root_only.get(k).cloned()).unwrap();
        assert!(root_only_out.contains("Root keys: online\n"), "{root_only_out}");
        assert!(root_only_out.contains(&format!("Root P-384 FP: {r_p384_fp}\n")), "{root_only_out}");
        assert!(
            root_only_out.contains(&format!("Root ML-DSA-65 FP: {r_mldsa_fp}\n")),
            "{root_only_out}"
        );
        assert!(root_only_out.contains("Op P-384 FP: (not configured)\n"), "{root_only_out}");

        // 10. Composite wrong slot algorithm and private/public mismatches are rejected.
        let m_wrong_pub_slot: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "p::1220".to_string()),
            ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", ed_pub.clone()),
        ]);
        assert!(
            format_party_info_from_lookup(None, None, &|k| m_wrong_pub_slot.get(k).cloned())
                .is_err()
        );
        let m_wrong_priv_slot: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "p::1220".to_string()),
            ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_mldsa_priv.as_str().to_string()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str().to_string()),
        ]);
        assert!(
            format_party_info_from_lookup(None, None, &|k| m_wrong_priv_slot.get(k).cloned())
                .is_err()
        );
        let m_op_mismatch: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "p::1220".to_string()),
            ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
            ("PARTY_AGENT_ROOT_P384_PUBLIC_KEY", r_p384_pub.clone()),
            ("PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY", r_mldsa_pub.clone()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str().to_string()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", r_p384_pub.clone()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str().to_string()),
            ("PARTY_AGENT_OP_MLDSA65_PUBLIC_KEY", o_mldsa_pub.clone()),
        ]);
        let err = format_party_info_from_lookup(None, None, &|k| m_op_mismatch.get(k).cloned())
            .unwrap_err()
            .to_string();
        assert!(err.contains("PARTY_AGENT_OP_P384_PRIVATE_KEY does not match"), "{err}");

        // 11. Single-key private/public mismatch and PARTY_AGENT_KEY_SPEC mismatch are rejected.
        let m_single_mismatch: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "p::1220".to_string()),
            ("PARTY_AGENT_PRIVATE_KEY", ed_priv.as_str().to_string()),
            ("PARTY_AGENT_PUBLIC_KEY", ed_pub_2),
        ]);
        let err = format_party_info_from_lookup(None, None, &|k| m_single_mismatch.get(k).cloned())
            .unwrap_err()
            .to_string();
        assert!(err.contains("PARTY_AGENT_PRIVATE_KEY does not match"), "{err}");

        let m_single_spec_mismatch: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "p::1220".to_string()),
            ("PARTY_AGENT_KEY_SPEC", "p384".to_string()),
            ("PARTY_AGENT_PRIVATE_KEY", ed_priv.as_str().to_string()),
        ]);
        let err =
            format_party_info_from_lookup(None, None, &|k| m_single_spec_mismatch.get(k).cloned())
                .unwrap_err()
                .to_string();
        assert!(err.contains("does not match PARTY_AGENT_KEY_SPEC=p384"), "{err}");

        // 12. Explicit env-file helper reads strictly from the file (no ambient env bleed).
        let dir = std::env::temp_dir().join(format!(
            "silvana-info-party-file-{}",
            agent_logic::clock::now_micros_i64()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let env_path = dir.join("agent.env");
        std::fs::write(
            &env_path,
            format!("PARTY_AGENT=from-file::1220\nPARTY_AGENT_PUBLIC_KEY={ed_pub}\n"),
        )
        .unwrap();
        let file_out = format_party_info_from_env_file(&env_path, None, None).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(file_out.contains("Party ID: from-file::1220\n"), "{file_out}");
        assert!(file_out.contains(&format!("Public key: {ed_hex}\n")), "{file_out}");

        // 13. --private-key override succeeds even when PARTY_AGENT_PRIVATE_KEY is set empty.
        let m_empty_priv: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "override::1220".to_string()),
            ("PARTY_AGENT_PRIVATE_KEY", "   ".to_string()),
        ]);
        let override_out = format_party_info_from_lookup(
            None,
            Some(ed_priv.as_str()),
            &|k| m_empty_priv.get(k).cloned(),
        )
        .unwrap();
        assert!(override_out.contains("Party ID: override::1220\n"), "{override_out}");
        assert!(override_out.contains(&format!("Public key: {ed_hex}\n")), "{override_out}");
    }

    #[test]
    fn format_party_info_with_dotenv_and_env_blocks_opposite_mode_bleed_and_rejects_mixed_dotenv() {
        use std::collections::HashMap;
        use message_signing::PartyKeySpec;

        let (ed_priv, ed_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::Ed25519).unwrap();
        let (ed_priv_2, _ed_pub_2) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::Ed25519).unwrap();
        let (r_p384_priv, r_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (r_mldsa_priv, r_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let (o_p384_priv, o_p384_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (o_mldsa_priv, o_mldsa_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();

        let ed_hex = hex::encode(
            agent_logic::config::parse_party_public_key_env(&ed_pub)
                .unwrap()
                .as_bytes(),
        );
        let r_p384_fp = agent_logic::config::parse_party_public_key_env(&r_p384_pub)
            .unwrap()
            .canton_fingerprint();
        let o_mldsa_fp = agent_logic::config::parse_party_public_key_env(&o_mldsa_pub)
            .unwrap()
            .canton_fingerprint();

        // 1. Ambient single-key shell vars must not bleed into a composite .env (with or without
        //    explicit PARTY_AGENT_KEY_SPEC=composite).
        for spec_line in ["PARTY_AGENT_KEY_SPEC=composite\n", ""] {
            let dotenv_body = format!(
                "PARTY_AGENT=comp-dotenv::1220\n\
                 {spec_line}\
                 PARTY_AGENT_ROOT_P384_PUBLIC_KEY={r_p384_pub}\n\
                 PARTY_AGENT_ROOT_MLDSA65_PUBLIC_KEY={r_mldsa_pub}\n\
                 PARTY_AGENT_OP_P384_PRIVATE_KEY={}\n\
                 PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY={}\n",
                o_p384_priv.as_str(),
                o_mldsa_priv.as_str(),
            );
            let dotenv = crate::env::FileVars::from_body(dotenv_body.as_bytes()).unwrap();
            let ambient: HashMap<&str, String> = HashMap::from([
                ("PARTY_AGENT", "stale-shell::1220".to_string()),
                ("PARTY_AGENT_KEY_SPEC", "ed25519".to_string()),
                ("PARTY_AGENT_PRIVATE_KEY", ed_priv.as_str().to_string()),
                ("PARTY_AGENT_PUBLIC_KEY", ed_pub.clone()),
                ("NODE_NAME", "from-shell".to_string()),
            ]);
            let out = format_party_info_with_dotenv_and_env(
                None,
                None,
                &dotenv,
                &|k| ambient.get(k).cloned(),
            )
            .unwrap();
            assert!(out.contains("Party ID: comp-dotenv::1220\n"), "{out}");
            assert!(out.contains("Key spec: composite-p384-mldsa65 (2-of-2)\n"), "{out}");
            assert!(out.contains("Root keys: detached (cold root)\n"), "{out}");
            assert!(out.contains(&format!("Root P-384 FP: {r_p384_fp}\n")), "{out}");
            assert!(out.contains(&format!("Op ML-DSA-65 FP: {o_mldsa_fp}\n")), "{out}");
            assert!(out.contains("Node name: from-shell\n"), "{out}");
        }

        // 2. Ambient composite shell vars must not bleed into a single-key .env (and a public-only
        //    single-key .env must not pick up an unrelated ambient PARTY_AGENT_PRIVATE_KEY).
        let single_dotenv_body = format!(
            "PARTY_AGENT=single-dotenv::1220\n\
             PARTY_AGENT_PUBLIC_KEY={ed_pub}\n"
        );
        let single_dotenv = crate::env::FileVars::from_body(single_dotenv_body.as_bytes()).unwrap();
        let ambient_comp: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
            ("PARTY_AGENT_PRIVATE_KEY", ed_priv_2.as_str().to_string()),
            ("PARTY_AGENT_ROOT_P384_PRIVATE_KEY", r_p384_priv.as_str().to_string()),
            ("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY", r_mldsa_priv.as_str().to_string()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str().to_string()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str().to_string()),
        ]);
        let single_out = format_party_info_with_dotenv_and_env(
            None,
            None,
            &single_dotenv,
            &|k| ambient_comp.get(k).cloned(),
        )
        .unwrap();
        assert!(single_out.contains("Party ID: single-dotenv::1220\n"), "{single_out}");
        assert!(single_out.contains(&format!("Public key: {ed_hex}\n")), "{single_out}");

        // 3. Single-key spec-only .env (neither private nor public key set in .env) falls back to
        //    ambient PARTY_AGENT_PRIVATE_KEY while still blocking ambient composite vars.
        let spec_only_dotenv = crate::env::FileVars::from_body(
            b"PARTY_AGENT=spec-only::1220\nPARTY_AGENT_KEY_SPEC=ed25519\n",
        )
        .unwrap();
        let ambient_mixed: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT_PRIVATE_KEY", ed_priv.as_str().to_string()),
            ("PARTY_AGENT_OP_P384_PUBLIC_KEY", o_p384_pub.clone()),
        ]);
        let spec_only_out = format_party_info_with_dotenv_and_env(
            None,
            None,
            &spec_only_dotenv,
            &|k| ambient_mixed.get(k).cloned(),
        )
        .unwrap();
        assert!(spec_only_out.contains("Party ID: spec-only::1220\n"), "{spec_only_out}");
        assert!(spec_only_out.contains(&format!("Public key: {ed_hex}\n")), "{spec_only_out}");

        // 4. Malformed mixed .env still fails closed.
        let mixed_body = format!(
            "PARTY_AGENT=mixed::1220\n\
             PARTY_AGENT_KEY_SPEC=composite\n\
             PARTY_AGENT_PRIVATE_KEY={}\n\
             PARTY_AGENT_OP_P384_PUBLIC_KEY={o_p384_pub}\n",
            ed_priv.as_str(),
        );
        let mixed_dotenv = crate::env::FileVars::from_body(mixed_body.as_bytes()).unwrap();
        let err = format_party_info_with_dotenv_and_env(None, None, &mixed_dotenv, &|_| None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("mixed key configuration"), "{err}");

        // 5. .env with no key vars delegates to env_lookup.
        let bare_dotenv = crate::env::FileVars::from_body(b"ORDERBOOK_GRPC_URL=http://x\n").unwrap();
        let env_only: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "env-only::1220".to_string()),
            ("PARTY_AGENT_PUBLIC_KEY", ed_pub),
        ]);
        let env_only_out = format_party_info_with_dotenv_and_env(
            None,
            None,
            &bare_dotenv,
            &|k| env_only.get(k).cloned(),
        )
        .unwrap();
        assert!(env_only_out.contains("Party ID: env-only::1220\n"), "{env_only_out}");
        assert!(env_only_out.contains(&format!("Public key: {ed_hex}\n")), "{env_only_out}");
    }

    #[test]
    fn format_party_info_i3_1_dotenv_party_only_blank_key_and_base64url_ed25519_disambiguation() {
        use std::collections::HashMap;
        use message_signing::PartyKeySpec;

        let (ed_priv, ed_pub) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::Ed25519).unwrap();
        let (o_p384_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::EcP384).unwrap();
        let (o_mldsa_priv, _) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        let ed_hex = hex::encode(
            agent_logic::config::parse_party_public_key_env(&ed_pub)
                .unwrap()
                .as_bytes(),
        );

        // 1. .env with only PARTY_AGENT=... prefers .env's PARTY_AGENT over conflicting ambient
        //    PARTY_AGENT while falling back to ambient key vars.
        let party_only_dotenv =
            crate::env::FileVars::from_body(b"PARTY_AGENT=from-dotenv::1220\n").unwrap();
        let ambient_conflict: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "from-shell::1220".to_string()),
            ("PARTY_AGENT_PUBLIC_KEY", ed_pub),
            ("NODE_NAME", "shell-node".to_string()),
        ]);
        let party_only_out = format_party_info_with_dotenv_and_env(
            None,
            None,
            &party_only_dotenv,
            &|k| ambient_conflict.get(k).cloned(),
        )
        .unwrap();
        assert!(
            party_only_out.contains("Party ID: from-dotenv::1220\n"),
            "{party_only_out}"
        );
        assert!(
            party_only_out.contains(&format!("Public key: {ed_hex}\n")),
            "{party_only_out}"
        );
        assert!(
            party_only_out.contains("Node name: shell-node\n"),
            "{party_only_out}"
        );

        // 2. .env with blank PARTY_AGENT_PRIVATE_KEY= classifies as single-key, blocks ambient
        //    composite vars, and fails with empty PARTY_AGENT_PRIVATE_KEY instead of mixed-mode error.
        let blank_single_dotenv = crate::env::FileVars::from_body(
            b"PARTY_AGENT=blank-single::1220\nPARTY_AGENT_PRIVATE_KEY=\n",
        )
        .unwrap();
        let ambient_composite: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT_KEY_SPEC", "composite".to_string()),
            ("PARTY_AGENT_OP_P384_PRIVATE_KEY", o_p384_priv.as_str().to_string()),
            ("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY", o_mldsa_priv.as_str().to_string()),
        ]);
        let err = format_party_info_with_dotenv_and_env(
            None,
            None,
            &blank_single_dotenv,
            &|k| ambient_composite.get(k).cloned(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("PARTY_AGENT_PRIVATE_KEY") && err.contains("empty"),
            "{err}"
        );

        // 3. .env with blank PARTY_AGENT_OP_P384_PRIVATE_KEY= classifies as composite, blocks
        //    ambient single-key vars, and fails with empty PARTY_AGENT_OP_P384_PRIVATE_KEY.
        let blank_comp_dotenv = crate::env::FileVars::from_body(
            b"PARTY_AGENT=blank-comp::1220\nPARTY_AGENT_OP_P384_PRIVATE_KEY=   \n",
        )
        .unwrap();
        let ambient_single: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT_KEY_SPEC", "ed25519".to_string()),
            ("PARTY_AGENT_PRIVATE_KEY", ed_priv.as_str().to_string()),
        ]);
        let err = format_party_info_with_dotenv_and_env(
            None,
            None,
            &blank_comp_dotenv,
            &|k| ambient_single.get(k).cloned(),
        )
        .unwrap_err()
        .to_string();
        assert!(
            err.contains("PARTY_AGENT_OP_P384_PRIVATE_KEY") && err.contains("empty"),
            "{err}"
        );

        // 4. 43-char raw Ed25519 Base64URL key that also parses as Base58 Ed25519 is disambiguated
        //    using the party's 1220<64-hex> namespace when PARTY_AGENT_PRIVATE_KEY is absent.
        let mut found = None;
        for i in 0u32..50_000 {
            let candidate = test_keys::seed32(format!("cloud_agent.party_info.two_readings_{i}"));
            let Ok(b64_pk) = message_signing::PartyPublicKey::from_bytes(&candidate) else {
                continue;
            };
            let b64url = b64_pk.to_base64url();
            if b64url.len() == 43
                && let Ok(b58_pk) = message_signing::PartyPublicKey::from_base58(&b64url)
                && b58_pk != b64_pk
            {
                found = Some((b64url, b64_pk, b58_pk));
                break;
            }
        }
        let (colliding_str, b64_pk, b58_pk) =
            found.expect("a 43-char text that is an Ed25519 key in Base64URL and in Base58");

        // Matching Base64URL namespace selects the Base64URL-decoded key
        let party_b64 = format!("alice::{}", b64_pk.canton_fingerprint());
        let m_b64: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", party_b64),
            ("PARTY_AGENT_PUBLIC_KEY", colliding_str.clone()),
        ]);
        let out_b64 =
            format_party_info_from_lookup(None, None, &|k| m_b64.get(k).cloned()).unwrap();
        assert!(
            out_b64.contains(&format!("Public key: {}\n", hex::encode(b64_pk.as_bytes()))),
            "{out_b64}"
        );

        // Matching Base58 namespace retains the Base58-decoded key
        let party_b58 = format!("bob::{}", b58_pk.canton_fingerprint());
        let m_b58: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", party_b58),
            ("PARTY_AGENT_PUBLIC_KEY", colliding_str.clone()),
        ]);
        let out_b58 =
            format_party_info_from_lookup(None, None, &|k| m_b58.get(k).cloned()).unwrap();
        assert!(
            out_b58.contains(&format!("Public key: {}\n", hex::encode(b58_pk.as_bytes()))),
            "{out_b58}"
        );

        // Unrelated namespace retains the default Base58-decoded key
        let party_other =
            "carol::12200000000000000000000000000000000000000000000000000000000000000000";
        let m_other: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", party_other.to_string()),
            ("PARTY_AGENT_PUBLIC_KEY", colliding_str),
        ]);
        let out_other =
            format_party_info_from_lookup(None, None, &|k| m_other.get(k).cloned()).unwrap();
        assert!(
            out_other.contains(&format!("Public key: {}\n", hex::encode(b58_pk.as_bytes()))),
            "{out_other}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn upsert_env_value_private_enforces_0600_on_existing_file() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!(
            "silvana-upsert-private-{}",
            agent_logic::clock::now_micros_i64()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let env_path = dir.join(".env");
        std::fs::write(&env_path, "PARTY_AGENT=a::1220\n").unwrap();
        std::fs::set_permissions(&env_path, std::fs::Permissions::from_mode(0o644)).unwrap();

        upsert_env_value_private(&env_path, "AGENT_CONTROL_HEAD", "devnet:1:aa").unwrap();
        let mode = std::fs::metadata(&env_path).unwrap().permissions().mode() & 0o777;
        let body = std::fs::read_to_string(&env_path).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(mode, 0o600);
        assert!(body.contains("AGENT_CONTROL_HEAD=devnet:1:aa\n"), "{body}");
    }
}
