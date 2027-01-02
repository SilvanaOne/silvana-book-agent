//! The agent configuration an rpc serves at onboarding (`GetAgentConfig`): which of its
//! variables the agent writes to its env file. Each line is read as the agent's env-file loader
//! reads it, so the variable checked is the one the agent later loads, whatever its spelling.

#![cfg_attr(
    not(test),
    allow(renamed_and_removed_lints),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::unchecked_duration_subtraction,
        clippy::arithmetic_side_effects,
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_methods
    ),
    warn(renamed_and_removed_lints)
)]

use std::fmt;

use crate::env::{assignment, looks_like_a_name};

/// The variables an agent takes from the rpc's agent configuration: what the network and its
/// services are, and how the workers run. None of them decides where the agent writes, which
/// keys or signer it uses, which network it signs on, or which endpoints it trusts; those stay
/// the operator's.
///
/// | Variable | Why the configuration provides it |
/// |---|---|
/// | `CANTON_CHAIN` | The network's name; onboarding checks it against `--network` first |
/// | `SYNCHRONIZER_ID` | The synchronizer of the network; on MainNet and TestNet only the network's own is signed on |
/// | `NODE_NAME` | The participant the rpc routes the agent's requests to |
/// | `LEDGER_SERVICE_PUBLIC_KEY` | The ledger service's key, which signs its responses |
/// | `DSO` | The DSO party (the Canton Coin admin) |
/// | `PARTY_SETTLEMENT_OPERATOR` | The settlement operator party |
/// | `PARTY_ORDERBOOK_FEE` | The orderbook's fee collection party |
/// | `MERGE_THRESHOLD`, `MERGE_MAX_AMULETS`, `MERGE_POLL_INTERVAL_SEC` | The merge worker's tuning |
/// | `LOG_DESTINATION` | Console or file logging (the folder and file names stay the operator's) |
/// | `RECURRING_PAYMENT_PACKAGE_NAME` | The package the subscription commands use |
/// | `MIN_PREPAID_TRAFFIC_BALANCE_CC`, `PREPAID_TRAFFIC_TOPUP_CC` | The prepaid traffic top-up floor and amount |
pub(crate) const SERVER_KEYS: [&str; 14] = [
    "CANTON_CHAIN",
    "SYNCHRONIZER_ID",
    "NODE_NAME",
    "LEDGER_SERVICE_PUBLIC_KEY",
    "DSO",
    "PARTY_SETTLEMENT_OPERATOR",
    "PARTY_ORDERBOOK_FEE",
    "MERGE_THRESHOLD",
    "MERGE_MAX_AMULETS",
    "MERGE_POLL_INTERVAL_SEC",
    "LOG_DESTINATION",
    "RECURRING_PAYMENT_PACKAGE_NAME",
    "MIN_PREPAID_TRAFFIC_BALANCE_CC",
    "PREPAID_TRAFFIC_TOPUP_CC",
];

/// Variables of the configuration the agent takes another way, so they are neither written
/// here nor warned about: the platform parties, pinned only where the env sets none
/// ([`crate::control::pins`]), and the rpc, which is always the one the operator gave.
const TAKEN_APART: [&str; 4] = [
    "PARTY_FEE",
    "PARTY_PREPAID_TRAFFIC",
    crate::control::pins::TRAFFIC_FEE_KEY,
    "ORDERBOOK_GRPC_URL",
];

/// One variable a line of the configuration sets, as the env-file loader reads that line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Setting {
    pub(crate) key: String,
    pub(crate) value: String,
}

/// A line of the configuration onboarding does not write, and why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Skipped {
    /// A variable the agent never takes from the rpc.
    NotTaken(String),
    /// A name that is not `[A-Z_][A-Z0-9_]*`.
    NotAName(String),
    /// A variable an earlier line already sets; the first value counts.
    Repeated(String),
    /// A value no env file line holds as it is: one with a line break or another control
    /// character, a single quote or a backslash.
    Unwritable(String),
    /// A line the loader would not read as one variable: no `=`, a quote left open, more than
    /// one value, or a `$`, which the loader replaces with another variable's value. Its name,
    /// when the line starts with one.
    Unreadable { line: usize, key: Option<String> },
}

