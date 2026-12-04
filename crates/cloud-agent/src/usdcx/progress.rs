//! Progress of the bridge waits: what a command waits for, how long it has
//! waited out of its limit, and the links to follow it on Ethereum.
//!
//! A state line is printed when the state changes and otherwise once a
//! minute, so a long wait never looks stuck and never floods the terminal.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::time::Duration;

use tokio::time::Instant;

use super::chain::EthNetwork;

/// How often an unchanged state is printed again.
pub const HEARTBEAT: Duration = Duration::from_secs(60);

/// A span as the waits print it: `45s`, `3m`, `3m 20s`, `1h 02m`.
pub fn duration_text(d: Duration) -> String {
    let secs = d.as_secs();
    let hours = secs.checked_div(3600).unwrap_or(0);
    let minutes = secs
        .checked_rem(3600)
        .and_then(|r| r.checked_div(60))
        .unwrap_or(0);
    let seconds = secs.checked_rem(60).unwrap_or(0);
    match (hours, minutes, seconds) {
        (0, 0, s) => format!("{s}s"),
        (0, m, 0) => format!("{m}m"),
        (0, m, s) => format!("{m}m {s:02}s"),
        (h, m, _) => format!("{h}h {m:02}m"),
    }
}

/// Whether a state line is due at `now` (time since the wait began): the
/// first one, a changed state, or a heartbeat `every` after the last line.
pub fn line_due(
    last_print: Option<Duration>,
    now: Duration,
    changed: bool,
    every: Duration,
) -> bool {
    match last_print {
        None => true,
        Some(last) => changed || now.saturating_sub(last) >= every,
    }
}

/// `  … 3m 20s of 60m: <state>`.
pub fn state_line(elapsed: Duration, limit: Duration, state: &str) -> String {
    format!(
        "  … {} of {}: {state}",
        duration_text(elapsed),
        duration_text(limit)
    )
}

/// The state lines of one wait.
pub struct Progress {
    start: Instant,
    limit: Duration,
    every: Duration,
    last_print: Option<Duration>,
    last_state: Option<String>,
}

impl Progress {
    pub fn new(limit: Duration) -> Self {
        Self {
            start: Instant::now(),
            limit,
            every: HEARTBEAT,
            last_print: None,
            last_state: None,
        }
    }

    /// Time since the wait began.
    pub fn elapsed(&self) -> Duration {
        self.start.elapsed()
    }

    /// How often an unchanged state is printed again (a changed one is
    /// printed at once).
    pub fn set_every(&mut self, every: Duration) {
        self.every = every;
    }

    /// Prints `state` when it changed, else at most once per `every`.
    pub fn update(&mut self, state: &str) {
        let now = self.elapsed();
        let changed = self.last_state.as_deref() != Some(state);
        if line_due(self.last_print, now, changed, self.every) {
            agent_logic::out!("{}", state_line(now, self.limit, state));
            self.last_print = Some(now);
            self.last_state = Some(state.to_string());
        }
    }
}

/// An error as one short line for a state line; the Ethereum endpoint in
/// it is shown by its host only.
pub fn short_error(e: &anyhow::Error) -> String {
    let text = super::rpc::redact(&format!("{e:#}"));
    let one_line = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > 160 {
        format!("{}…", one_line.chars().take(160).collect::<String>())
    } else {
        one_line
    }
}

/// The explorer page of an Ethereum transaction.
pub fn tx_link(net: &EthNetwork, tx_hash: &str) -> String {
    format!("{}{}", net.explorer_tx, tx_hash.trim())
}

/// The explorer page of an address's token transfers: where a payout or a
/// deposit shows up.
pub fn address_link(net: &EthNetwork, address: &str) -> String {
    format!(
        "{}{}#tokentxns",
        net.explorer_tx.replace("/tx/", "/address/"),
        address.trim()
    )
}

#[cfg(test)]
mod tests {
    use super::super::chain::{MAINNET, TESTNET};
    use super::*;

    #[test]
    fn spans_read_like_a_clock() {
        assert_eq!(duration_text(Duration::ZERO), "0s");
        assert_eq!(duration_text(Duration::from_secs(45)), "45s");
        assert_eq!(duration_text(Duration::from_secs(60)), "1m");
        assert_eq!(duration_text(Duration::from_secs(200)), "3m 20s");
        assert_eq!(duration_text(Duration::from_secs(3600)), "1h 00m");
        assert_eq!(duration_text(Duration::from_secs(3725)), "1h 02m");
        assert_eq!(duration_text(Duration::from_millis(59_999)), "59s");
    }

    #[test]
    fn a_line_is_due_first_on_a_change_and_once_a_minute() {
        let s = Duration::from_secs;
        assert!(line_due(None, s(0), false, HEARTBEAT));
        // Unchanged: quiet until a minute has passed since the last line.
        assert!(!line_due(Some(s(0)), s(20), false, HEARTBEAT));
        assert!(!line_due(Some(s(0)), s(59), false, HEARTBEAT));
        assert!(line_due(Some(s(0)), s(60), false, HEARTBEAT));
        assert!(!line_due(Some(s(60)), s(100), false, HEARTBEAT));
        // A changed state is printed at once.
        assert!(line_due(Some(s(60)), s(61), true, HEARTBEAT));
        // A slower heartbeat: every 5 minutes, a change still at once.
        let five = s(300);
        assert!(!line_due(Some(s(60)), s(300), false, five));
        assert!(line_due(Some(s(60)), s(360), false, five));
        assert!(line_due(Some(s(60)), s(61), true, five));
    }

    #[test]
    fn state_lines_say_elapsed_of_limit() {
        assert_eq!(
            state_line(
                Duration::from_secs(200),
                Duration::from_secs(3600),
                "waiting for Digital Asset's confirmation"
            ),
            "  … 3m 20s of 1h 00m: waiting for Digital Asset's confirmation"
        );
        assert_eq!(
            state_line(Duration::from_secs(5), Duration::from_secs(2700), "x"),
            "  … 5s of 45m: x"
        );
    }

    #[test]
    fn links_follow_the_network() {
        let tx = "0xabababababababababababababababababababababababababababababababab";
        assert_eq!(
            tx_link(&MAINNET, tx),
            format!("https://etherscan.io/tx/{tx}")
        );
        assert_eq!(
            tx_link(&TESTNET, tx),
            format!("https://sepolia.etherscan.io/tx/{tx}")
        );
        let to = "0x1234567890abcdef1234567890abcdef12345678";
        assert_eq!(
            address_link(&MAINNET, to),
            format!("https://etherscan.io/address/{to}#tokentxns")
        );
        assert_eq!(
            address_link(&TESTNET, to),
            format!("https://sepolia.etherscan.io/address/{to}#tokentxns")
        );
    }
}
