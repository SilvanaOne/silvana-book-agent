//! The short names of operations, and the request and fee-consent kinds a party key signs.

use tx_verifier::OperationExpectation;

/// The survey's name for an operation.
pub fn operation_kind(expectation: &OperationExpectation) -> &'static str {
    match expectation {
        OperationExpectation::PayFee { .. } => "pay_fee",
        OperationExpectation::ProposeDvp { .. } => "propose_dvp",
        OperationExpectation::AcceptDvp { .. } => "accept_dvp",
        OperationExpectation::Allocate { .. } => "allocate",
        OperationExpectation::CancelDvpProposal { .. } => "cancel_dvp_proposal",
        OperationExpectation::RejectDvpProposal { .. } => "reject_dvp_proposal",
        OperationExpectation::TransferCc { .. } => "transfer_cc",
        OperationExpectation::PrepayTraffic { .. } => "prepay_traffic",
        OperationExpectation::RequestPreapproval { .. } => "request_preapproval",
        OperationExpectation::RequestRecurringPrepaid { .. } => "request_recurring_prepaid",
        OperationExpectation::RequestRecurringPayasyougo { .. } => "request_recurring_payasyougo",
        OperationExpectation::RequestUserService { .. } => "request_user_service",
        OperationExpectation::TransferCip56 { .. } => "transfer_cip56",
        OperationExpectation::AcceptCip56 { .. } => "accept_cip56",
        OperationExpectation::SplitCc { .. } => "split_cc",
        OperationExpectation::ExecuteMulticall { .. } => "execute_multicall",
        OperationExpectation::BatchPayCc { .. } => "batch_pay",
        OperationExpectation::LockHoldings { .. } => "lock_holdings",
        OperationExpectation::ProcessLockUnlockRequests { .. } => "process_lock_unlock_requests",
        OperationExpectation::ResizeLock { .. } => "resize_lock",
        OperationExpectation::TerminateLock { .. } => "terminate_lock",
        OperationExpectation::AtomicDvpSettle { .. } => "atomic_dvp_settle",
        OperationExpectation::IssueTickets { .. } => "issue_tickets",
        OperationExpectation::SplitHoldings { .. } => "split_holdings",
        OperationExpectation::CreateAtomicDvpVenue { .. } => "create_atomic_dvp_venue",
        OperationExpectation::UpdateVenueKey { .. } => "update_venue_key",
        OperationExpectation::RetireVenue { .. } => "retire_venue",
        OperationExpectation::CancelTickets { .. } => "cancel_tickets",
        OperationExpectation::UsdcxRequestAgreement { .. } => "usdcx_request_agreement",
        OperationExpectation::UsdcxMint { .. } => "usdcx_mint",
        OperationExpectation::UsdcxBurn { .. } => "usdcx_burn",
        OperationExpectation::UsdcxReclaimHolding { .. } => "usdcx_reclaim_holding",
        OperationExpectation::UsdcxUpdatePreApproval { .. } => "usdcx_update_pre_approval",
        OperationExpectation::UsdcxTerminateAgreement { .. } => "usdcx_terminate_agreement",
    }
}

/// The requests the agent signs, by their `msg_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestKind {
    PrepareTransaction,
    PrepareAtomicTransaction,
    ExecuteTransaction,
    ExecuteTransactionV2,
    PreparePayFee,
    ExecutePayFee,
    RegisterAgent,
    GetOnboardingStatus,
    SubmitOnboardingSignature,
    RegisterCompositeAgent,
    SubmitCompositeOnboardingSignatures,
    GetPartyTopologyState,
    PrepareKeyRotation,
    ExecuteKeyRotation,
    PrepareHostingUpdate,
    SubmitHostingProposal,
    ExportHostingAcs,
}

