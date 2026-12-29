//! `hash-oracle replay <dir-or-file>`: hashes captured prepared transactions with the
//! agent's hasher and with canton-ledger's, compares both with the hash the server
//! returned, and prints the results per operation kind (see `hash_oracle::replay` for the
//! record format). Records are named by file and line only.
//!
//! Exit status: 0 when every line is a record and the two hashers agree on every record
//! (whether or not they match the server); 1 when they disagree on one, or a line is not a
//! record; 2 when the input cannot be read.

use std::path::Path;
use std::process::ExitCode;

const USAGE: &str = "usage: hash-oracle replay <folder of .jsonl files | .jsonl file>";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args_os().skip(1).map(|a| a.to_string_lossy().into_owned()).collect();
    let [command, path] = args.as_slice() else {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    };
    if command != "replay" {
        eprintln!("{USAGE}");
        return ExitCode::from(2);
    }
    let records = match hash_oracle::replay::read(Path::new(path)) {
        Ok(records) => records,
        Err(e) => {
            eprintln!("hash-oracle: cannot read {path}: {e}");
            return ExitCode::from(2);
        }
    };
    if records.is_empty() {
        eprintln!("hash-oracle: no records in {path}");
        return ExitCode::from(2);
    }
    let report = hash_oracle::replay::replay(records);
    print!("{report}");
    if report.clean() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(1)
    }
}
