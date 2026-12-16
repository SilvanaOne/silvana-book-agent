//! The calls of alloy's provider that the bridge makes, copied from alloy-provider 1.7 onto alloy's
//! own JSON-RPC client. The provider itself needs alloy's signers, and they need k256 0.13.

#![cfg_attr(
    not(test),
    allow(renamed_and_removed_lints),
    deny(
        clippy::unwrap_used,
        clippy::expect_used,
        clippy::panic,
        clippy::unreachable,
        clippy::todo,
        clippy::unimplemented,
        clippy::indexing_slicing,
        clippy::string_slice,
        clippy::unchecked_duration_subtraction,
        clippy::arithmetic_side_effects,
        clippy::print_stdout,
        clippy::print_stderr,
        clippy::dbg_macro,
        clippy::disallowed_methods
    ),
    warn(renamed_and_removed_lints)
)]

use std::task::{Context, Poll};

use alloy_json_rpc::{RequestPacket, ResponsePacket};
use alloy_primitives::{Address, B256, Bytes, U64, U256, hex};
use alloy_rpc_client::RpcClient;
use alloy_rpc_types_eth::{
    Block, FeeHistory, Filter, Log, Transaction, TransactionReceipt, TransactionRequest,
};
use alloy_sol_types::SolCall;
use alloy_transport::{
    RpcError, TransportError, TransportErrorKind, TransportFut, TransportResult,
};
use alloy_transport_http::Http;
use tower_service::Service;
use tracing::dispatcher::{Dispatch, with_default};

/// alloy's constants for its default fee estimate.
const EIP1559_FEE_ESTIMATION_PAST_BLOCKS: u64 = 10;
const EIP1559_BASE_FEE_MULTIPLIER: u128 = 2;
const EIP1559_FEE_ESTIMATION_REWARD_PERCENTILE: f64 = 20.0;
const EIP1559_MIN_PRIORITY_FEE: u128 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Eip1559Estimation {
    pub max_fee_per_gas: u128,
    pub max_priority_fee_per_gas: u128,
}

#[derive(Clone)]
pub struct Provider {
    client: RpcClient,
}

impl Provider {
    pub fn new(client: RpcClient) -> Self {
        Self { client }
    }

    pub fn http(client: reqwest::Client, url: reqwest::Url) -> Self {
        let http = Http::with_client(client, url);
        let is_local = http.guess_local();
        Self::new(RpcClient::new(Node(http), is_local))
    }

    pub async fn get_chain_id(&self) -> TransportResult<u64> {
        let id: U64 = self.client.request_noparams("eth_chainId").await?;
        Ok(id.to())
    }

    pub async fn get_block_number(&self) -> TransportResult<u64> {
        let number: U64 = self.client.request_noparams("eth_blockNumber").await?;
        Ok(number.to())
    }

    pub async fn get_balance(&self, address: Address) -> TransportResult<U256> {
        let params = (address, "latest");
        self.client.request("eth_getBalance", params).await
    }

    /// `block` is `latest` for mined transactions only, `pending` to count the mempool too.
    pub async fn get_transaction_count(
        &self,
        address: Address,
        block: &'static str,
    ) -> TransportResult<u64> {
        let params = (address, block);
        let count: U64 = self
            .client
            .request("eth_getTransactionCount", params)
            .await?;
        Ok(count.to())
    }

    pub async fn get_transaction_receipt(
        &self,
        hash: B256,
    ) -> TransportResult<Option<TransactionReceipt>> {
        self.client
            .request("eth_getTransactionReceipt", (hash,))
            .await
    }

    pub async fn get_transaction_by_hash(
        &self,
        hash: B256,
    ) -> TransportResult<Option<Transaction>> {
        self.client
            .request("eth_getTransactionByHash", (hash,))
            .await
    }

    pub async fn get_logs(&self, filter: &Filter) -> TransportResult<Vec<Log>> {
        self.client.request("eth_getLogs", (filter.clone(),)).await
    }

