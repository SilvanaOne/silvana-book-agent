//! Cloud Agent CLI — thin wrapper around the `orderbook-cloud-agent` library.
#![cfg_attr(test, allow(clippy::disallowed_methods, reason = "a test that fails only stops the test"))]
#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use anyhow::{Context, Result, anyhow, bail, ensure};
use clap::{Parser, Subcommand};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

use agent_logic::config::{BaseConfig, ConfigOverrides};
use agent_logic::secret::Zeroizing;
use cloud_agent::{
    AgentKeyMode, AtomicCommands, AtomicVenueCommands, CompositeOnboardOptions, FaucetCommands,
    HostingCommands, InfoCommands, KeyCommands, OnboardPolling, OnboardTarget,
    PartyKeySpec, PreapprovalCommands, SignCommands, SubscriptionCommands, TransferCommands,
    UsdcxOnboarding, UserServiceCommands, EMAIL_IGNORED, config, fill_loop, populate_instruments,
    read_env_secret, read_env_value, run_atomic, run_atomic_keygen, run_cloud_agent, run_faucet,
    run_fill, run_generate_composite_key, run_generate_private_key, run_hosting_command, run_info,
    run_info_network_anonymous, run_key_command, run_onboard_composite,
    run_onboard_with_link, run_preapproval, run_sign, run_sign_standalone, run_subscription,
    run_transfer, run_user_service,
    usdcx::{UsdcxCommands, UsdcxOptions},
};
use cloud_agent::control::{ControlCommands, ControllerCommands, ControllerOptions};
use cloud_agent::ceremony::airgap::AirgapCommands;
use cloud_agent::ceremony::flow::CeremonyCommands;

// ============================================================================
// CLI
// ============================================================================

#[derive(Parser)]
#[command(name = "cloud-agent")]
#[command(version = env!("CARGO_PKG_VERSION"))]
#[command(about = "Orderbook cloud agent\n\nGet started:\n  ./cloud-agent onboard --network mainnet --agent-name your-agent-name --invite-code your-invite-code")]
struct Cli {
    /// Path to agent configuration file
    #[arg(short, long, default_value = "agent.toml")]
    config: PathBuf,

    /// Party ID (overrides PARTY_AGENT)
    #[arg(long, global = true, value_name = "PARTY_ID")]
    party: Option<String>,

    /// Party private key, Base58 Ed25519, or P-384 / ML-DSA-65 PKCS#8 (Base64, PEM or Base58); overrides PARTY_AGENT_PRIVATE_KEY.
    /// Onboard keeps a key already in .env. Omit to be prompted when a party is set but no key is configured.
    #[arg(long, global = true, value_name = "KEY")]
    private_key: Option<String>,

    /// Hex secp256k1 quote-signing key (overrides ATOMIC_QUOTE_PRIVATE_KEY; not used by onboard)
    #[arg(long, global = true, value_name = "HEX")]
    quote_private_key: Option<String>,

    /// Path to env file to load (default: search for `.env` in CWD and parents); its directory is the
    /// agent folder, which holds the agent's state. An explicit --env-file overrides set variables.
    #[arg(long, global = true, value_name = "PATH")]
    env_file: Option<PathBuf>,

    /// Working directory: agent.toml, agent-state.json, logs and relative paths (-c, --env-file) resolve
    /// in it; its .env is the env file, and it the agent folder, unless --env-file names a file elsewhere
    #[arg(long, global = true, value_name = "DIR")]
    config_dir: Option<PathBuf>,

    /// Enable verbose logging
    #[arg(short, long, global = true)]
    verbose: bool,

    /// Dry run: prepare and verify transaction but do not sign or execute
    #[arg(long, global = true)]
    dry_run: bool,

    /// Force: sign and execute past a field check's refusal; never past a hash or structural refusal
    #[arg(long, global = true)]
    force: bool,

    /// Prompt for confirmation before signing each transaction
    #[arg(long, global = true)]
    confirm: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Run as settlement agent (long-running, places orders + settles)
    Agent {
        /// Disable order placement
        #[arg(long)]
        settlement_only: bool,
        /// Disable settlement
        #[arg(long)]
        orders_only: bool,
        /// Skip restoring state from previous session
        #[arg(long)]
        no_restore: bool,
        /// Accept all proposals without verification (for migration from old worker without saved state)
        #[arg(long)]
        no_reject: bool,
        /// Longest stop after Ctrl-C or SIGTERM, 1-3600 seconds: steps still running then are dropped and
        /// resume at the next start; cancelling grid orders gets 30s more (default: no overall limit)
        #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..=3600))]
        shutdown_timeout_secs: Option<u64>,
    },
    /// Query information
    Info {
        #[command(subcommand)]
        command: InfoCommands,
    },
    /// Preapproval operations
    Preapproval {
        #[command(subcommand)]
        command: PreapprovalCommands,
    },
    /// Subscription payment operations
    Subscription {
        #[command(subcommand)]
        command: SubscriptionCommands,
    },
    /// Transfer operations (CC and CIP-56 tokens)
    Transfer {
        #[command(subcommand)]
        command: TransferCommands,
    },
    /// Signing operations
    Sign {
        #[command(subcommand)]
        command: SignCommands,
    },
    /// User service operations (onboarding)
    UserService {
        #[command(subcommand)]
        command: UserServiceCommands,
    },
    /// Faucet — request tokens (CC or CIP-56)
    Faucet {
        #[command(subcommand)]
        command: FaucetCommands,
    },
    /// Atomic DVP (RFQ V2) operations: quote key, ticket service, venues, tickets, splits
    Atomic {
        #[command(subcommand)]
        command: AtomicCommands,
    },
    /// USDCx bridge: Ethereum USDC <-> Canton USDCx (Circle xReserve)
    Usdcx {
        /// mainnet or testnet (default: the network of SYNCHRONIZER_ID)
        #[arg(long)]
        network: Option<String>,
        /// Directory of the local USDCx state (default: <agent folder>/usdcx)
        #[arg(long)]
        state_dir: Option<PathBuf>,
        /// Do not ask for confirmations
        #[arg(long)]
        yes: bool,
        #[command(subcommand)]
        command: UsdcxCommands,
    },
    /// Buy a specified amount via RFQ, repeating until filled
    Buy {
        /// Market ID to buy on
        #[arg(long)]
        market: String,
        /// Total amount to buy (base instrument quantity)
        #[arg(long, value_parser = positive_number)]
        amount: f64,
        /// Maximum price per unit (default: mid + 3%)
        #[arg(long, value_parser = positive_number)]
        price_limit: Option<f64>,
        /// Minimum amount per settlement (default: 5.0)
        #[arg(long, default_value = "5.0", value_parser = positive_number)]
        min_settlement: f64,
        /// Maximum amount per settlement (default: total amount)
        #[arg(long, value_parser = positive_number)]
        max_settlement: Option<f64>,
        /// Retry interval in seconds, at least 1 (default: 60)
        #[arg(long, default_value = "60", value_parser = clap::value_parser!(u64).range(1..))]
        interval: u64,
        /// Settle via RFQ V2 / AtomicDVP (one atomic transaction per round)
        #[arg(long)]
        atomic: bool,
        /// Settlement-fee token preference for --atomic, priority order (repeatable). Default:
        /// RFQ_V2_FEE_TOKENS less tokens worth under $2 after the pay leg; CC when unset.
        #[arg(long = "fee-token")]
        fee_token: Vec<String>,
    },
    /// Sell a specified amount via RFQ, repeating until filled
    Sell {
        /// Market ID to sell on
        #[arg(long)]
        market: String,
        /// Total amount to sell (base instrument quantity)
        #[arg(long, value_parser = positive_number)]
        amount: f64,
        /// Minimum price per unit (default: mid - 3%)
        #[arg(long, value_parser = positive_number)]
        price_limit: Option<f64>,
        /// Minimum amount per settlement (default: 5.0)
        #[arg(long, default_value = "5.0", value_parser = positive_number)]
        min_settlement: f64,
        /// Maximum amount per settlement (default: total amount)
        #[arg(long, value_parser = positive_number)]
        max_settlement: Option<f64>,
        /// Retry interval in seconds, at least 1 (default: 60)
        #[arg(long, default_value = "60", value_parser = clap::value_parser!(u64).range(1..))]
        interval: u64,
        /// Settle via RFQ V2 / AtomicDVP (one atomic transaction per round)
        #[arg(long)]
        atomic: bool,
        /// Settlement-fee token preference for --atomic, priority order (repeatable). Default:
        /// RFQ_V2_FEE_TOKENS less tokens worth under $2 after the pay leg; CC when unset.
        #[arg(long = "fee-token")]
        fee_token: Vec<String>,
    },
    /// Agent control: link controllers, change them, show the control log
    Control {
        /// Folder that holds the control store, control/ (default: the agent folder, where the env file is)
        #[arg(long, env = "SILVANA_CONTROL_DIR")]
        control_dir: Option<PathBuf>,
        #[command(subcommand)]
        command: ControlCommands,
    },
    /// Move the agent's state between its folder and its signer's store (signer mode, agent stopped)
    Store {
        #[command(subcommand)]
        command: cloud_agent::store_cmd::StoreCommands,
    },
    /// A local Ed25519 controller key: generate it, sign documents with it (no config needed)
    Controller {
        #[command(subcommand)]
        command: ControllerCommands,
    },
    /// Composite 2-of-2 (P-384 + ML-DSA-65) key inspection, rotation, and cold-root detachment
    Key {
        #[command(subcommand)]
        command: KeyCommands,
    },
    /// Offline root keys: make one, sign ceremony requests with it, check an op-cert bundle, certify a
    /// ledger service's proof key (no network)
    Airgap {
        #[command(subcommand)]
        command: AirgapCommands,
    },
    /// Root ceremonies with the remote signer: prepare the change its record orders, hand it over, finish it
    Ceremony {
        #[command(subcommand)]
        command: CeremonyCommands,
    },
    /// Multi-node Canton party hosting management and auditable `join-hosting.ts` script generation
    Hosting {
        #[command(subcommand)]
        command: HostingCommands,
    },
    /// Generate a new agent private key (no config needed; defaults to Ed25519)
    GeneratePrivateKey {
        /// Signing key algorithm: ed25519 (default), p384, ML-DSA-65, or composite
        #[arg(long, value_enum, ignore_case = true, default_value_t = CliKeySpec::Ed25519)]
        key_spec: CliKeySpec,
    },
    /// Self-service onboarding: generate keys, register, sign topology, complete ledger setup
    ///
    /// Usage: ./cloud-agent onboard --network mainnet --agent-name your-agent-name --invite-code your-invite-code
    Onboard {
        /// The network to join: mainnet (default) or devnet; testnet has no rpc yet
        #[arg(long, value_parser = ["mainnet", "devnet", "testnet"])]
        network: Option<String>,
        /// Orderbook gRPC URL of another endpoint, instead of --network
        #[arg(long, hide = true, conflicts_with = "network")]
        rpc: Option<String>,
        /// Agent display name (required)
        #[arg(long)]
        agent_name: String,
        /// Kept only for an invite code no account owns; otherwise that account's email is used
        #[arg(long, hide = true)]
        email: Option<String>,
        /// Invite code — required, for waiting list registration
        #[arg(long, required = true)]
        invite_code: String,
        /// Party ID — optional, skip waiting list and go straight to ledger onboarding
        /// (prompts for the private key if none is configured)
        #[arg(long)]
        party: Option<String>,
        /// Private key (Base58 Ed25519, or Base64/PEM PKCS#8 P-384 / ML-DSA-65) — optional, used with --party
        #[arg(long)]
        private_key: Option<String>,
        /// Signing key algorithm for a newly generated key: ed25519 (default), p384, ML-DSA-65, or composite
        #[arg(long, value_enum, ignore_case = true)]
        key_spec: Option<CliKeySpec>,
        /// Additional external confirming participant UID (`PAR::...`) to include at serial=1 (repeatable; requires --key-spec composite)
        #[arg(long = "confirming-host")]
        confirming_hosts: Vec<String>,
        /// Additional external observing participant UID (`PAR::...`) to include at serial=1 (repeatable; requires --key-spec composite)
        #[arg(long = "observing-host")]
        observing_hosts: Vec<String>,
        /// Initial confirmation threshold M across confirming hosts at serial=1 (default: 1)
        #[arg(long)]
        confirmation_threshold: Option<u32>,
        /// Directory for auditable external hosting bundle (`join-hosting.ts`) when extra hosts are specified
        #[arg(long)]
        hosting_bundle_dir: Option<PathBuf>,
        /// Back up the current key and generate a fresh one only if the server confirms status REFUSED
        #[arg(long)]
        replace_refused_key: bool,
        /// Seconds between status polls, 1-3600 — optional (default: 10)
        #[arg(long, default_value = "10", value_parser = clap::value_parser!(u64).range(1..=3600))]
        poll_interval: u64,
        /// Seconds to wait for the server to finish onboarding, 60-86400 (default: 1800); a rerun resumes
        #[arg(long, default_value = "1800", value_parser = clap::value_parser!(u64).range(60..=86400))]
        timeout: u64,
        /// Leave out the USDCx bridge agreement, which is requested on MainNet and TestNet
        /// (`usdcx onboard` requests it later)
        #[arg(long)]
        no_usdcx: bool,
        /// Request the USDCx bridge agreement without pre-approval: each deposit then waits for
        /// `usdcx mint` instead of being minted by Digital Asset
        #[arg(long, conflicts_with = "no_usdcx")]
        no_usdcx_pre_approval: bool,
        /// Skip linking the agent to the invite owner's passkey/controllers (`control link --code LNK-...` links it later)
        #[arg(long)]
        no_link: bool,
        /// Required vetted Daml package IDs checked by generated serial=1 multi-host bundles (repeatable, composite only)
        #[arg(long = "require-package-id")]
        require_package_ids: Vec<String>,
    },
}

/// The USDCx bridge step of `onboard` that its flags ask for.
fn usdcx_onboarding(no_usdcx: bool, no_usdcx_pre_approval: bool) -> UsdcxOnboarding {
    UsdcxOnboarding { request: !no_usdcx, pre_approval: !no_usdcx_pre_approval }
}

/// Key algorithm selectable for `generate-private-key` and `onboard`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum CliKeySpec {
    /// Ed25519 (EdDSA)
    #[value(name = "ed25519")]
    Ed25519,
    /// NIST P-384 (secp384r1, ECDSA)
    #[value(name = "p384", alias = "ec-p384")]
    P384,
    /// Post-quantum FIPS 204 ML-DSA-65
    #[value(name = "ml-dsa-65", alias = "mldsa65", alias = "ml_dsa_65", alias = "mldsa-65")]
    MlDsa65,
    /// Hybrid composite 2-of-2 (ECDSA P-384 + FIPS 204 ML-DSA-65) with DecentralizedNamespaceDefinition
    #[value(
        name = "composite",
        alias = "p384+ml-dsa-65",
        alias = "composite-p384-mldsa65"
    )]
    Composite,
}

impl CliKeySpec {
    fn to_single_party_key_spec(self) -> Option<PartyKeySpec> {
        match self {
            Self::P384 => Some(PartyKeySpec::EcP384),
            Self::Ed25519 => Some(PartyKeySpec::Ed25519),
            Self::MlDsa65 => Some(PartyKeySpec::MlDsa65),
            Self::Composite => None,
        }
    }
}


/// Clap parser for amounts and prices: a finite number above 0.
fn positive_number(s: &str) -> Result<f64, String> {
    let v: f64 = s.parse().map_err(|e: std::num::ParseFloatError| e.to_string())?;
    if v.is_finite() && v > 0.0 {
        Ok(v)
    } else {
        Err("must be a finite number above 0".to_string())
    }
}

// ============================================================================
// Main
// ============================================================================

