//! The statement with which the roots confirm the keys that may order a party's payments.

use std::collections::BTreeSet;

use agent_control::{Network, PartyId};
use anyhow::{Result, anyhow, ensure};

/// The statement's first line names this scheme.
pub const OWNER_KEYS_SCHEME: &str = "silvana.party-owner-keys.v1";
/// Most keys one statement confirms.
pub const MAX_OWNER_KEYS: usize = 16;
/// Longest statement read, in bytes.
pub const MAX_OWNER_KEYS_BYTES: usize = 4_096;

/// The keys that may order payments for one party, each as the SHA-256 of its public key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnerKeys {
    pub network: Network,
    pub party: PartyId,
    pub dnd_serial: u32,
    pub number: u32,
    pub keys: BTreeSet<[u8; 32]>,
}

impl OwnerKeys {
    /// Reads a statement in its one written form.
    pub fn parse(bytes: &[u8]) -> Result<Self> {
        ensure!(bytes.len() <= MAX_OWNER_KEYS_BYTES, "the statement is too long");
        let text = std::str::from_utf8(bytes).map_err(|_| anyhow!("the statement is not UTF-8"))?;
        let mut lines = text.split('\n');
        let mut value = |key: &str| {
            lines
                .next()
                .and_then(|line| line.strip_prefix(key))
                .and_then(|rest| rest.strip_prefix('='))
                .ok_or_else(|| anyhow!("the statement has no line {key} in its place"))
        };
        ensure!(value("scheme")? == OWNER_KEYS_SCHEME, "the statement is of another scheme");
        let network = Network::parse(value("network")?).map_err(|_| anyhow!("the statement's network is unknown"))?;
        let party = PartyId::parse(value("party_id")?).map_err(|_| anyhow!("the statement's party is malformed"))?;
        let mut number_of = |key: &str| {
            value(key)?
                .parse::<u32>()
                .map_err(|_| anyhow!("the statement's {key} is not a number"))
        };
        let dnd_serial = number_of("dnd_serial")?;
        let number = number_of("number")?;
        let mut keys = BTreeSet::new();
        for line in lines {
            let raw = line
                .strip_prefix("key=")
                .and_then(|hex_key| hex::decode(hex_key).ok())
                .and_then(|raw| <[u8; 32]>::try_from(raw).ok())
                .ok_or_else(|| anyhow!("a line of the statement is not a key"))?;
            ensure!(keys.insert(raw), "the statement names a key twice");
        }
        let statement = Self {
            network,
            party,
            dnd_serial,
            number,
            keys,
        };
        statement.check()?;
        ensure!(statement.encode() == bytes, "the statement is not in its one written form");
        Ok(statement)
    }

    /// 1 to [`MAX_OWNER_KEYS`] keys, and both numbers from 1.
    pub fn check(&self) -> Result<()> {
        ensure!(
            (1..=MAX_OWNER_KEYS).contains(&self.keys.len()),
            "a statement confirms 1 to {MAX_OWNER_KEYS} keys, not {}",
            self.keys.len()
        );
        ensure!(self.dnd_serial >= 1 && self.number >= 1, "a statement's numbers start at 1");
        Ok(())
    }

    /// The bytes the roots sign: one line per field, the keys sorted, without a last line end.
    pub fn encode(&self) -> Vec<u8> {
        let mut text = format!(
            "scheme={OWNER_KEYS_SCHEME}\nnetwork={}\nparty_id={}\ndnd_serial={}\nnumber={}",
            self.network.as_str(),
            self.party.as_str(),
            self.dnd_serial,
            self.number
        );
        for key in &self.keys {
            text.push_str("\nkey=");
            text.push_str(&hex::encode(key));
        }
        text.into_bytes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn statement(keys: &[u8]) -> OwnerKeys {
        OwnerKeys {
            network: Network::Devnet,
            party: PartyId::parse(&format!("lp-1::1220{}", "b".repeat(64))).unwrap(),
            dnd_serial: 1,
            number: 2,
            keys: keys.iter().map(|k| [*k; 32]).collect(),
        }
    }

    #[test]
    fn a_statement_has_one_written_form() {
        let two = statement(&[2, 1]);
        let bytes = two.encode();
        assert_eq!(OwnerKeys::parse(&bytes).unwrap(), two);
        let text = String::from_utf8(bytes).unwrap();
        let (first, second) = (hex::encode([1u8; 32]), hex::encode([2u8; 32]));
        assert_eq!(
            text,
            format!(
                "scheme=silvana.party-owner-keys.v1\nnetwork=devnet\nparty_id={}\ndnd_serial=1\nnumber=2\nkey={first}\nkey={second}",
                two.party.as_str()
            )
        );
        for (what, other) in [
            ("a last line end", format!("{text}\n")),
            ("unsorted keys", text.replace(&format!("{first}\nkey={second}"), &format!("{second}\nkey={first}"))),
            ("a key twice", format!("{text}\nkey={second}")),
            ("upper case", text.replace(&first, &hex::encode_upper([0xabu8; 32]))),
            ("a short key", format!("{text}\nkey=ff")),
            ("another scheme", text.replace("keys.v1", "keys.v2")),
            ("another order", text.replace("dnd_serial=1\nnumber=2", "number=2\ndnd_serial=1")),
            ("a leading zero", text.replace("number=2", "number=02")),
            ("a sign", text.replace("number=2", "number=+2")),
            ("a number of none", text.replace("number=2", "number=0")),
            ("a serial of none", text.replace("dnd_serial=1", "dnd_serial=0")),
            ("a further field", format!("{text}\nnote=x")),
            ("an unknown network", text.replace("devnet", "elsewhere")),
            ("no party", text.replace("::", "")),
            ("nothing", String::new()),
        ] {
            assert_ne!(other, text, "{what}");
            assert!(OwnerKeys::parse(other.as_bytes()).is_err(), "{what}");
        }
    }

    #[test]
    fn a_statement_confirms_1_to_16_keys() {
        let keys: Vec<u8> = (1..=17).collect();
        for (count, holds) in [(0, false), (1, true), (16, true), (17, false)] {
            let bytes = statement(&keys[..count]).encode();
            assert!(bytes.len() <= MAX_OWNER_KEYS_BYTES);
            assert_eq!(OwnerKeys::parse(&bytes).is_ok(), holds, "{count} keys");
        }
        assert!(OwnerKeys::parse(&vec![b'a'; MAX_OWNER_KEYS_BYTES + 1]).is_err());
    }
}