    pub async fn send_raw_transaction(&self, encoded_tx: &[u8]) -> TransportResult<B256> {
        let rlp_hex = hex::encode_prefixed(encoded_tx);
        self.client
            .request("eth_sendRawTransaction", (rlp_hex,))
            .await
    }

    /// On the pending block, so that a deposit sees the approval sent just before it.
    pub async fn estimate_gas(&self, tx: TransactionRequest) -> TransportResult<u64> {
        let gas: U64 = self
            .client
            .request("eth_estimateGas", (tx, "pending"))
            .await?;
        Ok(gas.to())
    }

    /// Calls a view function as alloy-contract does, with its error for an address without code.
    pub async fn call<C: SolCall>(&self, contract: Address, call: C) -> anyhow::Result<C::Return> {
        let tx = TransactionRequest::default()
            .to(contract)
            .input(Bytes::from(call.abi_encode()).into());
        let data: Bytes = self.client.request("eth_call", (tx, "latest")).await?;
        C::abi_decode_returns(&data).map_err(|error| {
            let error = anyhow::Error::new(error);
            if !data.is_empty() {
                return error;
            }
            let name = C::SIGNATURE.split('(').next().unwrap_or(C::SIGNATURE);
            error.context(format!(
                "contract call to `{name}` returned no data (\"0x\"); the called address might \
                 not be a contract"
            ))
        })
    }

    pub async fn estimate_eip1559_fees(&self) -> TransportResult<Eip1559Estimation> {
        let params = (
            U64::from(EIP1559_FEE_ESTIMATION_PAST_BLOCKS),
            "latest",
            [EIP1559_FEE_ESTIMATION_REWARD_PERCENTILE],
        );
        let fee_history: FeeHistory = self.client.request("eth_feeHistory", params).await?;
        // A base fee of 0 may mean that the node has none: the latest block tells.
        let base_fee_per_gas = match fee_history.latest_block_base_fee() {
            Some(base_fee) if base_fee != 0 => base_fee,
            _ => {
                let params = ("latest", false);
                let block: Option<Block> =
                    self.client.request("eth_getBlockByNumber", params).await?;
                block
                    .ok_or(RpcError::NullResp)?
                    .header
                    .base_fee_per_gas
                    .ok_or(RpcError::UnsupportedFeature("eip1559"))?
                    .into()
            }
        };
        Ok(eip1559_default_estimator(
            base_fee_per_gas,
            &fee_history.reward.unwrap_or_default(),
        ))
    }
}

/// alloy's HTTP transport, except that a list in answer to a request is an error and that neither
/// errors nor logs show the node's URL, which often carries an API key.
#[derive(Clone)]
struct Node(Http<reqwest::Client>);

impl Service<RequestPacket> for Node {
    type Response = ResponsePacket;
    type Error = TransportError;
    type Future = TransportFut<'static>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<TransportResult<()>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, request: RequestPacket) -> Self::Future {
        // alloy opens a ReqwestTransport debug span with the endpoint here; without a subscriber it opens none.
        let answer = with_default(&Dispatch::none(), || self.0.call(request));
        Box::pin(async move {
            match answer.await {
                // Every request here is a single one, and alloy's client panics on a list.
                Ok(ResponsePacket::Batch(_)) => Err(TransportErrorKind::custom_str(
                    "the node answered a single request with a list",
                )),
                Ok(single) => Ok(single),
                Err(error) => Err(without_url(error)),
            }
        })
    }
}

/// The error without the node's URL.
fn without_url(error: TransportError) -> TransportError {
    match error {
        RpcError::Transport(TransportErrorKind::Custom(cause)) => {
            match cause.downcast::<reqwest::Error>() {
                Ok(cause) => TransportErrorKind::custom(cause.without_url()),
                Err(cause) => RpcError::Transport(TransportErrorKind::Custom(cause)),
            }
        }
        other => other,
    }
}

