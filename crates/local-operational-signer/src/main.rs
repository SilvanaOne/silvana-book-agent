//! `local-operational-signer serve` runs the reference signer; `keygen` writes a key file.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
#![forbid(unsafe_code)]

use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use local_operational_signer::keys::{self, KeyKind};
use local_operational_signer::{Config, serve};
use signing_gate::policy::tickets::{TICKET_THRESHOLD_AMOUNTS, TicketThresholds};
use tokio::signal::unix::{SignalKind, signal};
use tracing::{error, info};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::util::SubscriberInitExt as _;

#[derive(Parser)]
#[command(version, about = "Reference operational signer for a cloud-agent in remote signing mode")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Serve OperationalSigner on a Unix socket.
    Serve {
        /// The socket to create: mode 0600, or 0660 with --allow-uid, in a folder only the signer may write.
        #[arg(long)]
        socket: PathBuf,
        /// The folder of party records (*.json), the signer's alone; ceremony requests go to its ceremonies/.
        #[arg(long)]
        records: PathBuf,
        /// The folder of key files (mode 0700, files 0600).
        #[arg(long)]
        keys: PathBuf,
        /// The principal allowed peers call as; a record's `caller` must name it.
        #[arg(long, default_value = "local")]
        caller: String,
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

async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Serve {
            socket,
            records,
            keys,
            caller,
            allow_uids,
            allow_own_uid,
            ticket_thresholds,
        } => {
            let thresholds = TicketThresholds::parse(&ticket_thresholds)?;
            serve(
                Config {
                    socket,
                    records,
                    keys,
                    caller,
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
