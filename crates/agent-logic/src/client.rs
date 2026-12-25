//! gRPC client wrapper for orderbook and pricing services
//!
//! Provides a unified interface for interacting with the orderbook gRPC service,
//! including authentication, price fetching, order submission, cancellation,
//! and settlement streaming.

use anyhow::{Context, Result, anyhow};
use indexmap::IndexMap;
use orderbook_proto::{
    orderbook::{
        AcceptQuoteRequest, AcceptQuoteResponse, CancelOrderRequest, CancelOrderResponse,
        GetInstrumentsRequest, GetMarketsRequest, GetMinOrderValueRequest,
        GetMinOrderValueResponse, GetOrderbookDepthRequest, GetOrdersRequest, GetRoundsDataRequest,
        GetRoundsDataResponse, GetSettlementProposalRequest, GetSettlementProposalResponse,
        GetSettlementProposalsRequest, GetSettlementsRequest, Instrument,
        Market, Order, OrderStatus, OrderType, OrderbookDepth, RequestQuotesRequest,
        RequestQuotesResponse, Settlement, SettlementProposal,
        SettlementStatus, SettlementUpdate, SubmitOrderRequest, SubmitOrderResponse,
        SubscribeSettlementsRequest, TimeInForce, orderbook_service_client::OrderbookServiceClient,
    },
    pricing::{GetPriceRequest, GetPriceResponse, pricing_service_client::PricingServiceClient},
    rfqv2::{
        AcceptQuoteAtomicRequest, AcceptQuoteAtomicResponse, AtomicLpInfo,
        GetAtomicLiquidityProvidersRequest, RequestQuotesV2Request, RequestQuotesV2Response,
        RfqConfirmRejectReason, rfq_v2_service_client::RfqV2ServiceClient,
    },
};
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio_stream::Stream;
use tonic::Request;
use tonic::transport::Channel;
use tracing::debug;

use crate::config::BaseConfig;
use crate::signer::{AgentSigner, JwtRequest};
use crate::transport::{self, ChannelOpts};
use crate::{clock, sync};

/// Per-RPC deadline on the orderbook and pricing channels.
pub(crate) const RPC_TIMEOUT: Duration = transport::RPC_TIMEOUT;

const MAX_DECODING_MESSAGE_SIZE: usize = 16 * 1024 * 1024;

/// Most pages one `get_instruments` listing fetches.
const MAX_INSTRUMENT_PAGES: usize = 100;
/// Most pages one `get_markets` listing fetches.
const MAX_MARKET_PAGES: usize = 10;
/// Most pages one `get_pending_proposals` listing fetches.
const MAX_PROPOSAL_PAGES: usize = 200;
/// Most pages one `get_settlements` listing fetches.
const MAX_SETTLEMENT_PAGES: usize = 100;

/// External account authentication data
#[derive(Clone)]
struct ExternalAuthData {
    party_id: String,
    public_key_hex: String,
    signer: AgentSigner,
    role: String,
    ttl_secs: u64,
    node_name: String,
    /// RFQ V2 analytics branch stamped into every minted token (VA13);
    /// None = the server default ("main").
    venue_branch: Option<String>,
}

/// Unified client for orderbook and pricing services
pub struct OrderbookClient {
    pricing_client: PricingServiceClient<
        tonic::service::interceptor::InterceptedService<Channel, AuthInterceptor>,
    >,
    orderbook_client: OrderbookServiceClient<
        tonic::service::interceptor::InterceptedService<Channel, AuthInterceptor>,
    >,
    /// RFQ V2 (AtomicDVP) user-facing service — same channel/auth as v1
    rfqv2_client: RfqV2ServiceClient<
        tonic::service::interceptor::InterceptedService<Channel, AuthInterceptor>,
    >,
    // Raw client for streaming (interceptors don't work well with streaming)
    raw_orderbook_client: OrderbookServiceClient<Channel>,
    auth_data: ExternalAuthData,
    /// Bound on each call, including the channel's reconnect wait.
    deadline: Duration,
}

impl OrderbookClient {
    /// Create a new orderbook client with external account authentication
    pub async fn new(config: &BaseConfig) -> Result<Self> {
        Box::pin(crate::signer::SessionManager::ensure_for_config(config, None, None)).await?;
        let channel = Self::create_channel(&config.orderbook_grpc_url, ChannelOpts::default()).await?;
        Self::with_channel(channel, config)
    }

    /// Client whose channel connects on first use, so tests need no server.
    #[cfg(test)]
    pub(crate) fn lazy_for_tests(config: &BaseConfig) -> Result<Self> {
        let endpoint = Channel::from_shared(config.orderbook_grpc_url.clone())
            .context("Invalid gRPC URL")?
            .timeout(Duration::from_secs(5))
            .connect_timeout(Duration::from_secs(2));
        Self::with_channel(endpoint.connect_lazy(), config)
    }

    /// Build the service clients over a channel.
    fn with_channel(channel: Channel, config: &BaseConfig) -> Result<Self> {
        // Generate initial JWT for interceptor
        let signer = config.signer()?;
        let (jwt, minted_head) = signer.sign_jwt_with_head(&JwtRequest {
            sub: &config.party_id,
            role: &config.role,
            ttl_secs: config.token_ttl_secs,
            node_name: Some(config.node_name.as_str()),
            venue_branch: config.venue_branch.as_deref(),
        })?;

        let now = clock::now_secs();
        let initial_iat = crate::auth::extract_iat_from_jwt(&jwt).unwrap_or(now);
        let initial_exp =
            crate::auth::extract_exp_from_jwt(&jwt).unwrap_or_else(|| now.saturating_add(config.token_ttl_secs));
        let initial_sid = crate::signer::active_session_for(&signer.public_key())
            .map(|s| s.session_id().to_string());
        let token_arc = Arc::new(RwLock::new(jwt));
        let minted_head = Arc::new(RwLock::new(minted_head));
        let minted_sid = Arc::new(RwLock::new(initial_sid));
        let minted_iat = Arc::new(RwLock::new(initial_iat));
        let expires_at = Arc::new(RwLock::new(initial_exp));

        let auth_data = ExternalAuthData {
            party_id: config.party_id.clone(),
            public_key_hex: config.public_key_hex.clone(),
            signer,
            role: config.role.clone(),
            ttl_secs: config.token_ttl_secs,
            node_name: config.node_name.clone(),
            venue_branch: config.venue_branch.clone(),
        };

        let auth_interceptor = AuthInterceptor {
            token: token_arc.clone(),
            minted_iat,
            expires_at: expires_at.clone(),
            minted_head,
            minted_sid,
            auth_data: auth_data.clone(),
        };

        let pricing_client =
            PricingServiceClient::with_interceptor(channel.clone(), auth_interceptor.clone())
                .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE);

