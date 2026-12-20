//! The synchronizer every transaction an agent signs must run on.
//!
//! MainNet and TestNet pin theirs here; on any other network (a DevNet, which resets, or a
//! local one) it is the synchronizer the agent is configured with. Ids are compared as
//! logical ids: a physical id `<logical id>::<protocol>-<serial>` names its logical one.
//!
//! Each network's DSO party is `DSO::` and the namespace of its synchronizer: MainNet's and
//! TestNet's are pinned next to their synchronizers, any other network's is derived from the
//! configured synchronizer ([`Synchronizer::dso`]).

use std::sync::Arc;

use crate::text::logical_synchronizer_id;

/// MainNet's global synchronizer, by its logical id.
pub const MAINNET_SYNCHRONIZER: &str =
    "global-domain::1220b1431ef217342db44d516bb9befde802be7d8899637d290895fa58880f19accc";
/// TestNet's global synchronizer, by its logical id.
pub const TESTNET_SYNCHRONIZER: &str =
    "global-domain::1220f22a8b8f2d813c25b9a684dc4dd52b532a0174d8e73a13cdf2baabfff7518337";
/// MainNet's DSO party: `DSO::` and the namespace of [`MAINNET_SYNCHRONIZER`].
pub const MAINNET_DSO: &str =
    "DSO::1220b1431ef217342db44d516bb9befde802be7d8899637d290895fa58880f19accc";
/// TestNet's DSO party: `DSO::` and the namespace of [`TESTNET_SYNCHRONIZER`].
pub const TESTNET_DSO: &str =
    "DSO::1220f22a8b8f2d813c25b9a684dc4dd52b532a0174d8e73a13cdf2baabfff7518337";

/// `DSO::<namespace>` of a synchronizer id `<identifier>::<namespace>` (a physical id names its
/// logical one); `None` when the id has no such namespace.
pub fn dso_of(synchronizer_id: &str) -> Option<String> {
    let (_, namespace) = logical_synchronizer_id(synchronizer_id.trim()).split_once("::")?;
    let fingerprint = !namespace.is_empty() && namespace.bytes().all(|b| b.is_ascii_hexdigit());
    fingerprint.then(|| format!("DSO::{namespace}"))
}

/// The synchronizer a transaction must name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Synchronizer {
    /// No synchronizer is known, so every transaction is refused.
    #[default]
    Unknown,
    /// This logical synchronizer id, or a physical id of it.
    Expected(Arc<str>),
    /// This verifier has no synchronizer of its own and checks none: the agent that asks it
    /// for a signature already refused any other synchronizer than its own. Only for a signing
    /// gate serving a party on a network that pins no synchronizer.
    CheckedByAgent,
    /// No synchronizer is known, for this reason (the agent's configuration does not decide
    /// one), so every transaction is refused with it.
    NotConfigured(Arc<str>),
}

impl Synchronizer {
    /// The logical id of `configured`; [`Synchronizer::Unknown`] when it is empty.
    pub fn expected(configured: &str) -> Self {
        match configured.trim() {
            "" => Self::Unknown,
            id => Self::Expected(Arc::from(logical_synchronizer_id(id))),
        }
    }

