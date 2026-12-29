//! What a signer checks before a party's operational or quote key signs: the transaction
//! or message it is shown, the content the agent asked for, and the party's rules.

#![cfg_attr(test, allow(clippy::string_slice, reason = "a test that fails only stops the test"))]
#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]
#![forbid(unsafe_code)]

pub mod bytes;
pub mod ceremony;
pub mod content;
pub mod control;
pub mod found;
pub mod gate;
pub mod kind;
#[cfg(any(test, feature = "local"))]
pub mod local;
pub mod order;
pub mod owner_keys;
pub mod policy;
pub mod recompute;
pub mod record;
pub mod refusal;
pub mod request;
pub mod text;
pub mod topology;

pub use agent_control::{Network, PartyId};
pub use message_signing::PartyPublicKey;
