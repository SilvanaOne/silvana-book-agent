//! `local-operational-signer serve` runs the reference signer; `keygen` writes a key file, and
//! `token` makes a ring's seed and the callers' tokens.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
#![forbid(unsafe_code)]

use std::fs;
use std::io::Write as _;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};

use agent_store::token::{self, Mint, Revocations, Ring};
use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use local_operational_signer::keys::{self, KeyKind};
use local_operational_signer::tokens::{TokenRules, read_ring};
use local_operational_signer::{Config, own_uid, serve};
use rand::TryRng as _;
use signing_gate::Network;
use signing_gate::policy::tickets::{TICKET_THRESHOLD_AMOUNTS, TicketThresholds};
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::util::SubscriberInitExt as _;
use zeroize::Zeroizing;

/// The longest seed file read: 64 hex digits and a line end.
const MAX_SEED_FILE: u64 = 256;

#[derive(Parser)]
#[command(version, about = "Reference operational signer for a cloud-agent in remote signing mode")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve OperationalSigner and the agents' store on a Unix socket.
    Serve {
        /// The socket to create: mode 0600, or 0660 with --allow-uid, in a folder only the signer may write.
        #[arg(long)]
        socket: PathBuf,
        /// The folder of party records (*.json), the signer's alone; ceremony requests go to its ceremonies/.
        #[arg(long)]
        records: PathBuf,
        /// The agents' store folder, the signer's alone; --records when not given. A folder of its
        /// own, as on its own volume, keeps the agents' data apart from the records.
        #[arg(long)]
        store_dir: Option<PathBuf>,
        /// The folder of key files (mode 0700, files 0600).
        #[arg(long)]
        keys: PathBuf,
        /// The network served: every token's audience, and the only records read.
        #[arg(long, value_parser = ["devnet", "mainnet"])]
        network: String,
        /// The ring file, the signer's alone: `<ring>=<base64url SHA-256 of its public key>` lines.
        #[arg(long)]
        token_ring: PathBuf,
        /// The host role every token must name, lp-host-NN.
        #[arg(long)]
        host_role: String,
        /// Revoked tokens by key id `<ring>.<token>`, comma-separated.
        #[arg(long, default_value = "")]
        revoked_kids: String,
        /// LPs whose every token is revoked, comma-separated.
        #[arg(long, default_value = "")]
        revoked_subs: String,
        /// A peer uid allowed in (repeatable): the agent's. Unset allows only the signer's own uid,
        /// which needs --allow-own-uid.
        #[arg(long = "allow-uid")]
        allow_uids: Vec<u32>,
        /// Let the signer's own uid call it, as when one user runs both (for tests).
        #[arg(long)]
        allow_own_uid: bool,
        /// Ticket thresholds, `ID=amount,...`; unset refuses every quote without a ticket.
        #[arg(long, env = TICKET_THRESHOLD_AMOUNTS, default_value = "")]
        ticket_thresholds: String,
    },
    /// Write a new key file and print its key reference and SPKI as JSON.
    Keygen {
        #[arg(long)]
        keys: PathBuf,
        /// The key reference (the file name) a record names.
        #[arg(long)]
        name: String,
        #[arg(long, value_enum)]
        kind: KeyKind,
    },
    /// The callers' tokens: a ring's seed, and tokens minted from it.
    #[command(subcommand)]
    Token(TokenCommand),
    /// The party records: a new one for an onboarding, its hosting, its order.
    #[command(subcommand)]
    Record(RecordCommand),
    /// A ceremony the roots answered: take the answer into the record, then close it.
    #[command(subcommand)]
    Ceremony(CeremonyCommand),
    /// An agent's config in the store: its env and agent.toml.
    #[command(subcommand)]
    Config(ConfigCommand),
}

#[derive(Subcommand)]
enum RecordCommand {
    /// Write a new record, PROVISIONING with an onboarding ordered, as <records>/<lp>.json.
    New(Box<NewArgs>),
    /// Set the hosting of a record still provisioning, as the first `ceremony run` reported it.
    Hosting {
        #[arg(long)]
        record: PathBuf,
        /// `<participant uid>=confirmation|observation` (repeatable).
        #[arg(long = "host", required = true)]
        hosts: Vec<String>,
        #[arg(long, default_value_t = 1)]
        threshold: u32,
    },
    /// Order a ceremony, putting the record in the state it needs.
    Order {
        #[arg(long)]
        record: PathBuf,
        /// onboarding, op_rotation, op_recovery, root_rotation, genesis, hosting_add, hosting_remove or hosting_threshold.
        #[arg(long)]
        order: String,
    },
}

