//! `usdcx`: move USDC between Ethereum and Canton through Circle's xReserve
//! and Digital Asset's USDCx bridge.
//!
//! Canton operations (onboard, mint, burn, reclaim, pre-approval, offboard)
//! are typed operations of the ledger service: the server builds each
//! transaction, this agent verifies it strictly (pinned parties and packages,
//! matching hash), signs it with the party's key and executes it. Ethereum
//! deposits are either printed for a wallet or signed here with a key typed
//! at a hidden prompt, which is never stored.
//!
//! Exit codes: 0 done; 1 nothing was committed (the command may be run
//! again); 3 something was or may have been submitted and is not finished —
//! continue with `usdcx track` or the same `--request-id`, never by starting
//! the operation again.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

pub mod acs;
mod agreement;
pub(crate) mod burn;
pub mod chain;
pub mod circle;
mod deposit;
pub mod eth;
pub mod ethaddr;
mod ethrpc;
pub mod follow;
mod http;
mod progress;
mod relay;
pub mod rpc;
pub mod state;

use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_logic::config::BaseConfig;
use agent_logic::secret::Zeroizing;
use anyhow::{Result, anyhow, bail};
use clap::Subcommand;
use tx_verifier::usdcx::UsdcxNetwork;

use crate::ledger_client::DAppProviderClient;
pub(crate) use agreement::onboard_command;
use chain::EthNetwork;

/// Request timeout of the ledger client of these commands: above the
/// ledger service's own 90 s budget and orderbook-rpc's 120 s bound, so
/// their answer arrives before the client gives up.
pub(crate) const REQUEST_TIMEOUT_SECS: u64 = 150;

/// How long onboarding waits for DA's answer to the agreement request, by
/// default in `usdcx onboard` and always in `cloud-agent onboard`.
pub(crate) const ONBOARD_WAIT_SECS: u64 = 300;

#[derive(Subcommand)]
pub enum UsdcxCommands {
    /// The party's bridge state: agreement, deposits, withdrawals, USDCx balance
    Status,
    /// Onboard the party to the USDCx bridge (DA accepts within about a minute)
    Onboard {
        /// Let DA mint deposits directly, without a DepositAttestation to mint
        #[arg(long)]
        pre_approval: bool,
        /// Reuse the request id an interrupted onboarding printed
        #[arg(long)]
        request_id: Option<String>,
        /// How long to wait for DA's answer
        #[arg(long, default_value_t = ONBOARD_WAIT_SECS)]
        timeout_secs: u64,
    },
    /// Ethereum USDC → Canton USDCx: print the transactions for a wallet, or
    /// send them with an Ethereum key typed at a hidden prompt
    Deposit {
        /// USDC amount (at most 6 decimals)
        #[arg(long)]
        amount: String,
        /// Only print DA's deposit page and the transactions to send from a wallet
        #[arg(long)]
        print_only: bool,
        /// With --print-only: check this Ethereum address's balance and allowance
        #[arg(long, requires = "print_only")]
        from: Option<String>,
        /// Stop at the DepositAttestation instead of minting it
        #[arg(long)]
        no_mint: bool,
        /// How long to wait for the deposit to reach Canton
        #[arg(long, default_value_t = 45)]
        timeout_mins: u64,
    },
    /// Mint a DepositAttestation of the party
    Mint {
        /// The attestation to mint (required when several are pending)
        #[arg(long)]
        attestation_cid: Option<String>,
        /// Wait for an attestation to appear
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 45)]
        timeout_mins: u64,
    },
    /// Canton USDCx → Ethereum USDC (Circle releases it, minus its fee)
    Burn {
        /// USDCx amount to burn (at most 6 decimals)
        #[arg(long)]
        amount: String,
        /// Ethereum address that receives the USDC
        #[arg(long)]
        to: String,
        /// Continue the withdrawal an interrupted run printed
        #[arg(long)]
        request_id: Option<String>,
        /// Burn the amount plus Circle's fee, so that the amount arrives
        #[arg(long)]
        fee_on_top: bool,
        /// How long to wait for Digital Asset's confirmation of the payout
        #[arg(long, default_value_t = 60)]
        timeout_mins: u64,
    },
    /// Take back the USDCx of a withdrawal DA revoked
    Reclaim {
        /// The RevokedWithdrawAttestation
        #[arg(long)]
        revoked_cid: String,
    },
    /// Switch DA's direct minting of deposits on or off
    PreApproval {
        #[arg(long, conflicts_with = "disable", required_unless_present = "disable")]
        enable: bool,
        #[arg(long)]
        disable: bool,
    },
    /// End the party's bridge agreement
    Offboard {
        #[arg(long, default_value = "")]
        reason: String,
    },
    /// Continue open withdrawals and deposits, and follow recent deposits to the party sent from
    /// elsewhere (such as Digital Asset's deposit page)
    Track {
        /// Register a deposit by its Ethereum deposit transaction hash (not the USDC approval sent
        /// before it)
        #[arg(long)]
        eth_tx: Option<String>,
        /// Wait until they finish
        #[arg(long)]
        wait: bool,
        #[arg(long, default_value_t = 45)]
        timeout_mins: u64,
    },
}

