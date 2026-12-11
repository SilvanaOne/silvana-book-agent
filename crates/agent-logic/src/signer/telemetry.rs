//! Atomic per-intent signing telemetry split by key tier (root party key vs 1h session key).

use std::sync::atomic::{AtomicU64, Ordering};

/// Which cryptographic key performed a signature.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeyTier {
    /// Long-term party root key (local SealedPartyKey now, AWS KMS in Step 2).
    Party,
    /// Ephemeral in-memory 1-hour ML-DSA-65 session key (0 KMS calls).
    Session,
}

/// High-level signing intent category for CloudTrail / KMS reconciliation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SigningIntentKind {
    Transaction,
    FeeConsent,
    SessionCert,
    Jwt,
    Request,
    Order,
    Onboarding,
    Control,
    RawCli,
}

#[derive(Default)]
struct TierCounters {
    transaction: AtomicU64,
    fee_consent: AtomicU64,
    session_cert: AtomicU64,
    jwt: AtomicU64,
    request: AtomicU64,
    order: AtomicU64,
    onboarding: AtomicU64,
    control: AtomicU64,
    raw_cli: AtomicU64,
}

impl TierCounters {
    fn counter(&self, kind: SigningIntentKind) -> &AtomicU64 {
        match kind {
            SigningIntentKind::Transaction => &self.transaction,
            SigningIntentKind::FeeConsent => &self.fee_consent,
            SigningIntentKind::SessionCert => &self.session_cert,
            SigningIntentKind::Jwt => &self.jwt,
            SigningIntentKind::Request => &self.request,
            SigningIntentKind::Order => &self.order,
            SigningIntentKind::Onboarding => &self.onboarding,
            SigningIntentKind::Control => &self.control,
            SigningIntentKind::RawCli => &self.raw_cli,
        }
    }

    fn snapshot(&self) -> TierSnapshot {
        TierSnapshot {
            transaction: self.transaction.load(Ordering::Relaxed),
            fee_consent: self.fee_consent.load(Ordering::Relaxed),
            session_cert: self.session_cert.load(Ordering::Relaxed),
            jwt: self.jwt.load(Ordering::Relaxed),
            request: self.request.load(Ordering::Relaxed),
            order: self.order.load(Ordering::Relaxed),
            onboarding: self.onboarding.load(Ordering::Relaxed),
            control: self.control.load(Ordering::Relaxed),
            raw_cli: self.raw_cli.load(Ordering::Relaxed),
        }
    }

    #[cfg(test)]
    #[allow(dead_code)]
    fn reset(&self) {
        for kind in [
            SigningIntentKind::Transaction,
            SigningIntentKind::FeeConsent,
            SigningIntentKind::SessionCert,
            SigningIntentKind::Jwt,
            SigningIntentKind::Request,
            SigningIntentKind::Order,
            SigningIntentKind::Onboarding,
            SigningIntentKind::Control,
            SigningIntentKind::RawCli,
        ] {
            self.counter(kind).store(0, Ordering::Relaxed);
        }
    }
}

/// Snapshot of cumulative signing counts for one key tier.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct TierSnapshot {
    pub transaction: u64,
    pub fee_consent: u64,
    pub session_cert: u64,
    pub jwt: u64,
    pub request: u64,
    pub order: u64,
    pub onboarding: u64,
    pub control: u64,
    pub raw_cli: u64,
}

impl TierSnapshot {
    pub fn delta_since(self, earlier: Self) -> Self {
        Self {
            transaction: self.transaction.saturating_sub(earlier.transaction),
            fee_consent: self.fee_consent.saturating_sub(earlier.fee_consent),
            session_cert: self.session_cert.saturating_sub(earlier.session_cert),
            jwt: self.jwt.saturating_sub(earlier.jwt),
            request: self.request.saturating_sub(earlier.request),
            order: self.order.saturating_sub(earlier.order),
            onboarding: self.onboarding.saturating_sub(earlier.onboarding),
            control: self.control.saturating_sub(earlier.control),
            raw_cli: self.raw_cli.saturating_sub(earlier.raw_cli),
        }
    }
}

