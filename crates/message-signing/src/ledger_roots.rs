//! The root keys that may certify a ledger service's proof key (see [`crate::rpc_proof`]).
//!
//! Each entry is public: the SHA-256 of a pair of public keys, P-384 and ML-DSA-65. The private
//! halves are made offline with `cloud-agent airgap init-root`, which prints this hash as
//! `Namespace: 1220…`; what follows `1220` is written here byte by byte.
//!
//! A root counts for its own network only. To replace a root, release agents that know the new one,
//! sign the ledger service's next certificate with it, and remove the old one in a later release.

/// The public half of one root, as a hash, and the network it is for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LedgerRoot {
    /// `mainnet`, `testnet` or `devnet`.
    pub network: &'static str,
    /// [`crate::rpc_proof::CompositePublicKey::root_sha256`] of the pair.
    pub sha256: [u8; 32],
}

/// The built-in roots.
pub const LEDGER_ROOTS: &[LedgerRoot] = &[
    // In use.
    LedgerRoot {
        network: "mainnet",
        sha256: [
            0x65, 0x81, 0xb6, 0xc9, 0x82, 0xd9, 0x2c, 0xc4, 0x99, 0x52, 0xf9, 0x2e, 0xe0, 0x0c, 0xdc, 0xe8,
            0xc8, 0x33, 0x5c, 0x0a, 0x6e, 0x91, 0x8d, 0xcd, 0xc9, 0xee, 0x8d, 0xe2, 0xed, 0x8b, 0x98, 0x52,
        ],
    },
    // The spare, for the day the one above is lost or leaked.
    LedgerRoot {
        network: "mainnet",
        sha256: [
            0xee, 0xa4, 0x1e, 0x95, 0xee, 0x15, 0xb9, 0x3a, 0x0d, 0xaf, 0xf4, 0x7b, 0x1e, 0xd6, 0x63, 0x1a,
            0xa4, 0x9f, 0xa6, 0xd3, 0x0a, 0xc9, 0x62, 0x27, 0x23, 0x0b, 0x9a, 0x35, 0xad, 0x46, 0x08, 0x00,
        ],
    },
    // In use.
    LedgerRoot {
        network: "devnet",
        sha256: [
            0x5b, 0x63, 0xc8, 0x94, 0xd3, 0x1a, 0x21, 0x31, 0xba, 0x97, 0xfe, 0xfe, 0x8f, 0x20, 0xb3, 0xdb,
            0x14, 0x1c, 0x5b, 0x50, 0x7c, 0x25, 0x0c, 0x12, 0xbb, 0xc1, 0xe2, 0x77, 0x39, 0xa9, 0xa4, 0xab,
        ],
    },
];
