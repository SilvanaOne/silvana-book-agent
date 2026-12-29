//! `tx-replay [--format auto|agent|ledger-service|fixture|e2e] [--network mainnet|devnet|testnet|local]
//! [--json FILE] [--summary FILE] <files or dirs>...`
//!
//! Replays every record of the files named, and of the `.jsonl` and `.json` files under the
//! directories named (`tx_replay::input` has the formats), through the agent's verifier:
//!
//! - `--format`: read every record as this format; by default each record's fields decide;
//! - `--network`: the network of every record; by default a ledger-service record's label, or
//!   the network whose synchronizer the record names (DevNet, or LocalNet for e2e records,
//!   when it is neither MainNet's nor TestNet's);
//! - `--json FILE`: one JSON line per record to `FILE` (`-`: standard output);
//! - `--summary FILE`: the markdown table per operation type to `FILE` (`-`: standard output);
//!   by default to standard output, or to standard error when the JSON lines go there.
//!
//! Exit status: 0 when every input was read, whatever the records hold (bad records included);
//! 2 on a usage error, an input or output that cannot be used, or no record at all.

use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::PathBuf;
use std::process::ExitCode;

use anyhow::{Context as _, Result};
use tx_replay::Network;
use tx_replay::input::{Entry, Format, FormatChoice};
use tx_replay::replay::{Settings, bad_line, replay};
use tx_replay::report::Summary;

const USAGE: &str = "usage: tx-replay [--format auto|agent|ledger-service|fixture|e2e] \
[--network mainnet|devnet|testnet|local] [--json FILE] [--summary FILE] <files or dirs>...";

/// The command line.
#[derive(Debug, Default, PartialEq)]
struct Args {
    format: FormatChoice,
    network: Option<Network>,
    json: Option<String>,
    summary: Option<String>,
    paths: Vec<PathBuf>,
}

#[derive(Debug, PartialEq)]
enum ArgsError {
    Help,
    Usage(String),
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Args, ArgsError> {
    let usage = |why: String| ArgsError::Usage(why);
    let mut out = Args::default();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        let (flag, inline) = match arg.split_once('=') {
            Some((flag, value)) if flag.starts_with("--") => {
                (flag.to_string(), Some(value.to_string()))
            }
            _ => (arg.clone(), None),
        };
        let mut value = |name: &str| {
            inline
                .clone()
                .or_else(|| args.next())
                .ok_or_else(|| usage(format!("{name} needs a value")))
        };
        match flag.as_str() {
            "--format" => {
                let name = value("--format")?;
                out.format = match name.as_str() {
                    "auto" => FormatChoice::Auto,
                    other => FormatChoice::Only(
                        Format::from_name(other)
                            .ok_or_else(|| usage(format!("unknown format {other:?}")))?,
                    ),
                };
            }
            "--network" => {
                let name = value("--network")?;
                out.network = Some(
                    Network::from_name(&name)
                        .ok_or_else(|| usage(format!("unknown network {name:?}")))?,
                );
            }
            "--json" => out.json = Some(value("--json")?),
            "--summary" => out.summary = Some(value("--summary")?),
            "-h" | "--help" => return Err(ArgsError::Help),
            "--" => out.paths.extend(args.by_ref().map(PathBuf::from)),
            option if option.starts_with('-') && option != "-" => {
                return Err(usage(format!("unknown option {option}")));
            }
            _ => out.paths.push(PathBuf::from(arg)),
        }
    }
    if out.paths.is_empty() {
        return Err(usage("no files or directories given".to_string()));
    }
    Ok(out)
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned())) {
        Ok(args) => args,
        Err(ArgsError::Help) => {
            println!("{USAGE}");
            return ExitCode::SUCCESS;
        }
        Err(ArgsError::Usage(why)) => {
            eprintln!("tx-replay: {why}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("tx-replay: {e:#}");
            ExitCode::from(2)
        }
    }
}

fn run(args: &Args) -> Result<ExitCode> {
    let mut json: Option<Box<dyn Write>> = match args.json.as_deref() {
        None => None,
        Some("-") => Some(Box::new(BufWriter::new(std::io::stdout()))),
        Some(path) => Some(Box::new(BufWriter::new(
            File::create(path).with_context(|| format!("cannot create {path}"))?,
        ))),
    };
    let settings = Settings {
        network: args.network,
    };
    let mut summary = Summary::default();
    let mut write_error = None;
    let walked = tx_replay::input::visit(&args.paths, args.format, |entry| {
        let text = match entry {
            Entry::Record(record) => {
                let line = replay(&record, &settings);
                summary.add(&line, record.at);
                serde_json::to_string(&line).unwrap_or_else(|e| {
                    serde_json::json!({ "source": line.source, "error": e.to_string() }).to_string()
                })
            }
            Entry::Bad(bad) => {
                let text = bad_line(&bad).to_string();
                summary.add_bad(bad);
                text
            }
        };
        if let Some(out) = json.as_mut()
            && write_error.is_none()
            && let Err(e) = writeln!(out, "{text}")
        {
            write_error = Some(e);
        }
    })
    .context("cannot read the input")?;
    if let Some(e) = write_error {
        return Err(e).context("cannot write the JSON lines");
    }
    if let Some(out) = json.as_mut() {
        out.flush().context("cannot write the JSON lines")?;
    }
    summary.files = walked.files;
    summary.skipped = walked.skipped;
    let text = summary.markdown();
    match args.summary.as_deref() {
        Some("-") => print!("{text}"),
        Some(path) => {
            std::fs::write(path, &text).with_context(|| format!("cannot write {path}"))?
        }
        None if args.json.as_deref() == Some("-") => eprint!("{text}"),
        None => print!("{text}"),
    }
    if summary.records() == 0 && summary.bad.is_empty() {
        eprintln!("tx-replay: no records");
        return Ok(ExitCode::from(2));
    }
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(line: &str) -> Result<Args, ArgsError> {
        parse_args(line.split_whitespace().map(str::to_string))
    }

    #[test]
    fn the_command_line_is_read() {
        let a = args("--format e2e --network=mainnet --json out.jsonl --summary - a b/").unwrap();
        assert_eq!(a.format, FormatChoice::Only(Format::E2e));
        assert_eq!(a.network, Some(Network::Mainnet));
        assert_eq!(
            (a.json.as_deref(), a.summary.as_deref()),
            (Some("out.jsonl"), Some("-"))
        );
        assert_eq!(a.paths, [PathBuf::from("a"), PathBuf::from("b/")]);
        assert_eq!(args("--format=auto x").unwrap().format, FormatChoice::Auto);
        assert_eq!(args("-- --json").unwrap().paths, [PathBuf::from("--json")]);
    }

    #[test]
    fn a_bad_command_line_is_refused() {
        assert_eq!(args("--help"), Err(ArgsError::Help));
        for line in [
            "",
            "--format x a",
            "--network moon a",
            "--json",
            "--frobnicate a",
            "--format ledger a",
        ] {
            assert!(matches!(args(line), Err(ArgsError::Usage(_))), "{line:?}");
        }
    }
}