        let orderbook_client =
            OrderbookServiceClient::with_interceptor(channel.clone(), auth_interceptor.clone())
                .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE);

        let rfqv2_client = RfqV2ServiceClient::with_interceptor(channel.clone(), auth_interceptor)
            .max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE);

        let raw_orderbook_client =
            OrderbookServiceClient::new(channel).max_decoding_message_size(MAX_DECODING_MESSAGE_SIZE);

        Ok(Self {
            pricing_client,
            orderbook_client,
            rfqv2_client,
            raw_orderbook_client,
            auth_data,
            deadline: RPC_TIMEOUT,
        })
    }

    /// Create the gRPC channel (TLS for `https`), bounded as a whole by `opts`.
    async fn create_channel(grpc_url: &str, opts: ChannelOpts) -> Result<Channel> {
        transport::connect_channel(grpc_url, opts).await
    }

    /// Get current price for a market
    pub async fn get_price(&mut self, market_id: &str) -> Result<GetPriceResponse> {
        let req = GetPriceRequest {
            market_id: market_id.to_string(),
            source: None,
        };
        let client = self.pricing_client.clone();
        let response = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.get_price(Request::new(r)).await }
        })
        .await
        .map_err(|e| anyhow::anyhow!("get_price failed: {}", e.message()))?;

        Ok(response.into_inner())
    }

    /// Get all active markets (includes tick_size)
    pub async fn get_markets(&mut self) -> Result<Vec<Market>> {
        // The server defaults to 50 per page and caps a request at 1000
        let client = self.orderbook_client.clone();
        let signer = self.auth_data.signer.clone();
        let deadline = self.deadline;
        collect_pages("get_markets", MAX_MARKET_PAGES, move |offset| {
            let client = client.clone();
            let signer = signer.clone();
            async move {
                let req = GetMarketsRequest {
                    market_type: None,
                    base_instrument: None,
                    quote_instrument: None,
                    active_only: Some(true),
                    limit: Some(1000),
                    offset: Some(offset),
                };
                let response = within_retry(deadline, &signer, || {
                    let mut c = client.clone();
                    let r = req.clone();
                    async move { c.get_markets(Request::new(r)).await }
                })
                .await
                .map_err(|e| anyhow::anyhow!("get_markets failed: {}", e.message()))?
                .into_inner();
                Ok(Page { total: response.total, ends: false, items: response.markets })
            }
        })
        .await
    }

    /// Get all instruments (includes registry for DVP term verification).
    ///
    /// Canton Coin is identified on the client by `instrument_type == "token"`;
    /// its `instrument_id` drives the CC → Amulet translation in
    /// `BaseConfig::resolve_instrument`, its `registry` is the DSO party.
    pub async fn get_instruments(&mut self) -> Result<Vec<Instrument>> {
        // The server defaults to 50 per page and caps a request at 1000, so
        // page until `total` is covered rather than silently truncating.
        let client = self.orderbook_client.clone();
        let signer = self.auth_data.signer.clone();
        let deadline = self.deadline;
        collect_pages("get_instruments", MAX_INSTRUMENT_PAGES, move |offset| {
            let client = client.clone();
            let signer = signer.clone();
            async move {
                let req = GetInstrumentsRequest {
                    instrument_type: None,
                    limit: Some(1000),
                    offset: Some(offset),
                };
                let response = within_retry(deadline, &signer, || {
                    let mut c = client.clone();
                    let r = req.clone();
                    async move { c.get_instruments(Request::new(r)).await }
                })
                .await
                .map_err(|e| anyhow::anyhow!("get_instruments failed: {}", e.message()))?
                .into_inner();
                Ok(Page { total: response.total, ends: false, items: response.instruments })
            }
        })
        .await
    }

    /// Submit a new order with pre-computed signature fields
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_order(
        &mut self,
        market_id: &str,
        order_type: OrderType,
        price: String,
        quantity: String,
        trader_order_ref: Option<String>,
        signature: Option<String>,
        signed_data: Vec<u8>,
        nonce: u64,
    ) -> Result<SubmitOrderResponse> {
        self.submit_order_tif(
            market_id,
            order_type,
            price,
            quantity,
            trader_order_ref,
            signature,
            signed_data,
            nonce,
            TimeInForce::Gtc,
            None,
        )
        .await
    }

    /// [`Self::submit_order`] with a time in force; `expires_at` is for GTD.
    /// The time in force is not part of the signed order.
    #[allow(clippy::too_many_arguments)]
    pub async fn submit_order_tif(
        &mut self,
        market_id: &str,
        order_type: OrderType,
        price: String,
        quantity: String,
        trader_order_ref: Option<String>,
        signature: Option<String>,
        signed_data: Vec<u8>,
        nonce: u64,
        time_in_force: TimeInForce,
        expires_at: Option<prost_types::Timestamp>,
    ) -> Result<SubmitOrderResponse> {
        let req = SubmitOrderRequest {
            market_id: market_id.to_string(),
            order_type: order_type as i32,
            price,
            quantity,
            time_in_force: time_in_force as i32,
            expires_at,
            trader_order_ref,
            credentials: None,
            requirements: None,
            metadata: None,
            signature,
            signed_data,
            nonce,
            // LP resting orders must fill retail flow: opt out of the LP-only
            // counterparty filter (retail orders default it to true).
            only_liquidity_providers: Some(false),
            liquidity_provider_name: None,
            fee_tokens: Vec::new(),
        };

        let client = self.orderbook_client.clone();
        let response = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.submit_order(Request::new(r)).await }
        })
        .await
        .map_err(submit_order_error)?;

        Ok(response.into_inner())
    }

    /// Aggregated book levels; `only_liquidity_providers` keeps just LP orders.
    pub async fn get_orderbook_depth(
        &mut self,
        market_id: &str,
        depth: u32,
        only_liquidity_providers: bool,
    ) -> Result<OrderbookDepth> {
        let req = GetOrderbookDepthRequest {
            market_id: market_id.to_string(),
            depth: Some(depth),
            only_liquidity_providers: Some(only_liquidity_providers),
        };
        let client = self.orderbook_client.clone();
        let inner = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.get_orderbook_depth(Request::new(r)).await }
        })
        .await
        .map_err(|e| anyhow::anyhow!("get_orderbook_depth failed: {}", e.message()))?
        .into_inner();
        if !inner.success {
            anyhow::bail!("get_orderbook_depth failed: {}", inner.message);
        }
        Ok(inner.orderbook.unwrap_or_default())
    }

    /// Minimum order value, and the base quantity that clears it at `price`.
    pub async fn get_min_order_value(
        &mut self,
        market_id: &str,
        price: Option<String>,
    ) -> Result<GetMinOrderValueResponse> {
        let req = GetMinOrderValueRequest {
            market_id: Some(market_id.to_string()),
            price,
        };
        let client = self.orderbook_client.clone();
        let inner = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.get_min_order_value(Request::new(r)).await }
        })
        .await
        .map_err(|e| anyhow::anyhow!("get_min_order_value failed: {}", e.message()))?
        .into_inner();
        if !inner.success {
            anyhow::bail!("get_min_order_value failed: {}", inner.message);
        }
        Ok(inner)
    }

    /// Own completed settlements, paged; `from_time` bounds the listing.
    pub async fn get_settlements(
        &mut self,
        market_id: Option<&str>,
        from_time: Option<prost_types::Timestamp>,
    ) -> Result<Vec<Settlement>> {
        const PAGE_SIZE: u32 = 100;
        let client = self.orderbook_client.clone();
        let signer = self.auth_data.signer.clone();
        let deadline = self.deadline;
        let market_id = market_id.map(str::to_string);
        collect_pages("get_settlements", MAX_SETTLEMENT_PAGES, move |offset| {
            let client = client.clone();
            let signer = signer.clone();
            let (market_id, from_time) = (market_id.clone(), from_time);
            async move {
                let req = GetSettlementsRequest {
                    market_id,
                    from_time,
                    to_time: None,
                    limit: Some(PAGE_SIZE),
                    offset: Some(offset),
                };
                let inner = within_retry(deadline, &signer, || {
                    let mut c = client.clone();
                    let r = req.clone();
                    async move { c.get_settlements(Request::new(r)).await }
                })
                .await
                .map_err(|e| anyhow::anyhow!("get_settlements failed: {}", e.message()))?
                .into_inner();
                let short = u32::try_from(inner.settlements.len()).is_ok_and(|n| n < PAGE_SIZE);
                Ok(Page { total: inner.total, ends: short, items: inner.settlements })
            }
        })
        .await
    }

    /// Cancel an existing order
    pub async fn cancel_order(&mut self, order_id: u64) -> Result<CancelOrderResponse> {
        let req = CancelOrderRequest { order_id };
        let client = self.orderbook_client.clone();
        let response = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req;
            async move { c.cancel_order(Request::new(r)).await }
        })
        .await
        .map_err(|e| anyhow::anyhow!("Cancel order failed: {}", e.message()))?;

        Ok(response.into_inner())
    }

    /// Get live orders for a market (Active + Partial)
    pub async fn get_active_orders(&mut self, market_id: &str) -> Result<Vec<Order>> {
        let mut pages = Vec::new();
        let client = self.orderbook_client.clone();

        for status in [OrderStatus::Active, OrderStatus::Partial] {
            let req = GetOrdersRequest {
                market_id: Some(market_id.to_string()),
                status: Some(status as i32),
                order_type: None,
                limit: None,
                offset: None,
                liquidity_provider_active_seconds: None,
                liquidity_provider_names: vec![],
            };

            let response = within_retry(self.deadline, &self.auth_data.signer, || {
                let mut c = client.clone();
                let r = req.clone();
                async move { c.get_orders(Request::new(r)).await }
            })
            .await
            .map_err(|e| anyhow::anyhow!("get_orders failed: {}", e.message()))?;

            pages.push(response.into_inner().orders);
        }

        Ok(merge_status_pages(pages))
    }

    /// Get ALL live orders for this party (across all markets)
    pub async fn get_all_active_orders(&mut self) -> Result<Vec<Order>> {
        let mut pages = Vec::new();
        let client = self.orderbook_client.clone();

        for status in [OrderStatus::Active, OrderStatus::Partial] {
            let req = GetOrdersRequest {
                market_id: None,
                status: Some(status as i32),
                order_type: None,
                limit: None,
                offset: None,
                liquidity_provider_active_seconds: None,
                liquidity_provider_names: vec![],
            };

            let response = within_retry(self.deadline, &self.auth_data.signer, || {
                let mut c = client.clone();
                let r = req.clone();
                async move { c.get_orders(Request::new(r)).await }
            })
            .await
            .map_err(|e| anyhow::anyhow!("get_all_active_orders failed: {}", e.message()))?;

            pages.push(response.into_inner().orders);
        }

        Ok(merge_status_pages(pages))
    }

    /// Get pending settlement proposals for this party (paginated, fetches all)
    pub async fn get_pending_proposals(&mut self) -> Result<Vec<SettlementProposal>> {
        const PAGE_SIZE: u32 = 50;
        let client = self.orderbook_client.clone();
        let signer = self.auth_data.signer.clone();
        let deadline = self.deadline;
        collect_pages("get_settlement_proposals", MAX_PROPOSAL_PAGES, move |offset| {
            let client = client.clone();
            let signer = signer.clone();
            async move {
                let req = GetSettlementProposalsRequest {
                    market_id: None,
                    status: Some(SettlementStatus::Pending as i32),
                    limit: Some(PAGE_SIZE),
                    offset: Some(offset),
                };
                let inner = within_retry(deadline, &signer, || {
                    let mut c = client.clone();
                    let r = req.clone();
                    async move { c.get_settlement_proposals(Request::new(r)).await }
                })
                .await
                .map_err(|e| anyhow::anyhow!("get_settlement_proposals failed: {}", e.message()))?
                .into_inner();
                let short = u32::try_from(inner.proposals.len()).is_ok_and(|n| n < PAGE_SIZE);
                Ok(Page { total: inner.total, ends: short, items: inner.proposals })
            }
        })
        .await
    }

    /// One settlement proposal of this party by id, in any status; None when the server has none.
    pub async fn get_settlement_proposal(&self, proposal_id: &str) -> Result<Option<SettlementProposal>> {
        let client = self.orderbook_client.clone();
        let req = GetSettlementProposalRequest { proposal_id: proposal_id.to_string() };
        let inner = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.get_settlement_proposal(Request::new(r)).await }
        })
        .await
        .map_err(|e| anyhow::anyhow!("get_settlement_proposal failed: {}", e.message()))?
        .into_inner();
        Ok(proposal_reply(proposal_id, inner))
    }

    /// Subscribe to settlement updates
    ///
    /// Returns a stream of SettlementUpdate events for settlements involving this party.
    pub async fn subscribe_settlements(
        &mut self,
        market_id: Option<String>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<SettlementUpdate, tonic::Status>> + Send>>> {
        let req_body = SubscribeSettlementsRequest { market_id };
        let client = self.raw_orderbook_client.clone();
        let auth_data = self.auth_data.clone();
        let response = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req_body.clone();
            let auth = auth_data.clone();
            async move {
                let jwt = auth
                    .signer
                    .sign_jwt(&JwtRequest {
                        sub: &auth.party_id,
                        role: &auth.role,
                        ttl_secs: auth.ttl_secs,
                        node_name: Some(auth.node_name.as_str()),
                        venue_branch: auth.venue_branch.as_deref(),
                    })
                    .map_err(|e| tonic::Status::internal(format!("Failed to sign JWT: {e}")))?;
                let mut request = Request::new(r);
                request.metadata_mut().insert(
                    "authorization",
                    format!("Bearer {}", jwt)
                        .parse()
                        .map_err(|_| tonic::Status::internal("Failed to parse JWT"))?,
                );
                c.subscribe_settlements(request).await
            }
        })
        .await
        .context("Failed to subscribe to settlements")?;

        Ok(Box::pin(response.into_inner()))
    }

    /// Request quotes from connected liquidity providers
    pub async fn request_quotes(
        &mut self,
        market_id: &str,
        direction: &str,
        quantity: &str,
        lp_names: Vec<String>,
        timeout_secs: Option<u32>,
    ) -> Result<RequestQuotesResponse> {
        let req = RequestQuotesRequest {
            market_id: market_id.to_string(),
            direction: direction.to_string(),
            quantity: quantity.to_string(),
            lp_names,
            timeout_secs,
        };
        let client = self.orderbook_client.clone();
        let response = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.request_quotes(Request::new(r)).await }
        })
        .await
        .map_err(|e| anyhow::anyhow!("request_quotes failed: {}", e.message()))?;

        Ok(response.into_inner())
    }

    /// Accept a specific RFQ quote
    pub async fn accept_quote(
        &mut self,
        rfq_id: &str,
        quote_id: &str,
    ) -> Result<AcceptQuoteResponse> {
        let req = AcceptQuoteRequest {
            rfq_id: rfq_id.to_string(),
            quote_id: quote_id.to_string(),
            fee_tokens: Vec::new(),
        };
        let client = self.orderbook_client.clone();
        let response = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.accept_quote(Request::new(r)).await }
        })
        .await
        .map_err(|e| anyhow::anyhow!("accept_quote failed: {}", e.message()))?;

        Ok(response.into_inner())
    }

    /// Request RFQ V2 (AtomicDVP) quotes from V2-connected liquidity providers.
    /// `fee_tokens` is the priority-ordered settlement-fee token preference
    /// (instruments-table symbols, e.g. ["USDC", "CC"]); empty = CC.
    ///
    /// The RFQ is sized in EXACTLY ONE leg (the server rejects both-set and
    /// neither-set): base `quantity`, or quote `quote_quantity` (pass
    /// `Some(..)` with an empty `quantity`). Quote sizing pins the taker's
    /// PAY leg on a buy — the LP's spread then moves the base received, so a
    /// pool-capped buyer can never be pushed over its pool by the spread.
    #[allow(clippy::too_many_arguments)]
    pub async fn request_quotes_atomic(
        &mut self,
        market_id: &str,
        direction: &str,
        quantity: &str,
        quote_quantity: Option<&str>,
        lp_names: Vec<String>,
        timeout_secs: Option<u32>,
        fee_tokens: Vec<String>,
    ) -> Result<RequestQuotesV2Response> {
        let req = RequestQuotesV2Request {
            market_id: market_id.to_string(),
            direction: direction.to_string(),
            quantity: quantity.to_string(),
            lp_names,
            timeout_secs,
            fee_tokens,
            // No swap-venue delegation: the agent always acts as its own party.
            user: None,
            quote_quantity: quote_quantity.map(str::to_string),
        };
        let client = self.rfqv2_client.clone();
        let response = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.request_quotes(Request::new(r)).await }
        })
        .await
        .map_err(|e| anyhow::anyhow!("request_quotes_atomic failed: {}", e.message()))?;

        Ok(response.into_inner())
    }

    /// Accept an RFQ V2 quote — blocks up to the confirm round trip
    /// (`timeout_secs`, server default 10 s, clamp 1..30).
    ///
    /// An LP reject travels in the response BODY: gRPC OK + `success=false`
    /// with `reject_reason`/`reject_detail` set — NOT a transport error. Only
    /// transport-level failures (timeout, LP disconnect, V2-unaware server)
    /// surface as `Err`. Use [`atomic_reject_reason_name`] to render the enum.
    pub async fn accept_quote_atomic(
        &mut self,
        rfq_id: &str,
        quote_id: &str,
        timeout_secs: Option<u32>,
    ) -> Result<AcceptQuoteAtomicResponse> {
        let req = AcceptQuoteAtomicRequest {
            rfq_id: rfq_id.to_string(),
            quote_id: quote_id.to_string(),
            timeout_secs,
            // No swap-venue delegation: the agent accepts as its own party.
            user: None,
        };
        let client = self.rfqv2_client.clone();
        let response = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req.clone();
            async move { c.accept_quote_atomic(Request::new(r)).await }
        })
        .await
        .map_err(|e| {
            anyhow::anyhow!("accept_quote_atomic failed ({}): {}", e.code(), e.message())
        })?;

        Ok(response.into_inner())
    }

    /// The RFQ V2 liquidity providers connected now: name, party and markets.
    pub async fn get_atomic_liquidity_providers(&mut self) -> Result<Vec<AtomicLpInfo>> {
        let req = GetAtomicLiquidityProvidersRequest {};
        let client = self.rfqv2_client.clone();
        let response = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req;
            async move { c.get_atomic_liquidity_providers(Request::new(r)).await }
        })
        .await
        .map_err(|e| anyhow::anyhow!("get_atomic_liquidity_providers failed: {}", e.message()))?;
        Ok(response.into_inner().lps)
    }

    /// Get the party ID for this client
    pub fn party_id(&self) -> &str {
        &self.auth_data.party_id
    }

    /// Get the public key hex
    pub fn public_key_hex(&self) -> &str {
        &self.auth_data.public_key_hex
    }

    /// Get rounds data including issuance forecast
    pub async fn get_rounds_data(&mut self, limit: Option<u32>) -> Result<GetRoundsDataResponse> {
        let req = GetRoundsDataRequest { limit };
        let client = self.orderbook_client.clone();
        let response = within_retry(self.deadline, &self.auth_data.signer, || {
            let mut c = client.clone();
            let r = req;
            async move { c.get_rounds_data(Request::new(r)).await }
        })
        .await
        .map_err(|e| anyhow::anyhow!("get_rounds_data failed: {}", e.message()))?;
        Ok(response.into_inner())
    }
}