/// What `record new` is made from.
#[derive(clap::Args)]
struct NewArgs {
    #[arg(long)]
    records: PathBuf,
    /// The roots' public half, from `cloud-agent airgap init-root`.
    #[arg(long)]
    root_pub: PathBuf,
    /// The party hint: the party id is `<hint>::<the roots' namespace>`.
    #[arg(long)]
    hint: String,
    /// The LP, lp-NN, which its tokens name.
    #[arg(long)]
    lp: String,
    #[arg(long, value_parser = ["devnet", "mainnet"])]
    network: String,
    /// The folder of key files.
    #[arg(long)]
    keys: PathBuf,
    #[arg(long, default_value = "op-p384")]
    op_p384: String,
    #[arg(long, default_value = "op-mldsa65")]
    op_mldsa65: String,
    #[arg(long, default_value = "quote")]
    quote: String,
    /// The server's values, from `cloud-agent ceremony server-config`.
    #[arg(long)]
    server_env: PathBuf,
    /// A market the party may trade: `<id>,<base admin>,<base id>,<quote admin>,<quote id>` (repeatable).
    #[arg(long = "market")]
    markets: Vec<String>,
    /// Only log what the rules refuse, rather than refusing it (for a trial).
    #[arg(long)]
    observe: bool,
}

#[derive(Subcommand)]
enum CeremonyCommand {
    /// Check the roots' answer against the request this signer kept, then write it into the record.
    Import {
        #[arg(long)]
        record: PathBuf,
        #[arg(long)]
        response: PathBuf,
    },
    /// Close the ceremony whose answer the record holds: the new keys, serials and op-cert.
    Close {
        #[arg(long)]
        record: PathBuf,
    },
}

#[derive(Subcommand)]
enum ConfigCommand {
    /// Write the agent's config for the record's party: the server's values, its network, party and
    /// roots, and agent.toml. A private key or the control marker is refused.
    Put {
        #[arg(long)]
        record: PathBuf,
        #[arg(long)]
        server_env: PathBuf,
        #[arg(long)]
        agent_toml: Option<PathBuf>,
        /// The store folder `serve --store-dir` names; the record's folder when not given.
        #[arg(long)]
        store_dir: Option<PathBuf>,
    },
}

fn describe(record: &signing_gate::record::PartyRecord) -> String {
    let order = record.ceremony_order.map_or("none", |kind| kind.as_str());
    format!(
        "{} on {}: state {}, order {order}, serials {}/{}, hosts {}",
        record.party_id,
        record.network,
        record.state.as_str(),
        record.dnd_serial,
        record.ptp_serial,
        record.hosting.hosts.len()
    )
}

fn run_admin(command: Command) -> Result<()> {
    use local_operational_signer::admin;
    match command {
        Command::Record(RecordCommand::New(args)) => {
            let NewArgs {
                records,
                root_pub,
                hint,
                lp,
                network,
                keys,
                op_p384,
                op_mldsa65,
                quote,
                server_env,
                markets,
                observe,
            } = *args;
            let record = admin::new_record(&admin::NewRecord {
                root_pub: &root_pub,
                hint: &hint,
                lp: &lp,
                network: &network,
                keys: &keys,
                op_p384: &op_p384,
                op_mldsa65: &op_mldsa65,
                quote: &quote,
                server_env: &server_env,
                markets: &markets,
                observe,
            })?;
            let path = admin::write_new_record(&records, &record)?;
            println!("wrote {}: {}", path.display(), describe(&record));
        }
        Command::Record(RecordCommand::Hosting { record, hosts, threshold }) => {
            let updated = admin::set_hosting(&record, &hosts, threshold)?;
            println!("hosting set: {}", describe(&updated));
        }
        Command::Record(RecordCommand::Order { record, order }) => {
            let kind = signing_gate::record::CeremonyKind::parse(&order).ok_or_else(|| anyhow!("{order:?} is not a ceremony"))?;
            let updated = admin::set_order(&record, kind)?;
            println!("ordered: {}", describe(&updated));
        }
        Command::Ceremony(CeremonyCommand::Import { record, response }) => {
            let updated = admin::import_response(&record, &response)?;
            println!("answer imported: {}", describe(&updated));
        }
        Command::Ceremony(CeremonyCommand::Close { record }) => {
            let closed = admin::close_ceremony(&record)?;
            println!("closed: {}", describe(&closed));
        }
        Command::Config(ConfigCommand::Put { record, server_env, agent_toml, store_dir }) => {
            let dir = admin::put_config(&record, &server_env, agent_toml.as_deref(), store_dir.as_deref())?;
            println!("config written to {}", dir.display());
        }
        _ => {}
    }
    Ok(())
}

#[derive(Subcommand)]
enum TokenCommand {
    /// Make a ring's seed in a new private file and print the ring entry that checks its tokens.
    Keygen {
        /// The new file for the seed, 64 hex digits; it must not exist.
        #[arg(long)]
        seed_file: PathBuf,
        /// The ring's id: 1 to 62 of [A-Za-z0-9_-].
        #[arg(long)]
        ring: String,
    },
    /// Mint a token into a new private file; prints its key id, LP, host role, audience and expiry.
    Mint {
        #[arg(long)]
        seed_file: PathBuf,
        #[arg(long)]
        ring: String,
        /// The token's own id in the ring, which a revocation names.
        #[arg(long)]
        token_id: String,
        /// The LP, lp-NN: the `lp_id` of its record.
        #[arg(long)]
        lp: String,
        /// The host role that presents it, lp-host-NN.
        #[arg(long)]
        host_role: String,
        #[arg(long, value_parser = ["devnet", "mainnet"])]
        network: String,
        /// Days it lives, at most 400.
        #[arg(long, default_value_t = token::DEFAULT_TTL_DAYS)]
        ttl_days: u64,
        /// The new file for the token; it must not exist.
        #[arg(long)]
        out: PathBuf,
    },
}

