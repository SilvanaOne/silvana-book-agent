//! Ethereum and Circle for the bridge through the orderbook rpc, which fixes every endpoint and
//! contract. Transactions are signed here; the rpc only relays the signed bytes.

#![cfg_attr(not(test), allow(renamed_and_removed_lints), deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unreachable, clippy::todo, clippy::unimplemented, clippy::indexing_slicing, clippy::string_slice, clippy::unchecked_duration_subtraction, clippy::arithmetic_side_effects, clippy::print_stdout, clippy::print_stderr, clippy::dbg_macro, clippy::disallowed_methods), warn(renamed_and_removed_lints))]

use std::fmt;
use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use alloy_consensus::TxEip1559;
use alloy_primitives::{Address, B256, Bytes, U256, keccak256};
use alloy_sol_types::SolEvent;
use anyhow::{Context, Result, anyhow, bail, ensure};
use async_trait::async_trait;
use k256::ecdsa::SigningKey;
use orderbook_proto::orderbook::{
    EstimateEthGasRequest, EstimateEthGasResponse, EthBalanceKind, EthLog, EthNodeError,
    FindEthLogsResponse, FindEthReleasesRequest, FindXReserveDepositsRequest,
    GetEthBalanceRequest, GetEthFeesRequest, GetEthFeesResponse, GetEthHeadRequest,
    GetEthHeadResponse, GetEthNonceRequest, GetEthReceiptRequest, GetEthReceiptResponse,
    GetEthTransactionKnownRequest, GetXReserveAttestationsRequest,
    GetXReserveAttestationsResponse, GetXReserveStateRequest, GetXReserveStateResponse,
    GetXReserveWithdrawalRequest, GetXReserveWithdrawalResponse,
    QuoteXReserveWithdrawalFeeRequest, QuoteXReserveWithdrawalFeeResponse,
    SendEthRawTransactionRequest, SendEthRawTransactionResponse,
};
use tonic::{Code, Status};

use super::chain::{CANTON_DOMAIN, EthNetwork};
use super::eth::{
    ESTIMATE_ATTEMPTS, ESTIMATE_RETRY, EthChain, EthSigner, FeeCaps, GasQuote, IGatewayMinter, IXReserve, NotSent,
    ObservedDeposit, RECEIPT_POLL, RawLog, ReceiptInfo, Release, SignedTx, address_of, next_nonce,
    is_definitive_rejection, max_gas_cost_at, observed_from_log, parse_private_key,
    receipt_info_of, sign_checked, with_margin,
};
use super::ethaddr::{addr, b256, party_hash};
use crate::ledger_client::UsdcxRelayClient;

/// Client bound on one relayed read or send; above the rpc's own bound.
const CALL_DEADLINE: Duration = Duration::from_secs(45);
/// Client bound on one relayed log scan; above the rpc's own bound.
const SCAN_DEADLINE: Duration = Duration::from_secs(100);
/// Topics of one log at most (the EVM's limit).
const MAX_TOPICS: usize = 4;
/// How far the pending nonce may be ahead of the mined one when signing.
const MAX_PENDING_AHEAD: u64 = 16;

/// What an rpc that predates the relay answers, for Ethereum and for Circle requests.
const NOT_RELAYED: &str = "this rpc does not relay the USDCx bridge's Ethereum requests yet: set \
     ETHEREUM_RPC_URL to your own Ethereum node, or try again once the rpc is updated";
const NOT_RELAYED_CIRCLE: &str =
    "this rpc does not relay the USDCx bridge's Circle requests yet: try again once it is updated";

/// The relay's calls; the tonic client in production, a fake in tests.
// `async_trait` marks its boxed futures `#[must_use]` again.
#[allow(clippy::double_must_use)]
#[async_trait]
pub(crate) trait RelayApi: Send + Sync {
    async fn head(&self) -> Result<GetEthHeadResponse, Status>;
    async fn receipt(&self, tx_hash: B256) -> Result<GetEthReceiptResponse, Status>;
    async fn tx_known(&self, tx_hash: B256) -> Result<bool, Status>;
    async fn nonce(&self, address: Address, pending: bool) -> Result<u64, Status>;
    async fn balance(&self, address: Address, kind: EthBalanceKind) -> Result<String, Status>;
    async fn fees(&self) -> Result<GetEthFeesResponse, Status>;
    async fn xreserve_state(&self) -> Result<GetXReserveStateResponse, Status>;
    async fn find_deposits(
        &self,
        depositor: Option<Address>,
        from_block: u64,
    ) -> Result<FindEthLogsResponse, Status>;
    async fn find_releases(
        &self,
        recipient: Address,
        from_block: u64,
    ) -> Result<FindEthLogsResponse, Status>;
    async fn estimate_gas(
        &self,
        request: EstimateEthGasRequest,
    ) -> Result<EstimateEthGasResponse, Status>;
    async fn send_raw(&self, raw: &[u8]) -> Result<SendEthRawTransactionResponse, Status>;
    async fn attestations(&self, tx_hash: B256) -> Result<GetXReserveAttestationsResponse, Status>;
    async fn withdrawal(&self, id: &str) -> Result<GetXReserveWithdrawalResponse, Status>;
    async fn quote_fee(
        &self,
        recipient: Address,
        amount: String,
        fee_included: bool,
    ) -> Result<QuoteXReserveWithdrawalFeeResponse, Status>;
}

async fn bounded<T>(
    deadline: Duration,
    call: impl Future<Output = Result<tonic::Response<T>, Status>>,
) -> Result<T, Status> {
    match tokio::time::timeout(deadline, call).await {
        Ok(answer) => answer.map(tonic::Response::into_inner),
        Err(_) => Err(Status::deadline_exceeded(format!(
            "the rpc did not answer within {}s",
            deadline.as_secs()
        ))),
    }
}

#[allow(clippy::double_must_use)]
#[async_trait]
impl RelayApi for UsdcxRelayClient {
    async fn head(&self) -> Result<GetEthHeadResponse, Status> {
        let mut c = self.clone();
        bounded(CALL_DEADLINE, c.get_eth_head(GetEthHeadRequest {})).await
    }

    async fn receipt(&self, tx_hash: B256) -> Result<GetEthReceiptResponse, Status> {
        let mut c = self.clone();
        let request = GetEthReceiptRequest {
            tx_hash: tx_hash.to_vec(),
        };
        bounded(CALL_DEADLINE, c.get_eth_receipt(request)).await
    }

    async fn tx_known(&self, tx_hash: B256) -> Result<bool, Status> {
        let mut c = self.clone();
        let request = GetEthTransactionKnownRequest {
            tx_hash: tx_hash.to_vec(),
        };
        Ok(bounded(CALL_DEADLINE, c.get_eth_transaction_known(request))
            .await?
            .known)
    }

    async fn nonce(&self, address: Address, pending: bool) -> Result<u64, Status> {
        let mut c = self.clone();
        let request = GetEthNonceRequest {
            address: address.to_vec(),
            pending,
        };
        Ok(bounded(CALL_DEADLINE, c.get_eth_nonce(request)).await?.nonce)
    }

    async fn balance(&self, address: Address, kind: EthBalanceKind) -> Result<String, Status> {
        let mut c = self.clone();
        let request = GetEthBalanceRequest {
            address: address.to_vec(),
            kind: kind as i32,
        };
        Ok(bounded(CALL_DEADLINE, c.get_eth_balance(request)).await?.amount)
    }

    async fn fees(&self) -> Result<GetEthFeesResponse, Status> {
        let mut c = self.clone();
        bounded(CALL_DEADLINE, c.get_eth_fees(GetEthFeesRequest {})).await
    }

    async fn xreserve_state(&self) -> Result<GetXReserveStateResponse, Status> {
        let mut c = self.clone();
        bounded(CALL_DEADLINE, c.get_x_reserve_state(GetXReserveStateRequest {})).await
    }

    async fn find_deposits(
        &self,
        depositor: Option<Address>,
        from_block: u64,
    ) -> Result<FindEthLogsResponse, Status> {
        let mut c = self.clone();
        let request = FindXReserveDepositsRequest {
            depositor: depositor.map(|d| d.to_vec()).unwrap_or_default(),
            from_block,
        };
        bounded(SCAN_DEADLINE, c.find_x_reserve_deposits(request)).await
    }

    async fn find_releases(
        &self,
        recipient: Address,
        from_block: u64,
    ) -> Result<FindEthLogsResponse, Status> {
        let mut c = self.clone();
        let request = FindEthReleasesRequest {
            recipient: recipient.to_vec(),
            from_block,
        };
        bounded(SCAN_DEADLINE, c.find_eth_releases(request)).await
    }

    async fn estimate_gas(
        &self,
        request: EstimateEthGasRequest,
    ) -> Result<EstimateEthGasResponse, Status> {
        let mut c = self.clone();
        bounded(CALL_DEADLINE, c.estimate_eth_gas(request)).await
    }