impl RequestKind {
    pub const ALL: [Self; 17] = [
        Self::PrepareTransaction,
        Self::PrepareAtomicTransaction,
        Self::ExecuteTransaction,
        Self::ExecuteTransactionV2,
        Self::PreparePayFee,
        Self::ExecutePayFee,
        Self::RegisterAgent,
        Self::GetOnboardingStatus,
        Self::SubmitOnboardingSignature,
        Self::RegisterCompositeAgent,
        Self::SubmitCompositeOnboardingSignatures,
        Self::GetPartyTopologyState,
        Self::PrepareKeyRotation,
        Self::ExecuteKeyRotation,
        Self::PrepareHostingUpdate,
        Self::SubmitHostingProposal,
        Self::ExportHostingAcs,
    ];

    pub fn msg_type(self) -> &'static str {
        match self {
            Self::PrepareTransaction => "PrepareTransactionRequest",
            Self::PrepareAtomicTransaction => "PrepareAtomicTransactionRequest",
            Self::ExecuteTransaction => "ExecuteTransactionRequest",
            Self::ExecuteTransactionV2 => "ExecuteTransactionRequestV2",
            Self::PreparePayFee => "PreparePayFeeRequest",
            Self::ExecutePayFee => "ExecutePayFeeRequest",
            Self::RegisterAgent => "RegisterAgent",
            Self::GetOnboardingStatus => "GetOnboardingStatus",
            Self::SubmitOnboardingSignature => "SubmitOnboardingSignature",
            Self::RegisterCompositeAgent => "RegisterCompositeAgentRequest",
            Self::SubmitCompositeOnboardingSignatures => "SubmitCompositeOnboardingSignaturesRequest",
            Self::GetPartyTopologyState => "GetPartyTopologyStateRequest",
            Self::PrepareKeyRotation => "PrepareKeyRotationRequest",
            Self::ExecuteKeyRotation => "ExecuteKeyRotationRequest",
            Self::PrepareHostingUpdate => "PrepareHostingUpdateRequest",
            Self::SubmitHostingProposal => "SubmitHostingProposalRequest",
            Self::ExportHostingAcs => "ExportHostingAcsRequest",
        }
    }

    /// The kind named by the first line of `canonical`, if the agent sends it.
    pub fn of(canonical: &[u8]) -> Option<Self> {
        let kind = msg_type_of(canonical)?;
        Self::ALL
            .into_iter()
            .find(|k| k.msg_type().as_bytes() == kind)
    }

    /// True for onboarding RPCs that must always be signed by the party key (never a session key).
    pub fn is_onboarding(self) -> bool {
        matches!(
            self,
            Self::RegisterAgent
                | Self::GetOnboardingStatus
                | Self::SubmitOnboardingSignature
                | Self::RegisterCompositeAgent
                | Self::SubmitCompositeOnboardingSignatures
        )
    }
}

/// The fee authorizations the agent signs, by their `msg_type`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeeConsentKind {
    Transaction,
    PayFee,
}

impl FeeConsentKind {
    pub fn msg_type(self) -> &'static str {
        match self {
            Self::Transaction => "TxFeesAuthorization",
            Self::PayFee => "PayFeeAuthorization",
        }
    }

    /// The kind a `msg_type` names.
    pub fn parse(msg_type: &str) -> Option<Self> {
        [Self::Transaction, Self::PayFee]
            .into_iter()
            .find(|k| k.msg_type() == msg_type)
    }

    /// The kind named by the first line of `canonical`, if the agent signs it.
    pub fn of(canonical: &[u8]) -> Option<Self> {
        let kind = msg_type_of(canonical)?;
        [Self::Transaction, Self::PayFee]
            .into_iter()
            .find(|k| k.msg_type().as_bytes() == kind)
    }
}

/// The value of a leading `msg_type=<kind>\n` line.
fn msg_type_of(canonical: &[u8]) -> Option<&[u8]> {
    let rest = canonical.strip_prefix(b"msg_type=")?;
    let end = rest.iter().position(|b| *b == b'\n')?;
    rest.get(..end)
}