/// One call bounded by `d`, including the channel's reconnect wait.
async fn within<T>(
    d: Duration,
    call: impl Future<Output = Result<tonic::Response<T>, tonic::Status>>,
) -> Result<tonic::Response<T>, tonic::Status> {
    tokio::time::timeout(d, call)
        .await
        .unwrap_or_else(|_| Err(tonic::Status::deadline_exceeded(format!("client deadline {d:?} exceeded"))))
}

/// Run one call under `d`, recovering once from `4185` (`UnknownAgentSession`) or
/// local 60-minute session expiry by re-registering/re-minting the active session.
/// Heap-boxed so caller state machines stay compact in debug builds.
fn within_retry<'a, T, F, Fut>(
    d: Duration,
    signer: &'a AgentSigner,
    mut make_call: F,
) -> Pin<Box<dyn Future<Output = Result<tonic::Response<T>, tonic::Status>> + Send + 'a>>
where
    T: Send + 'a,
    F: FnMut() -> Fut + Send + 'a,
    Fut: Future<Output = Result<tonic::Response<T>, tonic::Status>> + Send + 'a,
{
    Box::pin(async move {
        if let Err(e) = crate::signer::SessionManager::ensure_active_or_reopen(signer).await {
            tracing::warn!("proactive ML-DSA-65 session reopen failed: {e}");
        }
        let mut retried = false;
        loop {
            match within(d, make_call()).await {
                Ok(resp) => return Ok(resp),
                Err(status)
                    if !retried
                        && (crate::signer::is_unknown_agent_session_status(&status)
                            || crate::signer::is_local_expired_session_status(&status)) =>
                {
                    retried = true;
                    match crate::signer::SessionManager::reopen_for_signer(signer).await {
                        Ok(true) => continue,
                        Ok(false) => return Err(status),
                        Err(e) => {
                            tracing::warn!("session recovery failed: {e}");
                            return Err(status);
                        }
                    }
                }
                Err(status) => return Err(status),
            }
        }
    })
}

