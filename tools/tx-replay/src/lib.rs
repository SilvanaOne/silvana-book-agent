//! A replay of prepared transactions through the agent's transaction verifier.
//!
//! Each record is a prepared transaction as some capture kept it, with the hash the server
//! returned and, where the capture has it, what the agent expected the transaction to do. The
//! replay runs `tx_verifier::verify_and_hash_with` on it twice: with every check enforced (a
//! linked agent), and in the default mode of an agent that is not linked. It reports, per
//! record and per operation type, how the hash compared, whether the structure was refused,
//! what the field checks would refuse, and what the package pass found. An operation type moves
//! from observing to enforcing its field checks once such replays show no false refusal of it.
//!
//! - [`input`]: the record formats, read from files or directories;
//! - [`rebuild`]: the expectation of a ledger-service record, rebuilt from its request;
//! - [`replay`]: the checks of one record, as one JSON line;
//! - [`report`]: the tally per operation type, as markdown.

pub mod input;
pub mod rebuild;
pub mod replay;
pub mod report;

/// The network a record comes from: it decides the synchronizer the transaction must run on,
/// the DSO party, and the network USDCx expectations name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Network {
    Mainnet,
    Devnet,
    Testnet,
    Local,
}

impl Network {
    /// Every network, in the order the command line lists them.
    pub const ALL: [Network; 4] = [Self::Mainnet, Self::Devnet, Self::Testnet, Self::Local];

    pub fn name(self) -> &'static str {
        match self {
            Self::Mainnet => "mainnet",
            Self::Devnet => "devnet",
            Self::Testnet => "testnet",
            Self::Local => "local",
        }
    }

    /// The network `name` names, in any case: `mainnet`, `devnet`, `testnet`, or `local`
    /// (also `localnet`).
    pub fn from_name(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "mainnet" => Some(Self::Mainnet),
            "devnet" => Some(Self::Devnet),
            "testnet" => Some(Self::Testnet),
            "local" | "localnet" => Some(Self::Local),
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Network;

    #[test]
    fn networks_are_named_in_any_case() {
        for network in Network::ALL {
            assert_eq!(Network::from_name(network.name()), Some(network));
            assert_eq!(
                Network::from_name(&network.name().to_ascii_uppercase()),
                Some(network)
            );
        }
        assert_eq!(Network::from_name(" LocalNet "), Some(Network::Local));
        assert_eq!(Network::from_name("devnet-1"), None);
    }
}
