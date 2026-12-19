//! The Ethereum endpoint of the bridge commands: the node `ETHEREUM_RPC_URL` names, else the
//! orderbook rpc, which relays fixed requests. The old public default counts as unset.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::path::Path;

use super::chain::{EthNetwork, MAINNET, TESTNET};

/// The variable that names the endpoint.
pub const RPC_ENV: &str = "ETHEREUM_RPC_URL";

/// Whether a value of `ETHEREUM_RPC_URL` leaves it unset.
pub fn is_unset(value: Option<&str>) -> bool {
    value.is_none_or(|v| v.trim().is_empty())
}

/// The node to use directly; `None` sends Ethereum requests through the rpc.
pub fn direct_endpoint(value: Option<&str>) -> Option<&str> {
    match in_effect(value) {
        InEffect::Custom(_) => value.map(str::trim),
        InEffect::Unset | InEffect::Public(_) => None,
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

/// The note when an explicit env file's old public default (`old`) hides another endpoint
/// exported in the environment.
pub fn override_note(old: &str, exported: &str, env_file: Option<&Path>) -> String {
    let file = env_file.map_or_else(|| "the env file".to_string(), |f| f.display().to_string());
    format!(
        "ETHEREUM_RPC_URL in {file} (the old public default {old}) hides the node in your \
         environment ({}), because an explicit env file wins: Ethereum goes through the rpc; \
         remove it from the file to use yours",
        host_of(exported)
    )
}

/// The note a bridge command prints when Ethereum goes through the rpc; `old` is the old
/// public default `ETHEREUM_RPC_URL` holds, if it does.
pub fn command_note(old: Option<&str>) -> String {
    let own = "set ETHEREUM_RPC_URL to use your own node";
    match old {
        Some(old) => format!(
            "Ethereum: through the orderbook rpc (ETHEREUM_RPC_URL is the old public default \
             {old}, which is not used) — {own}"
        ),
        None => format!("Ethereum: through the orderbook rpc — {own}"),
    }
}

/// The endpoint the env sets, as onboarding reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InEffect<'a> {
    Unset,
    /// A public endpoint onboarding once wrote as the default, of either network.
    Public(&'a str),
    /// Another endpoint: only its host is ever shown.
    Custom(&'a str),
}

pub fn in_effect(value: Option<&str>) -> InEffect<'_> {
    match value.map(str::trim) {
        None | Some("") => InEffect::Unset,
        Some(v) if is_old_default(v) => InEffect::Public(v.trim_end_matches('/')),
        Some(v) => InEffect::Custom(host_of(v)),
    }
}

/// Whether `value` is the public endpoint of either network (case and a trailing `/` aside).
fn is_old_default(value: &str) -> bool {
    let bare = value.trim().trim_end_matches('/');
    [MAINNET.public_rpc, TESTNET.public_rpc]
        .iter()
        .any(|public| bare.eq_ignore_ascii_case(public))
}

/// Onboarding's line on the endpoint.
pub fn onboarding_line(eth: &EthNetwork, in_effect: InEffect<'_>, env_file: &Path) -> String {
    match in_effect {
        InEffect::Custom(host) => {
            format!("Ethereum: your node, ETHEREUM_RPC_URL is set ({host}).")
        }
        InEffect::Public(old) => format!(
            "Ethereum: through the orderbook rpc. ETHEREUM_RPC_URL in {} is the old public default \
             {old}, which is not used: remove it, or set your own node, for example Alchemy: {}.",
            env_file.display(),
            eth.rpc_hint
        ),
        InEffect::Unset => format!(
            "Ethereum: through the orderbook rpc. To use your own node set ETHEREUM_RPC_URL in {}, \
             for example Alchemy: {}.",
            env_file.display(),
            eth.rpc_hint
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unset_means_missing_or_blank() {
        assert!(is_unset(None));
        assert!(is_unset(Some("")));
        assert!(is_unset(Some("  ")));
        assert!(!is_unset(Some("https://x")));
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
        let note = override_note(MAINNET.public_rpc, url, Some(Path::new("/agent/.env")));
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
        assert_eq!(in_effect(None), InEffect::Unset);
        assert_eq!(in_effect(Some(" ")), InEffect::Unset);
        assert_eq!(
            in_effect(Some("https://ethereum-rpc.publicnode.com/")),
            InEffect::Public("https://ethereum-rpc.publicnode.com")
        );
        let custom = in_effect(Some("https://eth-mainnet.g.alchemy.com/v2/SECRET"));
        assert_eq!(custom, InEffect::Custom("eth-mainnet.g.alchemy.com"));
        let line = onboarding_line(&MAINNET, custom, env);
        assert_eq!(
            line,
            "Ethereum: your node, ETHEREUM_RPC_URL is set (eth-mainnet.g.alchemy.com)."
        );
        assert!(!line.contains("SECRET"));
        let unset = onboarding_line(&MAINNET, InEffect::Unset, env);
        assert!(unset.starts_with("Ethereum: through the orderbook rpc. To use your own node set ETHEREUM_RPC_URL in /agent/.env"));
        assert!(unset.contains("https://eth-mainnet.g.alchemy.com/v2/<your-api-key>"));
        let public = onboarding_line(&TESTNET, InEffect::Public(TESTNET.public_rpc), env);
        assert!(public.contains("is the old public default https://ethereum-sepolia-rpc.publicnode.com, which is not used"));
        assert!(public.contains("https://eth-sepolia.g.alchemy.com/v2/<your-api-key>"));
    }

    #[test]
    fn only_a_node_of_ones_own_is_used_directly() {
        let key = "https://eth-mainnet.g.alchemy.com/v2/SECRET";
        assert_eq!(direct_endpoint(Some(&format!(" {key} "))), Some(key));
        assert_eq!(direct_endpoint(None), None);
        assert_eq!(direct_endpoint(Some(" ")), None);
        assert_eq!(direct_endpoint(Some("https://ethereum-rpc.publicnode.com")), None);
        assert_eq!(direct_endpoint(Some("https://ethereum-sepolia-rpc.publicnode.com/")), None);
        assert_eq!(direct_endpoint(Some("HTTPS://Ethereum-RPC.publicnode.com")), None);
        // Only the exact old defaults count: a path or another host is a node of one's own.
        let mine = "https://ethereum-rpc.publicnode.com/mine";
        assert_eq!(direct_endpoint(Some(mine)), Some(mine));
    }

    #[test]
    fn commands_say_that_ethereum_goes_through_the_rpc() {
        let unset = command_note(None);
        assert_eq!(unset, "Ethereum: through the orderbook rpc — set ETHEREUM_RPC_URL to use your own node");
        let public = command_note(Some(TESTNET.public_rpc));
        assert!(public.contains("the old public default https://ethereum-sepolia-rpc.publicnode.com, which is not used"));
    }
}