/// Longest wait for leftover background work once a command has finished.
const SHUTDOWN_GRACE: Duration = Duration::from_secs(10);
/// Bound on the instrument registry fetch that precedes configured commands.
const INSTRUMENTS_BUDGET: Duration = Duration::from_secs(60);
/// How long the `agent` daemon retries the instrument registry before it refuses to start.
const DAEMON_REGISTRY_BUDGET: Duration = Duration::from_secs(300);
/// Registry retry pacing: waits double from 2s to 30s; no attempt starts with under 1s left.
const REGISTRY_BACKOFF: Backoff = Backoff {
    first: Duration::from_secs(2),
    max: Duration::from_secs(30),
    floor: Duration::from_secs(1),
};
/// Bound on the anonymous `info network` query.
const NETWORK_INFO_BUDGET: Duration = Duration::from_secs(90);
/// How long the terminal prompt waits for the private key.
const KEY_PROMPT_TIMEOUT: Duration = Duration::from_secs(300);
/// Longest wait for one `stty` run on the terminal.
#[cfg(unix)]
const STTY_WAIT: Duration = Duration::from_secs(2);

/// `ETHEREUM_RPC_URL` as the shell exported it, before an explicit env file may replace it.
static SHELL_ETHEREUM_RPC: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();

/// Signer mode's start: the agent.toml its config holds, and its store; unset in disk mode.
struct SignerStart {
    agent_toml: Option<agent_logic::store::EnvValue>,
    store: agent_logic::store::StoreHandle,
}

static SIGNER_START: std::sync::OnceLock<SignerStart> = std::sync::OnceLock::new();
/// How long reading the agent's config from its signer may take.
const SIGNER_START_LIMIT: Duration = Duration::from_secs(30);
/// How long the store's last releases may take once the work is done.
const STORE_STOP_LIMIT: Duration = Duration::from_secs(10);
/// How agent.toml from the store is named in errors.
const STORE_AGENT_TOML: &str = "the store's agent.toml";
/// The exit code when another holder takes the agent's lease, so its unit starts it again.
const LEASE_LOST_EXIT: i32 = 75;
/// How long the releases may take when the agent's lease is lost, since the work goes on meanwhile.
const LEASE_LOST_STOP_LIMIT: Duration = Duration::from_secs(2);
/// The log lines' share of that stop.
const LEASE_LOST_LOG_LIMIT: Duration = Duration::from_millis(200);

/// In signer mode, sends the queued log lines, releases the store's leases and stops it within `limit`.
fn stop_store(limit: Duration) {
    if let Some(start) = SIGNER_START.get()
        && let Err(e) = start.store.shutdown(limit)
    {
        tracing::warn!("the store stopped late: {e:#}");
    }
}

/// As `stop_store`, giving the log lines `logs` of the `limit`.
fn stop_store_with_logs(limit: Duration, logs: Duration) {
    if let Some(start) = SIGNER_START.get()
        && let Err(e) = start.store.shutdown_with_logs(limit, logs)
    {
        tracing::warn!("the store stopped late: {e:#}");
    }
}

/// In signer mode the store also gets the command's last error; the console shows it once, on stderr.
fn log_last_error(text: &str) {
    if SIGNER_START.get().is_some() {
        tracing::error!(target: agent_logic::logging::STORE_ONLY, "{text}");
    }
}

#[expect(unsafe_code, reason = "first in main, before any other thread")]
fn main() -> Result<()> {
    // SAFETY: first in main; no thread has started, and the process was given these pipes to own.
    unsafe { cloud_agent::control::prompt::take_pipes() }?;
    agent_logic::memory::configure_allocator();
    let mut cli = Cli::parse();
    if let Commands::Airgap { command } = &cli.command {
        // Offline: no env file, config, logging or network.
        refuse_agent_flags(&cli, "airgap commands")?;
        return run_on_runtime(cloud_agent::ceremony::airgap::run(command.clone()), SHUTDOWN_GRACE);
    }
    agent_logic::rpc_check::check_env()?;
    if let Commands::Ceremony { command: CeremonyCommands::ServerConfig { network, out } } = &cli.command {
        // The rpc's public agent config, for a signer's operator: no env file, config or keys.
        refuse_agent_flags(&cli, "ceremony server-config")?;
        return run_on_runtime(cloud_agent::ceremony::server_config::run(network, out), SHUTDOWN_GRACE);
    }
    if let Commands::Ceremony { command: CeremonyCommands::FindParty { network, root_pub, party_start, out } } = &cli.command {
        // Public facts of a party, for its recovery: no env file, config or keys.
        refuse_agent_flags(&cli, "ceremony find-party")?;
        let find = cloud_agent::ceremony::find_party::run(network, root_pub.as_deref(), party_start.as_deref(), out);
        if !run_on_runtime(find, SHUTDOWN_GRACE)? {
            std::process::exit(3);
        }
        return Ok(());
    }
    // Env and directory changes happen here, while the process is still single-threaded.
    let config_dir = match cli.config_dir.take() {
        Some(raw) => {
            let dir = config_folder(&raw)?;
            std::env::set_current_dir(&dir).map_err(|e| anyhow!("--config-dir {}: {e}", raw.display()))?;
            cli.env_file = Some(config_env_file(cli.env_file.as_deref(), &dir));
            Some(dir)
        }
        None => None,
    };
    cli.config_dir.clone_from(&config_dir);
    let onboarding = matches!(cli.command, Commands::Onboard { .. });
    // What the shell exported, before an explicit env file may replace it.
    let _ = SHELL_ETHEREUM_RPC.set(std::env::var("ETHEREUM_RPC_URL").ok());
    let loaded = load_env_file(cli.env_file.as_deref(), onboarding)?;
    // Every command that loads an env file, before anything connects (the signer included):
    // no variable the server's template may set holds a `$` or a private key.
    cloud_agent::env::check_server_values(loaded.as_ref().map(|(file, body)| (file.as_path(), body.as_slice())))?;
    choose_ethereum_rpc(&cli)?;
    start_signer_mode(matches!(cli.command, Commands::Agent { .. }))?;
    // Again, as the env file or the signer's config may set it.
    agent_logic::rpc_check::check_env()?;

    // Initialize logging (LOG_DESTINATION=console|file). `control_survey` is the target of the
    // survey's lines, which observe mode relies on: its summary of what enforcing would refuse.
    agent_logic::logging::init_logging(
        cli.verbose,
        &["cloud_agent", "agent_logic", "tx_verifier", "control_survey"],
        "cloud-agent",
    )?;
    agent_logic::panic_hook::install();

    // From here on an error reaches the store too, the agent folder's included.
    let ran = agent_folder(cli.env_file.as_deref(), onboarding)
        .and_then(agent_logic::agent_dir::set)
        .and_then(|()| run_command(cli, config_dir.as_deref()));
    if let Err(e) = &ran {
        log_last_error(&format!("{e:#}"));
    }
    stop_store(STORE_STOP_LIMIT);
    ran
}

/// Refuses the flags of an agent for `command`, which needs no agent; `airgap root-pub` has a --party of
/// its own, which the global one also shows.
fn refuse_agent_flags(cli: &Cli, command: &str) -> Result<()> {
    let own_party = matches!(cli.command, Commands::Airgap { command: AirgapCommands::RootPub { .. } });
    let given = [
        ("--party", cli.party.is_some() && !own_party),
        ("--private-key", cli.private_key.is_some()),
        ("--quote-private-key", cli.quote_private_key.is_some()),
        ("--env-file", cli.env_file.is_some()),
        ("--config-dir", cli.config_dir.is_some()),
        ("--dry-run", cli.dry_run),
        ("--force", cli.force),
        ("--confirm", cli.confirm),
    ];
    if let Some((flag, _)) = given.iter().find(|(_, set)| *set) {
        bail!("{flag} does not apply to {command}");
    }
    Ok(())
}

/// The command, once logging runs and the agent folder is set.
fn run_command(cli: Cli, config_dir: Option<&Path>) -> Result<()> {
    if let Some(dir) = config_dir {
        // Console logs share stdout with the output of the one-shot commands
        if matches!(cli.command, Commands::Agent { .. }) || agent_logic::logging::logs_to_file() {
            tracing::info!("Config folder: {}", dir.display());
        } else {
            agent_logic::errln!("Config folder: {}", dir.display());
        }
    }
    match prepare(cli)? {
        Some(job) => match run_on_runtime(job.run(), SHUTDOWN_GRACE) {
            // Something was or may have been submitted and is not finished.
            Err(e) if cloud_agent::usdcx::is_pending(&e) || cloud_agent::control::controller::is_pending(&e) => {
                let text = cloud_agent::usdcx::rpc::redact(&format!("{e:#}"));
                agent_logic::errln!("Error: {}", text);
                log_last_error(&text);
                stop_store(STORE_STOP_LIMIT);
                std::process::exit(3);
            }
            // The Ethereum endpoint may carry a key: an error shows it by its host only.
            other => other.map_err(|e| anyhow!("{}", cloud_agent::usdcx::rpc::redact(&format!("{e:?}")))),
        },
        None => Ok(()),
    }
}

/// The node in the env file that an empty `ETHEREUM_RPC_URL` in the environment hid, set while the
/// process is single-threaded, for a `usdcx` command that reads Ethereum: the file and the value.
static FILE_ETHEREUM_RPC: std::sync::OnceLock<(PathBuf, String)> = std::sync::OnceLock::new();

/// Before any thread starts: when the environment holds `ETHEREUM_RPC_URL` empty, a `usdcx` command
/// that reads Ethereum uses the node the env file names.
fn choose_ethereum_rpc(cli: &Cli) -> Result<()> {
    if !matches!(&cli.command, Commands::Usdcx { command, .. } if command.needs_ethereum()) {
        return Ok(());
    }
    let env_file = match &cli.env_file {
        Some(path) => Some(path.clone()),
        None => cloud_agent::env::find_dotenv()?,
    };
    let current = std::env::var("ETHEREUM_RPC_URL").ok();
    if let Some((file, value)) = ethereum_rpc_in_file(current.as_deref(), env_file.as_deref()) {
        use_ethereum_rpc(&value);
        let _ = FILE_ETHEREUM_RPC.set((file, value));
    }
    Ok(())
}

/// The env file's node, when `current` leaves `ETHEREUM_RPC_URL` unset and the file names one.
fn ethereum_rpc_in_file(current: Option<&str>, env_file: Option<&Path>) -> Option<(PathBuf, String)> {
    use cloud_agent::usdcx::rpc;
    if !rpc::is_unset(current) {
        return None;
    }
    let file = env_file?;
    cloud_agent::read_env_value(file, "ETHEREUM_RPC_URL")
        .filter(|v| rpc::direct_endpoint(Some(v)).is_some())
        .map(|value| (file.to_path_buf(), value))
}

/// In signer mode: the config from the signer, applied as an explicit env file is, with the
/// store's control marker; then the store. Disk mode leaves everything as it is.
#[expect(unsafe_code, reason = "startup only, before any thread starts")]
fn start_signer_mode(daemon: bool) -> Result<()> {
    use agent_logic::signer::SignerMode;
    use agent_logic::store::StoreMode;
    let get = |k: &str| std::env::var(k).ok();
    let signer = SignerMode::from_lookup(&get)?;
    if StoreMode::from_lookup(&get, &signer)? != StoreMode::Signer {
        return Ok(());
    }
    let SignerMode::Remote { link } = signer else {
        return Ok(());
    };
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .context("failed to start the runtime that reads the agent's config")?;
    let fetched = runtime.block_on(async {
        // The agent's stop signals are counted from here on; failing that, from run_configured on.
        if daemon {
            let _ = agent_logic::runner::hold_stop_signals();
        }
        tokio::time::timeout(SIGNER_START_LIMIT, agent_logic::store::start_signer(&link)).await
    });
    runtime.shutdown_timeout(Duration::from_secs(5));
    let start = fetched.map_err(|_| anyhow!("the signer at {link} gave no config in time"))??;
    let marker = start.marker.as_deref().map(|m| (agent_logic::control_store::MARKER_ENV, m));
    let pairs = start.config.env.iter().map(|(k, v)| (k.as_str(), v.as_str())).chain(marker);
    // SAFETY: the runtime above has stopped, and no other thread has started yet
    unsafe { cloud_agent::env::apply_env_pairs(pairs) }.context("the store's config")?;
    let store = agent_logic::store::StoreHandle::connect(&link, start.scope.clone())?;
    agent_logic::store::install(store.clone());
    let _ = SIGNER_START.set(SignerStart { agent_toml: start.config.agent_toml, store });
    Ok(())
}

/// agent.toml as a command that may do without it reads it: in signer mode, the config's.
fn load_lenient(path: &Path, overrides: agent_logic::config::ConfigOverrides) -> Result<BaseConfig> {
    match SIGNER_START.get() {
        Some(start) => {
            let text = start.agent_toml.as_ref().map(agent_logic::store::EnvValue::as_str);
            config::load_or_defaults_with_text(text, STORE_AGENT_TOML, overrides)
        }
        None => config::load_or_defaults_with(path, overrides),
    }
}

/// Signer mode refuses a store an import did not finish, and a folder that still holds the
/// agent's state while its store holds none.
async fn refuse_unimported_folder(store: &agent_logic::store::StoreHandle) -> Result<()> {
    let held = store.list("").await.map_err(|e| anyhow!("the store could not be listed ({})", e.code()))?;
    ensure!(
        !held.iter().any(|k| k.as_str() == agent_logic::store::IMPORT_INCOMPLETE),
        "a `cloud-agent store import` did not finish: run it again"
    );
    if let Some(mark) = held.iter().find(|k| k.as_str() == agent_logic::store::EXPORTED) {
        let to = store.get(mark).await.ok().flatten().map(|item| String::from_utf8_lossy(&item.value).trim().to_string());
        bail!(
            "this agent's state was exported to {}, where it runs in disk mode: run `cloud-agent store import --from <that \
             folder>` to run from the store again",
            to.filter(|t| !t.is_empty()).unwrap_or_else(|| "a folder".to_string())
        );
    }
    let work = std::env::current_dir().ok();
    let agent = agent_logic::agent_dir::current();
    let places: [(Option<&Path>, &[&str]); 2] = [
        (work.as_deref(), &["agent-state.json", "net-positions.json", "agent-state.json.sessions"]),
        (agent.as_deref(), &["control", "usdcx", "ceremonies", "traffic-topup-payment.json"]),
    ];
    let found: Vec<String> = places
        .iter()
        .filter_map(|(base, names)| base.map(|base| (base, *names)))
        .flat_map(|(base, names)| names.iter().map(move |name| base.join(name)))
        .filter(|path| path.exists())
        .map(|path| path.display().to_string())
        .collect();
    if found.is_empty() {
        return Ok(());
    }
    ensure!(
        !held.is_empty(),
        "this folder holds the agent's state ({}) but its store holds none: run `cloud-agent store import` first",
        found.join(", ")
    );
    Ok(())
}

/// Signer mode: the agent's lease, waited for while a replaced host still holds it, and watched,
/// since another holder taking it ends this process at once.
async fn take_agent_lease(store: &agent_logic::store::StoreHandle) -> Result<agent_logic::store::LeaseGuard> {
    let lease = store
        .lease(agent_logic::store::lease::AGENT, agent_logic::store::START_WAIT)
        .await
        .map_err(|e| match e.downcast_ref::<agent_logic::store::LeaseBusy>() {
            Some(_) => anyhow!("another agent holds this agent's lease; exiting so its unit tries again"),
            None => e,
        })?;
    let mut lost = lease.lost();
    let watch = agent_logic::supervise::try_spawn("agent lease", async move {
        while lost.changed().await.is_ok() {
            if *lost.borrow() {
                tracing::error!("another holder took the agent's lease; stopping at once");
                stop_store_with_logs(LEASE_LOST_STOP_LIMIT, LEASE_LOST_LOG_LIMIT);
                std::process::exit(LEASE_LOST_EXIT);
            }
        }
    });
    ensure!(watch.is_some(), "nothing could watch the agent's lease");
    Ok(lease)
}

/// Refuses, before any key is read, a command that loads the agent's own keys while the
/// operational signer holds them.
fn held_by_signer(command: &Commands, get: &dyn Fn(&str) -> Option<String>) -> Result<()> {
    let (name, instead) = match command {
        Commands::Key { .. } => ("key", "use `cloud-agent ceremony status` or `cloud-agent ceremony run`"),
        Commands::Hosting { .. } => ("hosting", "use `cloud-agent ceremony status` or `cloud-agent ceremony run`"),
        Commands::Onboard { .. } => ("onboard", "its onboarding runs as a ceremony of the signer's record"),
        _ => return Ok(()),
    };
    if agent_logic::signer::SignerMode::names_remote(get) {
        bail!("`cloud-agent {name}` does not run here: the operational signer holds this agent's keys; {instead}");
    }
    Ok(())
}