impl UsdcxCommands {
    /// Whether the command sends from Ethereum with a prompted key.
    pub fn needs_ethereum_key(&self) -> bool {
        matches!(
            self,
            UsdcxCommands::Deposit {
                print_only: false,
                ..
            }
        )
    }

    /// Whether the command reads Ethereum (deposits, payouts): through the node
    /// `ETHEREUM_RPC_URL` names, else through the rpc.
    pub fn needs_ethereum(&self) -> bool {
        matches!(
            self,
            UsdcxCommands::Deposit { .. }
                | UsdcxCommands::Burn { .. }
                | UsdcxCommands::Track { .. }
        )
    }
}

/// The Ethereum network a `usdcx` command would use (`--network`, else the
/// configured synchronizer's); none when that would fail, which the command
/// itself then reports.
pub fn eth_network(network_name: Option<&str>, config: &BaseConfig) -> Option<&'static EthNetwork> {
    let options = UsdcxOptions {
        network: network_name.map(str::to_string),
        ..Default::default()
    };
    let net = network(&options, config).ok()?;
    EthNetwork::by_name(net.name).ok()
}

/// Options shared by the `usdcx` commands.
#[derive(Debug, Clone, Default)]
pub struct UsdcxOptions {
    /// `mainnet` or `testnet`; defaults to the network of the configured synchronizer.
    pub network: Option<String>,
    /// Base of the local state; defaults to `<agent folder>/usdcx`.
    pub state_dir: Option<PathBuf>,
    /// Do not ask for confirmations.
    pub yes: bool,
}

// The exit code 3 marker lives at the crate root, so commands outside this feature can use it
pub(crate) use crate::pending;
pub use crate::{Pending, is_pending};

/// Error texts after which a submission may have committed: an earlier
/// execute that may still land, the ledger service's unknown outcome or open
/// burn, and a command id the participant already has.
const IN_DOUBT: [&str; 5] = [
    "USDCX_OUTCOME_UNKNOWN",
    "USDCX_BURN_PENDING",
    "DUPLICATE_COMMAND",
    "SUBMISSION_ALREADY_IN_FLIGHT",
    "Command already submitted",
];

/// Whether a submission error leaves its outcome in doubt: the operation
/// may have committed, so it is finished from the ledger or by running the
/// same command again, never reported as failed.
pub(crate) fn in_doubt(err: &anyhow::Error) -> bool {
    let text = format!("{err:#}");
    crate::ledger_client::is_ambiguous_execute_error(err)
        || IN_DOUBT.iter().any(|m| text.contains(m))
}