    async fn send_raw(&self, raw: &[u8]) -> Result<SendEthRawTransactionResponse, Status> {
        let mut c = self.clone();
        let request = SendEthRawTransactionRequest { raw: raw.to_vec() };
        bounded(CALL_DEADLINE, c.send_eth_raw_transaction(request)).await
    }

    async fn attestations(&self, tx_hash: B256) -> Result<GetXReserveAttestationsResponse, Status> {
        let mut c = self.clone();
        let request = GetXReserveAttestationsRequest {
            tx_hash: tx_hash.to_vec(),
        };
        bounded(CALL_DEADLINE, c.get_x_reserve_attestations(request)).await
    }

    async fn withdrawal(&self, id: &str) -> Result<GetXReserveWithdrawalResponse, Status> {
        let mut c = self.clone();
        let request = GetXReserveWithdrawalRequest {
            withdrawal_id: id.to_string(),
        };
        bounded(CALL_DEADLINE, c.get_x_reserve_withdrawal(request)).await
    }

    async fn quote_fee(
        &self,
        recipient: Address,
        amount: String,
        fee_included: bool,
    ) -> Result<QuoteXReserveWithdrawalFeeResponse, Status> {
        let mut c = self.clone();
        let request = QuoteXReserveWithdrawalFeeRequest {
            recipient: recipient.to_vec(),
            amount,
            fee_included,
        };
        bounded(CALL_DEADLINE, c.quote_x_reserve_withdrawal_fee(request)).await
    }
}

/// Which upstream a relayed call reaches: only Ethereum can also be read directly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Upstream {
    Ethereum,
    Circle,
}

/// A failed relayed Ethereum call as an error naming `what`.
pub(crate) fn relay_error(what: &str, status: &Status) -> anyhow::Error {
    upstream_error(Upstream::Ethereum, what, status)
}

/// A failed relayed Circle call as an error naming `what`.
pub(crate) fn circle_error(what: &str, status: &Status) -> anyhow::Error {
    upstream_error(Upstream::Circle, what, status)
}

/// A call the rpc refused because the party's limit was reached; it can be made again later.
#[derive(Debug)]
pub(crate) struct RateLimited(String);

impl std::fmt::Display for RateLimited {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for RateLimited {}

/// Whether `e` is, or wraps, a [`RateLimited`] refusal.
pub(crate) fn is_rate_limited(e: &anyhow::Error) -> bool {
    e.chain().any(|cause| cause.is::<RateLimited>())
}

fn upstream_error(upstream: Upstream, what: &str, status: &Status) -> anyhow::Error {
    if status.code() == Code::Unimplemented {
        return match upstream {
            Upstream::Ethereum => anyhow!("{what}: {NOT_RELAYED}"),
            Upstream::Circle => anyhow!("{what}: {NOT_RELAYED_CIRCLE}"),
        };
    }
    if let Some(hint) = status_hint(upstream, status) {
        let text = format!("{what}: {hint} ({})", status.message());
        if crate::control::rpc::refusal_code(status.message()) == Some(4202) {
            return anyhow::Error::new(RateLimited(text));
        }
        return anyhow!(text);
    }
    anyhow!(
        "{what} through the rpc failed ({:?}): {}",
        status.code(),
        status.message()
    )
}

/// What to do about an answer the rpc explains by its status or refusal code.
fn status_hint(upstream: Upstream, status: &Status) -> Option<&'static str> {
    let own_node = upstream == Upstream::Ethereum;
    match status.code() {
        Code::FailedPrecondition if status.message().contains("not available on this network") => {
            Some("this rpc does not serve the USDCx bridge (MainNet and TestNet only)")
        }
        Code::PermissionDenied => match crate::control::rpc::refusal_code(status.message())? {
            4202 => Some("the rpc's limit for this party is reached: try again in a minute"),
            4204 if own_node => Some(
                "the rpc searches at most 30 days of Ethereum blocks or 1,000 logs: set \
                 ETHEREUM_RPC_URL to your own node to look further",
            ),
            4204 => Some("the rpc searches at most 30 days of Ethereum blocks or 1,000 logs"),
            4205 if own_node => Some(
                "the rpc's USDCx relay is not set up yet: set ETHEREUM_RPC_URL to your own \
                 Ethereum node meanwhile",
            ),
            4205 => Some("the rpc's USDCx relay is not set up yet: try again once it is"),
            4206 => Some("the rpc relays the USDCx bridge for onboarded agent parties only"),
            _ => None,
        },
        _ => None,
    }
}

/// Whether the rpc answered before relaying anything: a send it refused was never sent.
fn refused_before_sending(status: &Status) -> bool {
    matches!(
        status.code(),
        Code::PermissionDenied
            | Code::InvalidArgument
            | Code::FailedPrecondition
            | Code::Unauthenticated
            | Code::Unimplemented
    )
}

fn hash_of(bytes: &[u8], what: &str) -> Result<B256> {
    ensure!(bytes.len() == 32, "the rpc sent a {what} that is not 32 bytes");
    Ok(B256::from_slice(bytes))
}

fn address_from(bytes: &[u8], what: &str) -> Result<Address> {
    ensure!(bytes.len() == 20, "the rpc sent a {what} that is not 20 bytes");
    Ok(Address::from_slice(bytes))
}

fn u256_of(text: &str, what: &str) -> Result<U256> {
    let text = text.trim();
    ensure!(
        !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()),
        "the rpc sent a {what} that is not a whole number"
    );
    U256::from_str_radix(text, 10).map_err(|_| anyhow!("the rpc sent a {what} out of range"))
}

fn u128_of(text: &str, what: &str) -> Result<u128> {
    u128::try_from(u256_of(text, what)?).map_err(|_| anyhow!("the rpc sent a {what} out of range"))
}

fn raw_log(log: &EthLog) -> Result<RawLog> {
    ensure!(log.topics.len() <= MAX_TOPICS, "the rpc sent a log with too many topics");
    let topics = log
        .topics
        .iter()
        .map(|t| hash_of(t, "log topic"))
        .collect::<Result<Vec<_>>>()?;
    Ok(RawLog {
        address: address_from(&log.address, "log address")?,
        topics,
        data: Bytes::copy_from_slice(&log.data),
        log_index: Some(log.log_index),
    })
}

/// A relayed log's block lies in the scanned range: from `from` up to `latest` once it reaches it.
fn scanned(block: u64, from: u64, latest: u64) -> Result<()> {
    ensure!(
        block >= from && (latest < from || block <= latest),
        "the rpc sent a log of block {block}, outside the scanned blocks {from}..={latest}"
    );
    Ok(())
}

/// One record per `(tx_hash, log_index)` across the whole list, oldest first: a copy is dropped,
/// and a key the rpc sent twice with another block or value is refused.
fn unique_logs<T: PartialEq>(
    records: Vec<T>,
    key: impl Fn(&T) -> (B256, u64),
    order: impl Fn(&T) -> (u64, u64, B256),
) -> Result<Vec<T>> {
    let mut at: std::collections::HashMap<(B256, u64), usize> = std::collections::HashMap::new();
    let mut kept: Vec<T> = Vec::with_capacity(records.len());
    for record in records {
        let (tx, index) = key(&record);
        match at.get(&(tx, index)) {
            Some(&i) => ensure!(
                kept.get(i) == Some(&record),
                "the rpc sent log {index} of {tx} twice, with different blocks or values"
            ),
            None => {
                at.insert((tx, index), kept.len());
                kept.push(record);
            }
        }
    }
    kept.sort_by_key(order);
    Ok(kept)
}

/// Sends signed bytes through the rpc. Only a refusal before relaying or a definitive node
/// rejection is a [`NotSent`]; anything else may have reached a pool.
async fn send_through(api: &dyn RelayApi, raw: &[u8]) -> Result<B256> {
    let answer = match api.send_raw(raw).await {
        Ok(answer) => answer,
        Err(status) if refused_before_sending(&status) => {
            let why = if status.code() == Code::Unimplemented {
                NOT_RELAYED.to_string()
            } else if let Some(hint) = status_hint(Upstream::Ethereum, &status) {
                format!("the rpc did not relay it: {hint} ({})", status.message())
            } else {
                format!("the rpc did not relay it ({:?}): {}", status.code(), status.message())
            };
            return Err(anyhow::Error::new(NotSent(why)));
        }
        Err(status) => return Err(relay_error("eth_sendRawTransaction", &status)),
    };
    if let Some(EthNodeError { code, message }) = answer.node_error {
        if is_definitive_rejection(&message) {
            return Err(anyhow::Error::new(NotSent(format!("{message} (code {code})"))));
        }
        bail!("eth_sendRawTransaction failed (code {code}): {message}");
    }
    let hash = hash_of(&answer.tx_hash, "transaction hash")?;
    ensure!(
        hash == keccak256(raw),
        "eth_sendRawTransaction: the rpc reported {hash}, not the hash of the signed transaction"
    );
    Ok(hash)
}