/// The proposal a GetSettlementProposal reply carries for `proposal_id`; an unsuccessful
/// reply or one about another proposal carries none.
fn proposal_reply(proposal_id: &str, reply: GetSettlementProposalResponse) -> Option<SettlementProposal> {
    reply.proposal.filter(|p| reply.success && p.proposal_id == proposal_id)
}

/// One page of a paginated listing.
struct Page<T> {
    /// Server-reported size of the whole listing.
    total: u32,
    /// The server signalled the last page.
    ends: bool,
    items: Vec<T>,
}

/// Pages a listing from offset 0 until a page is empty or marked last, or the
/// reported total is covered; still incomplete after `max_pages` is an error.
async fn collect_pages<T, F, Fut>(what: &str, max_pages: usize, mut fetch: F) -> Result<Vec<T>>
where
    F: FnMut(u32) -> Fut,
    Fut: Future<Output = Result<Page<T>>>,
{
    let mut collected: Vec<T> = Vec::new();
    for _ in 0..max_pages {
        let offset = u32::try_from(collected.len()).map_err(|_| anyhow!("{what}: offset out of range"))?;
        let page = fetch(offset).await?;
        let empty = page.items.is_empty();
        collected.extend(page.items);
        let covered = u64::try_from(collected.len()).map_or(true, |n| n >= u64::from(page.total));
        if empty || page.ends || covered {
            return Ok(collected);
        }
    }
    Err(anyhow!("{what}: listing still incomplete after {max_pages} pages"))
}

