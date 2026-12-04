//! The Ethereum JSON-RPC endpoint of the bridge commands: `ETHEREUM_RPC_URL`,
//! else the network's public endpoint. The default is also written to the
//! agent's env file, with a comment recommending a private endpoint, so it
//! can be seen and replaced there; using it never waits on that write.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::path::Path;

use super::chain::EthNetwork;
use crate::EnvDefault;

/// The variable that names the endpoint.
pub const RPC_ENV: &str = "ETHEREUM_RPC_URL";

/// The comment written above the default in the env file.
pub fn env_comment(eth: &EthNetwork) -> [String; 3] {
    [
        "Ethereum JSON-RPC endpoint for the USDCx bridge (usdcx deposit, burn and track)."
            .to_string(),
        "A public endpoint, set by default. For reliability replace it with your own,".to_string(),
        format!("for example Alchemy: {}", eth.rpc_hint),
    ]
}

/// Whether a value of `ETHEREUM_RPC_URL` leaves it unset.
pub fn is_unset(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim().is_empty())
}

/// What became of the env file when the default was needed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Written {
    /// The default and its comment were appended.
    Added,
    /// Nothing was written, for this reason.
    Not(String),
}

/// Writes the default to `env_file` unless the file sets the variable
/// already. It never fails: an error becomes the reason in [`Written::Not`].
pub fn write_default(env_file: Option<&Path>, eth: &EthNetwork, dry_run: bool) -> Written {
    let Some(file) = env_file else {
        return Written::Not("there is no env file".to_string());
    };
    if dry_run {
        return Written::Not("dry run: the env file is not changed".to_string());
    }
    let comment = env_comment(eth);
    let lines = comment.each_ref().map(String::as_str);
    match crate::add_env_default(file, RPC_ENV, eth.public_rpc, &lines) {
        Ok(EnvDefault::Added) => Written::Added,
        Ok(EnvDefault::Blank) => Written::Not("it is empty in the env file".to_string()),
        Ok(EnvDefault::Present) => Written::Not(
            "the env file sets it, but an empty ETHEREUM_RPC_URL in the environment hides it"
                .to_string(),
        ),
        Ok(EnvDefault::ReadOnly) => Written::Not("the env file is read-only".to_string()),
        Err(e) => Written::Not(format!("the env file could not be written: {e:#}")),
    }
}

/// The host (and port) of an endpoint: no scheme, user info, path or query.
/// A private endpoint carries its key in the path or the user info, which is
/// never printed.
pub fn host_of(url: &str) -> &str {
    let rest = url.trim();
    let rest = rest.split_once("://").map_or(rest, |(_, after)| after);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    authority
        .rsplit_once('@')
        .map_or(authority, |(_, host)| host)
}

/// `text` with the configured endpoint shown by its host only: a private
/// endpoint carries its key in the URL, and errors repeat the URL.
pub fn redact(text: &str) -> String {
    match std::env::var(RPC_ENV) {
        Ok(url) => redact_url(text, &url),
        Err(_) => text.to_string(),
    }
}

/// `text` with `url` (also with a trailing slash) replaced by its host.
pub fn redact_url(text: &str, url: &str) -> String {
    let bare = url.trim().trim_end_matches('/');
    let host = host_of(bare);
    if bare.is_empty() || host.is_empty() || bare == host {
        return text.to_string();
    }
    text.replace(&format!("{bare}/"), host).replace(bare, host)
}

/// The note when an empty `ETHEREUM_RPC_URL` in the environment hid the
/// endpoint the env file sets, which is used instead.
pub fn hidden_note(value: &str, env_file: &Path) -> String {
    format!(
        "ETHEREUM_RPC_URL is empty in the environment, which hides the endpoint in {} ({}): \
         using that one; unset the empty variable",
        env_file.display(),
        host_of(value)
    )
}

/// The note when an explicit env file's public endpoint overrides another
/// endpoint exported in the environment.
pub fn override_note(eth: &EthNetwork, exported: &str, env_file: Option<&Path>) -> String {
    let file = env_file.map_or_else(|| "the env file".to_string(), |f| f.display().to_string());
    format!(
        "ETHEREUM_RPC_URL in {file} (the public endpoint {}) overrides the one in your \
         environment ({}), because an explicit env file wins: replace it in the file to use yours",
        eth.public_rpc,
        host_of(exported)
    )
}