/// [`EthChain`] through the orderbook rpc, for this agent's party.
pub(crate) struct RelayChain {
    api: Arc<dyn RelayApi>,
    net: &'static EthNetwork,
    party: String,
}

impl RelayChain {
    /// Fails unless the pins are valid and the rpc relays this network's chain.
    pub(crate) async fn connect(
        net: &'static EthNetwork,
        party: &str,
        api: Arc<dyn RelayApi>,
    ) -> Result<Self> {
        net.check_pins()?;
        let head = api
            .head()
            .await
            .map_err(|s| relay_error("Ethereum", &s))?;
        ensure!(
            head.network == net.name && head.chain_id == net.eth_chain_id,
            "the rpc relays Ethereum for {:?} on chain {}, expected {} on chain {} ({}); nothing \
             is sent",
            head.network.chars().take(32).collect::<String>(),
            head.chain_id,
            net.name,
            net.eth_chain_id,
            net.eth_chain_name
        );
        Ok(Self {
            api,
            net,
            party: party.to_string(),
        })
    }

    fn own_party(&self, party: &str) -> Result<()> {
        ensure!(
            party == self.party,
            "the rpc relays the bridge of this agent's own party only"
        );
        Ok(())
    }

    async fn balance(&self, owner: Address, kind: EthBalanceKind, what: &str) -> Result<U256> {
        let amount = self
            .api
            .balance(owner, kind)
            .await
            .map_err(|s| relay_error(what, &s))?;
        u256_of(&amount, what)
    }

    fn receipt_of(&self, tx_hash: B256, answer: &GetEthReceiptResponse) -> Result<ReceiptInfo> {
        let block_hash = match answer.block_hash.as_slice() {
            [] => None,
            bytes => Some(hash_of(bytes, "block hash")?),
        };
        let logs = answer
            .logs
            .iter()
            .map(raw_log)
            .collect::<Result<Vec<_>>>()?;
        receipt_info_of(
            self.net,
            tx_hash,
            answer.block_number,
            block_hash,
            answer.success,
            &logs,
        )
    }
}

/// A log's transaction, block and index from the relay.
fn position_of(log: &EthLog) -> Result<(B256, u64, u64)> {
    Ok((
        hash_of(&log.tx_hash, "log transaction hash")?,
        log.block_number,
        log.log_index,
    ))
}

#[allow(clippy::double_must_use)]
#[async_trait]
impl EthChain for RelayChain {
    async fn block_number(&self) -> Result<u64> {
        let head = self
            .api
            .head()
            .await
            .map_err(|s| relay_error("eth_blockNumber", &s))?;
        Ok(head.block_number)
    }

    async fn receipt(&self, tx_hash: B256) -> Result<Option<ReceiptInfo>> {
        let answer = self
            .api
            .receipt(tx_hash)
            .await
            .map_err(|s| relay_error("eth_getTransactionReceipt", &s))?;
        if !answer.found {
            return Ok(None);
        }
        self.receipt_of(tx_hash, &answer).map(Some)
    }

    /// Relay errors are retried until the deadline; a receipt that cannot be decoded is returned
    /// as an error at once.
    async fn wait_receipt(&self, tx_hash: B256, timeout: Duration) -> Result<ReceiptInfo> {
        let deadline = tokio::time::Instant::now()
            .checked_add(timeout)
            .ok_or_else(|| anyhow!("receipt timeout of {}s is too long", timeout.as_secs()))?;
        let mut last_error: Option<String> = None;
        loop {
            match tokio::time::timeout_at(deadline, self.api.receipt(tx_hash)).await {
                Ok(Ok(answer)) if answer.found => return self.receipt_of(tx_hash, &answer),
                Ok(Ok(_)) | Err(_) => {}
                Ok(Err(status)) => {
                    let message = relay_error("receipt lookup", &status).to_string();
                    if last_error.as_deref() != Some(message.as_str()) {
                        tracing::warn!(tx = %tx_hash, error = %message, "receipt lookup failed; retrying");
                        last_error = Some(message);
                    }
                }
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                bail!(
                    "no receipt for {tx_hash} within {}s{}",
                    timeout.as_secs(),
                    last_error
                        .map(|e| format!(" (last error: {e})"))
                        .unwrap_or_default()
                );
            }
            let wake = now
                .checked_add(RECEIPT_POLL)
                .map_or(deadline, |t| t.min(deadline));
            tokio::time::sleep_until(wake).await;
        }
    }

    async fn tx_known(&self, tx_hash: B256) -> Result<bool> {
        self.api
            .tx_known(tx_hash)
            .await
            .map_err(|s| relay_error("eth_getTransactionByHash", &s))
    }

    async fn mined_nonce(&self, owner: Address) -> Result<u64> {
        self.api
            .nonce(owner, false)
            .await
            .map_err(|s| relay_error("eth_getTransactionCount", &s))
    }

    async fn pending_nonce(&self, owner: Address) -> Result<u64> {
        self.api
            .nonce(owner, true)
            .await
            .map_err(|s| relay_error("eth_getTransactionCount", &s))
    }

    async fn eth_balance(&self, owner: Address) -> Result<U256> {
        self.balance(owner, EthBalanceKind::Eth, "eth_getBalance").await
    }

    async fn max_gas_cost(&self, needs_approve: bool) -> Result<GasQuote> {
        let fees = self
            .api
            .fees()
            .await
            .map_err(|s| relay_error("estimate EIP-1559 fees", &s))?;
        let quoted = (
            u128_of(&fees.max_fee_per_gas, "max fee per gas")?,
            u128_of(&fees.max_priority_fee_per_gas, "max priority fee per gas")?,
        );
        max_gas_cost_at(quoted, needs_approve, &FeeCaps::of(self.net)?)
    }

    async fn usdc_balance(&self, owner: Address) -> Result<U256> {
        self.balance(owner, EthBalanceKind::Usdc, "USDC.balanceOf").await
    }

    async fn usdc_allowance(&self, owner: Address) -> Result<U256> {
        self.balance(owner, EthBalanceKind::UsdcXreserveAllowance, "USDC.allowance")
            .await
    }

    async fn preflight(&self, party: &str) -> Result<Vec<String>> {
        self.own_party(party)?;
        let net = self.net;
        let state = self
            .api
            .xreserve_state()
            .await
            .map_err(|s| relay_error("xReserve state", &s))?;
        ensure!(!state.paused, "xReserve is paused");
        ensure!(
            !state.canton_deposits_paused,
            "xReserve deposits to Canton (domain {CANTON_DOMAIN}) are paused"
        );
        ensure!(
            state.canton_registered,
            "Canton (domain {CANTON_DOMAIN}) is not registered on xReserve"
        );
        let remote_token = hash_of(&state.canton_remote_token, "remote token")?;
        ensure!(
            remote_token == b256(net.canton_remote_token),
            "xReserve maps USDC to {remote_token} on Canton, expected {}",
            net.canton_remote_token
        );
        match state.recipient_blocklisted {
            Some(true) => bail!("the Canton recipient {party} is blocklisted on xReserve"),
            Some(false) => Ok(Vec::new()),
            None => Ok(vec![
                "could not check the xReserve blocklist: the rpc could not read it".to_string(),
            ]),
        }
    }

    async fn find_deposits(
        &self,
        depositor: Option<Address>,
        party: &str,
        from_block: u64,
    ) -> Result<(u64, Vec<ObservedDeposit>)> {
        self.own_party(party)?;
        let net = self.net;
        let answer = self
            .api
            .find_deposits(depositor, from_block)
            .await
            .map_err(|s| relay_error("eth_getLogs DepositedToRemote", &s))?;
        let recipient = party_hash(party);
        let mut out = Vec::with_capacity(answer.logs.len());
        for log in &answer.logs {
            let raw = raw_log(log)?;
            ensure!(
                raw.topics.first() == Some(&IXReserve::DepositedToRemote::SIGNATURE_HASH),
                "the rpc sent a log that is not a DepositedToRemote"
            );
            let (tx_hash, block_number, log_index) = position_of(log)?;
            let deposit = observed_from_log(
                net,
                tx_hash,
                block_number,
                log_index,
                raw.address,
                &raw.topics,
                &raw.data,
            )?;
            let intent = &deposit.intent;
            ensure!(
                intent.remote_recipient == recipient
                    && intent.local_token == addr(net.usdc)
                    && depositor.is_none_or(|d| d == intent.local_depositor),
                "the rpc sent a deposit that does not match the query"
            );
            scanned(block_number, from_block, answer.latest_block)?;
            out.push(deposit);
        }
        let out = unique_logs(out, |d| (d.tx_hash, d.log_index), |d| (d.block_number, d.log_index, d.tx_hash))?;
        Ok((answer.latest_block, out))
    }