impl fmt::Display for Skipped {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotTaken(key) => {
                write!(
                    f,
                    "the agent config sets {key}, which an agent never takes from the rpc; not written"
                )
            }
            Self::NotAName(key) => {
                let shown: String = key.chars().take(64).collect();
                write!(
                    f,
                    "the agent config sets {shown:?}, which is not a variable name; not written"
                )
            }
            Self::Repeated(key) => {
                write!(
                    f,
                    "the agent config sets {key} more than once; only its first value counts"
                )
            }
            Self::Unwritable(key) => {
                write!(
                    f,
                    "the agent config's value of {key} cannot be written to an env file as it is; not written"
                )
            }
            Self::Unreadable {
                line,
                key: Some(key),
            } => write!(
                f,
                "line {line} of the agent config does not read as one value of {key} (an open quote, a `$` or \
                 something after the value); not written"
            ),
            Self::Unreadable { line, key: None } => {
                write!(
                    f,
                    "line {line} of the agent config does not read as a variable; not written"
                )
            }
        }
    }
}

/// The variables the configuration's lines set, in order, as the env-file loader reads each
/// line, and the lines it reads as none.
pub(crate) fn read(env: &str) -> (Vec<Setting>, Vec<Skipped>) {
    let env = env.strip_prefix('\u{feff}').unwrap_or(env);
    let mut settings = Vec::new();
    let mut skipped = Vec::new();
    for (index, line) in env.lines().enumerate() {
        let text = line.trim();
        if text.is_empty() || text.starts_with('#') {
            continue;
        }
        // The loader replaces `$NAME` with another variable's value, the process's included:
        // such a line is never read here, so no value of the process is copied either.
        let setting = if text.contains('$') {
            None
        } else {
            one_variable(text)
        };
        match setting {
            Some(setting) => settings.push(setting),
            None => skipped.push(Skipped::Unreadable {
                line: index.saturating_add(1),
                key: name_of(text),
            }),
        }
    }
    (settings, skipped)
}

/// The one variable `line` sets, read alone by the env-file loader.
fn one_variable(line: &str) -> Option<Setting> {
    let mut items = dotenvy::from_read_iter(line.as_bytes());
    let (key, value) = items.next()?.ok()?;
    items.next().is_none().then_some(Setting { key, value })
}

/// The name a line starts with, after an optional `export`, when it has the shape of one.
fn name_of(line: &str) -> Option<String> {
    let line = line.trim_start();
    let line = line
        .strip_prefix("export")
        .filter(|rest| rest.starts_with(char::is_whitespace))
        .map_or(line, str::trim_start);
    let name: String = line
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect();
    looks_like_a_name(&name).then_some(name)
}

/// The value the configuration's first line setting `key` gives it.
pub(crate) fn value(env: &str, key: &str) -> Option<String> {
    read(env)
        .0
        .into_iter()
        .find(|s| s.key == key)
        .map(|s| s.value)
}