/// Combined party-key + session-key signing count snapshot.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SigningAuditSnapshot {
    pub party: TierSnapshot,
    pub session: TierSnapshot,
}

impl SigningAuditSnapshot {
    pub fn delta_since(self, earlier: Self) -> Self {
        Self {
            party: self.party.delta_since(earlier.party),
            session: self.session.delta_since(earlier.session),
        }
    }
}

static PARTY_COUNTERS: TierCounters = TierCounters {
    transaction: AtomicU64::new(0),
    fee_consent: AtomicU64::new(0),
    session_cert: AtomicU64::new(0),
    jwt: AtomicU64::new(0),
    request: AtomicU64::new(0),
    order: AtomicU64::new(0),
    onboarding: AtomicU64::new(0),
    control: AtomicU64::new(0),
    raw_cli: AtomicU64::new(0),
};

static SESSION_COUNTERS: TierCounters = TierCounters {
    transaction: AtomicU64::new(0),
    fee_consent: AtomicU64::new(0),
    session_cert: AtomicU64::new(0),
    jwt: AtomicU64::new(0),
    request: AtomicU64::new(0),
    order: AtomicU64::new(0),
    onboarding: AtomicU64::new(0),
    control: AtomicU64::new(0),
    raw_cli: AtomicU64::new(0),
};

/// Record one signature performed under `(tier, kind)`.
pub fn record_signing(tier: KeyTier, kind: SigningIntentKind) {
    let counters = match tier {
        KeyTier::Party => &PARTY_COUNTERS,
        KeyTier::Session => &SESSION_COUNTERS,
    };
    counters.counter(kind).fetch_add(1, Ordering::Relaxed);
}

/// Read the process-wide cumulative signing counters.
pub fn signing_audit_snapshot() -> SigningAuditSnapshot {
    SigningAuditSnapshot {
        party: PARTY_COUNTERS.snapshot(),
        session: SESSION_COUNTERS.snapshot(),
    }
}

/// Emit one structured `signing_audit` info log line for a window delta.
pub fn log_signing_audit(window: SigningAuditSnapshot, total: SigningAuditSnapshot) {
    tracing::info!(
        target: "signing_audit",
        party_tx = window.party.transaction,
        party_fee_consent = window.party.fee_consent,
        party_session_cert = window.party.session_cert,
        party_jwt = window.party.jwt,
        party_request = window.party.request,
        party_order = window.party.order,
        party_onboarding = window.party.onboarding,
        party_control = window.party.control,
        session_jwt = window.session.jwt,
        session_request = window.session.request,
        session_order = window.session.order,
        total_party_tx = total.party.transaction,
        total_party_fee_consent = total.party.fee_consent,
        total_party_session_cert = total.party.session_cert,
        total_session_jwt = total.session.jwt,
        total_session_request = total.session.request,
        total_session_order = total.session.order,
        "Hourly signing audit"
    );
}

/// Spawn a background task emitting one hourly `signing_audit` summary until `shutdown` fires.
pub fn spawn_hourly_signing_audit(shutdown: crate::shutdown::Shutdown) -> Option<tokio::task::JoinHandle<()>> {
    crate::supervise::try_spawn("signing-audit", async move {
        let mut last = signing_audit_snapshot();
        while !shutdown.sleep(std::time::Duration::from_secs(3600)).await {
            let now = signing_audit_snapshot();
            log_signing_audit(now.delta_since(last), now);
            last = now;
        }
    })
}

#[cfg(test)]
#[allow(dead_code)]
pub(crate) fn reset_signing_counters_for_tests() {
    PARTY_COUNTERS.reset();
    SESSION_COUNTERS.reset();
}
