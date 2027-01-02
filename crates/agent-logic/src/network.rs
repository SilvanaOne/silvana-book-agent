//! The network an agent works on, from its operator's choices only.

use tonic::codegen::http::Uri;

use crate::control_store::NETWORK_ENV;

/// The rpc of mainnet.
pub const MAINNET_RPC_URL: &str = "https://orderbook-mainnet.silvana.dev:443";
/// The rpc of devnet.
pub const DEVNET_RPC_URL: &str = "https://orderbook-devnet.silvana.dev:443";

/// The networks an agent signs on; MainNet and TestNet pin their synchronizer.
const SIGNING_NETWORKS: [&str; 4] = ["mainnet", "testnet", "devnet", "local"];

/// Earlier MainNet rpc hosts.
const EARLIER_MAINNET_HOSTS: [&str; 2] = ["book-rpc.silvana.link", "rpc.silvana.one"];

/// The network of a known rpc endpoint, by its host.
fn endpoint_network(rpc: &str) -> Option<&'static str> {
    let host = |url: &str| {
        let uri: Uri = url.trim().parse().ok()?;
        uri.host().map(str::to_ascii_lowercase)
    };
    let of = host(rpc)?;
    if host(MAINNET_RPC_URL).as_ref() == Some(&of) || EARLIER_MAINNET_HOSTS.contains(&of.as_str()) {
        Some("mainnet")
    } else if host(DEVNET_RPC_URL).as_ref() == Some(&of) {
        Some("devnet")
    } else {
        None
    }
}

/// The network the agent signs on, from its operator's choices only: `AGENT_NETWORK`, else the
/// network of a known rpc endpoint (`rpc`, which is never server data either). The server's
/// configuration (`CANTON_CHAIN`, the `SYNCHRONIZER_ID` prefix) never decides it; an rpc that is
/// not a known endpoint needs `AGENT_NETWORK`, and the two must agree when both name one.
pub fn signing_network(set: Option<&str>, rpc: &str) -> std::result::Result<&'static str, String> {
    let known = endpoint_network(rpc);
    let Some(set) = set.map(str::trim).filter(|s| !s.is_empty()) else {
        return known.ok_or_else(|| {
            format!(
                "the agent's network is not set and its rpc {rpc:?} is not a known endpoint: set {NETWORK_ENV} \
                 to mainnet, testnet, devnet or local in the agent's env file"
            )
        });
    };
    let network = SIGNING_NETWORKS
        .into_iter()
        .find(|n| n.eq_ignore_ascii_case(set))
        .ok_or_else(|| format!("{NETWORK_ENV}={set:?} is not mainnet, testnet, devnet or local"))?;
    match known {
        Some(other) if other != network => {
            Err(format!("{NETWORK_ENV}={network}, but the agent's rpc {rpc:?} is the {other} endpoint"))
        }
        _ => Ok(network),
    }
}
