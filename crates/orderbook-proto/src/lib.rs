//! Protobuf definitions and gRPC clients for Silvana Orderbook, Settlement, and Pricing services
//!
//! This crate provides Rust client interfaces for:
//! - OrderbookService: Market data, order management, and orderbook subscriptions
//! - SettlementService: DVP settlement coordination and streaming
//! - PricingService: Real-time price feeds and market data aggregation

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use once_cell::sync::Lazy;
use prost_reflect::DescriptorPool;

/// Orderbook service protobuf definitions
pub mod orderbook {
    tonic::include_proto!("silvana.orderbook.v1");

    /// File descriptor set for orderbook service
    pub const FILE_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("orderbook_descriptor");
}

/// Settlement service protobuf definitions
pub mod settlement {
    tonic::include_proto!("silvana.settlement.v1");

    /// File descriptor set for settlement service
    pub const FILE_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("settlement_descriptor");
}

/// Pricing service protobuf definitions
pub mod pricing {
    tonic::include_proto!("silvana.pricing.v1");

    /// File descriptor set for pricing service
    pub const FILE_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("pricing_descriptor");
}

// silvana.ledger.v1's bridge.proto cross-imports silvana.rfqv2.v1 (rev 3: the
// shared tunnel carries the atomic RPCs), so both packages are compiled in ONE
// unit and prost emits relative super::…::rfqv2::v1 paths — hence this nested
// module tree mirroring the proto package hierarchy. The public `ledger` /
// `rfqv2` alias modules below preserve the crate's existing API.
// prost's generated oneofs keep large variants unboxed.
#[allow(clippy::large_enum_variant)]
mod proto_gen {
    pub mod silvana {
        pub mod ledger {
            pub mod v1 {
                tonic::include_proto!("silvana.ledger.v1");
            }
        }
        pub mod rfqv2 {
            pub mod v1 {
                tonic::include_proto!("silvana.rfqv2.v1");
            }
        }
    }
}

impl message_signing::AsCanonicalFee for proto_gen::silvana::ledger::v1::Fee {
    fn entry_type(&self) -> &str { &self.entry_type }
    fn description(&self) -> &str { &self.description }
    fn amount_cc(&self) -> &str { &self.amount_cc }
}

/// DApp Provider service (CIP-0103) protobuf definitions
pub mod ledger {
    pub use crate::proto_gen::silvana::ledger::v1::*;

    /// File descriptor set for DApp Provider service (merged set: contains
    /// both silvana.ledger.v1 and silvana.rfqv2.v1)
    pub const FILE_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("ledger_descriptor");
}

/// RFQ V2 (AtomicDVP) protobuf definitions — self-contained parallel stack
pub mod rfqv2 {
    pub use crate::proto_gen::silvana::rfqv2::v1::*;

    /// File descriptor set for RFQ V2 services (merged set: contains both
    /// silvana.ledger.v1 and silvana.rfqv2.v1)
    pub const FILE_DESCRIPTOR_SET: &[u8] = tonic::include_file_descriptor_set!("ledger_descriptor");
}

/// Operational signer: the remote side that holds a party's operational and quote keys.
pub mod signer {
    tonic::include_proto!("silvana.signer.v1");
}

/// Descriptor pool for orderbook service reflection
#[cfg_attr(not(test), expect(clippy::unwrap_used, reason = "compile-time embedded descriptor; no runtime callers"))]
pub static ORDERBOOK_DESCRIPTOR_POOL: Lazy<DescriptorPool> =
    Lazy::new(|| DescriptorPool::decode(orderbook::FILE_DESCRIPTOR_SET).unwrap());

/// Descriptor pool for settlement service reflection
#[cfg_attr(not(test), expect(clippy::unwrap_used, reason = "compile-time embedded descriptor; no runtime callers"))]
pub static SETTLEMENT_DESCRIPTOR_POOL: Lazy<DescriptorPool> =
    Lazy::new(|| DescriptorPool::decode(settlement::FILE_DESCRIPTOR_SET).unwrap());

/// Descriptor pool for pricing service reflection
#[cfg_attr(not(test), expect(clippy::unwrap_used, reason = "compile-time embedded descriptor; no runtime callers"))]
pub static PRICING_DESCRIPTOR_POOL: Lazy<DescriptorPool> =
    Lazy::new(|| DescriptorPool::decode(pricing::FILE_DESCRIPTOR_SET).unwrap());