/// The note a bridge command prints when it uses the default because
/// `ETHEREUM_RPC_URL` is unset.
pub fn command_note(eth: &EthNetwork, written: &Written, env_file: Option<&Path>) -> String {
    let advice = format!(
        "for reliability use your own endpoint, for example Alchemy: {}",
        eth.rpc_hint
    );
    match (written, env_file) {
        (Written::Added, Some(file)) => format!(
            "ETHEREUM_RPC_URL was not set: using the public endpoint {}, now written to {} — {advice}",
            eth.public_rpc,
            file.display()
        ),
        (Written::Not(why), Some(file)) => format!(
            "ETHEREUM_RPC_URL is not set ({why}): using the public endpoint {} for this run; set \
             ETHEREUM_RPC_URL in {} to change it — {advice}",
            eth.public_rpc,
            file.display()
        ),
        (_, None) => format!(
            "ETHEREUM_RPC_URL is not set: using the public endpoint {} for this run; set \
             ETHEREUM_RPC_URL to change it — {advice}",
            eth.public_rpc
        ),
    }
}

/// The endpoint the env sets, as onboarding reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InEffect<'a> {
    Unset,
    /// The network's public default.
    Public,
    /// Another endpoint: only its host is ever shown.
    Custom(&'a str),
}

pub fn in_effect<'a>(value: Option<&'a str>, eth: &EthNetwork) -> InEffect<'a> {
    match value.map(str::trim) {
        None | Some("") => InEffect::Unset,
        Some(v) if v.trim_end_matches('/') == eth.public_rpc => InEffect::Public,
        Some(v) => InEffect::Custom(host_of(v)),
    }
}