/// What every command works with.
pub(crate) struct Ctx {
    pub client: DAppProviderClient,
    pub party: String,
    pub net: &'static UsdcxNetwork,
    pub eth: &'static EthNetwork,
    /// The party's state directory for this network.
    pub dir: PathBuf,
    pub verbose: bool,
    pub dry_run: bool,
    /// Skip confirmations.
    pub yes: bool,
    /// Confirm every submission (the global `--confirm`).
    pub confirm_all: bool,
}

/// Where the running agent's bridge state is: the network of its synchronizer and the party's
/// folder in the agent folder, as the `usdcx` commands run there use them.
#[derive(Debug, Clone)]
pub(crate) struct Home {
    pub net: &'static UsdcxNetwork,
    pub eth: &'static EthNetwork,
    pub dir: PathBuf,
}

/// The running agent's [`Home`]; an error says why it has none.
pub(crate) fn agent_home(config: &BaseConfig) -> Result<Home> {
    let net = network(&UsdcxOptions::default(), config)
        .map_err(|e| anyhow!("no USDCx network: {e:#}"))?;
    let eth = EthNetwork::by_name(net.name)?;
    let folder =
        agent_logic::agent_dir::current().ok_or_else(|| anyhow!("the agent folder is unknown"))?;
    let dir = default_party_dir(&folder, net, &config.party_id)?;
    Ok(Home { net, eth, dir })
}

impl Ctx {
    /// The running agent's context at `home`: no prompts, nothing printed by the steps it
    /// is used for.
    pub(crate) async fn for_agent(config: &BaseConfig, home: &Home) -> Result<Self> {
        let client = DAppProviderClient::new(
            &config.orderbook_grpc_url,
            &config.party_id,
            &config.role,
            &config.private_key,
            config.token_ttl_secs,
            Some(config.node_name.as_str()),
            &config.ledger_service_public_key,
            Some(config.connection_timeout_secs),
            Some(REQUEST_TIMEOUT_SECS),
        )
        .await?;
        Ok(Self {
            client,
            party: config.party_id.clone(),
            net: home.net,
            eth: home.eth,
            dir: home.dir.clone(),
            verbose: false,
            dry_run: false,
            yes: true,
            confirm_all: false,
        })
    }

    /// The rpc's relay of Ethereum and Circle, on this context's channel and token.
    pub(crate) fn relay(&self) -> std::sync::Arc<dyn relay::RelayApi> {
        std::sync::Arc::new(self.client.usdcx_relay())
    }

    pub fn reader(&mut self) -> acs::Reader<'_> {
        acs::Reader {
            client: &mut self.client,
            net: self.net,
            party: &self.party,
        }
    }

    /// Asks before an irreversible step (always for `risky` ones) unless `--yes`.
    pub async fn confirm(&self, risky: bool, action: &str, details: &str) -> Result<()> {
        if self.yes || self.dry_run || !(risky || self.confirm_all) {
            return Ok(());
        }
        let lock = agent_logic::confirm::new_confirm_lock();
        agent_logic::confirm::confirm_transaction(&lock, action, details).await
    }
}

/// The network named by `--network`, else the one of the configured synchronizer.
fn network(options: &UsdcxOptions, config: &BaseConfig) -> Result<&'static UsdcxNetwork> {
    let configured = config.synchronizer_id.trim();
    let net = match options.network.as_deref() {
        Some(name) => UsdcxNetwork::by_name(name)?,
        None if configured.is_empty() => {
            bail!("no synchronizer is configured: pass --network mainnet or --network testnet")
        }
        None => UsdcxNetwork::by_synchronizer(configured)?,
    };
    if !configured.is_empty() && !net.is_synchronizer(configured) {
        bail!(
            "the configured synchronizer {configured} is not the {} synchronizer {}",
            net.name,
            net.synchronizer_id
        );
    }
    Ok(net)
}