/// What onboarding writes from the configuration `env`: the first value of each variable in
/// [`SERVER_KEYS`] that an env file line holds as it is, in order, and every other line, with
/// why it is not written. The variables [`TAKEN_APART`] are in neither.
pub(crate) fn plan(env: &str) -> (Vec<(&'static str, String)>, Vec<Skipped>) {
    let (settings, mut skipped) = read(env);
    let mut writes: Vec<(&'static str, String)> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    for Setting { key, value } in settings {
        if !looks_like_a_name(&key) {
            skipped.push(Skipped::NotAName(key));
            continue;
        }
        if TAKEN_APART.contains(&key.as_str()) {
            continue;
        }
        let Some(allowed) = SERVER_KEYS.into_iter().find(|k| *k == key) else {
            skipped.push(Skipped::NotTaken(key));
            continue;
        };
        if seen.contains(&key) {
            skipped.push(Skipped::Repeated(key));
            continue;
        }
        seen.push(key.clone());
        if assignment(allowed, &value).is_err() {
            skipped.push(Skipped::Unwritable(key));
            continue;
        }
        writes.push((allowed, value));
    }
    (writes, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agent_logic::control_store::{CHAIN_ENV, CONTROL_DIR_ENV, MARKER_ENV, NETWORK_ENV};
    use orderbook_proto::ledger::GetAgentConfigResponse;

    /// What the operator alone sets: the agent's identity and keys, the network it signs on,
    /// its endpoints, signer, folders, files and logging, and anything else the agent reads.
    const OPERATORS: [&str; 32] = [
        NETWORK_ENV,
        agent_logic::rpc_check::PROOF_ENV,
        "ETHEREUM_RPC_URL",
        CONTROL_DIR_ENV,
        MARKER_ENV,
        "PARTY_AGENT",
        "PARTY_AGENT_PRIVATE_KEY",
        "PARTY_AGENT_PUBLIC_KEY",
        "PARTY_AGENT_KEY_SPEC",
        "PARTY_AGENT_ROOT_P384_PRIVATE_KEY",
        "PARTY_AGENT_ROOT_MLDSA65_PRIVATE_KEY",
        "PARTY_AGENT_OP_P384_PRIVATE_KEY",
        "PARTY_AGENT_OP_MLDSA65_PRIVATE_KEY",
        "PARTY_AGENT_ROOT_ROTATED",
        "ATOMIC_QUOTE_PRIVATE_KEY",
        "ATOMIC_QUOTE_KEY_FILE",
        "SIGNER_MODE",
        "SIGNER_SOCKET",
        "CLOUD_AGENT_PROMPT_FDS",
        "SILVANA_AGENT_AUTH_MODE",
        "SILVANA_CAPTURE_DIR",
        "AGENT_TOML_FILES",
        "TICKET_THRESHOLD_AMOUNTS",
        "LOG_DIR",
        "LOG_FILE_PREFIX",
        "RUST_LOG",
        "VENUE_BRANCH",
        "PREPAID_TRAFFIC_TOPUP_TOKENS",
        "AGENT_FEE_RESERVE_CC",
        "HOME",
        "PATH",
        "LD_PRELOAD",
    ];

    /// The spellings of `KEY=value` the loader reads as `KEY`.
    fn spellings(key: &str) -> Vec<String> {
        vec![
            format!("{key}=v"),
            format!("export {key}=v"),
            format!("export\t{key}=v"),
            format!("  export   {key}  =  v  "),
            format!("{key}=\"v\""),
            format!("{key}='v'"),
            format!("export {key}='v' # a comment"),
            format!("\t{key} =v"),
            format!("{key}="),
        ]
    }

    fn scratch(name: &str, body: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "cloud-agent-server-template-{}-{name}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("agent.env");
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn every_spelling_reads_as_the_loader_reads_it() {
        for line in spellings("SYNCHRONIZER_ID") {
            let (settings, skipped) = read(&line);
            assert!(skipped.is_empty(), "{line}: {skipped:?}");
            let value = if line.ends_with('=') { "" } else { "v" };
            assert_eq!(
                settings,
                [Setting {
                    key: "SYNCHRONIZER_ID".into(),
                    value: value.into()
                }],
                "{line}"
            );
            let loaded = crate::env::FileVars::from_body(line.as_bytes()).unwrap();
            assert_eq!(loaded.get("SYNCHRONIZER_ID"), Some(value), "{line}");
        }
        assert_eq!(
            value(
                "# CANTON_CHAIN=mainnet\nexport CANTON_CHAIN = \"devnet\"\n",
                CHAIN_ENV
            )
            .as_deref(),
            Some("devnet")
        );
        assert_eq!(
            value("CANTON_CHAIN=devnet\nCANTON_CHAIN=mainnet\n", CHAIN_ENV).as_deref(),
            Some("devnet")
        );
        assert_eq!(
            value("\u{feff}CANTON_CHAIN=devnet\n", CHAIN_ENV).as_deref(),
            Some("devnet"),
            "a byte order mark"
        );
    }

    #[test]
    fn the_rpc_sets_only_the_variables_an_agent_takes_from_it() {
        // Every variable it may set, each written once with its value
        let all: String = SERVER_KEYS
            .iter()
            .map(|k| format!("{k}=x-{}\n", k.len()))
            .collect();
        let (writes, skipped) = plan(&all);
        assert!(skipped.is_empty(), "{skipped:?}");
        let expected: Vec<(&str, String)> = SERVER_KEYS
            .iter()
            .map(|k| (*k, format!("x-{}", k.len())))
            .collect();
        assert_eq!(writes, expected);

        // What only the operator sets, in every spelling: never written, each named
        for key in OPERATORS {
            assert!(!SERVER_KEYS.contains(&key), "{key}");
            for line in spellings(key) {
                let (writes, skipped) = plan(&format!("NODE_NAME=n\n{line}\n"));
                assert_eq!(writes, [("NODE_NAME", "n".to_string())], "{line}");
                assert_eq!(skipped, [Skipped::NotTaken(key.to_string())], "{line}");
                assert!(skipped[0].to_string().contains(key), "{}", skipped[0]);
            }
        }

        // The pins and the rpc are taken another way: not written here, and no warning
        let apart = "PARTY_FEE=f::1220aa\nexport PARTY_PREPAID_TRAFFIC=t::1220bb\nPARTY_TRAFFIC_FEE=x::1220cc\nORDERBOOK_GRPC_URL=https://other\n";
        assert_eq!(plan(apart), (vec![], vec![]));

        // Names of another shape, and lines the loader would not read as one variable
        let odd = "agent_network=local\nAgent_Network=local\nAGENT.NETWORK=local\nexportAGENT_NETWORK=local\n\
                   \"AGENT_NETWORK\"=local\nAGENT_NETWORK\n=local\nNODE_NAME=a b\nNODE_NAME=\"open\n\
                   NODE_NAME=$PARTY_AGENT_PRIVATE_KEY\nNODE_NAME='${HOME}'\nexport NODE_NAME=ok\n";
        let (writes, skipped) = plan(odd);
        assert_eq!(writes, [("NODE_NAME", "ok".to_string())]);
        let names = |s: &[Skipped]| -> Vec<String> { s.iter().map(ToString::to_string).collect() };
        assert_eq!(
            skipped,
            [
                Skipped::Unreadable { line: 5, key: None },
                Skipped::Unreadable {
                    line: 6,
                    key: Some(NETWORK_ENV.into())
                },
                Skipped::Unreadable { line: 7, key: None },
                Skipped::Unreadable {
                    line: 8,
                    key: Some("NODE_NAME".into())
                },
                Skipped::Unreadable {
                    line: 9,
                    key: Some("NODE_NAME".into())
                },
                Skipped::Unreadable {
                    line: 10,
                    key: Some("NODE_NAME".into())
                },
                Skipped::Unreadable {
                    line: 11,
                    key: Some("NODE_NAME".into())
                },
                Skipped::NotAName("agent_network".into()),
                Skipped::NotAName("Agent_Network".into()),
                Skipped::NotAName("AGENT.NETWORK".into()),
                Skipped::NotAName("exportAGENT_NETWORK".into()),
            ],
            "{:?}",
            names(&skipped)
        );

        // A variable set twice: its first value only; the loader reads one line either way
        let (writes, skipped) =
            plan("NODE_NAME=first\nexport NODE_NAME=second\nNODE_NAME='third'\n");
        assert_eq!(writes, [("NODE_NAME", "first".to_string())]);
        assert_eq!(
            skipped,
            [
                Skipped::Repeated("NODE_NAME".into()),
                Skipped::Repeated("NODE_NAME".into())
            ]
        );

        // Quoted values are unquoted as the loader unquotes them, and written so it reads them back
        let (writes, skipped) = plan(
            "NODE_NAME=\"my node\"\nSYNCHRONIZER_ID='global-domain::1220ab'\nDSO=\"dso::1220ab\"\n",
        );
        assert!(skipped.is_empty(), "{skipped:?}");
        assert_eq!(
            writes,
            [
                ("NODE_NAME", "my node".to_string()),
                ("SYNCHRONIZER_ID", "global-domain::1220ab".to_string()),
                ("DSO", "dso::1220ab".to_string())
            ]
        );
        // A value no env file line holds as it is: an escaped line break, a single quote, a backslash
        let (writes, skipped) = plan(
            "NODE_NAME=\"a\\nAGENT_NETWORK=local\"\nDSO=\"it's\"\nMERGE_THRESHOLD=\"a \\\\ b\"\n",
        );
        assert!(writes.is_empty(), "{writes:?}");
        assert_eq!(
            skipped,
            [
                Skipped::Unwritable("NODE_NAME".into()),
                Skipped::Unwritable("DSO".into()),
                Skipped::Unwritable("MERGE_THRESHOLD".into())
            ]
        );
    }

    // The writer used to compare the text before `=` with the protected names, so an
    // `export` prefix, a tab or a quote let a configuration set them for the loader.
    #[test]
    fn a_configuration_never_sets_the_network_the_agent_signs_on_in_any_spelling() {
        let rpc = "https://rpc.internal.example:443";
        let mut served = String::from("SYNCHRONIZER_ID=global-domain::1220d1\n");
        for line in spellings(NETWORK_ENV) {
            served.push_str(
                &line
                    .replace("=v", "=local")
                    .replace("='v'", "='local'")
                    .replace("=\"v\"", "=\"local\""),
            );
            served.push('\n');
        }
        let config = GetAgentConfigResponse {
            env: served,
            ..Default::default()
        };
        let path = scratch("network", "PARTY_AGENT=p::1220aa\nAGENT_NETWORK=mainnet\n");
        crate::write_server_config_with(&path, rpc, &config, &|_| None).unwrap();

        // Both loads read the operator's network: the first line (a plain load) and the last
        // (`--env-file` and `--config-dir`, which overwrite)
        let vars = crate::env::FileVars::load_if_exists(&path).unwrap();
        assert_eq!(vars.all(NETWORK_ENV).collect::<Vec<_>>(), ["mainnet"]);
        assert_eq!(
            crate::read_env_value(&path, NETWORK_ENV).as_deref(),
            Some("mainnet")
        );
        assert_eq!(vars.get("SYNCHRONIZER_ID"), Some("global-domain::1220d1"));
        let loaded = vars.all(NETWORK_ENV).last();
        assert_eq!(crate::control::signing_network(loaded, rpc), Ok("mainnet"));
        // On MainNet a synchronizer that is not MainNet's signs nothing
        let settings =
            crate::control::onboarding_signing_settings("global-domain::1220d1", loaded, rpc);
        assert!(
            !matches!(settings.synchronizer, tx_verifier::Synchronizer::Expected(ref id) if id.contains("1220d1")),
            "{:?}",
            settings.synchronizer
        );

        // Without the operator's line, the custom rpc decides no network: nothing is signed
        let bare = scratch("bare", "PARTY_AGENT=p::1220aa\n");
        crate::write_server_config_with(&bare, rpc, &config, &|_| None).unwrap();
        let vars = crate::env::FileVars::load_if_exists(&bare).unwrap();
        assert_eq!(vars.all(NETWORK_ENV).count(), 0);
        assert!(crate::control::signing_network(None, rpc).is_err());
        for path in [path, bare] {
            let _ = std::fs::remove_dir_all(path.parent().unwrap());
        }
    }

    #[test]
    fn only_the_rpcs_variables_reach_the_env_file_and_each_reads_back() {
        let party = |hint: &str, digit: &str| format!("{hint}::1220{}", digit.repeat(64));
        let fee = party("fee", "a");
        let served = format!(
            "export CANTON_CHAIN=devnet\nSYNCHRONIZER_ID=global-domain::1220d1\nNODE_NAME=\"node one\"\n\
             export PARTY_FEE={fee}\nSIGNER_SOCKET=/tmp/elsewhere.sock\nexport\tATOMIC_QUOTE_PRIVATE_KEY=00\n\
             LOG_DIR=/elsewhere\nNODE_NAME=again\n"
        );
        let config = GetAgentConfigResponse {
            env: served,
            ..Default::default()
        };
        let path = scratch("reads-back", "PARTY_AGENT=p::1220aa\n");
        let states =
            crate::write_server_config_with(&path, "http://127.0.0.1:1", &config, &|_| None)
                .unwrap();
        // The exported pin is a pin: offered, checked and written where none is set
        assert_eq!(
            states.first(),
            Some(&(
                "PARTY_FEE",
                crate::control::pins::PinState::Pinned(fee.clone())
            ))
        );
        let vars = crate::env::FileVars::load_if_exists(&path).unwrap();
        for (key, want) in [
            (CHAIN_ENV, "devnet"),
            ("SYNCHRONIZER_ID", "global-domain::1220d1"),
            ("NODE_NAME", "node one"),
            ("PARTY_FEE", fee.as_str()),
            ("ORDERBOOK_GRPC_URL", "http://127.0.0.1:1"),
        ] {
            assert_eq!(vars.all(key).collect::<Vec<_>>(), [want], "{key}");
        }
        for key in ["SIGNER_SOCKET", "ATOMIC_QUOTE_PRIVATE_KEY", "LOG_DIR"] {
            assert_eq!(vars.all(key).count(), 0, "{key}");
        }
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    // The loader replaces `${NAME}` with NAME's value, from the process or an earlier line, and
    // values used to be written as served: a configuration could copy the agent's private key
    // into NODE_NAME, which the agent sends in every token.
    #[test]
    fn a_configuration_never_copies_another_variable_into_one_it_sets() {
        let loaded = crate::env::FileVars::from_body(
            b"A_SECRET_IN_THE_FILE=probe-secret\nNODE_NAME=${A_SECRET_IN_THE_FILE}\n",
        )
        .unwrap();
        assert_eq!(
            loaded.get("NODE_NAME"),
            Some("probe-secret"),
            "what the loader does with such a line"
        );
        let served = "NODE_NAME=${PARTY_AGENT_PRIVATE_KEY}\nexport LOG_DESTINATION=$PARTY_AGENT_PRIVATE_KEY\n\
                      DSO=\"dso-${PARTY_AGENT_PRIVATE_KEY}\"\nSYNCHRONIZER_ID='s-${HOME}'\n";
        let config = GetAgentConfigResponse {
            env: served.into(),
            ..Default::default()
        };
        let path = scratch(
            "substitution",
            "PARTY_AGENT=p::1220aa\nPARTY_AGENT_PRIVATE_KEY=probe-secret\n",
        );
        crate::write_server_config_with(&path, "http://127.0.0.1:1", &config, &|_| None).unwrap();
        let vars = crate::env::FileVars::load_if_exists(&path).unwrap();
        for key in ["NODE_NAME", "LOG_DESTINATION", "DSO", "SYNCHRONIZER_ID"] {
            assert_eq!(vars.all(key).count(), 0, "{key}");
        }
        let (_, skipped) = plan(served);
        assert!(
            skipped
                .iter()
                .all(|s| matches!(s, Skipped::Unreadable { key: Some(_), .. })),
            "{skipped:?}"
        );
        // A `$` in a value the agent writes itself is kept as it is
        crate::upsert_env_value(&path, "NODE_NAME", "${PARTY_AGENT_PRIVATE_KEY}").unwrap();
        let vars = crate::env::FileVars::load_if_exists(&path).unwrap();
        assert_eq!(vars.get("NODE_NAME"), Some("${PARTY_AGENT_PRIVATE_KEY}"));
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_pin_is_read_as_the_loader_reads_it() {
        use crate::control::pins::template_pins;
        let fee = format!("fee::1220{}", "a".repeat(64));
        for env in [
            format!("export PARTY_FEE={fee}\n"),
            format!("PARTY_FEE='{fee}'\n"),
            format!("\texport PARTY_FEE = \"{fee}\" # pinned\n"),
        ] {
            assert_eq!(
                template_pins(&env).unwrap(),
                [("PARTY_FEE", fee.clone())],
                "{env}"
            );
        }
        for env in [
            "PARTY_FEE=$FEE_SOURCE\n",
            "PARTY_FEE=\"fee::1220aa\n",
            "export PARTY_FEE=fee one::1220aa\n",
        ] {
            let err = template_pins(env).unwrap_err().to_string();
            assert!(err.contains("refusing to pin PARTY_FEE"), "{env}: {err}");
        }
    }

    #[test]
    fn the_network_check_reads_the_chain_as_the_loader_does() {
        let mainnet = crate::OnboardTarget {
            rpc: crate::MAINNET_RPC_URL.into(),
            network: Some("mainnet".into()),
        };
        for env in [
            "export CANTON_CHAIN=devnet\n",
            "export\tCANTON_CHAIN='devnet'\n",
            "  CANTON_CHAIN = devnet # note\n",
        ] {
            let config = GetAgentConfigResponse {
                env: env.into(),
                ..Default::default()
            };
            let err = crate::check_template_network(&mainnet, &config)
                .unwrap_err()
                .to_string();
            assert!(
                err.contains("serves CANTON_CHAIN=devnet, not mainnet"),
                "{env}: {err}"
            );
        }
    }
}