fn estimate_priority_fee(rewards: &[Vec<u128>]) -> u128 {
    let mut rewards: Vec<u128> = rewards
        .iter()
        .filter_map(|r| r.first().copied())
        .filter(|r| *r > 0)
        .collect();
    rewards.sort_unstable();
    let middle = rewards.len() / 2;
    let at = |index: usize| rewards.get(index).copied().unwrap_or_default();
    let median = if rewards.len().is_multiple_of(2) {
        at(middle.saturating_sub(1)).saturating_add(at(middle)) / 2
    } else {
        at(middle)
    };
    median.max(EIP1559_MIN_PRIORITY_FEE)
}

fn eip1559_default_estimator(base_fee_per_gas: u128, rewards: &[Vec<u128>]) -> Eip1559Estimation {
    let max_priority_fee_per_gas = estimate_priority_fee(rewards);
    let potential_max_fee = base_fee_per_gas.saturating_mul(EIP1559_BASE_FEE_MULTIPLIER);
    Eip1559Estimation {
        max_fee_per_gas: potential_max_fee.saturating_add(max_priority_fee_per_gas),
        max_priority_fee_per_gas,
    }
}

/// An in-memory node for tests: alloy's mocked answers, and the requests that asked for them.
#[cfg(test)]
pub mod test_node {
    use std::sync::{Arc, Mutex};

    use alloy_transport::mock::{Asserter, MockTransport};
    use serde_json::Value;

    use super::*;

    #[derive(Clone)]
    pub struct TestNode {
        answers: MockTransport,
        requests: Arc<Mutex<Vec<(String, Value)>>>,
    }

    impl TestNode {
        pub fn new(answers: Asserter) -> Self {
            Self {
                answers: MockTransport::new(answers),
                requests: Arc::default(),
            }
        }

        pub fn provider(&self) -> Provider {
            Provider::new(RpcClient::new(self.clone(), true))
        }

        /// The method and the parameters of every request so far, oldest first.
        pub fn requests(&self) -> Vec<(String, Value)> {
            self.requests.lock().unwrap().clone()
        }
    }

    impl Service<RequestPacket> for TestNode {
        type Response = ResponsePacket;
        type Error = TransportError;
        type Future = TransportFut<'static>;

        fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<TransportResult<()>> {
            self.answers.poll_ready(cx)
        }