/// Runs one `usdcx` command. `eth_key` is the Ethereum key typed at a hidden
/// prompt, for the commands that send from Ethereum.
#[allow(clippy::too_many_arguments)]
pub async fn run_usdcx(
    config: BaseConfig,
    options: UsdcxOptions,
    command: UsdcxCommands,
    verbose: bool,
    dry_run: bool,
    force: bool,
    confirm: bool,
    eth_key: Option<Zeroizing<String>>,
) -> Result<()> {
    if force {
        bail!(
            "--force is not accepted by usdcx commands: they are signed only when the \
             transaction verifies"
        );
    }
    let net = network(&options, &config)?;
    let eth = EthNetwork::by_name(net.name)?;
    anyhow::ensure!(
        options.state_dir.is_none() || agent_logic::store::installed().is_none(),
        "--state-dir does not apply in signer mode: the agent's store keeps the USDCx logs"
    );
    let dir = match options.state_dir.clone() {
        Some(base) => state::party_dir(&base, net.name, &config.party_id),
        None => {
            let folder = agent_logic::agent_dir::current()
                .ok_or_else(|| anyhow!("the agent folder is unknown: pass --state-dir"))?;
            default_party_dir(&folder, net, &config.party_id)?
        }
    };
    let client = DAppProviderClient::new(
        &config.orderbook_grpc_url,
        &config.party_id,
        &config.role,
        &config.private_key,
        config.token_ttl_secs,
        Some(config.node_name.as_str()),
        &config.ledger_service_public_key,
        Some(config.connection_timeout_secs),
        Some(REQUEST_TIMEOUT_SECS),
    )
    .await?;
    let mut ctx = Ctx {
        client,
        party: config.party_id.clone(),
        net,
        eth,
        dir,
        verbose,
        dry_run,
        yes: options.yes,
        confirm_all: confirm,
    };
    match command {
        UsdcxCommands::Status => agreement::status(&mut ctx).await,
        UsdcxCommands::Onboard {
            pre_approval,
            request_id,
            timeout_secs,
        } => {
            agreement::onboard(
                &mut ctx,
                pre_approval,
                request_id,
                Duration::from_secs(timeout_secs),
            )
            .await
        }
        UsdcxCommands::Deposit {
            amount,
            print_only,
            from,
            no_mint,
            timeout_mins,
        } => {
            let args = deposit::DepositArgs {
                amount,
                print_only,
                from,
                no_mint,
                timeout: minutes(timeout_mins)?,
            };
            deposit::deposit(&mut ctx, args, eth_key).await
        }
        UsdcxCommands::Mint {
            attestation_cid,
            wait,
            timeout_mins,
        } => deposit::mint(&mut ctx, attestation_cid, wait, minutes(timeout_mins)?).await,
        UsdcxCommands::Burn {
            amount,
            to,
            request_id,
            fee_on_top,
            timeout_mins,
        } => {
            let args = burn::BurnArgs {
                amount,
                to,
                request_id,
                fee_on_top,
                timeout: minutes(timeout_mins)?,
            };
            burn::burn(&mut ctx, args).await
        }
        UsdcxCommands::Reclaim { revoked_cid } => burn::reclaim(&mut ctx, &revoked_cid).await,
        UsdcxCommands::PreApproval { enable, disable } => {
            agreement::pre_approval(&mut ctx, enable && !disable).await
        }
        UsdcxCommands::Offboard { reason } => agreement::offboard(&mut ctx, &reason).await,
        UsdcxCommands::Track {
            eth_tx,
            wait,
            timeout_mins,
        } => {
            let timeout = minutes(timeout_mins)?;
            // A refused --eth-tx, or a deposit log that cannot be read, does
            // not keep open withdrawals from being continued.
            let registered = match eth_tx.as_deref() {
                Some(hash) => deposit::register_wallet_deposit(&mut ctx, hash).await,
                None => Ok(()),
            };
            // Deposits sent from elsewhere are looked for first, so that a
            // wait for a withdrawal does not delay them.
            let looked = deposit::look_outside(&mut ctx, eth_tx.as_deref()).await;
            let burns = burn::track(&mut ctx, wait, timeout).await;
            let deposits = match looked {
                Ok(looked) => deposit::track(&mut ctx, wait, timeout, looked).await,
                Err(e) => Err(e),
            };
            one_outcome(vec![registered, burns, deposits])
        }
    }
}