/// Onboarding's line on the endpoint; `written` is what became of the env
/// file when the variable was unset.
pub fn onboarding_line(
    eth: &EthNetwork,
    in_effect: InEffect<'_>,
    written: Option<&Written>,
    env_file: &Path,
) -> String {
    let advice = format!(
        "for reliability replace it with your own endpoint, for example Alchemy: {}",
        eth.rpc_hint
    );
    match (in_effect, written) {
        (InEffect::Custom(host), _) => format!("Ethereum RPC: ETHEREUM_RPC_URL is set ({host})."),
        (InEffect::Public, _) => format!(
            "Ethereum RPC: ETHEREUM_RPC_URL in {} is the public endpoint {} — {advice}.",
            env_file.display(),
            eth.public_rpc
        ),
        (InEffect::Unset, Some(Written::Added)) => format!(
            "Ethereum RPC: wrote ETHEREUM_RPC_URL={} (a public endpoint) to {} — {advice}.",
            eth.public_rpc,
            env_file.display()
        ),
        (InEffect::Unset, Some(Written::Not(why))) => format!(
            "Ethereum RPC: ETHEREUM_RPC_URL is not set ({why}); the bridge commands use the public \
             endpoint {} until it is set in {} — {advice}.",
            eth.public_rpc,
            env_file.display()
        ),
        (InEffect::Unset, None) => format!(
            "Ethereum RPC: ETHEREUM_RPC_URL is not set; the bridge commands use the public \
             endpoint {} — {advice}.",
            eth.public_rpc
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::super::chain::{MAINNET, TESTNET};
    use super::*;

    fn temp_env(name: &str, body: Option<&str>) -> std::path::PathBuf {
        let mut bytes = [0u8; 8];
        let _ = rand::RngCore::try_fill_bytes(&mut rand::rngs::OsRng, &mut bytes);
        let dir = std::env::temp_dir().join(format!("usdcx-rpc-{name}-{}", hex::encode(bytes)));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join(".env");
        if let Some(body) = body {
            std::fs::write(&file, body).unwrap();
        }
        file
    }

    #[test]
    fn unset_means_missing_or_blank() {
        assert!(is_unset(None));
        assert!(is_unset(Some("")));
        assert!(is_unset(Some("  ")));
        assert!(!is_unset(Some("https://x")));
    }

    #[test]
    fn the_default_is_written_once_with_its_comment() {
        let file = temp_env("write", Some("PARTY_AGENT=p\nAGENT_CONTROL_HEAD=h"));
        assert_eq!(write_default(Some(&file), &MAINNET, false), Written::Added);
        let text = std::fs::read_to_string(&file).unwrap();
        assert_eq!(
            text,
            "PARTY_AGENT=p\nAGENT_CONTROL_HEAD=h\n\
             # Ethereum JSON-RPC endpoint for the USDCx bridge (usdcx deposit, burn and track).\n\
             # A public endpoint, set by default. For reliability replace it with your own,\n\
             # for example Alchemy: https://eth-mainnet.g.alchemy.com/v2/<your-api-key>\n\
             ETHEREUM_RPC_URL=https://ethereum-rpc.publicnode.com\n"
        );
        // A second run finds it and adds nothing.
        assert!(matches!(
            write_default(Some(&file), &MAINNET, false),
            Written::Not(_)
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), text);
    }

    #[test]
    fn nothing_is_written_on_a_dry_run_a_blank_line_or_without_a_file() {
        let file = temp_env("dry", Some("A=1\n"));
        assert!(matches!(
            write_default(Some(&file), &TESTNET, true),
            Written::Not(_)
        ));
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "A=1\n");
        let blank = temp_env("blank", Some("ETHEREUM_RPC_URL=\n"));
        assert_eq!(
            write_default(Some(&blank), &TESTNET, false),
            Written::Not("it is empty in the env file".to_string())
        );
        assert_eq!(
            std::fs::read_to_string(&blank).unwrap(),
            "ETHEREUM_RPC_URL=\n"
        );
        assert_eq!(
            write_default(None, &TESTNET, false),
            Written::Not("there is no env file".to_string())
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_read_only_env_file_is_left_alone() {
        use std::os::unix::fs::PermissionsExt;
        let file = temp_env("ro", Some("A=1\n"));
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o400)).unwrap();
        assert_eq!(
            write_default(Some(&file), &MAINNET, false),
            Written::Not("the env file is read-only".to_string())
        );
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "A=1\n");
    }

    #[test]
    fn errors_show_a_private_endpoint_by_its_host() {
        let url = "https://eth-mainnet.g.alchemy.com/v2/SECRETKEY";
        let error = format!("eth_chainId: error sending request for url ({url}): timed out");
        let shown = redact_url(&error, url);
        assert_eq!(
            shown,
            "eth_chainId: error sending request for url (eth-mainnet.g.alchemy.com): timed out"
        );
        assert!(!redact_url(&format!("{url}/"), url).contains("SECRETKEY"));
        // Nothing beyond a host: nothing to hide.
        assert_eq!(
            redact_url("x https://node.example y", "node.example"),
            "x https://node.example y"
        );
        assert_eq!(redact_url("text", ""), "text");
        let note = override_note(&MAINNET, url, Some(Path::new("/agent/.env")));
        assert!(note.contains("(eth-mainnet.g.alchemy.com)") && !note.contains("SECRETKEY"));
        let hidden = hidden_note(url, Path::new("/agent/.env"));
        assert!(hidden.contains("unset the empty variable") && !hidden.contains("SECRETKEY"));
    }

    #[test]
    fn only_the_host_of_a_private_endpoint_is_shown() {
        assert_eq!(
            host_of("https://eth-mainnet.g.alchemy.com/v2/SECRET"),
            "eth-mainnet.g.alchemy.com"
        );
        assert_eq!(
            host_of("https://user:SECRET@node.example:8545/path?k=1"),
            "node.example:8545"
        );
        assert_eq!(host_of("node.example/SECRET"), "node.example");
        assert_eq!(host_of(" wss://ws.example#x "), "ws.example");
    }

    #[test]
    fn onboarding_reports_the_endpoint_in_effect() {
        let env = Path::new("/agent/.env");
        assert_eq!(in_effect(None, &MAINNET), InEffect::Unset);
        assert_eq!(in_effect(Some(" "), &MAINNET), InEffect::Unset);
        assert_eq!(
            in_effect(Some("https://ethereum-rpc.publicnode.com/"), &MAINNET),
            InEffect::Public
        );
        let custom = in_effect(
            Some("https://eth-mainnet.g.alchemy.com/v2/SECRET"),
            &MAINNET,
        );
        assert_eq!(custom, InEffect::Custom("eth-mainnet.g.alchemy.com"));
        let line = onboarding_line(&MAINNET, custom, None, env);
        assert_eq!(
            line,
            "Ethereum RPC: ETHEREUM_RPC_URL is set (eth-mainnet.g.alchemy.com)."
        );
        assert!(!line.contains("SECRET"));
        let added = onboarding_line(&MAINNET, InEffect::Unset, Some(&Written::Added), env);
        assert!(added.starts_with(
            "Ethereum RPC: wrote ETHEREUM_RPC_URL=https://ethereum-rpc.publicnode.com (a public endpoint) to /agent/.env"
        ));
        assert!(added.contains("https://eth-mainnet.g.alchemy.com/v2/<your-api-key>"));
        let public = onboarding_line(&TESTNET, InEffect::Public, None, env);
        assert!(
            public.contains("is the public endpoint https://ethereum-sepolia-rpc.publicnode.com")
        );
        assert!(public.contains("https://eth-sepolia.g.alchemy.com/v2/<your-api-key>"));
    }

    #[test]
    fn commands_say_which_endpoint_they_use_and_where_to_change_it() {
        let env = Path::new("/agent/.env");
        let added = command_note(&MAINNET, &Written::Added, Some(env));
        assert!(added.starts_with(
            "ETHEREUM_RPC_URL was not set: using the public endpoint https://ethereum-rpc.publicnode.com, now written to /agent/.env"
        ));
        let not = command_note(
            &MAINNET,
            &Written::Not("dry run: the env file is not changed".into()),
            Some(env),
        );
        assert!(
            not.contains("(dry run: the env file is not changed)") && not.contains("for this run")
        );
        let no_file = command_note(&TESTNET, &Written::Not("there is no env file".into()), None);
        assert!(no_file.contains("https://ethereum-sepolia-rpc.publicnode.com for this run"));
    }
}