    /// The synchronizer a network pins: MainNet's and TestNet's.
    pub fn pinned(network: &str) -> Option<&'static str> {
        match network.trim().to_ascii_lowercase().as_str() {
            "mainnet" => Some(MAINNET_SYNCHRONIZER),
            "testnet" => Some(TESTNET_SYNCHRONIZER),
            _ => None,
        }
    }

    /// The synchronizer of an agent on `network` configured with `configured`: the pinned one
    /// on a network that pins one, which a configured id must name (any other configured id is
    /// [`Synchronizer::Unknown`], so the agent signs nothing); on any other network the
    /// configured one.
    pub fn for_network(network: &str, configured: &str) -> Self {
        let configured = configured.trim();
        match Self::pinned(network) {
            Some(pin) if configured.is_empty() || logical_synchronizer_id(configured) == pin => {
                Self::Expected(Arc::from(pin))
            }
            Some(_) => Self::Unknown,
            None => Self::expected(configured),
        }
    }

    /// The DSO party of this synchronizer's network: the pinned one on MainNet and TestNet,
    /// else `DSO::` and the configured synchronizer's namespace. `None` when no synchronizer is
    /// known, so nothing is anchored on the DSO ([`crate::packages`]).
    pub fn dso(&self) -> Option<String> {
        match self {
            Self::Expected(id) if id.as_ref() == MAINNET_SYNCHRONIZER => {
                Some(MAINNET_DSO.to_string())
            }
            Self::Expected(id) if id.as_ref() == TESTNET_SYNCHRONIZER => {
                Some(TESTNET_DSO.to_string())
            }
            Self::Expected(id) => dso_of(id),
            Self::Unknown | Self::CheckedByAgent | Self::NotConfigured(_) => None,
        }
    }

    /// Refuses a transaction on `named` unless it is this synchronizer.
    pub(crate) fn check(&self, named: &str) -> Result<(), String> {
        match self {
            Self::Unknown => Err(format!(
                "the transaction runs on synchronizer {named:?}, and the agent's synchronizer is not known: \
                 nothing is signed without one"
            )),
            Self::Expected(id) if logical_synchronizer_id(named) == id.as_ref() => Ok(()),
            Self::Expected(id) => Err(format!(
                "the transaction runs on synchronizer {named:?}, not the agent's {id}"
            )),
            Self::CheckedByAgent => Ok(()),
            Self::NotConfigured(why) => Err(format!(
                "the transaction runs on synchronizer {named:?}, and the agent's synchronizer is not known: \
                 {why}; nothing is signed without one"
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DEV: &str = "global-domain::1220be58";

    #[test]
    fn a_configured_id_is_expected_by_its_logical_id() {
        let s = Synchronizer::expected(&format!(" {DEV}::37-8 "));
        assert_eq!(s, Synchronizer::Expected(Arc::from(DEV)));
        assert!(s.check(DEV).is_ok());
        assert!(s.check(&format!("{DEV}::37-9")).is_ok());
        for other in [
            "global-domain::1220be59".to_string(),
            format!("{DEV}::36-7::37-8"),
            format!("{DEV}x::37-8"),
            String::new(),
        ] {
            let refused = s.check(&other).unwrap_err();
            assert!(
                refused.contains("not the agent's global-domain::1220be58"),
                "{refused}"
            );
        }
        assert_eq!(Synchronizer::expected("  "), Synchronizer::Unknown);
    }

    #[test]
    fn an_unknown_synchronizer_refuses_every_transaction() {
        for named in [DEV, MAINNET_SYNCHRONIZER, ""] {
            let refused = Synchronizer::default().check(named).unwrap_err();
            assert!(
                refused.contains("the agent's synchronizer is not known"),
                "{refused}"
            );
        }
        assert!(Synchronizer::CheckedByAgent.check("anything").is_ok());
        // Nor does one whose configuration decides none, and the refusal says why
        let unset = Synchronizer::NotConfigured(Arc::from("the agent's network is not set"));
        for named in [DEV, MAINNET_SYNCHRONIZER, ""] {
            let refused = unset.check(named).unwrap_err();
            assert!(
                refused.contains("the agent's synchronizer is not known: the agent's network is not set; nothing is signed"),
                "{refused}"
            );
        }
    }

    #[test]
    fn mainnet_and_testnet_pin_their_synchronizer() {
        let main = Synchronizer::for_network("MainNet", "");
        assert_eq!(
            main,
            Synchronizer::Expected(Arc::from(MAINNET_SYNCHRONIZER))
        );
        let physical = format!("{MAINNET_SYNCHRONIZER}::36-7");
        assert_eq!(Synchronizer::for_network("mainnet", &physical), main);
        assert!(main.check(&physical).is_ok());
        // A configured id that names another synchronizer leaves the agent without one
        assert_eq!(
            Synchronizer::for_network("mainnet", TESTNET_SYNCHRONIZER),
            Synchronizer::Unknown
        );
        assert_eq!(
            Synchronizer::for_network("testnet", DEV),
            Synchronizer::Unknown
        );
        assert_eq!(
            Synchronizer::for_network("testnet", TESTNET_SYNCHRONIZER),
            Synchronizer::Expected(Arc::from(TESTNET_SYNCHRONIZER))
        );
        // Elsewhere the configured one, or none
        assert_eq!(
            Synchronizer::for_network("devnet", &format!("{DEV}::37-8")),
            Synchronizer::expected(DEV)
        );
        assert_eq!(
            Synchronizer::for_network("devnet", ""),
            Synchronizer::Unknown
        );
        assert_eq!(Synchronizer::pinned("devnet"), None);
    }

    #[test]
    fn the_pinned_dso_parties_are_the_namespaces_of_the_pinned_synchronizers() {
        assert_eq!(dso_of(MAINNET_SYNCHRONIZER).as_deref(), Some(MAINNET_DSO));
        assert_eq!(dso_of(TESTNET_SYNCHRONIZER).as_deref(), Some(TESTNET_DSO));
        for network in ["mainnet", "testnet"] {
            let pinned = Synchronizer::for_network(network, "");
            let pin = Synchronizer::pinned(network).unwrap();
            assert_eq!(pinned.dso(), dso_of(pin), "{network}");
        }
        assert_eq!(
            Synchronizer::for_network("MainNet", "").dso().as_deref(),
            Some(MAINNET_DSO)
        );
        assert_eq!(
            Synchronizer::for_network("testnet", TESTNET_SYNCHRONIZER)
                .dso()
                .as_deref(),
            Some(TESTNET_DSO)
        );
    }

    #[test]
    fn elsewhere_the_dso_is_derived_from_the_configured_synchronizer() {
        const DEVNET: &str =
            "global-domain::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7aac881bb471a";
        let devnet = Synchronizer::for_network("devnet", &format!("{DEVNET}::37-8"));
        assert_eq!(
            devnet.dso().as_deref(),
            Some("DSO::1220be58c29e65de40bf273be1dc2b266d43a9a002ea5b18955aeef7aac881bb471a")
        );
        let local = Synchronizer::for_network(
            "local",
            "global-domain::1220c09f363a27d9580dba821e5150c88626e5d1a3fdf44031abfb136a262dd7e934",
        );
        assert_eq!(
            local.dso().as_deref(),
            Some("DSO::1220c09f363a27d9580dba821e5150c88626e5d1a3fdf44031abfb136a262dd7e934")
        );
        // An id without a namespace gives none
        for id in [
            "global-domain",
            "global-domain::",
            "global-domain::12zz",
            "x::12::ab",
        ] {
            assert_eq!(dso_of(id), None, "{id}");
        }
        // No synchronizer, no DSO: nothing is anchored on it
        for none in [
            Synchronizer::Unknown,
            Synchronizer::CheckedByAgent,
            Synchronizer::NotConfigured(Arc::from("unset")),
            Synchronizer::for_network("mainnet", TESTNET_SYNCHRONIZER),
        ] {
            assert_eq!(none.dso(), None, "{none:?}");
        }
    }
}
