//! End-to-end checks of the binary's startup path, run in child processes.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::indexing_slicing)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, Instant};

fn cloud_agent(args: &[&str]) -> (Output, Duration) {
    run_in(&std::env::temp_dir(), &[], args)
}

/// Run the binary in `dir` with only `vars` in its environment.
fn run_in(dir: &Path, vars: &[(&str, &str)], args: &[&str]) -> (Output, Duration) {
    let started = Instant::now();
    let out = Command::new(env!("CARGO_BIN_EXE_cloud-agent"))
        .args(args)
        .env_clear()
        .envs(vars.iter().copied())
        .current_dir(dir)
        .output()
        .unwrap();
    (out, started.elapsed())
}

fn stderr(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn env_file(name: &str, body: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("cli-startup-{}-{name}.env", std::process::id()));
    std::fs::write(&path, body).unwrap();
    path
}

/// A URL whose port refuses connections.
fn refused_url() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port())
}

/// An error exit that is not a panic (exit 101).
fn assert_clean_failure(out: &Output, needle: &str) {
    let err = stderr(out);
    assert!(!out.status.success(), "{err}");
    assert_ne!(out.status.code(), Some(101), "{err}");
    assert!(!err.contains("panicked"), "{err}");
    assert!(err.contains(needle), "expected {needle:?} in: {err}");
}

/// The value `name=` sets in printed or env-file text.
fn env_line(text: &str, name: &str) -> String {
    let prefix = format!("{name}=");
    text.lines()
        .find_map(|l| l.strip_prefix(prefix.as_str()))
        .unwrap()
        .to_string()
}

/// The length of the public key of a printed keypair, checked against the printed public key.
fn public_key_len(keys: &str) -> usize {
    let sealed =
        agent_logic::config::decode_party_private_key(&env_line(keys, "PARTY_AGENT_PRIVATE_KEY"))
            .unwrap();
    let public = agent_logic::config::derive_party_public_key(&sealed).unwrap();
    assert_eq!(public.to_base58(), env_line(keys, "PARTY_AGENT_PUBLIC_KEY"));
    public.as_bytes().len()
}