/// Default Tokio async worker threads when `TOKIO_WORKER_THREADS` is unset.
///
/// Guarantees multi-threaded execution (2 async workers) across 2-vCPU shared hosts
/// while avoiding 8-16 idle worker threads and glibc arena sprawl on larger boxes.
const DEFAULT_WORKER_THREADS: usize = 2;
/// Upper bound on Tokio's blocking thread pool (each thread uses an 8 MiB stack).
const DEFAULT_MAX_BLOCKING_THREADS: usize = 16;
/// Idle timeout for exited blocking-pool threads.
const BLOCKING_THREAD_KEEP_ALIVE: Duration = Duration::from_secs(15);

/// Run `work` on a multi-threaded runtime; leftover tasks get `grace` to stop.
fn run_on_runtime<T>(work: impl Future<Output = Result<T>>, grace: Duration) -> Result<T> {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    // 8 MiB worker/blocking stacks prevent stack overflow when large ML-DSA-65 keys
    // (~2 KiB public / ~4 KiB expanded secret) flow through deep async state machines.
    builder.thread_stack_size(8 * 1024 * 1024);
    // Set explicitly: tokio panics on a bad TOKIO_WORKER_THREADS it reads itself
    let workers = worker_threads(std::env::var_os("TOKIO_WORKER_THREADS"))?.unwrap_or(DEFAULT_WORKER_THREADS);
    builder
        .worker_threads(workers)
        .max_blocking_threads(DEFAULT_MAX_BLOCKING_THREADS)
        .thread_keep_alive(BLOCKING_THREAD_KEEP_ALIVE);
    let runtime = start_runtime(|| builder.enable_all().build())?;
    let result = runtime.block_on(work);
    runtime.shutdown_timeout(grace);
    result
}

/// Build the runtime; tokio panics instead of erroring when its first worker thread cannot start.
fn start_runtime(
    build: impl FnOnce() -> std::io::Result<tokio::runtime::Runtime>,
) -> Result<tokio::runtime::Runtime> {
    match std::panic::catch_unwind(std::panic::AssertUnwindSafe(build)) {
        Ok(built) => built.context("failed to start the async runtime"),
        Err(payload) => Err(anyhow!(
            "failed to start the async runtime: {}",
            agent_logic::supervise::panic_message(payload.as_ref())
        )),
    }
}

/// Largest accepted `TOKIO_WORKER_THREADS`.
const MAX_WORKER_THREADS: usize = 1024;

/// `TOKIO_WORKER_THREADS`: unset leaves tokio's default; anything but 1..=1024 is an error.
fn worker_threads(raw: Option<std::ffi::OsString>) -> Result<Option<usize>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let text = raw
        .to_str()
        .ok_or_else(|| anyhow!("TOKIO_WORKER_THREADS is not valid unicode"))?
        .trim();
    match text.parse::<usize>() {
        Ok(n) if (1..=MAX_WORKER_THREADS).contains(&n) => Ok(Some(n)),
        _ => bail!("TOKIO_WORKER_THREADS={text:?} must be a whole number in 1..={MAX_WORKER_THREADS}"),
    }
}

/// `--config-dir` as an absolute path; it must name an existing folder.
fn config_folder(raw: &Path) -> Result<PathBuf> {
    let dir = std::fs::canonicalize(raw).map_err(|e| anyhow!("--config-dir {}: {e}", raw.display()))?;
    if !dir.is_dir() {
        bail!("--config-dir {}: not a folder", raw.display());
    }
    Ok(dir)
}

/// The env file of a config folder: `--env-file` resolved inside it, else its `.env`.
/// It is then loaded as an explicit `--env-file`.
fn config_env_file(env_file: Option<&Path>, dir: &Path) -> PathBuf {
    dir.join(env_file.unwrap_or(Path::new(".env")))
}

/// Where onboard writes agent.toml: the -c path under --config-dir, where `agent` reads it,
/// else beside the env file.
fn onboard_agent_toml(config: &Path, env_file: &Path, in_config_dir: bool) -> PathBuf {
    if in_config_dir {
        return config.to_path_buf();
    }
    env_file.parent().unwrap_or(Path::new(".")).join("agent.toml")
}

/// An explicit `--env-file` overrides variables already set in the environment;
/// the default `.env` search only fills in unset ones. Returns the file loaded and its body.
#[expect(unsafe_code, reason = "startup only, before any thread starts")]
fn load_env_file(path: Option<&Path>, onboarding: bool) -> Result<Option<(PathBuf, Zeroizing<Vec<u8>>)>> {
    let (file, overwrite) = match path {
        Some(path) if path.exists() => (path.to_path_buf(), true),
        // onboard creates the env file itself — a missing target is expected
        Some(_) if onboarding => return Ok(None),
        Some(path) => bail!("env file not found: {}", path.display()),
        None => match cloud_agent::env::find_dotenv()? {
            Some(found) => (found, false),
            None => return Ok(None),
        },
    };
    let body = cloud_agent::env::read_env_file(&file)?;
    // SAFETY: first thing in main; no runtime or other thread has started yet
    let applied = unsafe { cloud_agent::env::apply_env_file(&body, overwrite) };
    applied.with_context(|| format!("Failed to load env file {}", file.display()))?;
    Ok(Some((file, body)))
}

/// The agent folder: the directory of the env file in use (`--env-file`, onboard's `.env`,
/// else the one the search finds), else the current directory.
fn agent_folder(env_file: Option<&Path>, onboarding: bool) -> Result<PathBuf> {
    let file = match env_file {
        Some(path) => Some(path.to_path_buf()),
        None if onboarding => Some(PathBuf::from(".env")),
        None => cloud_agent::env::find_dotenv()?,
    };
    agent_logic::agent_dir::of_env_file(file.as_deref())
}

/// Global flags passed through to the command.
#[derive(Clone, Copy, Default)]
struct Flags {
    verbose: bool,
    dry_run: bool,
    force: bool,
    confirm: bool,
}

/// Work that needs the async runtime, decided before the runtime starts.
enum Job {
    Onboard(Box<OnboardArgs>),
    OnboardComposite(Box<OnboardCompositeArgs>),
    Key { base_dir: PathBuf, env_file: Option<PathBuf>, command: KeyCommands },
    Hosting { base_dir: PathBuf, env_file: Option<PathBuf>, command: HostingCommands },
    NetworkInfo { grpc_url: String },
    Controller(Box<ControllerCommands>, ControllerOptions),
    Store(cloud_agent::store_cmd::StoreCommands),
    Command(Box<ConfiguredCommand>),
}

struct OnboardCompositeArgs {
    base_dir: PathBuf,
    env_file: PathBuf,
    agent_toml: PathBuf,
    target: OnboardTarget,
    party: Option<String>,
    agent_name: String,
    email: Option<String>,
    invite_code: String,
    poll_interval: u64,
    timeout: u64,
    usdcx: UsdcxOnboarding,
    opts: CompositeOnboardOptions,
}

struct OnboardArgs {
    target: OnboardTarget,
    party: Option<String>,
    key: Option<Zeroizing<String>>,
    key_spec: Option<PartyKeySpec>,
    replace_refused_key: bool,
    invite_code: String,
    agent_name: String,
    email: Option<String>,
    env_file: PathBuf,
    agent_toml: PathBuf,
    poll_interval: u64,
    timeout: u64,
    usdcx: UsdcxOnboarding,
    no_link: bool,
}

/// A command with its loaded config.
struct ConfiguredCommand {
    config: BaseConfig,
    command: Commands,
    flags: Flags,
    quote_for_atomic: Option<Zeroizing<String>>,
    /// The Ethereum key typed for `usdcx deposit` (never stored).
    eth_key: Option<Zeroizing<String>>,
    /// The env file in use, where the control marker is recorded.
    env_file: Option<PathBuf>,
}

impl Job {
    async fn run(self) -> Result<()> {
        match self {
            Job::Onboard(args) => {
                let OnboardArgs {
                    target,
                    party,
                    key,
                    key_spec,
                    replace_refused_key,
                    invite_code,
                    agent_name,
                    email,
                    env_file,
                    agent_toml,
                    poll_interval,
                    timeout,
                    usdcx,
                    no_link,
                } = *args;
                let polling = OnboardPolling {
                    interval: Duration::from_secs(poll_interval),
                    limit: Duration::from_secs(timeout),
                };
                Box::pin(run_onboard_with_link(
                    target,
                    party,
                    key,
                    key_spec,
                    replace_refused_key,
                    invite_code,
                    agent_name,
                    email,
                    env_file,
                    agent_toml,
                    polling,
                    usdcx,
                    no_link,
                ))
                .await
            }
            Job::OnboardComposite(args) => {
                let OnboardCompositeArgs {
                    base_dir,
                    env_file,
                    agent_toml,
                    target,
                    party,
                    agent_name,
                    email,
                    invite_code,
                    poll_interval,
                    timeout,
                    usdcx,
                    opts,
                } = *args;
                let polling = OnboardPolling {
                    interval: Duration::from_secs(poll_interval),
                    limit: Duration::from_secs(timeout),
                };
                Box::pin(run_onboard_composite(
                    &base_dir,
                    &env_file,
                    &agent_toml,
                    &target,
                    party.as_deref(),
                    &agent_name,
                    email.as_deref(),
                    &invite_code,
                    polling,
                    usdcx,
                    &opts,
                ))
                .await
                .map(|_| ())
            }
            Job::Key { base_dir, env_file, command } => {
                Box::pin(run_key_command(&base_dir, env_file.as_deref(), command)).await
            }
            Job::Hosting { base_dir, env_file, command } => {
                Box::pin(run_hosting_command(&base_dir, env_file.as_deref(), command)).await
            }
            Job::NetworkInfo { grpc_url } => {
                Box::pin(network_info_within(&grpc_url, NETWORK_INFO_BUDGET)).await
            }
            Job::Controller(command, options) => {
                Box::pin(cloud_agent::control::run_controller(*command, options)).await
            }
            Job::Store(command) => Box::pin(cloud_agent::store_cmd::run(command, &mut std::io::stdout())).await,
            Job::Command(command) => Box::pin(run_configured(*command)).await,
        }
    }
}

