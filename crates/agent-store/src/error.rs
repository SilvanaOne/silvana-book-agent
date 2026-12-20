//! A store's refusals: only the code crosses a socket, the reason stays in the local log.

use std::fmt;

/// Why a store call failed; the numbers are stable.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum StoreCode {
    /// A scope, key, value or batch the store does not take.
    Malformed,
    /// The item is not in the state the call expected.
    Conflict,
    /// Another holder has the lease.
    LeaseHeld,
    /// The caller's lease was taken over, or never existed.
    LeaseLost,
    /// Over a size or count limit.
    TooLarge,
    /// The backend did not answer in time, or not at all.
    Unavailable,
    /// The backend answered with something it should not have.
    Internal,
    /// Nothing there that the caller needs, such as a party's config.
    NotFound,
    /// The store does not serve this scope to this caller.
    Denied,
    /// No token, or one the store does not accept.
    Unauthenticated,
}

impl StoreCode {
    pub const ALL: [Self; 10] = [
        Self::Malformed,
        Self::Conflict,
        Self::LeaseHeld,
        Self::LeaseLost,
        Self::TooLarge,
        Self::Unavailable,
        Self::Internal,
        Self::NotFound,
        Self::Denied,
        Self::Unauthenticated,
    ];

    pub fn as_u32(self) -> u32 {
        match self {
            Self::Malformed => 1,
            Self::Conflict => 2,
            Self::LeaseHeld => 3,
            Self::LeaseLost => 4,
            Self::TooLarge => 5,
            Self::Unavailable => 6,
            Self::Internal => 7,
            Self::NotFound => 8,
            Self::Denied => 9,
            Self::Unauthenticated => 10,
        }
    }

    pub fn from_u32(n: u32) -> Option<Self> {
        Self::ALL.into_iter().find(|c| c.as_u32() == n)
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Malformed => "malformed",
            Self::Conflict => "conflict",
            Self::LeaseHeld => "lease-held",
            Self::LeaseLost => "lease-lost",
            Self::TooLarge => "too-large",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal",
            Self::NotFound => "not-found",
            Self::Denied => "denied",
            Self::Unauthenticated => "unauthenticated",
        }
    }
}

impl fmt::Display for StoreCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A refusal: its code, and a reason for the local log only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StoreError {
    code: StoreCode,
    reason: String,
}

impl StoreError {
    pub fn new(code: StoreCode, reason: impl Into<String>) -> Self {
        Self { code, reason: reason.into() }
    }

    pub fn code(&self) -> StoreCode {
        self.code
    }

    pub fn reason(&self) -> &str {
        &self.reason
    }

    pub(crate) fn malformed(reason: impl Into<String>) -> Self {
        Self::new(StoreCode::Malformed, reason)
    }

    pub(crate) fn too_large(reason: impl Into<String>) -> Self {
        Self::new(StoreCode::TooLarge, reason)
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.code, self.reason)
    }
}

impl std::error::Error for StoreError {}

pub type Result<T> = std::result::Result<T, StoreError>;
