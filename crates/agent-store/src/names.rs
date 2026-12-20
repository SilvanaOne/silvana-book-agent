//! The names a store takes, checked before any backend sees them.

use std::fmt;

use crate::error::{Result, StoreError};
use crate::MAX_KEY;

/// Whose data a call is about: a network and a party on it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Scope {
    network: String,
    party: String,
}

impl Scope {
    /// network: 1 to 16 of a-z, 0-9 and -; party: 1 to 255 of A-Z, a-z, 0-9, `_`, `-`, `.` and `:`,
    /// other than `.` and `..`, so either can name a folder.
    pub fn new(network: &str, party: &str) -> Result<Self> {
        let network_ok = (1..=16).contains(&network.len())
            && network.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !network_ok {
            return Err(StoreError::malformed("network name"));
        }
        let party_ok = (1..=255).contains(&party.len())
            && party != "."
            && party != ".."
            && party.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b':'));
        if !party_ok {
            return Err(StoreError::malformed("party id"));
        }
        Ok(Self { network: network.to_string(), party: party.to_string() })
    }

    pub fn network(&self) -> &str {
        &self.network
    }

    pub fn party(&self) -> &str {
        &self.party
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.network, self.party)
    }
}

fn key_byte(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'.' | b'_' | b'-' | b'/')
}

/// A state item's name: a relative path of a-z, 0-9, `.`, `_` and `-` segments, at most 200 bytes.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StateKey(String);

impl StateKey {
    pub fn new(key: &str) -> Result<Self> {
        if key.is_empty() || key.len() > MAX_KEY || !key.bytes().all(key_byte) {
            return Err(StoreError::malformed("state key"));
        }
        if key.split('/').any(|s| s.is_empty() || s == "." || s == "..") {
            return Err(StoreError::malformed("state key segment"));
        }
        Ok(Self(key.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Whether this key starts with a prefix that [`check_prefix`] took.
    pub fn has_prefix(&self, prefix: &str) -> bool {
        self.0.starts_with(prefix)
    }
}

impl fmt::Display for StateKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// A list prefix: empty, or a key's start that may end in `/`.
pub fn check_prefix(prefix: &str) -> Result<()> {
    if prefix.is_empty() {
        return Ok(());
    }
    let body = prefix.strip_suffix('/').unwrap_or(prefix);
    if prefix.len() > MAX_KEY || !prefix.bytes().all(key_byte) || body.split('/').any(|s| s.is_empty() || s == "..") {
        return Err(StoreError::malformed("list prefix"));
    }
    Ok(())
}

fn token_ok(s: &str) -> bool {
    (1..=128).contains(&s.len()) && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b':'))
}

/// A lease's name: one holder at a time per scope and name, as one lock file was before.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct LeaseName(String);

impl LeaseName {
    /// 1 to 32 of a-z, 0-9 and -.
    pub fn new(name: &str) -> Result<Self> {
        let ok = (1..=32).contains(&name.len()) && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if ok { Ok(Self(name.to_string())) } else { Err(StoreError::malformed("lease name")) }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for LeaseName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// An item's version: opaque to the caller, made by the backend.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Version(String);

impl Version {
    /// 1 to 128 of A-Z, a-z, 0-9, `.`, `_`, `-` and `:`.
    pub fn new(v: &str) -> Result<Self> {
        if token_ok(v) { Ok(Self(v.to_string())) } else { Err(StoreError::malformed("version")) }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Who holds a lease: the instance, and the boot on it, so a restart is a new holder.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Holder {
    instance: String,
    boot: String,
}

impl Holder {
    /// Each 1 to 128 of A-Z, a-z, 0-9, `.`, `_`, `-` and `:`.
    pub fn new(instance: &str, boot: &str) -> Result<Self> {
        if token_ok(instance) && token_ok(boot) {
            Ok(Self { instance: instance.to_string(), boot: boot.to_string() })
        } else {
            Err(StoreError::malformed("lease holder"))
        }
    }

    pub fn instance(&self) -> &str {
        &self.instance
    }

    pub fn boot(&self) -> &str {
        &self.boot
    }
}

impl fmt::Display for Holder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.instance, self.boot)
    }
}