        fn call(&mut self, request: RequestPacket) -> Self::Future {
            for one in request.requests() {
                let params = one.params().map_or(Value::Null, |params| {
                    serde_json::from_str(params.get()).unwrap()
                });
                let mut requests = self.requests.lock().unwrap();
                requests.push((one.method().to_string(), params));
            }
            self.answers.call(request)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use alloy_transport::mock::Asserter;
    use serde_json::{Value, json};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tracing::instrument::WithSubscriber;
    use tracing::subscriber::NoSubscriber;

    use super::test_node::TestNode;
    use super::*;

    const OWNER: Address = Address::repeat_byte(0x11);
    const HASH: B256 = B256::repeat_byte(0x22);

    alloy_sol_types::sol!(function domain() external view returns (uint32););

    /// Recorded from alloy 1.7's provider. The block is part of it: a gas estimate on the latest
    /// block would not see an approval that is still pending.
    #[tokio::test]
    async fn requests_match_alloys() {
        let node = TestNode::new(Asserter::new());
        let provider = node.provider();
        let filter = Filter::new()
            .address(OWNER)
            .event_signature(HASH)
            .from_block(1u64)
            .to_block(2u64);
        let tx = TransactionRequest::default().to(OWNER);
        let _ = provider.get_chain_id().await;
        let _ = provider.get_block_number().await;
        let _ = provider.get_balance(OWNER).await;
        let _ = provider.get_transaction_count(OWNER, "pending").await;
        let _ = provider.get_transaction_receipt(HASH).await;
        let _ = provider.get_transaction_by_hash(HASH).await;
        let _ = provider.get_logs(&filter).await;
        let _ = provider.send_raw_transaction(&[0x02, 0xab]).await;
        let _ = provider.estimate_gas(tx).await;
        let _ = provider.call(OWNER, domainCall {}).await;
        let _ = provider.estimate_eip1559_fees().await;
        let expected = [
            ("eth_chainId", Value::Null),
            ("eth_blockNumber", Value::Null),
            ("eth_getBalance", json!([OWNER, "latest"])),
            ("eth_getTransactionCount", json!([OWNER, "pending"])),
            ("eth_getTransactionReceipt", json!([HASH])),
            ("eth_getTransactionByHash", json!([HASH])),
            (
                "eth_getLogs",
                json!([{"address": OWNER, "topics": [HASH], "fromBlock": "0x1", "toBlock": "0x2"}]),
            ),
            ("eth_sendRawTransaction", json!(["0x02ab"])),
            ("eth_estimateGas", json!([{"to": OWNER}, "pending"])),
            (
                "eth_call",
                json!([{"to": OWNER, "input": "0xc2fb26a6"}, "latest"]),
            ),
            ("eth_feeHistory", json!(["0xa", "latest", [20.0]])),
        ]
        .map(|(method, params)| (method.to_string(), params));
        assert_eq!(node.requests(), expected);
    }

    #[tokio::test]
    async fn the_latest_block_gives_a_base_fee_the_history_lacks() {
        let asserter = Asserter::new();
        let provider = Provider::new(RpcClient::mocked(asserter.clone()));
        let history = json!({
            "oldestBlock": "0x1", "baseFeePerGas": ["0x0", "0x0"], "gasUsedRatio": [0.5],
            "reward": [["0x3"]]
        });
        let mut block = Block::<Transaction>::default();
        block.header.inner.base_fee_per_gas = Some(50);
        asserter.push_success(&history);
        asserter.push_success(&block);
        let fees = provider.estimate_eip1559_fees().await.unwrap();
        assert_eq!(
            (fees.max_fee_per_gas, fees.max_priority_fee_per_gas),
            (103, 3)
        );
        asserter.push_success(&history);
        asserter.push_success(&Value::Null);
        let error = provider.estimate_eip1559_fees().await.unwrap_err();
        assert!(matches!(error, RpcError::NullResp), "{error}");
        block.header.inner.base_fee_per_gas = None;
        asserter.push_success(&history);
        asserter.push_success(&block);
        let error = provider.estimate_eip1559_fees().await.unwrap_err();
        assert_eq!(error.to_string(), "unsupported feature: eip1559");
    }

    #[tokio::test]
    async fn a_call_without_code_is_named() {
        let asserter = Asserter::new();
        let provider = Provider::new(RpcClient::mocked(asserter.clone()));
        asserter.push_success(&"0x");
        let error = provider.call(OWNER, domainCall {}).await.unwrap_err();
        assert_eq!(
            error.to_string(),
            "contract call to `domain` returned no data (\"0x\"); the called address might not \
             be a contract"
        );
        asserter.push_success(&"0x01");
        let error = provider.call(OWNER, domainCall {}).await.unwrap_err();
        assert!(!error.to_string().contains("no data"), "{error}");
    }

    /// The URL of a node that gives `answer`, or hangs up without one, after each request.
    async fn node_with(answer: Option<&'static str>) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/v3/SECRET-KEY?token=SECRET-KEY",
            listener.local_addr().unwrap()
        );
        tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                let mut request = Vec::new();
                while !request.ends_with(b"}") {
                    if stream.read_buf(&mut request).await.unwrap_or(0) == 0 {
                        break;
                    }
                }
                if let Some(body) = answer {
                    let head = format!("HTTP/1.1 200 OK\r\ncontent-length: {}", body.len());
                    let text = format!("{head}\r\nconnection: close\r\n\r\n{body}");
                    let _ = stream.write_all(text.as_bytes()).await;
                }
            }
        });
        url
    }

    /// For the loopback node: no proxy of the machine's, and no certificates.
    #[allow(clippy::disallowed_methods)]
    fn plain_client() -> reqwest::Client {
        let client = reqwest::Client::builder().no_proxy();
        client.tls_certs_only([]).build().unwrap()
    }

    fn over_http(url: &str) -> Provider {
        Provider::http(plain_client(), url.parse().unwrap())
    }

    #[tokio::test]
    async fn connection_errors_do_not_show_the_url() {
        // A node that hangs up, and an address that reqwest refuses.
        for url in [
            node_with(None).await,
            "ftp://host.invalid/v3/SECRET-KEY".to_string(),
        ] {
            let error = over_http(&url).get_chain_id().await.unwrap_err();
            let plain = format!("{error} {error:?}");
            let text = format!("{plain} {:#}", anyhow::Error::new(error));
            assert!(text.contains("error"), "{text}");
            assert!(!text.contains("SECRET-KEY"), "{text}");
        }
    }

    /// The text of a debug log taken while `call` runs.
    async fn debug_log_of(call: impl Future) -> String {
        #[derive(Clone, Default)]
        struct Log(Arc<Mutex<Vec<u8>>>);
        impl std::io::Write for Log {
            fn write(&mut self, text: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(text);
                Ok(text.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::DEBUG)
            .with_writer(move || writer.clone())
            .finish();
        // With a second one alive, tracing asks this one too when another test's thread meets a log
        // line first.
        let _second = Dispatch::new(NoSubscriber::default());
        call.with_subscriber(subscriber).await;
        let text = log.0.lock().unwrap().clone();
        String::from_utf8(text).unwrap()
    }

    #[tokio::test]
    async fn debug_logs_do_not_show_the_url() {
        let url = node_with(Some(r#"{"jsonrpc":"2.0","id":0,"result":"0x1"}"#)).await;
        let log = debug_log_of(over_http(&url).get_chain_id()).await;
        assert!(log.contains("received response"), "{log}");
        assert!(!log.contains("SECRET-KEY"), "{log}");
        assert!(!log.contains("ReqwestTransport"), "{log}");
        // alloy 2.8's transport alone opens the ReqwestTransport span (logging scheme/host/port
        // without the secret path), which `Node` suppresses completely.
        let alloys = Http::with_client(plain_client(), url.parse().unwrap());
        let alloys = Provider::new(RpcClient::new(alloys, true));
        let log = debug_log_of(alloys.get_chain_id()).await;
        assert!(log.contains("ReqwestTransport"), "{log}");
        assert!(!log.contains("SECRET-KEY"), "{log}");
    }

    /// alloy's client panics on such an answer.
    #[tokio::test]
    async fn a_list_answer_is_an_error() {
        for answer in ["[]", r#"[{"jsonrpc":"2.0","id":0,"result":"0x1"}]"#] {
            let url = node_with(Some(answer)).await;
            let error = over_http(&url).get_chain_id().await.unwrap_err();
            assert_eq!(
                error.to_string(),
                "the node answered a single request with a list"
            );
        }
    }

    #[test]
    fn the_default_estimator_is_alloys() {
        let fees = |base_fee: u128, tips: &[u128]| {
            let rewards: Vec<_> = tips.iter().map(|tip| vec![*tip]).collect();
            let fees = eip1559_default_estimator(base_fee, &rewards);
            (fees.max_fee_per_gas, fees.max_priority_fee_per_gas)
        };
        assert_eq!(fees(100, &[5, 1, 3]), (203, 3));
        assert_eq!(fees(100, &[4, 1, 2, 9]), (203, 3));
        assert_eq!(fees(100, &[0, 0, 7, 0]), (207, 7));
        assert_eq!(fees(100, &[0, 0]), (201, 1));
        assert_eq!(fees(100, &[]), (201, 1));
        assert_eq!(estimate_priority_fee(&[vec![], vec![8, 100]]), 8);
        // alloy would overflow here.
        assert_eq!(fees(u128::MAX, &[u128::MAX, u128::MAX]).0, u128::MAX);
    }
}