    async fn find_releases(&self, recipient: Address, from_block: u64) -> Result<Vec<Release>> {
        let net = self.net;
        let answer = self
            .api
            .find_releases(recipient, from_block)
            .await
            .map_err(|s| relay_error("eth_getLogs AttestationUsed", &s))?;
        let canton_depositor = addr(net.canton_rdd).into_word();
        let mut out = Vec::with_capacity(answer.logs.len());
        for log in &answer.logs {
            let raw = raw_log(log)?;
            ensure!(
                raw.address == addr(net.gateway_minter)
                    && raw.topics.first() == Some(&IGatewayMinter::AttestationUsed::SIGNATURE_HASH),
                "the rpc sent a log that is not a GatewayMinter AttestationUsed"
            );
            let event = IGatewayMinter::AttestationUsed::decode_raw_log(
                raw.topics.iter().copied(),
                &raw.data,
            )
            .context("decode AttestationUsed")?;
            ensure!(
                event.token == addr(net.usdc) && event.recipient == recipient,
                "the rpc sent a release that does not match the query"
            );
            if event.sourceDepositor != canton_depositor {
                continue;
            }
            let (tx_hash, block_number, log_index) = position_of(log)?;
            scanned(block_number, from_block, answer.latest_block)?;
            out.push(Release {
                tx_hash,
                log_index,
                block_number,
                transfer_spec_hash: event.transferSpecHash,
                source_domain: event.sourceDomain,
                value: event.value,
            });
        }
        unique_logs(out, |r| (r.tx_hash, r.log_index), |r| (r.block_number, r.log_index, r.tx_hash))
    }

    async fn broadcast_raw_bytes(&self, raw: &[u8]) -> Result<B256> {
        send_through(self.api.as_ref(), raw).await
    }

    async fn signer(&self, key: &str) -> Result<Box<dyn EthSigner>> {
        let key = parse_private_key(key)?;
        Ok(Box::new(RelaySigner {
            api: self.api.clone(),
            from: address_of(&key)?,
            key,
            chain_id: self.net.eth_chain_id,
            caps: FeeCaps::of(self.net)?,
            reuse: Mutex::new(Vec::new()),
            last_nonce: Mutex::new(None),
        }))
    }
}

/// Signs here with a local key; nonce, gas and fees come through the rpc.
struct RelaySigner {
    api: Arc<dyn RelayApi>,
    key: SigningKey,
    from: Address,
    chain_id: u64,
    caps: FeeCaps,
    /// Nonces of deposits recorded as not sent, for the next transaction.
    reuse: Mutex<Vec<u64>>,
    /// The nonce of the last transaction signed here.
    last_nonce: Mutex<Option<u64>>,
}

/// Never prints key material: only the address and chain.
impl fmt::Debug for RelaySigner {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RelaySigner")
            .field("from", &self.from)
            .field("chain_id", &self.chain_id)
            .finish_non_exhaustive()
    }
}

impl RelaySigner {
    async fn estimate(&self, to: Address, input: &Bytes, nonce: u64) -> Result<u64> {
        let request = EstimateEthGasRequest {
            from: self.from.to_vec(),
            to: to.to_vec(),
            input: input.to_vec(),
            nonce,
        };
        let mut attempt: u32 = 1;
        loop {
            let failure = match self.api.estimate_gas(request.clone()).await {
                Ok(EstimateEthGasResponse {
                    gas,
                    node_error: None,
                }) => return Ok(gas),
                Ok(EstimateEthGasResponse {
                    node_error: Some(e),
                    ..
                }) => anyhow!("{} (code {})", e.message, e.code),
                Err(status) if refused_before_sending(&status) => {
                    return Err(relay_error("eth_estimateGas", &status));
                }
                Err(status) => relay_error("eth_estimateGas", &status),
            };
            if attempt >= ESTIMATE_ATTEMPTS {
                return Err(failure).context("eth_estimateGas (the call would revert)");
            }
            tracing::debug!(error = %failure, attempt, "eth_estimateGas failed; retrying");
            attempt = attempt.saturating_add(1);
            tokio::time::sleep(ESTIMATE_RETRY).await;
        }
    }
}

#[allow(clippy::double_must_use)]
#[async_trait]
impl EthSigner for RelaySigner {
    fn from(&self) -> Address {
        self.from
    }

    async fn sign_call(&self, to: Address, input: Bytes) -> Result<SignedTx> {
        ensure!(
            to != Address::ZERO,
            "refusing to sign a call to the zero address"
        );
        let pending = self
            .api
            .nonce(self.from, true)
            .await
            .map_err(|s| relay_error("eth_getTransactionCount", &s))?;
        let mined = self
            .api
            .nonce(self.from, false)
            .await
            .map_err(|s| relay_error("eth_getTransactionCount", &s))?;
        ensure!(
            mined <= pending && pending <= mined.saturating_add(MAX_PENDING_AHEAD),
            "the rpc reports pending nonce {pending} against mined nonce {mined}: nothing was signed"
        );
        let last = *self
            .last_nonce
            .lock()
            .map_err(|_| anyhow!("nonce lock poisoned"))?;
        let reuse = std::mem::take(&mut *self.reuse.lock().map_err(|_| anyhow!("nonce lock poisoned"))?);
        let nonce = next_nonce(&reuse, mined, pending, last)?;
        let gas = self.estimate(to, &input, nonce).await?;
        let fees = self
            .api
            .fees()
            .await
            .map_err(|s| relay_error("estimate EIP-1559 fees", &s))?;
        let tx = TxEip1559 {
            chain_id: self.chain_id,
            nonce,
            gas_limit: with_margin(gas),
            max_fee_per_gas: u128_of(&fees.max_fee_per_gas, "max fee per gas")?,
            max_priority_fee_per_gas: u128_of(
                &fees.max_priority_fee_per_gas,
                "max priority fee per gas",
            )?,
            to: to.into(),
            value: U256::ZERO,
            access_list: Default::default(),
            input,
        };
        let signed = sign_checked(&self.key, tx, &self.caps)?;
        *self
            .last_nonce
            .lock()
            .map_err(|_| anyhow!("nonce lock poisoned"))? = Some(nonce);
        Ok(signed)
    }

    fn reuse_nonces(&self, nonces: Vec<u64>) {
        if let Ok(mut reuse) = self.reuse.lock() {
            *reuse = nonces;
        }
    }

