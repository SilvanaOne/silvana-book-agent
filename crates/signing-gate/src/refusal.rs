//! Why a request was refused: only the code leaves the signer, the reason goes to its log.

use std::fmt;

/// A refusal's code; the numbers are stable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RefusalCode {
    Malformed,
    Caller,
    Replay,
    PartyState,
    Paused,
    Content,
    Policy,
    Cap,
    Ceremony,
    Quote,
    Ticket,
    Unavailable,
    Internal,
}

impl RefusalCode {
    pub const ALL: [Self; 13] = [
        Self::Malformed,
        Self::Caller,
        Self::Replay,
        Self::PartyState,
        Self::Paused,
        Self::Content,
        Self::Policy,
        Self::Cap,
        Self::Ceremony,
        Self::Quote,
        Self::Ticket,
        Self::Unavailable,
        Self::Internal,
    ];

    pub fn as_u32(self) -> u32 {
        match self {
            Self::Malformed => 1,
            Self::Caller => 2,
            Self::Replay => 3,
            Self::PartyState => 4,
            Self::Paused => 5,
            Self::Content => 6,
            Self::Policy => 7,
            Self::Cap => 8,
            Self::Ceremony => 9,
            Self::Quote => 10,
            Self::Ticket => 11,
            Self::Unavailable => 12,
            Self::Internal => 13,
        }
    }

    pub fn from_u32(code: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_u32() == code)
    }

    pub fn code_name(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Caller => "caller",
            Self::Replay => "replay",
            Self::PartyState => "party_state",
            Self::Paused => "paused",
            Self::Content => "content",
            Self::Policy => "policy",
            Self::Cap => "cap",
            Self::Ceremony => "ceremony",
            Self::Quote => "quote",
            Self::Ticket => "ticket",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
        }
    }
}

/// A refusal with its reason, which is logged and never returned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Refusal {
    pub code: RefusalCode,
    pub reason: String,
}

impl Refusal {
    pub fn new(code: RefusalCode, reason: impl Into<String>) -> Self {
        Self {
            code,
            reason: reason.into(),
        }
    }
}

impl fmt::Display for Refusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "request refused (code {})", self.code.as_u32())
    }
}

impl std::error::Error for Refusal {}

/// A refusal of `code` with the error's reason.
pub fn refuse(code: RefusalCode) -> impl FnOnce(anyhow::Error) -> Refusal {
    move |e| Refusal::new(code, format!("{e:#}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codes_are_stable_and_distinct() {
        for code in RefusalCode::ALL {
            assert_eq!(RefusalCode::from_u32(code.as_u32()), Some(code));
        }
        assert_eq!(RefusalCode::from_u32(0), None);
        assert_eq!(RefusalCode::Malformed.as_u32(), 1);
        assert_eq!(RefusalCode::Internal.as_u32(), 13);
    }

    #[test]
    fn the_reason_never_shows() {
        let refusal = Refusal::new(RefusalCode::Policy, "daily cap for CC");
        assert_eq!(refusal.to_string(), "request refused (code 7)");
    }
}