/// Startup work that runs before the runtime: commands that need no runtime,
/// the key prompt, config load and the env scrub.
fn prepare(mut cli: Cli) -> Result<Option<Job>> {
    let nonblank = |s: String| (!s.trim().is_empty()).then_some(s);
    let top_party_was_blank = cli.party.as_ref().is_some_and(|s| s.trim().is_empty());
    let top_party = cli.party.take().and_then(nonblank);
    let top_key_was_blank = cli.private_key.as_ref().is_some_and(|s| s.trim().is_empty());
    let top_key = cli.private_key.take().and_then(nonblank).map(Zeroizing::new);
    let top_quote = cli
        .quote_private_key
        .take()
        .and_then(nonblank)
        .map(Zeroizing::new);
    let flags = Flags {
        verbose: cli.verbose,
        dry_run: cli.dry_run,
        force: cli.force,
        confirm: cli.confirm,
    };
    // Before the registry load, so a refused dry run makes no connection
    if flags.dry_run && matches!(cli.command, Commands::Agent { .. }) {
        anyhow::bail!(cloud_agent::AGENT_DRY_RUN_REFUSAL);
    }
    if flags.dry_run
        && let Some(name) = dry_run_refused(&cli.command)
    {
        bail!(
            "--dry-run does not apply to `{name}` commands: they would run for real; run them without --dry-run"
        );
    }
    held_by_signer(&cli.command, &|name| std::env::var(name).ok())?;

    // Handle commands that don't need config first
    if let Commands::GeneratePrivateKey { key_spec } = &cli.command {
        return match key_spec.to_single_party_key_spec() {
            Some(single) => run_generate_private_key(single).map(|()| None),
            None => run_generate_composite_key().map(|()| None),
        };
    }
    if let Commands::Key { command } = cli.command {
        let base_dir = agent_logic::agent_dir::current().unwrap_or_else(|| PathBuf::from("."));
        scrub_private_key_env();
        return Ok(Some(Job::Key { base_dir, env_file: cli.env_file, command }));
    }
    if let Commands::Hosting { command } = cli.command {
        let base_dir = agent_logic::agent_dir::current().unwrap_or_else(|| PathBuf::from("."));
        scrub_private_key_env();
        return Ok(Some(Job::Hosting { base_dir, env_file: cli.env_file, command }));
    }
    if let Commands::Store { command } = cli.command {
        // It moves state before anything else may write to the store: no session, no attach.
        return Ok(Some(Job::Store(command)));
    }
    if let Commands::Controller { command } = cli.command {
        // Controller mode never loads an agent key or the agent's config.
        let given = [
            ("--party", top_party.is_some()),
            ("--private-key", top_key.is_some()),
            ("--quote-private-key", top_quote.is_some()),
            ("--force", flags.force),
            ("--confirm", flags.confirm),
        ];
        if let Some((flag, _)) = given.iter().find(|(_, set)| *set) {
            bail!("{flag} does not apply to `controller`: it signs with its own key and never with the agent's");
        }
        let options = ControllerOptions {
            config: cli.config,
            dry_run: flags.dry_run,
            local_party: std::env::var("PARTY_AGENT").ok().filter(|p| !p.trim().is_empty()),
            chain: std::env::var("CANTON_CHAIN").ok().filter(|c| !c.trim().is_empty()),
            wait: Default::default(),
        };
        scrub_private_key_env();
        return Ok(Some(Job::Controller(Box::new(command), options)));
    }

    if let Commands::Onboard {
        network,
        rpc,
        party,
        private_key,
        key_spec,
        confirming_hosts,
        observing_hosts,
        confirmation_threshold,
        hosting_bundle_dir,
        replace_refused_key,
        invite_code,
        agent_name,
        email,
        poll_interval,
        timeout,
        no_usdcx,
        no_usdcx_pre_approval,
        no_link,
        require_package_ids,
    } = cli.command
    {
        // Before the key prompt: a refused network writes nothing.
        let target = OnboardTarget::resolve(network.as_deref(), rpc)?;
        if email.is_some() {
            agent_logic::errln!("{EMAIL_IGNORED}");
        }
        let env_file = cli.env_file.unwrap_or_else(|| PathBuf::from(".env"));
        let agent_toml = onboard_agent_toml(&cli.config, &env_file, cli.config_dir.is_some());
        if matches!(key_spec, Some(CliKeySpec::Composite)) {
            if private_key.is_some() || top_key.is_some() {
                bail!("--private-key cannot be used with --key-spec composite (composite generates 4 keys into .env)");
            }
            let base_dir = env_file
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(Path::to_path_buf)
                .unwrap_or_else(|| PathBuf::from("."));
            scrub_private_key_env();
            return Ok(Some(Job::OnboardComposite(Box::new(OnboardCompositeArgs {
                base_dir,
                env_file,
                agent_toml,
                target,
                party: party.or(top_party),
                agent_name,
                email: email.and_then(nonblank),
                invite_code,
                poll_interval,
                timeout,
                usdcx: usdcx_onboarding(no_usdcx, no_usdcx_pre_approval),
                opts: CompositeOnboardOptions {
                    confirming_hosts,
                    observing_hosts,
                    confirmation_threshold,
                    hosting_bundle_dir,
                    required_package_ids: require_package_ids,
                    no_link,
                },
            }))));
        }
        if !confirming_hosts.is_empty()
            || !observing_hosts.is_empty()
            || confirmation_threshold.is_some()
            || hosting_bundle_dir.is_some()
        {
            bail!(
                "--confirming-host, --observing-host, --confirmation-threshold, and --hosting-bundle-dir require --key-spec composite"
            );
        }
        let party = party.or(top_party);
        if private_key.as_deref().is_some_and(|k| k.trim().is_empty()) {
            bail!("Private key is empty");
        }
        let mut key = private_key.and_then(nonblank).map(Zeroizing::new).or(top_key);
        if key.is_none() && top_key_was_blank {
            bail!("Private key is empty");
        }
        let env_set = |name: &str| read_env_value(&env_file, name).is_some_and(|v| !v.is_empty());
        // An identity is known once a party or public key is recorded; the key then
        // comes from the flags, the process environment, or a prompt.
        let identity_known =
            party.is_some() || env_set("PARTY_AGENT") || env_set("PARTY_AGENT_PUBLIC_KEY");
        if identity_known
            && !replace_refused_key
            && key.is_none()
            && !read_env_secret(&env_file, "PARTY_AGENT_PRIVATE_KEY")
                .is_some_and(|v| !v.is_empty())
        {
            key = match std::env::var("PARTY_AGENT_PRIVATE_KEY").ok().and_then(nonblank) {
                Some(k) => Some(Zeroizing::new(k)),
                None => Some(prompt_private_key()?),
            };
        }
        scrub_private_key_env();
        return Ok(Some(Job::Onboard(Box::new(OnboardArgs {
            target,
            party,
            key,
            key_spec: key_spec.and_then(CliKeySpec::to_single_party_key_spec),
            replace_refused_key,
            invite_code,
            agent_name,
            email: email.and_then(nonblank),
            env_file,
            agent_toml,
            poll_interval,
            timeout,
            usdcx: usdcx_onboarding(no_usdcx, no_usdcx_pre_approval),
            no_link,
        }))));
    }

    // These read public network data or generate an unrelated key, so they must
    // not demand — or prompt for — an agent private key.
    match &cli.command {
        Commands::Atomic { command: AtomicCommands::Keygen } => {
            return run_atomic_keygen(top_quote.as_ref().map(|k| k.as_str())).map(|()| None);
        }
        Commands::Info { command: InfoCommands::Party } => {
            if top_key_was_blank {
                scrub_private_key_env();
                bail!("Private key is empty");
            }
            if top_party_was_blank {
                scrub_private_key_env();
                bail!("Party ID is empty");
            }
            let explicit_env = cli.env_file.is_some() || cli.config_dir.is_some();
            let info_env_file = match (&cli.env_file, &cli.config_dir) {
                (env, Some(dir)) => Some(config_env_file(env.as_deref(), dir)),
                (Some(path), None) => Some(path.clone()),
                (None, None) => None,
            };
            let result = cloud_agent::run_info_party(
                info_env_file.as_deref(),
                explicit_env,
                top_party.as_deref(),
                top_key.as_ref().map(|k| k.as_str()),
            );
            scrub_private_key_env();
            return result.map(|()| None);
        }
        Commands::Info { command: InfoCommands::Network } => {
            let grpc_url = std::env::var("ORDERBOOK_GRPC_URL")
                .context("ORDERBOOK_GRPC_URL env var is required")?;
            return Ok(Some(Job::NetworkInfo { grpc_url }));
        }
        _ => {}
    }

    // `Agent` runs the full market-making loop and needs agent.toml to be present
    // and populated. All other subcommands work with serde defaults if the file
    // is missing (buy/sell/faucet/transfer/etc. only touch env-sourced fields).
    let needs_agent_toml = matches!(cli.command, Commands::Agent { .. });

    // Only the `atomic` commands need the quote key after config load.
    let quote_for_atomic = if matches!(cli.command, Commands::Atomic { .. }) {
        top_quote.clone()
    } else {
        None
    };
    // `sign` with its own key needs no agent identity at all.
    if let Commands::Sign { mut command } = cli.command {
        let local_raw = match &mut command {
            SignCommands::Multihash { private_key, .. }
            | SignCommands::Message { private_key, .. }
            | SignCommands::Binary { private_key, .. } => private_key.take().map(Zeroizing::new),
        };
        let local = match local_raw {
            Some(k) if k.trim().is_empty() => bail!("Private key is empty"),
            other => other,
        };
        let key = match (local, top_key) {
            (Some(k), _) => Some(k),
            (None, Some(k)) => Some(k),
            (None, None) if top_key_was_blank => bail!("Private key is empty"),
            (None, None) => None,
        };
        let signed = match key {
            Some(k) => run_sign_standalone(command, &k),
            None => {
                let overrides = resolve_key_overrides(top_party, None, top_quote)?;
                run_sign(load_lenient(&cli.config, overrides)?, command)
            }
        };
        return signed.map(|()| None);
    }

    let overrides = resolve_key_overrides(top_party, top_key, top_quote)?;
    let env_file = match &cli.env_file {
        Some(path) => Some(path.clone()),
        None => cloud_agent::env::find_dotenv()?,
    };

    let base_config = if let Some(start) = SIGNER_START.get().filter(|_| needs_agent_toml) {
        let text = start
            .agent_toml
            .as_ref()
            .ok_or_else(|| anyhow!("the store's config holds no agent.toml; `cloud-agent agent` needs one"))?;
        config::load_with_text(text.as_str(), STORE_AGENT_TOML, overrides)?
    } else if SIGNER_START.get().is_some() {
        load_lenient(&cli.config, overrides)?
    } else if needs_agent_toml {
        if !cli.config.exists() {
            tracing::warn!(
                "agent.toml not found at {}. This file is required for `cloud-agent agent`.",
                cli.config.display()
            );
        }
        config::load_with(&cli.config, overrides)
            .with_context(|| format!("Failed to load config from {:?}", cli.config))?
    } else {
        config::load_or_defaults_with(&cli.config, overrides)
            .with_context(|| format!("Failed to load config from {:?}", cli.config))?
    };

    scrub_private_key_env();

    // A `usdcx` command that reads Ethereum uses the node ETHEREUM_RPC_URL names, else the rpc.
    if let Commands::Usdcx { network, command, .. } = &cli.command
        && command.needs_ethereum()
        && cloud_agent::usdcx::eth_network(network.as_deref(), &base_config).is_some()
    {
        use cloud_agent::usdcx::rpc;
        let current = std::env::var("ETHEREUM_RPC_URL").ok();
        let mut noted = false;
        if let Some((file, value)) = FILE_ETHEREUM_RPC.get().filter(|(_, v)| current.as_deref() == Some(v.as_str())) {
            // An empty variable in the environment hid this node in the env file: it was set at the start.
            agent_logic::errln!("{}", rpc::hidden_note(value, file));
        } else if cli.env_file.is_some()
            && let rpc::InEffect::Public(old) = rpc::in_effect(current.as_deref())
            && let Some(exported) = SHELL_ETHEREUM_RPC
                .get()
                .cloned()
                .flatten()
                .filter(|v| rpc::direct_endpoint(Some(v)).is_some())
        {
            // An explicit env file wins over the shell: say so when its old default hides an export.
            agent_logic::errln!("{}", rpc::override_note(old, &exported, env_file.as_deref()));
            noted = true;
        }
        if !noted && !flags.dry_run && rpc::direct_endpoint(current.as_deref()).is_none() {
            let old = match rpc::in_effect(current.as_deref()) {
                rpc::InEffect::Public(old) => Some(old),
                rpc::InEffect::Unset | rpc::InEffect::Custom(_) => None,
            };
            agent_logic::errln!("{}", rpc::command_note(old));
        }
    }

    // `usdcx deposit` sends from Ethereum with a key typed here, before
    // anything runs; it lives only in memory and is zeroized on drop.
    let eth_key = match &cli.command {
        Commands::Usdcx { command, .. } if command.needs_ethereum_key() && !flags.dry_run => {
            Some(prompt_ethereum_key()?)
        }
        _ => None,
    };

    Ok(Some(Job::Command(Box::new(ConfiguredCommand {
        config: base_config,
        command: cli.command,
        flags,
        quote_for_atomic,
        eth_key,
        env_file,
    }))))
}

#[expect(unsafe_code, clippy::disallowed_methods, reason = "startup only, before any thread starts")]
fn use_ethereum_rpc(url: &str) {
    // SAFETY: called before the signer's and the log threads start; no other thread runs yet.
    unsafe { std::env::set_var("ETHEREUM_RPC_URL", url) };
}

#[expect(unsafe_code, clippy::disallowed_methods, reason = "startup only, before the runtime starts")]
fn scrub_private_key_env() {
    // The sealed copy inside the config is the only one needed from here on.
    // SAFETY: no other thread reads the environment at this point.
    unsafe {
        std::env::remove_var("PARTY_AGENT_PRIVATE_KEY");
        std::env::remove_var("PARTY_AGENT_OP_P384_PRIVATE_KEY");
        std::env::remove_var("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY");
        std::env::remove_var("PARTY_AGENT_ROOT_P384_PRIVATE_KEY");
        std::env::remove_var("PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY");
    };
}

async fn run_configured(job: ConfiguredCommand) -> Result<()> {
    let ConfiguredCommand { config: mut base_config, command, flags, quote_for_atomic, eth_key, env_file } = job;

    // The daemon's stop signals are counted from here on (in signer mode, since the start): one before
    // or during the waits below ends the start, and one after them reaches the agent's own watcher.
    let daemon = matches!(command, Commands::Agent { .. });
    if daemon && let Err(e) = agent_logic::runner::watch_stop_signals() {
        tracing::warn!("Ctrl-C and SIGTERM are watched only once the agent runs: {e}");
    }

    // Checks that need no network fail before any registry wait
    preflight(&base_config, &command)?;

    // In signer mode nothing runs on a folder the store has not imported, and the daemon's
    // lease comes before anything writes.
    let agent_lease = match agent_logic::store::installed() {
        Some(store) => {
            refuse_unimported_folder(&store).await?;
            match &command {
                Commands::Agent { .. } => match agent_logic::runner::unless_stopped(take_agent_lease(&store)).await {
                    Some(lease) => Some(lease?),
                    None => return stopped_before_start(),
                },
                _ => None,
            }
        }
        None => None,
    };

    // Activate 1-hour ML-DSA-65 session before control::attach and load_registry so
    // daemon startup and all network CLI subcommands authenticate via `sid` from RPC #1.
    // Skip `control` commands so `control show --offline` makes zero network calls.
    // A dry run archives no session certificate beside the state file.
    if session_up_front(&command) {
        let session = async {
            agent_logic::transport::wait_for_proof(&base_config.orderbook_grpc_url).await?;
            agent_logic::signer::SessionManager::ensure_for_config(
                &base_config,
                (!flags.dry_run).then_some(std::path::Path::new("agent-state.json")),
                None,
            )
            .await
        };
        match agent_logic::runner::unless_stopped(session).await {
            Some(opened) => opened?,
            None => return stopped_before_start(),
        }
    }

    // A linked agent refuses to run on a missing, stale or forked control log; control
    // commands open the store themselves (restore must work while it is missing).
    if let Some(opts) = attach_options(&command, flags) {
        cloud_agent::control::attach(&base_config, opts).await?;
    }

    // Instrument registry (CC → Amulet + DSO, USDC → registry, …) from orderbook-rpc;
    // `registry_need` decides whether a failure stops the command or is only logged.
    let loading = load_registry(&mut base_config, registry_need(&command), REGISTRY_BACKOFF);
    match agent_logic::runner::unless_stopped(loading).await {
        Some(loaded) => loaded?,
        None => return stopped_before_start(),
    }
    if daemon && agent_logic::runner::stop_requested() {
        return stopped_before_start();
    }
    let base_config = base_config;

    // Install the best-effort error reporter (ReportErrors -> orderbook-rpc)
    // for EVERY command before dispatch — the production `agent` path never
    // enters a fill loop, so initializing only there (or in the unused
    // cancel_settlement path) left all agent error hooks as silent no-ops.
    // Idempotent; a no-op for commands that never report.
    agent_logic::error_reporter::init_from_config(&base_config);

    let ran = dispatch(base_config, command, flags, quote_for_atomic, eth_key, env_file).await;
    if let Some(lease) = agent_lease
        && let Err(e) = lease.release().await
    {
        tracing::warn!("the agent's lease was not released; it runs out by itself: {e:#}");
    }
    ran
}

/// A Ctrl-C or SIGTERM came before the agent started: nothing to stop but the start.
fn stopped_before_start() -> Result<()> {
    tracing::warn!("Ctrl-C or SIGTERM received before the agent started; exiting");
    Ok(())
}

/// Whether the session opens before the command runs; ceremony clients open their own, and a
/// party still being onboarded has no op-cert to open one with.
fn session_up_front(command: &Commands) -> bool {
    !matches!(command, Commands::Control { .. } | Commands::Ceremony { .. })
}

/// How a configured command attaches to the control log; `None` for the control commands.
fn attach_options(command: &Commands, flags: Flags) -> Option<cloud_agent::control::AttachOptions> {
    use cloud_agent::control::{AttachOptions, Purpose};
    match command {
        Commands::Control { .. } => None,
        Commands::Agent { no_reject, .. } => {
            Some(AttachOptions { purpose: Purpose::Agent, force: flags.force, no_reject: *no_reject })
        }
        Commands::Sign { .. } => Some(AttachOptions { purpose: Purpose::Sign, force: flags.force, no_reject: false }),
        _ => Some(AttachOptions { purpose: Purpose::Other, force: flags.force, no_reject: false }),
    }
}

/// [`populate_instruments`] bounded by `budget`; an elapsed fetch leaves `config` as it was.
async fn populate_instruments_within(config: &mut BaseConfig, budget: Duration) -> Result<()> {
    tokio::time::timeout(budget, populate_instruments(config))
        .await
        .map_err(|_| anyhow!("no response within {budget:?}"))?
}

/// The startup checks the daemon and the fill loop would only run after the registry wait.
fn preflight(config: &BaseConfig, command: &Commands) -> Result<()> {
    match command {
        Commands::Agent { orders_only, .. } => {
            cloud_agent::env::validate()?;
            cloud_agent::agent_preflight(config, *orders_only)
        }
        Commands::Buy { .. } | Commands::Sell { .. } => cloud_agent::env::validate(),
        _ => Ok(()),
    }
}

/// How a command depends on the instrument registry.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RegistryNeed {
    /// Retry for up to this long, then refuse to run without a usable registry.
    Required(Duration),
    /// One bounded attempt; an instrument it lacks fails where it is used.
    BestEffort,
    /// No attempt: the command never reads the registry.
    Skip,
}

/// Commands that settle trades or put registry admins on the ledger require the registry.
fn registry_need(command: &Commands) -> RegistryNeed {
    match command {
        Commands::Agent { .. } => RegistryNeed::Required(DAEMON_REGISTRY_BUDGET),
        Commands::Buy { .. } | Commands::Sell { .. } => RegistryNeed::Required(INSTRUMENTS_BUDGET),
        Commands::Atomic { command } => match command {
            AtomicCommands::Setup { .. }
            | AtomicCommands::Split { .. }
            | AtomicCommands::Venue {
                command: AtomicVenueCommands::Create { .. },
            } => RegistryNeed::Required(INSTRUMENTS_BUDGET),
            AtomicCommands::Keygen
            | AtomicCommands::Tickets { .. }
            | AtomicCommands::Status { .. }
            | AtomicCommands::Venue {
                command:
                    AtomicVenueCommands::List
                    | AtomicVenueCommands::RotateKey { .. }
                    | AtomicVenueCommands::Retire { .. },
            } => RegistryNeed::BestEffort,
        },
        Commands::Info { .. }
        | Commands::Preapproval { .. }
        | Commands::Subscription { .. }
        | Commands::Transfer { .. }
        | Commands::Sign { .. }
        | Commands::UserService { .. }
        | Commands::Faucet { .. }
        | Commands::Usdcx { .. }
        | Commands::Controller { .. }
        | Commands::Store { .. }
        | Commands::Key { .. }
        | Commands::Hosting { .. }
        | Commands::GeneratePrivateKey { .. }
        | Commands::Onboard { .. } => RegistryNeed::BestEffort,
        // `control show --offline` must make no connection
        Commands::Control { .. } | Commands::Airgap { .. } | Commands::Ceremony { .. } => RegistryNeed::Skip,
    }
}

/// Retry pacing: waits double from `first` up to `max`, and no attempt starts
/// with less than `floor` of the budget left.
#[derive(Clone, Copy, Debug)]
struct Backoff {
    first: Duration,
    max: Duration,
    floor: Duration,
}