/// Descriptor pool for ledger gateway service reflection
#[cfg_attr(not(test), expect(clippy::unwrap_used, reason = "compile-time embedded descriptor; no runtime callers"))]
pub static LEDGER_DESCRIPTOR_POOL: Lazy<DescriptorPool> =
    Lazy::new(|| DescriptorPool::decode(ledger::FILE_DESCRIPTOR_SET).unwrap());

/// Descriptor pool for RFQ V2 service reflection
#[cfg_attr(not(test), expect(clippy::unwrap_used, reason = "compile-time embedded descriptor; no runtime callers"))]
pub static RFQV2_DESCRIPTOR_POOL: Lazy<DescriptorPool> =
    Lazy::new(|| DescriptorPool::decode(rfqv2::FILE_DESCRIPTOR_SET).unwrap());

// Re-export commonly used types for convenience
pub use orderbook::{
    orderbook_service_client::OrderbookServiceClient,
    agent_session_service_client::AgentSessionServiceClient,
    AgentSessionCredential,
    OpenSessionRequest, OpenSessionResponse,
    RevokeSessionRequest, RevokeSessionResponse,
    GetMarketsRequest, GetMarketsResponse,
    GetInstrumentsRequest, GetInstrumentsResponse,
    GetOrderbookDepthRequest, GetOrderbookDepthResponse,
    GetOrdersRequest, GetOrdersResponse,
    SubmitOrderRequest, SubmitOrderResponse,
    CancelOrderRequest, CancelOrderResponse,
    SubscribeOrderbookRequest, OrderbookUpdate,
    SubscribeOrdersRequest, OrderUpdate,
    SubscribeSettlementsRequest, SettlementUpdate,
    CreatePartyRequest, CreatePartyResponse, Party,
    UpdatePartyRequest, UpdatePartyResponse,
    GetPartyRequest, GetPartyResponse,
    CreateInstrumentRequest, CreateInstrumentResponse,
    CreateMarketRequest, CreateMarketResponse,
    // Auth via gRPC metadata: authorization: Bearer <token>
    Market, Instrument, Order, OrderType, OrderStatus, MarketType,
};

pub use settlement::{
    settlement_service_client::SettlementServiceClient,
    GetPendingProposalsRequest, GetPendingProposalsResponse,
    GetSettlementStatusRequest, GetSettlementStatusResponse,
    CantonToServerMessage, ServerToCantonMessage,
    CantonNodeAuth, SettlementProposalMessage, PreconfirmationRequest, PreconfirmationDecision,
    SettlementStage, PreconfirmationResponse, PartyRole,
    // Preconfirmation and settlement status
    SubmitPreconfirmationRequest, NextAction, DvpStepStatus, DvpStepStatusEnum,
    // Disclosed contracts for cross-party settlement
    DisclosedContractMessage, SaveDisclosedContractRequest, SaveDisclosedContractResponse,
    GetDisclosedContractsRequest, GetDisclosedContractsResponse,
    // Record completed settlements
    RecordSettlementRequest, RecordSettlementResponse,
    // Transaction and settlement event recording
    RecordTransactionRequest, RecordTransactionResponse,
    RecordSettlementEventRequest, RecordSettlementEventResponse,
    // Auth for external parties via gRPC metadata: authorization: Bearer <token>
    TransactionType, TransactionResult, SenderType,
    SettlementEventType, SettlementEventResult, RecordedByRole,
    // Get settlement proposal by ID
    GetSettlementProposalByIdRequest, GetSettlementProposalByIdResponse,
};

pub use pricing::{
    pricing_service_client::PricingServiceClient,
    GetPriceRequest, GetPriceResponse,
    GetPricesRequest, GetPricesResponse,
    Price,
};

pub use ledger::{
    d_app_provider_service_client::DAppProviderServiceClient,
    GetActiveContractsRequest, GetActiveContractsResponse, ActiveContractInfo,
    GetBalancesRequest, GetBalancesResponse, TokenBalance,
    GetPreapprovalsRequest, GetPreapprovalsResponse, PreapprovalInfo,
    GetDsoRatesRequest, GetDsoRatesResponse,
    GetSettlementContractsRequest, GetSettlementContractsResponse, DiscoveredContract,
    GetServiceInfoRequest, GetServiceInfoResponse,
    PrepareTransactionRequest, PrepareTransactionResponse,
    ExecuteTransactionRequest, ExecuteTransactionResponse,
    TransactionOperation, TransactionStatus, TrafficEstimate,
    ProviderError, ProviderErrorCode,
    PayFeeParams, ProposeDvpParams, AcceptDvpParams, AllocateParams,
    TransferCcParams, RequestPreapprovalParams,
    RequestRecurringPrepaidParams, RequestRecurringPayasyougoParams,
    RequestUserServiceParams,
    // Onboarding & key specs
    PartyKeySpec,
    OnboardingStatus,
    GetAgentConfigRequest, GetAgentConfigResponse,
    RegisterAgentRequest, RegisterAgentResponse,
    GetOnboardingStatusRequest, GetOnboardingStatusResponse,
    SubmitOnboardingSignatureRequest, SubmitOnboardingSignatureResponse,
};