/// Displays as "submit_order failed: `<message>`" and keeps the status for its code.
pub(crate) fn submit_order_error(status: tonic::Status) -> anyhow::Error {
    let msg = format!("submit_order failed: {}", status.message());
    anyhow::Error::new(status).context(msg)
}

/// One list from the per-status pages, each order id once.
fn merge_status_pages(pages: Vec<Vec<Order>>) -> Vec<Order> {
    dedup_orders(pages.into_iter().flatten().collect())
}

/// Drop repeated order ids; the later copy wins (Partial is fetched after Active).
fn dedup_orders(orders: Vec<Order>) -> Vec<Order> {
    let mut by_id: IndexMap<u64, Order> = IndexMap::with_capacity(orders.len());
    for order in orders {
        by_id.insert(order.order_id, order);
    }
    by_id.into_values().collect()
}

/// Human-readable name for an RFQ V2 LP confirm-reject reason code
/// (`AcceptQuoteAtomicResponse.reject_reason`).
pub fn atomic_reject_reason_name(code: i32) -> &'static str {
    RfqConfirmRejectReason::try_from(code)
        .map(|r| r.as_str_name())
        .unwrap_or("RFQ_CONFIRM_REJECT_REASON_UNKNOWN")
}

/// Authentication interceptor for gRPC requests with automatic JWT refresh
#[derive(Clone)]
struct AuthInterceptor {
    token: Arc<RwLock<String>>,
    minted_iat: Arc<RwLock<u64>>,
    expires_at: Arc<RwLock<u64>>,
    /// The control head the current token carries; a new head mints a new token.
    minted_head: Arc<RwLock<Option<agent_control::HeadRef>>>,
    /// Active 1-hour ML-DSA-65 session ID when the current token was minted; a rotation mints immediately.
    minted_sid: Arc<RwLock<Option<String>>>,
    auth_data: ExternalAuthData,
}