/// Fill the instrument registry as `need` demands; a required one must also pass
/// validation, or the command stops.
async fn load_registry(
    config: &mut BaseConfig,
    need: RegistryNeed,
    backoff: Backoff,
) -> Result<()> {
    let budget = match need {
        RegistryNeed::Required(budget) => budget,
        RegistryNeed::Skip => return Ok(()),
        RegistryNeed::BestEffort => {
            if let Err(e) = populate_instruments_within(config, INSTRUMENTS_BUDGET).await {
                tracing::warn!("Failed to populate instrument registry from RPC: {:#}", e);
            }
            return Ok(());
        }
    };
    let base = config.clone();
    let loaded = retry_within(
        "Instrument registry load",
        budget,
        INSTRUMENTS_BUDGET,
        backoff,
        || {
            let mut scratch = base.clone();
            async move {
                populate_instruments(&mut scratch).await?;
                usable_registry(scratch)
            }
        },
    )
    .await;
    match loaded {
        Ok(loaded) => {
            *config = loaded;
            Ok(())
        }
        Err(e) => {
            tracing::error!("Refusing to run without a usable instrument registry: {e:#}");
            Err(e.context(
                "instrument registry unavailable: settlement verification needs every instrument's registry admin",
            ))
        }
    }
}

/// `config` once its registry passes validation; a failure says the listing itself loaded.
fn usable_registry(config: BaseConfig) -> Result<BaseConfig> {
    config
        .validate_instrument_registry()
        .context("listing loaded but unusable")?;
    Ok(config)
}

/// Run `attempt` until it succeeds or `budget` runs out; each try gets at most
/// `per_try`, and giving up reports the last failure.
async fn retry_within<T, F, Fut>(
    what: &str,
    budget: Duration,
    per_try: Duration,
    backoff: Backoff,
    mut attempt: F,
) -> Result<T>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<T>>,
{
    let deadline = agent_logic::clock::deadline_after(budget);
    let mut wait = backoff.first;
    let mut tries: u32 = 0;
    loop {
        tries = tries.saturating_add(1);
        let bound = per_try.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
        let failure = match tokio::time::timeout(bound, attempt()).await {
            Ok(Ok(value)) => return Ok(value),
            Ok(Err(e)) => e,
            Err(_) => anyhow!("no response within {bound:?}"),
        };
        // Give up rather than start a try at the deadline or with under `floor` left
        let left_after_wait = deadline
            .saturating_duration_since(tokio::time::Instant::now())
            .saturating_sub(wait);
        if left_after_wait.is_zero() || left_after_wait < backoff.floor {
            return Err(failure.context(format!(
                "{what}: gave up after {tries} attempt(s) within {budget:?}"
            )));
        }
        tracing::warn!("{what} failed (attempt {tries}): {failure:#}; retrying in {wait:?}");
        tokio::time::sleep(wait).await;
        wait = wait.saturating_mul(2).min(backoff.max);
    }
}

/// The anonymous `info network` query, bounded by `budget`.
async fn network_info_within(grpc_url: &str, budget: Duration) -> Result<()> {
    tokio::time::timeout(budget, run_info_network_anonymous(grpc_url, 30, 60))
        .await
        .map_err(|_| anyhow!("info network: no response from {grpc_url} within {budget:?}"))?
}

async fn dispatch(
    base_config: BaseConfig,
    command: Commands,
    flags: Flags,
    quote_for_atomic: Option<Zeroizing<String>>,
    eth_key: Option<Zeroizing<String>>,
    env_file: Option<PathBuf>,
) -> Result<()> {
    let Flags { verbose, dry_run, force, confirm } = flags;
    match command {
        Commands::Agent {
            settlement_only,
            orders_only,
            no_restore,
            no_reject,
            shutdown_timeout_secs,
        } => {
            let version_info = version_info();
            let stop_timeout = shutdown_timeout_secs.map(Duration::from_secs);
            Box::pin(run_cloud_agent(base_config, settlement_only, orders_only, no_restore, no_reject, verbose, dry_run, force, confirm, Some(&version_info), env_file, stop_timeout)).await
        }
        Commands::Info { command } => Box::pin(run_info(base_config, command)).await,
        Commands::Preapproval { command } => Box::pin(run_preapproval(base_config, command, verbose, dry_run, force, confirm)).await,
        Commands::Subscription { command } => Box::pin(run_subscription(base_config, command, verbose, dry_run, force, confirm)).await,
        Commands::Transfer { command } => Box::pin(run_transfer(base_config, command, verbose, dry_run, force, confirm)).await,
        Commands::Sign { command } => run_sign(base_config, command),
        Commands::UserService { command } => Box::pin(run_user_service(base_config, command, verbose, dry_run, force, confirm)).await,
        Commands::Faucet { command } => Box::pin(run_faucet(base_config, command, verbose, dry_run)).await,
        Commands::Atomic { command } => Box::pin(run_atomic(base_config, command, verbose, dry_run, force, confirm, quote_for_atomic)).await,
        Commands::Usdcx { network, state_dir, yes, command } => {
            let options = UsdcxOptions { network, state_dir, yes };
            Box::pin(cloud_agent::usdcx::run_usdcx(base_config, options, command, verbose, dry_run, force, confirm, eth_key)).await
        }
        Commands::Buy { market, amount, price_limit, min_settlement, max_settlement, interval, atomic, fee_token } => {
            Box::pin(run_fill(base_config, fill_loop::FillDirection::Buy, market, amount, price_limit, min_settlement, max_settlement, interval, atomic, fee_token, verbose, dry_run, force, confirm)).await
        }
        Commands::Sell { market, amount, price_limit, min_settlement, max_settlement, interval, atomic, fee_token } => {
            Box::pin(run_fill(base_config, fill_loop::FillDirection::Sell, market, amount, price_limit, min_settlement, max_settlement, interval, atomic, fee_token, verbose, dry_run, force, confirm)).await
        }
        Commands::Control { control_dir, command } => {
            let options = cloud_agent::control::ControlOptions { control_dir, env_file, dry_run };
            Box::pin(cloud_agent::control::run_control(base_config, options, command)).await
        }
        Commands::Ceremony { command } => {
            ensure!(!dry_run, "--dry-run does not apply to ceremony commands");
            Box::pin(cloud_agent::ceremony::flow::run_command(base_config, env_file, command)).await
        }
        Commands::GeneratePrivateKey { .. }
        | Commands::Onboard { .. }
        | Commands::Controller { .. }
        | Commands::Store { .. }
        | Commands::Key { .. }
        | Commands::Hosting { .. }
        | Commands::Airgap { .. } => {
            bail!("internal: command dispatched before config load")
        }
    }
}

/// The commands that ignore `--dry-run`, so a dry run of them would change keys, hosting or
/// the agent's registration for real; refused before anything is read or written.
fn dry_run_refused(command: &Commands) -> Option<&'static str> {
    match command {
        Commands::Onboard { .. } => Some("onboard"),
        Commands::Key { .. } => Some("key"),
        Commands::Hosting { .. } => Some("hosting"),
        Commands::Store { .. } => Some("store"),
        _ => None,
    }
}

fn version_info() -> String {
    format!(
        "{}{} commit {}",
        short_sha(env!("VERGEN_GIT_SHA")),
        if env!("VERGEN_GIT_DIRTY") == "true" { "-dirty" } else { "" },
        env!("VERGEN_GIT_COMMIT_TIMESTAMP"),
    )
}

/// The first 12 characters of a commit hash, or all of a shorter one.
/// `vergen-gitcl` 10 emits `"VERGEN_UNAVAILABLE"` when built outside a git worktree.
fn short_sha(sha: &str) -> &str {
    if sha.starts_with("VERGEN_") {
        return "unknown";
    }
    sha.get(..12).unwrap_or(sha)
}

fn is_composite_env_from_lookup(get: &dyn Fn(&str) -> Option<String>) -> bool {
    let env_has = |name: &str| get(name).is_some_and(|v| !v.trim().is_empty());
    get("PARTY_AGENT_KEY_SPEC")
        .and_then(|v| AgentKeyMode::parse(&v).ok())
        .is_some_and(|mode| mode == AgentKeyMode::CompositeP384MlDsa65)
        || env_has("PARTY_AGENT_OP_P384_PRIVATE_KEY")
        || env_has("PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY")
}

fn resolve_key_overrides_with(
    party: Option<String>,
    private_key: Option<Zeroizing<String>>,
    quote_private_key: Option<Zeroizing<String>>,
    get: &dyn Fn(&str) -> Option<String>,
    prompt: impl FnOnce() -> Result<Zeroizing<String>>,
) -> Result<ConfigOverrides> {
    let env_has = |name: &str| get(name).is_some_and(|v| !v.trim().is_empty());
    let is_composite_env = is_composite_env_from_lookup(get);
    // The operational signer holds the keys: there is none to ask for.
    let remote = agent_logic::signer::SignerMode::names_remote(get);
    let mut private_key = private_key;
    if private_key.is_none()
        && !is_composite_env
        && !remote
        && (party.is_some() || env_has("PARTY_AGENT"))
        && !env_has("PARTY_AGENT_PRIVATE_KEY")
    {
        private_key = Some(prompt()?);
    }
    Ok(ConfigOverrides {
        party,
        private_key,
        quote_private_key,
    })
}

/// Identity overrides: flags win, then env; the private key is prompted for
/// when a party is known but no key is configured.
fn resolve_key_overrides(
    party: Option<String>,
    private_key: Option<Zeroizing<String>>,
    quote_private_key: Option<Zeroizing<String>>,
) -> Result<ConfigOverrides> {
    resolve_key_overrides_with(
        party,
        private_key,
        quote_private_key,
        &|name| std::env::var(name).ok(),
        prompt_private_key,
    )
}

/// Read the party private key without echo from the controlling terminal.
fn prompt_private_key() -> Result<Zeroizing<String>> {
    if !terminal_available() {
        anyhow::bail!(
            "PARTY_AGENT_PRIVATE_KEY is not set — pass --private-key, add it to .env, \
             or run in a terminal to be prompted"
        );
    }
    let restore = terminal_restorer();
    read_key_within(
        KEY_PROMPT_TIMEOUT,
        || {
            read_key_with_retry(|| {
                rpassword::prompt_password(
                    "Private key (Ed25519 Base58 or P-384 / ML-DSA-65 Base64 PKCS#8, input hidden): ",
                )
            })
        },
        restore,
    )
}

/// Run a key read on its own thread so an unattended terminal cannot hold startup.
/// On a timeout `on_timeout` puts the terminal back and says whether it could.
fn read_key_within<F, R>(limit: Duration, read: F, on_timeout: R) -> Result<Zeroizing<String>>
where
    F: FnOnce() -> Result<Zeroizing<String>> + Send + 'static,
    R: FnOnce() -> bool,
{
    let (tx, rx) = std::sync::mpsc::sync_channel(1);
    std::thread::Builder::new()
        .name("key-prompt".to_string())
        .spawn(move || {
            let _ = tx.send(read());
        })
        .context("could not start the private key prompt")?;
    match rx.recv_timeout(limit) {
        Ok(key) => key,
        Err(RecvTimeoutError::Timeout) => {
            // The prompt holds the terminal without echo until it returns
            let restored = on_timeout();
            agent_logic::errln!();
            let hint = if restored { "" } else { "; run `stty sane` if typing does not echo" };
            bail!(
                "PARTY_AGENT_PRIVATE_KEY is not set and no key was entered within {limit:?} — \
                 pass --private-key or add it to .env{hint}"
            )
        }
        Err(RecvTimeoutError::Disconnected) => bail!(
            "the private key prompt failed — pass --private-key or add \
             PARTY_AGENT_PRIVATE_KEY to .env"
        ),
    }
}

/// Takes the terminal settings now; the returned hook puts them back.
#[cfg(unix)]
fn terminal_restorer() -> impl FnOnce() -> bool {
    let saved = tty_snapshot();
    move || saved.as_deref().is_some_and(tty_restore)
}

#[cfg(not(unix))]
fn terminal_restorer() -> impl FnOnce() -> bool {
    || true
}

/// The controlling terminal's settings, as `stty -g` prints them.
#[cfg(unix)]
fn tty_snapshot() -> Option<String> {
    stty(&["-g"]).filter(|saved| !saved.is_empty())
}

/// Apply settings from [`tty_snapshot`]; true when `stty` accepted them.
#[cfg(unix)]
fn tty_restore(saved: &str) -> bool {
    stty(&[saved]).is_some()
}