async fn shutdown() {
    let mut term = match signal(SignalKind::terminate()) {
        Ok(term) => term,
        Err(e) => {
            error!("cannot watch SIGTERM: {e}");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
    info!("shutting down");
}

fn now_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

fn write_new_private(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("{} (a new file)", path.display()))?;
    file.write_all(bytes).with_context(|| format!("{}", path.display()))?;
    file.sync_all().with_context(|| format!("{}", path.display()))
}

fn read_seed(path: &Path) -> Result<Zeroizing<[u8; 32]>> {
    let text = local_operational_signer::read_private(path, own_uid()?, "seed file", MAX_SEED_FILE, true)?;
    let mut seed = Zeroizing::new([0u8; 32]);
    hex::decode_to_slice(text.trim(), seed.as_mut()).map_err(|_| anyhow!("{} does not hold 64 hex digits", path.display()))?;
    Ok(seed)
}

fn token_keygen(seed_file: &Path, ring: &str) -> Result<()> {
    let mut seed = Zeroizing::new([0u8; 32]);
    rand::rngs::SysRng
        .try_fill_bytes(seed.as_mut())
        .map_err(|e| anyhow!("OS random source failed: {e}"))?;
    let entry = token::ring_entry(&seed, ring)?;
    let text = Zeroizing::new(hex::encode(seed.as_ref()));
    write_new_private(seed_file, text.as_bytes())?;
    println!("{entry}");
    Ok(())
}

fn token_mint(seed_file: &Path, mint: &Mint<'_>, out: &Path) -> Result<()> {
    let seed = read_seed(seed_file)?;
    let minted = Zeroizing::new(token::mint(&seed, mint)?);
    let ring = Ring::parse(&token::ring_entry(&seed, mint.ring_id)?)?;
    let verified = token::verify(&minted, &ring, &Revocations::default(), &token::audience(mint.network), mint.issued_at)?;
    write_new_private(out, minted.as_bytes())?;
    let line = serde_json::json!({
        "kid": verified.kid,
        "lp": verified.lp,
        "host_role": verified.host_role,
        "aud": token::audience(mint.network),
        "expires_at": verified.expires_at,
    });
    println!("{line}");
    Ok(())
}

async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Serve {
            socket,
            records,
            store_dir,
            keys,
            network,
            token_ring,
            host_role,
            revoked_kids,
            revoked_subs,
            allow_uids,
            allow_own_uid,
            ticket_thresholds,
        } => {
            let thresholds = TicketThresholds::parse(&ticket_thresholds)?;
            let network = Network::parse(&network).map_err(|_| anyhow!("--network is devnet or mainnet"))?;
            let ring = read_ring(&token_ring, own_uid()?)?;
            let tokens = TokenRules::new(ring, Revocations::parse(&revoked_kids, &revoked_subs)?, network, &host_role)?;
            serve(
                Config {
                    socket,
                    store: store_dir.unwrap_or_else(|| records.clone()),
                    records,
                    keys,
                    tokens,
                    allow_uids,
                    allow_own_uid,
                    thresholds,
                },
                shutdown(),
            )
            .await
        }
        Command::Keygen { keys, name, kind } => {
            let spki = keys::generate(&keys, &name, kind).context("keygen")?;
            let line = serde_json::json!({ "key_ref": name, "kind": kind, "spki": spki });
            println!("{line}");
            Ok(())
        }
        Command::Token(TokenCommand::Keygen { seed_file, ring }) => token_keygen(&seed_file, &ring),
        Command::Token(TokenCommand::Mint {
            seed_file,
            ring,
            token_id,
            lp,
            host_role,
            network,
            ttl_days,
            out,
        }) => {
            let ttl_secs = ttl_days.checked_mul(86_400).ok_or_else(|| anyhow!("--ttl-days is too large"))?;
            let mint = Mint {
                ring_id: &ring,
                token_id: &token_id,
                lp: &lp,
                host_role: &host_role,
                network: &network,
                issued_at: now_secs(),
                ttl_secs,
            };
            token_mint(&seed_file, &mint, &out)
        }
        command @ (Command::Record(_) | Command::Ceremony(_) | Command::Config(_)) => run_admin(command),
    }
}

fn main() -> ExitCode {
    let _ = tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .with_writer(std::io::stderr)
        .finish()
        .try_init();
    let cli = Cli::parse();
    let runtime = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
        Ok(runtime) => runtime,
        Err(e) => {
            error!("cannot start the runtime: {e}");
            return ExitCode::from(2);
        }
    };
    match runtime.block_on(run(cli)) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}