impl tonic::service::Interceptor for AuthInterceptor {
    fn call(&mut self, mut request: Request<()>) -> Result<Request<()>, tonic::Status> {
        let now = clock::now_secs();
        let expires_at = *sync::read(&self.expires_at);
        let minted_iat = *sync::read(&self.minted_iat);
        let head_changed = self.auth_data.signer.guard().head() != *sync::read(&self.minted_head);
        let minted_sid_val = sync::read(&self.minted_sid).clone();
        let current_sid = crate::signer::active_session_for(&self.auth_data.signer.public_key())
            .map(|s| s.session_id().to_string());
        let sid_changed = current_sid != minted_sid_val;

        let actual_ttl = expires_at.saturating_sub(minted_iat);
        let refresh_margin = crate::signer::refresh_margin_secs(actual_ttl);
        if head_changed || sid_changed || now.saturating_add(refresh_margin) >= expires_at {
            let refreshed = self.auth_data.signer.sign_jwt_with_head(&JwtRequest {
                sub: &self.auth_data.party_id,
                role: &self.auth_data.role,
                ttl_secs: self.auth_data.ttl_secs,
                node_name: Some(self.auth_data.node_name.as_str()),
                venue_branch: self.auth_data.venue_branch.as_deref(),
            });
            match refreshed {
                Ok((new_jwt, head)) => {
                    let next_iat = crate::auth::extract_iat_from_jwt(&new_jwt).unwrap_or(now);
                    let next_exp = crate::auth::extract_exp_from_jwt(&new_jwt)
                        .unwrap_or_else(|| now.saturating_add(self.auth_data.ttl_secs));
                    debug!(
                        "JWT token refreshed (was expiring in {}s{}{})",
                        expires_at.saturating_sub(now),
                        if head_changed { ", control head changed" } else { "" },
                        if sid_changed { ", session rotated" } else { "" },
                    );
                    *sync::write(&self.token) = new_jwt;
                    *sync::write(&self.minted_iat) = next_iat;
                    *sync::write(&self.expires_at) = next_exp;
                    *sync::write(&self.minted_head) = head;
                    *sync::write(&self.minted_sid) = current_sid;
                }
                Err(e) => {
                    tracing::error!("Failed to refresh JWT: {}", e);
                    // Fail closed if a previously active session rotated/expired so we never
                    // keep re-sending a dead or expired `sid` token across RPCs.
                    if sid_changed || (minted_sid_val.is_some() && now >= expires_at) {
                        return Err(tonic::Status::unauthenticated(format!(
                            "Failed to refresh agent session JWT: {e}"
                        )));
                    }
                }
            }
        }

        let token = sync::read(&self.token).clone();
        request.metadata_mut().insert(
            "authorization",
            format!("Bearer {}", token)
                .parse()
                .map_err(|_| tonic::Status::internal("Failed to parse JWT token"))?,
        );
        Ok(request)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret::Secret;

    fn order(order_id: u64, filled: &str) -> Order {
        Order { order_id, filled_quantity: filled.to_string(), ..Default::default() }
    }

    // A server that accepts TCP but never answers the TLS handshake fails the connect
    #[tokio::test]
    async fn a_stalled_tls_handshake_times_out() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("https://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let opts = ChannelOpts { tls: Duration::from_millis(200), ..ChannelOpts::default() };
        let connect = OrderbookClient::create_channel(&url, opts);
        let result = tokio::time::timeout(Duration::from_secs(10), connect).await;
        assert!(matches!(result, Ok(Err(_))), "the handshake bound should end the connect");
        drop(listener);
    }

    // The strategy wrappers are bounded by the same client deadline
    #[tokio::test]
    async fn strategy_calls_on_a_silent_server_end_at_the_client_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let channel = Channel::from_shared(config.orderbook_grpc_url.clone()).unwrap().connect_lazy();
        let mut client = OrderbookClient::with_channel(channel, &config).unwrap();
        client.deadline = Duration::from_millis(200);
        let bound = Duration::from_secs(5);
        let deadline_hit = |e: anyhow::Error| e.to_string().contains("client deadline");

        let r = tokio::time::timeout(bound, client.get_orderbook_depth("CC-USDCx", 20, true)).await.unwrap();
        assert!(deadline_hit(r.unwrap_err()));
        let r = tokio::time::timeout(bound, client.get_min_order_value("CC-USDCx", Some("1".into()))).await.unwrap();
        assert!(deadline_hit(r.unwrap_err()));
        let r = tokio::time::timeout(bound, client.get_settlements(Some("CC-USDCx"), None)).await.unwrap();
        assert!(deadline_hit(r.unwrap_err()));
        let submit = client.submit_order_tif(
            "CC-USDCx", OrderType::Bid, "1".into(), "1".into(), None, None, Vec::new(), 1, TimeInForce::Ioc, None,
        );
        let e = tokio::time::timeout(bound, submit).await.unwrap().unwrap_err();
        assert!(e.to_string().contains("client deadline"), "{e}");
        drop(listener);
    }