/// Run `stty` on the controlling terminal; its output, or `None` when it
/// fails or runs past [`STTY_WAIT`].
#[cfg(unix)]
fn stty(args: &[&str]) -> Option<String> {
    use std::io::Read;
    use std::process::{Command, Stdio};
    let tty = std::fs::File::open("/dev/tty").ok()?;
    let mut child = Command::new("stty")
        .args(args)
        .stdin(tty)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now().checked_add(STTY_WAIT);
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => {
                let mut out = String::new();
                child.stdout.take()?.read_to_string(&mut out).ok()?;
                return Some(out.trim().to_string());
            }
            Ok(Some(_)) => return None,
            Ok(None) if deadline.is_some_and(|d| std::time::Instant::now() < d) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// rpassword prompts on and reads from the controlling terminal, so check that one.
fn terminal_available() -> bool {
    #[cfg(unix)]
    {
        std::fs::File::open("/dev/tty").is_ok()
    }
    #[cfg(not(unix))]
    {
        std::io::IsTerminal::is_terminal(&std::io::stdin())
    }
}

/// Read an Ethereum private key (hex) without echo from the controlling
/// terminal. It is used for one deposit and never stored.
fn prompt_ethereum_key() -> Result<Zeroizing<String>> {
    if !terminal_available() {
        bail!(
            "usdcx deposit asks for the Ethereum key at a prompt: run it in a terminal, or use \
             --print-only to send the deposit from a wallet"
        );
    }
    let restore = terminal_restorer();
    read_key_within(
        KEY_PROMPT_TIMEOUT,
        || {
            read_ethereum_key_with_retry(|| {
                rpassword::prompt_password("Ethereum private key (hex, input hidden, never stored): ")
            })
        },
        restore,
    )
}

/// One retry on a malformed key; the key is 32 bytes of hex, `0x` optional.
fn read_ethereum_key_with_retry(
    mut read: impl FnMut() -> std::io::Result<String>,
) -> Result<Zeroizing<String>> {
    for attempt in 0..2 {
        let raw = Zeroizing::new(read().context("could not read the Ethereum key from the terminal")?);
        let trimmed = raw.trim();
        let key = Zeroizing::new(trimmed.strip_prefix("0x").unwrap_or(trimmed).to_string());
        if key.len() == 64 && key.chars().all(|c| c.is_ascii_hexdigit()) {
            return Ok(key);
        }
        if attempt == 0 {
            agent_logic::errln!("Invalid key: expected 32 bytes of hex");
        }
    }
    bail!("invalid Ethereum private key")
}

/// One retry on a decode error; a read failure carries a `--private-key` hint.
fn read_key_with_retry(
    mut read: impl FnMut() -> std::io::Result<String>,
) -> Result<Zeroizing<String>> {
    for attempt in 0..2 {
        let raw = Zeroizing::new(read().context(
            "could not read the private key from the terminal — pass --private-key \
             or add PARTY_AGENT_PRIVATE_KEY to .env",
        )?);
        let key = Zeroizing::new(raw.trim().to_string());
        match agent_logic::config::validate_private_key(&key) {
            Ok(()) => return Ok(key),
            Err(e) if attempt == 0 => agent_logic::errln!("Invalid key: {e:#}"),
            Err(e) => return Err(e.context("invalid private key")),
        }
    }
    Err(anyhow!("invalid private key"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;
    use std::collections::VecDeque;
    use std::time::Instant;

    /// A key made at run time, in the Base58 form the key prompt reads.
    static KEY: std::sync::LazyLock<String> = std::sync::LazyLock::new(|| {
        bs58::encode(test_keys::ed25519::signing_key("cli.tests.prompt_key").to_keypair_bytes()).into_string()
    });

    fn reader(inputs: Vec<std::io::Result<String>>) -> impl FnMut() -> std::io::Result<String> {
        let mut queue: VecDeque<_> = inputs.into();
        move || queue.pop_front().expect("reader called too often")
    }

    #[test]
    fn test_read_key_retries_once() {
        let key = read_key_with_retry(reader(vec![Ok("garbage".into()), Ok(KEY.clone())])).unwrap();
        assert_eq!(*key, *KEY);
    }

    #[test]
    fn test_read_key_fails_after_second_bad_input() {
        let err = read_key_with_retry(reader(vec![Ok("garbage".into()), Ok("garbage".into())]))
            .unwrap_err();
        assert!(format!("{err:#}").contains("invalid private key"));
    }

    #[test]
    fn test_read_key_trims_input() {
        let key = read_key_with_retry(reader(vec![Ok(format!("  {}\n", *KEY))])).unwrap();
        assert_eq!(*key, *KEY);
    }

    #[test]
    fn test_read_key_io_error_names_flag() {
        let err = read_key_with_retry(reader(vec![Err(std::io::Error::other("closed"))]))
            .unwrap_err();
        assert!(format!("{err:#}").contains("--private-key"));
    }

    /// A timeout hook that records whether it ran and reports `restored`.
    fn hook(restored: bool) -> (std::sync::Arc<std::sync::atomic::AtomicBool>, impl FnOnce() -> bool) {
        let ran = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let flag = ran.clone();
        (ran, move || {
            flag.store(true, std::sync::atomic::Ordering::SeqCst);
            restored
        })
    }

    fn unanswered() -> Result<Zeroizing<String>> {
        std::thread::sleep(Duration::from_secs(3));
        Ok(Zeroizing::new(KEY.clone()))
    }

    // The prompt used to time out with the terminal left without echo or line editing
    #[test]
    fn an_unanswered_prompt_gives_up_with_the_not_set_error() {
        let started = Instant::now();
        let (ran, restore) = hook(true);
        let err = read_key_within(Duration::from_millis(100), unanswered, restore).unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst), "the terminal is put back");
        let text = format!("{err:#}");
        assert!(text.contains("PARTY_AGENT_PRIVATE_KEY is not set"), "{text}");
        assert!(text.contains("no key was entered within 100ms"), "{text}");
        assert!(!text.contains("stty sane"), "{text}");
    }

    #[test]
    fn a_terminal_that_cannot_be_put_back_gets_a_hint() {
        let (ran, restore) = hook(false);
        let err = read_key_within(Duration::from_millis(100), unanswered, restore).unwrap_err();
        assert!(ran.load(std::sync::atomic::Ordering::SeqCst));
        let text = format!("{err:#}");
        assert!(text.contains("no key was entered within 100ms") && text.contains("run `stty sane`"), "{text}");
    }

    #[test]
    fn an_answered_prompt_returns_the_key() {
        let (ran, restore) = hook(true);
        let key = read_key_within(
            Duration::from_secs(5),
            || read_key_with_retry(reader(vec![Ok(KEY.clone())])),
            restore,
        )
        .unwrap();
        assert_eq!(*key, *KEY);
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "an answered prompt restores itself");
        let (ran, restore) = hook(true);
        let err = read_key_within(
            Duration::from_secs(5),
            || read_key_with_retry(reader(vec![Ok("garbage".into()), Ok("garbage".into())])),
            restore,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("invalid private key"));
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn a_failed_prompt_thread_is_an_error() {
        let (ran, restore) = hook(true);
        let err = read_key_within(Duration::from_secs(5), || panic!("tty went away"), restore).unwrap_err();
        assert!(format!("{err:#}").contains("private key prompt failed"), "{err:#}");
        assert!(!ran.load(std::sync::atomic::Ordering::SeqCst), "an unwinding prompt restores itself");
    }

    // Settings stty refuses, or no terminal at all, report a failed restore
    #[cfg(unix)]
    #[test]
    fn a_refused_terminal_restore_reports_failure() {
        assert!(!tty_restore("not-a-terminal-setting"));
    }

    #[test]
    fn the_runtime_has_timers_and_io() {
        let port = run_on_runtime(
            async {
                tokio::time::sleep(Duration::from_millis(1)).await;
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
                Ok(listener.local_addr()?.port())
            },
            Duration::from_secs(1),
        )
        .unwrap();
        assert_ne!(port, 0);
    }

    // tokio panics, rather than erroring, when the OS refuses its first worker thread
    #[test]
    fn a_panicking_runtime_build_is_an_error() {
        let msg = |r: Result<tokio::runtime::Runtime>| r.err().map(|e| format!("{e:#}")).unwrap_or_default();
        let err = msg(start_runtime(|| panic!("OS can't spawn worker thread: probe")));
        assert!(err.contains("failed to start the async runtime"), "{err}");
        assert!(err.contains("OS can't spawn worker thread: probe"), "{err}");
        let err = msg(start_runtime(|| Err(std::io::Error::other("no driver"))));
        assert!(err.contains("failed to start the async runtime") && err.contains("no driver"), "{err}");
        assert!(start_runtime(|| tokio::runtime::Builder::new_current_thread().build()).is_ok());
    }

    // tokio panicked on these while reading TOKIO_WORKER_THREADS itself
    #[test]
    fn worker_threads_are_validated_before_the_runtime_reads_them() {
        let parse = |s: &str| worker_threads(Some(s.into()));
        assert_eq!(worker_threads(None).unwrap(), None);
        assert_eq!(parse("4").unwrap(), Some(4));
        assert_eq!(parse(" 1024 ").unwrap(), Some(1024));
        for bad in ["", " ", "0", "abc", "4x", "-1", "1025", "2000", "99999999999999999999"] {
            let err = parse(bad).unwrap_err().to_string();
            assert!(err.contains("TOKIO_WORKER_THREADS"), "{bad:?}: {err}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            let not_unicode = std::ffi::OsString::from_vec(vec![0x34, 0xFF]);
            assert!(worker_threads(Some(not_unicode)).is_err());
        }
    }

    #[test]
    fn leftover_blocking_work_does_not_hold_the_exit() {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let result = run_on_runtime(
                async {
                    drop(tokio::task::spawn_blocking(|| std::thread::sleep(Duration::from_secs(30))));
                    Ok(7)
                },
                Duration::from_millis(100),
            );
            let _ = tx.send(result.map_err(|e| e.to_string()));
        });
        let result = rx
            .recv_timeout(Duration::from_secs(5))
            .expect("runtime shutdown waited for leftover blocking work");
        assert_eq!(result.unwrap(), 7);
    }

    #[test]
    fn default_runtime_is_multi_threaded_and_runs_blocking_block_on() {
        let result = run_on_runtime(
            async {
                let handle = tokio::runtime::Handle::try_current()?;
                assert_eq!(handle.runtime_flavor(), tokio::runtime::RuntimeFlavor::MultiThread);
                // Keep a sibling async task alive while a blocking thread calls `block_on`,
                // mirroring `control::poller::on_blocking_thread`.
                let sibling = tokio::spawn(async {
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    40usize
                });
                let runner = handle.clone();
                let nested = handle
                    .spawn_blocking(move || {
                        runner.block_on(async {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            2usize
                        })
                    })
                    .await
                    .map_err(|e| anyhow!("{e}"))?;
                let other = sibling.await.map_err(|e| anyhow!("{e}"))?;
                Ok(nested + other)
            },
            Duration::from_secs(2),
        )
        .unwrap();
        assert_eq!(result, 42);
    }

    /// A listener that completes TCP connects but never answers.
    fn silent_server() -> (std::net::TcpListener, String) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        (listener, url)
    }

    #[tokio::test]
    async fn a_silent_instrument_registry_is_bounded() {
        let (_server, url) = silent_server();
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = url;
        let started = Instant::now();
        let err = populate_instruments_within(&mut config, Duration::from_millis(300))
            .await
            .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        assert!(format!("{err:#}").contains("no response within 300ms"), "{err:#}");
        assert!(config.instrument_registries.is_empty());
    }

    #[test]
    fn commands_that_settle_or_write_admins_require_the_registry() {
        let need = |args: &[&str]| registry_need(&parse(args).unwrap().command);
        assert_eq!(
            need(&["agent"]),
            RegistryNeed::Required(DAEMON_REGISTRY_BUDGET)
        );
        for args in [
            &["buy", "--market", "M", "--amount", "1"][..],
            &["sell", "--market", "M", "--amount", "1"],
            &["atomic", "setup"],
            &[
                "atomic",
                "split",
                "--market",
                "A-B",
                "--instrument",
                "base",
                "--splits",
                "1x1",
            ],
            &["atomic", "venue", "create", "--market", "A-B"],
        ] {
            assert_eq!(
                need(args),
                RegistryNeed::Required(INSTRUMENTS_BUDGET),
                "{args:?}"
            );
        }
        for args in [
            &["atomic", "status"][..],
            &["atomic", "venue", "list"],
            &["atomic", "venue", "retire", "--market", "A-B"],
            &["atomic", "tickets", "issue", "--count", "1"],
            &["info", "balance"],
            &["preapproval", "fetch"],
            &["transfer", "send-cc", "--receiver", "r", "--amount", "1"],
        ] {
            assert_eq!(need(args), RegistryNeed::BestEffort, "{args:?}");
        }
    }

    const FAST: Backoff = Backoff {
        first: Duration::from_millis(50),
        max: Duration::from_millis(100),
        floor: Duration::from_millis(10),
    };

    // The daemon used to log a warning and run on whatever the fetch left behind
    #[tokio::test]
    async fn a_required_registry_that_never_loads_stops_the_command() {
        let (_server, url) = silent_server();
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = url;
        let started = Instant::now();
        let err = load_registry(
            &mut config,
            RegistryNeed::Required(Duration::from_millis(400)),
            FAST,
        )
        .await
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{:?}",
            started.elapsed()
        );
        let text = format!("{err:#}");
        assert!(
            text.starts_with("instrument registry unavailable"),
            "{text}"
        );
        assert!(
            text.contains("gave up after") && text.contains("no response within"),
            "{text}"
        );
        assert!(config.instrument_registries.is_empty());
    }

    #[tokio::test]
    async fn a_best_effort_registry_failure_still_runs_the_command() {
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", closed.local_addr().unwrap());
        drop(closed);
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = url;
        load_registry(&mut config, RegistryNeed::BestEffort, FAST)
            .await
            .unwrap();
        assert!(config.instrument_registries.is_empty());
    }

    #[test]
    fn an_unusable_listing_says_it_loaded() {
        let err = usable_registry(BaseConfig::test_minimal().unwrap()).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "listing loaded but unusable: orderbook-rpc listed no instruments"
        );
    }

    #[tokio::test]
    async fn registry_retries_stop_at_the_first_success() {
        let mut calls = 0u32;
        let got = retry_within(
            "t",
            Duration::from_secs(5),
            Duration::from_secs(1),
            FAST,
            || {
                calls += 1;
                let n = calls;
                async move {
                    if n < 3 {
                        Err(anyhow!("not yet"))
                    } else {
                        Ok(n)
                    }
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(got, 3);
        assert_eq!(calls, 3);
    }

    #[tokio::test]
    async fn a_silent_registry_attempt_is_cut_off_and_the_budget_ends_the_retries() {
        let started = Instant::now();
        let mut calls = 0u32;
        let err = retry_within(
            "t",
            Duration::from_millis(300),
            Duration::from_millis(100),
            FAST,
            || {
                calls += 1;
                std::future::pending::<Result<()>>()
            },
        )
        .await
        .unwrap_err();
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "{:?}",
            started.elapsed()
        );
        assert!(calls >= 2, "{calls}");
        let text = format!("{err:#}");
        assert!(
            text.contains("no response within") && text.contains("gave up after"),
            "{text}"
        );
    }

    // A last try squeezed into the end of the budget used to report its own timeout, not the real cause
    #[tokio::test]
    async fn a_give_up_reports_the_last_real_failure() {
        let cases = [
            // The next wait would reach the deadline
            (
                Duration::from_millis(100),
                Backoff {
                    first: Duration::from_millis(200),
                    ..FAST
                },
            ),
            // What the wait would leave is below the floor
            (
                Duration::from_millis(300),
                Backoff {
                    first: Duration::from_millis(50),
                    floor: Duration::from_millis(280),
                    ..FAST
                },
            ),
        ];
        for (budget, backoff) in cases {
            let mut calls = 0u32;
            let err = retry_within("t", budget, Duration::from_secs(1), backoff, || {
                calls += 1;
                async { Err::<(), _>(anyhow!("not yet")) }
            })
            .await
            .unwrap_err();
            assert_eq!(calls, 1, "{backoff:?}");
            let expected = format!("t: gave up after 1 attempt(s) within {budget:?}: not yet");
            assert_eq!(format!("{err:#}"), expected, "{backoff:?}");
        }
    }

    // Bad env settings used to surface only after the registry wait
    #[test]
    fn the_agent_mode_check_runs_before_the_registry_wait() {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.rfq_v2_only = true;
        let agent = parse(&["agent", "--orders-only"]).unwrap().command;
        let err = preflight(&config, &agent).unwrap_err().to_string();
        assert!(
            err.contains("--orders-only conflicts with rfq_v2_only"),
            "{err}"
        );
        let buy = parse(&["buy", "--market", "M", "--amount", "1"])
            .unwrap()
            .command;
        preflight(&config, &buy).unwrap();
    }

    #[tokio::test]
    async fn a_silent_network_info_query_is_bounded() {
        let (_server, url) = silent_server();
        let started = Instant::now();
        let err = network_info_within(&url, Duration::from_millis(300)).await.unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(5), "{:?}", started.elapsed());
        let text = format!("{err:#}");
        assert!(text.contains("info network: no response from") && text.contains("within 300ms"), "{text}");
    }

    #[tokio::test]
    async fn early_commands_are_refused_by_dispatch() {
        let onboard = Commands::Onboard {
            network: None,
            rpc: None,
            agent_name: String::new(),
            email: None,
            invite_code: String::new(),
            party: None,
            private_key: None,
            key_spec: None,
            confirming_hosts: Vec::new(),
            observing_hosts: Vec::new(),
            confirmation_threshold: None,
            hosting_bundle_dir: None,
            replace_refused_key: false,
            poll_interval: 10,
            timeout: 1800,
            no_usdcx: false,
            no_usdcx_pre_approval: false,
            no_link: false,
            require_package_ids: Vec::new(),
        };
        let controller = Commands::Controller { command: ControllerCommands::Keygen { dir: PathBuf::from("k") } };
        for command in [Commands::GeneratePrivateKey { key_spec: CliKeySpec::Ed25519 }, onboard, controller] {
            let config = BaseConfig::test_minimal().unwrap();
            let err = dispatch(config, command, Flags::default(), None, None, None).await.unwrap_err();
            assert!(format!("{err:#}").contains("dispatched before config load"), "{err:#}");
        }
    }

    #[test]
    fn short_sha_never_slices_past_the_end() {
        assert_eq!(short_sha("0123456789abcdef0123"), "0123456789ab");
        assert_eq!(short_sha("abc"), "abc");
        assert_eq!(short_sha(""), "");
        assert!(version_info().contains(" commit "));
    }

    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        Cli::try_parse_from(std::iter::once("cloud-agent").chain(args.iter().copied()))
    }

    #[test]
    fn key_hosting_and_onboard_refuse_while_the_operational_signer_holds_the_keys() {
        let remote = |name: &str| (name == "SIGNER_MODE").then(|| "remote".to_owned());
        let local = |_: &str| None;
        for args in [
            &["key", "status"][..],
            &["hosting", "status"][..],
            &["onboard", "--network", "devnet", "--agent-name", "lp-1", "--invite-code", "INV-1"][..],
        ] {
            let cli = parse(args).unwrap();
            let err = held_by_signer(&cli.command, &remote).unwrap_err().to_string();
            assert!(err.contains("the operational signer holds this agent's keys"), "{args:?}: {err}");
            held_by_signer(&cli.command, &local).unwrap();
        }
        held_by_signer(&parse(&["ceremony", "status"]).unwrap().command, &remote).unwrap();
        held_by_signer(&parse(&["info", "party"]).unwrap().command, &remote).unwrap();
    }

    // A dry-run agent used to place real orders before any settlement step ran dry
    #[test]
    fn a_dry_run_agent_is_refused_before_any_setup() {
        for args in [["--dry-run", "agent"], ["agent", "--dry-run"]] {
            let err = prepare(parse(&args).unwrap()).err().unwrap();
            assert_eq!(err.to_string(), cloud_agent::AGENT_DRY_RUN_REFUSAL, "{args:?}");
        }
    }

    // Onboarding, key, hosting and store commands ignored --dry-run and ran for real under it
    #[test]
    fn a_dry_run_of_onboard_key_or_hosting_is_refused_before_any_setup() {
        let onboard = [
            "onboard",
            "--network",
            "devnet",
            "--agent-name",
            "a",
            "--invite-code",
            "c",
            "--dry-run",
        ];
        for (args, name) in [
            (&["--dry-run", "key", "status"][..], "key"),
            (&["key", "rotate-operational", "--dry-run"][..], "key"),
            (&["--dry-run", "hosting", "status"][..], "hosting"),
            (&onboard[..], "onboard"),
            (&["--dry-run", "store", "import", "--from", "/nowhere"][..], "store"),
            (&["--dry-run", "store", "fill", "clear"][..], "store"),
        ] {
            let err = prepare(parse(args).unwrap()).err().unwrap().to_string();
            assert!(
                err.starts_with(&format!("--dry-run does not apply to `{name}` commands")),
                "{args:?}: {err}"
            );
        }
    }

    #[test]
    fn the_cli_definition_is_consistent() {
        Cli::command().debug_assert();
    }

    #[test]
    fn find_party_takes_one_name_of_the_party_and_no_agent_flag() {
        let by_start =
            ["ceremony", "find-party", "--network", "devnet", "--party-start", "lp-1::1220abcdef01", "--out", "p.json"];
        let parsed = parse(&by_start).unwrap();
        assert!(matches!(parsed.command, Commands::Ceremony { command: CeremonyCommands::FindParty { .. } }));
        refuse_agent_flags(&parsed, "ceremony find-party").unwrap();
        assert!(parse(&["ceremony", "find-party", "--network", "devnet", "--out", "p.json"]).is_err());
        assert!(parse(&[&by_start[..], &["--root-pub", "root-pub.json"]].concat()).is_err());
        let with_party = parse(&[&by_start[..], &["--party", "lp-1::1220"]].concat()).unwrap();
        assert!(refuse_agent_flags(&with_party, "ceremony find-party").is_err());
    }

    #[test]
    fn airgap_commands_take_no_agent_flag_but_root_pub_its_party() {
        let party = "lp-1::1220abcdef01";
        for args in [
            ["airgap", "root-pub", "--dir", "d", "--party", party],
            ["--party", party, "airgap", "root-pub", "--dir", "d"],
        ] {
            let parsed = parse(&args).unwrap();
            refuse_agent_flags(&parsed, "airgap commands").unwrap();
            let Commands::Airgap { command: AirgapCommands::RootPub { party: named, .. } } = parsed.command else {
                panic!("{args:?}");
            };
            assert_eq!(named.as_deref(), Some(party), "{args:?}");
        }
        for (args, flag) in [
            (["airgap", "session", "--dir", "d", "--party", party], "--party"),
            (["airgap", "root-pub", "--dir", "d", "--private-key", "x"], "--private-key"),
            (["airgap", "root-pub", "--dir", "d", "--env-file", "x"], "--env-file"),
            (["airgap", "ledger-key", "--network", "devnet", "--env-file", "x"], "--env-file"),
        ] {
            let refused = refuse_agent_flags(&parse(&args).unwrap(), "airgap commands").unwrap_err();
            assert_eq!(refused.to_string(), format!("{flag} does not apply to airgap commands"), "{args:?}");
        }
    }

    #[test]
    fn version_flags_print_the_workspace_version() {
        for flag in ["--version", "-V"] {
            let err = parse(&[flag]).err().unwrap();
            assert_eq!(err.kind(), clap::error::ErrorKind::DisplayVersion, "{flag}");
            assert_eq!(err.render().to_string(), format!("cloud-agent {}\n", env!("CARGO_PKG_VERSION")), "{flag}");
        }
        let workspace = include_str!("../../../Cargo.toml").split("[workspace.package]").nth(1).unwrap();
        let line = workspace.lines().find(|l| l.trim_start().starts_with("version")).unwrap();
        assert_eq!(line.split('"').nth(1), Some(env!("CARGO_PKG_VERSION")), "{line}");
    }

    #[test]
    fn control_commands_parse_and_force_never_takes_yes() {
        let link = parse(&["control", "link", "--code", "LNK-ABC"]).unwrap();
        assert!(matches!(link.command, Commands::Control { command: ControlCommands::Link { .. }, .. }));
        assert!(parse(&["control", "remove", "Key 1", "--force", "--yes"]).is_err());
        assert!(parse(&["control", "capabilities", "Key 1", "read", "--force", "--yes"]).is_err());
        assert!(parse(&["control", "remove", "Key 1", "--force"]).is_ok());
        assert!(parse(&["control", "add", "--ed25519", "00"]).is_err(), "--label and --capabilities are required");
        assert!(parse(&["control", "add", "--code", "LNK-A", "--ed25519", "00", "--label", "x", "--capabilities", "read"]).is_err());
        for args in [
            vec!["control", "show", "--json", "--offline"],
            vec!["control", "policy", "show", "--pending"],
            vec!["control", "restore"],
            vec!["control", "sync"],
            vec!["control", "discard-pending"],
            vec!["controller", "keygen", "--dir", "/tmp/k"],
            vec!["controller", "sign", "--key", "k", "--payload", "abc", "--network", "devnet"],
        ] {
            assert!(parse(&args).is_ok(), "{args:?}");
        }
        assert!(parse(&["controller", "sign", "--key", "k", "--network", "devnet"]).is_err(), "a document is required");
        let offline = parse(&["control", "show", "--offline"]).unwrap().command;
        assert_eq!(registry_need(&offline), RegistryNeed::Skip, "no registry connection for control commands");
    }

    #[test]
    fn controller_mode_refuses_the_agent_flags() {
        for args in [
            vec!["controller", "status", "--party", "agent-1::1220"],
            vec!["--private-key", "x", "controller", "status"],
            vec!["controller", "status", "--force"],
            vec!["controller", "policy", "set", "--pause", "--confirm"],
            vec!["--quote-private-key", "x", "controller", "log"],
        ] {
            let err = prepare(parse(&args).unwrap()).err().unwrap();
            assert!(err.to_string().contains("does not apply to `controller`"), "{args:?}: {err}");
        }
        for args in [
            vec!["controller", "status", "--agent", "x", "--json"],
            vec!["--dry-run", "controller", "policy", "set", "--pause"],
            vec!["controller", "command", "show", "--code", "CMD-x", "--wait"],
            vec![
                "controller", "command", "swap", "--sell-admin", "a", "--sell-id", "b", "--sell-amount", "1",
                "--buy-admin", "c", "--buy-id", "d", "--min-receive", "1",
            ],
        ] {
            assert!(parse(&args).is_ok(), "{args:?}");
        }
        assert!(parse(&["controller", "command", "transfer-cc", "--to", "x", "--amount", "1", "--yes"]).is_err());
        assert!(prepare(parse(&["controller", "keygen", "--dir", "/tmp/k"]).unwrap()).is_ok());
    }

    #[test]
    fn configured_commands_attach_except_the_control_commands() {
        use cloud_agent::control::Purpose;
        let flags = Flags { force: true, ..Flags::default() };
        let control = parse(&["control", "sync"]).unwrap().command;
        assert!(attach_options(&control, flags).is_none());
        let agent = parse(&["agent", "--no-reject"]).unwrap().command;
        let opts = attach_options(&agent, flags).unwrap();
        assert!(opts.purpose == Purpose::Agent && opts.no_reject && opts.force);
        let info = parse(&["info", "balance"]).unwrap().command;
        assert_eq!(attach_options(&info, Flags::default()).unwrap().purpose, Purpose::Other);
    }

    #[test]
    fn ceremony_and_control_commands_open_no_session_up_front() {
        for args in [
            vec!["ceremony", "run", "--invite-code", "AGT-x", "--agent-name", "a"],
            vec!["ceremony", "status"],
            vec!["control", "sync"],
        ] {
            assert!(!session_up_front(&parse(&args).unwrap().command), "{args:?}");
        }
        for args in [vec!["agent"], vec!["info", "balance"]] {
            assert!(session_up_front(&parse(&args).unwrap().command), "{args:?}");
        }
    }

    fn refused(args: &[&str]) -> bool {
        matches!(parse(args), Err(e) if e.kind() == clap::error::ErrorKind::ValueValidation)
    }

    #[test]
    fn fill_amounts_and_prices_must_be_finite_and_positive() {
        for side in ["buy", "sell"] {
            assert!(parse(&[side, "--market", "M", "--amount=10"]).is_ok(), "{side} defaults must parse");
            for flag in ["--amount", "--price-limit", "--min-settlement", "--max-settlement"] {
                for bad in ["NaN", "inf", "-inf", "0", "-0", "-1", "abc"] {
                    let value = format!("{flag}={bad}");
                    let args = if flag == "--amount" {
                        vec![side, "--market", "M", value.as_str()]
                    } else {
                        vec![side, "--market", "M", "--amount=10", value.as_str()]
                    };
                    assert!(refused(&args), "{side} {value} must be refused");
                }
            }
            let ok = parse(&[side, "--market", "M", "--amount", "0.5", "--price-limit", "1e-6", "--min-settlement", "0.1", "--max-settlement", "2"]);
            match ok.map(|c| c.command) {
                Ok(Commands::Buy { amount, price_limit, min_settlement, max_settlement, interval, .. })
                | Ok(Commands::Sell { amount, price_limit, min_settlement, max_settlement, interval, .. }) => {
                    assert_eq!((amount, price_limit, min_settlement, max_settlement, interval), (0.5, Some(1e-6), 0.1, Some(2.0), 60));
                }
                _ => panic!("{side} with valid values must parse"),
            }
        }
    }

    #[test]
    fn fill_interval_must_be_at_least_one_second() {
        for side in ["buy", "sell"] {
            let args = |n: &'static str| [side, "--market", "M", "--amount", "1", "--interval", n];
            assert!(refused(&args("0")), "{side} --interval 0 must be refused");
            assert!(parse(&args("1")).is_ok());
        }
    }

    #[test]
    fn onboard_poll_interval_is_bounded() {
        let args = |n: &'static str| ["onboard", "--agent-name", "a", "--invite-code", "i", "--poll-interval", n];
        assert!(refused(&args("0")));
        assert!(refused(&args("3601")));
        assert!(parse(&args("1")).is_ok());
        assert!(parse(&args("3600")).is_ok());
        let default = parse(&["onboard", "--agent-name", "a", "--invite-code", "i"]).unwrap();
        assert!(matches!(default.command, Commands::Onboard { poll_interval: 10, .. }));
    }

    #[test]
    fn onboard_timeout_is_bounded() {
        let args = |n: &'static str| {
            [
                "onboard",
                "--agent-name",
                "a",
                "--invite-code",
                "i",
                "--timeout",
                n,
            ]
        };
        assert!(refused(&args("59")));
        assert!(refused(&args("86401")));
        assert!(parse(&args("-1")).is_err());
        for (n, secs) in [("60", 60), ("86400", 86400)] {
            let cli = parse(&args(n)).unwrap();
            assert!(
                matches!(cli.command, Commands::Onboard { timeout, .. } if timeout == secs),
                "{n}"
            );
        }
        let default = parse(&["onboard", "--agent-name", "a", "--invite-code", "i"]).unwrap();
        assert!(matches!(
            default.command,
            Commands::Onboard { timeout: 1800, .. }
        ));
    }

    #[test]
    fn key_specs_default_to_ed25519_and_ml_dsa_is_not_a_value() {
        let generate = parse(&["generate-private-key"]).unwrap();
        assert!(matches!(
            generate.command,
            Commands::GeneratePrivateKey {
                key_spec: CliKeySpec::Ed25519
            }
        ));
        let p384 = parse(&["generate-private-key", "--key-spec", "p384"]).unwrap();
        assert!(matches!(
            p384.command,
            Commands::GeneratePrivateKey {
                key_spec: CliKeySpec::P384
            }
        ));
        let onboard = parse(&["onboard", "--agent-name", "a", "--invite-code", "i"]).unwrap();
        assert!(matches!(
            onboard.command,
            Commands::Onboard { key_spec: None, .. }
        ));
        let invalid = |args: &[&str]| matches!(parse(args), Err(e) if e.kind() == clap::error::ErrorKind::InvalidValue);
        for value in ["ml-dsa-44", "ml-dsa-87"] {
            assert!(
                invalid(&["generate-private-key", "--key-spec", value]),
                "{value}"
            );
            assert!(
                invalid(&[
                    "onboard",
                    "--agent-name",
                    "a",
                    "--invite-code",
                    "i",
                    "--key-spec",
                    value
                ]),
                "{value}"
            );
        }
    }

    #[test]
    fn onboard_requests_the_usdcx_agreement_with_pre_approval_unless_told_otherwise() {
        let step = |extra: &[&str]| -> Result<UsdcxOnboarding> {
            let mut all = vec!["onboard", "--agent-name", "a", "--invite-code", "i"];
            all.extend_from_slice(extra);
            match parse(&all)?.command {
                Commands::Onboard { no_usdcx, no_usdcx_pre_approval, .. } => Ok(usdcx_onboarding(no_usdcx, no_usdcx_pre_approval)),
                _ => bail!("not onboard"),
            }
        };
        assert_eq!(step(&[]).unwrap(), UsdcxOnboarding::default());
        assert_eq!(step(&[]).unwrap(), UsdcxOnboarding { request: true, pre_approval: true });
        assert_eq!(step(&["--no-usdcx"]).unwrap(), UsdcxOnboarding { request: false, pre_approval: true });
        assert_eq!(step(&["--no-usdcx-pre-approval"]).unwrap(), UsdcxOnboarding { request: true, pre_approval: false });
        let both = parse(&["onboard", "--agent-name", "a", "--invite-code", "i", "--no-usdcx", "--no-usdcx-pre-approval"]);
        assert!(matches!(both, Err(e) if e.kind() == clap::error::ErrorKind::ArgumentConflict));
    }

    #[test]
    fn onboard_accepts_no_link_for_default_and_composite_specs() {
        for extra in [&["--no-link"][..], &["--key-spec", "composite", "--no-link"][..]] {
            let mut all = vec!["onboard", "--agent-name", "a", "--invite-code", "i"];
            all.extend_from_slice(extra);
            match parse(&all).unwrap().command {
                Commands::Onboard { no_link, .. } => assert!(no_link),
                _ => panic!("expected onboard"),
            }
        }
    }

    fn onboard_target(args: &[&str]) -> Result<OnboardTarget> {
        let mut all = vec!["onboard", "--agent-name", "a", "--invite-code", "i"];
        all.extend_from_slice(args);
        match parse(&all)?.command {
            Commands::Onboard { network, rpc, .. } => OnboardTarget::resolve(network.as_deref(), rpc),
            _ => bail!("not onboard"),
        }
    }

    #[test]
    fn the_agent_folder_is_the_env_files_directory_else_the_current_one() {
        let cwd = std::env::current_dir().unwrap();
        let dir = std::env::temp_dir().join("agent-folder-probe");
        assert_eq!(agent_folder(Some(&dir.join(".env")), false).unwrap(), dir);
        assert_eq!(agent_folder(Some(Path::new("sub/agent.env")), true).unwrap(), cwd.join("sub"));
        // onboard writes ./.env when no --env-file is given
        assert_eq!(agent_folder(None, true).unwrap(), cwd);
        let found = cloud_agent::env::find_dotenv().unwrap();
        let expected = found.as_deref().and_then(Path::parent).map_or(cwd, Path::to_path_buf);
        assert_eq!(agent_folder(None, false).unwrap(), expected);
    }

    #[test]
    fn onboard_picks_the_rpc_of_its_network_and_mainnet_by_default() {
        let mainnet = onboard_target(&[]).unwrap();
        assert_eq!((mainnet.rpc.as_str(), mainnet.network.as_deref()), (cloud_agent::MAINNET_RPC_URL, Some("mainnet")));
        assert_eq!(mainnet.rpc, "https://orderbook-mainnet.silvana.dev:443");
        let devnet = onboard_target(&["--network", "devnet"]).unwrap();
        assert_eq!((devnet.rpc.as_str(), devnet.network.as_deref()), ("https://orderbook-devnet.silvana.dev:443", Some("devnet")));
        assert_eq!(onboard_target(&["--network", "testnet"]).unwrap_err().to_string(), "testnet has no rpc yet");
        let kind = |args: &[&str]| parse(args).err().map(|e| e.kind());
        let local = kind(&["onboard", "--agent-name", "a", "--invite-code", "i", "--network", "local"]);
        assert_eq!(local, Some(clap::error::ErrorKind::InvalidValue));
        // The hidden --rpc still names another endpoint, but never together with --network.
        let other = onboard_target(&["--rpc", "http://127.0.0.1:50051"]).unwrap();
        assert_eq!((other.rpc.as_str(), other.network), ("http://127.0.0.1:50051", None));
        let both = kind(&["onboard", "--agent-name", "a", "--invite-code", "i", "--network", "devnet", "--rpc", "http://x"]);
        assert_eq!(both, Some(clap::error::ErrorKind::ArgumentConflict));
    }

    #[test]
    fn testnet_is_refused_before_anything_is_written() {
        let dir = std::env::temp_dir().join(format!("onboard-testnet-{}", std::process::id()));
        let env_file = dir.join(".env");
        let env_text = env_file.to_string_lossy().into_owned();
        let cli = parse(&["--env-file", &env_text, "onboard", "--network", "testnet", "--agent-name", "a", "--invite-code", "i"]).unwrap();
        let err = prepare(cli).err().unwrap();
        assert_eq!(err.to_string(), "testnet has no rpc yet");
        assert!(!dir.exists() && !env_file.exists(), "nothing is written");
    }

    #[test]
    fn the_config_folder_flag_is_global() {
        for args in [
            vec!["--config-dir", "a", "agent"],
            vec!["agent", "--config-dir", "a"],
            vec!["info", "network", "--config-dir", "a"],
            vec!["--config-dir=a", "onboard", "--agent-name", "x", "--invite-code", "i"],
        ] {
            let cli = parse(&args).unwrap();
            assert_eq!(cli.config_dir.as_deref(), Some(Path::new("a")), "{args:?}");
        }
        assert!(parse(&["agent"]).unwrap().config_dir.is_none());
    }

    #[test]
    fn the_config_folder_must_be_an_existing_folder() {
        let dir = std::env::temp_dir().join(format!("config-folder-probe-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("file");
        std::fs::write(&file, b"x").unwrap();
        let found = config_folder(&dir).unwrap();
        assert_eq!(found, std::fs::canonicalize(&dir).unwrap());
        assert!(found.is_absolute());
        let missing = dir.join("missing");
        let err = config_folder(&missing).unwrap_err().to_string();
        assert!(err.starts_with(&format!("--config-dir {}: ", missing.display())), "{err}");
        assert!(err.len() > format!("--config-dir {}: ", missing.display()).len(), "the OS error is kept: {err}");
        let err = config_folder(&file).unwrap_err().to_string();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(err, format!("--config-dir {}: not a folder", file.display()));
    }

    #[test]
    fn the_env_file_of_a_config_folder_is_inside_it() {
        let dir = Path::new("/agents/a");
        assert_eq!(config_env_file(None, dir), Path::new("/agents/a/.env"));
        assert_eq!(config_env_file(Some(Path::new("sub/x.env")), dir), Path::new("/agents/a/sub/x.env"));
        assert_eq!(config_env_file(Some(Path::new("/other/x.env")), dir), Path::new("/other/x.env"));
    }

    // `agent` reads the -c path inside the folder, so onboard writes agent.toml there too
    #[test]
    fn onboarding_in_a_config_folder_writes_agent_toml_at_the_config_path() {
        let env_file = Path::new("/agents/a/sub/agent.env");
        assert_eq!(onboard_agent_toml(Path::new("agent.toml"), env_file, true), Path::new("agent.toml"));
        assert_eq!(onboard_agent_toml(Path::new("custom.toml"), env_file, true), Path::new("custom.toml"));
        // Without --config-dir it stays beside the env file
        assert_eq!(onboard_agent_toml(Path::new("custom.toml"), env_file, false), Path::new("/agents/a/sub/agent.toml"));
        assert_eq!(onboard_agent_toml(Path::new("agent.toml"), Path::new(".env"), false), Path::new("agent.toml"));
    }

    #[test]
    fn ar15_the_stop_timeouts_help_names_sigterm() {
        let mut command = Cli::command();
        let help = command.find_subcommand_mut("agent").unwrap().render_long_help().to_string();
        assert!(help.contains("Longest stop after Ctrl-C or SIGTERM, 1-3600 seconds"), "{help}");
    }

    // An empty ETHEREUM_RPC_URL in the environment gives way to the env file's node, chosen at
    // the start (main calls this before the signer's and the log threads run)
    #[test]
    fn ar14_the_env_files_node_is_chosen_when_the_environment_holds_none() {
        let dir = std::env::temp_dir().join(format!("eth-rpc-choice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("agent.env");
        let node = "https://eth.example/v2/k3y-0123456789abcdef";
        std::fs::write(&file, format!("ETHEREUM_RPC_URL={node}\n")).unwrap();
        assert_eq!(ethereum_rpc_in_file(None, Some(&file)), Some((file.clone(), node.to_string())));
        assert_eq!(ethereum_rpc_in_file(Some(" "), Some(&file)).map(|(_, v)| v).as_deref(), Some(node), "empty is unset");
        assert_eq!(ethereum_rpc_in_file(Some("https://mine.example/k"), Some(&file)), None, "the environment's node stays");
        assert_eq!(ethereum_rpc_in_file(None, None), None);
        std::fs::write(&file, "ETHEREUM_RPC_URL=https://ethereum-rpc.publicnode.com\n").unwrap();
        assert_eq!(ethereum_rpc_in_file(None, Some(&file)), None, "the old public default names no node");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_agent_shutdown_timeout_is_bounded() {
        assert!(refused(&["agent", "--shutdown-timeout-secs", "0"]));
        assert!(refused(&["agent", "--shutdown-timeout-secs", "3601"]));
        for (n, secs) in [("1", 1), ("120", 120), ("3600", 3600)] {
            let cli = parse(&["agent", "--shutdown-timeout-secs", n]).unwrap();
            assert!(matches!(cli.command, Commands::Agent { shutdown_timeout_secs: Some(s), .. } if s == secs), "{n}");
        }
        let default = parse(&["agent"]).unwrap();
        assert!(matches!(default.command, Commands::Agent { shutdown_timeout_secs: None, .. }));
        assert!(parse(&["buy", "--market", "M", "--amount", "1", "--shutdown-timeout-secs", "5"]).is_err(), "agent only");
    }

    #[test]
    fn email_is_hidden_and_ignored() {
        let cli = parse(&["onboard", "--agent-name", "a", "--email", "e@x", "--invite-code", "i"]).unwrap();
        assert!(matches!(cli.command, Commands::Onboard { email: Some(_), .. }), "an old command still parses");
        let help = Cli::command().render_long_help().to_string();
        assert!(!help.contains("--email") && help.contains("--network"), "{help}");
        let mut command = Cli::command();
        let onboard = command.find_subcommand_mut("onboard").unwrap().render_long_help().to_string();
        assert!(!onboard.contains("--email") && !onboard.contains("--rpc"), "{onboard}");
        assert!(onboard.contains("--network") && onboard.contains("testnet has no rpc yet"), "{onboard}");
        assert!(cloud_agent::EMAIL_IGNORED.contains("the email comes from the account that owns the invite code"));
    }

    #[test]
    fn sign_rejects_blank_private_key_flag_instead_of_falling_back() {
        let cases: &[&[&str]] = &[
            &["sign", "message", "--private-key", "", "--input", "hello"],
            &["sign", "message", "--private-key", "   ", "--input", "hello"],
            &["sign", "multihash", "--private-key", "", "--input", "AA=="],
            &["sign", "binary", "--private-key", "", "--input", "0xdeadbeef"],
            &["--private-key", "", "sign", "message", "--input", "hello"],
        ];
        for args in cases {
            let cli = parse(args).unwrap();
            let err = prepare(cli).err().unwrap();
            assert_eq!(err.to_string(), "Private key is empty", "{args:?}");
        }
    }

    #[test]
    fn onboard_rejects_blank_private_key_and_skips_prompt_for_replace_refused_key() {
        let blank_cases: &[&[&str]] = &[
            &[
                "onboard",
                "--agent-name",
                "test-agent",
                "--invite-code",
                "INVITE-1",
                "--network",
                "devnet",
                "--private-key",
                "",
            ],
            &[
                "onboard",
                "--agent-name",
                "test-agent",
                "--invite-code",
                "INVITE-1",
                "--network",
                "devnet",
                "--private-key",
                "   ",
            ],
            &[
                "--private-key",
                "",
                "onboard",
                "--agent-name",
                "test-agent",
                "--invite-code",
                "INVITE-1",
                "--network",
                "devnet",
            ],
        ];
        for args in blank_cases {
            let cli = parse(args).unwrap();
            let err = prepare(cli).err().unwrap();
            assert_eq!(err.to_string(), "Private key is empty", "{args:?}");
        }

        // An .env with only PARTY_AGENT_PUBLIC_KEY and --replace-refused-key must not prompt.
        let dir = std::env::temp_dir().join(format!(
            "cloud-agent-onboard-test-{}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let env_path = dir.join(".env");
        let public_key = test_keys::ed25519::signing_key("cli.tests.env_public_key").verifying_key();
        let env_body = format!("PARTY_AGENT_PUBLIC_KEY={}\n", bs58::encode(public_key.to_bytes()).into_string());
        std::fs::write(&env_path, env_body).unwrap();
        let env_str = env_path.to_str().unwrap();
        let cli = parse(&[
            "--env-file",
            env_str,
            "onboard",
            "--agent-name",
            "test-agent",
            "--invite-code",
            "INVITE-1",
            "--network",
            "devnet",
            "--replace-refused-key",
        ])
        .unwrap();
        let job = prepare(cli).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(matches!(job, Some(Job::Onboard(ref a)) if a.replace_refused_key && a.key.is_none()));
    }

    #[test]
    fn ml_dsa_65_key_spec_flag_parses_case_insensitively_and_onboard_default_stays_none() {
        for flag in ["ML-DSA-65", "ml-dsa-65", "mldsa65", "ml_dsa_65", "mldsa-65"] {
            let cli = parse(&[
                "onboard",
                "--agent-name",
                "mldsa-test",
                "--invite-code",
                "AGT-TEST",
                "--network",
                "devnet",
                "--key-spec",
                flag,
            ])
            .unwrap();
            assert!(
                matches!(
                    cli.command,
                    Commands::Onboard {
                        key_spec: Some(CliKeySpec::MlDsa65),
                        ..
                    }
                ),
                "expected MlDsa65 for --key-spec {flag}"
            );
            assert_eq!(CliKeySpec::MlDsa65.to_single_party_key_spec(), Some(PartyKeySpec::MlDsa65));
        }

        for flag in ["composite", "p384+ml-dsa-65", "composite-p384-mldsa65"] {
            let cli = parse(&[
                "onboard",
                "--agent-name",
                "comp-test",
                "--invite-code",
                "AGT-TEST",
                "--network",
                "devnet",
                "--key-spec",
                flag,
            ])
            .unwrap();
            assert!(
                matches!(
                    cli.command,
                    Commands::Onboard {
                        key_spec: Some(CliKeySpec::Composite),
                        ..
                    }
                ),
                "expected Composite for --key-spec {flag}"
            );
            assert_eq!(CliKeySpec::Composite.to_single_party_key_spec(), None);
        }

        let default_onboard = parse(&[
            "onboard",
            "--agent-name",
            "mldsa-test",
            "--invite-code",
            "AGT-TEST",
            "--network",
            "devnet",
        ])
        .unwrap();
        assert!(matches!(
            default_onboard.command,
            Commands::Onboard { key_spec: None, .. }
        ));

        let gen_cmd = parse(&["generate-private-key", "--key-spec", "ML-DSA-65"]).unwrap();
        assert!(matches!(
            gen_cmd.command,
            Commands::GeneratePrivateKey {
                key_spec: CliKeySpec::MlDsa65
            }
        ));

        let (priv_b64, pub_b58) =
            agent_logic::sign::generate_keypair_for_spec(PartyKeySpec::MlDsa65).unwrap();
        assert_eq!(priv_b64.len(), 72);
        assert!(pub_b58.len() >= 2690 && pub_b58.len() <= 2700);
        let signer = agent_logic::signer::AgentSigner::from_private_key(&priv_b64).unwrap();
        assert_eq!(signer.key_spec(), PartyKeySpec::MlDsa65);
        assert_eq!(signer.public_key().as_bytes().len(), 1974);
    }

    #[test]
    fn info_party_rejects_blank_private_key_and_blank_party_flags() {
        for args in [
            &["--private-key", "", "info", "party"][..],
            &["--private-key", "   ", "info", "party"],
            &["info", "party", "--private-key", ""],
        ] {
            let cli = parse(args).unwrap();
            let err = prepare(cli).err().unwrap();
            assert_eq!(err.to_string(), "Private key is empty", "{args:?}");
        }
        for args in [
            &["--party", "", "info", "party"][..],
            &["--party", "   ", "info", "party"],
            &["info", "party", "--party", ""],
        ] {
            let cli = parse(args).unwrap();
            let err = prepare(cli).err().unwrap();
            assert_eq!(err.to_string(), "Party ID is empty", "{args:?}");
        }
    }

    #[test]
    fn resolve_key_overrides_recognizes_mldsa_op_key_and_composite_spec_aliases() {
        use std::collections::HashMap;

        // Every AgentKeyMode::parse composite alias skips the single-key prompt.
        for alias in [
            "composite",
            "p384+ml-dsa-65",
            "p384+mldsa65",
            "p-384+ml-dsa-65",
            "composite-p384-mldsa65",
            "composite_p384_mldsa65",
            "  P-384+ML-DSA-65  ",
        ] {
            let env_map: HashMap<&str, String> = HashMap::from([
                ("PARTY_AGENT", "comp::1220".to_string()),
                ("PARTY_AGENT_KEY_SPEC", alias.to_string()),
            ]);
            let overrides = resolve_key_overrides_with(
                None,
                None,
                None,
                &|k| env_map.get(k).cloned(),
                || panic!("must not prompt for composite spec {alias:?}"),
            )
            .unwrap();
            assert!(overrides.private_key.is_none(), "{alias:?}");
        }

        // Either operational composite private key alone skips the single-key prompt.
        for op_var in [
            "PARTY_AGENT_OP_P384_PRIVATE_KEY",
            "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
        ] {
            let env_map: HashMap<&str, String> = HashMap::from([
                ("PARTY_AGENT", "comp::1220".to_string()),
                (op_var, "some-key-material".to_string()),
            ]);
            let overrides = resolve_key_overrides_with(
                None,
                None,
                None,
                &|k| env_map.get(k).cloned(),
                || panic!("must not prompt when {op_var} is set"),
            )
            .unwrap();
            assert!(overrides.private_key.is_none(), "{op_var}");
        }

        // The remote signer holds the keys: nothing to prompt for.
        let env_map: HashMap<&str, String> = HashMap::from([
            ("PARTY_AGENT", "comp::1220".to_string()),
            ("SIGNER_MODE", "remote".to_string()),
        ]);
        let overrides = resolve_key_overrides_with(
            None,
            None,
            None,
            &|k| env_map.get(k).cloned(),
            || panic!("must not prompt with the remote signer"),
        )
        .unwrap();
        assert!(overrides.private_key.is_none());

        // Single-key specs with a known party and no private key still prompt.
        for spec in ["ed25519", "p384", "ml-dsa-65"] {
            let env_map: HashMap<&str, String> = HashMap::from([
                ("PARTY_AGENT", "single::1220".to_string()),
                ("PARTY_AGENT_KEY_SPEC", spec.to_string()),
            ]);
            let mut prompted = false;
            let overrides = resolve_key_overrides_with(
                None,
                None,
                None,
                &|k| env_map.get(k).cloned(),
                || {
                    prompted = true;
                    Ok(Zeroizing::new(KEY.clone()))
                },
            )
            .unwrap();
            assert!(prompted, "expected prompt for single-key spec {spec}");
            assert_eq!(overrides.private_key.as_deref().map(String::as_str), Some(KEY.as_str()));
        }
    }
}