pub use rfqv2::{
    rfq_v2_service_client::RfqV2ServiceClient,
    atomic_rfq_service_client::AtomicRfqServiceClient,
    atomic_dvp_provider_service_client::AtomicDvpProviderServiceClient,
    // Envelope
    AtomicDisclosedContract, AtomicAcsContract, AtomicQuote, AtomicQuoteEnvelope,
    // User-facing
    RequestQuotesV2Request, RequestQuotesV2Response, AtomicQuoteInfo, AtomicRejectInfo,
    AcceptQuoteAtomicRequest, AcceptQuoteAtomicResponse,
    GetAtomicLiquidityProvidersRequest, GetAtomicLiquidityProvidersResponse, AtomicLpInfo,
    GetAtomicRfqAuditLogRequest, GetAtomicRfqAuditLogResponse, AtomicRfqAuditEntry,
    // LP stream
    AtomicHandshake, AtomicHandshakeAck, AtomicHeartbeat,
    AtomicRfqRequest, AtomicRfqQuote, AtomicRfqReject,
    RfqConfirmRequest, RfqConfirmReject, RfqConfirmRejectReason,
    AtomicServerToLp, AtomicLpToServer,
    // Ledger ops
    AtomicFeeSpec, AtomicMessageSignature, Fee, AtomicDvpSettleParams,
    IssueTicketsParams, SplitSpec, SplitHoldingsParams, CreateAtomicDvpVenueParams,
    UpdateVenueKeyParams, CancelTicketsParams,
    PrepareAtomicTransactionRequest, PrepareAtomicTransactionResponse,
    ExecuteAtomicTransactionRequest, ExecuteAtomicTransactionResponse,
    GetAtomicContractsRequest, GetAtomicContractsResponse,
};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_orderbook_descriptor_pool() {
        // Verify orderbook descriptor pool is accessible
        let pool = &*ORDERBOOK_DESCRIPTOR_POOL;

        // Find a known message in the pool
        let market_descriptor = pool
            .get_message_by_name("silvana.orderbook.v1.Market")
            .expect("Should find Market message");

        assert_eq!(market_descriptor.full_name(), "silvana.orderbook.v1.Market");
    }

    #[test]
    fn test_settlement_descriptor_pool() {
        // Verify settlement descriptor pool is accessible
        let pool = &*SETTLEMENT_DESCRIPTOR_POOL;

        // Find a known message in the pool
        let proposal_descriptor = pool
            .get_message_by_name("silvana.settlement.v1.SettlementProposalMessage")
            .expect("Should find SettlementProposalMessage");

        assert_eq!(proposal_descriptor.full_name(), "silvana.settlement.v1.SettlementProposalMessage");
    }

    #[test]
    fn all_descriptor_pools_decode() {
        for (pool, message) in [
            (&*ORDERBOOK_DESCRIPTOR_POOL, "silvana.orderbook.v1.Market"),
            (&*SETTLEMENT_DESCRIPTOR_POOL, "silvana.settlement.v1.SettlementProposalMessage"),
            (&*PRICING_DESCRIPTOR_POOL, "silvana.pricing.v1.Price"),
            (&*LEDGER_DESCRIPTOR_POOL, "silvana.ledger.v1.Fee"),
            (&*RFQV2_DESCRIPTOR_POOL, "silvana.rfqv2.v1.AtomicQuote"),
        ] {
            assert!(pool.get_message_by_name(message).is_some(), "{message}");
        }
    }

    #[test]
    fn test_file_descriptor_sets() {
        assert!(!orderbook::FILE_DESCRIPTOR_SET.is_empty());
        assert!(!settlement::FILE_DESCRIPTOR_SET.is_empty());

        println!("Orderbook descriptor set: {} bytes", orderbook::FILE_DESCRIPTOR_SET.len());
        println!("Settlement descriptor set: {} bytes", settlement::FILE_DESCRIPTOR_SET.len());
    }
}