    // A server that accepts TCP but never answers HTTP/2: each call ends at the client deadline
    #[tokio::test]
    async fn calls_on_a_silent_server_end_at_the_client_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut config = BaseConfig::test_minimal().unwrap();
        config.orderbook_grpc_url = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
        let channel = Channel::from_shared(config.orderbook_grpc_url.clone()).unwrap().connect_lazy();
        let mut client = OrderbookClient::with_channel(channel, &config).unwrap();
        client.deadline = Duration::from_millis(200);
        let bound = Duration::from_secs(5);

        let err = tokio::time::timeout(bound, client.get_price("CC-USDCx")).await.unwrap().unwrap_err();
        assert!(err.to_string().contains("client deadline"), "{err}");
        let err = tokio::time::timeout(bound, client.get_instruments()).await.unwrap().unwrap_err();
        assert!(err.to_string().contains("client deadline"), "{err}");
        let err = tokio::time::timeout(bound, client.get_markets()).await.unwrap().unwrap_err();
        assert!(err.to_string().contains("get_markets failed: client deadline"), "{err}");
        let submit = client.submit_order("CC-USDCx", OrderType::Bid, "1".into(), "1".into(), None, None, Vec::new(), 1);
        let err = tokio::time::timeout(bound, submit).await.unwrap().unwrap_err();
        assert!(crate::order_manager::submit_outcome_unknown(&err), "a timed-out submit may have been booked");
        assert!(tokio::time::timeout(bound, client.subscribe_settlements(None)).await.unwrap().is_err());
        let err = tokio::time::timeout(bound, client.get_settlement_proposal("p1")).await.unwrap().unwrap_err();
        assert!(err.to_string().contains("get_settlement_proposal failed: client deadline"), "{err}");
        drop(listener);
    }

    #[test]
    fn a_proposal_reply_counts_only_for_the_asked_id() {
        let found = |id: &str| GetSettlementProposalResponse {
            success: true,
            message: String::new(),
            proposal: Some(SettlementProposal { proposal_id: id.to_string(), ..Default::default() }),
        };
        assert_eq!(proposal_reply("p1", found("p1")).map(|p| p.proposal_id), Some("p1".to_string()));
        assert!(proposal_reply("p1", found("p2")).is_none());
        let missing = GetSettlementProposalResponse { success: false, message: "not found".to_string(), proposal: None };
        assert!(proposal_reply("p1", missing).is_none());
        let mut unsuccessful = found("p1");
        unsuccessful.success = false;
        assert!(proposal_reply("p1", unsuccessful).is_none());
    }

    fn page(total: u32, ends: bool, items: std::ops::Range<u32>) -> Result<Page<u32>> {
        Ok(Page { total, ends, items: items.collect() })
    }

    #[tokio::test]
    async fn pages_are_collected_until_the_listing_ends() {
        // Covered total, from cumulative offsets
        let mut offsets = Vec::new();
        let all = collect_pages("t", 10, |offset| {
            offsets.push(offset);
            let end = (offset + 3).min(7);
            std::future::ready(page(7, false, offset..end))
        })
        .await
        .unwrap();
        assert_eq!(all, (0..7).collect::<Vec<_>>());
        assert_eq!(offsets, [0, 3, 6]);

        // A page marked last, and an empty page, end the listing early
        let ends = collect_pages("t", 10, |o| std::future::ready(page(100, true, o..o + 2))).await.unwrap();
        assert_eq!(ends, [0, 1]);
        let empty = collect_pages("t", 10, |_| std::future::ready(page(100, false, 0..0))).await.unwrap();
        assert!(empty.is_empty());

        let failed = collect_pages("t", 10, |_| std::future::ready(Err::<Page<u32>, _>(anyhow!("down")))).await;
        assert_eq!(failed.unwrap_err().to_string(), "down");
    }

    #[tokio::test]
    async fn a_listing_that_never_ends_is_an_error_after_the_page_cap() {
        let mut fetches = 0usize;
        let err = collect_pages("get_instruments", 5, |o| {
            fetches += 1;
            std::future::ready(page(u32::MAX, false, o..o + 1))
        })
        .await
        .unwrap_err();
        assert_eq!(fetches, 5);
        assert!(err.to_string().contains("get_instruments: listing still incomplete after 5 pages"), "{err}");
    }

    #[test]
    fn dedup_orders_prefers_later_copy() {
        let out = dedup_orders(vec![order(1, "0"), order(2, "0"), order(1, "0.5"), order(3, "0")]);
        let ids: Vec<u64> = out.iter().map(|o| o.order_id).collect();
        assert_eq!(ids, vec![1, 2, 3], "first-seen order kept, no duplicates");
        assert_eq!(out[0].filled_quantity, "0.5", "the later (Partial) copy wins");
    }

    #[test]
    fn dedup_orders_keeps_distinct_orders() {
        let out = dedup_orders(vec![order(5, "0"), order(4, "1")]);
        assert_eq!(out.len(), 2);
        assert!(dedup_orders(Vec::new()).is_empty());
    }

    #[test]
    fn merge_status_pages_drops_id_in_both_pages() {
        let active = vec![order(7, "0")];
        let partial = vec![order(7, "0.5"), order(8, "0")];
        let out = merge_status_pages(vec![active, partial]);
        let ids: Vec<u64> = out.iter().map(|o| o.order_id).collect();
        assert_eq!(ids, vec![7, 8]);
        assert_eq!(out[0].filled_quantity, "0.5", "the Partial copy wins");
    }

    fn interceptor(signer: AgentSigner, expires_at: u64) -> AuthInterceptor {
        AuthInterceptor {
            token: Arc::new(RwLock::new("previous".to_string())),
            minted_iat: Arc::new(RwLock::new(expires_at.saturating_sub(3600))),
            expires_at: Arc::new(RwLock::new(expires_at)),
            minted_head: Arc::new(RwLock::new(None)),
            minted_sid: Arc::new(RwLock::new(None)),
            auth_data: ExternalAuthData {
                party_id: "party".to_string(),
                public_key_hex: String::new(),
                signer,
                role: "agent".to_string(),
                ttl_secs: 3600,
                node_name: "node".to_string(),
                venue_branch: None,
            },
        }
    }

    fn sent_token(i: &mut AuthInterceptor) -> String {
        use tonic::service::Interceptor;
        let request = i.call(Request::new(())).unwrap();
        request.metadata().get("authorization").unwrap().to_str().unwrap().to_string()
    }

    // A key that cannot be opened keeps the previous token instead of panicking
    #[test]
    fn interceptor_keeps_the_previous_token_when_the_key_cannot_be_opened() {
        let mut i = interceptor(AgentSigner::corrupt_for_tests(), 0);
        assert_eq!(sent_token(&mut i), "Bearer previous");
        assert_eq!(*sync::read(&i.expires_at), 0, "the expiry is not advanced");
    }

    #[test]
    fn interceptor_fails_closed_when_expired_session_token_cannot_refresh() {
        use tonic::service::Interceptor;
        let mut i = interceptor(AgentSigner::corrupt_for_tests(), 0);
        *sync::write(&i.minted_sid) = Some("expired-sid-1".to_string());
        let status = i.call(Request::new(())).unwrap_err();
        assert_eq!(status.code(), tonic::Code::Unauthenticated);
    }

    #[test]
    fn interceptor_refreshes_a_token_near_expiry() {
        let mut i = interceptor(crate::signer::resolve(&Secret::seal(&mut test_keys::fresh::<32>()).unwrap()).unwrap(), 0);
        let token = sent_token(&mut i);
        assert!(token.starts_with("Bearer ") && token != "Bearer previous");
        assert!(*sync::read(&i.expires_at) > 0);
    }

    // Linked tokens carry the control head, so a new head must not wait for expiry
    #[tokio::test]
    async fn interceptor_re_mints_when_the_control_head_changes() {
        use crate::control_store::ControlStore;
        use crate::control_store::testing::{TestChain, party_for};
        let seed = test_keys::seed32("agent_logic.client.head_remint");
        let party = party_for(seed, "agent-1").unwrap();
        let mut bytes = [0u8; 8];
        let _ = rand::TryRng::try_fill_bytes(&mut rand::rngs::SysRng, &mut bytes);
        let base = std::env::temp_dir().join(format!("client-remint-{}", hex::encode(bytes)));
        let store = ControlStore::open(&base, agent_control::Network::Devnet, &party);
        let chain = TestChain::build(seed, &party, agent_control::Network::Devnet, 2).unwrap();
        let lock = store.lock().await.unwrap();
        store.append(&lock, &chain.entries[..1], &[]).unwrap();
        drop(lock);
        let public = ed25519_dalek::SigningKey::from_bytes(&seed).verifying_key().to_bytes();
        let guard = std::sync::Arc::new(crate::signer::ControlGuard::load(store.clone(), public, None).unwrap());
        crate::signer::install(guard.clone()).unwrap();
        let signer = crate::signer::resolve(&Secret::seal(&mut { seed }).unwrap()).unwrap();
        let mut i = interceptor(signer, u64::MAX);
        i.auth_data.party_id = party.to_string();
        let first = sent_token(&mut i);
        assert_ne!(first, "Bearer previous", "no head was minted yet, so the head changed");
        assert_eq!(sent_token(&mut i), first, "same head, far from expiry: kept");
        let lock = store.lock().await.unwrap();
        store.append(&lock, &chain.entries[1..], &[]).unwrap();
        drop(lock);
        guard.reload().await.unwrap();
        let second = sent_token(&mut i);
        assert_ne!(second, first);
        let claims = second.trim_start_matches("Bearer ").split('.').nth(1).unwrap().to_string();
        let claims: serde_json::Value = serde_json::from_slice(
            &base64::Engine::decode(&base64::engine::general_purpose::URL_SAFE_NO_PAD, claims).unwrap(),
        )
        .unwrap();
        assert_eq!(claims["ctl_seq"], 2);
    }

    #[test]
    fn interceptor_does_not_thrash_on_900s_session_jwt_with_3600s_config_ttl() {
        let mut seed = test_keys::seed32("agent_logic.client.session_margin");
        let sealed = Secret::seal(&mut seed).unwrap();
        let signer = crate::signer::resolve(&sealed).unwrap();
        let now = clock::now_secs();
        // Simulate a 900s session JWT minted 650s ago (250s left, > 150s margin, < 300s legacy margin).
        let mut i = AuthInterceptor {
            token: Arc::new(RwLock::new("session-jwt-v1".to_string())),
            minted_iat: Arc::new(RwLock::new(now.saturating_sub(650))),
            expires_at: Arc::new(RwLock::new(now.saturating_add(250))),
            minted_head: Arc::new(RwLock::new(None)),
            minted_sid: Arc::new(RwLock::new(None)),
            auth_data: ExternalAuthData {
                party_id: "party".to_string(),
                public_key_hex: String::new(),
                signer,
                role: "agent".to_string(),
                ttl_secs: 3600,
                node_name: "node".to_string(),
                venue_branch: None,
            },
        };
        assert_eq!(
            sent_token(&mut i),
            "Bearer session-jwt-v1",
            "actual_ttl=900s has 150s margin, so 250s remaining must NOT trigger refresh"
        );
    }

    #[tokio::test]
    async fn a_client_whose_key_cannot_be_opened_is_an_error() {
        let mut config = BaseConfig::test_minimal().unwrap();
        config.private_key = crate::secret::SealedPartyKey::corrupt_for_tests();
        let channel = Channel::from_static("http://127.0.0.1:1").connect_lazy();
        let err = OrderbookClient::with_channel(channel, &config).err().unwrap();
        assert_eq!(err.to_string(), "sealed secret is corrupt");
    }
}