    async fn broadcast(&self, tx: SignedTx) -> Result<()> {
        send_through(self.api.as_ref(), tx.raw()).await.map(|_| ())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use rust_decimal::Decimal;

    use alloy_primitives::LogData;
    use orderbook_proto::orderbook::XReserveAttestation;

    use super::super::chain::MAINNET;
    use super::super::eth::{IERC20, approve_calldata, is_not_sent, sign};
    use super::*;

    const PARTY: &str =
        "agent-1::1220b8a7c5e0f6a1d4b3c2e1f0a9b8c7d6e5f4a3b2c1d0e9f8a7b6c5d4e3f2a1b0c9";
    const DEPOSITOR: Address = Address::repeat_byte(0x11);
    const TX: B256 = B256::repeat_byte(0x22);

    /// The signer's key, made anew for each run, as an operator gives it: 0x and 64 hex digits.
    fn signer_key() -> String {
        format!("0x{}", hex::encode(test_keys::k256::scalar("cloud_agent.usdcx.relay_signer")))
    }

    #[derive(Default)]
    struct Fake {
        head: Option<GetEthHeadResponse>,
        receipts: VecDeque<Result<GetEthReceiptResponse, Status>>,
        nonce: u64,
        mined: Option<u64>,
        balance: String,
        fees: Option<GetEthFeesResponse>,
        state: Option<GetXReserveStateResponse>,
        logs: Option<FindEthLogsResponse>,
        estimates: VecDeque<Result<EstimateEthGasResponse, Status>>,
        sends: VecDeque<Result<SendEthRawTransactionResponse, Status>>,
        estimate_calls: u32,
        sent: Vec<Vec<u8>>,
        asked: Vec<String>,
        attested: Option<GetXReserveAttestationsResponse>,
        withdrawal: Option<GetXReserveWithdrawalResponse>,
        quote: Option<QuoteXReserveWithdrawalFeeResponse>,
    }

    struct FakeApi(Mutex<Fake>);

    impl FakeApi {
        fn new(fake: Fake) -> Arc<Self> {
            Arc::new(Self(Mutex::new(fake)))
        }
        fn with<T>(&self, f: impl FnOnce(&mut Fake) -> T) -> T {
            f(&mut self.0.lock().unwrap())
        }
    }

    fn unused() -> Status {
        Status::internal("not set in this test")
    }

    #[async_trait]
    impl RelayApi for FakeApi {
        async fn head(&self) -> Result<GetEthHeadResponse, Status> {
            self.with(|f| f.head.clone().ok_or_else(unused))
        }
        async fn receipt(&self, _: B256) -> Result<GetEthReceiptResponse, Status> {
            self.with(|f| f.receipts.pop_front().unwrap_or_else(|| Err(unused())))
        }
        async fn tx_known(&self, _: B256) -> Result<bool, Status> {
            Ok(true)
        }
        async fn nonce(&self, _: Address, pending: bool) -> Result<u64, Status> {
            self.with(|f| {
                f.asked.push(format!("nonce pending={pending}"));
                Ok(if pending { f.nonce } else { f.mined.unwrap_or(f.nonce) })
            })
        }
        async fn balance(&self, _: Address, kind: EthBalanceKind) -> Result<String, Status> {
            self.with(|f| {
                f.asked.push(format!("balance {kind:?}"));
                Ok(f.balance.clone())
            })
        }
        async fn fees(&self) -> Result<GetEthFeesResponse, Status> {
            self.with(|f| f.fees.clone().ok_or_else(unused))
        }
        async fn xreserve_state(&self) -> Result<GetXReserveStateResponse, Status> {
            self.with(|f| f.state.clone().ok_or_else(unused))
        }
        async fn find_deposits(
            &self,
            depositor: Option<Address>,
            from_block: u64,
        ) -> Result<FindEthLogsResponse, Status> {
            self.with(|f| {
                f.asked.push(format!("deposits {depositor:?} {from_block}"));
                f.logs.clone().ok_or_else(unused)
            })
        }
        async fn find_releases(
            &self,
            recipient: Address,
            from_block: u64,
        ) -> Result<FindEthLogsResponse, Status> {
            self.with(|f| {
                f.asked.push(format!("releases {recipient} {from_block}"));
                f.logs.clone().ok_or_else(unused)
            })
        }
        async fn estimate_gas(
            &self,
            _: EstimateEthGasRequest,
        ) -> Result<EstimateEthGasResponse, Status> {
            self.with(|f| {
                f.estimate_calls += 1;
                f.estimates.pop_front().unwrap_or_else(|| Err(unused()))
            })
        }
        async fn send_raw(&self, raw: &[u8]) -> Result<SendEthRawTransactionResponse, Status> {
            self.with(|f| {
                f.sent.push(raw.to_vec());
                f.sends.pop_front().unwrap_or_else(|| Err(unused()))
            })
        }
        async fn attestations(&self, tx: B256) -> Result<GetXReserveAttestationsResponse, Status> {
            self.with(|f| {
                f.asked.push(format!("attestations {tx}"));
                f.attested.clone().ok_or_else(unused)
            })
        }
        async fn withdrawal(&self, id: &str) -> Result<GetXReserveWithdrawalResponse, Status> {
            self.with(|f| {
                f.asked.push(format!("withdrawal {id}"));
                f.withdrawal.clone().ok_or_else(unused)
            })
        }
        async fn quote_fee(
            &self,
            recipient: Address,
            amount: String,
            fee_included: bool,
        ) -> Result<QuoteXReserveWithdrawalFeeResponse, Status> {
            self.with(|f| {
                f.asked.push(format!("quote {recipient} {amount} {fee_included}"));
                f.quote.clone().ok_or_else(unused)
            })
        }
    }

    fn mainnet_head() -> GetEthHeadResponse {
        GetEthHeadResponse {
            network: "mainnet".into(),
            chain_id: 1,
            block_number: 20_000_000,
        }
    }

    async fn chain(fake: Fake) -> (RelayChain, Arc<FakeApi>) {
        let api = FakeApi::new(Fake {
            head: Some(mainnet_head()),
            ..fake
        });
        let chain = RelayChain::connect(&MAINNET, PARTY, api.clone()).await.unwrap();
        (chain, api)
    }

    fn eth_log(address: Address, data: LogData, log_index: u64, block: u64) -> EthLog {
        EthLog {
            address: address.to_vec(),
            topics: data.topics().iter().map(|t| t.to_vec()).collect(),
            data: data.data.to_vec(),
            log_index,
            tx_hash: TX.to_vec(),
            block_number: block,
        }
    }

    fn deposit_event(recipient_party: &str) -> IXReserve::DepositedToRemote {
        IXReserve::DepositedToRemote {
            localToken: addr(MAINNET.usdc),
            value: U256::from(5_000_000u64),
            localDepositor: DEPOSITOR,
            remoteRecipient: party_hash(recipient_party),
            remoteDomain: CANTON_DOMAIN,
            remoteToken: b256(MAINNET.canton_remote_token),
            maxFee: U256::ZERO,
            hookData: Bytes::copy_from_slice(recipient_party.as_bytes()),
        }
    }

    fn release(source_depositor: Address, spec: u8, block: u64, index: u64) -> EthLog {
        let event = IGatewayMinter::AttestationUsed {
            token: addr(MAINNET.usdc),
            recipient: DEPOSITOR,
            transferSpecHash: B256::repeat_byte(spec),
            sourceDomain: CANTON_DOMAIN,
            sourceDepositor: source_depositor.into_word(),
            sourceSigner: B256::repeat_byte(0x66),
            value: U256::from(4_000_000u64),
        };
        eth_log(addr(MAINNET.gateway_minter), event.encode_log_data(), index, block)
    }

    fn fees() -> GetEthFeesResponse {
        GetEthFeesResponse {
            max_fee_per_gas: "30000000000".into(),
            max_priority_fee_per_gas: "1000000000".into(),
        }
    }

    #[tokio::test]
    async fn connecting_checks_the_network_and_chain() {
        for head in [
            GetEthHeadResponse {
                network: "testnet".into(),
                chain_id: 1,
                block_number: 1,
            },
            GetEthHeadResponse {
                network: "mainnet".into(),
                chain_id: 11155111,
                block_number: 1,
            },
        ] {
            let api = FakeApi::new(Fake {
                head: Some(head),
                ..Default::default()
            });
            let err = RelayChain::connect(&MAINNET, PARTY, api).await.err().unwrap();
            assert!(format!("{err:#}").contains("nothing is sent"), "{err:#}");
        }
        let (chain, _) = chain(Fake::default()).await;
        assert_eq!(chain.block_number().await.unwrap(), 20_000_000);
    }

    #[test]
    fn refusals_say_what_to_do() {
        let span = relay_error("eth_getLogs", &Status::permission_denied("request refused (code 4204)"));
        let text = format!("{span:#}");
        assert!(text.contains("30 days of Ethereum blocks or 1,000 logs") && text.contains("(code 4204)"), "{text}");
        let off = relay_error("x", &Status::permission_denied("request refused (code 4205)"));
        assert!(format!("{off:#}").contains("ETHEREUM_RPC_URL"));
        // Circle has no direct path: its hints never name ETHEREUM_RPC_URL.
        for status in [
            Status::permission_denied("request refused (code 4205)"),
            Status::permission_denied("request refused (code 4204)"),
            Status::unimplemented("unknown service"),
        ] {
            let text = format!("{:#}", circle_error("xReserve fee", &status));
            assert!(!text.contains("ETHEREUM_RPC_URL"), "{text}");
        }
        let limited = circle_error("x", &Status::permission_denied("request refused (code 4202)"));
        assert!(is_rate_limited(&limited) && is_rate_limited(&limited.context("payout")));
        assert!(!is_rate_limited(&relay_error("x", &Status::permission_denied("request refused (code 4204)"))));
        let unregistered = circle_error("x", &Status::permission_denied("request refused (code 4206)"));
        assert!(format!("{unregistered:#}").contains("onboarded agent parties only"));
        let elsewhere = relay_error("x", &Status::failed_precondition("not available on this network"));
        assert!(format!("{elsewhere:#}").contains("MainNet and TestNet only"));
        let other = relay_error("x", &Status::permission_denied("request refused (code 4203)"));
        assert_eq!(format!("{other:#}"), "x through the rpc failed (PermissionDenied): request refused (code 4203)");
    }

    #[tokio::test]
    async fn an_old_rpc_says_how_to_go_on() {
        struct Old;
        #[async_trait]
        impl RelayApi for Old {
            async fn head(&self) -> Result<GetEthHeadResponse, Status> {
                Err(Status::unimplemented("unknown service"))
            }
            async fn receipt(&self, _: B256) -> Result<GetEthReceiptResponse, Status> { Err(unused()) }
            async fn tx_known(&self, _: B256) -> Result<bool, Status> { Err(unused()) }
            async fn nonce(&self, _: Address, _: bool) -> Result<u64, Status> { Err(unused()) }
            async fn balance(&self, _: Address, _: EthBalanceKind) -> Result<String, Status> { Err(unused()) }
            async fn fees(&self) -> Result<GetEthFeesResponse, Status> { Err(unused()) }
            async fn xreserve_state(&self) -> Result<GetXReserveStateResponse, Status> { Err(unused()) }
            async fn find_deposits(&self, _: Option<Address>, _: u64) -> Result<FindEthLogsResponse, Status> { Err(unused()) }
            async fn find_releases(&self, _: Address, _: u64) -> Result<FindEthLogsResponse, Status> { Err(unused()) }
            async fn estimate_gas(&self, _: EstimateEthGasRequest) -> Result<EstimateEthGasResponse, Status> { Err(unused()) }
            async fn send_raw(&self, _: &[u8]) -> Result<SendEthRawTransactionResponse, Status> {
                Err(Status::unimplemented("unknown service"))
            }
            async fn attestations(&self, _: B256) -> Result<GetXReserveAttestationsResponse, Status> { Err(unused()) }
            async fn withdrawal(&self, _: &str) -> Result<GetXReserveWithdrawalResponse, Status> { Err(unused()) }
            async fn quote_fee(&self, _: Address, _: String, _: bool) -> Result<QuoteXReserveWithdrawalFeeResponse, Status> { Err(unused()) }
        }
        let err = RelayChain::connect(&MAINNET, PARTY, Arc::new(Old)).await.err().unwrap();
        assert!(format!("{err:#}").contains("ETHEREUM_RPC_URL"), "{err:#}");
        let err = send_through(&Old, &[0x02, 0x01]).await.unwrap_err();
        assert!(is_not_sent(&err), "{err:#}");
    }

    #[tokio::test]
    async fn a_receipt_is_decoded_from_the_relayed_logs() {
        let usdc = addr(MAINNET.usdc);
        let approval = IERC20::Approval {
            owner: DEPOSITOR,
            spender: addr(MAINNET.xreserve),
            value: U256::from(5_000_000u64),
        };
        let receipt = GetEthReceiptResponse {
            found: true,
            block_number: Some(77),
            block_hash: B256::repeat_byte(0x33).to_vec(),
            success: true,
            logs: vec![
                eth_log(usdc, approval.encode_log_data(), 0, 77),
                eth_log(addr(MAINNET.xreserve), deposit_event(PARTY).encode_log_data(), 1, 77),
            ],
        };
        let (chain, _) = chain(Fake {
            receipts: VecDeque::from([
                Ok(GetEthReceiptResponse::default()),
                Ok(receipt),
            ]),
            ..Default::default()
        })
        .await;
        assert_eq!(chain.receipt(TX).await.unwrap(), None);
        let info = chain.receipt(TX).await.unwrap().unwrap();
        assert_eq!(info.block_number, Some(77));
        assert!(info.success && info.approves_xreserve);
        let deposit = info.deposit().unwrap();
        assert_eq!(deposit.intent.remote_recipient, party_hash(PARTY));
        assert_eq!(deposit.log_index, 1);
        assert_eq!(info.deposits_to(PARTY).len(), 1);
    }

    #[tokio::test]
    async fn waiting_for_a_receipt_retries_relay_errors() {
        let mined = GetEthReceiptResponse {
            found: true,
            block_number: Some(9),
            success: true,
            ..Default::default()
        };
        let (chain, _) = chain(Fake {
            receipts: VecDeque::from([
                Err(Status::unavailable("node down")),
                Ok(GetEthReceiptResponse::default()),
                Ok(mined),
            ]),
            ..Default::default()
        })
        .await;
        tokio::time::pause();
        let info = chain.wait_receipt(TX, Duration::from_secs(60)).await.unwrap();
        assert_eq!(info.block_number, Some(9));
    }

    #[tokio::test]
    async fn deposits_must_match_the_query() {
        let good = eth_log(addr(MAINNET.xreserve), deposit_event(PARTY).encode_log_data(), 4, 100);
        let (chain, api) = chain(Fake {
            logs: Some(FindEthLogsResponse {
                latest_block: 120,
                logs: vec![good.clone()],
            }),
            ..Default::default()
        })
        .await;
        let (latest, found) = chain.find_deposits(Some(DEPOSITOR), PARTY, 90).await.unwrap();
        assert_eq!((latest, found.len()), (120, 1));
        assert_eq!(found[0].block_number, 100);
        assert_eq!(api.with(|f| f.asked.last().cloned()).unwrap(), format!("deposits Some({DEPOSITOR}) 90"));
        // Another depositor than asked for, another party, or another party's query.
        let err = chain
            .find_deposits(Some(Address::repeat_byte(0x99)), PARTY, 90)
            .await
            .unwrap_err();
        assert!(format!("{err:#}").contains("does not match"), "{err:#}");
        assert!(chain.find_deposits(None, "other::1220ab", 90).await.is_err());
        let other = eth_log(
            addr(MAINNET.xreserve),
            deposit_event("other::1220ab").encode_log_data(),
            4,
            100,
        );
        api.with(|f| f.logs = Some(FindEthLogsResponse { latest_block: 120, logs: vec![other] }));
        assert!(chain.find_deposits(None, PARTY, 90).await.is_err());
        // A log from another contract.
        let mut elsewhere = good;
        elsewhere.address = Address::repeat_byte(0x44).to_vec();
        api.with(|f| f.logs = Some(FindEthLogsResponse { latest_block: 120, logs: vec![elsewhere] }));
        assert!(chain.find_deposits(None, PARTY, 90).await.is_err());
    }

    #[tokio::test]
    async fn releases_keep_canton_ones_oldest_first() {
        let rdd = addr(MAINNET.canton_rdd);
        let (chain, _) = chain(Fake {
            logs: Some(FindEthLogsResponse {
                latest_block: 300,
                logs: vec![
                    release(rdd, 0xb2, 250, 1),
                    release(Address::repeat_byte(0x77), 0xb3, 200, 0),
                    release(rdd, 0xb1, 200, 5),
                ],
            }),
            ..Default::default()
        })
        .await;
        let found = chain.find_releases(DEPOSITOR, 150).await.unwrap();
        let specs: Vec<B256> = found.iter().map(|r| r.transfer_spec_hash).collect();
        assert_eq!(specs, vec![B256::repeat_byte(0xb1), B256::repeat_byte(0xb2)]);
        assert_eq!(found[0].value, U256::from(4_000_000u64));
        // A release to another recipient than asked for is refused.
        assert!(chain.find_releases(Address::repeat_byte(0x12), 150).await.is_err());
    }

    #[tokio::test]
    async fn the_preflight_checks_the_relayed_state() {
        let state = GetXReserveStateResponse {
            paused: false,
            canton_deposits_paused: false,
            canton_registered: true,
            canton_remote_token: b256(MAINNET.canton_remote_token).to_vec(),
            recipient_blocklisted: None,
        };
        let (chain, api) = chain(Fake {
            state: Some(state.clone()),
            ..Default::default()
        })
        .await;
        let warnings = chain.preflight(PARTY).await.unwrap();
        assert_eq!(warnings.len(), 1);
        assert!(warnings[0].contains("blocklist"));
        assert!(chain.preflight("other::1220ab").await.is_err());
        for (bad, text) in [
            (GetXReserveStateResponse { paused: true, ..state.clone() }, "paused"),
            (GetXReserveStateResponse { canton_registered: false, ..state.clone() }, "not registered"),
            (GetXReserveStateResponse { canton_remote_token: vec![7; 32], ..state.clone() }, "maps USDC"),
            (GetXReserveStateResponse { recipient_blocklisted: Some(true), ..state.clone() }, "blocklisted"),
        ] {
            api.with(|f| f.state = Some(bad));
            let err = chain.preflight(PARTY).await.unwrap_err();
            assert!(format!("{err:#}").contains(text), "{err:#}");
        }
    }

    #[tokio::test]
    async fn balances_ask_for_their_kind() {
        let (chain, api) = chain(Fake {
            balance: "5000000".into(),
            ..Default::default()
        })
        .await;
        assert_eq!(chain.usdc_balance(DEPOSITOR).await.unwrap(), U256::from(5_000_000u64));
        assert_eq!(chain.usdc_allowance(DEPOSITOR).await.unwrap(), U256::from(5_000_000u64));
        assert_eq!(
            api.with(|f| f.asked.clone()),
            vec!["balance Usdc".to_string(), "balance UsdcXreserveAllowance".to_string()]
        );
        api.with(|f| f.balance = "-1".into());
        assert!(chain.eth_balance(DEPOSITOR).await.is_err());
    }

    // A payout is counted from each release once: one key sent twice with another block is refused
    #[test]
    fn logs_are_kept_once_per_key_and_a_key_with_two_blocks_is_refused() {
        let release = |tx: u8, index: u64, block: u64| Release {
            tx_hash: B256::repeat_byte(tx),
            log_index: index,
            block_number: block,
            transfer_spec_hash: B256::repeat_byte(0x55),
            source_domain: 0,
            value: U256::from(10u64),
        };
        let unique = |records| unique_logs(records, |r: &Release| (r.tx_hash, r.log_index), |r| (r.block_number, r.log_index, r.tx_hash));
        let kept = unique(vec![release(2, 0, 9), release(1, 0, 8), release(2, 0, 9), release(1, 1, 8)]).unwrap();
        let keys: Vec<(u64, u64)> = kept.iter().map(|r| (r.block_number, r.log_index)).collect();
        assert_eq!(keys, vec![(8, 0), (8, 1), (9, 0)]);
        let err = unique(vec![release(1, 0, 8), release(3, 0, 8), release(1, 0, 9)]).unwrap_err();
        assert!(format!("{err:#}").contains("twice, with different blocks or values"), "{err:#}");
        let mut more = release(1, 0, 8);
        more.value = U256::from(11u64);
        assert!(unique(vec![release(1, 0, 8), more]).is_err());
    }

    #[tokio::test]
    async fn the_signer_fills_from_the_relay_and_signs_here() {
        let (chain, api) = chain(Fake {
            nonce: 7,
            fees: Some(fees()),
            estimates: VecDeque::from([
                Ok(EstimateEthGasResponse { gas: 0, node_error: Some(EthNodeError { code: 3, message: "allowance".into() }) }),
                Ok(EstimateEthGasResponse { gas: 50_000, node_error: None }),
                Ok(EstimateEthGasResponse { gas: 50_000, node_error: None }),
                Ok(EstimateEthGasResponse { gas: 50_000, node_error: None }),
            ]),
            ..Default::default()
        })
        .await;
        tokio::time::pause();
        let signer = chain.signer(&signer_key()).await.unwrap();
        let usdc = addr(MAINNET.usdc);
        let input = approve_calldata(&MAINNET, U256::from(1u64));
        let first = signer.sign_call(usdc, input.clone()).await.unwrap();
        // Signing is deterministic: the same transaction signed directly gives the same bytes.
        let key = parse_private_key(&signer_key()).unwrap();
        let expected = TxEip1559 {
            chain_id: 1,
            nonce: 7,
            gas_limit: 60_000,
            max_fee_per_gas: 30_000_000_000,
            max_priority_fee_per_gas: 1_000_000_000,
            to: usdc.into(),
            value: U256::ZERO,
            access_list: Default::default(),
            input,
        };
        let (hash, raw) = sign(&key, expected);
        assert_eq!((first.hash, first.raw()), (hash, &raw));
        assert_eq!(first.hash, keccak256(first.raw()));
        assert_eq!(signer.from(), address_of(&key).unwrap());
        // A node that lags never makes the next nonce repeat this one.
        let second = signer.sign_call(usdc, approve_calldata(&MAINNET, U256::from(2u64))).await.unwrap();
        assert_eq!(second.nonce, 8);
        assert_eq!(api.with(|f| f.estimate_calls), 3);
        // An unsent deposit's nonce no transaction used is taken again, once
        signer.reuse_nonces(vec![7]);
        let again = signer.sign_call(usdc, approve_calldata(&MAINNET, U256::from(3u64))).await.unwrap();
        assert_eq!(again.nonce, 7);
        let key = parse_private_key(&signer_key()).unwrap();
        let shown = RelaySigner {
            api: chain.api.clone(),
            from: address_of(&key).unwrap(),
            key,
            chain_id: 1,
            caps: FeeCaps::of(&MAINNET).unwrap(),
            reuse: Mutex::new(Vec::new()),
            last_nonce: Mutex::new(None),
        };
        assert!(!format!("{shown:?}").contains(&signer_key()[2..18]));
    }

    #[tokio::test]
    async fn a_refused_estimate_is_not_retried() {
        let (chain, api) = chain(Fake {
            estimates: VecDeque::from([Err(Status::permission_denied("request refused (code 4203)"))]),
            ..Default::default()
        })
        .await;
        let signer = chain.signer(&signer_key()).await.unwrap();
        let err = signer.sign_call(addr(MAINNET.usdc), Bytes::from_static(&[1, 2])).await.unwrap_err();
        assert!(format!("{err:#}").contains("4203"), "{err:#}");
        assert_eq!(api.with(|f| f.estimate_calls), 1);
    }

    #[tokio::test]
    async fn sends_say_whether_they_may_have_reached_a_pool() {
        let raw = [0x02u8, 0xc0, 0x01];
        let ok = SendEthRawTransactionResponse { tx_hash: keccak256(raw).to_vec(), node_error: None };
        let node = |message: &str| SendEthRawTransactionResponse {
            tx_hash: Vec::new(),
            node_error: Some(EthNodeError { code: -32000, message: message.into() }),
        };
        let (chain, _) = chain(Fake {
            sends: VecDeque::from([
                Ok(ok),
                Ok(node("insufficient funds for gas * price + value")),
                Ok(node("already known")),
                Err(Status::permission_denied("request refused (code 4203)")),
                Err(Status::unavailable("upstream timed out")),
                Err(Status::deadline_exceeded("the rpc did not answer")),
                Ok(SendEthRawTransactionResponse { tx_hash: vec![9; 32], node_error: None }),
            ]),
            ..Default::default()
        })
        .await;
        assert_eq!(chain.broadcast_raw_bytes(&raw).await.unwrap(), keccak256(raw));
        for not_sent in [true, false, true, false, false, false] {
            let err = chain.broadcast_raw_bytes(&raw).await.unwrap_err();
            assert_eq!(is_not_sent(&err), not_sent, "{err:#}");
        }
    }

    #[test]
    fn numbers_from_the_relay_are_strict() {
        assert_eq!(u256_of("0", "x").unwrap(), U256::ZERO);
        assert!(u256_of("", "x").is_err());
        assert!(u256_of("1e6", "x").is_err());
        assert!(u256_of("0x10", "x").is_err());
        assert!(u256_of(&"9".repeat(80), "x").is_err());
        assert!(u128_of(&U256::MAX.to_string(), "x").is_err());
        assert!(hash_of(&[0; 31], "x").is_err());
        assert!(address_from(&[0; 21], "x").is_err());
        let mut log = eth_log(addr(MAINNET.xreserve), deposit_event(PARTY).encode_log_data(), 0, 1);
        log.topics.push(vec![0; 32]);
        assert!(raw_log(&log).is_err());
    }

    fn gas(gas: u64) -> Result<EstimateEthGasResponse, Status> {
        Ok(EstimateEthGasResponse { gas, node_error: None })
    }

    #[tokio::test]
    async fn nonces_ask_for_their_kind() {
        let (chain, api) = chain(Fake { nonce: 9, mined: Some(7), ..Default::default() }).await;
        assert_eq!(chain.mined_nonce(DEPOSITOR).await.unwrap(), 7);
        assert_eq!(chain.pending_nonce(DEPOSITOR).await.unwrap(), 9);
        assert_eq!(
            api.with(|f| f.asked.clone()),
            vec!["nonce pending=false".to_string(), "nonce pending=true".to_string()]
        );
    }

    #[tokio::test]
    async fn the_pending_nonce_stays_near_the_mined_one() {
        let usdc = addr(MAINNET.usdc);
        for (pending, mined, ok) in [(40, 24, true), (5, 5, true), (40, 23, false), (40, 41, false)] {
            let (chain, api) = chain(Fake {
                nonce: pending,
                mined: Some(mined),
                fees: Some(fees()),
                estimates: VecDeque::from([gas(50_000)]),
                ..Default::default()
            })
            .await;
            let signer = chain.signer(&signer_key()).await.unwrap();
            match signer.sign_call(usdc, Bytes::from_static(&[1])).await {
                Ok(tx) => assert!(ok && tx.nonce == pending),
                Err(e) => assert!(!ok && format!("{e:#}").contains("nothing was signed"), "{e:#}"),
            }
            assert_eq!(api.with(|f| f.estimate_calls), u32::from(ok));
        }
    }

    #[tokio::test]
    async fn the_signer_refuses_relayed_gas_and_fees_out_of_range() {
        let usdc = addr(MAINNET.usdc);
        let tip_above_cap = GetEthFeesResponse {
            max_fee_per_gas: "1000".into(),
            max_priority_fee_per_gas: "1001".into(),
        };
        for (estimate, answer, text) in [
            (0, fees(), "gas limit 0 "),
            (900_000, fees(), "gas limit 1080000 "),
            (50_000, tip_above_cap, "priority fee"),
        ] {
            let (chain, api) = chain(Fake {
                fees: Some(answer),
                estimates: VecDeque::from([gas(estimate)]),
                ..Default::default()
            })
            .await;
            let signer = chain.signer(&signer_key()).await.unwrap();
            let err = signer.sign_call(usdc, Bytes::from_static(&[1])).await.unwrap_err();
            assert!(format!("{err:#}").contains(text), "{err:#}");
            assert!(api.with(|f| f.sent.is_empty()));
        }
    }

    #[tokio::test]
    async fn an_unanswered_call_may_have_been_sent() {
        tokio::time::pause();
        let call = std::future::pending::<Result<tonic::Response<()>, Status>>();
        let status = bounded(Duration::from_secs(5), call).await.unwrap_err();
        assert_eq!(status.code(), Code::DeadlineExceeded);
        assert!(!refused_before_sending(&status));
    }

    #[tokio::test]
    async fn estimates_retry_node_and_transport_errors_only() {
        let revert = || {
            Ok(EstimateEthGasResponse {
                gas: 0,
                node_error: Some(EthNodeError { code: 3, message: "execution reverted".into() }),
            })
        };
        type Answers = Vec<Result<EstimateEthGasResponse, Status>>;
        let cases: Vec<(Answers, u32, bool)> = vec![
            (vec![revert(), revert(), revert(), gas(50_000)], 3, false),
            (vec![Err(Status::unavailable("busy")), Err(Status::deadline_exceeded("slow")), gas(50_000)], 3, true),
            (vec![Err(Status::unavailable("busy")), Err(Status::invalid_argument("request refused (code 4201)"))], 2, false),
            (vec![Err(Status::failed_precondition("not ready")), gas(50_000)], 1, false),
            (vec![Err(Status::unauthenticated("token")), gas(50_000)], 1, false),
        ];
        tokio::time::pause();
        for (answers, calls, signed) in cases {
            let (chain, api) = chain(Fake {
                fees: Some(fees()),
                estimates: answers.into(),
                ..Default::default()
            })
            .await;
            let signer = chain.signer(&signer_key()).await.unwrap();
            let result = signer.sign_call(addr(MAINNET.usdc), Bytes::from_static(&[1])).await;
            assert_eq!((result.is_ok(), api.with(|f| f.estimate_calls)), (signed, calls));
            if calls == 3 && !signed {
                assert!(format!("{:#}", result.unwrap_err()).contains("would revert"));
            }
        }
    }

    #[tokio::test]
    async fn waiting_for_a_receipt_ends_at_its_deadline() {
        let (chain, _) = chain(Fake {
            receipts: VecDeque::from([Ok(GetEthReceiptResponse::default())]),
            ..Default::default()
        })
        .await;
        tokio::time::pause();
        let err = chain.wait_receipt(TX, Duration::from_secs(60)).await.unwrap_err();
        let text = format!("{err:#}");
        assert!(text.contains("within 60s") && text.contains("last error"), "{text}");
    }

    #[tokio::test]
    async fn relayed_deposits_are_in_range_sorted_and_unique() {
        let at = |index, block| {
            eth_log(addr(MAINNET.xreserve), deposit_event(PARTY).encode_log_data(), index, block)
        };
        let logs = vec![at(7, 110), at(4, 100), at(4, 100), at(1, 120), at(2, 90)];
        let (chain, api) = chain(Fake {
            logs: Some(FindEthLogsResponse { latest_block: 120, logs }),
            ..Default::default()
        })
        .await;
        let (_, found) = chain.find_deposits(None, PARTY, 90).await.unwrap();
        let order: Vec<(u64, u64)> = found.iter().map(|d| (d.block_number, d.log_index)).collect();
        assert_eq!(order, vec![(90, 2), (100, 4), (110, 7), (120, 1)]);
        let mut other_token = deposit_event(PARTY);
        other_token.localToken = Address::repeat_byte(0x55);
        let other_token = eth_log(addr(MAINNET.xreserve), other_token.encode_log_data(), 1, 100);
        for (bad, text) in [
            (at(1, 89), "outside the scanned blocks"),
            (at(1, 121), "outside the scanned blocks"),
            (other_token, "does not match"),
        ] {
            api.with(|f| f.logs = Some(FindEthLogsResponse { latest_block: 120, logs: vec![bad] }));
            let err = chain.find_deposits(None, PARTY, 90).await.unwrap_err();
            assert!(format!("{err:#}").contains(text), "{err:#}");
        }
    }

    #[tokio::test]
    async fn relayed_releases_are_in_range_unique_and_from_the_minter() {
        let rdd = addr(MAINNET.canton_rdd);
        let twice = vec![release(rdd, 0xb1, 200, 5), release(rdd, 0xb1, 200, 5)];
        let (chain, api) = chain(Fake {
            logs: Some(FindEthLogsResponse { latest_block: 300, logs: twice }),
            ..Default::default()
        })
        .await;
        assert_eq!(chain.find_releases(DEPOSITOR, 150).await.unwrap().len(), 1);
        let mut elsewhere = release(rdd, 0xb1, 200, 5);
        elsewhere.address = Address::repeat_byte(0x44).to_vec();
        let other_token = IGatewayMinter::AttestationUsed {
            token: Address::repeat_byte(0x55),
            recipient: DEPOSITOR,
            transferSpecHash: B256::repeat_byte(0xb1),
            sourceDomain: CANTON_DOMAIN,
            sourceDepositor: rdd.into_word(),
            sourceSigner: B256::repeat_byte(0x66),
            value: U256::from(1u64),
        };
        let other_token = eth_log(addr(MAINNET.gateway_minter), other_token.encode_log_data(), 0, 200);
        for (bad, text) in [
            (release(rdd, 0xb1, 149, 0), "outside the scanned blocks"),
            (release(rdd, 0xb1, 301, 0), "outside the scanned blocks"),
            (elsewhere, "not a GatewayMinter"),
            (other_token, "does not match"),
        ] {
            api.with(|f| f.logs = Some(FindEthLogsResponse { latest_block: 300, logs: vec![bad] }));
            let err = chain.find_releases(DEPOSITOR, 150).await.unwrap_err();
            assert!(format!("{err:#}").contains(text), "{err:#}");
        }
    }

    #[tokio::test]
    async fn circle_answers_must_be_for_this_network() {
        use super::super::circle::{attestations_by_tx, tx_attested, withdrawal};
        let attested = |network: &str| GetXReserveAttestationsResponse {
            attestations: vec![XReserveAttestation {
                remote_domain: Some(CANTON_DOMAIN),
                payload: "0x01".into(),
                message_hash: "0xaa".into(),
            }],
            network: network.into(),
        };
        let found = |found: bool, network: &str| GetXReserveWithdrawalResponse {
            found,
            status: "pending".into(),
            transfer_spec_hashes: Vec::new(),
            network: network.into(),
        };
        let api = FakeApi::new(Fake {
            attested: Some(attested("mainnet")),
            withdrawal: Some(found(true, "mainnet")),
            ..Default::default()
        });
        let tx = TX.to_string();
        assert_eq!(attestations_by_tx(api.as_ref(), "mainnet", &tx).await.unwrap().len(), 1);
        assert!(tx_attested(api.as_ref(), "mainnet", &tx).await.unwrap());
        let known = withdrawal(api.as_ref(), "mainnet", " 0a1b-2c ").await.unwrap();
        assert_eq!(known.map(|w| w.status), Some("pending".to_string()));
        assert_eq!(api.with(|f| f.asked.last().cloned()).unwrap(), "withdrawal 0a1b-2c");
        for (served, text) in [("testnet", "for testnet, not mainnet"), ("", "for another network")] {
            api.with(|f| {
                f.attested = Some(attested(served));
                f.withdrawal = Some(found(true, served));
            });
            let err = tx_attested(api.as_ref(), "mainnet", &tx).await.unwrap_err();
            assert!(format!("{err:#}").contains(text), "{err:#}");
            assert!(withdrawal(api.as_ref(), "mainnet", "0a1b").await.is_err());
        }
        api.with(|f| f.withdrawal = Some(found(false, "mainnet")));
        assert!(withdrawal(api.as_ref(), "mainnet", "0a1b").await.unwrap().is_none());
        // An id not of a withdrawal id's form is unknown without asking.
        let asked = api.with(|f| f.asked.len());
        for id in ["", "../v1/info", "a b", &"a".repeat(65)] {
            assert!(withdrawal(api.as_ref(), "mainnet", id).await.unwrap().is_none(), "{id}");
        }
        assert_eq!(api.with(|f| f.asked.len()), asked);
    }

    #[tokio::test]
    async fn circle_fee_quotes_are_bounded() {
        use super::super::circle::quote_withdrawal_fee;
        let quote = |fee: &str, network: &str| QuoteXReserveWithdrawalFeeResponse {
            fee: fee.into(),
            network: network.into(),
        };
        let api = FakeApi::new(Fake {
            quote: Some(quote("2.5", "mainnet")),
            ..Default::default()
        });
        let to = DEPOSITOR.to_string();
        let hundred = Decimal::new(10_000, 2);
        let fee = quote_withdrawal_fee(api.as_ref(), "mainnet", &to, hundred, true).await.unwrap();
        assert_eq!(fee, Decimal::new(25, 1));
        assert_eq!(api.with(|f| f.asked.last().cloned()).unwrap(), format!("quote {DEPOSITOR} 100 true"));
        quote_withdrawal_fee(api.as_ref(), "mainnet", &to, hundred, false).await.unwrap();
        assert_eq!(api.with(|f| f.asked.last().cloned()).unwrap(), format!("quote {DEPOSITOR} 100 false"));
        let thousand = Decimal::new(1_000, 0);
        api.with(|f| f.quote = Some(quote("50", "mainnet")));
        assert!(quote_withdrawal_fee(api.as_ref(), "mainnet", &to, thousand, false).await.is_ok());
        for (answer, amount, text) in [
            (quote("100", "mainnet"), hundred, "out of range"),
            (quote("50.000001", "mainnet"), thousand, "out of range"),
            (quote("1", "testnet"), hundred, "for testnet, not mainnet"),
        ] {
            api.with(|f| f.quote = Some(answer));
            let err = quote_withdrawal_fee(api.as_ref(), "mainnet", &to, amount, false).await.unwrap_err();
            assert!(format!("{err:#}").contains(text), "{err:#}");
        }
    }
}