/// One outcome for several: done when all are; else a pending one, since
/// something is still open; else the first error. The errors not returned
/// are printed, so that none goes unsaid.
fn one_outcome(results: Vec<Result<()>>) -> Result<()> {
    let mut errors: Vec<anyhow::Error> = results.into_iter().filter_map(Result::err).collect();
    let chosen = errors.iter().position(is_pending).unwrap_or(0);
    if chosen >= errors.len() {
        return Ok(());
    }
    let chosen = errors.remove(chosen);
    for other in &errors {
        agent_logic::errln!("{other:#}");
    }
    Err(chosen)
}

/// The party's state directory in the agent folder `folder`, after the
/// one-time move of its state from where earlier versions kept it.
fn default_party_dir(folder: &Path, net: &UsdcxNetwork, party: &str) -> Result<PathBuf> {
    let home = std::env::var_os("HOME");
    state::settle_party_dir(
        &state::default_base(folder),
        state::legacy_base(home.as_deref()).as_deref(),
        net.name,
        party,
    )
}

/// Phase 1 of the bridge step during `cloud-agent onboard`: submits the USDCx bridge agreement
/// request on `net` unless an agreement or pending request already exists, without blocking on
/// Digital Asset's confirmation. Returns `Ok(Some(rejected_before))` when a request is waiting
/// for Digital Asset's confirmation at the end of onboarding, or `Ok(None)` when already onboarded.
pub(crate) async fn submit_onboard_party(
    client: DAppProviderClient,
    party: &str,
    net: &'static UsdcxNetwork,
    folder: &Path,
    pre_approval: bool,
) -> Result<Option<Vec<String>>> {
    let mut ctx = Ctx {
        client,
        party: party.to_string(),
        net,
        eth: EthNetwork::by_name(net.name)?,
        dir: default_party_dir(folder, net, party)?,
        verbose: false,
        dry_run: false,
        yes: false,
        confirm_all: false,
    };
    match agreement::submit_onboard_request(&mut ctx, pre_approval, None).await? {
        agreement::OnboardRequestStep::AlreadyOnboarded
        | agreement::OnboardRequestStep::DryRun => Ok(None),
        agreement::OnboardRequestStep::WaitingForDa { rejected_before } => {
            agent_logic::out!(
                "  USDCx bridge agreement request is on the ledger — continuing onboarding now; \
                 will wait for Digital Asset's confirmation at the end."
            );
            Ok(Some(rejected_before))
        }
    }
}

/// Phase 2 of the bridge step at the very end of `cloud-agent onboard`: polls for Digital Asset's
/// confirmation of the USDCx bridge agreement request with a 1-minute progress heartbeat.
pub(crate) async fn wait_onboard_party_confirmation(
    client: DAppProviderClient,
    party: &str,
    net: &'static UsdcxNetwork,
    folder: &Path,
    pre_approval: bool,
    rejected_before: &[String],
) -> Result<()> {
    let mut ctx = Ctx {
        client,
        party: party.to_string(),
        net,
        eth: EthNetwork::by_name(net.name)?,
        dir: default_party_dir(folder, net, party)?,
        verbose: false,
        dry_run: false,
        yes: false,
        confirm_all: false,
    };
    agreement::wait_onboard_confirmation(
        &mut ctx,
        pre_approval,
        rejected_before,
        Duration::from_secs(ONBOARD_WAIT_SECS),
        true,
    )
    .await
}