#[test]
fn generate_private_key_needs_no_config() {
    let (out, _) = cloud_agent(&["generate-private-key"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("PARTY_AGENT_PRIVATE_KEY="), "{stdout}");
    assert!(stdout.contains("PARTY_AGENT_PUBLIC_KEY="), "{stdout}");
    assert_eq!(public_key_len(&stdout), 32, "Ed25519 by default");

    for (spec, len) in [("ed25519", 32), ("p384", 120)] {
        let (out, _) = cloud_agent(&["generate-private-key", "--key-spec", spec]);
        assert!(out.status.success(), "{}", stderr(&out));
        assert_eq!(
            public_key_len(&String::from_utf8(out.stdout).unwrap()),
            len,
            "{spec}"
        );
    }
}

// RPC_PROOF from the environment or the env file is read before the command runs
#[test]
fn a_mistyped_rpc_proof_stops_the_program() {
    let file = env_file("rpc-proof", "RPC_PROOF=requierd\n");
    let from_file = ["--env-file", file.to_str().unwrap(), "generate-private-key"];
    let dir = std::env::temp_dir();
    let (empty, _) = run_in(&dir, &[("RPC_PROOF", "")], &["generate-private-key"]);
    let (typo, _) = run_in(&dir, &[], &from_file);
    std::fs::write(&file, "RPC_PROOF=required\n").unwrap();
    let (valid, _) = run_in(&dir, &[], &from_file);
    let _ = std::fs::remove_file(&file);
    assert_clean_failure(&empty, "RPC_PROOF is neither");
    assert_clean_failure(&typo, "RPC_PROOF is neither");
    assert!(empty.stdout.is_empty() && typo.stdout.is_empty(), "no key is printed");
    assert!(valid.status.success(), "{}", stderr(&valid));
}

// Non-65 ML-DSA variants are usage errors before any key or env file work;
// ML-DSA-65 itself succeeds for key generation (both ML-DSA-65 and ml-dsa-65).
#[test]
fn an_ml_dsa_key_spec_is_a_usage_error_that_writes_nothing() {
    let dir = scratch_dir("ml-dsa");
    let (ok_out, _) = run_in(
        &dir,
        &[],
        &["generate-private-key", "--key-spec", "ML-DSA-65"],
    );
    assert!(ok_out.status.success(), "{}", stderr(&ok_out));
    let ok_len = public_key_len(&String::from_utf8(ok_out.stdout).unwrap());
    assert_eq!(ok_len, 1974);

    let (out, _) = run_in(
        &dir,
        &[],
        &["generate-private-key", "--key-spec", "ml-dsa-44"],
    );
    assert_eq!(out.status.code(), Some(2), "{}", stderr(&out));
    assert!(out.stdout.is_empty(), "no key is printed");
    assert!(
        stderr(&out).contains("invalid value 'ml-dsa-44'"),
        "{}",
        stderr(&out)
    );
    let onboard = [
        "onboard",
        "--network",
        "devnet",
        "--agent-name",
        "a",
        "--invite-code",
        "i",
        "--key-spec",
        "ml-dsa-44",
    ];
    let (fresh, _) = run_in(&dir, &[], &onboard);
    let created = dir.join(".env").exists();
    std::fs::write(dir.join(".env"), "A=1\n").unwrap();
    let (existing, _) = run_in(&dir, &[], &onboard);
    let kept = std::fs::read_to_string(dir.join(".env")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    for out in [&fresh, &existing] {
        assert_eq!(out.status.code(), Some(2), "{}", stderr(out));
        assert!(
            stderr(out).contains("invalid value 'ml-dsa-44'"),
            "{}",
            stderr(out)
        );
    }
    assert!(!created, "no env file is created");
    assert_eq!(kept, "A=1\n", "the env file is unchanged");
}

#[test]
fn info_party_prints_the_same_public_key_with_and_without_the_private_key() {
    for (spec, hex_len) in [("ed25519", 64), ("p384", 240), ("ml-dsa-65", 3948)] {
        let (keys, _) = cloud_agent(&["generate-private-key", "--key-spec", spec]);
        let keys = String::from_utf8(keys.stdout).unwrap();
        let (private_key, public_key) = (
            env_line(&keys, "PARTY_AGENT_PRIVATE_KEY"),
            env_line(&keys, "PARTY_AGENT_PUBLIC_KEY"),
        );
        let line = |out: Output| -> String {
            assert!(out.status.success(), "{spec}: {}", stderr(&out));
            let stdout = String::from_utf8(out.stdout).unwrap();
            stdout
                .lines()
                .find(|l| l.starts_with("Public key: "))
                .unwrap_or_default()
                .to_string()
        };
        let party = ("PARTY_AGENT", "agent::1220aa");
        let (with_key, _) = run_in(
            &std::env::temp_dir(),
            &[party],
            &["--private-key", &private_key, "info", "party"],
        );
        let (from_env, _) = run_in(
            &std::env::temp_dir(),
            &[party, ("PARTY_AGENT_PUBLIC_KEY", &public_key)],
            &["info", "party"],
        );
        let (with_key, from_env) = (line(with_key), line(from_env));
        assert_eq!(with_key, from_env, "{spec}");
        let hex = with_key.strip_prefix("Public key: ").unwrap();
        assert!(
            hex.len() == hex_len && hex.bytes().all(|b| b.is_ascii_hexdigit()),
            "{spec}: {hex}"
        );
    }
}

#[test]
fn version_needs_no_config_and_writes_nothing() {
    let dir = scratch_dir("version");
    std::fs::write(dir.join(".env"), "LOG_DESTINATION=file\n").unwrap();
    let names = |dir: &Path| -> Vec<String> {
        let mut names: Vec<String> =
            std::fs::read_dir(dir).unwrap().map(|e| e.unwrap().file_name().to_string_lossy().into_owned()).collect();
        names.sort();
        names
    };
    let expected = format!("cloud-agent {}\n", env!("CARGO_PKG_VERSION"));
    let cases: [&[&str]; 3] = [&["--version"], &["-V"], &["--config-dir", "/nonexistent/cli-startup-agent", "-V"]];
    for args in cases {
        let (out, _) = run_in(&dir, &[], args);
        assert!(out.status.success(), "{args:?}: {}", stderr(&out));
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected.as_str(), "{args:?}");
    }
    let after_version = names(&dir);
    let (out, _) = run_in(&dir, &[], &["generate-private-key"]);
    let after_start = names(&dir);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(after_version, [".env"], "--version writes nothing");
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(after_start.iter().any(|n| n == "logs"), "a startup in this folder writes its log: {after_start:?}");
}

#[test]
fn info_network_uses_the_env_file_and_fails_cleanly() {
    let port = {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().port()
    };
    let path = env_file("network", &format!("ORDERBOOK_GRPC_URL=http://127.0.0.1:{port}\n"));
    let (out, took) = cloud_agent(&["--env-file", path.to_str().unwrap(), "info", "network"]);
    let _ = std::fs::remove_file(&path);
    let err = stderr(&out);
    assert!(!out.status.success());
    assert!(err.contains("Error:"), "{err}");
    assert!(!err.contains("ORDERBOOK_GRPC_URL env var is required"), "{err}");
    assert!(!err.contains("panicked"), "{err}");
    assert!(took < Duration::from_secs(30), "{took:?}");
}

// A path under a regular file cannot be a directory, even for root
#[test]
fn a_bad_log_directory_stops_startup() {
    let file = std::env::temp_dir().join(format!("cli-startup-{}-log-file", std::process::id()));
    std::fs::write(&file, b"x").unwrap();
    let log_dir = file.join("logs");
    let vars = [("LOG_DESTINATION", "file"), ("LOG_DIR", log_dir.to_str().unwrap())];
    let (out, _) = run_in(&std::env::temp_dir(), &vars, &["generate-private-key"]);
    let _ = std::fs::remove_file(&file);
    assert_clean_failure(&out, "cannot open log directory");
}

#[test]
fn a_missing_env_file_stops_startup() {
    let (out, _) = cloud_agent(&["--env-file", "/nonexistent/cli-startup.env", "info", "network"]);
    assert!(!out.status.success());
    assert!(stderr(&out).contains("env file not found"), "{}", stderr(&out));
}

#[test]
fn an_invalid_fill_amount_is_a_usage_error() {
    let (out, _) = cloud_agent(&["buy", "--market", "M", "--amount=NaN"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(stderr(&out).contains("must be a finite number above 0"), "{}", stderr(&out));
}

// tokio used to panic while reading a bad TOKIO_WORKER_THREADS itself
#[test]
fn a_bad_worker_thread_count_is_a_startup_error() {
    let body = format!("ORDERBOOK_GRPC_URL={}\nTOKIO_WORKER_THREADS=abc\n", refused_url());
    let path = env_file("workers", &body);
    let (out, _) = cloud_agent(&["--env-file", path.to_str().unwrap(), "info", "network"]);
    let _ = std::fs::remove_file(&path);
    assert_clean_failure(&out, "TOKIO_WORKER_THREADS");
}

// set_var used to panic on a NUL byte from the env file
#[test]
fn a_nul_byte_in_the_env_file_is_a_startup_error() {
    let body = format!("ORDERBOOK_GRPC_URL={}\nFOO=a\0b\n", refused_url());
    let path = env_file("nul", &body);
    let (out, _) = cloud_agent(&["--env-file", path.to_str().unwrap(), "info", "network"]);
    let _ = std::fs::remove_file(&path);
    assert_clean_failure(&out, path.to_str().unwrap());
    assert!(stderr(&out).contains("NUL byte"), "{}", stderr(&out));
}

#[test]
fn the_default_env_file_fills_in_unset_variables_and_is_checked_too() {
    let dir = std::env::temp_dir().join(format!("cli-startup-{}-dotenv", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".env"), "ORDERBOOK_GRPC_URL=http://127.0.0.1:1\n").unwrap();
    let (out, _) = run_in(&dir, &[("ORDERBOOK_GRPC_URL", "http://127.0.0.1:2")], &["info", "network"]);
    let err = stderr(&out);
    assert!(err.contains("127.0.0.1:2") && !err.contains("127.0.0.1:1"), "a set variable wins: {err}");
    let (out, _) = run_in(&dir, &[], &["info", "network"]);
    assert!(stderr(&out).contains("127.0.0.1:1"), "{}", stderr(&out));

    std::fs::write(dir.join(".env"), "ORDERBOOK_GRPC_URL=http://127.0.0.1:1\nFOO=a\0b\n").unwrap();
    let (out, _) = run_in(&dir, &[], &["info", "network"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_clean_failure(&out, ".env");
}

// The startup error used to quote the env file from the bad line to its end, key included
#[test]
fn a_malformed_env_file_does_not_print_its_values() {
    let dir = std::env::temp_dir().join(format!("cli-startup-{}-dotenv-quote", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".env"), "FOO=\"x\nPARTY_AGENT_PRIVATE_KEY=probe-value\n").unwrap();
    let (out, _) = run_in(&dir, &[], &["info", "network"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_clean_failure(&out, ".env");
    assert!(!stderr(&out).contains("probe-value"), "{}", stderr(&out));
}

// A ${VAR} used to take the shell's value, not the one the env file set just before
#[test]
fn an_env_file_expands_its_own_earlier_lines() {
    let path = env_file("subst", "PROBE_PORT=1\nORDERBOOK_GRPC_URL=http://127.0.0.1:${PROBE_PORT}\n");
    let (out, _) = run_in(&std::env::temp_dir(), &[("PROBE_PORT", "2")], &["--env-file", path.to_str().unwrap(), "info", "network"]);
    let _ = std::fs::remove_file(&path);
    let err = stderr(&out);
    assert!(err.contains("127.0.0.1:1") && !err.contains("127.0.0.1:2"), "{err}");
}

// The default .env keeps the first value of a repeated name, and ${VAR} sees that value
#[test]
fn the_default_env_file_expands_the_value_it_kept() {
    let dir = std::env::temp_dir().join(format!("cli-startup-{}-dotenv-repeat", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".env"), "A=1\nA=2\nORDERBOOK_GRPC_URL=http://127.0.0.1:${A}\n").unwrap();
    let (out, _) = run_in(&dir, &[], &["info", "network"]);
    let _ = std::fs::remove_dir_all(&dir);
    let err = stderr(&out);
    assert!(err.contains("127.0.0.1:1") && !err.contains("127.0.0.1:2"), "{err}");
}

/// The `.env` of `dir`: `url` as the rpc, a party, a sample key, and `last` as line 4.
fn server_value_env(dir: &Path, url: &str, last: &str) {
    let body = format!(
        "ORDERBOOK_GRPC_URL={url}\nPARTY_AGENT=probe::1220aa\nPARTY_AGENT_PRIVATE_KEY=probe-private-key-0123456789\n{last}\n"
    );
    std::fs::write(dir.join(".env"), body).unwrap();
}

// An env file line written by a settings template, `NODE_NAME=${PARTY_AGENT_PRIVATE_KEY}`, used to
// send the key to the server in every token
#[test]
fn a_server_value_with_a_dollar_stops_every_command_before_any_connection() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap().to_string();
    let url = format!("http://{addr}");
    let dir = scratch_dir("server-dollar");
    server_value_env(&dir, &url, "NODE_NAME=${PARTY_AGENT_PRIVATE_KEY}");
    let commands: [&[&str]; 5] = [
        &["info", "network"],
        &["agent"],
        &["generate-private-key"],
        &["control", "show", "--offline"],
        &["--config-dir", ".", "info", "network"],
    ];
    for args in commands {
        let (out, took) = run_in(&dir, &[], args);
        assert_clean_failure(&out, "refusing to start: ");
        let err = stderr(&out);
        assert!(err.contains("NODE_NAME on line 4") && err.contains(".env"), "{args:?}: {err}");
        assert!(!err.contains("probe-private-key") && out.stdout.is_empty(), "{args:?}: {err}");
        assert!(took < Duration::from_secs(30), "{args:?}: {took:?}");
    }
    // Nothing reached the rpc
    listener.set_nonblocking(true).unwrap();
    let accepted = listener.accept();
    assert!(matches!(accepted, Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock), "a connection was made: {accepted:?}");
    // Help and the version still print
    let shown: [&[&str]; 3] = [&["--help"], &["--version"], &["agent", "--help"]];
    for args in shown {
        let (out, _) = run_in(&dir, &[], args);
        assert!(out.status.success() && !out.stdout.is_empty(), "{args:?}: {}", stderr(&out));
    }
    // Without the `$` the check passes, and the next error is the rpc's
    drop(listener);
    server_value_env(&dir, &url, "NODE_NAME=probe-node");
    let (out, _) = run_in(&dir, &[], &["info", "network"]);
    let _ = std::fs::remove_dir_all(&dir);
    let err = stderr(&out);
    assert!(!out.status.success() && !err.contains("refusing to start"), "{err}");
    assert!(err.contains(&addr), "{err}");
}

// The same key written out in NODE_NAME, or already expanded, would go out the same way
#[test]
fn a_server_value_holding_a_private_key_stops_startup() {
    let dir = scratch_dir("server-key-copy");
    server_value_env(&dir, &refused_url(), "export NODE_NAME=\"probe-private-key-0123456789\"");
    let (out, _) = run_in(&dir, &[], &["info", "network"]);
    assert_clean_failure(&out, "NODE_NAME holds the value of PARTY_AGENT_PRIVATE_KEY (set by line 4 of ");
    assert!(!stderr(&out).contains("probe-private-key"), "{}", stderr(&out));
    // A copy in the environment the agent started in
    server_value_env(&dir, &refused_url(), "LOG_DESTINATION=console");
    let (out, _) = run_in(&dir, &[("NODE_NAME", "node-probe-private-key-0123456789")], &["info", "network"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_clean_failure(
        &out,
        "NODE_NAME holds the value of PARTY_AGENT_PRIVATE_KEY (set by the environment the agent started in, not ",
    );
    assert!(!stderr(&out).contains("probe-private-key"), "{}", stderr(&out));
}

/// A new empty folder under the temp dir.
fn scratch_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("cli-startup-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn the_config_folder_env_file_overrides_set_variables() {
    let dir = scratch_dir("config-dir-env");
    std::fs::write(dir.join(".env"), "ORDERBOOK_GRPC_URL=http://127.0.0.1:1\n").unwrap();
    let shell = [("ORDERBOOK_GRPC_URL", "http://127.0.0.1:2")];
    let (out, _) = run_in(&std::env::temp_dir(), &shell, &["--config-dir", dir.to_str().unwrap(), "info", "network"]);
    let _ = std::fs::remove_dir_all(&dir);
    let err = stderr(&out);
    assert!(err.contains("127.0.0.1:1") && !err.contains("127.0.0.1:2"), "the folder's .env wins: {err}");
}

#[test]
fn a_config_folder_without_an_env_file_does_not_search_its_parents() {
    let parent = scratch_dir("config-dir-parent");
    std::fs::write(parent.join(".env"), "ORDERBOOK_GRPC_URL=http://127.0.0.1:1\n").unwrap();
    std::fs::create_dir_all(parent.join("agent")).unwrap();
    let (out, _) = run_in(&parent, &[], &["--config-dir", "agent", "info", "network"]);
    let _ = std::fs::remove_dir_all(&parent);
    assert_clean_failure(&out, "env file not found");
    assert!(stderr(&out).contains(".env") && !stderr(&out).contains("127.0.0.1:1"), "{}", stderr(&out));
}

#[test]
fn a_missing_config_folder_stops_startup() {
    let (out, _) = cloud_agent(&["--config-dir", "/nonexistent/cli-startup-agent", "generate-private-key"]);
    assert_clean_failure(&out, "--config-dir /nonexistent/cli-startup-agent: ");
    assert!(out.stdout.is_empty(), "no key is printed");
    let file = env_file("config-dir-file", "");
    let (out, _) = cloud_agent(&["--config-dir", file.to_str().unwrap(), "generate-private-key"]);
    let _ = std::fs::remove_file(&file);
    assert_clean_failure(&out, "not a folder");
}

#[test]
fn relative_paths_resolve_in_the_config_folder() {
    let dir = scratch_dir("config-dir-paths");
    let folder = dir.to_str().unwrap();
    std::fs::write(dir.join(".env"), "LOG_DESTINATION=file\n").unwrap();
    let (out, _) = run_in(&std::env::temp_dir(), &[], &["--config-dir", folder, "generate-private-key"]);
    assert!(out.status.success(), "{}", stderr(&out));
    let logs: Vec<String> = std::fs::read_dir(dir.join("logs"))
        .map(|d| d.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect())
        .unwrap_or_default();
    assert!(logs.iter().any(|n| n.starts_with("cloud-agent.")), "logs go to the folder: {logs:?}");

    // -c is read inside the folder: a malformed file there fails to parse
    std::fs::write(dir.join("custom.toml"), "not toml [\n").unwrap();
    let (out, _) = run_in(&std::env::temp_dir(), &[], &["--config-dir", folder, "-c", "custom.toml", "agent"]);
    assert_clean_failure(&out, "Failed to parse custom.toml");

    // --env-file is read inside the folder and replaces its .env
    std::fs::create_dir_all(dir.join("sub")).unwrap();
    std::fs::write(dir.join("sub").join("agent.env"), "ORDERBOOK_GRPC_URL=http://127.0.0.1:1\n").unwrap();
    let (out, _) = run_in(&std::env::temp_dir(), &[], &["--config-dir", folder, "--env-file", "sub/agent.env", "info", "network"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert!(stderr(&out).contains("127.0.0.1:1"), "{}", stderr(&out));
}

// Console logs share stdout, so the folder notice goes to stderr and the keys can go to a file
#[test]
fn the_config_folder_notice_stays_off_stdout() {
    let dir = scratch_dir("config-dir-stdout");
    std::fs::write(dir.join(".env"), "FOO=bar\n").unwrap();
    let (out, _) = run_in(&std::env::temp_dir(), &[], &["--config-dir", dir.to_str().unwrap(), "generate-private-key"]);
    let _ = std::fs::remove_dir_all(&dir);
    let err = stderr(&out);
    assert!(out.status.success(), "{err}");
    let stdout = String::from_utf8(out.stdout).unwrap();
    let names: Vec<&str> = stdout.lines().map(|l| l.split_once('=').map_or(l, |(name, _)| name)).collect();
    assert_eq!(names, ["PARTY_AGENT_PRIVATE_KEY", "PARTY_AGENT_PUBLIC_KEY"]);
    assert!(err.contains("Config folder: "), "{err}");
}

#[test]
fn onboarding_into_a_config_folder_refuses_testnet_before_writing() {
    let dir = scratch_dir("config-dir-onboard");
    let args = ["--config-dir", dir.to_str().unwrap(), "onboard", "--network", "testnet", "--agent-name", "a", "--invite-code", "i"];
    let (out, _) = run_in(&std::env::temp_dir(), &[], &args);
    let left: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok()).map(|e| e.file_name()).collect();
    let _ = std::fs::remove_dir_all(&dir);
    assert_clean_failure(&out, "testnet has no rpc yet");
    assert!(left.is_empty(), "nothing is written: {left:?}");
}

/// An env file with a full agent identity, plus `extra`.
fn agent_env(name: &str, extra: &str) -> PathBuf {
    let (keys, _) = cloud_agent(&["generate-private-key"]);
    let keys = String::from_utf8(keys.stdout).unwrap();
    let (ledger_keys, _) = cloud_agent(&["generate-private-key", "--key-spec", "ed25519"]);
    let ledger_keys = String::from_utf8(ledger_keys.stdout).unwrap();
    let body = format!(
        "ORDERBOOK_GRPC_URL={}\nDSO=dso::1220aa\nPARTY_SETTLEMENT_OPERATOR=op::1220dd\n\
         PARTY_ORDERBOOK_FEE=fee::1220ee\nPARTY_AGENT=lp::1220bb\nPARTY_AGENT_PRIVATE_KEY={}\n\
         LEDGER_SERVICE_PUBLIC_KEY={}\nSYNCHRONIZER_ID=sync::1220cc\nNODE_NAME=test-node\n{extra}\n",
        refused_url(),
        env_line(&keys, "PARTY_AGENT_PRIVATE_KEY"),
        env_line(&ledger_keys, "PARTY_AGENT_PUBLIC_KEY"),
    );
    env_file(name, &body)
}

// The runtime readers fall back to a default, so only the startup check stops these
#[test]
fn bad_retry_and_timer_settings_stop_the_agent_and_the_fill_loop() {
    let toml = std::env::temp_dir().join(format!("cli-startup-{}-agent.toml", std::process::id()));
    std::fs::write(&toml, "").unwrap();
    let bad = [
        ("MAX_RETRIES", "0"),
        ("FORECAST_POLL_SECS", "0"),
        ("LEDGER_UNHEALTHY_COOLDOWN_SECS", "abc"),
        ("DVP_GC_REFRESH_SECS", "0"),
        ("DVP_GC_MIN_COEFFICIENT", "NaN"),
        ("DVP_GC_DELAY_SECS", "2s"),
    ];
    for (k, v) in bad {
        let path = agent_env(&format!("bad-{k}"), &format!("{k}={v}"));
        let env = path.to_str().unwrap();
        let (fill, fill_took) = cloud_agent(&[
            "--env-file",
            env,
            "buy",
            "--market",
            "CC-USDC",
            "--amount",
            "1",
        ]);
        let (agent, agent_took) = cloud_agent(&[
            "--env-file",
            env,
            "--config",
            toml.to_str().unwrap(),
            "agent",
        ]);
        let _ = std::fs::remove_file(&path);
        assert_clean_failure(&fill, k);
        assert_clean_failure(&agent, k);
        // The checks run before the instrument registry wait, which this rpc would make long
        assert!(fill_took < Duration::from_secs(30), "{k}: {fill_took:?}");
        assert!(agent_took < Duration::from_secs(30), "{k}: {agent_took:?}");
    }
    let _ = std::fs::remove_file(&toml);
}

/// Runs the binary as a supervisor does: descriptor 8 writes to a pipe, 9 reads from one, unless
/// `redirects` changes them. The output's stdout is what came over 8, its stderr all the binary printed.
#[cfg(unix)]
fn supervised(dir: &Path, fds: &str, redirects: &str, args: &[&str]) -> Output {
    use std::process::Stdio;
    Command::new("/bin/sh")
        .args(["-c", &format!("exec \"$0\" \"$@\" 8>&1 9<&0 >&2 </dev/null {redirects}")])
        .arg(env!("CARGO_BIN_EXE_cloud-agent"))
        .args(args)
        .env_clear()
        .env("CLOUD_AGENT_PROMPT_FDS", fds)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap()
        .wait_with_output()
        .unwrap()
}

#[cfg(unix)]
#[test]
fn a_bad_prompt_variable_ends_the_program_before_anything_else() {
    let dir = scratch_dir("prompt-variable");
    let cases = [
        ("", "", "must be Q,A"),
        ("8", "", "must be Q,A"),
        ("8,8", "", "must be Q,A"),
        ("1,9", "", "must be Q,A"),
        ("8,9", "8>&-", "descriptor 8 is not open"),
        ("8,9", "9<&-", "descriptor 9 is not open"),
        ("8,9", "8>regular-file", "descriptor 8 is not a pipe"),
        ("8,9", "9</dev/null", "descriptor 9 is not a pipe"),
        ("9,8", "", "descriptor 9 is the wrong end of its pipe"),
    ];
    // The version needs nothing else, and the missing config folder would be the next error.
    let commands: [&[&str]; 2] = [&["--version"], &["--config-dir", "/nonexistent/cli-startup-agent", "info", "network"]];
    for (fds, redirects, why) in cases {
        for args in commands {
            let out = supervised(&dir, fds, redirects, args);
            assert_clean_failure(&out, why);
            assert_eq!(out.status.code(), Some(1), "{fds:?} {redirects} {args:?}");
            assert!(stderr(&out).starts_with("Error: CLOUD_AGENT_PROMPT_FDS"), "{}", stderr(&out));
            assert!(out.stdout.is_empty(), "nothing is asked");
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

#[cfg(unix)]
#[test]
fn the_prompt_variable_is_gone_before_an_env_file_is_read_and_none_may_set_it() {
    let dir = scratch_dir("prompt-env-file");
    let out = supervised(&dir, "8,9", "", &["--version"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(stderr(&out), format!("cloud-agent {}\n", env!("CARGO_PKG_VERSION")), "the same output as without it");

    std::fs::write(dir.join(".env"), "ORDERBOOK_GRPC_URL=http://127.0.0.1:1/fds-${CLOUD_AGENT_PROMPT_FDS}-end\n").unwrap();
    let out = supervised(&dir, "8,9", "", &["info", "network"]);
    assert_clean_failure(&out, "127.0.0.1:1/fds--end");
    assert!(out.stdout.is_empty(), "nothing is asked");

    std::fs::write(dir.join(".env"), "ORDERBOOK_GRPC_URL=http://127.0.0.1:1\nCLOUD_AGENT_PROMPT_FDS=8,9\n").unwrap();
    let (out, _) = run_in(&dir, &[], &["info", "network"]);
    let _ = std::fs::remove_dir_all(&dir);
    assert_clean_failure(&out, "CLOUD_AGENT_PROMPT_FDS may not be set here");
    assert!(!stderr(&out).contains("127.0.0.1:1"), "it stops before anything connects: {}", stderr(&out));
}

// Exit code 3 comes from the local book here: the rpc is unreachable
#[test]
fn control_execute_exits_3_only_while_a_signed_command_is_open() {
    use agent_logic::control_store::testing::{TestChain, party_for};
    use agent_logic::control_store::{ChainNetwork, CommandAttempt, ControlMarker, ControlStore, chain_network};

    let dir = scratch_dir("control-execute");
    let ChainNetwork::Mapped(network) = chain_network(Some("devnet")) else {
        panic!("control runs on devnet");
    };
    let seed = test_keys::seed32("cli.tests.control_execute.agent");
    let party = party_for(seed, "agent-1").unwrap();
    let signed = "019abc00-0000-7000-8000-000000000001";
    let unsigned = "019abc00-0000-7000-8000-000000000002";
    let now = i64::try_from(std::time::UNIX_EPOCH.elapsed().unwrap().as_secs()).unwrap();
    let store = ControlStore::open(&dir, network, &party);
    let head = tokio::runtime::Runtime::new().unwrap().block_on(async {
        let lock = store.lock().await.unwrap();
        let chain = TestChain::build(seed, &party, network, 1).unwrap();
        let head = store.append(&lock, &chain.entries, &[]).unwrap();
        for id in [signed, unsigned] {
            let attempt = CommandAttempt {
                canton_command_id: format!("ctl-{id}"),
                ledger_offset: 1,
                started_at: now,
                signing: false,
                usage: Vec::new(),
                verdict: None,
                swap: None,
            };
            store
                .update_commands(&lock, now, |book| {
                    book.receive(id, b"a command", now + 600, now)?;
                    book.begin(id, attempt, now)?;
                    if id == signed { book.mark_signing(id, Vec::new(), now) } else { Ok(()) }
                })
                .unwrap();
        }
        head
    });
    let key = |bytes: &[u8]| bs58::encode(bytes).into_string();
    let ledger = test_keys::ed25519::signing_key("cli.tests.control_execute.ledger").verifying_key();
    let body = format!(
        "ORDERBOOK_GRPC_URL={}\nCANTON_CHAIN=devnet\nDSO=dso::1220aa\nPARTY_SETTLEMENT_OPERATOR=op::1220dd\n\
         PARTY_ORDERBOOK_FEE=fee::1220ee\nPARTY_AGENT={party}\nPARTY_AGENT_PRIVATE_KEY={}\n\
         LEDGER_SERVICE_PUBLIC_KEY={}\nSYNCHRONIZER_ID=sync::1220cc\nNODE_NAME=test-node\nAGENT_CONTROL_HEAD={}\n",
        refused_url(),
        key(&seed),
        key(ledger.as_bytes()),
        ControlMarker { network, head },
    );
    let mut ahead = ControlMarker { network, head };
    ahead.head.seq += 1;
    let ahead = ahead.to_string();
    std::fs::write(dir.join(".env"), body).unwrap();
    let book = std::fs::read(store.dir().join("commands.json")).unwrap();
    // The marker in the environment stops the start: the local log lacks the entry it names.
    let starts: &[(&str, &str)] = &[];
    let stops: &[(&str, &str)] = &[("AGENT_CONTROL_HEAD", &ahead)];
    let cases = [
        (signed, starts, 3, "is or may be signed, and its outcome is not known yet"),
        (unsigned, starts, 1, "the rpc is unreachable"),
        ("019abc00-0000-7000-8000-000000000003", starts, 1, "the rpc is unreachable"),
        (signed, stops, 3, "its outcome is not known yet: refusing to start"),
        (unsigned, stops, 1, "refusing to start"),
    ];
    for (id, vars, exit, text) in cases {
        let code = format!("CMD-{id}");
        let (out, _) = run_in(&dir, vars, &["control", "execute", "--code", &code]);
        assert_eq!(out.status.code(), Some(exit), "{id}: {}", stderr(&out));
        assert_clean_failure(&out, text);
        assert_eq!(stderr(&out).contains("signed"), exit == 3, "{id}: {}", stderr(&out));
    }
    let after = std::fs::read(store.dir().join("commands.json")).unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert!(book == after, "the book is as it was");
}