fn minutes(m: u64) -> Result<Duration> {
    m.checked_mul(60)
        .map(Duration::from_secs)
        .ok_or_else(|| anyhow!("--timeout-mins {m} is too large"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tx_verifier::usdcx::{MAINNET, TESTNET};

    #[test]
    fn the_commands_that_read_ethereum_get_an_rpc_endpoint() {
        let parse = |args: &[&str]| -> UsdcxCommands {
            #[derive(clap::Parser)]
            struct Cli {
                #[command(subcommand)]
                command: UsdcxCommands,
            }
            <Cli as clap::Parser>::try_parse_from(
                std::iter::once("usdcx").chain(args.iter().copied()),
            )
            .unwrap()
            .command
        };
        for args in [
            &["deposit", "--amount", "10", "--print-only"][..],
            &[
                "burn",
                "--amount",
                "10",
                "--to",
                "0x1234567890abcdef1234567890abcdef12345678",
            ],
            &["track"],
        ] {
            assert!(parse(args).needs_ethereum(), "{args:?}");
        }
        for args in [
            &["status"][..],
            &["mint"],
            &["onboard"],
            &["pre-approval", "--enable"],
        ] {
            assert!(!parse(args).needs_ethereum(), "{args:?}");
        }
        // The network follows the configured synchronizer.
        let mut config = BaseConfig::test_minimal().unwrap();
        config.synchronizer_id = MAINNET.synchronizer_id.to_string();
        assert_eq!(
            eth_network(None, &config).map(|e| e.public_rpc),
            Some(chain::MAINNET.public_rpc)
        );
        assert_eq!(eth_network(Some("devnet"), &config), None);
        config.synchronizer_id = TESTNET.synchronizer_id.to_string();
        assert_eq!(eth_network(None, &config).map(|e| e.name), Some("testnet"));
    }

    /// The network chosen for the configured `synchronizer_id` and `--network` `name`.
    fn network_of(synchronizer_id: &str, name: Option<&str>) -> Result<&'static str> {
        let mut config = BaseConfig::test_minimal()?;
        config.synchronizer_id = synchronizer_id.to_string();
        let options = UsdcxOptions {
            network: name.map(str::to_string),
            ..Default::default()
        };
        network(&options, &config).map(|n| n.name)
    }

    #[test]
    fn onboarding_keeps_the_state_where_the_usdcx_commands_keep_it() {
        let folder = std::env::temp_dir().join(format!("usdcx-onboard-dir-{}", std::process::id()));
        let party = "agent-1::1220ab";
        let dir = default_party_dir(&folder, &MAINNET, party).unwrap();
        assert_eq!(
            dir,
            folder.join("usdcx").join("mainnet").join("agent-1__1220ab")
        );
        assert!(
            !folder.exists(),
            "only a move of earlier state creates folders"
        );
        assert_eq!(
            default_party_dir(&folder, &TESTNET, party).unwrap(),
            state::party_dir(&state::default_base(&folder), "testnet", party)
        );
    }

    #[test]
    fn a_pending_error_stays_pending_under_more_context() {
        let err = pending("DA has not answered").context("the agent is onboarded");
        assert!(is_pending(&err));
        assert!(!is_pending(
            &anyhow!("refused").context("the agent is onboarded")
        ));
    }

    #[test]
    fn the_network_follows_the_logical_id_of_the_configured_synchronizer() {
        let physical = format!("{}::36-7", MAINNET.synchronizer_id);
        assert_eq!(network_of(&physical, None).unwrap(), "mainnet");
        assert_eq!(network_of(&physical, Some("mainnet")).unwrap(), "mainnet");
        assert!(network_of(&physical, Some("testnet")).is_err());
        assert_eq!(
            network_of(TESTNET.synchronizer_id, None).unwrap(),
            "testnet"
        );
        let truncated = format!("{}::36", MAINNET.synchronizer_id);
        assert!(network_of(&truncated, None).is_err());
        assert!(network_of(&truncated, Some("mainnet")).is_err());
        assert!(network_of("", None).is_err());
    }
}
